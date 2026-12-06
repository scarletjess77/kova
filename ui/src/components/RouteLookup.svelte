<script lang="ts">
  import { api, type Learned, type Preset, type RouteAnswer, type RouteOwner, type Way } from '../lib/api';
  import { t } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';
  import Icon from './Icon.svelte';

  let { presetTitle, reason }: { presetTitle: (p: Preset) => string; reason: (code: string) => string } = $props();

  let input = $state('');
  let answer = $state<RouteAnswer | null>(null);
  let asking = $state(false);
  // An answer holds for the connection and the rules it was asked about. Compared as text:
  // the status and the settings are replaced also when nothing here changed.
  let about = $derived(JSON.stringify([app.status.running, app.status.since, app.settings?.active_profile, app.settings?.core]));
  let asked = 0;
  $effect(() => {
    void about;
    asked++;
    answer = null;
    asking = false;
  });

  async function ask() {
    const q = input.trim();
    if (!q || asking) return;
    const n = ++asked;
    asking = true;
    answer = null;
    const got = await app.run(() => api.routeOf(q));
    if (n !== asked) return;
    answer = got ?? null;
    asking = false;
  }

  function onKey(e: KeyboardEvent) {
    if (e.key !== 'Escape') return;
    input = '';
    answer = null;
  }

  let WAY = $derived<Record<Way, [string, string]>>({ direct: [t('Direct'), 'direct'], reject: [t('Rejected'), 'reject'], proxy: [t('Through the proxy'), 'proxy'] });

  // Set apart from the sentence around it: in right-to-left text an address such as ::1
  // would otherwise be shown back to front.
  const [FIRST_STRONG, POP] = [0x2068, 0x2069].map((code) => String.fromCharCode(code));
  const apart = (value: string) => FIRST_STRONG + value + POP;

  function from(owner: RouteOwner | null, learned: Learned | null = null): string {
    if (!owner) return t('not known: the rules have changed meanwhile');
    switch (owner.from) {
      case 'user': return t('your own rules');
      case 'torrent': return t('your choice for torrent clients');
      case 'preset': return t('the preset “{name}”', { name: presetTitle(owner.preset) });
      case 'learned': return learned ? t('smart routing’s learned list ({domain}: {why})', { domain: apart(learned.domain), why: reason(learned.reason) }) : t('smart routing’s learned list');
      case 'builtin': return t('Kova’s built-in rules');
      case 'profile': return t('the profile’s own rules');
    }
  }
</script>

