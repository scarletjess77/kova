// Drives the installed Kova on a throwaway GitHub-hosted Windows runner and checks what
// unit and engine tests can't: connecting through the Windows service with TUN and the
// system proxy, traffic, direct connections surviving changes, and quitting.
// .github/workflows/windows-app-smoke.yml installs the published release first, or, for
// .github/workflows/windows-app-smoke-build.yml, an installer built from the branch.
//
// KOVA_SMOKE_TUN_READY=1, for a build that waits until Mihomo carries traffic: each
// connect with TUN is timed and must show in Mihomo's log that the wait's check got
// through, and check 7 connects with a rule list that takes a while to load.
//
// KOVA_SMOKE_ACCOUNT chooses who runs Kova. `admin` (the default): the runner's own
// elevated account, with the service forced. `standard`: a local user made for this run
// who is in Users only, as most people run Kova. This script itself always runs as the
// runner's account.
//
// It connects the VPN, changes the system proxy and the registry, adds a user and ends
// processes, so it refuses to run anywhere else. ImageOS is set by GitHub's own images.
if (process.platform !== 'win32' || process.env.GITHUB_ACTIONS !== 'true' || process.env.RUNNER_ENVIRONMENT !== 'github-hosted' || !process.env.ImageOS) {
  console.error('windows-app-smoke: refusing to run: this runs only on a GitHub-hosted Windows runner.');
  process.exit(2);
}

const { spawn, execFile } = await import('node:child_process');
const fs = await import('node:fs');
const path = await import('node:path');
const http = await import('node:http');
const https = await import('node:https');
const tls = await import('node:tls');
const net = await import('node:net');
const dns = await import('node:dns/promises');
const { randomBytes } = await import('node:crypto');

const ACCOUNT = process.env.KOVA_SMOKE_ACCOUNT || 'admin';
const UPGRADE = process.argv.includes('--upgrade');
const STANDARD = ACCOUNT === 'standard';
const TUN_READY = process.env.KOVA_SMOKE_TUN_READY === '1';
const TAG = process.env.KOVA_SMOKE_TAG ?? '';
const VERSION = TAG.replace(/^v/, '');
const OUT = process.env.KOVA_SMOKE_OUT || path.join(process.env.RUNNER_TEMP, 'kova-smoke-out');
const WORK = path.join(process.env.RUNNER_TEMP, 'kova-smoke-work');
const INSTALL = path.join(process.env.ProgramFiles, 'Kova');
const APP = path.join(INSTALL, 'kova.exe');
const SYSTEM32 = path.join(process.env.SystemRoot, 'System32');
const CMD = path.join(SYSTEM32, 'cmd.exe');
// Where the account that runs Kova keeps its data. For a standard user these, and the two
// registry keys below, are changed to that user's once the user is made.
let DATA = path.join(process.env.APPDATA, 'app.kova.client');
let APP_LOG = path.join(DATA, 'logs', 'kova.log');
const CDP_PORT = 9222;
const BROWSER_ARGS = `--remote-debugging-port=${CDP_PORT} --remote-allow-origins=*`;
const WEBVIEW_POLICY = 'HKLM:\\SOFTWARE\\Policies\\Microsoft\\Edge\\WebView2\\AdditionalBrowserArguments';
const CURRENT_VERSION = 'Software\\Microsoft\\Windows\\CurrentVersion';
let INTERNET_KEY = `HKCU:\\${CURRENT_VERSION}\\Internet Settings`;
let RUN_ONCE_KEY = `HKCU:\\${CURRENT_VERSION}\\RunOnce`;

// The only name that goes through a server. `.test` never resolves publicly, so a request
// without a proxy can only be answered through TUN.
const DOMAIN = 'kova-smoke.test';
const WEB_PORT = 18080;
// Each server leads the test name to its own loopback address, where its own page answers.
// The servers refuse everything else, so nothing of theirs can loop back into the TUN.
const SERVERS = [
  { name: 'Smoke A', id: 'server-A', port: 18388, web: '127.0.0.2', password: 'kova-smoke-dummy-a' },
  { name: 'Smoke B', id: 'server-B', port: 18389, web: '127.0.0.3', password: 'kova-smoke-dummy-b' },
];
const SERVER_EXE = 'kova-smoke-server.exe';
// Public hosts for the long-lived direct connections. The first list gets a Direct rule
// of its own each; the second is left to the final MATCH rule.
const RULED_HOSTS = ['example.com', 'www.microsoft.com', 'www.cloudflare.com', 'github.com'];
const CATCH_ALL_HOSTS = ['www.python.org', 'www.apache.org', 'www.wikipedia.org'];
const REACH = ['https://github.com/', 'https://api.github.com/', 'https://results-receiver.actions.githubusercontent.com/'];

fs.mkdirSync(OUT, { recursive: true });
fs.mkdirSync(WORK, { recursive: true });

// ------------------------------------------------------------------------------ output

const results = [];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const brief = (v, n = 600) => {
  const s = typeof v === 'string' ? v : JSON.stringify(v);
  return s.length > n ? `${s.slice(0, n)}...` : s;
};

/** The test user's password, which must reach no output. */
let secret = null;

function log(line) {
  if (secret) line = line.replaceAll(secret, '***');
  const text = `${new Date().toISOString().slice(11, 23)} ${line}`;
  console.log(text);
  fs.appendFileSync(path.join(OUT, 'smoke.log'), `${text}\n`);
}

function record(check, name, ok, evidence = '') {
  results.push({ check, name, ok: Boolean(ok), evidence: brief(evidence) });
  log(`${ok ? 'PASS' : 'FAIL'} [${check}] ${name}${evidence ? ` -- ${brief(evidence)}` : ''}`);
  return Boolean(ok);
}

/** Something that could not be tried at all: it is not a pass. */
function notRun(check, name, why) {
  results.push({ check, name, ok: false, skipped: true, evidence: brief(why) });
  log(`NOT RUN [${check}] ${name} -- ${brief(why)}`);
}

/** Runs one step; anything it throws is a failure of that step, and the rest goes on. */
async function guarded(check, name, work) {
  try {
    await work();
    return true;
  } catch (e) {
    record(check, name, false, e.message ?? String(e));
    return false;
  }
}

// ----------------------------------------------------------------------------- helpers

function within(promise, ms, what) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new Error(`${what} timed out after ${ms / 1000} s`)), ms);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

// Waiting for the app stops at `cutoff`, so that a check that fails slowly can't use up the
// time of the quit checks after it.
const SCRIPT_START = Date.now();
let cutoff = Infinity;
function timeLeft(ms, what) {
  const left = cutoff - Date.now();
  if (left <= 0) throw new Error(`${what}: no time left for this check`);
  return Math.min(ms, left);
}

/** Polls `look` (which returns `[ok, evidence]`) until ok or the time is up. */
async function poll(look, ms, every = 1000) {
  const end = Date.now() + timeLeft(ms, 'waiting');
  let last = [false, 'not looked at'];
  for (;;) {
    try {
      last = await look();
    } catch (e) {
      last = [false, e.message];
    }
    if (last[0] || Date.now() >= end) return last;
    await sleep(every);
  }
}

/** `open`, `ECONNREFUSED` when nothing listens, or why it can't be told. */
function portState(port) {
  return new Promise((resolve) => {
    const probe = net.connect({ host: '127.0.0.1', port });
    const end = (state) => {
      probe.destroy();
      resolve(state);
    };
    probe.setTimeout(2000, () => end('timed out'));
    probe.once('connect', () => end('open'));
    probe.once('error', (e) => end(e.code));
  });
}

function run(file, args, timeout = 45000, { input, env } = {}) {
  return new Promise((resolve, reject) => {
    const child = execFile(file, args, { timeout, env, windowsHide: true, maxBuffer: 16 * 1024 * 1024 }, (error, stdout, stderr) => {
      if (error) reject(new Error(`${path.basename(file)} failed: ${brief(stderr || stdout || error.message)}`));
      else resolve(stdout.trim());
    });
    if (input !== undefined) {
      // A command that ended before reading it: its own failure is what gets reported.
      child.stdin.on('error', () => {});
      child.stdin.end(input);
    }
  });
}

const psArguments = (script) => ['-NoProfile', '-NonInteractive', '-OutputFormat', 'Text', '-EncodedCommand',
  Buffer.from(`$ProgressPreference = $WarningPreference = 'SilentlyContinue'; $ErrorActionPreference = 'Stop'\n${script}\nexit 0`, 'utf16le').toString('base64')];

// Never the synchronous kind: the test's own web servers must keep answering meanwhile.
function ps(script, timeout) {
  return run('pwsh', psArguments(script), timeout);
}

/** Windows PowerShell, for the local account commands, which PowerShell 7 may not load. */
function windowsPowerShell(script, input) {
  // PowerShell 7's module path would keep Windows PowerShell from loading its own.
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => name.toLowerCase() !== 'psmodulepath'));
  return run('powershell.exe', psArguments(script), 45000, { input, env });
}

const quoted = (s) => `'${String(s).replaceAll("'", "''")}'`;

