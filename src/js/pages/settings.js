// Settings, laid out and behaving like Aether's: an overlay over the current
// screen with seven panels. Edits collect in a draft that the "Save changes"
// footer commits, while the theme and accent colour apply (and save) immediately.
import * as api from '../api.js';
import { applyAccent, ACCENTS, currentAccent, refreshLauncherData, saveSettings } from '../actions.js';
import { navigate } from '../router.js';
import { store } from '../store.js';
import { confirmDialog, formatBytes, html, icon, openModal, relativeTime, setHtml, spinner, toast, toastError } from '../ui.js';
import { checkForUpdates, installUpdate, relaunchApp } from '../updater.js';
import { getLogs } from '../report.js';
import { partySupported, setVoicePrefs, voiceDevices, voicePrefs } from '../party.js';
import { animateSurface, applyMotion, motionPreference } from '../motion.js';
import { applyEffects, effectsPreference } from '../effects.js';
import { isLinux, isWindows } from '../platform.js';

const JAVA_MAJORS = [8, 16, 17, 21, 25];
const RELEASES_URL = 'https://github.com/MineArcadeStudio/Orbit-Launcher/releases/latest';
/** Where the Linux packages are published. */
const LINUX_RELEASES_URL = 'https://github.com/MineArcadeStudio/Orbit-Launcher-Linux/releases';
const DEFAULT_SERVER = 'farms.minearcade.org';

const PANELS = [
  { id: 'appearance', label: 'Appearance', icon: 'sun', help: 'Theme and display' },
  { id: 'general', label: 'General', icon: 'settings', help: 'Launcher behavior' },
  { id: 'sync', label: 'Game settings', icon: 'refresh', help: 'Same settings everywhere' },
  { id: 'java', label: 'Java', icon: 'cpu', help: 'Runtime management' },
  { id: 'memory', label: 'Memory & JVM', icon: 'monitor', help: 'Default resources' },
  { id: 'storage', label: 'Storage', icon: 'folder', help: 'Files and cache' },
  { id: 'updates', label: 'Updates', icon: 'refresh', help: 'Version status' },
  // Party Chat (and so its devices) is Windows-only for now.
  ...(partySupported() ? [{ id: 'voice', label: 'Voice chat', icon: 'mic', help: 'Microphone and speakers' }] : []),
  { id: 'beta', label: 'Beta & help', icon: 'sparkles', help: 'Betas and bug reports' },
  { id: 'about', label: 'About', icon: 'info', help: 'App information' },
];

let runtimes = [];
let installMajor = '21';
let installing = false;
let openDialog = null;
/** Game settings sync: what's shared (from options_sync_status), loaded when the panel opens. */
let syncStatus = null;
let syncFrom = '';
let syncBusy = false;
/** Report a problem: whose game logs go in ('' = launcher only, null = the instance played last). */
let logsFrom = null;
let logsBusy = false;
let betaBusy = false;
/** Voice chat: the microphones and speakers, loaded when the panel opens. */
let voiceList = null;
let voiceLoading = false;

/** Open Settings as an overlay over whatever screen is showing. */
export function openSettings(initialPanel = 'general') {
  if (openDialog && !openDialog.closed) return;
  let cleanup = () => {};
  openDialog = openModal({ size: 'xl', ariaLabel: 'Settings', onClose: () => cleanup() });
  openDialog.root.classList.add('settings-dialog');
  cleanup = mount(openDialog.body, PANELS.some((p) => p.id === initialPanel) ? initialPanel : 'general', openDialog.close);
}

/** `#/settings/:section` links open the overlay on top of Home. */
export function render(_root, params) {
  queueMicrotask(() => {
    navigate('/', { replace: true });
    openSettings(params.section);
  });
}

