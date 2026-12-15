//! Fast, non-blocking, offline-tolerant model & reasoning-effort catalog discovery
//! for Claude Code, Codex CLI, and Antigravity (`agy`).
//!
//! Never scrapes OAuth tokens or touches credentials:
//! - Tier 0 (`< 2ms`, zero subprocesses): reads official local CLI caches/configs
//!   (`~/.claude/settings.json` + `~/.claude/cache/model-catalog/*-cc.json`,
//!   `<CODEX_HOME>/config.toml` + `model_catalog_json` / `models_cache.json`,
//!   and Parley's persisted `<PARLEY_HOME>/data/model-catalog-cache.json`),
//!   falling back cleanly to curated defaults.
//! - Tier 1 (async background refresh, 10-min TTL for Codex/Agy, 24-hour TTL for Claude
//!   to avoid unnecessary `sdk-cli` process launches on startup when disk cache is fresh,
//!   per-vendor dedup):
//!   - Claude: official Agent SDK stdio `initialize` control request (`~130ms`, zero API call),
//!     throttled behind a 24-hour disk & memory TTL unless `force == true`.
//!   - Codex: official `codex app-server --listen stdio://` `model/list` (`~110–200ms`).
//!   - Antigravity: official `agy --output-format json models` (fallback TSV `agy models`,
//!     always with `AGY_CLI_DISABLE_AUTO_UPDATE=true`), folding effort-suffixed variants.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::claude_sync::{
    atomic_write_file, inspect_claude_user_settings, resolve_active_claude_dir,
    ClaudeUserSettingsMeta,
};
use crate::codex_sync::resolve_source_codex_home;
use crate::config::{normalize_path, ParleyConfig};
use crate::models::{Vendor, VendorDiagnostic};
use crate::runners::agy::{find_agy_binary, run_agy_helper_bounded};
use crate::runners::claude::{
    find_claude_binary, sanitize_claude_env, should_use_strict_mcp_config, ClaudeHookMode,
    ClaudeRunner,
};
use crate::runners::codex::{
    find_codex_binary, inspect_codex_user_config, CodexUserConfigMeta,
};
use crate::storage::utc_now_iso;

const DEFAULT_CACHE_TTL_SEC: u64 = 600;
/// 24-hour TTL for Claude's live `sdk-cli` model probe so startup/background refreshes reuse
/// fresh local/persisted Claude model catalogs unless explicit force-refresh is requested.
pub const CLAUDE_LIVE_PROBE_TTL_SEC: u64 = 24 * 60 * 60;
const CLAUDE_PROBE_TIMEOUT: Duration = Duration::from_millis(3_000);
const CODEX_PROBE_TIMEOUT: Duration = Duration::from_millis(3_500);
const AGY_PROBE_TIMEOUT_SEC: f64 = 12.0;

#[cfg(windows)]
const DEFAULT_MANAGED_MCP_CONFIG: &str = r"C:\Program Files\ClaudeCode\managed-mcp.json";
#[cfg(not(windows))]
const DEFAULT_MANAGED_MCP_CONFIG: &str = "/etc/claude-code/managed-mcp.json";

const EFFORT_ORDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSource {
    LiveCli,
    LocalCache,
    Fallback,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VendorModelOption {
    /// Exact CLI model ID or alias passed to `--model` / `-m`
    /// (e.g. `"opus"`, `"gpt-6-luna"`, `"gemini-4-neon-high"`).
    pub id: String,
    /// Human-friendly display label (e.g. `"Opus 5.5"`, `"GPT-6-Luna"`, `"Gemini 4 Neon"`).
    pub label: String,
    /// Concrete underlying model ID when `id` is a short alias (e.g. `"claude-opus-5-5"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
    #[serde(default)]
    pub description: String,
    /// Supported reasoning effort levels for this model (empty = effort not configurable).
    #[serde(default)]
    pub efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// True for the CLI/config's active default model.
    #[serde(default)]
    pub is_default: bool,
    /// Secondary/older models shown under a collapsible "More models" divider in UI pickers.
    #[serde(default)]
    pub overflow: bool,
    /// Optional effort-to-variant map (used by Antigravity where effort is encoded in model IDs,
    /// e.g. `"xhigh" -> "gemini-4-neon-xhigh"`). When non-empty, selecting an effort picks the
    /// exact variant ID and clears standalone `--effort`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub effort_model_ids: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VendorModelCatalog {
    pub vendor: Vendor,
    pub source: CatalogSource,
    pub fetched_at: String,
    /// Effective CLI/user configured default model (used for `"默认 (<model>)"` display).
    #[serde(default)]
    pub default_model: String,
    /// Effective CLI/user configured default reasoning effort.
    #[serde(default)]
    pub default_effort: String,
    #[serde(default)]
    pub models: Vec<VendorModelOption>,
    /// Non-fatal probe error message when degraded to cache/fallback.
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelCatalogSnapshot {
    pub vendors: BTreeMap<String, VendorModelCatalog>,
}

// --- Pure UI Helper Functions ---

/// Resolve a UI `(selected_option, selected_effort)` choice into the exact `(model, effort)` pair
/// persisted on `RoomMemberRecord` and passed to the vendor CLI.
///
/// - When `opt.effort_model_ids` is non-empty (Antigravity folded effort variants), maps the chosen
///   effort directly to the verbatim server variant ID and clears standalone `effort` so `--model`
///   and `--effort` never conflict.
/// - When `effort` is unsupported by `opt.efforts`, resets `effort` to `""` (CLI default).
pub fn resolve_model_effort_selection(opt: &VendorModelOption, effort: &str) -> (String, String) {
    let eff = effort.trim();
    if !opt.effort_model_ids.is_empty() {
        if !eff.is_empty() {
            if let Some((_, variant_id)) = opt
                .effort_model_ids
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(eff))
            {
                return (variant_id.clone(), String::new());
            }
        }
        return (opt.id.clone(), String::new());
    }

    if eff.is_empty() || opt.efforts.is_empty() {
        return (opt.id.clone(), String::new());
    }
    if let Some(canonical) = opt.efforts.iter().find(|e| e.eq_ignore_ascii_case(eff)) {
        (opt.id.clone(), canonical.clone())
    } else {
        (opt.id.clone(), String::new())
    }
}

/// Round-trip a persisted `(saved_model, saved_effort)` pair back into `(option_id, ui_effort)`
/// for pre-selecting dropdowns in Edit Room / member popovers.
///
/// For Antigravity variant IDs (e.g. `saved_model = "gemini-4-neon-xhigh"`, `saved_effort = ""`),
/// maps back to `(base_option.id, "xhigh")`. Unknown/custom model IDs pass through untouched.
pub fn split_saved_model_effort(
    catalog: &VendorModelCatalog,
    saved_model: &str,
    saved_effort: &str,
) -> (String, String) {
    let model = saved_model.trim();
    let effort = saved_effort.trim();
    if model.is_empty() {
        return (String::new(), effort.to_string());
    }

    // 1. Check folded effort-variant maps first (e.g. Agy `gemini-4-neon-xhigh` -> base + `xhigh`).
    for opt in &catalog.models {
        if opt.effort_model_ids.is_empty() {
            continue;
        }
        if let Some((variant_eff, _)) = opt
            .effort_model_ids
            .iter()
            .find(|(_, variant_id)| variant_id.eq_ignore_ascii_case(model))
        {
            return (opt.id.clone(), variant_eff.clone());
        }
    }

    // 2. Exact match on option ID (preserving canonical casing from catalog).
    if let Some(opt) = catalog
        .models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(model))
    {
        let matched_effort = if effort.is_empty() {
            String::new()
        } else if let Some(canon) = opt.efforts.iter().find(|e| e.eq_ignore_ascii_case(effort)) {
            canon.clone()
        } else {
            effort.to_string()
        };
        return (opt.id.clone(), matched_effort);
    }

    // 3. Unknown/custom model ID: preserve verbatim for custom input mode.
    (model.to_string(), effort.to_string())
}

// --- Effort & Normalization Helpers ---

fn effort_rank(eff: &str) -> usize {
    let lower = eff.trim().to_ascii_lowercase();
    EFFORT_ORDER
        .iter()
        .position(|&e| e == lower)
        .unwrap_or(EFFORT_ORDER.len())
}

fn normalize_efforts(raw: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in raw {
        let clean = item.trim().to_ascii_lowercase();
        if clean.is_empty() {
            continue;
        }
        if !out.iter().any(|e| e == &clean) {
            out.push(clean);
        }
    }
    out.sort_by_key(|e| effort_rank(e));
    out
}

fn default_claude_efforts() -> Vec<String> {
    vec![
        "low".to_string(),
        "medium".to_string(),
        "high".to_string(),
        "xhigh".to_string(),
        "max".to_string(),
    ]
}

fn default_codex_efforts() -> Vec<String> {
    vec![
        "low".to_string(),
        "medium".to_string(),
        "high".to_string(),
        "xhigh".to_string(),
        "max".to_string(),
    ]
}

fn strip_bom(raw: &str) -> &str {
    raw.strip_prefix('\u{feff}').unwrap_or(raw)
}

fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

