use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use kova_core::{CoreKind, gen_mihomo};
use kova_core::gen_mihomo::Controller;
use kova_engine::process::CoreProcess;
use kova_engine::service::{PIPE_CLIENT_ACCESS, PIPE_NAME, PROTOCOL_VERSION, Request, Response};
use kova_engine::{cores, geodata};

use crate::{EXIT_ALWAYS_ON, EXIT_COPY, EXIT_NO_ADMIN, EXIT_REGISTER, EXIT_REMOVE, EXIT_START, EXIT_UNSAFE_PATH, Failure, access, gate, protected_path};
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

pub use kova_engine::service::SERVICE_NAME;
const DISPLAY_NAME: &str = "Kova TUN service";
const MIHOMO_SHA256: &str = env!("KOVA_BUNDLED_MIHOMO_SHA256");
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

/// The installed copy of Kova that Windows runs as the service.
pub fn installed_binary() -> PathBuf {
    service_home().join("kova-service.exe")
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
    /// Run by Windows as the installed service, with system rights (see `service_main`);
    /// not a console run for development or tests.
    installed: bool,
    core_trust: crate::bundled::CoreTrust,
    /// Start, Reload and InstallCore requests are handled one at a time.
    starting: Mutex<()>,
    /// Held while a Start stores the core it made, by whoever ends the running core (a
    /// Stop, the owner watcher, Status), and by a Reload from its check that Mihomo runs
    /// until Mihomo has answered: nothing ends it, and frees its port, under a Reload.
    commit: Mutex<()>,
    /// Counts Stop requests, before they wait for `commit`. A Start that began before one
    /// gives up instead of storing the core it made: its app disconnected (hung up) while
    /// it was still working. A Reload under way gives up at once.
    stops: tokio::sync::watch::Sender<u64>,
    core: Mutex<Option<CoreProcess>>,
    owner: Mutex<Option<Owner>>,
    /// What a Reload needs to know of the running core.
    session: Mutex<Option<Session>>,
    /// The gate in front of Mihomo's controller (see [`crate::gate`]), while it runs.
    gate: Mutex<Option<tokio::task::JoinHandle<()>>>,
    exit: StdMutex<Option<String>>,
    logs: Arc<StdMutex<Logs>>,
    /// Connections being served.
    requests: AtomicUsize,
}

/// How long a service that starts on demand waits with nothing to do before it stops.
const IDLE_STOP: Duration = Duration::from_secs(5 * 60);
/// How often that is looked at.
const IDLE_LOOK: Duration = Duration::from_secs(5);

/// What the service has on its hands.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Work {
    /// Connections being served.
    requests: usize,
    /// A Start, a Reload, a Stop or the owner watcher is in the middle of its work.
    changing: bool,
    /// There is a core: of a connection, or kept for direct connections after one.
    core: bool,
    /// An app's exit is being watched for.
    owner: bool,
    /// Routing data is being downloaded.
    refreshing: bool,
}

/// Since when there has been nothing to do.
struct IdleClock {
    since: Instant,
    after: Duration,
}

impl IdleClock {
    /// Whether there has been nothing to do for long enough, given what there is `now`.
    fn due(&mut self, work: Work, now: Instant) -> bool {
        if work != Work::default() {
            self.since = now;
        }
        now.saturating_duration_since(self.since) >= self.after
    }
}

/// When a service that starts on demand stops itself.
struct Idle {
    after: Duration,
    look: Duration,
    /// Asked once there has been nothing to do for `after`: whether to stop now. The
    /// installed service says here that it is stopping, before its pipe closes.
    leave: Box<dyn FnMut() -> bool + Send>,
}

/// What a Start fixed for the core it made, and a Reload must keep.
#[derive(Clone)]
struct Session {
    /// The app that started it: only it may change the config.
    owner_pid: u32,
    /// The controller Kova asked for, which the gate answers on with Kova's secret.
    asked: Controller,
    /// Where Mihomo's controller really listens, and its secret.
    inner_port: u16,
    inner_secret: String,
    /// The routing data source of the Start, whose files the run folder links.
    source: kova_core::options::GeoSource,
}

/// What every config from the app goes through before the service's Mihomo gets it, at a
/// Start and at a Reload alike: sanitised, given the service's own routing data address,
/// then moved onto the service's own controller port and secret. Also returns the
/// controller the app asked for.
fn prepare(config: &str, source: &kova_core::options::GeoSource, inner_port: u16, inner_secret: &str) -> Result<(String, Controller), String> {
    let config = gen_mihomo::sanitize_for_service(config).and_then(|c| gen_mihomo::set_geox_url(&c, source)).map_err(|e| e.to_string())?;
    gen_mihomo::move_controller(&config, inner_port, inner_secret).map_err(|e| e.to_string())
}

