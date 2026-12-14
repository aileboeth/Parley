//! Quota readers for Antigravity (`agy usage` TSV), Claude Code (proxy-only Anthropic OAuth usage
//! with strict 10-minute floor), and Codex (proxy-only ChatGPT usage + offline session logs +
//! custom-provider detection), plus local Parley SQLite token telemetry.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value;

use crate::engine::ENGINE_VERSION;
use crate::error::Result;
use crate::models::{
    AgyQuotaRow, AgyUsageSnapshot, QuotaWindow, UsageSnapshot, VendorQuotaSnapshot,
};
use crate::runners::agy::{find_agy_binary, sanitize_agy_env};
use crate::storage::{utc_now_iso, Storage};
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

/// Strict minimum interval between live Anthropic OAuth usage probes (10 min, prevents 429s
/// especially when companion quota tools such as MicaBar also run on the same machine).
const CLAUDE_MIN_INTERVAL: Duration = Duration::from_secs(600);
/// Minimum interval between live ChatGPT Codex usage probes (5 min).
const CODEX_MIN_INTERVAL: Duration = Duration::from_secs(300);
/// Known local mixed/HTTP proxy ports probed only when neither env vars nor Windows System Proxy
/// specify a proxy (e.g. TUN-mode proxy clients).
const KNOWN_LOCAL_PROXY_PORTS: &[u16] = &[7890, 7897, 10808, 10809, 2080, 12334];

fn pct_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)%").unwrap())
}

/// Quota pool inside Antigravity (`agy usage` separates Gemini models from Claude/GPT models).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyQuotaPool {
    Gemini,
    ClaudeAndGpt,
}

/// Determine which Antigravity quota pool applies to a given model id/label.
/// Empty/default model strings default to the `Gemini` pool.
pub fn agy_pool_for_model(model_hint: &str) -> AgyQuotaPool {
    let low = model_hint.trim().to_ascii_lowercase();
    if low.is_empty() || low.contains("gemini") {
        return AgyQuotaPool::Gemini;
    }
    if low.contains("claude")
        || low.contains("opus")
        || low.contains("sonnet")
        || low.contains("haiku")
        || low.contains("gpt")
        || low.contains("codex")
        || low.starts_with("o1")
        || low.starts_with("o3")
        || low.starts_with("o4")
    {
        return AgyQuotaPool::ClaudeAndGpt;
    }
    AgyQuotaPool::Gemini
}

/// Returns true if an `AgyQuotaRow` belongs to the requested quota pool.
pub fn agy_row_matches_pool(row: &AgyQuotaRow, pool: AgyQuotaPool) -> bool {
    let group_low = row.group.to_ascii_lowercase();
    match pool {
        AgyQuotaPool::Gemini => group_low.contains("gemini"),
        AgyQuotaPool::ClaudeAndGpt => group_low.contains("claude") || group_low.contains("gpt"),
    }
}

/// Return all quota rows belonging to `pool`.
pub fn agy_pool_rows(quotas: &[AgyQuotaRow], pool: AgyQuotaPool) -> Vec<&AgyQuotaRow> {
    quotas
        .iter()
        .filter(|q| agy_row_matches_pool(q, pool))
        .collect()
}

/// Minimum remaining percentage across rows within `pool` (falls back to all rows only if the
/// upstream CLI output uses unrecognized group labels).
pub fn agy_pool_remaining_pct(quotas: &[AgyQuotaRow], pool: AgyQuotaPool) -> Option<f64> {
    let matched: Vec<f64> = quotas
        .iter()
        .filter(|q| agy_row_matches_pool(q, pool))
        .filter_map(|q| q.remaining_pct)
        .collect();
    if !matched.is_empty() {
        return matched
            .into_iter()
            .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    }
    quotas
        .iter()
        .filter_map(|q| q.remaining_pct)
        .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
}

/// Remaining percentage for a specific Antigravity model (matched by quota pool).
pub fn agy_remaining_pct_for_model(quotas: &[AgyQuotaRow], model_hint: &str) -> Option<f64> {
    agy_pool_remaining_pct(quotas, agy_pool_for_model(model_hint))
}

/// Parse tab-separated `agy usage` rows into structured quota entries.
pub fn parse_agy_usage_tsv(raw_text: &str) -> Vec<AgyQuotaRow> {
    let mut items = Vec::new();
    for line in raw_text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').map(str::trim).collect();
        if parts.len() < 3 {
            continue;
        }
        let group = parts[0].to_string();
        let metric = parts[1].to_string();
        let value = parts[2].to_string();
        let resets_at = parts.get(3).copied().unwrap_or("").to_string();
        let remaining_pct = pct_re()
            .captures(&value)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<f64>().ok());

        items.push(AgyQuotaRow {
            group,
            metric,
            value,
            remaining_pct,
            resets_at,
        });
    }
    items
}

// ---------------------------------------------------------------------------
// Local proxy discovery (strictly proxy-only for Anthropic / ChatGPT)
// ---------------------------------------------------------------------------

