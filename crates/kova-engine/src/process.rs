//! Running a core as a child process and streaming its output.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::Error;

/// Hide the console window a console-subsystem child would otherwise open on Windows.
pub fn hide_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// Whether Kova runs with the rights TUN mode needs (an elevated token on Windows,
/// root elsewhere).
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
    #[cfg(unix)]
    {
        // Root. On Linux TUN can also run without it, through the copy of Mihomo with
        // network rights (see `tun_linux`).
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(any(windows, unix)))]
    {
        true
    }
}

/// A line of core output.
pub type LineSink = Arc<dyn Fn(&str, &str) + Send + Sync>;

// A hostname in a log can contain arbitrary bytes. Keep draining
// the pipe even then, or the core may die on its next write.
async fn read_lines(stream: impl tokio::io::AsyncRead + Unpin, mut consume: impl FnMut(&str)) {
    let mut lines = BufReader::new(stream).split(b'\n');
    while let Ok(Some(bytes)) = lines.next_segment().await {
        consume(&String::from_utf8_lossy(bytes.strip_suffix(b"\r").unwrap_or(&bytes)));
    }
}

pub struct CoreProcess {
    pub name: &'static str,
    /// None once `stop` has taken it (or, on Unix, `drop` has handed it on).
    child: Option<Child>,
    tail: Arc<Mutex<Vec<String>>>,
    /// `<name>.pid` in the core's folder, so a Kova that crashed can be followed by one
    /// that ends its cores (see [`end_leftovers`]).
    pid_file: std::path::PathBuf,
}

impl CoreProcess {
    /// Start `bin` with `args`. Every output line goes to `sink(name, line)`; the last
    /// lines are also kept so a failed start can be explained.
    pub fn spawn(name: &'static str, bin: &Path, args: &[&str], cwd: &Path, envs: &[(&str, &Path)], sink: LineSink) -> Result<Self, Error> {
        Self::spawn_with_fd(name, bin, args, cwd, envs, sink, None)
    }

    /// Like `spawn`, handing the child the open descriptor `fd` (Android's VPN
    /// interface). It is made inheritable in the child only, just before the core
    /// starts, so no other process Kova starts ever holds it.
    pub fn spawn_with_fd(name: &'static str, bin: &Path, args: &[&str], cwd: &Path, envs: &[(&str, &Path)], sink: LineSink, fd: Option<i32>) -> Result<Self, Error> {
        if !bin.exists() {
            return Err(Error::Core(format!("{name} is not installed")));
        }
        let mut std_cmd = std::process::Command::new(bin);
        std_cmd.args(args).current_dir(cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        for (k, v) in envs {
            std_cmd.env(k, v);
        }
        // Phones and TV boxes are short of memory: past this the Go cores collect garbage
        // sooner instead of growing. A soft limit, so a busy core can still go over it.
        #[cfg(target_os = "android")]
        std_cmd.env("GOMEMLIMIT", "96MiB");
        hide_window(&mut std_cmd);
        #[cfg(unix)]
        if let Some(fd) = fd {
            use std::os::unix::process::CommandExt;
            // Runs in the child between fork and exec.
            unsafe {
                std_cmd.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        #[cfg(not(unix))]
        let _ = fd;
        let mut cmd = Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| Error::Core(format!("could not start {name}: {e}")))?;
        job::adopt(&child);
        let pid_file = cwd.join(format!("{name}.pid"));
        if let Some(pid) = child.id() {
            let _ = std::fs::write(&pid_file, pid.to_string());
        }

        let tail = Arc::new(Mutex::new(Vec::new()));
        for stream in [child.stdout.take().map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|s| Box::new(s) as _)].into_iter().flatten() {
            let sink = sink.clone();
            let tail = tail.clone();
            tokio::spawn(read_lines(stream, move |line| {
                {
                    let mut t = tail.lock().unwrap();
                    t.push(line.to_string());
                    if t.len() > 40 {
                        t.remove(0);
                    }
                }
                sink(name, line);
            }));
        }
        Ok(Self { name, child: Some(child), tail, pid_file })
    }

    #[cfg(windows)]
    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    /// `Some(message)` if the process has already exited.
    pub fn exited(&mut self) -> Option<String> {
        match self.child.as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => Some(format!("{} stopped ({status}). {}", self.name, self.last_error())),
            _ => None,
        }
    }

    /// The most informative recent line, for error messages.
    pub fn last_error(&self) -> String {
        let t = self.tail.lock().unwrap();
        t.iter()
            .rev()
            .find(|l| {
                let l = l.to_ascii_lowercase();
                l.contains("fatal") || l.contains("error") || l.contains("failed") || l.contains("panic")
            })
            .or_else(|| t.last())
            .cloned()
            .unwrap_or_default()
    }

    /// End a temporary helper and wait for it to be reaped.
    pub(crate) async fn kill_and_reap(mut self) -> std::io::Result<()> {
        if let Some(child) = self.child.as_mut() {
            let _ = child.start_kill();
            child.wait().await?;
            self.child = None;
        }
        let _ = std::fs::remove_file(&self.pid_file);
        Ok(())
    }

