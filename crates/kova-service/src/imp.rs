use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use kova_core::{CoreKind, gen_mihomo};
use kova_engine::process::CoreProcess;
use kova_engine::service::{PIPE_CLIENT_ACCESS, PIPE_NAME, PROTOCOL_VERSION, Request, Response};
use kova_engine::{cores, geodata};

use crate::{EXIT_COPY, EXIT_NO_ADMIN, EXIT_REGISTER, EXIT_REMOVE, EXIT_START, EXIT_UNSAFE_PATH, Failure, gate, protected_path};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::Mutex;
use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree, WAIT_OBJECT_0};
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};

pub const SERVICE_NAME: &str = "KovaService";
const DISPLAY_NAME: &str = "Kova TUN service";
/// A start request carries the config and the providers' server lists.
const MAX_REQUEST: u64 = 64 * 1024 * 1024;
const MAX_LOG_LINES: usize = 2000;

/// Where the service keeps its binary, its Mihomo and Mihomo's home. Under Program
/// Files, so ordinary users can read but not change anything there.
///
/// Taken from Windows' known-folder API, never from environment variables: those can
/// be set per user, and installing runs as administrator. A user-chosen folder here
/// would let any program running as the user replace the SYSTEM service's binary.
pub fn service_home() -> PathBuf {
    program_files().join("Kova Service")
}

fn program_files() -> PathBuf {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    let ok = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, std::ptr::null_mut(), &mut raw) } == 0;
    let path = if ok && !raw.is_null() {
        let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
        let wide = unsafe { std::slice::from_raw_parts(raw, len) };
        Some(PathBuf::from(String::from_utf16_lossy(wide)))
    } else {
        None
    };
    unsafe { CoTaskMemFree(raw as _) };
    path.unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
}

// ------------------------------------------------------------------------------- server

/// A process handle that closes itself; used to notice the app exiting.
struct Owner(HANDLE);
unsafe impl Send for Owner {}
impl Owner {
    fn open(pid: u32) -> Option<Self> {
        let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        (!h.is_null()).then_some(Self(h))
    }
    fn exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[derive(Default)]
struct Logs {
    seq: u64,
    lines: VecDeque<(u64, String)>,
}

struct Service {
    home: PathBuf,
    /// Start requests are handled one at a time.
    starting: Mutex<()>,
    /// Held for the short moment a Start stores the core it made, and by a Stop while it
    /// bumps `stops` and cleans up, so the two can't interleave.
    commit: Mutex<()>,
    /// Counts Stop requests. A Start that began before one gives up instead of storing
    /// the core it made: its app disconnected (hung up) while it was still working.
    stops: std::sync::atomic::AtomicU64,
    core: Mutex<Option<CoreProcess>>,
    owner: Mutex<Option<Owner>>,
    /// The gate in front of Mihomo's controller (see [`crate::gate`]), while it runs.
    gate: Mutex<Option<tokio::task::JoinHandle<()>>>,
    exit: StdMutex<Option<String>>,
    logs: Arc<StdMutex<Logs>>,
}

/// Validate every attachment before the service creates or updates a run.
fn prepare_provider_files(files: &[(String, String)]) -> Result<Vec<(&str, String)>, String> {
    let mut seen = HashSet::new();
    files.iter()
        .map(|(name, text)| {
            if !gen_mihomo::is_provider_file(name) {
                return Err(format!("the Kova service does not keep a file called {name}"));
            }
            if !seen.insert(name.as_str()) {
                return Err(format!("the Kova service received {name} twice"));
            }
            let text = gen_mihomo::sanitize_provider_for_service(text).map_err(|e| format!("invalid provider {name}: {e}"))?;
            Ok((name.as_str(), text))
        })
        .collect()
}

impl Service {
    fn cores_dir(&self) -> PathBuf {
        self.home.join("cores")
    }
    fn run_dir(&self) -> PathBuf {
        self.home.join("run")
    }

    /// A Stop came in since `seen` was read.
    fn stopped_since(&self, seen: u64) -> bool {
        self.stops.load(std::sync::atomic::Ordering::SeqCst) != seen
    }

    fn log(&self, line: &str) {
        push_log(&self.logs, line);
    }

    async fn close_gate(&self) {
        if let Some(gate) = self.gate.lock().await.take() {
            gate.abort();
        }
    }

    async fn stop_core(&self, reason: Option<&str>) {
        *self.owner.lock().await = None;
        self.close_gate().await;
        if let Some(c) = self.core.lock().await.take() {
            c.stop().await;
            if let Some(r) = reason {
                self.log(r);
                *self.exit.lock().unwrap() = Some(r.to_string());
            }
        }
    }