/// Extract an `host:port` HTTP proxy server from environment or Windows `ProxyServer` strings.
/// Supports `"http://127.0.0.1:7890/"`, `"127.0.0.1:7890"`, and Windows per-scheme strings such as
/// `"http=127.0.0.1:7890;https=127.0.0.1:7897"`.
pub fn parse_http_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle Windows Internet Settings multi-scheme format: "http=host:port;https=host:port"
    let candidate = if trimmed.contains('=') && !trimmed.contains("://") {
        let mut https_val: Option<&str> = None;
        let mut http_val: Option<&str> = None;
        for part in trimmed.split(';') {
            let p = part.trim();
            if let Some((scheme, val)) = p.split_once('=') {
                let s = scheme.trim().to_ascii_lowercase();
                let v = val.trim();
                if v.is_empty() {
                    continue;
                }
                if s == "https" {
                    https_val = Some(v);
                } else if s == "http" {
                    http_val = Some(v);
                }
            }
        }
        https_val.or(http_val)?
    } else {
        trimmed
    };

    let lower = candidate.to_ascii_lowercase();
    if lower.starts_with("socks") {
        // WinHTTP does not speak SOCKS directly.
        return None;
    }
    let no_scheme = candidate
        .strip_prefix("http://")
        .or_else(|| candidate.strip_prefix("HTTP://"))
        .or_else(|| candidate.strip_prefix("https://"))
        .or_else(|| candidate.strip_prefix("HTTPS://"))
        .unwrap_or(candidate);
    let authority = no_scheme.split('/').next().unwrap_or(no_scheme).trim();
    // Strip optional user:pass@ prefix if present (local proxies typically have none).
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority)
        .trim();
    if host_port.is_empty() || !host_port.contains(':') {
        return None;
    }
    Some(host_port.to_string())
}

#[cfg(windows)]
fn read_windows_system_http_proxy() -> Option<String> {
    use std::ffi::c_void;
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    };

    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\0"
        .encode_utf16()
        .collect();
    let enable_name: Vec<u16> = "ProxyEnable\0".encode_utf16().collect();
    let server_name: Vec<u16> = "ProxyServer\0".encode_utf16().collect();

    let mut enabled: u32 = 0;
    let mut enabled_len: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(enable_name.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut enabled as *mut u32 as *mut c_void),
            Some(&mut enabled_len),
        )
    };
    if status.is_err() || enabled == 0 {
        return None;
    }

    let mut buf = [0u16; 512];
    let mut buf_bytes: u32 = (buf.len() * 2) as u32;
    let status2 = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(server_name.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut buf_bytes),
        )
    };
    if status2.is_err() || buf_bytes < 2 {
        return None;
    }
    let len_u16 = (buf_bytes as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..len_u16]);
    let s = s.trim_end_matches('\0');
    parse_http_proxy_server(s)
}

#[cfg(not(windows))]
fn read_windows_system_http_proxy() -> Option<String> {
    None
}

fn probe_known_local_proxy_port() -> Option<String> {
    for &port in KNOWN_LOCAL_PROXY_PORTS {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        if TcpStream::connect_timeout(&addr, Duration::from_millis(35)).is_ok() {
            return Some(format!("127.0.0.1:{port}"));
        }
    }
    None
}

/// Resolve an explicit local HTTP proxy (`host:port`) for external vendor quota endpoints.
/// Returns `None` if no proxy is detected — callers MUST NOT fall back to direct connections.
fn resolve_local_http_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(hp) = parse_http_proxy_server(&val) {
                return Some(hp);
            }
        }
    }
    if let Some(hp) = read_windows_system_http_proxy() {
        return Some(hp);
    }
    probe_known_local_proxy_port()
}

