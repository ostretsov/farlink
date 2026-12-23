//! **Name lookup that survives broken DNS.** Every connection to the relay
//! (REST via ureq: [`agent`]/[`http`], WebSockets: [`ws_connect`], the
//! direct path's STUN lookup: [`resolve_async`]) goes through [`resolve`]:
//!
//! 1. an IP address in the URL is used as it is;
//! 2. the system resolver (`getaddrinfo`) is asked;
//! 3. if that fails or finds nothing, well-known public DNS servers
//!    ([`PUBLIC_SERVERS`]: Cloudflare, Google, Quad9, OpenDNS) are asked
//!    directly over UDP port 53, all at once, A and AAAA, first answer wins
//!    ([`public_lookup`]);
//! 4. if those can't be reached either, the last addresses this program
//!    found for that name are used ([`remember`], memory only).
//!
//! Why: a computer whose DNS is broken (dead DHCP-given server, captive
//! company resolver, a VPN that went away) would otherwise lose its helper
//! for good, and then nobody can reach it to fix the DNS.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Public resolvers asked when the system's DNS fails (IPv4, port 53).
pub const PUBLIC_SERVERS: [Ipv4Addr; 6] = [
    Ipv4Addr::new(1, 1, 1, 1),
    Ipv4Addr::new(8, 8, 8, 8),
    Ipv4Addr::new(9, 9, 9, 9),
    Ipv4Addr::new(1, 0, 0, 1),
    Ipv4Addr::new(8, 8, 4, 4),
    Ipv4Addr::new(208, 67, 222, 222),
];

/// How long the public servers get to answer.
pub const PUBLIC_TIMEOUT: Duration = Duration::from_secs(3);

/// After the first useful answer, how long to wait for the other record type.
const OTHER_TYPE_GRACE: Duration = Duration::from_millis(150);

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;

fn public_servers() -> Vec<SocketAddr> {
    PUBLIC_SERVERS
        .iter()
        .map(|ip| SocketAddr::new(IpAddr::V4(*ip), 53))
        .collect()
}

/// Where a name is looked up: the system first, then these DNS servers.
#[derive(Clone, Debug)]
pub struct Lookup {
    /// Ask the system resolver first (tests switch it off).
    pub system: bool,
    pub servers: Vec<SocketAddr>,
    pub timeout: Duration,
}

impl Default for Lookup {
    fn default() -> Self {
        Lookup {
            system: true,
            servers: public_servers(),
            timeout: PUBLIC_TIMEOUT,
        }
    }
}

impl Lookup {
    /// Addresses of `host`:`port`, see the module doc for the order.
    pub fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        let mut why = String::new();
        if self.system {
            match (host, port).to_socket_addrs() {
                Ok(found) => {
                    let found: Vec<SocketAddr> = found.collect();
                    if !found.is_empty() {
                        remember(host, &found);
                        return Ok(found);
                    }
                    why = "the system's DNS found no address".into();
                }
                Err(e) => why = format!("the system's DNS failed: {e}"),
            }
        }
        match public_lookup(host, &self.servers, self.timeout) {
            Ok(ips) => {
                log::warn!("{host}: {why}; found {ips:?} via public DNS servers");
                let found: Vec<SocketAddr> = ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                remember(host, &found);
                Ok(found)
            }
            Err(e) => {
                if let Some(ips) = remembered(host) {
                    log::warn!("{host}: {why}; public DNS: {e}; using the last known {ips:?}");
                    return Ok(ips
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, port))
                        .collect());
                }
                Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("could not find the address of {host} ({why}; public DNS: {e})"),
                ))
            }
        }
    }
}

/// [`Lookup::default`]`.resolve`: system DNS, then public DNS servers.
pub fn resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    Lookup::default().resolve(host, port)
}

/// [`resolve`] off the async runtime (getaddrinfo blocks).
pub async fn resolve_async(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    let host = host.to_string();
    tokio::task::spawn_blocking(move || resolve(&host, port))
        .await
        .map_err(io::Error::other)?
}

