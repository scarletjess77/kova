<script lang="ts">
  import { open } from '@tauri-apps/plugin-dialog';
  import { api, type Rule } from '../lib/api';
  import { t, tn } from '../lib/i18n.svelte';
  import { missingServer, serverId, serverName, serverValue, serverWarning } from '../lib/rule-targets';
  import { app } from '../lib/state.svelte';
  import Icon from './Icon.svelte';
  import Modal from './Modal.svelte';

  let { onclose, servers, serverTargets, usesServerRules }: {
    onclose: () => void;
    servers: [string, string][];
    serverTargets: Record<string, string> | null;
    usesServerRules: boolean;
  } = $props();

  // Kova's own processes are routed by Kova already.
  const OWN = new Set(['kova.exe', 'mihomo.exe', 'xray.exe', 'kova', 'mihomo', 'xray']);
  const same = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();

  /** Programs with connections open right now, with how many. */
  let busy = $state<Map<string, number> | null>(null);
  /** Every program of this user running now. */
  let running = $state<string[]>([]);
  /** Programs picked with the file dialog this time. */
  let picked = $state<string[]>([]);
  let q = $state('');
  /** Icons of the listed programs (data URLs by lower-case name); they all arrive in one batch. */
  let icons = $state<Record<string, string>>({});
  /** Icons of files picked with the dialog: kept apart so a late batch answer never replaces them. */
  let pickedIcons = $state<Record<string, string>>({});
  const iconOf = (name: string) => pickedIcons[name.toLowerCase()] ?? icons[name.toLowerCase()];
  const asked = new Set<string>();

  const connections = app.run(() => api.getConnections()).then((snap) => {
    const counts = new Map<string, number>();
    for (const c of snap?.connections ?? []) {
      if (c.process && !OWN.has(c.process.toLowerCase())) counts.set(c.process, (counts.get(c.process) ?? 0) + 1);
    }
    busy = counts;
  });
  const programs = api.runningPrograms().then((names) => void (running = names), () => {});
  // One call for everything listed, once both lists are in.
  void Promise.all([connections, programs]).then(() => loadIcons());

  /** Ask for the icons of every listed name not asked for yet, in one call (the dialog asks again for its pick). */
  async function loadIcons(extraPath?: string) {
    const names = [...rules.map((r) => r.value), ...(busy?.keys() ?? []), ...running, ...picked].filter((n) => !asked.has(n.toLowerCase()));
    names.forEach((n) => asked.add(n.toLowerCase()));
    if (!names.length && !extraPath) return;
    try {
      const found = await api.programIcons(names, extraPath ? [extraPath] : []);
      if (!Object.keys(found).length) return;
      // The file's own icon is in the answer under its name, and must beat the batch's.
      if (extraPath) pickedIcons = { ...pickedIcons, ...found };
      else icons = { ...icons, ...found };
    } catch {
      // No icon is fine: the row looks the same without one.
    }
  }

  // Rules edited here wait for Apply on the Rules tab, like the ones typed there.
  let rules = $derived((app.ruleSettings?.core.custom_rules ?? []).filter((r) => r.kind === 'process-name'));
  const ruleFor = (name: string) => rules.find((r) => same(r.value, name));
  const isBusy = (name: string) => [...(busy?.keys() ?? [])].some((b) => same(b, name));
  const matches = (name: string) => !q.trim() || name.toLowerCase().includes(q.trim().toLowerCase());

  // Three lists, each program in one: routed already, using the network, the rest.
  let routed = $derived([...rules.reduce((byName, rule) => {
    const key = rule.value.toLowerCase();
    if (!byName.has(key) && matches(rule.value)) byName.set(key, rule.value);
    return byName;
  }, new Map<string, string>()).values()]);
  let networked = $derived([...(busy ?? new Map<string, number>()).entries()].sort((a, b) => b[1] - a[1]).map(([n]) => n).filter((n) => !ruleFor(n) && matches(n)));
  let others = $derived([...picked, ...running].filter((n, i, all) => all.findIndex((m) => same(m, n)) === i && !ruleFor(n) && !isBusy(n) && matches(n)));

  /** Route `name` one way, above every other rule; replaces an earlier rule for it. */
  function route(name: string, target: string, server?: string) {
    const rule: Rule = { ...ruleFor(name), kind: 'process-name', value: name, target, server, disabled: undefined };
    app.stageRules((x) => {
      x.core.custom_rules = [rule, ...x.core.custom_rules.filter((r) => !(r.kind === 'process-name' && same(r.value, name)))];
    }, name);
  }

  /** Switch the rule for `name` off, or on again; kept either way. The flag is only there when set.
   *  The row shows the first rule for the program, and every rule for it (the same program in
   *  another case is another rule) goes to the state the row is switched to. */
  function toggle(name: string) {
    const off = !ruleFor(name)?.disabled;
    app.stageRules((x) => {
      x.core.custom_rules = x.core.custom_rules.map((r) => {
        if (!(r.kind === 'process-name' && same(r.value, name))) return r;
        const { disabled, ...rest } = r;
        return off ? { ...rest, disabled: true } : rest;
      });
    });
  }

  function unroute(name: string) {
    app.stageRules((x) => {
      x.core.custom_rules = x.core.custom_rules.filter((r) => !(r.kind === 'process-name' && same(r.value, name)));
    });
  }

  async function browse() {
    // Rules match the program's file name: name.exe on Windows, the app's name on a Mac.
    const filters = app.platform === 'windows' ? [{ name: t('Programs'), extensions: ['exe'] }] : undefined;
    const path = await open({ multiple: false, filters });
    if (!path) return;
    const name = (String(path).replace(/[\\/]+$/, '').split(/[\\/]/).pop() ?? '').replace(/\.app$/i, '');
    if (name && !picked.some((p) => same(p, name))) picked = [name, ...picked];
    // The chosen file's own icon, even when a program of that name is known already.
    if (name) void loadIcons(String(path));
  }

  const describe = (name: string) => {
    const r = ruleFor(name);
    if (r?.disabled) return t('Switched off');
    if (r) {
      const server = serverName(r.server, serverTargets);
      const missing = usesServerRules ? missingServer(r.server, serverTargets) : undefined;
      const way = missing ? serverWarning(missing)
        : server ? t('Goes through {server}', { server })
        : r.target === 'DIRECT' ? t('Goes direct') : r.target === 'REJECT' ? t('Blocked') : t('Goes through the proxy');
      const hits = app.hitsAt((app.ruleSettings?.core.custom_rules ?? []).findIndex((x) => x.kind === 'process-name' && same(x.value, name)));
      return hits == null ? way : `${way} · ${hits ? tn(hits, '{n} match', '{n} matches') : t('no matches yet')}`;
    }
    const n = [...(busy?.entries() ?? [])].find(([b]) => same(b, name))?.[1] ?? 0;
    return n ? tn(n, '{n} connection now', '{n} connections now') : t('No rule yet');
  };
