import { t } from './i18n.svelte';

export function serverId(server?: string): string | undefined {
  return server?.match(/^(server:[^/]+\/[A-Za-z0-9_-]{43})\/[\s\S]+$/)?.[1];
}

export function serverName(server: string | undefined, available: Record<string, string> | null): string | undefined {
  const id = serverId(server);
  return id ? available?.[id] ?? server?.slice(id.length + 1) : server;
}

export function missingServer(server: string | undefined, available: Record<string, string> | null): string | undefined {
  if (!available || server === undefined) return undefined;
  const id = serverId(server);
  return id && Object.hasOwn(available, id) ? undefined : serverName(server, null);
}

export function serverValue(id: string, available: Record<string, string> | null): string | undefined {
  return available && Object.hasOwn(available, id) ? `${id}/${available[id]}` : undefined;
}

export function serverWarning(server: string): string {
  return t('Server {server} is unavailable. Uses Proxy.', { server });
}
