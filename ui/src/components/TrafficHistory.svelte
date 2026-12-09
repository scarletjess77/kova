<script module lang="ts">
  interface Traffic {
    upload: number;
    download: number;
  }

  interface Program extends Traffic {
    name: string | null;
  }

  interface Day extends Traffic {
    day: number;
    programs: Program[];
  }

  interface Report {
    days: Day[];
    estimate: { profile_name: string; exhausted_at: number } | null;
  }

  const byTraffic = (a: Traffic, b: Traffic) => (b.download + b.upload) - (a.download + a.upload);

  function sumPrograms(days: Day[]): Program[] {
    const totals = new Map<string | null, Program>();
    for (const day of days) {
      for (const { name, upload, download } of day.programs) {
        const total = totals.get(name) ?? { name, upload: 0, download: 0 };
        total.upload += upload;
        total.download += download;
        totals.set(name, total);
      }
    }
    return [...totals.values()].sort(byTraffic);
  }

  // Wait for a deletion if the History tab was reopened while it was in progress.
  let pendingDeletion: Promise<void> | undefined;
</script>

<script lang="ts">
  import { invoke } from '@tauri-apps/api/core';
  import { onMount, tick } from 'svelte';
  import { errText } from '../lib/api';
  import { fmtBytes, fmtDate } from '../lib/format';
  import { t } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';
  import Icon from './Icon.svelte';
  import Modal from './Modal.svelte';

  let report = $state.raw<Report | null>(null);
  let mounted = false;
  let loading = $state(false);
  let loadError = $state<{ error: unknown } | null>(null);
  let deleteError = $state<{ error: unknown } | null>(null);
  let confirming = $state(false);
  let deleting = $state(false);
  let selectedDay = $state<number | null>(null);
  let selectedProgram = $state.raw<Program | null>(null);
  let heading = $state<HTMLHeadingElement>();
  let deleteButton = $state<HTMLButtonElement>();
  let cancelButton = $state<HTMLButtonElement>();

  let days = $derived([...(report?.days ?? [])].sort((a, b) => b.day - a.day));
  let allPrograms = $derived(sumPrograms(days));
  let day = $derived(days.find((row) => row.day === selectedDay));
  let programs = $derived(day ? [...day.programs].sort(byTraffic) : allPrograms);
  let estimate = $derived(report?.estimate);
  let exhaustionDate = $derived(estimate ? fmtDate(estimate.exhausted_at) : '');

  onMount(() => {
    mounted = true;
    void load();
    return () => { mounted = false; };
  });

  async function load() {
    if (!mounted || loading || deleting || confirming) return;
    loading = true;
    loadError = null;
    try {
      await pendingDeletion?.catch(() => {});
      if (!mounted) return;
      const nextReport = await invoke<Report>('get_traffic_history');
      if (!mounted) return;

      report = nextReport;
      if (selectedDay !== null && !nextReport.days.some((row) => row.day === selectedDay)) {
        selectedDay = null;
      }
      if (selectedProgram !== null) {
        const name = selectedProgram.name;
        selectedProgram = allPrograms.find((program) => program.name === name) ?? null;
      }
    } catch (error) {
      if (mounted) loadError = { error };
    } finally {
      if (mounted) loading = false;
    }
  }

  async function openConfirmation() {
    if (!mounted || loading || deleting || confirming) return;
    deleteError = null;
    confirming = true;
    await tick();
    if (mounted && confirming) cancelButton?.focus();
  }

  async function closeConfirmation() {
    if (!mounted) return;
    confirming = false;
    await tick();
    if (mounted && !confirming) (deleting ? heading : deleteButton)?.focus();
  }

  function keepConfirmationFocus(event: KeyboardEvent) {
    if (!confirming || event.key !== 'Tab') return;
    const dialog = cancelButton?.closest('[role="dialog"]');
    if (!dialog) return;

    const buttons = dialog.querySelectorAll<HTMLButtonElement>('button:not(:disabled)');
    const first = buttons[0];
    const last = buttons[buttons.length - 1];
    const active = document.activeElement;
    if (dialog.contains(active) && active !== (event.shiftKey ? first : last)) return;

    event.preventDefault();
    (event.shiftKey ? last : first)?.focus();
  }

  async function remove() {
    if (!mounted || loading || deleting || !confirming || pendingDeletion) return;
    deleting = true;
    deleteError = null;
    cancelButton?.focus();
    try {
      pendingDeletion = invoke<void>('delete_traffic_history');
      await pendingDeletion;
      if (!mounted) return;
      report = { days: [], estimate: null };
      loadError = null;
      selectedDay = null;
      selectedProgram = null;
    } catch (error) {
      if (mounted) deleteError = { error };
      return;
    } finally {
      pendingDeletion = undefined;
      if (mounted) deleting = false;
    }
    if (mounted && confirming) await closeConfirmation();
  }
</script>

<svelte:window onkeydown={keepConfirmationFocus} />