struct HttpQuotaResponse {
    status: u32,
    retry_after_sec: Option<u64>,
    body: String,
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn winhttp_proxied_https_get(
    proxy_host_port: &str,
    host: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> std::result::Result<HttpQuotaResponse, String> {
    use std::ffi::c_void;
    use std::mem::size_of;
    use windows::core::PCWSTR;
    use windows::Win32::Networking::WinHttp::{
        WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption,
        WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_NAMED_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2, WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_NEVER,
        WINHTTP_OPTION_SECURE_PROTOCOLS, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_RETRY_AFTER,
        WINHTTP_QUERY_STATUS_CODE,
    };

    struct Handle(*mut c_void);
    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let ua_wide = to_wide(&format!("Parley/{ENGINE_VERSION}"));
    let proxy_wide = to_wide(proxy_host_port);
    let bypass_wide = to_wide("<local>");
    let h_session = unsafe {
        WinHttpOpen(
            PCWSTR(ua_wide.as_ptr()),
            WINHTTP_ACCESS_TYPE_NAMED_PROXY,
            PCWSTR(proxy_wide.as_ptr()),
            PCWSTR(bypass_wide.as_ptr()),
            0,
        )
    };
    if h_session.is_null() {
        return Err(format!("WinHttpOpen failed: {}", std::io::Error::last_os_error()));
    }
    let h_session = Handle(h_session);

    unsafe {
        let _ = WinHttpSetTimeouts(h_session.0, 6_000, 8_000, 10_000, 12_000);
        let tls_flags = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3;
        let _ = WinHttpSetOption(
            Some(h_session.0 as *const c_void),
            WINHTTP_OPTION_SECURE_PROTOCOLS,
            Some(&tls_flags.to_ne_bytes()),
        );
    }

    let host_wide = to_wide(host);
    let h_connect = unsafe { WinHttpConnect(h_session.0, PCWSTR(host_wide.as_ptr()), 443, 0) };
    if h_connect.is_null() {
        return Err(format!(
            "WinHttpConnect failed for {host}: {}",
            std::io::Error::last_os_error()
        ));
    }
    let h_connect = Handle(h_connect);

    let verb_wide = to_wide("GET");
    let path_wide = to_wide(path);
    let h_request = unsafe {
        WinHttpOpenRequest(
            h_connect.0,
            PCWSTR(verb_wide.as_ptr()),
            PCWSTR(path_wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if h_request.is_null() {
        return Err(format!(
            "WinHttpOpenRequest failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let h_request = Handle(h_request);

    // Never follow redirects when sending Authorization headers.
    unsafe {
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            Some(h_request.0 as *const c_void),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&policy.to_ne_bytes()),
        );
    }

    let mut header_block = String::from("Accept: application/json\r\n");
    for (k, v) in extra_headers {
        header_block.push_str(k);
        header_block.push_str(": ");
        header_block.push_str(v);
        header_block.push_str("\r\n");
    }
    let headers_u16: Vec<u16> = header_block.encode_utf16().collect();

    unsafe {
        WinHttpSendRequest(h_request.0, Some(&headers_u16), None, 0, 0, 0)
            .map_err(|e| format!("proxy request failed: {e}"))?;
        WinHttpReceiveResponse(h_request.0, std::ptr::null_mut())
            .map_err(|e| format!("proxy response failed: {e}"))?;
    }

    let mut status: u32 = 0;
    let mut status_len = size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            h_request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(&mut status as *mut u32 as *mut c_void),
            &mut status_len,
            std::ptr::null_mut(),
        )
        .map_err(|e| format!("reading status failed: {e}"))?;
    }

    let mut retry_after_sec: Option<u64> = None;
    if status == 429 {
        let mut ra_buf = [0u16; 64];
        let mut ra_len = (ra_buf.len() * 2) as u32;
        if unsafe {
            WinHttpQueryHeaders(
                h_request.0,
                WINHTTP_QUERY_RETRY_AFTER,
                PCWSTR::null(),
                Some(ra_buf.as_mut_ptr() as *mut c_void),
                &mut ra_len,
                std::ptr::null_mut(),
            )
            .is_ok()
        } {
            let n = (ra_len as usize / 2).min(ra_buf.len());
            let txt = String::from_utf16_lossy(&ra_buf[..n]);
            if let Ok(sec) = txt.trim_end_matches('\0').trim().parse::<u64>() {
                retry_after_sec = Some(sec.min(3600));
            }
        }
    }

    let mut body = Vec::new();
    let mut chunk = [0u8; 4096];
    const MAX_BODY: usize = 256 * 1024;
    loop {
        let mut read: u32 = 0;
        let ok = unsafe {
            WinHttpReadData(
                h_request.0,
                chunk.as_mut_ptr() as *mut c_void,
                chunk.len() as u32,
                &mut read,
            )
        };
        if ok.is_err() || read == 0 {
            break;
        }
        let take = (read as usize).min(MAX_BODY.saturating_sub(body.len()));
        body.extend_from_slice(&chunk[..take]);
        if body.len() >= MAX_BODY {
            break;
        }
    }

    Ok(HttpQuotaResponse {
        status,
        retry_after_sec,
        body: String::from_utf8_lossy(&body).to_string(),
    })
}

#[cfg(not(windows))]
fn winhttp_proxied_https_get(
    _proxy_host_port: &str,
    _host: &str,
    _path: &str,
    _extra_headers: &[(&str, &str)],
) -> std::result::Result<HttpQuotaResponse, String> {
    Err("WinHTTP quota probe is only available on Windows".to_string())
}

// ---------------------------------------------------------------------------
// Claude Code & Codex quota parsers
// ---------------------------------------------------------------------------

fn strip_bom(s: &str) -> &str {
    s.trim_start_matches('\u{feff}')
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn value_epoch_ms(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_f64().and_then(|x| {
            if !x.is_finite() || x <= 0.0 {
                None
            } else if x > 1e12 {
                Some(x as u64)
            } else {
                Some((x * 1000.0) as u64)
            }
        }),
        Value::String(s) => {
            let trimmed = s.trim();
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
                return Some(dt.timestamp_millis().max(0) as u64);
            }
            trimmed.parse::<f64>().ok().and_then(|x| {
                if !x.is_finite() || x <= 0.0 {
                    None
                } else if x > 1e12 {
                    Some(x as u64)
                } else {
                    Some((x * 1000.0) as u64)
                }
            })
        }
        _ => None,
    }
}

fn format_codex_window_label(secs: f64) -> String {
    let h = secs / 3600.0;
    if (h - 5.0).abs() < 0.5 {
        "5h".to_string()
    } else if (h - 24.0 * 7.0).abs() < 2.0 {
        "weekly".to_string()
    } else if h >= 24.0 * 27.0 {
        "monthly".to_string()
    } else if h >= 24.0 {
        format!("{}d", (h / 24.0).round() as u64)
    } else if h >= 1.0 {
        format!("{}h", h.round() as u64)
    } else {
        format!("{}m", (secs / 60.0).round().max(1.0) as u64)
    }
}

fn epoch_ms_to_iso(ms: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms as i64)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// Parse Anthropic `/api/oauth/usage` JSON into remaining quota windows.
pub fn parse_claude_usage_json(body: &str) -> std::result::Result<Vec<QuotaWindow>, String> {
    let u: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let mut windows = Vec::new();
    for (key, label) in [
        ("five_hour", "5h"),
        ("seven_day", "weekly"),
        ("seven_day_opus", "weekly · Opus"),
        ("seven_day_sonnet", "weekly · Sonnet"),
    ] {
        if let Some(w) = u.get(key).filter(|w| w.is_object()) {
            if let Some(used) = w.get("utilization").and_then(Value::as_f64) {
                let remaining_pct = (100.0 - used).clamp(0.0, 100.0);
                let resets_at = w
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                windows.push(QuotaWindow {
                    label: label.to_string(),
                    remaining_pct,
                    resets_at,
                    group: String::new(),
                });
            }
        }
    }
    Ok(windows)
}

fn parse_codex_window_obj(w: &Value, now_ms: u64) -> Option<QuotaWindow> {
    let used = w.get("used_percent").and_then(Value::as_f64)?;
    let secs = w
        .get("limit_window_seconds")
        .and_then(Value::as_f64)
        .or_else(|| w.get("window_minutes").and_then(Value::as_f64).map(|m| m * 60.0))
        .unwrap_or(0.0);
    let resets_ms = w
        .get("reset_at")
        .or_else(|| w.get("resets_at"))
        .and_then(value_epoch_ms)
        .or_else(|| {
            w.get("reset_after_seconds")
                .or_else(|| w.get("resets_in_seconds"))
                .and_then(Value::as_f64)
                .filter(|&s| s.is_finite() && s > 0.0)
                .map(|s| now_ms.saturating_add((s * 1000.0) as u64))
        });
    Some(QuotaWindow {
        label: if secs > 0.0 {
            format_codex_window_label(secs)
        } else {
            "quota".to_string()
        },
        remaining_pct: (100.0 - used).clamp(0.0, 100.0),
        resets_at: resets_ms.map(epoch_ms_to_iso).unwrap_or_default(),
        group: String::new(),
    })
}

/// Parse ChatGPT `/backend-api/wham/usage` JSON into `(plan, windows)`.
pub fn parse_codex_usage_json(
    body: &str,
    now_ms: u64,
) -> std::result::Result<(String, Vec<QuotaWindow>), String> {
    let u: Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let rl = u.get("rate_limit").unwrap_or(&Value::Null);
    let windows: Vec<QuotaWindow> = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|k| rl.get(*k).and_then(|w| parse_codex_window_obj(w, now_ms)))
        .collect();
    let plan = u
        .get("plan_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((plan, windows))
}

fn find_json_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m
            .get(key)
            .or_else(|| m.values().find_map(|x| find_json_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_json_key(x, key)),
        _ => None,
    }
}

/// Read newest non-expired `rate_limits` snapshot written by Codex into its local session JSONLs.
pub fn read_codex_sessions_rate_limits(codex_home: &Path, now_ms: u64) -> Option<Vec<QuotaWindow>> {
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut stack = vec![codex_home.join("sessions")];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let p = entry.path();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file()
                && p.extension()
                    .map(|x| x.eq_ignore_ascii_case("jsonl"))
                    .unwrap_or(false)
            {
                if let Ok(m) = entry.metadata().and_then(|m| m.modified()) {
                    files.push((m, p));
                }
            }
        }
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (mtime, p) in files.into_iter().take(6) {
        let Ok(mut f) = std::fs::File::open(&p) else { continue };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let truncated = if len > 262_144 {
            let _ = f.seek(SeekFrom::End(-262_144));
            true
        } else {
            false
        };
        let mut raw = Vec::with_capacity(len.min(262_144) as usize);
        if f.read_to_end(&mut raw).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&raw);
        let slice = if truncated {
            match text.find('\n') {
                Some(i) => &text[i + 1..],
                None => &text[..],
            }
        } else {
            &text[..]
        };
        let file_at = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(now_ms);
        for line in slice.lines().rev().filter(|l| l.contains("\"rate_limits\"")) {
            let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
            let Some(rl) = find_json_key(&v, "rate_limits") else { continue };
            let at = v
                .get("timestamp")
                .or_else(|| find_json_key(&v, "timestamp"))
                .and_then(value_epoch_ms)
                .unwrap_or(file_at);
            let ws: Vec<QuotaWindow> = ["primary", "secondary"]
                .iter()
                .filter_map(|k| rl.get(*k).and_then(|w| parse_codex_window_obj(w, at)))
                .filter(|w| {
                    if w.resets_at.is_empty() {
                        true
                    } else {
                        chrono::DateTime::parse_from_rfc3339(&w.resets_at)
                            .map(|dt| (dt.timestamp_millis().max(0) as u64) > now_ms)
                            .unwrap_or(true)
                    }
                })
                .collect();
            if !ws.is_empty() {
                return Some(ws);
            }
        }
    }
    None
}

