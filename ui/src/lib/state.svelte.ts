// Global reactive state, fed by commands and the engine's event stream.

import { listen } from '@tauri-apps/api/event';
import { friendly } from './errors';
import { enableTvNavigation } from './tvnav';
import { api, COMBINED, errText, type CoreStatus, type EngineEvent, type NodeSpeed, type NodeView, type Profile, type ProxySnapshot, type Rule, type RuleHits, type Settings, type Status, type UpdateInfo, type DeviceInfo, type UdpTest } from './api';
import { canRouteProgram, currentProgramProtection, programKey, routeProgram, rulesForProgram, type ProgramTarget } from './connection-programs';
import { sameRules } from './rulelist';
import { i18n, isRtl, resolveLang, t, tn } from './i18n.svelte';
import { resolveTheme } from './themes';
import { preset, resolve, type Form, type Layout, type Preset } from './layout';
import { applyLook, type Look } from './look';
import { loadPicture, type Picture } from './pictures';
import { serverId } from './rule-targets';

export type View = 'dashboard' | 'proxies' | 'profiles' | 'connections' | 'rules' | 'check' | 'logs' | 'settings';
export interface LogLine { id: number; time: string; source: string; level: string; message: string }

const HISTORY = 60;
const MAX_LOGS = 1500;

type Core = Settings['core'];
type ProgramRouteChoice = { rule: Rule; saved: Rule[] };
type UdpTestState = { profileId: string; name: string; generation: number; detailsKey: string } & (
  | { kind: 'pending' }
  | { kind: 'result'; result: UdpTest }
  | { kind: 'error'; error: unknown }
);

/** The fields of `core` that differ from `saved`, or null when none does. */
function coreChanges(saved: Core, core: Core): Partial<Core> | null {
  const changed: Record<string, unknown> = {};
  for (const k of Object.keys(core) as (keyof Core)[]) {
    const same = k === 'custom_rules'
      ? sameRules(core[k], saved[k])
      : JSON.stringify(core[k]) === JSON.stringify(saved[k]);
    if (!same) changed[k] = core[k];
  }
  return Object.keys(changed).length ? (changed as Partial<Core>) : null;
}

function readFlagsChoice(): boolean | null {
  try {
    const v = localStorage.getItem('kova.flags');
    return v === '1' ? true : v === '0' ? false : null;
  } catch {
    return null;
  }
}

// Inputs to profile_nodes that can change without a profile event.
function nodeSource(settings: Settings | null) {
  return JSON.stringify([
    settings?.active_profile, settings?.active_profile === COMBINED ? settings.combined_skip : null,
    settings?.core.hidden_countries, settings?.core.hidden_protocols,
  ]);
}

class AppState {
  ready = $state(false);
  view = $state<View>('dashboard');
  /** One-shot: the group the Proxies page opens on, set by a window that sends the user there. */
  proxiesGroup = $state<string | null>(null);
  status = $state<Status>({ running: false, busy: false, core: null, sidecar: false, since: null, error: null, mixed_port: 7890, bridged: [], dropped: [], tun_active: false, warning: null, draining: null });
  private settingsValue = $state<Settings | null>(null);
  private programRouteChoices = new Map<string, ProgramRouteChoice>();
  private savingProgramRoutes = new Set<ProgramRouteChoice>();

  get settings(): Settings | null {
    return this.settingsValue;
  }

  set settings(next: Settings | null) {
    for (const [key, choice] of this.programRouteChoices) {
      const rules = rulesForProgram(next?.core.custom_rules ?? [], key);
      // A rules save shows its changes optimistically. Keep its markers until
      // the save confirms them, including if it has to restore the previous settings.
      if (next && (sameRules(rules, choice.saved)
        || (this.savingProgramRoutes.has(choice) && sameRules(rules, [choice.rule])))) continue;
      this.programRouteChoices.delete(key);
    }
    if (this.pendingNodes && nodeSource(next) !== nodeSource(this.settingsValue)) this.pendingNodes = null;
    this.settingsValue = next;
  }

  /** Edits made on the Rules tab that are not applied yet, as the `core` settings they
   *  change. Any change to the core restarts the connection, so these wait for Apply and
   *  are then saved together, with a single restart. */
  rulesDraft = $state<Partial<Core> | null>(null);
  private rulesDiscardRevision = 0;
  /** Flag emoji instead of country codes: the choice on this device. Unset, flags show:
   *  the bundled font draws them on Windows too. */
  flagsChoice = $state<boolean | null>(readFlagsChoice());
  get flags(): boolean {
    return this.flagsChoice ?? true;
  }
  setFlags(on: boolean) {
    this.flagsChoice = on;
    try { localStorage.setItem('kova.flags', on ? '1' : '0'); } catch { /* storage may be blocked */ }
  }
  private rulesApply = $state.raw<Promise<boolean> | null>(null);
  get applyingRules(): boolean {
    return this.rulesApply !== null;
  }
  profiles = $state<Profile[]>([]);
  dataDir = $state('');

