//! Universal Codex Shadow Home preparation (`<PARLEY_HOME>/codex-home`).
//!
//! Keeps Codex session history (`sessions/`, `archived_sessions/`, `sqlite/`,
//! `history.jsonl`, `session_index.jsonl`, `*.sqlite*`) strictly isolated inside
//! `<PARLEY_HOME>/codex-home` while safely syncing user auth & configuration
//! (`auth.json`, `config.toml`, `instructions.md`, `skills/`) from the dynamically
//! discovered source Codex home (`CODEX_HOME` or `~/.codex`).
//!
//! - Zero hardcoded personal paths.
//! - Never logs file contents or credentials.
//! - Uses safe atomic copy/update (skipping symlinks/reparse points) so deleting
//!   or resetting Parley's shadow home can never delete user originals.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::claude_sync::atomic_write_file;
use crate::config::normalize_path;

const MAX_SKILLS_SYNC_DEPTH: usize = 16;

fn codex_sync_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexShadowSyncReport {
    pub isolated: bool,
    pub source_home: Option<String>,
    pub target_home: String,
    /// Relative names of synced config/auth items (never includes file contents).
    pub synced_items: Vec<String>,
    pub changed: bool,
    pub fallback_reason: String,
}

/// Dynamically locate the user's source Codex home:
/// 1. `CODEX_HOME` environment variable (case-insensitive on Windows), provided it is
///    non-empty and resolves to a different directory than `parley_codex_home`.
/// 2. `dirs::home_dir()/.codex` (provided it differs from `parley_codex_home`).
pub fn resolve_source_codex_home(parley_codex_home: &Path) -> Option<PathBuf> {
    let norm_target = normalize_path(parley_codex_home);
    for (k, v) in std::env::vars() {
        if k.eq_ignore_ascii_case("CODEX_HOME") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                let candidate = PathBuf::from(trimmed);
                if normalize_path(&candidate) != norm_target {
                    return Some(candidate);
                }
            }
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".codex"))
        .filter(|p| normalize_path(p) != norm_target)
}