/// Inspect `<codex_home>/config.toml` for a non-`openai` top-level `model_provider`.
pub fn detect_codex_custom_provider(codex_home: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(codex_home.join("config.toml")).ok()?;
    let val: toml::Value = toml::from_str(strip_bom(&raw)).ok()?;
    let provider = val
        .get("model_provider")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if provider.eq_ignore_ascii_case("openai") {
        None
    } else {
        Some(provider.to_string())
    }
}

fn default_claude_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".claude"))
}

fn default_codex_dir() -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("CODEX_HOME") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".codex"))
}

struct CachedAgy {
    snapshot: AgyUsageSnapshot,
    fetched: Instant,
}

struct CachedVendorQuota {
    snapshot: VendorQuotaSnapshot,
    fetched: Instant,
    /// Earliest instant the next live HTTP call may be sent (enforces 10m floor & 429 backoff).
    next_allowed_probe: Instant,
}

/// Cached quota & local token usage monitor for Antigravity, Claude Code, and Codex.
pub struct UsageMonitor {
    storage: Arc<Storage>,
    cache_ttl: Duration,
    agy_cache: Mutex<Option<CachedAgy>>,
    claude_cache: Mutex<Option<CachedVendorQuota>>,
    codex_cache: Mutex<Option<CachedVendorQuota>>,
}

impl UsageMonitor {
    pub fn new(storage: Arc<Storage>, cache_ttl_sec: u64) -> Self {
        Self {
            storage,
            cache_ttl: Duration::from_secs(cache_ttl_sec),
            agy_cache: Mutex::new(None),
            claude_cache: Mutex::new(None),
            codex_cache: Mutex::new(None),
        }
    }

