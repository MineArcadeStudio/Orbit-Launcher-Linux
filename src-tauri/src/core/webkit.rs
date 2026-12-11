//! WebKitGTK workarounds, applied before the window (and any thread) exists.
//!
//! On Linux the launcher's UI runs in WebKitGTK. With NVIDIA's proprietary driver, WebKitGTK's
//! DMA-BUF renderer (the default since WebKitGTK 2.42) often leaves the window blank or white, or
//! kills it with "Error 71 (Protocol error) dispatching to Wayland display". Turning that renderer
//! off is the standard fix (Tauri, GNOME Web and other WebKitGTK apps do the same) and costs little:
//! WebKit falls back to its older shared-memory path.
//!
//! `WEBKIT_DISABLE_COMPOSITING_MODE` is deliberately not set: it can turn off WebGL, which the skin
//! viewer needs.
//!
//! The user always wins: a `WEBKIT_DISABLE_DMABUF_RENDERER` already in the environment is left as
//! it is, and `ORBIT_WEBKIT_WORKAROUNDS=0` turns this off entirely.

/// Where the NVIDIA proprietary kernel module reports itself once loaded.
#[cfg(target_os = "linux")]
const NVIDIA_PROC: &str = "/proc/driver/nvidia/version";

/// Apply the workarounds to this process's environment. Call first thing in `run()`, while the
/// launcher is still single-threaded. Returns what was set, for the log.
pub fn apply() -> Vec<&'static str> {
    #[cfg(target_os = "linux")]
    {
        let nvidia = std::path::Path::new(NVIDIA_PROC).exists();
        let user = std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER").ok();
        let opt_out = std::env::var("ORBIT_WEBKIT_WORKAROUNDS").ok();
        if disable_dmabuf(nvidia, user.as_deref(), opt_out.as_deref()) {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            return vec!["WEBKIT_DISABLE_DMABUF_RENDERER=1 (NVIDIA driver)"];
        }
    }
    Vec::new()
}

/// Whether to turn off WebKitGTK's DMA-BUF renderer.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn disable_dmabuf(nvidia_driver: bool, user_value: Option<&str>, opt_out: Option<&str>) -> bool {
    let opted_out = matches!(opt_out.map(str::trim), Some("0" | "false" | "off" | "no"));
    nvidia_driver && user_value.is_none() && !opted_out
}

#[cfg(test)]
mod tests {
    use super::disable_dmabuf;

    #[test]
    fn only_on_nvidia() {
        assert!(disable_dmabuf(true, None, None));
        assert!(!disable_dmabuf(false, None, None), "Mesa and others keep the faster renderer");
    }

    #[test]
    fn the_user_always_wins() {
        assert!(!disable_dmabuf(true, Some("0"), None), "an explicit value is left alone");
        assert!(!disable_dmabuf(true, Some("1"), None));
        assert!(!disable_dmabuf(true, None, Some("0")));
        assert!(!disable_dmabuf(true, None, Some("off")));
        assert!(disable_dmabuf(true, None, Some("1")));
    }
}
