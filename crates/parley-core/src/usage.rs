//! Quota readers for Antigravity (`agy usage` TSV), Claude Code (zero-network local
//! `<parley_home>/data/claude-quota-cache.json` populated by official `statusLine` and turn
//! telemetry), and Codex (offline local session logs + custom-provider detection), plus local
//! Parley SQLite token telemetry.
//!
//! Never reads third-party OAuth credentials (`.credentials.json`, `~/.codex/auth.json`) and
//! never issues outbound HTTP requests to Anthropic or ChatGPT usage endpoints.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::claude_sync::atomic_write_file;
use crate::config::default_parley_home;
use crate::error::Result;
use crate::models::{
    AgyQuotaRow, AgyUsageSnapshot, QuotaWindow, UsageSnapshot, VendorQuotaSnapshot,
};
use crate::runners::agy::{find_agy_binary, sanitize_agy_env};
use crate::runners::QuotaObservation;
use crate::storage::{utc_now_iso, Storage};
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

/// Short local-file read throttle for offline Codex session-log scanning when `!force_refresh`.
const CODEX_LOCAL_CACHE_TTL: Duration = Duration::from_secs(5);

/// Tolerance in seconds for `resets_at` jitter (e.g., ISO rounding vs epoch integers or clock
/// skew) within the same quota window across JS/PY/PS1 `statusLine` scripts, `usage.rs`, and
/// `engine.rs`.
pub(crate) const CLAUDE_QUOTA_RESET_JITTER_SECS: u64 = 120;

fn pct_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)%").unwrap())
}

pub(crate) fn claude_quota_cache_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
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
// Timestamp & formatting helpers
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

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn normalize_epoch_secs(ts: u64) -> u64 {
    if ts > 1_000_000_000_000 {
        ts / 1000
    } else {
        ts
    }
}

fn iso_to_epoch_secs(iso: &str) -> Option<u64> {
    let trimmed = iso.trim();
    if trimmed.is_empty() {
        return None;
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .and_then(|dt| u64::try_from(dt.timestamp()).ok())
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

fn epoch_secs_to_iso(secs: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Local, zero-network Claude Code quota cache
// ---------------------------------------------------------------------------

/// One quota window stored in `<parley_home>/data/claude-quota-cache.json`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaudeQuotaWindowCache {
    /// Percentage used in `0.0..=100.0`.
    pub used_percentage: f64,
    /// Unix timestamp in seconds when this window resets (`0` = unknown).
    #[serde(default)]
    pub resets_at: u64,
    /// Unix timestamp in seconds when this specific window last increased or rolled over
    /// (`0` falls back to top-level `ClaudeQuotaCache::observed_at` for legacy cache files).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub observed_at: u64,
}

impl ClaudeQuotaWindowCache {
    /// Effective observation timestamp for this window, falling back to top-level `observed_at`
    /// when reading legacy cache files that predate per-window timestamps.
    pub fn effective_observed_at(&self, fallback_observed_at: u64) -> u64 {
        if self.observed_at > 0 {
            normalize_epoch_secs(self.observed_at)
        } else {
            normalize_epoch_secs(fallback_observed_at)
        }
    }
}

/// Persisted local Claude quota telemetry populated by official Claude Code `statusLine`
/// updates and in-process turn telemetry (`rate_limit_event`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClaudeQuotaCache {
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub observed_at: u64,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<ClaudeQuotaWindowCache>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<ClaudeQuotaWindowCache>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_costs: BTreeMap<String, f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instance_costs: BTreeMap<String, f64>,
}

/// Canonical legacy/default path to Parley's local Claude quota cache
/// (`<parley_home>/data/claude-quota-cache.json`).
pub fn claude_quota_cache_path(parley_home: &Path) -> PathBuf {
    parley_home.join("data").join("claude-quota-cache.json")
}

/// Mode-scoped path to Parley's local Claude quota cache so retiring old-home PTY `statusLine`
/// processes can never pollute the new home's quota cache after an `isolate_claude_home` switch:
/// - `isolate_claude_home == true`: `<parley_home>/data/claude-quota-cache-isolated.json`
/// - `isolate_claude_home == false`: `<parley_home>/data/claude-quota-cache-system.json`
pub fn claude_quota_cache_path_for_mode(parley_home: &Path, isolate_claude_home: bool) -> PathBuf {
    let file_name = if isolate_claude_home {
        "claude-quota-cache-isolated.json"
    } else {
        "claude-quota-cache-system.json"
    };
    parley_home.join("data").join(file_name)
}

fn remove_claude_quota_cache_for_mode_unlocked(parley_home: &Path, isolate_claude_home: bool) {
    let _ = std::fs::remove_file(claude_quota_cache_path_for_mode(
        parley_home,
        isolate_claude_home,
    ));
    if !isolate_claude_home {
        let _ = std::fs::remove_file(claude_quota_cache_path(parley_home));
    }
}

/// Remove the mode-scoped Claude quota cache file under `claude_quota_cache_lock()`.
/// When `isolate_claude_home == false`, also removes any legacy `claude-quota-cache.json`.
pub fn delete_claude_quota_cache_for_mode(parley_home: &Path, isolate_claude_home: bool) {
    let _guard = claude_quota_cache_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    remove_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home);
}

