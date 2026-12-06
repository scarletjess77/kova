<script lang="ts">
  import { t, tn } from '../lib/i18n.svelte';
  import Icon from './Icon.svelte';

  let { count }: { count: number } = $props();
</script>

<div class="warning">
  <Icon name="alert" />
  <div>
    <b>{tn(count, 'This import contains {n} certificate authority', 'This import contains {n} certificate authorities')}</b>
    <p>{t('These authorities can verify certificates for connections made by the proxy core. Trust them only if you know their source.')}</p>
  </div>
</div>

<style>
  .warning { display: flex; gap: 8px; padding: 10px 12px; border-radius: var(--r); background: var(--warn-soft); color: var(--warn); font-size: 13px; }
  .warning :global(.i) { width: 16px; height: 16px; flex: none; }
  p { margin: 4px 0 0; }
</style>
