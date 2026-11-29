<script lang="ts">
  import { api, type ShortcutAction, type ShortcutView } from '../lib/api';
  import { t } from '../lib/i18n.svelte';
  import { comboFrom, comboLabel } from '../lib/shortcuts';
  import { app } from '../lib/state.svelte';
  import Icon from './Icon.svelte';

  let view = $state<ShortcutView | null>(null);
  let recording = $state<ShortcutAction | null>(null);
  let rows = $derived<[ShortcutAction, string][]>([
    ['connect', t('Connect or disconnect')],
    ['window', t('Show or hide the window')],
  ]);

  const load = async () => { view = (await app.run(() => api.getShortcuts())) ?? view; };
  // Leaving the tab while recording takes Kova's shortcuts back.
  $effect(() => {
    void load();
    return () => { if (recording) void api.pauseShortcuts(false).catch(() => {}); };
  });

  /** Kova's own shortcuts are let go while recording, or the system would act on them. */
  async function start(action: ShortcutAction, button: HTMLElement) {
    // Not every webview focuses a button that is clicked, and the keys go to what has it.
    button.focus();
    if (recording === action) return cancel();
    recording = action;
    await app.run(() => api.pauseShortcuts(true));
  }

  async function cancel() {
    if (!recording) return;
    recording = null;
    await app.run(() => api.pauseShortcuts(false));
    await load();
  }

  /** Saving registers what is saved, which also ends the pause. */
  async function save(action: ShortcutAction, keys: string | null) {
    recording = null;
    const saved = await app.run(() => api.setShortcut(action, keys));
    if (saved) view = saved;
    else await load();
  }

  function onKey(e: KeyboardEvent, action: ShortcutAction) {
    if (recording !== action) return;
    const bare = !e.ctrlKey && !e.altKey && !e.metaKey;
    // Tab still moves on, and takes the recording with it (see onblur).
    if (bare && e.key === 'Tab') return;
    e.preventDefault();
    e.stopPropagation();
    if (bare && !e.shiftKey && e.key === 'Escape') {
      void cancel();
      return;
    }
    const keys = comboFrom(e);
    if (keys) void save(action, keys);
  }
</script>

{#if view}
  <div class="shortcuts" role="group" aria-label={t('Global shortcuts')}>
    <div class="head">{t('Global shortcuts')}</div>
    <p class="hint">{t('They work while Kova is in the background or in the tray. None is set until you record one.')}</p>
    {#if view.wayland}<p class="hint warn">{t('This is a Wayland session: shortcuts may not work while other windows are in front.')}</p>{/if}
    {#each rows as [action, title] (action)}
      {@const keys = view[action]}
      <div class="row-sw">
        <div>
          <div class="t">{title}</div>
          {#if view.failed.includes(action) && recording !== action}<div class="d warn">{t('Not working: the system did not give Kova this combination. Record another one.')}</div>{/if}
        </div>
        <div class="actions">
          <button class="btn" aria-pressed={recording === action} onclick={(e) => start(action, e.currentTarget)} onkeydown={(e) => onKey(e, action)} onblur={() => { if (recording === action) void cancel(); }}>
            {#if recording === action}{t('Press the keys… (Esc to cancel)')}{:else if keys}<bdi class="kbd" dir="ltr">{comboLabel(keys, app.platform)}</bdi>{:else}{t('Record shortcut')}{/if}
          </button>
          {#if keys}
            <button class="btn ghost clear" aria-label={t('Clear shortcut')} title={t('Clear shortcut')} onclick={() => save(action, null)}><Icon name="x" /></button>
          {/if}
        </div>
      </div>
    {/each}
  </div>
{/if}

<style>
  .shortcuts { margin-top: 12px; padding-top: 12px; border-top: 1px solid var(--line); }
  .head { font-weight: 500; }
  .shortcuts .hint { margin: 2px 0 4px; }
  .row-sw .actions { flex: none; flex-wrap: nowrap; }
  .warn { color: var(--warn); }
  .clear { width: 32px; padding: 0; justify-content: center; }
</style>