/// Remove `<parley_home>/data/claude-quota-cache-system.json` (and legacy
/// `claude-quota-cache.json`) under `claude_quota_cache_lock()`.
pub fn delete_claude_quota_cache(parley_home: &Path) {
    delete_claude_quota_cache_for_mode(parley_home, false);
}

/// Conditionally remove the mode-scoped Claude quota cache file while holding
/// `claude_quota_cache_lock()` so callers can gate deletion against an epoch check.
pub(crate) fn delete_claude_quota_cache_for_mode_if(
    parley_home: &Path,
    isolate_claude_home: bool,
    pred: impl FnOnce() -> bool,
) {
    let _guard = claude_quota_cache_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if pred() {
        remove_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home);
    }
}

fn normalize_window_cache(w: ClaudeQuotaWindowCache) -> Option<ClaudeQuotaWindowCache> {
    if !w.used_percentage.is_finite() {
        return None;
    }
    Some(ClaudeQuotaWindowCache {
        used_percentage: w.used_percentage.clamp(0.0, 100.0),
        resets_at: normalize_epoch_secs(w.resets_at),
        observed_at: normalize_epoch_secs(w.observed_at),
    })
}

fn read_claude_quota_cache_at_path_unlocked(path: &Path) -> Option<ClaudeQuotaCache> {
    let raw = std::fs::read_to_string(path).ok()?;
    let clean = strip_bom(&raw).trim();
    if clean.is_empty() {
        return None;
    }
    let mut parsed: ClaudeQuotaCache = serde_json::from_str(clean).ok()?;
    parsed.observed_at = normalize_epoch_secs(parsed.observed_at);
    parsed.five_hour = parsed.five_hour.and_then(normalize_window_cache);
    parsed.seven_day = parsed.seven_day.and_then(normalize_window_cache);
    parsed
        .session_costs
        .retain(|k, v| !k.trim().is_empty() && v.is_finite() && *v >= 0.0);
    parsed
        .instance_costs
        .retain(|k, v| !k.trim().is_empty() && v.is_finite() && *v >= 0.0);
    Some(parsed)
}

fn read_claude_quota_cache_for_mode_unlocked(
    parley_home: &Path,
    isolate_claude_home: bool,
) -> Option<ClaudeQuotaCache> {
    let scoped = claude_quota_cache_path_for_mode(parley_home, isolate_claude_home);
    if let Some(parsed) = read_claude_quota_cache_at_path_unlocked(&scoped) {
        return Some(parsed);
    }
    // Backward compatibility: when reading System Default mode (`isolate == false`) and
    // `-system.json` does not exist yet, fall back to legacy `claude-quota-cache.json`.
    if !isolate_claude_home && !scoped.exists() {
        return read_claude_quota_cache_at_path_unlocked(&claude_quota_cache_path(parley_home));
    }
    None
}

/// Read the mode-scoped Claude quota cache if present and valid (falling back to legacy
/// `data/claude-quota-cache.json` when `isolate_claude_home == false` and `-system.json`
/// does not exist yet).
pub fn read_claude_quota_cache_for_mode(
    parley_home: &Path,
    isolate_claude_home: bool,
) -> Option<ClaudeQuotaCache> {
    let _guard = claude_quota_cache_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    read_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home)
}

/// Read the system-mode Claude quota cache (or legacy `claude-quota-cache.json`) if present.
pub fn read_claude_quota_cache(parley_home: &Path) -> Option<ClaudeQuotaCache> {
    read_claude_quota_cache_for_mode(parley_home, false)
}

