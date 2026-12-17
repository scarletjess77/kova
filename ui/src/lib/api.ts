// Typed wrappers over the Tauri commands in src-tauri/src/lib.rs.
// Types mirror the serde output of kova-core / kova-engine.

import { invoke } from '@tauri-apps/api/core';
import { friendly } from './errors';

export type CoreKind = 'mihomo' | 'xray' | 'shoes';
export type CorePreference = 'auto' | 'mihomo' | 'xray';
export type Mode = 'rule' | 'global' | 'direct';
export type Preset = 'block-ads' | 'direct-ru' | 'direct-cn' | 'direct-ir' | 'proxy-blocked-ru';
export type GeoSource = { kind: 'default' } | { kind: 'runetfreedom' } | { kind: 'custom'; geoip: string; geosite: string };
export interface CheckSite { name: string; url: string; group: string }
export interface Probe {
  outcome: 'ok' | 'refused' | 'http-error' | 'timeout' | 'reset' | 'tls' | 'dns' | 'connect-failed';
  status: number | null;
  ms: number | null;
  detail: string | null;
}
export interface SiteResult { url: string; via_kova: Probe | null; direct: Probe }
export interface ServiceView { supported: boolean; installed: boolean; running: boolean; ready: boolean; version: string | null; app_version: string; core_version: string | null; outdated: boolean; core_outdated: boolean }
export interface GeoMarker { source: string; verified: boolean; updated_at: number }
export interface GeoInfo { installed: GeoMarker | null; files: { name: string; size: number; categories: number }[]; missing: string[]; update_failed: boolean }
export type RuleKind = 'domain' | 'domain-suffix' | 'domain-keyword' | 'geosite' | 'geoip' | 'ip-cidr' | 'process-name' | 'match';

/** `disabled`: switched off, kept but left out of every config; absent when on. */
export interface Rule { kind: RuleKind; value: string; target: string; server?: string; disabled?: boolean; note?: string; group?: string }
/** How many connections each of the user's rules took, as the running Mihomo counts them;
 *  `hits` is null for a rule the running config leaves out. */
export type RuleHits =
  | { kind: 'not-connected' | 'xray' | 'unused' }
  | { kind: 'mode'; mode: Mode }
  | { kind: 'counts'; rules: { rule: Rule; hits: number | null }[] };

export interface RuntimeOptions {
  /** Kova's login on its local ports (user `kova`); on Android also on the proxy port. */
  local_password: string;
  mixed_port: number;
  controller_port: number;
  secret: string;
  allow_lan: boolean;
  ipv6: boolean;
  mode: Mode;
  log_level: 'debug' | 'info' | 'warning' | 'error' | 'silent';
  sniff: boolean;
  tun: { enabled: boolean; stack: 'mixed' | 'system' | 'gvisor'; auto_route: boolean; strict_route: boolean; mtu: number };
  dns: { fake_ip: boolean; nameservers: string[]; direct_nameservers: string[]; override_profile: boolean };
  presets: Preset[];
  custom_rules: Rule[];
  apply_rules_to_clash_profiles: boolean;
  xray_metrics_port: number;
  geodata: GeoSource;
  smart_routing: boolean;
  smart_profile_rules: boolean;
  smart_learn_direct: boolean;
  /** Beta: split the TLS handshake and add UDP noise on connections to the servers. */
  anti_dpi: boolean;
  /** Address latency tests check through each server; empty for the standard one. */
  test_url: string;
  /** Country codes whose servers are left out, told by their names. */
  hidden_countries: string[];
  /** Protocols whose servers are left out, as Kova names them ("VLESS"). */
  hidden_protocols: string[];
  /** Where known torrent clients' traffic goes; null leaves it to the other rules. */
  torrent: TorrentRoute | null;
  /** Milliseconds faster another server must be before the Fastest-server groups switch (0 to 1000). */
  auto_tolerance: number;
  /** Opt in to checking downloads through the manually selected Mihomo server. */
  switch_on_stall: boolean;
}

export type TorrentRoute = 'proxy' | 'direct' | 'block';

