/** Addresses that say nothing about who or where: this device, home networks, and the
 *  ranges Kova and Mihomo use inside (the TUN adapter, fake-ip). */
const LOCAL_ADDRESS = /^(0\.|10\.|127\.|169\.254\.|172\.(1[6-9]|2\d|3[01])\.|192\.168\.|198\.1[89]\.)/;

/** Takes out what identifies the subscription or the device: links (which carry the
 *  access key), UUIDs used as passwords, long tokens, Kova's own secrets, and where the
 *  servers are (their names, given in `servers`, and every public address). */
export function redact(text: string, secrets: string[] = [], servers: string[] = []): string {
  // Strip links first. Otherwise a placeholder inserted inside a URL could
  // leave the path, query string or a subscription token exposed.
  let out = text.replace(/\b([a-z][a-z0-9+.-]*):\/\/[^\s"'<>]+/gi, (_, scheme: string) => '<' + scheme.toLowerCase() + ' link>');
  for (const s of secrets) if (s && s.length >= 6) out = out.split(s).join('<secret>');
  // Match IPv6 before replacing embedded IPv4 tails or long identifiers.
  // An IPv4 tail counts as two groups. Leave log timestamps (hh:mm:ss) intact.
  out = out
    .replace(/(?:[0-9a-f]{0,4}:){2,8}(?:((?:\d{1,3}\.){3}\d{1,3})|[0-9a-f]{0,4})(?:%[\w.-]+)?/gi,
      (s, ipv4) => s.includes('::') || s.split(':').length >= (ipv4 ? 7 : 8) ? '<address>' : s)
    .replace(/(\busing [^\s\[]+\[)[^\]\n]+\]/gi, '$1<server>]');
  // Longest first, so a name that is part of another doesn't leave the rest of it.
  for (const s of [...new Set(servers)].filter((s) => s.length >= 4).sort((a, b) => b.length - a.length)) out = out.split(s).join('<server>');
  return out
    .replace(/\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b/gi, '<id>')
    .replace(/[A-Za-z0-9_+/=-]{32,}/g, '<secret>')
    .replace(/\b(?:\d{1,3}\.){3}\d{1,3}\b/g, (address) => (LOCAL_ADDRESS.test(address) ? address : '<address>'));
}
