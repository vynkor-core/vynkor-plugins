//! Is a device on the LAN right now? Without root:
//!
//! 1. TCP connect to a few ports. A completed handshake *or* a refusal
//!    (RST) means the host answered; a timeout means nothing.
//! 2. The probe makes the kernel resolve the address, so afterwards the
//!    neighbour table (`ip -j neigh`) says `REACHABLE` if the device
//!    answered ARP/NDP — phones in Wi-Fi power save usually still do.
//!
//! With a MAC configured, the device's current IP comes from the neighbour
//! table, and an IP only counts when the table maps it to that MAC (so a
//! DHCP lease reused by another device doesn't fake presence).

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;

use crate::config::{normalize_mac, Device};

/// iPhone lockdownd, common web/companion ports.
pub const PROBE_PORTS: [u16; 4] = [62078, 80, 443, 8009];
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Neigh {
    pub ip: IpAddr,
    pub mac: Option<String>,
    pub states: Vec<String>,
}

impl Neigh {
    pub fn reachable(&self) -> bool {
        self.states.iter().any(|s| s == "REACHABLE")
    }
}

#[async_trait]
pub trait Lan: Send + Sync {
    async fn tcp_alive(&self, ip: IpAddr) -> bool;
    async fn neighbors(&self) -> Result<Vec<Neigh>, String>;
}

pub struct RealLan;

#[async_trait]
impl Lan for RealLan {
    async fn tcp_alive(&self, ip: IpAddr) -> bool {
        let probes = PROBE_PORTS.iter().map(|p| {
            let addr = SocketAddr::new(ip, *p);
            async move {
                match tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(addr))
                    .await
                {
                    Ok(Ok(_)) => true,
                    Ok(Err(e)) => e.kind() == std::io::ErrorKind::ConnectionRefused,
                    Err(_) => false,
                }
            }
        });
        let answered = futures_join(probes).await.into_iter().any(|b| b);
        // macOS keeps no REACHABLE state in its ARP table, so a phone with
        // every port closed is asked with a ping instead
        answered || (cfg!(target_os = "macos") && ping(ip).await)
    }

    #[cfg(target_os = "macos")]
    async fn neighbors(&self) -> Result<Vec<Neigh>, String> {
        let out = command("/usr/sbin/arp", &["-an"]).await?;
        Ok(parse_arp(&String::from_utf8_lossy(&out.stdout)))
    }

    #[cfg(not(target_os = "macos"))]
    async fn neighbors(&self) -> Result<Vec<Neigh>, String> {
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::process::Command::new("ip")
                .args(["-j", "neigh", "show"])
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| "ip neigh timed out".to_string())?
        .map_err(|e| format!("ip neigh: {e} (is iproute2 installed?)"))?;
        if !out.status.success() {
            return Err(format!("ip neigh exited with {}", out.status));
        }
        parse_neigh(&out.stdout)
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
async fn command(bin: &str, args: &[&str]) -> Result<std::process::Output, String> {
    tokio::time::timeout(
        Duration::from_secs(3),
        tokio::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| format!("{bin} timed out"))?
    .map_err(|e| format!("{bin}: {e}"))
}

/// One echo request, answered within a second or not at all.
async fn ping(ip: IpAddr) -> bool {
    let addr = ip.to_string();
    let (bin, args) = match ip {
        IpAddr::V4(_) => ("/sbin/ping", vec!["-c1", "-t1", "-q", addr.as_str()]),
        IpAddr::V6(_) => ("/sbin/ping6", vec!["-c1", "-q", addr.as_str()]),
    };
    command(bin, &args).await.is_ok_and(|o| o.status.success())
}

/// `? (192.168.1.7) at a:1b:2:3c:4d:5e on en0 ifscope [ethernet]`. macOS drops
/// leading zeroes; unanswered entries say `(incomplete)`.
#[cfg(any(target_os = "macos", test))]
pub fn parse_arp(text: &str) -> Vec<Neigh> {
    text.lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once('(')?;
            let (ip, rest) = rest.split_once(") at ")?;
            let raw = rest.split_whitespace().next()?;
            let full: Vec<String> = raw.split(':').map(|o| format!("{o:0>2}")).collect();
            Some(Neigh {
                ip: ip.parse().ok()?,
                mac: normalize_mac(&full.join(":")),
                states: Vec::new(),
            })
        })
        .collect()
}

