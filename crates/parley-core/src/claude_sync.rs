//! Claude Code isolated `CLAUDE_CONFIG_DIR` env-block sync (strictly excluding hooks)
//! and atomic worktree folder pre-trust helper.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::config::{normalize_path, to_posix_string};
use crate::error::{ParleyError, Result};
use crate::models::ClaudeEnvSyncReport;

fn trust_file_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Dynamically locate the user's source Claude config directory (`CLAUDE_CONFIG_DIR` if set
/// and distinct from Parley's own isolated `claude_home`, else `~/.claude`).
pub fn resolve_source_claude_dir(target_claude_home: &Path) -> Option<PathBuf> {
    let norm_target = normalize_path(target_claude_home);
    for (k, v) in std::env::vars() {
        if k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if normalize_path(&candidate) != norm_target {
                    return Some(candidate);
                }
            }
        }
    }
    dirs::home_dir().map(|h| h.join(".claude"))
}

/// Resolve the active Claude config directory for the current isolation mode:
/// - `isolate == true`: Parley's isolated `<PARLEY_HOME>/claude-home`.
/// - `isolate == false`: user's own `CLAUDE_CONFIG_DIR` (if set & distinct) or `~/.claude`.
pub fn resolve_active_claude_dir(parley_claude_home: &Path, isolate: bool) -> Option<PathBuf> {
    if isolate {
        Some(parley_claude_home.to_path_buf())
    } else {
        resolve_source_claude_dir(parley_claude_home)
    }
}

fn default_user_claude_settings(target_claude_home: &Path) -> Option<PathBuf> {
    resolve_source_claude_dir(target_claude_home).map(|d| d.join("settings.json"))
}

/// Write `bytes` atomically via sibling temp file + rename (with short Windows sharing retries).
pub(crate) fn atomic_write_file(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tmp");
    let tmp_path = target.with_file_name(format!(
        ".{file_name}.tmp.{}.{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp_path, bytes)?;

    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..5 {
        match std::fs::rename(&tmp_path, target) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
                }
            }
        }
    }

    // Fallback when rename-over-existing encounters a transient Windows sharing error:
    // clean up temp file after trying copy-in-place.
    if std::fs::copy(&tmp_path, target).is_ok() {
        let _ = std::fs::remove_file(&tmp_path);
        return Ok(());
    }
    let _ = std::fs::remove_file(&tmp_path);
    Err(ParleyError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "atomic write failed")
    })))
}

/// Normalize a workspace directory path into Claude's `.claude.json` `projects` key format:
/// forward slashes, no Windows verbatim `\\?\` prefix, no trailing slash (except root `C:/` or `/`).
pub fn claude_trust_project_key(workspace_dir: &Path) -> String {
    let mut posix = to_posix_string(&normalize_path(workspace_dir));
    while posix.len() > 1 && posix.ends_with('/') {
        // Keep drive root like `C:/` intact.
        if posix.len() == 3 && posix.as_bytes()[1] == b':' {
            break;
        }
        posix.pop();
    }
    posix
}

/// Atomically pre-trust `workspace_dir` inside `<claude_home>/.claude.json` by setting
/// `projects["<forward-slash-path>"].hasTrustDialogAccepted = true`.
///
/// Returns `Ok(true)` if the file was updated, `Ok(false)` if already trusted.
pub fn ensure_claude_folder_trusted(claude_home: &Path, workspace_dir: &Path) -> Result<bool> {
    let _guard = trust_file_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::fs::create_dir_all(claude_home)?;
    let cfg_path = claude_home.join(".claude.json");
    let key = claude_trust_project_key(workspace_dir);

    let mut root_map: Map<String, Value> = if cfg_path.is_file() {
        let raw = std::fs::read_to_string(&cfg_path)?;
        let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim();
        if clean.is_empty() {
            Map::new()
        } else {
            let val: Value = serde_json::from_str(clean).map_err(|e| {
                ParleyError::InvalidInput(format!(
                    "Refusing to overwrite invalid JSON in {}: {}",
                    cfg_path.display(),
                    e
                ))
            })?;
            val.as_object().cloned().ok_or_else(|| {
                ParleyError::InvalidInput(format!(
                    "Expected JSON object at root of {}",
                    cfg_path.display()
                ))
            })?
        }
    } else {
        Map::new()
    };

    let projects_val = root_map
        .entry("projects".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !projects_val.is_object() {
        *projects_val = Value::Object(Map::new());
    }
    let projects_map = projects_val.as_object_mut().expect("projects object");

    let proj_val = projects_map
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()));
    if !proj_val.is_object() {
        *proj_val = Value::Object(Map::new());
    }
    let proj_map = proj_val.as_object_mut().expect("project entry object");

    if proj_map
        .get("hasTrustDialogAccepted")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Ok(false);
    }

    proj_map.insert("hasTrustDialogAccepted".to_string(), Value::Bool(true));
    let serialized = serde_json::to_string_pretty(&Value::Object(root_map))?;
    atomic_write_file(&cfg_path, format!("{serialized}\n").as_bytes())?;
    Ok(true)
}

