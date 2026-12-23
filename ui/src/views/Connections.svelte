<script lang="ts">
  import { untrack } from 'svelte';
  import { api, type Rule, type Connection } from '../lib/api';
  import {
    closeProgramConnections, filterConnections, isDirect, programKey,
    type ConnectionFilter, type LiveConnection, type ProgramRoutingSnapshot,
  } from '../lib/connection-programs';
  import { displayName, fmtBytes, fmtDur, fmtSpeed } from '../lib/format';
  import { t, tn } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';
  import Icon from '../components/Icon.svelte';
  import TrafficHistory from '../components/TrafficHistory.svelte';
  import ConnectionPrograms from './ConnectionPrograms.svelte';

  const views = [
    { id: 'live', label: () => t('Live') },
    { id: 'programs', label: () => t('Programs') },
    { id: 'history', label: () => t('History') },
  ] as const;
  let view = $state<(typeof views)[number]['id']>('live');
  let showLive = $derived(view !== 'history');

  let rows = $state.raw<LiveConnection[]>([]);
  let routingSnapshot = $state.raw<ProgramRoutingSnapshot | null>(null);
  let q = $state('');
  let filter = $state<ConnectionFilter>('all');
  let paused = $state(false);
  let closing = $state(false);
  let closeRevision = 0;
  let now = $state(Date.now());
  let live = $derived(app.status.running && app.status.core === 'mihomo');
  let runId = $derived(app.status.connection_run_id);
  let session = $derived(live ? runId ?? app.status.since ?? undefined : undefined);
  let shown = $derived(filterConnections(rows, filter, q));

  $effect(() => {
    const sampledSession = session;
    rows = [];
    routingSnapshot = null;
    if (sampledSession === undefined) return;
    let active = true;
    let fetching = false;
    let previous = new Map<string, Connection>();
    let sampledAt = 0;

    async function poll() {
      if (!showLive) return;
      now = Date.now();
      if (document.hidden || paused || closing || fetching) return;
      fetching = true;
      const revision = closeRevision;
      try {
        const snap = await api.getConnections();
        // A snapshot requested before a close can still contain the closed connections.
        if (!active || sampledSession !== session || !showLive || paused || revision !== closeRevision) return;
        if (runId != null && snap.run_id !== runId) {
          routingSnapshot = null;
          return;
        }
        routingSnapshot = { run_id: snap.run_id, protected_programs: snap.protected_programs };
        const takenAt = performance.now();
        const seconds = Math.max(0.001, (takenAt - sampledAt) / 1000);
        rows = snap.connections.map((c) => {
          const before = previous.get(c.id);
          return {
            ...c, started: Date.parse(c.start) || now,
            dl: before ? Math.max(0, c.download - before.download) / seconds : 0,
            ul: before ? Math.max(0, c.upload - before.upload) / seconds : 0,
          };
        });
        previous = new Map(snap.connections.map((c) => [c.id, c]));
        sampledAt = takenAt;
      } catch {
        if (active && sampledSession === session && revision === closeRevision) routingSnapshot = null;
      } finally { fetching = false; }
    }

    untrack(() => void poll());
    const timer = setInterval(poll, 1000);
    return () => {
      active = false;
      closeRevision++;
      clearInterval(timer);
    };
  });

  async function withClose(action: (current: () => boolean) => Promise<void>) {
    const sampledSession = session;
    if (sampledSession === undefined || closing) return;
    closing = true;
    const revision = ++closeRevision;
    try { await action(() => sampledSession === session && revision === closeRevision); }
    finally { closing = false; }
  }

  async function closeRow(id: string, current: () => boolean) {
    const closed = await app.run(async () => { await api.closeConnection(id); return true; });
    if (closed && current()) rows = rows.filter((x) => x.id !== id);
  }

  function close(r: LiveConnection) {
    return withClose((current) => closeRow(r.id, current));
  }

  function closeProgram(key: string) {
    return withClose(async (current) => {
      // Include connections hidden by the filters, and use current IDs even while paused.
      const snap = await app.run(api.getConnections);
      if (!snap || !current()) return;
      if (runId != null && snap.run_id !== runId) {
        app.notify(t('Could not confirm the current connection list. Try again.'));
        return;
      }
      const { open, closed } = await closeProgramConnections(snap.connections, key, api.closeConnection, current);
      if (!current()) return;
      rows = rows.filter((r) => programKey(r.process) !== key || (open.has(r.id) && !closed.has(r.id)));
      app.notify(closed.size === open.size
        ? tn(closed.size, 'Closed {n} connection', 'Closed {n} connections')
        : t('Closed {closed} of {total} connections', { closed: closed.size, total: open.size }));
    });
  }
  /** Route this connection's site the other way from now on, with a rule above all others. */
  async function flip(r: LiveConnection) {
    if (!live || !app.settings || closing || app.applyingRules) return;
    const toDirect = !isDirect(r);
    const ip = /^[\d.]+$/.test(r.host) || r.host.includes(':');
    const value = ip ? `${r.host}/${r.host.includes(':') ? 128 : 32}` : r.host.replace(/^www\./, '');
    const rule: Rule = { kind: ip ? 'ip-cidr' : 'domain-suffix', value, target: toDirect ? 'DIRECT' : 'Proxy' };
    const hadDraft = app.rulesDraft !== null;
    app.stageRules((x) => {
      x.core.custom_rules = [rule, ...x.core.custom_rules.filter((y) => !(y.kind === rule.kind && y.value === rule.value))];
    });
    if (hadDraft) return;
    // Applying a standalone edit uses the same in-flight state as the shared Apply button.
    await withClose(async (current) => {
      if (!(await app.applyRules(false))) return;
      app.notify(toDirect ? t('{host} now always goes direct', { host: value }) : t('{host} now always goes through the proxy', { host: value }));
      if (current()) await closeRow(r.id, current);
    });
  }

  function closeAll() {
    return withClose(async (current) => {
      const n = rows.length;
      const closed = await app.run(async () => { await api.closeAllConnections(); return true; });
      if (!closed || !current()) return;
      rows = [];
      app.notify(tn(n, 'Closed {n} connection', 'Closed {n} connections'));
    });
  }
