import { t } from './i18n.svelte';

// The engine reports errors in English, partly in the words of the system or the core.
// These patterns turn the known ones into plain words in the interface's language; any
// other message is shown as it is.
type Rule = [RegExp, (m: RegExpMatchArray) => string];

// UDP probe failures can describe the local SOCKS5 handshake and relay. Translate known
// UDP messages and preserve the detail in other probe errors.
const UDP_RULES: Rule[] = [
  [/^A UDP test is already running$/, () => t('A UDP test is already running')],
  [/^Wait for Kova to finish disconnecting before testing UDP\.$/, () => t('Wait for Kova to finish disconnecting before testing UDP.')],
  [/^UDP testing is unavailable while the kill switch protects a connection\.$/, () => t('UDP testing is unavailable while the kill switch protects a connection.')],
  [/^Turn off TUN mode before testing UDP\. An active TUN connection can route the test through your current server\.$/, () => t('Turn off TUN mode before testing UDP. An active TUN connection can route the test through your current server.')],
];

// Update notifications can contain provider secrets. Only return fixed translations
// or a three-digit HTTP status. Never use friendly()'s raw fallback here.
const SUBSCRIPTION_RULES: [RegExp, () => string][] = [
  [/^the server took too long to answer$/i, () => t('The server took too long to answer')],
  [/^could not connect to the server\. Check the address and your connection$/i, () => t('Could not connect to the server. Check the address and your connection')],
  [/^the server sent something that is not a subscription$/i, () => t('The server sent something that is not a subscription')],
  [/^the content has no proxies we can read$/i, () => t('No servers found in it. Check that it is a subscription or share links')],
  [/^profile not found$/i, () => t('The profile was not found')],
  [/^the profile was removed during the update$/i, () => t('The profile was removed during the update')],
  [/^None of the subscription addresses returned a usable subscription$/, () => t('None of the subscription addresses returned a usable subscription')],
];