    pub fn fetch_agy_usage(&self, force_refresh: bool, timeout_sec: f64) -> AgyUsageSnapshot {
        if !force_refresh {
            let guard = self.agy_cache.lock().expect("agy usage cache lock");
            if let Some(cached) = guard.as_ref() {
                if cached.fetched.elapsed() < self.cache_ttl {
                    return cached.snapshot.clone();
                }
            }
        }

        let snap = match find_agy_binary() {
            None => AgyUsageSnapshot {
                available: false,
                fetched_at: utc_now_iso(),
                quotas: Vec::new(),
                raw: String::new(),
                error: "agy binary not found".to_string(),
            },
            Some(exe) => {
                let mut env: HashMap<String, String> = std::env::vars().collect();
                sanitize_agy_env(&mut env);
                env.retain(|k, _| !k.eq_ignore_ascii_case("NO_PROXY"));
                env.insert("NO_PROXY".to_string(), "127.0.0.1,localhost,::1".to_string());
                #[cfg(not(windows))]
                env.insert("no_proxy".to_string(), "127.0.0.1,localhost,::1".to_string());
                let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
                match run_process_in_job(RunProcessOptions {
                    cmd: ProcessCommand::Argv(vec![exe, "usage".to_string()]),
                    cwd: &cwd,
                    env: &env,
                    stdin_text: None,
                    timeout_sec,
                    log_path: None,
                    cancel: None,
                    on_stdout_line: None,
                }) {
                    Ok(res) if res.timed_out => AgyUsageSnapshot {
                        available: false,
                        fetched_at: utc_now_iso(),
                        quotas: Vec::new(),
                        raw: String::new(),
                        error: format!("agy usage timed out after {timeout_sec}s"),
                    },
                    Ok(res) => {
                        let raw = res.stdout_lines.join("\n").trim().to_string();
                        let quotas = parse_agy_usage_tsv(&raw);
                        let ok = res.exit_code == 0;
                        let error = if ok {
                            String::new()
                        } else if !res.stderr_text.trim().is_empty() {
                            res.stderr_text.trim().to_string()
                        } else if !raw.is_empty() {
                            raw.clone()
                        } else {
                            format!("exit {}", res.exit_code)
                        };
                        AgyUsageSnapshot {
                            available: ok,
                            fetched_at: utc_now_iso(),
                            quotas,
                            raw,
                            error,
                        }
                    }
                    Err(e) => AgyUsageSnapshot {
                        available: false,
                        fetched_at: utc_now_iso(),
                        quotas: Vec::new(),
                        raw: String::new(),
                        error: e.to_string(),
                    },
                }
            }
        };

        let mut guard = self.agy_cache.lock().expect("agy usage cache lock");
        // Never wipe a previously healthy quota snapshot when a transient `agy usage` probe
        // times out (e.g. while an active Antigravity turn is holding the CLI language server).
        if !snap.available {
            if let Some(prev) = guard.as_mut() {
                if prev.snapshot.available && !prev.snapshot.quotas.is_empty() {
                    prev.fetched = Instant::now();
                    let mut kept = prev.snapshot.clone();
                    kept.error = snap.error;
                    return kept;
                }
            }
        }
        *guard = Some(CachedAgy {
            snapshot: snap.clone(),
            fetched: Instant::now(),
        });
        snap
    }

    pub fn fetch_claude_usage(&self, force_refresh: bool) -> VendorQuotaSnapshot {
        let now = Instant::now();
        {
            let guard = self.claude_cache.lock().expect("claude usage cache lock");
            if let Some(cached) = guard.as_ref() {
                // Strictly honor the 10-minute floor & 429 backoff even on force_refresh.
                if now < cached.next_allowed_probe {
                    return cached.snapshot.clone();
                }
                if !force_refresh && cached.fetched.elapsed() < CLAUDE_MIN_INTERVAL {
                    return cached.snapshot.clone();
                }
            }
        }

        let Some(dir) = default_claude_dir() else {
            return VendorQuotaSnapshot {
                status: "unavailable".to_string(),
                fetched_at: utc_now_iso(),
                ..Default::default()
            };
        };
        let cred_path = dir.join(".credentials.json");
        let Ok(raw_cred) = std::fs::read_to_string(&cred_path) else {
            return VendorQuotaSnapshot {
                status: "signed_out".to_string(),
                fetched_at: utc_now_iso(),
                error: "No Claude Code subscription credentials found".to_string(),
                ..Default::default()
            };
        };
        let Ok(cred_json) = serde_json::from_str::<Value>(strip_bom(&raw_cred)) else {
            return VendorQuotaSnapshot {
                status: "error".to_string(),
                fetched_at: utc_now_iso(),
                error: "Could not parse Claude credentials".to_string(),
                ..Default::default()
            };
        };
        let Some(oauth) = cred_json.get("claudeAiOauth") else {
            return VendorQuotaSnapshot {
                status: "signed_out".to_string(),
                fetched_at: utc_now_iso(),
                error: "Claude Code is not signed in with a subscription account".to_string(),
                ..Default::default()
            };
        };
        let Some(token) = oauth
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return VendorQuotaSnapshot {
                status: "signed_out".to_string(),
                fetched_at: utc_now_iso(),
                error: "Claude Code OAuth token missing".to_string(),
                ..Default::default()
            };
        };
        if oauth
            .get("expiresAt")
            .and_then(value_epoch_ms)
            .map(|exp| exp < now_epoch_ms())
            .unwrap_or(false)
        {
            return VendorQuotaSnapshot {
                status: "signed_out".to_string(),
                fetched_at: utc_now_iso(),
                error: "Claude Code token expired; run a turn in Claude Code to renew".to_string(),
                ..Default::default()
            };
        }
        let plan = oauth
            .get("subscriptionType")
            .and_then(Value::as_str)
            .map(|s| {
                let mut ch = s.chars();
                ch.next()
                    .map(|f| f.to_uppercase().collect::<String>() + ch.as_str())
                    .unwrap_or_default()
            })
            .unwrap_or_default();

