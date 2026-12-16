//! Universal Codex Shadow Home preparation (`<PARLEY_HOME>/codex-home`).
//!
//! Keeps Codex session history (`sessions/`, `archived_sessions/`, `sqlite/`,
//! `history.jsonl`, `session_index.jsonl`, `*.sqlite*`) strictly isolated inside
//! `<PARLEY_HOME>/codex-home` while safely syncing user auth & configuration
//! (`auth.json`, `config.toml`, `instructions.md`, `skills/`, `prompts/`) from the
//! dynamically discovered source Codex home (`CODEX_HOME` or `~/.codex`).
//!
//! - Zero hardcoded personal paths.
//! - Never logs file contents or credentials.
//! - Uses safe atomic copy/update into regular files (dereferencing user-owned junctions/symlinks
//!   inside `skills/` and `prompts/` with cycle + depth + byte-budget guards, while strictly
//!   refusing to write or delete through symlink destinations) so deleting or resetting Parley's
//!   shadow home can never delete user originals.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::claude_sync::atomic_write_file;
use crate::config::normalize_path;

const MAX_SKILLS_SYNC_DEPTH: usize = 16;
const MAX_SKILLS_SYNC_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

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

fn canon_dir_key(path: &Path) -> String {
    let s = normalize_path(path).to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

/// Copy a single file from `src` (following source symlinks/junctions) into regular file `dst`
/// inside the shadow home, honoring `remaining_bytes` and strictly refusing symlink destinations.
fn sync_file_deref_src(
    src: &Path,
    dst: &Path,
    remaining_bytes: &mut u64,
) -> std::io::Result<SyncOutcome> {
    let Ok(meta) = std::fs::metadata(src) else {
        return Ok(SyncOutcome::Skipped);
    };
    if !meta.is_file() {
        return Ok(SyncOutcome::Skipped);
    }
    if is_symlink_or_reparse_point(dst) {
        return Ok(SyncOutcome::Skipped);
    }
    let file_len = meta.len();
    if file_len > *remaining_bytes {
        return Ok(SyncOutcome::Skipped);
    }
    *remaining_bytes -= file_len;

    let src_bytes = std::fs::read(src)?;
    if dst.is_dir() && !is_symlink_or_reparse_point(dst) {
        let _ = remove_dir_no_symlinks(dst);
    } else if dst.is_file() {
        if let Ok(dst_bytes) = std::fs::read(dst) {
            if dst_bytes == src_bytes {
                return Ok(SyncOutcome::Unchanged);
            }
        }
    }
    atomic_write_file(dst, &src_bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    Ok(SyncOutcome::Updated)
}

/// Safely mirror files under `src_dir` into regular copied files in `dst_dir`.
///
/// Follows user-owned junctions/symlinks on the source side (e.g. junction-installed skills)
/// with canonical ancestor cycle detection, bounded recursion depth, `.git` exclusion, and a
/// total byte cap, while strictly refusing to write or delete through symlinks on the destination.
fn sync_dir_deref_safe(
    src_dir: &Path,
    dst_dir: &Path,
    depth: usize,
    active_ancestors: &mut HashSet<String>,
    remaining_bytes: &mut u64,
) -> std::io::Result<SyncOutcome> {
    if depth > MAX_SKILLS_SYNC_DEPTH {
        return Ok(SyncOutcome::Skipped);
    }
    let Ok(src_meta) = std::fs::metadata(src_dir) else {
        return Ok(SyncOutcome::Skipped);
    };
    if !src_meta.is_dir() || is_symlink_or_reparse_point(dst_dir) {
        return Ok(SyncOutcome::Skipped);
    }

    let src_key = canon_dir_key(src_dir);
    if !active_ancestors.insert(src_key.clone()) {
        // Junction/symlink cycle detected; terminate cleanly.
        return Ok(SyncOutcome::Skipped);
    }
    let result = sync_dir_deref_safe_inner(
        src_dir,
        dst_dir,
        depth,
        active_ancestors,
        remaining_bytes,
    );
    active_ancestors.remove(&src_key);
    result
}

#[cfg(windows)]
fn expected_entry_key(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy().to_ascii_lowercase()
}

#[cfg(not(windows))]
fn expected_entry_key(name: &std::ffi::OsStr) -> std::ffi::OsString {
    name.to_os_string()
}

fn sync_dir_deref_safe_inner(
    src_dir: &Path,
    dst_dir: &Path,
    depth: usize,
    active_ancestors: &mut HashSet<String>,
    remaining_bytes: &mut u64,
) -> std::io::Result<SyncOutcome> {
    let mut changed = false;
    if dst_dir.is_file() && !is_symlink_or_reparse_point(dst_dir) {
        std::fs::remove_file(dst_dir)?;
        changed = true;
    }
    if !dst_dir.exists() {
        std::fs::create_dir_all(dst_dir)?;
        changed = true;
    }

    let mut entries: Vec<(std::ffi::OsString, PathBuf)> = std::fs::read_dir(src_dir)?
        .flatten()
        .map(|e| (e.file_name(), e.path()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut expected_names = BTreeSet::new();
    for (name, src_child) in entries {
        if name.to_str().is_some_and(|n| n.eq_ignore_ascii_case(".git")) {
            continue;
        }
        let Ok(target_meta) = std::fs::metadata(&src_child) else {
            // Broken symlink or unreadable entry: skip safely.
            continue;
        };
        let dst_child = dst_dir.join(&name);
        if target_meta.is_dir() {
            match sync_dir_deref_safe(
                &src_child,
                &dst_child,
                depth + 1,
                active_ancestors,
                remaining_bytes,
            )? {
                SyncOutcome::Updated => {
                    expected_names.insert(expected_entry_key(&name));
                    changed = true;
                }
                SyncOutcome::Unchanged => {
                    expected_names.insert(expected_entry_key(&name));
                }
                SyncOutcome::Skipped => {}
            }
        } else if target_meta.is_file() {
            match sync_file_deref_src(&src_child, &dst_child, remaining_bytes)? {
                SyncOutcome::Updated => {
                    expected_names.insert(expected_entry_key(&name));
                    changed = true;
                }
                SyncOutcome::Unchanged => {
                    expected_names.insert(expected_entry_key(&name));
                }
                SyncOutcome::Skipped => {}
            }
        }
    }

    // Prune stale entries strictly inside the shadow copy (never following symlinks).
    if let Ok(dst_entries) = std::fs::read_dir(dst_dir) {
        for entry in dst_entries.flatten() {
            let name = entry.file_name();
            if expected_names.contains(&expected_entry_key(&name)) {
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
///   `skills/` (dereferencing user-owned junctions/symlinks into regular shadow copies),
///   and optional `prompts/`.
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

    let mut remaining_bytes = MAX_SKILLS_SYNC_TOTAL_BYTES;
    for (dir_name, label) in [("skills", "skills/"), ("prompts", "prompts/")] {
        let src_sub = src_dir.join(dir_name);
        let dst_sub = parley_codex_home.join(dir_name);
        if src_sub.is_dir() {
            let mut active_ancestors = HashSet::new();
            match sync_dir_deref_safe(
                &src_sub,
                &dst_sub,
                0,
                &mut active_ancestors,
                &mut remaining_bytes,
            ) {
                Ok(SyncOutcome::Updated) => {
                    synced_items.push(label.to_string());
                    changed = true;
                }
                Ok(SyncOutcome::Unchanged) => {
                    synced_items.push(label.to_string());
                }
                Ok(SyncOutcome::Skipped) | Err(_) => {}
            }
        } else if dst_sub.exists() && !is_symlink_or_reparse_point(&dst_sub) {
            if remove_dir_no_symlinks(&dst_sub).is_ok() {
                changed = true;
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn make_dir_link(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args([
                    "/c",
                    "mklink",
                    "/J",
                    &link.to_string_lossy(),
                    &target.to_string_lossy(),
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn sync_mirrors_skills_and_prompts_idempotently_and_prunes_removed() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src-codex");
        let shadow = tmp.path().join("shadow-codex");

        write_file(&src.join("skills/alpha/SKILL.md"), b"# alpha\n");
        write_file(&src.join("prompts/review.md"), b"Review carefully\n");

        let r1 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(r1.isolated);
        assert!(r1.changed);
        assert!(r1.synced_items.iter().any(|i| i == "skills/"));
        assert!(r1.synced_items.iter().any(|i| i == "prompts/"));
        assert_eq!(
            std::fs::read_to_string(shadow.join("skills/alpha/SKILL.md")).unwrap(),
            "# alpha\n"
        );
        assert_eq!(
            std::fs::read_to_string(shadow.join("prompts/review.md")).unwrap(),
            "Review carefully\n"
        );

        // Second sync with unchanged source is a no-op.
        let r2 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(r2.isolated);
        assert!(!r2.changed);

        // Removing `prompts/` in source prunes `shadow/prompts/`.
        std::fs::remove_dir_all(src.join("prompts")).unwrap();
        let r3 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(r3.changed);
        assert!(!shadow.join("prompts").exists());
        assert!(!r3.synced_items.iter().any(|i| i == "prompts/"));
    }

    #[test]
    fn sync_dereferences_skill_junctions_into_regular_copies_and_preserves_target_on_delete() {
        let tmp = TempDir::new().unwrap();
        let external_repo = tmp.path().join("external-skill-repo");
        write_file(&external_repo.join("SKILL.md"), b"# junctioned skill\n");
        write_file(&external_repo.join("references/guide.md"), b"guide\n");
        write_file(&external_repo.join(".git/HEAD"), b"ref: refs/heads/main\n");

        let src = tmp.path().join("src-codex");
        std::fs::create_dir_all(src.join("skills")).unwrap();
        let junction = src.join("skills").join("linked-skill");
        if !make_dir_link(&junction, &external_repo) {
            return;
        }

        let shadow = tmp.path().join("shadow-codex");
        let r1 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(r1.isolated);
        assert!(r1.changed);

        let copied_dir = shadow.join("skills").join("linked-skill");
        assert!(copied_dir.is_dir());
        // Must be a real directory copy, NEVER a junction/symlink inside shadow home!
        assert!(!is_symlink_or_reparse_point(&copied_dir));
        assert_eq!(
            std::fs::read_to_string(copied_dir.join("SKILL.md")).unwrap(),
            "# junctioned skill\n"
        );
        assert_eq!(
            std::fs::read_to_string(copied_dir.join("references/guide.md")).unwrap(),
            "guide\n"
        );
        // `.git` metadata inside linked skill repo must be skipped.
        assert!(!copied_dir.join(".git").exists());

        // Second sync is unchanged.
        let r2 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(!r2.changed);

        // Removing the shadow copy leaves the original external target untouched.
        remove_dir_no_symlinks(&shadow.join("skills")).unwrap();
        assert!(external_repo.join("SKILL.md").is_file());
        assert!(external_repo.join("references/guide.md").is_file());
    }

    #[test]
    fn sync_guards_directory_cycles_and_enforces_byte_budget() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src-skills");
        let dst = tmp.path().join("dst-skills");
        let sub = src.join("cyclic");
        write_file(&sub.join("SKILL.md"), b"hello");

        let loop_link = sub.join("loop-back");
        if make_dir_link(&loop_link, &src) {
            let mut ancestors = HashSet::new();
            let mut budget = MAX_SKILLS_SYNC_TOTAL_BYTES;
            let outcome =
                sync_dir_deref_safe(&src, &dst, 0, &mut ancestors, &mut budget).unwrap();
            assert_eq!(outcome, SyncOutcome::Updated);
            assert!(dst.join("cyclic/SKILL.md").is_file());
            assert!(!dst.join("cyclic/loop-back").exists());
        }

        // Byte budget cap prevents copying files exceeding remaining budget.
        let src2 = tmp.path().join("budget-src");
        let dst2 = tmp.path().join("budget-dst");
        write_file(&src2.join("a-small.txt"), &[b'a'; 10]);
        write_file(&src2.join("b-large.txt"), &[b'b'; 100]);
        let mut ancestors = HashSet::new();
        let mut tiny_budget = 32u64;
        sync_dir_deref_safe(&src2, &dst2, 0, &mut ancestors, &mut tiny_budget).unwrap();
        assert!(dst2.join("a-small.txt").is_file());
        assert!(!dst2.join("b-large.txt").exists());
        assert_eq!(tiny_budget, 22);
    }

    #[test]
    fn sync_preserves_skills_and_prompts_across_windows_case_only_rename() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src-codex");
        let shadow = tmp.path().join("shadow-codex");

        write_file(&src.join("skills/Alpha/SKILL.md"), b"# alpha\n");
        write_file(&src.join("prompts/Review.md"), b"Review carefully\n");

        let r1 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(r1.isolated);
        assert!(r1.changed);
        assert!(shadow.join("skills/Alpha/SKILL.md").is_file());
        assert!(shadow.join("prompts/Review.md").is_file());

        // Case-only rename on source (`Alpha` -> `alpha`, `SKILL.md` -> `skill.md`, `Review.md` -> `review.md`).
        std::fs::rename(src.join("skills/Alpha/SKILL.md"), src.join("skills/Alpha/skill.md"))
            .unwrap();
        std::fs::rename(src.join("skills/Alpha"), src.join("skills/alpha")).unwrap();
        std::fs::rename(src.join("prompts/Review.md"), src.join("prompts/review.md")).unwrap();

        let r2 = prepare_codex_shadow_home(&shadow, Some(&src), true);
        assert!(r2.isolated);
        assert!(
            shadow.join("skills/alpha/skill.md").is_file(),
            "case-only rename must never prune the synced skill directory or file"
        );
        assert_eq!(
            std::fs::read_to_string(shadow.join("skills/alpha/skill.md")).unwrap(),
            "# alpha\n"
        );
        assert!(
            shadow.join("prompts/review.md").is_file(),
            "case-only rename must never prune the synced prompt file"
        );
        assert_eq!(
            std::fs::read_to_string(shadow.join("prompts/review.md")).unwrap(),
            "Review carefully\n"
        );
    }
}