<div class="history" inert={confirming}>
  <div class="history-head">
    <h2 tabindex="-1" bind:this={heading}>{t('Traffic history for the last 30 days')}</h2>
    <div class="history-actions">
      <button type="button" class="btn" class:busy={loading} disabled={loading || deleting} onclick={load}>
        <Icon name="refresh" />{t('Refresh')}
      </button>
      <button class="btn danger" bind:this={deleteButton} disabled={loading || deleting} onclick={openConfirmation}>
        <Icon name="trash" />{t('Delete history')}
      </button>
    </div>
  </div>
  <p class="muted">{t('History is stored on this device and records only Mihomo traffic. Usage is estimated from polling, which can miss short connections. Days are grouped in UTC.')}</p>
  {#if app.platform === 'android'}
    <p class="muted">{t('Android VPN traffic appears under Unknown program.')}</p>
  {/if}

  {#if estimate && exhaustionDate}
    <p>{t('{profile} is estimated to run out of data on {date} UTC.', { profile: estimate.profile_name, date: exhaustionDate })}</p>
  {/if}

  {#if deleteError && !confirming}
    {@render deletionError(deleteError.error)}
  {/if}

  {#if loading}
    <p class="muted" role="status">{t('Loading…')}</p>
  {/if}

  {#if loadError}
    <div class="empty">
      <p role="alert">{t('Could not load traffic history: {error}', { error: errText(loadError.error) })}</p>
      <button class="btn" disabled={loading || deleting} onclick={load}>{t('Retry')}</button>
    </div>
  {/if}

  {#if report && !days.length}
    <div class="empty" role="status">
      <b>{t('No traffic history yet')}</b>
      <span>{t('Connect with Mihomo to start recording traffic.')}</span>
    </div>
  {:else if report}
    <div class="history-tables">
      <div class="history-panel">
        <h3>{t('Daily usage')}</h3>
        <select class="input" bind:value={selectedProgram} aria-label={t('Filter by program')}>
          <option value={null}>{t('All programs')}</option>
          {#each allPrograms as program (program.name)}
            <option value={program}>{program.name ?? t('Unknown program')}</option>
          {/each}
        </select>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex (the scrollable table needs a keyboard tab stop) -->
        <div class="twrap" role="region" tabindex="0" aria-label={t('Daily usage')}>
          <table>
            <thead>{@render columns(t('Date'))}</thead>
            <tbody>
              {#each days as row (row.day)}
                {@const date = fmtDate(row.day)}
                {@const usage = selectedProgram ? row.programs.find((program) => program.name === selectedProgram?.name) : row}
                <tr>
                  <td><time datetime={date} dir="ltr">{date}</time></td>
                  {@render amounts(usage)}
                </tr>
              {/each}
            </tbody>
          </table>
        </div>
      </div>

      <div class="history-panel">
        <h3>{t('Programs')}</h3>
        <select class="input" bind:value={selectedDay} aria-label={t('Filter by day')}>
          <option value={null}>{t('All days')}</option>
          {#each days as row (row.day)}
            <option value={row.day}>{fmtDate(row.day)}</option>
          {/each}
        </select>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex (the scrollable table needs a keyboard tab stop) -->
        <div class="twrap" role="region" tabindex="0" aria-label={t('Programs')}>
          <table>
            <thead>{@render columns(t('App'))}</thead>
            <tbody>
              {#each programs as program (program.name)}
                <tr>
                  <td class="program"><bdi>{program.name ?? t('Unknown program')}</bdi></td>
                  {@render amounts(program)}
                </tr>
              {:else}
                <tr><td class="muted" colspan="3">{t('No program usage recorded.')}</td></tr>
              {/each}
            </tbody>
          </table>
        </div>
      </div>
    </div>
  {/if}
</div>

{#snippet columns(label: string)}
  <tr><th scope="col">{label}</th><th scope="col" class="r">{t('Download')}</th><th scope="col" class="r">{t('Upload')}</th></tr>
{/snippet}

{#snippet amounts(usage: Traffic | undefined)}
  <td class="r num">{fmtBytes(usage?.download ?? 0)}</td>
  <td class="r num up">{fmtBytes(usage?.upload ?? 0)}</td>
{/snippet}

{#snippet deletionError(error: unknown)}
  <p role="alert">{t('Could not delete traffic history: {error}', { error: errText(error) })}</p>
{/snippet}

{#if confirming}
  <Modal title={t('Delete traffic history?')} onclose={closeConfirmation}>
    <p>{t('This permanently deletes traffic history and provider usage samples from this device.')}</p>
    {#if deleteError}{@render deletionError(deleteError.error)}{/if}
    {#snippet footer()}
      <button class="btn ghost" bind:this={cancelButton} onclick={closeConfirmation}>{t('Cancel')}</button>
      <button class="btn danger" disabled={deleting} onclick={remove}>{deleting ? t('Working…') : t('Delete')}</button>
    {/snippet}
  </Modal>
{/if}

<style>
  .history { display: grid; gap: 12px; }
  .history-head { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 8px; }
  .history-actions { display: flex; flex-wrap: wrap; gap: 8px; }
  h2, h3, p { margin: 0; }
  h2, h3 { font: 500 14px var(--f-ui); }
  p { overflow-wrap: anywhere; }
  .history-tables, .history-panel { display: grid; gap: 8px; min-width: 0; align-content: start; }
  .history-tables { gap: 16px; }
  .twrap { max-height: 18rem; }
  th, td { padding-inline: 8px; }
  th, td:not(.num) { white-space: normal; }
  th, .program { overflow-wrap: anywhere; }
  @container (min-width: 700px) { .history-tables { grid-template-columns: repeat(2, minmax(0, 1fr)); } }
</style>