  down = $state<number[]>(Array(HISTORY).fill(0));
  up = $state<number[]>(Array(HISTORY).fill(0));
  downTotal = $state(0);
  upTotal = $state(0);
  memory = $state(0);

  logs = $state<LogLine[]>([]);
  logsPaused = $state(false);
  private logSeq = 0;

  proxies = $state<ProxySnapshot>({ groups: [], proxies: {} });
  /** Protocol details of the active profile's nodes, by name. */
  nodes = $state<Record<string, NodeView>>({});
  delays = $state<Record<string, number | null>>({});
  testing = $state<Set<string>>(new Set());
  private delayRun = 0;
  private proxyRevision = 0;
  private pendingNodes: ReturnType<typeof api.profileNodes> | null = null;
  private pendingProfiles: ReturnType<typeof api.getState> | null = null;
  /** Details and UDP invalidate on every profile event. Speed tests track only their source. */
  profileConfigGeneration = $state(0);
  nodeSpeedGeneration = $state(0);
  /** Keep the test slot until the command settles, even if its dialog closes. */
  diagnosingNode = $state(false);
  nodeSpeedRun = $state.raw<{ id: string; record: (index: number, result: NodeSpeed) => void } | null>(null);
  /** One UDP test across dialog openings. Starting another replaces the previous result. */
  udpTest = $state.raw<UdpTestState | null>(null);

  /** A newer Kova release, once found. */
  update = $state.raw<UpdateInfo | null>(null);
  /** Download progress 0..1 while installing an update; `null` when idle. */
  updateProgress = $state<number | null>(null);
  checkingUpdate = $state(false);

  /** The "Add profile" dialog, openable from any view. */
  importOpen = $state(false);
  /** What a kova:// link asked to import, for the dialog to start with. */
  importLink = $state<string | null>(null);

  toast = $state<string | null>(null);
  private toastTimer: ReturnType<typeof setTimeout> | undefined;
  coresVersion = $state(0);
  /** Counts routing-data updates, successful or not. */
  geodataVersion = $state(0);
  /** Running on a phone (Android): no window, tray, system proxy or in-app updates. */
  mobile = $state(false);
  /** The operating system: "windows", "linux", "macos", "android", ... */
  platform = $state('');
  /** Android TV: navigated with a remote, no touch, usually no camera. */
  tv = $state(false);
  camera = $state(true);
  /** Android: battery saving leaves Kova alone (it may stop the VPN otherwise). */
  batteryFree = $state(true);
  /** Android: the phone's maker, lower case, for its own background settings. */
  maker = $state('');
  /** Android: the status and navigation bars are hidden. */
  fullScreen = $state(false);
  /** A connect or disconnect the user started is under way. On Android that includes
   *  the permission dialog and opening the VPN, before the engine reports busy. */
  toggling = $state(false);
  /** Phone: the page list, opened from the title bar, is showing. */
  navOpen = $state(false);
  /** Bumped whenever smart routing learns a site, so lists can reload. */
  learnedVersion = $state(0);
  /** Smart-routing suggestions waiting for an answer, for the Rules badge. */
  suggestionCount = $state(0);
  /** The system's display language, used when the language setting is "system". */
  private systemLang = navigator.language;

  // Android's back gesture steps back through the page's history, and only leaves the
  // app when there is none. So each step back should undo (opening a page, the menu,
  // a dialog) adds a history entry together with how to undo it.
  private backSteps: (() => void)[] = [];
  /** Pops caused by dropBack, still to come, which mean nothing to undo. */
  private ignorePops = 0;
  /** Entries pushed while such a pop was still on its way. history.back() is
   *  asynchronous: an entry pushed before it lands would be the one it removes. */
  private deferredPushes = 0;
  private readonly closeNavStep = () => {
    this.navOpen = false;
  };

  /** Make the next back gesture run `undo`. */
  pushBack(undo: () => void) {
    if (!this.mobile) return;
    this.backSteps.push(undo);
    if (this.ignorePops > 0) this.deferredPushes++;
    else history.pushState(null, '');
  }

  /** Forget a step that was undone some other way (a dialog closed with its button). */
  dropBack(undo: () => void) {
    const i = this.backSteps.lastIndexOf(undo);
    if (i < 0) return;
    this.backSteps.splice(i, 1);
    if (this.deferredPushes > 0) {
      // Its entry was never pushed.
      this.deferredPushes--;
      return;
    }
    this.ignorePops++;
    history.back();
  }

  private onPopState = () => {
    if (this.ignorePops > 0) {
      this.ignorePops--;
      if (this.ignorePops === 0) {
        for (; this.deferredPushes > 0; this.deferredPushes--) history.pushState(null, '');
      }
      return;
    }
    this.backSteps.pop()?.();
  };

