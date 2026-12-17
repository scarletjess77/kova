<script lang="ts">
  import { api, errText, UDP_TEST_ENDPOINT, type NodeDetails, type NodeDiagnosis } from '../lib/api';
  import { t, tn } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';
  import Icon from './Icon.svelte';
  import Modal from './Modal.svelte';

  let { name, onclose }: { name: string; onclose: () => void } = $props();

  const target = (() => ({ profileId: app.settings?.active_profile ?? '', name }))();
  let loaded = $state.raw<{ generation: number; details: NodeDetails | null; error: string | null } | null>(null);
  let sameTarget = $derived(!!target.profileId && app.settings?.active_profile === target.profileId && name === target.name);
  let currentDetails = $derived(sameTarget && loaded?.generation === app.profileConfigGeneration ? loaded : null);
  let details = $derived(currentDetails?.details ?? null);
  let error = $derived(currentDetails?.error ?? null);
  // Only compare fields the engine marks public. Never keep raw config in the test cache.
  let detailsKey = $derived(details ? JSON.stringify(details.fields
    .filter((field) => !field.secret && field.label !== 'Username')
    .map(({ label, value }) => [label, value])) : null);
  let sameUdpTarget = $derived(app.udpTest?.profileId === target.profileId && app.udpTest.name === target.name);
  let udpTest = $derived.by(() => {
    const test = app.udpTest;
    if (!test || !sameUdpTarget || test.generation !== app.profileConfigGeneration) return null;
    if (test.kind === 'pending' && detailsKey === null) return test;
    return test.detailsKey === detailsKey ? test : null;
  });
  let udpBusy = $derived(app.udpTest?.kind === 'pending');
  let udpBlocked = $derived(udpBusy && !udpTest);
  let udpResult = $derived(udpTest?.kind === 'result' ? udpTest.result : null);
  let checking = $state(false);
  let restriction = $derived(!app.mobile && app.status.draining != null ? t('Disconnecting') : app.nodeTestRestriction);
  let diagnosis = $state.raw<NodeDiagnosis | null>(null);
  let testBusy = $derived(udpBusy || app.diagnosingNode || !!app.nodeSpeedRun);
  // Rows whose secret is showing.
  let shown = $state<number[]>([]);

  $effect(() => {
    if (!sameTarget) { onclose(); return; }
    const generation = app.profileConfigGeneration;
    diagnosis = null;
    checking = false;
    let current = true;
    const isCurrent = () => current && generation === app.profileConfigGeneration;
    loaded = null;
    shown = [];
    void api.nodeDetails(target.profileId, target.name).then(
      (details) => {
        if (isCurrent()) loaded = { generation, details, error: null };
      },
      (e) => {
        if (isCurrent()) loaded = { generation, details: null, error: errText(e) };
      },
    );
    return () => { current = false; checking = false; };
  });

  async function checkConnection() {
    if (!details?.can_diagnose || restriction || testBusy) return;
    const generation = app.profileConfigGeneration;
    app.diagnosingNode = true;
    checking = true;
    diagnosis = null;
    try {
      const result = await api.diagnoseNode(target.profileId, target.name)
        .catch(() => ({ status: 'unavailable', bytes: 0 } as const));
      if (checking && sameTarget && generation === app.profileConfigGeneration) diagnosis = result;
    } finally {
      checking = false;
      app.diagnosingNode = false;
    }
  }

  function evidence(result: NodeDiagnosis) {
    switch (result.status) {
      case 'ok': return t('Download completed');
      case 'dns': return t('DNS lookup failed');
      case 'refused': return t('Connection refused');
      case 'handshake': return t('Secure handshake failed');
      case 'stalled': return t('Download stalled');
      case 'timeout': return t('Connection check timed out');
      case 'failed': return t('Connection check failed');
      default: return t('Connection check unavailable');
    }
  }

  function testUdp() {
    if (details?.can_test_udp && !testBusy && detailsKey !== null) void app.testNodeUdp(target.profileId, target.name, detailsKey);
  }

  // The engine sends English labels; they can't be extracted from data, so each is
  // spelled out here.
  let LABEL = $derived<Record<string, string>>({
    'Name': t('Name'), 'Protocol': t('Protocol'), 'Server': t('Server'), 'Port': t('Port'), 'Transport': t('Transport'), 'Path': t('Path'),
    'Host header': t('Host header'), 'Service name': t('Service name'), 'Mode': t('Mode'), 'Extra settings': t('Extra settings'),
    'Security': t('Security'), 'Server name (SNI)': t('Server name (SNI)'), 'ALPN': t('ALPN'), 'Fingerprint': t('Fingerprint'),
    'Allow insecure': t('Allow insecure'), 'Certificate pin': t('Certificate pin'), 'Encrypted Client Hello': t('Encrypted Client Hello'),
    'Reality public key': t('Reality public key'), 'Reality short ID': t('Reality short ID'), 'Reality spider path': t('Reality spider path'),
    'UDP': t('UDP'), 'Multiplexing': t('Multiplexing'), 'UUID': t('UUID'), 'Flow': t('Flow'), 'Encryption': t('Encryption'),
    'Alter ID': t('Alter ID'), 'Cipher': t('Cipher'), 'Method': t('Method'), 'Username': t('Username'), 'Password': t('Password'),
    'Padding': t('Padding'), 'Plugin': t('Plugin'), 'Plugin option': t('Plugin option'), 'Obfuscation': t('Obfuscation'),
    'Obfuscation password': t('Obfuscation password'), 'Port hopping': t('Port hopping'), 'Upload limit': t('Upload limit'),
    'Download limit': t('Download limit'), 'Congestion control': t('Congestion control'), 'UDP relay mode': t('UDP relay mode'),
    'Private key': t('Private key'), 'Public key': t('Public key'), 'Pre-shared key': t('Pre-shared key'), 'Addresses': t('Addresses'),
    'MTU': t('MTU'), 'Reserved bytes': t('Reserved bytes'), 'Type': t('Type'), 'Share link': t('Share link'),
  });
  const label = (l: string) => LABEL[l] ?? l;
  // The engine words the multiplexing value in English; protocol names stay as they are.
  const mux = (v: string): string => {
    const m = v.match(/^Xray Mux, (\d+) connections$/);
    if (m) return t('Xray Mux, {n} connections', { n: m[1] });
    return v.endsWith(', padding') ? mux(v.slice(0, -9)) + t(', padding') : v;
  };
  const plain = (v: string, l = '') => (v === 'Yes' ? t('Yes') : v === 'No' ? t('No') : l === 'Multiplexing' ? mux(v) : v);

  let share = $derived(details?.fields.find((f) => f.label === 'Share link')?.value ?? null);
  const flip = (i: number) => (shown = shown.includes(i) ? shown.filter((x) => x !== i) : [...shown, i]);
  const copy = (v: string) => app.run(() => navigator.clipboard.writeText(v), t('Copied'));
