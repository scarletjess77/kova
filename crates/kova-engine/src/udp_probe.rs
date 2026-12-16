//! STUN Binding over the temporary core's authenticated SOCKS5 UDP relay.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

pub const STUN_HOST: &str = "stun.cloudflare.com";
pub const STUN_PORT: u16 = 3478;
pub const STUN_ENDPOINT: &str = "stun.cloudflare.com:3478";
pub const REPLY_TIMEOUT_MS: u32 = 2000;

const SAMPLES: usize = 10;
const OVERALL_LIMIT: Duration = Duration::from_secs(10);
const ASSOCIATE_LIMIT: Duration = Duration::from_secs(2);
const SEND_LIMIT: Duration = Duration::from_secs(1);
const REPLY_TIMEOUT: Duration = Duration::from_millis(REPLY_TIMEOUT_MS as u64);
const SAMPLE_GAP: Duration = Duration::from_millis(150);
const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];
const XOR_MAPPED_ADDRESS: [u8; 2] = [0, 0x20];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UdpTestStatus {
    Passed,
    NoReply,
    /// The selected server does not support UDP testing, as determined by the caller.
    Unsupported,
}

#[derive(Debug, Clone, Serialize)]
pub struct UdpTest {
    pub endpoint: String,
    pub status: UdpTestStatus,
    pub sent: u32,
    pub received: u32,
    pub latency_ms: Option<u32>,
    pub timeout_ms: u32,
}

