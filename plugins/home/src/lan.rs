//! LAN-only HTTP for Wi-Fi devices.
//!
//! `network`'s `http_request` blocks private addresses by design, and its
//! allowlist is default-deny for every caller, so the plugin talks to its
//! devices itself. To keep that from becoming a general network client:
//!
//! - device hosts must be private literals (RFC 1918, link-local, IPv6 ULA)
//!   or LAN names (`.local`, `.lan`, `.home.arpa`, `.internal`, single
//!   label), checked when the device file is read;
//! - every address a name resolves to must be private too, checked right
//!   before connecting, so DNS can't point a LAN name at the internet;
//! - plain HTTP/1.1, `Connection: close`, short timeout, capped response.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const MAX_RESPONSE: usize = 64 * 1024;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

const LAN_SUFFIXES: [&str; 4] = [".local", ".lan", ".home.arpa", ".internal"];

/// A private, non-loopback address a home device may have.
pub fn is_lan_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_lan_ip(&IpAddr::V4(v4));
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Validate a device `host` from the device file. Returns it lowercased.
pub fn validate_host(raw: &str) -> Result<String, String> {
    let h = raw.trim().to_ascii_lowercase();
    if let Ok(ip) = h.parse::<IpAddr>() {
        return if is_lan_ip(&ip) {
            Ok(h)
        } else {
            Err(format!(
                "host {h} is not a LAN address (RFC 1918, link-local or IPv6 ULA)"
            ))
        };
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if h.is_empty() || h.len() > 253 || !h.split('.').all(label_ok) {
        return Err(format!("host '{raw}' is not a valid hostname or IP"));
    }
    let single = !h.contains('.');
    if !single && !LAN_SUFFIXES.iter().any(|s| h.ends_with(s)) {
        return Err(format!(
            "host {h} is not a LAN name; use an IP or a {} name",
            LAN_SUFFIXES.join("/")
        ));
    }
    Ok(h)
}

/// Percent-encode a query or path component (RFC 3986 unreserved kept).
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

/// Which resolved addresses may be dialed. Production is [`is_lan_ip`];
/// tests widen it to loopback.
pub type AddrPolicy = fn(&IpAddr) -> bool;

/// One HTTP/1.1 request without a body. `path` must start with `/` and be
/// already encoded.
pub async fn request(
    method: &str,
    host: &str,
    port: u16,
    path: &str,
    timeout: Duration,
    policy: AddrPolicy,
) -> Result<HttpResponse, String> {
    if !path.starts_with('/') || path.bytes().any(|b| b <= b' ' || b >= 0x7f) {
        return Err(format!("bad request path {path:?}"));
    }
    let fut = async {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| format!("{host}: cannot resolve: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("{host}: no addresses"));
        }
        if let Some(bad) = addrs.iter().find(|a| !policy(&a.ip())) {
            return Err(format!(
                "{host} resolves to {}, which is not a LAN address",
                bad.ip()
            ));
        }
        let mut stream = connect_any(&addrs).await?;
        let host_header = if port == 80 {
            host.to_string()
        } else {
            format!("{host}:{port}")
        };
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nUser-Agent: vynkor-home\r\n\
             Accept: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("{host}: write: {e}"))?;
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| format!("{host}: read: {e}"))?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > MAX_RESPONSE + 8192 {
                return Err(format!("{host}: response larger than 64 KiB"));
            }
            if let Some(done) = complete(&buf) {
                buf.truncate(done);
                break;
            }
        }
        parse_response(&buf).map_err(|e| format!("{host}: {e}"))
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| format!("{host}: no answer within {} ms", timeout.as_millis()))?
}

