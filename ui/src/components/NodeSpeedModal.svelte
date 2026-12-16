<script lang="ts">
  import { onDestroy } from 'svelte';
  import { api, COMBINED, type NodeSpeed } from '../lib/api';
  import { countryCode, countryLabel, displayName } from '../lib/format';
  import { t } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';
  import Icon from './Icon.svelte';
  import Modal from './Modal.svelte';

  let { onclose }: { onclose: () => void } = $props();

  const limit = 10;
  const profileId = app.settings?.active_profile ?? '';
  const generation = app.nodeSpeedGeneration;
  // Settings can change Combined membership without a profiles event.
  const members = () => profileId === COMBINED ? JSON.stringify(app.combinedMembers.map((p) => p.id)) : null;
  const initialMembers = members();
  let current = $derived(profileId === app.settings?.active_profile && generation === app.nodeSpeedGeneration && initialMembers === members());
  let alive = true;
  type Server = { name: string; protocol: string; search: string };
  let servers = $state.raw<Server[] | null>(null);
  let loadFailed = $state(false);
  let q = $state('');
  let selected = $state.raw<Server[]>([]);
  let matches = $derived.by(() => {
    const needle = q.trim().toLowerCase();
    return servers?.filter((s) => s.search.includes(needle)) ?? [];
  });

  // Read only the saved list for this profile, never a polling snapshot from another profile.
  void api.profileNodes(profileId).then((nodes) => {
    if (!alive || !current) return;
    // A group or an ambiguous name would invalidate the entire batch.
    const reserved = new Set(['AUTO', 'FALLBACK', 'PROXY', 'DIRECT', 'REJECT', 'REJECT-DROP', 'PASS', 'COMPATIBLE', 'GLOBAL', 'KOVA ANTI-DPI']);
    const excluded = new Set(app.proxies.groups.map((group) => group.name));
    const seen = new Set<string>();
    for (const { name } of nodes) {
      if (seen.has(name)) excluded.add(name);
      seen.add(name);
    }
    servers = nodes.filter(({ name, protocol }) => name.trim() && !excluded.has(name) && !reserved.has(name.toUpperCase())
      && !['DIRECT', 'REJECT', 'PASS'].includes(protocol.toUpperCase()))
      .map(({ name, protocol, transport, server }) => ({
        name, protocol, search: [name, protocol, transport, server, countryCode(name)].join(' ').toLowerCase(),
      }));
  }).catch(() => { if (alive && current) loadFailed = true; });

  function toggle(server: Server) {
    if (selected.includes(server)) selected = selected.filter((s) => s !== server);
    else if (selected.length < limit) selected = [...selected, server];
  }

  let phase = $state<'pick' | 'running' | 'cancelled' | 'done' | 'failed'>('pick');
  let runId = $state<string | null>(null);
  let cancelling = $state(false);
  let cancelFailed = $state(false);
  let results = $state<(NodeSpeed | undefined)[]>([]);
  let sort = $state<'none' | 'ascending' | 'descending'>('none');
  let completed = $derived(results.filter(Boolean).length);
  let next = $derived(selected.findIndex((_, i) => !results[i]));
  let blocked = $derived(app.udpTest?.kind === 'pending' ? t('A UDP test is already running')
    : app.diagnosingNode ? t('A connection check is already running')
    : app.nodeSpeedRun && app.nodeSpeedRun.id !== runId ? t('A speed test is already running')
    : !app.mobile && app.status.draining != null ? t('Disconnecting') : app.nodeTestRestriction);
  let progress = $derived.by(() => {
    switch (phase) {
      case 'running': return cancelling ? t('Cancelling…') : t('Measuring…');
      case 'cancelled': return t('Test cancelled');
      case 'done': return t('Done');
      case 'failed': return t('Speed test failed');
      default: return t('Choose 1–10 servers');
    }
  });

  // The command and its events always index the original selection, even after sorting.
  let rows = $derived.by(() => {
    const list = selected.map((server, index) => {
      const result = results[index];
      const speed = result?.status === 'ok' && result.mbps != null && Number.isFinite(result.mbps) && result.mbps >= 0 ? result.mbps : null;
      return { server, index, result, speed };
    });
    if (sort === 'none') return list;
    return list.sort((a, b) => {
      if (a.speed == null || b.speed == null) return Number(a.speed == null) - Number(b.speed == null);
      return sort === 'ascending' ? a.speed - b.speed : b.speed - a.speed;
    });
  });
  let fastest = $derived(Math.max(0, ...rows.map((row) => row.speed ?? 0)));

  function failure(result: NodeSpeed) {
    switch (result.status) {
      case 'dns': return t('DNS lookup failed');
      case 'refused': return t('Connection refused');
      case 'handshake': return t('Secure handshake failed');
      case 'stalled': return t('Download stalled');
      case 'timeout': return t('Connection check timed out');
      case 'failed': return t('Could not measure speed');
      default: return t('Not available');
    }
  }

  async function start() {
    if (!alive || !current || blocked || app.nodeSpeedRun || !selected.length || selected.length > limit) return;
    const names = selected.map((s) => s.name);
    const id = crypto.randomUUID?.()
      ?? Array.from(crypto.getRandomValues(new Uint8Array(16)), (n) => n.toString(16).padStart(2, '0')).join('');
    runId = id;
    phase = 'running';
    cancelling = cancelFailed = false;
    results = [];
    q = '';
    sort = 'none';
    const valid = () => alive && current && runId === id;
    app.nodeSpeedRun = {
      id,
      record(index, result) {
        if (valid() && Number.isInteger(index) && index >= 0 && index < names.length) results[index] = result;
      },
    };
    try {
      const reply = await api.testNodeSpeeds(profileId, names, id);
      if (!valid()) return;
      // Final results also cover events the window missed. Keep any completed rows on cancellation.
      reply.results.slice(0, names.length).forEach((result, index) => { results[index] = result; });
      phase = reply.cancelled ? 'cancelled' : completed === names.length ? 'done' : 'failed';
    } catch {
      if (valid()) phase = 'failed';
    } finally {
      if (app.nodeSpeedRun?.id === id) app.nodeSpeedRun = null;
      runId = null;
    }
  }

  async function cancel() {
    const id = runId;
    if (!id || cancelling) return;
    cancelling = true;
    cancelFailed = false;
    try {
      await api.cancelNodeSpeeds(id);
    } catch {
      if (alive && runId === id) {
        cancelling = false;
        cancelFailed = true;
      }
    }
  }

  function focusControl(node: HTMLElement) {
    if (!app.mobile || app.tv) node.focus({ preventScroll: true });
  }

  $effect(() => { if (!current) onclose(); });
  onDestroy(() => {
    alive = false;
    void cancel();
  });
