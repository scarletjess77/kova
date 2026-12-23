import assert from 'node:assert/strict';
import test from 'node:test';
import { readFile } from 'node:fs/promises';
import { stripTypeScriptTypes } from 'node:module';
import { compileModule } from 'svelte/compiler';
import {
  canStageProgramRoute, closeProgramConnections, currentProgramProtection, filterConnections, groupPrograms, routeProgram,
} from './connection-programs.ts';

const row = (id, process, host, chains, upload, download, ul, dl) => ({
  id, process, host, chains, upload, download, ul, dl,
  dst: '', port: '443', network: 'TCP', rule: 'Match', start: '', started: 0,
});

const rows = [
  row('1', 'Steam.exe', 'store.example', ['Proxy'], 100, 1100, 10, 110),
  row('2', 'steam.EXE', 'voice.example', ['DIRECT'], 200, 2200, 20, 220),
  row('3', 'Browser', 'store.example', ['Proxy'], 300, 3300, 30, 330),
  row('4', '', 'store.example', ['Proxy'], 400, 4400, 40, 440),
  row('5', '  ', 'voice.example', [], 500, 5500, 50, 550),
];

test('program counts, speeds and byte totals agree with the flat list under its filters', () => {
  const all = groupPrograms(filterConnections(rows, 'all', ''));
  assert.deepEqual(all.map(({ key, count }) => [key, count]), [[null, 2], ['browser', 1], ['steam.exe', 2]]);
  assert.equal(all.find(({ key }) => key === 'steam.exe').total, 3600);
  for (const [filter, query, ids] of [
    ['all', '', ['5', '4', '3', '2', '1']],
    ['proxy', 'STORE', ['4', '3', '1']],
    ['direct', 'steam.exe', ['2']],
    ['all', 'missing', []],
  ]) {
    const flat = filterConnections(rows, filter, query);
    const programs = groupPrograms(flat);
    assert.deepEqual(flat.map(({ id }) => id), ids);
    assert.equal(programs.reduce((sum, p) => sum + p.count, 0), flat.length);
    assert.equal(programs.reduce((sum, p) => sum + p.total, 0), flat.reduce((sum, r) => sum + r.upload + r.download, 0));
    for (const speed of ['dl', 'ul']) {
      assert.equal(programs.reduce((sum, p) => sum + p[speed], 0), flat.reduce((sum, r) => sum + r[speed], 0));
    }
  }
});

test('each program route stages the expected first ProcessName rule', () => {
  const domain = { kind: 'domain', value: 'Game Room.exe', target: 'DIRECT' };
  const old = { kind: 'process-name', value: 'game room.EXE', target: 'Proxy', server: 'old', disabled: true, note: 'game', group: 'Games' };
  const duplicate = { ...old, value: 'GAME ROOM.EXE' };
  const rules = [domain, old, duplicate];
  for (const target of ['Proxy', 'DIRECT', 'REJECT']) {
    const next = routeProgram(rules, 'Game Room.exe', target);
    assert.deepEqual(JSON.parse(JSON.stringify(next)), [
      { kind: 'process-name', value: 'Game Room.exe', target, note: 'game', group: 'Games' }, domain,
    ]);
  }
  assert.deepEqual(rules, [domain, old, duplicate]);
  for (const invalid of ['', ' ', 'steam.exe,Proxy', 'a\rb', 'a\nb']) {
    assert.equal(routeProgram(rules, invalid, 'DIRECT'), rules);
  }
});