/// Sync ONLY the `env` block from `~/.claude/settings.json` (or `CLAUDE_CONFIG_DIR/settings.json`)
/// into isolated `claude-home`.
///
/// - Never copies `hooks` (prevents headless turns from firing desktop notification hooks).
/// - Never copies OAuth credentials or `.claude.json`.
pub fn sync_claude_env_block(
    claude_home: &Path,
    user_claude_settings: Option<&Path>,
) -> ClaudeEnvSyncReport {
    let src = user_claude_settings
        .map(PathBuf::from)
        .or_else(|| default_user_claude_settings(claude_home));
    let _ = std::fs::create_dir_all(claude_home);
    let dst = claude_home.join("settings.json");

    let src_env: Option<Map<String, Value>> = src
        .as_deref()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            serde_json::from_str::<Value>(clean).ok()
        })
        .and_then(|val| val.get("env").and_then(|v| v.as_object()).cloned());

    let mut dst_map: Map<String, Value> = if dst.is_file() {
        std::fs::read_to_string(&dst)
            .ok()
            .and_then(|raw| {
                let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
                serde_json::from_str::<Value>(clean).ok()
            })
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    } else {
        Map::new()
    };

    let mut changed = false;
    match &src_env {
        Some(env_obj) if !env_obj.is_empty() => {
            let new_val = Value::Object(env_obj.clone());
            if dst_map.get("env") != Some(&new_val) {
                dst_map.insert("env".to_string(), new_val);
                changed = true;
            }
        }
        _ => {
            if dst_map.remove("env").is_some() {
                changed = true;
            }
        }
    }

    if let Some(hooks) = dst_map.get("hooks") {
        let non_empty = hooks
            .as_object()
            .map(|m| !m.is_empty())
            .unwrap_or(true);
        if non_empty {
            dst_map.insert("hooks".to_string(), Value::Object(Map::new()));
            changed = true;
        }
    }

    if changed || !dst.is_file() {
        if let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(dst_map)) {
            let _ = atomic_write_file(&dst, format!("{serialized}\n").as_bytes());
        }
    }

    let mut synced_env_keys: Vec<String> = src_env
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    synced_env_keys.sort();

    ClaudeEnvSyncReport {
        synced_env_keys,
        settings_path: dst.to_string_lossy().to_string(),
        changed,
    }
}

/// Materialize a Parley-managed `--settings` JSON file for System Default Claude turns
/// (paired with `--setting-sources ""`).
///
/// Copies ONLY safe runtime keys (`env`, `model`, `modelSettings`, `apiKeyHelper`,
/// `awsAuthRefresh`, `awsCredentialExport`, `forceLoginMethod`, `forceLoginOrgUUID`) from the
/// user's `~/.claude/settings.json` (or `CLAUDE_CONFIG_DIR/settings.json`), strictly excluding
/// user `hooks`, `enabledPlugins`, and MCP servers so headless Parley turns never trigger
/// desktop notification hooks. When `readonly_guard_cmd` is provided, attaches Parley's own
/// cache-stable `PreToolUse` read-only guard hook.
pub fn write_claude_runtime_settings(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    readonly_guard_cmd: Option<&str>,
) -> Result<ClaudeEnvSyncReport> {
    write_claude_runtime_settings_with_hook(
        dest_path,
        target_claude_home,
        user_claude_settings,
        readonly_guard_cmd
            .map(|cmd| ("Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell", cmd)),
    )
}

/// Generalized variant of [`write_claude_runtime_settings`] allowing an arbitrary
/// `PreToolUse` `(matcher, command)` pair (e.g. `Bash|PowerShell` for `SafeWrite` mode).
pub fn write_claude_runtime_settings_with_hook(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    pre_tool_use_hook: Option<(&str, &str)>,
) -> Result<ClaudeEnvSyncReport> {
    write_claude_runtime_settings_with_options(
        dest_path,
        target_claude_home,
        user_claude_settings,
        pre_tool_use_hook,
        false,
    )
}

