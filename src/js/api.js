// One function per backend command, with the exact argument names the Rust
// side expects (Tauri maps camelCase arguments onto snake_case parameters).
//
// Payload shapes mirror the Rust structs (all camelCase). The important ones:
//   InstanceSummary { id, name, gameVersion, loader, loaderVersion, icon, lastPlayed, playTimeSecs, modCount, installed }
//   Instance { id, name, icon, gameVersion, loader, loaderVersion, group, tags, created, lastPlayed,
//              playTimeSecs, notes, settings: InstanceSettings, installedProjects: InstalledProject[] }
//   InstanceSettings { memoryMin, memoryMax, jvmArgs[], gameArgs[], javaPath, gameDir, width, height,
//                      fullscreen, quickPlay: QuickPlay, env: [k, v][], launchWrapper (Linux) }
//   QuickPlay { type: 'none' | 'multiplayer' | 'singleplayer' | 'singleplayerContinue', address?, world? }
//   PublicAccount { uuid, username, kind, skinUrl, active }
//   Settings { javaPath, defaultMemoryMin, defaultMemoryMax, defaultJvmArgs[], concurrentDownloads,
//              checkUpdatesOnStart, showSnapshots, closeOnLaunch, keepLauncherOpen,
//              theme: 'dark'|'light'|'system', modrinthApiUrl, featuredServer, discordRichPresence }
//   Progress { stage, label, current, total, filesDone, filesTotal, finished }
import { invoke as call } from './tauri.js';

// Long-running commands report through `download://progress` and only send a
// `finished` snapshot when they succeed. When one fails, the footer would keep
// spinning on its last label, so failures are announced for main.js to clear it.
const TRACKED = new Set([
  'launch_instance', 'instance_create', 'instance_install_loader', 'modrinth_install',
  'modrinth_install_modpack', 'modrinth_apply_update', 'modrinth_update_all', 'modpack_import',
  'import_instances', 'orbit_client_install', 'orbit_client_update_all', 'java_install', 'performance_mods_install',
]);
function invoke(command, args) {
  const result = call(command, args);
  if (!TRACKED.has(command)) return result;
  return result.catch((error) => {
    window.dispatchEvent(new CustomEvent('orbit:task-failed', { detail: { command } }));
    throw error;
  });
}

export const auth = {
  accounts: () => invoke('auth_accounts'),
  current: () => invoke('auth_current'),
  /** Opens Microsoft's sign-in window; resolves once the player has signed in there. */
  loginMicrosoft: () => invoke('auth_login_microsoft'),
  /** Closes the sign-in window, which rejects the pending `loginMicrosoft` as cancelled. */
  cancelLogin: () => invoke('auth_cancel_login'),
  logout: (uuid) => invoke('auth_logout', { uuid }),
  setActive: (uuid) => invoke('auth_set_active', { uuid }),
};

/**
 * Friends through Orbit Client's server (shared with the game).
 * poll -> { friends: [{ uuid, name, online, server }], incoming: [{ uuid, name }], outgoing, blocked,
 *           messages: [{ id, from, to, text, time }], lastMessage }
 * server is an address, 'singleplayer', 'launcher' or '' (menus, or hidden).
 */
export const social = {
  poll: (since) => invoke('social_poll', { since }),
  request: (name) => invoke('social_request', { name }),
  accept: (uuid) => invoke('social_accept', { uuid }),
  remove: (uuid) => invoke('social_remove', { uuid }),
  block: (uuid, block) => invoke('social_block', { uuid, block }),
  message: (to, text) => invoke('social_message', { to, text }),
};

/**
 * Party Chat (beta): voice calls with friends on any server. poll ->
 * { party: { id, members: [{ uuid, name, slot, connected }], ringing: [{ uuid, name }] } | null,
 *   voice: { host, port, slot, key } | null, invites: [{ party, from: { uuid, name }, members, expiresIn }] }
 */
const partyApi = (path, body) => invoke('party_api', { path, body: body ?? null });
const q = encodeURIComponent;

