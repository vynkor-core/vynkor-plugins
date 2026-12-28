//! SSRF guardrail: reject requests to hosts that resolve to non-public IPs
//! (loopback, RFC1918 private ranges, link-local, cloud metadata endpoint).
//!
//! This range list is a deliberate security decision left to the plugin
//! author — scaffolded here with signature + failing tests only.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Env var holding an operator-supplied extra blocklist, on top of the
/// built-in ranges: comma-separated entries, each either a literal IP
/// address (blocks that address) or a bare hostname (blocks that hostname,
/// compared case-insensitively against the request's host before DNS
/// resolution — covers hosts an operator wants to deny by name even if
/// their IP isn't otherwise private, e.g. an internal DNS alias that
/// resolves to a public-looking IP via split-horizon DNS).
pub const EXTRA_BLOCKLIST_ENV: &str = "NETWORK_PLUGIN_EXTRA_BLOCKED_HOSTS";

/// Operator-configurable extension of the built-in SSRF blocklist. Built
/// once at plugin startup from [`EXTRA_BLOCKLIST_ENV`] and shared (via
/// `Arc`) with the resolver used for every connection.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Blocklist {
    extra_ips: HashSet<IpAddr>,
    extra_hosts: HashSet<String>,
}

impl Blocklist {
    /// Parse a comma-separated list of IPs and/or hostnames. Empty/blank
    /// entries are ignored; unparseable-as-IP entries are treated as
    /// hostnames as-is (lowercased for comparison).
    pub fn parse(raw: &str) -> Self {
        let mut extra_ips = HashSet::new();
        let mut extra_hosts = HashSet::new();
        for entry in raw.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            match entry.parse::<IpAddr>() {
                Ok(ip) => {
                    extra_ips.insert(ip.to_canonical());
                }
                Err(_) => {
                    extra_hosts.insert(entry.to_lowercase());
                }
            }
        }
        Self {
            extra_ips,
            extra_hosts,
        }
    }

    /// Load from [`EXTRA_BLOCKLIST_ENV`]; empty (blocks nothing extra) if
    /// unset.
    pub fn from_env() -> Self {
        std::env::var(EXTRA_BLOCKLIST_ENV)
            .map(|raw| Self::parse(&raw))
            .unwrap_or_default()
    }

    /// True if `ip` is in the operator-supplied extra blocklist (does not
    /// include the built-in ranges — combine with [`is_blocked_ip`]).
    pub fn blocks_ip(&self, ip: &IpAddr) -> bool {
        self.extra_ips.contains(&ip.to_canonical())
    }

    /// True if `host` (the request's hostname, before resolution) is in the
    /// operator-supplied extra blocklist.
    pub fn blocks_host(&self, host: &str) -> bool {
        self.extra_hosts.contains(&host.to_lowercase())
    }
}

/// Env var switching from default-block (the built-in ranges) to
/// default-deny: when set (non-empty), only hosts/IPs listed here may be
/// reached at all — the built-in RFC1918/loopback/etc. ranges are no longer
/// consulted for allowlisted entries, since an allowlist is an explicit
/// operator statement that reaching that (possibly private) address is
/// intended. [`EXTRA_BLOCKLIST_ENV`] still applies on top, as an override.
pub const ALLOWLIST_ENV: &str = "NETWORK_PLUGIN_ALLOWED_HOSTS";

/// Operator-configurable allowlist. Same shape as [`Blocklist`]: a
/// comma-separated list of literal IPs and/or bare hostnames. Empty (the
/// default) means "no allowlist" — the built-in blocklist rules apply as
/// usual.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Allowlist {
    ips: HashSet<IpAddr>,
    hosts: HashSet<String>,
    /// public addresses are reachable too, see [`PUBLIC_CALLERS_ENV`]
    public: bool,
}

/// Plugins that may read the public internet although an allowlist is set, by
/// id: `search` opens the pages it found. Only `GET` and `HEAD` without a body;
/// private addresses stay closed unless they are listed.
pub const PUBLIC_CALLERS_ENV: &str = "NETWORK_PLUGIN_PUBLIC_CALLERS";