</script>

<Modal title={target.name} {onclose}>
  {#if details && !details.can_diagnose}
    <p id="node-check-status" class="udp-status muted">{t('Connection check unavailable')}</p>
  {:else if details}
    <div class="udp" class:phone={app.mobile && !app.tv} class:tv={app.tv}>
      <div class="udp-action">
        <p id="node-check-endpoint" class="udp-endpoint muted">{t('Up to 32 KB from {endpoint}', { endpoint: 'speed.cloudflare.com' })}</p>
        <button class="btn" class:busy={checking} aria-disabled={testBusy || !!restriction} aria-describedby={udpBusy ? 'node-check-endpoint node-udp-status' : 'node-check-endpoint node-check-status'} onclick={checkConnection}><Icon name="link" />{t('Check connection')}</button>
      </div>
      <div role="status" id="node-check-status">
        {#if app.nodeSpeedRun}
          <p class="udp-status muted">{t('A speed test is already running')}</p>
        {:else if app.diagnosingNode}
          <p class="udp-status muted">{checking ? t('Checking…') : t('A connection check is already running')}</p>
        {:else if restriction}
          <p class="udp-status muted">{restriction}</p>
        {:else if diagnosis}
          <p class="udp-status">
            <span class:ok={diagnosis.status === 'ok'} class:warn={diagnosis.status !== 'ok'}>{evidence(diagnosis)}</span>
            {#if diagnosis.bytes > 0} · {tn(diagnosis.bytes, '{n} byte received', '{n} bytes received')}{/if}
          </p>
        {/if}
      </div>
    </div>
  {/if}
  {#if details && !details.can_test_udp}
    <p id="node-udp-status" class="udp-status muted">{udpBusy ? t('A UDP test is already running') : t('UDP test unsupported')}</p>
  {:else if details || udpBusy}
    <div class="udp" class:phone={app.mobile && !app.tv} class:tv={app.tv}>
      <div class="udp-action">
        <p id="node-udp-endpoint" class="udp-endpoint muted">{t('Test endpoint')} <bdi dir="ltr" class="mono">{udpResult?.endpoint ?? UDP_TEST_ENDPOINT}</bdi></p>
        <button class="btn" class:busy={udpTest?.kind === 'pending'} aria-disabled={!details || testBusy}
          aria-describedby={details && app.diagnosingNode ? 'node-udp-endpoint node-check-status' : udpBlocked ? 'node-udp-endpoint node-udp-blocked' : 'node-udp-endpoint'} onclick={testUdp}><Icon name="bolt" />{t('Test UDP')}</button>
      </div>
      <div role="status" id="node-udp-status">
        {#if udpTest?.kind === 'pending'}
          <p class="udp-status muted">{t('Testing UDP…')}</p>
        {:else if udpBlocked}
          <p id="node-udp-blocked" class="udp-status muted">{t('A UDP test is already running')}</p>
        {:else if udpTest?.kind === 'error'}
          <p class="udp-status bad">{errText(udpTest.error, 'udp')}</p>
        {:else if udpResult}
          <p class="udp-status">
            {#if udpResult.status === 'passed'}
              <span class="ok">{t('UDP test passed')}</span>
            {:else if udpResult.status === 'no_reply'}
              <span class="warn">{t('No UDP reply')}</span>
            {:else}
              {t('UDP test unsupported')}
            {/if}
          </p>
          {#if udpResult.status !== 'unsupported'}
            <dl class="udp-metrics">
              <div>
                <dt>{t('Median latency')}</dt>
                <dd>{udpResult.latency_ms === null ? t('Not available') : t('{n} ms', { n: udpResult.latency_ms })}</dd>
              </div>
              <div>
                <dt>{t('Packet loss')}</dt>
                <dd>{#if udpResult.sent > 0}<bdi dir="ltr">{Math.round(100 * (udpResult.sent - udpResult.received) / udpResult.sent)}%</bdi>{:else}{t('Not available')}{/if}</dd>
              </div>
              <div>
                <dt>{t('Replies')}</dt>
                <dd>{t('{n} of {total}', { n: udpResult.received, total: udpResult.sent })}</dd>
              </div>
            </dl>
            <p class="udp-note muted">{t('The reply timeout is {timeout}. Packets without a reply in that time count as lost.', { timeout: t('{n} ms', { n: udpResult.timeout_ms }) })}</p>
          {/if}
        {/if}
      </div>
    </div>
  {/if}
  {#if error}
    <p class="bad">{error}</p>
  {:else if !details}
    <p class="muted">{t('Loading…')}</p>
  {:else}
    <p class="hint">{t('Secrets are hidden until you press Show. Anyone who sees them can use this server.')}</p>
    <dl class="fields">
      {#each details.fields as f, i (i)}
        {@const hide = f.secret && !shown.includes(i)}
        <div class="row">
          <dt>{label(f.label)}</dt>
          <dd class="mono selectable" class:masked={hide}>{hide ? '••••••••' : plain(f.value, f.label)}</dd>
          <div class="ops">
            {#if f.secret}
              <button class="x" onclick={() => flip(i)} aria-pressed={!hide} title={hide ? t('Show') : t('Hide')} aria-label={hide ? t('Show') : t('Hide')}><Icon name={hide ? 'eye' : 'eye-off'} /></button>
            {/if}
            <button class="x" onclick={() => copy(f.value)} title={t('Copy')} aria-label={t('Copy')}><Icon name="copy" /></button>
          </div>
        </div>
      {/each}
    </dl>
    {#if details.raw}
      <details>
        <summary>{t('Raw configuration')}</summary>
        <textarea class="input mono raw" readonly rows="10" value={details.raw}></textarea>
      </details>
    {/if}
  {/if}
  {#snippet footer()}
    {#if share}<button class="btn" onclick={() => copy(share!)}><Icon name="link" />{t('Copy share link')}</button>{/if}
    <button class="btn" onclick={onclose}>{t('Close')}</button>
  {/snippet}
</Modal>

<style>
  .hint { margin: 0; }
  .bad { color: var(--bad); margin: 0; }
  .ok { color: var(--ok); }
  .warn { color: var(--warn); }
  .udp, .fields { border: 1px solid var(--line); border-radius: var(--r); }
  .udp { padding: 10px 12px; }
  .udp-action, .udp-metrics { display: flex; flex-wrap: wrap; gap: 8px 16px; }
  .udp-action { align-items: center; }
  .udp-endpoint { margin: 0; font-size: 12px; overflow-wrap: anywhere; }
  .udp .btn { height: auto; min-height: 32px; white-space: normal; }
  .udp.phone .btn { min-height: 40px; }
  .udp.tv .btn { min-height: 44px; }
  .udp .btn[aria-disabled='true'] { opacity: .55; cursor: default; }
  .udp-status { margin: 8px 0 0; overflow-wrap: anywhere; }
  .udp-metrics { margin: 8px 0 0; }
  .udp-note { margin: 8px 0 0; font-size: 12px; }
  .fields { margin: 0; display: flex; flex-direction: column; }
  .row { display: grid; grid-template-columns: minmax(110px, 170px) minmax(0, 1fr) auto; gap: 4px 12px; align-items: center; padding: 6px 6px 6px 12px; }
  .row + .row { border-top: 1px solid var(--line); }
  dt { color: var(--muted); font-size: 12px; }
  dd { margin: 0; font-size: 12px; overflow-wrap: anywhere; min-width: 0; }
  dd.masked { color: var(--faint); letter-spacing: 1px; }
  .ops { display: flex; gap: 2px; }
  summary { cursor: pointer; font-size: 13px; color: var(--muted); }
  .raw { margin-top: 8px; width: 100%; resize: vertical; font-size: 12px; white-space: pre; }
  @media (max-width: 480px) {
    .row { grid-template-columns: minmax(0, 1fr) auto; }
    dt { grid-column: 1 / -1; }
  }
</style>