pub(crate) fn merge_quota_window(
    existing: Option<ClaudeQuotaWindowCache>,
    incoming: Option<ClaudeQuotaWindowCache>,
    existing_observed_at: u64,
    incoming_observed_at: u64,
    now_secs: u64,
    fallback_window_secs: u64,
) -> (Option<ClaudeQuotaWindowCache>, bool) {
    let incoming = incoming.and_then(normalize_window_cache).map(|mut w| {
        w.observed_at = w.effective_observed_at(incoming_observed_at);
        w
    });
    let existing = existing.and_then(normalize_window_cache).map(|mut w| {
        w.observed_at = w.effective_observed_at(existing_observed_at);
        w
    });

    match (existing, incoming) {
        (None, None) => (None, false),
        (Some(old), None) => (Some(old), false),
        (None, Some(new)) => (Some(new), true),
        (Some(old), Some(new)) => {
            if new.resets_at > 0 && old.resets_at > 0 {
                if new.resets_at.saturating_add(CLAUDE_QUOTA_RESET_JITTER_SECS) < old.resets_at {
                    // Older window (beyond ±120s jitter): keep the newer window reading.
                    (Some(old), false)
                } else if new.resets_at
                    > old.resets_at.saturating_add(CLAUDE_QUOTA_RESET_JITTER_SECS)
                    || old.resets_at <= now_secs
                {
                    // Newer window rolled over (beyond +120s jitter or old already expired).
                    (Some(new), true)
                } else {
                    // Same window within ±120s jitter: take max(used_percentage) and max(resets_at).
                    // Only advance per-window observed_at when used_percentage actually increases.
                    let increased = new.used_percentage > old.used_percentage;
                    let merged_reset = old.resets_at.max(new.resets_at);
                    if increased {
                        (
                            Some(ClaudeQuotaWindowCache {
                                used_percentage: new.used_percentage,
                                resets_at: merged_reset,
                                observed_at: old.observed_at.max(new.observed_at),
                            }),
                            true,
                        )
                    } else if merged_reset > old.resets_at {
                        (
                            Some(ClaudeQuotaWindowCache {
                                used_percentage: old.used_percentage,
                                resets_at: merged_reset,
                                observed_at: old.observed_at,
                            }),
                            true,
                        )
                    } else {
                        (Some(old), false)
                    }
                }
            } else if new.resets_at == 0 && old.resets_at > 0 {
                if old.resets_at > now_secs {
                    // Existing window is still active; preserve its reset timestamp and monotonic max.
                    // Never advance observed_at on equal or lower readings.
                    if new.used_percentage > old.used_percentage {
                        (
                            Some(ClaudeQuotaWindowCache {
                                used_percentage: new.used_percentage,
                                resets_at: old.resets_at,
                                observed_at: old.observed_at.max(new.observed_at),
                            }),
                            true,
                        )
                    } else {
                        (Some(old), false)
                    }
                } else {
                    // Existing window already expired.
                    (Some(new), true)
                }
            } else if new.resets_at > 0 && old.resets_at == 0 {
                (Some(new), true)
            } else {
                // Neither reading has a known reset timestamp; check expiry using THIS window's
                // own observed_at (never extended by updates to the other window or equal ticks).
                let ref_now = new.observed_at.max(now_secs);
                if old.observed_at > 0
                    && ref_now >= old.observed_at.saturating_add(fallback_window_secs)
                {
                    (Some(new), true)
                } else if new.used_percentage > old.used_percentage {
                    (
                        Some(ClaudeQuotaWindowCache {
                            used_percentage: new.used_percentage,
                            resets_at: 0,
                            observed_at: old.observed_at.max(new.observed_at),
                        }),
                        true,
                    )
                } else {
                    (Some(old), false)
                }
            }
        }
    }
}

