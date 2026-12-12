//! Claude Code isolated `CLAUDE_CONFIG_DIR` env-block sync (strictly excluding hooks)
//! and atomic worktree folder pre-trust helper.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value};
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

/// Best-effort check whether isolated `claude-home` has login/credentials or relay env config.
pub fn is_claude_home_initialized(claude_home: &Path) -> bool {
    if !claude_home.is_dir() {
        return false;
    }
    for candidate in [".credentials.json", ".claude.json"] {
        if claude_home.join(candidate).is_file() {
            return true;
        }
    }
    let settings = claude_home.join("settings.json");
    if settings.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&settings) {
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            if let Ok(val) = serde_json::from_str::<Value>(clean) {
                if let Some(env) = val.get("env").and_then(|v| v.as_object()) {
                    if env.contains_key("ANTHROPIC_API_KEY")
                        || env.contains_key("ANTHROPIC_AUTH_TOKEN")
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}
