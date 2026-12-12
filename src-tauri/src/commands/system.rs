//! Settings, diagnostics and shell-integration commands.

use serde::Serialize;
use tauri::{AppHandle, State};

use crate::core::config::Settings;
use crate::error::Result;
use crate::state::AppState;

/// Game settings sync: how many settings are shared for 1.13+ and for 1.8-1.12, and which instance they
/// last came from.
#[tauri::command]
pub async fn options_sync_status(state: State<'_, AppState>) -> Result<Vec<crate::core::options_sync::PoolStatus>> {
    Ok(crate::core::options_sync::status(&state.paths))
}

/// Game settings sync: make one instance's settings the shared ones (replacing what was shared for its
/// kind of version). Fails when the instance has no settings yet (never started).
#[tauri::command]
pub async fn options_sync_seed(state: State<'_, AppState>, id: String) -> Result<()> {
    let instance = state.instances.read().await.get(&id)?.clone();
    let game_dir = crate::core::instance::game_dir(&state.paths, &instance);
    match crate::core::options_sync::seed_from(&state.paths, &game_dir, &instance.game_version, &instance.name) {
        Ok(true) => Ok(()),
        Ok(false) => Err(crate::error::LauncherError::msg(format!(
            "{} has no game settings yet. Play it once first, or pick another instance.",
            instance.name
        ))),
        Err(error) => Err(crate::error::LauncherError::msg(format!("Couldn't save the shared settings: {error}"))),
    }
}

/// Game settings sync: forget the shared settings (every instance keeps its own).
#[tauri::command]
pub async fn options_sync_clear(state: State<'_, AppState>) -> Result<()> {
    crate::core::options_sync::clear(&state.paths).map_err(|e| crate::error::LauncherError::msg(format!("Couldn't clear the shared settings: {e}")))
}

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Result<Settings> {
    Ok(state.settings.read().await.clone())
}

#[tauri::command]
pub async fn settings_save(state: State<'_, AppState>, settings: Settings) -> Result<Settings> {
    {
        let mut current = state.settings.write().await;
        *current = settings.clone();
    }
    settings.save(&state.paths)?;
    state.presence.set_enabled(settings.discord_rich_presence);
    Ok(settings)
}

/// Environment + path information shown on the Settings/About screen.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub data_dir: String,
    pub instances_dir: String,
    pub java_dir: String,
    pub cache_dir: String,
    pub modrinth_api_url: String,
    /// Linux: Feral GameMode's `gamemoderun` is installed (Performance launch uses it).
    pub gamemode: bool,
    /// Linux: MangoHud is installed (Settings offers its overlay).
    pub mangohud: bool,
    /// Whether this copy can update itself. False for a Linux package install that only its package
    /// manager can update (deb, rpm, or pacman without polkit): Settings says so instead of offering a check that can never find anything.
    pub self_updating: bool,
    /// The pacman package this build was made for, e.g. `0.6.11-4` (set by packaging/arch/PKGBUILD).
    pub pacman_build: Option<String>,
}

#[tauri::command]
pub async fn app_info(state: State<'_, AppState>) -> Result<AppInfo> {
    Ok(AppInfo {
        name: "Orbit Launcher".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        data_dir: state.paths.root.to_string_lossy().to_string(),
        instances_dir: state.paths.instances_dir().to_string_lossy().to_string(),
        java_dir: state.paths.java_dir().to_string_lossy().to_string(),
        cache_dir: state.paths.cache_dir().to_string_lossy().to_string(),
        modrinth_api_url: state.modrinth_base().await,
        gamemode: cfg!(target_os = "linux") && crate::core::linux_launch::find_on_path("gamemoderun").is_some(),
        mangohud: cfg!(target_os = "linux") && crate::core::linux_launch::find_on_path("mangohud").is_some(),
        self_updating: crate::commands::updater::self_updating(),
        pacman_build: crate::commands::pacman_update::this_build().map(str::to_string),
    })
}