  /** Show a page; back returns to the one before. */
  go(view: View) {
    const from = this.view;
    if (this.navOpen && view === from) {
      // The page already showing: just close the menu.
      this.closeNav();
      return;
    }
    if (this.navOpen) {
      // Chosen from the menu: the menu's step becomes the page's.
      this.navOpen = false;
      const i = this.backSteps.lastIndexOf(this.closeNavStep);
      if (i >= 0) this.backSteps[i] = () => (this.view = from);
    } else if (view !== from) {
      this.pushBack(() => (this.view = from));
    }
    this.view = view;
  }

  openNav() {
    this.navOpen = true;
    this.pushBack(this.closeNavStep);
  }

  closeNav() {
    this.navOpen = false;
    this.dropBack(this.closeNavStep);
  }

  /** The cores and their versions, kept between visits to Settings so the card doesn't
   * fill in (and push the cards below it) every time it opens. */
  cores = $state<CoreStatus[]>([]);

  /** Blob URLs of the look's kept pictures, by file name. */
  pictureUrls = $state<Record<string, string>>({});
  private loadingPictures = new Set<string>();

  /** A kept picture's URL; starts loading it the first time and gives undefined till then. */
  pictureUrl(file: string | undefined): string | undefined {
    if (!file) return undefined;
    const url = this.pictureUrls[file];
    if (url || this.loadingPictures.has(file)) return url;
    this.loadingPictures.add(file);
    loadPicture(file).then(
      (u) => { this.pictureUrls = { ...this.pictureUrls, [file]: u }; },
      () => { /* gone from the folder: nothing to show */ },
    );
    return undefined;
  }

  /** The picture behind the window now: the open tab's own, or the one behind every tab. */
  get backdrop(): Picture | undefined {
    const p = this.settings?.look?.pictures ?? {};
    return p[`tab-${this.view}` as keyof typeof p] ?? p[this.mobile ? 'app-phone' : 'app'];
  }

  /** Custom CSS switched off until Kova restarts (Ctrl+Shift+K). */
  cssOff = $state(false);
  /** New custom CSS on trial: undone unless kept before the countdown ends. */
  cssTrial = $state<{ previous: string | null; left: number } | null>(null);
  private cssTimer: ReturnType<typeof setInterval> | undefined;

  tryCss(css: string) {
    const previous = this.cssTrial ? this.cssTrial.previous : (this.settings?.look?.css ?? null);
    void this.saveLook((l) => { if (css.trim()) l.css = css; else delete l.css; });
    this.cssTrial = { previous, left: 15 };
    clearInterval(this.cssTimer);
    this.cssTimer = setInterval(() => {
      if (!this.cssTrial) return clearInterval(this.cssTimer);
      if (this.cssTrial.left <= 1) this.undoCss();
      else this.cssTrial = { ...this.cssTrial, left: this.cssTrial.left - 1 };
    }, 1000);
  }

  keepCss() {
    clearInterval(this.cssTimer);
    this.cssTrial = null;
  }

  undoCss() {
    clearInterval(this.cssTimer);
    const previous = this.cssTrial?.previous ?? null;
    this.cssTrial = null;
    void this.saveLook((l) => { if (previous) l.css = previous; else delete l.css; }, t('Custom CSS undone'));
  }

  toggleCssOff() {
    this.cssOff = !this.cssOff;
    this.applyTheme();
    this.notify(this.cssOff ? t('Custom CSS off until Kova restarts') : t('Custom CSS on'));
  }

  /** The text colour was changed so it stays readable on the user's card colour. */
  lookAdjusted = $state(false);

  /** Shows a change to the look at once without saving it (while a slider moves). */
  previewLook(patch: (l: Look) => void) {
    if (!this.settings) return;
    const look: Look = JSON.parse(JSON.stringify(this.settings.look ?? {}));
    patch(look);
    this.settings = { ...this.settings, look };
    this.applyTheme();
  }

  saveLook(patch: (l: Look) => void, ok?: string) {
    return this.saveSettings((x) => {
      const look: Look = { ...(x.look ?? {}) };
      patch(look);
      x.look = look;
    }, ok);
  }

  /** Arranging tabs and Dashboard cards. */
  editingLayout = $state(false);

  /** Phones and desktops each keep their own layout. */
  get form(): Form {
    return this.mobile ? 'phone' : 'desktop';
  }

  get layout(): Layout {
    return resolve(this.settings?.layout?.[this.form], this.form);
  }

  saveLayout(l: Layout) {
    const form = this.form;
    return this.saveSettings((x) => { x.layout = { ...(x.layout ?? {}), [form]: l }; });
  }

  applyPreset(p: Preset) {
    return this.saveLayout(preset(p, this.form));
  }

  get activeProfile(): Profile | undefined {
    const id = this.settings?.active_profile;
    if (id === COMBINED) return this.combinedProfile;
    return this.profiles.find((p) => p.id === id);
  }

  /** The profiles in the combined list. */
  get combinedMembers(): Profile[] {
    const skip = this.settings?.combined_skip ?? [];
    return this.profiles.filter((p) => !skip.includes(p.id));
  }

