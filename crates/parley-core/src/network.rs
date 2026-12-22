//! One fixed HTTP proxy for everything Parley starts or requests itself (Settings → 网络代理).
//!
//! The CLIs, git, the updater and the arbiter API client all read the usual proxy variables, so
//! the setting is applied to this process's environment and every child inherits it. While it is
//! on, `NO_PROXY` covers the loopback only: a host list left over in the system must not open a
//! way around the proxy.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const LOOPBACK: &str = "127.0.0.1,localhost,::1";
const PROXY_KEYS: [&str; 3] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"];
/// Reached through the proxy by [`probe`]; no account data is sent.
const PROBE_HOST: &str = "api.anthropic.com";

/// Why a proxy cannot be used; the UI words it in its own language.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProxyIssue {
    /// Claude Code does not support SOCKS, so accepting it would leave one of the three out.
    #[error("only HTTP proxies are supported; use the mixed or HTTP port")]
    NotHttpScheme,
    /// It would end up in the config file and the event log as plain text.
    #[error("proxies with a user name and password are not supported")]
    Credentials,
    #[error("enter a port such as 7890, or an address such as http://127.0.0.1:7890")]
    Malformed,
    #[error("nothing is listening on {0}")]
    NotListening(String),
    #[error("the proxy answered but could not reach the outside")]
    NoRoute,
    #[error("the proxy refused the connection ({0})")]
    Refused(String),
    #[error("this port does not speak HTTP proxy")]
    NotAProxy,
}

struct Applied {
    proxy: String,
    /// The variables as they were before the setting took over.
    original: Vec<(&'static str, Option<OsString>)>,
}

static APPLIED: Mutex<Option<Applied>> = Mutex::new(None);

/// "7890", "127.0.0.1:7890" or "http://127.0.0.1:7890" → "http://127.0.0.1:7890"; empty stays empty.
pub fn normalize_proxy(raw: &str) -> Result<String, ProxyIssue> {
    let raw = raw.trim().trim_end_matches('/');
    if raw.is_empty() {
        return Ok(String::new());
    }
    let rest = match raw.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
        Some(_) => return Err(ProxyIssue::NotHttpScheme),
        None => raw,
    };
    if rest.contains('@') {
        return Err(ProxyIssue::Credentials);
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, port)) => (host, port),
        None => ("127.0.0.1", rest),
    };
    let host_ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || "-._[]:".contains(c));
    match port.parse::<u16>() {
        Ok(port) if port > 0 && host_ok => Ok(format!("http://{host}:{port}")),
        _ => Err(ProxyIssue::Malformed),
    }
}

/// What the environment must hold while `proxy` is on.
fn variables(proxy: &str) -> Vec<(&'static str, String)> {
    let mut vars: Vec<_> = PROXY_KEYS.iter().map(|k| (*k, proxy.to_string())).collect();
    vars.push(("NO_PROXY", LOOPBACK.to_string()));
    vars
}