/// Show a file or folder in the OS file manager (Explorer / Finder / xdg-open): a
/// folder is opened, a file is selected in its folder, never opened, since opening
/// would run an `.exe`, `.bat` or `.lnk`. Only the launcher's data folder and the
/// instances' game folders (which may be set elsewhere) can be shown.
#[tauri::command]
pub async fn system_reveal(app: AppHandle, state: State<'_, AppState>, path: String) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    let target = std::path::PathBuf::from(&path);
    let mut roots = vec![state.paths.root.clone()];
    roots.extend(
        state
            .instances
            .read()
            .await
            .instances
            .iter()
            .map(|instance| crate::core::instance::game_dir(&state.paths, instance)),
    );
    // Canonical comparison: a symlink or junction inside a root can't lead outside it.
    if !roots
        .iter()
        .any(|root| crate::core::path_security::canonical_path_is_within(root, &target))
    {
        return Err(crate::error::LauncherError::msg(
            "Only the launcher's own folders can be opened.",
        ));
    }
    let opener = app.opener();
    let shown = if target.is_dir() {
        opener.open_path(path, None::<&str>)
    } else {
        opener.reveal_item_in_dir(&target)
    };
    shown.map_err(|e| crate::error::LauncherError::msg(e.to_string()))?;
    Ok(())
}

/// Open an arbitrary URL in the user's browser.
#[tauri::command]
pub async fn system_open_url(app: AppHandle, url: String) -> Result<()> {
    use tauri_plugin_opener::OpenerExt;
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(crate::error::LauncherError::msg("Only http:// and https:// URLs are allowed."));
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| crate::error::LauncherError::msg(e.to_string()))?;
    Ok(())
}

/// Free disk space for the drive that holds the launcher data, in bytes.
#[tauri::command]
pub async fn system_free_space(state: State<'_, AppState>) -> Result<Option<u64>> {
    // `fs2`-style statvfs isn't worth a dependency here: report `None` and let
    // the UI hide the widget on platforms we can't measure cheaply.
    let _ = state;
    Ok(None)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LogReport {
    /// Where the zip was saved.
    pub path: String,
    /// The files inside it.
    pub files: Vec<String>,
}

/// "Get logs": zip the launcher's logs (and an instance's game logs and crash reports) with
/// tokens removed, save it in Downloads, and show it in Explorer, ready to drag into Discord.
#[tauri::command]
pub async fn report_collect(app: AppHandle, state: State<'_, AppState>, id: Option<String>) -> Result<LogReport> {
    use tauri_plugin_opener::OpenerExt;
    let instance = match id.as_deref() {
        Some(id) => Some(state.instances.read().await.get(id)?.clone()),
        None => None,
    };
    let beta_tester = state.settings.read().await.beta_tester;
    let label = instance
        .as_ref()
        .map(|i| crate::core::instance::folder_name(&i.name))
        .unwrap_or_else(|| "launcher".into());
    let name = format!("Orbit logs {label} {}.zip", chrono::Local::now().format("%Y-%m-%d %H-%M-%S"));
    let folder = dirs::download_dir()
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| state.paths.root.join("reports"));
    let target = folder.join(name);
    let paths = state.paths.clone();
    let path = target.clone();
    let files = tauri::async_runtime::spawn_blocking(move || {
        let input = crate::core::report::ReportInput {
            launcher_version: env!("CARGO_PKG_VERSION"),
            beta_tester,
            instance: instance.as_ref(),
        };
        crate::core::report::build(&paths, &input, &path)
    })
    .await
    .map_err(|e| crate::error::LauncherError::msg(e.to_string()))??;
    log::info!("report: saved {} ({} files)", target.display(), files.len());
    // Only this file, which the launcher just made, so the usual folder check isn't needed.
    if let Err(error) = app.opener().reveal_item_in_dir(&target) {
        log::warn!("report: couldn't show it in the file manager: {error}");
    }
    Ok(LogReport { path: target.to_string_lossy().to_string(), files })
}