  /** The combined list, shaped like a profile for the places that show the active one. */
  get combinedProfile(): Profile {
    const members = this.combinedMembers;
    return {
      id: COMBINED, name: t('All profiles'), source: { kind: 'local' }, format: 'links', core: 'auto',
      node_count: members.reduce((n, p) => n + p.node_count, 0), usage: null, updated_at: 0, warnings: [], support_url: null, announce: null,
    };
  }

  private async openImportLink() {
    const link = await api.takeImportLink().catch(() => null);
    if (!link) return;
    this.importLink = link;
    this.importOpen = false;
    // Reopened on the next tick so a dialog already showing starts over with the link.
    setTimeout(() => (this.importOpen = true));
  }

  async countSuggestions() {
    this.suggestionCount = (await api.smartSuggestions().catch(() => [])).length;
  }

  private statusRevision = 0;

  async init() {
    const snap = await api.getState();
    this.status = snap.status;
    this.settings = snap.settings;
    this.profiles = snap.profiles;
    void this.countSuggestions();
    this.dataDir = snap.data_dir;
    this.platform = await api.platform().catch(() => '');
    this.mobile = ['android', 'ios'].includes(this.platform);
    if (this.mobile) {
      await this.refreshDevice();
      if (this.tv) enableTvNavigation();
    }
    this.systemLang = await api.systemLanguage().catch(() => navigator.language);
    this.applyTheme();
    await listen<EngineEvent>('engine', (e) => this.onEvent(e.payload));
    await listen<string>('toast', (e) => this.notify(friendly(e.payload)));
    await listen<Settings>('settings-changed', (e) => { this.settings = e.payload; this.applyTheme(); });
    await listen('cores-changed', () => { this.coresVersion++; });
    // A kova:// link, such as "Add to Kova" on a subscription page. One that started
    // Kova is waiting already.
    await listen('import-link', () => void this.openImportLink());
    void this.openImportLink();

    // Catch status changes between the initial snapshot and the engine subscription.
    // An event received during this read already supplies the current status.
    const revision = this.statusRevision;
    const status = await api.getState().then((s) => s.status).catch(() => null);
    if (status && revision === this.statusRevision) this.onEvent({ type: 'status', ...status });
    matchMedia('(prefers-color-scheme: light)').addEventListener('change', () => this.applyTheme());
    window.addEventListener('popstate', this.onPopState);
    // Hidden (tray, background app), the engine stops sending per-second figures.
    document.addEventListener('visibilitychange', () => {
      void api.pageVisible(!document.hidden).catch(() => {});
      // Back from Android's battery settings: see what was chosen there.
      if (!document.hidden && this.mobile) void this.refreshDevice();
    });
    // A crash closed Kova last time: say so once, so it can be reported.
    if (await api.crashNotice().catch(() => false)) this.notify(t('Kova closed unexpectedly last time. Copy report in Logs includes what happened.'));
    this.ready = true;
    void this.refreshProxies();
    if (this.settings?.check_updates) setTimeout(() => void this.checkForUpdate(true), 5000);
    // Kova often runs in the tray for weeks: look again once a day, and say so when a
    // new version turns up.
    setInterval(async () => {
      if (!this.settings?.check_updates || this.update) return;
      const found = await this.checkForUpdate(true);
      if (found) this.notify(t('Kova {version} is available', { version: found.version }));
    }, 24 * 3600 * 1000);
  }

  private onEvent(e: EngineEvent) {
    switch (e.type) {
      case 'status': {
        this.statusRevision++;
        const { type: _, ...s } = e;
        const was = this.status.running;
        const oldError = this.status.error;
        this.status = s;
        if (was !== s.running) void this.refreshProxies();
        // Measure every node right after connecting so latency is visible and url-test groups settle.
        if (!was && s.running) setTimeout(() => void this.testDelays(undefined, true), 1200);
        if (s.error && !s.busy && s.error !== oldError) this.notify(friendly(s.error));
        break;
      }
      case 'traffic':
        this.down = [...this.down.slice(1), e.down];
        this.up = [...this.up.slice(1), e.up];
        this.downTotal = e.down_total;
        this.upTotal = e.up_total;
        break;
      case 'memory':
        this.memory = e.bytes;
        break;
      case 'log':
        if (this.logsPaused) break;
        this.logs.push({ id: this.logSeq++, time: new Date().toTimeString().slice(0, 8), source: e.source, level: normaliseLevel(e.level), message: e.message });
        if (this.logs.length > MAX_LOGS) this.logs.splice(0, this.logs.length - MAX_LOGS);
        break;
      case 'profiles': {
        const active = this.settings?.active_profile;
        const id = e.changed_id;
        if (id == null || id === active || (active === COMBINED && !this.settings?.combined_skip?.includes(id))) {
          this.nodeSpeedGeneration++;
          this.pendingNodes = null;
        }
        this.invalidateProfileConfig();
        this.pendingProfiles = this.profileSnapshot();
        void this.refreshProxies();
        break;
      }
      case 'geodata':
        this.geodataVersion++;
        break;
      case 'node_speed':
        if (this.nodeSpeedRun?.id === e.run_id) this.nodeSpeedRun.record(e.index, e.result);
        break;
      case 'delays': {
        // Results stream in while a test runs: each server stops showing "…" as it answers.
        this.delays = { ...this.delays, ...e.delays };
        const still = new Set(this.testing);
        Object.keys(e.delays).forEach((n) => still.delete(n));
        this.testing = still;
        break;
      }
      case 'learned':
        this.learnedVersion++;
        this.notify(e.route === 'proxy'
          ? t('{domain} is blocked here; it now goes through the proxy', { domain: e.domain })
          : t('{domain} refuses the proxy; it now goes direct', { domain: e.domain }));
        break;
      case 'notice':
        this.notify(friendly(e.text));
        break;
      case 'suggested':
        this.learnedVersion++;
        void this.countSuggestions();
        if (e.origin === 'site-check') this.notify(t('{domain} opens only directly. See Rules → Smart routing', { domain: e.domain }));
        else this.notify(e.route === 'proxy'
          ? t('{domain} is blocked direct, but a rule sends it there. See Rules → Smart routing', { domain: e.domain })
          : t('{domain} doesn’t open through the proxy, but a rule sends it there. See Rules → Smart routing', { domain: e.domain }));
        break;
    }
  }

