import type { Rule, RuleKind } from './api';

const VERSION = 1;
export const RULE_FILE_LIMIT = 8 * 1024 * 1024;
const KINDS = {
  domain: true, 'domain-suffix': true, 'domain-keyword': true, geosite: true, geoip: true,
  'ip-cidr': true, 'process-name': true, match: true,
} satisfies Record<RuleKind, true>;

const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

export function writeRuleFile(rules: readonly Rule[]): string {
  const rows = rules.map(({ kind, value, target, server, disabled, note, group }) => ({
    kind, value, target, server, disabled: disabled || undefined, note, group,
  }));
  return JSON.stringify({ kova_rules: VERSION, rules: rows }, null, 2);
}

export function readRuleFile(text: string): Rule[] {
  const file: unknown = JSON.parse(text.replace(/^\uFEFF/, ''));
  if (!isObject(file)) throw new Error('invalid');
  if (typeof file.kova_rules === 'number' && file.kova_rules > VERSION) throw new Error('newer');
  if (file.kova_rules !== VERSION || !Array.isArray(file.rules)) throw new Error('invalid');
  return file.rules.map((entry: unknown): Rule => {
    if (!isObject(entry)) throw new Error('invalid');
    const { kind, value = entry.kind === 'match' ? '' : undefined, target, server, disabled, note, group } = entry;
    if (typeof kind !== 'string' || !Object.hasOwn(KINDS, kind) || typeof value !== 'string' || typeof target !== 'string'
      || (server !== undefined && typeof server !== 'string')
      || (disabled !== undefined && typeof disabled !== 'boolean')
      || (note !== undefined && typeof note !== 'string') || (group !== undefined && typeof group !== 'string')) {
      throw new Error('invalid');
    }
    return {
      kind: kind as RuleKind, value, target,
      ...(server === undefined ? {} : { server }),
      ...(disabled ? { disabled } : {}),
      ...(note === undefined ? {} : { note }),
      ...(group === undefined ? {} : { group }),
    };
  });
}

/** JSON keys may come back in a different order after Apply. */
export function sameRules(a: readonly Rule[], b: readonly Rule[]): boolean {
  return a.length === b.length && a.every((r, i) => {
    const other = b[i];
    return r.kind === other.kind && r.value === other.value && r.target === other.target && r.server === other.server
      && !!r.disabled === !!other.disabled && r.note === other.note && r.group === other.group;
  });
}

type Network = { bits: number; prefix: number; address: bigint };

function network(value: string): Network | undefined {
  const [ip, length, extra] = value.split('/');
  if (!length || extra !== undefined || !/^(?:0|[1-9][0-9]{0,2})$/.test(length) || length.trim() !== length) return;
  const prefix = Number(length);
  if (!ip.includes(':')) {
    if (prefix > 32 || /[^0-9.]/.test(ip)) return;
    const octets = ip.split('.');
    if (octets.length !== 4 || octets.some((x) => !/^(?:0|[1-9][0-9]{0,2})$/.test(x) || Number(x) > 255)) return;
    const address = octets.reduce((n, octet) => (n << 8n) + BigInt(octet), 0n);
    return { bits: 32, prefix, address };
  }
  // The URL parser validates and canonicalizes bracketed IPv6 literals. Only use
  // plain literals here: mapped addresses can be treated as IPv4 by the core.
  if (prefix > 128 || /[^a-f0-9:]/i.test(ip)) return;
  let host: string;
  try { host = new URL(`http://[${ip}]`).hostname.slice(1, -1); } catch { return; }
  const [head, tail] = host.split('::');
  const left = head ? head.split(':') : [];
  const right = tail ? tail.split(':') : [];
  const groups = tail === undefined ? left : [...left, ...Array<string>(8 - left.length - right.length).fill('0'), ...right];
  const address = groups.reduce((n, part) => (n << 16n) + BigInt(`0x${part}`), 0n);
  if (address >> 32n === 0xffffn) return;
  return { bits: 128, prefix, address };
}

/** Index of the first earlier rule that is certain to cover this one, for each row.
 *  Compare literal domains and same-family networks only. A target that may pass
 *  traffic on to the next rule (such as PASS or a profile's group) proves nothing. */
export function coveringRules(rules: readonly Rule[], managedProxy: boolean): (number | undefined)[] {
  const seen = new Map<string, number>();
  return rules.map((r, i) => {
    if (r.disabled) return;
    let first: number | undefined;
    function check(key: string) {
      const index = seen.get(key);
      if (index !== undefined && (first === undefined || index < first)) first = index;
    }
    let own: string;
    if (r.kind === 'ip-cidr') {
      const range = network(r.value);
      if (!range) return;
      const { bits, prefix, address } = range;
      const key = (n: number) => `ip${bits}/${n}/${address >> BigInt(bits - n)}`;
      own = key(prefix);
      for (let n = 0; n <= prefix; n++) check(key(n));
    } else if (r.kind === 'domain' || r.kind === 'domain-suffix') {
      const name = r.value.toLowerCase();
      const parts = name.split('.');
      if (name.length > 253 || /[^A-Za-z0-9.-]/.test(r.value)
        || parts.some((part) => !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(part))
        || !/[a-z]/.test(parts[parts.length - 1])) return;
      own = `${r.kind}:${name}`;
      check(own);
      for (let n = 0; n < parts.length; n++) check(`domain-suffix:${parts.slice(n).join('.')}`);
    } else {
      return;
    }
    if ((r.target === 'DIRECT' || r.target === 'REJECT' || r.target === 'REJECT-DROP' || (managedProxy && r.target === 'Proxy'))
      && !seen.has(own)) seen.set(own, i);
    return first;
  });
}
