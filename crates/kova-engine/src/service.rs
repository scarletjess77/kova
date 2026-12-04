//! Talking to the Kova service: a small privileged process that runs Mihomo with the
//! rights TUN needs, so the app itself never has to run as administrator.
//!
//! One JSON request per line and one JSON response per line, over a local named pipe.
//! The service only ever runs its own Mihomo binary (downloaded and verified by
//! itself) with a config it sanitises; see the kova-service crate.
//!
//! The installed service starts only when it is needed ([`ensure_running`]) and stops
//! itself after a while with nothing to do.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kova_core::options::GeoSource;
use serde::{Deserialize, Serialize};

use crate::Error;

pub const PIPE_NAME: &str = r"\\.\pipe\kova-service";
pub const PROTOCOL_VERSION: u32 = 1;
/// The name Windows knows the installed service by.
pub const SERVICE_NAME: &str = "KovaService";

/// Why the service can't be used, as shown to the user.
pub const NOT_INSTALLED: &str = "TUN mode needs the Kova service. Install it in Settings, TUN mode";
/// An installation from before the service started on demand, or an account that is not
/// signed in at the computer: Windows does not let it start the service.
pub const NOT_ALLOWED: &str = "This account may not start the Kova service. Repair it in Settings, TUN mode";
pub const DISABLED: &str = "The Kova service is disabled in Windows. Repair it in Settings, TUN mode";
pub const DID_NOT_START: &str = "The Kova service did not start. Try again, or remove it and install it again in Settings, TUN mode";
/// Another program answers where the installed service should: reinstalling won't help.
pub const NOT_THE_SERVICE: &str = "Something other than the Kova service holds its pipe, so Kova didn't send it the connection. Restart the computer, or turn TUN mode off to connect without it";
/// The service turned the request down and gave no reason.
pub const REFUSED: &str = "The Kova service refused the request. Repair it in Settings, TUN mode";

#[cfg(windows)]
mod start;
#[cfg(windows)]
pub use start::may_start;

/// A secret nobody can guess, from the system's random numbers: the service's own for
/// Mihomo's controller, new on every start.
pub fn random_secret() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// The pipe to use. A debug build (tests, development) may point this at a private
/// instance with `KOVA_SERVICE_PIPE`. A release build does not look at it: any program of
/// the user's can set a variable for what the user starts later, and a pipe of another
/// name is not checked before the config, with the servers' keys, is sent to it.
pub fn pipe_name() -> String {
    pipe_for(cfg!(debug_assertions), std::env::var("KOVA_SERVICE_PIPE").ok())
}

fn pipe_for(debug_build: bool, asked: Option<String>) -> String {
    asked.filter(|_| debug_build).unwrap_or_else(|| PIPE_NAME.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Hello,
    /// Start Mihomo with `config`. The service stops it again if `owner_pid` exits.
    /// `files` are the proxy providers' server lists the app downloaded, as (name in
    /// Mihomo's folder, content): the config reads them from there, and the service's
    /// Mihomo has a folder of its own.
    Start {
        config: String,
        geodata: GeoSource,
        owner_pid: u32,
        #[serde(default)]
        files: Vec<(String, String)>,
    },
    Stop,
    /// Load `config` into the Mihomo a Start made, without restarting it, so open
    /// connections stay. The service treats `config` and `files` as a Start's. Only the
    /// app that started Mihomo (`owner_pid`) may. A service from before this request
    /// answers it with an error, and the app starts Mihomo over instead.
    Reload {
        config: String,
        owner_pid: u32,
        #[serde(default)]
        files: Vec<(String, String)>,
    },
    Status,
    /// Log lines with a sequence number greater than `since`.
    Logs { since: u64 },
    /// Download (or update) the service's own Mihomo.
    InstallCore,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Response {
    pub ok: bool,
    pub error: Option<String>,
    pub version: Option<String>,
    pub protocol: Option<u32>,
    pub core_version: Option<String>,
    pub running: bool,
    /// Why the core stopped, if it stopped on its own.
    pub exit: Option<String>,
    pub lines: Vec<(u64, String)>,
    /// Sequence number of the newest log line, so a client can skip older ones.
    pub log_seq: u64,
    /// SHA-256 of the service executable. Equal to the app's own hash when the service
    /// came from this exact build, which a version number alone can't tell.
    pub exe_sha256: Option<String>,
}

/// SHA-256 of the running executable (computed once).
pub fn own_exe_sha256() -> Option<String> {
    static HASH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HASH.get_or_init(|| file_sha256(&std::env::current_exe().ok()?)).clone()
}

/// SHA-256 of a file, if it can be read.
pub fn file_sha256(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    Some(hex::encode(Sha256::digest(std::fs::read(path).ok()?)))
}

impl Response {
    pub fn ok() -> Self {
        Self { ok: true, ..Default::default() }
    }
    pub fn err(e: impl ToString) -> Self {
        Self { ok: false, error: Some(e.to_string()), ..Default::default() }
    }
}

/// Read and write access for pipe clients, with FILE_APPEND_DATA omitted so
/// client handles cannot create pipe instances.
#[cfg(windows)]
pub const PIPE_CLIENT_ACCESS: u32 = 0x0012_019B;

/// Open a client handle with the same access mask as the service grants.
#[cfg(windows)]
pub fn open_pipe(name: &str) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::IntoRawHandle;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    let file = std::fs::OpenOptions::new()
        .access_mode(PIPE_CLIENT_ACCESS)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OVERLAPPED)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name)?;
    // SAFETY: the pipe is opened for overlapped I/O and ownership moves to Tokio.
    unsafe { tokio::net::windows::named_pipe::NamedPipeClient::from_raw_handle(file.into_raw_handle()) }
}