async function snapshot() {
  // An unloaded hive would read as "no proxy, no RunOnce entry", which proves nothing.
  const loaded = user?.sid ? `if (-not (Test-Path -LiteralPath ${quoted(`Registry::HKEY_USERS\\${user.sid}\\${CURRENT_VERSION}`)})) { throw 'the test user registry hive is not loaded' }` : '';
  return JSON.parse(await ps(`
${loaded}
$internet = Get-ItemProperty -LiteralPath ${quoted(INTERNET_KEY)}
$once = Get-ItemProperty -LiteralPath ${quoted(RUN_ONCE_KEY)} -ErrorAction SilentlyContinue
$service = Get-CimInstance -ClassName Win32_Service -Filter "Name = 'KovaService'" -OperationTimeoutSec 10
$processes = @(Get-CimInstance -ClassName Win32_Process -OperationTimeoutSec 15 | ForEach-Object {
  $created = if ($_.CreationDate) { [DateTimeOffset]::new($_.CreationDate.ToUniversalTime()).ToUnixTimeMilliseconds() } else { 0 }
  [pscustomobject]@{ pid = [int]$_.ProcessId; parent = [int]$_.ParentProcessId; name = $_.Name; path = [string]$_.ExecutablePath; created = $created }
})
$adapters = @(Get-NetAdapter -IncludeHidden | Where-Object { $_.Status -ne 'Not Present' } | ForEach-Object {
  [pscustomobject]@{ name = $_.Name; description = $_.InterfaceDescription; status = [string]$_.Status }
})
ConvertTo-Json -Depth 4 -Compress -InputObject @{
  proxy = @{ enable = [int]$internet.ProxyEnable; server = [string]$internet.ProxyServer; override = [string]$internet.ProxyOverride; autoConfig = [string]$internet.AutoConfigURL }
  runOnce = [string]$once.KovaRestoreProxy
  service = if ($service) { @{ state = [string]$service.State; startMode = [string]$service.StartMode; pid = [int]$service.ProcessId; path = [string]$service.PathName } } else { $null }
  processes = $processes
  adapters = $adapters
}`));
}

const named = (snap, ...names) => snap.processes.filter((p) => names.includes(p.name.toLowerCase()));
const cores = (snap) => named(snap, 'mihomo.exe', 'xray.exe', 'shoes.exe');
const describeCores = (list) => list.map((p) => `${p.name} pid ${p.pid} parent ${p.parent} ${p.path}`).join('; ') || 'none';

let baseline;
const newAdapters = (snap) => snap.adapters.filter((a) => !baseline.adapters.some((b) => b.name === a.name));
const describeAdapters = (list) => list.map((a) => `${a.name} (${a.description}, ${a.status})`).join('; ') || 'none';
// Kova names no TUN device, so Mihomo's default applies: a Wintun adapter called "Meta",
// which Windows describes as "Meta Tunnel".
const tunAdapters = (snap) => newAdapters(snap).filter((a) => a.name === 'Meta' || /^Meta Tunnel|wintun/i.test(a.description));
/** Set once such an adapter was there: without that, its absence would prove nothing. */
let sawTun = false;
const sameProxy = (a, b) => ['enable', 'server', 'override', 'autoConfig'].every((k) => a[k] === b[k]);

const fakeIp = (ip) => /^(::ffff:)?198\.(18|19)\./.test(ip ?? '');

function head(url, ms = 8000) {
  return new Promise((resolve, reject) => {
    const req = https.request(url, { method: 'HEAD', agent: false, headers: { 'User-Agent': 'kova-smoke' } }, (res) => {
      res.resume();
      resolve(res.statusCode);
    });
    const timer = setTimeout(() => req.destroy(new Error('timed out')), ms);
    req.on('error', reject);
    req.on('close', () => clearTimeout(timer));
    req.end();
  });
}

let reachable = [];
/** Any HTTP answer counts. Each address gets three tries. */
async function internet(urls = reachable) {
  const seen = await Promise.all(urls.map(async (url) => {
    let why = '';
    for (let i = 0; i < 3; i++) {
      try {
        return { url, ok: true, text: `${new URL(url).host} ${await head(url)}` };
      } catch (e) {
        why = e.code ?? e.message;
        await sleep(1000);
      }
    }
    return { url, ok: false, text: `${new URL(url).host} ${why}` };
  }));
  return { ok: seen.length > 0 && seen.every((s) => s.ok), none: !seen.some((s) => s.ok), text: seen.map((s) => s.text).join(', '), seen };
}

function get({ host, port, target, headers = {}, ms = 15000 }) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host, port, path: target, headers, agent: false }, (res) => {
      const remote = res.socket.remoteAddress;
      let body = '';
      res.setEncoding('utf8');
      res.on('data', (d) => { body += d; });
      res.on('end', () => resolve({ status: res.statusCode, body, remote }));
      res.on('error', reject);
    });
    const timer = setTimeout(() => req.destroy(new Error(`no answer from ${host}:${port} in ${ms / 1000} s`)), ms);
    req.on('error', reject);
    req.on('close', () => clearTimeout(timer));
    req.end();
  });
}

/** A request to the test name with no proxy set anywhere: only TUN can carry it. */
const throughTun = (target = '/who') => get({ host: DOMAIN, port: WEB_PORT, target });
const throughProxy = (server) => {
  const [host, port] = server.split(':');
  return get({ host, port: Number(port), target: `http://${DOMAIN}:${WEB_PORT}/who`, headers: { Host: `${DOMAIN}:${WEB_PORT}` } });
};

/** One TLS connection that is asked again and again, to see whether it is still the same. */
class KeepAlive {
  constructor(host) {
    this.host = host;
    this.dead = null;
    this.announcedClose = false;
  }

  open(ms = 15000) {
    return new Promise((resolve, reject) => {
      const socket = tls.connect({ host: this.host, port: 443, servername: this.host, ALPNProtocols: ['http/1.1'] });
      this.socket = socket;
      const timer = setTimeout(() => socket.destroy(new Error('connect timed out')), ms);
      socket.once('secureConnect', () => {
        clearTimeout(timer);
        this.remote = socket.remoteAddress;
        socket.resume();
        resolve(this);
      });
      socket.on('error', (e) => {
        this.dead ??= e.code ?? e.message;
        clearTimeout(timer);
        reject(e);
      });
      socket.on('end', () => { this.dead ??= 'closed by the other end'; });
      socket.on('close', () => {
        this.dead ??= 'closed';
        clearTimeout(timer);
        reject(new Error(this.dead));
      });
    });
  }

  request(ms = 10000) {
    if (this.dead) return Promise.reject(new Error(this.dead));
    return new Promise((resolve, reject) => {
      let text = '';
      let timer;
      const done = (error, line) => {
        clearTimeout(timer);
        this.socket.off('data', onData);
        this.socket.off('close', onClose);
        if (error) reject(error);
        else resolve(line);
      };
      const onData = (d) => {
        text += d.toString('latin1');
        const end = text.indexOf('\r\n\r\n');
        if (end < 0) return;
        const answer = text.slice(0, end);
        if (/^connection:\s*close\s*$/im.test(answer)) this.announcedClose = true;
        done(null, answer.split('\r\n')[0]);
      };
      const onClose = () => done(new Error(this.dead ?? 'closed'));
      timer = setTimeout(() => {
        this.dead ??= 'no response in time';
        done(new Error(this.dead));
        this.socket.destroy();
      }, ms);
      this.socket.on('data', onData);
      this.socket.on('close', onClose);
      this.socket.write(`HEAD / HTTP/1.1\r\nHost: ${this.host}\r\nUser-Agent: kova-smoke\r\nAccept: */*\r\nConnection: keep-alive\r\n\r\n`);
    });
  }

  destroy() {
    this.socket?.destroy();
  }
}

/**
 * The first `want` hosts, in list order, that answer three times over one connection. All
 * are tried at once, so unreachable ones cost half a minute together, not each.
 */
async function steadySockets(hosts, want) {
  const tried = await Promise.all(hosts.map(async (host) => {
    const socket = new KeepAlive(host);
    try {
      await socket.open(8000);
      for (let i = 0; i < 3; i++) {
        if (i) await sleep(2000);
        await socket.request(6000);
        if (socket.announcedClose) throw new Error('the server says Connection: close');
      }
      return { socket };
    } catch (e) {
      socket.destroy();
      return { why: `${host}: ${e.message}` };
    }
  }));
  const good = tried.flatMap((t) => t.socket ?? []);
  for (const socket of good.slice(want)) socket.destroy();
  return { found: good.slice(0, want), rejected: tried.flatMap((t) => t.why ?? []) };
}

// ------------------------------------------------------------------------ test servers

const children = [];
const webServers = [];

async function startServers() {
  for (const s of SERVERS) {
    const web = http.createServer((req, res) => {
      if (req.url.endsWith('/generate_204')) {
        res.writeHead(204).end();
        return;
      }
      const answer = () => res.writeHead(200, { 'Content-Type': 'text/plain', Connection: 'close' }).end(s.id);
      if (req.url.includes('/hold')) setTimeout(answer, 5000);
      else answer();
    });
    await within(new Promise((resolve, reject) => {
      web.once('error', reject);
      web.listen(WEB_PORT, s.web, resolve);
    }), 10000, `listening on ${s.web}:${WEB_PORT}`);
    webServers.push(web);
  }
  // The installed core under another name, so it can't be taken for one Kova started.
  const exe = path.join(WORK, SERVER_EXE);
  fs.copyFileSync(path.join(INSTALL, 'cores', 'mihomo.exe'), exe);
  for (const s of SERVERS) {
    const home = path.join(WORK, s.id);
    fs.mkdirSync(home, { recursive: true });
    const config = {
      'log-level': 'info',
      mode: 'rule',
      ipv6: false,
      'find-process-mode': 'off',
      hosts: { [DOMAIN]: s.web },
      listeners: [{ name: 'ss-in', type: 'shadowsocks', listen: '127.0.0.1', port: s.port, cipher: 'aes-128-gcm', password: s.password, udp: true }],
      rules: [`DOMAIN,${DOMAIN},DIRECT`, 'MATCH,REJECT'],
    };
    // JSON is YAML too.
    const file = path.join(home, 'config.yaml');
    fs.writeFileSync(file, JSON.stringify(config, null, 2));
    const out = fs.openSync(path.join(OUT, `${s.id}.log`), 'a');
    const child = spawn(exe, ['-d', home, '-f', file], { stdio: ['ignore', out, out], windowsHide: true });
    child.on('error', (e) => log(`${s.id} did not start: ${e.message}`));
    children.push(child);
    const [up, why] = await poll(async () => {
      const port = await portState(s.port);
      return [port === 'open', port];
    }, 20000, 500);
    if (!up) throw new Error(`${s.id} is not listening on 127.0.0.1:${s.port}: ${why} (see ${s.id}.log)`);
    log(`${s.id} listens on 127.0.0.1:${s.port} and leads ${DOMAIN} to ${s.web}:${WEB_PORT}`);
  }
}

