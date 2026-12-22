//! One HTTPS exchange with a host's remote port over the pinned
//! client: a fresh connection per request, the request written whole,
//! the reply read by its `Content-Length`, then the connection dropped.
//! std and rustls only; a general HTTP client cannot take the pinned
//! verifier.
//!
//! Each stored address is resolved and its results dialed IPv4 first,
//! each connect given `CONNECT_TIMEOUT`. IPv4 goes first because the
//! host listens on IPv4 only. Nothing but the caller's connect timeout
//! ends a connect to a silent address (spike 30), so a connect has a
//! short one of its own.

use std::cell::Cell;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs as _};
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

use crate::pin::{PIN_MISMATCH, pinned_client};

/// The most a reply body may be; the port caps its own at 1 MiB.
const REPLY_CAP: usize = 2 * 1024 * 1024;

/// How long one read or write may wait, the TLS handshake's included.
pub const TIMEOUT: Duration = Duration::from_secs(20);

/// How long one TCP connect may wait before the next address is
/// tried. Nothing else ends a connect to a silent address; a healthy LAN host answers in well under 100 ms (spike 30).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// A TLS stream to a host, handshaken.
pub type Tls = StreamOwned<ClientConnection, TcpStream>;

/// Why an exchange did not get a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The host showed a key other than the pinned one.
    Pin,
    /// Anything else before the request went out: no route, a refused
    /// connection, a failed handshake.
    Io(String),
    /// The request was written, or partly, and no whole reply came: a
    /// timeout, a cut reply. Whether the host acted on it is unknown.
    Unanswered(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pin => f.write_str(PIN_MISMATCH),
            Self::Io(e) | Self::Unanswered(e) => f.write_str(e),
        }
    }
}

/// A reply: its status and its JSON (null for an empty or non-JSON
/// body).
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub json: serde_json::Value,
    /// The stored address, as given, that answered.
    pub address: String,
}

impl Reply {
    /// The envelope's `body`.
    #[must_use]
    pub fn body(&self) -> &serde_json::Value {
        &self.json["body"]
    }

    /// The refusal's code and message, for a status that is not 2xx.
    #[must_use]
    pub fn error(&self) -> (String, String) {
        let e = &self.json["error"];
        (
            e["code"].as_str().unwrap_or("failed").to_owned(),
            e["message"].as_str().unwrap_or("").to_owned(),
        )
    }