    async fn handle(&self, req: Request) -> Response {
        match req {
            Request::Hello => Response {
                version: Some(env!("CARGO_PKG_VERSION").into()),
                protocol: Some(PROTOCOL_VERSION),
                core_version: cores::installed_version(&self.cores_dir(), CoreKind::Mihomo),
                // Hashed on first use, off the async threads (it reads the whole exe).
                exe_sha256: tokio::task::spawn_blocking(kova_engine::service::own_exe_sha256).await.ok().flatten(),
                ..Response::ok()
            },
            // The version Kova's builds ship and were tested with, never whatever is
            // newest: this Mihomo runs with system rights.
            Request::InstallCore => match cores::install_pinned_with(&self.cores_dir(), CoreKind::Mihomo, kova_engine::fetch::BigLimits::QUICK).await {
                Ok(tag) => Response { core_version: Some(tag), ..Response::ok() },
                Err(e) => Response::err(e),
            },
            Request::Start { config, geodata: source, owner_pid, files } => match self.start_one(&config, &source, owner_pid, &files).await {
                Ok(()) => Response { running: true, ..Response::ok() },
                Err(e) => Response::err(e),
            },
            Request::Stop => {
                let _commit = self.commit.lock().await;
                self.stops.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.stop_core(None).await;
                Response::ok()
            }
            Request::Status => {
                let mut core = self.core.lock().await;
                let exited = core.as_mut().and_then(|c| c.exited());
                if let Some(msg) = exited {
                    core.take();
                    self.close_gate().await;
                    *self.exit.lock().unwrap() = Some(msg);
                }
                let log_seq = self.logs.lock().unwrap().seq;
                Response { running: core.is_some(), exit: self.exit.lock().unwrap().clone(), log_seq, ..Response::ok() }
            }
            Request::Logs { since } => {
                let logs = self.logs.lock().unwrap();
                Response { lines: logs.lines.iter().filter(|(n, _)| *n > since).take(500).cloned().collect(), log_seq: logs.seq, ..Response::ok() }
            }
        }
    }

    async fn start_one(&self, config: &str, source: &kova_core::options::GeoSource, owner_pid: u32, files: &[(String, String)]) -> Result<(), String> {
        let seen = self.stops.load(std::sync::atomic::Ordering::SeqCst);
        let _one_at_a_time = self.starting.lock().await;
        self.start(config, source, owner_pid, files, seen).await
    }

    async fn start(&self, config: &str, source: &kova_core::options::GeoSource, owner_pid: u32, files: &[(String, String)], seen: u64) -> Result<(), String> {
        let files = prepare_provider_files(files)?;
        let config = gen_mihomo::sanitize_for_service(config).and_then(|c| gen_mihomo::set_geox_url(&c, source)).map_err(|e| e.to_string())?;
        // Mihomo's controller gets a port and a secret of the service's own; Kova's are
        // answered by the gate, which passes on only what Kova needs (see `gate`).
        let inner_secret = kova_engine::service::random_secret();
        // Two free ports, held together so they differ: Kova freed the port it chose
        // a moment ago, and Windows may hand that very one out here.
        let free = || std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| Ok((l.local_addr()?.port(), l))).map_err(|e| format!("no free port for Mihomo's controller: {e}"));
        let ((first, held), (second, also_held)) = (free()?, free()?);
        let moved = |port| gen_mihomo::move_controller(&config, port, &inner_secret).map_err(|e| e.to_string());
        let (inner_port, (config, asked)) = match moved(first)? {
            (_, asked) if asked.port == first => (second, moved(second)?),
            done => (first, done),
        };
        drop((held, also_held));
        let owner = Owner::open(owner_pid).ok_or("the requesting app is not running")?;
        let cores_dir = self.cores_dir();
        let bin = cores::binary_path(&cores_dir, CoreKind::Mihomo);
        if !bin.exists() {
            self.log("Downloading Mihomo for the Kova service…");
            let tag = cores::install_pinned_with(&cores_dir, CoreKind::Mihomo, kova_engine::fetch::BigLimits::QUICK).await.map_err(|e| e.to_string())?;
            self.log(&format!("Mihomo {tag} installed"));
        }
        // Routing data: our own verified copy of the app's chosen source. Downloaded here
        // only when missing or when the source changed, so connecting is never held up by a
        // refresh. Mihomo never updates it itself (its files are links to this copy), so an
        // old copy is refreshed in the background: see `refresh_geodata_later`.
        // The lock keeps a refresh from installing another copy until this run has linked
        // its files (see `refresh_geodata_later`).
        let geo = GEO.lock().await;
        match geodata::ensure(&cores_dir, source, None).await {
            Ok((_, true)) => self.log("Downloaded routing data for the Kova service"),
            Ok((_, false)) => {}
            // Not fatal: Mihomo can still fetch its own copy from geox-url.
            Err(e) => self.log(&format!("routing data download failed: {e}")),
        }

