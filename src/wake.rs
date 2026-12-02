//! Wake-on-LAN: waking a sleeping (or switched off) computer through its
//! network card.
//!
//! A sleeping card listens for a "magic packet" (`FF×6` + its MAC ×16, see
//! [`magic_packet`]), sent as a UDP broadcast. Every computer in the LAN gets
//! it, only the card with that MAC wakes. Broadcasts never cross a router,
//! and the relay is out on the internet, so the packet comes from another
//! helper in the same LAN that is awake:
//!
//! 1. While online, a helper reports its cards' MACs and IPv4 networks
//!    (`sysstat::NetIface.mac` / `nets`); the relay keeps them as
//!    [`WakeInfo`] on the `Machine` (saved: needed once it sleeps).
//! 2. "Wake" (`POST /api/machines/{id}/wake`, the administrator or the
//!    computer's owner) → `server::Relay::wake` picks online helpers that
//!    [`reach`] it (same IPv4 network first, else the same public address)
//!    and sends them `AgentMsg::Wake`.
//! 3. They [`send`] the packet: to `255.255.255.255` and the directed
//!    broadcast of every IPv4 network they are in, plus the target's own
//!    networks' broadcasts (`to`, in case a router forwards those).

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

/// UDP port the magic packet goes to ("discard"; 7 is also common, both are sent).
pub const PORTS: [u16; 2] = [9, 7];

/// How long "Waking…" is shown when the computer does not come online.
pub const WAKE_WAIT_SECS: u64 = 180;

/// What the relay remembers to wake a computer (saved with the `Machine`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeInfo {
    /// Its network cards, `aa:bb:cc:dd:ee:ff`.
    pub macs: Vec<String>,
    /// Its IPv4 networks, `192.168.1.20/24`.
    #[serde(default)]
    pub nets: Vec<String>,
    /// Where it reached the relay from (`guard::client_key`: the public IPv4,
    /// or an IPv6 /64): computers behind the same router share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<String>,
}

impl WakeInfo {
    /// From a helper's latest stats; `None` when it told no MAC (older helpers).
    pub fn from_stats(
        stats: &crate::sysstat::SystemStats,
        public: Option<String>,
    ) -> Option<WakeInfo> {
        let mut macs: Vec<String> = Vec::new();
        for m in stats
            .ifaces
            .iter()
            .filter_map(|i| i.mac.as_deref())
            .filter_map(parse_mac)
        {
            let m = format_mac(m);
            if !macs.contains(&m) {
                macs.push(m);
            }
        }
        if macs.is_empty() {
            return None;
        }
        Some(WakeInfo {
            macs,
            nets: own_nets(stats),
            public,
        })
    }

    /// Directed broadcast addresses of its networks.
    pub fn broadcasts(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for b in self.nets.iter().filter_map(|n| broadcast_of(n)) {
            let b = b.to_string();
            if !out.contains(&b) {
                out.push(b);
            }
        }
        out
    }
}

/// Every IPv4 network of a helper's cards (`192.168.1.20/24`).
pub fn own_nets(stats: &crate::sysstat::SystemStats) -> Vec<String> {
    stats
        .ifaces
        .iter()
        .flat_map(|i| i.nets.iter().cloned())
        .collect()
}

/// How a helper that is awake can reach a sleeping computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    /// They share an IPv4 network: the broadcast gets there.
    SameNet,
    /// Different networks behind the same router: may work (one LAN with
    /// several subnets rarely passes broadcasts on).
    SamePublic,
}

/// Can a helper with these networks and public address wake `target`?
pub fn reach(target: &WakeInfo, nets: &[String], public: Option<&str>) -> Option<Reach> {
    let same_net = target.nets.iter().filter_map(|t| network_of(t)).any(|t| {
        nets.iter()
            .filter_map(|n| network_of(n))
            .any(|n| n.1 == t.1 && n.0 == t.0)
    });
    if same_net {
        return Some(Reach::SameNet);
    }
    match (target.public.as_deref(), public) {
        (Some(a), Some(b)) if a == b => Some(Reach::SamePublic),
        _ => None,
    }
}

/// `"aa:bb:cc:dd:ee:ff"` / `"AA-BB-CC-DD-EE-FF"` → bytes. Not all zeros,
/// not a broadcast or multicast address (a card's own address never is).
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (b, p) in mac.iter_mut().zip(&parts) {
        if p.len() != 2 {
            return None;
        }
        *b = u8::from_str_radix(p, 16).ok()?;
    }
    if mac == [0; 6] || mac[0] & 1 == 1 {
        return None;
    }
    Some(mac)
}

