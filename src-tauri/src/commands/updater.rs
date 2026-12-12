//! Launcher self-update, with a beta channel.
//!
//! Stable releases come from the Orbit-Launcher repo, beta builds from Orbit-Launcher-BETA. Both
//! are signed with the same key (`plugins.updater.pubkey` in tauri.conf.json), so a beta build
//! is checked exactly like a stable one. A beta tester gets whichever of the two is newer, so a
//! stable release that overtakes the beta still reaches them; someone who leaves the beta while
//! on a beta build (`0.6.11-beta.1`) is offered the current stable release even though its
//! version number is lower.

use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::commands::pacman_update;
use crate::error::{LauncherError, Result};
use crate::state::AppState;

pub const STABLE_FEED: &str = "https://github.com/MineArcadeStudio/Orbit-Launcher/releases/latest/download/latest.json";
pub const BETA_FEED: &str = "https://github.com/MineArcadeStudio/Orbit-Launcher-BETA/releases/latest/download/latest.json";

/// The update found by the last check, waiting for `updater_install`.
static PENDING: Mutex<Option<Update>> = Mutex::new(None);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub version: String,
    pub current_version: String,
    pub notes: Option<String>,
    /// From the beta repo.
    pub beta: bool,
    /// Older than this build: going back to stable after the beta.
    pub downgrade: bool,
}

fn fail(error: impl std::fmt::Display) -> LauncherError {
    LauncherError::msg(error.to_string())
}

fn parse(version: &str) -> Option<semver::Version> {
    semver::Version::parse(version.trim_start_matches('v')).ok()
}

/// Whether this build is a beta (its version has a pre-release part, like `0.6.11-beta.1`).
pub fn is_beta_build(version: &str) -> bool {
    parse(version).is_some_and(|v| !v.pre.is_empty())
}

async fn check_feed(app: &AppHandle, feed: &str, any_other_version: bool) -> Result<Option<Update>> {
    let url = feed.parse().map_err(fail)?;
    app.updater_builder()
        .endpoints(vec![url])
        .map_err(fail)?
        .version_comparator(move |current, remote| {
            if any_other_version { remote.version != current } else { remote.version > current }
        })
        .build()
        .map_err(fail)?
        .check()
        .await
        .or_else(|error| match error {
            // A release is being published: its update file is up but doesn't list this platform
            // yet (the builds for each platform finish one by one). Nothing to install yet.
            tauri_plugin_updater::Error::TargetsNotFound(_) | tauri_plugin_updater::Error::TargetNotFound(_) => {
                log::info!("updater: {feed} has no build for this platform yet");
                Ok(None)
            }
            error => Err(fail(error)),
        })
}

/// Of two possible updates, the newer one (a failed check counts as nothing found, unless
/// both failed).
fn newest(a: Result<Option<Update>>, b: Result<Option<Update>>) -> Result<Option<Update>> {
    match (a, b) {
        (Err(error), Err(_)) => Err(error),
        (Ok(found), Err(error)) | (Err(error), Ok(found)) => {
            log::warn!("updater: one feed failed: {error}");
            Ok(found)
        }
        (Ok(a), Ok(b)) => Ok(match (a, b) {
            (Some(a), Some(b)) => {
                if parse(&b.version) > parse(&a.version) { Some(b) } else { Some(a) }
            }
            (a, b) => a.or(b),
        }),
    }
}

/// Whether this copy of the launcher can replace itself. On Linux the AppImage can, and so can a
/// pacman package (through pacman, see [`pacman_update`]). Other distro packages (deb, rpm) live in
/// /usr, belong to their package manager and are updated through it, so the launcher doesn't offer
/// updates it could never install.
pub fn self_updating() -> bool {
    !cfg!(target_os = "linux") || std::env::var_os("APPIMAGE").is_some() || pacman_update::available()
}

/// This copy is updated as a pacman package, not by the updater plugin.
fn through_pacman() -> bool {
    std::env::var_os("APPIMAGE").is_none() && pacman_update::available()
}