fn resolve_safe_relative_under(base: &Path, raw_rel: &str) -> Option<PathBuf> {
    let trimmed = raw_rel.trim();
    if trimmed.is_empty() || is_symlink_or_reparse(base) {
        return None;
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return None;
    }
    let mut candidate = base.to_path_buf();
    let mut has_segment = false;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                has_segment = true;
                candidate.push(seg);
                if is_symlink_or_reparse(&candidate) {
                    return None;
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if !has_segment {
        return None;
    }
    let norm_base = normalize_path(base);
    let norm_cand = normalize_path(&candidate);
    if !norm_cand.starts_with(&norm_base) {
        return None;
    }
    if candidate.is_file() && !is_symlink_or_reparse(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

// --- Claude Parsers & Fallbacks ---

fn apply_claude_settings_and_defaults(
    mut models: Vec<VendorModelOption>,
    default_hint: Option<&str>,
    settings: &ClaudeUserSettingsMeta,
) -> (Vec<VendorModelOption>, String, String) {
    // Filter by settings.availableModels if non-empty.
    if !settings.available_models.is_empty() {
        let mut filtered: Vec<VendorModelOption> = Vec::new();
        for m in models {
            let allowed = settings.available_models.iter().any(|a| {
                a.eq_ignore_ascii_case(&m.id)
                    || m.resolved_id
                        .as_deref()
                        .is_some_and(|r| a.eq_ignore_ascii_case(r))
            });
            if allowed {
                filtered.push(m);
            }
        }
        // Preserve any explicit custom IDs listed in availableModels that weren't in the catalog.
        for allow_id in &settings.available_models {
            let already = filtered.iter().any(|m| {
                m.id.eq_ignore_ascii_case(allow_id)
                    || m.resolved_id
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(allow_id))
            });
            if !already {
                filtered.push(VendorModelOption {
                    id: allow_id.clone(),
                    label: allow_id.clone(),
                    resolved_id: None,
                    description: String::new(),
                    efforts: default_claude_efforts(),
                    default_effort: None,
                    is_default: false,
                    overflow: false,
                    effort_model_ids: BTreeMap::new(),
                    context_window: None,
                });
            }
        }
        models = filtered;
    }

    // Ensure explicitly configured model in settings.json is present when non-empty.
    let cfg_model = settings.configured_model.trim();
    if !cfg_model.is_empty() {
        let has_cfg = models.iter().any(|m| {
            m.id.eq_ignore_ascii_case(cfg_model)
                || m.resolved_id
                    .as_deref()
                    .is_some_and(|r| r.eq_ignore_ascii_case(cfg_model))
        });
        if !has_cfg {
            models.insert(
                0,
                VendorModelOption {
                    id: cfg_model.to_string(),
                    label: cfg_model.to_string(),
                    resolved_id: None,
                    description: String::new(),
                    efforts: default_claude_efforts(),
                    default_effort: None,
                    is_default: true,
                    overflow: false,
                    effort_model_ids: BTreeMap::new(),
                    context_window: None,
                },
            );
        }
    }

    // Determine active default model & mark exactly one option as `is_default`.
    let target = if !cfg_model.is_empty() {
        Some(cfg_model)
    } else {
        default_hint.map(str::trim).filter(|s| !s.is_empty())
    };

    for m in &mut models {
        m.is_default = false;
    }
    let mut default_idx: Option<usize> = None;
    if let Some(t) = target {
        // Prefer exact id match, then resolved_id match (favoring non-overflow primary entries).
        default_idx = models
            .iter()
            .position(|m| !m.overflow && m.id.eq_ignore_ascii_case(t))
            .or_else(|| {
                models.iter().position(|m| {
                    !m.overflow
                        && m.resolved_id
                            .as_deref()
                            .is_some_and(|r| r.eq_ignore_ascii_case(t))
                })
            })
            .or_else(|| models.iter().position(|m| m.id.eq_ignore_ascii_case(t)))
            .or_else(|| {
                models.iter().position(|m| {
                    m.resolved_id
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(t))
                })
            });
    }
    if default_idx.is_none() {
        default_idx = models
            .iter()
            .position(|m| !m.overflow)
            .or_else(|| (!models.is_empty()).then_some(0));
    }

    let mut default_model_label = target.unwrap_or("").to_string();
    let mut resolved_for_effort: Option<String> = None;
    let mut catalog_default_effort = String::new();

    if let Some(ix) = default_idx {
        models[ix].is_default = true;
        default_model_label = models[ix].label.clone();
        resolved_for_effort = models[ix]
            .resolved_id
            .clone()
            .or_else(|| Some(models[ix].id.clone()));
        if let Some(ref de) = models[ix].default_effort {
            catalog_default_effort = de.clone();
        }
    }

    let settings_eff = settings.effective_effort(resolved_for_effort.as_deref());
    let final_effort = if !settings_eff.is_empty() {
        settings_eff
    } else {
        catalog_default_effort
    };

    (models, default_model_label, final_effort)
}

/// Parse a `control_response` line emitted by Claude Code's Agent SDK `initialize` handshake.
pub fn parse_claude_sdk_initialize_response(
    raw_line: &str,
    settings: &ClaudeUserSettingsMeta,
) -> Option<VendorModelCatalog> {
    let trimmed = strip_bom(raw_line).trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let models_arr = val
        .get("response")
        .and_then(|r| r.get("response"))
        .and_then(|r| r.get("models"))
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array))?;

    let mut default_hint: Option<String> = None;
    let mut options: Vec<VendorModelOption> = Vec::new();

    for entry in models_arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let value_id = obj
            .get("value")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if value_id.is_empty() {
            continue;
        }
        let resolved = obj
            .get("resolvedModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // Synthetic `"default"` item tells us what the CLI's default resolves to, while Parley's
        // picker always renders its own `"默认 (<model>)"` row (`id = ""`).
        if value_id.eq_ignore_ascii_case("default") {
            if let Some(ref r) = resolved {
                default_hint = Some(r.clone());
            }
            continue;
        }

        let label = obj
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(value_id)
            .to_string();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let overflow = obj
            .get("overflow")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let supports_effort = obj.get("supportsEffort").and_then(Value::as_bool);
        let efforts = if supports_effort == Some(false) {
            Vec::new()
        } else if let Some(arr) = obj.get("supportedEffortLevels").and_then(Value::as_array) {
            normalize_efforts(arr.iter().filter_map(Value::as_str).map(str::to_string))
        } else {
            Vec::new()
        };

        let default_effort = obj
            .get("defaultEffort")
            .or_else(|| obj.get("defaultEffortLevel"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());

        options.push(VendorModelOption {
            id: value_id.to_string(),
            label,
            resolved_id: resolved.filter(|r| !r.eq_ignore_ascii_case(value_id)),
            description,
            efforts,
            default_effort,
            is_default: false,
            overflow,
            effort_model_ids: BTreeMap::new(),
            context_window: None,
        });
    }

    if options.is_empty() {
        return None;
    }

    let (models, default_model, default_effort) =
        apply_claude_settings_and_defaults(options, default_hint.as_deref(), settings);

    Some(VendorModelCatalog {
        vendor: Vendor::Claude,
        source: CatalogSource::LiveCli,
        fetched_at: utc_now_iso(),
        default_model,
        default_effort,
        models,
        error: String::new(),
    })
}

/// Parse Claude Code's local disk catalog JSON (`~/.claude/cache/model-catalog/*-cc.json`
/// or `published-*.json`).
pub fn parse_claude_local_catalog_json(
    raw: &str,
    settings: &ClaudeUserSettingsMeta,
) -> Option<VendorModelCatalog> {
    let val: Value = serde_json::from_str(strip_bom(raw)).ok()?;

    // Format 1: `<orgId>-<hash>-cc.json` -> `catalog.config.models`
    // Format 2: `published-<hash>.json` -> `document.surfaces.cc.model_selector_config[0].models`
    let (models_arr, default_hint): (&Vec<Value>, Option<String>) = if let Some(arr) = val
        .get("catalog")
        .and_then(|c| c.get("config"))
        .and_then(|c| c.get("models"))
        .and_then(Value::as_array)
    {
        (arr, None)
    } else if let Some(cc) = val
        .get("document")
        .and_then(|d| d.get("surfaces"))
        .and_then(|s| s.get("cc"))
    {
        let arr = cc
            .get("model_selector_config")
            .and_then(Value::as_array)
            .and_then(|list| list.first())
            .and_then(|cfg| cfg.get("models"))
            .and_then(Value::as_array)?;
        let hint = cc
            .get("model_selector_state")
            .and_then(Value::as_array)
            .and_then(|list| list.first())
            .and_then(|st| st.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (arr, hint)
    } else {
        return None;
    };

    let mut used_aliases: Vec<String> = Vec::new();
    let mut options: Vec<VendorModelOption> = Vec::new();

    for entry in models_arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let raw_id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if raw_id.is_empty() {
            continue;
        }
        let section = obj
            .get("section")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("main");
        let overflow = section.eq_ignore_ascii_case("overflow");
        let label = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_id)
            .to_string();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        let runtime = obj.get("runtime").and_then(Value::as_object);
        let family = runtime
            .and_then(|r| r.get("family"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());

        // Match live SDK initialize IDs for primary models (`opus`, `sonnet`, `fable`, `haiku`)
        // so Tier 0 -> Tier 1 handoff keeps identical option IDs with zero UI flicker.
        let (opt_id, resolved_id) = if !overflow {
            if let Some(fam) = family {
                if !used_aliases.iter().any(|u| u == &fam) {
                    used_aliases.push(fam.clone());
                    (fam, Some(raw_id.to_string()))
                } else {
                    (raw_id.to_string(), None)
                }
            } else {
                (raw_id.to_string(), None)
            }
        } else {
            (raw_id.to_string(), None)
        };

        let thinking = obj.get("thinking").and_then(Value::as_object);
        let thinking_is_none = thinking
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("none"));

        let efforts = if thinking_is_none {
            Vec::new()
        } else if let Some(rt_effs) = runtime
            .and_then(|r| r.get("effort_levels"))
            .and_then(Value::as_array)
        {
            normalize_efforts(rt_effs.iter().filter_map(Value::as_str).map(str::to_string))
        } else if let Some(opt_effs) = thinking
            .and_then(|t| t.get("effort_options"))
            .and_then(Value::as_array)
        {
            normalize_efforts(
                opt_effs
                    .iter()
                    .filter_map(|e| e.get("id").and_then(Value::as_str))
                    .map(str::to_string),
            )
        } else {
            Vec::new()
        };

        let default_effort = runtime
            .and_then(|r| r.get("default_effort"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());

        let context_window = runtime
            .and_then(|r| r.get("max_input_tokens"))
            .and_then(Value::as_u64);

        options.push(VendorModelOption {
            id: opt_id,
            label,
            resolved_id,
            description,
            efforts,
            default_effort,
            is_default: false,
            overflow,
            effort_model_ids: BTreeMap::new(),
            context_window,
        });
    }

    if options.is_empty() {
        return None;
    }

    let (models, default_model, default_effort) =
        apply_claude_settings_and_defaults(options, default_hint.as_deref(), settings);

    Some(VendorModelCatalog {
        vendor: Vendor::Claude,
        source: CatalogSource::LocalCache,
        fetched_at: utc_now_iso(),
        default_model,
        default_effort,
        models,
        error: String::new(),
    })
}

