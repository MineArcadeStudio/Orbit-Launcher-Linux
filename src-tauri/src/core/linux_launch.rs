//! How the game is started on Linux (and other unix desktops): graphics card offload for "Use the fast
//! graphics card", Feral GameMode for "Performance launch", MangoHud and a wrapper command of the
//! player's own (`gamemoderun`, `prime-run`, `obs-gamecapture`, `firejail`, ...), and Java flags that
//! help there.
//!
//! Nothing here runs on Windows; the functions are plain enough to test anywhere.

use std::path::{Path, PathBuf};

// ---- Graphics card offload (PRIME) -------------------------------------------------------------

/// PCI vendor ids as `/sys/class/drm/card*/device/vendor` writes them.
const VENDOR_NVIDIA: &str = "0x10de";

/// A graphics card the kernel's DRM drivers know about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpu {
    /// PCI vendor id, e.g. `0x10de`.
    pub vendor: String,
    /// The card the firmware started the display on (`boot_vga`): on a hybrid laptop, the integrated one.
    pub boot_vga: bool,
}

/// Every graphics card in `/sys/class/drm` (`card0`, `card1`, ...; connector entries like `card0-DP-1`
/// are skipped). Empty when sysfs isn't there.
pub fn detect_gpus() -> Vec<Gpu> {
    detect_gpus_in(Path::new("/sys/class/drm"))
}

fn detect_gpus_in(drm: &Path) -> Vec<Gpu> {
    let Ok(entries) = std::fs::read_dir(drm) else {
        return Vec::new();
    };
    let mut gpus: Vec<(String, Gpu)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let number = name.strip_prefix("card")?;
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let device = entry.path().join("device");
            let vendor = std::fs::read_to_string(device.join("vendor")).ok()?.trim().to_ascii_lowercase();
            let boot_vga = std::fs::read_to_string(device.join("boot_vga")).is_ok_and(|v| v.trim() == "1");
            Some((name, Gpu { vendor, boot_vga }))
        })
        .collect();
    gpus.sort_by(|a, b| a.0.cmp(&b.0));
    gpus.into_iter().map(|(_, gpu)| gpu).collect()
}

/// Whether NVIDIA's proprietary kernel driver is loaded (nouveau doesn't create this).
pub fn nvidia_driver_loaded() -> bool {
    Path::new("/proc/driver/nvidia/version").exists()
}

/// The environment that runs an OpenGL game on the second, more powerful graphics card of a hybrid
/// machine (PRIME render offload). Empty with one card, so desktops and single-GPU laptops are untouched.
///
/// - An NVIDIA card that isn't driving the display, with NVIDIA's driver: NVIDIA's offload variables
///   (what `prime-run` and `switcherooctl` set).
/// - Otherwise (AMD or Intel dGPU, or NVIDIA on nouveau): `DRI_PRIME=1`, Mesa's offload switch.
pub fn offload_env(gpus: &[Gpu], nvidia_driver: bool) -> Vec<(&'static str, &'static str)> {
    if gpus.len() < 2 {
        return Vec::new();
    }
    let offload_nvidia = nvidia_driver && gpus.iter().any(|gpu| gpu.vendor == VENDOR_NVIDIA && !gpu.boot_vga);
    if offload_nvidia {
        vec![
            ("__NV_PRIME_RENDER_OFFLOAD", "1"),
            ("__GLX_VENDOR_LIBRARY_NAME", "nvidia"),
            ("__VK_LAYER_NV_optimus", "NVIDIA_only"),
        ]
    } else {
        vec![("DRI_PRIME", "1")]
    }
}

// ---- Wrapper commands --------------------------------------------------------------------------