test('a mocked runtime protection list allows only Direct for protected programs', () => {
  const snapshot = {
    run_id: 14,
    protected_programs: ['xray.exe', 'shoes'],
    connections: [
      row('1', 'XRAY.EXE', 'one.example', ['DIRECT'], 0, 0, 0, 0),
      row('2', 'Shoes', 'two.example', ['DIRECT'], 0, 0, 0, 0),
      row('3', 'Browser', 'three.example', ['DIRECT'], 0, 0, 0, 0),
    ],
  };
  const enabled = (protection, name) =>
    ['Proxy', 'DIRECT', 'REJECT'].filter((target) => canStageProgramRoute(name, target, protection));
  const protection = currentProgramProtection(14, snapshot);
  const programs = groupPrograms(snapshot.connections);
  assert.deepEqual(programs.map(({ name }) => [name, enabled(protection, name)]), [
    ['XRAY.EXE', ['DIRECT']],
    ['Shoes', ['DIRECT']],
    ['Browser', ['Proxy', 'DIRECT', 'REJECT']],
  ]);

  const next = currentProgramProtection(15, { run_id: 15, protected_programs: [] });
  assert.deepEqual(enabled(next, 'XRAY.EXE'), ['Proxy', 'DIRECT', 'REJECT']);
  assert.deepEqual(enabled(next, 'Shoes'), ['Proxy', 'DIRECT', 'REJECT']);
});

test('missing or stale runtime protection disables program routing', () => {
  for (const [runId, snapshot] of [
    [15, { run_id: 14, protected_programs: [] }],
    [15, { run_id: 15 }],
    [15, null],
    [null, { run_id: 15, protected_programs: [] }],
  ]) {
    const protection = currentProgramProtection(runId, snapshot);
    for (const target of ['Proxy', 'DIRECT', 'REJECT']) {
      assert.equal(canStageProgramRoute('Browser', target, protection), false);
    }
  }
});

