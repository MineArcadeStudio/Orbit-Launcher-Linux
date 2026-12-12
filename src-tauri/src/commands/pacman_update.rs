//! Updating a pacman install (Arch, CachyOS, ...) from inside the launcher.
//!
//! The package is published on the releases of `Orbit-Launcher-Linux`, one release per package
//! build with the tag `linux-<version>-<release>` (`linux-0.6.11-4`) and the `.pkg.tar.zst` attached.
//! The newest one that is newer than this build (which knows its own package from
//! `ORBIT_PACMAN_BUILD`, set by packaging/arch/PKGBUILD) is downloaded, checked against the SHA-256
//! GitHub publishes for it, and installed with `pkexec pacman -U`: the files belong to root, so the
//! system's own password prompt asks before anything is replaced.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::core::download::get_json;
use crate::core::linux_launch::find_on_path;
use crate::core::path_security::is_safe_filename;
use crate::error::{LauncherError, Result};

const RELEASES: &str = "https://api.github.com/repos/MineArcadeStudio/Orbit-Launcher-Linux/releases?per_page=30";
/// Packages are only ever taken from this repo's own release downloads.
const DOWNLOADS: &str = "https://github.com/MineArcadeStudio/Orbit-Launcher-Linux/releases/download/";

/// The package the last check found, waiting to be installed.
static PENDING: Mutex<Option<Package>> = Mutex::new(None);

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
    /// `sha256:<hex>`.
    #[serde(default)]
    digest: Option<String>,
}

/// A package build that can be installed over this one.
#[derive(Debug, Clone)]
pub struct Package {
    /// `0.6.11-5`.
    pub build: String,
    pub notes: Option<String>,
    name: String,
    url: String,
    pub size: u64,
    sha256: String,
}

/// The pacman package this launcher was built as (`0.6.11-4`), if it was built as one.
pub fn this_build() -> Option<&'static str> {
    option_env!("ORBIT_PACMAN_BUILD")
}

/// Whether this copy can update itself through pacman: it is a pacman package, and the tools that
/// install one with the user's permission are there.
pub fn available() -> bool {
    cfg!(target_os = "linux") && this_build().is_some() && find_on_path("pkexec").is_some() && find_on_path("pacman").is_some()
}

/// A package build as something to compare: the version, then the package release.
/// `0.6.12_beta.1-2` is how pacman writes version `0.6.12-beta.1`, release 2.
fn build_order(build: &str) -> Option<(semver::Version, u64)> {
    let (version, release) = build.rsplit_once('-')?;
    Some((semver::Version::parse(&version.replace('_', "-")).ok()?, release.parse().ok()?))
}

/// The newest package among `releases` that is newer than `current` and can be verified.
fn pick(releases: Vec<Release>, current: &str) -> Option<Package> {
    let installed = build_order(current)?;
    releases
        .into_iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            let build = release.tag_name.strip_prefix("linux-")?.to_string();
            let order = build_order(&build)?;
            let asset = release.assets.into_iter().find(|a| {
                a.name.ends_with("-x86_64.pkg.tar.zst") && is_safe_filename(&a.name) && a.browser_download_url.starts_with(DOWNLOADS)
            })?;
            // No published checksum, no update: the file is installed as root.
            let sha256 = asset.digest.as_deref()?.strip_prefix("sha256:")?.to_ascii_lowercase();
            (order > installed).then_some((order, Package { build, notes: release.body, name: asset.name, url: asset.browser_download_url, size: asset.size, sha256 }))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, package)| package)
}

/// Look for a newer package. Remembers it for [`install`].
pub async fn check(http: &reqwest::Client) -> Result<Option<Package>> {
    let Some(current) = this_build() else { return Ok(None) };
    if !cfg!(target_arch = "x86_64") {
        return Ok(None);
    }
    let found = pick(get_json::<Vec<Release>>(http, RELEASES).await?, current);
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = found.clone();
    Ok(found)
}

/// Download the package the last check found into `folder` (progress as downloaded and total
/// bytes), verify it and install it with pacman, after the system's password prompt.
pub async fn install(http: &reqwest::Client, folder: &Path, mut progress: impl FnMut(u64, Option<u64>)) -> Result<()> {
    let package = PENDING
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .ok_or_else(|| LauncherError::msg("Check for updates first."))?;
    let file = download(http, &package, folder, &mut progress).await?;
    let outcome = run_pacman(&file).await;
    let _ = std::fs::remove_file(&file);
    outcome?;
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = None;
    log::info!("updater: pacman installed orbit-launcher {}", package.build);
    Ok(())
}