/** Groups on Party Chat's server: texts and group calls. group = { id, name, owner, members: [{ uuid, name }], last } */
export const groups = {
  list: () => partyApi('/groups/list'),
  create: (name, members) => partyApi(`/groups/create?name=${q(name)}&members=${members.map(q).join(',')}`),
  add: (group, uuid) => partyApi(`/groups/add?group=${q(group)}&uuid=${q(uuid)}`),
  remove: (group, uuid) => partyApi(`/groups/remove?group=${q(group)}&uuid=${q(uuid)}`),
  rename: (group, name) => partyApi(`/groups/rename?group=${q(group)}&name=${q(name)}`),
  messages: (group, after) => partyApi(`/groups/messages?group=${q(group)}&after=${after}`),
  send: (group, text) => partyApi(`/groups/send?group=${q(group)}`, { text }),
  call: (group) => partyApi(`/groups/call?group=${q(group)}`),
};

/** Family-friendly GIFs (GIPHY, rated G) through Party Chat's server. gif = { id, title, url, w, h, still, small } */
export const gifs = {
  search: (text, offset = 0) => partyApi(`/gifs/search?q=${q(text)}&offset=${offset}`),
  trending: (offset = 0) => partyApi(`/gifs/trending?offset=${offset}`),
  get: (ids) => partyApi(`/gifs/get?ids=${ids.map(q).join(',')}`),
};

export const party = {
  poll: () => invoke('party_poll'),
  call: (to) => invoke('party_call', { to }),
  accept: (party) => invoke('party_accept', { party }),
  decline: (party) => invoke('party_decline', { party }),
  leave: () => invoke('party_leave'),
  launcherAudio: () => invoke('party_launcher_audio'),
  gameRunning: () => invoke('party_game_running'),
  /** The server a running game is on (Ask to join), or null. */
  gameServer: () => invoke('game_server_address'),
  move: (to) => invoke('party_move', { to }),
  voiceStart: ({ host, port, slot, key }) => invoke('party_voice_start', { host, port, slot, key }),
  voiceStop: () => invoke('party_voice_stop'),
  voiceSend: (seq, data) => invoke('party_voice_send', { seq, data }),
  /** RNNoise noise suppression on a block of 48 kHz mic samples (a multiple of 480). */
  denoise: (samples, reset) => invoke('party_denoise', { samples, reset }),
};

export const instances = {
  list: () => invoke('instance_list'),
  get: (id) => invoke('instance_get', { id }),
  /** args: { name, gameVersion, loader, loaderVersion?, icon?, group?, tags?, installLoader? } */
  create: (args) => invoke('instance_create', { args }),
  update: (instance) => invoke('instance_update', { instance }),
  /** Resolves to the instance; its id (and folder) follow the new name unless a game is using it. */
  rename: (id, name) => invoke('instance_rename', { id, name }),
  /** [[oldId, newId], ...] for folders renamed at startup, once. */
  takeRenames: () => invoke('instance_take_renames'),
  duplicate: (id, name) => invoke('instance_duplicate', { id, name: name ?? null }),
  remove: (id, deleteFiles) => invoke('instance_delete', { id, deleteFiles }),
  /** force: delete the installed profile first, so a broken loader install can be repaired. */
  installLoader: (id, loaderVersion, force = false) =>
    invoke('instance_install_loader', { id, loaderVersion: loaderVersion ?? null, force }),
  /** ContentEntry[] { name, path, enabled, size, kind, projectId, versionId, title, iconUrl } */
  content: (id) => invoke('instance_content', { id }),
  toggleContent: (id, path, enabled) => invoke('instance_toggle_content', { id, path, enabled }),
  deleteContent: (id, path) => invoke('instance_delete_content', { id, path }),
  importFiles: (id, paths, folder) =>
    invoke('instance_import_files', { id, paths, folder: folder ?? null }),
  paths: (id) => invoke('instance_paths', { id }),
  contentDirName: (projectType) => invoke('instance_content_dir_name', { projectType }),
  defaultSettings: () => invoke('instance_default_settings'),
  slug: (name) => invoke('instance_slug', { name }),
};

