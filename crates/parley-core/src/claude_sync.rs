//! Claude Code isolated `CLAUDE_CONFIG_DIR` env-block sync (strictly excluding hooks).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::models::ClaudeEnvSyncReport;

fn default_user_claude_settings() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join("settings.json"))
}

/// Sync ONLY the `env` block from `~/.claude/settings.json` into isolated `claude-home`.
///
/// - Never copies `hooks` (prevents headless turns from firing MicaBar notifications).
/// - Never copies OAuth credentials or `.claude.json`.
pub fn sync_claude_env_block(
    claude_home: &Path,
    user_claude_settings: Option<&Path>,
) -> ClaudeEnvSyncReport {
    let src = user_claude_settings
        .map(PathBuf::from)
        .or_else(default_user_claude_settings);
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
            let _ = std::fs::write(&dst, format!("{serialized}\n"));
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