        self.stop_core(None).await;
        *self.exit.lock().unwrap() = None;
        let run = self.run_dir();
        std::fs::create_dir_all(&run).map_err(|e| e.to_string())?;
        // The installed service's folder; a console run elsewhere keeps its own rights.
        if self.home == service_home() {
            lock_down(&run).map_err(|e| format!("could not protect Mihomo's folder: {e}"))?;
        }
        geodata::seed_mihomo_home(&cores_dir, &run);
        drop(geo);
        // This run's lists only: one left from another profile is never read again.
        let providers = run.join("providers");
        match std::fs::remove_dir_all(&providers) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not clear the provider files: {e}")),
        }
        if !files.is_empty() {
            std::fs::create_dir_all(&providers).map_err(|e| e.to_string())?;
        }
        for (name, text) in files {
            std::fs::write(run.join(name), text).map_err(|e| format!("could not keep a provider's servers: {e}"))?;
        }
        let cfg = run.join("config.yaml");
        std::fs::write(&cfg, config).map_err(|e| e.to_string())?;
        // Before Mihomo starts: if the port Kova chose can't be had, nothing runs.
        let listener = gate::bind(asked.port).await.map_err(|e| format!("could not open the controller port {}: {e}", asked.port))?;
        let keys = gate::Keys { client_secret: asked.secret, upstream_port: inner_port, upstream_secret: inner_secret };
        let logs = self.logs.clone();
        let sink: kova_engine::process::LineSink = Arc::new(move |_core: &str, line: &str| push_log(&logs, line));
        let (h, c) = (run.to_string_lossy().to_string(), cfg.to_string_lossy().to_string());
        if self.stopped_since(seen) {
            return Err("stopped before it started".into());
        }
        let mut proc = CoreProcess::spawn("mihomo", &bin, &["-d", &h, "-f", &c], &run, &[], sink).map_err(|e| e.to_string())?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Some(msg) = proc.exited() {
            return Err(msg);
        }
        self.commit_start(seen, proc, tokio::spawn(gate::serve(listener, Arc::new(keys))), owner).await?;
        // Now that the new core is up: a refresh downloads outside any tunnel of the old one.
        refresh_geodata_later(cores_dir, source.clone(), self.logs.clone());
        Ok(())
    }

    /// Keep the core a Start made, unless a Stop came in since `seen` (the app hung up and
    /// sent Stop while this was working, and that Stop found no core yet): then it is
    /// ended instead. The check and the stores are under `commit`, which a Stop also holds.
    async fn commit_start(&self, seen: u64, proc: CoreProcess, gate: tokio::task::JoinHandle<()>, owner: Owner) -> Result<(), String> {
        let _commit = self.commit.lock().await;
        if self.stopped_since(seen) {
            gate.abort();
            proc.stop().await;
            return Err("stopped while it was starting".into());
        }
        *self.core.lock().await = Some(proc);
        *self.gate.lock().await = Some(gate);
        *self.owner.lock().await = Some(owner);
        Ok(())
    }
}

/// Held while the routing data is changed or linked into a run folder.
static GEO: Mutex<()> = Mutex::const_new(());

/// When the routing data is older than its source allows, download it again in the
/// background: no lock is held and nothing waits for it, so neither a Start nor a Stop is
/// held up. The new files replace the old ones atomically (a new file, so the run folder's
/// links keep the old data) and Mihomo reads them from the next Start, whose
/// `seed_mihomo_home` links the current files into its folder. One refresh at a time, and
/// after a failed one the next try is an hour later.
fn refresh_geodata_later(cores_dir: PathBuf, source: kova_core::options::GeoSource, logs: Arc<StdMutex<Logs>>) {
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    static BUSY: AtomicBool = AtomicBool::new(false);
    static LAST_TRY: AtomicI64 = AtomicI64::new(0);
    let now = kova_engine::store::now();
    let due = geodata::marker(&cores_dir).is_some_and(|m| m.source == source.id() && now - m.updated_at > geodata::max_age(&source));
    if !due || now - LAST_TRY.load(Ordering::SeqCst) < 3600 || BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    LAST_TRY.store(now, Ordering::SeqCst);
    tokio::spawn(async move {
        // Downloaded outside the lock; installed under it, and only if this is still the
        // source in use (a Start may have switched it meanwhile). Given up after 30 minutes
        // so BUSY can't stay set.
        let refresh = async {
            geodata::download(&cores_dir, &source, None).await?;
            let _geo = GEO.lock().await;
            if geodata::marker(&cores_dir).is_some_and(|m| m.source == source.id()) {
                geodata::install_downloaded(&cores_dir, &source).map(|_| true)
            } else {
                Ok(false)
            }
        };
        let done = tokio::time::timeout(Duration::from_secs(30 * 60), refresh).await;
        BUSY.store(false, Ordering::SeqCst);
        match done {
            Ok(Ok(true)) => push_log(&logs, "Refreshed the routing data for the Kova service; it applies from the next start"),
            Ok(Ok(false)) => push_log(&logs, "The routing data source changed meanwhile; the refresh was dropped"),
            Ok(Err(e)) => push_log(&logs, &format!("routing data refresh failed: {e}")),
            Err(_) => push_log(&logs, "routing data refresh took too long and was given up"),
        }
    });
}