// ---------------------------------------------------------------------- the standard user

/** The local user Kova runs as with KOVA_SMOKE_ACCOUNT=standard. */
let user = null;

// CreateProcessWithLogonW makes an interactive logon, so the process's token is in
// INTERACTIVE, which the service and its pipe let in. Flag 1 loads the user's profile.
// Given no environment block it makes the user's own, so nothing of this script's
// environment reaches the process; given no desktop it lets the user into this one.
const LOGON_TYPE = `using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
public static class KovaSmokeLogon {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct StartupInfo { public int size; public string reserved, desktop, title; public int x, y, width, height, columns, rows, fill, flags; public short show, reservedSize; public IntPtr reservedData, input, output, error; }
  [StructLayout(LayoutKind.Sequential)]
  struct ProcessInformation { public IntPtr process, thread; public int processId, threadId; }
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
  static extern bool CreateProcessWithLogonW(string user, string domain, string password, int logonFlags, string application, StringBuilder commandLine, int creationFlags, IntPtr environment, string directory, ref StartupInfo startup, out ProcessInformation process);
  [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
  [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr process, out uint code);
  public static void Run(string user, string password, string application, string commandLine, string directory) {
    var startup = new StartupInfo();
    startup.size = Marshal.SizeOf(typeof(StartupInfo));
    ProcessInformation process;
    if (!CreateProcessWithLogonW(user, ".", password, 1, application, new StringBuilder(commandLine), 0, IntPtr.Zero, directory, ref startup, out process)) {
      var error = new Win32Exception();
      Console.WriteLine("failed " + error.NativeErrorCode + " " + error.Message);
      return;
    }
    Console.WriteLine("pid " + process.processId);
    WaitForSingleObject(process.process, 0xFFFFFFFF);
    uint code;
    GetExitCodeProcess(process.process, out code);
    Console.WriteLine("exit " + code);
  }
}`;

/**
 * Starts `exe` as the test user, through a PowerShell that stays to say how it ends.
 * Resolves to {pid, exit, exited}, as for a process of this script's own. The password
 * goes to that PowerShell on its standard input, never on a command line.
 */
function startAsUser(exe, args, cwd) {
  const launcher = spawn('pwsh', psArguments(`$password = [Console]::In.ReadLine()
Add-Type -TypeDefinition @'
${LOGON_TYPE}
'@
[KovaSmokeLogon]::Run(${quoted(user.name)}, $password, ${quoted(exe)}, ${quoted(`"${exe}" ${args}`)}, ${quoted(cwd)})`), { windowsHide: true });
  launcher.stdin.on('error', () => {});
  launcher.stdin.end(`${user.password}\n`);
  return new Promise((resolve, reject) => {
    const started = { pid: null, exit: null };
    let ended;
    started.exited = new Promise((done) => {
      ended = (how) => {
        started.exit ??= { ...how, at: Date.now() };
        done(started.exit);
      };
    });
    const fail = (why) => reject(new Error(`could not start ${path.basename(exe)} as the test user: ${brief(why)}`));
    const timer = setTimeout(() => {
      launcher.kill();
      fail('no answer in 60 s');
    }, 60000);
    let text = '';
    let errors = '';
    launcher.stdout.on('data', (data) => {
      text += data;
      for (let end = text.indexOf('\n'); end >= 0; end = text.indexOf('\n')) {
        const line = text.slice(0, end).trim();
        text = text.slice(end + 1);
        const [word, value] = line.split(' ');
        if (word === 'pid') {
          started.pid = Number(value);
          clearTimeout(timer);
          resolve(started);
        } else if (word === 'exit') {
          ended({ code: Number(value) });
        } else if (word === 'failed') {
          clearTimeout(timer);
          fail(`CreateProcessWithLogonW ${line}`);
        }
      }
    });
    launcher.stderr.on('data', (data) => { errors += data; });
    launcher.on('error', (e) => fail(e.message));
    launcher.on('close', (code) => {
      clearTimeout(timer);
      ended({ code: null, signal: `the launcher ended with ${code}` });
      fail(errors || `the launcher ended with ${code}`);
    });
  });
}

/** A new local user, in Users and nothing else, with its profile loaded. */
async function createUser() {
  const name = `kovasmoke${randomBytes(3).toString('hex')}`;
  // The ending meets Windows' complexity rule whatever the random part holds.
  secret = `${randomBytes(18).toString('base64')}aA1!`;
  // Tells the runner to hide it, should anything ever echo it.
  process.stdout.write(`::add-mask::${secret}\n`);
  user = { name, password: secret, sid: null, profile: null };
  await windowsPowerShell(`
$password = [Security.SecureString]::new()
foreach ($c in [Console]::In.ReadLine().ToCharArray()) { $password.AppendChar($c) }
New-LocalUser -Name ${quoted(name)} -Password $password -PasswordNeverExpires | Out-Null
Add-LocalGroupMember -SID 'S-1-5-32-545' -Member ${quoted(name)}
Start-Service -Name seclogon`, `${secret}\n`);
  user.sid = await ps(`([Security.Principal.NTAccount]${quoted(`${process.env.COMPUTERNAME}\\${name}`)}).Translate([Security.Principal.SecurityIdentifier]).Value`);
  // Keeps the profile loaded for the whole test: the user's registry hive is read before
  // Kova first starts and after it has quit. The cleanup ends it.
  await startAsUser(CMD, '/d /c ping.exe -n 3600 127.0.0.1 >nul', SYSTEM32);
  user.profile = await ps(`(Get-ItemProperty -LiteralPath ${quoted(`HKLM:\\SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList\\${user.sid}`)}).ProfileImagePath`);
  DATA = path.join(user.profile, 'AppData', 'Roaming', 'app.kova.client');
  APP_LOG = path.join(DATA, 'logs', 'kova.log');
  INTERNET_KEY = `Registry::HKEY_USERS\\${user.sid}\\${CURRENT_VERSION}\\Internet Settings`;
  RUN_ONCE_KEY = `Registry::HKEY_USERS\\${user.sid}\\${CURRENT_VERSION}\\RunOnce`;
  log(`test user ${name}, ${user.sid}, profile ${user.profile}`);
}

// A process's own token: elevated or not. Its groups are then read from it, also those
// that are in it only to deny.
const TOKEN_TYPE = `using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
public static class KovaSmokeToken {
  [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(int access, bool inherit, int pid);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool OpenProcessToken(IntPtr process, int access, out IntPtr token);
  [DllImport("advapi32.dll", SetLastError = true)] static extern bool GetTokenInformation(IntPtr token, int what, out int value, int size, out int needed);
  public static IntPtr Open(int pid) {
    IntPtr process = OpenProcess(0x1000, false, pid);
    if (process == IntPtr.Zero) throw new Win32Exception();
    IntPtr token;
    if (!OpenProcessToken(process, 0x000A, out token)) throw new Win32Exception();
    return token;
  }
  public static bool Elevated(IntPtr token) {
    int value, needed;
    if (!GetTokenInformation(token, 20, out value, 4, out needed)) throw new Win32Exception();
    return value != 0;
  }
}`;

/** That the app really runs as an ordinary user: nothing here takes the script's word. */
async function proveStandardUser() {
  const seen = JSON.parse(await ps(`
Add-Type -TypeDefinition @'
${TOKEN_TYPE}
'@
[Diagnostics.Process]::EnterDebugMode()
$owner = Invoke-CimMethod -InputObject (Get-CimInstance -ClassName Win32_Process -Filter 'ProcessId = ${app.pid}') -MethodName GetOwner
$token = [KovaSmokeToken]::Open(${app.pid})
$identity = [Security.Principal.WindowsIdentity]::new($token)
$sids = @($identity.Claims | ForEach-Object Value)
$members = @(net localgroup Administrators | ForEach-Object { "$_".Trim() })
# An empty list from a failed command would read as "not a member".
if ($LASTEXITCODE -ne 0) { throw 'could not list the administrators' }
ConvertTo-Json -Compress -InputObject @{
  owner = [string]$owner.User
  sid = $identity.User.Value
  elevated = [KovaSmokeToken]::Elevated($token)
  interactive = $sids -contains 'S-1-5-4'
  adminInToken = $sids -contains 'S-1-5-32-544'
  adminMember = $members -contains ${quoted(user.name)}
  forced = [string][Environment]::GetEnvironmentVariable('KOVA_FORCE_SERVICE', 'Machine')
}`));
  record(1, 'the app process belongs to the new standard user', seen.owner.toLowerCase() === user.name && seen.sid === user.sid,
    `process ${app.pid} is owned by ${seen.owner}, token user ${seen.sid}; the test user is ${user.name}, ${user.sid}`);
  record(1, 'it is not elevated, and its token is in INTERACTIVE', !seen.elevated && seen.interactive, `elevated: ${seen.elevated}, S-1-5-4: ${seen.interactive}`);
  record(1, 'that user is not an administrator', !seen.adminInToken && !seen.adminMember,
    `Administrators in its token: ${seen.adminInToken}, among the group's members: ${seen.adminMember}`);
  record(1, 'KOVA_FORCE_SERVICE is not set for it', !seen.forced, `machine variable "${seen.forced}"; the rest of its environment is made from its own profile`);
  const { data_dir: data } = await state();
  record(1, 'Kova keeps its data in that user\'s profile', data.toLowerCase() === DATA.toLowerCase(), data);
}