/** The Christmas advent calendar on the Orbit server (signed in with the active account). */
export const advent = {
  /** { uuid, claimed: number[], open: number[] } */
  status: () => invoke('advent_status'),
  claim: (day) => invoke('advent_claim', { day }),
};

export const importApi = {
  /** ImportScan { sources: ImportSourceInfo[], candidates: ImportCandidate[] } */
  scan: () => invoke('import_scan'),
  inspect: (path) => invoke('import_inspect', { path }),
  /** requests: ImportRequest[] { source, name, path, gameVersion, loader, loaderVersion, icon } */
  importInstances: (requests) => invoke('import_instances', { requests }),
};

export const modpacks = {
  /** ModpackPreview { name, summary, versionId, gameVersion, loader, loaderVersion, fileCount, totalSize, dependencies } */
  preview: (path) => invoke('modpack_preview', { path }),
  import: (path, name) => invoke('modpack_import', { path, name: name ?? null }),
  export: (id, target) => invoke('modpack_export', { id, target }),
};

export const servers = {
  /** ServerListFile { path, exists, servers: ServerEntry[] { name, address, icon, hidden, acceptTextures } } */
  list: (id) => invoke('servers_list', { id }),
  save: (id, list) => invoke('servers_save', { id, servers: list }),
};

export const worlds = {
  /** WorldsOverview { savesPath, backupsPath, worlds: World[], backups: WorldBackup[] } */
  overview: (id) => invoke('worlds_overview', { id }),
  backup: (id, world) => invoke('world_backup_create', { id, world }),
  /** RestoredWorld { world, safety } */
  restore: (id, file) => invoke('world_backup_restore', { id, file }),
  deleteBackup: (id, file) => invoke('world_backup_delete', { id, file }),
};

export const screenshots = {
  /** ScreenshotsFile { path, exists, screenshots: Screenshot[] { name, path, size, taken } } */
  list: (id) => invoke('screenshots_list', { id }),
  remove: (id, name) => invoke('screenshot_delete', { id, name }),
};

export const versions = {
  /** VersionOption[] { id, versionType, releaseTime, latestRelease } */
  list: (includeSnapshots = false) => invoke('versions_list', { includeSnapshots }),
  refresh: () => invoke('versions_refresh'),
  latest: () => invoke('versions_latest'),
  /** LoaderVersion[] { version, stable, gameVersion } */
  loaderVersions: (loaderKind, gameVersion) => invoke('loader_versions', { loaderKind, gameVersion }),
};

export const launch = {
  /** Resolves with LaunchedProcess { pid, logFile, command, arguments } once Java has started. */
  instance: (id, quickPlay) => invoke('launch_instance', { id, quickPlay: quickPlay ?? null }),
  preview: (id) => invoke('launch_preview', { id }),
  logs: (id, lines) => invoke('launch_logs', { id, lines: lines ?? null }),
  markStopped: (id) => invoke('launch_mark_stopped', { id }),
  running: () => invoke('launch_running'),
  stop: (id) => invoke('launch_stop', { id }),
};

export const orbit = {
  /** { instanceId, version }: the managed Orbit Client instance (null when not set up) and its jar's release tag. */
  status: () => invoke('orbit_client_status'),
  /** Creates or repairs the Orbit Client instance (Fabric, Fabric API, newest jar). Resolves with the Instance. */
  install: () => invoke('orbit_client_install'),
  /**
   * Gives every instance that has Orbit Client the newest release's jar (running ones are skipped).
   * Resolves with null when no instance has it, else { version, updated: instance names, failed: count }.
   */
  updateAll: () => invoke('orbit_client_update_all'),
};

/**
 * Performance mods for one instance: PerformanceMod[] { projectId, title, summary,
 * state: 'installed' | 'available' | 'unavailable' | 'added' | 'failed', versionName, detail }.
 * Empty for loaders they aren't offered to.
 */