</script>

{#snippet row(name: string)}
  {@const r = ruleFor(name)}
  {@const id = serverId(r?.server)}
  <div class="row" class:off={r?.disabled}>
    <span class="ico" aria-hidden="true">{#if iconOf(name)}<img src={iconOf(name)} alt="" width="28" height="28" decoding="async" draggable="false" />{/if}</span>
    <span class="nm"><span class="t mono">{name}</span><span class="d">{describe(name)}</span></span>
    <button class="btn small-btn" aria-pressed={!r?.disabled && r?.server === undefined && r?.target === 'Proxy'} onclick={() => route(name, 'Proxy')}>{t('Proxy')}</button>
    <button class="btn small-btn" aria-pressed={!r?.disabled && r?.server === undefined && r?.target === 'DIRECT'} onclick={() => route(name, 'DIRECT')}>{t('Direct')}</button>
    <button class="btn small-btn" aria-pressed={!r?.disabled && r?.server === undefined && r?.target === 'REJECT'} onclick={() => route(name, 'REJECT')}>{t('Block')}</button>
    {#if servers.length}
      <select class="input server-choice" aria-label={t('Choose a server for {name}', { name })}
        value={id && Object.hasOwn(serverTargets ?? {}, id) ? id : ''}
        onchange={(e) => {
          const server = serverValue(e.currentTarget.value, serverTargets);
          if (server) route(name, 'Proxy', server);
        }}>
        <option value="" disabled>{t('This server')}</option>
        {#each servers as [key, label] (key)}<option value={key}>{label}</option>{/each}
      </select>
    {/if}
    {#if r}<button class="switch" role="switch" aria-checked={!r.disabled} aria-label={t('Use the rule for {name}', { name })} onclick={() => toggle(name)}></button>{/if}
    {#if r}<button class="btn ghost icon-btn" onclick={() => unroute(name)} aria-label={t('Remove the rule for {name}', { name })} title={t('Remove the rule for {name}', { name })}><Icon name="x" /></button>{/if}
  </div>
{/snippet}

<Modal title={t('Route an app')} {onclose}>
  <p class="hint">{t('Send a program through the proxy or around it, whatever site it opens. These rules go above all others. In system-proxy mode only programs that use the system proxy are affected; TUN mode covers every program.')}</p>
  <div class="tools">
    <input class="input" type="search" bind:value={q} placeholder={t('Search programs')} aria-label={t('Search programs')} />
    <button class="btn" onclick={browse}><Icon name="file" />{t('Choose a program…')}</button>
  </div>
  {#if busy === null}
    <p class="muted">{t('Loading…')}</p>
  {:else if !routed.length && !networked.length && !others.length}
    <p class="muted">{t('No programs match')}</p>
  {:else}
    <div class="list">
      {#if routed.length}
        <div class="sec">{t('Routed apps')}</div>
        {#each routed as name (name)}{@render row(name)}{/each}
      {/if}
      {#if networked.length}
        <div class="sec">{t('Using the network now')}</div>
        {#each networked as name (name)}{@render row(name)}{/each}
      {/if}
      {#if others.length}
        <div class="sec">{t('Other running programs')}</div>
        {#each others as name (name)}{@render row(name)}{/each}
      {/if}
    </div>
  {/if}
  {#snippet footer()}
    <button class="btn primary" onclick={onclose}>{t('Done')}</button>
  {/snippet}
</Modal>

<style>
  .hint { margin: 0 0 12px; font-size: 12px; color: var(--muted); }
  .tools { display: flex; gap: 8px; margin-bottom: 10px; }
  .tools .input { flex: 1; min-width: 0; }
  .list { display: flex; flex-direction: column; max-height: 50vh; overflow: auto; border: 1px solid var(--line); border-radius: 8px; }
  .sec { position: sticky; top: 0; z-index: 1; padding: 6px 12px; font-size: 12px; font-weight: 500; color: var(--muted); background: var(--sunk); border-bottom: 1px solid var(--line); }
  .row { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; padding: 8px 12px; }
  /* A rule that is switched off is dimmed; its switch and buttons stay as they are. */
  .row.off .ico, .row.off .nm { opacity: .45; }
  .row + .row { border-top: 1px solid var(--line); }
  .ico { flex: none; width: 28px; height: 28px; border-radius: 6px; background: var(--sunk); overflow: hidden; }
  .ico img { display: block; width: 28px; height: 28px; object-fit: contain; }
  .nm { display: flex; flex-direction: column; flex: 1 1 120px; min-width: 0; }
  .nm .t { font-size: 13px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .nm .d { font-size: 12px; color: var(--muted); }
  .small-btn { height: 28px; font-size: 12px; }
  .server-choice { width: auto; max-width: min(100%, 12rem); height: 28px; font-size: 12px; }
  .small-btn[aria-pressed='true'] { background: var(--accent); color: var(--accent-fg); border-color: var(--accent); }
  .icon-btn { height: 28px; width: 28px; padding: 0; justify-content: center; }
  .muted { color: var(--muted); font-size: 13px; }
</style>