/**
 * The app could not be shown or driven as the standard user: say so, still try what that
 * user may do with the service, and mark the rest as not run.
 */
async function withoutWindow() {
  cutoff = Infinity;
  log('THE APP COULD NOT SHOW A WINDOW OR BE DRIVEN AS THE STANDARD USER ON THIS RUNNER. Only what that user may do with the service is tried.');
  const kept = app ? runLog(app.launchedAt) : { error: 'kova.exe was not started' };
  log(`the test user's kova.log: ${kept.error ?? brief(kept.lines.slice(0, 20).join(' | '), 2000)}`);
  if (app && !app.exit) await run('taskkill', ['/F', '/PID', String(app.pid)]).catch((e) => log(e.message));
  await guarded('service', 'querying and starting the service as the standard user', async () => {
    await stopService();
    const file = path.join(user.profile, 'kova-smoke-service.txt');
    const probe = await startAsUser(CMD, `/d /v:on /c sc.exe query KovaService >${file} 2>&1 & >>${file} echo query-exit=!errorlevel! & sc.exe start KovaService >>${file} 2>&1 & >>${file} echo start-exit=!errorlevel!`, SYSTEM32);
    await within(probe.exited, 30000, 'asking the service as the test user');
    const text = fs.readFileSync(file, 'utf8');
    fs.writeFileSync(path.join(OUT, 'service-as-user.txt'), text);
    const short = text.replace(/\s+/g, ' ');
    record('service', 'the standard user can query KovaService', /query-exit=0\b/.test(text), short);
    const [running, found] = await poll(async () => {
      const now = (await snapshot()).service.state;
      return [now === 'Running', now];
    }, 20000);
    record('service', 'the standard user can start KovaService', /start-exit=0\b/.test(text) && running,
      `${text.match(/start-exit=\d+/)?.[0] ?? 'no exit code'}, the service is ${found}; ${short}`);
  });
  for (const [check, name] of [[2, 'connecting'], [3, 'traffic'], [4, 'direct connections survive changes'], [5, 'quitting while connected'], [6, 'quitting while not connected'], ...(TUN_READY ? [[7, LATE_LIST]] : [])]) {
    notRun(check, name, 'the app could not be driven as the standard user');
  }
}

/** Ends everything the test user runs, then removes its profile and the account. */
async function removeUser() {
  if (!user) return;
  await ps(`
Get-Process -IncludeUserName | Where-Object { $_.UserName -like ${quoted(`*\\${user.name}`)} } | Stop-Process -Force -ErrorAction SilentlyContinue
$until = (Get-Date).AddSeconds(30)
while ($true) {
  $left = Get-CimInstance -ClassName Win32_UserProfile -Filter ${quoted(`SID = '${user.sid}'`)}
  if (-not $left) { break }
  # The profile can't be removed until Windows has unloaded it.
  try { Remove-CimInstance -InputObject $left; break } catch { if ((Get-Date) -ge $until) { break } }
  Start-Sleep -Seconds 2
}
net user ${quoted(user.name)} /delete | Out-Null
if (Get-CimInstance -ClassName Win32_UserAccount -Filter ${quoted(`LocalAccount = TRUE AND Name = '${user.name}'`)}) { throw 'the test user could not be removed' }`, 60000);
  log(`removed the test user ${user.name}`);
}

// --------------------------------------------------------------------------------- CDP

class Cdp {
  constructor(socket) {
    this.socket = socket;
    this.next = 0;
    this.waiting = new Map();
    socket.addEventListener('message', (event) => {
      const message = JSON.parse(event.data);
      const waiter = this.waiting.get(message.id);
      if (!waiter) return;
      this.waiting.delete(message.id);
      if (message.error) waiter.reject(new Error(message.error.message));
      else waiter.resolve(message.result);
    });
    const gone = () => {
      for (const waiter of this.waiting.values()) waiter.reject(new Error('the DevTools connection closed'));
      this.waiting.clear();
    };
    socket.addEventListener('close', gone);
    socket.addEventListener('error', gone);
  }

  static async connect(url) {
    const socket = new WebSocket(url);
    await within(new Promise((resolve, reject) => {
      socket.addEventListener('open', resolve, { once: true });
      socket.addEventListener('error', () => reject(new Error('the DevTools connection failed')), { once: true });
    }), 10000, 'connecting to DevTools');
    return new Cdp(socket);
  }

  async evaluate(expression, ms = 20000) {
    if (this.socket.readyState !== WebSocket.OPEN) throw new Error('the DevTools connection is closed');
    const id = ++this.next;
    const reply = new Promise((resolve, reject) => this.waiting.set(id, { resolve, reject }));
    this.socket.send(JSON.stringify({ id, method: 'Runtime.evaluate', params: { expression, awaitPromise: true, returnByValue: true } }));
    const result = await within(reply, ms, 'a DevTools call');
    if (result.exceptionDetails) throw new Error(brief(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text));
    return result.result.value;
  }
}

let app = null;
let elevated = false;

/** Set once the test is ending, so nothing starts the app again during the cleanup. */
let finishing = null;

async function invoke(command, args = {}, ms = 20000) {
  if (!app?.cdp || app.exit) throw new Error(`${command}: the app is not running`);
  ms = timeLeft(ms, command);
  const answer = await app.cdp.evaluate(`window.__TAURI_INTERNALS__.invoke(${JSON.stringify(command)}, ${JSON.stringify(args)}).then(
    (v) => ({ ok: true, v: v === undefined ? null : v }),
    (e) => ({ ok: false, e: typeof e === 'string' ? e : JSON.stringify(e) }))`, ms).catch((e) => {
    throw new Error(`${command}: ${e.message}`);
  });
  if (!answer.ok) throw new Error(`${command}: ${answer.e}`);
  return answer.v;
}

const state = () => invoke('get_state');

const seenEvents = [];
/** Takes the engine's events (core logs included) from the page into events.log. */
async function drainEvents() {
  if (!app?.cdp || app.exit) return;
  try {
    const events = await app.cdp.evaluate('window.__smoke ? window.__smoke.splice(0) : []', 5000);
    for (const event of events) {
      seenEvents.push(event);
      fs.appendFileSync(path.join(OUT, 'events.log'), `${JSON.stringify(event)}\n`);
    }
  } catch (e) {
    log(`could not read the app's events: ${e.message}`);
  }
}

async function devtoolsTargets() {
  const response = await fetch(`http://127.0.0.1:${CDP_PORT}/json/list`, { signal: AbortSignal.timeout(3000) });
  return response.json();
}

/** kova.exe as a child of this script, so as the runner's account. */
function startAsRunner() {
  const env = { ...process.env };
  delete env.KOVA_DATA_DIR;
  if (elevated) {
    // An elevated WebView2 host ignores this variable (the machine policy set above is
    // used instead). And an elevated Kova would run Mihomo itself: this makes it use the
    // service, as it does for a user without administrator rights.
    delete env.WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS;
    if (!UPGRADE) env.KOVA_FORCE_SERVICE = '1';
  } else {
    env.WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = BROWSER_ARGS;
  }
  const child = spawn(APP, [], { cwd: INSTALL, env, stdio: 'ignore' });
  const started = { pid: child.pid, exit: null };
  started.exited = new Promise((resolve) => {
    child.once('exit', (code, signal) => {
      started.exit = { code, signal, at: Date.now() };
      resolve(started.exit);
    });
    child.once('error', (e) => {
      started.exit = { code: null, signal: e.message, at: Date.now() };
      resolve(started.exit);
    });
  });
  return started;
}

async function launch() {
  if (finishing) throw new Error('the test is ending');
  // The browser process of a previous run may take a moment to let the port go. A page
  // still answering there would be taken for the new one's.
  const [free, held] = await poll(async () => {
    const port = await portState(CDP_PORT);
    return [port === 'ECONNREFUSED', port];
  }, 30000);
  if (!free) throw new Error(`DevTools port ${CDP_PORT} is not free (${held}), probably an earlier WebView2: not attaching to it`);

  const launchedAt = Date.now();
  // For the standard user there is no environment to set: the machine policy gives the
  // DevTools port, and the app finds its own way to the service.
  const started = STANDARD ? await startAsUser(APP, '', INSTALL) : startAsRunner();
  Object.assign(started, { launchedAt, cdp: null });
  await attach(started);
}