/// Put `proxy` (normalized) in force for this process and its future children; empty gives the
/// variables back as they were. Returns whether anything changed.
pub fn apply(proxy: &str) -> bool {
    let mut applied = APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    if applied.as_ref().map_or("", |a| a.proxy.as_str()) == proxy {
        return false;
    }
    if proxy.is_empty() {
        for (key, value) in applied.take().map(|a| a.original).unwrap_or_default() {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        return true;
    }
    let vars = variables(proxy);
    let original = match applied.take() {
        Some(a) => a.original,
        None => vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect(),
    };
    for (key, value) in vars {
        std::env::set_var(key, value);
    }
    *applied = Some(Applied { proxy: proxy.to_string(), original });
    true
}

/// The variables to set explicitly on children whose environment is not taken from this process
/// (`portable-pty` starts from the registry). Empty while no fixed proxy is on.
pub fn child_env() -> Vec<(&'static str, String)> {
    let applied = APPLIED.lock().unwrap_or_else(|e| e.into_inner());
    applied.as_ref().map(|a| variables(&a.proxy)).unwrap_or_default()
}

/// Reach a server outside through the proxy; how long the round trip took.
pub fn probe(proxy: &str) -> Result<Duration, ProxyIssue> {
    let addr = proxy.trim_start_matches("http://");
    let silent = || ProxyIssue::NotListening(addr.to_string());
    let started = Instant::now();
    let target = addr.to_socket_addrs().ok().and_then(|mut a| a.next()).ok_or_else(silent)?;
    let mut stream = TcpStream::connect_timeout(&target, Duration::from_secs(3)).map_err(|_| silent())?;
    let mut ask = |request: String| -> std::io::Result<String> {
        stream.set_read_timeout(Some(Duration::from_secs(8)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        stream.write_all(request.as_bytes())?;
        let mut buf = [0u8; 512];
        let n = stream.read(&mut buf)?;
        Ok(String::from_utf8_lossy(&buf[..n]).into_owned())
    };
    let answer = ask(format!("CONNECT {PROBE_HOST}:443 HTTP/1.1\r\nHost: {PROBE_HOST}:443\r\n\r\n")).map_err(|_| ProxyIssue::NoRoute)?;
    match answer.split_whitespace().nth(1).filter(|_| answer.starts_with("HTTP/")) {
        Some("200") => {}
        Some(code) => return Err(ProxyIssue::Refused(code.to_string())),
        None => return Err(ProxyIssue::NotAProxy),
    }
    // Clash and others say 200 before they have connected anywhere. A plain request to a TLS port
    // is turned down by the server itself, and that answer has to come from outside.
    match ask(format!("HEAD / HTTP/1.1\r\nHost: {PROBE_HOST}\r\nConnection: close\r\n\r\n")) {
        Ok(answer) if !answer.is_empty() => Ok(started.elapsed()),
        _ => Err(ProxyIssue::NoRoute),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_port_is_enough() {
        for raw in ["7890", " 127.0.0.1:7890 ", "http://127.0.0.1:7890/", "HTTP://127.0.0.1:7890"] {
            assert_eq!(normalize_proxy(raw).unwrap(), "http://127.0.0.1:7890", "{raw}");
        }
        assert_eq!(normalize_proxy("  ").unwrap(), "");
        assert_eq!(normalize_proxy("nas.local:8080").unwrap(), "http://nas.local:8080");
        for raw in ["socks5://127.0.0.1:1080", "http://me:secret@127.0.0.1:7890", "0", "70000", "abc", "a b:80", ":80"] {
            let err = normalize_proxy(raw).unwrap_err().to_string();
            assert!(!err.contains("secret"), "{err}");
        }
    }

    #[test]
    fn only_the_loopback_bypasses_a_fixed_proxy() {
        let vars = variables("http://127.0.0.1:7890");
        assert_eq!(vars.len(), 4);
        assert!(vars.iter().all(|(k, v)| if *k == "NO_PROXY" { v == LOOPBACK } else { v == "http://127.0.0.1:7890" }));
    }

    /// A one-shot fake proxy: `reply` to the tunnel request, then `outside` through the tunnel.
    fn fake(reply: &'static str, outside: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let n = s.read(&mut buf).unwrap();
            assert!(buf[..n].starts_with(b"CONNECT "));
            s.write_all(reply.as_bytes()).unwrap();
            if !outside.is_empty() && s.read(&mut buf).unwrap() > 0 {
                s.write_all(outside.as_bytes()).unwrap();
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn the_probe_tells_a_working_proxy_from_the_rest() {
        let ok = "HTTP/1.1 200 Connection established\r\n\r\n";
        assert!(probe(&fake(ok, "HTTP/1.1 400 Bad Request\r\n\r\n")).is_ok());
        assert_eq!(probe(&fake(ok, "")), Err(ProxyIssue::NoRoute), "a tunnel that leads nowhere");
        assert!(probe(&fake("HTTP/1.1 502 Bad Gateway\r\n\r\n", "")).unwrap_err() == ProxyIssue::Refused("502".into()));
        assert!(probe(&fake("\u{5}\0", "")).unwrap_err() == ProxyIssue::NotAProxy);
        let free = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert_eq!(probe(&format!("http://{free}")), Err(ProxyIssue::NotListening(free.to_string())));
    }
}