fn last_known() -> &'static Mutex<HashMap<String, Vec<IpAddr>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Vec<IpAddr>>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

/// Keep the addresses found for `host` (memory only), for when every way
/// of looking it up fails later.
fn remember(host: &str, found: &[SocketAddr]) {
    let ips: Vec<IpAddr> = found.iter().map(SocketAddr::ip).collect();
    last_known()
        .lock()
        .unwrap()
        .insert(host.to_ascii_lowercase(), ips);
}

fn remembered(host: &str) -> Option<Vec<IpAddr>> {
    last_known()
        .lock()
        .unwrap()
        .get(&host.to_ascii_lowercase())
        .filter(|ips| !ips.is_empty())
        .cloned()
}

/// Ask `servers` directly (UDP) for the A and AAAA records of `host`, all
/// at once; IPv4 addresses come first in the answer.
pub fn public_lookup(host: &str, servers: &[SocketAddr], timeout: Duration) -> Result<Vec<IpAddr>> {
    if servers.is_empty() {
        bail!("no DNS servers to ask");
    }
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).context("opening a UDP socket")?;
    let id_a: u16 = rand::random();
    let id_aaaa = id_a.wrapping_add(1);
    let qa = query(id_a, host, TYPE_A)?;
    let qaaaa = query(id_aaaa, host, TYPE_AAAA)?;
    let mut sent = 0;
    let mut last_err = String::new();
    for s in servers {
        for q in [&qa, &qaaaa] {
            match sock.send_to(q, s) {
                Ok(_) => sent += 1,
                Err(e) => last_err = e.to_string(),
            }
        }
    }
    if sent == 0 {
        bail!("could not send to any DNS server: {last_err}");
    }
    let started = Instant::now();
    let mut deadline = started + timeout;
    let (mut v4, mut v6): (Option<Vec<IpAddr>>, Option<Vec<IpAddr>>) = (None, None);
    let mut no_such_name = false;
    let mut buf = [0u8; 1500];
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        sock.set_read_timeout(Some(deadline - now))?;
        let (n, from) = match sock.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            // Windows reports an earlier ICMP "port unreachable" here.
            Err(_) => continue,
        };
        if !servers.contains(&from) {
            continue;
        }
        let (slot, kind) = match parse_answer(&buf[..n], id_a, TYPE_A) {
            Ok(a) => (&mut v4, a),
            Err(_) => match parse_answer(&buf[..n], id_aaaa, TYPE_AAAA) {
                Ok(a) => (&mut v6, a),
                Err(_) => continue,
            },
        };
        match kind {
            Answer::Found(ips) => {
                if slot.as_ref().is_none_or(Vec::is_empty) {
                    *slot = Some(ips);
                }
            }
            Answer::Empty => {
                slot.get_or_insert_with(Vec::new);
            }
            Answer::NoSuchName => no_such_name = true,
        }
        let useful = |s: &Option<Vec<IpAddr>>| s.as_ref().is_some_and(|v| !v.is_empty());
        if v4.is_some() && v6.is_some() {
            break;
        }
        if useful(&v4) || useful(&v6) {
            deadline = deadline.min(Instant::now() + OTHER_TYPE_GRACE);
        }
    }
    let mut ips = v4.unwrap_or_default();
    ips.extend(v6.unwrap_or_default());
    if !ips.is_empty() {
        return Ok(ips);
    }
    if no_such_name {
        bail!("{host} does not exist");
    }
    bail!("no answer within {} s", timeout.as_secs_f32())
}

/// A DNS query packet (recursion desired) for `host`, record type `qtype`.
pub fn query(id: u16, host: &str, qtype: u16) -> Result<Vec<u8>> {
    let mut p = Vec::with_capacity(32 + host.len());
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&[0x01, 0x00]); // recursion desired
    p.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // 1 question
    let name = host.trim_end_matches('.');
    if name.is_empty() || name.len() > 253 {
        bail!("'{host}' is not a host name");
    }
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 || !label.is_ascii() {
            bail!("'{host}' is not a host name");
        }
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.push(0);
    p.extend_from_slice(&qtype.to_be_bytes());
    p.extend_from_slice(&[0, 1]); // class IN
    Ok(p)
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    Found(Vec<IpAddr>),
    /// The name exists but has no records of this type.
    Empty,
    NoSuchName,
}