        // Strictly proxy-only: never probe Anthropic directly.
        let Some(proxy) = resolve_local_http_proxy() else {
            return VendorQuotaSnapshot {
                status: "no_proxy".to_string(),
                plan,
                fetched_at: utc_now_iso(),
                error: "No local HTTP proxy detected (quota check never connects directly)"
                    .to_string(),
                ..Default::default()
            };
        };

        let auth_val = format!("Bearer {token}");
        let headers = [
            ("Authorization", auth_val.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("anthropic-version", "2023-06-01"),
        ];
        let (snap, next_allowed) = match winhttp_proxied_https_get(
            &proxy,
            "api.anthropic.com",
            "/api/oauth/usage",
            &headers,
        ) {
            Ok(resp) if (200..300).contains(&resp.status) => {
                match parse_claude_usage_json(&resp.body) {
                    Ok(windows) if !windows.is_empty() => (
                        VendorQuotaSnapshot {
                            available: true,
                            status: "ok".to_string(),
                            plan,
                            fetched_at: utc_now_iso(),
                            windows,
                            source: format!("Anthropic usage via {proxy}"),
                            error: String::new(),
                        },
                        Instant::now() + CLAUDE_MIN_INTERVAL,
                    ),
                    Ok(_) => (
                        VendorQuotaSnapshot {
                            status: "error".to_string(),
                            plan,
                            fetched_at: utc_now_iso(),
                            error: "Anthropic usage returned no quota windows".to_string(),
                            ..Default::default()
                        },
                        Instant::now() + CLAUDE_MIN_INTERVAL,
                    ),
                    Err(e) => (
                        VendorQuotaSnapshot {
                            status: "error".to_string(),
                            plan,
                            fetched_at: utc_now_iso(),
                            error: e,
                            ..Default::default()
                        },
                        Instant::now() + CLAUDE_MIN_INTERVAL,
                    ),
                }
            }
            Ok(resp) if resp.status == 429 => {
                let wait = resp.retry_after_sec.unwrap_or(600).max(600);
                let prev_good = self
                    .claude_cache
                    .lock()
                    .expect("claude usage cache lock")
                    .as_ref()
                    .filter(|c| c.snapshot.available)
                    .map(|c| c.snapshot.clone());
                let snap = prev_good.unwrap_or_else(|| VendorQuotaSnapshot {
                    status: "rate_limited".to_string(),
                    plan,
                    fetched_at: utc_now_iso(),
                    error: format!("Anthropic usage rate-limited (429); backing off {wait}s"),
                    ..Default::default()
                });
                (snap, Instant::now() + Duration::from_secs(wait))
            }
            Ok(resp) if resp.status == 401 || resp.status == 403 => (
                VendorQuotaSnapshot {
                    status: "signed_out".to_string(),
                    plan,
                    fetched_at: utc_now_iso(),
                    error: format!("Claude Code auth expired (HTTP {})", resp.status),
                    ..Default::default()
                },
                Instant::now() + CLAUDE_MIN_INTERVAL,
            ),
            Ok(resp) => (
                VendorQuotaSnapshot {
                    status: "error".to_string(),
                    plan,
                    fetched_at: utc_now_iso(),
                    error: format!("HTTP {}", resp.status),
                    ..Default::default()
                },
                Instant::now() + CLAUDE_MIN_INTERVAL,
            ),
            Err(e) => (
                VendorQuotaSnapshot {
                    status: "error".to_string(),
                    plan,
                    fetched_at: utc_now_iso(),
                    error: e,
                    ..Default::default()
                },
                Instant::now() + Duration::from_secs(60),
            ),
        };

        let mut guard = self.claude_cache.lock().expect("claude usage cache lock");
        *guard = Some(CachedVendorQuota {
            snapshot: snap.clone(),
            fetched: Instant::now(),
            next_allowed_probe: next_allowed,
        });
        snap
    }

