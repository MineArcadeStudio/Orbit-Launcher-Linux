//! End-to-end launch pipeline: resolve → install → spawn → watch.
//!
//! This module is deliberately framework-agnostic; the Tauri command layer just
//! wires it up and forwards progress events to the UI.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use super::auth::Account;
use super::config::Settings;
use super::download::{Progress, ProgressSink};
use super::instance::{self, Instance};
use super::java;
use super::minecraft::{self, LaunchContext};
use super::paths::{read_json, write_json, AppPaths};
use crate::error::{LauncherError, Result};

/// Everything needed to start a game process.
pub struct LaunchRequest<'a> {
    pub http: &'a reqwest::Client,
    pub paths: &'a AppPaths,
    pub instance: &'a Instance,
    pub account: &'a Account,
    pub settings: &'a Settings,
    pub sink: ProgressSink,
    /// Receives the game's console output and its exit notification.
    pub events: GameEventSink,
    /// Skip launching and just return the command (used by "preview command").
    pub dry_run: bool,
    /// Firing this (or dropping its sender) is ignored; sending `()` kills the game.
    pub stop: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Which game this is, echoed back in its [`GameExit`] (an instance can run several times).
    pub session: u64,
}

/// A successfully started game process.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchedProcess {
    pub pid: u32,
    pub log_file: String,
    pub command: String,
    pub arguments: Vec<String>,
}

/// Which of the game's two output streams a line came from.
#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// One line of game output, forwarded to the UI the moment it appears.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameOutput {
    pub instance_id: String,
    pub stream: OutputStream,
    pub line: String,
}

/// Sent once the game process has exited.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameExit {
    pub instance_id: String,
    /// The [`LaunchRequest::session`] of the game that exited.
    pub session: u64,
    /// Exit status, or `None` when the process was killed by a signal.
    pub code: Option<i32>,
    /// How long the game ran, in whole seconds: added to the instance's play time.
    pub play_secs: u64,
}

/// Something a running game told us: a line of output, or that it stopped.
pub enum GameEvent {
    Output(GameOutput),
    Exit(GameExit),
}

/// Receives [`GameEvent`]s for the lifetime of a game process.
pub type GameEventSink = Arc<dyn Fn(GameEvent) + Send + Sync>;

/// A sink that discards every event — used for dry runs and previews.
pub fn silent_events() -> GameEventSink {
    Arc::new(|_| {})
}

/// The oldest Java that Orbit Client's jars run on (they are compiled for it on every game version).
pub const ORBIT_CLIENT_MIN_JAVA: u32 = 17;

/// The Java an instance needs: what the game asks for, raised to [`ORBIT_CLIENT_MIN_JAVA`] when
/// it's a Fabric instance with an enabled Orbit Client jar in `mods`. A disabled jar
/// (`.jar.disabled`) isn't loaded, so it changes nothing.
pub fn required_java(game_required: u32, loader: instance::LoaderKind, mods: &Path) -> u32 {
    if loader != instance::LoaderKind::Fabric || game_required >= ORBIT_CLIENT_MIN_JAVA {
        return game_required;
    }
    let has_orbit_client = std::fs::read_dir(mods).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            name.starts_with("orbit-client-") && name.ends_with(".jar")
        })
    });
    if has_orbit_client { ORBIT_CLIENT_MIN_JAVA } else { game_required }
}