/// Read a DNS response to query `id`: every A (or AAAA, as `qtype` says)
/// record in its answers (CNAME chains are followed by the server).
pub fn parse_answer(p: &[u8], id: u16, qtype: u16) -> Result<Answer> {
    let be16 = |at: usize| -> Result<u16> {
        p.get(at..at + 2)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
            .ok_or_else(|| anyhow!("short packet"))
    };
    if be16(0)? != id {
        bail!("not our query");
    }
    let flags = be16(2)?;
    if flags & 0x8000 == 0 {
        bail!("not a response");
    }
    match flags & 0x000f {
        0 => {}
        3 => return Ok(Answer::NoSuchName),
        rcode => bail!("server error {rcode}"),
    }
    let questions = be16(4)?;
    let answers = be16(6)?;
    let mut at = 12;
    for _ in 0..questions {
        at = skip_name(p, at)?;
        if be16(at)? != qtype {
            bail!("answer to another question");
        }
        at += 4;
    }
    let mut ips = Vec::new();
    for _ in 0..answers {
        at = skip_name(p, at)?;
        let rtype = be16(at)?;
        let len = be16(at + 8)? as usize;
        let data = p
            .get(at + 10..at + 10 + len)
            .ok_or_else(|| anyhow!("short packet"))?;
        match (rtype, len) {
            (TYPE_A, 4) if qtype == TYPE_A => {
                ips.push(IpAddr::V4(Ipv4Addr::new(
                    data[0], data[1], data[2], data[3],
                )));
            }
            (TYPE_AAAA, 16) if qtype == TYPE_AAAA => {
                let b: [u8; 16] = data.try_into()?;
                ips.push(IpAddr::V6(Ipv6Addr::from(b)));
            }
            _ => {}
        }
        at += 10 + len;
    }
    let ips: Vec<IpAddr> = ips.into_iter().filter(usable).collect();
    Ok(if ips.is_empty() {
        Answer::Empty
    } else {
        Answer::Found(ips)
    })
}

/// 0.0.0.0 is what filtering resolvers answer for "blocked", never a relay.
fn usable(ip: &IpAddr) -> bool {
    !ip.is_unspecified()
}

/// The position right after the (possibly compressed) name at `at`.
fn skip_name(p: &[u8], mut at: usize) -> Result<usize> {
    loop {
        let len = *p.get(at).ok_or_else(|| anyhow!("short packet"))? as usize;
        match len {
            0 => return Ok(at + 1),
            l if l & 0xc0 == 0xc0 => return Ok(at + 2), // pointer ends the name
            l if l <= 63 => at += 1 + l,
            _ => bail!("bad name"),
        }
    }
}

// ---------------------------------------------------------------- ureq

/// ureq resolver: [`Lookup::resolve`] for the URL's host and port.
#[derive(Debug, Default)]
pub struct Resolver(pub Lookup);

impl ureq::unversioned::resolver::Resolver for Resolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri
            .host()
            .ok_or_else(|| ureq::Error::BadUri(format!("{uri}: no host")))?;
        let port = uri
            .port_u16()
            .or_else(|| match uri.scheme_str() {
                Some("https") => Some(443),
                Some("http") => Some(80),
                _ => None,
            })
            .ok_or_else(|| ureq::Error::BadUri(format!("{uri}: unknown port")))?;
        let found = self.0.resolve(host, port).map_err(|e| {
            log::warn!("{e}");
            ureq::Error::HostNotFound
        })?;
        let mut out = ureq::unversioned::resolver::ResolvedSocketAddrs::from_fn(|_| {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        });
        for a in found.into_iter().take(16) {
            out.push(a);
        }
        Ok(out)
    }
}