pub fn public_callers(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

impl Allowlist {
    /// The same list, with every public address on top.
    pub fn and_public(&self) -> Self {
        Self {
            public: true,
            ..self.clone()
        }
    }

    /// May an address `host` resolved to be reached.
    pub fn permits(&self, host: &str, ip: &IpAddr) -> bool {
        (!self.is_empty() && (self.allows_host(host) || self.allows_ip(ip)))
            || ((self.is_empty() || self.public) && !is_blocked_ip(*ip))
    }

    pub fn parse(raw: &str) -> Self {
        let mut ips = HashSet::new();
        let mut hosts = HashSet::new();
        for entry in raw.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            match entry.parse::<IpAddr>() {
                Ok(ip) => {
                    ips.insert(ip.to_canonical());
                }
                Err(_) => {
                    hosts.insert(entry.to_lowercase());
                }
            }
        }
        Self {
            ips,
            hosts,
            public: false,
        }
    }

    pub fn from_env() -> Self {
        std::env::var(ALLOWLIST_ENV)
            .map(|raw| Self::parse(&raw))
            .unwrap_or_default()
    }

    /// True when no allowlist is configured — the built-in blocklist rules
    /// apply as usual in that case.
    pub fn is_empty(&self) -> bool {
        self.ips.is_empty() && self.hosts.is_empty()
    }

    pub fn allows_host(&self, host: &str) -> bool {
        self.hosts.contains(&host.to_lowercase())
    }

    pub fn allows_ip(&self, ip: &IpAddr) -> bool {
        self.ips.contains(&ip.to_canonical())
    }
}

/// Error text for a host SSRF policy refuses. In allowlist mode the cause is
/// almost always a host missing from [`ALLOWLIST_ENV`], not a private
/// address, so the message names the setting to change.
pub fn denied_message(host: &str, allowlist: &Allowlist) -> String {
    if allowlist.is_empty() || allowlist.public {
        format!("all resolved IPs for {host} are blocked by SSRF policy")
    } else {
        format!("host {host} is not in {ALLOWLIST_ENV}; add it there to reach it")
    }
}

/// Gate for URLs whose host is already a literal IP address (as opposed to
/// a hostname needing DNS resolution). `reqwest`/`hyper` skip the custom
/// resolver entirely for literal-IP hosts (`hyper-util`'s
/// `HttpConnector::call_async`: "If the host is already an IP addr ...
/// skip resolving the dns and start connecting right away") — so
/// `SsrfSafeResolver` (in `handler.rs`) never runs for them, and this is
/// the only gate protecting against `http://127.0.0.1/...`,
/// `http://169.254.169.254/...`, etc. Called both before the initial
/// request and, for `follow_redirects: true`, on every redirect hop's
/// target URL (see `main.rs`'s custom `reqwest::redirect::Policy`) — a
/// redirect landing on a literal IP is just as much a bypass as the
/// initial URL being one.
///
/// A `host` that isn't a literal IP (an ordinary hostname) returns `Ok`
/// unconditionally — that case is handled by `SsrfSafeResolver` at DNS
/// resolution time instead.
pub fn check_literal_ip_host(
    host: &str,
    extra_blocklist: &Blocklist,
    allowlist: &Allowlist,
) -> Result<(), String> {
    // a URL's host keeps the brackets of an IPv6 literal
    let literal = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let Ok(ip) = literal.parse::<IpAddr>() else {
        return Ok(());
    };
    if extra_blocklist.blocks_ip(&ip) {
        return Err(format!("host {host} is blocked by operator blocklist"));
    }
    if !allowlist.permits(host, &ip) {
        if allowlist.is_empty() || allowlist.public {
            return Err(format!("IP {ip} is blocked by SSRF policy"));
        }
        return Err(denied_message(host, allowlist));
    }
    Ok(())
}

/// Returns true if `ip` must NOT be reachable from this plugin: loopback,
/// private, link-local (the `169.254.169.254` metadata address included),
/// carrier-grade NAT, reserved. Called once per resolved IP for the request's
/// host before any network I/O happens.
///
/// `198.18.0.0/15` is left reachable on purpose: VPN clients with fake-IP DNS
/// (Clash, sing-box) resolve every public name into it.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || s[0] & 0xffc0 == 0xfec0 // site-local, deprecated
                || s[..3] == [0x64, 0xff9b, 1] // NAT64 inside one network
                || embedded_v4(v6).is_some_and(is_blocked_v4)
        }
    }
}

fn is_blocked_v4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_multicast()
        || a == 0 // "this host": 0.0.0.0 connects to loopback
        || a >= 240 // reserved, broadcast
        || (a == 100 && b & 0xc0 == 64) // CGNAT, Tailscale peers
        || (a == 192 && b == 0 && c == 0)
}

