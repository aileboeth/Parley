//! Read-only Antigravity `agy usage` TSV quota reader (cached) + local Parley token telemetry.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;

use crate::error::Result;
use crate::models::{AgyQuotaRow, AgyUsageSnapshot, UsageSnapshot};
use crate::runners::agy::{find_agy_binary, sanitize_agy_env};
use crate::storage::{utc_now_iso, Storage};
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

fn pct_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)%").unwrap())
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

struct CachedAgy {
    snapshot: AgyUsageSnapshot,
    fetched: Instant,
}

/// Cached quota & local token usage monitor.
///
/// Strictly never touches Claude/Codex OAuth tokens; only runs official `agy usage`
/// for Antigravity quota and aggregates Parley's own SQLite token counters.
pub struct UsageMonitor {
    storage: Arc<Storage>,
    cache_ttl: Duration,
    cache: Mutex<Option<CachedAgy>>,
}

impl UsageMonitor {
    pub fn new(storage: Arc<Storage>, cache_ttl_sec: u64) -> Self {
        Self {
            storage,
            cache_ttl: Duration::from_secs(cache_ttl_sec),
            cache: Mutex::new(None),
        }
    }

    pub fn fetch_agy_usage(&self, force_refresh: bool, timeout_sec: f64) -> AgyUsageSnapshot {
        if !force_refresh {
            let guard = self.cache.lock().expect("usage cache lock");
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

        let mut guard = self.cache.lock().expect("usage cache lock");
        *guard = Some(CachedAgy {
            snapshot: snap.clone(),
            fetched: Instant::now(),
        });
        snap
    }

    pub fn snapshot(&self, force_refresh: bool, repo_path: Option<&str>) -> Result<UsageSnapshot> {
        Ok(UsageSnapshot {
            agy: self.fetch_agy_usage(force_refresh, 30.0),
            local_stats: self.storage.vendor_stats(repo_path)?,
            note: "Claude Code and Codex quotas are never probed via OAuth scraping; local_stats tracks all tokens and cache hits recorded by Parley.".to_string(),
        })
    }
}