    #[must_use]
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

fn io(e: impl std::fmt::Display) -> Failure {
    let text = e.to_string();
    if text.contains(PIN_MISMATCH) {
        Failure::Pin
    } else {
        Failure::Io(text)
    }
}

/// The resolved addresses of one stored string in the order to dial
/// them: IPv4 first, then IPv6, each family in the resolver's order.
/// An IPv6 link-local address without a scope id is dropped, since it
/// names no interface and cannot be dialed; a scoped one is kept, scope
/// and all, as a fallback.
fn dial_order(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = addrs
        .into_iter()
        .filter(|a| !matches!(a, SocketAddr::V6(v) if v.ip().is_unicast_link_local() && v.scope_id() == 0))
        .collect();
    // A stable sort, so each family keeps its order; `false` (IPv4)
    // sorts before `true`.
    out.sort_by_key(SocketAddr::is_ipv6);
    out
}

/// How a TCP connection is made: `TcpStream::connect_timeout` outside
/// the tests. A trait object, so a test can pass a closure that records
/// what it was asked to dial instead of touching the network.
type Dial<'a> = &'a dyn Fn(&SocketAddr, Duration) -> io::Result<TcpStream>;

/// A TLS connection to the first of `addresses` that answers, pinned
/// to `spki_sha256`, with `timeout` on every read and write and
/// `CONNECT_TIMEOUT` on each connect; and the stored address that
/// answered. When none answers and one was refused with
/// `EHOSTUNREACH`, the app is told (`lan::report`).
pub fn connect(
    addresses: &[String],
    spki_sha256: &str,
    timeout: Duration,
) -> Result<(Tls, String), Failure> {
    let config: Arc<ClientConfig> = pinned_client(spki_sha256).map_err(Failure::Io)?;
    connect_reporting(
        addresses,
        &config,
        timeout,
        &TcpStream::connect_timeout,
        &crate::lan::report,
    )
}

/// `connect_with`, noting an address whose connect failed with
/// `EHOSTUNREACH` (loopback aside: no privacy rule covers it), and
/// handing the last one noted to `report` only if the whole connect
/// failed. The note is a `Cell` because `dial` is an `Fn`, which may
/// only borrow what it captures shared, and a `Cell` can be written
/// through a shared borrow.
fn connect_reporting(
    addresses: &[String],
    config: &Arc<ClientConfig>,
    timeout: Duration,
    dial: Dial<'_>,
    report: &dyn Fn(SocketAddr),
) -> Result<(Tls, String), Failure> {
    let refused: Cell<Option<SocketAddr>> = Cell::new(None);
    let noting = |addr: &SocketAddr, t: Duration| {
        let result = dial(addr, t);
        if let Err(e) = &result
            && e.kind() == io::ErrorKind::HostUnreachable
            && !addr.ip().is_loopback()
        {
            refused.set(Some(*addr));
        }
        result
    };
    let result = connect_with(addresses, config, timeout, &noting);
    if result.is_err()
        && let Some(addr) = refused.get()
    {
        report(addr);
    }
    result
}

/// A TLS connection over `config` to the first of `addresses` that
/// answers, with `timeout` on every read and write and
/// `CONNECT_TIMEOUT` on each connect; and the stored address that
/// answered. Nothing is reported to the app: the app itself calls this
/// for the hosts it paired with, and says the refusal in its own words.
pub fn connect_config(
    addresses: &[String],
    config: &Arc<ClientConfig>,
    timeout: Duration,
) -> Result<(Tls, String), Failure> {
    connect_with(addresses, config, timeout, &TcpStream::connect_timeout)
}

/// One request over `config`, as [`request`] makes it over the pin.
pub fn request_config(
    addresses: &[String],
    config: &Arc<ClientConfig>,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&serde_json::Value>,
) -> Result<Reply, Failure> {
    let (s, address) = connect_config(addresses, config, TIMEOUT)?;
    request_on(s, address, method, path, bearer, body)
}

/// [`request_config`] for a reply that may run to `cap` bytes: a caller
/// that asks for something larger than the port's usual replies.
pub fn request_config_capped(
    addresses: &[String],
    config: &Arc<ClientConfig>,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    cap: usize,
) -> Result<Reply, Failure> {
    let (s, address) = connect_config(addresses, config, TIMEOUT)?;
    exchange(s, address, method, path, bearer, None, cap).map_err(unanswered)
}

/// Once connected, any failure leaves the request's fate unknown.
fn unanswered(e: Failure) -> Failure {
    match e {
        Failure::Io(e) => Failure::Unanswered(e),
        other @ (Failure::Pin | Failure::Unanswered(_)) => other,
    }
}

/// One request on a stream already connected to `address`: a caller
/// that looked at the connection first (the certificate it showed)
/// sends its request on the same one.
pub fn request_on(
    s: Tls,
    address: String,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&serde_json::Value>,
) -> Result<Reply, Failure> {
    exchange(s, address, method, path, bearer, body, REPLY_CAP).map_err(unanswered)
}

/// Every address is tried before a key other than the pinned one is
/// the answer: an address that now reaches another machine must not
/// hide a later one that still reaches the host.
fn connect_with(
    addresses: &[String],
    config: &Arc<ClientConfig>,
    timeout: Duration,
    dial: Dial<'_>,
) -> Result<(Tls, String), Failure> {
    let mut last = Failure::Io("no address".into());
    let mut other_key = false;
    for address in addresses {
        let addrs = match address.to_socket_addrs() {
            Ok(a) => dial_order(a.collect()),
            Err(e) => {
                last = Failure::Io(format!("{address}: {e}"));
                continue;
            }
        };
        if addrs.is_empty() {
            last = Failure::Io(format!("{address}: no address that can be dialed"));
            continue;
        }
        for addr in addrs {
            let tcp = match dial(&addr, CONNECT_TIMEOUT) {
                Ok(tcp) => tcp,
                Err(e) => {
                    last = io(e);
                    continue;
                }
            };
            match handshake(tcp, config, timeout) {
                Ok(tls) => return Ok((tls, address.clone())),
                Err(Failure::Pin) => other_key = true,
                Err(e) => last = e,
            }
        }
    }
    Err(if other_key { Failure::Pin } else { last })
}

fn handshake(
    tcp: TcpStream,
    config: &Arc<ClientConfig>,
    timeout: Duration,
) -> Result<Tls, Failure> {
    tcp.set_read_timeout(Some(timeout)).map_err(io)?;
    tcp.set_write_timeout(Some(timeout)).map_err(io)?;
    // The pin is the identity; the name is never checked.
    let name = ServerName::try_from("localhost").map_err(io)?;
    let conn = ClientConnection::new(Arc::clone(config), name).map_err(io)?;
    let mut s = StreamOwned::new(conn, tcp);
    while s.conn.is_handshaking() {
        s.conn.complete_io(&mut s.sock).map_err(io)?;
    }
    Ok(s)
}

/// One request; `body` is sent as JSON when given.
pub fn request(
    addresses: &[String],
    spki_sha256: &str,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&serde_json::Value>,
) -> Result<Reply, Failure> {
    let (s, address) = connect(addresses, spki_sha256, TIMEOUT)?;
    request_on(s, address, method, path, bearer, body)
}

/// The request written on a connected stream and its reply read, at most
/// `cap` bytes of it.
fn exchange(
    mut s: Tls,
    address: String,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&serde_json::Value>,
    cap: usize,
) -> Result<Reply, Failure> {
    let text = body.map(serde_json::Value::to_string).unwrap_or_default();
    let auth = bearer
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    s.write_all(head.as_bytes()).map_err(io)?;
    s.write_all(text.as_bytes()).map_err(io)?;
    s.flush().map_err(io)?;
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(io)?;
    let status: u16 = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Failure::Io(format!("not an HTTP reply: {:?}", line.trim_end())))?;
    let mut length = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).map_err(io)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((name, value)) = h.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut out = Vec::new();
    match length {
        Some(n) if n > cap => return Err(Failure::Io(format!("a reply of {n} bytes"))),
        Some(n) => {
            out.resize(n, 0);
            reader.read_exact(&mut out).map_err(io)?;
        }
        None => {
            reader.take(cap as u64).read_to_end(&mut out).map_err(io)?;
        }
    }
    let json = serde_json::from_slice(&out).unwrap_or(serde_json::Value::Null);
    Ok(Reply {
        status,
        json,
        address,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV6};

    fn v6(ip: &str, scope: u32) -> SocketAddr {
        SocketAddr::V6(SocketAddrV6::new(
            ip.parse::<Ipv6Addr>().unwrap(),
            1,
            0,
            scope,
        ))
    }

    fn v4(last: u8) -> SocketAddr {
        SocketAddr::new(Ipv4Addr::new(192, 0, 2, last).into(), 1)
    }

    #[test]
    fn dial_order_puts_ipv4_first_and_drops_unscoped_link_local() {
        let out = dial_order(vec![
            v6("fe80::1", 0),
            v6("fe80::2", 7),
            v4(1),
            v6("::1", 0),
            v4(2),
        ]);
        assert_eq!(out, [v4(1), v4(2), v6("fe80::2", 7), v6("::1", 0)]);
        let SocketAddr::V6(scoped) = out[2] else {
            unreachable!()
        };
        assert_eq!(scoped.scope_id(), 7, "the scope survives");
        assert_eq!(
            dial_order(vec![v6("fe80::1", 0), v6("fe80::2", 0)]),
            Vec::<SocketAddr>::new()
        );
    }

    #[test]
    fn each_connect_gets_the_connect_timeout_in_stored_order() {
        let config = pinned_client(&"ab".repeat(32)).unwrap();
        let dialed = RefCell::new(Vec::new());
        let dial = |a: &SocketAddr, t: Duration| -> io::Result<TcpStream> {
            dialed.borrow_mut().push((*a, t));
            Err(io::ErrorKind::TimedOut.into())
        };
        let addresses: Vec<String> = ["192.0.2.1:1", "[fe80::1]:1", "127.0.0.1:2"]
            .map(String::from)
            .into();
        let err = connect_with(&addresses, &config, TIMEOUT, &dial).unwrap_err();
        assert!(matches!(err, Failure::Io(_)));
        assert_eq!(
            *dialed.borrow(),
            [
                ("192.0.2.1:1".parse().unwrap(), CONNECT_TIMEOUT),
                ("127.0.0.1:2".parse().unwrap(), CONNECT_TIMEOUT),
            ]
        );

        dialed.borrow_mut().clear();
        let err = connect_with(&["[fe80::1]:1".into()], &config, TIMEOUT, &dial).unwrap_err();
        assert_eq!(
            err,
            Failure::Io("[fe80::1]:1: no address that can be dialed".into())
        );
        assert_eq!(*dialed.borrow(), Vec::new());
    }

    /// A dial that answers each address from `answers`, a refused
    /// connect for any not listed, and records what `report` was told.
    fn reported(
        addresses: &[&str],
        answers: &dyn Fn(&SocketAddr) -> io::Result<TcpStream>,
    ) -> (Result<(), Failure>, Vec<SocketAddr>) {
        let config = pinned_client(&"ab".repeat(32)).unwrap();
        let told = RefCell::new(Vec::new());
        let addresses: Vec<String> = addresses.iter().map(|a| (*a).to_owned()).collect();
        let dial = |a: &SocketAddr, _: Duration| answers(a);
        let result = connect_reporting(&addresses, &config, TIMEOUT, &dial, &|a| {
            told.borrow_mut().push(a);
        })
        .map(drop);
        (result, told.into_inner())
    }

    fn unreachable(_: &SocketAddr) -> io::Result<TcpStream> {
        Err(io::ErrorKind::HostUnreachable.into())
    }

    #[test]
    fn a_refused_lan_connect_is_reported_once_when_nothing_answers() {
        let (result, told) = reported(&["192.0.2.1:7", "192.0.2.2:7"], &unreachable);
        assert!(result.is_err());
        assert_eq!(told, ["192.0.2.2:7".parse().unwrap()], "one report");
    }

    #[test]
    fn other_errors_and_loopback_are_not_reported() {
        let (_, told) = reported(&["192.0.2.1:7"], &|_| {
            Err(io::ErrorKind::ConnectionRefused.into())
        });
        assert_eq!(told, Vec::new());
        let (_, told) = reported(&["192.0.2.1:7"], &|_| Err(io::ErrorKind::TimedOut.into()));
        assert_eq!(told, Vec::new());
        let (_, told) = reported(&["127.0.0.1:7", "[::1]:7"], &unreachable);
        assert_eq!(told, Vec::new());
    }

    /// A TLS server on loopback with a fresh key, answering one
    /// handshake; and the pin of its key.
    fn tls_server() -> (SocketAddr, String) {
        use rcgen::PublicKeyData as _;
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let pin = crate::pin::sha256_hex(&key.subject_public_key_info());
        let der = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], der.into())
            .unwrap(),
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(config).unwrap();
            let mut s = rustls::StreamOwned::new(conn, tcp);
            while s.conn.is_handshaking() {
                if s.conn.complete_io(&mut s.sock).is_err() {
                    return;
                }
            }
            // Hold the connection until the client has its end.
            let _ = s.read(&mut [0; 1]);
        });
        (addr, pin)
    }

    #[test]
    fn a_refusal_is_not_reported_when_a_later_address_answers() {
        let (server, pin) = tls_server();
        let config = pinned_client(&pin).unwrap();
        let told = RefCell::new(Vec::new());
        let dial = |a: &SocketAddr, t: Duration| {
            if a.ip().is_loopback() {
                TcpStream::connect_timeout(&server, t)
            } else {
                Err(io::ErrorKind::HostUnreachable.into())
            }
        };
        let addresses = ["192.0.2.1:7".to_owned(), server.to_string()];
        let (_, answered) = connect_reporting(&addresses, &config, TIMEOUT, &dial, &|a| {
            told.borrow_mut().push(a);
        })
        .unwrap();
        assert_eq!(answered, server.to_string());
        assert_eq!(*told.borrow(), Vec::new());
    }

    #[test]
    fn a_wrong_key_at_one_address_does_not_hide_the_right_one_at_the_next() {
        let (stranger, _) = tls_server();
        let (server, pin) = tls_server();
        let config = pinned_client(&pin).unwrap();
        let addresses = [stranger.to_string(), server.to_string()];
        let (_, answered) = connect_config(&addresses, &config, TIMEOUT).unwrap();
        assert_eq!(answered, server.to_string());

        let (stranger, _) = tls_server();
        let err = connect_config(
            &[stranger.to_string(), "127.0.0.1:1".into()],
            &config,
            TIMEOUT,
        )
        .unwrap_err();
        assert_eq!(err, Failure::Pin, "another key shown and none pinned");
    }
}