  notify(msg: string) {
    this.toast = msg;
    clearTimeout(this.toastTimer);
    this.toastTimer = setTimeout(() => (this.toast = null), 3200);
  }

  /** Run an action, turning failures into a toast. Returns undefined on failure. */
  async run<T>(fn: () => Promise<T>, ok?: string | ((v: T) => string)): Promise<T | undefined> {
    try {
      const v = await fn();
      if (ok) this.notify(typeof ok === 'string' ? ok : ok(v));
      return v;
    } catch (e) {
      this.notify(errText(e));
      return undefined;
    }
  }

  private saveQueue: Promise<void> = Promise.resolve();
  private saveSeq = 0;

  /** Apply `patch` on screen at once, then save. Saves run one after another, each
   *  sending everything changed so far, and only the newest result is shown, so quick
   *  successive changes can't undo each other on screen or restart the core in parallel. */
  async saveSettings(patch: (s: Settings) => void, ok?: string) {
    if (!this.settings) return;
    const next: Settings = JSON.parse(JSON.stringify(this.settings));
    patch(next);
    // Changing the combined list can replace a same-named server without a profiles event.
    const combinedChanged = JSON.stringify(next.combined_skip) !== JSON.stringify(this.settings.combined_skip);
    const source = nodeSource(next);
    const sourceChanged = source !== nodeSource(this.settings);
    if (combinedChanged) this.invalidateProfileConfig();
    this.settings = next;
    this.applyTheme();
    const mine = ++this.saveSeq;
    const job = this.saveQueue.then(async () => {
      // The optimistic snapshot includes earlier queued edits. A profiles event
      // can replace this.settings before this job gets its turn.
      const toSend = next;
      const saved = await this.run(() => api.saveSettings(toSend), ok);
      if (combinedChanged) this.invalidateProfileConfig();
      // A poll during the optimistic update may still have read the old settings.
      if (sourceChanged && source === nodeSource(this.settings)) this.pendingNodes = null;
      if (mine === this.saveSeq) {
        // On failure the engine may still have stored the change (it saves before
        // restarting the core), so show what it actually holds rather than guessing.
        const current = saved ?? (await api.getState().then((s) => s.settings).catch(() => toSend));
        if (mine === this.saveSeq) {
          this.settings = current;
          this.applyTheme();
        }
      }
      return saved;
    });
    this.saveQueue = job.then(() => {}, () => {});
    return job;
  }

  /** The settings with the Rules edits that wait for Apply on top: what the Rules tab shows. */
  get ruleSettings(): Settings | null {
    const s = this.settings;
    if (!s || !this.rulesDraft) return s;
    return { ...s, core: { ...s.core, ...this.rulesDraft } };
  }

  /** How often each of the user's rules took a connection, read by the Rules page while it
   *  is open and connected; null when it isn't known. */
  ruleHits = $state.raw<RuleHits | null>(null);

  /** The count of rule `i` of the list the Rules tab shows: a number, null when the running
   *  core has none for it (it is switched off there, or the core doesn't count), or
   *  undefined when counts are not shown, or the running rule at that place is another one
   *  (an edit that waits for Apply). */
  hitsAt(i: number): number | null | undefined {
    const hits = this.ruleHits;
    const rule = this.ruleSettings?.core.custom_rules[i];
    if (hits?.kind !== 'counts' || !rule) return undefined;
    const running = hits.rules[i];
    if (!running || running.rule.kind !== rule.kind || running.rule.value !== rule.value || running.rule.target !== rule.target) return undefined;
    if ((serverId(running.rule.server) ?? running.rule.server) !== (serverId(rule.server) ?? rule.server)) return undefined;
    return running.hits;
  }