    pub fn fetch_codex_usage(&self, force_refresh: bool) -> VendorQuotaSnapshot {
        let now = Instant::now();
        {
            let guard = self.codex_cache.lock().expect("codex usage cache lock");
            if let Some(cached) = guard.as_ref() {
                if now < cached.next_allowed_probe {
                    return cached.snapshot.clone();
                }
                if !force_refresh && cached.fetched.elapsed() < CODEX_MIN_INTERVAL {
                    return cached.snapshot.clone();
                }
            }
        }

        let Some(codex_dir) = default_codex_dir() else {
            return VendorQuotaSnapshot {
                status: "unavailable".to_string(),
                fetched_at: utc_now_iso(),
                ..Default::default()
            };
        };

        let custom_provider = detect_codex_custom_provider(&codex_dir);
        let auth_json = std::fs::read_to_string(codex_dir.join("auth.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(strip_bom(&t)).ok());
        let tokens = auth_json.as_ref().and_then(|a| a.get("tokens")).filter(|t| {
            t.get("access_token")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        });

        let now_ms = now_epoch_ms();
        let (snap, next_allowed) = if custom_provider.is_some() && tokens.is_none() {
            // Custom API/relay provider without ChatGPT subscription login.
            let prov = custom_provider.unwrap_or_default();
            if let Some(windows) = read_codex_sessions_rate_limits(&codex_dir, now_ms) {
                (
                    VendorQuotaSnapshot {
                        available: true,
                        status: "ok".to_string(),
                        plan: prov,
                        fetched_at: utc_now_iso(),
                        windows,
                        source: "Codex session log".to_string(),
                        error: String::new(),
                    },
                    Instant::now() + Duration::from_secs(60),
                )
            } else {
                (
                    VendorQuotaSnapshot {
                        available: false,
                        status: "custom_provider".to_string(),
                        plan: prov.clone(),
                        fetched_at: utc_now_iso(),
                        windows: Vec::new(),
                        source: format!("custom_provider ({prov})"),
                        error: String::new(),
                    },
                    Instant::now() + Duration::from_secs(60),
                )
            }
        } else if let Some(t) = tokens {
            let token = t
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let account_id = t.get("account_id").and_then(Value::as_str);
            match resolve_local_http_proxy() {
                Some(proxy) => {
                    let auth_val = format!("Bearer {token}");
                    let mut headers: Vec<(&str, &str)> = vec![("Authorization", auth_val.as_str())];
                    if let Some(acc) = account_id {
                        headers.push(("ChatGPT-Account-Id", acc));
                    }
                    match winhttp_proxied_https_get(
                        &proxy,
                        "chatgpt.com",
                        "/backend-api/wham/usage",
                        &headers,
                    ) {
                        Ok(resp) if (200..300).contains(&resp.status) => {
                            match parse_codex_usage_json(&resp.body, now_ms) {
                                Ok((plan, windows)) if !windows.is_empty() => (
                                    VendorQuotaSnapshot {
                                        available: true,
                                        status: "ok".to_string(),
                                        plan,
                                        fetched_at: utc_now_iso(),
                                        windows,
                                        source: format!("ChatGPT usage via {proxy}"),
                                        error: String::new(),
                                    },
                                    Instant::now() + CODEX_MIN_INTERVAL,
                                ),
                                _ => fallback_codex_sessions(
                                    &codex_dir,
                                    now_ms,
                                    custom_provider,
                                    "ChatGPT usage returned no windows",
                                ),
                            }
                        }
                        Ok(resp) if resp.status == 429 => {
                            let wait = resp.retry_after_sec.unwrap_or(300).max(300);
                            (
                                VendorQuotaSnapshot {
                                    status: "rate_limited".to_string(),
                                    fetched_at: utc_now_iso(),
                                    error: format!("Codex usage rate-limited (429); backing off {wait}s"),
                                    ..Default::default()
                                },
                                Instant::now() + Duration::from_secs(wait),
                            )
                        }
                        Ok(resp) if resp.status == 401 || resp.status == 403 => (
                            VendorQuotaSnapshot {
                                status: "signed_out".to_string(),
                                fetched_at: utc_now_iso(),
                                error: format!("Codex auth expired (HTTP {})", resp.status),
                                ..Default::default()
                            },
                            Instant::now() + CODEX_MIN_INTERVAL,
                        ),
                        Ok(resp) => fallback_codex_sessions(
                            &codex_dir,
                            now_ms,
                            custom_provider,
                            &format!("HTTP {}", resp.status),
                        ),
                        Err(e) => fallback_codex_sessions(&codex_dir, now_ms, custom_provider, &e),
                    }
                }
                None => fallback_codex_sessions(
                    &codex_dir,
                    now_ms,
                    custom_provider,
                    "No local HTTP proxy detected",
                ),
            }
        } else if let Some(windows) = read_codex_sessions_rate_limits(&codex_dir, now_ms) {
            (
                VendorQuotaSnapshot {
                    available: true,
                    status: "ok".to_string(),
                    plan: custom_provider.unwrap_or_default(),
                    fetched_at: utc_now_iso(),
                    windows,
                    source: "Codex session log".to_string(),
                    error: String::new(),
                },
                Instant::now() + Duration::from_secs(60),
            )
        } else if let Some(prov) = custom_provider {
            (
                VendorQuotaSnapshot {
                    available: false,
                    status: "custom_provider".to_string(),
                    plan: prov.clone(),
                    fetched_at: utc_now_iso(),
                    windows: Vec::new(),
                    source: format!("custom_provider ({prov})"),
                    error: String::new(),
                },
                Instant::now() + Duration::from_secs(60),
            )
        } else {
            (
                VendorQuotaSnapshot {
                    available: false,
                    status: "signed_out".to_string(),
                    fetched_at: utc_now_iso(),
                    error: "No ChatGPT subscription credentials found in ~/.codex/auth.json"
                        .to_string(),
                    ..Default::default()
                },
                Instant::now() + Duration::from_secs(60),
            )
        };

        let mut guard = self.codex_cache.lock().expect("codex usage cache lock");
        *guard = Some(CachedVendorQuota {
            snapshot: snap.clone(),
            fetched: Instant::now(),
            next_allowed_probe: next_allowed,
        });
        snap
    }

    pub fn snapshot(&self, force_refresh: bool, repo_path: Option<&str>) -> Result<UsageSnapshot> {
        let (agy, claude, codex) = std::thread::scope(|s| {
            let h_agy = s.spawn(|| self.fetch_agy_usage(force_refresh, 30.0));
            let h_claude = s.spawn(|| self.fetch_claude_usage(force_refresh));
            let h_codex = s.spawn(|| self.fetch_codex_usage(force_refresh));
            let agy = h_agy.join().unwrap_or_else(|_| AgyUsageSnapshot {
                available: false,
                fetched_at: utc_now_iso(),
                quotas: Vec::new(),
                raw: String::new(),
                error: "agy usage worker panicked".to_string(),
            });
            let claude = h_claude.join().unwrap_or_default();
            let codex = h_codex.join().unwrap_or_default();
            (agy, claude, codex)
        });

        Ok(UsageSnapshot {
            agy,
            claude,
            codex,
            local_stats: self.storage.vendor_stats(repo_path)?,
            note: "Antigravity uses official `agy usage`; Claude Code & Codex quotas probe via local proxy only with strict rate-limit floors (never direct, never refreshing tokens).".to_string(),
        })
    }
}

fn fallback_codex_sessions(
    codex_dir: &Path,
    now_ms: u64,
    custom_provider: Option<String>,
    err: &str,
) -> (VendorQuotaSnapshot, Instant) {
    if let Some(windows) = read_codex_sessions_rate_limits(codex_dir, now_ms) {
        return (
            VendorQuotaSnapshot {
                available: true,
                status: "ok".to_string(),
                plan: custom_provider.unwrap_or_default(),
                fetched_at: utc_now_iso(),
                windows,
                source: "Codex session log".to_string(),
                error: String::new(),
            },
            Instant::now() + Duration::from_secs(60),
        );
    }
    if let Some(prov) = custom_provider {
        return (
            VendorQuotaSnapshot {
                available: false,
                status: "custom_provider".to_string(),
                plan: prov.clone(),
                fetched_at: utc_now_iso(),
                windows: Vec::new(),
                source: format!("custom_provider ({prov})"),
                error: String::new(),
            },
            Instant::now() + Duration::from_secs(60),
        );
    }
    let status = if err.contains("No local HTTP proxy") {
        "no_proxy"
    } else {
        "error"
    };
    (
        VendorQuotaSnapshot {
            available: false,
            status: status.to_string(),
            fetched_at: utc_now_iso(),
            error: err.to_string(),
            ..Default::default()
        },
        Instant::now() + Duration::from_secs(60),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_pool_separates_gemini_from_claude_and_gpt() {
        let raw = "\
Gemini Models\tWeekly Limit Remaining\t91%\t2026-12-20T04:42:14Z
Gemini Models\tFive Hour Limit Remaining\t97%\t2026-12-14T11:28:55Z
Claude and GPT models\tWeekly Limit Remaining\t65%\t2026-12-18T03:04:05Z
Claude and GPT models\tFive Hour Limit Remaining\t100%\t
";
        let rows = parse_agy_usage_tsv(raw);
        assert_eq!(rows.len(), 4);
        assert_eq!(agy_pool_for_model(""), AgyQuotaPool::Gemini);
        assert_eq!(agy_pool_for_model("Gemini 4 Neon"), AgyQuotaPool::Gemini);
        assert_eq!(agy_pool_for_model("claude-opus-4-6"), AgyQuotaPool::ClaudeAndGpt);
        assert_eq!(agy_pool_for_model("gpt-5.4"), AgyQuotaPool::ClaudeAndGpt);

        assert_eq!(agy_pool_remaining_pct(&rows, AgyQuotaPool::Gemini), Some(91.0));
        assert_eq!(agy_pool_remaining_pct(&rows, AgyQuotaPool::ClaudeAndGpt), Some(65.0));
        assert_eq!(agy_remaining_pct_for_model(&rows, "gemini-4-neon"), Some(91.0));
        assert_eq!(agy_remaining_pct_for_model(&rows, "claude-sonnet"), Some(65.0));
    }

    #[test]
    fn parse_http_proxy_server_handles_all_common_formats() {
        assert_eq!(
            parse_http_proxy_server("http://127.0.0.1:7890/"),
            Some("127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_http_proxy_server("127.0.0.1:7890"),
            Some("127.0.0.1:7890".to_string())
        );
        assert_eq!(
            parse_http_proxy_server("http=127.0.0.1:7890;https=127.0.0.1:7897"),
            Some("127.0.0.1:7897".to_string())
        );
        assert_eq!(parse_http_proxy_server("socks5://127.0.0.1:10808"), None);
    }

    #[test]
    fn parse_claude_and_codex_usage_payloads() {
        let claude_json = r#"{
            "five_hour": {"utilization": 22.5, "resets_at": "2026-12-14T12:00:00Z"},
            "seven_day": {"utilization": 40.0, "resets_at": "2026-12-20T00:00:00Z"}
        }"#;
        let cw = parse_claude_usage_json(claude_json).unwrap();
        assert_eq!(cw.len(), 2);
        assert_eq!(cw[0].label, "5h");
        assert!((cw[0].remaining_pct - 77.5).abs() < 1e-6);
        assert_eq!(cw[1].label, "weekly");
        assert!((cw[1].remaining_pct - 60.0).abs() < 1e-6);

        let codex_json = r#"{
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 15.0, "limit_window_seconds": 18000, "reset_after_seconds": 3600},
                "secondary_window": {"used_percent": 35.0, "limit_window_seconds": 604800, "reset_after_seconds": 86400}
            }
        }"#;
        let (plan, xw) = parse_codex_usage_json(codex_json, 1_797_000_000_000).unwrap();
        assert_eq!(plan, "plus");
        assert_eq!(xw.len(), 2);
        assert_eq!(xw[0].label, "5h");
        assert!((xw[0].remaining_pct - 85.0).abs() < 1e-6);
        assert_eq!(xw[1].label, "weekly");
        assert!((xw[1].remaining_pct - 65.0).abs() < 1e-6);
    }
}
