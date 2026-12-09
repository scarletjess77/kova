<script module lang="ts">
  type Action = 'connect' | 'disconnect' | 'rule' | 'global' | 'direct';
  type Network = { id: string; label: string; kind: 'ethernet' | 'wifi' };
  type Rule = Network & { action: Action };
  type View = { current: Network | null; rules: Rule[] };

  // The card can be folded and reopened before a change finishes.
  let pendingChange: Promise<View> | undefined;
</script>

<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { listen } from '@tauri-apps/api/event';
  import { onMount } from 'svelte';
  import { errText } from '../lib/api';
  import { t } from '../lib/i18n.svelte';
  import Icon from './Icon.svelte';

  type Request = 'load' | 'update';

  let mounted = false;
  let refreshQueued = false;
  let view = $state.raw<View | null>(null);
  let busy = $state<Request | null>(null);
  let failure = $state<{ request: Request; error: unknown } | null>(null);
  let current = $derived(view?.current ?? null);
  let currentAction = $derived<Action | ''>(view?.rules.find((rule) => rule.id === current?.id)?.action ?? '');
  let otherRules = $derived(view?.rules.filter((rule) => rule.id !== current?.id) ?? []);
  let actions = $derived<[Action, string][]>([
    ['connect', t('Connect')],
    ['disconnect', t('Disconnect')],
    ['rule', t('Rule mode')],
    ['global', t('Global mode')],
    ['direct', t('Direct mode')],
  ]);

  onMount(() => {
    mounted = true;
    const subscription = listen<null>('network-rules-changed', load).catch((error) => {
      console.warn('Could not listen for network changes', error);
    });
    // Take the initial snapshot once the listener can catch subsequent changes.
    void run('load', async () => {
      await subscription;
      return readView();
    });
    window.addEventListener('focus', load);
    return () => {
      mounted = false;
      window.removeEventListener('focus', load);
      void subscription.then((unlisten) => unlisten?.()).catch((error) => {
        console.warn('Could not remove the network change listener', error);
      });
    };
  });

  async function run(request: Request, fetchView: () => Promise<View | undefined>) {
    if (!mounted || busy) return;
    busy = request;
    // Keep a failed edit visible if a network change queues a refresh.
    if (request === 'update' || failure?.request === 'load') failure = null;
    try {
      const updated = await fetchView();
      if (mounted && updated) view = updated;
    } catch (error) {
      if (mounted) failure = { request, error };
    } finally {
      if (mounted) {
        busy = null;
        if (refreshQueued) {
          refreshQueued = false;
          load();
        }
      }
    }
  }

  async function readView() {
    await pendingChange?.catch(() => {});
    if (mounted) return invoke<View>('get_network_rules');
  }

  function load() {
    if (!mounted) return;
    if (busy) {
      refreshQueued = true;
      return;
    }
    void run('load', readView);
  }

  function change(save: () => Promise<View>) {
    void run('update', () => {
      pendingChange = save().finally(() => { pendingChange = undefined; });
      return pendingChange;
    });
  }

  function selectAction(networkId: string, previous: Action | '', select: HTMLSelectElement) {
    const action = select.value as Action;
    // Keep the displayed selection in step with the last acknowledged rule.
    select.value = previous;
    if (action && action !== previous) {
      change(() => invoke<View>('save_network_rule', { networkId, action }));
    }
  }
</script>

{#snippet networkRow(network: Network, action: Action | '', isCurrent = false)}
  <div class="row-sw network-row">
    <div class="network-label">
      {#if isCurrent}<div class="d">{t('Current network')}</div>{/if}
      <div class="t"><bdi>{network.label}</bdi></div>
      <div class="d">{network.kind === 'wifi' ? t('Wi-Fi') : t('Ethernet')}</div>
    </div>
    <div class="controls">
      <select class="input" aria-label={t('Action for {name}', { name: network.label })} value={action}
        disabled={busy !== null || failure?.request === 'load'}
        onchange={(event) => selectAction(network.id, action, event.currentTarget)}>
        {#if !action}<option value="" disabled>{t('No rule yet')}</option>{/if}
        {#each actions as [value, label] (value)}
          <option {value}>{label}</option>
        {/each}
      </select>
      {#if action}
        <button type="button" class="btn ghost danger icon" aria-label={t('Remove the rule for {name}', { name: network.label })}
          title={t('Remove the rule for {name}', { name: network.label })} disabled={busy !== null || failure?.request === 'load'}
          onclick={() => change(() => invoke<View>('remove_network_rule', { networkId: network.id }))}>
          <Icon name="trash" />
        </button>
      {/if}
    </div>
  </div>
{/snippet}

<section class="network-rules" aria-label={t('Network rules')}>
  <div class="heading">
    <h3>{t('Network rules')}</h3>
    <button type="button" class="btn ghost icon" aria-label={t('Refresh network rules')}
      title={t('Refresh network rules')} class:busy={busy === 'load'} disabled={busy !== null} onclick={load}>
      <Icon name="refresh" />
    </button>
  </div>
  <p class="hint">{t('Rules follow Windows network profiles and work with TUN enabled.')}</p>
  <p class="hint">{t('Rules apply when you switch to a saved network. Kova takes no action on networks without a rule.')}</p>
  <p class="hint">{t('Connect on launch still controls startup. Kova records the first network it detects without applying its rule.')}</p>

  {#if view}
    {#if current}
      {#key current.id}{@render networkRow(current, currentAction, true)}{/key}
    {:else}
      <p class="hint">{t('No active network')}</p>
    {/if}
    {#if otherRules.length}
      <div class="saved">
        <h4>{t('Saved network rules')}</h4>
        {#each otherRules as rule (rule.id)}
          {@render networkRow(rule, rule.action)}
        {/each}
      </div>
    {/if}
  {/if}

  {#if busy}
    <p class="hint" role="status">{busy === 'load' ? t('Loading…') : t('Updating network rules…')}</p>
  {:else if failure}
    <p class="hint error" role="alert">
      {failure.request === 'load' ? t('Could not load network rules') : t('Could not update network rules')}
      <span>{errText(failure.error)}</span>
    </p>
  {/if}
</section>

<style>
  .network-rules { padding-top: 8px; border-top: 1px solid var(--line); }
  .heading, .controls { display: flex; align-items: center; gap: 4px; }
  .heading { justify-content: space-between; }
  h3, h4 { margin: 0; font: 500 13px var(--f-ui); }
  h4 { font-size: 12px; color: var(--muted); }
  .network-row { flex-wrap: wrap; gap: 8px; padding: 8px 0; }
  .network-label { min-width: 0; flex: 1 1 100px; overflow-wrap: anywhere; }
  .controls { max-width: 100%; }
  .controls .input { width: auto; font-size: 12px; }
  .icon { flex: none; padding: 0; width: 32px; justify-content: center; }
  .saved { margin-top: 8px; }
  .saved .network-row { border-top: 0; }
  .saved .network-row + .network-row { border-top: 1px solid var(--line); }
  .error { color: var(--bad); overflow-wrap: anywhere; }
  .error span { display: block; }
</style>