export type Route = 'proxy' | 'direct';
/** A site smart routing learned. `reason` is a site-check outcome such as "reset". */
export interface Learned { domain: string; route: Route; reason: string; learned_at: number }
/** Where a rule comes from: the user's own, a preset, or the imported subscription. */
export type RuleOrigin = 'user' | 'preset' | 'profile' | 'site-check';
/** A site that fails on the route a rule chose on purpose; `rule` as Mihomo names it. */
export interface Suggestion {
  domain: string; route: Route; reason: string; rule: string; origin: RuleOrigin; at: number;
  /** For `origin: 'user'`: that rule of the user's, as saved. */
  user_rule: Rule | null;
}

/** Whose a rule of the running config is. */
export type RouteOwner =
  | { from: 'user' | 'torrent' | 'learned' | 'builtin' | 'profile' }
  | { from: 'preset'; preset: Preset };
export type Way = 'direct' | 'reject' | 'proxy';
/** The answer to "where does this go?"; rules as Mihomo names them, chains from the
 *  rule's target to the server. */
export type RouteAnswer =
  | { kind: 'invalid' | 'not-connected' | 'xray' | 'no-programs' }
  | { kind: 'mode'; mode: Mode }
  | { kind: 'timeout'; host: string; port: number; seconds: number }
  | { kind: 'too-often'; host: string; port: number; minutes: number }
  | { kind: 'address'; host: string; port: number; ip: boolean; rule: { rule: string; owner: RouteOwner | null; learned: Learned | null } | null; way: Way; chain: string[]; failure: string | null }
  | { kind: 'program'; name: string; rule: { rule: string; owner: RouteOwner; conditional: boolean; way: Way | null; chain: string[] } | null };

export interface Settings {
  core: RuntimeOptions;
  system_proxy: boolean;
  proxy_bypass: string;
  active_profile: string | null;
  connect_on_launch: boolean;
  start_minimized: boolean;
  launch_at_login: boolean;
  theme: 'dark' | 'light' | 'system' | 'oled' | 'dim' | 'warm' | 'contrast' | 'night' | 'nord' | 'catppuccin' | 'dracula' | 'gruvbox' | 'solarized';
  language: string;
  xray_selection: string | null;
  selections: Record<string, string>;
  check_sites: string[];
  check_updates: boolean;
  beta_updates: boolean;
  /** Android: which apps go through the VPN. */
  vpn_apps: { mode: VpnAppsMode; apps: string[] };
  /** Move to the fastest working node when the chosen one stops answering. */
  auto_switch: boolean;
  /** Random per-install ID sent to subscription servers. */
  device_id: string;
  /** Android: the main group's member to use on mobile data; null for the same as on Wi-Fi. */
  mobile_server: string | null;
  /** Beta, desktop: keep apps offline when the connection drops, and reconnect. */
  kill_switch: boolean;
  /** Desktop: keep direct connections alive after disconnecting, at most this long. */
  keep_direct: boolean;
  keep_direct_minutes: number;
  /** Profiles left out of the combined list; new ones join it. */
  combined_skip: string[];
  /** The interface's layout, one for phones and one for desktops. */
  layout: import('./layout').SavedLayouts | null;
  /** The user's look over the theme. */
  look: import('./look').Look | null;
  /** Starred servers, as `<profile id>/<server name>`. */
  favorites: string[];
}

export type VpnAppsMode = 'all' | 'only' | 'except';
/** One step of a diagnostic or privacy check; the interface words it by id and state. */
export interface Check { id: string; state: 'ok' | 'warn' | 'fail' | 'skipped'; detail: string | null; fix: string | null }
/** An app installed on the phone; `icon` is a data URL. */
export interface VpnApp { package: string; label: string; system: boolean; icon: string }

export interface Status {
  running: boolean;
  busy: boolean;
  core: CoreKind | null;
  sidecar: boolean;
  since: number | null;
  /** Identity of the Mihomo run serving connection snapshots, once status is loaded. */
  connection_run_id?: number | null;
  error: string | null;
  mixed_port: number;
  bridged: string[];
  dropped: [string, string][];
  tun_active: boolean;
  /** Omitted before the first engine snapshot. */
  system_proxy_active?: boolean;
  warning: string | null;
  /** Disconnected, but the core stays for this many connections that go direct. */
  draining: number | null;
}