/// Let only SYSTEM and administrators into `dir`, also what is already in it. Mihomo's
/// config there holds the controller secret, and Program Files lets every account read
/// what it holds: with the secret, any of them could load a config of its own into the
/// Mihomo that runs as SYSTEM through the controller (`PUT /configs`), skipping what
/// `sanitize_for_service` takes out.
fn lock_down(dir: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION};
    let sddl: Vec<u16> = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)\0".encode_utf16().collect();
    let path: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: NUL-terminated strings; the descriptor is freed below, after its DACL was used.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let (mut present, mut defaulted, mut dacl) = (0, 0, std::ptr::null_mut::<ACL>());
        let got = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) != 0;
        let err = if got {
            SetNamedSecurityInfoW(path.as_ptr(), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION, std::ptr::null_mut(), std::ptr::null_mut(), dacl, std::ptr::null())
        } else {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(1) as u32
        };
        LocalFree(sd as _);
        if err != 0 {
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
    }
    Ok(())
}

fn push_log(logs: &StdMutex<Logs>, line: &str) {
    let mut l = logs.lock().unwrap();
    l.seq += 1;
    let n = l.seq;
    l.lines.push_back((n, line.to_string()));
    if l.lines.len() > MAX_LOG_LINES {
        l.lines.pop_front();
    }
}

/// A pipe instance only SYSTEM, administrators and interactively logged-on users may open.
fn create_pipe(name: &str, first: bool, installed: bool) -> std::io::Result<NamedPipeServer> {
    let client = if installed { format!("{PIPE_CLIENT_ACCESS:#x}") } else { "GRGW".into() };
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;{client};;;IU)");
    create_pipe_with(name, first, &sddl)
}

fn create_pipe_with(name: &str, first: bool, sddl: &str) -> std::io::Result<NamedPipeServer> {
    let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
    let pipe = unsafe {
        ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true).create_with_security_attributes_raw(name, &mut sa as *mut _ as *mut _)
    };
    unsafe { LocalFree(sd as _) };
    pipe
}

/// The installed service accepts only a verified enrollment. The original text
/// list remains available to private console instances.
const ENROLLMENT: &str = "clients-v2.txt";
const CLIENTS: &str = "clients.txt";

fn enrolled_client(home: &Path, image: &Path) -> bool {
    let enrollment = home.join(ENROLLMENT);
    if protected_path::file(&enrollment).is_err() {
        return false;
    }
    std::fs::read_to_string(enrollment).is_ok_and(|allowed| {
        protected_path::file(image).is_ok_and(|identity| identity == allowed)
    })
}

fn allowed_client(home: &Path, pid: Option<u32>) -> bool {
    let image = pid.and_then(client_image);
    if home == service_home() {
        return image.is_some_and(|image| enrolled_client(home, Path::new(&image)));
    }
    let Ok(list) = std::fs::read_to_string(home.join(CLIENTS)) else { return true };
    image.is_some_and(|image| list.lines().map(str::trim).any(|line| !line.is_empty() && same_path(line, &image.to_string_lossy())))
}

fn same_path(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.trim_start_matches(r"\\?\").replace('/', "\\").to_lowercase();
    plain(a) == plain(b)
}

fn client_pid(pipe: &NamedPipeServer) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    let mut pid = 0u32;
    // SAFETY: a live pipe handle and a u32 to write to.
    (unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle() as HANDLE, &mut pid) } != 0).then_some(pid)
}

/// The full path of the program at the other end of the pipe.
fn client_image(pid: u32) -> Option<OsString> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Threading::{PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
    // SAFETY: plain calls on a process handle closed below; the buffer outlives them.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) != 0;
        CloseHandle(h);
        ok.then(|| OsString::from_wide(&buf[..len as usize]))
    }
}

async fn serve_connection(mut conn: NamedPipeServer, svc: Arc<Service>) {
    let pid = client_pid(&conn);
    let installed = svc.home == service_home();
    if !allowed_client(&svc.home, pid) {
        let message = if installed {
            "The Kova service requires a verified Kova installation. Repair it in Settings, TUN mode."
        } else {
            "Only Kova may use the Kova service"
        };
        let mut out = serde_json::to_string(&Response::err(message)).expect("json");
        out.push('\n');
        let _ = conn.write_all(out.as_bytes()).await;
        svc.log("refused a program that is not Kova");
        return;
    }
    let (r, mut w) = tokio::io::split(&mut conn);
    let mut line = String::new();
    // A client that connects and never writes must not hold a task forever.
    let read = tokio::time::timeout(Duration::from_secs(10), BufReader::new(r.take(MAX_REQUEST)).read_line(&mut line)).await;
    let mut started = false;
    let resp = match read {
        Err(_) | Ok(Ok(0)) | Ok(Err(_)) => return,
        Ok(Ok(_)) => match serde_json::from_str::<Request>(&line) {
            Ok(Request::Start { owner_pid, .. }) if installed && pid != Some(owner_pid) => {
                svc.log("refused a start that named another process as its owner");
                Response::err("The Kova service only watches the app that asks it to start")
            }
            Ok(req) => {
                started = matches!(req, Request::Start { .. });
                svc.handle(req).await
            }
            Err(e) => Response::err(format!("bad request: {e}")),
        },
    };
    let mut out = serde_json::to_string(&resp).expect("json");
    out.push('\n');
    let sent = w.write_all(out.as_bytes()).await.is_ok() && w.flush().await.is_ok();
    // A Start that worked but whose app has gone (it hung up before the answer): nobody
    // will stop that Mihomo, so it is stopped here.
    if started && resp.ok && !sent {
        let _commit = svc.commit.lock().await;
        svc.stop_core(None).await;
    }
}

