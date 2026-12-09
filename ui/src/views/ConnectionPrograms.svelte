<script lang="ts">
  import Icon from '../components/Icon.svelte';
  import {
    canRouteProgram, canStageProgramRoute, currentProgramProtection, groupPrograms, programKey,
    type LiveConnection, type ProgramRoutingSnapshot, type ProgramTarget,
  } from '../lib/connection-programs';
  import { fmtBytes, fmtSpeed } from '../lib/format';
  import { t, tn } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';

  let { rows, live, closing, routingSnapshot, oncloseprogram }: {
    rows: LiveConnection[];
    live: boolean;
    closing: boolean;
    routingSnapshot: ProgramRoutingSnapshot | null;
    oncloseprogram: (key: string) => Promise<void>;
  } = $props();

  let programs = $derived(groupPrograms(rows));
  let protection = $derived(currentProgramProtection(app.status.connection_run_id, routingSnapshot));
  let rulesByProgram = $derived.by(() => {
    const rules = new Map<string, { target: string; active: boolean }>();
    for (const rule of app.ruleSettings?.core.custom_rules ?? []) {
      const key = rule.kind === 'process-name' ? programKey(rule.value) : null;
      if (key !== null && !rules.has(key)) {
        rules.set(key, { target: rule.target, active: !rule.disabled && rule.server === undefined });
      }
    }
    return rules;
  });
  let targets = $derived([
    ['Proxy', t('Proxy')], ['DIRECT', t('Direct')], ['REJECT', t('Block')],
  ] as const);
  let settings = $derived(app.settings);
  let needsRuleMode = $derived(settings && settings.core.mode !== 'rule');
  let needsClashRules = $derived(settings && app.activeProfile?.format === 'clash' && !settings.core.apply_rules_to_clash_profiles);

  function route(name: string, target: ProgramTarget) {
    if (!live || !settings || app.status.busy || app.applyingRules || !canStageProgramRoute(name, target, protection)) return;
    app.stageProgramRoute(name, target);
  }
</script>

{#if live && (needsRuleMode || needsClashRules)}
  <div class="hint warn-text rule-hints">
    {#if needsRuleMode}<p>{t('Program rules take effect in Rule mode.')}</p>{/if}
    {#if needsClashRules}<p>{t('Turn on “Apply to imported Clash profiles” in Rules to use program rules with this profile.')}</p>{/if}
  </div>
{/if}

{#if app.platform === 'android'}
  <p class="hint rule-hints">{t('Android VPN traffic appears under Unknown program.')}</p>
{/if}

{#if programs.length}
  {#if live && protection === null}
    <p class="hint rule-hints">{t('Waiting for current program routes.')}</p>
  {/if}
  <ul class="twrap program-list" aria-label={t('Programs')}>
    {#each programs as program (program.key)}
      {@const key = program.key}
      {@const rule = key === null ? undefined : rulesByProgram.get(key)}
      {@const protectedProgram = key !== null && protection?.has(key)}
      <li class="program">
        <div class="name">
          <strong class="mono selectable" dir="auto">{program.name || t('Unknown program')}</strong>
          <span class="muted">{tn(program.count, '{n} connection now', '{n} connections now')}</span>
          {#if protectedProgram}<span class="muted">{t('Kova’s Direct rule takes priority.')}</span>{/if}
        </div>
        <dl class="metrics">
          <div><dt>{t('Download')}</dt><dd class="num dn">{program.dl > 0 ? fmtSpeed(program.dl) : '—'}</dd></div>
          <div><dt>{t('Upload')}</dt><dd class="num up">{program.ul > 0 ? fmtSpeed(program.ul) : '—'}</dd></div>
          <div><dt>{t('Total')}</dt><dd class="num">{fmtBytes(program.total)}</dd></div>
        </dl>
        {#if key !== null}
          {@const routable = canRouteProgram(program.name)}
          <div class="actions" role="group" aria-label={program.name}>
            {#each targets as [target, label] (target)}
              {@const canStage = canStageProgramRoute(program.name, target, protection)}
              <button class="btn route" disabled={!live || !settings || app.status.busy || app.applyingRules || !canStage}
                aria-pressed={canStage && rule?.active === true && rule.target === target}
                title={routable ? undefined : t('This program name can’t be used in a rule.')}
                onclick={() => route(program.name, target)}>{label}</button>
            {/each}
            <button class="btn ghost danger close" disabled={!live || closing} onclick={() => oncloseprogram(key)}
              aria-label={t('Close all connections for {name}', { name: program.name })}
              title={t('Close all connections for {name}', { name: program.name })}><Icon name="x" /></button>
          </div>
        {/if}
      </li>
    {/each}
  </ul>
{:else}
  <div class="twrap none">{live ? t('No open connections match this filter.') : t('Connect to see live connections.')}</div>
{/if}

<style>
  .rule-hints { margin-block: 0 12px; }
  .rule-hints p { margin: 0; }
  .program-list { list-style: none; margin: 0; padding: 0; max-height: calc(100vh - 190px); }
  .program { display: flex; flex-wrap: wrap; align-items: center; gap: 8px 16px; padding: 10px 12px; }
  .program + .program { border-top: 1px solid var(--line); }
  .name { flex: 1 1 8rem; min-width: 0; display: flex; flex-direction: column; font-size: 12px; }
  .name strong { font-size: 13px; font-weight: 500; overflow-wrap: anywhere; }
  .metrics { display: flex; flex-wrap: wrap; gap: 4px 12px; min-width: 0; margin: 0; font-size: 12px; }
  .metrics > div { min-width: 4.25rem; }
  .metrics dt { color: var(--muted); }
  .metrics dd { margin: 0; white-space: nowrap; }
  .route { padding-inline: 8px; font-size: 12px; }
  .route[aria-pressed='true'] { background: var(--accent); color: var(--accent-fg); border-color: var(--accent); }
  .close { width: 32px; justify-content: center; padding: 0; }
  .none { color: var(--muted); padding: 24px 12px; font-size: 13px; }
  @container (width > 600px) {
    .program-list { display: grid; grid-template-columns: minmax(8rem, 1fr) repeat(3, minmax(4.25rem, max-content)) minmax(0, max-content); column-gap: 12px; }
    .program { display: grid; grid-column: 1 / -1; grid-template-columns: subgrid; column-gap: inherit; }
    .metrics { display: grid; grid-column: 2 / 5; grid-template-columns: subgrid; }
    .program > .actions { grid-column: 5; }
  }
  @container (max-width: 600px) {
    .name, .metrics { flex-basis: 100%; }
    .metrics > div { flex: 1; }
  }
</style>
