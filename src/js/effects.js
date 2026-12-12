// Glass effects setting (Settings > Appearance): 'on' or 'off', kept on this computer like the accent
// colour. Frosted glass blurs the landscape behind every panel, card, menu and dialog. WebView2 on
// Windows and WKWebView on macOS draw that on the GPU; WebKitGTK on Linux often can't (or the NVIDIA
// workaround turns that path off), so it starts off there and scrolling stays smooth. While off,
// <html data-reduce-effects> swaps the blur for solid panels (css/effects.css).
import { isLinux } from './platform.js';

const EFFECTS_KEY = 'orbit.effects';
const listeners = new Set();

export function effectsPreference() {
  try {
    const value = localStorage.getItem(EFFECTS_KEY);
    if (value === 'on' || value === 'off') return value;
  } catch {
    // Storage unavailable: the default.
  }
  return isLinux ? 'off' : 'on';
}

/** Apply the setting (saving `preference` first when given). */
export function applyEffects(preference) {
  if (preference) {
    try {
      localStorage.setItem(EFFECTS_KEY, preference);
    } catch {
      // Not saved; still applied for now.
    }
  }
  const reduced = effectsPreference() === 'off';
  document.documentElement.toggleAttribute('data-reduce-effects', reduced);
  listeners.forEach((fn) => fn(reduced));
}

export function onEffectsChange(fn) {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

applyEffects();