  /** Change settings from the Rules tab without saving: the change shows at once and
   *  waits for `applyRules`. Undoing every edit leaves nothing waiting. */
  stageRules(patch: (x: Settings) => void, editedProgram?: string) {
    const saved = this.settings;
    const shown = this.ruleSettings;
    if (!saved || !shown) return;
    const next: Settings = JSON.parse(JSON.stringify(shown));
    patch(next);
    // An explicit choice in Route an app takes ownership even if it matches the draft.
    const key = editedProgram === undefined ? null : programKey(editedProgram);
    if (key !== null) this.programRouteChoices.delete(key);
    this.pruneProgramRoutes(next.core.custom_rules);
    this.rulesDraft = coreChanges(saved.core, next.core);
  }

  stageProgramRoute(name: string, target: ProgramTarget) {
    const key = programKey(name);
    const settings = this.settings;
    if (!settings || this.applyingRules || key === null || !canRouteProgram(name)) return;
    this.stageRules((x) => { x.core.custom_rules = routeProgram(x.core.custom_rules, name, target); }, name);
    if (target === 'DIRECT') return;
    const [rule] = rulesForProgram(this.rulesDraft?.custom_rules ?? [], key);
    const saved = rulesForProgram(settings.core.custom_rules, key);
    if (rule && !sameRules(saved, [rule])) {
      this.programRouteChoices.set(key, { rule: { ...rule }, saved: saved.map((r) => ({ ...r })) });
    }
  }

  private pruneProgramRoutes(rules: readonly Rule[]) {
    for (const [key, choice] of this.programRouteChoices) {
      if (!sameRules(rulesForProgram(rules, key), [choice.rule])) this.programRouteChoices.delete(key);
    }
  }

  discardRules() {
    this.rulesDiscardRevision++;
    this.rulesDraft = null;
    this.programRouteChoices.clear();
  }

  /** Save the waiting Rules edits in one go. True once all edits are confirmed saved. */
  applyRules(notify = true): Promise<boolean> {
    if (this.rulesApply) return this.rulesApply;
    const draft = this.rulesDraft;
    if (!draft) return Promise.resolve(true);
    this.rulesApply = this.saveRules(draft, notify).finally(() => { this.rulesApply = null; });
    return this.rulesApply;
  }

  private async saveRules(draft: Partial<Core>, notify: boolean): Promise<boolean> {
    const { busy, running, core, connection_run_id: runId } = this.status;
    if (this.programRouteChoices.size && (busy || (running && core === 'mihomo'))) {
      const snapshot = busy || runId == null ? null : await api.getConnections().catch(() => null);
      if (draft !== this.rulesDraft) return false;
      // A settings update can retire a marker while the snapshot is in flight.
      if (this.programRouteChoices.size) {
        const status = this.status;
        const protection = currentProgramProtection(status.connection_run_id, snapshot);
        if (status.busy || !status.running || status.core !== 'mihomo' || status.connection_run_id !== runId || protection === null) {
          this.notify(t('Waiting for current program routes.'));
          return false;
        }
        for (const [key, choice] of this.programRouteChoices) {
          if (!protection.has(key)) continue;
          this.notify(t('Kova’s Direct rule takes priority for {name}.', { name: choice.rule.value }));
          return false;
        }
      }
    }

    const changes = JSON.parse(JSON.stringify(draft)) as Partial<Core>;
    const discardRevision = this.rulesDiscardRevision;
    const submitted = new Map(this.programRouteChoices);
    this.savingProgramRoutes = new Set(submitted.values());
    const saved = await this.saveSettings((x) => Object.assign(x.core, changes))
      .finally(() => this.savingProgramRoutes.clear());
    if (discardRevision !== this.rulesDiscardRevision) return false;
    if (saved) {
      for (const [key, choice] of submitted) {
        if (this.programRouteChoices.get(key) === choice
          && sameRules(rulesForProgram(saved.core.custom_rules, key), [choice.rule])) this.programRouteChoices.delete(key);
      }
    }
    const pending = { ...changes, ...this.rulesDraft };
    // A failed save can still change the engine's in-memory settings. Keep the
    // draft until a successful save confirms the values.
    this.rulesDraft = saved ? coreChanges(saved.core, { ...saved.core, ...pending }) : pending;
    this.pruneProgramRoutes(this.rulesDraft?.custom_rules ?? []);
    if (!saved) return false;
    if (this.rulesDraft) {
      this.notify(t('Changes are not applied yet.'));
      return false;
    }
    if (notify) this.notify(t('Rules applied'));
    return true;
  }

  /** Apply the theme and language settings to the page. */
  async refreshDevice() {
    const d = await api.deviceInfo().catch(() => ({ tv: false, camera: true }) as DeviceInfo);
    this.tv = d.tv;
    this.camera = d.camera;
    this.batteryFree = d.batteryFree ?? true;
    this.maker = d.maker ?? '';
    this.fullScreen = d.fullScreen ?? false;
  }