fn is_symlink_or_reparse_point(path: &Path) -> bool {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncOutcome {
    Skipped,
    Unchanged,
    Updated,
}

/// Copy a single regular file from `src` to `dst` if missing or different.
/// When `prefer_newer_dst` is true (e.g. `auth.json`), avoids overwriting a strictly
/// newer shadow copy so in-flight token refreshes inside the shadow home aren't clobbered.
fn sync_regular_file(
    src: &Path,
    dst: &Path,
    prefer_newer_dst: bool,
) -> std::io::Result<SyncOutcome> {
    if !src.is_file() || is_symlink_or_reparse_point(src) {
        return Ok(SyncOutcome::Skipped);
    }
    if is_symlink_or_reparse_point(dst) {
        return Ok(SyncOutcome::Skipped);
    }
    let src_bytes = std::fs::read(src)?;
    if dst.is_file() {
        if let Ok(dst_bytes) = std::fs::read(dst) {
            if dst_bytes == src_bytes {
                return Ok(SyncOutcome::Unchanged);
            }
        }
        if prefer_newer_dst {
            if let (Ok(sm), Ok(dm)) = (std::fs::metadata(src), std::fs::metadata(dst)) {
                if let (Ok(st), Ok(dt)) = (sm.modified(), dm.modified()) {
                    if dt > st {
                        return Ok(SyncOutcome::Unchanged);
                    }
                }
            }
        }
    }
    atomic_write_file(dst, &src_bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    Ok(SyncOutcome::Updated)
}

/// Safely mirror regular files under `src_dir` into `dst_dir` without following symlinks
/// or touching anything outside `dst_dir`.
fn sync_dir_safe(src_dir: &Path, dst_dir: &Path, depth: usize) -> std::io::Result<SyncOutcome> {
    if depth > MAX_SKILLS_SYNC_DEPTH || !src_dir.is_dir() || is_symlink_or_reparse_point(src_dir) {
        return Ok(SyncOutcome::Skipped);
    }
    if is_symlink_or_reparse_point(dst_dir) {
        return Ok(SyncOutcome::Skipped);
    }
    let mut changed = false;
    if !dst_dir.exists() {
        std::fs::create_dir_all(dst_dir)?;
        changed = true;
    }

    let mut expected_names: BTreeSet<std::ffi::OsString> = BTreeSet::new();
    for entry in std::fs::read_dir(src_dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let src_child = entry.path();
        if is_symlink_or_reparse_point(&src_child) {
            continue;
        }
        let dst_child = dst_dir.join(&name);
        if src_child.is_dir() {
            expected_names.insert(name);
            if sync_dir_safe(&src_child, &dst_child, depth + 1)? == SyncOutcome::Updated {
                changed = true;
            }
        } else if src_child.is_file() {
            expected_names.insert(name);
            if sync_regular_file(&src_child, &dst_child, false)? == SyncOutcome::Updated {
                changed = true;
            }
        }
    }

    // Prune stale entries strictly inside the shadow copy (never following symlinks).
    if let Ok(entries) = std::fs::read_dir(dst_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if expected_names.contains(&name) {
                continue;
            }
            let p = entry.path();
            if is_symlink_or_reparse_point(&p) {
                continue;
            }
            if p.is_dir() {
                if remove_dir_no_symlinks(&p).is_ok() {
                    changed = true;
                }
            } else if std::fs::remove_file(&p).is_ok() {
                changed = true;
            }
        }
    }

    Ok(if changed {
        SyncOutcome::Updated
    } else {
        SyncOutcome::Unchanged
    })
}

fn remove_dir_no_symlinks(dir: &Path) -> std::io::Result<()> {
    if is_symlink_or_reparse_point(dir) {
        return Ok(());
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if is_symlink_or_reparse_point(&p) {
                continue;
            }
            if p.is_dir() {
                remove_dir_no_symlinks(&p)?;
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    std::fs::remove_dir(dir)
}

/// Parse `config.toml` for relative auxiliary file paths (`model_catalog_json`,
/// `model_instructions_file`, `experimental_instructions_file`, both top-level and inside
/// `[profiles.*]`) so custom setups (e.g. `cc-switch-model-catalog.json`) work inside the
/// isolated Codex Shadow Home without `os error 2`.
///
/// Strictly rejects absolute paths, drive prefixes, and `..` traversal components.
pub fn extract_codex_config_relative_files(config_toml_path: &Path) -> Vec<PathBuf> {
    let Ok(raw) = std::fs::read_to_string(config_toml_path) else {
        return Vec::new();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = toml::from_str::<toml::Value>(clean) else {
        return Vec::new();
    };
    let Some(tbl) = val.as_table() else {
        return Vec::new();
    };

    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let collect_from_table = |t: &toml::map::Map<String, toml::Value>, out: &mut BTreeSet<PathBuf>| {
        for key in [
            "model_catalog_json",
            "model_instructions_file",
            "experimental_instructions_file",
        ] {
            let Some(raw_path) = t.get(key).and_then(toml::Value::as_str) else {
                continue;
            };
            let trimmed = raw_path.trim();
            if trimmed.is_empty() {
                continue;
            }
            let p = Path::new(trimmed);
            if p.is_absolute() {
                continue;
            }
            let mut safe = true;
            let mut normalized = PathBuf::new();
            for comp in p.components() {
                match comp {
                    std::path::Component::Normal(seg) => normalized.push(seg),
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_) => {
                        safe = false;
                        break;
                    }
                }
            }
            if safe && !normalized.as_os_str().is_empty() {
                out.insert(normalized);
            }
        }
    };

    collect_from_table(tbl, &mut seen);
    if let Some(profiles) = tbl.get("profiles").and_then(toml::Value::as_table) {
        for prof in profiles.values() {
            if let Some(ptbl) = prof.as_table() {
                collect_from_table(ptbl, &mut seen);
            }
        }
    }

    seen.into_iter().collect()
}

/// Prepare `<PARLEY_HOME>/codex-home` as an isolated Codex Shadow Home.
///
/// - When `isolate == false` or no source Codex home exists, returns `isolated: false`
///   so the caller gracefully falls back to Codex's default home.
/// - Syncs ONLY `auth.json`, `config.toml`, `instructions.md`, `AGENTS.md`, `.env`,
///   relative config-referenced catalog/instruction files (e.g. `model_catalog_json`),
///   and `skills/`.
/// - Never syncs `sessions/`, `archived_sessions/`, `sqlite/`, `history.jsonl`,
///   `session_index.jsonl`, `hooks.json`, or `*.sqlite*`.
pub fn prepare_codex_shadow_home(
    parley_codex_home: &Path,
    source_override: Option<&Path>,
    isolate: bool,
) -> CodexShadowSyncReport {
    let target_str = parley_codex_home.to_string_lossy().to_string();
    if !isolate {
        return CodexShadowSyncReport {
            isolated: false,
            source_home: source_override
                .map(|p| p.to_string_lossy().to_string())
                .or_else(|| {
                    resolve_source_codex_home(parley_codex_home)
                        .map(|p| p.to_string_lossy().to_string())
                }),
            target_home: target_str,
            synced_items: Vec::new(),
            changed: false,
            fallback_reason: "isolate_codex_home is disabled".to_string(),
        };
    }

    let source = source_override
        .map(PathBuf::from)
        .or_else(|| resolve_source_codex_home(parley_codex_home));
    let Some(src_dir) = source else {
        return CodexShadowSyncReport {
            isolated: false,
            source_home: None,
            target_home: target_str,
            synced_items: Vec::new(),
            changed: false,
            fallback_reason: "source Codex home could not be resolved".to_string(),
        };
    };

    if !src_dir.is_dir() {
        return CodexShadowSyncReport {
            isolated: false,
            source_home: Some(src_dir.to_string_lossy().to_string()),
            target_home: target_str,
            synced_items: Vec::new(),
            changed: false,
            fallback_reason: "source Codex home directory does not exist".to_string(),
        };
    }

    if normalize_path(&src_dir) == normalize_path(parley_codex_home) {
        return CodexShadowSyncReport {
            isolated: false,
            source_home: Some(src_dir.to_string_lossy().to_string()),
            target_home: target_str,
            synced_items: Vec::new(),
            changed: false,
            fallback_reason: "source and shadow Codex home point to the same directory".to_string(),
        };
    }

    let _guard = codex_sync_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if let Err(e) = std::fs::create_dir_all(parley_codex_home) {
        return CodexShadowSyncReport {
            isolated: false,
            source_home: Some(src_dir.to_string_lossy().to_string()),
            target_home: target_str,
            synced_items: Vec::new(),
            changed: false,
            fallback_reason: format!("failed to create shadow Codex home: {e}"),
        };
    }

    // Ensure session/state directories exist strictly locally inside shadow home.
    for local_dir in ["sessions", "archived_sessions", "sqlite"] {
        let _ = std::fs::create_dir_all(parley_codex_home.join(local_dir));
    }

    let mut synced_items = Vec::new();
    let mut changed = false;

    for (fname, prefer_newer_dst, prune_if_absent) in [
        ("auth.json", true, false),
        ("config.toml", false, false),
        ("instructions.md", false, true),
        ("AGENTS.md", false, true),
        (".env", false, true),
    ] {
        let src_file = src_dir.join(fname);
        let dst_file = parley_codex_home.join(fname);
        if src_file.is_file() {
            match sync_regular_file(&src_file, &dst_file, prefer_newer_dst) {
                Ok(SyncOutcome::Updated) => {
                    synced_items.push(fname.to_string());
                    changed = true;
                }
                Ok(SyncOutcome::Unchanged) => {
                    synced_items.push(fname.to_string());
                }
                Ok(SyncOutcome::Skipped) | Err(_) => {}
            }
        } else if prune_if_absent
            && dst_file.is_file()
            && !is_symlink_or_reparse_point(&dst_file)
        {
            if std::fs::remove_file(&dst_file).is_ok() {
                changed = true;
            }
        }
    }

    // Sync any safe relative files referenced by `config.toml` (e.g. `model_catalog_json = "cc-switch-model-catalog.json"`).
    let src_config_toml = src_dir.join("config.toml");
    let norm_src_root = normalize_path(&src_dir);
    let norm_dst_root = normalize_path(parley_codex_home);
    for rel_path in extract_codex_config_relative_files(&src_config_toml) {
        let src_aux = src_dir.join(&rel_path);
        if !src_aux.is_file() || is_symlink_or_reparse_point(&src_aux) {
            continue;
        }
        if !normalize_path(&src_aux).starts_with(&norm_src_root) {
            continue;
        }
        let dst_aux = parley_codex_home.join(&rel_path);
        if let Some(parent) = dst_aux.parent() {
            if parent != parley_codex_home {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        if !normalize_path(dst_aux.parent().unwrap_or(parley_codex_home)).starts_with(&norm_dst_root)
        {
            continue;
        }
        let label = rel_path.to_string_lossy().replace('\\', "/");
        match sync_regular_file(&src_aux, &dst_aux, false) {
            Ok(SyncOutcome::Updated) => {
                if !synced_items.contains(&label) {
                    synced_items.push(label);
                }
                changed = true;
            }
            Ok(SyncOutcome::Unchanged) => {
                if !synced_items.contains(&label) {
                    synced_items.push(label);
                }
            }
            Ok(SyncOutcome::Skipped) | Err(_) => {}
        }
    }

    let src_skills = src_dir.join("skills");
    let dst_skills = parley_codex_home.join("skills");
    if src_skills.is_dir() {
        match sync_dir_safe(&src_skills, &dst_skills, 0) {
            Ok(SyncOutcome::Updated) => {
                synced_items.push("skills/".to_string());
                changed = true;
            }
            Ok(SyncOutcome::Unchanged) => {
                synced_items.push("skills/".to_string());
            }
            Ok(SyncOutcome::Skipped) | Err(_) => {}
        }
    }

    CodexShadowSyncReport {
        isolated: true,
        source_home: Some(src_dir.to_string_lossy().to_string()),
        target_home: target_str,
        synced_items,
        changed,
        fallback_reason: String::new(),
    }
}