    /// End the process. On Unix it is asked to quit first (SIGTERM) and given about three
    /// seconds to close its listeners and the TUN device; then it is killed. Windows
    /// kills at once.
    pub async fn stop(mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // SAFETY: plain signal to our own child, which has not been waited for yet.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                if tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await.is_ok() {
                    let _ = std::fs::remove_file(&self.pid_file);
                    return;
                }
            }
            let _ = child.kill().await;
        }
        let _ = std::fs::remove_file(&self.pid_file);
    }
}

/// Unix: a core dropped without `stop` (a connect that was cancelled or failed) is still
/// asked to quit, so it can take down what it set up (TUN routes and firewall rules),
/// and killed after three seconds. `finish_dropped` waits for those.
#[cfg(unix)]
impl Drop for CoreProcess {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let (Some(pid), Ok(rt)) = (child.id(), tokio::runtime::Handle::try_current()) else { return };
        // SAFETY: plain signal to our own child, which has not been waited for yet.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        let _ = std::fs::remove_file(&self.pid_file);
        let task = rt.spawn(async move {
            if tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
        });
        let mut pending = dropped().lock().unwrap();
        pending.retain(|t| !t.is_finished());
        pending.push(task);
    }
}

#[cfg(unix)]
fn dropped() -> &'static Mutex<Vec<tokio::task::JoinHandle<()>>> {
    static DROPPED: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());
    &DROPPED
}

/// Wait until the cores `drop` is ending (Unix) are gone, so a connect that follows a
/// cancelled one doesn't find their ports taken. Nothing to wait for on Windows, where
/// a dropped core is killed at once.
pub async fn finish_dropped() {
    #[cfg(unix)]
    {
        let tasks = std::mem::take(&mut *dropped().lock().unwrap());
        for t in tasks {
            let _ = t.await;
        }
    }
}

/// End cores a previous Kova left running: on Windows they die with Kova (see `job`), but
/// elsewhere a crash leaves them holding the proxy port, and the next connect would fail.
/// Only a process still running one of `bins` is ended, so a reused process number is
/// left alone. Looks for `<core>.pid` files in `dir` and the folders in it.
pub fn end_leftovers(dir: &Path, bins: &[std::path::PathBuf]) {
    let bins = resolved(bins);
    for path in pid_files(dir) {
        #[cfg(unix)]
        if let Some(pid) = core_in(&path, &bins) {
            // SAFETY: plain signal to a process checked to be one of our cores.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            tracing::info!("ended a core left running by a previous Kova (process {pid})");
        }
        #[cfg(not(unix))]
        let _ = &bins;
        let _ = std::fs::remove_file(&path);
    }
}

/// How long [`end_cores`] gives a core to quit, and to take down TUN and its routes and
/// firewall rules: as long as [`CoreProcess::stop`] does, but on Linux less, inside the 3
/// seconds a forced exit has there for its cleanup, which also gives the system proxy back.
#[cfg(unix)]
const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(if cfg!(target_os = "linux") { 2 } else { 3 });

/// For an exit that can't wait for [`CoreProcess::stop`] (on Windows the job ends the
/// cores): ask the cores of the pid files in `dir` that run one of `bins` to quit
/// (SIGTERM). The thread returned, if there are any, kills those still there after
/// `EXIT_GRACE`, whatever the caller does meanwhile; join it before the process ends.
#[cfg(unix)]
pub(crate) fn end_cores(dir: &Path, bins: &[std::path::PathBuf]) -> Option<std::thread::JoinHandle<()>> {
    let bins = resolved(bins);
    let mut cores: Vec<i32> = pid_files(dir).iter().filter_map(|f| core_in(f, &bins)).collect();
    if cores.is_empty() {
        return None;
    }
    for &pid in &cores {
        // SAFETY: plain signal to a process checked to be one of our cores.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    Some(std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + EXIT_GRACE;
        loop {
            // Checked again each time: the number of one that has ended can be reused.
            cores.retain(|&pid| runs_one_of(pid, &bins));
            if cores.is_empty() || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for pid in cores {
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            tracing::warn!("killed a core that did not quit in time (process {pid})");
        }
    }))
}

/// `bins` as [`image_of`] gives a program: with links resolved.
fn resolved(bins: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    bins.iter().map(|b| std::fs::canonicalize(b).unwrap_or_else(|_| b.clone())).collect()
}

/// The `<core>.pid` files in `dir` and the folders in it.
fn pid_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    let mut i = 0;
    while i < dirs.len() && i < 32 {
        if let Ok(entries) = std::fs::read_dir(&dirs[i]) {
            for e in entries.flatten() {
                let path = e.path();
                if path.is_dir() {
                    if dirs.len() < 32 {
                        dirs.push(path);
                    }
                } else if path.extension().is_some_and(|x| x == "pid") {
                    found.push(path);
                }
            }
        }
        i += 1;
    }
    found
}

/// The process the pid file `file` names, if it runs one of `bins`.
#[cfg(unix)]
fn core_in(file: &Path, bins: &[std::path::PathBuf]) -> Option<i32> {
    std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse::<i32>().ok()).filter(|&pid| pid > 1 && runs_one_of(pid, bins))
}

