import type { Profile } from './api';
import { t, tn } from './i18n.svelte';

/** Capped link imports replace the last warning with the number left out. */
export function warningCount({ format, warnings }: Pick<Profile, 'format' | 'warnings'>): number {
  if (format !== 'links' || warnings.length < 20) return warnings.length;
  const summary = /^\+([1-9]\d*) more (?:skipped lines|warnings)$/.exec(warnings[warnings.length - 1]);
  if (!summary) return warnings.length;
  const omitted = Number(summary[1]);
  if (!Number.isSafeInteger(omitted) || omitted < 2) return warnings.length;
  const total = warnings.length - 1 + omitted;
  return Number.isSafeInteger(total) ? total : warnings.length;
}

export function fmtBytes(b: number): string {
  const u = ['B', 'KB', 'MB', 'GB', 'TB'];
  let i = 0;
  while (b >= 1024 && i < u.length - 1) { b /= 1024; i++; }
  const v = i === 0 ? Math.round(b) : b < 10 ? b.toFixed(2) : b < 100 ? b.toFixed(1) : Math.round(b);
  return `${v} ${u[i]}`;
}

export const fmtSpeed = (b: number) => `${fmtBytes(b)}/s`;

export function fmtDur(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(s / 3600), m = Math.floor((s % 3600) / 60), x = s % 60;
  const p = (n: number) => String(n).padStart(2, '0');
  return (h ? `${p(h)}:` : '') + `${p(m)}:${p(x)}`;
}

export function fmtAgo(unixSecs: number): string {
  if (!unixSecs) return t('never');
  const d = Date.now() / 1000 - unixSecs;
  if (d < 90) return t('just now');
  if (d < 3600) return t('{n} min ago', { n: Math.round(d / 60) });
  if (d < 86400) return t('{n} h ago', { n: Math.round(d / 3600) });
  const days = Math.round(d / 86400);
  return days === 1 ? t('yesterday') : tn(days, '{n} day ago', '{n} days ago');
}

export function fmtDate(unixSecs: number): string {
  // A date out of range (a provider's odd number) would make toISOString throw.
  const d = new Date(unixSecs * 1000);
  return Number.isNaN(d.getTime()) ? '' : d.toISOString().slice(0, 10);
}

export const daysUntil = (unixSecs: number) => Math.ceil((unixSecs * 1000 - Date.now()) / 86400000);

export type LatClass = 'ok' | 'warn' | 'bad' | 'none';
export function latClass(d: number | null | undefined): LatClass {
  if (d == null) return 'none';
  return d < 150 ? 'ok' : d < 400 ? 'warn' : 'bad';
}

/**
 * Two-letter country code from a node name. Handles flag emoji (🇳🇱), leading codes
 * ("NL Amsterdam", "NL-01") and common country names in English and Russian.
 */
const NAMES: Record<string, string> = {
  netherlands: 'NL', нидерланды: 'NL', germany: 'DE', германия: 'DE', finland: 'FI', финляндия: 'FI',
  poland: 'PL', польша: 'PL', sweden: 'SE', швеция: 'SE', 'united kingdom': 'GB', britain: 'GB', великобритания: 'GB',
  turkey: 'TR', türkiye: 'TR', турция: 'TR', 'united states': 'US', usa: 'US', сша: 'US', japan: 'JP', япония: 'JP',
  singapore: 'SG', сингапур: 'SG', france: 'FR', франция: 'FR', estonia: 'EE', эстония: 'EE', latvia: 'LV', латвия: 'LV',
  lithuania: 'LT', литва: 'LT', kazakhstan: 'KZ', казахстан: 'KZ', russia: 'RU', россия: 'RU', canada: 'CA', канада: 'CA',
  switzerland: 'CH', швейцария: 'CH', austria: 'AT', австрия: 'AT', 'hong kong': 'HK', гонконг: 'HK',
};

export function countryCode(name: string): string | null {
  const flag = [...name].map((c) => c.codePointAt(0)!).filter((cp) => cp >= 0x1f1e6 && cp <= 0x1f1ff);
  if (flag.length >= 2) return String.fromCharCode(flag[0] - 0x1f1e6 + 65, flag[1] - 0x1f1e6 + 65);
  const lead = name.trim().match(/^([A-Z]{2})(?:[\s\-_|·.]|\d|$)/);
  if (lead) return lead[1];
  const lower = name.toLowerCase();
  for (const [k, v] of Object.entries(NAMES)) if (lower.includes(k)) return v;
  return null;
}

/** The flag emoji of a two-letter country code. */
export function flagEmoji(code: string): string {
  return String.fromCodePoint(...[...code.toUpperCase()].map((c) => 0x1f1e6 + c.charCodeAt(0) - 65));
}

/** What a country chip shows: the flag when that is wanted, otherwise the code. */
export function countryLabel(name: string, flags: boolean): string {
  const code = countryCode(name);
  return code ? (flags ? flagEmoji(code) : code) : '··';
}

/** Node name without a leading flag emoji. */
export function displayName(name: string): string {
  return name.replace(/^[\u{1F1E6}-\u{1F1FF}]{2}\s*/u, '').trim() || name;
}

/**
 * Release notes as written on GitHub, made readable: bold, bullets and headings
 * without their Markdown marks. Escaped first, so the text can't add markup of its own.
 */
export function notesHtml(md: string, limit = 700): string {
  const esc = (s: string) => s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  const text = md.length > limit ? md.slice(0, md.lastIndexOf('\n', limit) > 0 ? md.lastIndexOf('\n', limit) : limit) + '\n…' : md;
  return text
    .split('\n')
    .map((line) => {
      let l = esc(line.trim()).replace(/\*\*(.+?)\*\*/g, '<b>$1</b>').replace(/`([^`]+)`/g, '$1');
      if (/^#{1,6}\s/.test(l)) l = `<b>${l.replace(/^#+\s*/, '')}</b>`;
      if (/^[-*]\s/.test(l)) l = '• ' + l.slice(2);
      return l;
    })
    .join('\n');
}