/// Run the full pipeline and start the game.
pub async fn launch(request: LaunchRequest<'_>) -> Result<LaunchedProcess> {
    let LaunchRequest {
        http,
        paths,
        instance,
        account,
        settings,
        sink,
        events,
        dry_run,
        stop,
        session,
    } = request;

    if account.is_expired() {
        return Err(LauncherError::Auth(
            "Your session expired. Please sign in again.".into(),
        ));
    }

    let game_dir = instance::game_dir(paths, instance);
    std::fs::create_dir_all(&game_dir)?;

    // ---- 1. resolve the version ------------------------------------------
    sink(Progress::new("resolve", "Resolving game version…"));
    let version = minecraft::resolve(
        http,
        paths,
        &instance.game_version,
        instance.loader,
        instance.loader_version.as_deref(),
    )
    .await?;

    // ---- 2. make sure Java is available ----------------------------------
    let game_required = version
        .java_version
        .as_ref()
        .map(|j| java::required_major(&j.component, j.major_version))
        .unwrap_or(8);
    // Orbit Client is built for Java 17 on every game version, so an old version that would
    // start on Java 8 (or 1.17 on Java 16) needs a newer Java once the mod is in its mods folder.
    let required = required_java(game_required, instance.loader, &game_dir.join("mods"));

    if required > game_required {
        sink(Progress::new("java", format!("Orbit Client needs Java {required} — looking for it…")));
    } else {
        sink(Progress::new("java", format!("Looking for Java {required}…")));
    }
    let explicit = instance
        .settings
        .java_path
        .clone()
        .or_else(|| settings.java_path.clone());

    let mut runtime = java::detect(paths, explicit.as_deref(), required).await;
    // A Java the player picked is used whenever it's new enough; otherwise the runtime has
    // to suit the version (legacy versions need exactly Java 8, not just "8 or newer").
    let usable = |r: &java::JavaRuntime| {
        if r.source == "explicit" { r.major >= required } else { java::suits(r.major, required) }
    };
    if !runtime.as_ref().map(usable).unwrap_or(false) {
        sink(Progress::new(
            "java",
            format!("Java {required} is missing — downloading it for you…"),
        ));
        runtime = Some(
            java::install(http, paths, required, sink.clone())
                .await
                .map_err(|e| LauncherError::msg(format!("While setting up Java: {e}")))?,
        );
    }
    let runtime = runtime.ok_or_else(|| {
        LauncherError::msg(format!(
            "Java {required} is required but couldn't be found or installed."
        ))
    })?;

    // ---- 3. install files ------------------------------------------------
    sink(Progress::new("install", "Checking game files…"));
    let installed = minecraft::ensure_files(
        http,
        paths,
        &version,
        &instance.game_version,
        settings.concurrent_downloads.max(1),
        sink.clone(),
    )
    .await
    .map_err(|e| LauncherError::msg(format!("While downloading the game files: {e}")))?;

    // ---- 4. build the command -------------------------------------------
    let mut jvm_args = settings.default_jvm_args.clone();
    if settings.performance_launch {
        jvm_args.push(NVIDIA_PROFILE_ARG.into());
    }
    jvm_args.extend(instance.settings.jvm_args.clone());
    if settings.auto_fps {
        add_game_gc_flags(&mut jvm_args);
    }
    add_security_flags(&mut jvm_args, runtime.major);
    if cfg!(target_os = "linux") {
        super::linux_launch::add_linux_java_flags(&mut jvm_args);
    }
    // Orbit Client's in-game account switcher reads the launcher's accounts.json from here, wherever
    // the data folder is (XDG data dir, ORBIT_LAUNCHER_DATA_DIR, a Flatpak's own folder, ...).
    jvm_args.push(format!("-Dorbit.launcher.dir={}", paths.root.display()));

    let ctx = LaunchContext {
        version: installed.version.clone(),
        base_version: instance.game_version.clone(),
        game_dir: game_dir.clone(),
        assets_dir: paths.assets_dir(),
        asset_index: installed.asset_index.clone(),
        natives_dir: installed.natives_dir.clone(),
        classpath: installed.classpath.clone(),
        username: account.username.clone(),
        uuid: account.uuid.replace('-', ""),
        access_token: account.access_token.clone(),
        user_type: account.user_type().to_string(),
        width: instance.settings.width,
        height: instance.settings.height,
        // Borderless replaces Minecraft's own (exclusive) fullscreen: it starts windowed and the launcher
        // takes the frame off once the window is up.
        fullscreen: instance.settings.fullscreen && !settings.borderless_game,
        memory_min: instance.settings.memory_min,
        memory_max: instance.settings.memory_max,
        extra_jvm_args: jvm_args,
        extra_game_args: instance.settings.game_args.clone(),
        quick_play: instance.settings.quick_play.clone(),
        logging_arg: installed.logging_arg.clone(),
    };

    let (_program, args) = minecraft::build_command(&ctx)?;
    let java_path = game_java(runtime.as_path());

    // Linux (and other unix): the player's wrapper command, GameMode and MangoHud go in front of java.
    #[cfg(unix)]
    let wrapper = super::linux_launch::wrapper_prefix(
        &settings.launch_wrapper,
        instance.settings.launch_wrapper.as_deref(),
        settings.performance_launch && cfg!(target_os = "linux"),
        settings.mangohud,
        super::linux_launch::find_on_path,
    )
    .map_err(LauncherError::Launch)?;
    #[cfg(not(unix))]
    let wrapper: Vec<String> = Vec::new();
    let (program, arguments) = match wrapper.split_first() {
        Some((first, rest)) => {
            let mut arguments = rest.to_vec();
            arguments.push(java_path.to_string_lossy().to_string());
            arguments.extend(args.iter().cloned());
            (PathBuf::from(first), arguments)
        }
        None => (java_path.clone(), args.clone()),
    };

    if dry_run {
        return Ok(LaunchedProcess {
            pid: 0,
            log_file: String::new(),
            command: program.to_string_lossy().to_string(),
            arguments,
        });
    }

    // ---- 5. spawn --------------------------------------------------------
    sink(Progress::new("launch", "Starting Minecraft…"));
    // Not on Linux: Sodium's NVIDIA workaround there guards against driver crashes as much as it costs
    // frame rate, so Performance launch leaves it on (and takes back a line it wrote before).
    let skip_sodium_workaround = settings.performance_launch && !cfg!(target_os = "linux");
    if let Err(e) = set_sodium_nvidia_workaround_off(&game_dir, skip_sodium_workaround) {
        // Only a frame-rate setting: launch anyway.
        log::warn!("Couldn't update Sodium's NVIDIA workaround setting: {e}");
    }

    let logs_dir = paths.instance_dir(&instance.id).join("logs");
    std::fs::create_dir_all(&logs_dir)?;
    let log_file = logs_dir.join(format!(
        "launch-{}.log",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    ));

    if settings.fast_gpu {
        crate::core::gpu::prefer_fast_gpu(&java_path);
    }
    let mut command = tokio::process::Command::new(&program);
    command
        .args(&arguments)
        .current_dir(&game_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());

    // Linux: run on the more powerful card of a hybrid laptop (PRIME offload). A variable the player set
    // for the launcher or this instance wins.
    #[cfg(target_os = "linux")]
    if settings.fast_gpu {
        use super::linux_launch::{detect_gpus, nvidia_driver_loaded, offload_env};
        for (key, value) in offload_env(&detect_gpus(), nvidia_driver_loaded()) {
            if std::env::var_os(key).is_none() {
                command.env(key, value);
            }
        }
    }
    for (key, value) in &instance.settings.env {
        command.env(key, value);
    }

    super::no_console(&mut command);
    if settings.performance_launch {
        above_normal_priority(&mut command);
    }
    own_process_group(&mut command);

    // Keep the whole transcript on disk for the crash viewer, while relaying
    // every line to the UI as it arrives. Both streams share one handle so
    // stdout and stderr stay interleaved in the order they happened. Opened
    // before the spawn: failing afterwards would leave a game nobody watches.
    let log_handle = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file)
        .await
        .map_err(|e| LauncherError::msg(format!("Couldn't open {}: {e}", log_file.display())))?;
    let log_handle = Arc::new(tokio::sync::Mutex::new(log_handle));

    // Stop pressed while the game was still being set up: don't start it at all.
    let mut stop = stop;
    if let Some(receiver) = stop.as_mut() {
        if receiver.try_recv().is_ok() {
            return Err(LauncherError::Launch("The launch was cancelled.".into()));
        }
    }

    let mut child = command
        .spawn()
        .map_err(|e| LauncherError::Launch(if wrapper.is_empty() {
            format!("Couldn't start Java: {e}")
        } else {
            format!("Couldn't start the launch wrapper `{}`: {e}", program.display())
        }))?;

    let pid = child.id().unwrap_or(0);
    if settings.borderless_game && pid != 0 {
        super::borderless::make_game_window_borderless(pid);
    }
    let started = std::time::Instant::now();
    let running = RunningGame {
        instance_id: instance.id.clone(),
        pid,
        started: chrono::Utc::now().timestamp(),
    };
    if pid != 0 {
        record_running(paths, &running);
    }

    if let Some(stdout) = child.stdout.take() {
        pump_output(
            stdout,
            OutputStream::Stdout,
            instance.id.clone(),
            events.clone(),
            log_handle.clone(),
        );
    }
    if let Some(stderr) = child.stderr.take() {
        pump_output(
            stderr,
            OutputStream::Stderr,
            instance.id.clone(),
            events.clone(),
            log_handle.clone(),
        );
    }

    // Reap the child in the background so we don't leave a zombie.
    let watched = instance.id.clone();
    let paths = paths.clone();
    tokio::spawn(async move {
        let status = match stop {
            Some(mut stop) => tokio::select! {
                status = child.wait() => status,
                Ok(()) = &mut stop => {
                    log::info!("stopping instance {watched} (pid {pid}) on request");
                    kill_tree(pid).await;
                    let _ = child.kill().await;
                    child.wait().await
                }
            },
            None => child.wait().await,
        };
        match &status {
            Ok(status) => log::info!("instance {watched} exited with {status}"),
            Err(error) => log::warn!("failed to wait for instance {watched}: {error}"),
        }
        forget_running(&paths, &running);
        // The play time goes to the launcher's in-memory instance store (see AppState::game_sink),
        // which is what the UI reads and what gets saved; editing a fresh copy from disk here
        // would be invisible to it and overwritten by its next save.
        events(GameEvent::Exit(GameExit {
            instance_id: watched.clone(),
            session,
            code: status.ok().and_then(|status| status.code()),
            play_secs: started.elapsed().as_secs(),
        }));
    });

    sink(Progress {
        stage: "launch".into(),
        label: "Minecraft is running".into(),
        current: 1,
        total: 1,
        files_done: 1,
        files_total: 1,
        finished: true,
    });

    // Strip tokens from the returned argument list before passing to the
    // frontend (they aren't needed for display and shouldn't be exposed).
    let mut safe_args = arguments.clone();
    for a in &mut safe_args {
        if !account.access_token.is_empty() && a.contains(&account.access_token) {
            *a = a.replace(&account.access_token, "****");
        }
        if let Some(rt) = &account.refresh_token {
            if !rt.is_empty() && a.contains(rt) {
                *a = a.replace(rt, "****");
            }
        }
        if let Some(idx) = a.find("token:") {
            let rest = &a[idx + 6..];
            if !rest.is_empty() && rest.len() > 4 {
                a.replace_range(idx + 6.., "****");
            } else {
                *a = a.replace(&a[idx..], "token:****");
            }
        }
    }

    Ok(LaunchedProcess {
        pid,
        log_file: log_file.to_string_lossy().to_string(),
        command: program.to_string_lossy().to_string(),
        arguments: safe_args,
    })
}