export const performance = {
  status: (instanceId) => invoke('performance_mods_status', { instanceId }),
  install: (instanceId) => invoke('performance_mods_install', { instanceId }),
};

export const modrinth = {
  /**
   * Search a catalog. filters: { query, projectType?, gameVersion?, loader?, categories[], index? }.
   * source: 'modrinth' (default) or 'curseforge'. Returns SearchResponse { hits, offset, limit, totalHits }.
   */
  search: (filters, limit = 20, offset = 0, source) =>
    invoke('modrinth_search', {
      filters,
      source: source && source !== 'modrinth' ? source : null,
      limit,
      offset,
    }),
  project: (id) => invoke('modrinth_project', { id }),
  projects: (ids) => invoke('modrinth_projects', { ids }),
  versions: (projectId, gameVersion, loader) =>
    invoke('modrinth_versions', { projectId, gameVersion: gameVersion ?? null, loader: loader ?? null }),
  tags: (kind) => invoke('modrinth_tags', { kind }),
  install: (instanceId, projectId, versionId) =>
    invoke('modrinth_install', { instanceId, projectId, versionId: versionId ?? null }),
  installModpack: (projectId, versionId, name) =>
    invoke('modrinth_install_modpack', { projectId, versionId: versionId ?? null, name: name ?? null }),
  /** UpdateInfo[] { projectId, title, iconUrl, currentVersionId, latestVersionId, latestVersionName, changelog, projectType } */
  checkUpdates: (instanceId) => invoke('modrinth_check_updates', { instanceId }),
  applyUpdate: (instanceId, projectId, versionId) =>
    invoke('modrinth_apply_update', { instanceId, projectId, versionId }),
  updateAll: (instanceId) => invoke('modrinth_update_all', { instanceId }),
  dependencies: (instanceId, versionId) => invoke('modrinth_dependencies', { instanceId, versionId }),
};

export const java = {
  /** JavaRuntime[] { path, version, major, source, vendor } */
  list: () => invoke('java_list'),
  detect: (requiredMajor = 0) => invoke('java_detect', { requiredMajor }),
  install: (requiredMajor) => invoke('java_install', { requiredMajor }),
  requirement: (gameVersion) => invoke('java_requirement', { gameVersion }),
};

export const security = {
  /** ScanReport (see dialogs/scan.js) */
  scan: (id) => invoke('scan_instance', { id }),
};

export const system = {
  getSettings: () => invoke('settings_get'),
  saveSettings: (settings) => invoke('settings_save', { settings }),
  /** AppInfo { name, version, os, arch, dataDir, instancesDir, javaDir, cacheDir, modrinthApiUrl, gamemode, mangohud } */
  appInfo: () => invoke('app_info'),
  reveal: (path) => invoke('system_reveal', { path }),
  openUrl: (url) => invoke('system_open_url', { url }),
  /** Zip the logs (instanceId: with that instance's game logs) into Downloads -> { path, files } */
  collectLogs: (instanceId) => invoke('report_collect', { id: instanceId ?? null }),
};

/** Launcher self-update (stable or beta channel, picked by the Beta tester setting). */
export const updater = {
  /** -> { version, currentVersion, notes, beta, downgrade } | null */
  check: () => invoke('updater_check'),
  install: () => invoke('updater_install'),
};

/**
 * Game settings sync (one options.txt for every instance).
 * status -> [{ pool: 'modern' | 'legacy', settings: number, source: { gameVersion, instanceName, updated } | null }]
 */
export const optionsSync = {
  status: () => invoke('options_sync_status'),
  seed: (id) => invoke('options_sync_seed', { id }),
  clear: () => invoke('options_sync_clear'),
};

export const skin = {
  /** SkinCurrentResponse { account: PublicAccount | null, skin: { skinUrl, variant, capeUrl } } */
  current: () => invoke('skin_current'),
  upload: (path, variant = 'classic') => invoke('skin_upload', { path, variant }),
};