export function subscriptionFailure(error: unknown): string | null {
  const message = (error instanceof Error ? error.message : typeof error === 'string' ? error : '').trim();
  const status = /^the server answered ([1-5]\d{2})(?: [a-z][a-z0-9 .'-]*)?$/i.exec(message);
  if (status) return serverStatus(status[1]);
  for (const [pattern, translate] of SUBSCRIPTION_RULES) {
    if (pattern.test(message)) return translate();
  }
  return null;
}

const RULES: Rule[] = [
  // Kova's own messages.
  // A profile Kova refuses as a whole. These come wrapped in the engine's general
  // "invalid config" words, so they are matched first, wherever they are.
  [/the profile uses YAML tags \(!name\)/, () => t('The profile uses YAML tags (!name), which Kova does not allow. Put quotes around values that start with !')],
  [/the profile gives `(.*)` twice, spelled differently/, (m) => t('The profile gives the setting “{key}” twice, spelled differently. Remove one of them', { key: m[1] })],
  [/^Could not start the VPN service$/, () => t('Could not start the VPN service')],
  [/^VPN connection cancelled$/, () => t('VPN connection cancelled')],
  [/^Superseded by a newer connection attempt$/, () => t('Superseded by a newer connection attempt')],
  [/^Kova service setup requires a protected installation/, () => t('Kova service setup requires a protected installation on a local drive. Use Program Files or a folder writable only by administrators.')],
  [/^The Kova service did not become ready after setup$/, () => t('The Kova service did not become ready after setup')],
  [/^The Kova service requires a verified Kova installation/, () => t('The Kova service requires a verified Kova installation. Repair it in Settings, TUN mode')],
  [/^Windows denied access while preparing or starting the update installer\./, () => t('Windows denied access while preparing or starting the update installer. If a permission prompt appears when you retry, approve it.')],
  [/^An update is already in progress$/, () => t('An update is already in progress')],
  [/^This update can't be installed: /, () => t('This update can’t be installed: Kova can’t verify that only administrators can change its folder. Uninstall Kova keeping its data, then install the new version into Program Files')],
  ...SUBSCRIPTION_RULES,
  [/^the routing data download broke off or arrived damaged\. Try again$/i, () => t('The routing data download broke off or arrived damaged. Try again')],
  [/^the server answered (\d{3})/i, (m) => serverStatus(m[1])],
  [/^GitHub answered (\d{3})/i, (m) => t('GitHub answered {status}. Try again later', { status: m[1] })],
  [/Kova cannot apply all certificates in this Xray import\. Remove certificates from unsupported or unused TLS settings and try again$/, () => t('Kova cannot apply all certificates in this Xray import. Remove certificates from unsupported or unused TLS settings and try again')],
  [/^invalid Clash config: (.*)$/i, (m) => t('The Clash profile is invalid: {detail}', { detail: m[1] })],
  [/^the config is invalid: (.*)$/i, (m) => t('The config is invalid: {detail}', { detail: m[1] })],
  [/^the profile is not a valid YAML mapping/i, () => t('The profile is not valid YAML')],
  [/^unsupported link type `(.+)`$/i, (m) => t('Links of type {kind} are not supported', { kind: m[1] })],
  [/^not a share link$/i, () => t('This is not a share link')],
  [/^invalid (\S+) link: (.*)$/i, (m) => t('The {kind} link is invalid: {detail}', { kind: m[1], detail: m[2] })],
  [/^Add a profile first$/, () => t('Add a profile first')],
  [/^Kova's proxy port did not take the connection$/, () => t('Kova’s proxy port did not take the connection')],
  [/^Mihomo's log could not be read$/, () => t('Mihomo’s log could not be read')],
  [/^The active profile was removed\. Choose another one$/, () => t('The active profile was removed. Choose another one')],
  [/^Port (\d+) is already used by (?!another program\. )(.+?)\. Close it or choose another port in Settings/, (m) => t('Port {port} is already used by {program}. Close it or choose another port in Settings', { port: m[1], program: m[2] })],
  [/^Port (\d+) is already used by another program/, (m) => t('Port {port} is already used by another program. Close it or choose another port in Settings', { port: m[1] })],
  [/^Xray profiles also use the port above the proxy port/, () => t('Xray profiles also use the port above the proxy port; choose a proxy port below 65535')],
  [/^Mihomo did not start in time\.?\s*(.*)$/i, (m) => (m[1] ? t('Mihomo did not start in time: {detail}', { detail: m[1] }) : t('Mihomo did not start in time'))],
  [/^could not start (\S+): (.*)$/i, (m) => t('Could not start {name}: {detail}', { name: m[1], detail: friendly(m[2]) })],
  [/^(\S+) is not installed$/i, (m) => t('{name} is not installed. Install it in Settings, Cores', { name: m[1] })],
  [/^The update information could not be downloaded, neither directly \((.*)\) nor through Kova's own proxy \((.*)\)$/is, (m) => t('The update information could not be downloaded, neither directly ({direct}) nor through Kova’s own proxy ({proxy})', { direct: friendly(m[1]), proxy: friendly(m[2]) })],
  [/^(\S+) could not be downloaded, neither directly \((.*)\) nor through Kova's own proxy \((.*)\)$/is, (m) => t('{name} could not be downloaded, neither directly ({direct}) nor through Kova’s own proxy ({proxy})', { name: m[1], direct: friendly(m[2]), proxy: friendly(m[3]) })],
  // Before the unanchored patterns below, which would otherwise match the error inside it.
  [/^Kova stopped the update because it could not restore the system proxy \((.*)\)\. Restart Kova to retry recovery\.$/s, (m) => t('Kova stopped the update because it could not restore the system proxy ({proxy}). Restart Kova to retry recovery.', { proxy: friendly(m[1]) })],
  [/^The backup is restored, but not all of it is in effect: (.*)$/s, (m) => t('The backup is restored, but not all of it is in effect: {error}', { error: friendly(m[1]) })],
  [/^Nothing was changed\. (The routing data has no .*?)(?: \(the chosen source's data could not be downloaded: (.*)\))?$/s, (m) => (m[2] ? t('Nothing was changed. {problem} (the chosen source’s data could not be downloaded: {error})', { problem: friendly(m[1]), error: friendly(m[2]) }) : t('Nothing was changed. {problem}', { problem: friendly(m[1]) }))],
  [/^(The routing data has no .*)\. The routing data from before stays in use$/, (m) => t('{problem}. The routing data from before stays in use', { problem: friendly(m[1]) })],
  [/^The routing data has no (.+?)\. The "Only blocked sites" preset needs the runetfreedom lists: choose them in Settings, Routing data$/, (m) => t('The routing data has no {list}. The “Only blocked sites” preset needs the runetfreedom lists: choose them in Settings, Routing data', { list: m[1] })],
  [/^The routing data has no (.+?)\. Update the routing data in Settings or turn off the preset that needs it$/, (m) => t('The routing data has no {list}. Update the routing data in Settings or turn off the preset that needs it', { list: m[1] })],
  [/^the routing data could not be read$/, () => t('The routing data could not be read')],
  [/checksum (mismatch|check)/i,() => t('A download failed its checksum check, so it was not installed. Try again')],
  [/has no published checksum|has no checksum for/i, () => t('The release has no checksum to verify, so Kova did not install it')],
  [/^the download took too long$/i, () => t('The download took too long')],
  [/^no (\S+) build for this system/i, (m) => t('{name} has no build for this system', { name: m[1] })],
  [/^the Kova service is only available on Windows/i, () => t('The Kova service is only available on Windows for now')],
  [/^the Kova service did not answer in time$/i, () => t('The Kova service did not answer in time')],
  [/^the Kova service is busy$/i, () => t('The Kova service is busy. Try again in a moment')],
  [/^the Kova service is not running/i, () => t('The Kova service is not running. Repair it in Settings, TUN mode')],
  [/^The Kova service only watches the app that asks it to start$/, () => t('The Kova service only watches the app that asks it to start')],
  [/^TUN mode needs the Kova service/i, () => t('TUN mode needs the Kova service. Install it in Settings, TUN mode')],
  [/^This account may not start the Kova service/, () => t('This account may not start the Kova service. Repair it in Settings, TUN mode')],
  [/^The Kova service is disabled in Windows/, () => t('The Kova service is disabled in Windows. Repair it in Settings, TUN mode')],
  [/^Something other than the Kova service holds its pipe/, () => t('Something other than the Kova service holds its pipe, so Kova didn’t send it the connection. Restart the computer, or turn TUN mode off to connect without it')],
  [/^The Kova service refused the request\. Repair/, () => t('The Kova service refused the request. Repair it in Settings, TUN mode')],
  [/^The Kova service did not start\./, () => t('The Kova service did not start. Try again, or remove it and install it again in Settings, TUN mode')],
  [/^Could not start the Kova service\. Repair it in Settings, TUN mode \((.*)\)$/s, (m) => t('Could not start the Kova service. Repair it in Settings, TUN mode ({detail})', { detail: m[1] })],
  [/^The Kova service is installed, but stays running all the time/, () => t('The Kova service is installed, but stays running all the time: Windows did not let it be set to start only when needed')],
  [/^TUN mode needs the Mihomo core/i, () => t('TUN mode needs the Mihomo core; this profile runs on Xray only')],
  [/^Kova needs permission to set up a VPN/i, () => t('Kova needs permission to set up a VPN to connect')],
  [/^Android did not allow the VPN/i, () => t('Android did not allow the VPN. If another app is set as always-on VPN, turn that off first')],
  [/^None of the apps chosen for the VPN is installed/i, () => t('None of the apps chosen for the VPN is installed. Choose apps in Settings')],
  [/^The VPN was turned off by Android or another app$/i, () => t('The VPN was turned off by Android or another app')],
  [/^Enter an address starting with https:\/\/$/, () => t('Enter an address starting with https://')],
  [/^That file is larger than 8 MB/, () => t('That file is larger than 8 MB; it is unlikely to be a config')],
  [/^Network and device paths can't be imported/, () => t("Network and device paths can't be imported; copy the file to a local folder first")],
  [/^Choose a \.yaml, \.yml/, () => t('Choose a .yaml, .yml, .json, .txt or .conf file, or one without an extension')],
  [/^That is not a regular file$/, () => t('That is not a regular file')],
  [/^Check for updates first$/, () => t('Check for updates first')],
  [/^This is not a Kova backup$/, () => t('This is not a Kova backup')],
  [/^This backup is from a newer Kova/, () => t('This backup is from a newer Kova. Update Kova first')],
  [/^This backup needs its password$/, () => t('This backup needs its password')],
  [/^The password is wrong$/, () => t('The password is wrong')],
  [/^This import preview is no longer available\. Open it again$/, () => t('This import preview is no longer available. Open it again')],
  [/^Open the backup first$/, () => t('Open the backup first')],
  [/^Choose where to save the backup$/, () => t('Choose where to save the backup')],
  [/^That key combination can't be used as a shortcut$/, () => t('That key combination can’t be used as a shortcut')],
  [/^A shortcut needs Ctrl, Alt, /, () => t('A shortcut needs Ctrl, Alt, or the Windows or Command key together with another key')],
  [/^That combination is already used by the other shortcut$/, () => t('That combination is already used by the other shortcut')],
  [/^That combination is taken by another program or by the system/, () => t('That combination is taken by another program or by the system. Choose another one')],
  [/^Could not download the update\. Connect Kova and try again$/, () => t('Could not download the update. Connect Kova and try again')],
  [/^Allow Kova to install apps, then press Download update again$/, () => t('Allow Kova to install apps, then press Download update again')],
  [/^Mihomo is still getting ready/, () => t('Mihomo is still getting ready: sites may not open for a little while')],
  [/^Connected without the routing data/, () => t('Connected without the routing data, which couldn’t be downloaded directly; getting it through the server')],
  [/^Routing data downloaded through the server/, () => t('Routing data downloaded through the server; every rule works now')],
  [/^Anti-DPI needs the Xray core/, () => t('Anti-DPI needs the Xray core. Install it in Settings, Cores')],
  [/^The connection dropped and is back;/, () => t('The connection dropped and is back; the kill switch kept apps offline meanwhile')],
  [/^The connection dropped and is back$/, () => t('The connection dropped and is back')],
  [/^The connection dropped and couldn't be restored/, () => t('The connection dropped and couldn’t be restored. Connect again')],
  [/^The connection dropped\. The kill switch/, () => t('The connection dropped. The kill switch keeps apps offline until you connect again or disconnect')],
  [/^TUN mode needs network rights once/, () => t('TUN mode needs network rights once. Allow them in Settings, TUN mode')],
  [/^TUN mode on macOS needs Kova to run as administrator/, () => t('TUN mode on macOS needs Kova to run as administrator for now')],
  [/^Mobile data: switched to (.+)$/, (m) => t('Mobile data: switched to {server}', { server: m[1] })],
  [/^Wi-Fi: back to (.+)$/, (m) => t('Wi-Fi: back to {server}', { server: m[1] })],
  [/^Mobile data: using (.+)$/, (m) => t('Mobile data: using {server}', { server: m[1] })],
  // What the system and the cores say, in plain words.
  [/i\/o timeout|timed out|deadline exceeded|operation timed out/i, () => t('No answer in time. The server may be down or blocked')],
  [/connection refused|actively refused/i, () => t('The connection was refused. The server may be down or the port wrong')],
  [/connection reset|reset by peer|forcibly closed/i, () => t('The connection was cut, which is typical of blocking')],
  [/no such host|name not resolved|failed to lookup|\bdns (?:error|lookup failed|resolution failed|resolve failed)\b/i, () => t('The name could not be resolved. Check the address and your connection')],
  [/\bx509:|\btls[: ](?:\s*handshake|\s*error)|\bhandshake (?:failed|failure)|\b(?:invalid|expired|untrusted|unknown) (?:peer )?certificate\b|\bcertificate (?:verify failed|has expired|signed by unknown authority)/i, () => t('The secure connection failed. The server’s certificate or the connection was tampered with')],
  [/network is unreachable|no route to host|host is unreachable/i, () => t('The network can’t be reached. Check your connection')],
  [/access is denied|permission denied|operation not permitted/i, () => t('Access was denied. Kova may need more rights for this')],
  [/address already in use|only one usage of each socket address/i, () => t('A port Kova needs is already used by another program')],
];

function serverStatus(code: string): string {
  if (code === '401' || code === '403') return t('The server refused access ({status}). The subscription may have expired', { status: code });
  if (code === '404') return t('Nothing found at that address (404). Check the subscription link');
  if (code.startsWith('5')) return t('The server has a problem ({status}). Try again later', { status: code });
  return t('The server answered {status}', { status: code });
}

// Why a server was left out of the connection, as the engine words it (kova-core's
// compat.rs and the launch code in engine.rs). A reason not listed is shown as it is.
const SKIPPED: Record<string, () => string> = {
  'its Xray configuration is not a JSON object': () => t('its Xray configuration is not a JSON object'),
  'its Xray configuration gives a setting twice': () => t('its Xray configuration gives a setting twice'),
  'its Xray protocol is a utility outbound': () => t('its Xray protocol is a utility outbound'),
  'Shoes runs NaiveProxy servers only': () => t('Shoes runs NaiveProxy servers only'),
  'NaiveProxy needs the Shoes core': () => t('NaiveProxy needs the Shoes core'),
  "Xray's mux needs Xray": () => t('Xray’s mux needs Xray'),
  'this protocol needs Xray': () => t('this protocol needs Xray'),
  'XHTTP transport needs Xray': () => t('XHTTP transport needs Xray'),
  'VLESS encryption needs Xray': () => t('VLESS encryption needs Xray'),
  'Hysteria2 needs Mihomo': () => t('Hysteria2 needs Mihomo'),
  'TUIC needs Mihomo': () => t('TUIC needs Mihomo'),
  'AnyTLS needs Mihomo': () => t('AnyTLS needs Mihomo'),
  'this protocol needs Mihomo': () => t('this protocol needs Mihomo'),
  'Shadowsocks plugins need Mihomo': () => t('Shadowsocks plugins need Mihomo'),
  'sing-mux needs Mihomo': () => t('sing-mux needs Mihomo'),
  'HTTP/2 transport was removed from Xray': () => t('HTTP/2 transport was removed from Xray'),
  'needs Xray, which is not installed': () => t('needs Xray, which is not installed'),
  'needs the Shoes core, which has no build for this system yet': () => t('needs the Shoes core, which has no build for this system yet'),
  'needs the Shoes core, which could not be installed': () => t('needs the Shoes core, which could not be installed'),
};
const SHOES_FAILED = /^needs the Shoes core, which could not be installed \((.*)\)$/s;

/** The reason a server was skipped, in the interface's language. */
export function skipReason(reason: string): string {
  const r = reason.trim();
  const known = SKIPPED[r];
  if (known) return known();
  const m = r.match(SHOES_FAILED);
  if (m) return t('needs the Shoes core, which could not be installed ({cause})', { cause: friendly(m[1]) });
  return r;
}

/** An engine error in plain words, in the interface's language. */
export function friendly(message: string, context?: 'udp'): string {
  const msg = message.trim();
  for (const [re, f] of context === 'udp' ? UDP_RULES : RULES) {
    const m = msg.match(re);
    if (m) return f(m);
  }
  return msg.charAt(0).toUpperCase() + msg.slice(1);
}
