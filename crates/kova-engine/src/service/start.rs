//! Starting the installed service when it is needed. Asking for its state and starting it
//! are all that is done here: the installer allows signed-in users exactly that.

use std::ffi::OsStr;
use std::future::Future;
use std::time::Duration;

use windows_service::service::{ServiceAccess, ServiceStartType, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use super::{DID_NOT_START, DISABLED, NOT_ALLOWED, NOT_INSTALLED, NOT_THE_SERVICE, Probe, REFUSED, SERVICE_NAME};

/// Starts tried within one wait: one that crosses the service stopping itself may need a
/// second, and a service that keeps ending is not started over and over.
const MAX_STARTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum State {
    Stopped,
    /// Starting, running or stopping: nothing to do but wait.
    Busy,
}

/// Why Windows would not tell the service's state or start it.
#[derive(Debug, Clone)]
pub(super) enum Refusal {
    NotInstalled,
    Denied,
    Disabled,
    Other(String),
}

impl Refusal {
    fn message(self) -> String {
        match self {
            Self::NotInstalled => NOT_INSTALLED.into(),
            Self::Denied => NOT_ALLOWED.into(),
            Self::Disabled => DISABLED.into(),
            Self::Other(e) => format!("Could not start the Kova service. Repair it in Settings, TUN mode ({e})"),
        }
    }
}

/// What starting needs from Windows' service manager; tests stand in for it.
pub(super) trait Control: Clone + Send + 'static {
    fn state(&self) -> Result<State, Refusal>;
    /// A service that is already running or on its way is not an error.
    fn start(&self) -> Result<(), Refusal>;
}

/// The installed service.
#[derive(Clone, Copy)]
pub(super) struct Installed;

fn open(access: ServiceAccess) -> Result<windows_service::service::Service, Refusal> {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).and_then(|m| m.open_service(SERVICE_NAME, access)).map_err(refusal)
}

fn refusal(e: windows_service::Error) -> Refusal {
    match &e {
        windows_service::Error::Winapi(io) => match io.raw_os_error() {
            Some(5) => Refusal::Denied,
            Some(1058) => Refusal::Disabled,
            Some(1060) => Refusal::NotInstalled,
            _ => Refusal::Other(io.to_string()),
        },
        _ => Refusal::Other(e.to_string()),
    }
}

impl Control for Installed {
    fn state(&self) -> Result<State, Refusal> {
        let status = open(ServiceAccess::QUERY_STATUS)?.query_status().map_err(refusal)?;
        Ok(if status.current_state == ServiceState::Stopped { State::Stopped } else { State::Busy })
    }

    fn start(&self) -> Result<(), Refusal> {
        // No arguments: what the service runs is fixed when it is installed.
        match open(ServiceAccess::QUERY_STATUS | ServiceAccess::START)?.start::<&OsStr>(&[]) {
            // ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_CANNOT_ACCEPT_CTRL
            Err(windows_service::Error::Winapi(e)) if matches!(e.raw_os_error(), Some(1056 | 1061)) => Ok(()),
            done => done.map_err(refusal),
        }
    }
}

/// The process the installed service runs in now, as Windows' service manager knows it.
/// Signed-in users may ask that.
pub(super) fn service_pid() -> Option<u32> {
    open(ServiceAccess::QUERY_STATUS).ok()?.query_status().ok()?.process_id
}

/// Whether this account may start the installed service. Opening it to start it only asks
/// Windows for the right; nothing is started.
pub fn may_start() -> bool {
    open(ServiceAccess::QUERY_CONFIG | ServiceAccess::START).ok().and_then(|s| s.query_config().ok()).is_some_and(|c| c.start_type != ServiceStartType::Disabled)
}

async fn blocking<C: Control, T: Send + 'static>(control: &C, f: impl FnOnce(&C) -> Result<T, Refusal> + Send + 'static) -> Result<T, String> {
    let control = control.clone();
    match tokio::task::spawn_blocking(move || f(&control)).await {
        Ok(done) => done.map_err(Refusal::message),
        Err(e) => Err(Refusal::Other(e.to_string()).message()),
    }
}