/// Full variant of [`write_claude_runtime_settings_with_hook`] that optionally preserves the user's
/// `enabledPlugins`, `skillOverrides`, and `autoMode` keys (while still stripping user `hooks` so
/// headless Parley turns never fire desktop notification hooks and repo hooks stay blocked).
pub fn write_claude_runtime_settings_with_options(
    dest_path: &Path,
    target_claude_home: &Path,
    user_claude_settings: Option<&Path>,
    pre_tool_use_hook: Option<(&str, &str)>,
    include_user_plugins_and_skills: bool,
) -> Result<ClaudeEnvSyncReport> {
    let src = user_claude_settings
        .map(PathBuf::from)
        .or_else(|| default_user_claude_settings(target_claude_home));

    let src_obj: Option<Map<String, Value>> = src
        .as_deref()
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            serde_json::from_str::<Value>(clean).ok()
        })
        .and_then(|val| val.as_object().cloned());

    let mut out_map = Map::new();
    let mut synced_env_keys: Vec<String> = Vec::new();

    if let Some(obj) = src_obj {
        if let Some(env_obj) = obj.get("env").and_then(Value::as_object) {
            if !env_obj.is_empty() {
                synced_env_keys = env_obj.keys().cloned().collect();
                synced_env_keys.sort();
                out_map.insert("env".to_string(), Value::Object(env_obj.clone()));
            }
        }
        for key in [
            "model",
            "modelSettings",
            "availableModels",
            "effortLevel",
            "apiKeyHelper",
            "awsAuthRefresh",
            "awsCredentialExport",
            "forceLoginMethod",
            "forceLoginOrgUUID",
        ] {
            if let Some(v) = obj.get(key) {
                if !v.is_null() {
                    out_map.insert(key.to_string(), v.clone());
                }
            }
        }
        if include_user_plugins_and_skills {
            for key in ["enabledPlugins", "skillOverrides", "autoMode"] {
                if let Some(v) = obj.get(key) {
                    if !v.is_null() {
                        out_map.insert(key.to_string(), v.clone());
                    }
                }
            }
        }
    }

    if let Some((matcher, guard_cmd)) = pre_tool_use_hook {
        out_map.insert(
            "hooks".to_string(),
            json!({
                "PreToolUse": [
                    {
                        "matcher": matcher,
                        "hooks": [
                            {
                                "type": "command",
                                "command": guard_cmd,
                                "timeout": 10
                            }
                        ]
                    }
                ]
            }),
        );
    } else {
        out_map.insert("hooks".to_string(), Value::Object(Map::new()));
    }

    let serialized = format!("{}\n", serde_json::to_string_pretty(&Value::Object(out_map))?);
    let needs_write = match std::fs::read_to_string(dest_path) {
        Ok(existing) => existing != serialized,
        Err(_) => true,
    };
    if needs_write {
        atomic_write_file(dest_path, serialized.as_bytes())?;
    }

    Ok(ClaudeEnvSyncReport {
        synced_env_keys,
        settings_path: dest_path.to_string_lossy().to_string(),
        changed: needs_write,
    })
}

fn is_truthy_flag(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn is_non_empty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
}

fn env_map_has_claude_auth(env: &Map<String, Value>) -> bool {
    for (k, v) in env {
        let Some(s) = v.as_str() else { continue };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("ANTHROPIC_API_KEY")
            || k.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN")
            || k.eq_ignore_ascii_case("AWS_BEARER_TOKEN_BEDROCK")
        {
            return true;
        }
        if (k.eq_ignore_ascii_case("CLAUDE_CODE_USE_BEDROCK")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_VERTEX")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_FOUNDRY"))
            && is_truthy_flag(trimmed)
        {
            return true;
        }
    }
    false
}

/// Returns `true` if the current process environment already supplies Anthropic / cloud provider auth.
pub fn has_claude_env_auth() -> bool {
    for (k, v) in std::env::vars() {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("ANTHROPIC_API_KEY")
            || k.eq_ignore_ascii_case("ANTHROPIC_AUTH_TOKEN")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_OAUTH_TOKEN")
            || k.eq_ignore_ascii_case("AWS_BEARER_TOKEN_BEDROCK")
        {
            return true;
        }
        if (k.eq_ignore_ascii_case("CLAUDE_CODE_USE_BEDROCK")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_VERTEX")
            || k.eq_ignore_ascii_case("CLAUDE_CODE_USE_FOUNDRY"))
            && is_truthy_flag(trimmed)
        {
            return true;
        }
    }
    false
}

fn credentials_file_has_auth(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return false;
    };
    if let Some(oauth) = val.get("claudeAiOauth").and_then(Value::as_object) {
        if is_non_empty_str(oauth.get("accessToken")) || is_non_empty_str(oauth.get("refreshToken"))
        {
            return true;
        }
    }
    is_non_empty_str(val.get("apiKey"))
        || is_non_empty_str(val.get("accessToken"))
        || is_non_empty_str(val.get("oauthToken"))
}