/// On unix, start the game as the leader of its own process group, so [`kill_tree`]
/// can close it together with whatever it started. Windows uses `taskkill /T` instead.
// ---- Performance launch ----------------------------------------------------

/// The NVIDIA driver applies its Minecraft profile only when the Java command line contains
/// Minecraft's main class, which Fabric, Forge and Quilt replace with their own. This property
/// does nothing in Java; it only puts the name back on the command line (Lunar does the same).
const NVIDIA_PROFILE_ARG: &str = "-DTrickNvidiaDriversForPerformance=net.minecraft.client.main.Main";

/// Marks the line Orbit Launcher wrote, so turning Performance launch off removes only that.
const SODIUM_WORKAROUND_MARK: &str = "# Orbit Launcher (Performance launch): keep the NVIDIA driver's threading on";
const SODIUM_WORKAROUND_OFF: &str = "mixin.workarounds.context_creation=false";

/// Sodium turns the NVIDIA driver's threaded optimization off (`__GL_THREADED_OPTIMIZATIONS=0` and
/// synchronous debug output) on drivers it considers affected, which costs a large share of the frame
/// rate when the CPU is the limit. When Performance launch is on and the instance's last game log
/// shows Sodium applied that workaround, opt out through Sodium's own config; when it's off, take
/// back only what was added here. A player's own setting for that option is left alone.
fn set_sodium_nvidia_workaround_off(game_dir: &Path, enabled: bool) -> std::io::Result<()> {
    let config = game_dir.join("config").join("sodium-mixins.properties");
    let existing = std::fs::read_to_string(&config).unwrap_or_default();
    let ours = existing.contains(SODIUM_WORKAROUND_MARK);
    if !enabled {
        if ours {
            let kept: Vec<&str> = existing
                .lines()
                .filter(|line| *line != SODIUM_WORKAROUND_MARK && *line != SODIUM_WORKAROUND_OFF)
                .collect();
            std::fs::write(&config, kept.join("\n") + "\n")?;
        }
        return Ok(());
    }
    let already_set = existing
        .lines()
        .any(|line| line.trim_start().starts_with("mixin.workarounds.context_creation"));
    if already_set {
        return Ok(());
    }
    // Sodium only names this workaround when it applies it, so this also keeps AMD and Intel cards
    // (and NVIDIA drivers Sodium has no concern with) out of it.
    let log = std::fs::read_to_string(game_dir.join("logs").join("latest.log")).unwrap_or_default();
    if !log.contains("NVIDIA_THREADED_OPTIMIZATIONS_BROKEN") {
        return Ok(());
    }
    std::fs::create_dir_all(game_dir.join("config"))?;
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(SODIUM_WORKAROUND_MARK);
    updated.push('\n');
    updated.push_str(SODIUM_WORKAROUND_OFF);
    updated.push('\n');
    std::fs::write(&config, updated)
}