/// Serve requests on `pipe` until `shutdown` resolves, then stop Mihomo.
pub async fn serve(pipe: String, home: PathBuf, shutdown: impl std::future::Future<Output = ()>) -> std::io::Result<()> {
    let pipe = pipe.as_str();
    let installed = home == service_home();
    std::fs::create_dir_all(&home)?;
    let svc = Arc::new(Service {
        home,
        starting: Mutex::new(()),
        commit: Mutex::new(()),
        stops: Default::default(),
        core: Mutex::new(None),
        owner: Mutex::new(None),
        gate: Mutex::new(None),
        exit: StdMutex::new(None),
        logs: Default::default(),
    });

    // Stop Mihomo when the app that started it goes away.
    let watcher = {
        let svc = svc.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let gone = svc.owner.lock().await.as_ref().is_some_and(Owner::exited);
                if gone {
                    svc.stop_core(Some("Kova closed, so the service stopped Mihomo")).await;
                }
            }
        })
    };

    // Failing to create the very first instance means we can't serve at all. After that,
    // a single bad connection or a transient error must never stop the service.
    let mut server = create_pipe(pipe, true, installed)?;
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            r = server.connect() => {
                let next = next_instance(pipe, installed).await;
                let conn = std::mem::replace(&mut server, next);
                match r {
                    Ok(()) => {
                        tokio::spawn(serve_connection(conn, svc.clone()));
                    }
                    Err(e) => svc.log(&format!("pipe connection failed: {e}")),
                }
            }
            _ = &mut shutdown => break,
        }
    }
    watcher.abort();
    svc.stop_core(None).await;
    Ok(())
}

/// A new pipe instance, retrying until Windows hands one out.
async fn next_instance(pipe: &str, installed: bool) -> NamedPipeServer {
    loop {
        match create_pipe(pipe, false, installed) {
            Ok(p) => return p,
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

// ------------------------------------------------------------------------------ service

define_windows_service!(ffi_service_main, service_main);

pub fn run_as_service() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn service_main(_args: Vec<OsString>) {
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = stop_tx.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(status) = service_control_handler::register(SERVICE_NAME, handler) else { return };
    let set = |state: ServiceState, code: u32| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: if state == ServiceState::Running { ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN } else { ServiceControlAccept::empty() },
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::from_secs(10),
            process_id: None,
        });
    };
    set(ServiceState::Running, 0);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let mut rx = stop_rx;
    let result = runtime.block_on(serve(PIPE_NAME.to_string(), service_home(), async move {
        let _ = rx.wait_for(|stop| *stop).await;
    }));
    set(ServiceState::Stopped, u32::from(result.is_err()));
}

/// Run the pipe server in the foreground (development and tests). Stops on Ctrl+C.
pub fn run_console() -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;
    // Only the console mode may use another folder: it isn't elevated and isn't the
    // installed service.
    let home = std::env::var_os("KOVA_SERVICE_HOME").map(PathBuf::from).unwrap_or_else(service_home);
    runtime
        .block_on(serve(kova_engine::service::pipe_name(), home, async {
            let _ = tokio::signal::ctrl_c().await;
        }))
        .map_err(|e| e.to_string())
}

// ------------------------------------------------------------------------- installation