async function attach(started) {
  app = started;

  const [up, why] = await poll(async () => {
    // Ends the waiting; there is no DevTools connection, so it fails below.
    if (started.exit) return [true, `kova.exe ended early: ${JSON.stringify(started.exit)}`];
    const targets = await devtoolsTargets();
    const page = targets.find((t) => t.type === 'page' && t.url.includes('tauri.localhost'));
    if (!page) return [false, `no Kova page among ${brief(targets.map((t) => `${t.type} ${t.url}`))}`];
    const cdp = await Cdp.connect(page.webSocketDebuggerUrl);
    const ready = await cdp.evaluate("typeof window.__TAURI_INTERNALS__?.invoke === 'function' && document.readyState === 'complete'", 5000);
    if (!ready) {
      cdp.socket.close();
      return [false, 'the page is not ready'];
    }
    started.cdp = cdp;
    return [true, page.url];
  }, 90000);
  if (!up || !started.cdp) {
    const webviews = await ps(`Get-CimInstance Win32_Process -Filter "Name = 'msedgewebview2.exe' OR Name = 'kova.exe'" -OperationTimeoutSec 15 | ForEach-Object { "$($_.ProcessId) $($_.Name) debugging=$([bool]($_.CommandLine -match 'remote-debugging-port'))" }`).catch((e) => e.message);
    throw new Error(`could not drive the app over DevTools on port ${CDP_PORT}: ${why}. Processes: ${brief(webviews)}`);
  }

  await started.cdp.evaluate(`(async () => {
    const tauri = window.__TAURI_INTERNALS__;
    window.__smoke = [];
    const keep = (item) => { window.__smoke.push(item); if (window.__smoke.length > 5000) window.__smoke.shift(); };
    const listen = (event, take) => tauri.invoke('plugin:event|listen', { event, target: { kind: 'Any' }, handler: tauri.transformCallback((e) => take(e.payload)) });
    await listen('engine', (p) => { if (p && ['log', 'status', 'notice'].includes(p.type)) keep(p); });
    await listen('toast', (text) => keep({ type: 'toast', text }));
    return true;
  })()`).catch((e) => log(`could not listen to the app's events: ${e.message}`));
}

/**
 * Kova's log from the start of the run begun at `since`, from kova.log.1 (the one before a
 * rotation) and kova.log. An error when they can't be read or don't reach back to it.
 */
function runLog(since) {
  let text = '';
  for (const file of [`${APP_LOG}.1`, APP_LOG]) {
    try {
      text += fs.readFileSync(file, 'utf8');
    } catch (e) {
      if (file === APP_LOG || e.code !== 'ENOENT') return { error: `could not read ${file}: ${e.code ?? e.message}` };
    }
  }
  const lines = text.split('\n');
  const start = lines.findIndex((l) => /Kova \S+ starting/.test(l) && Date.parse(l.trim().split(/\s+/)[0]) >= since - 2000);
  if (start < 0) return { error: 'kova.log and kova.log.1 have no start line from this run' };
  return { lines: lines.slice(start) };
}

/** The `quit` command Settings uses, and how the process ends. */
async function quit(check) {
  await drainEvents();
  const started = Date.now();
  // Not awaited: the process ends before an answer could come back.
  await app.cdp.evaluate("setTimeout(() => { window.__TAURI_INTERNALS__.invoke('quit'); }, 100); true", 10000)
    .catch((e) => log(`could not ask the app to quit: ${e.message}`));
  const exit = await within(app.exited, 20000, 'quitting').catch(() => null);
  // Kova's own watchdog ends a stuck quit with code 0, from 10 s on, and may do so before
  // it logs anything: only an exit sooner than that is a quit that finished by itself.
  const took = exit ? exit.at - started : null;
  record(check, 'the app process exits cleanly in under 10 s of quit', exit?.code === 0 && took < 10000,
    exit ? `exited after ${(took / 1000).toFixed(1)} s with code ${exit.code}` : 'still running after 20 s');
  if (!exit) await run('taskkill', ['/F', '/PID', String(app.pid)]).catch((e) => log(e.message));
  const kept = runLog(app.launchedAt);
  const bad = (kept.lines ?? []).filter((l) => /quitting took too long|could not give the system proxy|panicked/.test(l));
  record(check, 'kova.log of this run shows no watchdog, proxy error or panic', exit && kept.lines && bad.length === 0,
    kept.error ?? (bad.join(' | ') || `no such lines in the ${kept.lines.length} lines of this run`));
}

// ------------------------------------------------------------------------------ checks

/** Stopped, so that what comes next has to start it. */
function stopService() {
  return ps(`
$service = Get-Service -Name KovaService
if ($service.Status -ne 'Stopped') {
  Stop-Service -InputObject $service -NoWait
  $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
}`);
}

async function setup() {
  if (ACCOUNT !== 'admin' && !STANDARD) throw new Error(`KOVA_SMOKE_ACCOUNT is neither admin nor standard: ${ACCOUNT}`);
  if (!/^v\d+\.\d+\.\d+(-beta\.\d+)?$/.test(TAG)) throw new Error(`KOVA_SMOKE_TAG is not a release tag: ${TAG}`);
  if (!fs.existsSync(APP)) throw new Error(`Kova is not installed at ${APP}`);
  // First: what is read before and after must be the settings of whoever runs Kova.
  if (STANDARD) await createUser();
  baseline = await snapshot();
  if (named(baseline, 'kova.exe').length || cores(baseline).length) throw new Error(`expected no running Kova or core: ${describeCores([...named(baseline, 'kova.exe'), ...cores(baseline)])}`);
  if (!baseline.service) throw new Error('KovaService is not registered');
  log(`system proxy before: ${JSON.stringify(baseline.proxy)}`);
  log(`adapters before: ${describeAdapters(baseline.adapters)}`);

  const first = await internet(REACH);
  reachable = first.seen.filter((s) => s.ok).map((s) => s.url);
  if (!reachable.includes(REACH[0])) throw new Error(`the runner can't reach GitHub before the test: ${first.text}`);
  log(`internet before: ${first.text}`);

  await configureWebView();
  // The installer leaves the service running.
  await stopService();
  await startServers();
}

async function configureWebView() {
  elevated = (await ps("[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)")) === 'True';
  log(`this script runs elevated: ${elevated}; account for Kova: ${ACCOUNT}`);
  if (elevated || STANDARD) {
    await ps(`
$key = ${quoted(WEBVIEW_POLICY)}
if (-not (Test-Path -LiteralPath $key)) { New-Item -Path $key -Force | Out-Null }
New-ItemProperty -LiteralPath $key -Name 'kova.exe' -Value ${quoted(BROWSER_ARGS)} -PropertyType String -Force | Out-Null`);
  }
}

async function checkStart() {
  await launch();
  const service = await invoke('service_status', {}, 30000);
  const tauri = await invoke('plugin:app|version');
  record(1, 'the app starts and answers over DevTools', true, `page ready, process ${app.pid}`);
  record(1, `the reported version is ${VERSION}`, service.app_version === VERSION && tauri === VERSION, `app_version ${service.app_version}, Tauri version ${tauri}`);
  if (STANDARD) await proveStandardUser();
}

let connected = false;
let watchdog = null;

function watchInternet() {
  let failures = 0;
  let busy = false;
  watchdog = setInterval(async () => {
    if (busy) return;
    busy = true;
    const ok = await head(REACH[0], 6000).then(() => true, () => false);
    failures = ok ? 0 : failures + 1;
    busy = false;
    if (failures >= 5) await abort('the runner lost its connection to GitHub while Kova was connected');
  }, 5000);
}

/** Connect and wait for a state that stays: TUN can report a failure a little later. */
async function connect(check) {
  const from = TUN_READY ? await eventsFromHere() : 0;
  const asked = Date.now();
  await invoke('connect', {}, 100000);
  const took = Date.now() - asked;
  const [ok, why] = await poll(async () => {
    const { status } = await state();
    return [status.running && !status.busy, JSON.stringify(status)];
  }, 30000);
  if (!ok) throw new Error(`not connected: ${why}`);
  if (TUN_READY) await drainEvents();
  await sleep(6000);
  await ps('ipconfig /flushdns | Out-Null');
  connected = true;
  if (TUN_READY) await guarded(check, 'what shows that Mihomo carried traffic', () => proveReady(check, from, took));
}

// What a connect says when it went on without knowing that Mihomo carries traffic: the
// warning, its log line, and the line for a check that could not be made at all.
const NOT_READY = ['still getting ready', 'did not open the port Kova checks it through', 'does not carry traffic yet'];
const CONNECT_LIMIT = 25000;
// Mihomo's own lines (listener/inbound/tunnel.go and tunnel/tunnel.go): the tunnel Kova
// adds to the config, with where it leads, and a connection taken through it. Mihomo
// closes without a line what comes in before it carries traffic, and the target is a
// port Kova opened for this connect, so only Kova's check leads there.
const READY_TUNNEL = /^Tunnel\[kova-ready(?:-\d+)?\]\(127\.0\.0\.1:(\d+)\)proxy listening at: tcp:\/\/127\.0\.0\.1:\d+/;
const throughReadyTunnel = (target) => new RegExp(`^\\[TCP\\] 127\\.0\\.0\\.1:\\d+(?:\\(.*\\))? --> 127\\.0\\.0\\.1:${target} using DIRECT\\b`);

/** Where in `seenEvents` the events from now on will start. */
async function eventsFromHere() {
  await drainEvents();
  return seenEvents.length;
}

/**
 * For the connect that took `took` ms, with the events from `from` on: that it was quick
 * enough, that Mihomo's log shows Kova's check getting through, and that nothing says the
 * check gave up. Returns Mihomo's lines and which of them is the check (-1: none).
 */