pub fn fallback_claude_catalog(settings: &ClaudeUserSettingsMeta) -> VendorModelCatalog {
    let base = vec![
        VendorModelOption {
            id: "opus".to_string(),
            label: "Opus".to_string(),
            resolved_id: None,
            description: "Most capable for complex work".to_string(),
            efforts: default_claude_efforts(),
            default_effort: Some("medium".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: None,
        },
        VendorModelOption {
            id: "sonnet".to_string(),
            label: "Sonnet".to_string(),
            resolved_id: None,
            description: "Balanced speed and capability".to_string(),
            efforts: default_claude_efforts(),
            default_effort: Some("medium".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: None,
        },
        VendorModelOption {
            id: "haiku".to_string(),
            label: "Haiku".to_string(),
            resolved_id: None,
            description: "Fastest for quick tasks".to_string(),
            efforts: default_claude_efforts(),
            default_effort: Some("medium".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: None,
        },
        VendorModelOption {
            id: "fable".to_string(),
            label: "Fable".to_string(),
            resolved_id: None,
            description: "Deepest reasoning for hardest tasks".to_string(),
            efforts: default_claude_efforts(),
            default_effort: Some("medium".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: None,
        },
    ];
    let (models, default_model, default_effort) =
        apply_claude_settings_and_defaults(base, Some("opus"), settings);
    VendorModelCatalog {
        vendor: Vendor::Claude,
        source: CatalogSource::Fallback,
        fetched_at: utc_now_iso(),
        default_model,
        default_effort,
        models,
        error: String::new(),
    }
}

// --- Codex Parsers & Fallbacks ---

fn finalize_codex_catalog(
    mut models: Vec<VendorModelOption>,
    meta: &CodexUserConfigMeta,
    source: CatalogSource,
) -> VendorModelCatalog {
    let cfg_model = meta.configured_model.trim();
    if !cfg_model.is_empty() {
        let existing_idx = models
            .iter()
            .position(|m| m.id.eq_ignore_ascii_case(cfg_model));
        if existing_idx.is_none() {
            models.insert(
                0,
                VendorModelOption {
                    id: cfg_model.to_string(),
                    label: cfg_model.to_string(),
                    resolved_id: None,
                    description: if !meta.model_provider.is_empty() {
                        format!("Configured in config.toml ({})", meta.model_provider)
                    } else {
                        "Configured in config.toml".to_string()
                    },
                    efforts: default_codex_efforts(),
                    default_effort: (!meta.model_reasoning_effort.is_empty())
                        .then(|| meta.model_reasoning_effort.to_ascii_lowercase()),
                    is_default: true,
                    overflow: false,
                    effort_model_ids: BTreeMap::new(),
                    context_window: None,
                },
            );
        }
    }

    let default_idx = if !cfg_model.is_empty() {
        models
            .iter()
            .position(|m| m.id.eq_ignore_ascii_case(cfg_model))
    } else {
        models
            .iter()
            .position(|m| m.is_default)
            .or_else(|| (!models.is_empty()).then_some(0))
    };

    for m in &mut models {
        m.is_default = false;
    }

    let mut default_model = cfg_model.to_string();
    let mut default_effort = meta.model_reasoning_effort.trim().to_ascii_lowercase();
    if let Some(ix) = default_idx {
        models[ix].is_default = true;
        if default_model.is_empty() {
            default_model = models[ix].id.clone();
        }
        if default_effort.is_empty() {
            if let Some(ref de) = models[ix].default_effort {
                default_effort = de.clone();
            }
        }
    }

    VendorModelCatalog {
        vendor: Vendor::Codex,
        source,
        fetched_at: utc_now_iso(),
        default_model,
        default_effort,
        models,
        error: String::new(),
    }
}

/// Parse Codex's `model_catalog_json` (e.g. `cc-switch-model-catalog.json`) or `models_cache.json`.
pub fn parse_codex_catalog_json(
    raw: &str,
    meta: &CodexUserConfigMeta,
    source: CatalogSource,
) -> Option<VendorModelCatalog> {
    let val: Value = serde_json::from_str(strip_bom(raw)).ok()?;
    let models_arr = val.get("models").and_then(Value::as_array)?;

    let mut rows: Vec<(i64, usize, VendorModelOption)> = Vec::new();
    for (idx, entry) in models_arr.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let slug = obj
            .get("slug")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if slug.is_empty() {
            continue;
        }
        let visibility = obj
            .get("visibility")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("list");
        if visibility.eq_ignore_ascii_case("hide") {
            continue;
        }
        let priority = obj
            .get("priority")
            .and_then(Value::as_i64)
            .unwrap_or(i64::MAX / 2);
        let label = obj
            .get("display_name")
            .or_else(|| obj.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(slug)
            .to_string();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let efforts = obj
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|arr| {
                normalize_efforts(
                    arr.iter()
                        .filter_map(|e| {
                            e.get("effort")
                                .or_else(|| e.get("reasoningEffort"))
                                .and_then(Value::as_str)
                                .or_else(|| e.as_str())
                        })
                        .map(str::to_string),
                )
            })
            .unwrap_or_default();
        let default_effort = obj
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let context_window = obj.get("context_window").and_then(Value::as_u64);

        rows.push((
            priority,
            idx,
            VendorModelOption {
                id: slug.to_string(),
                label,
                resolved_id: None,
                description,
                efforts,
                default_effort,
                is_default: false,
                overflow: false,
                effort_model_ids: BTreeMap::new(),
                context_window,
            },
        ));
    }

    if rows.is_empty() && meta.configured_model.trim().is_empty() {
        return None;
    }

    rows.sort_by_key(|(prio, idx, _)| (*prio, *idx));
    let models: Vec<VendorModelOption> = rows.into_iter().map(|(_, _, opt)| opt).collect();
    Some(finalize_codex_catalog(models, meta, source))
}

/// Parse the JSON-RPC `result` object from `codex app-server` `model/list`.
pub fn parse_codex_app_server_model_list(
    result: &Value,
    meta: &CodexUserConfigMeta,
) -> Option<VendorModelCatalog> {
    let data = result.get("data").and_then(Value::as_array)?;
    let mut models: Vec<VendorModelOption> = Vec::new();

    for entry in data {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let id = obj
            .get("model")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let label = obj
            .get("displayName")
            .or_else(|| obj.get("display_name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string();
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let efforts = obj
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .map(|arr| {
                normalize_efforts(
                    arr.iter()
                        .filter_map(|e| {
                            e.get("reasoningEffort")
                                .or_else(|| e.get("effort"))
                                .and_then(Value::as_str)
                                .or_else(|| e.as_str())
                        })
                        .map(str::to_string),
                )
            })
            .unwrap_or_default();
        let default_effort = obj
            .get("defaultReasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase());
        let is_default = obj
            .get("isDefault")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        models.push(VendorModelOption {
            id: id.to_string(),
            label,
            resolved_id: None,
            description,
            efforts,
            default_effort,
            is_default,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: None,
        });
    }

    if models.is_empty() && meta.configured_model.trim().is_empty() {
        return None;
    }

    Some(finalize_codex_catalog(models, meta, CatalogSource::LiveCli))
}

pub fn fallback_codex_catalog(meta: &CodexUserConfigMeta) -> VendorModelCatalog {
    let base = vec![
        VendorModelOption {
            id: "gpt-6-luna".to_string(),
            label: "GPT-6-Luna".to_string(),
            resolved_id: None,
            description: "Fast and balanced coding model".to_string(),
            efforts: default_codex_efforts(),
            default_effort: Some("medium".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: Some(272_000),
        },
        VendorModelOption {
            id: "gpt-6.2-sol".to_string(),
            label: "GPT-6.2-Sol".to_string(),
            resolved_id: None,
            description: "High-capability reasoning model".to_string(),
            efforts: vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
                "ultra".to_string(),
            ],
            default_effort: Some("low".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: Some(272_000),
        },
        VendorModelOption {
            id: "gpt-5.6-terra".to_string(),
            label: "GPT-5.6-Terra".to_string(),
            resolved_id: None,
            description: "Balanced model for straightforward work".to_string(),
            efforts: vec![
                "low".to_string(),
                "medium".to_string(),
                "high".to_string(),
                "xhigh".to_string(),
                "max".to_string(),
                "ultra".to_string(),
            ],
            default_effort: Some("medium".to_string()),
            is_default: false,
            overflow: false,
            effort_model_ids: BTreeMap::new(),
            context_window: Some(272_000),
        },
    ];
    finalize_codex_catalog(base, meta, CatalogSource::Fallback)
}

// --- Antigravity Parsers, Variant Folding & Fallbacks ---

const AGY_EFFORT_SUFFIXES: &[&str] = &["none", "low", "medium", "high", "xhigh", "max"];

/// Parse structured JSON output from `agy --output-format json models`.
pub fn parse_agy_models_json(raw: &str) -> Option<Vec<(String, String)>> {
    let trimmed = strip_bom(raw).trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok().or_else(|| {
        let start = trimmed.find('{')?;
        let end = trimmed.rfind('}')?;
        (end > start)
            .then(|| serde_json::from_str::<Value>(&trimmed[start..=end]).ok())
            .flatten()
    })?;

    let arr = val
        .get("command")
        .and_then(|c| c.get("data"))
        .and_then(|d| d.get("models"))
        .and_then(Value::as_array)
        .or_else(|| val.get("models").and_then(Value::as_array))?;

    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let label = obj
            .get("label")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string();
        out.push((id.to_string(), label));
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Parse plain tab-separated output from `agy models` (`<id>\t<label>`).
pub fn parse_agy_models_tsv(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in strip_bom(raw).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((id, label)) = trimmed.split_once('\t') else {
            continue;
        };
        let id = id.trim();
        let label = label.trim();
        if id.is_empty() || id.contains(char::is_whitespace) {
            continue;
        }
        out.push((
            id.to_string(),
            if label.is_empty() {
                id.to_string()
            } else {
                label.to_string()
            },
        ));
    }
    out
}

/// Detect whether an Antigravity `(id, label)` entry encodes an effort variant
/// (`<base>-<effort>` + `"<Base Label> (<Effort>)"`).
fn split_agy_effort_variant<'a>(id: &'a str, label: &'a str) -> Option<(&'a str, &'a str, &'static str)> {
    let (base_id, id_suffix) = id.rsplit_once('-')?;
    if base_id.trim().is_empty() {
        return None;
    }
    let &canon_eff = AGY_EFFORT_SUFFIXES
        .iter()
        .find(|&&e| e.eq_ignore_ascii_case(id_suffix))?;

    let trimmed_label = label.trim();
    let without_close = trimmed_label.strip_suffix(')')?;
    let (base_label, paren_inner) = without_close.rsplit_once('(')?;
    let base_label = base_label.trim();
    let paren_norm = paren_inner
        .trim()
        .to_ascii_lowercase()
        .replace(['-', '_', ' '], "");
    let eff_matches = paren_norm == canon_eff
        || (canon_eff == "xhigh" && (paren_norm == "extrahigh" || paren_norm == "xhigh"));
    if base_label.is_empty() || !eff_matches {
        return None;
    }
    Some((base_id, base_label, canon_eff))
}

/// Collapse effort-suffixed Antigravity entries (e.g. `gemini-4-neon-{high,xhigh,medium,low}`)
/// into clean family options with `effort_model_ids`, while keeping non-suffixed entries
/// (e.g. `gemini-pro-orchestrator-neon`) verbatim.
pub fn fold_agy_model_variants(entries: &[(String, String)]) -> Vec<VendorModelOption> {
    enum Bucket {
        Folded {
            base_id: String,
            label: String,
            first_variant_id: String,
            first_effort: String,
            effort_model_ids: BTreeMap<String, String>,
        },
        Standalone {
            id: String,
            label: String,
        },
    }

    let mut buckets: Vec<Bucket> = Vec::new();
    let mut folded_index: HashMap<String, usize> = HashMap::new();

    for (id, label) in entries {
        let id_clean = id.trim();
        let label_clean = label.trim();
        if id_clean.is_empty() {
            continue;
        }
        if let Some((base_id, base_label, eff)) = split_agy_effort_variant(id_clean, label_clean) {
            let key = base_id.to_ascii_lowercase();
            if let Some(&ix) = folded_index.get(&key) {
                if let Bucket::Folded {
                    ref mut effort_model_ids,
                    ..
                } = buckets[ix]
                {
                    effort_model_ids
                        .entry(eff.to_string())
                        .or_insert_with(|| id_clean.to_string());
                }
            } else {
                let mut map = BTreeMap::new();
                map.insert(eff.to_string(), id_clean.to_string());
                let ix = buckets.len();
                buckets.push(Bucket::Folded {
                    base_id: base_id.to_string(),
                    label: base_label.to_string(),
                    first_variant_id: id_clean.to_string(),
                    first_effort: eff.to_string(),
                    effort_model_ids: map,
                });
                folded_index.insert(key, ix);
            }
        } else {
            let already = buckets.iter().any(|b| match b {
                Bucket::Standalone { id, .. } => id.eq_ignore_ascii_case(id_clean),
                Bucket::Folded { base_id, .. } => base_id.eq_ignore_ascii_case(id_clean),
            });
            if !already {
                buckets.push(Bucket::Standalone {
                    id: id_clean.to_string(),
                    label: if label_clean.is_empty() {
                        id_clean.to_string()
                    } else {
                        label_clean.to_string()
                    },
                });
            }
        }
    }

    buckets
        .into_iter()
        .map(|b| match b {
            Bucket::Folded {
                base_id: _,
                label,
                first_variant_id,
                first_effort,
                effort_model_ids,
            } => {
                let efforts = normalize_efforts(effort_model_ids.keys().cloned());
                VendorModelOption {
                    id: first_variant_id,
                    label,
                    resolved_id: None,
                    description: String::new(),
                    efforts,
                    default_effort: Some(first_effort),
                    is_default: false,
                    overflow: false,
                    effort_model_ids,
                    context_window: None,
                }
            }
            Bucket::Standalone { id, label } => {
                let is_orchestrator = id.to_ascii_lowercase().contains("orchestrator")
                    || label.to_ascii_lowercase().contains("orchestrator");
                let efforts = if is_orchestrator {
                    Vec::new()
                } else {
                    vec![
                        "low".to_string(),
                        "medium".to_string(),
                        "high".to_string(),
                        "xhigh".to_string(),
                        "max".to_string(),
                    ]
                };
                VendorModelOption {
                    id,
                    label,
                    resolved_id: None,
                    description: String::new(),
                    efforts,
                    default_effort: None,
                    is_default: false,
                    overflow: false,
                    effort_model_ids: BTreeMap::new(),
                    context_window: None,
                }
            }
        })
        .collect()
}

pub fn fallback_agy_catalog() -> VendorModelCatalog {
    let entries: Vec<(String, String)> = [
        ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
        ("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)"),
        ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
        ("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
        ("gemini-4-carbon-medium", "Gemini 4 Carbon (Medium)"),
        ("gemini-4-carbon-high", "Gemini 4 Carbon (High)"),
        ("gemini-4-carbon-low", "Gemini 4 Carbon (Low)"),
        ("gemini-4-hydrogen-high", "Gemini 4 Hydrogen (High)"),
        ("gemini-4-hydrogen-xhigh", "Gemini 4 Hydrogen (XHigh)"),
        ("gemini-4-hydrogen-medium", "Gemini 4 Hydrogen (Medium)"),
        ("gemini-4-hydrogen-low", "Gemini 4 Hydrogen (Low)"),
        ("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
        ("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
        ("gemini-pro-orchestrator-argon", "Orchestrator (Argon)"),
        ("claude-opus-5-5-medium", "Claude Opus 5.5 (Medium)"),
        ("claude-opus-5-5-low", "Claude Opus 5.5 (Low)"),
        ("claude-opus-5-5-high", "Claude Opus 5.5 (High)"),
        ("claude-sonnet-5-5-medium", "Claude Sonnet 5.5 (Medium)"),
        ("claude-sonnet-5-5-low", "Claude Sonnet 5.5 (Low)"),
        ("claude-sonnet-5-5-high", "Claude Sonnet 5.5 (High)"),
    ]
    .into_iter()
    .map(|(id, label)| (id.to_string(), label.to_string()))
    .collect();

    VendorModelCatalog {
        vendor: Vendor::Agy,
        source: CatalogSource::Fallback,
        fetched_at: utc_now_iso(),
        default_model: String::new(),
        default_effort: String::new(),
        models: fold_agy_model_variants(&entries),
        error: String::new(),
    }
}

// --- Managed Subprocess Guard for Interactive Stdio Probes ---

#[cfg(windows)]
mod probe_job {
    use std::mem::size_of;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    pub struct ProbeJobHandle {
        handle: Option<HANDLE>,
        assigned: bool,
    }

    impl ProbeJobHandle {
        pub fn new() -> Self {
            unsafe {
                let Ok(h) = CreateJobObjectW(None, None) else {
                    return Self {
                        handle: None,
                        assigned: false,
                    };
                };
                if h.is_invalid() {
                    return Self {
                        handle: None,
                        assigned: false,
                    };
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const std::ffi::c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
                .is_ok()
                {
                    Self {
                        handle: Some(h),
                        assigned: false,
                    }
                } else {
                    let _ = CloseHandle(h);
                    Self {
                        handle: None,
                        assigned: false,
                    }
                }
            }
        }

        pub fn assign(&mut self, child: &Child) {
            if let Some(h) = self.handle {
                let proc_handle = HANDLE(child.as_raw_handle());
                self.assigned = unsafe { AssignProcessToJobObject(h, proc_handle).is_ok() };
            }
        }

        pub fn terminate(&self) -> bool {
            if !self.assigned {
                return false;
            }
            let Some(h) = self.handle else {
                return false;
            };
            unsafe { TerminateJobObject(h, 0).is_ok() }
        }
    }

    impl Drop for ProbeJobHandle {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod probe_job {
    use std::process::Child;

    pub struct ProbeJobHandle;
    impl ProbeJobHandle {
        pub fn new() -> Self {
            Self
        }
        pub fn assign(&mut self, _child: &Child) {}
        pub fn terminate(&self) -> bool {
            false
        }
    }
}

struct ProbeChildGuard {
    child: Child,
    job: probe_job::ProbeJobHandle,
}

impl ProbeChildGuard {
    fn spawn(argv: &[String], cwd: &Path, env: &HashMap<String, String>) -> std::io::Result<Self> {
        let (program, args) = argv.split_first().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "empty probe argv")
        })?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(crate::win_job::WIN_SUBPROCESS_CREATION_FLAGS);
        }
        let mut job = probe_job::ProbeJobHandle::new();
        let child = cmd.spawn()?;
        job.assign(&child);
        Ok(Self { child, job })
    }

    fn terminate_now(&mut self) {
        if !self.job.terminate() {
            let _ = self.child.kill();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_)) | Err(_)) {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = self.child.kill();
        let _ = self.child.try_wait();
    }
}

impl Drop for ProbeChildGuard {
    fn drop(&mut self) {
        self.terminate_now();
    }
}

fn spawn_stdout_line_channel(
    stdout: std::process::ChildStdout,
) -> (mpsc::Receiver<String>, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    while matches!(buf.last(), Some(b'\n' | b'\r')) {
                        buf.pop();
                    }
                    let line = String::from_utf8_lossy(&buf).into_owned();
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    (rx, handle)
}

// --- Live CLI Probes ---

fn probe_claude_live(
    cfg: &ParleyConfig,
    settings: &ClaudeUserSettingsMeta,
    diag: Option<&VendorDiagnostic>,
) -> std::result::Result<VendorModelCatalog, String> {
    let exe = diag
        .map(|d| d.binary.as_str())
        .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
        .map(str::to_string)
        .or_else(find_claude_binary)
        .ok_or_else(|| "Claude Code CLI (`claude.exe`) not found".to_string())?;

    let runner = ClaudeRunner::new(cfg.clone());
    let empty_mcp = runner
        .ensure_empty_mcp()
        .map_err(|e| format!("failed to prepare empty_mcp.json: {e}"))?;
    let runtime_settings = if cfg.isolate_claude_home {
        runner.ensure_isolated_runtime_settings(ClaudeHookMode::Off)
    } else {
        runner.ensure_runtime_settings(ClaudeHookMode::Off)
    }
    .map_err(|e| format!("failed to prepare Claude runtime settings: {e}"))?;

    let mut argv = vec![
        exe,
        "-p".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--no-session-persistence".to_string(),
        "--mcp-config".to_string(),
        empty_mcp.to_string_lossy().to_string(),
    ];
    if should_use_strict_mcp_config(Path::new(DEFAULT_MANAGED_MCP_CONFIG)) {
        argv.push("--strict-mcp-config".to_string());
    }
    argv.extend([
        "--setting-sources".to_string(),
        String::new(),
        "--settings".to_string(),
        runtime_settings.to_string_lossy().to_string(),
    ]);

    let mut env: HashMap<String, String> = std::env::vars().collect();
    sanitize_claude_env(&mut env);
    env.retain(|k, _| !k.eq_ignore_ascii_case("NO_PROXY"));
    env.insert("NO_PROXY".to_string(), "127.0.0.1,localhost,::1".to_string());
    #[cfg(not(windows))]
    env.insert("no_proxy".to_string(), "127.0.0.1,localhost,::1".to_string());
    if cfg.isolate_claude_home {
        env.retain(|k, _| !k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
        env.insert(
            "CLAUDE_CONFIG_DIR".to_string(),
            cfg.claude_home().to_string_lossy().to_string(),
        );
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut guard = ProbeChildGuard::spawn(&argv, &cwd, &env)
        .map_err(|e| format!("failed to spawn Claude model probe: {e}"))?;
    let mut stdin = guard
        .child
        .stdin
        .take()
        .ok_or_else(|| "Claude probe missing stdin pipe".to_string())?;
    let stdout = guard
        .child
        .stdout
        .take()
        .ok_or_else(|| "Claude probe missing stdout pipe".to_string())?;
    let (rx, reader_handle) = spawn_stdout_line_channel(stdout);

    let init_req = json!({
        "type": "control_request",
        "request_id": "parley-init-1",
        "request": { "subtype": "initialize" }
    });
    if let Err(e) = writeln!(stdin, "{init_req}").and_then(|_| stdin.flush()) {
        drop(stdin);
        guard.terminate_now();
        let _ = reader_handle.join();
        return Err(format!("failed to write Claude initialize request: {e}"));
    }

    let deadline = Instant::now() + CLAUDE_PROBE_TIMEOUT;
    let mut parsed: Option<VendorModelCatalog> = None;
    let mut timed_out = false;

    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            timed_out = true;
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                let s = line.trim();
                if !s.starts_with('{') {
                    continue;
                }
                if let Some(cat) = parse_claude_sdk_initialize_response(s, settings) {
                    parsed = Some(cat);
                    break;
                }
                if serde_json::from_str::<Value>(s)
                    .ok()
                    .and_then(|v| v.get("type").and_then(Value::as_str).map(|t| t == "control_response"))
                    .unwrap_or(false)
                {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Kill immediately once the control_response line is parsed so latency stays ~130ms.
    drop(stdin);
    guard.terminate_now();
    let _ = reader_handle.join();

    if let Some(cat) = parsed {
        Ok(cat)
    } else if timed_out {
        Err(format!(
            "Claude SDK initialize probe timed out after {}ms",
            CLAUDE_PROBE_TIMEOUT.as_millis()
        ))
    } else {
        Err("Claude SDK initialize returned no models".to_string())
    }
}

fn probe_codex_live(
    cfg: &ParleyConfig,
    meta: &CodexUserConfigMeta,
    diag: Option<&VendorDiagnostic>,
) -> std::result::Result<VendorModelCatalog, String> {
    let exe = diag
        .map(|d| d.binary.as_str())
        .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
        .map(str::to_string)
        .or_else(find_codex_binary)
        .ok_or_else(|| "Codex CLI (`codex.exe`) not found".to_string())?;

    let argv = vec![
        exe,
        "app-server".to_string(),
        "--listen".to_string(),
        "stdio://".to_string(),
    ];

    let mut env: HashMap<String, String> = std::env::vars().collect();
    sanitize_claude_env(&mut env);
    env.retain(|k, _| !k.eq_ignore_ascii_case("NO_PROXY"));
    env.insert("NO_PROXY".to_string(), "127.0.0.1,localhost,::1".to_string());
    #[cfg(not(windows))]
    env.insert("no_proxy".to_string(), "127.0.0.1,localhost,::1".to_string());

    // Always point app-server at the resolved source Codex home (NOT an empty shadow home).
    if let Some(src_home) = resolve_source_codex_home(&cfg.codex_home()) {
        if src_home.is_dir() {
            env.retain(|k, _| !k.eq_ignore_ascii_case("CODEX_HOME"));
            env.insert(
                "CODEX_HOME".to_string(),
                src_home.to_string_lossy().to_string(),
            );
        }
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut guard = ProbeChildGuard::spawn(&argv, &cwd, &env)
        .map_err(|e| format!("failed to spawn Codex app-server probe: {e}"))?;
    let mut stdin = guard
        .child
        .stdin
        .take()
        .ok_or_else(|| "Codex probe missing stdin pipe".to_string())?;
    let stdout = guard
        .child
        .stdout
        .take()
        .ok_or_else(|| "Codex probe missing stdout pipe".to_string())?;
    let (rx, reader_handle) = spawn_stdout_line_channel(stdout);

    let deadline = Instant::now() + CODEX_PROBE_TIMEOUT;
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": { "name": "parley", "version": env!("CARGO_PKG_VERSION") }
        }
    });
    if let Err(e) = writeln!(stdin, "{init_req}").and_then(|_| stdin.flush()) {
        drop(stdin);
        guard.terminate_now();
        let _ = reader_handle.join();
        return Err(format!("failed to write Codex initialize request: {e}"));
    }

    let mut initialized = false;
    let mut timed_out = false;
    while !initialized {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            timed_out = true;
            break;
        };
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if val.get("id").and_then(Value::as_i64) == Some(1) {
                    initialized = true;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let mut parsed: Option<VendorModelCatalog> = None;
    if initialized {
        let initialized_note = json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        });
        let list_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "model/list",
            "params": { "includeHidden": false }
        });
        if writeln!(stdin, "{initialized_note}")
            .and_then(|_| writeln!(stdin, "{list_req}"))
            .and_then(|_| stdin.flush())
            .is_ok()
        {
            loop {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    timed_out = true;
                    break;
                };
                match rx.recv_timeout(remaining) {
                    Ok(line) => {
                        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                            continue;
                        };
                        if val.get("id").and_then(Value::as_i64) == Some(2) {
                            if let Some(res) = val.get("result") {
                                parsed = parse_codex_app_server_model_list(res, meta);
                            }
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        timed_out = true;
                        break;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        }
    }

    drop(stdin);
    guard.terminate_now();
    let _ = reader_handle.join();

    if let Some(cat) = parsed {
        Ok(cat)
    } else if timed_out {
        Err(format!(
            "Codex app-server model/list timed out after {}ms",
            CODEX_PROBE_TIMEOUT.as_millis()
        ))
    } else {
        Err("Codex app-server model/list returned no models".to_string())
    }
}

fn probe_agy_live(
    diag: Option<&VendorDiagnostic>,
) -> std::result::Result<VendorModelCatalog, String> {
    if diag.is_some_and(|d| d.auth_initialized == Some(false)) {
        return Err("Antigravity CLI is not signed in".to_string());
    }
    let exe = diag
        .map(|d| d.binary.as_str())
        .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
        .map(str::to_string)
        .or_else(find_agy_binary)
        .ok_or_else(|| "Antigravity CLI (`agy.exe`) not found".to_string())?;

    let json_res = run_agy_helper_bounded(
        &exe,
        &["--output-format", "json", "models"],
        AGY_PROBE_TIMEOUT_SEC,
    )
    .map_err(|e| format!("failed to run agy models: {e}"))?;

    if json_res.timed_out {
        return Err(format!(
            "agy models timed out after {AGY_PROBE_TIMEOUT_SEC:.0}s"
        ));
    }

    let raw_stdout = json_res.stdout_lines.join("\n");
    if json_res.exit_code == 0 {
        if let Some(entries) = parse_agy_models_json(&raw_stdout) {
            return Ok(VendorModelCatalog {
                vendor: Vendor::Agy,
                source: CatalogSource::LiveCli,
                fetched_at: utc_now_iso(),
                default_model: String::new(),
                default_effort: String::new(),
                models: fold_agy_model_variants(&entries),
                error: String::new(),
            });
        }
        let tsv_entries = parse_agy_models_tsv(&raw_stdout);
        if !tsv_entries.is_empty() {
            return Ok(VendorModelCatalog {
                vendor: Vendor::Agy,
                source: CatalogSource::LiveCli,
                fetched_at: utc_now_iso(),
                default_model: String::new(),
                default_effort: String::new(),
                models: fold_agy_model_variants(&tsv_entries),
                error: String::new(),
            });
        }
    }

    // Fallback for older agy versions that do not accept `--output-format json` before `models`.
    let tsv_res = run_agy_helper_bounded(&exe, &["models"], AGY_PROBE_TIMEOUT_SEC)
        .map_err(|e| format!("failed to run agy models fallback: {e}"))?;
    if tsv_res.timed_out {
        return Err(format!(
            "agy models timed out after {AGY_PROBE_TIMEOUT_SEC:.0}s"
        ));
    }
    if tsv_res.exit_code == 0 {
        let entries = parse_agy_models_tsv(&tsv_res.stdout_lines.join("\n"));
        if !entries.is_empty() {
            return Ok(VendorModelCatalog {
                vendor: Vendor::Agy,
                source: CatalogSource::LiveCli,
                fetched_at: utc_now_iso(),
                default_model: String::new(),
                default_effort: String::new(),
                models: fold_agy_model_variants(&entries),
                error: String::new(),
            });
        }
    }

    let err_detail = tsv_res.stderr_text.trim();
    if !err_detail.is_empty() {
        Err(err_detail.chars().take(240).collect())
    } else {
        Err(format!("agy models exited with code {}", tsv_res.exit_code))
    }
}

// --- Tier 0 Local Disk Discovery ---

const FUTURE_CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);

fn remaining_iso_ttl(iso: &str, max_age: Duration) -> Option<Duration> {
    let trimmed = iso.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dt = chrono::DateTime::parse_from_rfc3339(trimmed).ok()?;
    let max_chrono = chrono::Duration::from_std(max_age).ok()?;
    let age = chrono::Utc::now().signed_duration_since(dt.with_timezone(&chrono::Utc));
    if age < chrono::Duration::minutes(-5) || age > max_chrono {
        return None;
    }
    if age <= chrono::Duration::zero() {
        Some(max_age)
    } else {
        let age_std = age.to_std().unwrap_or(Duration::ZERO);
        Some(max_age.saturating_sub(age_std))
    }
}

fn remaining_mtime_ttl(mtime: std::time::SystemTime, max_age: Duration) -> Option<Duration> {
    match std::time::SystemTime::now().duration_since(mtime) {
        Ok(age) if age <= max_age => Some(max_age.saturating_sub(age)),
        Ok(_) => None,
        Err(skew) if skew.duration() <= FUTURE_CLOCK_SKEW => Some(max_age),
        Err(_) => None,
    }
}

fn read_claude_local_disk_catalog_with_mtime(
    claude_dir: &Path,
    settings: &ClaudeUserSettingsMeta,
) -> Option<(VendorModelCatalog, std::time::SystemTime)> {
    let cat_dir = claude_dir.join("cache").join("model-catalog");
    if !cat_dir.is_dir() || is_symlink_or_reparse(&cat_dir) {
        return None;
    }

    let mut cc_candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    let mut pub_candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();

    if let Ok(entries) = std::fs::read_dir(&cat_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || is_symlink_or_reparse(&path) {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            if lower.ends_with("-cc.json") && !lower.ends_with(".badges.json") {
                cc_candidates.push((mtime, path));
            } else if lower.starts_with("published-")
                && lower.ends_with(".json")
                && lower != "published-floor.json"
            {
                pub_candidates.push((mtime, path));
            }
        }
    }

    cc_candidates.sort_by(|a, b| b.0.cmp(&a.0));
    pub_candidates.sort_by(|a, b| b.0.cmp(&a.0));

    for (mtime, path) in cc_candidates.into_iter().chain(pub_candidates) {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Some(cat) = parse_claude_local_catalog_json(&raw, settings) {
                return Some((cat, mtime));
            }
        }
    }
    None
}

fn read_claude_local_disk_catalog(
    claude_dir: &Path,
    settings: &ClaudeUserSettingsMeta,
) -> Option<VendorModelCatalog> {
    read_claude_local_disk_catalog_with_mtime(claude_dir, settings).map(|(cat, _)| cat)
}

fn read_codex_local_disk_catalog(
    codex_home: &Path,
    meta: &CodexUserConfigMeta,
) -> Option<VendorModelCatalog> {
    if !codex_home.is_dir() || is_symlink_or_reparse(codex_home) {
        return None;
    }
    // 1. Prefer explicit `model_catalog_json` referenced by `config.toml`.
    if !meta.model_catalog_json.is_empty() {
        if let Some(cat_path) = resolve_safe_relative_under(codex_home, &meta.model_catalog_json) {
            if let Ok(raw) = std::fs::read_to_string(&cat_path) {
                if let Some(cat) = parse_codex_catalog_json(&raw, meta, CatalogSource::LocalCache) {
                    return Some(cat);
                }
            }
        }
    }
    // 2. Fall back to official `models_cache.json`.
    let cache_path = codex_home.join("models_cache.json");
    if cache_path.is_file() && !is_symlink_or_reparse(&cache_path) {
        if let Ok(raw) = std::fs::read_to_string(&cache_path) {
            if let Some(cat) = parse_codex_catalog_json(&raw, meta, CatalogSource::LocalCache) {
                return Some(cat);
            }
        }
    }
    None
}

// --- Persistent Parley Disk Cache ---

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiskModelCatalogCache {
    #[serde(flatten)]
    snapshot: ModelCatalogSnapshot,
    /// Normalized active Claude config directory that produced `vendors["claude"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_dir: Option<String>,
}

fn active_claude_scope_key(
    cfg: &ParleyConfig,
    diag: Option<&VendorDiagnostic>,
) -> Option<String> {
    let dir = diag
        .and_then(|d| d.claude_home.as_deref())
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| resolve_active_claude_dir(&cfg.claude_home(), cfg.isolate_claude_home))?;
    let posix = crate::config::to_posix_string(&normalize_path(&dir));
    #[cfg(windows)]
    {
        Some(posix.to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        Some(posix)
    }
}

fn disk_claude_scope_matches(saved: Option<&str>, active: Option<&str>) -> bool {
    let Some(saved_dir) = saved.map(str::trim).filter(|s| !s.is_empty()) else {
        // Legacy cache files written before `claude_dir` tagging remain readable.
        return true;
    };
    let Some(active_dir) = active.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    #[cfg(windows)]
    {
        saved_dir.eq_ignore_ascii_case(active_dir)
    }
    #[cfg(not(windows))]
    {
        saved_dir == active_dir
    }
}

fn cached_default_model_id_hint(cached: &VendorModelCatalog) -> Option<&str> {
    cached
        .models
        .iter()
        .find(|m| m.is_default)
        .map(|m| m.id.as_str())
        .or_else(|| (!cached.default_model.is_empty()).then_some(cached.default_model.as_str()))
}

fn disk_cache_path(cfg: &ParleyConfig) -> PathBuf {
    cfg.data_dir().join("model-catalog-cache.json")
}

fn load_disk_cache(cfg: &ParleyConfig) -> Option<DiskModelCatalogCache> {
    let path = disk_cache_path(cfg);
    if !path.is_file() || is_symlink_or_reparse(&path) {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<DiskModelCatalogCache>(strip_bom(&raw)).ok()
}

fn persist_vendor_to_disk_cache(
    cfg: &ParleyConfig,
    catalog: &VendorModelCatalog,
    claude_scope: Option<&str>,
) {
    let mut disk = load_disk_cache(cfg).unwrap_or(DiskModelCatalogCache {
        snapshot: ModelCatalogSnapshot {
            vendors: BTreeMap::new(),
        },
        claude_dir: None,
    });
    disk.snapshot
        .vendors
        .insert(catalog.vendor.as_str().to_string(), catalog.clone());
    if catalog.vendor == Vendor::Claude {
        disk.claude_dir = claude_scope.map(str::to_string);
    }
    if let Ok(serialized) = serde_json::to_string_pretty(&disk) {
        let _ = atomic_write_file(
            &disk_cache_path(cfg),
            format!("{serialized}\n").as_bytes(),
        );
    }
}

// --- ModelCatalogManager ---

struct CachedVendorEntry {
    catalog: VendorModelCatalog,
    fetched: Instant,
    ttl: Duration,
    refreshed: bool,
    /// Active Claude config directory scope key (populated only for `Vendor::Claude`).
    scope_key: Option<String>,
}

pub struct ModelCatalogManager {
    config: Arc<RwLock<ParleyConfig>>,
    cache_ttl: Duration,
    memory: Mutex<HashMap<Vendor, CachedVendorEntry>>,
    refresh_locks: HashMap<Vendor, Mutex<()>>,
    disk_lock: Mutex<()>,
}

impl ModelCatalogManager {
    pub fn new(config: Arc<RwLock<ParleyConfig>>) -> Self {
        let mut refresh_locks = HashMap::new();
        for v in Vendor::ALL {
            refresh_locks.insert(v, Mutex::new(()));
        }
        Self {
            config,
            cache_ttl: Duration::from_secs(DEFAULT_CACHE_TTL_SEC),
            memory: Mutex::new(HashMap::new()),
            refresh_locks,
            disk_lock: Mutex::new(()),
        }
    }

    fn cfg(&self) -> ParleyConfig {
        self.config
            .read()
            .expect("model catalog config lock")
            .clone()
    }

    /// Clear Claude's in-memory and persisted disk catalog cache (called when
    /// `isolate_claude_home` switches so the previous account's models are never served).
    pub fn invalidate_claude_cache(&self) {
        {
            let mut mem = self.memory.lock().expect("model catalog memory lock");
            mem.remove(&Vendor::Claude);
        }
        let cfg = self.cfg();
        let _disk_guard = self.disk_lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(mut disk) = load_disk_cache(&cfg) {
            let had_claude = disk
                .snapshot
                .vendors
                .remove(Vendor::Claude.as_str())
                .is_some();
            let had_dir = disk.claude_dir.take().is_some();
            if had_claude || had_dir {
                if let Ok(serialized) = serde_json::to_string_pretty(&disk) {
                    let _ = atomic_write_file(
                        &disk_cache_path(&cfg),
                        format!("{serialized}\n").as_bytes(),
                    );
                }
            }
        }
    }

    /// Instant (`< 2ms`), zero-subprocess Tier 0 catalog snapshot for all 3 vendors.
    ///
    /// Returns live in-memory cached entries when present; otherwise seeds immediately from
    /// official local CLI caches/configs (`~/.claude`, `~/.codex`) and Parley's persisted
    /// `<PARLEY_HOME>/data/model-catalog-cache.json`, falling back to curated defaults.
    pub fn snapshot(&self) -> ModelCatalogSnapshot {
        let cfg = self.cfg();
        let claude_scope = active_claude_scope_key(&cfg, None);
        let disk_snap = load_disk_cache(&cfg);
        let mem = self.memory.lock().expect("model catalog memory lock");
        let mut vendors = BTreeMap::new();

        for v in Vendor::ALL {
            let catalog = if let Some(entry) = mem.get(&v).filter(|e| {
                v != Vendor::Claude || e.scope_key == claude_scope
            }) {
                entry.catalog.clone()
            } else {
                self.seed_vendor_tier0(&cfg, v, disk_snap.as_ref())
            };
            vendors.insert(v.as_str().to_string(), catalog);
        }

        ModelCatalogSnapshot { vendors }
    }

    /// Return an already-fresh cached catalog for `vendor` without invoking `runner.detect()`
    /// or spawning any live probe subprocess. Returns `None` when a live probe is needed.
    pub fn get_fresh_cached_vendor(&self, vendor: Vendor) -> Option<VendorModelCatalog> {
        let cfg = self.cfg();
        let claude_scope = (vendor == Vendor::Claude).then(|| active_claude_scope_key(&cfg, None)).flatten();
        {
            let mem = self.memory.lock().expect("model catalog memory lock");
            if let Some(entry) = mem.get(&vendor) {
                let scope_ok = vendor != Vendor::Claude || entry.scope_key == claude_scope;
                if scope_ok && entry.refreshed && entry.fetched.elapsed() < entry.ttl {
                    return Some(entry.catalog.clone());
                }
            }
        }
        if vendor == Vendor::Claude {
            if let Some((cached, remaining_ttl)) =
                self.fresh_claude_disk_catalog_with_remaining(&cfg, None)
            {
                let mut mem = self.memory.lock().expect("model catalog memory lock");
                mem.insert(
                    vendor,
                    CachedVendorEntry {
                        catalog: cached.clone(),
                        fetched: Instant::now(),
                        ttl: remaining_ttl,
                        refreshed: true,
                        scope_key: claude_scope,
                    },
                );
                return Some(cached);
            }
        }
        None
    }

    /// Refresh a single vendor's model catalog via its official CLI (bounded timeout, 10-min TTL,
    /// per-vendor deduplication). Falls back gracefully to Tier 0 cache/curated defaults on failure
    /// and atomically persists successful live catalogs to `<PARLEY_HOME>/data/model-catalog-cache.json`.
    pub fn refresh_vendor(
        &self,
        vendor: Vendor,
        force: bool,
        diag: Option<&VendorDiagnostic>,
    ) -> VendorModelCatalog {
        self.refresh_vendor_with_status(vendor, force, diag).0
    }

    /// Like [`refresh_vendor`], also returning `true` when a fresh live probe was executed
    /// (as opposed to returning an already-cached in-memory or fresh disk catalog within TTL).
    pub fn refresh_vendor_with_status(
        &self,
        vendor: Vendor,
        force: bool,
        diag: Option<&VendorDiagnostic>,
    ) -> (VendorModelCatalog, bool) {
        let _refresh_guard = self
            .refresh_locks
            .get(&vendor)
            .expect("vendor refresh lock")
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let ttl = if vendor == Vendor::Claude {
            Duration::from_secs(CLAUDE_LIVE_PROBE_TTL_SEC)
        } else {
            self.cache_ttl
        };

        let cfg = self.cfg();
        let claude_scope = (vendor == Vendor::Claude)
            .then(|| active_claude_scope_key(&cfg, diag))
            .flatten();

        if !force {
            let mem = self.memory.lock().expect("model catalog memory lock");
            if let Some(entry) = mem.get(&vendor) {
                let scope_ok = vendor != Vendor::Claude || entry.scope_key == claude_scope;
                if scope_ok && entry.refreshed && entry.fetched.elapsed() < entry.ttl {
                    return (entry.catalog.clone(), false);
                }
            }
        }

        if vendor == Vendor::Claude && !force {
            if let Some((cached, remaining_ttl)) =
                self.fresh_claude_disk_catalog_with_remaining(&cfg, diag)
            {
                let mut mem = self.memory.lock().expect("model catalog memory lock");
                mem.insert(
                    vendor,
                    CachedVendorEntry {
                        catalog: cached.clone(),
                        fetched: Instant::now(),
                        ttl: remaining_ttl,
                        refreshed: true,
                        scope_key: claude_scope,
                    },
                );
                return (cached, false);
            }
        }

        let live_res = match vendor {
            Vendor::Claude => {
                let settings = self.read_claude_settings(&cfg, diag);
                probe_claude_live(&cfg, &settings, diag)
            }
            Vendor::Codex => {
                let meta = self.read_codex_meta(&cfg);
                probe_codex_live(&cfg, &meta, diag)
            }
            Vendor::Agy => probe_agy_live(diag),
        };

        let (catalog, probe_succeeded) = match live_res {
            Ok(cat) if !cat.models.is_empty() => {
                {
                    let _disk_guard = self.disk_lock.lock().unwrap_or_else(|p| p.into_inner());
                    persist_vendor_to_disk_cache(&cfg, &cat, claude_scope.as_deref());
                }
                (cat, true)
            }
            Ok(_) => {
                let disk_snap = load_disk_cache(&cfg);
                let mut fallback = self.seed_vendor_tier0(&cfg, vendor, disk_snap.as_ref());
                fallback.error = format!("{} live probe returned an empty model list", vendor);
                (fallback, false)
            }
            Err(err) => {
                let disk_snap = load_disk_cache(&cfg);
                let mut fallback = self.seed_vendor_tier0(&cfg, vendor, disk_snap.as_ref());
                fallback.error = err;
                (fallback, false)
            }
        };

        // Never poison the cache for 24h (or cache_ttl) with a failed/Fallback probe result.
        let cache_as_refreshed = probe_succeeded && catalog.source != CatalogSource::Fallback;
        let mut mem = self.memory.lock().expect("model catalog memory lock");
        mem.insert(
            vendor,
            CachedVendorEntry {
                catalog: catalog.clone(),
                fetched: Instant::now(),
                ttl,
                refreshed: cache_as_refreshed,
                scope_key: claude_scope,
            },
        );
        (catalog, true)
    }

    /// Returns `true` when a fresh (< 24h) Claude model catalog is already available on disk
    /// (either Claude Code's own local cache or Parley's persisted `model-catalog-cache.json`)
    /// so non-forced refreshes can skip spawning `probe_claude_live`.
    pub fn has_fresh_claude_disk_cache(&self, diag: Option<&VendorDiagnostic>) -> bool {
        let cfg = self.cfg();
        self.fresh_claude_disk_catalog_with_remaining(&cfg, diag)
            .is_some()
    }

    fn fresh_claude_disk_catalog_with_remaining(
        &self,
        cfg: &ParleyConfig,
        diag: Option<&VendorDiagnostic>,
    ) -> Option<(VendorModelCatalog, Duration)> {
        let ttl = Duration::from_secs(CLAUDE_LIVE_PROBE_TTL_SEC);
        let dir = diag
            .and_then(|d| d.claude_home.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| resolve_active_claude_dir(&cfg.claude_home(), cfg.isolate_claude_home));
        let active_scope = active_claude_scope_key(cfg, diag);
        let settings = inspect_claude_user_settings(
            dir.as_ref().map(|d| d.join("settings.json")).as_deref(),
        );

        if let Some(active_dir) = dir.as_deref() {
            if let Some((cat, mtime)) =
                read_claude_local_disk_catalog_with_mtime(active_dir, &settings)
            {
                if let Some(rem) = remaining_mtime_ttl(mtime, ttl) {
                    if !cat.models.is_empty() {
                        return Some((cat, rem));
                    }
                }
            }
        }

        let disk = load_disk_cache(cfg)?;
        if !disk_claude_scope_matches(disk.claude_dir.as_deref(), active_scope.as_deref()) {
            return None;
        }
        let cached = disk
            .snapshot
            .vendors
            .get(Vendor::Claude.as_str())
            .filter(|c| !c.models.is_empty() && c.source != CatalogSource::Fallback)?;
        let rem = remaining_iso_ttl(&cached.fetched_at, ttl)?;
        let default_hint = cached_default_model_id_hint(cached);
        let (models, default_model, default_effort) =
            apply_claude_settings_and_defaults(cached.models.clone(), default_hint, &settings);
        Some((
            VendorModelCatalog {
                vendor: Vendor::Claude,
                source: CatalogSource::LocalCache,
                fetched_at: cached.fetched_at.clone(),
                default_model,
                default_effort,
                models,
                error: String::new(),
            },
            rem,
        ))
    }

    fn read_claude_settings(
        &self,
        cfg: &ParleyConfig,
        diag: Option<&VendorDiagnostic>,
    ) -> ClaudeUserSettingsMeta {
        let dir = diag
            .and_then(|d| d.claude_home.as_deref())
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| resolve_active_claude_dir(&cfg.claude_home(), cfg.isolate_claude_home));
        let path = dir.map(|d| d.join("settings.json"));
        inspect_claude_user_settings(path.as_deref())
    }

    fn read_codex_meta(&self, cfg: &ParleyConfig) -> CodexUserConfigMeta {
        let path = resolve_source_codex_home(&cfg.codex_home()).map(|d| d.join("config.toml"));
        inspect_codex_user_config(path.as_deref())
    }

    fn seed_vendor_tier0(
        &self,
        cfg: &ParleyConfig,
        vendor: Vendor,
        disk_cache: Option<&DiskModelCatalogCache>,
    ) -> VendorModelCatalog {
        let disk_snap = disk_cache.map(|d| &d.snapshot);
        match vendor {
            Vendor::Claude => {
                let active_dir =
                    resolve_active_claude_dir(&cfg.claude_home(), cfg.isolate_claude_home);
                let active_scope = active_claude_scope_key(cfg, None);
                let settings_path = active_dir.as_ref().map(|d| d.join("settings.json"));
                let settings = inspect_claude_user_settings(settings_path.as_deref());
                if let Some(dir) = active_dir.as_deref() {
                    if let Some(cat) = read_claude_local_disk_catalog(dir, &settings) {
                        return cat;
                    }
                }
                let scope_ok = disk_cache
                    .map(|d| {
                        disk_claude_scope_matches(d.claude_dir.as_deref(), active_scope.as_deref())
                    })
                    .unwrap_or(false);
                if scope_ok {
                    if let Some(cached) = disk_snap
                        .and_then(|s| s.vendors.get(vendor.as_str()))
                        .filter(|c| !c.models.is_empty() && c.source != CatalogSource::Fallback)
                    {
                        let default_hint = cached_default_model_id_hint(cached);
                        let (models, default_model, default_effort) =
                            apply_claude_settings_and_defaults(
                                cached.models.clone(),
                                default_hint,
                                &settings,
                            );
                        return VendorModelCatalog {
                            vendor: Vendor::Claude,
                            source: CatalogSource::LocalCache,
                            fetched_at: cached.fetched_at.clone(),
                            default_model,
                            default_effort,
                            models,
                            error: String::new(),
                        };
                    }
                }
                fallback_claude_catalog(&settings)
            }
            Vendor::Codex => {
                let src_home = resolve_source_codex_home(&cfg.codex_home());
                let cfg_path = src_home.as_ref().map(|d| d.join("config.toml"));
                let meta = inspect_codex_user_config(cfg_path.as_deref());
                if let Some(home) = src_home.as_deref() {
                    if let Some(cat) = read_codex_local_disk_catalog(home, &meta) {
                        return cat;
                    }
                }
                if let Some(cached) = disk_snap
                    .and_then(|s| s.vendors.get(vendor.as_str()))
                    .filter(|c| !c.models.is_empty())
                {
                    let mut cat = finalize_codex_catalog(
                        cached.models.clone(),
                        &meta,
                        CatalogSource::LocalCache,
                    );
                    cat.fetched_at = cached.fetched_at.clone();
                    return cat;
                }
                fallback_codex_catalog(&meta)
            }
            Vendor::Agy => {
                if let Some(cached) = disk_snap
                    .and_then(|s| s.vendors.get(vendor.as_str()))
                    .filter(|c| !c.models.is_empty())
                {
                    return VendorModelCatalog {
                        vendor: Vendor::Agy,
                        source: CatalogSource::LocalCache,
                        fetched_at: cached.fetched_at.clone(),
                        default_model: cached.default_model.clone(),
                        default_effort: cached.default_effort.clone(),
                        models: cached.models.clone(),
                        error: String::new(),
                    };
                }
                fallback_agy_catalog()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn claude_sdk_initialize_parser_handles_aliases_overflow_efforts_and_available_models() {
        let line = json!({
            "type": "control_response",
            "response": {
                "request_id": "parley-init-1",
                "response": {
                    "models": [
                        {
                            "value": "default",
                            "resolvedModel": "claude-opus-5-5",
                            "displayName": "Default (recommended)",
                            "description": "Opus 5.5 · For complex work",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                        },
                        {
                            "value": "opus",
                            "resolvedModel": "claude-opus-5-5",
                            "displayName": "Opus 5.5",
                            "description": "For complex work",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                        },
                        {
                            "value": "sonnet",
                            "resolvedModel": "claude-sonnet-5-5",
                            "displayName": "Sonnet 5.5",
                            "description": "Balanced",
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"]
                        },
                        {
                            "value": "claude-haiku-4-5-20251001",
                            "resolvedModel": "claude-haiku-4-5-20251001",
                            "displayName": "Haiku 4.5",
                            "description": "Fast",
                            "overflow": true,
                            "supportsThinkingOff": true
                        },
                        {
                            "value": "claude-opus-4-6",
                            "resolvedModel": "claude-opus-4-6",
                            "displayName": "Opus 4.6",
                            "overflow": true,
                            "supportsEffort": true,
                            "supportedEffortLevels": ["low", "medium", "high", "max"]
                        }
                    ]
                }
            }
        })
        .to_string();

        // 1. Default settings: synthetic "default" folded out, opus marked default, haiku-4-5 has no efforts.
        let mut settings = ClaudeUserSettingsMeta::default();
        settings
            .model_effort_levels
            .insert("claude-opus-5-5".to_string(), "high".to_string());
        let cat = parse_claude_sdk_initialize_response(&line, &settings).unwrap();
        assert_eq!(cat.source, CatalogSource::LiveCli);
        assert_eq!(cat.models.len(), 4);
        assert!(!cat.models.iter().any(|m| m.id == "default"));
        assert_eq!(cat.models[0].id, "opus");
        assert!(cat.models[0].is_default);
        assert_eq!(cat.models[0].resolved_id.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(cat.default_model, "Opus 5.5");
        assert_eq!(cat.default_effort, "high");

        let haiku45 = cat
            .models
            .iter()
            .find(|m| m.id == "claude-haiku-4-5-20251001")
            .unwrap();
        assert!(haiku45.overflow);
        assert!(haiku45.efforts.is_empty());
        assert_eq!(
            resolve_model_effort_selection(haiku45, "high"),
            ("claude-haiku-4-5-20251001".to_string(), String::new())
        );

        let opus46 = cat.models.iter().find(|m| m.id == "claude-opus-4-6").unwrap();
        assert_eq!(opus46.efforts, vec!["low", "medium", "high", "max"]);
        assert_eq!(
            resolve_model_effort_selection(opus46, "xhigh"),
            ("claude-opus-4-6".to_string(), String::new())
        );
        assert_eq!(
            resolve_model_effort_selection(opus46, "max"),
            ("claude-opus-4-6".to_string(), "max".to_string())
        );

        // 2. availableModels allowlist filtering + custom model retention.
        let restricted = ClaudeUserSettingsMeta {
            configured_model: "sonnet".to_string(),
            effort_level: "medium".to_string(),
            available_models: vec!["sonnet".to_string(), "custom-proxy-model".to_string()],
            model_effort_levels: BTreeMap::new(),
            ..Default::default()
        };
        let cat2 = parse_claude_sdk_initialize_response(&line, &restricted).unwrap();
        let ids: Vec<&str> = cat2.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["sonnet", "custom-proxy-model"]);
        assert!(cat2.models[0].is_default);
        assert_eq!(cat2.default_model, "Sonnet 5.5");
        assert_eq!(cat2.default_effort, "medium");
    }

    #[test]
    fn claude_local_cc_json_parser_maps_main_families_and_overflow_models() {
        let raw = json!({
            "version": 2,
            "catalog": {
                "surface": "cc",
                "config": {
                    "id": "cc",
                    "models": [
                        {
                            "id": "claude-opus-5-5",
                            "name": "Opus 5.5",
                            "section": "main",
                            "description": "Complex work",
                            "thinking": { "type": "effort" },
                            "runtime": {
                                "family": "opus",
                                "max_input_tokens": 1000000,
                                "effort_levels": ["low", "medium", "high", "xhigh", "max"],
                                "default_effort": "medium"
                            }
                        },
                        {
                            "id": "claude-haiku-4-5-20251001",
                            "name": "Haiku 4.5",
                            "section": "overflow",
                            "thinking": { "type": "none" },
                            "runtime": {
                                "family": "haiku",
                                "max_input_tokens": 200000
                            }
                        }
                    ]
                }
            }
        })
        .to_string();

        let settings = ClaudeUserSettingsMeta {
            configured_model: "opus".to_string(),
            ..Default::default()
        };
        let cat = parse_claude_local_catalog_json(&raw, &settings).unwrap();
        assert_eq!(cat.source, CatalogSource::LocalCache);
        assert_eq!(cat.models.len(), 2);
        assert_eq!(cat.models[0].id, "opus");
        assert_eq!(cat.models[0].resolved_id.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(cat.models[0].context_window, Some(1_000_000));
        assert!(cat.models[0].is_default);
        assert_eq!(cat.models[1].id, "claude-haiku-4-5-20251001");
        assert!(cat.models[1].overflow);
        assert!(cat.models[1].efforts.is_empty());
    }

    #[test]
    fn codex_catalog_json_and_app_server_parsers_filter_hidden_and_inject_configured_model() {
        let raw_cache = json!({
            "models": [
                {
                    "slug": "gpt-reserve",
                    "display_name": "GPT-Reserve",
                    "visibility": "hide",
                    "priority": 1,
                    "supported_reasoning_levels": [{"effort": "low"}]
                },
                {
                    "slug": "gpt-5.6-terra",
                    "display_name": "GPT-5.6-Terra",
                    "visibility": "list",
                    "priority": 8,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "high"},
                        {"effort": "low"},
                        {"effort": "ultra"}
                    ],
                    "context_window": 272000
                },
                {
                    "slug": "gpt-6-luna",
                    "display_name": "GPT-6-Luna",
                    "visibility": "list",
                    "priority": 5,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "low"},
                        {"effort": "medium"},
                        {"effort": "high"},
                        {"effort": "xhigh"}
                    ],
                    "context_window": 272000
                }
            ]
        })
        .to_string();

        // 1. Visibility filter + priority sort + custom configured model injection.
        let meta = CodexUserConfigMeta {
            configured_model: "my-custom-proxy-model".to_string(),
            model_provider: "custom".to_string(),
            model_reasoning_effort: "high".to_string(),
            model_catalog_json: String::new(),
            custom_provider_ready: true,
        };
        let cat = parse_codex_catalog_json(&raw_cache, &meta, CatalogSource::LocalCache).unwrap();
        let ids: Vec<&str> = cat.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["my-custom-proxy-model", "gpt-6-luna", "gpt-5.6-terra"]);
        assert!(cat.models[0].is_default);
        assert_eq!(cat.default_model, "my-custom-proxy-model");
        assert_eq!(cat.default_effort, "high");
        assert_eq!(cat.models[2].efforts, vec!["low", "high", "ultra"]);

        // 2. app-server model/list RPC format.
        let rpc_result = json!({
            "data": [
                {
                    "id": "gpt-6-luna",
                    "model": "gpt-6-luna",
                    "displayName": "GPT-6-Luna",
                    "description": "Fast model",
                    "hidden": false,
                    "isDefault": true,
                    "defaultReasoningEffort": "medium",
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "low"},
                        {"reasoningEffort": "medium"},
                        {"reasoningEffort": "high"}
                    ]
                },
                {
                    "id": "deepseek-v4.1-flash-1017",
                    "model": "deepseek-v4.1-flash-1017",
                    "displayName": "DeepSeek Flash",
                    "hidden": false,
                    "isDefault": false,
                    "defaultReasoningEffort": "high",
                    "supportedReasoningEfforts": [
                        {"reasoningEffort": "low"},
                        {"reasoningEffort": "high"}
                    ]
                }
            ]
        });
        let meta2 = CodexUserConfigMeta {
            configured_model: "deepseek-v4.1-flash-1017".to_string(),
            ..Default::default()
        };
        let cat2 = parse_codex_app_server_model_list(&rpc_result, &meta2).unwrap();
        assert_eq!(cat2.source, CatalogSource::LiveCli);
        assert!(!cat2.models[0].is_default);
        assert!(cat2.models[1].is_default);
        assert_eq!(cat2.default_model, "deepseek-v4.1-flash-1017");
        assert_eq!(cat2.default_effort, "high");
        // Unsupported effort resets to "" on selection.
        assert_eq!(
            resolve_model_effort_selection(&cat2.models[1], "medium"),
            ("deepseek-v4.1-flash-1017".to_string(), String::new())
        );
    }

    #[test]
    fn agy_json_tsv_folding_and_effort_variant_roundtrip() {
        let json_raw = json!({
            "status": "SUCCESS",
            "command": {
                "name": "models",
                "data": {
                    "models": [
                        {"id": "gemini-4-neon-high", "label": "Gemini 4 Neon (High)"},
                        {"id": "gemini-4-neon-xhigh", "label": "Gemini 4 Neon (XHigh)"},
                        {"id": "gemini-4-neon-medium", "label": "Gemini 4 Neon (Medium)"},
                        {"id": "gemini-4-neon-low", "label": "Gemini 4 Neon (Low)"},
                        {"id": "gemini-pro-orchestrator-neon", "label": "Orchestrator (Neon)"},
                        {"id": "gemini-pro-orchestrator", "label": "Orchestrator (Carbon)"},
                        {"id": "claude-opus-5-5-low", "label": "Claude Opus 5.5 (Low)"},
                        {"id": "claude-opus-5-5-high", "label": "Claude Opus 5.5 (High)"}
                    ]
                }
            }
        })
        .to_string();

        let entries = parse_agy_models_json(&json_raw).unwrap();
        assert_eq!(entries.len(), 8);

        let tsv_raw = "Fetching available models...\ngemini-4-neon-high\tGemini 4 Neon (High)\ngemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\ngemini-pro-orchestrator\tOrchestrator (Carbon)\n";
        let tsv_entries = parse_agy_models_tsv(tsv_raw);
        assert_eq!(tsv_entries.len(), 3);

        let folded = fold_agy_model_variants(&entries);
        assert_eq!(folded.len(), 4);

        let neon = &folded[0];
        assert_eq!(neon.id, "gemini-4-neon-high");
        assert_eq!(neon.label, "Gemini 4 Neon");
        assert_eq!(neon.efforts, vec!["low", "medium", "high", "xhigh"]);
        assert_eq!(neon.default_effort.as_deref(), Some("high"));
        assert_eq!(
            neon.effort_model_ids.get("xhigh").map(String::as_str),
            Some("gemini-4-neon-xhigh")
        );

        let orch = &folded[1];
        assert_eq!(orch.id, "gemini-pro-orchestrator-neon");
        assert_eq!(orch.label, "Orchestrator (Neon)");
        assert!(orch.effort_model_ids.is_empty());
        assert!(orch.efforts.is_empty());

        // Resolve & round-trip saved variant IDs cleanly.
        assert_eq!(
            resolve_model_effort_selection(neon, "xhigh"),
            ("gemini-4-neon-xhigh".to_string(), String::new())
        );
        assert_eq!(
            resolve_model_effort_selection(neon, ""),
            ("gemini-4-neon-high".to_string(), String::new())
        );
        assert_eq!(
            resolve_model_effort_selection(neon, "max"),
            ("gemini-4-neon-high".to_string(), String::new())
        );

        let catalog = VendorModelCatalog {
            vendor: Vendor::Agy,
            source: CatalogSource::LiveCli,
            fetched_at: utc_now_iso(),
            default_model: String::new(),
            default_effort: String::new(),
            models: folded,
            error: String::new(),
        };
        assert_eq!(
            split_saved_model_effort(&catalog, "gemini-4-neon-xhigh", ""),
            ("gemini-4-neon-high".to_string(), "xhigh".to_string())
        );
        assert_eq!(
            split_saved_model_effort(&catalog, "gemini-4-neon-high", ""),
            ("gemini-4-neon-high".to_string(), "high".to_string())
        );
        assert_eq!(
            split_saved_model_effort(&catalog, "custom-agy-model", "high"),
            ("custom-agy-model".to_string(), "high".to_string())
        );
    }

    #[test]
    fn disk_cache_roundtrip_and_snapshot_seed() {
        let tmp = TempDir::new().unwrap();
        let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
        cfg.ensure_dirs().unwrap();

        let agy_cat = VendorModelCatalog {
            vendor: Vendor::Agy,
            source: CatalogSource::LiveCli,
            fetched_at: "2026-12-13T07:00:00Z".to_string(),
            default_model: String::new(),
            default_effort: String::new(),
            models: fold_agy_model_variants(&[
                (
                    "gemini-4-neon-high".to_string(),
                    "Gemini 4 Neon (High)".to_string(),
                ),
                (
                    "gemini-4-neon-low".to_string(),
                    "Gemini 4 Neon (Low)".to_string(),
                ),
            ]),
            error: String::new(),
        };
        persist_vendor_to_disk_cache(&cfg, &agy_cat, None);

        let loaded = load_disk_cache(&cfg).unwrap();
        assert_eq!(loaded.snapshot.vendors["agy"].models.len(), 1);
        assert_eq!(
            loaded.snapshot.vendors["agy"].models[0].id,
            "gemini-4-neon-high"
        );

        let mgr = ModelCatalogManager::new(Arc::new(RwLock::new(cfg)));
        let snap = mgr.snapshot();
        assert_eq!(snap.vendors["agy"].source, CatalogSource::LocalCache);
        assert_eq!(snap.vendors["agy"].models.len(), 1);
        assert_eq!(snap.vendors["agy"].models[0].label, "Gemini 4 Neon");
        assert!(snap.vendors.contains_key("claude"));
        assert!(snap.vendors.contains_key("codex"));
    }

    #[test]
    fn codex_model_catalog_path_rejects_absolute_and_parent_traversal() {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("codex-home");
        std::fs::create_dir_all(&base).unwrap();
        let good = base.join("custom-catalog.json");
        let outside = tmp.path().join("secret-catalog.json");
        std::fs::write(&good, r#"{"models":[]}"#).unwrap();
        std::fs::write(&outside, r#"{"models":[]}"#).unwrap();

        assert_eq!(
            resolve_safe_relative_under(&base, "custom-catalog.json"),
            Some(good)
        );
        assert_eq!(
            resolve_safe_relative_under(&base, "../secret-catalog.json"),
            None
        );
        assert_eq!(
            resolve_safe_relative_under(&base, &outside.to_string_lossy()),
            None
        );
    }
}