/// Above-normal priority, like Lunar: Windows favours the game over programs in the background
/// without starving input, audio or Windows itself the way High priority can.
/// Protections for the game's Java, whatever the settings say.
///
/// CVE-2026-114938: Java 17, 21 and 25 on CPUs with AVX-512 VBMI (Intel Ice Lake and newer, AMD Zen 4 and
/// newer) can overwrite memory while decoding malformed Base64. Minecraft decodes Base64 a server sends
/// (player skins, profile properties), so a hostile server could crash the game. Turning off the fast
/// decoding path that has the bug costs nothing a player can notice. The flag exists on Java 11 and newer;
/// Java 8 doesn't have the bug and would refuse to start with the flag, so it never gets it.
/// TODO: drop this once every Java the launcher installs has the November 2026 fix.
fn add_security_flags(jvm_args: &mut Vec<String>, java_major: u32) {
    const NO_BASE64_INTRINSICS: &str = "-XX:-UseBASE64Intrinsics";
    if java_major >= 11 && !jvm_args.iter().any(|arg| arg.contains("UseBASE64Intrinsics")) {
        jvm_args.push(NO_BASE64_INTRINSICS.into());
    }
}

/// Garbage collection tuned for a game, unless the player chose their own collector: G1 (Java's default
/// since 9, chosen here for Java 8 too), processing references in parallel, and no full collections when a
/// mod calls `System.gc()`. All three are ordinary flags on every Java from 8 to 25, so no Java refuses them.
fn add_game_gc_flags(jvm_args: &mut Vec<String>) {
    let own_collector = jvm_args.iter().any(|arg| {
        let arg = arg.trim();
        arg.starts_with("-XX:+Use") && arg.ends_with("GC") || arg.starts_with("-XX:-Use") && arg.ends_with("GC")
    });
    if own_collector {
        return;
    }
    for flag in ["-XX:+UseG1GC", "-XX:+ParallelRefProcEnabled", "-XX:+DisableExplicitGC"] {
        let name = &flag[5..];
        if !jvm_args.iter().any(|arg| arg.contains(name)) {
            jvm_args.push(flag.into());
        }
    }
}

/// The Java to run the game on: on Windows `javaw.exe` next to the `java.exe` found. Discord knows Minecraft
/// as `javaw.exe` running `net.minecraft.client.main.Main` (its list of games it detects), and Discord's clips
/// only work for a game it detects: started as `java.exe` it wasn't recognised. javaw has no console, which
/// the launcher hides anyway; the game's output still reaches the launcher through the pipes.
fn game_java(java: PathBuf) -> PathBuf {
    if cfg!(windows) && java.file_name().is_some_and(|name| name.eq_ignore_ascii_case("java.exe")) {
        let javaw = java.with_file_name("javaw.exe");
        if javaw.exists() {
            return javaw;
        }
    }
    java
}

fn above_normal_priority(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        // Creation flags replace each other, so this repeats no_console's flag.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x0000_8000;
        command.creation_flags(CREATE_NO_WINDOW | ABOVE_NORMAL_PRIORITY_CLASS);
    }
    #[cfg(not(windows))]
    let _ = command;
}

pub(crate) fn own_process_group(command: &mut tokio::process::Command) {
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(not(unix))]
    let _ = command;
}

/// Force-close a game and everything it started (on Windows, `taskkill /T /F`; on unix,
/// SIGKILL to the process group [`own_process_group`] gave it). Killing only the Java
/// process could leave processes it spawned behind.
pub async fn kill_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    let mut command = {
        let mut command = tokio::process::Command::new("taskkill");
        command.args(["/PID", &pid.to_string(), "/T", "/F"]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        // A negative pid names the process group (whose id is the leader's pid).
        let mut command = tokio::process::Command::new("kill");
        command.args(["-9", "--", &format!("-{pid}")]);
        command
    };
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    super::no_console(&mut command);
    match command.status().await {
        Ok(status) if status.success() => {}
        Ok(status) => log::warn!("killing game process {pid} returned {status}"),
        Err(error) => log::warn!("couldn't kill game process {pid}: {error}"),
    }
}

// ---------------------------------------------------------------------------
// Games that outlive the launcher
// ---------------------------------------------------------------------------

/// A started game, kept in `<root>/running.json` until the launcher sees it exit.
///
/// Play time is added when the watcher in [`launch`] sees the game exit, but the game
/// keeps running when the launcher quits first (`closeOnLaunch` quits right after a
/// launch). The next launcher start finds these leftovers and credits them with
/// [`orphan_play_secs`] once [`java_is_running`] says they're gone.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningGame {
    pub instance_id: String,
    pub pid: u32,
    /// Unix seconds.
    pub started: i64,
}

/// Serialises the read-modify-writes of `running.json`.
static RUNNING_FILE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn read_running(paths: &AppPaths) -> Vec<RunningGame> {
    read_json(&paths.running_file()).ok().flatten().unwrap_or_default()
}