fn wait_stopped(svc: &windows_service::service::Service) {
    for _ in 0..50 {
        match svc.query_status() {
            Ok(s) if s.current_state == ServiceState::Stopped => return,
            Err(_) => return,
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn unsafe_path(e: std::io::Error) -> Failure {
    Failure(EXIT_UNSAFE_PATH, e.to_string())
}

fn current_installation() -> Result<(PathBuf, String), Failure> {
    let exe = std::env::current_exe().map_err(unsafe_path)?;
    let identity = protected_path::installation(&exe).map_err(unsafe_path)?;
    Ok((exe, identity))
}

/// Copy this executable into the protected service folder, register the service and
/// start it. Needs administrator rights; safe to run again to update.
pub fn install() -> Result<(), Failure> {
    let (me, enrollment) = current_installation()?;
    let home = service_home();
    let parent = home.parent().ok_or_else(|| Failure(EXIT_UNSAFE_PATH, "missing service folder parent".into()))?;
    protected_path::directory(parent).map_err(unsafe_path)?;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE)
        .map_err(|e| Failure(EXIT_NO_ADMIN, format!("administrator rights are needed ({e})")))?;
    match std::fs::create_dir(&home) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Failure(EXIT_COPY, format!("could not create {}: {e}", home.display()))),
    }
    protected_path::tree(&home).map_err(unsafe_path)?;
    let target = home.join("kova-service.exe");
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::START | ServiceAccess::CHANGE_CONFIG;
    let existing = manager.open_service(SERVICE_NAME, access).ok();
    if let Some(svc) = &existing {
        let _ = svc.stop();
        wait_stopped(svc);
    }

    // Revoke legacy enrollments even if an older service executable is restored.
    match std::fs::remove_file(home.join(CLIENTS)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Failure(EXIT_COPY, format!("could not clear the previous enrollment: {e}"))),
    }
    if !same_file(&me, &target) {
        let mut copied = Err(String::new());
        for _ in 0..20 {
            copied = std::fs::copy(&me, &target).map(drop).map_err(|e| format!("could not copy the service: {e}"));
            if copied.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        copied.map_err(|e| Failure(EXIT_COPY, e))?;
    }
    if let Err(e) = protected_path::file(&target) {
        // A registered service starts with Windows: never leave it an executable that
        // others may be able to replace. Without the file it can't start, and setup repairs it.
        let _ = std::fs::remove_file(&target);
        return Err(unsafe_path(e));
    }
    let allowlist = home.join(ENROLLMENT);
    std::fs::write(&allowlist, enrollment).map_err(|e| Failure(EXIT_COPY, format!("could not write {}: {e}", allowlist.display())))?;
    protected_path::file(&allowlist).map_err(unsafe_path)?;
    // Mihomo and the routing data that came with the installer, so TUN works without
    // GitHub, which is blocked in some countries. Only from Kova's own folder under
    // Program Files, which ordinary programs can't change.
    if let Some(bundled) = me.parent().map(|d| d.join("cores")).filter(|d| d.starts_with(program_files())) {
        let cores = home.join("cores");
        let wanted = |n: &str| n == cores::binary_name(CoreKind::Mihomo) || n.ends_with(".dat");
        if let Ok(entries) = std::fs::read_dir(&bundled) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if wanted(&name) && !cores.join(&name).exists() {
                    let _ = std::fs::create_dir_all(&cores);
                    let _ = std::fs::copy(e.path(), cores.join(&name));
                }
            }
        }
    }

    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: target,
        launch_arguments: vec![OsString::from("--service-run")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let svc = match existing {
        Some(svc) => {
            svc.change_config(&info).map_err(|e| Failure(EXIT_REGISTER, e.to_string()))?;
            svc
        }
        None => manager.create_service(&info, access).map_err(|e| Failure(EXIT_REGISTER, e.to_string()))?,
    };
    let _ = svc.set_description("Runs Mihomo with the rights Kova's TUN mode needs.");
    let _ = svc.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(86400)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![ServiceAction { action_type: ServiceActionType::Restart, delay: Duration::from_secs(5) }; 3]),
    });
    firewall(true);
    svc.start(&[] as &[&OsStr]).map_err(|e| Failure(EXIT_START, format!("the service was installed but did not start: {e}")))
}

/// The Windows Firewall rule for the service's Mihomo.
const FIREWALL_RULE: &str = "Kova TUN service";

/// Windows Firewall asks before a program may receive connections, but a service has no
/// window to ask in, so TUN's `system` and `mixed` stacks would never see the traffic
/// they capture. Allow the service's own Mihomo, which ordinary programs can't replace
/// (see [`service_home`]); the rule goes with the service. Not fatal: the `gvisor` stack
/// works without it.
fn firewall(allow: bool) {
    use std::os::windows::process::CommandExt;
    let Ok(system) = system_directory() else { return };
    let netsh = |args: &[String]| {
        let mut c = std::process::Command::new(system.join("netsh.exe"));
        c.current_dir(&system);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        for a in args {
            c.raw_arg(a);
        }
        c.output().map(|o| o.status.success()).unwrap_or(false)
    };
    let name = format!("name=\"{FIREWALL_RULE}\"");
    // Deleting first keeps one rule however often the service is reinstalled.
    netsh(&["advfirewall".into(), "firewall".into(), "delete".into(), "rule".into(), name.clone()]);
    if !allow {
        return;
    }
    let program = format!("program=\"{}\"", service_home().join("cores").join(cores::binary_name(CoreKind::Mihomo)).display());
    let added = netsh(&["advfirewall", "firewall", "add", "rule", &name, "dir=in", "action=allow", &program, "enable=yes", "profile=any"].map(String::from));
    if !added {
        eprintln!("could not add the Windows Firewall rule for TUN; the gvisor stack works without it");
    }
}