export type ShortcutAction = 'connect' | 'window';
/** The user's global shortcuts as saved (`control+alt+KeyK`), the ones the system did not
 *  give to Kova, and whether this is a Wayland session, where they are limited. */
export interface ShortcutView { connect: string | null; window: string | null; failed: ShortcutAction[]; wayland: boolean }

/** A newer Kova release. */
export interface UpdateInfo { version: string; date: string | null; body: string | null }

export interface UserInfo { upload: number; download: number; total: number; expire: number | null }

/** A header for subscription updates on the primary origin. */
export interface Header { name: string; value: string }

/** The profile id that stands for every profile's servers in one list. */
export const COMBINED = 'combined';

export type Source =
  | { kind: 'remote'; url: string; backup_urls?: string[]; user_agent: string | null; update_hours: number; via_proxy: boolean; headers?: Header[] }
  | { kind: 'local' };

export interface Profile {
  id: string;
  name: string;
  source: Source;
  format: 'clash' | 'sing-box' | 'xray' | 'links' | 'wireguard';
  core: CorePreference;
  node_count: number;
  usage: UserInfo | null;
  updated_at: number;
  warnings: string[];
  support_url: string | null;
  /** The provider's latest message, from the last update. */
  announce: string | null;
}

export interface NodeView {
  name: string;
  protocol: string;
  transport: string;
  server: string;
  port: number;
  mihomo: boolean;
  xray: boolean;
  speed_test: boolean;
  link: string | null;
}

/** One line of a server's details; `secret` values are shown only on request. */
export interface NodeDetailField { label: string; value: string; secret: boolean }
/** A server's details. `raw` is the masked JSON of kinds Kova doesn't model. */
export interface NodeDetails {
  name: string;
  fields: NodeDetailField[];
  raw: string | null;
  can_diagnose: boolean;
  can_test_udp: boolean;
}

export interface NodeDiagnosis {
  status: 'ok' | 'dns' | 'refused' | 'handshake' | 'stalled' | 'timeout' | 'failed' | 'unavailable';
  bytes: number;
}

export interface NodeSpeed extends NodeDiagnosis { mbps: number | null }

export const UDP_TEST_ENDPOINT = 'stun.cloudflare.com:3478';
export interface UdpTest {
  endpoint: string;
  status: 'passed' | 'no_reply' | 'unsupported';
  sent: number;
  received: number;
  latency_ms: number | null;
  timeout_ms: number;
}

export interface ProxyGroup { name: string; type: string; now: string; all: string[] }
export interface ProxyInfo { name: string; type: string; udp: boolean; alive: boolean; delay: number | null }
export interface ProxySnapshot { groups: ProxyGroup[]; proxies: Record<string, ProxyInfo> }

export interface Connection {
  id: string; host: string; dst: string; port: string; network: string; process: string;
  rule: string; chains: string[]; upload: number; download: number; start: string;
}
export interface ConnectionsSnapshot {
  upload_total: number; download_total: number; connections: Connection[];
  run_id: number | null;
  protected_programs: string[];
}

export interface CoreStatus { core: CoreKind; installed: string | null; latest: string | null }
export interface DeviceInfo { tv: boolean; camera: boolean; batteryFree?: boolean; maker?: string; fullScreen?: boolean }
export interface AuthorityPreview { id: string; authorities: number; name: string }
export type ProfileImport = { kind: 'added'; profile: Profile } | { kind: 'needs_consent'; preview: AuthorityPreview };
export interface BackupSummary { needs_password: boolean; kova: string | null; created: number | null; profiles: string[]; id: string | null; authorities: number }

export interface ExitInfo { ip: string; country: string; country_code: string; city: string; network: string }

export type EngineEvent =
  | ({ type: 'status' } & Status)
  | { type: 'traffic'; up: number; down: number; up_total: number; down_total: number }
  | { type: 'log'; source: string; level: string; message: string }
  | { type: 'memory'; bytes: number }
  | { type: 'profiles'; changed_id?: string | null }
  | { type: 'geodata' }
  | { type: 'node_speed'; run_id: string; index: number; result: NodeSpeed }
  | { type: 'delays'; delays: Record<string, number | null> }
  | { type: 'learned'; domain: string; route: Route; reason: string }
  | { type: 'notice'; text: string }
  | { type: 'suggested'; domain: string; route: Route; rule: string; origin: RuleOrigin };