  applyTheme() {
    const theme = resolveTheme(this.settings?.theme);
    if (theme.id === 'dark') document.documentElement.removeAttribute('data-theme');
    else document.documentElement.setAttribute('data-theme', theme.id);
    this.lookAdjusted = applyLook(this.settings?.look).adjusted;
    // The user's CSS goes last in the page, so it wins over Kova's own.
    let style = document.getElementById('kova-user-css');
    if (!style) {
      style = document.createElement('style');
      style.id = 'kova-user-css';
    }
    const css = this.cssOff ? '' : (this.settings?.look?.css ?? '');
    if (style.textContent !== css) style.textContent = css;
    document.head.appendChild(style);
    i18n.lang = resolveLang(this.settings?.language, this.systemLang);
    document.documentElement.lang = i18n.lang;
    document.documentElement.dir = isRtl(i18n.lang) ? 'rtl' : 'ltr';
    if (this.platform === 'android') this.syncBars();
  }

  private barColor = '';
  /** Android: the area behind the status and navigation bars takes the page's colour. */
  private syncBars() {
    // The new theme's colours apply on the next frame.
    requestAnimationFrame(() => {
      const m = getComputedStyle(document.body).backgroundColor.match(/\d+(\.\d+)?/g);
      if (!m || m.length < 3) return;
      const hex = '#' + m.slice(0, 3).map((n) => Math.round(Number(n)).toString(16).padStart(2, '0')).join('');
      if (hex === this.barColor) return;
      this.barColor = hex;
      api.setBarColor(hex).catch(() => { this.barColor = ''; });
    });
  }

  async toggleConnection() {
    if (this.status.busy || this.toggling) return;
    this.toggling = true;
    try {
      if (this.status.running) await this.run(() => api.disconnect());
      else if (await this.applyRules(false) && !this.rulesDraft) await this.run(() => api.connect());
    } finally {
      this.toggling = false;
    }
  }

  /** Stop the core that stayed for direct connections after a disconnect. */
  async disconnectNow() {
    if (this.status.busy || this.toggling) return;
    this.toggling = true;
    try {
      await this.run(() => api.disconnect());
    } finally {
      this.toggling = false;
    }
  }

  async checkForUpdate(silent = false) {
    this.checkingUpdate = true;
    try {
      this.update = await api.checkUpdate();
      if (!silent) this.notify(this.update ? t('Kova {version} is available', { version: this.update.version }) : t('Kova is up to date'));
    } catch (e) {
      if (!silent) this.notify(t('Could not check for updates: {error}', { error: errText(e) }));
    }
    this.checkingUpdate = false;
    return this.update;
  }

  /** Download, install and restart (Kova disconnects first). */
  async installUpdate() {
    if (!this.update || this.updateProgress !== null) return;
    this.updateProgress = 0;
    const stop = await listen<number>('update-progress', (e) => (this.updateProgress = e.payload));
    try {
      await api.installUpdate();
      // Android's installer is now in front; should the user back out of it, the
      // button is there again.
      if (this.mobile) setTimeout(() => (this.updateProgress = null), 4000);
    } catch (e) {
      this.notify(t('The update failed: {error}', { error: errText(e) }));
      this.updateProgress = null;
    } finally {
      stop();
    }
  }

  private async profileSnapshot() {
    // A snapshot read during a save can arrive after it and undo optimistic
    // changes. Repeat if another edit was queued while reading.
    for (;;) {
      const saves = this.saveQueue;
      await saves;
      const snapshot = await api.getState();
      if (saves === this.saveQueue) return snapshot;
    }
  }

  async refreshProxies() {
    const revision = ++this.proxyRevision;
    // Polls and status changes must also wait for the new active profile.
    if (this.pendingProfiles) {
      const snapshot = await this.pendingProfiles.catch(() => null);
      if (revision !== this.proxyRevision) return;
      this.pendingProfiles = null;
      if (!snapshot) return;
      if (snapshot.settings.active_profile !== this.settings?.active_profile) this.nodes = {};
      this.profiles = snapshot.profiles;
      this.settings = snapshot.settings;
    }
    const id = this.settings?.active_profile;
    // Slow metadata reads can span several live proxy polls. Only a source
    // change supersedes the request, and only its owner can release the slot.
    if (!id) {
      this.nodes = {};
    } else if (!this.pendingNodes) {
      const request = api.profileNodes(id);
      this.pendingNodes = request;
      void request.then((list) => {
        if (this.pendingNodes !== request || id !== this.settings?.active_profile) return;
        this.nodes = Object.fromEntries(list.map((n) => [n.name, n]));
      }).catch(() => {}).finally(() => {
        if (this.pendingNodes === request) this.pendingNodes = null;
      });
    }
    try {
      const snap = await api.getProxies();
      if (revision !== this.proxyRevision || id !== this.settings?.active_profile) return;
      this.proxies = snap;
      const d: Record<string, number | null> = { ...this.delays };
      for (const [name, p] of Object.entries(snap.proxies)) if (p.delay != null) d[name] = p.delay;
      this.delays = d;
    } catch {
      /* no profile yet */
    }
  }

