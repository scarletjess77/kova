//! A single bounded HTTPS transfer through the isolated test core.

use std::net::{IpAddr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

use crate::udp_probe;

pub(crate) const HOST: &str = "speed.cloudflare.com";
const LIMIT: u32 = 32 * 1024;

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
    let builder = rustls::ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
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

async fn connect(mut tcp: TcpStream, proxy: SocketAddrV4, password: &str, target: IpAddr)
    -> Result<tokio_rustls::client::TlsStream<TcpStream>, DiagnosisStatus>
{
    use DiagnosisStatus::{Failed, Handshake, Refused, Unavailable};
    udp_probe::validate_listener(&tcp, proxy).map_err(|_| Unavailable)?;
    udp_probe::authenticate(&mut tcp, kova_core::options::LOCAL_USER, password).await.map_err(|_| Unavailable)?;
    let request = udp_probe::socks_request([5, 1, 0], SocketAddr::new(target, 443));
    tcp.write_all(&request).await.map_err(|_| Failed)?;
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

pub(crate) async fn download(tcp: TcpStream, proxy: SocketAddrV4, password: &str, target: IpAddr) -> NodeDiagnosis {
    let deadline = Instant::now() + Duration::from_secs(15);
    match timeout(Duration::from_secs(8), connect(tcp, proxy, password, target)).await {
        Ok(Ok(stream)) => transfer(stream, deadline, Duration::from_secs(5)).await,
        Ok(Err(status)) => NodeDiagnosis::empty(status),
        Err(_) => NodeDiagnosis::empty(DiagnosisStatus::Timeout),
    }
}

async fn transfer(stream: impl AsyncRead + AsyncWrite + Unpin, deadline: Instant, idle: Duration) -> NodeDiagnosis {
    use http_body_util::{BodyExt, Empty};
    use hyper::{Request, StatusCode, body::{Body, Bytes}, client::conn::http1};
    use hyper_util::rt::TokioIo;

    let failed = NodeDiagnosis::empty(DiagnosisStatus::Failed);
    let Ok((mut sender, connection)) = http1::handshake(TokioIo::new(stream)).await else { return failed };
    let request = Request::get(format!("/__down?bytes={LIMIT}"))
        .header("Host", HOST).header("Accept-Encoding", "identity").header("Connection", "close")
        .body(Empty::<Bytes>::new()).expect("fixed probe request");
    let mut exchange = std::pin::pin!(async {
        let response = match timeout_at(deadline.min(Instant::now() + idle), sender.send_request(request)).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => return failed,
            Err(_) => return NodeDiagnosis::empty(DiagnosisStatus::Timeout),
        };
        if response.status() != StatusCode::OK || response.body().size_hint().lower() > u64::from(LIMIT) {
            return failed;
        }
        let mut body = response.into_body();
        let mut bytes = 0;
        let status = loop {
            match timeout_at(deadline.min(Instant::now() + idle), body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    let Some(data) = frame.data_ref() else { continue };
                    if data.len() > (LIMIT - bytes) as usize {
                        break DiagnosisStatus::Failed;
                    }
                    bytes += data.len() as u32;
                    if bytes == LIMIT {
                        break DiagnosisStatus::Ok;
                    }
                }
                Err(_) if bytes == 0 => break DiagnosisStatus::Timeout,
                _ if bytes > 0 => break DiagnosisStatus::Stalled,
                _ => break DiagnosisStatus::Failed,
            }
        };
        NodeDiagnosis { status, bytes }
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
    use std::net::Ipv4Addr;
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

    async fn fixture(status: &str, length: u32, sent: u32, stall: bool) -> NodeDiagnosis {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let headers = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 1024]).await.unwrap();
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(&vec![0; sent as usize]).await.unwrap();
            if stall {
                std::future::pending::<()>().await;
            }
        });
        let tcp = TcpStream::connect(addr).await.unwrap();
        let diagnosis = transfer(tcp, Instant::now() + Duration::from_secs(3), Duration::from_millis(500)).await;
        task.abort();
        diagnosis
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