/// A program on `PATH`, like `which`.
pub fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(program)).find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Split a command line the way a shell would split words: spaces separate, `'single'` and
/// `"double"` quotes keep spaces, and a backslash escapes the next character (outside single
/// quotes). No variables, globs or pipes: the words are run directly, never through a shell.
pub fn split_command(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("A ' quote isn't closed.".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err("A \" quote isn't closed.".into()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("A \" quote isn't closed.".into()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(c) = chars.next() {
                    word.push(c);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Ok(words)
}

/// What to put in front of `java`: the player's wrapper (the instance's, else the global one), then
/// `gamemoderun` for Performance launch and `mangohud` for the overlay, each only when installed.
/// `find` is [`find_on_path`] (a parameter for the tests).
pub fn wrapper_prefix(
    global_wrapper: &str,
    instance_wrapper: Option<&str>,
    gamemode: bool,
    mangohud: bool,
    find: impl Fn(&str) -> Option<PathBuf>,
) -> Result<Vec<String>, String> {
    let chosen = instance_wrapper.map(str::trim).filter(|w| !w.is_empty()).unwrap_or(global_wrapper.trim());
    let mut prefix = split_command(chosen).map_err(|e| format!("The launch wrapper command can't be read: {e}"))?;
    let has = |prefix: &[String], name: &str| {
        prefix.iter().any(|word| Path::new(word).file_name().is_some_and(|f| f == name))
    };
    if gamemode && !has(&prefix, "gamemoderun") {
        if let Some(path) = find("gamemoderun") {
            prefix.push(path.to_string_lossy().into_owned());
        }
    }
    if mangohud && !has(&prefix, "mangohud") {
        if let Some(path) = find("mangohud") {
            prefix.push(path.to_string_lossy().into_owned());
        }
    }
    Ok(prefix)
}

// ---- Java flags --------------------------------------------------------------------------------

/// Java flags that help on Linux, added unless the player set them already.
///
/// `-XX:+PerfDisableSharedMem`: Java keeps performance counters in a memory-mapped file under
/// `/tmp/hsperfdata_<user>`, and writing it back can stall the game for a moment when `/tmp` is on a
/// busy disk (or the page cache is being flushed). Turning it off only hides the game from `jps`/`jstat`.
/// The garbage collector and the rest are left to the existing settings.
pub fn add_linux_java_flags(jvm_args: &mut Vec<String>) {
    if !jvm_args.iter().any(|arg| arg.contains("PerfDisableSharedMem")) {
        jvm_args.push("-XX:+PerfDisableSharedMem".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(vendor: &str, boot_vga: bool) -> Gpu {
        Gpu { vendor: vendor.into(), boot_vga }
    }

    #[test]
    fn one_card_is_left_alone() {
        assert!(offload_env(&[gpu("0x10de", true)], true).is_empty());
        assert!(offload_env(&[gpu("0x8086", true)], false).is_empty());
        assert!(offload_env(&[], false).is_empty());
    }

    #[test]
    fn intel_plus_nvidia_uses_nvidia_offload() {
        let env = offload_env(&[gpu("0x8086", true), gpu("0x10de", false)], true);
        assert!(env.contains(&("__NV_PRIME_RENDER_OFFLOAD", "1")));
        assert!(env.contains(&("__GLX_VENDOR_LIBRARY_NAME", "nvidia")));
        assert!(!env.iter().any(|(k, _)| *k == "DRI_PRIME"));
    }

    #[test]
    fn mesa_hybrids_and_nouveau_use_dri_prime() {
        assert_eq!(offload_env(&[gpu("0x8086", true), gpu("0x1002", false)], false), vec![("DRI_PRIME", "1")]);
        // NVIDIA card but no proprietary driver: nouveau is Mesa.
        assert_eq!(offload_env(&[gpu("0x8086", true), gpu("0x10de", false)], false), vec![("DRI_PRIME", "1")]);
    }

    #[test]
    fn reads_cards_but_not_connectors_from_sysfs() {
        let drm = std::env::temp_dir().join(format!("orbit-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&drm);
        for (card, vendor, boot) in [("card0", "0x8086\n", "1\n"), ("card1", "0x10DE\n", "0\n")] {
            std::fs::create_dir_all(drm.join(card).join("device")).unwrap();
            std::fs::write(drm.join(card).join("device/vendor"), vendor).unwrap();
            std::fs::write(drm.join(card).join("device/boot_vga"), boot).unwrap();
        }
        std::fs::create_dir_all(drm.join("card0-eDP-1/device")).unwrap();
        std::fs::write(drm.join("card0-eDP-1/device/vendor"), "0x8086").unwrap();
        assert_eq!(detect_gpus_in(&drm), vec![gpu("0x8086", true), gpu("0x10de", false)]);
        let _ = std::fs::remove_dir_all(&drm);
    }

    #[test]
    fn splits_like_a_shell() {
        assert_eq!(split_command("  prime-run   mangohud ").unwrap(), vec!["prime-run", "mangohud"]);
        assert_eq!(
            split_command(r#"env "A B=1" 'C D' E\ F"#).unwrap(),
            vec!["env", "A B=1", "C D", "E F"]
        );
        assert_eq!(split_command(r#""a\"b" ''"#).unwrap(), vec!["a\"b", ""]);
        assert!(split_command("'open").is_err());
        assert!(split_command("\"open").is_err());
        assert!(split_command("").unwrap().is_empty());
    }

    #[test]
    fn wrapper_order_and_fallbacks() {
        let found = |name: &str| Some(PathBuf::from(format!("/usr/bin/{name}")));
        let none = |_: &str| None;
        // The instance's wrapper replaces the global one; tools follow it.
        assert_eq!(
            wrapper_prefix("prime-run", Some("obs-gamecapture"), true, true, found).unwrap(),
            vec!["obs-gamecapture", "/usr/bin/gamemoderun", "/usr/bin/mangohud"]
        );
        // A blank instance wrapper uses the global one.
        assert_eq!(wrapper_prefix("prime-run", Some("  "), false, false, found).unwrap(), vec!["prime-run"]);
        // Tools that aren't installed are skipped, and never added twice.
        assert!(wrapper_prefix("", None, true, true, none).unwrap().is_empty());
        assert_eq!(
            wrapper_prefix("/usr/bin/gamemoderun", None, true, false, found).unwrap(),
            vec!["/usr/bin/gamemoderun"]
        );
        assert!(wrapper_prefix("'broken", None, false, false, found).is_err());
    }

    #[test]
    fn java_flag_added_once() {
        let mut args = vec![];
        add_linux_java_flags(&mut args);
        add_linux_java_flags(&mut args);
        assert_eq!(args, vec!["-XX:+PerfDisableSharedMem"]);
        let mut own = vec!["-XX:-PerfDisableSharedMem".to_string()];
        add_linux_java_flags(&mut own);
        assert_eq!(own, vec!["-XX:-PerfDisableSharedMem"]);
    }
}