  async testDelays(names?: string[], silent = false) {
    const run = ++this.delayRun;
    const targets = names ?? Object.keys(this.proxies.proxies);
    this.testing = new Set(targets);
    let res: Record<string, number | null> | undefined;
    try {
      res = await api.testDelays(names);
    } catch (e) {
      if (!silent && run === this.delayRun) this.notify(errText(e));
    }
    // A newer test replaced this one: it owns the "…" marks and says the result.
    if (run !== this.delayRun) return;
    const still = new Set(this.testing);
    targets.forEach((n) => still.delete(n));
    this.testing = still;
    if (res) {
      this.delays = { ...this.delays, ...res };
      void this.refreshProxies();
      if (silent) return;
      const ok = Object.values(res).filter((v) => v != null) as number[];
      this.notify(ok.length ? tn(Object.keys(res).length, 'Tested {n} node · fastest {ms} ms', 'Tested {n} nodes · fastest {ms} ms', { ms: Math.min(...ok) }) : t('No node answered the latency test'));
    }
  }

  private invalidateProfileConfig() {
    this.profileConfigGeneration++;
    // The RPC still owns the test slot until it settles.
    if (this.udpTest?.kind !== 'pending') this.udpTest = null;
  }

  get nodeTestRestriction() {
    const { tun_active, running, busy } = this.status;
    if (tun_active || (!this.mobile && busy && this.settings?.core.tun.enabled)) return t('Check unavailable while TUN mode is active.');
    if (this.settings?.kill_switch && (running || busy)) return t('Check unavailable while the kill switch protects the connection.');
    if (this.settings?.core.anti_dpi) return t('Check unavailable while Anti-DPI is on.');
    return null;
  }

  async testNodeUdp(profileId: string, name: string, detailsKey: string) {
    if (this.nodeSpeedRun || this.diagnosingNode || this.udpTest?.kind === 'pending') return;
    const target = { profileId, name, generation: this.profileConfigGeneration, detailsKey };
    this.udpTest = { ...target, kind: 'pending' };
    let outcome: UdpTestState;
    try {
      const result = await api.testNodeUdp(profileId, name);
      outcome = { ...target, kind: 'result', result };
    } catch (error) {
      outcome = { ...target, kind: 'error', error };
    }
    this.udpTest = target.generation === this.profileConfigGeneration ? outcome : null;
  }

  /** True when the core accepted the choice; a failure shows as a message. */
  async select(group: string, name: string): Promise<boolean> {
    const done = await this.run(async () => { await api.selectProxy(group, name); return true; });
    await this.refreshProxies();
    return done === true;
  }

  /** Stars belong to the profile in use: the same server name in another profile is another server. */
  favKey(name: string): string {
    return `${this.settings?.active_profile ?? ''}/${name}`;
  }

  isFavorite(name: string): boolean {
    return !!this.settings?.favorites?.includes(this.favKey(name));
  }

  // Stars are saved by their own call, on their own queue: a settings save the engine
  // refuses (or one still waiting in saveQueue) must not take a star with it.
  private favQueue: Promise<void> = Promise.resolve();

  /** Saving stars does not restart the connection. Clicks run one after another, each
   *  starting from the list the engine returned for the one before. */
  toggleFavorite(name: string) {
    const key = this.favKey(name);
    const job = this.favQueue.then(async () => {
      const now = new Set(this.settings?.favorites ?? []);
      if (!now.delete(key)) now.add(key);
      const saved = await this.run(() => api.setFavorites([...now]));
      if (saved && this.settings) this.settings.favorites = saved;
    });
    this.favQueue = job.catch(() => {});
    return job;
  }

  /** Follow a group chain to the node that actually carries traffic. */
  resolve(name: string, depth = 0): string {
    const g = this.proxies.groups.find((x) => x.name === name);
    if (!g || depth > 8) return name;
    return this.resolve(g.now || g.all[0] || name, depth + 1);
  }

  delayOf(name: string): number | null {
    return this.delays[this.resolve(name)] ?? this.proxies.proxies[this.resolve(name)]?.delay ?? null;
  }

  /** Tested and gave no answer, as opposed to not tested yet. */
  isDead(name: string): boolean {
    const k = this.resolve(name);
    return k in this.delays && this.delays[k] === null;
  }
}

function normaliseLevel(l: string): string {
  const x = l.toLowerCase();
  if (x.startsWith('warn')) return 'warning';
  if (x.startsWith('err') || x === 'fatal' || x === 'panic') return 'error';
  if (x === 'debug' || x === 'trace') return 'debug';
  return 'info';
}

export const app = new AppState();
