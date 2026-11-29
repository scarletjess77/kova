<script lang="ts">
  import { openUrl } from '@tauri-apps/plugin-opener';
  import { api } from '../lib/api';
  import { i18n, t } from '../lib/i18n.svelte';
  import { faqUrl } from '../lib/links';
  import { app } from '../lib/state.svelte';
  import Donate from './Donate.svelte';
  import Icon from './Icon.svelte';
  import Modal from './Modal.svelte';
  import ThemePicker from './ThemePicker.svelte';

  let donateOpen = $state(false);
  let themesOpen = $state(false);
</script>

<!-- Dragging moves the window on desktop; a phone has no window to move. -->
<header class="titlebar" data-tauri-drag-region={app.mobile ? undefined : ''}>
  {#if app.mobile && !app.tv}
    <button class="tb-btn menu" onclick={() => app.openNav()} aria-label={t('Menu')} aria-expanded={app.navOpen}><Icon name="menu" /></button>
  {/if}
  <div class="brand" data-tauri-drag-region={app.mobile ? undefined : ''}>
    <svg viewBox="0 0 24 24" aria-hidden="true"><rect x="2" y="2" width="20" height="20" rx="6" fill="var(--accent)" /><path d="M8.5 7v10M15.5 7l-5.2 5 5.2 5" stroke="var(--accent-fg)" stroke-width="2.4" fill="none" stroke-linecap="round" stroke-linejoin="round" /></svg>
    Kova
  </div>
  {#if app.activeProfile}
    <div class="tb-profile" data-tauri-drag-region={app.mobile ? undefined : ''}>/ <b>{app.activeProfile.name}</b></div>
  {/if}
  <div class="spacer" data-tauri-drag-region={app.mobile ? undefined : ''}></div>
  <button class="tb-btn" onclick={() => { if (app.view !== 'dashboard') { app.go('dashboard'); app.editingLayout = true; } else { app.editingLayout = !app.editingLayout; } }} title={t('Edit layout')} aria-label={t('Edit layout')} aria-pressed={app.editingLayout}><Icon name="edit" /></button>
  <button class="tb-btn donate" onclick={() => (donateOpen = true)} title={t('Donate')} aria-label={t('Donate')}><Icon name="heart" />{#if !app.mobile}<span>{t('Donate')}</span>{/if}</button>
  <button class="tb-btn" onclick={() => app.run(() => openUrl(faqUrl(i18n.lang)))} title={t('FAQ')} aria-label={t('FAQ')}><Icon name="help" /></button>
  <button class="tb-btn" onclick={() => (themesOpen = true)} title={t('Theme')} aria-label={t('Theme')} aria-haspopup="dialog"><Icon name="moon" /></button>
  {#if !app.mobile}
    <div class="winctl">
      <button onclick={() => api.windowAction('minimize')} aria-label={t('Minimize')}><Icon name="min" /></button>
      <button onclick={() => api.windowAction('maximize')} aria-label={t('Maximize')}><Icon name="max" /></button>
      <button class="close" onclick={() => api.windowAction('hide')} aria-label={t('Close to tray')} title={t('Close to tray')}><Icon name="x" /></button>
    </div>
  {/if}
</header>

{#if donateOpen}
  <Modal title={t('Support Kova')} onclose={() => (donateOpen = false)}>
    <Donate />
  </Modal>
{/if}

{#if themesOpen}
  <Modal title={t('Theme')} onclose={() => (themesOpen = false)}>
    <ThemePicker />
  </Modal>
{/if}

<style>
  .titlebar { grid-column: 1 / -1; display: flex; align-items: center; gap: 12px; padding-inline-start: 14px; border-bottom: 1px solid var(--line); background: var(--win); }
  .brand { display: flex; align-items: center; gap: 8px; font-family: var(--f-display); font-weight: 500; font-size: 13px; letter-spacing: .02em; }
  .brand svg { width: 20px; height: 20px; }
  .tb-profile { color: var(--muted); font-size: 12px; display: flex; gap: 8px; min-width: 0; }
  .tb-profile b { font-weight: 500; color: var(--fg); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .spacer { flex: 1; align-self: stretch; }
  .tb-btn { height: 28px; width: 30px; display: grid; place-items: center; border: 0; background: none; border-radius: 6px; color: var(--muted); }
  @media (hover: hover) { .tb-btn:hover { background: var(--sunk); color: var(--fg); } }
  .tb-btn[aria-pressed='true'] { background: var(--accent-soft); color: var(--fg); }
  .tb-btn.donate { width: auto; gap: 6px; padding: 0 8px; display: flex; align-items: center; font-size: 12px; font-weight: 500; }
  .tb-btn.donate :global(.i) { width: 15px; height: 15px; }
  .winctl { display: flex; height: 100%; }
  :global(.app.mobile) .titlebar { padding: 0 6px; gap: 8px; }
  :global(.app.mobile) .tb-btn { width: 40px; height: 40px; border-radius: 10px; flex-shrink: 0; }
  :global(.app.mobile) .tb-btn :global(.i) { width: 20px; height: 20px; }
  :global(.app.mobile) .tb-btn.donate { width: 40px; padding: 0; justify-content: center; }
  .winctl button { width: 46px; display: grid; place-items: center; color: var(--muted); border: 0; background: none; }
  .winctl button:hover { background: var(--sunk); }
  .winctl .close:hover { background: #c42b1c; color: #fff; }
  .winctl :global(.i) { width: 14px; height: 14px; stroke-width: 1.4; }
</style>