/// Stop and remove the service and its folder. Needs administrator rights.
pub fn uninstall() -> Result<(), Failure> {
    use windows_sys::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;

    current_installation()?;
    let home = service_home();
    let parent = home.parent().ok_or_else(|| Failure(EXIT_UNSAFE_PATH, "missing service folder parent".into()))?;
    protected_path::directory(parent).map_err(unsafe_path)?;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).map_err(|e| Failure(EXIT_NO_ADMIN, e.to_string()))?;
    match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE) {
        Ok(svc) => {
            let _ = svc.stop();
            wait_stopped(&svc);
            svc.delete().map_err(|e| Failure(EXIT_REMOVE, format!("could not remove the service: {e}")))?;
        }
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => {}
        Err(e) => return Err(Failure(EXIT_REMOVE, format!("could not open the service: {e}"))),
    }
    firewall(false);
    let mut attempts = 20;
    loop {
        match std::fs::remove_dir_all(&home) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if attempts == 1 => return Err(Failure(EXIT_REMOVE, format!("could not remove {}: {e}", home.display()))),
            Err(_) => {
                attempts -= 1;
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// Where the installer registered Kova.
fn registered_install_folder() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (key, value) = (wide(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Kova"), wide("InstallLocation"));
    // A path of up to 260 characters in quotes, and its terminator.
    let mut buf = [0u16; 263];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: the names are NUL-terminated and `size` is the buffer's length in bytes.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size)
    };
    if status != 0 {
        return None;
    }
    let text = String::from_utf16_lossy(buf.get(..size as usize / 2)?);
    Some(text.trim_end_matches('\0').trim_matches('"').into())
}

/// Whether this Kova is the installed one and the installer would refuse to upgrade its
/// folder (ordinary users may be able to change it). Only a definite refusal counts: a
/// development build or a copy elsewhere is not refused, and when something can't be
/// read the installer decides.
pub fn install_folder_refused() -> bool {
    let (Ok(exe), Some(registered)) = (std::env::current_exe(), registered_install_folder()) else { return false };
    exe.parent().is_some_and(|dir| same_file(dir, &registered)) && protected_path::installation(&exe).is_err_and(|e| e.raw_os_error().is_none())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// `Some(running)` if the service is installed, `None` if not. Works without admin rights.
pub fn query() -> Option<bool> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).ok()?;
    let svc = manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS).ok()?;
    Some(svc.query_status().ok()?.current_state == ServiceState::Running)
}

fn system_directory() -> std::io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut buf = [0; 261];
    // SAFETY: the buffer is writable for the specified number of UTF-16 units.
    let count = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if count == 0 {
        return Err(std::io::Error::last_os_error());
    }
    if count >= buf.len() {
        return Err(std::io::Error::other("the Windows system directory path is too long"));
    }
    Ok(PathBuf::from(OsString::from_wide(&buf[..count])))
}