<section class="card lookup">
  <div class="card-h"><h2>{t('Where does this go?')}</h2></div>
  <form class="ask" onsubmit={(e) => { e.preventDefault(); void ask(); }}>
    <input class="input mono" bind:value={input} onkeydown={onKey} dir="ltr" maxlength="300" autocomplete="off" autocapitalize="off" spellcheck="false"
      placeholder="example.org · 203.0.113.7 · steam.exe" aria-label={t('Domain, IP address or program name')} />
    <button class="btn primary" class:busy={asking} type="submit" disabled={asking || !input.trim()}><Icon name={asking ? 'refresh' : 'search'} />{asking ? t('Checking…') : t('Check')}</button>
  </form>
  <p class="hint">{t('For a domain or an address, Kova opens a connection to it to find out (port 443 unless you give one), sends no data and closes it.')}
    {#if app.rulesDraft}<span class="warn-text">{t('Changes that aren’t applied yet don’t count.')}</span>{/if}</p>
  <div class="answer" role="status">
    {#if answer?.kind === 'invalid'}
      <p class="warn-text">{t('Enter a domain, an IP address (a port may follow, as in example.org:80) or a program name such as steam.exe.')}</p>
    {:else if answer?.kind === 'not-connected'}
      <p>{t('Connect first: only the running Mihomo can answer this.')}</p>
    {:else if answer?.kind === 'xray'}
      <p>{t('Not available with this connection: Xray is the core in front, and it can’t say which rule takes a connection.')}</p>
    {:else if answer?.kind === 'mode'}
      <p>{answer.mode === 'direct' ? t('Direct mode: no rules are used. Everything goes direct.') : t('Global mode: no rules are used. Everything goes where the GLOBAL group points.')}</p>
    {:else if answer?.kind === 'no-programs'}
      <p>{t('On Android Kova can’t tell which program a connection belongs to, so rules that name programs match nothing.')}</p>
    {:else if answer?.kind === 'timeout'}
      <p class="warn-text">{t('No answer within {n} seconds about {address}, so the rule isn’t known. Try again.', { n: answer.seconds, address: apart(answer.host) })}</p>
    {:else if answer?.kind === 'too-often'}
      <p class="warn-text">{t('{address} was asked about too often: more would keep Mihomo from reading site names on connections to it for a while. Try again in {n} min.', { address: apart(answer.host), n: answer.minutes })}</p>
    {:else if answer?.kind === 'address'}
      <p class="verdict"><span class="pol {WAY[answer.way][1]}">{WAY[answer.way][0]}</span><bdi class="mono selectable">{answer.host.includes(':') ? `[${answer.host}]` : answer.host}:{answer.port}</bdi></p>
      <dl>
        <dt>{t('Rule')}</dt>
        <dd>{#if answer.rule}<bdi class="mono selectable">{answer.rule.rule}</bdi>{:else}{t('No rule matches it')}{/if}</dd>
        {#if answer.rule}<dt>{t('From')}</dt><dd>{from(answer.rule.owner, answer.rule.learned)}</dd>{/if}
        <dt>{t('Path')}</dt>
        <dd><bdi class="selectable" dir="ltr">{answer.chain.join(' → ')}</bdi></dd>
      </dl>
      {#if answer.failure}<p class="warn-text">{t('The destination couldn’t be reached just now; the rule applies all the same.')} <bdi class="mono small selectable" dir="ltr">{answer.failure}</bdi></p>{/if}
      {#if answer.ip}<p class="hint">{t('Checked as a bare address: a program that also sends the site’s name may be matched by that name.')}</p>{/if}
      <p class="hint">{t('A rule that names a program may send that program’s connections another way.')}</p>
    {:else if answer?.kind === 'program'}
      {#if answer.rule}
        <p class="verdict">{#if answer.rule.way}<span class="pol {WAY[answer.rule.way][1]}">{WAY[answer.rule.way][0]}</span>{/if}<bdi class="mono selectable">{answer.name}</bdi></p>
        <dl>
          <dt>{t('First rule naming it')}</dt>
          <dd><bdi class="mono selectable">{answer.rule.rule}</bdi></dd>
          <dt>{t('From')}</dt><dd>{from(answer.rule.owner)}</dd>
          {#if answer.rule.chain.length}<dt>{t('Path')}</dt><dd><bdi class="selectable" dir="ltr">{answer.rule.chain.join(' → ')}</bdi></dd>{/if}
        </dl>
        {#if answer.rule.conditional}<p class="warn-text">{t('That rule has further conditions, so it applies only when they hold too.')}</p>{/if}
        <p class="hint">{t('If an earlier rule matches the address a connection goes to, or this one doesn’t apply, the address decides.')}</p>
      {:else}
        <p>{t('No running rule names {name}: the address each of its connections goes to decides.', { name: apart(answer.name) })}</p>
      {/if}
      <p class="hint">{t('Rule lists and name patterns aren’t searched for program names.')}</p>
    {/if}
  </div>
</section>

<style>
  .lookup { margin-bottom: 12px; }
  .ask { display: flex; flex-wrap: wrap; gap: 8px; }
  .ask .input { flex: 1 1 220px; min-width: 0; }
  .lookup .hint { margin-block: 8px 0; }
  .answer p { margin-block: 8px 0; font-size: 13px; overflow-wrap: anywhere; }
  .answer .hint { font-size: 12px; }
  .verdict { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; }
  dl { display: grid; grid-template-columns: auto minmax(0, 1fr); gap: 4px 16px; margin: 8px 0 0; font-size: 13px; }
  dt { color: var(--muted); }
  dd { margin: 0; overflow-wrap: anywhere; }
  .small { font-size: 12px; }
  .warn-text { color: var(--warn); }
</style>