/// A ureq agent with `config` that looks names up with [`resolve`].
pub fn agent(config: ureq::config::Config) -> ureq::Agent {
    agent_with(config, Lookup::default())
}

pub fn agent_with(config: ureq::config::Config, lookup: Lookup) -> ureq::Agent {
    crate::crypto::init();
    ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::default(),
        Resolver(lookup),
    )
}

/// The shared agent with ureq's default settings (what `ureq::get` uses).
pub fn http() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| agent(ureq::config::Config::default()))
}

// ---------------------------------------------------------- WebSockets

pub type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// `connect_async_with_config(url, None, true)` with the lookup of [`resolve`]
/// (TCP_NODELAY on, like every Farlink WebSocket).
pub async fn ws_connect(
    url: &str,
) -> Result<
    (
        WsStream,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    ws_connect_with(url, Lookup::default()).await
}

pub async fn ws_connect_with(
    url: &str,
    lookup: Lookup,
) -> Result<
    (
        WsStream,
        tokio_tungstenite::tungstenite::handshake::client::Response,
    ),
    tokio_tungstenite::tungstenite::Error,
> {
    use tokio_tungstenite::tungstenite::{
        Error as WsError, client::IntoClientRequest, error::UrlError,
    };
    crate::crypto::init();
    let request = url.into_client_request()?;
    let uri = request.uri();
    let host = uri
        .host()
        .ok_or(WsError::Url(UrlError::NoHostName))?
        .to_string();
    let port = uri
        .port_u16()
        .or_else(|| match uri.scheme_str() {
            Some("wss") => Some(443),
            Some("ws") => Some(80),
            _ => None,
        })
        .ok_or(WsError::Url(UrlError::UnsupportedUrlScheme))?;
    let addrs = tokio::task::spawn_blocking(move || lookup.resolve(&host, port))
        .await
        .map_err(io::Error::other)??;
    let stream = connect_any(&addrs).await?;
    stream.set_nodelay(true)?;
    tokio_tungstenite::client_async_tls_with_config(request, stream, None, None).await
}