fn update_running(paths: &AppPaths, change: impl FnOnce(&mut Vec<RunningGame>)) {
    let _guard = RUNNING_FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut games = read_running(paths);
    change(&mut games);
    if let Err(error) = write_json(&paths.running_file(), &games) {
        log::warn!("couldn't update the list of running games: {error}");
    }
}

pub fn record_running(paths: &AppPaths, game: &RunningGame) {
    update_running(paths, |games| games.push(game.clone()));
}

pub fn forget_running(paths: &AppPaths, game: &RunningGame) {
    update_running(paths, |games| games.retain(|g| g != game));
}

/// Every recorded game; read at startup, before this launcher has started any.
pub fn load_running(paths: &AppPaths) -> Vec<RunningGame> {
    let _guard = RUNNING_FILE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    read_running(paths)
}

/// Whether `pid` is still a running Java process. The name check keeps a pid the OS
/// gave to some other program from passing for the game; a later Java reusing it only
/// delays the credit, since [`orphan_play_secs`] goes by the game's own log.
pub async fn java_is_running(pid: u32) -> bool {
    #[cfg(windows)]
    let mut command = {
        let mut command = tokio::process::Command::new("tasklist");
        command.args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]);
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = tokio::process::Command::new("ps");
        command.args(["-p", &pid.to_string(), "-o", "comm="]);
        command
    };
    command.stdin(Stdio::null()).stderr(Stdio::null());
    super::no_console(&mut command);
    let Ok(output) = command.output().await else {
        return false;
    };
    // tasklist: `"java.exe","1234",…`; ps: the command name, empty once it's gone.
    let quoted_pid = format!("\"{pid}\"");
    String::from_utf8_lossy(&output.stdout)
        .to_lowercase()
        .lines()
        .any(|line| line.contains("java") && (cfg!(not(windows)) || line.contains(&quoted_pid)))
}

/// Seconds a game the launcher never saw exit was played: from its start until Minecraft
/// last wrote `logs/latest.log` in its game folder, which it does until it closes. The
/// real exit time is unknown, so this is the closest stand-in; without a log written
/// since the start it's 0. Copies of one instance share that log, so overlapping copies
/// can be over-credited.
pub fn orphan_play_secs(game: &RunningGame, game_dir: &Path) -> u64 {
    let last_write = std::fs::metadata(game_dir.join("logs").join("latest.log"))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_secs() as i64);
    played_between(game.started, last_write, chrono::Utc::now().timestamp())
}

fn played_between(started: i64, last_write: Option<i64>, now: i64) -> u64 {
    match last_write {
        Some(end) if end > started => (end.min(now) - started) as u64,
        _ => 0,
    }
}

/// Relay one of the game's output streams to the log file and to the UI.
///
/// Reading line by line instead of copying raw bytes is what makes the console
/// live: each complete line is pushed to the frontend the moment it arrives,
/// while the same text is appended to the log for the crash viewer.
fn pump_output<R>(
    reader: R,
    stream: OutputStream,
    instance_id: String,
    events: GameEventSink,
    log_handle: Arc<tokio::sync::Mutex<tokio::fs::File>>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        // Read raw bytes rather than `lines()`: Java can print text that isn't
        // UTF-8, and `lines()` gives up on the first such line — after which
        // nobody drains the pipe and the game freezes once its buffer fills.
        let mut reader = tokio::io::BufReader::new(reader);
        let mut buffer = Vec::new();
        let mut parser = LogParser::default();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&buffer);
            let raw = text.trim_end_matches(|c: char| c == '\r' || c == '\n');
            // Mojang's logging config prints XML events; turn them back into lines.
            let Some(line) = parser.feed(raw) else { continue };
            let mut redacted = line.clone();
            {
                let mut file = log_handle.lock().await;
                if redacted.contains("access_token") || redacted.contains("auth_access_token") {
                    // best-effort mask common token patterns
                    if let Some(pos) = redacted.find("token:") {
                        let end = redacted[pos + 6..].find(|c: char| c.is_whitespace() || c == '"' || c == '\'').map(|p| pos + 6 + p).unwrap_or(redacted.len());
                        redacted.replace_range(pos + 6..end, "****");
                    }
                    if let Some(pos) = redacted.find("access_token") {
                        let mut start = pos + "access_token".len();
                        if redacted[start..].starts_with('=') { start += 1; }
                        let end = redacted[start..].find(|c: char| c.is_whitespace() || c == '"' || c == '\'').map(|p| start + p).unwrap_or(redacted.len());
                        if end > start { redacted.replace_range(start..end, "****"); }
                    }
                }
                let _ = file.write_all(redacted.as_bytes()).await;
                let _ = file.write_all(b"\n").await;
                let _ = file.flush().await;
            }
            let emitted = redacted.clone();
            events(GameEvent::Output(GameOutput {
                instance_id: instance_id.clone(),
                stream,
                line: emitted,
            }));
        }
    });
}

/// Turns the XML events printed under Mojang's log4j config back into the
/// `[thread/LEVEL] [logger]: message` lines players expect. Anything that isn't
/// an event (mod and JVM output) passes through untouched.
#[derive(Default)]
pub(crate) struct LogParser {
    pending: Option<String>,
}

impl LogParser {
    pub(crate) fn feed(&mut self, line: &str) -> Option<String> {
        if let Some(pending) = self.pending.as_mut() {
            pending.push('\n');
            pending.push_str(line);
            if line.contains("</log4j:Event>") {
                let event = self.pending.take().unwrap_or_default();
                return Some(format_event(&event));
            }
            return None;
        }
        if line.trim_start().starts_with("<log4j:Event") {
            if line.contains("</log4j:Event>") {
                return Some(format_event(line));
            }
            self.pending = Some(line.to_string());
            return None;
        }
        Some(line.to_string())
    }
}