fn write_claude_quota_cache_for_mode_unlocked(
    parley_home: &Path,
    isolate_claude_home: bool,
    cache: &ClaudeQuotaCache,
) -> Result<()> {
    let existing = read_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home);
    let now_secs = now_epoch_secs();
    let incoming_obs = if cache.observed_at > 0 {
        normalize_epoch_secs(cache.observed_at)
    } else {
        iso_to_epoch_secs(&cache.updated_at).unwrap_or(now_secs)
    };
    let existing_obs = existing
        .as_ref()
        .map(|e| {
            if e.observed_at > 0 {
                e.observed_at
            } else {
                iso_to_epoch_secs(&e.updated_at).unwrap_or(0)
            }
        })
        .unwrap_or(0);

    let (five_hour, fh_accepted) = merge_quota_window(
        existing.as_ref().and_then(|e| e.five_hour),
        cache.five_hour,
        existing_obs,
        incoming_obs,
        now_secs,
        5 * 3600,
    );
    let (seven_day, sd_accepted) = merge_quota_window(
        existing.as_ref().and_then(|e| e.seven_day),
        cache.seven_day,
        existing_obs,
        incoming_obs,
        now_secs,
        7 * 24 * 3600,
    );

    let incoming_plan = cache.plan.trim();
    let existing_plan = existing.as_ref().map(|e| e.plan.as_str()).unwrap_or("");
    let plan_changed = !incoming_plan.is_empty() && incoming_plan != existing_plan;

    let mut session_costs: BTreeMap<String, f64> = existing
        .as_ref()
        .map(|e| e.session_costs.clone())
        .unwrap_or_default();
    let mut costs_changed = false;
    for (sid, &cost) in &cache.session_costs {
        let sid_trimmed = sid.trim();
        if sid_trimmed.is_empty() || !cost.is_finite() || cost < 0.0 {
            continue;
        }
        let rounded = (cost * 1_000_000.0).round() / 1_000_000.0;
        let prev = session_costs.get(sid_trimmed).copied();
        if prev.is_none_or(|p| rounded > p + 1e-9) {
            session_costs.insert(sid_trimmed.to_string(), rounded);
            costs_changed = true;
        }
    }

    let mut instance_costs: BTreeMap<String, f64> = existing
        .as_ref()
        .map(|e| e.instance_costs.clone())
        .unwrap_or_default();
    for (inst_id, &cost) in &cache.instance_costs {
        let inst_trimmed = inst_id.trim();
        if inst_trimmed.is_empty() || !cost.is_finite() || cost < 0.0 {
            continue;
        }
        let rounded = (cost * 1_000_000.0).round() / 1_000_000.0;
        let prev = instance_costs.get(inst_trimmed).copied();
        if prev.is_none_or(|p| rounded > p + 1e-9) {
            instance_costs.insert(inst_trimmed.to_string(), rounded);
            costs_changed = true;
        }
    }

    let path = claude_quota_cache_path_for_mode(parley_home, isolate_claude_home);
    let any_accepted = fh_accepted || sd_accepted || existing.is_none();
    if existing.is_some()
        && !fh_accepted
        && !sd_accepted
        && !plan_changed
        && !costs_changed
        && path.is_file()
    {
        return Ok(());
    }
    let ex_ref = existing.as_ref();

    let updated_at = if any_accepted {
        if !cache.updated_at.trim().is_empty() {
            cache.updated_at.trim().to_string()
        } else {
            utc_now_iso()
        }
    } else {
        ex_ref
            .map(|e| e.updated_at.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(utc_now_iso)
    };

    let source = if any_accepted && !cache.source.trim().is_empty() {
        cache.source.trim().to_string()
    } else {
        ex_ref
            .map(|e| e.source.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| cache.source.trim().to_string())
    };

    let plan = if !incoming_plan.is_empty() {
        incoming_plan.to_string()
    } else {
        ex_ref.map(|e| e.plan.clone()).unwrap_or_default()
    };

    let merged_top_obs = [
        existing_obs,
        five_hour.map(|w| w.observed_at).unwrap_or(0),
        seven_day.map(|w| w.observed_at).unwrap_or(0),
    ]
    .into_iter()
    .max()
    .unwrap_or(0);

    let merged = ClaudeQuotaCache {
        updated_at,
        observed_at: merged_top_obs,
        source,
        plan,
        five_hour,
        seven_day,
        session_costs,
        instance_costs,
    };

    let serialized = serde_json::to_string_pretty(&merged)?;
    atomic_write_file(&path, format!("{serialized}\n").as_bytes())
}

/// Atomically merge and persist `cache` into the mode-scoped Claude quota cache file
/// (`data/claude-quota-cache-isolated.json` or `data/claude-quota-cache-system.json`).
///
/// - Preserves monotonic/newer readings within the same quota window (±120s jitter tolerance;
///   never regresses to an older window or lower same-window usage).
/// - Tracks per-window `observed_at` independently and only advances it when that window
///   actually increases or rolls over.
/// - Retains the other window (`five_hour` or `seven_day`) when only one window is updated.
pub fn write_claude_quota_cache_for_mode(
    parley_home: &Path,
    isolate_claude_home: bool,
    cache: &ClaudeQuotaCache,
) -> Result<()> {
    let _guard = claude_quota_cache_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    write_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home, cache)
}

/// Backward-compatible wrapper forwarding to [`write_claude_quota_cache_for_mode`] with
/// `isolate_claude_home = false`.
pub fn write_claude_quota_cache(parley_home: &Path, cache: &ClaudeQuotaCache) -> Result<()> {
    write_claude_quota_cache_for_mode(parley_home, false, cache)
}