async function proveReady(check, from, took) {
  const seconds = (took / 1000).toFixed(1);
  record(check, `connecting with TUN took ${seconds} s, no more than ${CONNECT_LIMIT / 1000} s`, took <= CONNECT_LIMIT, `${seconds} s`);
  let lines = [];
  let carried = -1;
  const [found, why] = await poll(async () => {
    await drainEvents();
    lines = seenEvents.slice(from).filter((e) => e.type === 'log' && e.source === 'mihomo').map((e) => e.message);
    const open = lines.findLastIndex((l) => READY_TUNNEL.test(l));
    if (open < 0) return [false, `no line of a kova-ready tunnel among ${lines.length} lines of Mihomo`];
    const wanted = throughReadyTunnel(READY_TUNNEL.exec(lines[open])[1]);
    carried = lines.findIndex((l, i) => i > open && wanted.test(l));
    return [carried >= 0, carried < 0 ? `no connection through it: ${lines[open]}` : `${lines[open]} | ${lines[carried]}`];
  }, 10000, 500);
  record(check, 'Mihomo\'s log shows the kova-ready tunnel open and Kova\'s check going through it', found, why);
  const { status } = await state();
  const gaveUp = [status, ...seenEvents.slice(from)].map((e) => JSON.stringify(e)).filter((text) => NOT_READY.some((said) => text.includes(said)));
  record(check, 'neither the status nor any event says Mihomo was not ready or could not be checked', gaveUp.length === 0,
    gaveUp.join(' | ') || `none in the status or the ${seenEvents.length - from} events of this connect`);
  return { lines, carried };
}

const connectedState = (s) => s.running && !s.busy && s.core === 'mihomo' && s.tun_active && s.system_proxy_active && !s.error && !s.warning;
const describeStatus = (s) => JSON.stringify({ running: s.running, busy: s.busy, core: s.core, tun: s.tun_active, systemProxy: s.system_proxy_active, error: s.error, warning: s.warning, draining: s.draining });

async function assertStillOnline() {
  const now = await internet();
  record(2, 'the runner still reaches GitHub with TUN up', now.ok, now.ok ? now.text : `INTERNET LOST with TUN up: ${now.text}`);
  if (now.none) await abort('the runner lost its internet connection when TUN started');
}

async function addSmokeProfile() {
  const links = SERVERS.map((s) => `ss://${Buffer.from(`aes-128-gcm:${s.password}`).toString('base64url')}@127.0.0.1:${s.port}#${encodeURIComponent(s.name)}`);
  return invoke('add_profile', { input: links.join('\n'), name: 'Smoke' }, 30000);
}

async function checkConnect() {
  const profile = await addSmokeProfile();
  const nodes = await invoke('profile_nodes', { id: profile.id });
  record(2, 'two ss:// servers can be added', profile.node_count === 2 && SERVERS.every((s) => nodes.some((n) => n.name === s.name && n.port === s.port)),
    `profile ${profile.id}: ${nodes.map((n) => `${n.name} ${n.protocol} ${n.server}:${n.port}`).join(', ')}`);

  const [ready, installed] = await poll(async () => {
    const status = await invoke('core_status', { checkLatest: false });
    const mihomo = status.find((c) => c.core === 'mihomo');
    return [Boolean(mihomo?.installed), JSON.stringify(status)];
  }, 60000);
  if (!ready) throw new Error(`the Mihomo core is not installed: ${installed}`);

  const { settings } = await state();
  Object.assign(settings, {
    system_proxy: true,
    connect_on_launch: false,
    check_updates: false,
    auto_switch: false,
    kill_switch: false,
    keep_direct: true,
    keep_direct_minutes: 10,
  });
  // Only the test name goes through a server; the final rule sends all else direct.
  Object.assign(settings.core, {
    mode: 'rule',
    ipv6: false,
    presets: [],
    smart_routing: false,
    anti_dpi: false,
    torrent: null,
    test_url: `http://${DOMAIN}:${WEB_PORT}/generate_204`,
    custom_rules: [
      { kind: 'domain', value: DOMAIN, target: 'Proxy' },
      ...RULED_HOSTS.map((value) => ({ kind: 'domain', value, target: 'DIRECT' })),
      { kind: 'match', value: '', target: 'DIRECT' },
    ],
  });
  settings.core.tun.enabled = true;
  // The default direct resolvers are far from the runner.
  settings.core.dns.direct_nameservers = ['8.8.8.8', 'https://1.1.1.1/dns-query'];
  await invoke('save_settings', { settings }, 60000);

  if (STANDARD) {
    const view = await invoke('service_status', {}, 30000);
    record(2, 'before connecting, the service is stopped and this user may start it', view.installed && !view.running && view.ready, JSON.stringify(view));
  }
  const before = await snapshot();
  watchInternet();
  const connectAsked = Date.now();
  await connect(2);
  const { status } = await state();
  record(2, 'connected with TUN and system proxy, without an error or warning', connectedState(status), describeStatus(status));
  await assertStillOnline();

  const service = await invoke('service_status', {}, 30000);
  record(2, 'no repair state: the service is installed, running and the same build', service.supported && service.installed && service.running && !service.outdated, JSON.stringify(service));
  const after = await snapshot();
  const inService = named(after, 'mihomo.exe').filter((p) => p.parent === after.service.pid);
  record(2, 'KovaService started on demand and runs Mihomo',
    before.service.state === 'Stopped' && before.service.startMode === 'Manual' && after.service.state === 'Running' && inService.length === 1,
    `before ${before.service.state}/${before.service.startMode}, after ${after.service.state} pid ${after.service.pid}; ${describeCores(cores(after))}`);
  if (STANDARD) {
    const started = after.processes.find((p) => p.pid === after.service.pid)?.created;
    record(2, 'it was this connect that started the service', before.service.state === 'Stopped' && started >= connectAsked - 1000,
      `the service was ${before.service.state}; its process ${after.service.pid} was created ${((started - connectAsked) / 1000).toFixed(1)} s after connect was asked`);
  }
  sawTun ||= tunAdapters(after).length > 0;
  record(2, 'a TUN adapter appeared', tunAdapters(after).length > 0, `new adapters: ${describeAdapters(newAdapters(after))}`);
  await invoke('select_proxy', { group: 'Proxy', name: SERVERS[0].name });
  await drainEvents();
}

async function checkTraffic() {
  await guarded(3, 'traffic through TUN', async () => {
    const address = (await within(dns.lookup(DOMAIN, { family: 4 }), 10000, `resolving ${DOMAIN}`)).address;
    const answer = await throughTun();
    record(3, 'a request with no proxy set reaches the test server through TUN', answer.body === SERVERS[0].id && fakeIp(answer.remote),
      `resolved ${address}, connected to ${answer.remote}, HTTP ${answer.status} "${brief(answer.body, 80)}"`);
  });
  await guarded(3, 'the connection goes through the chosen server', async () => {
    const held = throughTun('/hold').catch((e) => ({ body: e.message }));
    const [ok, why] = await poll(async () => {
      const { connections } = await invoke('get_connections');
      const mine = connections.find((c) => c.host === DOMAIN);
      return [Boolean(mine?.chains.includes(SERVERS[0].name)), mine ? `rule ${mine.rule}, chains ${mine.chains.join(' -> ')}, process ${mine.process}` : 'no such connection listed'];
    }, 4000, 500);
    record(3, 'Kova lists that connection as going through the chosen server', ok, why);
    await held;
  });
  await guarded(3, 'the system proxy', async () => {
    const { proxy } = await snapshot();
    const { status } = await state();
    const expected = `127.0.0.1:${status.mixed_port}`;
    record(3, 'the Windows system proxy points at Kova', proxy.enable === 1 && proxy.server === expected, `${JSON.stringify(proxy)}, expected ${expected}`);
    const answer = await throughProxy(proxy.server);
    record(3, 'a request through the system proxy address reaches the test server', answer.body === SERVERS[0].id, `HTTP ${answer.status} "${brief(answer.body, 80)}" via ${proxy.server}`);
  });
}

