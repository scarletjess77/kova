import type { Connection, ConnectionsSnapshot, Rule } from './api';

export type ProgramTarget = 'Proxy' | 'DIRECT' | 'REJECT';
export type ProgramRoutingSnapshot = Pick<ConnectionsSnapshot, 'run_id' | 'protected_programs'>;
export type ConnectionFilter = 'all' | 'proxy' | 'direct';
export interface LiveConnection extends Connection { dl: number; ul: number; started: number }

export interface ProgramConnections {
  key: string | null;
  name: string;
  dl: number;
  ul: number;
  total: number;
  count: number;
}

// Match AppRules: process names match regardless of case, with their original spelling shown.
export const programKey = (name: string) => name.trim() ? name.toLowerCase() : null;

export const isDirect = (row: Connection) => row.chains.length === 0 || row.chains.at(-1) === 'DIRECT';

export function filterConnections(rows: readonly LiveConnection[], filter: ConnectionFilter, query: string): LiveConnection[] {
  const q = query.toLowerCase();
  return rows
    .filter((r) => filter === 'all' || (filter === 'direct') === isDirect(r))
    .filter((r) => !q || [r.host, r.process, r.rule, r.chains.join(' ')].join(' ').toLowerCase().includes(q))
    .sort((a, b) => b.dl + b.ul - (a.dl + a.ul) || b.started - a.started);
}

export function groupPrograms(rows: readonly LiveConnection[]): ProgramConnections[] {
  const groups = new Map<string | null, ProgramConnections>();
  for (const row of rows) {
    const key = programKey(row.process);
    let group = groups.get(key);
    if (!group) {
      group = { key, name: key === null ? '' : row.process, dl: 0, ul: 0, total: 0, count: 0 };
      groups.set(key, group);
    }
    group.dl += row.dl;
    group.ul += row.ul;
    group.total += row.download + row.upload;
    group.count++;
  }
  return [...groups.values()].sort((a, b) => b.dl + b.ul - (a.dl + a.ul) || b.total - a.total);
}

// Mihomo separates fields with commas and trims the value. Embedded spaces are valid.
export const canRouteProgram = (name: string) => !!name && name.trim() === name && !/[,\r\n]/.test(name);

export function currentProgramProtection(
  runId: number | null | undefined, snapshot: ProgramRoutingSnapshot | null,
): ReadonlySet<string> | null {
  if (runId == null || snapshot?.run_id !== runId || !Array.isArray(snapshot.protected_programs)) return null;
  return new Set(snapshot.protected_programs.map((name) => name.toLowerCase()));
}

export function canStageProgramRoute(name: string, target: ProgramTarget, protection: ReadonlySet<string> | null): boolean {
  const key = programKey(name);
  return protection !== null && key !== null && canRouteProgram(name) && (target === 'DIRECT' || !protection.has(key));
}

const matchesProgram = (rule: Rule, key: string | null) => rule.kind === 'process-name' && programKey(rule.value) === key;

export const rulesForProgram = (rules: readonly Rule[], key: string): Rule[] =>
  rules.filter((rule) => matchesProgram(rule, key));

export function routeProgram(rules: Rule[], name: string, target: ProgramTarget): Rule[] {
  if (!canRouteProgram(name)) return rules;
  const key = programKey(name);
  const matches = (rule: Rule) => matchesProgram(rule, key);
  const previous = rules.find(matches);
  const rule: Rule = { kind: 'process-name', value: name, target, note: previous?.note, group: previous?.group };
  return [rule, ...rules.filter((rule) => !matches(rule))];
}

/** Close the named program's IDs from one snapshot. A failed close leaves that ID for the next poll. */
export async function closeProgramConnections(
  rows: readonly Connection[], key: string, close: (id: string) => Promise<void>, current: () => boolean,
) {
  const open = new Set(rows.filter((row) => row.id && programKey(row.process) === key).map((row) => row.id));
  const closed = new Set<string>();
  const ids = [...open];
  const batchSize = 8;
  for (let i = 0; i < ids.length && current(); i += batchSize) {
    await Promise.allSettled(ids.slice(i, i + batchSize).map(async (id) => {
      await close(id);
      closed.add(id);
    }));
  }
  return { open, closed };
}