/// Remove a deleted Claude session's `session_costs` entry from the mode-scoped quota cache
/// without disturbing `five_hour` / `seven_day` quota windows or other sessions.
pub fn remove_claude_quota_cache_session_cost(
    parley_home: &Path,
    isolate_claude_home: bool,
    session_id: &str,
) -> Result<bool> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return Ok(false);
    }
    let _guard = claude_quota_cache_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = claude_quota_cache_path_for_mode(parley_home, isolate_claude_home);
    let Some(mut existing) = read_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home)
    else {
        return Ok(false);
    };
    if existing.session_costs.remove(sid).is_none() {
        return Ok(false);
    }
    let serialized = serde_json::to_string_pretty(&existing)?;
    atomic_write_file(&path, format!("{serialized}\n").as_bytes())?;
    Ok(true)
}

fn build_observation_cache(obs: QuotaObservation, source: &str) -> Option<ClaudeQuotaCache> {
    if !obs.five_hour_end.is_finite() {
        return None;
    }
    let used_percentage = if obs.five_hour_end <= 1.0 {
        (obs.five_hour_end * 100.0).clamp(0.0, 100.0)
    } else {
        obs.five_hour_end.clamp(0.0, 100.0)
    };
    let observed_at = if obs.observed_at > 0 {
        normalize_epoch_secs(obs.observed_at)
    } else {
        now_epoch_secs()
    };
    Some(ClaudeQuotaCache {
        updated_at: utc_now_iso(),
        observed_at,
        source: source.to_string(),
        plan: String::new(),
        five_hour: Some(ClaudeQuotaWindowCache {
            used_percentage,
            resets_at: normalize_epoch_secs(obs.resets_at),
            observed_at,
        }),
        seven_day: None,
        session_costs: BTreeMap::new(),
        instance_costs: BTreeMap::new(),
    })
}

/// Persist a five-hour [`QuotaObservation`] into the mode-scoped Claude quota cache file
/// without clobbering any cached `seven_day` window or newer/higher same-window reading.
pub fn record_claude_quota_observation_for_mode(
    parley_home: &Path,
    isolate_claude_home: bool,
    obs: QuotaObservation,
    source: &str,
) {
    let Some(cache) = build_observation_cache(obs, source) else {
        return;
    };
    let _ = write_claude_quota_cache_for_mode(parley_home, isolate_claude_home, &cache);
}

/// Backward-compatible wrapper forwarding to [`record_claude_quota_observation_for_mode`] with
/// `isolate_claude_home = false`.
pub fn record_claude_quota_observation(parley_home: &Path, obs: QuotaObservation, source: &str) {
    record_claude_quota_observation_for_mode(parley_home, false, obs, source);
}

/// Conditionally persist a five-hour [`QuotaObservation`] into the mode-scoped cache while
/// holding `claude_quota_cache_lock()` so callers can guard against writing stale-epoch telemetry.
pub(crate) fn record_claude_quota_observation_for_mode_if(
    parley_home: &Path,
    isolate_claude_home: bool,
    obs: QuotaObservation,
    source: &str,
    pred: impl FnOnce() -> bool,
) {
    let Some(cache) = build_observation_cache(obs, source) else {
        return;
    };
    let _guard = claude_quota_cache_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if pred() {
        let _ = write_claude_quota_cache_for_mode_unlocked(parley_home, isolate_claude_home, &cache);
    }
}

/// Convert the current (non-expired) five-hour window in the mode-scoped Claude quota cache
/// into a [`QuotaObservation`] suitable for `ParleyEngine::note_claude_reading` and the 90% brake.
pub fn quota_observation_from_claude_cache_for_mode(
    parley_home: &Path,
    isolate_claude_home: bool,
) -> Option<QuotaObservation> {
    let cache = read_claude_quota_cache_for_mode(parley_home, isolate_claude_home)?;
    let fh = cache.five_hour?;
    let util = (fh.used_percentage / 100.0).clamp(0.0, 1.0);
    let top_observed_at = if cache.observed_at > 0 {
        cache.observed_at
    } else {
        iso_to_epoch_secs(&cache.updated_at).unwrap_or(0)
    };
    let observed_at = fh.effective_observed_at(top_observed_at);
    let obs = QuotaObservation {
        five_hour_start: util,
        five_hour_end: util,
        resets_at: fh.resets_at,
        observed_at,
    };
    if obs.still_current(now_epoch_secs()) {
        Some(obs)
    } else {
        None
    }
}

/// Backward-compatible wrapper forwarding to [`quota_observation_from_claude_cache_for_mode`]
/// with `isolate_claude_home = false`.
pub fn quota_observation_from_claude_cache(parley_home: &Path) -> Option<QuotaObservation> {
    quota_observation_from_claude_cache_for_mode(parley_home, false)
}

