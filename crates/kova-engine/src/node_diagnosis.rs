//! Bounded HTTPS transfers through authenticated loopback SOCKS listeners.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

use crate::udp_probe;

pub(crate) const HOST: &str = "speed.cloudflare.com";
const LIMIT: u32 = 32 * 1024;
const SPEED_LIMIT: u32 = 10_000_000;
const SPEED_WINDOW: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosisStatus {
    Ok,
    Dns,
    Refused,
    Handshake,
    Stalled,
    Timeout,
    Failed,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct NodeDiagnosis {
    pub status: DiagnosisStatus,
    pub bytes: u32,
}

impl NodeDiagnosis {
    pub(crate) fn empty(status: DiagnosisStatus) -> Self {
        Self { status, bytes: 0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct NodeSpeed {
    pub status: DiagnosisStatus,
    pub bytes: u32,
    pub mbps: Option<f64>,
}

impl NodeSpeed {
    pub(crate) fn empty(status: DiagnosisStatus) -> Self {
        Self { status, bytes: 0, mbps: None }
    }

    fn measured(bytes: u32, elapsed: Duration) -> Self {
        if elapsed.is_zero() || bytes == 0 {
            return Self { status: DiagnosisStatus::Failed, bytes, mbps: None };
        }
        let mbps = f64::from(bytes) * 8.0 / elapsed.as_secs_f64() / 1_000_000.0;
        Self { status: DiagnosisStatus::Ok, bytes, mbps: Some(mbps) }
    }
}

#[derive(Clone, Copy)]
enum Transfer {
    Diagnosis { deadline: Instant },
    Speed { window: Duration },
}

/// Only a failed outbound dial can explain a proxy EOF. In particular a refusal
/// from the local SOCKS listener says nothing about the selected server.
pub(crate) fn dial_failure(line: &str) -> Option<DiagnosisStatus> {
    let line = line.to_ascii_lowercase();
    let cause = if line.contains("[tcp] dial udp-test-server ") {
        line.split_once(" error: ")?.1
    } else {
        line.split_once("failed to dial ").or_else(|| line.split_once("failed to process outbound traffic"))?.1
    };
    if cause.contains("no such host") || cause.contains("dns resolve failed") || cause.contains("name or service not known") {
        Some(DiagnosisStatus::Dns)
    } else if cause.contains("connection refused") || cause.contains("actively refused") {
        Some(DiagnosisStatus::Refused)
    } else if cause.contains("tls: handshake failure") || cause.contains("tls: failed to verify certificate") || cause.contains("tls handshake failed") {
        Some(DiagnosisStatus::Handshake)
    } else if cause.contains("i/o timeout") || cause.contains("context deadline exceeded") {
        Some(DiagnosisStatus::Timeout)
    } else {
        None
    }
}

fn tls_connector() -> Option<tokio_rustls::TlsConnector> {
    let builder = rustls::ClientConfig::builder_with_provider(rustls::crypto::aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions().ok()?;
    #[cfg(not(target_os = "android"))]
    let verified = {
        use rustls_platform_verifier::BuilderVerifierExt;
        builder.with_platform_verifier().ok()?
    };
    #[cfg(target_os = "android")]
    let verified = {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        let mut roots = rustls::RootCertStore::empty();
        let certs = crate::fetch::android_certificates(|pem| CertificateDer::from_pem_slice(pem).ok());
        if roots.add_parsable_certificates(certs).0 == 0 {
            return None;
        }
        builder.with_root_certificates(roots)
    };
    Some(tokio_rustls::TlsConnector::from(std::sync::Arc::new(verified.with_no_client_auth())))
}

async fn login(mut tcp: TcpStream, proxy: SocketAddrV4, password: &str) -> std::io::Result<TcpStream> {
    udp_probe::validate_listener(&tcp, proxy)?;
    udp_probe::authenticate(&mut tcp, kova_core::options::LOCAL_USER, password).await?;
    Ok(tcp)
}

async fn connect(mut tcp: TcpStream, request: &[u8])
    -> Result<tokio_rustls::client::TlsStream<TcpStream>, DiagnosisStatus>
{
    use DiagnosisStatus::{Failed, Handshake, Refused, Unavailable};
    tcp.write_all(request).await.map_err(|_| Failed)?;
    let mut head = [0; 4];
    tcp.read_exact(&mut head).await.map_err(|_| Failed)?;
    let len = match head {
        [5, 5, 0, _] => return Err(Refused),
        [5, 0, 0, 1] => 6,
        [5, 0, 0, 4] => 18,
        [5, 0, 0, 3] => usize::from(tcp.read_u8().await.map_err(|_| Failed)?) + 2,
        _ => return Err(Failed),
    };
    // Discard BND.ADDR and BND.PORT. Never open a second connection.
    tcp.read_exact(&mut [0; 257][..len]).await.map_err(|_| Failed)?;
    let host = rustls::pki_types::ServerName::try_from(HOST).map_err(|_| Unavailable)?;
    tls_connector().ok_or(Unavailable)?.connect(host, tcp).await.map_err(|err| {
        match err.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
            Some(rustls::Error::AlertReceived(_) | rustls::Error::InvalidCertificate(_)
                | rustls::Error::PeerIncompatible(_) | rustls::Error::NoCertificatesPresented) => Handshake,
            _ => Failed,
        }
    })
}

/// Check a 32 KiB download through the per-run mixed listener pinned to Mihomo's main proxy.
/// Returns Some(true) on success, Some(false) on upstream failure, and None when local
/// setup fails and the caller should skip this sample.
pub(crate) async fn check_stall(port: u16, password: &str) -> Option<bool> {
    check_stall_until(port, password, Instant::now() + Duration::from_secs(10)).await
}

async fn check_stall_until(port: u16, password: &str, deadline: Instant) -> Option<bool> {
    if port == 0 || password.is_empty() {
        return None;
    }
    let proxy = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let local = async {
        let tcp = TcpStream::connect(proxy).await?;
        login(tcp, proxy, password).await
    };
    let tcp = timeout_at(deadline, local).await.ok()?.ok()?;

    // Send the domain through SOCKS so even with TUN active no local lookup is needed.
    let mut request = vec![5, 1, 0, 3, u8::try_from(HOST.len()).ok()?];
    request.extend_from_slice(HOST.as_bytes());
    request.extend_from_slice(&443u16.to_be_bytes());
    let upstream = async {
        let stream = match connect(tcp, &request).await {
            Ok(stream) => stream,
            Err(DiagnosisStatus::Unavailable) => return None,
            Err(_) => return Some(false),
        };
        let result = transfer(stream, Transfer::Diagnosis { deadline }, Duration::from_secs(5)).await;
        Some(result.status == DiagnosisStatus::Ok && result.bytes == LIMIT)
    };
    timeout_at(deadline, upstream).await.unwrap_or(Some(false))
}

pub(crate) async fn download(tcp: TcpStream, proxy: SocketAddrV4, password: &str, target: IpAddr) -> NodeDiagnosis {
    let probe = Transfer::Diagnosis { deadline: Instant::now() + Duration::from_secs(15) };
    let result = run(tcp, proxy, password, target, probe).await;
    NodeDiagnosis { status: result.status, bytes: result.bytes }
}

pub(crate) async fn speed(tcp: TcpStream, proxy: SocketAddrV4, password: &str, target: IpAddr) -> NodeSpeed {
    run(tcp, proxy, password, target, Transfer::Speed { window: SPEED_WINDOW }).await
}

async fn run(tcp: TcpStream, proxy: SocketAddrV4, password: &str, target: IpAddr, probe: Transfer) -> NodeSpeed {
    let setup = async {
        let tcp = login(tcp, proxy, password).await.map_err(|_| DiagnosisStatus::Unavailable)?;
        let request = udp_probe::socks_request([5, 1, 0], SocketAddr::new(target, 443));
        connect(tcp, &request).await
    };
    match timeout(Duration::from_secs(8), setup).await {
        Ok(Ok(stream)) => transfer(stream, probe, Duration::from_secs(5)).await,
        Ok(Err(status)) => NodeSpeed::empty(status),
        Err(_) => NodeSpeed::empty(DiagnosisStatus::Timeout),
    }
}

async fn transfer(stream: impl AsyncRead + AsyncWrite + Unpin, probe: Transfer, idle: Duration) -> NodeSpeed {
    use http_body_util::{BodyExt, Empty};
    use hyper::{Request, StatusCode, body::{Body, Bytes}, client::conn::http1};
    use hyper_util::rt::TokioIo;

    let failed = NodeSpeed::empty(DiagnosisStatus::Failed);
    let Ok((mut sender, connection)) = http1::handshake(TokioIo::new(stream)).await else { return failed };
    let headers_by = Instant::now() + idle;
    let (limit, headers_by) = match probe {
        Transfer::Diagnosis { deadline } => (LIMIT, deadline.min(headers_by)),
        Transfer::Speed { .. } => (SPEED_LIMIT, headers_by),
    };
    let request = Request::get(format!("/__down?bytes={limit}"))
        .header("Host", HOST).header("Accept-Encoding", "identity").header("Connection", "close")
        .body(Empty::<Bytes>::new()).expect("fixed probe request");
    let mut exchange = std::pin::pin!(async {
        let response = match timeout_at(headers_by, sender.send_request(request)).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => return failed,
            Err(_) => return NodeSpeed::empty(DiagnosisStatus::Timeout),
        };
        let size = response.body().size_hint();
        // HTTP/1 gives an exact body size only for a known length. Speed must
        // reject chunked and close-delimited responses before polling the body.
        let valid_size = match probe {
            Transfer::Diagnosis { .. } => size.lower() <= u64::from(LIMIT),
            Transfer::Speed { .. } => size.lower() == u64::from(SPEED_LIMIT) && size.upper() == Some(u64::from(SPEED_LIMIT)),
        };
        if response.status() != StatusCode::OK || !valid_size {
            return failed;
        }
        let mut body = response.into_body();
        // Speed measures payload time only. Diagnosis keeps its original overall deadline.
        let start = Instant::now();
        let deadline = match probe {
            Transfer::Diagnosis { deadline } => deadline,
            Transfer::Speed { window } => start + window,
        };
        let mut last = start;
        let mut bytes = 0;
        let status = loop {
            let until = deadline.min(last + idle);
            let frame = timeout_at(until, body.frame()).await;
            let now = Instant::now();
            match frame {
                Ok(Some(Ok(frame))) if now < until => {
                    let Some(data) = frame.data_ref() else { continue };
                    if data.is_empty() {
                        continue;
                    }
                    if data.len() > (limit - bytes) as usize {
                        break DiagnosisStatus::Failed;
                    }
                    bytes += data.len() as u32;
                    last = now;
                    if bytes == limit {
                        if matches!(probe, Transfer::Speed { .. }) {
                            return NodeSpeed::measured(bytes, now - start);
                        }
                        break DiagnosisStatus::Ok;
                    }
                }
                Err(_) | Ok(Some(Ok(_))) => {
                    if bytes == 0 {
                        break DiagnosisStatus::Timeout;
                    }
                    // An idle timeout or a stopped stream near the end is not a speed sample.
                    if let Transfer::Speed { window } = probe
                        && until == deadline && deadline - last <= Duration::from_secs(1).min(window / 2)
                    {
                        return NodeSpeed::measured(bytes, window);
                    }
                    break DiagnosisStatus::Stalled;
                }
                _ if bytes > 0 => break DiagnosisStatus::Stalled,
                _ => break DiagnosisStatus::Failed,
            }
        };
        NodeSpeed { status, bytes, mbps: None }
    });
    // Drive both halves in this worker so cancellation also drops the TLS stream.
    tokio::select! {
        result = &mut exchange => result,
        _ = connection => exchange.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn only_explicit_dial_errors_explain_an_empty_response() {
        let dial = |cause| dial_failure(&format!("[TCP] dial udp-test-server (match AND/) 127.0.0.1:42 --> 1.1.1.1:443 error: {cause}"));
        assert_eq!(dial("lookup node.invalid: no such host"), Some(DiagnosisStatus::Dns));
        assert_eq!(dial("dial tcp 127.0.0.1:1: connect: connection refused"), Some(DiagnosisStatus::Refused));
        assert_eq!(dial("remote error: tls: handshake failure"), Some(DiagnosisStatus::Handshake));
        assert_eq!(dial_failure("failed to dial tcp:node.invalid:443 > i/o timeout"), Some(DiagnosisStatus::Timeout));
        for cause in ["EOF", "TLS connection reset", "handshake: EOF", "connection aborted"] {
            assert_eq!(dial(cause), None);
        }
        assert_eq!(dial_failure("SOCKS listener: connection refused"), None);
        assert_eq!(serde_json::to_value(NodeDiagnosis::empty(DiagnosisStatus::Dns)).unwrap(), serde_json::json!({"status":"dns","bytes":0}));
    }

    async fn accept_login(listener: TcpListener) -> TcpStream {
        let (mut socket, peer) = listener.accept().await.unwrap();
        assert!(peer.ip().is_loopback());
        let mut greeting = [0; 3];
        socket.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 2]);
        socket.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0; 14];
        socket.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x04kova\x07fixture");
        socket
    }

    async fn accept_domain_request(listener: TcpListener) -> TcpStream {
        let mut socket = accept_login(listener).await;
        socket.write_all(&[1, 0]).await.unwrap();
        let expected = b"\x05\x01\x00\x03\x14speed.cloudflare.com\x01\xbb";
        let mut request = [0; 27];
        socket.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, expected);
        socket
    }

    #[tokio::test]
    async fn stall_check_skips_missing_listener_and_rejected_login() {
        assert_eq!(check_stall(0, "fixture").await, None);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let reject = async {
            let mut socket = accept_login(listener).await;
            socket.write_all(&[1, 1]).await.unwrap();
            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(check_stall(port, "fixture"), reject)
        }).await.unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn stall_check_counts_upstream_refusal_after_domain_connect() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let refuse = async {
            let mut socket = accept_domain_request(listener).await;
            socket.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
        };
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(check_stall(port, "fixture"), refuse)
        }).await.unwrap();
        assert_eq!(result, Some(false));
    }

    #[tokio::test]
    async fn stall_check_counts_a_tls_handshake_timeout_and_closes_the_tunnel() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stall = async {
            let mut socket = accept_domain_request(listener).await;
            socket.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await.unwrap();
            // Never answer the ClientHello. The shared deadline must drop the stream.
            let mut hello = Vec::new();
            socket.read_to_end(&mut hello).await.unwrap();
            assert_eq!(hello.first(), Some(&22));
            assert!(hello.windows(HOST.len()).any(|s| s == HOST.as_bytes()));
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let (result, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(check_stall_until(port, "fixture", deadline), stall)
        }).await.unwrap();
        assert!(Instant::now() >= deadline);
        assert_eq!(result, Some(false));
    }

    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        (client, listener.accept().await.unwrap().0)
    }

    async fn read_request(socket: &mut TcpStream, probe: Transfer) {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            assert!(request.len() < 1024);
            request.push(socket.read_u8().await.unwrap());
        }
        let limit = match probe {
            Transfer::Diagnosis { .. } => 32768,
            Transfer::Speed { .. } => 10000000,
        };
        let request = String::from_utf8(request).unwrap().to_ascii_lowercase();
        assert!(request.starts_with(&format!("get /__down?bytes={limit} http/1.1\r\n")));
        assert!(request.contains("\r\nhost: speed.cloudflare.com\r\n"));
    }

    async fn sample(probe: Transfer, status: &str, length: u32, sent: u32, stall: bool) -> NodeSpeed {
        let (tcp, mut socket) = pair().await;
        let headers = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
        let serve = async move {
            read_request(&mut socket, probe).await;
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(&vec![0; sent as usize]).await.unwrap();
            if !stall {
                socket.shutdown().await.unwrap();
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            result = transfer(tcp, probe, Duration::from_millis(500)) => result,
            _ = serve => unreachable!(),
        }
    }

    async fn fixture(status: &str, length: u32, sent: u32, stall: bool) -> NodeDiagnosis {
        let probe = Transfer::Diagnosis { deadline: Instant::now() + Duration::from_secs(3) };
        let result = sample(probe, status, length, sent, stall).await;
        NodeDiagnosis { status: result.status, bytes: result.bytes }
    }

    #[tokio::test]
    async fn speed_caps_at_ten_decimal_megabytes_and_uses_megabits_per_second() {
        let probe = Transfer::Speed { window: SPEED_WINDOW };
        let result = sample(probe, "200 OK", SPEED_LIMIT, SPEED_LIMIT, false).await;
        assert_eq!((result.status, result.bytes), (DiagnosisStatus::Ok, 10_000_000));
        assert!(result.mbps.is_some_and(|rate| rate.is_finite() && rate > 0.0));
        assert_eq!(NodeSpeed::measured(SPEED_LIMIT, Duration::from_secs(2)).mbps, Some(40.0));
        assert_eq!(NodeSpeed::measured(5_000_000, SPEED_WINDOW).mbps, Some(5.0));
    }

    #[tokio::test]
    async fn speed_requires_exact_declared_length_before_reading_any_body() {
        let probe = Transfer::Speed { window: SPEED_WINDOW };
        for framing in [
            "\r\nx",
            "Transfer-Encoding: chunked\r\n\r\n1\r\nx\r\n",
            "Content-Length: 9999999\r\n\r\nx",
            "Content-Length: 10000001\r\n\r\nx",
        ] {
            let (tcp, mut socket) = pair().await;
            let serve = async {
                read_request(&mut socket, probe).await;
                let response = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{framing}");
                socket.write_all(response.as_bytes()).await.unwrap();
                // Keep the response open. Reading the first byte would produce a stall.
                std::future::pending::<()>().await;
            };
            let result = tokio::select! {
                result = transfer(tcp, probe, Duration::from_millis(500)) => result,
                _ = serve => unreachable!(),
            };
            assert_eq!(result, NodeSpeed::empty(DiagnosisStatus::Failed), "{framing:?}");
        }
    }

    #[tokio::test]
    async fn speed_rejects_redirects_wrong_lengths_truncation_and_stalls() {
        let probe = Transfer::Speed { window: SPEED_WINDOW };
        for (status, length) in [("302 Found", SPEED_LIMIT), ("200 OK", SPEED_LIMIT + 1), ("200 OK", 4096)] {
            assert_eq!(sample(probe, status, length, 0, false).await, NodeSpeed::empty(DiagnosisStatus::Failed));
        }
        for stall in [false, true] {
            let result = sample(probe, "200 OK", SPEED_LIMIT, 4096, stall).await;
            assert_eq!(result, NodeSpeed { status: DiagnosisStatus::Stalled, bytes: 4096, mbps: None });
        }
        assert_eq!(sample(probe, "200 OK", SPEED_LIMIT, 0, true).await, NodeSpeed::empty(DiagnosisStatus::Timeout));
    }

    #[tokio::test]
    async fn speed_measures_an_active_stream_for_the_window_only() {
        let window = Duration::from_millis(400);
        let probe = Transfer::Speed { window };
        let (tcp, mut socket) = pair().await;
        let serve = async {
            read_request(&mut socket, probe).await;
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10000000\r\n\r\n").await.unwrap();
            loop {
                socket.write_all(&[0; 4096]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let start = Instant::now();
        let result = tokio::select! {
            result = transfer(tcp, probe, Duration::from_secs(2)) => result,
            _ = serve => unreachable!(),
        };
        assert!(start.elapsed() >= window);
        assert!(result.bytes > 0 && result.bytes < SPEED_LIMIT);
        assert_eq!(result, NodeSpeed::measured(result.bytes, window));
        // A single burst followed by silence must not pass at the window boundary.
        assert_eq!(sample(probe, "200 OK", SPEED_LIMIT, 4096, true).await.status, DiagnosisStatus::Stalled);
    }

    #[tokio::test]
    async fn dropping_speed_closes_the_stream_without_a_background_download() {
        let (tcp, mut socket) = pair().await;
        let probe = Transfer::Speed { window: SPEED_WINDOW };
        tokio::select! {
            _ = transfer(tcp, probe, Duration::from_secs(5)) => panic!("unexpected completion"),
            _ = read_request(&mut socket, probe) => {}
        }
        assert_eq!(timeout(Duration::from_secs(1), socket.read(&mut [0])).await.unwrap().unwrap(), 0);
    }

    #[tokio::test]
    async fn transfer_reports_only_body_bytes_and_stops_at_the_limit() {
        assert_eq!(fixture("200 OK", LIMIT, LIMIT, false).await, NodeDiagnosis { status: DiagnosisStatus::Ok, bytes: LIMIT });
        assert_eq!(fixture("200 OK", LIMIT + 1, 0, false).await, NodeDiagnosis::empty(DiagnosisStatus::Failed));
        assert_eq!(fixture("302 Found", 0, 0, false).await, NodeDiagnosis::empty(DiagnosisStatus::Failed));
        assert_eq!(fixture("200 OK", LIMIT, 0, false).await, NodeDiagnosis::empty(DiagnosisStatus::Failed));
        assert_eq!(fixture("200 OK", LIMIT, 4096, false).await, NodeDiagnosis { status: DiagnosisStatus::Stalled, bytes: 4096 });
    }

    #[tokio::test]
    async fn no_progress_differs_from_a_stall_after_16_kib() {
        assert_eq!(fixture("200 OK", LIMIT, 0, true).await, NodeDiagnosis::empty(DiagnosisStatus::Timeout));
        assert_eq!(fixture("200 OK", LIMIT, 16384, true).await, NodeDiagnosis { status: DiagnosisStatus::Stalled, bytes: 16384 });
    }
}