/// Send one request. `timeout` covers the whole exchange. A stopped service is not
/// started: see [`call_on_demand`].
pub async fn call(req: &Request, timeout: Duration) -> Result<Response, Error> {
    accepted(send(&pipe_name(), req, timeout).await.map_err(NoAnswer::into_error)?)
}

/// [`call`] for a request that needs the service: if it is not there, or goes away
/// without answering (it stops itself when it has had nothing to do, which can cross a
/// request on its way), it is started and the request is sent once more.
pub async fn call_on_demand(req: &Request, timeout: Duration) -> Result<Response, Error> {
    call_on_demand_at(&pipe_name(), req, timeout).await
}

async fn call_on_demand_at(name: &str, req: &Request, timeout: Duration) -> Result<Response, Error> {
    match send(name, req, timeout).await {
        Ok(resp) => accepted(resp),
        Err(NoAnswer::Gone(_)) => {
            ensure_running_at(name).await.map_err(Error::Core)?;
            accepted(send(name, req, timeout).await.map_err(NoAnswer::into_error)?)
        }
        Err(e) => Err(e.into_error()),
    }
}

/// Make the service answer: nothing to do when it already does, else the installed one is
/// started and waited for. The error is the reason, as shown to the user.
pub async fn ensure_running() -> Result<(), String> {
    ensure_running_at(&pipe_name()).await
}

/// How long a start may take until the service answers.
#[cfg(windows)]
const START_WAIT: Duration = Duration::from_secs(20);