#[tauri::command]
pub async fn updater_check(app: AppHandle, state: State<'_, AppState>) -> Result<Option<UpdateInfo>> {
    if !self_updating() {
        return Ok(None);
    }
    if through_pacman() {
        let found = pacman_update::check(&state.http).await?;
        return Ok(found.map(|package| UpdateInfo {
            version: package.build,
            current_version: pacman_update::this_build().unwrap_or_default().to_string(),
            notes: package.notes,
            beta: false,
            downgrade: false,
        }));
    }
    let beta_tester = state.settings.read().await.beta_tester;
    let current = app.package_info().version.to_string();
    let found = if beta_tester {
        newest(check_feed(&app, STABLE_FEED, false).await, check_feed(&app, BETA_FEED, false).await)?
    } else {
        // Leaving the beta: the stable release is the way back, newer or not.
        check_feed(&app, STABLE_FEED, is_beta_build(&current)).await?
    };
    let info = found.as_ref().map(|update| UpdateInfo {
        version: update.version.clone(),
        current_version: update.current_version.clone(),
        notes: update.body.clone(),
        beta: is_beta_build(&update.version),
        downgrade: parse(&update.version) < parse(&update.current_version),
    });
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = found;
    Ok(info)
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    downloaded: u64,
    total: Option<u64>,
}

/// Download the update the last check found (progress goes out as `updater://progress` events; the
/// plugin checks the signature), then install it.
///
/// Installed builds from 0.6.11-beta.3 on have Orbit Setup (`orbit-setup.exe`) next to the launcher:
/// the update is handed to a copy of it in a temporary folder, which shows the animated update
/// window, runs the installer silently once the launcher has quit and opens the launcher again.
/// Returns `"handoff"` then, and the launcher quits a moment later (after its own leaving animation).
/// Without Orbit Setup (dev builds) the plugin's own installer window does it, as before.
#[tauri::command]
pub async fn updater_install(app: AppHandle, state: State<'_, AppState>) -> Result<&'static str> {
    if through_pacman() {
        let events = app.clone();
        let folder = state.paths.cache_dir().join("updates");
        pacman_update::install(&state.http, &folder, move |downloaded, total| {
            let _ = events.emit("updater://progress", Progress { downloaded, total });
        })
        .await?;
        return Ok("installed");
    }
    let update = PENDING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .ok_or_else(|| LauncherError::msg("Check for updates first."))?;
    let mut downloaded = 0u64;
    let events = app.clone();
    let bytes = update
        .download(
            move |chunk, total| {
                downloaded += chunk as u64;
                let _ = events.emit("updater://progress", Progress { downloaded, total });
            },
            || {},
        )
        .await
        .map_err(fail)?;

    #[cfg(windows)]
    match hand_off(&update, &bytes) {
        Ok(true) => {
            let quitting = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(1400)).await;
                quitting.exit(0);
            });
            return Ok("handoff");
        }
        Ok(false) => {}
        Err(error) => log::warn!("updater: couldn't hand the update to Orbit Setup, using the plain installer: {error}"),
    }

    update.install(bytes).map_err(fail)?;
    Ok("installed")
}

/// Start Orbit Setup on the downloaded installer. `Ok(false)` when this build has no Orbit Setup.
#[cfg(windows)]
fn hand_off(update: &Update, bytes: &[u8]) -> std::io::Result<bool> {
    let exe = std::env::current_exe()?;
    let Some(setup) = exe.parent().map(|dir| dir.join("orbit-setup.exe")).filter(|p| p.exists()) else {
        return Ok(false);
    };
    // A zipped installer (older bundler settings) is left to the plugin, which unzips it.
    if bytes.starts_with(b"PK") {
        return Ok(false);
    }
    let dir = std::env::temp_dir().join(format!("orbit-update-{}", update.version));
    std::fs::create_dir_all(&dir)?;
    let installer_path = dir.join(format!("Orbit Launcher {} installer.exe", update.version));
    std::fs::write(&installer_path, bytes)?;
    // Run Orbit Setup from the temporary folder: the installer replaces the one next to the launcher.
    let setup_copy = dir.join("orbit-setup.exe");
    std::fs::copy(&setup, &setup_copy)?;
    std::process::Command::new(&setup_copy)
        .arg("--update")
        .arg(&installer_path)
        .args(["--from", &update.current_version, "--to", &update.version])
        .args(["--wait-pid", &std::process::id().to_string()])
        .current_dir(&dir)
        .spawn()?;
    log::info!("updater: handed {} to Orbit Setup", update.version);
    Ok(true)
}

/// Restart into the installed update.
#[tauri::command]
pub fn app_relaunch(app: AppHandle) {
    app.restart();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beta_builds_are_told_apart() {
        assert!(is_beta_build("0.6.11-beta.1"));
        assert!(is_beta_build("v1.1.12-beta.2"));
        assert!(!is_beta_build("0.6.10"));
        assert!(!is_beta_build("nonsense"));
        // A stable release of the same number is newer than its betas.
        assert!(parse("0.6.11") > parse("0.6.11-beta.3"));
        assert!(parse("0.6.11-beta.10") > parse("0.6.11-beta.9"));
    }
}