/// Lowercase, colons.
pub fn format_mac(mac: [u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// The packet that wakes the card `mac`: 6 × `FF`, then the MAC 16 times.
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut p = [0xffu8; 102];
    for i in 0..16 {
        p[6 + i * 6..12 + i * 6].copy_from_slice(&mac);
    }
    p
}

/// `"192.168.1.20/24"` → (network as a number, prefix length).
fn network_of(net: &str) -> Option<(u32, u8)> {
    let (ip, prefix) = net.split_once('/')?;
    let ip: Ipv4Addr = ip.parse().ok()?;
    let prefix: u8 = prefix.parse().ok()?;
    if prefix == 0 || prefix > 32 {
        return None;
    }
    let mask = u32::MAX << (32 - prefix as u32);
    Some((u32::from(ip) & mask, prefix))
}

/// `"192.168.1.20/24"` → `192.168.1.255`; `None` for /31 and /32 (no broadcast).
pub fn broadcast_of(net: &str) -> Option<Ipv4Addr> {
    let (n, prefix) = network_of(net)?;
    if prefix >= 31 {
        return None;
    }
    Some(Ipv4Addr::from(n | (u32::MAX >> prefix as u32)))
}

/// `"192.168.1.20/24"` → `192.168.1.20`.
fn addr_of(net: &str) -> Option<Ipv4Addr> {
    net.split_once('/')?.0.parse().ok()
}

/// Sends the magic packets for `macs` from this computer (helper side):
/// from each of its IPv4 addresses (`own_nets`) to `255.255.255.255` and that
/// network's broadcast, and to the extra addresses `to`. Returns how many
/// packets went out; an error only when none did.
pub fn send(macs: &[String], to: &[String], own_nets: &[String]) -> Result<usize, String> {
    use std::net::{SocketAddr, UdpSocket};
    let macs: Vec<[u8; 6]> = macs.iter().filter_map(|m| parse_mac(m)).collect();
    if macs.is_empty() {
        return Err("no valid network card address".into());
    }
    let extra: Vec<Ipv4Addr> = to
        .iter()
        .filter_map(|a| a.parse().ok())
        .filter(|a: &Ipv4Addr| !a.is_loopback() && !a.is_unspecified())
        .collect();
    // (bind address, destinations): one socket per own address, so the
    // packet leaves through every card, not just the one with the default route.
    let mut plan: Vec<(Ipv4Addr, Vec<Ipv4Addr>)> = Vec::new();
    for net in own_nets {
        let Some(src) = addr_of(net) else { continue };
        if src.is_loopback() || plan.iter().any(|(s, _)| *s == src) {
            continue;
        }
        let mut dst = vec![Ipv4Addr::BROADCAST];
        dst.extend(broadcast_of(net));
        dst.extend(extra.iter().copied());
        plan.push((src, dst));
    }
    if plan.is_empty() {
        let mut dst = vec![Ipv4Addr::BROADCAST];
        dst.extend(extra.iter().copied());
        plan.push((Ipv4Addr::UNSPECIFIED, dst));
    }
    let mut sent = 0;
    let mut last_err = String::new();
    for (src, mut dst) in plan {
        dst.dedup();
        let sock = match UdpSocket::bind(SocketAddr::from((src, 0)))
            .and_then(|s| s.set_broadcast(true).map(|_| s))
        {
            Ok(s) => s,
            Err(e) => {
                last_err = format!("{src}: {e}");
                continue;
            }
        };
        for d in &dst {
            for port in PORTS {
                for mac in &macs {
                    match sock.send_to(&magic_packet(*mac), SocketAddr::from((*d, port))) {
                        Ok(_) => sent += 1,
                        Err(e) => last_err = format!("{src} → {d}: {e}"),
                    }
                }
            }
        }
    }
    if sent == 0 {
        return Err(if last_err.is_empty() {
            "nothing to send from".into()
        } else {
            last_err
        });
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysstat::{NetIface, SystemStats};

    #[test]
    fn magic_packet_is_six_ff_then_the_mac_sixteen_times() {
        let mac = parse_mac("AA-bb-0c-dd-ee-0F").unwrap();
        assert_eq!(format_mac(mac), "aa:bb:0c:dd:ee:0f");
        let p = magic_packet(mac);
        assert_eq!(&p[..6], &[0xff; 6]);
        for i in 0..16 {
            assert_eq!(&p[6 + i * 6..12 + i * 6], &mac);
        }
        for bad in [
            "",
            "aa:bb:cc:dd:ee",
            "aa:bb:cc:dd:ee:ff:00",
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:00:5e:00:00:01",
            "aa:bb:cc:dd:ee:gg",
            "a:bb:cc:dd:ee:ff",
        ] {
            assert_eq!(parse_mac(bad), None, "{bad}");
        }
    }

    #[test]
    fn networks_and_broadcasts() {
        assert_eq!(
            broadcast_of("192.168.1.20/24"),
            Some(Ipv4Addr::new(192, 168, 1, 255))
        );
        assert_eq!(
            broadcast_of("10.1.2.3/16"),
            Some(Ipv4Addr::new(10, 1, 255, 255))
        );
        assert_eq!(
            broadcast_of("172.16.5.9/22"),
            Some(Ipv4Addr::new(172, 16, 7, 255))
        );
        assert_eq!(broadcast_of("10.0.0.1/32"), None);
        assert_eq!(broadcast_of("10.0.0.1/31"), None);
        assert_eq!(broadcast_of("10.0.0.1"), None);
        assert_eq!(broadcast_of("10.0.0.1/0"), None);
        assert_eq!(broadcast_of("10.0.0.1/33"), None);
    }

    fn info(nets: &[&str], public: Option<&str>) -> WakeInfo {
        WakeInfo {
            macs: vec!["aa:bb:cc:dd:ee:ff".into()],
            nets: nets.iter().map(|s| s.to_string()).collect(),
            public: public.map(str::to_string),
        }
    }

    #[test]
    fn neighbours_in_the_same_network_come_first() {
        let target = info(&["192.168.1.20/24"], Some("203.0.113.7"));
        let nets = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Same network, other address: the broadcast gets there.
        assert_eq!(
            reach(&target, &nets(&["10.0.0.5/8", "192.168.1.77/24"]), None),
            Some(Reach::SameNet)
        );
        // Same numbers, other prefix: not the same network.
        assert_eq!(reach(&target, &nets(&["192.168.1.77/16"]), None), None);
        // Another subnet behind the same router: worth a try.
        assert_eq!(
            reach(&target, &nets(&["192.168.2.5/24"]), Some("203.0.113.7")),
            Some(Reach::SamePublic)
        );
        assert!(Reach::SameNet < Reach::SamePublic);
        // Somewhere else entirely.
        assert_eq!(
            reach(&target, &nets(&["192.168.2.5/24"]), Some("198.51.100.1")),
            None
        );
        assert_eq!(
            reach(&info(&[], None), &nets(&["192.168.1.5/24"]), None),
            None
        );
        assert_eq!(target.broadcasts(), ["192.168.1.255"]);
    }

    #[test]
    fn wake_info_comes_from_the_helpers_cards() {
        let stats = SystemStats {
            ifaces: vec![
                NetIface {
                    name: "eth0".into(),
                    addrs: vec!["192.168.1.20".into()],
                    mac: Some("AA:BB:CC:DD:EE:FF".into()),
                    nets: vec!["192.168.1.20/24".into()],
                },
                NetIface {
                    name: "wg0".into(),
                    addrs: vec!["10.8.0.2".into()],
                    mac: None,
                    nets: vec!["10.8.0.2/32".into()],
                },
                NetIface {
                    name: "eth1".into(),
                    mac: Some("aa:bb:cc:dd:ee:ff".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let w = WakeInfo::from_stats(&stats, Some("203.0.113.7".into())).unwrap();
        assert_eq!(w.macs, ["aa:bb:cc:dd:ee:ff"], "once, lowercase");
        assert_eq!(w.nets, ["192.168.1.20/24", "10.8.0.2/32"]);
        assert_eq!(w.broadcasts(), ["192.168.1.255"]);
        // Older helpers tell no MAC: nothing to wake with.
        assert_eq!(WakeInfo::from_stats(&SystemStats::default(), None), None);
        // Saved state from before: missing fields are fine.
        let old: WakeInfo = serde_json::from_str(r#"{"macs":["aa:bb:cc:dd:ee:ff"]}"#).unwrap();
        assert!(old.nets.is_empty() && old.public.is_none());
    }

    #[test]
    fn nothing_is_sent_without_a_valid_mac() {
        // (Real packets are not sent from tests: they would reach the LAN.)
        assert!(send(&["nonsense".into(), "00:00:00:00:00:00".into()], &[], &[]).is_err());
    }
}