#[cfg(unix)]
fn runs_one_of(pid: i32, bins: &[std::path::PathBuf]) -> bool {
    image_of(pid).is_some_and(|img| bins.contains(&img))
}

/// The program process `pid` runs.
#[cfg(unix)]
fn image_of(pid: i32) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output().ok()?;
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // The path it was started with, which may lead through links (/var on a Mac).
        let resolve = |p: std::path::PathBuf| if p.is_absolute() { std::fs::canonicalize(&p).unwrap_or(p) } else { p };
        (!path.is_empty()).then(|| resolve(std::path::PathBuf::from(path)))
    }
    #[cfg(not(target_os = "macos"))]
    {
        // A binary replaced by an update since reads "<path> (deleted)".
        let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        let text = link.to_string_lossy();
        Some(std::path::PathBuf::from(text.strip_suffix(" (deleted)").unwrap_or(&text)))
    }
}

/// Run a core once to validate a config file. `Ok(())` or the core's complaint.
pub async fn check_config(bin: &Path, args: &[&str], cwd: &Path, envs: &[(&str, &Path)]) -> Result<(), Error> {
    let mut c = std::process::Command::new(bin);
    c.args(args).current_dir(cwd);
    for (k, v) in envs {
        c.env(k, v);
    }
    hide_window(&mut c);
    let mut cmd = Command::from(c);
    // A check that is cancelled half way (a connect given up) must not outlive it.
    cmd.kill_on_drop(true);
    let out = cmd.output().await.map_err(|e| Error::Core(e.to_string()))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let msg = text
        .lines()
        .rev()
        .find(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("error") || l.contains("fatal") || l.contains("failed")
        })
        .unwrap_or(text.lines().last().unwrap_or("unknown error"));
    Err(Error::Config(msg.trim().to_string()))
}

#[cfg(windows)]
mod job {
    //! All cores join one Job Object that kills its members when Kova's last handle
    //! closes, i.e. when Kova exits for any reason, including a crash.
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    struct Job(HANDLE);
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    fn job() -> Option<&'static Job> {
        static JOB: OnceLock<Option<Job>> = OnceLock::new();
        JOB.get_or_init(|| unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(h);
                return None;
            }
            Some(Job(h))
        })
        .as_ref()
    }

    pub fn adopt(child: &tokio::process::Child) {
        let (Some(job), Some(pid)) = (job(), child.id()) else { return };
        unsafe {
            let p = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if !p.is_null() {
                AssignProcessToJobObject(job.0, p);
                CloseHandle(p);
            }
        }
    }
}

#[cfg(not(windows))]
mod job {
    pub fn adopt(_child: &tokio::process::Child) {}
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn malformed_host_bytes_do_not_close_the_log_pipe() {
        let mut lines = Vec::new();
        super::read_lines(&b"first\r\n\xff.example\nlast"[..], |line| lines.push(line.to_string())).await;
        assert_eq!(lines, ["first", "\u{fffd}.example", "last"]);
    }

    /// A core is asked to quit and is gone once `stop` returns.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_stopped_core_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let sink: super::LineSink = std::sync::Arc::new(|_, _| {});
        let path = std::env::var_os("PATH").unwrap_or_default();
        let Some(sleep) = std::env::split_paths(&path).map(|d| d.join("sleep")).find(|p| p.is_file()) else { return };
        let p = super::CoreProcess::spawn("sleeper", &sleep, &["30"], dir.path(), &[], sink).unwrap();
        let pid = p.child.as_ref().unwrap().id().unwrap() as libc::pid_t;
        tokio::time::timeout(std::time::Duration::from_secs(10), p.stop()).await.expect("stops promptly");
        // SAFETY: signal 0 only checks that the process exists.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "the process is gone");
        assert!(!dir.path().join("sleeper.pid").exists());
    }

    /// A core a crashed Kova left behind is ended; its pid file goes either way.
    #[test]
    fn leftover_cores_are_ended() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("main");
        std::fs::create_dir_all(&run).unwrap();
        #[cfg(target_os = "linux")]
        {
            let bin = dir.path().join("mihomo");
            std::fs::copy("/bin/sleep", &bin).unwrap();
            // Another test's child, forked while the copy was being written, can hold it
            // open for a moment ("Text file busy"): try again.
            let mut tries = 0;
            let mut child = loop {
                match std::process::Command::new(&bin).arg("30").spawn() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                        tries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    spawned => break spawned.unwrap(),
                }
            };
            std::fs::write(run.join("mihomo.pid"), child.id().to_string()).unwrap();
            // Another program under the same number is left alone.
            let mut other = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
            std::fs::write(run.join("xray.pid"), other.id().to_string()).unwrap();
            super::end_leftovers(dir.path(), &[bin]);
            assert!(child.wait().unwrap().code().is_none(), "ended by a signal");
            assert!(other.try_wait().unwrap().is_none(), "not one of ours");
            let _ = other.kill();
        }
        std::fs::write(run.join("mihomo.pid"), "1").unwrap();
        super::end_leftovers(dir.path(), &[]);
        assert!(!run.join("mihomo.pid").exists());
    }
}
