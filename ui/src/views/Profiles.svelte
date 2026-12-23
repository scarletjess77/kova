<script lang="ts">
  import { openUrl } from '@tauri-apps/plugin-opener';
  import { api, COMBINED, type CorePreference, type Profile } from '../lib/api';
  import { subscriptionFailure } from '../lib/errors';
  import { daysUntil, fmtAgo, fmtDate, warningCount } from '../lib/format';
  import { i18n, t, tn } from '../lib/i18n.svelte';
  import { app } from '../lib/state.svelte';
  import EditorModal from '../components/EditorModal.svelte';
  import ShareModal from '../components/ShareModal.svelte';
  import Icon from '../components/Icon.svelte';
  import { tick } from 'svelte';

  let selectedId = $state<string | null>(null);
  let editing = $state<Profile | null>(null);
  let sharing = $state<Profile | null>(null);
  let confirmDelete = $state(false);
  let updating = $state<Set<string>>(new Set());
  let list = $state<HTMLElement>();
  let detail = $state<HTMLElement>();

  /** Shows a profile's details; where they sit under the list (phones), scrolls to them. */
  async function pick(id: string) {
    selectedId = id;
    await tick();
    if (detail && list && detail.offsetTop > list.offsetTop + list.offsetHeight - 1) detail.scrollIntoView({ behavior: 'smooth', block: 'start' });
  }

  const use = (p: Profile) => app.run(() => api.setActiveProfile(p.id), t('Now using {name}', { name: p.name }));

  // The combined list: every profile's servers in one list, all but the ones unticked.
  let combinedSel = $derived((selectedId ?? app.settings?.active_profile) === COMBINED);
  let combinedActive = $derived(app.settings?.active_profile === COMBINED);
  const useCombined = () => app.run(() => api.setActiveProfile(COMBINED), t('Now using all profiles together'));
  function toggleMember(id: string) {
    const skip = app.settings?.combined_skip ?? [];
    const next = skip.includes(id) ? skip.filter((x) => x !== id) : [...skip, id];
    if (app.profiles.every((p) => next.includes(p.id))) { app.notify(t('Keep at least one profile in the list')); return; }
    void app.saveSettings((x) => (x.combined_skip = next));
  }

  let sel = $derived(app.profiles.find((p) => p.id === (selectedId ?? app.settings?.active_profile)) ?? app.profiles[0]);
  $effect(() => { void sel?.id; confirmDelete = false; });

  let FORMAT = $derived<Record<Profile['format'], string>>({ clash: 'Clash / Mihomo YAML', 'sing-box': 'sing-box JSON', xray: 'Xray JSON', links: t('Share links'), wireguard: t('WireGuard config') });
  const gb = (b: number) => (b / 1024 ** 3).toFixed(b < 10 * 1024 ** 3 ? 1 : 0);

  async function update(id: string) {
    updating = new Set([...updating, id]);
    try {
      const profile = await api.updateProfile(id);
      app.notify(tn(profile.node_count, '{name} updated · {n} node', '{name} updated · {n} nodes', { name: profile.name }));
    } catch (error) {
      app.notify(subscriptionFailure(error) ?? t('Subscription update failed'));
    }
    const u = new Set(updating); u.delete(id); updating = u;
  }

  async function updateAll() {
    const ids = app.profiles.filter((p) => p.source.kind === 'remote').map((p) => p.id);
    updating = new Set(ids);
    try {
      const failed = await api.updateAllProfiles();
      if (failed.length) {
        const count = tn(failed.length, '{n} subscription failed to update', '{n} subscriptions failed to update');
        const reason = failed.map(([, error]) => subscriptionFailure(error)).find(Boolean);
        app.notify(reason ? `${count} · ${reason}` : count);
      } else {
        app.notify(tn(ids.length, 'Updated {n} subscription', 'Updated {n} subscriptions'));
      }
    } catch (error) {
      app.notify(subscriptionFailure(error) ?? t('Subscription update failed'));
    }
    updating = new Set();
  }

  const edit = (patch: Parameters<typeof api.editProfile>[1]) => sel && app.run(() => api.editProfile(sel!.id, patch));
  // Edit all addresses together so swapping the primary and a backup is one change.
  let remoteId = $derived(!(combinedSel && app.profiles.length > 1) && sel?.source.kind === 'remote' ? sel.id : null);
  let savedUrls = $derived(sel?.source.kind === 'remote' ? [sel.source.url, ...(sel.source.backup_urls ?? [])] : []);
  let draft = $state.raw<string[] | null>(null);
  let revealed = $state<number | null>(null);
  let saving = $state<string | null>(null);
  let saveFailed = $state(false);
  let urls = $derived(draft ?? savedUrls);
  let backups = $derived(urls.slice(1).map((value) => value.trim()).filter(Boolean));
  let urlError = $derived.by(() => {
    const seen = new Set<string>();
    let https = false;
    for (const [index, raw] of urls.entries()) {
      const value = raw.trim();
      if (index && !value) continue;
      if (new TextEncoder().encode(value).length > 8192) return { index, text: t('Each URL must be at most 8192 bytes.') };
      let url: URL;
      try {
        if (!/^https?:\/\/[^/\\]/i.test(value) || /[\s\\\p{Cc}]/u.test(value)) throw new Error();
        url = new URL(value);
      } catch {
        return { index, text: t('Use an http:// or https:// address') };
      }
      if (!index) https = url.protocol === 'https:';
      if (https && url.protocol !== 'https:') return { index, text: t('Use HTTPS for backups when the primary URL uses HTTPS.') };
      // Fragments are not sent to the server. Keep paths and query tokens intact.
      url.hash = '';
      if (seen.has(url.href)) return { index, text: t('Each subscription URL must be different.') };
      seen.add(url.href);
    }
    return null;
  });

  let clearsHeaders = $derived.by(() => {
    const source = sel?.source;
    if (!draft || urlError || source?.kind !== 'remote' || !(source.headers?.length || source.user_agent)) return false;
    try {
      return new URL(draft[0].trim()).origin !== new URL(source.url).origin;
    } catch {
      // A valid replacement for an unparseable saved URL also clears the headers.
      return true;
    }
  });

  function resetUrls() {
    draft = null;
    revealed = null;
    saveFailed = false;
  }
  $effect(() => { void remoteId; resetUrls(); });

  function changeUrl(index: number, value: string) {
    const next = Array.from({ length: 4 }, (_, i) => i === index ? value : urls[i] ?? '');
    draft = next.every((url, i) => url === (savedUrls[i] ?? '')) ? null : next;
    saveFailed = false;
  }

  async function saveUrls() {
    if (!remoteId || !draft || urlError || saving) return;
    const pending = draft;
    saving = remoteId;
    saveFailed = false;
    try {
      await api.editProfile(remoteId, { url: pending[0].trim(), backup_urls: backups });
      if (draft === pending) {
        resetUrls();
        app.notify(t('Saved'));
      }
    } catch {
      // A rejected command may contain the subscription token.
      if (draft === pending) saveFailed = true;
    } finally {
      saving = null;
    }
  }

  /** "Name: value" lines into headers; blank lines are skipped. */
  const parseHeaders = (text: string) => text.split('\n').map((l) => l.trim()).filter(Boolean).map((l) => {
    const i = l.indexOf(':');
    return i < 0 ? { name: l, value: '' } : { name: l.slice(0, i).trim(), value: l.slice(i + 1).trim() };
  });

  async function remove() {
    if (!sel) return;
    const name = sel.name;
    await app.run(() => api.removeProfile(sel!.id), t('Deleted {name}', { name }));
    selectedId = null;
  }
