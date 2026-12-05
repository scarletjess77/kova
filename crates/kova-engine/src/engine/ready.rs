//! Whether Mihomo carries traffic yet. Its controller answers and its proxy port opens
//! before it does: while it loads the providers, which can wait for a download that gets
//! no answer, it closes whatever comes in without a word, and neither the controller nor
//! the log says when that ends. So the config of a connection gets a tunnel from a port
//! of this computer to one Kova holds (see [`ReadyTunnel`]), and Kova looks whether what
//! it sends in arrives.

use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use kova_core::options::ReadyTunnel;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{AbortOnDrop, Engine, Event};

/// How long a connect waits for Mihomo to carry traffic, counted from when its controller
/// answers and its proxy port is open, before it goes on regardless. Mihomo gives the
/// download of a provider 20 s, and loads the server providers before the rule ones.
pub(super) const WAIT: Duration = Duration::from_secs(45);
/// How long a look waits for the tunnel's port to take the connection. (Windows takes
/// longer than this to refuse one.)
const REACH: Duration = Duration::from_secs(1);
/// How long a look waits for the answer: both ends are on this computer.
const ANSWER: Duration = Duration::from_secs(2);
/// After a connect that went on without the answer: how often Kova looks again, and for
/// how long.
const LATER: Duration = Duration::from_secs(1);
const LATER_FOR: Duration = Duration::from_secs(600);

/// The warning of a connect that went on without the answer.
const STILL_LOADING: &str = "Mihomo is still getting ready: sites may not open for a little while";

#[derive(Debug, PartialEq, Eq)]
enum Look {
    /// What went in arrived.
    Carries,
    /// The tunnel's port took the connection, and nothing came back: as Mihomo does
    /// before it carries traffic.
    NotYet,
    /// Something came back that isn't Kova's answer: another program holds the port.
    Stranger,
    /// Nothing took the connection.
    Closed,
}

/// Kova's end of the tunnel of one connection, and the way to look through it. It is kept
/// as long as Mihomo runs, so the tunnel never leads to another program's port.
pub(super) struct Probe {
    tunnel: ReadyTunnel,
    /// What a look sends, and what Kova's end sends back for it.
    question: [u8; 16],
    answer: [u8; 16],
    _listener: AbortOnDrop,
}

/// A listener on a free port of this computer that is none of `taken`.
fn listener_besides(taken: &[u16]) -> Option<std::net::TcpListener> {
    // The ones passed over are held, so the system goes on to others.
    let mut passed = Vec::new();
    while passed.len() <= taken.len() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        if !taken.contains(&l.local_addr().ok()?.port()) {
            return Some(l);
        }
        passed.push(l);
    }
    None
}

impl Probe {
    /// `None` when this computer gives no ports for it: the connect then goes on without
    /// looking. `taken`: the ports chosen for the run, which nothing listens on yet.
    pub(super) async fn new(taken: &[u16]) -> Option<Self> {
        // Kova's end is held for as long as the core runs: on one of those ports it
        // would keep the core from opening it.
        let listener = listener_besides(taken)?;
        listener.set_nonblocking(true).ok()?;
        let listener = TcpListener::from_std(listener).ok()?;
        let target = listener.local_addr().ok()?.port();
        // While `listener` is held, so the two differ.
        let port = listener_besides(taken)?.local_addr().ok()?.port();
        // The question ends a request's head: an HTTP server that got the port (Mihomo's
        // controller in the Kova service picks its own) then says so at once.
        let mut question = uuid::Uuid::new_v4().into_bytes();
        question[12..].copy_from_slice(b"\r\n\r\n");
        let answer = uuid::Uuid::new_v4().into_bytes();
        let serving = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                tokio::spawn(async move {
                    let reply = async {
                        let mut asked = [0; 16];
                        s.read_exact(&mut asked).await?;
                        if asked == question {
                            s.write_all(&answer).await?;
                        }
                        std::io::Result::Ok(())
                    };
                    let _ = tokio::time::timeout(ANSWER, reply).await;
                });
            }
        });
        Some(Self { tunnel: ReadyTunnel { port, target }, question, answer, _listener: AbortOnDrop(Some(serving.abort_handle())) })
    }

    pub(super) fn tunnel(&self) -> ReadyTunnel {
        self.tunnel
    }

    /// Whether Mihomo closes what comes in just now. Without a tunnel to look through
    /// there is no telling, which counts as no.
    pub(super) async fn shut(&self) -> bool {
        self.look().await == Look::NotYet
    }

    async fn look(&self) -> Look {
        let Ok(Ok(mut s)) = tokio::time::timeout(REACH, TcpStream::connect(("127.0.0.1", self.tunnel.port))).await else { return Look::Closed };
        let asked = async {
            s.write_all(&self.question).await?;
            let mut got = [0; 16];
            let mut so_far = 0;
            while so_far < got.len() {
                let more = s.read(&mut got[so_far..]).await?;
                if more == 0 {
                    return Ok(Look::NotYet);
                }
                so_far += more;
                if got[..so_far] != self.answer[..so_far] {
                    return Ok(Look::Stranger);
                }
            }
            std::io::Result::Ok(Look::Carries)
        };
        match tokio::time::timeout(ANSWER, asked).await {
            Ok(Ok(seen)) => seen,
            _ => Look::NotYet,
        }
    }
}

