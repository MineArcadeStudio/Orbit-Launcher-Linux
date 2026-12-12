// Which desktop the launcher runs on, from the webview's user agent: WebView2 on Windows says
// "Windows NT", WKWebView on macOS "Macintosh", WebKitGTK on Linux "X11; Linux".
const agent = navigator.userAgent || '';

export const isWindows = /Windows/i.test(agent);
export const isMac = !isWindows && /Mac/i.test(navigator.platform || agent);
export const isLinux = !isWindows && !isMac && /Linux|X11|BSD/i.test(agent);

// For CSS that only applies on one desktop (css/linux.css): <html data-platform="linux">.
document.documentElement.dataset.platform = isWindows ? 'windows' : isMac ? 'mac' : isLinux ? 'linux' : 'other';