/// Send STUN Binding requests using the core readiness connection and the worker's prebound UDP socket.
/// The caller validates the normalized loopback relay before the UDP socket connects.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn probe(
    mut tcp: TcpStream,
    proxy: SocketAddrV4,
    user: &str,
    password: &str,
    target: SocketAddr,
    endpoint: &str,
    udp: &UdpSocket,
    validate_relay: impl FnOnce(SocketAddrV4) -> bool + Send,
) -> crate::Result<UdpTest> {
    validate_listener(&tcp, proxy)?;
    let client = udp.local_addr()?;
    if client.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) || client.port() == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the UDP probe socket must be bound to 127.0.0.1").into());
    }
    if target.ip().is_unspecified() || target.port() == 0 || matches!(target, SocketAddr::V6(addr) if addr.scope_id() != 0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid STUN endpoint").into());
    }

    let deadline = Instant::now() + OVERALL_LIMIT;
    timeout(ASSOCIATE_LIMIT, associate(&mut tcp, proxy, client.port(), (user, password), udp, validate_relay))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 UDP association timed out"))?
        .map_err(|err| crate::Error::Other(format!("could not set up the SOCKS5 UDP relay: {err}")))?;

    let mut request = socks_request([0, 0, 0], target);
    let target_header_len = request.len();
    request.extend_from_slice(&[0, 1, 0, 0]); // Binding request with zero attributes.
    request.extend_from_slice(&STUN_COOKIE);
    let transaction_offset = request.len();
    request.extend_from_slice(&[0; 12]);

    let rng = SystemRandom::new();
    let mut transactions = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let mut id = [0; 12];
        rng.fill(&mut id)
            .map_err(|_| crate::Error::Other("could not generate a STUN transaction ID".into()))?;
        if transactions.contains(&id) {
            return Err(crate::Error::Other("duplicate STUN transaction ID".into()));
        }
        transactions.push(id);
    }

    let mut sent = 0;
    let mut latencies = Vec::with_capacity(SAMPLES);
    // Keep room for any IPv4 UDP datagram. A truncated datagram could otherwise
    // look like it ended exactly at the STUN message boundary.
    let mut response = vec![0; usize::from(u16::MAX)];
    let mut control = [0; 1];
    tokio::select! {
        biased;
        _ = sleep_until(deadline) => return Err(io::Error::new(io::ErrorKind::TimedOut, "UDP probe timed out before all samples completed").into()),
        // A UDP association ends with its TCP connection. No more data is expected on it.
        control_read = tcp.read(&mut control) => {
            let message = match control_read {
                Ok(0) => "the SOCKS5 UDP relay closed its control connection".into(),
                Ok(_) => "the SOCKS5 UDP relay sent unexpected control data".into(),
                Err(err) => format!("the SOCKS5 UDP relay lost its control connection: {err}"),
            };
            return Err(crate::Error::Other(message));
        }
        samples = async {
            let mut pending = Vec::<([u8; 12], Instant)>::with_capacity(SAMPLES);
            let mut next_send = Instant::now();
            loop {
                let now = Instant::now();
                pending.retain(|(_, sent_at)| now.duration_since(*sent_at) < REPLY_TIMEOUT);
                if sent == SAMPLES && pending.is_empty() {
                    return Ok::<_, io::Error>(());
                }
                if let Some(id) = transactions.get(sent) {
                    request[transaction_offset..].copy_from_slice(id);
                }
                let next_expiry = pending.first().map_or(deadline, |(_, sent_at)| *sent_at + REPLY_TIMEOUT);

                tokio::select! {
                    biased;
                    send = async {
                        sleep_until(next_send).await;
                        timeout_at(next_send + SEND_LIMIT, udp.send(&request)).await
                    }, if sent < SAMPLES => {
                        send.map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "sending a UDP sample to the relay timed out"))??;
                        let sent_at = Instant::now();
                        pending.push((transactions[sent], sent_at));
                        sent += 1;
                        next_send = sent_at + SAMPLE_GAP;
                    }
                    _ = sleep_until(next_expiry), if !pending.is_empty() => {}
                    size = udp.recv(&mut response), if !pending.is_empty() => {
                        let received_at = Instant::now();
                        let packet = &response[..size?];
                        if let Some(index) = pending.iter().position(|(id, sent_at)| {
                            received_at.duration_since(*sent_at) < REPLY_TIMEOUT && binding_reply(packet, &request[..target_header_len], id)
                        }) {
                            let (_, sent_at) = pending.remove(index);
                            latencies.push(received_at.duration_since(sent_at));
                        }
                    }
                }
            }
        } => samples?,
    }

    let (status, latency_ms) = if latencies.is_empty() {
        (UdpTestStatus::NoReply, None)
    } else {
        latencies.sort_unstable();
        let low = latencies[(latencies.len() - 1) / 2];
        let high = latencies[latencies.len() / 2];
        (UdpTestStatus::Passed, Some((low + (high - low) / 2).as_millis() as u32))
    };
    Ok(UdpTest {
        endpoint: endpoint.into(),
        status,
        sent: sent as u32,
        received: latencies.len() as u32,
        latency_ms,
        timeout_ms: REPLY_TIMEOUT_MS,
    })
}

fn socks_length(field: &str) -> io::Result<u8> {
    match u8::try_from(field.len()) {
        Ok(len) if len > 0 => Ok(len),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "SOCKS5 fields must be 1 to 255 bytes")),
    }
}

pub(crate) fn validate_listener(tcp: &TcpStream, proxy: SocketAddrV4) -> io::Result<()> {
    if *proxy.ip() != Ipv4Addr::LOCALHOST || proxy.port() == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the SOCKS5 listener must be on 127.0.0.1"));
    }
    if tcp.peer_addr()? != SocketAddr::V4(proxy) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "the SOCKS5 connection does not match the loopback listener"));
    }
    Ok(())
}

pub(crate) fn socks_request(header: [u8; 3], target: SocketAddr) -> Vec<u8> {
    let mut request = header.to_vec();
    match target.ip() {
        IpAddr::V4(ip) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        IpAddr::V6(ip) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
    }
    request.extend_from_slice(&target.port().to_be_bytes());
    request
}