/// How a wait for Mihomo to carry traffic ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Waited {
    Carries,
    /// There is no tunnel to look through (another program has the port, say): nothing
    /// to wait for.
    NoTunnel,
    /// The time is up.
    TooLong,
}

/// A connect waiting for Mihomo, one look at a time, so it can look after the core in
/// between.
pub(super) struct Wait {
    until: Instant,
    /// Looks in a row that nothing took.
    closed: u32,
}

impl Wait {
    pub(super) fn new(at_most: Duration) -> Self {
        Self { until: Instant::now() + at_most, closed: 0 }
    }

    /// Look once. `None`: go on waiting. Only to be called once Mihomo's proxy port is
    /// open: the tunnel's is opened before that one, if at all.
    pub(super) async fn look(&mut self, probe: &Probe) -> Option<Waited> {
        match probe.look().await {
            Look::Carries => return Some(Waited::Carries),
            Look::Stranger => return Some(Waited::NoTunnel),
            // Twice, so one look that a busy computer lost doesn't end the wait.
            Look::Closed => self.closed += 1,
            Look::NotYet => self.closed = 0,
        }
        if self.closed >= 2 {
            return Some(Waited::NoTunnel);
        }
        (Instant::now() >= self.until).then_some(Waited::TooLong)
    }
}

impl Engine {
    /// Wait at most this long for Mihomo to carry traffic. For tests.
    #[doc(hidden)]
    pub fn set_ready_wait(&self, at_most: Duration) {
        self.ready_wait_ms.store(at_most.as_millis() as u64, SeqCst);
    }

    pub(super) fn ready_wait(&self) -> Duration {
        Duration::from_millis(self.ready_wait_ms.load(SeqCst))
    }

    /// For a connect that went on without the answer: the warning to give it, unless it
    /// has one of its own, which stays.
    pub(super) fn warn_not_ready(&self, warning: &mut Option<String>) {
        self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: "Mihomo does not carry traffic yet, most likely still waiting for a provider to download; going on".into() });
        warning.get_or_insert_with(|| STILL_LOADING.into());
    }

    /// Keep looking for the connection `run`, and take its warning back once Mihomo
    /// carries traffic. The task is one of the connection's own.
    pub(super) fn watch_not_ready(&self, run: u64, probe: Arc<Probe>) -> JoinHandle<()> {
        let me = self.me.clone();
        tokio::spawn(async move {
            let give_up = Instant::now() + LATER_FOR;
            while probe.look().await != Look::Carries {
                if Instant::now() >= give_up {
                    return;
                }
                tokio::time::sleep(LATER).await;
            }
            let Some(engine) = me.upgrade() else { return };
            // Held by the connect until its status is set.
            let mut held = engine.run.lock().await;
            let Some(r) = held.as_mut().filter(|r| r.id == run) else { return };
            if r.warning.as_deref() == Some(STILL_LOADING) {
                r.warning = None;
            }
            if engine.status().warning.as_deref() == Some(STILL_LOADING) {
                engine.set_status(|s| s.warning = None);
            }
            engine.emit(Event::Log { source: "kova".into(), level: "info".into(), message: "Mihomo carries traffic now".into() });
        })
    }
}

#[cfg(test)]
mod tests {
    use kova_core::compat::CoreKind;

    use super::*;

    /// What a tunnel's port does with what comes in.
    #[derive(Clone, Copy)]
    enum Tunnel {
        /// Mihomo before it carries traffic.
        Closes,
        /// Mihomo once it does: to the target.
        Carries,
        /// Another program on the port, which sends back what it gets.
        Echoes,
        /// Another that says something of its own and hangs up.
        Greets,
        Silent,
    }