fn claude_window_is_current(
    w: ClaudeQuotaWindowCache,
    fallback_observed_at: u64,
    now_secs: u64,
    fallback_window_secs: u64,
) -> bool {
    if w.resets_at > 0 {
        now_secs < w.resets_at
    } else {
        let obs_at = w.effective_observed_at(fallback_observed_at);
        obs_at > 0 && now_secs < obs_at.saturating_add(fallback_window_secs)
    }
}

/// Build a zero-network Claude [`VendorQuotaSnapshot`] strictly from the mode-scoped local
/// Claude quota cache and any in-memory engine observation.
pub fn fetch_claude_usage_from_home_for_mode(
    parley_home: &Path,
    isolate_claude_home: bool,
    in_memory: Option<QuotaObservation>,
) -> VendorQuotaSnapshot {
    fetch_claude_usage_from_home_at(parley_home, isolate_claude_home, in_memory, now_epoch_secs())
}

/// Backward-compatible wrapper forwarding to [`fetch_claude_usage_from_home_for_mode`] with
/// `isolate_claude_home = false`.
pub fn fetch_claude_usage_from_home(
    parley_home: &Path,
    in_memory: Option<QuotaObservation>,
) -> VendorQuotaSnapshot {
    fetch_claude_usage_from_home_for_mode(parley_home, false, in_memory)
}