pub(crate) async fn authenticate(tcp: &mut TcpStream, user: &str, password: &str) -> io::Result<()> {
    let user_len = socks_length(user)?;
    let password_len = socks_length(password)?;
    let mut auth = vec![1, user_len];
    auth.extend_from_slice(user.as_bytes());
    auth.push(password_len);
    auth.extend_from_slice(password.as_bytes());
    let mut reply = [0; 2];
    tcp.write_all(&[5, 1, 2]).await?;
    tcp.read_exact(&mut reply).await?;
    if reply != [5, 2] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the listener did not select SOCKS5 username/password authentication",
        ));
    }
    tcp.write_all(&auth).await?;
    tcp.read_exact(&mut reply).await?;
    if reply != [1, 0] {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the listener rejected SOCKS5 authentication"));
    }
    Ok(())
}

async fn associate(
    tcp: &mut TcpStream,
    proxy: SocketAddrV4,
    client_port: u16,
    login: (&str, &str),
    udp: &UdpSocket,
    validate_relay: impl FnOnce(SocketAddrV4) -> bool + Send,
) -> io::Result<()> {
    authenticate(tcp, login.0, login.1).await?;
    let mut request = [5, 3, 0, 1, 127, 0, 0, 1, 0, 0];
    request[8..].copy_from_slice(&client_port.to_be_bytes());
    tcp.write_all(&request).await?;
    let mut head = [0; 4];
    tcp.read_exact(&mut head).await?;
    if head != [5, 0, 0, 1] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the listener did not accept SOCKS5 UDP ASSOCIATE with an IPv4 relay",
        ));
    }
    let mut bound = [0; 6];
    tcp.read_exact(&mut bound).await?;
    let ip = Ipv4Addr::new(bound[0], bound[1], bound[2], bound[3]);
    let port = u16::from_be_bytes([bound[4], bound[5]]);
    if port == 0 || (ip != *proxy.ip() && !ip.is_unspecified()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the listener advertised an invalid loopback UDP relay address",
        ));
    }
    let relay = SocketAddrV4::new(*proxy.ip(), port);
    if !validate_relay(relay) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the UDP relay failed validation"));
    }
    udp.connect(relay).await
}

fn binding_reply(packet: &[u8], source_header: &[u8], id: &[u8; 12]) -> bool {
    // The source header must match the request's numeric address and port, with RSV and FRAG zero.
    let Some([1, 1, len_hi, len_lo, stun @ ..]) = packet.strip_prefix(source_header) else {
        return false;
    };
    let Some(rest) = stun.strip_prefix(&STUN_COOKIE) else { return false };
    let Some(mut attrs) = rest.strip_prefix(id) else { return false };
    let len = usize::from(u16::from_be_bytes([*len_hi, *len_lo]));
    if len != attrs.len() || !len.is_multiple_of(4) {
        return false;
    }

    let mut has_mapping = false;
    while let [type_hi, type_lo, len_hi, len_lo, value @ ..] = attrs {
        let len = usize::from(u16::from_be_bytes([*len_hi, *len_lo]));
        let Some((padded_value, next)) = value.split_at_checked(len.next_multiple_of(4)) else {
            return false;
        };
        if [*type_hi, *type_lo] == XOR_MAPPED_ADDRESS && !has_mapping {
            if !valid_mapped_address(&padded_value[..len], id) {
                return false;
            }
            has_mapping = true;
        }
        attrs = next;
    }
    attrs.is_empty() && has_mapping
}