async fn ensure_running_at(name: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Only the installed service is Windows' to start; a private pipe (tests, the
        // console mode) either answers or doesn't.
        if name == PIPE_NAME {
            return start::bring_up(start::Installed, || probe(name), START_WAIT).await;
        }
        match probe(name).await {
            Probe::Answers => Ok(()),
            // Never "not installed": only that lets a connect go on without TUN.
            Probe::Refuses(why) => Err(why.unwrap_or_else(|| REFUSED.into())),
            _ => Err(NOT_INSTALLED.into()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        Err("the Kova service is only available on Windows for now".into())
    }
}

#[cfg(windows)]
#[derive(Clone, PartialEq)]
enum Probe {
    Answers,
    /// It is there and does not take requests from this program, with the reason it
    /// gave.
    Refuses(Option<String>),
    Silent,
    /// Something else holds the service's pipe; starting the service would not help.
    NotTheService,
}

#[cfg(windows)]
async fn probe(name: &str) -> Probe {
    match send(name, &Request::Hello, Duration::from_secs(2)).await {
        Ok(r) if r.ok => Probe::Answers,
        Ok(r) => Probe::Refuses(r.error),
        Err(NoAnswer::NotTheService) => Probe::NotTheService,
        Err(_) => Probe::Silent,
    }
}

/// Why a request got no answer.
enum NoAnswer {
    /// Nothing is there, or it went away without answering.
    Gone(Error),
    /// The pipe is there and it is not the service's: nothing was sent.
    #[cfg_attr(not(windows), allow(dead_code))]
    NotTheService,
    /// Anything that sending again would not help.
    Other(Error),
}

impl NoAnswer {
    fn into_error(self) -> Error {
        match self {
            Self::Gone(e) | Self::Other(e) => e,
            Self::NotTheService => Error::Core(NOT_THE_SERVICE.into()),
        }
    }
}

fn accepted(resp: Response) -> Result<Response, Error> {
    if resp.ok { Ok(resp) } else { Err(Error::Core(resp.error.unwrap_or_else(|| "the Kova service refused the request".into()))) }
}

async fn send(name: &str, req: &Request, timeout: Duration) -> Result<Response, NoAnswer> {
    let fut = async {
        let stream = connect(name).await?;
        exchange(stream, req).await
    };
    tokio::time::timeout(timeout, fut).await.unwrap_or_else(|_| Err(NoAnswer::Other(Error::Core("the Kova service did not answer in time".into()))))
}

#[cfg(windows)]
async fn connect(name: &str) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, NoAnswer> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let mut others = 0;
    for _ in 0..40 {
        match open_pipe(name) {
            // The pipe of a service run elsewhere (tests, the console mode) is whoever's.
            Ok(c) if name != PIPE_NAME || is_the_installed_service(&c) => return Ok(c),
            // Tried again: the service may have been stopping just then, and the next
            // open finds nothing there.
            Ok(_) => {
                others += 1;
                if others == 5 {
                    return Err(NoAnswer::NotTheService);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => return Err(NoAnswer::Gone(Error::Core(format!("the Kova service is not running ({e})")))),
        }
    }
    if others > 0 {
        return Err(NoAnswer::NotTheService);
    }
    Err(NoAnswer::Other(Error::Core("the Kova service is busy".into())))
}

/// Whether `pipe` belongs to the installed service, before anything is sent: the config
/// carries the servers' keys. Both must hold:
///
/// - the pipe was made by SYSTEM or an administrator ([`made_by_system`]);
/// - the process Windows names for it is the one running the service now.
///
/// What Windows names is the maker of the pipe's *first* instance, not of the one this
/// end reached. So this catches an instance somebody else added that outlived the
/// service, but not one added next to a running service. That is what the service's
/// access list is for: it lets signed-in users talk and not add instances (a service
/// installed by an older Kova still lets them, until it is installed again).
#[cfg(windows)]
fn is_the_installed_service(pipe: &tokio::net::windows::named_pipe::NamedPipeClient) -> bool {
    made_by_system(pipe) && same_process(pipe_server_pid(pipe), start::service_pid())
}

#[cfg(windows)]
fn same_process(pipe: Option<u32>, service: Option<u32>) -> bool {
    pipe.is_some() && pipe == service
}

/// The process Windows names as `pipe`'s server.
#[cfg(windows)]
fn pipe_server_pid(pipe: &tokio::net::windows::named_pipe::NamedPipeClient) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    let mut pid = 0u32;
    // SAFETY: a live pipe handle and a u32 to write to.
    let ok = unsafe { windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(pipe.as_raw_handle() as _, &mut pid) } != 0;
    ok.then_some(pid)
}

/// Whether `pipe` was created by SYSTEM or an administrator, as the installed service's
/// is. With the service stopped, any program could create a pipe of the same name; such a
/// pipe belongs to the account that made it.
#[cfg(windows)]
fn made_by_system(pipe: &tokio::net::windows::named_pipe::NamedPipeClient) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, WinBuiltinAdministratorsSid, WinLocalSystemSid};
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a live pipe handle; `owner` points into `sd`, which is freed after use.
    unsafe {
        let err = GetSecurityInfo(pipe.as_raw_handle() as _, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, &mut owner, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), &mut sd);
        let ok = err == 0 && !owner.is_null() && (IsWellKnownSid(owner, WinLocalSystemSid) != 0 || IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0);
        if !sd.is_null() {
            LocalFree(sd as _);
        }
        ok
    }
}

#[cfg(not(windows))]
async fn connect(_name: &str) -> Result<tokio::net::UnixStream, NoAnswer> {
    Err(NoAnswer::Other(Error::Core("the Kova service is only available on Windows for now".into())))
}