fn fetch_claude_usage_from_home_at(
    parley_home: &Path,
    isolate_claude_home: bool,
    in_memory: Option<QuotaObservation>,
    now_secs: u64,
) -> VendorQuotaSnapshot {
    let cached = read_claude_quota_cache_for_mode(parley_home, isolate_claude_home);
    let cached_obs_at = cached
        .as_ref()
        .map(|c| {
            if c.observed_at > 0 {
                c.observed_at
            } else {
                iso_to_epoch_secs(&c.updated_at).unwrap_or(0)
            }
        })
        .unwrap_or(0);

    let mem_window = in_memory.and_then(|obs| {
        if !obs.five_hour_end.is_finite() {
            return None;
        }
        let used = if obs.five_hour_end <= 1.0 {
            (obs.five_hour_end * 100.0).clamp(0.0, 100.0)
        } else {
            obs.five_hour_end.clamp(0.0, 100.0)
        };
        let obs_at = if obs.observed_at > 0 {
            normalize_epoch_secs(obs.observed_at)
        } else {
            now_secs
        };
        let win = ClaudeQuotaWindowCache {
            used_percentage: used,
            resets_at: normalize_epoch_secs(obs.resets_at),
            observed_at: obs_at,
        };
        claude_window_is_current(win, obs_at, now_secs, 5 * 3600).then_some((win, obs_at))
    });

    let cached_five = cached
        .as_ref()
        .and_then(|c| c.five_hour)
        .filter(|w| claude_window_is_current(*w, cached_obs_at, now_secs, 5 * 3600));
    let cached_seven = cached
        .as_ref()
        .and_then(|c| c.seven_day)
        .filter(|w| claude_window_is_current(*w, cached_obs_at, now_secs, 7 * 24 * 3600));

    let effective_five = match (cached_five, mem_window) {
        (Some(c), Some((m, m_obs))) => {
            merge_quota_window(Some(c), Some(m), cached_obs_at, m_obs, now_secs, 5 * 3600).0
        }
        (Some(c), None) => Some(c),
        (None, Some((m, _))) => Some(m),
        (None, None) => None,
    };

    let mut windows = Vec::new();
    if let Some(fh) = effective_five {
        windows.push(QuotaWindow {
            label: "5h".to_string(),
            remaining_pct: (100.0 - fh.used_percentage).clamp(0.0, 100.0),
            resets_at: if fh.resets_at > 0 {
                epoch_secs_to_iso(fh.resets_at)
            } else {
                String::new()
            },
            group: String::new(),
        });
    }
    if let Some(sd) = cached_seven {
        windows.push(QuotaWindow {
            label: "weekly".to_string(),
            remaining_pct: (100.0 - sd.used_percentage).clamp(0.0, 100.0),
            resets_at: if sd.resets_at > 0 {
                epoch_secs_to_iso(sd.resets_at)
            } else {
                String::new()
            },
            group: String::new(),
        });
    }

    let plan = cached
        .as_ref()
        .map(|c| c.plan.clone())
        .unwrap_or_default();

    if !windows.is_empty() {
        let fetched_at = cached
            .as_ref()
            .map(|c| c.updated_at.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(utc_now_iso);
        let source = cached
            .as_ref()
            .map(|c| c.source.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Claude local telemetry".to_string());
        VendorQuotaSnapshot {
            available: true,
            status: "ok".to_string(),
            plan,
            fetched_at,
            windows,
            source,
            error: String::new(),
        }
    } else {
        VendorQuotaSnapshot {
            available: false,
            status: "pending".to_string(),
            plan,
            fetched_at: utc_now_iso(),
            windows: Vec::new(),
            source: "Claude local telemetry".to_string(),
            error: "Quota populates after the first Claude turn via official statusLine/turn telemetry."
                .to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Offline Codex session-log quota parser
// ---------------------------------------------------------------------------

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

/// Build an offline Codex [`VendorQuotaSnapshot`] strictly from `<codex_dir>/sessions/*.jsonl`
/// and `<codex_dir>/config.toml` (never reads `auth.json` and never makes HTTP calls).
pub fn fetch_codex_usage_from_dir(codex_dir: &Path, now_ms: u64) -> VendorQuotaSnapshot {
    let custom_provider = detect_codex_custom_provider(codex_dir);
    if let Some(windows) = read_codex_sessions_rate_limits(codex_dir, now_ms) {
        return VendorQuotaSnapshot {
            available: true,
            status: "ok".to_string(),
            plan: custom_provider.unwrap_or_default(),
            fetched_at: utc_now_iso(),
            windows,
            source: "Codex session log".to_string(),
            error: String::new(),
        };
    }
    if let Some(prov) = custom_provider {
        return VendorQuotaSnapshot {
            available: false,
            status: "custom_provider".to_string(),
            plan: prov.clone(),
            fetched_at: utc_now_iso(),
            windows: Vec::new(),
            source: format!("custom_provider ({prov})"),
            error: String::new(),
        };
    }
    VendorQuotaSnapshot {
        available: false,
        status: "pending".to_string(),
        plan: String::new(),
        fetched_at: utc_now_iso(),
        windows: Vec::new(),
        source: "Codex session log".to_string(),
        error: "Quota populates after a Codex turn via local session telemetry.".to_string(),
    }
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

struct CachedCodexLocal {
    snapshot: VendorQuotaSnapshot,
    fetched: Instant,
}

/// Cached quota & local token usage monitor for Antigravity, Claude Code, and Codex.
pub struct UsageMonitor {
    storage: Arc<Storage>,
    parley_home: PathBuf,
    cache_ttl: Duration,
    agy_cache: Mutex<Option<CachedAgy>>,
    agy_fetch_lock: Mutex<()>,
    codex_cache: Mutex<Option<CachedCodexLocal>>,
}

impl UsageMonitor {
    pub fn new(storage: Arc<Storage>, cache_ttl_sec: u64) -> Self {
        Self::with_parley_home(storage, default_parley_home(), cache_ttl_sec)
    }

    pub fn with_parley_home(
        storage: Arc<Storage>,
        parley_home: PathBuf,
        cache_ttl_sec: u64,
    ) -> Self {
        Self {
            storage,
            parley_home,
            cache_ttl: Duration::from_secs(cache_ttl_sec),
            agy_cache: Mutex::new(None),
            agy_fetch_lock: Mutex::new(()),
            codex_cache: Mutex::new(None),
        }
    }

    /// Return the most recently cached Antigravity snapshot without spawning `agy usage`.
    pub fn cached_agy_snapshot(&self) -> AgyUsageSnapshot {
        let guard = self.agy_cache.lock().expect("agy usage cache lock");
        if let Some(cached) = guard.as_ref() {
            return cached.snapshot.clone();
        }
        AgyUsageSnapshot {
            available: false,
            fetched_at: String::new(),
            quotas: Vec::new(),
            raw: String::new(),
            error: String::new(),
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

        // Deduplicate concurrent `agy usage` subprocess spawns when cache is cold or expired.
        let _fetch_guard = self
            .agy_fetch_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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

    /// Zero-network Claude quota reader strictly backed by the local Claude quota cache.
    pub fn fetch_claude_usage(&self, _force_refresh: bool) -> VendorQuotaSnapshot {
        self.fetch_claude_usage_with_observation(None)
    }

    /// Zero-network Claude quota reader backed by the system-mode local Claude quota cache
    /// merged with any in-memory engine observation.
    pub fn fetch_claude_usage_with_observation(
        &self,
        in_memory: Option<QuotaObservation>,
    ) -> VendorQuotaSnapshot {
        self.fetch_claude_usage_with_observation_for_mode(false, in_memory)
    }

    /// Zero-network Claude quota reader backed by the mode-scoped local Claude quota cache
    /// merged with any in-memory engine observation.
    pub fn fetch_claude_usage_with_observation_for_mode(
        &self,
        isolate_claude_home: bool,
        in_memory: Option<QuotaObservation>,
    ) -> VendorQuotaSnapshot {
        fetch_claude_usage_from_home_for_mode(&self.parley_home, isolate_claude_home, in_memory)
    }

    /// Zero-network Codex quota reader strictly backed by local Codex session JSONLs and
    /// `config.toml` custom-provider detection.
    pub fn fetch_codex_usage(&self, force_refresh: bool) -> VendorQuotaSnapshot {
        if !force_refresh {
            let guard = self.codex_cache.lock().expect("codex usage cache lock");
            if let Some(cached) = guard.as_ref() {
                if cached.fetched.elapsed() < CODEX_LOCAL_CACHE_TTL {
                    return cached.snapshot.clone();
                }
            }
        }

        let snap = match default_codex_dir() {
            Some(codex_dir) => fetch_codex_usage_from_dir(&codex_dir, now_epoch_ms()),
            None => VendorQuotaSnapshot {
                status: "unavailable".to_string(),
                fetched_at: utc_now_iso(),
                ..Default::default()
            },
        };

        let mut guard = self.codex_cache.lock().expect("codex usage cache lock");
        *guard = Some(CachedCodexLocal {
            snapshot: snap.clone(),
            fetched: Instant::now(),
        });
        snap
    }

    pub fn snapshot(&self, force_refresh: bool, repo_path: Option<&str>) -> Result<UsageSnapshot> {
        self.snapshot_with_claude_observation(force_refresh, repo_path, None)
    }

    pub fn snapshot_with_claude_observation(
        &self,
        force_refresh: bool,
        repo_path: Option<&str>,
        claude_obs: Option<QuotaObservation>,
    ) -> Result<UsageSnapshot> {
        self.snapshot_with_claude_observation_for_mode(force_refresh, repo_path, claude_obs, false)
    }

    pub fn snapshot_with_claude_observation_for_mode(
        &self,
        force_refresh: bool,
        repo_path: Option<&str>,
        claude_obs: Option<QuotaObservation>,
        isolate_claude_home: bool,
    ) -> Result<UsageSnapshot> {
        let (agy, claude, codex) = std::thread::scope(|s| {
            let h_agy = s.spawn(|| self.fetch_agy_usage(force_refresh, 30.0));
            let h_claude = s.spawn(|| {
                self.fetch_claude_usage_with_observation_for_mode(isolate_claude_home, claude_obs)
            });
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
            note: "Antigravity uses official `agy usage`; Claude Code reads local statusLine/turn telemetry cache and Codex reads local session logs (zero OAuth token reading, zero third-party HTTP quota polling).".to_string(),
        })
    }

    /// Fast local-only usage refresh: immediately refreshes Claude (local quota cache +
    /// in-memory observation) and Codex (local session logs, bypassing the 5s local TTL when
    /// `bypass_codex_ttl == true`) while reusing any cached Antigravity snapshot without
    /// spawning a 30s `agy usage` subprocess.
    pub fn local_snapshot_with_claude_observation(
        &self,
        repo_path: Option<&str>,
        claude_obs: Option<QuotaObservation>,
        bypass_codex_ttl: bool,
    ) -> Result<UsageSnapshot> {
        self.local_snapshot_with_claude_observation_for_mode(
            repo_path,
            claude_obs,
            bypass_codex_ttl,
            false,
        )
    }

    /// Mode-scoped variant of [`Self::local_snapshot_with_claude_observation`].
    pub fn local_snapshot_with_claude_observation_for_mode(
        &self,
        repo_path: Option<&str>,
        claude_obs: Option<QuotaObservation>,
        bypass_codex_ttl: bool,
        isolate_claude_home: bool,
    ) -> Result<UsageSnapshot> {
        let agy = self.cached_agy_snapshot();
        let claude =
            self.fetch_claude_usage_with_observation_for_mode(isolate_claude_home, claude_obs);
        let codex = self.fetch_codex_usage(bypass_codex_ttl);

        Ok(UsageSnapshot {
            agy,
            claude,
            codex,
            local_stats: self.storage.vendor_stats(repo_path)?,
            note: "Antigravity uses official `agy usage`; Claude Code reads local statusLine/turn telemetry cache and Codex reads local session logs (zero OAuth token reading, zero third-party HTTP quota polling).".to_string(),
        })
    }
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
}