async fn connect_any(addrs: &[SocketAddr]) -> Result<TcpStream, String> {
    let mut last = String::new();
    for a in addrs {
        match TcpStream::connect(a).await {
            Ok(s) => return Ok(s),
            Err(e) => last = format!("{a}: {e}"),
        }
    }
    Err(format!("connect failed: {last}"))
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// Total length once a Content-Length response is fully read (devices that
/// ignore `Connection: close` would otherwise hold us until the timeout).
fn complete(buf: &[u8]) -> Option<usize> {
    let end = header_end(buf)?;
    let head = std::str::from_utf8(&buf[..end]).ok()?;
    let len: usize = header(head, "content-length")?.parse().ok()?;
    (buf.len() >= end + len).then_some(end + len)
}

fn parse_response(buf: &[u8]) -> Result<HttpResponse, String> {
    let end = header_end(buf).ok_or("truncated response headers")?;
    let head = std::str::from_utf8(&buf[..end]).map_err(|_| "non-UTF-8 headers")?;
    let status_line = head.lines().next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    if !parts.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
        return Err(format!("not an HTTP response: {status_line:?}"));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;
    let raw = &buf[end..];
    let body = if header(head, "transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        dechunk(raw)?
    } else if let Some(len) = header(head, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        raw.get(..len).ok_or("truncated body")?.to_vec()
    } else {
        raw.to_vec()
    };
    if body.len() > MAX_RESPONSE {
        return Err("response larger than 64 KiB".into());
    }
    Ok(HttpResponse {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

fn dechunk(mut raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let nl = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("truncated chunk size")?;
        let size_str = std::str::from_utf8(&raw[..nl]).map_err(|_| "bad chunk size")?;
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size {size_str:?}"))?;
        raw = &raw[nl + 2..];
        if size == 0 {
            return Ok(out);
        }
        if raw.len() < size + 2 || out.len() + size > MAX_RESPONSE {
            return Err("truncated or oversized chunk".into());
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

#[cfg(test)]
pub mod test_server {
    //! One-shot HTTP server on loopback that records request lines.
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub fn loopback_ok(ip: &std::net::IpAddr) -> bool {
        ip.is_loopback() || super::is_lan_ip(ip)
    }

    /// Serves `responses` in order (raw HTTP), returns (port, request lines).
    pub async fn serve(responses: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for resp in responses {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                log.lock()
                    .unwrap()
                    .push(req.lines().next().unwrap_or_default().to_string());
                s.write_all(resp.as_bytes()).await.unwrap();
                // Keep the socket open: the client must stop at Content-Length.
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        });
        (port, seen)
    }

    pub fn json(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_policy() {
        for ok in [
            "192.168.1.40",
            "10.0.0.1",
            "172.16.5.5",
            "169.254.1.1",
            "fd00::1",
            "esp-relay",
            "Lamp.local",
            "a.home.arpa",
            "x.lan",
        ] {
            assert!(validate_host(ok).is_ok(), "{ok}");
        }
        for bad in [
            "8.8.8.8",
            "127.0.0.1",
            "::1",
            "2001:db8::1",
            "example.com",
            "evil.local.example.com",
            "",
            "a b",
            "-x.local",
            "x_y.local",
        ] {
            assert!(validate_host(bad).is_err(), "{bad}");
        }
        assert_eq!(validate_host("Lamp.LOCAL").unwrap(), "lamp.local");
        assert!(is_lan_ip(&"::ffff:192.168.0.2".parse().unwrap()));
        assert!(!is_lan_ip(&"::ffff:1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn encodes() {
        assert_eq!(encode("Power1 ON"), "Power1%20ON");
        assert_eq!(encode("a&b=c/d"), "a%26b%3Dc%2Fd");
        assert_eq!(encode("é"), "%C3%A9");
    }

    #[test]
    fn parses_length_chunked_and_eof_bodies() {
        let r = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokEXTRA").unwrap();
        assert_eq!((r.status, r.body.as_str()), (200, "ok"));
        let r = parse_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
        )
        .unwrap();
        assert_eq!(r.body, "abcde");
        let r = parse_response(b"HTTP/1.0 404 Not Found\r\n\r\nnope").unwrap();
        assert_eq!((r.status, r.body.as_str()), (404, "nope"));
        assert!(parse_response(b"SSH-2.0-x\r\n\r\n").is_err());
        assert!(
            parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err()
        );
    }

    #[tokio::test]
    async fn round_trip_stops_at_content_length() {
        let (port, seen) = test_server::serve(vec![test_server::json(200, r#"{"a":1}"#)]).await;
        let t0 = std::time::Instant::now();
        let r = request(
            "POST",
            "127.0.0.1",
            port,
            "/switch/x/turn_on",
            DEFAULT_TIMEOUT,
            test_server::loopback_ok,
        )
        .await
        .unwrap();
        assert!(t0.elapsed() < Duration::from_millis(250), "waited for EOF");
        assert_eq!(r.body, r#"{"a":1}"#);
        assert_eq!(seen.lock().unwrap()[0], "POST /switch/x/turn_on HTTP/1.1");
    }

    #[tokio::test]
    async fn refuses_non_lan_resolution_and_bad_paths() {
        let e = request("GET", "127.0.0.1", 9, "/", DEFAULT_TIMEOUT, is_lan_ip)
            .await
            .unwrap_err();
        assert!(e.contains("not a LAN address"), "{e}");
        let e = request("GET", "127.0.0.1", 9, "/a b", DEFAULT_TIMEOUT, is_lan_ip)
            .await
            .unwrap_err();
        assert!(e.contains("bad request path"), "{e}");
    }

    #[tokio::test]
    async fn times_out() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _s = l.accept().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let e = request(
            "GET",
            "127.0.0.1",
            port,
            "/",
            Duration::from_millis(200),
            test_server::loopback_ok,
        )
        .await
        .unwrap_err();
        assert!(e.contains("no answer within 200 ms"), "{e}");
    }
}