    /// Stand in for the tunnel of `probe` with `does`.
    async fn tunnel(probe: &mut Probe, does: Tunnel) -> JoinHandle<()> {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        probe.tunnel.port = l.local_addr().unwrap().port();
        let target = probe.tunnel.target;
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((mut s, _)) = l.accept().await {
                match does {
                    Tunnel::Closes => drop(s),
                    Tunnel::Carries => {
                        tokio::spawn(async move {
                            let mut to = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                            let _ = tokio::io::copy_bidirectional(&mut s, &mut to).await;
                        });
                    }
                    Tunnel::Echoes => {
                        tokio::spawn(async move {
                            let (mut from, mut to) = s.split();
                            let _ = tokio::io::copy(&mut from, &mut to).await;
                        });
                    }
                    Tunnel::Greets => {
                        tokio::spawn(async move {
                            let _ = s.read(&mut [0; 16]).await;
                            let _ = s.write_all(b"220 hello").await;
                        });
                    }
                    Tunnel::Silent => held.push(s),
                }
            }
        })
    }

    #[tokio::test]
    async fn only_what_arrives_at_kovas_end_counts() {
        let mut probe = Probe::new(&[7890]).await.unwrap();
        assert!(probe.tunnel.port != probe.tunnel.target && probe.tunnel.port != 7890);
        assert!(probe.question.ends_with(b"\r\n\r\n"));
        for (does, seen) in [(Tunnel::Closes, Look::NotYet), (Tunnel::Carries, Look::Carries), (Tunnel::Echoes, Look::Stranger), (Tunnel::Greets, Look::Stranger), (Tunnel::Silent, Look::NotYet)] {
            let stand_in = tunnel(&mut probe, does).await;
            assert_eq!(probe.look().await, seen);
            stand_in.abort();
        }
        // Nothing on the port.
        probe.tunnel.port = super::super::free_port().unwrap();
        assert_eq!(probe.look().await, Look::Closed);
        // Kova's end tells a stranger nothing.
        let mut stranger = TcpStream::connect(("127.0.0.1", probe.tunnel.target)).await.unwrap();
        stranger.write_all(&[7; 16]).await.unwrap();
        let mut got = Vec::new();
        let _ = tokio::time::timeout(ANSWER * 2, stranger.read_to_end(&mut got)).await.expect("closed");
        assert!(got.is_empty());
    }

    #[tokio::test]
    async fn a_wait_ends_with_the_answer_without_a_tunnel_or_in_time() {
        async fn waited(wait: &mut Wait, probe: &Probe) -> Waited {
            loop {
                if let Some(w) = wait.look(probe).await {
                    return w;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let mut probe = Probe::new(&[]).await.unwrap();
        let closes = tunnel(&mut probe, Tunnel::Closes).await;
        let began = Instant::now();
        assert_eq!(waited(&mut Wait::new(Duration::from_millis(300)), &probe).await, Waited::TooLong);
        assert!(began.elapsed() >= Duration::from_millis(300));
        closes.abort();
        let carries = tunnel(&mut probe, Tunnel::Carries).await;
        assert_eq!(waited(&mut Wait::new(WAIT), &probe).await, Waited::Carries);
        carries.abort();
        // Another program on the port is no reason to wait, and neither is a closed one.
        let stranger = tunnel(&mut probe, Tunnel::Echoes).await;
        let mut wait = Wait::new(WAIT);
        assert_eq!(wait.look(&probe).await, Some(Waited::NoTunnel));
        stranger.abort();
        probe.tunnel.port = super::super::free_port().unwrap();
        let began = Instant::now();
        assert_eq!(waited(&mut Wait::new(WAIT), &probe).await, Waited::NoTunnel);
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn the_warning_goes_once_mihomo_carries_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let mut probe = Probe::new(&[]).await.unwrap();
        let closes = tunnel(&mut probe, Tunnel::Closes).await;
        let mut warning = None;
        e.warn_not_ready(&mut warning);
        assert_eq!(warning.as_deref(), Some(STILL_LOADING));
        let mut own = Some("TUN mode needs the Mihomo core".to_string());
        e.warn_not_ready(&mut own);
        assert_eq!(own.as_deref(), Some("TUN mode needs the Mihomo core"));

        crate::engine::drain::tests::connected(&e, None, CoreKind::Mihomo, 60).await;
        let id = e.run.lock().await.as_mut().map(|r| {
            r.warning = warning.clone();
            r.id
        });
        e.set_status(|s| s.warning = warning);
        // Where the tunnel is now, and where it will carry.
        let port = probe.tunnel.port;
        let target = probe.tunnel.target;
        let probe = Arc::new(probe);
        let watching = e.watch_not_ready(id.unwrap(), probe.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(e.status().warning.as_deref(), Some(STILL_LOADING));
        closes.abort();
        let _ = closes.await;
        let l = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut to = TcpStream::connect(("127.0.0.1", target)).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut s, &mut to).await;
            }
        });
        tokio::time::timeout(Duration::from_secs(15), watching).await.expect("the watch ends").unwrap();
        assert_eq!(e.status().warning, None);
        assert_eq!(e.run.lock().await.as_ref().unwrap().warning, None);
    }
}