async fn exchange<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(stream: S, req: &Request) -> Result<Response, NoAnswer> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let gone = |e: std::io::Error| NoAnswer::Gone(e.into());
    let (r, mut w) = tokio::io::split(stream);
    let mut line = serde_json::to_string(req).expect("json");
    line.push('\n');
    // A service that refuses this program answers and closes without reading the request:
    // its reason is read even when the request could no longer be sent.
    let sent = async {
        w.write_all(line.as_bytes()).await?;
        w.flush().await
    }
    .await;
    let mut reply = String::new();
    let read = BufReader::new(r).read_line(&mut reply).await;
    if let Err(e) = sent
        && !reply.ends_with('\n')
    {
        return Err(gone(e));
    }
    let read = read.map_err(gone)?;
    serde_json::from_str(&reply).map_err(|e| {
        let e = Error::Core(format!("unexpected answer from the Kova service: {e}"));
        if read == 0 { NoAnswer::Gone(e) } else { NoAnswer::Other(e) }
    })
}

/// Version and protocol of a reachable service, or `None` if none answers.
pub async fn hello() -> Option<Response> {
    call(&Request::Hello, Duration::from_secs(2)).await.ok()
}

/// How a core is, as far as can be told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreState {
    Running,
    /// It has ended, and why.
    Stopped(String),
    /// No word from the service, which says nothing about its Mihomo: it may run on.
    NoAnswer(String),
}

/// A Mihomo instance running inside the service.
#[derive(Clone)]
pub struct RemoteCore {
    tail: Arc<Mutex<Vec<String>>>,
}

impl RemoteCore {
    pub fn new(tail: Arc<Mutex<Vec<String>>>) -> Self {
        Self { tail }
    }