fn xml_attribute<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}=\"");
    let start = head.find(&key)? + key.len();
    let end = head[start..].find('"')? + start;
    Some(&head[start..end])
}

fn xml_between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let to = text[from..].find(end)? + from;
    Some(&text[from..to])
}

fn format_event(xml: &str) -> String {
    let head = &xml[..xml.find('>').unwrap_or(xml.len())];
    let level = xml_attribute(head, "level").unwrap_or("INFO");
    let thread = xml_attribute(head, "thread").unwrap_or("main");
    let logger = xml_attribute(head, "logger").unwrap_or("");
    let logger = logger.rsplit('.').next().unwrap_or(logger);
    let message = xml_between(xml, "<log4j:Message><![CDATA[", "]]></log4j:Message>").unwrap_or("");

    let mut line = if logger.is_empty() {
        format!("[{thread}/{level}]: {message}")
    } else {
        format!("[{thread}/{level}] [{logger}]: {message}")
    };
    if let Some(throwable) = xml_between(xml, "<log4j:Throwable><![CDATA[", "]]></log4j:Throwable>") {
        line.push('\n');
        line.push_str(throwable.trim_end());
    }
    line
}

#[cfg(test)]
mod log_parser_tests {
    use super::LogParser;

    #[test]
    fn turns_xml_events_back_into_lines() {
        let mut parser = LogParser::default();
        assert!(parser
            .feed(r#"<log4j:Event logger="net.minecraft.client.Minecraft" timestamp="1" level="WARN" thread="Render thread">"#)
            .is_none());
        assert!(parser.feed("  <log4j:Message><![CDATA[Hello").is_none());
        assert!(parser.feed("world]]></log4j:Message>").is_none());
        assert_eq!(
            parser.feed("</log4j:Event>").as_deref(),
            Some("[Render thread/WARN] [Minecraft]: Hello\nworld")
        );
        assert_eq!(parser.feed("plain output").as_deref(), Some("plain output"));
    }
}

/// Read the tail of the most recent log for an instance.
pub fn read_latest_log(paths: &AppPaths, instance_id: &str, lines: usize) -> Result<Option<String>> {
    let logs_dir: PathBuf = paths.instance_dir(instance_id).join("logs");
    let mut entries: Vec<_> = std::fs::read_dir(&logs_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .map(|ext| ext == "log")
                .unwrap_or(false)
        })
        .collect();

    entries.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    let Some(latest) = entries.last() else {
        return Ok(None);
    };

    let content = std::fs::read_to_string(latest.path())?;
    let tail: Vec<&str> = content.lines().rev().take(lines).collect();
    Ok(Some(tail.into_iter().rev().collect::<Vec<_>>().join("\n")))
}

/// Loader + version summary for the instance card.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceSummary {
    pub id: String,
    pub name: String,
    pub game_version: String,
    pub loader: String,
    pub loader_version: Option<String>,
    pub icon: Option<String>,
    pub last_played: Option<String>,
    pub play_time_secs: u64,
    pub mod_count: usize,
    pub installed: bool,
    /// The instance's maximum memory in MiB (its own setting, not the launcher default).
    pub memory_max: u32,
    /// Free-form tags; orbit-client marks the managed Orbit Client instance.
    pub tags: Vec<String>,
}

/// Build a UI-friendly summary for an instance.
pub fn summarize(paths: &AppPaths, instance: &Instance) -> InstanceSummary {
    let game_dir = instance::game_dir(paths, instance);
    let mods = game_dir.join("mods");
    let mod_count = std::fs::read_dir(&mods)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.path()
                .extension()
                .map(|ext| ext == "jar")
                .unwrap_or(false)
        })
        .count();

    InstanceSummary {
        id: instance.id.clone(),
        name: instance.name.clone(),
        game_version: instance.game_version.clone(),
        loader: instance.loader.as_str().to_string(),
        loader_version: instance.loader_version.clone(),
        icon: instance.icon.clone(),
        last_played: instance.last_played.clone(),
        play_time_secs: instance.play_time_secs,
        mod_count,
        installed: minecraft::is_installed(paths, instance),
        memory_max: instance.settings.memory_max,
        tags: instance.tags.clone(),
    }
}

#[cfg(test)]
mod kill_tests {
    use super::kill_tree;