// Load the shared UI state with the controller and UI dependencies stubbed. Both
// tabs call this same Apply action.
async function mockRulesState() {
  const moduleUrl = (code) => 'data:text/javascript,' + encodeURIComponent(code);
  const stub = (...names) => moduleUrl('export const ' + names.map((name) => name + ' = () => {}').join(', '));
  const imports = new Map([
    ['svelte/internal/client', import.meta.resolve('svelte/internal/client')],
    ['@tauri-apps/api/event', stub('listen')],
    ['./api', moduleUrl('export const api = {}, COMBINED = "combined", errText = String')],
    ['./connection-programs', new URL('./connection-programs.ts', import.meta.url).href],
    ['./errors', stub('friendly')],
    ['./i18n.svelte', moduleUrl('export const i18n = {}, isRtl = () => false, resolveLang = () => "en", t = (s,p) => p?.name ? s.replace("{name}", p.name) : s, tn = t')],
    ['./layout', stub('preset', 'resolve')],
    ['./look', stub('applyLook')],
    ['./pictures', stub('loadPicture')],
    ['./rule-targets', stub('serverId')],
    ['./rulelist', new URL('./rulelist.ts', import.meta.url).href],
    ['./themes', stub('resolveTheme')],
    ['./tvnav', stub('enableTvNavigation')],
  ]);
  const filename = 'state.svelte.ts';
  const source = stripTypeScriptTypes(await readFile(new URL('./' + filename, import.meta.url), 'utf8'));
  const { js } = compileModule(source, { generate: 'client', filename });
  const code = js.code.replace(/(['"])([^'"\r\n]+)\1/g, (match, quote, name) =>
    imports.has(name) ? JSON.stringify(imports.get(name)) : match);
  const { app } = await import(moduleUrl(code));
  const { api } = await import(imports.get('./api'));
  const notices = [];
  app.applyTheme = () => {};
  app.notify = (message) => notices.push(message);
  app.discardRules();
  app.settings = { core: { custom_rules: [], mode: 'rule' }, active_profile: 'ordinary' };
  app.status = { running: true, busy: false, core: 'mihomo', connection_run_id: 14 };
  const useProfile = (protectedRun) => {
    app.settings = { ...app.settings, active_profile: protectedRun ? 'sidecar' : 'ordinary' };
    app.status.connection_run_id = protectedRun ? 15 : 14;
  };
  api.getConnections = async () => ({
    run_id: app.status.connection_run_id,
    protected_programs: app.status.connection_run_id === 15 ? ['shoes.exe'] : [],
  });
  return { app, api, notices, useProfile };
}

const shoesBlock = { kind: 'process-name', value: 'Shoes.exe', target: 'REJECT' };

test('a replacement latency test takes ownership of all pending marks', async () => {
  const { app, api } = await mockRulesState();
  const old = Promise.withResolvers(), current = Promise.withResolvers();
  api.testDelays = ([name]) => name === 'a' ? old.promise : current.promise;
  api.profileNodes = async () => [];
  api.getProxies = async () => ({ groups: [], proxies: {} });
  const first = app.testDelays(['a', 'b'], true);
  const second = app.testDelays(['c'], true);
  old.resolve({});
  await first;
  assert.deepEqual([...app.testing], ['c']);
  current.resolve({ c: 42 });
  await second;
  assert.equal(app.testing.size, 0);
});

test('a profile refresh during consecutive saves keeps the queued edit', async () => {
  const { app, api } = await mockRulesState();
  let stored = JSON.parse(JSON.stringify(app.settings));
  const pause = Promise.withResolvers();
  api.saveSettings = async (settings) => {
    await pause.promise;
    stored = settings;
    return settings;
  };
  api.getState = async () => ({ settings: stored, profiles: [] });
  api.profileNodes = async () => [];
  api.getProxies = async () => ({ groups: [], proxies: {} });
  const first = app.saveSettings((s) => { s.core.mode = 'global'; });
  await Promise.resolve();
  const second = app.saveSettings((s) => { s.core.ipv6 = true; });
  app.onEvent({ type: 'profiles' });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(app.settings.core.ipv6, true);
  pause.resolve();
  await Promise.all([first, second]);
  await app.refreshProxies();
  assert.equal(stored.core.ipv6, true);
  assert.equal(app.settings.core.mode, 'global');
});

test('shared Apply saves manual rules but rejects a Programs choice after a profile switch', async () => {
  const { app, api, notices, useProfile } = await mockRulesState();
  let saves = 0;
  let snapshots = 0;
  api.saveSettings = async (settings) => { saves++; return settings; };
  useProfile(true);
  api.getConnections = async () => {
    snapshots++;
    return { run_id: 15, protected_programs: ['shoes.exe'] };
  };
  app.stageRules((s) => { s.core.custom_rules = [shoesBlock]; });
  assert.equal(await app.applyRules(), true);
  assert.equal(snapshots, 0);
  assert.equal(saves, 1);
  assert.deepEqual(app.settings.core.custom_rules, [shoesBlock]);

  app.settings = { ...app.settings, core: { ...app.settings.core, custom_rules: [] } };
  useProfile(false);
  app.stageProgramRoute('Shoes.exe', 'REJECT');
  useProfile(true);
  app.stageRules((s) => { s.core.mode = 'global'; });
  assert.equal(await app.applyRules(), false);
  assert.equal(notices.at(-1), 'Kova’s Direct rule takes priority for Shoes.exe.');
  assert.equal(snapshots, 1);
  assert.equal(saves, 1);
  assert.equal(app.rulesDraft.custom_rules[0].target, 'REJECT');

  // Route an app can explicitly choose the same rule and save it globally.
  app.stageRules((s) => { s.core.custom_rules = routeProgram(s.core.custom_rules, 'Shoes.exe', 'REJECT'); }, 'Shoes.exe');
  assert.equal(await app.applyRules(), true);
  assert.equal(snapshots, 1);
  assert.equal(saves, 2);
  assert.equal(app.rulesDraft, null);
});

test('changing or discarding a marked rule releases its Programs choice', async () => {
  const { app, api, useProfile } = await mockRulesState();
  api.saveSettings = async (settings) => settings;
  app.stageProgramRoute('Shoes.exe', 'REJECT');
  useProfile(true);
  app.settings = { ...app.settings, core: { ...app.settings.core, custom_rules: [{ ...shoesBlock, target: 'DIRECT' }] } };
  assert.equal(await app.applyRules(), true);
  assert.equal(app.settings.core.custom_rules[0].target, 'REJECT');

  useProfile(false);
  app.stageProgramRoute('Shoes.exe', 'Proxy');
  useProfile(true);
  app.stageRules((s) => { s.core.custom_rules[0].note = 'Manual edit'; });
  assert.equal(await app.applyRules(), true);
  assert.equal(app.settings.core.custom_rules[0].note, 'Manual edit');

  useProfile(false);
  app.stageProgramRoute('Shoes.exe', 'REJECT');
  useProfile(true);
  app.discardRules();
  app.stageRules((s) => { s.core.custom_rules = [shoesBlock]; });
  assert.equal(await app.applyRules(), true);
});

test('shared Apply preserves newer edits and keeps protection on a failed save', async () => {
  const { app, api, useProfile } = await mockRulesState();
  const baseline = JSON.parse(JSON.stringify(app.settings));
  api.getState = async () => ({ settings: baseline });
  api.saveSettings = async () => { throw Error('save failed'); };
  app.stageProgramRoute('Shoes.exe', 'REJECT');
  assert.equal(await app.applyRules(), false);
  useProfile(true);
  let saves = 0;
  api.saveSettings = async (settings) => { saves++; return settings; };
  assert.equal(await app.applyRules(), false);
  assert.equal(saves, 0);

  let finishSnapshot;
  api.getConnections = () => new Promise((resolve) => { finishSnapshot = resolve; });
  const applying = app.applyRules();
  assert.equal(app.applyRules(), applying);
  app.stageRules((s) => { s.core.custom_rules = [{ ...shoesBlock, target: 'DIRECT' }]; });
  finishSnapshot({ run_id: 15, protected_programs: ['shoes.exe'] });
  assert.equal(await applying, false);
  assert.equal(saves, 0);
  assert.equal(await app.applyRules(), true);
  assert.equal(saves, 1);
  assert.equal(app.settings.core.custom_rules[0].target, 'DIRECT');
});

test('an in-flight Apply neither clears a manual re-edit nor restores discarded changes', async () => {
  const { app, api, useProfile } = await mockRulesState();
  app.stageProgramRoute('Shoes.exe', 'Proxy');

  const sent = Promise.withResolvers();
  api.saveSettings = (settings) => {
    const reply = Promise.withResolvers();
    sent.resolve(() => reply.resolve(settings));
    return reply.promise;
  };
  const applying = app.applyRules();
  const confirm = await sent.promise;
  app.stageRules((s) => { s.core.custom_rules[0].note = 'Keep this edit'; });
  useProfile(true);
  confirm();
  assert.equal(await applying, false);
  assert.equal(app.rulesDraft.custom_rules[0].note, 'Keep this edit');
  api.saveSettings = async (settings) => settings;
  assert.equal(await app.applyRules(), true);

  const second = Promise.withResolvers();
  api.saveSettings = (settings) => {
    const reply = Promise.withResolvers();
    second.resolve(() => reply.resolve(settings));
    return reply.promise;
  };
  app.stageRules((s) => { s.core.mode = 'direct'; });
  const saving = app.applyRules();
  const confirmSecond = await second.promise;
  app.discardRules();
  app.stageRules((s) => { s.core.mode = 'global'; });
  confirmSecond();
  assert.equal(await saving, false);
  assert.deepEqual(app.rulesDraft, { mode: 'global' });
});

test('closing a program includes filtered-out connections and isolates partial failures', async () => {
  const flat = filterConnections(rows, 'proxy', 'store');
  const program = groupPrograms(flat).find(({ key }) => key === 'steam.exe');
  assert.equal(program.count, 1);
  const attempts = [];
  const { open, closed } = await closeProgramConnections([...rows, rows[0]], program.key, async (id) => {
    attempts.push(id);
    if (id === '2') throw new Error('core did not close the connection');
  }, () => true);
  assert.deepEqual(attempts, ['1', '2']);
  assert.deepEqual([...open], ['1', '2']);
  assert.deepEqual([...closed], ['1']);
});

test('closing stops issuing calls when the sampled session ends', async () => {
  const many = Array.from({ length: 20 }, (_, i) => row(String(i), 'Steam.exe', 'store.example', ['Proxy'], 0, 0, 0, 0));
  let current = true;
  const { open, closed } = await closeProgramConnections(many, 'steam.exe', async () => {
    await Promise.resolve();
    current = false;
  }, () => current);
  assert.equal(open.size, 20);
  assert.ok(closed.size > 0 && closed.size < open.size);
});