    /// What the service says of the core. A single failed request is not taken as no
    /// answer: the pipe can be briefly busy.
    pub async fn state(&self) -> CoreState {
        let mut last = String::new();
        for attempt in 0..3 {
            match call(&Request::Status, Duration::from_secs(5)).await {
                Ok(r) if r.running => return CoreState::Running,
                Ok(r) => return CoreState::Stopped(r.exit.unwrap_or_else(|| "Mihomo stopped in the Kova service".into())),
                Err(e) => last = e.to_string(),
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
        CoreState::NoAnswer(format!("lost contact with the Kova service: {last}"))
    }

    /// `Some(message)` if the core is no longer running, or the service no longer says.
    pub async fn exited(&self) -> Option<String> {
        match self.state().await {
            CoreState::Running => None,
            CoreState::Stopped(why) | CoreState::NoAnswer(why) => Some(why),
        }
    }

    pub fn last_error(&self) -> String {
        let t = self.tail.lock().unwrap();
        t.iter().rev().find(|l| l.to_ascii_lowercase().contains("error")).or_else(|| t.last()).cloned().unwrap_or_default()
    }

    pub async fn stop(self) {
        stop_remote().await;
    }
}

/// Ask the service to stop Mihomo, retrying briefly: a Mihomo left running there would
/// keep capturing traffic while Kova shows "Disconnected".
pub async fn stop_remote() {
    for _ in 0..3 {
        if call(&Request::Stop, Duration::from_secs(10)).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

    /// Stands in for the service: the first `drops` requests are read and the connection
    /// closed without an answer, as when it stops itself just then. Returns what it was sent.
    fn stand_in(name: String, drops: usize) -> Arc<Mutex<Vec<String>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let make = |name: &str, first: bool| -> NamedPipeServer { ServerOptions::new().first_pipe_instance(first).create(name).unwrap() };
        let mut server = make(&name, true);
        tokio::spawn(async move {
            let mut n = 0;
            loop {
                server.connect().await.unwrap();
                let mut conn = std::mem::replace(&mut server, make(&name, false));
                let mut line = String::new();
                BufReader::new(&mut conn).read_line(&mut line).await.unwrap();
                log.lock().unwrap().push(line.trim().to_string());
                n += 1;
                if n <= drops {
                    continue;
                }
                let answer = format!("{}\n", serde_json::to_string(&Response::ok()).unwrap());
                conn.write_all(answer.as_bytes()).await.unwrap();
                conn.flush().await.unwrap();
            }
        });
        seen
    }

    /// A request the service closed on without answering is sent again once it answers.
    #[tokio::test]
    async fn a_request_that_crossed_the_services_stop_is_sent_again() {
        let name = format!(r"\\.\pipe\kova-resend-test-{}", std::process::id());
        let seen = stand_in(name.clone(), 1);
        let answer = call_on_demand_at(&name, &Request::Status, Duration::from_secs(5)).await.expect("answered the second time");
        assert!(answer.ok);
        let asked: Vec<String> = seen.lock().unwrap().clone();
        assert_eq!(asked, [r#"{"op":"status"}"#, r#"{"op":"hello"}"#, r#"{"op":"status"}"#]);
    }

    /// A request that does not need the service is not sent again, and one with no service
    /// to start on its pipe fails with the reason.
    #[tokio::test]
    async fn only_a_request_that_needs_the_service_is_sent_again() {
        let name = format!(r"\\.\pipe\kova-once-test-{}", std::process::id());
        let seen = stand_in(name.clone(), 1);
        assert!(send(&name, &Request::Status, Duration::from_secs(5)).await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);

        let nobody = format!(r"\\.\pipe\kova-nobody-test-{}", std::process::id());
        let err = call_on_demand_at(&nobody, &Request::Status, Duration::from_secs(5)).await.unwrap_err();
        assert_eq!(err.to_string(), Error::Core(NOT_INSTALLED.into()).to_string());
    }

    /// A refusal arrives with the service's own words, also when it was sent and the pipe
    /// closed before the request got there.
    #[tokio::test]
    async fn a_refused_program_is_told_why() {
        let name = format!(r"\\.\pipe\kova-refusal-test-{}", std::process::id());
        let mut server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
        let next = name.clone();
        tokio::spawn(async move {
            loop {
                server.connect().await.unwrap();
                let mut conn = std::mem::replace(&mut server, ServerOptions::new().create(&next).unwrap());
                let answer = format!("{}\n", serde_json::to_string(&Response::err("Repair it in Settings, TUN mode.")).unwrap());
                conn.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        for _ in 0..20 {
            let err = call_on_demand_at(&name, &Request::Status, Duration::from_secs(5)).await.unwrap_err();
            assert_eq!(err.to_string(), Error::Core("Repair it in Settings, TUN mode.".into()).to_string());
        }
        assert_eq!(ensure_running_at(&name).await, Err("Repair it in Settings, TUN mode.".into()));
    }

    #[test]
    fn only_a_debug_build_takes_another_pipe() {
        let other = || Some(r"\\.\pipe\elsewhere".to_string());
        assert_eq!(pipe_for(true, other()), r"\\.\pipe\elsewhere");
        assert_eq!(pipe_for(false, other()), PIPE_NAME);
        assert_eq!(pipe_for(true, None), PIPE_NAME);
    }

    /// The installed service's pipe passes the check. Needs the service running.
    #[tokio::test]
    #[ignore]
    async fn the_installed_services_pipe_belongs_to_system() {
        let c = super::open_pipe(super::PIPE_NAME).expect("the Kova service runs");
        assert!(super::made_by_system(&c));
        assert!(super::is_the_installed_service(&c), "pipe server {:?}, service {:?}", super::pipe_server_pid(&c), super::start::service_pid());
    }

    /// Windows names the process that serves a pipe, and only that very process passes
    /// for the service; a stopped service has none.
    #[tokio::test]
    async fn only_the_services_process_passes_for_it() {
        let name = format!(r"\\.\pipe\kova-server-pid-test-{}", std::process::id());
        let _server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
        let c = super::open_pipe(&name).unwrap();
        let me = std::process::id();
        assert_eq!(super::pipe_server_pid(&c), Some(me));
        assert!(super::same_process(Some(me), Some(me)));
        for (pipe, service) in [(Some(me), Some(me + 4)), (Some(me), None), (None, None), (None, Some(me))] {
            assert!(!super::same_process(pipe, service), "{pipe:?} {service:?}");
        }
    }

    /// A pipe this account made does not.
    #[tokio::test]
    async fn a_pipe_made_by_a_user_does_not() {
        let name = format!(r"\\.\pipe\kova-test-{}", std::process::id());
        let _server = tokio::net::windows::named_pipe::ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
        let c = super::open_pipe(&name).unwrap();
        assert!(!super::made_by_system(&c) || crate::process::is_elevated());
    }
}