export interface Snapshot { status: Status; settings: Settings; profiles: Profile[]; data_dir: string }

export const api = {
  getState: () => invoke<Snapshot>('get_state'),
  takeImportLink: () => invoke<string | null>('take_import_link'),
  pageVisible: (visible: boolean) => invoke<void>('page_visible', { visible }),
  connect: () => invoke<void>('connect'),
  disconnect: () => invoke<void>('disconnect'),
  saveSettings: (settings: Settings) => invoke<Settings>('save_settings', { settings }),
  beginProfileImport: (input: string, name?: string) => invoke<ProfileImport>('begin_profile_import', { input, name }),
  finishProfileImport: (id: string, allowAuthorities: boolean) => invoke<Profile>('finish_profile_import', { id, allowAuthorities }),
  cancelProfileImport: (id: string) => invoke<void>('cancel_profile_import', { id }),
  updateProfile: (id: string) => invoke<Profile>('update_profile', { id }),
  updateAllProfiles: () => invoke<[string, string][]>('update_all_profiles'),
  removeProfile: (id: string) => invoke<void>('remove_profile', { id }),
  setActiveProfile: (id: string) => invoke<void>('set_active_profile', { id }),
  setFavorites: (favorites: string[]) => invoke<string[]>('set_favorites', { favorites }),
  editProfile: (id: string, patch: Partial<{ name: string; core: CorePreference; url: string; backup_urls: string[]; user_agent: string; update_hours: number; via_proxy: boolean; headers: Header[] }>) =>
    invoke<Profile>('edit_profile', { id, patch }),
  getProfileContent: (id: string, forShare?: boolean) => invoke<string>('get_profile_content', { id, forShare }),
  saveProfileContent: (id: string, text: string) => invoke<void>('save_profile_content', { id, text }),
  profileNodes: (id: string) => invoke<NodeView[]>('profile_nodes', { id }),
  ruleServers: () => invoke<Record<string, string>>('rule_servers'),
  nodeDetails: (id: string, name: string) => invoke<NodeDetails>('node_details', { id, name }),
  diagnoseNode: (profileId: string, name: string) => invoke<NodeDiagnosis>('diagnose_node', { profileId, name }),
  testNodeSpeeds: (profileId: string, names: string[], runId: string) =>
    invoke<{ cancelled: boolean; results: NodeSpeed[] }>('test_node_speeds', { profileId, names, runId }),
  cancelNodeSpeeds: (runId: string) => invoke<void>('cancel_node_speeds', { runId }),
  testNodeUdp: (id: string, name: string) => invoke<UdpTest>('test_node_udp', { id, name }),
  getProxies: () => invoke<ProxySnapshot>('get_proxies'),
  selectProxy: (group: string, name: string) => invoke<void>('select_proxy', { group, name }),
  testDelays: (names?: string[]) => invoke<Record<string, number | null>>('test_delays', { names }),
  checkQuality: () => invoke<Quality>('check_quality'),
  getConnections: () => invoke<ConnectionsSnapshot>('get_connections'),
  runningPrograms: () => invoke<string[]>('running_programs'),
  /** PNG data URLs by lower-case program name; only programs an icon was found for. `paths` are .exe files picked with the dialog. */
  programIcons: (names: string[], paths: string[] = []) => invoke<Record<string, string>>('program_icons', { names, paths }),
  closeConnection: (id: string) => invoke<void>('close_connection', { id }),
  closeAllConnections: () => invoke<void>('close_all_connections'),
  coreStatus: (checkLatest: boolean) => invoke<CoreStatus[]>('core_status', { checkLatest }),
  installCore: (core: CoreKind) => invoke<string>('install_core', { core }),
  exitInfo: () => invoke<ExitInfo>('exit_info'),
  geodataInfo: () => invoke<GeoInfo>('geodata_info'),
  defaultCheckSites: () => invoke<CheckSite[]>('default_check_sites'),
  checkSite: (url: string) => invoke<SiteResult>('check_site', { url }),
  routeOf: (input: string) => invoke<RouteAnswer>('route_of', { input }),
  ruleHits: () => invoke<RuleHits>('rule_hits'),
  serviceStatus: () => invoke<ServiceView>('service_status'),
  serviceInstall: () => invoke<void>('service_install'),
  serviceUninstall: () => invoke<void>('service_uninstall'),
  /** `changed`: the installed data is other than before, or the connection was reloaded to take it up. */
  updateGeodata: () => invoke<GeoMarker & { changed: boolean }>('update_geodata'),
  windowAction: (action: 'minimize' | 'maximize' | 'hide') => invoke<void>('window_action', { action }),
  quit: () => invoke<void>('quit'),
  getShortcuts: () => invoke<ShortcutView>('get_shortcuts'),
  /** `keys` null clears it. */
  setShortcut: (action: ShortcutAction, keys: string | null) => invoke<ShortcutView>('set_shortcut', { action, keys }),
  /** Lets Kova's shortcuts go while a new one is recorded. */
  pauseShortcuts: (paused: boolean) => invoke<void>('pause_shortcuts', { paused }),
  checkUpdate: () => invoke<UpdateInfo | null>('check_update'),
  installUpdate: () => invoke<void>('install_update'),
  systemLanguage: () => invoke<string>('system_language'),
  platform: () => invoke<string>('platform'),
  deviceInfo: () => invoke<DeviceInfo>('device_info'),
  allowBackground: () => invoke<void>('allow_background'),
  openAutostart: () => invoke<void>('open_autostart'),
  setBarColor: (color: string) => invoke<void>('set_bar_color', { color }),
  setFullScreen: (on: boolean) => invoke<void>('set_full_screen', { on }),
  lastCrash: () => invoke<{ time: number; text: string } | null>('last_crash'),
  crashNotice: () => invoke<boolean>('crash_notice'),
  backupSave: (password: string | null, path: string | null, name: string) => invoke<boolean>('backup_save', { password, path, name }),
  backupOpen: (text: string, password: string | null) => invoke<BackupSummary>('backup_open', { text, password }),
  backupRestore: (id: string, withSettings: boolean, allowAuthorities: boolean) => invoke<{ added: number; skipped: number }>('backup_restore', { id, withSettings, allowAuthorities }),
  backupCancel: (id: string) => invoke<void>('backup_cancel', { id }),
  pickTextFile: () => invoke<string | null>('pick_text_file'),
  diagnose: () => invoke<Check[]>('diagnose'),
  privacyCheck: () => invoke<Check[]>('privacy_check'),
  speedTest: () => invoke<{ through_kova: number | null; direct: number | null }>('speed_test'),
  lanAddress: () => invoke<string | null>('lan_address'),
  receiveStart: () => invoke<{ url: string; id: string }>('receive_start'),
  receiveStop: (id: string) => invoke<void>('receive_stop', { id }),
  receiveFinish: (session: string, id: string, allowAuthorities: boolean) => invoke<Profile>('receive_finish', { session, id, allowAuthorities }),
  vpnApps: () => invoke<{ apps: VpnApp[] }>('vpn_apps'),
  openVpnSettings: () => invoke<void>('open_vpn_settings'),
  learnedSites: () => invoke<Learned[]>('learned_sites'),
  forgetLearned: (domain: string) => invoke<void>('forget_learned', { domain }),
  keepLearned: (domain: string) => invoke<Settings>('keep_learned', { domain }),
  clearLearned: () => invoke<void>('clear_learned'),
  smartSuggestions: () => invoke<Suggestion[]>('smart_suggestions'),
  acceptSuggestion: (domain: string) => invoke<Settings>('accept_suggestion', { domain }),
  dismissSuggestion: (domain: string) => invoke<void>('dismiss_suggestion', { domain }),
};

/** Tauri rejects with the serialised error string; make sure we always show text. */
/** An error from the engine, in plain words in the interface's language. */
export function errText(e: unknown, context?: 'udp'): string {
  return friendly(typeof e === 'string' ? e : e instanceof Error ? e.message : String(e), context);
}

/** One connection to the latency test address, then ten requests over it. Times in ms; loss in percent. */
export interface Quality {
  /** The first request, which also sets up the connection. */
  connect: number | null;
  sent: number;
  answered: number;
  min: number | null;
  median: number | null;
  avg: number | null;
  max: number | null;
  jitter: number | null;
  loss: number;
  proxied: boolean;
}