async function checkSurvival() {
  const [ruled, other] = await Promise.all([steadySockets(RULED_HOSTS, 2), steadySockets(CATCH_ALL_HOSTS, 1)]);
  let sockets = ruled.found;
  let catchAll = other.found[0] ?? null;
  const rejected = [...ruled.rejected, ...other.rejected];
  if (rejected.length) log(`hosts not used for long-lived connections: ${rejected.join('; ')}`);
  record(4, 'two public hosts hold a direct keep-alive connection before any change', sockets.length === 2,
    sockets.length === 2 ? sockets.map((s) => `${s.host} via ${s.remote}`).join(', ') : `inconclusive, public hosts unreliable: ${rejected.join('; ')}`);
  if (!sockets.length) return;

  await guarded(4, 'direct routing of the long-lived connections', async () => {
    const { connections } = await invoke('get_connections');
    const lines = [...sockets, ...(catchAll ? [catchAll] : [])].map((s) => {
      const mine = connections.filter((c) => c.host === s.host);
      return { ok: fakeIp(s.remote) && mine.some((c) => c.chains.at(-1) === 'DIRECT'), text: `${s.host}: ${mine.map((c) => `${c.rule}, ${c.chains.join(' -> ')}`).join(' / ') || 'not listed'}, remote ${s.remote}` };
    });
    record(4, 'those connections go through TUN and exit DIRECT', lines.every((l) => l.ok), lines.map((l) => l.text).join('; '));
  });

  const probe = async (step) => {
    await sleep(3000);
    const seen = await Promise.all(sockets.map(async (s) => {
      try {
        return { socket: s, ok: true, text: `${s.host}: ${await s.request()}` };
      } catch (e) {
        return { socket: s, ok: false, text: `${s.host}: ${e.message}${s.announcedClose ? ' (the server had said Connection: close)' : ''}` };
      }
    }));
    const kept = seen.filter((s) => s.ok).length;
    const unsure = kept > 0 && kept < seen.length ? 'inconclusive, only some hosts dropped (an unreliable public host?): ' : '';
    record(4, `the same direct connections still work after ${step}`, kept === seen.length && seen.length === 2,
      `${unsure}${seen.map((s) => s.text).join('; ')}${seen.length < 2 ? ' (only one reliable host: inconclusive)' : ''}`);
    if (catchAll) {
      const text = await catchAll.request().then((line) => `kept: ${line}`, (e) => `closed: ${e.message}`);
      log(`INFO [4] after ${step}, the connection to ${catchAll.host} that only the final MATCH rule matched was ${text}`);
      if (catchAll.dead) catchAll = null;
    }
    // Fresh ones in place of the lost, so the next step is looked at on its own.
    sockets = await Promise.all(seen.map(async ({ socket, ok }) => {
      if (ok) return socket;
      socket.destroy();
      const fresh = new KeepAlive(socket.host);
      await fresh.open().then(() => fresh.request()).catch((e) => log(`could not reopen ${socket.host}: ${e.message}`));
      return fresh;
    }));
  };

  await guarded(4, 'switching the server', async () => {
    await invoke('select_proxy', { group: 'Proxy', name: SERVERS[1].name }, 30000);
    const [ok, why] = await poll(async () => {
      const answer = await throughTun();
      return [answer.body === SERVERS[1].id, `HTTP ${answer.status} "${brief(answer.body, 80)}"`];
    }, 10000);
    record(4, 'switching the server takes effect', ok, why);
    await probe('switching the server');
  });

  await guarded(4, 'editing a rule while connected', async () => {
    await drainEvents();
    const from = seenEvents.length;
    const before = await state();
    // On top, where the interface puts a new rule.
    before.settings.core.custom_rules.unshift({ kind: 'domain', value: 'kova-smoke-extra.test', target: 'DIRECT' });
    await invoke('save_settings', { settings: before.settings }, 60000);
    await sleep(2000);
    await drainEvents();
    const after = await state();
    const live = seenEvents.slice(from).some((e) => e.type === 'log' && e.message.includes('applied without reconnecting'));
    record(4, 'a rule edit is applied without reconnecting',
      after.status.running && after.status.since === before.status.since && live && after.settings.core.custom_rules.some((r) => r.value === 'kova-smoke-extra.test'),
      `since ${before.status.since} -> ${after.status.since}, live reload logged: ${live}, running: ${after.status.running}`);
    await probe('a rule edit');
  });

  await guarded(4, 'the gentle disconnect', async () => {
    await invoke('disconnect', {}, 60000);
    const [ok, why] = await poll(async () => {
      const { status } = await state();
      const { proxy, runOnce } = await snapshot();
      return [!status.running && !status.busy && status.draining > 0 && sameProxy(proxy, baseline.proxy) && !runOnce, `${describeStatus(status)}, proxy ${JSON.stringify(proxy)}, RunOnce "${runOnce}"`];
    }, 15000);
    record(4, 'the gentle disconnect gives the proxy back and keeps the core for direct connections', ok, why);
    await probe('the gentle disconnect');
  });

  for (const s of sockets) s.destroy();
  catchAll?.destroy();
  await drainEvents();
}

async function checkQuitConnected() {
  cutoff = Date.now() + 90000;
  if (!app || app.exit) await launch();
  let ready = false;
  await guarded(5, 'connecting again before quit', async () => {
    await connect(5);
    const { status } = await state();
    const snap = await snapshot();
    sawTun ||= tunAdapters(snap).length > 0;
    ready = record(5, 'connected again with TUN and system proxy before quitting',
      connectedState(status) && snap.proxy.enable === 1 && snap.proxy.server === `127.0.0.1:${status.mixed_port}` && Boolean(snap.runOnce) && tunAdapters(snap).length > 0,
      `${describeStatus(status)}, proxy ${snap.proxy.server}, RunOnce ${snap.runOnce || 'absent'}, new adapters ${describeAdapters(newAdapters(snap))}`);
  });
  cutoff = Infinity;
  // Quit all the same, but nothing of it may read as a quit while connected.
  const label = ready ? 5 : '5, NOT connected';
  if (!ready) record(5, 'quit while connected with TUN and system proxy', false, 'not run: not connected; the lines marked NOT connected are of a quit without that');
  await quit(label);
  connected = false;
  await afterQuit(label);
}

/** What must be true once Kova has quit. */
async function afterQuit(check) {
  const wanted = [
    ['no kova.exe is left', (s) => [named(s, 'kova.exe').length === 0, describeCores(named(s, 'kova.exe'))]],
    ['the system proxy is back to its earlier value', (s) => [sameProxy(s.proxy, baseline.proxy), `${JSON.stringify(s.proxy)}, earlier ${JSON.stringify(baseline.proxy)}`]],
    ['the KovaRestoreProxy RunOnce entry is gone', (s) => [!s.runOnce, s.runOnce || 'absent']],
    ['no mihomo or xray process that Kova started is left', (s) => [cores(s).length === 0, describeCores(cores(s))]],
    ['the TUN adapter is gone', (s) => [sawTun && tunAdapters(s).length === 0, sawTun ? `new adapters: ${describeAdapters(newAdapters(s))}` : 'no TUN adapter was ever seen, so this can\'t be told']],
    ['KovaService is stopped, or idle with no child process', (s) => {
      const children = s.service.pid ? s.processes.filter((p) => p.parent === s.service.pid && p.name.toLowerCase() !== 'conhost.exe') : [];
      return [s.service.state === 'Stopped' || (s.service.state === 'Running' && children.length === 0), `${s.service.state}, ${s.service.startMode}, children: ${describeCores(children)}`];
    }],
  ];
  // One wait for all of them, so several failures don't add up their time limits.
  let seen = wanted.map(() => [false, 'the system could not be queried']);
  await poll(async () => {
    const snap = await snapshot();
    seen = wanted.map(([, test]) => test(snap));
    return [seen.every(([ok]) => ok), ''];
  }, 30000);
  wanted.forEach(([name], i) => record(check, name, ...seen[i]));
  await ps('ipconfig /flushdns | Out-Null');
  const now = await internet();
  const resolved = await within(dns.lookup('github.com', { family: 4 }), 10000, 'resolving github.com').then((r) => r.address, (e) => e.message);
  record(check, 'the internet still works', now.ok && !fakeIp(resolved) && net.isIP(resolved) === 4, `${now.text}; github.com is ${resolved}`);
}

async function checkQuitDisconnected() {
  cutoff = Date.now() + 60000;
  await launch();
  const { status } = await state();
  record(6, 'the app starts again, not connected', !status.running && !status.busy && !status.error, describeStatus(status));
  cutoff = Infinity;
  await quit(6);
  await afterQuit(6);
  const crash = path.join(DATA, 'logs', 'crash.log');
  record(6, 'no crash was recorded', !fs.existsSync(crash), fs.existsSync(crash) ? brief(fs.readFileSync(crash, 'utf8')) : 'no crash.log');
}

const LATE_LIST = 'connecting while a rule list takes 6 s to load';
const LIST_DELAY = 6000;

/**
 * A profile of the user's own, whose only way to the test server is a rule list that this
 * script serves late. Mihomo opens its ports and TUN, then loads the list, and closes
 * whatever comes in meanwhile: the connect has to last until that is over.
 */
async function checkLateList() {
  cutoff = Date.now() + 90000;
  const asked = [];
  const list = http.createServer((req, res) => {
    const request = { url: req.url, answered: null };
    asked.push(request);
    setTimeout(() => {
      request.answered = Date.now();
      res.writeHead(200, { 'Content-Type': 'text/yaml', Connection: 'close' }).end(`payload:\n  - '+.${DOMAIN}'\n`);
    }, LIST_DELAY);
  });
  await within(new Promise((resolve, reject) => {
    list.once('error', reject);
    list.listen(0, '127.0.0.1', resolve);
  }), 10000, 'listening for the rule list');
  webServers.push(list);

  await launch();
  const [server] = SERVERS;
  // A path of its own, so Mihomo has no copy of the list yet.
  const url = `http://127.0.0.1:${list.address().port}/${randomBytes(8).toString('hex')}.yaml`;
  const input = `proxies:
  - {name: Smoke Late, type: ss, server: 127.0.0.1, port: ${server.port}, cipher: aes-128-gcm, password: ${server.password}}
proxy-groups:
  - {name: Proxy, type: select, proxies: [Smoke Late]}
rule-providers:
  smoke-late: {type: http, behavior: domain, url: '${url}', interval: 0}
rules:
  - RULE-SET,smoke-late,Proxy
  - MATCH,DIRECT
`;
  const profile = await invoke('add_profile', { input, name: 'Smoke late list' }, 30000);
  await invoke('set_active_profile', { id: profile.id }, 30000);
  const { settings } = await state();
  // Or the rule for the test name set above would lead there without the list.
  settings.core.apply_rules_to_clash_profiles = false;
  await invoke('save_settings', { settings }, 60000);
  // Before, not after: the request below is to follow the connect at once.
  await ps('ipconfig /flushdns | Out-Null');

  const from = await eventsFromHere();
  const began = Date.now();
  await invoke('connect', {}, 100000);
  const done = Date.now();
  connected = true;
  const first = await throughTun().then(
    (a) => ({ ok: a.body === server.id && fakeIp(a.remote), text: `connected to ${a.remote}, HTTP ${a.status} "${brief(a.body, 80)}"` }),
    (e) => ({ ok: false, text: e.message }));
  const answeredAfter = Date.now() - done;
  const took = done - began;

  record(7, `that connect lasted ${(took / 1000).toFixed(1)} s, at least as long as the list takes, and ended after it was served`,
    took >= LIST_DELAY && asked.length > 0 && asked[0].answered >= began && asked[0].answered <= done,
    `${asked.length} requests for the list${asked[0]?.answered ? `, the first answered ${((done - asked[0].answered) / 1000).toFixed(1)} s before connect returned` : ''}`);
  record(7, 'the first request through TUN right after it goes by the late list to the test server', first.ok, `${first.text}, ${answeredAfter} ms after connect returned`);
  const { status } = await state();
  record(7, 'connected with TUN and system proxy, without an error or warning', connectedState(status), describeStatus(status));
  const { lines, carried } = await proveReady(7, from, took);
  const loading = lines.indexOf('Start initial provider smoke-late');
  record(7, 'Kova\'s check got through only after Mihomo had started to load the list', loading >= 0 && carried > loading,
    `Mihomo's lines of this connect: loading the list at ${loading}, the check at ${carried} (-1: no such line)`);

  cutoff = Infinity;
  await quit(7);
  connected = false;
  await afterQuit(7);
}