/// Run this executable with `arg` as administrator (shows the UAC prompt) and wait for
/// it. `Ok(exit code)`, or an error if the user declined.
pub fn run_elevated(arg: &str) -> Result<i32, String> {
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let wide = |s: &OsStr| -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain(std::iter::once(0)).collect()
    };
    if !matches!(arg, "--service-install" | "--service-uninstall") {
        return Err("Unsupported Kova service setup command".into());
    }
    let (exe, _) = current_installation().map_err(|Failure(code, _)| crate::describe_exit(code))?;
    let directory = wide(system_directory().map_err(|e| e.to_string())?.as_os_str());
    let (verb, file, params) = (wide(OsStr::new("runas")), wide(exe.as_os_str()), wide(OsStr::new(arg)));
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.lpDirectory = directory.as_ptr();
    info.nShow = SW_HIDE;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(1223) { "The administrator prompt was declined".into() } else { e.to_string() });
    }
    let mut code = 1u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    Ok(code as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::windows::named_pipe::ClientOptions;

    /// A pipe with this test as the client, and the service's view of it.
    async fn connected(name: &str) -> (NamedPipeServer, tokio::net::windows::named_pipe::NamedPipeClient) {
        let server = create_pipe(name, true, false).unwrap();
        let client = ClientOptions::new().open(name).unwrap();
        server.connect().await.unwrap();
        (server, client)
    }

    fn service(home: &Path) -> Service {
        Service {
            home: home.to_path_buf(),
            starting: Mutex::new(()),
            commit: Mutex::new(()),
            stops: Default::default(),
            core: Mutex::new(None),
            owner: Mutex::new(None),
            gate: Mutex::new(None),
            exit: StdMutex::new(None),
            logs: Default::default(),
        }
    }

    /// A harmless program that keeps running until it is ended.
    fn idle_core(dir: &Path) -> CoreProcess {
        let ping = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32").join("PING.EXE");
        let sink: kova_engine::process::LineSink = Arc::new(|_, _| {});
        CoreProcess::spawn("mihomo", &ping, &["-n", "60", "127.0.0.1"], dir, &[], sink).unwrap()
    }

    /// The step where a Start keeps what it made: a Stop that came in after the Start
    /// read the counter ends the new core instead, and one that didn't leaves it kept.
    #[tokio::test]
    async fn a_start_that_a_stop_overtook_is_ended_not_kept() {
        let home = tempfile::tempdir().unwrap();
        let svc = service(home.path());
        let owner = || Owner::open(std::process::id()).unwrap();

        let seen = svc.stops.load(std::sync::atomic::Ordering::SeqCst);
        assert!(svc.handle(Request::Stop).await.ok);
        let err = svc.commit_start(seen, idle_core(home.path()), tokio::spawn(async {}), owner()).await.unwrap_err();
        assert!(err.contains("stopped"), "{err}");
        assert!(svc.core.lock().await.is_none() && svc.owner.lock().await.is_none() && svc.gate.lock().await.is_none());

        // A Start that read the counter after that Stop is kept.
        let seen = svc.stops.load(std::sync::atomic::Ordering::SeqCst);
        svc.commit_start(seen, idle_core(home.path()), tokio::spawn(async {}), owner()).await.unwrap();
        assert!(svc.core.lock().await.is_some() && svc.owner.lock().await.is_some());
        svc.stop_core(None).await;
        assert!(svc.core.lock().await.is_none());
    }

    #[tokio::test]
    async fn only_the_kova_that_installed_the_service_may_use_it() {
        let home = tempfile::tempdir().unwrap();
        let name = format!(r"\\.\pipe\kova-client-test-{}", std::process::id());
        let (server, _client) = connected(&name).await;
        let me = std::env::current_exe().unwrap();
        let pid = client_pid(&server);
        assert_eq!(pid, Some(std::process::id()));
        assert!(allowed_client(home.path(), pid), "a console run in its own folder, without a list");

        std::fs::write(home.path().join(CLIENTS), format!("{}\n", me.display().to_string().to_uppercase())).unwrap();
        assert!(allowed_client(home.path(), pid), "the listed program, whatever the case of its path");

        std::fs::write(home.path().join(CLIENTS), r"C:\Program Files\Kova\kova.exe").unwrap();
        assert!(!allowed_client(home.path(), pid), "any other program is refused");
    }

    #[test]
    fn service_prepares_each_provider_once() {
        let name = gen_mihomo::provider_file("Example");
        let list = "proxies: [{name: Example, type: socks5, server: example.org, port: 1080}]";
        let files = [(name.clone(), list.into())];
        let prepared = prepare_provider_files(&files).unwrap();
        assert_eq!(prepared[0].0, name);
        assert!(gen_mihomo::provider_has_servers(&prepared[0].1));
        assert!(prepare_provider_files(&[files[0].clone(), files[0].clone()]).is_err());
    }

    #[test]
    fn the_installed_service_requires_a_verified_enrollment() {
        let home = tempfile::tempdir().unwrap();
        let image = std::env::current_exe().unwrap();
        std::fs::write(home.path().join(CLIENTS), image.to_string_lossy().as_bytes()).unwrap();
        assert!(!enrolled_client(home.path(), &image));
    }

    #[tokio::test]
    async fn the_restricted_pipe_supports_client_io() {
        let name = format!(r"\\.\pipe\kova-limited-client-{}", std::process::id());
        let sddl = format!("D:P(A;;GA;;;SY)(A;;{PIPE_CLIENT_ACCESS:#x};;;WD)");
        let mut server = create_pipe_with(&name, true, &sddl).unwrap();
        let mut client = kova_engine::service::open_pipe(&name).unwrap();
        server.connect().await.unwrap();
        client.write_all(b"hello").await.unwrap();
        let mut message = [0; 5];
        server.read_exact(&mut message).await.unwrap();
        assert_eq!(&message, b"hello");
        server.write_all(b"world").await.unwrap();
        client.read_exact(&mut message).await.unwrap();
        assert_eq!(&message, b"world");
    }

    /// Mihomo's folder and what is already in it end up open to SYSTEM and administrators
    /// only, not to every account as Program Files leaves them.
    #[test]
    fn mihomos_folder_is_closed_to_other_accounts() {
        let home = tempfile::tempdir().unwrap();
        let run = home.path().join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(run.join("config.yaml"), "secret: x").unwrap();
        lock_down(&run).unwrap();
        let acl = |p: &Path| String::from_utf8_lossy(&std::process::Command::new("icacls").arg(p).output().unwrap().stdout).to_string();
        for p in [run.clone(), run.join("config.yaml")] {
            let text = acl(&p);
            assert!(text.contains(r"NT AUTHORITY\SYSTEM") && text.contains(r"BUILTIN\Administrators"), "{text}");
            let me = format!(r"\{}:", std::env::var("USERNAME").unwrap());
            assert!(!text.contains("Users:") && !text.contains("Everyone:") && !text.contains(&me), "{text}");
        }
        // Give it back to this account so the folder can be removed.
        let _ = std::process::Command::new("icacls").arg(&run).args(["/reset", "/T", "/Q"]).output();
    }
}