</script>

<Modal title={t('Speed test')} {onclose}>
  <div id="node-speed" class:phone={app.mobile && !app.tv} class:tv={app.tv}>
    <div class="summary">
      <div class="line" role="status">
        <b>{progress}</b>
        {#if phase === 'pick'}
          <span id="node-speed-count" class="chip acc">{t('{n} selected', { n: selected.length })}</span>
        {:else}
          <span id="node-speed-progress" class="muted">{t('{n} of {total}', { n: completed, total: selected.length })}</span>
        {/if}
      </div>
      {#if phase !== 'pick'}
        <div class="bar" aria-hidden="true"><i style:width={`${100 * completed / selected.length}%`}></i></div>
      {/if}
      <p class="muted" id="node-speed-budget">
        <strong>{t('Up to {n} MB total', { n: (selected.length || limit) * 10 })}</strong> · <bdi dir="ltr" class="mono">speed.cloudflare.com</bdi><br />
        {t('Servers run one at a time. Each download stops at 10 MB or 8 seconds. Setup takes extra time and network overhead adds traffic.')}
      </p>
    </div>

    {#if phase === 'pick'}
      <div class="line">
        <label class="search"><Icon name="search" /><input id="node-speed-search" use:focusControl type="search" class="input" placeholder={t('Search nodes, countries, protocols')} bind:value={q} aria-label={t('Search nodes')} /></label>
        <button class="btn ghost" disabled={!selected.length} onclick={() => (selected = [])}>{t('Clear')}</button>
      </div>
      {#if loadFailed}
        <p role="alert" class="warn">{t('Could not load saved servers')}</p>
      {:else if !servers}
        <p role="status" class="muted">{t('Loading…')}</p>
      {:else if !matches.length}
        <p role="status" class="muted">{servers.length ? t('No nodes match “{q}”.', { q }) : t('No nodes yet')}</p>
      {:else}
        <div class="choices twrap" role="group" aria-label={t('Choose 1–10 servers')}>
          {#each matches as server (server.name)}
            {@const checked = selected.includes(server)}
            {@const disabled = !checked && selected.length >= limit}
            <label class:checked class:disabled>
              <input type="checkbox" {checked} {disabled} aria-label={server.name} onchange={() => toggle(server)} />
              <span class="cc" aria-hidden="true">{countryLabel(server.name, app.flags)}</span>
              <bdi class="name" title={server.name}>{displayName(server.name)}</bdi>
              <span class="muted protocol">{server.protocol}</span>
            </label>
          {/each}
        </div>
      {/if}
    {:else}
      <div class="twrap">
        <table id="node-speed-results">
          <thead>
            <tr>
              <th scope="col">{t('Server')}</th>
              <th scope="col" class="r" aria-sort={sort}>
                <button id="node-speed-sort" use:focusControl onclick={() => (sort = sort === 'descending' ? 'ascending' : 'descending')}>
                  {t('Speed')} <span aria-hidden="true">{sort === 'none' ? '↕' : sort === 'ascending' ? '↑' : '↓'}</span>
                </button>
              </th>
            </tr>
          </thead>
          <tbody>
            {#each rows as row (row.server.name)}
              <tr class:active={phase === 'running' && row.index === next}>
                <td><bdi title={row.server.name}>{row.server.name}</bdi></td>
                <td class="r">
                  {#if row.speed != null}
                    <span class="num">{t('{n} Mbit/s', { n: row.speed >= 100 ? Math.round(row.speed) : row.speed.toFixed(row.speed < 1 ? 2 : 1) })}</span>
                    {#if fastest > 0}<div class="bar" aria-hidden="true"><i style:width={`${100 * row.speed / fastest}%`}></i></div>{/if}
                  {:else if row.result}
                    <span class="warn">{failure(row.result)}</span>
                  {:else if phase !== 'running'}
                    <span class="muted">{t('Not tested')}</span>
                  {:else if row.index === next}
                    {cancelling ? t('Cancelling…') : t('Measuring…')}
                  {:else}
                    <span class="muted">—</span>
                  {/if}
                </td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
    {#if blocked && phase !== 'running'}<p role="status" class="warn">{blocked}</p>{/if}
    {#if cancelFailed && phase === 'running'}<p role="alert" class="warn">{t('Could not cancel the test. Try again.')}</p>{/if}
  </div>
  {#snippet footer()}
    <div class="actions" class:phone={app.mobile && !app.tv} class:tv={app.tv}>
      {#if phase === 'running'}
        <button id="node-speed-cancel" class="btn" disabled={cancelling} onclick={cancel}>{cancelling ? t('Cancelling…') : t('Cancel')}</button>
      {:else}
        {#if phase !== 'pick'}
          <button class="btn ghost" onclick={() => (phase = 'pick')}>{t('Choose servers')}</button>
        {:else}
          <button class="btn ghost" onclick={onclose}>{t('Close')}</button>
        {/if}
        <button id="node-speed-start" class="btn primary" disabled={!selected.length || !!blocked || !current} aria-describedby="node-speed-budget" onclick={start}>
          <Icon name="play" />{phase === 'pick' ? t('Start test') : t('Test again')}
        </button>
      {/if}
    </div>
  {/snippet}
</Modal>

<style>
  #node-speed { display: flex; flex-direction: column; min-height: 0; gap: 12px; }
  .summary { display: grid; gap: 8px; }
  .line { display: flex; align-items: center; justify-content: space-between; gap: 8px; flex-wrap: wrap; }
  .line b { font-weight: 500; }
  p { margin: 0; font-size: 12px; line-height: 1.5; overflow-wrap: anywhere; }
  strong { font-weight: 500; color: var(--fg); }
  .search { flex: 1 1 140px; min-width: 0; }
  .search .input { width: 100%; }
  .twrap { max-height: 42vh; min-height: 96px; overscroll-behavior: contain; }
  .choices label { display: flex; align-items: center; gap: 8px; padding: 8px 12px; min-height: 40px; font-size: 13px; cursor: pointer; }
  .choices label + label { border-top: 1px solid var(--line); }
  @media (hover: hover) { .choices label:not(.disabled):hover { background: var(--sunk); } }
  .choices label.checked, tr.active td { background: var(--accent-soft); }
  .choices label.disabled { opacity: .5; cursor: default; }
  .choices input { margin: 0; width: 16px; height: 16px; flex: none; accent-color: var(--accent); }
  .name { flex: 1; min-width: 0; overflow-wrap: anywhere; }
  .protocol { font-size: 12px; max-width: 32%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  table { table-layout: fixed; }
  th.r { width: 44%; padding-block: 0; }
  th button { background: none; color: var(--muted); border: 0; padding: 0 2px; min-height: 36px; }
  th button span { color: var(--accent); }
  td { white-space: normal; overflow-wrap: anywhere; height: 44px; }
  td.r, .warn { font-size: 12px; }
  td .bar { margin-top: 4px; height: 3px; }
  .warn { color: var(--warn); }
  .actions { justify-content: flex-end; }
  .actions .btn { height: auto; min-height: 32px; white-space: normal; }
  .phone .btn, .phone .input { min-height: 40px; }
  .tv .btn, .tv .input, .tv .choices label, .phone .choices label, .phone th button, .tv th button { min-height: 44px; }
  @media (max-width: 420px) {
    td, th, .choices label { padding-inline: 8px; }
    th.r { width: 48%; }
    .btn { padding-inline: 8px; white-space: normal; height: auto; min-height: 32px; }
  }
</style>