fn valid_mapped_address(value: &[u8], id: &[u8; 12]) -> bool {
    let (port, addr) = match value {
        [_, 1, hi, lo, addr @ ..] if addr.len() == 4 => ([*hi, *lo], addr),
        [_, 2, hi, lo, addr @ ..] if addr.len() == 16 => ([*hi, *lo], addr),
        _ => return false,
    };
    // An XOR-encoded address equals its mask only when the decoded address is unspecified.
    port != STUN_COOKIE[..2] && addr.iter().copied().ne(STUN_COOKIE.into_iter().chain(id.iter().copied()).take(addr.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;
    use tokio::time::sleep;

    const USER: &str = "local-user";
    const PASSWORD: &str = "test-password";
    const TARGET: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), STUN_PORT));
    const TARGET_HEADER: [u8; 10] = [0, 0, 0, 1, 192, 0, 2, 1, 0x0d, 0x96];

    async fn listener() -> (TcpListener, SocketAddrV4) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let std::net::SocketAddr::V4(addr) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        (listener, addr)
    }

    async fn listener_with_relay() -> (TcpListener, SocketAddrV4, UdpSocket) {
        // Keep rejected TCP ports reserved so each attempt gets a different port.
        let mut reserved = Vec::new();
        for _ in 0..32 {
            let (listener, proxy) = listener().await;
            match UdpSocket::bind(proxy).await {
                Ok(relay) => return (listener, proxy, relay),
                // Windows can report an occupied or reserved UDP port as PermissionDenied.
                Err(err)
                    if err.kind() == io::ErrorKind::AddrInUse
                        || (cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied) =>
                {
                    reserved.push(listener);
                }
                Err(err) => panic!("could not bind the test relay: {err}"),
            }
        }
        panic!("could not find a shared TCP and UDP port for the test relay");
    }

    async fn accept_associate(listener: TcpListener) -> (TcpStream, SocketAddrV4) {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut greeting = [0; 3];
        tcp.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 2]);
        tcp.write_all(&[5, 2]).await.unwrap();
        assert_eq!(tcp.read_u8().await.unwrap(), 1);
        for field in [USER, PASSWORD] {
            let len = tcp.read_u8().await.unwrap();
            let mut value = vec![0; usize::from(len)];
            tcp.read_exact(&mut value).await.unwrap();
            assert_eq!(value, field.as_bytes());
        }
        tcp.write_all(&[1, 0]).await.unwrap();
        let mut request = [0; 10];
        tcp.read_exact(&mut request).await.unwrap();
        assert_eq!(request[..8], [5, 3, 0, 1, 127, 0, 0, 1]);
        let port = u16::from_be_bytes([request[8], request[9]]);
        assert_ne!(port, 0);
        (tcp, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    enum StubReplies {
        Immediate,
        Delayed,
        Invalid,
    }

    async fn stub_relay(listener: TcpListener, relay: UdpSocket, expected_client: SocketAddr, replies: StubReplies) {
        let relay = Arc::new(relay);
        let (mut tcp, client) = accept_associate(listener).await;
        assert_eq!(SocketAddr::V4(client), expected_client);
        let other_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let advertised_ip = if matches!(replies, StubReplies::Invalid) {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        };
        let mut bound = vec![5, 0, 0, 1];
        bound.extend_from_slice(&advertised_ip.octets());
        bound.extend_from_slice(&relay.local_addr().unwrap().port().to_be_bytes());
        tcp.write_all(&bound).await.unwrap();

        let mut request = [0; 512];
        let mut seen = Vec::new();
        let mut delayed = JoinSet::new();
        for index in 0..SAMPLES {
            let (len, from) = relay.recv_from(&mut request).await.unwrap();
            assert_eq!(from, client.into());
            let stun = TARGET_HEADER.len();
            assert_eq!(request[..stun], TARGET_HEADER);
            assert_eq!(&request[stun..stun + 8], &[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
            let id: [u8; 12] = request[stun + 8..len].try_into().unwrap();
            assert!(!seen.contains(&id));
            seen.push(id);

            // The first sample is lost or answered after its deadline.
            if index == 0 && !matches!(replies, StubReplies::Delayed) {
                continue;
            }
            let mut reply = TARGET_HEADER.to_vec();
            reply.extend_from_slice(&[1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42]);
            reply.extend_from_slice(&id);
            // XOR-MAPPED-ADDRESS for 198.51.100.20:3478.
            reply.extend_from_slice(&[0, 0x20, 0, 8, 0, 1, 0x2c, 0x84, 0xe7, 0x21, 0xc0, 0x56]);
            match replies {
                StubReplies::Immediate => {
                    relay.send_to(&reply, client).await.unwrap();
                }
                StubReplies::Delayed => {
                    // Stagger replies so some arrive out of order while later samples are in flight.
                    let delay_ms = match index {
                        0 => 2100,
                        index if index.is_multiple_of(2) => 825,
                        _ => 1100,
                    };
                    let relay = Arc::clone(&relay);
                    delayed.spawn(async move {
                        sleep(Duration::from_millis(delay_ms)).await;
                        relay.send_to(&reply, client).await.unwrap();
                        if index == 1 {
                            relay.send_to(&reply, client).await.unwrap();
                        }
                    });
                }
                StubReplies::Invalid => {
                    // A correct reply from a different UDP port must be filtered out.
                    other_socket.send_to(&reply, client).await.unwrap();
                    // Alter FRAG, source IP, source port, response type, cookie, ID and mapped-address type, length or family.
                    for offset in [2, 7, 9, stun, stun + 4, stun + 19, stun + 21, stun + 23, stun + 25] {
                        reply[offset] ^= 1;
                        relay.send_to(&reply, client).await.unwrap();
                        reply[offset] ^= 1;
                    }
                    // An extra byte is inconsistent with the STUN length in the header.
                    reply.push(0);
                    relay.send_to(&reply, client).await.unwrap();
                }
            }
        }
        delayed.join_all().await;
        assert_eq!(tcp.read(&mut [0; 1]).await.unwrap(), 0);
    }

    async fn loopback_udp() -> UdpSocket {
        UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
    }

    async fn probe_with_stub(replies: StubReplies, endpoint: &str, different_port: bool) -> UdpTest {
        let (listener, proxy, same_port_udp) = listener_with_relay().await;
        let relay_udp = if different_port { loopback_udp().await } else { same_port_udp };
        let expected_relay = relay_udp.local_addr().unwrap();
        assert_eq!(expected_relay.port() != proxy.port(), different_port);
        let udp = loopback_udp().await;
        let tcp = TcpStream::connect(proxy).await.unwrap();
        let relay = tokio::spawn(stub_relay(listener, relay_udp, udp.local_addr().unwrap(), replies));
        let result = probe(tcp, proxy, USER, PASSWORD, TARGET, endpoint, &udp, |relay| {
            SocketAddr::V4(relay) == expected_relay
        })
        .await
        .unwrap();
        timeout(Duration::from_secs(1), relay).await.unwrap().unwrap();
        result
    }

    #[tokio::test]
    async fn reports_replies_and_loss_through_the_authenticated_relay() {
        let endpoint = format!("{STUN_HOST}:{STUN_PORT}");
        let result = probe_with_stub(StubReplies::Immediate, &endpoint, false).await;
        assert_eq!(result.endpoint, STUN_ENDPOINT);
        assert_eq!(result.status, UdpTestStatus::Passed);
        assert_eq!((result.sent, result.received), (10, 9));
        assert!(result.latency_ms.is_some());
    }

    #[tokio::test]
    async fn accepts_a_validated_relay_on_a_different_port() {
        let result = probe_with_stub(StubReplies::Immediate, STUN_ENDPOINT, true).await;
        assert_eq!(result.status, UdpTestStatus::Passed);
        assert_eq!((result.sent, result.received), (10, 9));
    }

    #[tokio::test]
    async fn counts_slow_out_of_order_replies_once_within_their_sample_windows() {
        let result = probe_with_stub(StubReplies::Delayed, STUN_ENDPOINT, false).await;
        assert_eq!(result.status, UdpTestStatus::Passed);
        assert_eq!((result.sent, result.received, result.timeout_ms), (10, 9, 2000));
        assert!((701..2000).contains(&result.latency_ms.unwrap()));
    }

    #[tokio::test]
    async fn ignores_spoofed_and_malformed_replies_until_the_samples_time_out() {
        let result = probe_with_stub(StubReplies::Invalid, STUN_ENDPOINT, false).await;
        assert_eq!(result.status, UdpTestStatus::NoReply);
        assert_eq!((result.sent, result.received, result.latency_ms), (10, 0, None));
    }

    #[tokio::test]
    async fn rejects_a_relay_outside_the_listener_address() {
        let (listener, proxy) = listener().await;
        let tcp = TcpStream::connect(proxy).await.unwrap();
        let port = proxy.port().to_be_bytes();
        let relay = tokio::spawn(async move {
            let (mut tcp, _) = accept_associate(listener).await;
            tcp.write_all(&[5, 0, 0, 1, 127, 0, 0, 2, port[0], port[1]]).await.unwrap();
        });
        let err = probe(tcp, proxy, USER, PASSWORD, TARGET, STUN_ENDPOINT, &loopback_udp().await, |_| {
            panic!("invalid relay reached the validator")
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid loopback UDP relay address"));
        relay.await.unwrap();
    }

    #[tokio::test]
    async fn same_port_validator_rejects_a_relay_on_a_different_port() {
        let (listener, proxy, _proxy_udp) = listener_with_relay().await;
        let other_udp = loopback_udp().await;
        let other_addr = other_udp.local_addr().unwrap();
        let other_port = other_addr.port().to_be_bytes();
        let tcp = TcpStream::connect(proxy).await.unwrap();
        let relay = tokio::spawn(async move {
            let (mut tcp, _) = accept_associate(listener).await;
            tcp.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, other_port[0], other_port[1]]).await.unwrap();
        });
        let udp = loopback_udp().await;
        let err = probe(tcp, proxy, USER, PASSWORD, TARGET, STUN_ENDPOINT, &udp, |relay| {
            assert_eq!(SocketAddr::V4(relay), other_addr);
            relay == proxy
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("UDP relay failed validation"));
        assert!(udp.peer_addr().is_err());
        relay.await.unwrap();
    }

    #[tokio::test]
    async fn reports_an_authentication_setup_error() {
        let (listener, proxy) = listener().await;
        let tcp = TcpStream::connect(proxy).await.unwrap();
        let relay = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tcp.read_exact(&mut [0; 3]).await.unwrap();
            tcp.write_all(&[5, 0]).await.unwrap();
            assert_eq!(tcp.read(&mut [0; 1]).await.unwrap(), 0);
        });
        let err = probe(tcp, proxy, USER, PASSWORD, TARGET, STUN_ENDPOINT, &loopback_udp().await, |relay| relay == proxy)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("did not select SOCKS5 username/password authentication"));
        timeout(Duration::from_secs(1), relay).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reports_a_relay_that_closes_the_control_connection() {
        let (listener, proxy, _relay_udp) = listener_with_relay().await;
        let port = proxy.port().to_be_bytes();
        let tcp = TcpStream::connect(proxy).await.unwrap();
        let relay = tokio::spawn(async move {
            let (mut tcp, _) = accept_associate(listener).await;
            tcp.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, port[0], port[1]]).await.unwrap();
            tcp.shutdown().await.unwrap();
        });
        let err = probe(tcp, proxy, USER, PASSWORD, TARGET, STUN_ENDPOINT, &loopback_udp().await, |relay| relay == proxy)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("closed its control connection"));
        relay.await.unwrap();
    }

    #[tokio::test]
    async fn times_out_if_the_socks_listener_never_answers() {
        let (listener, proxy) = listener().await;
        let tcp = TcpStream::connect(proxy).await.unwrap();
        let relay = tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            tcp.read_exact(&mut [0; 3]).await.unwrap();
            assert_eq!(tcp.read(&mut [0; 1]).await.unwrap(), 0);
        });
        let err = probe(tcp, proxy, USER, PASSWORD, TARGET, STUN_ENDPOINT, &loopback_udp().await, |relay| relay == proxy)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("UDP association timed out"));
        timeout(Duration::from_secs(1), relay).await.unwrap().unwrap();
    }
}