</script>

{#snippet address(index: number, label: string)}
  {@const id = index ? `pf-backup-${index}` : 'pf-url'}
  {@const visible = revealed === index}
  {@const invalid = urlError?.index === index}
  <div class="address">
    <input {id} class="input mono small" dir="ltr" type={visible ? 'text' : 'password'} inputmode="url"
      autocomplete="off" autocapitalize="off" autocorrect="off" spellcheck="false"
      aria-label={label} aria-invalid={invalid} aria-describedby={invalid ? 'pf-url-error' : index ? 'pf-backup-hint' : undefined}
      placeholder={index ? label : undefined} value={urls[index] ?? ''} disabled={saving === remoteId}
      oninput={(e) => changeUrl(index, e.currentTarget.value)} />
    <button class="x" aria-label={`${visible ? t('Hide') : t('Show')} · ${label}`} aria-controls={id} title={visible ? t('Hide') : t('Show')}
      onclick={() => (revealed = visible ? null : index)}><Icon name={visible ? 'eye-off' : 'eye'} /></button>
  </div>
{/snippet}

<div class="page-head">
  <h1>{t('Profiles')}</h1><span class="sub">{t('Subscriptions and local configs')}</span>
  <div class="tools">
    {#if app.profiles.some((p) => p.source.kind === 'remote')}
      <button class="btn" class:busy={updating.size > 0} onclick={updateAll} disabled={updating.size > 0}><Icon name="refresh" />{t('Update all')}</button>
    {/if}
    <button class="btn primary" onclick={() => (app.importOpen = true)}><Icon name="plus" />{t('Add profile')}</button>
  </div>
</div>

{#if !app.profiles.length}
  <div class="empty">
    <b>{t('No profiles yet')}</b>
    <span>{t('Paste a subscription URL from your provider, or share links such as vless:// and hy2://.')}</span>
    <button class="btn primary" onclick={() => (app.importOpen = true)}><Icon name="plus" />{t('Add profile')}</button>
  </div>
{:else}
  <div class="pf">
    <div class="plist" bind:this={list}>
      {#if app.profiles.length > 1}
        <div class="prof all" aria-current={combinedSel}>
          <button class="pick-use" role="radio" aria-checked={combinedActive} aria-label={t('Use all profiles together')} title={t('Use all profiles together')} onclick={() => !combinedActive && useCombined()}><span class="radio" class:on={combinedActive}></span></button>
          <button class="pick" onclick={() => pick(COMBINED)}>
            <span class="t"><b>{t('All profiles')}</b>{#if combinedActive}<span class="chip acc">{t('In use')}</span>{/if}</span>
            <span class="m"><span>{t('Servers of several profiles in one list')}</span><span>{tn(app.combinedMembers.length, '{n} profile', '{n} profiles')}</span><span>{tn(app.combinedProfile.node_count, '{n} node', '{n} nodes')}</span></span>
          </button>
        </div>
      {/if}
      {#each app.profiles as p (p.id)}
        {@const used = p.usage ? p.usage.upload + p.usage.download : 0}
        {@const pct = p.usage?.total ? Math.min(100, (used / p.usage.total) * 100) : 0}
        {@const left = p.usage?.expire ? daysUntil(p.usage.expire) : null}
        {@const active = p.id === app.settings?.active_profile}
        <div class="prof" aria-current={p.id === sel?.id}>
          <button class="pick-use" role="radio" aria-checked={active} aria-label={t('Use this profile')} title={t('Use this profile')} onclick={() => !active && use(p)}><span class="radio" class:on={active}></span></button>
          <button class="pick" onclick={() => pick(p.id)}>
          <span class="t">
            <b>{p.name}</b>
            {#if active}<span class="chip acc">{t('In use')}</span>{/if}
            {#if left != null && left <= 14}<span class="chip warn">{left <= 0 ? t('Expired') : tn(left, 'Expires in {n} day', 'Expires in {n} days')}</span>{/if}
            {#if updating.has(p.id)}<span class="chip">{t('Updating…')}</span>{/if}
          </span>
          <span class="m"><span>{p.source.kind === 'remote' ? t('Subscription') : t('Local')}</span><span>{FORMAT[p.format]}</span><span>{tn(p.node_count, '{n} node', '{n} nodes')}</span><span>{fmtAgo(p.updated_at)}</span></span>
          {#if p.usage?.total}
            <span class="u">
              <span class="bar" class:warn={pct > 85}><i style="width:{pct}%"></i></span>
              <span class="s"><span class="num">{t('{used} GB of {total} GB', { used: gb(used), total: gb(p.usage.total) })}</span>{#if p.usage.expire}<span>{t('until {date}', { date: fmtDate(p.usage.expire) })}</span>{/if}</span>
            </span>
          {/if}
          </button>
        </div>
      {/each}
    </div>

    {#if combinedSel && app.profiles.length > 1}
      <section class="card detail" bind:this={detail}>
        <div class="card-h"><h2>{t('All profiles')}</h2><span class="aside">{t('Combined list')}</span></div>
        {#if !combinedActive}
          <button class="btn primary use" onclick={useCombined}><Icon name="check" />{t('Use all profiles together')}</button>
        {/if}
        <p class="muted small combined-d">{t('The servers of the profiles ticked here, in one list with the groups and rules of Kova. Each profile still works on its own too. Clash profiles give only their servers; when two servers share a name, the profile name is added to the second.')}</p>
        <div class="members" role="group" aria-label={t('Profiles in the list')}>
          {#each app.profiles as p (p.id)}
            {@const on = !(app.settings?.combined_skip ?? []).includes(p.id)}
            <label class="member"><input type="checkbox" checked={on} onchange={() => toggleMember(p.id)} /><span class="nm">{p.name}</span><span class="muted">{tn(p.node_count, '{n} node', '{n} nodes')}</span></label>
          {/each}
        </div>
      </section>
    {:else if sel}
      {#key sel.id}
        <section class="card detail" bind:this={detail}>
          <div class="card-h"><h2>{sel.name}</h2><span class="aside">{sel.source.kind === 'remote' ? t('Subscription') : t('Local profile')}</span></div>
          {#if sel.id !== app.settings?.active_profile}
            <button class="btn primary use" onclick={() => use(sel!)}><Icon name="check" />{t('Use this profile')}</button>
          {/if}
          <div class="form">
            <div class="fld full"><label for="pf-name">{t('Name')}</label>
              <input id="pf-name" class="input" value={sel.name} onchange={(e) => edit({ name: e.currentTarget.value })} /></div>
            {#if sel.source.kind === 'remote'}
              <div class="fld full"><label for="pf-url">{t('Subscription URL')}</label>
                {@render address(0, t('Subscription URL'))}
                <details class="backups small" ontoggle={(e) => { if (!e.currentTarget.open && revealed) revealed = null; }}>
                  <summary>{t('Backup URLs')} · {backups.length}/3</summary>
                  <div class="fld">
                    <p class="hint" id="pf-backup-hint">{t('If the primary URL fails, Kova tries these in order. Leave unused fields blank.')}</p>
                    {#each [1, 2, 3] as index}
                      {@render address(index, t('Backup URL {n}', { n: index }))}
                    {/each}
                    <div class="muted">{t('Extra headers, the custom User-Agent and the device ID are sent only when the scheme, host and port match the primary URL.')}</div>
                  </div>
                </details>
                {#if urlError || saveFailed}
                  <div id="pf-url-error" class="url-error small" role="alert">
                    {#if urlError}
                      {urlError.index ? t('Backup URL {n}', { n: urlError.index }) : t('Subscription URL')} · {urlError.text}
                    {:else}
                      {t('Could not save subscription URLs. Check the addresses and try again.')}
                    {/if}
                  </div>
                {/if}
                {#if draft}
                  {#if clearsHeaders}
                    <div class="warn-box" id="pf-origin-warning" role="status">
                      {t('The primary URL’s scheme, host or port has changed. Saving will clear any extra headers and custom User-Agent.')}
                    </div>
                  {/if}
                  <div class="actions">
                    <button class="btn primary" class:busy={saving === remoteId} disabled={!!saving || !!urlError}
                      aria-describedby={clearsHeaders ? 'pf-origin-warning' : undefined} onclick={saveUrls}><Icon name="check" />{t('Save')}</button>
                    <button class="btn ghost" disabled={saving === remoteId} onclick={resetUrls}>{t('Discard')}</button>
                  </div>
                {/if}
              </div>
            {/if}
            <div class="fld"><label for="pf-core">{t('Run on core')}</label>
              <select id="pf-core" class="input" value={sel.core} onchange={(e) => edit({ core: e.currentTarget.value as CorePreference })}>
                <option value="auto">{t('Automatic')}</option><option value="mihomo">{t('Mihomo only')}</option>
                <!-- On a phone the VPN needs Mihomo in front; Xray still runs what only it supports. -->
                {#if !app.mobile || sel.core === 'xray'}<option value="xray">{t('Xray only')}</option>{/if}
              </select></div>
            {#if sel.source.kind === 'remote'}
              <div class="fld"><label for="pf-every">{t('Auto-update')}</label>
                <select id="pf-every" class="input" value={String(sel.source.update_hours)} onchange={(e) => edit({ update_hours: Number(e.currentTarget.value) })}>
                  {#if ![0, 1, 3, 6, 12, 24, 48, 72].includes(sel.source.update_hours)}
                    <option value={String(sel.source.update_hours)}>{new Intl.NumberFormat(i18n.lang, { style: 'unit', unit: 'hour', unitDisplay: 'long' }).format(sel.source.update_hours)}</option>
                  {/if}
                  <option value="0">{t('Off')}</option><option value="1">{t('Every hour')}</option><option value="3">{t('Every 3 hours')}</option><option value="6">{t('Every 6 hours')}</option><option value="12">{t('Every 12 hours')}</option><option value="24">{t('Every day')}</option><option value="48">{t('Every 2 days')}</option><option value="72">{t('Every 3 days')}</option>
                </select></div>
            {/if}
          </div>
          <p class="hint">{t('Automatic runs Mihomo and bridges nodes that only Xray supports, such as XHTTP, through a local Xray instance.')}</p>
          {#if sel.source.kind === 'remote'}
            {@const src = sel.source}
            <div>
              <div class="row-sw"><div><div class="t">{t('Update through the proxy')}</div><div class="d">{t('Helps when the provider’s site is blocked. Used only while connected.')}</div></div>
                <button class="switch" role="switch" aria-label={t('Update through the proxy')} aria-checked={src.via_proxy} onclick={() => edit({ via_proxy: !src.via_proxy })}></button></div>
              <div class="row-sw"><div><div class="t">User-Agent</div><div class="d">{t('Providers pick the format by app. The default gets a Clash/Mihomo config; an Xray app’s name, such as v2rayNG/1.10.0, often gets Xray JSON. What a panel returns depends on its settings.')}</div></div>
                <input class="input mono ua" list="ua-presets" value={src.user_agent ?? ''} placeholder={t('clash.meta (default)')} onchange={(e) => edit({ user_agent: e.currentTarget.value })} aria-label="User-Agent" />
                <datalist id="ua-presets"><option value="v2rayNG/1.10.0"></option><option value="Happ/3.0.0"></option><option value="sing-box/1.12.0"></option><option value="clash.meta"></option></datalist></div>
              <div class="row-sw headers"><div><div class="t">{t('Extra headers')}</div><div class="d">{t('Only if the provider asks for them. Enter one per line as Name: value.')}</div></div>
                <textarea class="input mono ua" rows="2" spellcheck="false" autocomplete="off" autocorrect="off" autocapitalize="off" placeholder="X-Token: …" aria-label={t('Extra headers')}
                  value={(src.headers ?? []).map((h) => `${h.name}: ${h.value}`).join('\n')}
                  onchange={(e) => edit({ headers: parseHeaders(e.currentTarget.value) })}></textarea></div>
            </div>
          {/if}
          {#if sel.announce}<p class="announce"><b>{t('From the provider')}:</b> <span class="selectable">{sel.announce}</span></p>{/if}
          {#if sel.warnings.length}
            <details class="warn-box"><summary>{tn(warningCount(sel), '{n} entry skipped or changed', '{n} entries skipped or changed')}</summary>
              <ul>{#each sel.warnings.slice(0, 20) as w, i (i)}<li class="mono">{w}</li>{/each}</ul></details>
          {/if}
          <div class="actions">
            {#if sel.source.kind === 'remote'}
              <button class="btn" class:busy={updating.has(sel.id)} onclick={() => update(sel!.id)} disabled={updating.has(sel.id)}><Icon name="refresh" />{t('Update now')}</button>
              <button class="btn" onclick={() => sel?.source.kind === 'remote' && app.run(() => navigator.clipboard.writeText(sel.source.kind === 'remote' ? sel.source.url : ''), t('Subscription URL copied'))}><Icon name="copy" />{t('Copy URL')}</button>
            {/if}
            <button class="btn" onclick={() => (sharing = sel!)}><Icon name="qr" />{t('Share')}</button>
            <button class="btn" onclick={() => (editing = sel!)}><Icon name="edit" />{t('Edit config')}</button>
            {#if sel.support_url}<button class="btn ghost" onclick={() => app.run(() => openUrl(sel!.support_url!))}><Icon name="external" />{t('Provider')}</button>{/if}
            {#if confirmDelete}
              <span class="confirm">{t('Delete {name}?', { name: sel.name })} <button class="btn danger" onclick={remove}>{t('Delete')}</button><button class="btn ghost" onclick={() => (confirmDelete = false)}>{t('Keep')}</button></span>
            {:else}
              <button class="btn ghost danger" onclick={() => (confirmDelete = true)}><Icon name="trash" />{t('Delete')}</button>
            {/if}
          </div>
        </section>
      {/key}
    {/if}
  </div>
{/if}

{#if editing}<EditorModal profile={editing} onclose={() => (editing = null)} />{/if}
{#if sharing}<ShareModal profile={sharing} onclose={() => (sharing = null)} />{/if}

<style>
  .pf { display: grid; grid-template-columns: minmax(0, 1fr) minmax(0, 1fr); gap: 16px; align-items: start; }
  @container (max-width: 820px) { .pf { grid-template-columns: minmax(0, 1fr); } }
  .plist { display: flex; flex-direction: column; gap: 10px; }
  .prof { display: grid; grid-template-columns: auto minmax(0, 1fr); border: 1px solid var(--line); border-radius: var(--r); background: var(--panel); }
  .pick-use { display: flex; align-items: flex-start; padding: 14px 12px 14px 14px; background: none; border: 0; cursor: pointer; }
  .pick-use:hover .radio:not(.on) { border-color: var(--muted); }
  .pick { display: grid; grid-template-columns: minmax(0, 1fr); gap: 4px; padding: 14px 14px 14px 0; background: none; border: 0; color: inherit; font: inherit; text-align: start; cursor: pointer; min-width: 0; }
  .use { align-self: flex-start; }
  .prof:hover { border-color: var(--line-2); }
  .prof[aria-current='true'] { border-color: var(--faint); background: var(--accent-soft); }
  .radio { width: 16px; height: 16px; border-radius: 50%; border: 1.5px solid var(--line-2); margin-top: 2px; display: grid; place-items: center; }
  .radio.on { border-color: var(--accent); }
  .radio.on::after { content: ''; width: 8px; height: 8px; border-radius: 50%; background: var(--accent); }
  .t { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; min-width: 0; }
  .t b { font-weight: 500; }
  .m { display: flex; gap: 6px 14px; flex-wrap: wrap; font-size: 12px; color: var(--muted); }
  .u { display: flex; flex-direction: column; gap: 4px; margin-top: 6px; }
  .s { display: flex; justify-content: space-between; font-size: 12px; color: var(--muted); }
  .detail { display: flex; flex-direction: column; gap: 14px; }
  .combined-d { margin: 0; }
  .members { display: flex; flex-direction: column; border: 1px solid var(--line); border-radius: var(--r); }
  .member { display: flex; align-items: center; gap: 12px; padding: 10px 12px; font-size: 13px; cursor: pointer; }
  .member + .member { border-top: 1px solid var(--line); }
  .member .nm { flex: 1; min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .member .muted { font-size: 12px; }
  .detail .card-h { margin: 0; }
  .small { font-size: 12px; }
  .address { display: flex; align-items: center; gap: 4px; }
  .address .x { width: 32px; height: 32px; }
  .address input[aria-invalid='true'] { border-color: var(--bad); }
  .url-error { color: var(--bad); }
  .backups summary { cursor: pointer; color: var(--muted); }
  .ua { width: 220px; font-size: 12px; }
  textarea.ua { resize: vertical; min-height: 44px; font-family: var(--f-mono); }
  .announce { margin: 0; padding: 8px 12px; border-radius: 8px; background: var(--sunk); border: 1px solid var(--line); font-size: 13px; overflow-wrap: anywhere; }
  .warn-box { font-size: 12px; color: var(--warn); }
  .warn-box ul { margin: 8px 0 0; padding-inline-start: 16px; color: var(--muted); font-size: 12px; }
  .confirm { display: inline-flex; align-items: center; gap: 8px; font-size: 13px; }
</style>