/// Write the providers' lists (as [`prepare_provider_files`] returns them) and the config
/// into Mihomo's folder.
fn write_run_files(run: &Path, config: &str, files: &[(&str, String)]) -> Result<(), String> {
    if !files.is_empty() {
        std::fs::create_dir_all(run.join("providers")).map_err(|e| e.to_string())?;
    }
    for (name, text) in files {
        std::fs::write(run.join(name), text).map_err(|e| format!("could not keep a provider's servers: {e}"))?;
    }
    std::fs::write(run.join("config.yaml"), config).map_err(|e| e.to_string())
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

    /// Looked at without waiting: a lock someone holds counts as work.
    fn work(&self) -> Work {
        Work {
            requests: self.requests.load(Ordering::SeqCst),
            changing: self.starting.try_lock().is_err() || self.commit.try_lock().is_err(),
            core: self.core.try_lock().map_or(true, |c| c.is_some()),
            owner: self.owner.try_lock().map_or(true, |o| o.is_some()),
            refreshing: REFRESHING.load(Ordering::SeqCst),
        }
    }

    fn stop_count(&self) -> u64 {
        *self.stops.borrow()
    }

    /// A Stop came in since `seen` was read.
    fn stopped_since(&self, seen: u64) -> bool {
        self.stop_count() != seen
    }

    /// A Stop: whatever is under way gives up, and the running core ends.
    async fn stop_all(&self) {
        self.stops.send_modify(|n| *n += 1);
        let _commit = self.commit.lock().await;
        self.stop_core(None).await;
    }

    /// The app that started Mihomo is gone: so is Mihomo.
    async fn stop_if_orphaned(&self) {
        let orphaned = async || self.owner.lock().await.as_ref().is_some_and(Owner::exited);
        if !orphaned().await {
            return;
        }
        let _commit = self.commit.lock().await;
        // Another Start may have taken over while this waited.
        if orphaned().await {
            self.stop_core(Some("Kova closed, so the service stopped Mihomo")).await;
        }
    }

    /// Let go of a core that ended on its own, keeping why.
    async fn reap(&self) {
        if !self.core.lock().await.as_mut().is_some_and(|c| c.exited().is_some()) {
            return;
        }
        let _commit = self.commit.lock().await;
        let mut core = self.core.lock().await;
        // Looked at again: another core may be there by now.
        if let Some(msg) = core.as_mut().and_then(|c| c.exited()) {
            core.take();
            // Nothing is left for the owner's exit to stop.
            *self.owner.lock().await = None;
            *self.session.lock().await = None;
            self.close_gate().await;
            *self.exit.lock().unwrap() = Some(msg);
        }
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
        *self.session.lock().await = None;
        self.close_gate().await;
        if let Some(c) = self.core.lock().await.take() {
            c.stop().await;
            if let Some(r) = reason {
                self.log(r);
                *self.exit.lock().unwrap() = Some(r.to_string());
            }
        }
    }

    /// Called under the start lock. Only the service's own pinned download
    /// can repair a missing or mismatched core at runtime.
    async fn ensure_core(&self, force: bool) -> Result<Option<String>, String> {
        let dir = self.cores_dir();
        let bin = cores::binary_path(&dir, CoreKind::Mihomo);
        self.core_trust.ensure(&bin, force, async {
            self.log("Downloading Mihomo for the Kova service…");
            cores::install_pinned_with(&dir, CoreKind::Mihomo, kova_engine::fetch::BigLimits::QUICK).await.map_err(|e| e.to_string())
        }).await
    }

    async fn handle(&self, req: Request) -> Response {
        match req {
            Request::Hello => Response {
                version: Some(env!("CARGO_PKG_VERSION").into()),
                protocol: Some(PROTOCOL_VERSION),
                core_version: {
                    let dir = self.cores_dir();
                    let bin = cores::binary_path(&dir, CoreKind::Mihomo);
                    if self.core_trust.verify(&bin).await.is_ok() {
                        cores::installed_version(&dir, CoreKind::Mihomo)
                    } else {
                        None
                    }
                },
                // Hashed on first use, off the async threads (it reads the whole exe).
                exe_sha256: tokio::task::spawn_blocking(kova_engine::service::own_exe_sha256).await.ok().flatten(),
                ..Response::ok()
            },
            // The version Kova's builds ship and were tested with, never whatever is
            // newest: this Mihomo runs with system rights.
            Request::InstallCore => {
                let _one_at_a_time = self.starting.lock().await;
                match self.ensure_core(true).await {
                    Ok(core_version) => Response { core_version, ..Response::ok() },
                    Err(e) => Response::err(e),
                }
            }
            Request::Start { config, geodata: source, owner_pid, files } => match self.start_one(&config, &source, owner_pid, &files).await {
                Ok(()) => Response { running: true, ..Response::ok() },
                Err(e) => Response::err(e),
            },
            Request::Reload { config, owner_pid, files } => match self.reload(&config, owner_pid, &files).await {
                Ok(()) => Response { running: true, ..Response::ok() },
                Err(e) => Response::err(e),
            },
            Request::Stop => {
                self.stop_all().await;
                Response::ok()
            }
            Request::Status => {
                self.reap().await;
                let running = self.core.lock().await.is_some();
                let log_seq = self.logs.lock().unwrap().seq;
                Response { running, exit: self.exit.lock().unwrap().clone(), log_seq, ..Response::ok() }
            }
            Request::Logs { since } => {
                let logs = self.logs.lock().unwrap();
                Response { lines: logs.lines.iter().filter(|(n, _)| *n > since).take(500).cloned().collect(), log_seq: logs.seq, ..Response::ok() }
            }
        }
    }

    async fn start_one(&self, config: &str, source: &kova_core::options::GeoSource, owner_pid: u32, files: &[(String, String)]) -> Result<(), String> {
        let mut stops = self.stops.subscribe();
        let seen = *stops.borrow_and_update();
        let _one_at_a_time = tokio::select! {
            biased;
            _ = stops.changed() => return Err("stopped while it was starting".into()),
            lock = self.starting.lock() => lock,
        };
        self.start(config, source, owner_pid, files, seen).await
    }

    /// Load a new config into the running Mihomo: the same checks and changes as a
    /// Start's, the same controller port and secret (so the gate stays as it is), and
    /// the same folder. The routing data stays as the Start linked it.
    async fn reload(&self, config: &str, owner_pid: u32, files: &[(String, String)]) -> Result<(), String> {
        // A Stop from here on ends this Reload.
        let mut stops = self.stops.subscribe();
        let seen = *stops.borrow_and_update();
        // Not alongside a Start, which changes the folder and the core.
        let _one_at_a_time = self.starting.lock().await;
        let files = prepare_provider_files(files)?;
        // Held to the end: a port Mihomo frees is any program's, and what is sent there
        // carries the servers' keys and the controller's secret.
        let _commit = self.commit.lock().await;
        let session = self.session.lock().await.clone().ok_or("Mihomo is not running")?;
        if session.owner_pid != owner_pid {
            return Err("only the app that started Mihomo may change its config".into());
        }
        let (config, asked) = prepare(config, &session.source, session.inner_port, &session.inner_secret)?;
        if asked != session.asked {
            return Err("the config asks for another controller; start Mihomo again".into());
        }
        let api = kova_engine::mihomo_api::Mihomo::new(session.inner_port, &session.inner_secret);
        let run = self.run_dir();
        if self.installed {
            lock_down(&run).map_err(|e| format!("could not protect Mihomo's folder: {e}"))?;
        }
        // What the files this Reload writes hold now (`None`: not there), put back if it
        // fails: the core goes on with the old config, which reads them.
        let before = files
            .iter()
            .map(|(name, _)| run.join(name))
            .chain([run.join("config.yaml")])
            .map(|file| match std::fs::read(&file) {
                Ok(was) => Ok((file, Some(was))),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((file, None)),
                Err(e) => Err(format!("could not read {}: {e}", file.display())),
            })
            .collect::<Result<Vec<_>, String>>()?;
        let loaded = async {
            write_run_files(&run, &config, &files)?;
            // A Mihomo that has exited leaves its port to whoever takes it: the config
            // goes only to a running one.
            let running = self.core.lock().await.as_mut().is_some_and(|c| c.exited().is_none());
            if self.stopped_since(seen) || !running {
                return Err("Mihomo is not running".to_string());
            }
            tokio::select! {
                done = api.reload(&config) => done.map_err(|e| e.to_string()),
                // The Stop waits for `commit`, and ends Mihomo once it has it.
                _ = stops.changed() => Err("Mihomo is not running".to_string()),
            }
        }
        .await;
        if let Err(e) = loaded {
            for (file, was) in before {
                let put_back = match was {
                    Some(was) => std::fs::write(&file, was),
                    None => std::fs::remove_file(&file),
                };
                if let Err(err) = put_back
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    self.log(&format!("could not put back {}: {err}", file.display()));
                }
            }
            return Err(e);
        }
        // Lists the new config doesn't read are of no use now.
        let kept: HashSet<&str> = files.iter().map(|(name, _)| *name).collect();
        for entry in std::fs::read_dir(run.join("providers")).into_iter().flatten().flatten() {
            let name = format!("providers/{}", entry.file_name().to_string_lossy());
            if !kept.contains(name.as_str()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    async fn start(&self, config: &str, source: &kova_core::options::GeoSource, owner_pid: u32, files: &[(String, String)], seen: u64) -> Result<(), String> {
        // Checked and sanitised before anything is touched.
        let files = prepare_provider_files(files)?;
        // Mihomo's controller gets a port and a secret of the service's own; Kova's are
        // answered by the gate, which passes on only what Kova needs (see `gate`).
        let inner_secret = kova_engine::service::random_secret();
        // Two free ports, held together so they differ: Kova freed the port it chose
        // a moment ago, and Windows may hand that very one out here.
        let free = || std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| Ok((l.local_addr()?.port(), l))).map_err(|e| format!("no free port for Mihomo's controller: {e}"));
        let ((first, held), (second, also_held)) = (free()?, free()?);
        let moved = |port| prepare(config, source, port, &inner_secret);
        let (inner_port, (config, asked)) = match moved(first)? {
            (_, asked) if asked.port == first => (second, moved(second)?),
            done => (first, done),
        };
        drop((held, also_held));
        let owner = Owner::open(owner_pid).ok_or("the requesting app is not running")?;
        let cores_dir = self.cores_dir();
        let bin = cores::binary_path(&cores_dir, CoreKind::Mihomo);
        if let Some(tag) = self.ensure_core(false).await? {
            self.log(&format!("Mihomo {tag} installed"));
        }
        // Routing data: our own verified copy of the app's chosen source. Downloaded here
        // only when missing or when the source changed (see `ready_data`), so connecting is
        // never held up by a refresh. Mihomo never updates it itself (its files are links to
        // this copy), so an old copy is refreshed in the background: see
        // `refresh_geodata_later`.
        // The lock keeps a refresh from installing another copy until this run has linked
        // its files (see `refresh_geodata_later`).
        // Compare with the original count, including a Stop before we subscribed.
        // Dropping the wait cancels only this start's transfer. The verified pair
        // is installed synchronously after both downloads have finished.
        let mut stops = self.stops.subscribe();
        let (geo, ready) = tokio::select! {
            biased;
            _ = stops.wait_for(|count| *count != seen) => return Err("stopped while it was starting".into()),
            result = async {
                let geo = GEO.lock().await;
                let ready = crate::bundled::ready_data(&cores_dir, source, Duration::from_secs(20)).await;
                (geo, ready)
            } => result,
        };
        if self.stopped_since(seen) {
            return Err("stopped while it was starting".into());
        }
        match ready {
            Ok(true) => self.log("Downloaded routing data for the Kova service"),
            Ok(false) => {}
            // Not fatal: Mihomo can still fetch its own copy from geox-url.
            Err(e) => self.log(&format!("routing data download failed: {e}")),
        }

        self.stop_core(None).await;
        *self.exit.lock().unwrap() = None;
        let run = self.run_dir();
        std::fs::create_dir_all(&run).map_err(|e| e.to_string())?;
        // The installed service's folder; a console run's keeps its own rights.
        if self.installed {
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
        write_run_files(&run, &config, &files)?;
        let cfg = run.join("config.yaml");
        // Before Mihomo starts: if the port Kova chose can't be had, nothing runs.
        let listener = gate::bind(asked.port).await.map_err(|e| format!("could not open the controller port {}: {e}", asked.port))?;
        let session = Session { owner_pid, asked: asked.clone(), inner_port, inner_secret: inner_secret.clone(), source: source.clone() };
        let keys = gate::Keys { client_secret: asked.secret, upstream_port: inner_port, upstream_secret: inner_secret };
        let logs = self.logs.clone();
        let sink: kova_engine::process::LineSink = Arc::new(move |_core: &str, line: &str| push_log(&logs, line));
        let (h, c) = (run.to_string_lossy().to_string(), cfg.to_string_lossy().to_string());
        // A routing data download may have taken a while since the repair check.
        self.core_trust.verify(&bin).await?;
        if self.stopped_since(seen) {
            return Err("stopped before it started".into());
        }
        let mut proc = CoreProcess::spawn("mihomo", &bin, &["-d", &h, "-f", &c], &run, &[], sink).map_err(|e| e.to_string())?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Some(msg) = proc.exited() {
            // Perhaps for want of a list: the next start should find it.
            refresh_geodata_later(cores_dir, source.clone(), self.logs.clone());
            return Err(msg);
        }
        self.commit_start(seen, proc, tokio::spawn(gate::serve(listener, Arc::new(keys))), owner, session).await?;
        // Now that the new core is up: a refresh downloads outside any tunnel of the old one.
        refresh_geodata_later(cores_dir, source.clone(), self.logs.clone());
        Ok(())
    }

    /// Keep the core a Start made, unless a Stop came in since `seen` (the app hung up and
    /// sent Stop while this was working, and that Stop found no core yet): then it is
    /// ended instead. The check and the stores are under `commit`, which a Stop also
    /// takes, after counting itself.
    async fn commit_start(&self, seen: u64, proc: CoreProcess, gate: tokio::task::JoinHandle<()>, owner: Owner, session: Session) -> Result<(), String> {
        let _commit = self.commit.lock().await;
        if self.stopped_since(seen) {
            gate.abort();
            proc.stop().await;
            return Err("stopped while it was starting".into());
        }
        *self.core.lock().await = Some(proc);
        *self.gate.lock().await = Some(gate);
        *self.owner.lock().await = Some(owner);
        *self.session.lock().await = Some(session);
        Ok(())
    }
}

/// Held while the routing data is changed or linked into a run folder.
static GEO: Mutex<()> = Mutex::const_new(());

/// A background refresh of the routing data is under way.
static REFRESHING: AtomicBool = AtomicBool::new(false);

/// When the routing data is older than its source allows, or not from it, download it in
/// the background: the active copy isn't locked meanwhile, so neither a Start that can use
/// it nor a Stop is held up. The new files replace the old ones atomically (a new file, so
/// the run folder's links keep the old data) and Mihomo reads them from the next Start,
/// whose `seed_mihomo_home` links the current files into its folder. One refresh at a time,
/// and after a failed one the next try is an hour later.
fn refresh_geodata_later(cores_dir: PathBuf, source: kova_core::options::GeoSource, logs: Arc<StdMutex<Logs>>) {
    use std::sync::atomic::AtomicI64;
    static LAST_TRY: AtomicI64 = AtomicI64::new(0);
    let now = kova_engine::store::now();
    let active = geodata::marker(&cores_dir);
    let due = crate::bundled::refresh_due(active.as_ref(), &source, now);
    if !due || now - LAST_TRY.load(Ordering::SeqCst) < 3600 || REFRESHING.swap(true, Ordering::SeqCst) {
        return;
    }
    LAST_TRY.store(now, Ordering::SeqCst);
    tokio::spawn(async move {
        // Downloaded outside the lock; installed under it, and only over the copy it was
        // meant to replace (a Start may have switched the source meanwhile). Given up after
        // 30 minutes so REFRESHING can't stay set.
        let replaces = active.map(|m| m.source);
        let refresh = async {
            let one = crate::bundled::DOWNLOAD.lock().await;
            geodata::download(&cores_dir, &source, None).await?;
            drop(one);
            let _geo = GEO.lock().await;
            if geodata::marker(&cores_dir).map(|m| m.source) == replaces {
                geodata::install_downloaded(&cores_dir, &source).map(|_| true)
            } else {
                Ok(false)
            }
        };
        let done = tokio::time::timeout(Duration::from_secs(30 * 60), refresh).await;
        REFRESHING.store(false, Ordering::SeqCst);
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

/// The pipe's access list: SYSTEM and administrators, and interactively logged-on users
/// to talk to it. The installed service's users may not add instances of the pipe
/// (`GENERIC_WRITE` includes that right): another signed-in account could answer in the
/// service's place with one, and be sent the config with the servers' keys in it. A
/// console run is that user's own, which must make its further instances itself.
fn pipe_access(installed: bool) -> String {
    let users = if installed { format!("{:#x}", PIPE_CLIENT_ACCESS) } else { "GRGW".into() };
    format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;{users};;;IU)")
}

/// A pipe instance only SYSTEM, administrators and interactively logged-on users may open.
fn create_pipe(name: &str, first: bool, installed: bool) -> std::io::Result<NamedPipeServer> {
    create_pipe_with(name, first, &pipe_access(installed))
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

/// The process at the other end of `pipe`, as Windows knows it (not as it says).
fn client_pid(pipe: &NamedPipeServer) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;
    let mut pid = 0u32;
    // SAFETY: a live pipe handle and a u32 to write to.
    let ok = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle() as HANDLE, &mut pid) } != 0;
    ok.then_some(pid)
}

/// Whether a Start from the process `client` may name `owner_pid` as the process whose
/// exit stops Mihomo. Every Kova names itself; naming another could keep Mihomo running
/// after the app that asked for it is gone. Only the installed service holds callers to
/// this: a console run takes their word (the tests name a short-lived process).
fn may_own(owner_pid: u32, client: Option<u32>, installed: bool) -> bool {
    !installed || client == Some(owner_pid)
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
    if !allowed_client(&svc.home, pid) {
        let message = if svc.installed {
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
            Ok(Request::Start { owner_pid, .. }) if !may_own(owner_pid, pid, svc.installed) => {
                svc.log("refused a start that named another process as its owner");
                Response::err("The Kova service only watches the app that asks it to start")
            }
            // `reload` also holds the owner named here to the one the running core has.
            Ok(Request::Reload { owner_pid, .. }) if !may_own(owner_pid, pid, svc.installed) => {
                svc.log("refused a reload that named another process as its owner");
                Response::err("The Kova service only takes a new config from the app that started Mihomo")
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

/// Serve requests on `pipe` until `shutdown` resolves, then stop Mihomo. For a console
/// run and tests; the installed service starts in `service_main`.
pub async fn serve(pipe: String, home: PathBuf, shutdown: impl std::future::Future<Output = ()>) -> std::io::Result<()> {
    serve_as(pipe, home, None, shutdown).await
}

async fn serve_as(pipe: String, home: PathBuf, idle: Option<Idle>, shutdown: impl std::future::Future<Output = ()>) -> std::io::Result<()> {
    // Only the installed service's own folder gets its rules: enrolled callers, who may
    // not add pipe instances or name another process, and a locked run folder.
    let installed = home == service_home();
    std::fs::create_dir_all(&home)?;
    let svc = Arc::new(Service {
        home,
        installed,
        core_trust: crate::bundled::CoreTrust::new(MIHOMO_SHA256, installed),
        starting: Mutex::new(()),
        commit: Mutex::new(()),
        stops: Default::default(),
        core: Mutex::new(None),
        owner: Mutex::new(None),
        session: Mutex::new(None),
        gate: Mutex::new(None),
        exit: StdMutex::new(None),
        logs: Default::default(),
        requests: Default::default(),
    });
    serve_on(svc, &pipe, idle, shutdown).await
}

/// Serve requests until `shutdown` resolves or, with `idle`, until there has been nothing
/// to do for a while.
async fn serve_on(svc: Arc<Service>, pipe: &str, mut idle: Option<Idle>, shutdown: impl std::future::Future<Output = ()>) -> std::io::Result<()> {
    // Stop Mihomo when the app that started it goes away.
    let watcher = {
        let svc = svc.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                svc.stop_if_orphaned().await;
            }
        })
    };

    // Failing to create the very first instance means we can't serve at all. After that,
    // a single bad connection or a transient error must never stop the service.
    let mut server = create_pipe(pipe, true, svc.installed)?;
    tokio::pin!(shutdown);
    let mut clock = IdleClock { since: Instant::now(), after: idle.as_ref().map_or(Duration::MAX, |i| i.after) };
    let mut look = tokio::time::interval(idle.as_ref().map_or(IDLE_LOOK, |i| i.look));
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        // In this order, so a caller that has arrived is served before it is decided that
        // there is nothing to do.
        tokio::select! {
            biased;
            _ = &mut shutdown => break,
            r = server.connect() => {
                clock.since = Instant::now();
                let next = next_instance(pipe, svc.installed).await;
                let conn = std::mem::replace(&mut server, next);
                match r {
                    Ok(()) => {
                        let svc = svc.clone();
                        // Counted here, where idleness is decided, not in the task.
                        svc.requests.fetch_add(1, Ordering::SeqCst);
                        tokio::spawn(async move {
                            serve_connection(conn, svc.clone()).await;
                            svc.requests.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    Err(e) => svc.log(&format!("pipe connection failed: {e}")),
                }
            }
            _ = look.tick(), if idle.is_some() => {
                let now = Instant::now();
                if clock.due(svc.work(), now) {
                    if idle.as_mut().is_some_and(|i| (i.leave)()) {
                        break;
                    }
                    // Not to be stopped: asked again after another quiet while.
                    clock.since = now;
                }
            }
        }
    }
    // Closed first: a caller that came too late gets no answer, and starts the service again.
    drop(server);
    watcher.abort();
    svc.stop_all().await;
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

/// Whether Windows starts the installed service on demand. Only then does it stop itself:
/// one set to start with Windows could not be started again by the app.
fn starts_on_demand() -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|m| m.open_service(SERVICE_NAME, ServiceAccess::QUERY_CONFIG))
        .and_then(|s| s.query_config())
        .is_ok_and(|c| c.start_type == ServiceStartType::OnDemand)
}

// The arguments of the start are never looked at: whoever may start the service can pass
// any, and nothing of theirs may reach what runs with system rights.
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
    let set = move |state: ServiceState, code: u32| {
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
    let idle = Idle {
        after: IDLE_STOP,
        look: IDLE_LOOK,
        leave: Box::new(move || {
            let leave = starts_on_demand();
            // Said before the pipe closes, so an app that finds it gone waits and starts it.
            if leave {
                set(ServiceState::StopPending, 0);
            }
            leave
        }),
    };
    let result = runtime.block_on(serve_as(PIPE_NAME.to_string(), service_home(), Some(idle), async move {
        let _ = rx.wait_for(|stop| *stop).await;
    }));
    // Closes what is left of the pipe before Windows may start the next one.
    drop(runtime);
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

/// Stop the service and wait until it has stopped.
fn stop_and_wait(svc: &windows_service::service::Service) {
    wait_stopped(
        || svc.query_status().map(|s| s.current_state),
        || {
            let _ = svc.stop();
        },
    );
}

/// Stop is sent whenever the service is seen running, not once: a start that landed just
/// before the service was disabled, or one still under way, gets there later.
fn wait_stopped<E>(mut state: impl FnMut() -> Result<ServiceState, E>, mut stop: impl FnMut()) {
    for _ in 0..50 {
        match state() {
            Ok(ServiceState::Stopped) | Err(_) => return,
            Ok(ServiceState::Running) => stop(),
            Ok(_) => {}
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// How the service is registered.
fn service_info(start_type: ServiceStartType) -> ServiceInfo {
    ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type,
        error_control: ServiceErrorControl::Normal,
        executable_path: installed_binary(),
        launch_arguments: vec![OsString::from("--service-run")],
        dependencies: vec![],
        account_name: None,
        account_password: None,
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

/// Setup and status must agree on which bundle can supply a SYSTEM executable.
/// A protected custom app folder outside Program Files still uses the service's
/// own pinned download. Never look in the user's core directory.
fn bundled_cores(exe: &Path, program_files: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    // Compare normalized directory components, keeping the original verified path for I/O.
    let root = program_files.canonicalize().ok()?;
    dir.canonicalize().ok()?.starts_with(root).then(|| dir.join("cores"))
}

/// Compare the files even when the service is stopped. An absent bundle or a
/// failed inspection gives no evidence that repair would change the core.
pub fn core_outdated() -> bool {
    let Ok((exe, _)) = current_installation() else { return false };
    let Some(bundle) = bundled_cores(&exe, &program_files()) else { return false };
    let source = cores::binary_path(&bundle, CoreKind::Mihomo);
    let installed = cores::binary_path(&service_home().join("cores"), CoreKind::Mihomo);
    if protected_path::file(&source).is_err() {
        return false;
    }
    if let Err(e) = protected_path::file(&installed)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return false;
    }
    crate::bundled::replacement(&source, &installed, MIHOMO_SHA256).is_ok_and(|file| file.is_some())
}

/// Let signed-in users start the service, then have Windows start it only when asked.
/// In that order, so a service nobody could start is never left on demand.
fn on_demand(manager: &ServiceManager, svc: &windows_service::service::Service, mut info: ServiceInfo) -> Result<(), String> {
    let list = manager.open_service(SERVICE_NAME, ServiceAccess::READ_CONTROL | ServiceAccess::WRITE_DAC).map_err(|e| e.to_string())?;
    access::allow_interactive_start(&list).map_err(|e| e.to_string())?;
    info.start_type = ServiceStartType::OnDemand;
    svc.change_config(&info).map_err(|e| e.to_string())
}

/// Runs what it holds when dropped, unless that was taken out.
struct Restore<F: FnMut()>(Option<F>);

impl<F: FnMut()> Drop for Restore<F> {
    fn drop(&mut self) {
        if let Some(f) = &mut self.0 {
            f();
        }
    }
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
    let target = installed_binary();
    let access = ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG | ServiceAccess::STOP | ServiceAccess::START | ServiceAccess::CHANGE_CONFIG;
    let existing = manager.open_service(SERVICE_NAME, access).ok();
    // Signed-in users may start the service: while its program is replaced it is
    // disabled, so a start can't hold the file. Put back if setup ends before the
    // service is registered anew.
    let mut disabled = None;
    if let Some(svc) = &existing {
        // Disabled also when its settings can't be read; then it is put back as one that
        // starts with Windows, which anyone can use.
        let was = svc.query_config().map_or(ServiceStartType::AutoStart, |c| c.start_type);
        if was != ServiceStartType::Disabled && svc.change_config(&service_info(ServiceStartType::Disabled)).is_ok() {
            let info = service_info(was);
            disabled = Some(Restore(Some(move || {
                let _ = svc.change_config(&info);
            })));
        }
        stop_and_wait(svc);
    }

    // Older versions wrote signed URLs into both active and cached markers.
    // Also scrub installations outside Program Files that have no app bundle.
    let dir = home.join("cores");
    geodata::migrate_custom_markers(&dir);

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
    // The installation and service trees have been verified and the old
    // service stopped. Check inherited protection before publishing a new core.
    if let Some(bundle) = bundled_cores(&me, &program_files()) {
        std::fs::create_dir_all(&dir).map_err(|e| Failure(EXIT_COPY, format!("could not create {}: {e}", dir.display())))?;
        protected_path::directory(&dir).map_err(unsafe_path)?;
        let source = cores::binary_path(&bundle, CoreKind::Mihomo);
        let installed = cores::binary_path(&dir, CoreKind::Mihomo);
        crate::bundled::refresh(&source, &installed, MIHOMO_SHA256, |stage| protected_path::file(stage).map(drop))
            .map_err(|e| Failure(EXIT_COPY, format!("could not update the service's Mihomo: {e}")))?;
        crate::bundled::seed_data(&bundle, &dir);
    }

    let info = service_info(ServiceStartType::AutoStart);
    if let Some(svc) = &existing {
        svc.change_config(&info).map_err(|e| Failure(EXIT_REGISTER, e.to_string()))?;
    }
    // Registered anew: nothing to put back.
    if let Some(restore) = &mut disabled {
        restore.0 = None;
    }
    drop(disabled);
    let svc = match existing {
        Some(svc) => svc,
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
    // Registered to start with Windows above, and left so if this fails: TUN still works.
    let on_demand = on_demand(&manager, &svc, info);
    // Started now either way, which also shows that it can.
    match svc.start(&[] as &[&OsStr]) {
        // ERROR_SERVICE_ALREADY_RUNNING: on a reinstall, an app that lost the old one may
        // have started the new one already.
        Err(windows_service::Error::Winapi(e)) if e.raw_os_error() == Some(1056) => {}
        done => done.map_err(|e| Failure(EXIT_START, format!("the service was installed but did not start: {e}")))?,
    }
    on_demand.map_err(|e| Failure(EXIT_ALWAYS_ON, format!("the service stays running all the time, because it could not be set to start only when needed: {e}")))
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
    match manager.open_service(SERVICE_NAME, ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE | ServiceAccess::CHANGE_CONFIG) {
        Ok(svc) => {
            // Signed-in users may start the service: disabled first, as in `install`, so a
            // start can't bring it back before it is removed.
            let _ = svc.change_config(&service_info(ServiceStartType::Disabled));
            stop_and_wait(&svc);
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

    #[test]
    fn build_embeds_the_staged_windows_core_digest_or_disables_bundle_import() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src-tauri/resources/cores/mihomo.exe");
        if path.try_exists().unwrap() {
            crate::bundled::verify_digest(&path, MIHOMO_SHA256).unwrap();
        } else {
            assert_eq!(MIHOMO_SHA256, "");
        }
    }

    #[test]
    fn bundle_matches_program_files_by_directory_across_case_and_verbatim_paths() {
        let root = tempfile::tempdir().unwrap();
        let program_files = root.path().join("Program Files");
        let app = program_files.join("Kova");
        let neighbor = root.path().join("Program Files Other").join("Kova");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&neighbor).unwrap();

        let upper = root.path().join("PROGRAM FILES").join("Kova");
        // Windows canonicalization returns a verbatim path, including the drive prefix.
        let verbatim = app.canonicalize().unwrap();
        for dir in [&upper, &verbatim] {
            assert_eq!(bundled_cores(&dir.join("kova.exe"), &program_files), Some(dir.join("cores")));
        }
        assert!(bundled_cores(&neighbor.join("kova.exe"), &program_files).is_none());
    }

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
            installed: false,
            core_trust: crate::bundled::CoreTrust::new(MIHOMO_SHA256, false),
            starting: Mutex::new(()),
            commit: Mutex::new(()),
            stops: Default::default(),
            core: Mutex::new(None),
            owner: Mutex::new(None),
            session: Mutex::new(None),
            gate: Mutex::new(None),
            exit: StdMutex::new(None),
            logs: Default::default(),
            requests: Default::default(),
        }
    }

    const KOVAS_SECRET: &str = "0123456789abcdef0123456789abcdef";
    const LIST: &str = "proxies: [{name: Example, type: socks5, server: example.org, port: 1080}]\n";

    fn session(inner_port: u16) -> Session {
        Session { owner_pid: std::process::id(), asked: Controller { port: 19097, secret: KOVAS_SECRET.into() }, inner_port, inner_secret: "the-services-own-secret".into(), source: Default::default() }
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
        let session = || session(1);

        let seen = svc.stop_count();
        assert!(svc.handle(Request::Stop).await.ok);
        let err = svc.commit_start(seen, idle_core(home.path()), tokio::spawn(async {}), owner(), session()).await.unwrap_err();
        assert!(err.contains("stopped"), "{err}");
        assert!(svc.core.lock().await.is_none() && svc.owner.lock().await.is_none() && svc.gate.lock().await.is_none() && svc.session.lock().await.is_none());

        // A Start that read the counter after that Stop is kept.
        let seen = svc.stop_count();
        svc.commit_start(seen, idle_core(home.path()), tokio::spawn(async {}), owner(), session()).await.unwrap();
        assert!(svc.core.lock().await.is_some() && svc.owner.lock().await.is_some());
        svc.stop_core(None).await;
        assert!(svc.core.lock().await.is_none() && svc.session.lock().await.is_none());
    }

    /// Stands in for Mihomo's controller: keeps each request whole and answers `status`.
    async fn controller(status: &'static str) -> (u16, Arc<StdMutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut data = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = s.read(&mut chunk).await.unwrap_or(0);
                    data.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&data).to_string();
                    let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let length = head.to_ascii_lowercase().lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()));
                        body.len() >= length.unwrap_or(0)
                    });
                    if whole || n == 0 {
                        break;
                    }
                }
                log.lock().unwrap().push(String::from_utf8_lossy(&data).to_string());
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
            }
        });
        (port, seen)
    }

    fn app_config(extra: &str) -> String {
        format!("external-controller: 127.0.0.1:19097\nsecret: {KOVAS_SECRET}\n{extra}rules:\n  - MATCH,DIRECT\n")
    }

    #[tokio::test]
    async fn stop_cancels_a_foreground_transfer_and_unblocks_reload() {
        let home = tempfile::tempdir().unwrap();
        let mut svc = service(home.path());
        svc.core_trust = crate::bundled::CoreTrust::new("", false);
        let dir = svc.cores_dir();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(cores::binary_path(&dir, CoreKind::Mihomo), b"unused").unwrap();
        for name in geodata::FILES {
            std::fs::write(dir.join(name), b"original").unwrap();
        }
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        let source = kova_core::options::GeoSource::Custom {
            geoip: format!("http://{at}/geoip.dat"),
            geosite: format!("http://{at}/geosite.dat"),
        };
        let me = std::process::id();
        let request = Request::Start { config: app_config(""), geodata: source, owner_pid: me, files: vec![] };
        let mut start = std::pin::pin!(svc.handle(request));
        async fn read_headers(stream: &mut tokio::net::TcpStream) {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0, "incomplete HTTP headers");
                if line == "\r\n" {
                    break;
                }
            }
        }
        let second_request = async {
            let (mut first, _) = server.accept().await.unwrap();
            read_headers(&mut first).await;
            first.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n\x0a\x09\x0a\x07private").await.unwrap();
            let (mut second, _) = server.accept().await.unwrap();
            read_headers(&mut second).await;
            second
        };
        // Hold the second response indefinitely so only Stop can end the wait.
        let _pending = tokio::select! {
            result = &mut start => panic!("Start ended early: {:?}", result.error),
            socket = tokio::time::timeout(Duration::from_secs(10), second_request) => socket.unwrap(),
        };
        assert!(svc.starting.try_lock().is_err());
        assert!(svc.handle(Request::Stop).await.ok);
        let result = tokio::time::timeout(Duration::from_secs(2), start).await.unwrap();
        assert_eq!(result.error.as_deref(), Some("stopped while it was starting"));
        let reload = Request::Reload { config: app_config(""), owner_pid: me, files: vec![] };
        let next = tokio::time::timeout(Duration::from_secs(2), svc.handle(reload)).await.unwrap();
        assert_eq!(next.error.as_deref(), Some("Mihomo is not running"));
        for name in geodata::FILES {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"original");
        }
        assert!(geodata::marker(&dir).is_none());
    }

    /// A Reload changes the config of the core a Start made, for its owner only, and the
    /// config goes through what a Start's goes through.
    #[tokio::test]
    async fn a_reload_is_the_owners_and_sanitised_like_a_start() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("run").join("providers")).unwrap();
        let stale = home.path().join("run").join("providers").join("kova-00000000000000aa.yaml");
        std::fs::write(&stale, "old").unwrap();
        let svc = service(home.path());
        let (port, seen) = controller("204 No Content").await;
        let me = std::process::id();
        let list = ("providers/kova-0123456789abcdef.yaml".to_string(), format!("{LIST}x-extra: 1\n"));
        let reload = |config: String, owner_pid: u32, files: Vec<(String, String)>| Request::Reload { config, owner_pid, files };

        let none = svc.handle(reload(app_config(""), me, Vec::new())).await;
        assert!(none.error.unwrap().contains("not running"));
        let seen_stops = svc.stop_count();
        svc.commit_start(seen_stops, idle_core(home.path()), tokio::spawn(async {}), Owner::open(me).unwrap(), session(port)).await.unwrap();

        for (request, why) in [
            (reload(app_config(""), me + 4, Vec::new()), "only the app that started"),
            (reload(app_config(""), me, vec![("providers/../config.yaml".into(), "x".into())]), "does not keep a file"),
            (reload(app_config(""), me, vec![list.clone(), list.clone()]), "twice"),
            (reload(app_config(""), me, vec![(list.0.clone(), "proxies: []\n".into())]), "invalid provider"),
            (reload(app_config("").replace("127.0.0.1:19097", "0.0.0.0:19097"), me, Vec::new()), "127.0.0.1"),
            (reload(app_config("").replace(KOVAS_SECRET, "short"), me, Vec::new()), "secret"),
            (reload(app_config("").replace("19097", "19098"), me, Vec::new()), "another controller"),
            (reload(app_config("").replace(KOVAS_SECRET, "ffffffffffffffffffffffffffffffff"), me, Vec::new()), "another controller"),
        ] {
            let answer = svc.handle(request).await;
            assert!(!answer.ok && answer.error.as_deref().is_some_and(|e| e.contains(why)), "{why}: {:?}", answer.error);
        }
        assert!(seen.lock().unwrap().is_empty(), "Mihomo was asked anyway");
        assert!(!home.path().join("run").join("config.yaml").exists());

        let config = app_config("external-ui: C:/Windows\nexternal-controller-pipe: x\nntp: {enable: true, write-to-system: true}\n");
        let answer = svc.handle(reload(config, me, vec![list.clone()])).await;
        assert!(answer.ok, "{:?}", answer.error);
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.starts_with("PUT /configs?force=true "), "{request}");
        assert!(request.contains("Bearer the-services-own-secret") && !request.contains(KOVAS_SECRET), "{request}");
        assert!(request.contains(&format!("127.0.0.1:{port}")) && request.contains("write-to-system: false"), "{request}");
        assert!(request.contains("geox-url"), "{request}");
        assert!(!request.contains("external-ui") && !request.contains("external-controller-pipe"), "{request}");
        let kept = std::fs::read_to_string(home.path().join("run").join(&list.0)).unwrap();
        assert_eq!(kept, gen_mihomo::sanitize_provider_for_service(&list.1).unwrap());
        assert!(kept.contains("example.org") && !kept.contains("x-extra"), "{kept}");
        assert!(!stale.exists(), "a list the new config doesn't read stays");
        assert!(svc.core.lock().await.is_some(), "the same core goes on");

        // A config Mihomo refuses is reported, so the app starts it over; what the
        // Reload brought in anew goes again, and what it wrote over comes back.
        let (refusing, _) = controller("400 Bad Request").await;
        *svc.session.lock().await = Some(session(refusing));
        let run = home.path().join("run");
        let config_before = std::fs::read_to_string(run.join("config.yaml")).unwrap();
        let changed = (list.0.clone(), LIST.replace("example.org", "example.net"));
        let other = ("providers/kova-00000000000000bb.yaml".to_string(), LIST.to_string());
        let answer = svc.handle(reload(app_config("mode: global\n"), me, vec![changed, other.clone()])).await;
        assert!(!answer.ok && answer.error.unwrap().contains("did not take"));
        assert!(!run.join(&other.0).exists());
        assert_eq!(std::fs::read_to_string(run.join(&list.0)).unwrap(), kept);
        assert_eq!(std::fs::read_to_string(run.join("config.yaml")).unwrap(), config_before);

        assert!(svc.handle(Request::Stop).await.ok);
        let after = svc.handle(reload(app_config(""), me, Vec::new())).await;
        assert!(after.error.unwrap().contains("not running"));
    }

    /// While a Reload is sending the config, nothing ends Mihomo and frees its port; a
    /// Stop ends the Reload first instead of waiting for Mihomo's answer.
    #[tokio::test]
    async fn the_core_is_not_ended_under_a_reload() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("run")).unwrap();
        let svc = Arc::new(service(home.path()));
        // A controller that takes the request and never answers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = std::process::id();
        svc.commit_start(svc.stop_count(), idle_core(home.path()), tokio::spawn(async {}), Owner::open(me).unwrap(), session(port)).await.unwrap();
        let list = ("providers/kova-0123456789abcdef.yaml".to_string(), LIST.to_string());
        let request = Request::Reload { config: app_config(""), owner_pid: me, files: vec![list.clone()] };
        let reloading = {
            let svc = svc.clone();
            tokio::spawn(async move { svc.handle(request).await })
        };
        let _held = listener.accept().await.unwrap();

        // The app that started Mihomo exits: the watcher waits for the Reload.
        let mut gone = std::process::Command::new("cmd").args(["/c", "exit"]).spawn().unwrap();
        let owner = Owner::open(gone.id()).unwrap();
        gone.wait().unwrap();
        *svc.owner.lock().await = Some(owner);
        assert!(tokio::time::timeout(Duration::from_millis(500), svc.stop_if_orphaned()).await.is_err());
        assert!(svc.core.lock().await.is_some() && !reloading.is_finished());

        let stopped = tokio::time::timeout(Duration::from_secs(5), svc.handle(Request::Stop)).await.expect("a Stop waited for the Reload");
        assert!(stopped.ok);
        let answer = reloading.await.unwrap();
        assert!(!answer.ok && answer.error.as_deref().is_some_and(|e| e.contains("not running")), "{:?}", answer.error);
        assert!(svc.core.lock().await.is_none());
        assert!(!home.path().join("run").join(&list.0).exists());
    }

    /// What the installed service's pipe gives signed-in users: enough to talk to it as
    /// Kova does, and not to add instances of it. Tried with the users' entry alone, given
    /// to everyone here, so that an administrator running the tests proves the same.
    #[tokio::test]
    async fn the_installed_pipe_lets_users_talk_but_not_serve() {
        let only_users = |installed| pipe_access(installed).replace("(A;;GA;;;BA)", "").replace(";;;IU)", ";;;WD)");

        let name = format!(r"\\.\pipe\kova-access-test-{}", std::process::id());
        let first = create_pipe_with(&name, true, &only_users(true)).unwrap();
        let refused = create_pipe_with(&name, false, &only_users(true)).expect_err("a user added an instance");
        assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied, "{refused}");
        let client = kova_engine::service::open_pipe(&name).expect("Kova can talk to it");
        first.connect().await.unwrap();
        drop((client, first));

        // The access a service installed by an older Kova gives: instances can be added,
        // and Kova's way of opening it works there too.
        let name = format!(r"\\.\pipe\kova-access-test-old-{}", std::process::id());
        let _first = create_pipe_with(&name, true, &only_users(false)).unwrap();
        let _added = create_pipe_with(&name, false, &only_users(false)).expect("an older pipe let users add instances");
        kova_engine::service::open_pipe(&name).expect("Kova can talk to an older service");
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

    /// The installed service lets nobody in without a verified enrollment.
    #[tokio::test]
    async fn the_installed_service_refuses_everyone_without_its_enrollment() {
        let name = format!(r"\\.\pipe\kova-enrolled-test-{}", std::process::id());
        let (server, _client) = connected(&name).await;
        let home = tempfile::tempdir().unwrap();
        let me = std::env::current_exe().unwrap();
        assert!(allowed_client(home.path(), client_pid(&server)), "a console run elsewhere: as the pipe allows");
        assert!(!enrolled_client(home.path(), &me), "no enrollment: refused");
        std::fs::write(home.path().join(ENROLLMENT), "").unwrap();
        assert!(!enrolled_client(home.path(), &me), "an empty enrollment names nobody");
        std::fs::write(home.path().join(CLIENTS), me.display().to_string()).unwrap();
        assert!(!enrolled_client(home.path(), &me), "the old text list does not count");
        std::fs::write(home.path().join(CLIENTS), "").unwrap();
        assert!(!allowed_client(home.path(), client_pid(&server)), "an empty list names nobody");
        assert!(!allowed_client(&service_home(), None), "a caller that can't be identified");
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

    /// A start that lands just before the service is disabled shows as running only later:
    /// it is stopped then.
    #[test]
    fn a_service_that_starts_late_is_still_stopped() {
        let mut states = [ServiceState::StartPending, ServiceState::StartPending, ServiceState::Running, ServiceState::StopPending, ServiceState::Stopped].into_iter();
        let mut stops = 0;
        wait_stopped(|| states.next().ok_or(()), || stops += 1);
        assert_eq!(stops, 1);
        assert_eq!(states.next(), None, "waited until it had stopped");
    }

    /// The installed service takes as a Start's owner only the process that sent it.
    #[tokio::test]
    async fn a_start_may_only_name_its_sender_as_owner() {
        let name = format!(r"\\.\pipe\kova-owner-test-{}", std::process::id());
        let (server, _client) = connected(&name).await;
        let me = std::process::id();
        assert_eq!(client_pid(&server), Some(me), "Windows names this process as the caller");

        assert!(may_own(me, client_pid(&server), true));
        assert!(!may_own(4, client_pid(&server), true), "another process, here the System one");
        assert!(!may_own(me, None, true), "a caller that can't be identified");
        assert!(may_own(4, client_pid(&server), false), "a console run");
    }

    /// The same over whole requests, as the installed service answers them.
    #[tokio::test]
    async fn the_installed_service_refuses_a_start_naming_another_owner() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(CLIENTS), std::env::current_exe().unwrap().display().to_string()).unwrap();
        let svc = Arc::new(Service { installed: true, ..service(home.path()) });
        let ask = |owner_pid: u32| {
            let svc = svc.clone();
            async move {
                let name = format!(r"\\.\pipe\kova-start-test-{}-{owner_pid}", std::process::id());
                let (server, mut client) = connected(&name).await;
                let served = tokio::spawn(serve_connection(server, svc));
                // A file name the service never keeps ends an accepted Start at once.
                let start = Request::Start { config: String::new(), geodata: Default::default(), owner_pid, files: vec![("x".into(), "x".into())] };
                client.write_all(format!("{}\n", serde_json::to_string(&start).unwrap()).as_bytes()).await.unwrap();
                let mut reply = String::new();
                BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
                served.await.unwrap();
                serde_json::from_str::<Response>(&reply).unwrap().error.unwrap()
            }
        };
        let other = ask(4).await;
        assert!(other.contains("only watches the app"), "{other}");
        let own = ask(std::process::id()).await;
        assert!(own.contains("does not keep a file"), "{own}");

        // The same for a Reload; and a request a service doesn't know (as an older one
        // doesn't know Reload) is answered with an error, not ignored.
        let say = |line: String, tag: &'static str| {
            let svc = svc.clone();
            async move {
                let name = format!(r"\\.\pipe\kova-reload-test-{}-{tag}", std::process::id());
                let (server, mut client) = connected(&name).await;
                let served = tokio::spawn(serve_connection(server, svc));
                client.write_all(format!("{line}\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
                served.await.unwrap();
                serde_json::from_str::<Response>(&reply).unwrap().error.unwrap()
            }
        };
        let reload = |owner_pid: u32| serde_json::to_string(&Request::Reload { config: String::new(), owner_pid, files: Vec::new() }).unwrap();
        let other = say(reload(4), "other").await;
        assert!(other.contains("only takes a new config"), "{other}");
        let own = say(reload(std::process::id()), "own").await;
        assert!(own.contains("not running"), "{own}");
        let unknown = say(r#"{"op":"from_a_newer_kova"}"#.to_string(), "unknown").await;
        assert!(unknown.starts_with("bad request"), "{unknown}");
    }

    /// The service stops only after a whole quiet while with nothing at all to do.
    #[test]
    fn idleness_is_a_while_with_nothing_to_do() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut clock = IdleClock { since: start, after: Duration::from_secs(300) };
        let nothing = Work::default();
        assert!(!clock.due(nothing, at(299)));
        assert!(clock.due(nothing, at(300)));
        for work in [
            Work { requests: 1, ..nothing },
            Work { changing: true, ..nothing },
            Work { core: true, ..nothing },
            Work { owner: true, ..nothing },
            Work { refreshing: true, ..nothing },
        ] {
            let mut clock = IdleClock { since: start, after: Duration::from_secs(300) };
            assert!(!clock.due(work, at(10_000)), "{work:?}");
            // The while counts from when that was over.
            assert!(!clock.due(nothing, at(10_299)), "{work:?}");
            assert!(clock.due(nothing, at(10_300)), "{work:?}");
        }
    }

    /// A running core (connected, or kept for direct connections) and its owner count as
    /// work, and so does anything holding the service's locks.
    #[tokio::test]
    async fn a_core_is_never_idle() {
        let home = tempfile::tempdir().unwrap();
        let svc = service(home.path());
        let idle = |w: Work| w == Work { refreshing: w.refreshing, ..Work::default() };
        assert!(idle(svc.work()));
        svc.commit_start(svc.stop_count(), idle_core(home.path()), tokio::spawn(async {}), Owner::open(std::process::id()).unwrap(), session(1)).await.unwrap();
        let work = svc.work();
        assert!(work.core && work.owner, "{work:?}");
        let held = svc.commit.lock().await;
        assert!(svc.work().changing);
        drop(held);
        let held = svc.starting.lock().await;
        assert!(svc.work().changing);
        drop(held);
        svc.stop_core(None).await;
        assert!(idle(svc.work()), "{:?}", svc.work());

        // A core that ended on its own leaves nothing once it is let go.
        svc.commit_start(svc.stop_count(), idle_core(home.path()), tokio::spawn(async {}), Owner::open(std::process::id()).unwrap(), session(1)).await.unwrap();
        svc.core.lock().await.take().unwrap().stop().await;
        let cmd = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32").join("cmd.exe");
        let ended = CoreProcess::spawn("mihomo", &cmd, &["/c", "exit"], home.path(), &[], Arc::new(|_, _| {})).unwrap();
        *svc.core.lock().await = Some(ended);
        tokio::time::sleep(Duration::from_millis(500)).await;
        svc.reap().await;
        assert!(idle(svc.work()), "{:?}", svc.work());
    }

    /// Over the pipe: the service stays while a core runs or a caller is connected, then
    /// stops by itself; one that must not stop keeps serving.
    #[tokio::test]
    async fn an_idle_service_stops_itself() {
        let home = tempfile::tempdir().unwrap();
        let name = format!(r"\\.\pipe\kova-idle-test-{}", std::process::id());
        let svc = Arc::new(service(home.path()));
        svc.commit_start(svc.stop_count(), idle_core(home.path()), tokio::spawn(async {}), Owner::open(std::process::id()).unwrap(), session(1)).await.unwrap();
        let idle = |leave: bool, asked: Arc<AtomicUsize>| Idle {
            after: Duration::from_millis(200),
            look: Duration::from_millis(20),
            leave: Box::new(move || {
                asked.fetch_add(1, Ordering::SeqCst);
                leave
            }),
        };
        let asked = Arc::new(AtomicUsize::new(0));
        let serving = {
            let (svc, name, idle) = (svc.clone(), name.clone(), idle(true, asked.clone()));
            tokio::spawn(async move { serve_on(svc, &name, Some(idle), std::future::pending()).await })
        };
        let connect = async || loop {
            match ClientOptions::new().open(&name) {
                Ok(c) => return c,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!serving.is_finished() && asked.load(Ordering::SeqCst) == 0, "stopped under a running core");

        // A caller that has connected and not yet asked anything holds it too.
        let mut client = connect().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        svc.stop_core(None).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(!serving.is_finished(), "stopped under a request");
        client.write_all(b"{\"op\":\"status\"}\n").await.unwrap();
        let mut reply = String::new();
        BufReader::new(&mut client).read_line(&mut reply).await.unwrap();
        assert!(serde_json::from_str::<Response>(&reply).unwrap().ok);
        drop(client);

        tokio::time::timeout(Duration::from_secs(5), serving).await.expect("the idle service stops").unwrap().unwrap();
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(ClientOptions::new().open(&name).is_err(), "its pipe is gone");

        // One that starts with Windows is asked, says no, and keeps serving.
        let asked = Arc::new(AtomicUsize::new(0));
        let name = format!(r"\\.\pipe\kova-stays-test-{}", std::process::id());
        let serving = {
            let (svc, name, idle) = (svc.clone(), name.clone(), idle(false, asked.clone()));
            tokio::spawn(async move { serve_on(svc, &name, Some(idle), std::future::pending()).await })
        };
        tokio::time::sleep(Duration::from_millis(700)).await;
        let times = asked.load(Ordering::SeqCst);
        assert!((1..=4).contains(&times), "asked {times} times, once per quiet while");
        assert!(!serving.is_finished() && ClientOptions::new().open(&name).is_ok());
        serving.abort();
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