    /// Stop must close a running process (and what it started), not just ask it to.
    #[tokio::test]
    async fn kill_tree_closes_a_running_process() {
        #[cfg(windows)]
        let mut command = {
            // cmd starts ping as its own child: the tree a game with helper processes has.
            let mut command = tokio::process::Command::new("cmd");
            command.args(["/c", "ping -n 60 127.0.0.1 > NUL"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = {
            let mut command = tokio::process::Command::new("sh");
            command.args(["-c", "sleep 60"]);
            command
        };
        // Started the way games are, so unix kills it through its process group.
        super::own_process_group(&mut command);
        let mut child = command.spawn().expect("start a long-running process");
        kill_tree(child.id().expect("pid")).await;
        let status = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait())
            .await
            .expect("the process is still running after kill_tree")
            .expect("wait for the process");
        assert!(!status.success());
    }
}

#[cfg(test)]
mod running_tests {
    use super::*;

    #[test]
    fn running_games_are_recorded_until_forgotten() {
        let root = std::env::temp_dir().join(format!("orbit-launcher-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let paths = AppPaths::new(&root);
        let game = |pid| RunningGame { instance_id: "abc".into(), pid, started: 100 };

        record_running(&paths, &game(1));
        record_running(&paths, &game(2));
        forget_running(&paths, &game(1));
        assert_eq!(load_running(&paths), vec![game(2)]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn orphaned_play_time_runs_until_the_last_log_write() {
        assert_eq!(played_between(100, Some(160), 1000), 60);
        // A log from before the start belongs to an earlier game.
        assert_eq!(played_between(100, Some(90), 1000), 0);
        assert_eq!(played_between(100, None, 1000), 0);
        // A clock jump never credits time that hasn't happened yet.
        assert_eq!(played_between(100, Some(5000), 1000), 900);
    }

    #[tokio::test]
    async fn only_a_live_java_process_counts_as_the_game() {
        // This test binary is alive but isn't Java: a reused pid must not pass for the game.
        assert!(!java_is_running(std::process::id()).await);
        let mut child = if cfg!(windows) {
            tokio::process::Command::new("cmd").args(["/c", "exit 0"]).spawn()
        } else {
            tokio::process::Command::new("true").spawn()
        }
        .expect("start a short process");
        let pid = child.id().expect("pid");
        child.wait().await.expect("wait");
        assert!(!java_is_running(pid).await);
    }
}

#[cfg(test)]
mod performance_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-perf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("logs")).unwrap();
        dir
    }

    fn sodium_config(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("config").join("sodium-mixins.properties")).unwrap_or_default()
    }

    #[test]
    fn sodium_workaround_turned_off_only_where_sodium_applied_it() {
        let dir = scratch("applied");
        set_sodium_nvidia_workaround_off(&dir, true).unwrap();
        assert_eq!(sodium_config(&dir), "", "no log naming the workaround: nothing written");

        std::fs::write(
            dir.join("logs").join("latest.log"),
            "[main/WARN]: Sodium has applied one or more workarounds ...: [NVIDIA_THREADED_OPTIMIZATIONS_BROKEN]\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::write(dir.join("config").join("sodium-mixins.properties"), "# Sodium's notice\nmixin.features.foo=true").unwrap();
        set_sodium_nvidia_workaround_off(&dir, true).unwrap();
        set_sodium_nvidia_workaround_off(&dir, true).unwrap();
        let written = sodium_config(&dir);
        assert!(written.starts_with("# Sodium's notice\nmixin.features.foo=true\n"));
        assert_eq!(written.matches(SODIUM_WORKAROUND_OFF).count(), 1, "added once");

        // Turning Performance launch off takes back only what it added.
        set_sodium_nvidia_workaround_off(&dir, false).unwrap();
        assert_eq!(sodium_config(&dir), "# Sodium's notice\nmixin.features.foo=true\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_players_own_sodium_setting_is_left_alone() {
        let dir = scratch("own");
        std::fs::write(dir.join("logs").join("latest.log"), "[NVIDIA_THREADED_OPTIMIZATIONS_BROKEN]").unwrap();
        std::fs::create_dir_all(dir.join("config")).unwrap();
        let own = "mixin.workarounds.context_creation=true\n";
        std::fs::write(dir.join("config").join("sodium-mixins.properties"), own).unwrap();
        set_sodium_nvidia_workaround_off(&dir, true).unwrap();
        assert_eq!(sodium_config(&dir), own);
        set_sodium_nvidia_workaround_off(&dir, false).unwrap();
        assert_eq!(sodium_config(&dir), own);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Starts a real modded game in a scratch folder and watches it get to the title screen.
/// Downloads the game (a few minutes). Run with ORBIT_LIVE_JAVA (Java 17+ for the installer),
/// ORBIT_LIVE_LOADER (forge | neoforge | fabric), ORBIT_LIVE_GAME and ORBIT_LIVE_LOADER_VERSION;
/// ORBIT_LIVE_MOD, if set, is a mod jar copied into the instance first, and ORBIT_LIVE_EXPECT a
/// line the game's output must contain:
/// `cargo test --lib live_loader_launch -- --ignored --nocapture`
#[cfg(test)]
mod live_launch_tests {
    use super::*;
    use crate::core::auth::AccountKind;
    use crate::core::instance::LoaderKind;

    #[tokio::test]
    #[ignore]
    async fn live_loader_launch() {
        let env = |key: &str| std::env::var(key).unwrap_or_else(|_| panic!("set {key}"));
        let (java, game, loader_version) = (env("ORBIT_LIVE_JAVA"), env("ORBIT_LIVE_GAME"), env("ORBIT_LIVE_LOADER_VERSION"));
        let loader = match env("ORBIT_LIVE_LOADER").as_str() {
            "neoforge" => LoaderKind::NeoForge,
            "fabric" => LoaderKind::Fabric,
            _ => LoaderKind::Forge,
        };
        let root = std::env::temp_dir().join(format!("orbit-live-launch-{}-{game}", loader.as_str()));
        let paths = AppPaths::new(&root);
        paths.ensure().unwrap();
        let http = reqwest::Client::builder().user_agent("orbit-launcher-test").build().unwrap();
        crate::core::minecraft::loader::install_loader(&http, &paths, &root, loader, &game, &loader_version, std::path::Path::new(&java), crate::core::download::silent())
            .await
            .expect("install the loader");

        let mut instance = Instance::new("live", game.clone(), loader);
        instance.loader_version = Some(loader_version.clone());
        if let Ok(jar) = std::env::var("ORBIT_LIVE_MOD") {
            let mods = instance::game_dir(&paths, &instance).join("mods");
            std::fs::create_dir_all(&mods).unwrap();
            let name = std::path::Path::new(&jar).file_name().expect("a jar file").to_owned();
            std::fs::copy(&jar, mods.join(name)).expect("copy the mod");
        }
        let expect = std::env::var("ORBIT_LIVE_EXPECT").ok();
        let mut expected_seen = expect.is_none();
        // The game's Java: as the launcher picks it (downloading it if needed), unless forced.
        instance.settings.java_path = std::env::var("ORBIT_LIVE_GAME_JAVA").ok();
        let account = Account {
            kind: AccountKind::Microsoft,
            username: "OrbitTest".into(),
            uuid: "00000000000000000000000000000001".into(),
            access_token: "0".into(),
            expires_at: chrono::Utc::now().timestamp() + 3600,
            refresh_token: None,
            skin_url: None,
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let events: GameEventSink = Arc::new(move |event| {
            let _ = tx.send(event);
        });
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let settings = Settings::default();
        let launched = launch(LaunchRequest {
            http: &http,
            paths: &paths,
            instance: &instance,
            account: &account,
            settings: &settings,
            sink: crate::core::download::silent(),
            events,
            dry_run: false,
            stop: Some(stop_rx),
            session: 1,
        })
        .await;
        let launched = launched.expect("start the game");
        println!("started pid {} (log {})", launched.pid, launched.log_file);

        // The title screen's resources are loading once the sound engine starts.
        let mut reached = false;
        let mut last = Vec::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
        let mut stop_tx = Some(stop_tx);
        loop {
            let event = match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(event)) => event,
                _ => break,
            };
            match event {
                GameEvent::Output(output) => {
                    let line = output.line;
                    if line.contains("Exception") || line.contains("Error") || line.contains("FATAL") || line.contains("Sound engine started") {
                        println!("| {}", line.chars().take(300).collect::<String>());
                    }
                    if expect.as_deref().is_some_and(|e| line.contains(e)) {
                        expected_seen = true;
                        println!("| {}", line.chars().take(300).collect::<String>());
                    }
                    last.push(line.clone());
                    if last.len() > 40 {
                        last.remove(0);
                    }
                    if line.contains("Sound engine started") && !reached {
                        reached = true;
                        if let Some(stop) = stop_tx.take() {
                            let _ = stop.send(());
                        }
                    }
                }
                GameEvent::Exit(exit) => {
                    println!("exited with {:?} after {}s", exit.code, exit.play_secs);
                    break;
                }
            }
        }
        if !reached {
            if let Some(stop) = stop_tx.take() {
                let _ = stop.send(());
            }
            println!("--- last lines:");
            for line in &last {
                println!("| {}", line.chars().take(400).collect::<String>());
            }
        }
        assert!(reached, "the game didn't reach the title screen");
        assert!(expected_seen, "the game's output never contained {:?}", expect);
    }
}

#[cfg(test)]
mod orbit_java_tests {
    use super::{required_java, ORBIT_CLIENT_MIN_JAVA};
    use crate::core::instance::LoaderKind;

    fn mods_with(files: &[&str]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orbit-java-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for f in files {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        dir
    }

    #[test]
    fn old_fabric_instance_with_orbit_client_needs_java_17() {
        let mods = mods_with(&["fabric-api-0.42.0+1.16.jar", "orbit-client-1.1.2+1.16.5.jar"]);
        assert_eq!(required_java(8, LoaderKind::Fabric, &mods), ORBIT_CLIENT_MIN_JAVA);
        // 1.17 asks for Java 16, which is still too old for the mod.
        assert_eq!(required_java(16, LoaderKind::Fabric, &mods), ORBIT_CLIENT_MIN_JAVA);
        std::fs::remove_dir_all(mods).ok();
    }

    #[test]
    fn without_the_mod_the_game_decides() {
        let mods = mods_with(&["fabric-api-0.42.0+1.16.jar"]);
        assert_eq!(required_java(8, LoaderKind::Fabric, &mods), 8);
        std::fs::remove_dir_all(mods).ok();
        // No mods folder at all.
        assert_eq!(required_java(8, LoaderKind::Fabric, std::path::Path::new("does/not/exist")), 8);
    }

    #[test]
    fn a_disabled_jar_or_another_loader_changes_nothing() {
        let disabled = mods_with(&["orbit-client-1.1.2+1.16.5.jar.disabled"]);
        assert_eq!(required_java(8, LoaderKind::Fabric, &disabled), 8);
        std::fs::remove_dir_all(disabled).ok();
        // Legacy Forge needs exactly Java 8 (LaunchWrapper): a stray jar must not move it.
        let forge = mods_with(&["orbit-client-1.1.2+1.16.5.jar"]);
        assert_eq!(required_java(8, LoaderKind::Forge, &forge), 8);
        std::fs::remove_dir_all(forge).ok();
    }

    #[test]
    fn newer_games_keep_their_own_java() {
        let mods = mods_with(&["orbit-client-1.1.2+1.21.11.jar"]);
        assert_eq!(required_java(21, LoaderKind::Fabric, &mods), 21);
        assert_eq!(required_java(25, LoaderKind::Fabric, &mods), 25);
        std::fs::remove_dir_all(mods).ok();
    }
}

#[cfg(test)]
mod gc_flag_tests {
    use super::{add_game_gc_flags, add_security_flags};

    #[test]
    fn the_base64_fix_is_only_given_to_java_that_has_the_flag() {
        let mut args = vec![];
        add_security_flags(&mut args, 8);
        assert!(args.is_empty(), "Java 8 would refuse to start");
        for major in [17, 21, 25] {
            let mut args = vec![];
            add_security_flags(&mut args, major);
            add_security_flags(&mut args, major);
            assert_eq!(args, ["-XX:-UseBASE64Intrinsics"]);
        }
    }

    #[test]
    fn game_gc_flags_are_added_once() {
        let mut args = vec!["-Dfile.encoding=UTF-8".to_string()];
        add_game_gc_flags(&mut args);
        add_game_gc_flags(&mut args);
        assert_eq!(args, ["-Dfile.encoding=UTF-8", "-XX:+UseG1GC", "-XX:+ParallelRefProcEnabled", "-XX:+DisableExplicitGC"]);
    }

    #[test]
    fn a_collector_the_player_chose_is_kept() {
        let mut args = vec!["-XX:+UseZGC".to_string()];
        add_game_gc_flags(&mut args);
        assert_eq!(args, ["-XX:+UseZGC"]);
    }
}