function mount(root, initialPanel, close) {
  let panel = initialPanel;
  let disposed = false;
  let saving = false;
  // Like Aether, the draft starts from (and follows) the saved settings.
  let draft = store.state.settings ? { ...store.state.settings } : null;
  // Keys edited since the last full save; they survive a refresh of the draft.
  const edited = new Set();

  const draw = () => {
    if (disposed) return;
    if (!store.state.settings || !draft) {
      const failed = store.state.loadErrors.settings;
      setHtml(root, failed
        ? html`<div class="settings-popup settings-loading" role="alert"><div class="stack"><p>Launcher preferences couldn't be loaded.</p><p class="small muted">${failed}</p><div class="row-wrap"><button class="btn btn-outline btn-sm" data-retry-settings ${store.state.refreshingData ? 'disabled' : ''}>${icon('refresh')} ${store.state.refreshingData ? 'Retrying…' : 'Try again'}</button></div></div></div>`
        : html`<div class="settings-popup settings-loading">Loading launcher preferences…</div>`);
      return;
    }
    setHtml(
      root,
      html`
        <section class="settings-popup" aria-label="Orbit Launcher settings">
          <header class="settings-popup-header">
            <div class="grow">
              <p class="eyebrow" style="color:var(--primary)">Launcher preferences</p>
              <h2 class="settings-title">Settings</h2>
              <p class="small muted">Configure Orbit Launcher for your setup.</p>
            </div>
            <button class="btn btn-ghost btn-icon" data-close-settings aria-label="Close settings">${icon('x')}</button>
          </header>
          <div class="settings-layout">
            <nav class="settings-nav" role="tablist" aria-orientation="vertical" aria-label="Settings categories">
              ${PANELS.map(
                (p) => html`<button class="settings-nav-item ${p.id === panel ? 'active' : ''}" role="tab" aria-selected="${p.id === panel}" data-panel="${p.id}">
                  ${icon(p.icon)}<span class="grow"><b>${p.label}</b><small>${p.help}</small></span>
                </button>`,
              )}
            </nav>
            <main class="settings-pane" role="tabpanel">${PANEL_RENDERERS[panel]()}</main>
          </div>
          <footer class="settings-popup-footer">
            <button class="btn btn-primary" data-save ${saving ? 'disabled' : ''}>${saving ? spinner() : icon('save')} Save changes</button>
            <p class="small muted">Settings are saved on this device.</p>
          </footer>
        </section>`,
    );
  };

  const section = (iconName, title, subtitle, body) => html`
    <section class="settings-section">
      <header class="settings-section-head">
        <span class="settings-section-icon">${icon(iconName)}</span>
        <div><h2>${title}</h2><p class="small muted">${subtitle}</p></div>
      </header>
      <div>${body}</div>
    </section>`;

  const toggle = (key, label, description) => html`
    <label class="settings-row switch-row">
      <span class="grow"><b>${label}</b><small>${description}</small></span>
      <input type="checkbox" data-key="${key}" data-type="bool" ${draft[key] ? 'checked' : ''}>
      <span class="switch"></span>
    </label>`;

  const PANEL_RENDERERS = {
    appearance: () => {
      const accent = currentAccent();
      return section(
        'sun',
        'Appearance',
        'Tune how the launcher looks.',
        html`
          <div class="theme-choices">
            ${['dark', 'light', 'system'].map(
              (theme) => html`<button class="theme-choice ${draft.theme === theme ? 'active' : ''}" data-theme-choice="${theme}">
                <span class="theme-swatch is-${theme}"></span><span style="text-transform:capitalize">${theme}</span>
              </button>`,
            )}
          </div>
          <div style="margin-top:28px">
            <h3 style="font-size:14px">Accent color</h3>
            <p class="small muted" style="margin:4px 0 12px">Choose the highlight color used across Orbit Launcher.</p>
            <div class="accent-choices" role="radiogroup" aria-label="Accent color">
              ${ACCENTS.map(
                (a) => html`<button class="accent-choice ${accent.id === a.id ? 'active' : ''}" role="radio" aria-checked="${accent.id === a.id}" data-accent="${a.id}">
                  <span class="accent-dot" style="background:${a.color}"></span><span>${a.label}</span>
                </button>`,
              )}
            </div>
            <label class="accent-custom ${accent.id === 'custom' ? 'active' : ''}">
              <span class="accent-dot" style="background:${accent.custom}"></span>
              <span class="grow">Custom color</span>
              <span class="mono tiny muted">${accent.custom.toUpperCase()}</span>
              <input type="color" data-custom-accent value="${accent.custom}" aria-label="Choose a custom accent color">
            </label>
          </div>
          <div style="margin-top:28px">
            <h3 style="font-size:14px">Animations</h3>
            <p class="small muted" style="margin:4px 0 12px">Page changes, lists and buttons move smoothly. Turn them off to keep everything still.</p>
            <div class="accent-choices" role="radiogroup" aria-label="Animations">
              ${[['on', 'On'], ['off', 'Off'], ['system', isWindows ? 'Match Windows' : 'Match system']].map(
                ([id, label]) => html`<button class="accent-choice ${motionPreference() === id ? 'active' : ''}" role="radio" aria-checked="${motionPreference() === id}" data-motion-choice="${id}">
                  <span>${label}</span>
                </button>`,
              )}
            </div>
          </div>
          <div style="margin-top:28px">
            <h3 style="font-size:14px">Glass effects</h3>
            <p class="small muted" style="margin:4px 0 12px">Panels, menus and dialogs blur the landscape behind them. Turn this off for solid panels and smoother scrolling on slower graphics${isLinux ? ' (off by default on Linux, where the blur is costly)' : ''}.</p>
            <div class="accent-choices" role="radiogroup" aria-label="Glass effects">
              ${[['on', 'On'], ['off', 'Off']].map(
                ([id, label]) => html`<button class="accent-choice ${effectsPreference() === id ? 'active' : ''}" role="radio" aria-checked="${effectsPreference() === id}" data-effects-choice="${id}">
                  <span>${label}</span>
                </button>`,
              )}
            </div>
          </div>`,
      );
    },

    general: () =>
      section(
        'settings',
        'General',
        'Launcher behavior and downloads.',
        html`
          <div class="settings-rows">
            ${toggle('showSnapshots', 'Show snapshots and betas', 'Include unreleased Minecraft versions in version pickers.')}
            ${store.state.info?.selfUpdating === false ? '' : toggle('checkUpdatesOnStart', 'Check for updates on launch', 'Look for a newer Orbit Launcher release when the launcher starts.')}
            ${toggle('closeOnLaunch', 'Close launcher when game starts', 'Quit Orbit Launcher as soon as Minecraft opens.')}
            ${toggle('keepLauncherOpen', 'Keep launcher open', 'Keep Orbit Launcher available while Minecraft is running. When off, it minimizes instead.')}
            ${toggle('orbitInEveryInstance', 'Orbit Client in every instance', 'Add Orbit Client and Fabric API to Fabric instances on supported Minecraft versions when they launch. Delete or disable it in an instance to keep it out of that one.')}
            ${toggle('autoFps', 'Automatic FPS boost', 'When an instance starts, add the free mods that make Minecraft run much faster (Sodium or Embeddium, Lithium, FerriteCore, ModernFix, Entity Culling, More Culling, ImmediatelyFast, Dynamic FPS), only in versions made for that Minecraft version and loader, and run Java with memory clean-up tuned for games. Modpacks and instances that already have Sodium, OptiFine or another renderer are left as they are, and a mod you delete is never added back.')}
            ${isLinux
              ? toggle('fastGpu', 'Use the fast graphics card', 'On laptops with two graphics cards, run Minecraft on the more powerful one (PRIME render offload: NVIDIA’s offload variables with the NVIDIA driver, DRI_PRIME=1 otherwise). Computers with one card are unaffected, and a variable you set yourself wins.')
              : toggle('fastGpu', 'Use the fast graphics card', 'On laptops with two graphics cards, ask Windows to run Minecraft on the high-performance one instead of the power-saving one. Same as choosing High performance for Java in Windows graphics settings; a choice you already made there is kept.')}
            ${isLinux
              ? toggle('performanceLaunch', 'Performance launch', store.state.info?.gamemode
                ? 'Run Minecraft through Feral GameMode (gamemoderun), which raises its priority and puts the CPU in performance mode while you play.'
                : 'Run Minecraft through Feral GameMode, which raises its priority and puts the CPU in performance mode while you play. GameMode isn’t installed: install the “gamemode” package to use this.')
              : toggle('performanceLaunch', 'Performance launch', 'Start Minecraft at above-normal priority and with the NVIDIA driver\'s Minecraft profile, and on NVIDIA cards turn off the Sodium workaround that disables the driver\'s threading. Turn off if the game crashes or stutters on start.')}
            ${isLinux ? '' : toggle('borderlessGame', 'Borderless fullscreen', 'Play Minecraft in a borderless window that fills your screen. Alt+Tab and the Windows key switch away instantly, with no black flicker. F11 in game still switches to Minecraft’s own fullscreen.')}
            ${isLinux && store.state.info?.mangohud ? toggle('mangohud', 'MangoHud overlay', 'Show MangoHud’s overlay in game: frame rate, frame times, and CPU and GPU load. Shift+F12 hides it while playing.') : ''}
            ${isLinux ? html`<div class="settings-row">
              <span class="grow"><b>Launch wrapper</b><small>A command every game starts through, such as prime-run, obs-gamecapture or gamescope -f --. Quotes work like in a terminal; an instance can set its own.</small></span>
              <input class="input mono settings-server" data-key="launchWrapper" value="${draft.launchWrapper ?? ''}" placeholder="None" spellcheck="false">
            </div>` : ''}
            ${toggle('discordRichPresence', 'Discord Rich Presence', 'Show the instance you’re playing on your Discord profile while Discord is open.')}
            <div class="settings-row">
              <span class="grow"><b>Concurrent downloads</b><small>How many files to fetch in parallel.</small></span>
              <input class="input settings-num" type="number" min="1" max="32" data-key="concurrentDownloads" data-type="int" value="${draft.concurrentDownloads}">
            </div>
            <div class="settings-row">
              <span class="grow"><b>Featured server</b><small>Used by the Join buttons and added to every new instance's server list.</small></span>
              <input class="input mono settings-server" data-key="featuredServer" value="${draft.featuredServer ?? ''}" placeholder="${DEFAULT_SERVER}" spellcheck="false">
            </div>
          </div>`,
      ),

    sync: () => {
      const on = Boolean(draft.syncGameOptions);
      const pools = syncStatus ?? [];
      const label = { modern: 'Minecraft 1.13 and newer', legacy: 'Minecraft 1.8 to 1.12' };
      // Instances you can copy from: played ones first (they have settings), newest first.
      const choices = [...store.state.instances]
        .filter((i) => !/^[ab]\d/.test(i.gameVersion))
        .sort((a, b) => (b.lastPlayed ?? '').localeCompare(a.lastPlayed ?? ''));
      if (!choices.some((i) => i.id === syncFrom)) syncFrom = choices[0]?.id ?? '';
      return section(
        'refresh',
        'Game settings',
        'Your Minecraft settings in every instance, like the Modrinth App.',
        html`
          <div class="settings-rows">
            <label class="settings-row switch-row">
              <span class="grow"><b>Sync game settings between instances</b><small>Video, sound, controls and key bindings, chat, accessibility, language: change them in one instance and every other instance starts with them too. Resource packs stay per instance. 1.8 to 1.12 instances share their own set, since key bindings are saved differently there. You can leave an instance out in its own Settings.</small></span>
              <input type="checkbox" data-sync-toggle ${on ? 'checked' : ''} ${syncBusy ? 'disabled' : ''}>
              <span class="switch"></span>
            </label>
          </div>
          <div class="sync-pools">
            ${pools.map((p) => html`
              <div class="sync-pool ${p.settings ? 'is-set' : ''}">
                <small>${label[p.pool] ?? p.pool}</small>
                ${p.settings
                  ? html`<strong>${p.settings} settings shared</strong>
                      <span class="small muted">Last from ${p.source?.instanceName ?? 'an instance'}${p.source?.gameVersion ? ` (${p.source.gameVersion})` : ''}${p.source?.updated ? `, ${relativeTime(p.source.updated)}` : ''}</span>`
                  : html`<strong>Nothing shared yet</strong>
                      <span class="small muted">${on ? 'Fills in the first time you close a game.' : 'Turn sync on, or copy from an instance below.'}</span>`}
              </div>`)}
          </div>
          <div class="settings-rows" style="margin-top:14px">
            <div class="settings-row">
              <span class="grow"><b>Start from an instance’s settings</b><small>Make one instance’s current settings the shared ones. The others get them the next time they start.</small></span>
              <select class="input sync-from" data-sync-from ${choices.length ? '' : 'disabled'}>
                ${choices.length
                  ? choices.map((i) => html`<option value="${i.id}" ${i.id === syncFrom ? 'selected' : ''}>${i.name} · ${i.gameVersion}</option>`)
                  : html`<option>No instances yet</option>`}
              </select>
              <button class="btn btn-outline btn-sm" data-sync-seed ${syncBusy || !choices.length ? 'disabled' : ''}>${icon('copy', 'icon-sm')} Use these</button>
            </div>
            <div class="settings-row">
              <span class="grow"><b>Forget shared settings</b><small>Every instance keeps the settings it has now; nothing is shared until a game closes again.</small></span>
              <button class="btn btn-outline btn-sm" data-sync-clear ${syncBusy || !pools.some((p) => p.settings) ? 'disabled' : ''}>${icon('trash', 'icon-sm')} Forget</button>
            </div>
          </div>`,
      );
    },

    java: () =>
      section(
        'cpu',
        'Java',
        'Orbit Launcher can manage the right runtime for each Minecraft version.',
        html`
          <div class="settings-java-grid">
            <div class="stack">
              <label class="field">
                <span>Java executable</span>
                <input class="input" data-key="javaPath" data-type="path" value="${draft.javaPath ?? ''}" placeholder="Auto-detect" spellcheck="false">
                <span class="hint">Leave blank to auto-detect per game version.</span>
              </label>
              <div>
                <div class="row-between" style="margin-bottom:8px">
                  <span class="field-label">Installed runtimes</span>
                  <button class="btn btn-ghost btn-sm" data-java-refresh>${icon('refresh', 'icon-sm')} Refresh</button>
                </div>
                ${runtimes.length === 0
                  ? html`<p class="settings-empty">No Java runtimes detected. Orbit Launcher will download one when a game needs it.</p>`
                  : html`<ul class="runtime-list">${runtimes.map(
                      (runtime) => html`<li class="runtime-row">
                        <span style="color:var(--primary)">${icon('terminal', 'icon-sm')}</span>
                        <div class="grow">
                          <div class="truncate bold small">Java ${runtime.major} · ${runtime.version}</div>
                          <div class="truncate tiny muted" title="${runtime.path}">${runtime.path}</div>
                        </div>
                        <span class="badge">${runtime.vendor || runtime.source}</span>
                      </li>`,
                    )}</ul>`}
              </div>
            </div>
            <div class="runtime-install-card">
              <span class="settings-section-icon">${icon('download', 'icon-sm')}</span>
              <h3 style="margin-top:12px;font-size:14px">Add a runtime</h3>
              <p class="tiny muted" style="margin-top:4px;line-height:1.5">Download a supported Java runtime directly into Orbit Launcher.</p>
              <select class="input" style="margin-top:14px" data-java-major>
                ${JAVA_MAJORS.map((major) => html`<option value="${major}" ${String(major) === installMajor ? 'selected' : ''}>Java ${major}</option>`)}
              </select>
              <button class="btn btn-outline btn-block" style="margin-top:8px" data-java-install ${installing ? 'disabled' : ''}>
                ${installing ? spinner() : icon('cpu')} Install Java
              </button>
            </div>
          </div>`,
      ),

    memory: () =>
      section(
        'monitor',
        'Memory & JVM',
        'Default resource limits for newly created instances.',
        html`
          <div class="grid-2">
            <label class="field"><span>Minimum memory (MB)</span>
              <input class="input" type="number" data-key="defaultMemoryMin" data-type="int" value="${draft.defaultMemoryMin}"></label>
            <label class="field"><span>Maximum memory (MB)</span>
              <input class="input" type="number" data-key="defaultMemoryMax" data-type="int" value="${draft.defaultMemoryMax}"></label>
          </div>`,
      ),

    storage: () => {
      const info = store.state.info;
      const rows = [
        ['Data directory', info?.dataDir],
        ['Instances', info?.instancesDir],
        ['Java runtimes', info?.javaDir],
        ['Cache', info?.cacheDir],
      ].filter(([, path]) => path);
      return section(
        'folder',
        'Storage',
        'Orbit Launcher’s local files and cache locations.',
        html`<div class="settings-rows">${rows.map(
          ([label, path]) => html`<div class="settings-row">
            <span class="grow"><b>${label}</b><small class="truncate" title="${path}">${path}</small></span>
            <button class="btn btn-ghost btn-icon btn-sm" data-reveal="${path}" aria-label="Open ${label}">${icon('folder', 'icon-sm')}</button>
          </div>`,
        )}</div>`,
      );
    },

    updates: () => {
      const { status, update, progress, error } = store.state.updater;
      const build = store.state.info?.pacmanBuild;
      // A pacman package is known by its package build (0.6.11-5), and updates as one.
      const version = build ?? store.state.info?.version ?? 'unknown';
      // A Linux package the launcher can't update itself (deb, rpm, or pacman without polkit): the
      // package manager owns the files, so don't pretend to check. Say how it is updated.
      if (store.state.info?.selfUpdating === false) {
        return section(
          'refresh',
          'Updates',
          'How this copy of Orbit Launcher is updated.',
          html`<p class="small">${build
              ? html`Installed with pacman: package <b>orbit-launcher ${build}</b>.`
              : html`Installed from a Linux package: Orbit Launcher <b>${version}</b>.`}</p>
            <p class="small muted" style="margin-top:8px">Orbit Launcher doesn't update itself here, and it doesn't check for new versions. To update, download a newer package and install it${build ? html` with <code>sudo pacman -U</code> and the file's name` : ' with your package manager'}. Your instances and accounts are kept.</p>
            <p class="small muted" style="margin-top:8px">Orbit Client still updates by itself when a newer release is out.</p>
            <p class="tiny muted" style="margin-top:16px">Need a newer package? <a href="${LINUX_RELEASES_URL}" data-open-url="${LINUX_RELEASES_URL}">Browse Linux releases ${icon('external', 'icon-sm')}</a></p>`,
        );
      }
      let body;
      if (status === 'downloading' && progress) {
        const percent = progress.total ? Math.round((progress.downloaded / progress.total) * 100) : null;
        body = html`<div class="stack-sm">
          <div class="row-between small">
            <span>Downloading Orbit Launcher ${update?.version ?? ''}</span>
            <span class="muted">${progress.total ? `${formatBytes(progress.downloaded)} / ${formatBytes(progress.total)}` : formatBytes(progress.downloaded)}</span>
          </div>
          <div class="progress-track"><div class="progress-fill ${percent === null ? 'indeterminate' : ''}" style="${percent !== null ? `width:${percent}%` : ''}"></div></div>
        </div>`;
      } else if (status === 'installed') {
        body = html`<div class="row-between" style="flex-wrap:wrap">
          <p class="small">Orbit Launcher ${update?.version ?? ''} is installed. Restart to finish updating.</p>
          <button class="btn btn-primary" data-restart>${icon('rotate-ccw')} Restart now</button>
        </div>`;
      } else if (status === 'available' && update) {
        body = html`<div class="row-between" style="flex-wrap:wrap">
          <p class="small">${update.downgrade
            ? `Orbit Launcher ${update.version} takes you back to the stable release.`
            : `Orbit Launcher ${update.version}${update.beta ? ' (beta)' : ''} is ready to install.`}</p>
          <button class="btn btn-primary" data-install-update>${icon('download')} ${update.downgrade ? 'Go back to stable' : 'Update now'}</button>
        </div>`;
      } else {
        const message =
          status === 'checking'
            ? 'Checking for updates…'
            : status === 'up-to-date'
              ? `You're on the latest version (${version}).`
              : status === 'error'
                ? (error ?? 'Update check failed.')
                : 'Check for the latest Orbit Launcher release.';
        body = html`<div class="row-between" style="flex-wrap:wrap">
          <p class="small muted">${message}</p>
          <button class="btn btn-outline" data-check-updates ${status === 'checking' ? 'disabled' : ''}>
            ${status === 'checking' ? spinner() : icon('refresh')} Check for updates
          </button>
        </div>`;
      }
      return section(
        'refresh',
        'Updates',
        'Keep Orbit Launcher up to date.',
        build
          ? html`${body}<p class="tiny muted" style="margin-top:16px">Installed with pacman. An update is installed with pacman too, after your system asks for your password. <a href="${LINUX_RELEASES_URL}" data-open-url="${LINUX_RELEASES_URL}">Browse Linux releases ${icon('external', 'icon-sm')}</a></p>`
          : html`${body}<p class="tiny muted" style="margin-top:16px">Need an installer? <a href="${RELEASES_URL}" data-open-url="${RELEASES_URL}">Browse releases ${icon('external', 'icon-sm')}</a></p>`,
      );
    },

    beta: () => {
      const on = Boolean(draft.betaTester);
      // Whose logs: the instance played last is usually the one with the problem.
      const choices = [...store.state.instances].sort((a, b) => (b.lastPlayed ?? '').localeCompare(a.lastPlayed ?? ''));
      if (logsFrom !== '' && !choices.some((i) => i.id === logsFrom)) logsFrom = choices[0]?.id ?? '';
      const version = store.state.info?.version ?? '';
      return section(
        'sparkles',
        'Beta & help',
        'Try new features before everyone else, and send us what we need to fix a problem.',
        html`
          <div class="settings-rows">
            <label class="settings-row switch-row">
              <span class="grow"><b>Be a beta tester</b><small>Get new features early, like Party Chat voice calls, in beta builds of Orbit Launcher and Orbit Client. Betas can have bugs: if something breaks, get your logs below and send them to us. Turn this off to go back to the stable release.${/-/.test(version) ? ` You're on beta ${version}.` : ''}</small></span>
              <input type="checkbox" data-beta-toggle ${on ? 'checked' : ''} ${betaBusy ? 'disabled' : ''}>
              <span class="switch"></span>
            </label>
          </div>
          <div class="settings-rows" style="margin-top:14px">
            <div class="settings-row">
              <span class="grow"><b>Report a problem</b><small>Saves a zip to your Downloads with the launcher's logs, and the game's logs and crash reports for the instance you pick. Passwords and sign-in tokens are taken out. Drag it into your report on Discord.</small></span>
              <select class="input sync-from" data-logs-from aria-label="Include the game logs of">
                <option value="" ${logsFrom === '' ? 'selected' : ''}>Launcher only</option>
                ${choices.map((i) => html`<option value="${i.id}" ${i.id === logsFrom ? 'selected' : ''}>${i.name} · ${i.gameVersion}</option>`)}
              </select>
              <button class="btn btn-outline btn-sm" data-get-logs ${logsBusy ? 'disabled' : ''}>${logsBusy ? spinner() : icon('archive', 'icon-sm')} Get logs</button>
            </div>
          </div>`,
      );
    },

    voice: () => {
      if (!voiceList && !voiceLoading) refreshVoice();
      const prefs = voicePrefs();
      const list = voiceList ?? { inputs: [], outputs: [] };
      const picker = (attr, label, chosen, devices, windowsDefault) => html`
        <select class="input voice-device" ${attr} aria-label="${label}" ${voiceList ? '' : 'disabled'}>
          <option value="default" ${chosen === 'default' ? 'selected' : ''}>${windowsDefault ? `Windows default (${windowsDefault})` : 'Windows default'}</option>
          ${devices.map((d) => html`<option value="${d.id}" ${d.id === chosen ? 'selected' : ''}>${d.label}</option>`)}
          ${chosen !== 'default' && voiceList && !devices.some((d) => d.id === chosen) ? html`<option value="${chosen}" selected>Not plugged in (using the default)</option>` : ''}
        </select>`;
      return section(
        'mic',
        'Voice chat',
        'Your microphone and speakers for Party Chat calls. Changes work straight away, also in a call.',
        html`
          <div class="settings-rows">
            <div class="settings-row">
              <span class="grow"><b>Microphone</b><small>What your friends hear.</small></span>
              ${picker('data-voice-input', 'Microphone', prefs.input, list.inputs, list.defaultInput)}
            </div>
            <div class="settings-row">
              <span class="grow"><b>Speakers</b><small>Where calls and the ringtone play.</small></span>
              ${picker('data-voice-output', 'Speakers', prefs.output, list.outputs, list.defaultOutput)}
            </div>
            <label class="settings-row switch-row">
              <span class="grow"><b>Noise suppression</b><small>RNNoise, the AI denoiser Crispy uses, takes fans, typing, hum and traffic out of your microphone before it's sent.</small></span>
              <input type="checkbox" data-voice-noise ${prefs.noise ? 'checked' : ''}>
              <span class="switch"></span>
            </label>
          </div>
          <p class="tiny muted" style="margin-top:14px;line-height:1.6">In Minecraft, Orbit Client has its own Microphone, Speakers and Noise Suppression settings in the Party Chat mod.</p>`,
      );
    },

    about: () => {
      const info = store.state.info;
      return section(
        'info',
        'About Orbit Launcher',
        'Free, ad-free, and one click away from your favourite server.',
        html`
          ${info
            ? html`<div class="grid-3">${[
                ['Version', info.version],
                ['Platform', `${info.os} · ${info.arch}`],
                ['Application', info.name],
              ].map(([label, value]) => html`<div class="about-tile"><small>${label}</small><strong>${value}</strong></div>`)}</div>`
            : html`<p class="small muted">Loading application information…</p>`}
          <p class="tiny muted" style="margin-top:16px;line-height:1.6">Downloaded game assets and metadata are cached under the data directory listed in Storage. Orbit Launcher is MIT-licensed.</p>`,
      );
    },
  };

  // ----- actions -----

  async function persist(patch) {
    saving = true;
    draw();
    try {
      await saveSettings(patch ?? draft);
      if (!patch) edited.clear();
      toast('Settings saved', { kind: 'success' });
    } catch (error) {
      toastError(error);
    } finally {
      saving = false;
    }
    draw();
  }

  /** Beta tester is saved at once, then the update check runs so the beta (or stable) build is offered. */
  async function setBeta(input) {
    const on = input.checked;
    if (on) {
      const ok = await confirmDialog({
        title: 'Become a beta tester?',
        message: 'You’ll get beta builds of Orbit Launcher and Orbit Client with new features to try. They can have bugs. You can turn this off any time to go back to the stable release.',
        confirmLabel: 'Join the beta',
      });
      if (!ok) {
        input.checked = false;
        return;
      }
    }
    betaBusy = true;
    draw();
    try {
      await saveSettings({ ...store.state.settings, betaTester: on });
      draft.betaTester = on;
      toast(on ? 'You’re a beta tester' : 'Beta tester is off', {
        kind: 'success',
        description: on
          ? 'Beta builds are offered in Updates when there’s one newer than yours. Orbit Client updates at your next launch.'
          : 'The stable release is offered in Updates. Orbit Client goes back to stable at your next launch.',
      });
    } catch (error) {
      toastError(error);
    } finally {
      betaBusy = false;
    }
    draw();
    await checkForUpdates();
    draw();
  }

  async function refreshVoice() {
    voiceLoading = true;
    try {
      voiceList = await voiceDevices();
    } catch {
      voiceList = { inputs: [], outputs: [] };
    } finally {
      voiceLoading = false;
    }
    draw();
  }

  async function refreshSync() {
    try {
      syncStatus = await api.optionsSync.status();
    } catch (error) {
      toastError(error);
    }
    draw();
  }

  async function syncAction(run, success) {
    syncBusy = true;
    draw();
    try {
      await run();
      if (success) toast(success, { kind: 'success' });
    } catch (error) {
      toastError(error);
    } finally {
      syncBusy = false;
    }
    await refreshSync();
  }

  async function refreshJava() {
    try {
      runtimes = await api.java.list();
    } catch (error) {
      toastError(error);
    }
    draw();
  }

  async function installJava() {
    installing = true;
    draw();
    const toastId = toast(`Downloading Java ${installMajor}…`, { kind: 'loading' });
    try {
      const runtime = await api.java.install(Number(installMajor));
      toast(`Java ${runtime.major} installed`, { id: toastId, kind: 'success' });
      runtimes = await api.java.list().catch(() => runtimes);
    } catch (error) {
      toast(String(error), { id: toastId, kind: 'error' });
    } finally {
      installing = false;
    }
    draw();
  }

  // ----- events -----

  root.addEventListener('input', (event) => {
    const input = event.target;
    if (input.matches('[data-custom-accent]')) return applyAccent('custom', input.value);
    if (!input.dataset.key) return;
    const { key, type } = input.dataset;
    edited.add(key);
    if (type === 'bool') draft[key] = input.checked;
    else if (type === 'int') draft[key] = Number(input.value) || (key === 'concurrentDownloads' ? 1 : 0);
    else if (type === 'path') draft[key] = input.value || null;
    else draft[key] = input.value;
  });

  root.addEventListener('change', (event) => {
    if (event.target.matches('[data-java-major]')) installMajor = event.target.value;
    if (event.target.matches('[data-sync-from]')) syncFrom = event.target.value;
    if (event.target.matches('[data-logs-from]')) logsFrom = event.target.value;
    if (event.target.matches('[data-beta-toggle]')) return void setBeta(event.target);
    if (event.target.matches('[data-voice-input]')) return void setVoicePrefs({ input: event.target.value });
    if (event.target.matches('[data-voice-output]')) return void setVoicePrefs({ output: event.target.value });
    if (event.target.matches('[data-voice-noise]')) return void setVoicePrefs({ noise: event.target.checked });
    if (event.target.matches('[data-sync-toggle]')) {
      // Saved at once, like the theme: the panel's other buttons act at once too.
      draft.syncGameOptions = event.target.checked;
      const on = draft.syncGameOptions;
      syncAction(() => saveSettings({ ...store.state.settings, syncGameOptions: on }), on ? 'Game settings sync is on' : 'Game settings sync is off');
    }
    if (event.target.matches('[data-custom-accent]')) draw();
  });

  root.addEventListener('click', (event) => {
    const target = event.target;
    if (target.closest('[data-retry-settings]')) return void refreshLauncherData();
    const nav = target.closest('[data-panel]');
    if (nav) {
      if (panel === nav.dataset.panel) return;
      panel = nav.dataset.panel;
      if (panel === 'java') refreshJava();
      if (panel === 'sync') refreshSync();
      if (panel === 'voice') voiceList = null;
      draw();
      root.querySelector(`[data-panel="${CSS.escape(panel)}"]`)?.focus({ preventScroll: true });
      return void animateSurface(root.querySelector('.settings-pane'), { from: .85, offset: 4 });
    }
    if (target.closest('[data-close-settings]')) return close();
    if (target.closest('[data-save]')) return persist();

    const theme = target.closest('[data-theme-choice]');
    if (theme) {
      draft.theme = theme.dataset.themeChoice;
      return persist({ theme: draft.theme });
    }
    const accent = target.closest('[data-accent]');
    if (accent) {
      applyAccent(accent.dataset.accent);
      return draw();
    }
    const motion = target.closest('[data-motion-choice]');
    if (motion) {
      applyMotion(motion.dataset.motionChoice);
      return draw();
    }
    const effects = target.closest('[data-effects-choice]');
    if (effects) {
      applyEffects(effects.dataset.effectsChoice);
      return draw();
    }

    if (target.closest('[data-sync-seed]')) {
      const instance = store.state.instances.find((i) => i.id === syncFrom);
      if (!instance) return;
      return void (async () => {
        const ok = await confirmDialog({
          title: `Use ${instance.name}’s settings everywhere?`,
          message: `${instance.name}’s current game settings become the shared ones for ${/^1\.([0-9]|1[0-2])(\.|$)/.test(instance.gameVersion) ? 'Minecraft 1.8 to 1.12' : 'Minecraft 1.13 and newer'}. Other instances get them the next time they start.`,
          confirmLabel: 'Use these settings',
        });
        if (ok) syncAction(() => api.optionsSync.seed(instance.id), `Now sharing ${instance.name}’s settings`);
      })();
    }
    if (target.closest('[data-sync-clear]')) {
      return void (async () => {
        const ok = await confirmDialog({
          title: 'Forget the shared settings?',
          message: 'Instances keep the settings they have now. Nothing is shared again until you close a game (with sync on).',
          confirmLabel: 'Forget',
          danger: true,
        });
        if (ok) syncAction(() => api.optionsSync.clear(), 'Shared settings forgotten');
      })();
    }
    if (target.closest('[data-java-refresh]')) return refreshJava();
    if (target.closest('[data-java-install]')) return installJava();
    if (target.closest('[data-get-logs]')) {
      return void (async () => {
        logsBusy = true;
        draw();
        await getLogs(logsFrom || null);
        logsBusy = false;
        draw();
      })();
    }
    if (target.closest('[data-check-updates]')) return checkForUpdates();
    if (target.closest('[data-install-update]')) return installUpdate();
    if (target.closest('[data-restart]')) return relaunchApp();

    const reveal = target.closest('[data-reveal]');
    if (reveal) return api.system.reveal(reveal.dataset.reveal).catch(toastError);
    const url = target.closest('[data-open-url]');
    if (url) {
      event.preventDefault();
      return api.system.openUrl(url.dataset.openUrl).catch(toastError);
    }
  });

  const offSettings = store.on(['settings', 'info', 'loadErrors', 'refreshingData'], () => {
    const saved = store.state.settings;
    const kept = draft ? Object.fromEntries([...edited].map((key) => [key, draft[key]])) : {};
    draft = saved ? { ...saved, ...kept } : null;
    draw();
  });
  const offUpdater = store.on('updater', () => panel === 'updates' && draw());

  draw();
  if (panel === 'java') refreshJava();
  if (panel === 'sync') refreshSync();

  return () => {
    disposed = true;
    offSettings();
    offUpdater();
  };
}