async fn download(http: &reqwest::Client, package: &Package, folder: &Path, progress: &mut impl FnMut(u64, Option<u64>)) -> Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let file = folder.join(&package.name);
    let mut response = http.get(&package.url).header("User-Agent", crate::USER_AGENT).send().await?;
    if !response.status().is_success() {
        return Err(LauncherError::msg(format!("The package download failed with status {}.", response.status())));
    }
    let mut out = std::fs::File::create(&file)?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    while let Some(chunk) = response.chunk().await? {
        std::io::Write::write_all(&mut out, &chunk)?;
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        progress(downloaded, Some(package.size));
    }
    drop(out);
    if format!("{:x}", hasher.finalize()) != package.sha256 {
        let _ = std::fs::remove_file(&file);
        return Err(LauncherError::msg("The downloaded package doesn't match its checksum. Try again."));
    }
    Ok(file)
}

/// `pkexec pacman -U <file>`: polkit shows the desktop's password prompt, then pacman replaces the
/// installed package. pkexec's own exit codes say when nobody approved it.
async fn run_pacman(file: &Path) -> Result<()> {
    let pkexec = find_on_path("pkexec").ok_or_else(|| LauncherError::msg("pkexec (polkit) isn't installed, so the update can't ask for permission. Install the package with sudo pacman -U instead."))?;
    let pacman = find_on_path("pacman").ok_or_else(|| LauncherError::msg("pacman wasn't found."))?;
    let output = tokio::process::Command::new(pkexec).arg(pacman).args(["-U", "--noconfirm", "--"]).arg(file).output().await?;
    match output.status.code() {
        Some(0) => Ok(()),
        Some(126) => Err(LauncherError::msg("The update wasn't installed: the password prompt was closed.")),
        Some(127) => Err(LauncherError::msg("The update wasn't installed: this account isn't allowed to install packages, or no password prompt could be shown.")),
        _ => {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("no details").trim().to_string();
            Err(LauncherError::msg(format!("pacman couldn't install the update: {detail}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, file: &str, digest: Option<&str>) -> Release {
        Release {
            tag_name: tag.into(),
            body: Some("notes".into()),
            draft: false,
            assets: vec![Asset { name: file.into(), browser_download_url: format!("{DOWNLOADS}{tag}/{file}"), size: 9, digest: digest.map(str::to_string) }],
        }
    }

    fn package(n: &str) -> Release {
        release(&format!("linux-{n}"), &format!("orbit-launcher-{n}-x86_64.pkg.tar.zst"), Some("sha256:ABCDEF"))
    }

    #[test]
    fn builds_are_ordered_by_version_then_release() {
        assert!(build_order("0.6.11-10") > build_order("0.6.11-9"));
        assert!(build_order("0.6.12-1") > build_order("0.6.11-9"));
        assert!(build_order("0.6.12-1") > build_order("0.6.12_beta.3-4"));
        assert!(build_order("nonsense").is_none());
    }

    #[test]
    fn picks_the_newest_newer_package() {
        let found = pick(vec![package("0.6.11-4"), package("0.6.11-6"), package("0.6.11-5")], "0.6.11-4").expect("an update");
        assert_eq!(found.build, "0.6.11-6");
        assert_eq!(found.name, "orbit-launcher-0.6.11-6-x86_64.pkg.tar.zst");
        assert_eq!(found.sha256, "abcdef");
        assert!(pick(vec![package("0.6.11-4"), package("0.6.11-3")], "0.6.11-4").is_none(), "nothing newer");
    }

    #[test]
    fn leaves_out_what_it_cannot_trust() {
        // No checksum, another kind of release, a draft, a file from somewhere else.
        let mut elsewhere = package("0.6.11-9");
        elsewhere.assets[0].browser_download_url = "https://example.invalid/orbit-launcher-0.6.11-9-x86_64.pkg.tar.zst".into();
        let mut draft = package("0.6.11-8");
        draft.draft = true;
        let releases = vec![
            release("linux-0.6.11-7", "orbit-launcher-0.6.11-7-x86_64.pkg.tar.zst", None),
            release("v0.6.12", "Orbit.Launcher_0.6.12_amd64.AppImage", Some("sha256:aa")),
            draft,
            elsewhere,
            package("0.6.11-5"),
        ];
        assert_eq!(pick(releases, "0.6.11-4").map(|p| p.build).as_deref(), Some("0.6.11-5"));
    }

    #[tokio::test]
    #[ignore = "network"]
    async fn the_live_releases_have_a_package() {
        let http = reqwest::Client::new();
        let releases: Vec<Release> = get_json(&http, RELEASES).await.expect("the releases");
        let found = pick(releases, "0.6.11-1").expect("a package newer than the first one");
        assert!(found.url.starts_with(DOWNLOADS) && found.sha256.len() == 64);
    }
}