/// Wait until `answers` says the service does, starting it whenever it is stopped (also
/// after it was seen stopping), for at most `wait`.
pub(super) async fn bring_up<C: Control, F: Future<Output = Probe>>(control: C, mut answers: impl FnMut() -> F, wait: Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + wait;
    let mut starts = 0;
    loop {
        match answers().await {
            Probe::Answers => return Ok(()),
            // The service says why, and how to repair it.
            Probe::Refuses(why) => return Err(why.unwrap_or_else(|| REFUSED.into())),
            // Said as it is: the service could not take the pipe's name from it.
            Probe::NotTheService => return Err(NOT_THE_SERVICE.into()),
            Probe::Silent => {}
        }
        if blocking(&control, C::state).await? == State::Stopped {
            if starts == MAX_STARTS {
                return Err(DID_NOT_START.into());
            }
            starts += 1;
            blocking(&control, C::start).await?;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(DID_NOT_START.into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A service manager that reports `states` in turn, then the last one again.
    #[derive(Clone)]
    struct Fake {
        states: Arc<Mutex<VecDeque<Result<State, Refusal>>>>,
        start: Result<(), Refusal>,
        starts: Arc<Mutex<u32>>,
    }

    impl Fake {
        fn new(states: &[Result<State, Refusal>], start: Result<(), Refusal>) -> Self {
            Self { states: Arc::new(Mutex::new(states.iter().cloned().collect())), start, starts: Default::default() }
        }
        fn started(&self) -> u32 {
            *self.starts.lock().unwrap()
        }
    }

    impl Control for Fake {
        fn state(&self) -> Result<State, Refusal> {
            let mut s = self.states.lock().unwrap();
            if s.len() > 1 { s.pop_front().unwrap() } else { s[0].clone() }
        }
        fn start(&self) -> Result<(), Refusal> {
            *self.starts.lock().unwrap() += 1;
            self.start.clone()
        }
    }

    /// Silent `n` times, then answering.
    fn after(n: u32) -> impl FnMut() -> std::future::Ready<Probe> {
        let mut left = n;
        move || {
            let p = if left == 0 { Probe::Answers } else { Probe::Silent };
            left = left.saturating_sub(1);
            std::future::ready(p)
        }
    }

    const NEVER: u32 = u32::MAX;
    const WAIT: Duration = Duration::from_secs(2);

    #[tokio::test]
    async fn a_service_that_answers_is_left_alone() {
        let f = Fake::new(&[Err(Refusal::Denied)], Err(Refusal::Denied));
        assert_eq!(bring_up(f.clone(), after(0), WAIT).await, Ok(()));
        assert_eq!(f.started(), 0);
    }

    #[tokio::test]
    async fn a_stopped_service_is_started_once_and_waited_for() {
        let f = Fake::new(&[Ok(State::Stopped), Ok(State::Busy)], Ok(()));
        assert_eq!(bring_up(f.clone(), after(3), WAIT).await, Ok(()));
        assert_eq!(f.started(), 1);
    }

    /// One that is stopping (it had nothing to do) is waited for and started again; one
    /// already starting only waited for.
    #[tokio::test]
    async fn a_stopping_service_is_started_once_it_has_stopped() {
        let f = Fake::new(&[Ok(State::Busy), Ok(State::Busy), Ok(State::Stopped), Ok(State::Busy)], Ok(()));
        assert_eq!(bring_up(f.clone(), after(5), WAIT).await, Ok(()));
        assert_eq!(f.started(), 1);

        let f = Fake::new(&[Ok(State::Busy)], Err(Refusal::Denied));
        assert_eq!(bring_up(f.clone(), after(2), WAIT).await, Ok(()), "an old install, still starting with Windows");
        assert_eq!(f.started(), 0);
    }

    #[tokio::test]
    async fn the_reasons_a_service_cannot_be_started_are_told_apart() {
        let none = Fake::new(&[Err(Refusal::NotInstalled)], Ok(()));
        assert_eq!(bring_up(none, after(NEVER), WAIT).await, Err(NOT_INSTALLED.into()));
        for (why, message) in [(Refusal::Denied, NOT_ALLOWED), (Refusal::Disabled, DISABLED)] {
            let f = Fake::new(&[Ok(State::Stopped)], Err(why));
            assert_eq!(bring_up(f.clone(), after(NEVER), WAIT).await, Err(message.into()));
            assert_eq!(f.started(), 1);
        }
        let other = Fake::new(&[Ok(State::Stopped)], Err(Refusal::Other("the disk is gone".into())));
        assert_eq!(bring_up(other, after(NEVER), WAIT).await, Err("Could not start the Kova service. Repair it in Settings, TUN mode (the disk is gone)".into()));
    }

    #[tokio::test]
    async fn a_service_that_never_answers_ends_the_wait() {
        let ending = Fake::new(&[Ok(State::Stopped)], Ok(()));
        assert_eq!(bring_up(ending.clone(), after(NEVER), WAIT).await, Err(DID_NOT_START.into()));
        assert_eq!(ending.started(), MAX_STARTS, "not started over and over");

        let hung = Fake::new(&[Ok(State::Busy)], Ok(()));
        assert_eq!(bring_up(hung, after(NEVER), Duration::from_millis(300)).await, Err(DID_NOT_START.into()));
    }

    #[tokio::test]
    async fn a_service_that_refuses_this_program_is_not_waited_for() {
        let f = Fake::new(&[Ok(State::Busy)], Ok(()));
        assert_eq!(bring_up(f.clone(), || std::future::ready(Probe::Refuses(None)), WAIT).await, Err(REFUSED.into()));
        let why = "The Kova service requires a verified Kova installation. Repair it in Settings, TUN mode.";
        assert_eq!(bring_up(f.clone(), || std::future::ready(Probe::Refuses(Some(why.into()))), WAIT).await, Err(why.into()));
        assert_eq!(f.started(), 0);
    }

    /// Another program on the service's pipe is told as such, not as a service that did
    /// not start and wants installing again.
    #[tokio::test]
    async fn another_program_on_the_pipe_is_told_as_such() {
        let f = Fake::new(&[Ok(State::Stopped)], Ok(()));
        assert_eq!(bring_up(f.clone(), || std::future::ready(Probe::NotTheService), WAIT).await, Err(NOT_THE_SERVICE.into()));
        assert_eq!(f.started(), 0);
    }
}