</script>

<div class="page-head">
  <h1>{t('Connections')}</h1>
  {#if showLive}
    {#if live}<span class="sub">{t('{shown} of {total} open', { shown: shown.length, total: rows.length })}</span>
    {:else if !app.status.running}<span class="sub">{t('Not connected')}</span>{/if}
  {/if}
  <div class="seg" role="group" aria-label={t('View')}>
    {#each views as { id, label } (id)}
      <button aria-pressed={view === id} onclick={() => (view = id)}>{label()}</button>
    {/each}
  </div>
  {#if showLive}
    <div class="tools">
      <label class="search"><Icon name="search" /><input class="input" placeholder={t('Filter by host, app or rule')} bind:value={q} aria-label={t('Filter connections')} /></label>
      <div class="seg" role="group" aria-label={t('Show')}>
        {#each [['all', t('All')], ['proxy', t('Proxied')], ['direct', t('Direct')]] as [v, l] (v)}
          <button aria-pressed={filter === v} onclick={() => (filter = v as typeof filter)}>{l}</button>
        {/each}
      </div>
      <button class="btn" onclick={() => (paused = !paused)}><Icon name={paused ? 'play' : 'pause'} />{paused ? t('Resume') : t('Pause')}</button>
      <button class="btn danger" onclick={closeAll} disabled={!live || !rows.length || closing}><Icon name="x" />{t('Close all')}</button>
    </div>
  {/if}
</div>

{#if showLive && app.rulesDraft}
  <div class="pending">
    <span role="status">{t('Changes are not applied yet. Apply them all at once.')}</span>
    <div class="actions">
      <button class="btn ghost" disabled={app.applyingRules} onclick={() => app.discardRules()}>{t('Discard')}</button>
      <button class="btn primary" class:busy={app.applyingRules} disabled={app.applyingRules} onclick={() => app.applyRules()}><Icon name="check" />{t('Apply')}</button>
    </div>
  </div>
{/if}

{#if view === 'history'}
  <TrafficHistory />
{:else if app.status.running && !live}
  <div class="empty">
    <b>{t('Live connections need Mihomo')}</b>
    {#if app.status.core === 'xray'}<span>{t('This profile runs on Xray, which doesn’t report individual connections. Switch the profile’s core to Automatic to see them.')}</span>{/if}
  </div>
{:else if view === 'programs'}
  <ConnectionPrograms rows={shown} {live} {closing} {routingSnapshot} oncloseprogram={closeProgram} />
{:else}
  <div class="twrap">
    <table>
      <thead><tr><th>{t('Host')}</th><th>{t('App')}</th><th>{t('Rule')}</th><th>{t('Route')}</th><th class="r">↓</th><th class="r">↑</th><th class="r">{t('Total')}</th><th class="r">{t('Time')}</th><th></th></tr></thead>
      <tbody>
        {#each shown as r (r.id)}
          <tr>
            <td><bdi dir="ltr"><span class="host selectable">{r.host}</span><span class="muted">:{r.port}</span></bdi> <span class="chip mono">{r.network}</span></td>
            <td class="muted">{r.process || '—'}</td>
            <td><span class="rt">{r.rule}</span></td>
            <td><span class="pol" class:direct={isDirect(r)} class:proxy={!isDirect(r)}>{r.chains.map(displayName).join(' › ')}</span></td>
            <td class="r num dn">{r.dl > 0 ? fmtSpeed(r.dl) : '—'}</td>
            <td class="r num up">{r.ul > 0 ? fmtSpeed(r.ul) : '—'}</td>
            <td class="r num">{fmtBytes(r.upload + r.download)}</td>
            <td class="r num">{fmtDur(now - r.started)}</td>
            <td class="acts">
              {#if r.host}<button class="x" disabled={!live || !app.settings || closing || app.applyingRules} onclick={() => flip(r)} title={isDirect(r) ? t('Always send {host} through the proxy', { host: r.host }) : t('Always send {host} direct', { host: r.host })}
                aria-label={isDirect(r) ? t('Always send {host} through the proxy', { host: r.host }) : t('Always send {host} direct', { host: r.host })}><Icon name="connections" /></button>{/if}
              <button class="x" disabled={closing || !live} onclick={() => close(r)} aria-label={t('Close connection to {host}', { host: r.host })}><Icon name="x" /></button></td>
          </tr>
        {:else}
          <tr><td colspan="9" class="none">{app.status.running ? t('No open connections match this filter.') : t('Connect to see live connections.')}</td></tr>
        {/each}
      </tbody>
    </table>
  </div>
{/if}

<style>
  .host { font-weight: 500; }
  .none { color: var(--muted); padding: 24px 12px; }
  .twrap { max-height: calc(100vh - 190px); }
  .search { max-width: 100%; }
  .x:disabled { opacity: .5; }
  .pending { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; margin-bottom: 12px; padding: 10px 12px; border: 1px solid var(--accent); border-radius: 8px; background: var(--sunk); font-size: 13px; }
</style>