/// Run futures concurrently (tiny join_all, no futures crate).
async fn futures_join<F: std::future::Future<Output = bool> + Send + 'static>(
    futs: impl Iterator<Item = F>,
) -> Vec<bool> {
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::new();
    for h in handles {
        out.push(h.await.unwrap_or(false));
    }
    out
}

pub fn parse_neigh(json: &[u8]) -> Result<Vec<Neigh>, String> {
    let v: serde_json::Value =
        serde_json::from_slice(json).map_err(|e| format!("ip -j neigh: {e}"))?;
    Ok(v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| {
                    Some(Neigh {
                        ip: e["dst"].as_str()?.parse().ok()?,
                        mac: e["lladdr"].as_str().and_then(normalize_mac),
                        states: e["state"]
                            .as_array()
                            .map(|s| {
                                s.iter()
                                    .filter_map(|x| x.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default())
}

/// Probe one device; `Some(ip)` when it answered. `hint` is the IP this
/// device's MAC had last time: once a device goes away the kernel drops the
/// MAC from its table, so without the hint it could never be probed again.
pub async fn seen(
    lan: &dyn Lan,
    dev: &Device,
    hint: Option<IpAddr>,
) -> Result<Option<IpAddr>, String> {
    let before = lan.neighbors().await?;
    let mut cands: Vec<IpAddr> = dev.ip.into_iter().collect();
    if let Some(h) = hint.filter(|h| !cands.contains(h)) {
        cands.push(h);
    }
    if let Some(mac) = &dev.mac {
        for n in &before {
            if n.mac.as_deref() == Some(mac.as_str()) && !cands.contains(&n.ip) {
                cands.push(n.ip);
            }
        }
    }
    if cands.is_empty() {
        return Ok(None);
    }
    let mut tcp = Vec::new();
    for ip in &cands {
        tcp.push(lan.tcp_alive(*ip).await);
    }
    let after = lan.neighbors().await.unwrap_or(before);
    for (ip, tcp_ok) in cands.iter().zip(tcp) {
        let entry = after.iter().find(|n| n.ip == *ip);
        let mac_ok = match (&dev.mac, entry.and_then(|n| n.mac.as_ref())) {
            (None, _) => true,
            (Some(want), Some(got)) => want == got,
            // TCP answered but the table has no MAC for it (yet): trust TCP
            // only when we were given this IP explicitly.
            (Some(_), None) => dev.ip == Some(*ip),
        };
        if mac_ok && (tcp_ok || entry.is_some_and(Neigh::reachable)) {
            return Ok(Some(*ip));
        }
    }
    Ok(None)
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeLan {
        pub tcp: Mutex<HashSet<IpAddr>>,
        pub table: Mutex<Vec<Neigh>>,
        /// Entries that turn REACHABLE once probed (ARP answered).
        pub arp_answers: Mutex<HashSet<IpAddr>>,
        pub probed: Mutex<Vec<IpAddr>>,
    }

    #[async_trait]
    impl Lan for FakeLan {
        async fn tcp_alive(&self, ip: IpAddr) -> bool {
            self.probed.lock().unwrap().push(ip);
            if self.arp_answers.lock().unwrap().contains(&ip) {
                for n in self.table.lock().unwrap().iter_mut().filter(|n| n.ip == ip) {
                    n.states = vec!["REACHABLE".into()];
                }
            }
            self.tcp.lock().unwrap().contains(&ip)
        }
        async fn neighbors(&self) -> Result<Vec<Neigh>, String> {
            Ok(self.table.lock().unwrap().clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeLan;
    use super::*;

    fn n(ip: &str, mac: &str, state: &str) -> Neigh {
        Neigh {
            ip: ip.parse().unwrap(),
            mac: normalize_mac(mac),
            states: vec![state.into()],
        }
    }

    fn dev(mac: Option<&str>, ip: Option<&str>) -> Device {
        Device {
            person: "p".into(),
            name: "phone".into(),
            mac: mac.and_then(normalize_mac),
            ip: ip.map(|i| i.parse().unwrap()),
        }
    }

    #[test]
    fn mac_arp_table() {
        let n = parse_arp(
            "? (192.168.1.7) at a:1b:2:3c:4d:5e on en0 ifscope [ethernet]\n\
             ? (192.168.1.9) at (incomplete) on en0 ifscope [ethernet]\n",
        );
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].mac, normalize_mac("0a:1b:02:3c:4d:5e"));
        assert!(n[0].mac.is_some() && n[1].mac.is_none());
        assert!(!n[0].reachable());
    }

    #[tokio::test]
    async fn this_machine_has_a_readable_table() {
        if cfg!(target_os = "macos") {
            RealLan.neighbors().await.unwrap();
            assert!(ping("127.0.0.1".parse().unwrap()).await);
        }
    }

    #[test]
    fn parses_ip_json() {
        let j = br#"[{"dst":"192.168.31.120","dev":"wlp2s0","lladdr":"EC:D0:9F:AC:97:DD","state":["STALE"]},
                     {"dst":"fe80::1","dev":"wlp2s0","state":["FAILED"]},{"bogus":1}]"#;
        let v = parse_neigh(j).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].mac.as_deref(), Some("ec:d0:9f:ac:97:dd"));
        assert!(v[1].mac.is_none());
    }

    #[tokio::test]
    async fn mac_finds_the_current_ip_and_arp_counts() {
        let lan = FakeLan::default();
        lan.table
            .lock()
            .unwrap()
            .push(n("192.168.31.77", "aa:bb:cc:dd:ee:ff", "STALE"));
        lan.arp_answers
            .lock()
            .unwrap()
            .insert("192.168.31.77".parse().unwrap());
        let d = dev(Some("aa:bb:cc:dd:ee:ff"), None);
        assert_eq!(
            seen(&lan, &d, None).await.unwrap(),
            Some("192.168.31.77".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn stale_entry_alone_is_not_presence() {
        let lan = FakeLan::default();
        lan.table
            .lock()
            .unwrap()
            .push(n("192.168.31.77", "aa:bb:cc:dd:ee:ff", "STALE"));
        let d = dev(Some("aa:bb:cc:dd:ee:ff"), None);
        assert_eq!(seen(&lan, &d, None).await.unwrap(), None);
    }

    #[tokio::test]
    async fn reused_ip_with_another_mac_doesnt_count() {
        let lan = FakeLan::default();
        lan.table
            .lock()
            .unwrap()
            .push(n("192.168.31.50", "11:22:33:44:55:66", "REACHABLE"));
        lan.tcp
            .lock()
            .unwrap()
            .insert("192.168.31.50".parse().unwrap());
        let d = dev(Some("aa:bb:cc:dd:ee:ff"), Some("192.168.31.50"));
        assert_eq!(seen(&lan, &d, None).await.unwrap(), None);
        let ip_only = dev(None, Some("192.168.31.50"));
        assert!(seen(&lan, &ip_only, None).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn hint_brings_back_a_device_whose_entry_was_dropped() {
        let lan = FakeLan::default();
        // the kernel forgot the MAC (FAILED, no lladdr)...
        lan.table.lock().unwrap().push(Neigh {
            ip: "192.168.31.77".parse().unwrap(),
            mac: None,
            states: vec!["FAILED".into()],
        });
        let d = dev(Some("aa:bb:cc:dd:ee:ff"), None);
        let hint = Some("192.168.31.77".parse().unwrap());
        assert_eq!(
            seen(&lan, &d, hint).await.unwrap(),
            None,
            "TCP alone isn't trusted without the MAC"
        );
        // ...the phone is back and answers ARP with its MAC
        lan.table.lock().unwrap()[0] = n("192.168.31.77", "aa:bb:cc:dd:ee:ff", "STALE");
        lan.arp_answers
            .lock()
            .unwrap()
            .insert("192.168.31.77".parse().unwrap());
        assert_eq!(seen(&lan, &d, hint).await.unwrap(), hint);
    }

    #[tokio::test]
    async fn unknown_mac_without_ip_isnt_probed() {
        let lan = FakeLan::default();
        let d = dev(Some("aa:bb:cc:dd:ee:ff"), None);
        assert_eq!(seen(&lan, &d, None).await.unwrap(), None);
        assert!(lan.probed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn real_tcp_probe_counts_refusal_as_alive() {
        // 127.0.0.1: some ports refuse (RST), which means "host is up".
        assert!(RealLan.tcp_alive("127.0.0.1".parse().unwrap()).await);
        // TEST-NET-1 never answers.
        assert!(!RealLan.tcp_alive("192.0.2.1".parse().unwrap()).await);
    }
}