/// TCP to the first of `addrs` that answers.
async fn connect_any(addrs: &[SocketAddr]) -> io::Result<tokio::net::TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for a in addrs {
        match tokio::net::TcpStream::connect(a).await {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A DNS server on 127.0.0.1 answering every A question with `v4` (via
    /// a CNAME, with name compression like real servers) and every AAAA
    /// question with `v6`; `None` = name does not exist.
    pub(crate) fn fake_dns(v4: Option<Ipv4Addr>, v6: Option<Ipv6Addr>) -> SocketAddr {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = sock.recv_from(&mut buf) {
                let q = &buf[..n];
                let end = skip_name(q, 12).unwrap();
                let qtype = u16::from_be_bytes([q[end], q[end + 1]]);
                let mut r = q[..end + 4].to_vec();
                r[2] = 0x81;
                r[3] = 0x80;
                let exists = v4.is_some() || v6.is_some();
                if !exists {
                    r[3] = 0x83; // NXDOMAIN
                } else {
                    let mut records: Vec<Vec<u8>> = Vec::new();
                    // CNAME: pointer to the question's name → "x" + pointer.
                    let mut cname = vec![0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 60, 0, 4];
                    cname.extend_from_slice(&[1, b'x', 0xc0, 12]);
                    records.push(cname);
                    let target = (12 + (end + 4 - 12) + 12) as u8; // where "x…" starts
                    match (qtype, v4, v6) {
                        (TYPE_A, Some(ip), _) => {
                            let mut a = vec![0xc0, target, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4];
                            a.extend_from_slice(&ip.octets());
                            records.push(a);
                        }
                        (TYPE_AAAA, _, Some(ip)) => {
                            let mut a = vec![0xc0, target, 0, 28, 0, 1, 0, 0, 0, 60, 0, 16];
                            a.extend_from_slice(&ip.octets());
                            records.push(a);
                        }
                        _ => {}
                    }
                    r[7] = records.len() as u8;
                    for rec in records {
                        r.extend_from_slice(&rec);
                    }
                }
                let _ = sock.send_to(&r, from);
            }
        });
        addr
    }

    /// Never answers.
    fn silent_dns() -> (UdpSocket, SocketAddr) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        let a = s.local_addr().unwrap();
        (s, a)
    }

    fn only(servers: Vec<SocketAddr>) -> Lookup {
        Lookup {
            system: false,
            servers,
            timeout: Duration::from_millis(800),
        }
    }

    #[test]
    fn query_packet_is_well_formed() {
        let q = query(0x1234, "relay.example.com.", TYPE_A).unwrap();
        assert_eq!(&q[..4], &[0x12, 0x34, 0x01, 0x00]);
        assert_eq!(&q[4..6], &[0, 1]);
        assert_eq!(&q[12..], b"\x05relay\x07example\x03com\x00\x00\x01\x00\x01");
        assert!(query(1, "", TYPE_A).is_err());
        assert!(query(1, "a..b", TYPE_A).is_err());
        assert!(query(1, &"x".repeat(64), TYPE_A).is_err());
        assert!(query(1, "пример.рф", TYPE_A).is_err());
    }

    #[test]
    fn answers_are_checked_and_read() {
        let q = query(7, "a.b", TYPE_A).unwrap();
        let mut r = q.clone();
        r[2] = 0x81;
        r[3] = 0x80;
        r[7] = 1;
        r.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4, 10, 1, 2, 3]);
        assert_eq!(
            parse_answer(&r, 7, TYPE_A).unwrap(),
            Answer::Found(vec!["10.1.2.3".parse().unwrap()])
        );
        assert!(parse_answer(&r, 8, TYPE_A).is_err(), "other id");
        assert!(parse_answer(&r, 7, TYPE_AAAA).is_err(), "other question");
        assert!(
            parse_answer(&q, 7, TYPE_A).is_err(),
            "a query, not an answer"
        );
        assert!(
            parse_answer(&r[..r.len() - 2], 7, TYPE_A).is_err(),
            "cut short"
        );
        let mut nx = r.clone();
        nx[3] = 0x83;
        assert_eq!(parse_answer(&nx, 7, TYPE_A).unwrap(), Answer::NoSuchName);
        let mut fail = r.clone();
        fail[3] = 0x82;
        assert!(parse_answer(&fail, 7, TYPE_A).is_err());
        let mut zero = r.clone();
        let n = zero.len();
        zero[n - 4..].copy_from_slice(&[0, 0, 0, 0]);
        assert_eq!(parse_answer(&zero, 7, TYPE_A).unwrap(), Answer::Empty);
    }

    #[test]
    fn public_lookup_follows_cnames_and_gets_both_types() {
        let v6: Ipv6Addr = "2001:db8::7".parse().unwrap();
        let dns = fake_dns(Some(Ipv4Addr::new(203, 0, 113, 5)), Some(v6));
        let ips = public_lookup("relay.example.com", &[dns], Duration::from_secs(2)).unwrap();
        assert_eq!(
            ips,
            vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)), IpAddr::V6(v6)]
        );
    }

    #[test]
    fn an_ipv4_only_name_answers_quickly() {
        let dns = fake_dns(Some(Ipv4Addr::new(203, 0, 113, 6)), None);
        let t = Instant::now();
        let ips = public_lookup("v4.example.com", &[dns], Duration::from_secs(3)).unwrap();
        assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 6))]);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    #[test]
    fn a_dead_server_does_not_stop_a_working_one() {
        let (_keep, dead) = silent_dns();
        let dns = fake_dns(Some(Ipv4Addr::new(203, 0, 113, 7)), None);
        let ips = public_lookup("x.example.com", &[dead, dns], Duration::from_secs(2)).unwrap();
        assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7))]);
    }

    #[test]
    fn missing_names_and_silence_are_errors() {
        let nx = fake_dns(None, None);
        let e = public_lookup("gone.example.com", &[nx], Duration::from_secs(2)).unwrap_err();
        assert!(e.to_string().contains("does not exist"), "{e}");
        let (_keep, dead) = silent_dns();
        let t = Instant::now();
        let e = public_lookup("x.example.com", &[dead], Duration::from_millis(300)).unwrap_err();
        assert!(e.to_string().contains("no answer"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(2));
        assert!(public_lookup("x.example.com", &[], Duration::from_secs(1)).is_err());
    }

    #[test]
    fn ip_addresses_need_no_lookup() {
        let l = only(vec![]);
        assert_eq!(
            l.resolve("10.0.0.9", 80).unwrap(),
            vec!["10.0.0.9:80".parse().unwrap()]
        );
        assert_eq!(
            l.resolve("[::1]", 443).unwrap(),
            vec!["[::1]:443".parse().unwrap()]
        );
    }

    #[test]
    fn falls_back_to_dns_servers_when_the_system_cannot_find_the_name() {
        let dns = fake_dns(Some(Ipv4Addr::new(127, 0, 0, 1)), None);
        // `.invalid` never resolves through the system (RFC 6761).
        let l = Lookup {
            system: true,
            ..only(vec![dns])
        };
        assert_eq!(
            l.resolve("relay-fallback.invalid", 8470).unwrap(),
            vec!["127.0.0.1:8470".parse().unwrap()]
        );
    }

    #[test]
    fn remembers_the_last_addresses_when_everything_fails() {
        let dns = fake_dns(Some(Ipv4Addr::new(203, 0, 113, 9)), None);
        only(vec![dns]).resolve("remembered.invalid", 1).unwrap();
        let (_keep, dead) = silent_dns();
        assert_eq!(
            only(vec![dead]).resolve("Remembered.invalid", 2).unwrap(),
            vec!["203.0.113.9:2".parse().unwrap()]
        );
        let e = only(vec![dead])
            .resolve("never-seen.invalid", 2)
            .unwrap_err();
        assert!(e.to_string().contains("never-seen.invalid"), "{e}");
    }

    /// Asks 1.1.1.1 & co. for real: `cargo test -- --ignored real_public_dns`.
    #[test]
    #[ignore]
    fn real_public_dns() {
        let ips = public_lookup("github.com", &public_servers(), PUBLIC_TIMEOUT).unwrap();
        assert!(ips.iter().any(IpAddr::is_ipv4), "{ips:?}");
        let e = public_lookup("no-such-name.invalid", &public_servers(), PUBLIC_TIMEOUT);
        assert!(e.is_err());
    }

    #[test]
    fn system_names_still_work() {
        assert!(
            resolve("localhost", 80)
                .unwrap()
                .iter()
                .all(|a| a.ip().is_loopback())
        );
    }

    #[test]
    fn ureq_requests_use_the_fallback() {
        use std::io::{Read, Write};
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = http.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = http.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = c.read(&mut buf);
            let _ =
                c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        });
        let dns = fake_dns(Some(Ipv4Addr::LOCALHOST), None);
        let agent = agent_with(ureq::config::Config::default(), only(vec![dns]));
        let body = agent
            .get(&format!("http://relay-http.invalid:{port}/api/update"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        assert_eq!(body, "ok");
        let (_keep, dead) = silent_dns();
        let agent = agent_with(ureq::config::Config::default(), only(vec![dead]));
        assert!(matches!(
            agent.get("http://nowhere-http.invalid/").call(),
            Err(ureq::Error::HostNotFound)
        ));
    }

    #[tokio::test]
    async fn websockets_use_the_fallback() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(s).await.unwrap();
            ws.send(Message::text("hello")).await.unwrap();
        });
        let dns = fake_dns(Some(Ipv4Addr::LOCALHOST), None);
        let (mut ws, _) = ws_connect_with(
            &format!("ws://relay-ws.invalid:{port}/ws/agent"),
            only(vec![dns]),
        )
        .await
        .unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap(), Message::text("hello"));
        let (_keep, dead) = silent_dns();
        assert!(
            ws_connect_with("ws://nowhere-ws.invalid/", only(vec![dead]))
                .await
                .is_err()
        );
    }
}