/// The IPv4 address an IPv6 one stands for: mapped, compatible (`::` and `::1`
/// fall in here as 0.0.0.0 and 0.0.0.1), NAT64, 6to4.
fn embedded_v4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let s = v6.segments();
    let v4 = |hi: u16, lo: u16| Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo));
    match s {
        [0, 0, 0, 0, 0, 0 | 0xffff, hi, lo] => Some(v4(hi, lo)),
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => Some(v4(hi, lo)),
        [0x2002, hi, lo, ..] => Some(v4(hi, lo)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_public_caller_reaches_public_addresses_and_the_listed_ones() {
        let listed = Allowlist::parse("10.0.0.5,nas.lan");
        let wide = listed.and_public();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(!listed.permits("example.org", &ip("8.8.8.8")));
        assert!(wide.permits("example.org", &ip("8.8.8.8")));
        assert!(wide.permits("nas.lan", &ip("192.168.1.9")));
        for private in ["127.0.0.1", "192.168.1.1", "169.254.169.254", "::1"] {
            assert!(!wide.permits("example.org", &ip(private)), "{private}");
        }
        let gate = |h: &str, al: &Allowlist| check_literal_ip_host(h, &Blocklist::default(), al);
        assert!(gate("8.8.8.8", &wide).is_ok() && gate("8.8.8.8", &listed).is_err());
        assert!(gate("10.0.0.5", &wide).is_ok() && gate("127.0.0.1", &wide).is_err());
        assert!(gate("[::1]", &wide).is_err());
        assert_eq!(public_callers(" search, ,rss").len(), 2);
    }

    #[test]
    fn blocks_loopback() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
    }

    #[test]
    fn blocks_rfc1918_10() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
    }

    #[test]
    fn blocks_rfc1918_172() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))));
    }

    #[test]
    fn blocks_rfc1918_192() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
    }

    #[test]
    fn blocks_link_local() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
    }

    #[test]
    fn blocks_cloud_metadata() {
        assert!(is_blocked_ip(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))));
    }

    #[test]
    fn blocks_v4_ranges_that_are_not_public() {
        for ip in [
            "0.0.0.0",    // "this host": connects to loopback
            "0.1.2.3",    // RFC 1122
            "100.64.0.1", // RFC 6598: CGNAT, and every Tailscale peer
            "100.127.255.254",
            "192.0.0.1", // RFC 6890
            "240.0.0.1", // reserved
        ] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["100.63.255.255", "100.128.0.1", "198.18.0.1"] {
            assert!(!is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn blocks_v6_addresses_that_carry_a_blocked_v4() {
        for ip in [
            "::",
            "::ffff:127.0.0.1", // IPv4-mapped
            "::ffff:169.254.169.254",
            "::127.0.0.1",     // IPv4-compatible
            "64:ff9b::7f00:1", // NAT64
            "64:ff9b:1::1",    // local-use NAT64
            "2002:7f00:1::",   // 6to4
            "fec0::1",         // site-local
        ] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(!is_blocked_ip("::ffff:8.8.8.8".parse().unwrap()));
        assert!(!is_blocked_ip("64:ff9b::808:808".parse().unwrap()));
    }

    /// `Url::host_str` gives an IPv6 literal in brackets.
    #[test]
    fn literal_ip_host_sees_an_ipv6_address_in_a_url() {
        let host = |u: &str| url::Url::parse(u).unwrap().host_str().unwrap().to_string();
        for u in [
            "http://[::1]:8080/",
            "http://[::ffff:127.0.0.1]/",
            "http://0.0.0.0/",
        ] {
            assert!(
                check_literal_ip_host(&host(u), &Blocklist::default(), &Allowlist::default())
                    .is_err(),
                "{u}"
            );
            let al = Allowlist::parse("api.example.com");
            assert!(
                check_literal_ip_host(&host(u), &Blocklist::default(), &al).is_err(),
                "{u} with an allowlist"
            );
        }
        let one = Allowlist::parse("::1");
        assert!(check_literal_ip_host("[::1]", &Blocklist::default(), &one).is_ok());
    }

    #[test]
    fn allows_public_ip() {
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
    }

    #[test]
    fn blocks_v6_loopback() {
        assert!(is_blocked_ip("::1".parse().unwrap()));
    }

    #[test]
    fn blocks_v6_unique_local() {
        // fc00::/7 (RFC 4193) — the v6 analogue of RFC1918.
        assert!(is_blocked_ip("fd00::1".parse().unwrap()));
    }

    #[test]
    fn blocks_v6_link_local() {
        assert!(is_blocked_ip("fe80::1".parse().unwrap()));
    }

    #[test]
    fn blocks_v6_multicast() {
        assert!(is_blocked_ip("ff02::1".parse().unwrap()));
    }

    #[test]
    fn allows_v6_public_ip() {
        // Cloudflare 1.1.1.1's AAAA.
        assert!(!is_blocked_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn allows_another_public_ip() {
        assert!(!is_blocked_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
    }

    #[test]
    fn blocklist_parses_ips_and_hosts() {
        let bl = Blocklist::parse("8.8.8.8, internal.corp , 1.1.1.1");
        assert!(bl.blocks_ip(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(bl.blocks_ip(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(bl.blocks_host("internal.corp"));
        assert!(bl.blocks_host("Internal.Corp"));
    }

    #[test]
    fn blocklist_ignores_blank_entries() {
        let bl = Blocklist::parse(" , ,");
        assert_eq!(bl, Blocklist::default());
    }

    #[test]
    fn blocklist_does_not_block_unlisted() {
        let bl = Blocklist::parse("8.8.8.8,internal.corp");
        assert!(!bl.blocks_ip(&IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))));
        assert!(!bl.blocks_host("example.com"));
    }

    #[test]
    fn blocklist_from_env_empty_when_unset() {
        std::env::remove_var(EXTRA_BLOCKLIST_ENV);
        assert_eq!(Blocklist::from_env(), Blocklist::default());
    }

    #[test]
    fn allowlist_empty_by_default() {
        assert!(Allowlist::default().is_empty());
    }

    #[test]
    fn allowlist_parses_ips_and_hosts() {
        let al = Allowlist::parse("10.0.0.5, internal.corp");
        assert!(!al.is_empty());
        assert!(al.allows_ip(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        assert!(al.allows_host("internal.corp"));
        assert!(al.allows_host("Internal.Corp"));
    }

    #[test]
    fn allowlist_does_not_allow_unlisted() {
        let al = Allowlist::parse("internal.corp");
        assert!(!al.allows_host("example.com"));
        assert!(!al.allows_ip(&IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9))));
    }

    #[test]
    fn literal_ip_host_blocks_private_range_by_default() {
        let err = check_literal_ip_host("10.0.0.5", &Blocklist::default(), &Allowlist::default())
            .unwrap_err();
        assert!(err.contains("blocked"), "error was: {err}");
    }

    #[test]
    fn literal_ip_host_blocks_loopback_by_default() {
        let err = check_literal_ip_host("127.0.0.1", &Blocklist::default(), &Allowlist::default())
            .unwrap_err();
        assert!(err.contains("blocked"), "error was: {err}");
    }

    #[test]
    fn literal_ip_host_blocks_cloud_metadata_by_default() {
        let err = check_literal_ip_host(
            "169.254.169.254",
            &Blocklist::default(),
            &Allowlist::default(),
        )
        .unwrap_err();
        assert!(err.contains("blocked"), "error was: {err}");
    }

    #[test]
    fn literal_ip_host_allows_public_ip_by_default() {
        assert!(
            check_literal_ip_host("8.8.8.8", &Blocklist::default(), &Allowlist::default()).is_ok()
        );
    }

    #[test]
    fn literal_ip_host_ignores_hostnames() {
        assert!(
            check_literal_ip_host("example.com", &Blocklist::default(), &Allowlist::default())
                .is_ok()
        );
    }

    #[test]
    fn literal_ip_host_honors_extra_blocklist_on_public_ip() {
        let bl = Blocklist::parse("8.8.8.8");
        let err = check_literal_ip_host("8.8.8.8", &bl, &Allowlist::default()).unwrap_err();
        assert!(err.contains("operator blocklist"), "error was: {err}");
    }

    #[test]
    fn literal_ip_host_allowlist_permits_private_ip() {
        let al = Allowlist::parse("10.0.0.5");
        assert!(check_literal_ip_host("10.0.0.5", &Blocklist::default(), &al).is_ok());
    }

    #[test]
    fn literal_ip_host_allowlist_blocks_unlisted_ip() {
        let al = Allowlist::parse("10.0.0.5");
        let err = check_literal_ip_host("10.0.0.6", &Blocklist::default(), &al).unwrap_err();
        assert!(
            err.contains("not in NETWORK_PLUGIN_ALLOWED_HOSTS"),
            "error was: {err}"
        );
    }

    #[test]
    fn literal_ip_host_extra_blocklist_overrides_allowlist() {
        let al = Allowlist::parse("10.0.0.5");
        let bl = Blocklist::parse("10.0.0.5");
        let err = check_literal_ip_host("10.0.0.5", &bl, &al).unwrap_err();
        assert!(err.contains("operator blocklist"), "error was: {err}");
    }
}