fn claude_global_json_has_auth(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return false;
    };
    if let Some(acct) = val.get("oauthAccount").and_then(Value::as_object) {
        if is_non_empty_str(acct.get("accountUuid"))
            || is_non_empty_str(acct.get("emailAddress"))
            || is_non_empty_str(acct.get("organizationUuid"))
        {
            return true;
        }
    }
    is_non_empty_str(val.get("primaryApiKey"))
}

/// Strict fallback check whether `claude_dir` holds real Claude Code login credentials,
/// account metadata, or API/cloud provider configuration.
///
/// Unlike a naive file-existence check, a bare `.claude.json` created solely for folder trust
/// (`{"projects": {...}}`) returns `false` so Parley never reports a false-positive login.
pub fn is_claude_dir_authenticated(claude_dir: &Path, is_isolated: bool) -> bool {
    if !claude_dir.is_dir() {
        return false;
    }
    if credentials_file_has_auth(&claude_dir.join(".credentials.json")) {
        return true;
    }
    if claude_global_json_has_auth(&claude_dir.join(".claude.json")) {
        return true;
    }
    if !is_isolated {
        if let Some(home) = dirs::home_dir() {
            if claude_global_json_has_auth(&home.join(".claude.json")) {
                return true;
            }
        }
    }
    let settings = claude_dir.join("settings.json");
    if settings.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&settings) {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            if let Ok(val) = serde_json::from_str::<Value>(clean) {
                if is_non_empty_str(val.get("apiKeyHelper")) {
                    return true;
                }
                if let Some(env) = val.get("env").and_then(Value::as_object) {
                    if env_map_has_claude_auth(env) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Sanitized, non-secret model and effort preferences read from Claude Code's `settings.json`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ClaudeUserSettingsMeta {
    pub configured_model: String,
    pub effort_level: String,
    pub available_models: Vec<String>,
    pub model_effort_levels: BTreeMap<String, String>,
}

impl ClaudeUserSettingsMeta {
    /// Resolve the effective configured effort level, preferring top-level `effortLevel`
    /// and falling back to `modelSettings.<model>.effortLevel`.
    pub fn effective_effort(&self, resolved_model_id: Option<&str>) -> String {
        if !self.effort_level.is_empty() {
            return self.effort_level.clone();
        }
        if let Some(rid) = resolved_model_id.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((_, eff)) = self
                .model_effort_levels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(rid))
            {
                return eff.clone();
            }
        }
        let cfg_model = self.configured_model.trim();
        if !cfg_model.is_empty() {
            if let Some((_, eff)) = self
                .model_effort_levels
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(cfg_model))
            {
                return eff.clone();
            }
            let alias = cfg_model.to_ascii_lowercase();
            let prefix = format!("claude-{alias}-");
            if let Some((_, eff)) = self
                .model_effort_levels
                .iter()
                .rev()
                .find(|(k, _)| k.to_ascii_lowercase().starts_with(&prefix))
            {
                return eff.clone();
            }
        }
        String::new()
    }
}

/// Read ONLY sanitized non-secret model/effort settings (`model`, `effortLevel`,
/// `availableModels`, `modelSettings.<id>.effortLevel`) from a Claude `settings.json` file.
/// Never reads `env`, tokens, credentials, or hooks.
pub fn inspect_claude_user_settings(settings_path: Option<&Path>) -> ClaudeUserSettingsMeta {
    let Some(path) = settings_path else {
        return ClaudeUserSettingsMeta::default();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ClaudeUserSettingsMeta::default();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return ClaudeUserSettingsMeta::default();
    };
    let Some(obj) = val.as_object() else {
        return ClaudeUserSettingsMeta::default();
    };

    let configured_model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let effort_level = obj
        .get("effortLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let mut available_models = Vec::new();
    if let Some(arr) = obj.get("availableModels").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if !available_models
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(s))
                {
                    available_models.push(s.to_string());
                }
            }
        }
    }

    let mut model_effort_levels = BTreeMap::new();
    if let Some(ms) = obj.get("modelSettings").and_then(Value::as_object) {
        for (model_id, entry) in ms {
            if let Some(eff) = entry
                .as_object()
                .and_then(|e| e.get("effortLevel"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                model_effort_levels.insert(model_id.trim().to_string(), eff.to_string());
            }
        }
    }

    ClaudeUserSettingsMeta {
        configured_model,
        effort_level,
        available_models,
        model_effort_levels,
    }
}

/// Best-effort check whether isolated `claude-home` has real login credentials or relay env config.
pub fn is_claude_home_initialized(claude_home: &Path) -> bool {
    is_claude_dir_authenticated(claude_home, true)
}