// ------------------------------------------------------------------------------- finish

/** Leaves the runner usable whatever state the test stopped in. */
async function cleanup() {
  clearInterval(watchdog);
  if (app && !app.exit) {
    await drainEvents();
    await run('taskkill', ['/F', '/PID', String(app.pid)]).catch((e) => log(e.message));
  }
  await ps(`
Stop-Process -Name kova -Force -ErrorAction SilentlyContinue
$service = Get-Service -Name KovaService -ErrorAction SilentlyContinue
if ($service -and $service.Status -ne 'Stopped') {
  Stop-Service -InputObject $service -NoWait
  $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
}`).catch((e) => log(`cleanup: ${e.message}`));
  if (baseline) {
    const { proxy } = baseline;
    await ps(`
$key = ${quoted(INTERNET_KEY)}
Set-ItemProperty -LiteralPath $key -Name ProxyEnable -Value ${Number(proxy.enable)} -Type DWord
Set-ItemProperty -LiteralPath $key -Name ProxyServer -Value ${quoted(proxy.server)}
Set-ItemProperty -LiteralPath $key -Name ProxyOverride -Value ${quoted(proxy.override)}
Remove-ItemProperty -LiteralPath ${quoted(RUN_ONCE_KEY)} -Name KovaRestoreProxy -ErrorAction SilentlyContinue`).catch((e) => log(`cleanup: ${e.message}`));
  }
  await ps(`Remove-ItemProperty -LiteralPath ${quoted(WEBVIEW_POLICY)} -Name 'kova.exe' -ErrorAction SilentlyContinue`).catch(() => {});
  for (const child of children) child.kill();
  for (const web of webServers) {
    web.close();
    web.closeAllConnections();
  }
  try {
    fs.cpSync(path.join(DATA, 'logs'), path.join(OUT, 'kova-logs'), { recursive: true });
  } catch (e) {
    log(`could not copy Kova's logs: ${e.message}`);
  }
  // After the logs, which are in the user's profile.
  await removeUser().catch((e) => log(`cleanup: ${e.message}`));
}

function summary() {
  const passed = results.filter((r) => r.ok).length;
  const skipped = results.filter((r) => r.skipped).length;
  const lines = [
    `Kova ${TAG} app smoke test, ${ACCOUNT} account: ${passed} passed, ${results.length - passed - skipped} failed${skipped ? `, ${skipped} not run` : ''}`,
    ...results.map((r) => `${r.skipped ? 'NOT RUN' : r.ok ? 'PASS' : 'FAIL'} [${r.check}] ${r.name}`),
    'Not covered: the tray menu can\'t be clicked, so its Connect, Server, Quit and other items are not tested.',
  ];
  if (STANDARD) lines.push('Kova ran as a temporary standard user. The traffic and the long-lived connections are this script\'s own, from the runner\'s account, through the machine-wide TUN; the proxy, RunOnce entry, logs and data are the test user\'s.');
  else if (elevated) lines.push('The runner is elevated: the app ran as administrator with KOVA_FORCE_SERVICE set, so the path of a user without administrator rights is not what ran here.');
  for (const line of lines) log(line);
  if (process.env.GITHUB_STEP_SUMMARY) fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, `\`\`\`\n${lines.join('\n')}\n\`\`\`\n`);
  return passed === results.length && results.length > 0;
}

function finish() {
  finishing ??= (async () => {
    await within(cleanup(), 150000, 'cleanup').catch((e) => log(e.message));
    process.exit(summary() ? 0 : 1);
  })();
  return finishing;
}

/** Something that makes going on unsafe or pointless. Never returns. */
async function abort(why) {
  if (!finishing) record('abort', why, false, 'the remaining checks were not run');
  await finish();
  await new Promise(() => {});
}

// Disposable runner only. Never enter the connection tests or their cleanup.
if (UPGRADE) {
  const { default: assert } = await import('node:assert/strict');
  assert.equal(process.env.GITHUB_REF, 'refs/heads/qa/upgrade-082');
  assert.equal(ACCOUNT, 'admin');
  await configureWebView();
  assert.ok(elevated, 'expected an elevated runner');
  await launch();
  assert.equal(await invoke('plugin:app|version'), '0.8.1');
  const { id } = await addSmokeProfile();
  assert.ok(id);
  await invoke('set_active_profile', { id });
  const { settings } = await state();
  const device = settings.device_id;
  assert.ok(device);
  const language = settings.language === 'ru' ? 'en' : 'ru';
  const rule = { kind: 'domain', value: DOMAIN, target: 'DIRECT', disabled: true };
  settings.language = language;
  settings.check_updates = false;
  settings.core.custom_rules = [rule];
  await invoke('save_settings', { settings });
  await invoke('select_proxy', { group: 'Proxy', name: SERVERS[1].name });

  async function verifyData() {
    const { profiles, settings: saved } = await state();
    assert.ok(saved.device_id === device, 'device ID changed');
    assert.equal(saved.active_profile, id);
    assert.ok(profiles.some((p) => p.id === id && p.name === 'Smoke'));
    const nodes = await invoke('profile_nodes', { id });
    assert.deepEqual(nodes.map((n) => n.name).sort(), SERVERS.map((s) => s.name));
    assert.equal(saved.selections[`${id}/Proxy`], SERVERS[1].name);
    assert.equal(saved.language, language);
    assert.deepEqual(saved.core.custom_rules, [rule]);
  }

  await verifyData();
  const update = await invoke('check_update', {}, 90000);
  assert.equal(update?.version, '0.8.2');
  const old = app;
  try {
    await invoke('install_update', {}, 240000);
  } catch (error) {
    if (error.message !== 'install_update: the DevTools connection closed') throw error;
  }
  await within(old.exited, 30000, '0.8.1 exit');
  const [running, pid] = await poll(async () => {
    const value = await ps(`(Get-Process -Name kova | Where-Object Path -EQ ${quoted(APP)}).Id`);
    return [/^\d+$/.test(value) && Number(value) !== old.pid, value];
  }, 120000);
  assert.ok(running, `missing automatic relaunch: ${pid}`);
  await attach({ pid: Number(pid) });
  assert.equal(await invoke('plugin:app|version'), '0.8.2');
  await verifyData();
  assert.equal((await ps(`(Get-Process -Id ${pid}).Path`)).toLowerCase(), APP.toLowerCase());
  log(`0.8.1 PID ${old.pid} → 0.8.2 PID ${pid}: profile, selection, language, disabled rule and IDs preserved`);
  process.exit(0);
}

process.on('uncaughtException', (e) => { abort(`unexpected error: ${e.stack ?? e}`); });
process.on('unhandledRejection', (e) => { abort(`unexpected error: ${e?.stack ?? e}`); });
// Ahead of the workflow step's own limit, so the cleanup still runs.
setTimeout(() => { abort('the test did not finish within 13 minutes'); }, 13 * 60 * 1000);

try {
  await setup();
} catch (e) {
  await abort(`setup failed: ${e.message}`);
}
// Checks 1 to 4 share the first five minutes; 5 and 6 then get their own time.
cutoff = SCRIPT_START + 5 * 60 * 1000;
await guarded(1, 'the app starts and answers over DevTools', checkStart);
if (!app?.cdp || app.exit) {
  if (STANDARD) {
    await withoutWindow();
    await finish();
  }
  await abort('the app could not be driven; see the failure above');
}
await guarded(2, 'adding servers and connecting', checkConnect);
if (connected) {
  await guarded(3, 'traffic', checkTraffic);
  await guarded(4, 'direct connections', checkSurvival);
} else {
  record(3, 'traffic', false, 'not run: not connected');
  record(4, 'direct connections survive changes', false, 'not run: not connected');
}
await guarded(5, 'quitting while connected', checkQuitConnected);
await guarded(6, 'quitting while not connected', async () => {
  // A quit above that failed must not leave an instance that swallows the new start.
  if (app && !app.exit) {
    await run('taskkill', ['/F', '/PID', String(app.pid)]);
    await within(app.exited, 10000, 'ending the previous instance');
  }
  await checkQuitDisconnected();
});
// Last, as it changes the profile and settings; it has a time limit of its own.
if (TUN_READY) {
  await guarded(7, LATE_LIST, async () => {
    if (app && !app.exit) {
      await run('taskkill', ['/F', '/PID', String(app.pid)]);
      await within(app.exited, 10000, 'ending the previous instance');
    }
    await checkLateList();
  });
}
await finish();
