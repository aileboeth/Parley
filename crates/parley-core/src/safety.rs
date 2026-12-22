//! Stage-then-scan safety guard, business-path warnings, and `blocked.patch` recovery.

use std::path::Path;
use std::sync::OnceLock;

use globset::Glob;
use regex::Regex;

use crate::config::RepoConfig;
use crate::error::Result;
use crate::git_ops::{run_git, run_git_bytes, run_git_with_fallback_identity};

const ALLOWED_ENV_NAMES: &[&str] = &[
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.test",
];

fn sensitive_filename_patterns() -> &'static [Regex] {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            Regex::new(r"(?i)(^|/)\.env(\..+)?$").unwrap(),
            Regex::new(r"(?i)(^|/)(id_rsa|id_ed25519|id_ecdsa)(\.pub)?$").unwrap(),
            Regex::new(r"(?i)\.(pem|key|p12|pfx|jks)$").unwrap(),
            // Parley runs its commands outside the agents' sandboxes: agents never edit it.
            Regex::new(r"(?i)(^|/)\.parley\.toml$").unwrap(),
            // Agent harness config files that can register hooks/MCP/providers outside Parley's control.
            Regex::new(r"(?i)(^|/)\.claude/settings(?:\.[^/]+)?\.json$").unwrap(),
            Regex::new(r"(?i)(^|/)\.codex/config\.toml$").unwrap(),
        ]
    })
}

fn protected_config_patterns() -> &'static [Regex] {
    static PATS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            Regex::new(r"(?i)(^|/)\.parley\.toml$").unwrap(),
            Regex::new(r"(?i)(^|/)\.claude/settings(?:\.[^/]+)?\.json$").unwrap(),
            Regex::new(r"(?i)(^|/)\.codex/config\.toml$").unwrap(),
        ]
    })
}

pub fn is_protected_config_file(rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    protected_config_patterns()
        .iter()
        .any(|pat| pat.is_match(&norm))
}

/// Check a single line of text against `secret_content_patterns()` and return the matched rule
/// label (if any). Shared across working-tree, staged-diff, and kept-commit scans.
pub fn scan_secret_line(line: &str) -> Option<&'static str> {
    for (label, pat) in secret_content_patterns() {
        if pat.is_match(line) {
            return Some(*label);
        }
    }
    None
}

fn secret_content_patterns() -> &'static [(&'static str, Regex)] {
    static PATS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            (
                "private_key_header",
                Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap(),
            ),
            (
                "openai_or_anthropic_key",
                Regex::new(r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b").unwrap(),
            ),
            (
                "github_token",
                Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}\b").unwrap(),
            ),
            (
                "github_pat",
                Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{30,}\b").unwrap(),
            ),
            ("aws_access_key", Regex::new(r"\bAKIA[0-9A-Z]{16}\b").unwrap()),
            (
                "slack_token",
                Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
            ),
            (
                "google_api_key",
                Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(),
            ),
        ]
    })
}

#[derive(Debug, Clone)]
pub struct SafetyVerdict {
    pub passed: bool,
    pub has_changes: bool,
    pub staged_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub hard_blocks: Vec<String>,
    pub warnings: Vec<String>,
    pub blocked_patch_path: String,
    pub commit_sha: String,
    pub worktree_reset_ok: bool,
}

fn is_sensitive_file(rel: &str) -> bool {
    let norm = rel.replace('\\', "/");
    let name = norm.rsplit('/').next().unwrap_or(&norm).to_lowercase();
    if ALLOWED_ENV_NAMES.contains(&name.as_str()) {
        return false;
    }
    sensitive_filename_patterns()
        .iter()
        .any(|pat| pat.is_match(&norm))
}

fn matches_allowed(rel_posix: &str, allowed_paths: &[String]) -> bool {
    for pattern in allowed_paths {
        let norm = pattern.replace('\\', "/");
        let norm = norm.trim();
        if norm.is_empty() {
            continue;
        }
        if norm.ends_with('/') && rel_posix.starts_with(norm) {
            return true;
        }
        if rel_posix == norm {
            return true;
        }
        if let Some(prefix) = norm.strip_suffix("/**") {
            if rel_posix == prefix || rel_posix.starts_with(&format!("{prefix}/")) {
                return true;
            }
        }
        if let Ok(glob) = Glob::new(norm) {
            if glob.compile_matcher().is_match(rel_posix) {
                return true;
            }
        }
    }
    false
}

pub fn is_sensitive_path(rel_posix: &str) -> bool {
    is_sensitive_file(rel_posix)
}

pub fn is_protected_config_path(rel_posix: &str) -> bool {
    is_protected_config_file(rel_posix)
}

/// What an oversized file means for the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeLimit {
    /// The folder is a Git repository: big files do not belong in history.
    Block,
    /// A plain folder: simulation results and exports are often big, and blocking would undo the
    /// whole turn over one of them.
    Warn,
}

/// Whether `rel` falls under one of the user's `readonly_paths` (a file, a folder with or without
/// a trailing slash, or a glob). Case-insensitive, like the Windows file system.
pub fn is_readonly_path(rel: &str, readonly_paths: &[String]) -> bool {
    let rel = rel.replace('\\', "/").to_lowercase();
    readonly_paths.iter().any(|raw| {
        let pat = raw.trim().replace('\\', "/").to_lowercase();
        let pat = pat.trim_start_matches("./").trim_end_matches('/');
        !pat.is_empty()
            && (rel == pat
                || rel
                    .strip_prefix(pat)
                    .is_some_and(|rest| rest.starts_with('/'))
                || Glob::new(pat).is_ok_and(|g| g.compile_matcher().is_match(&rel)))
    })
}

/// Scan a specific set of modified/added/deleted paths directly on disk (used by direct-edit
/// room mode without touching the user's git staging area).
pub fn scan_direct_paths(
    repo_path: &Path,
    added_or_modified: &[String],
    deleted: &[String],
    repo_cfg: &RepoConfig,
    size_limit: SizeLimit,
) -> (Vec<String>, Vec<String>) {
    let mut hard_blocks = Vec::new();
    let mut warnings = Vec::new();

    for rel in added_or_modified {
        let norm = rel.replace('\\', "/");
        if is_sensitive_file(&norm) {
            hard_blocks.push(format!("Sensitive file modified: {norm}"));
        }
    }

    warnings.extend(
        added_or_modified
            .iter()
            .chain(deleted)
            .filter(|rel| is_readonly_path(rel, &repo_cfg.readonly_paths))
            .map(|rel| readonly_left_warning(rel)),
    );

    for rel in deleted {
        let norm = rel.replace('\\', "/");
        if is_protected_config_file(&norm) {
            hard_blocks.push(format!("Protected config file deleted: {norm}"));
        }
    }

    if deleted.len() > repo_cfg.max_deleted_files {
        hard_blocks.push(format!(
            "Deleted {} files (threshold: {})",
            deleted.len(),
            repo_cfg.max_deleted_files
        ));
    }

    let max_bytes = (repo_cfg.max_file_size_mb * 1024.0 * 1024.0) as u64;
    // Scan all files up to the configured `max_file_size_mb` (capped at 64 MiB for memory safety)
    // so 2–5 MiB text files are never silently skipped.
    let secret_scan_cap = max_bytes.min(64 * 1024 * 1024);
    for rel in added_or_modified {
        let fpath = repo_path.join(rel);
        let mut size_ok_for_scan = false;
        if let Ok(meta) = std::fs::metadata(&fpath) {
            if meta.is_file() {
                if meta.len() > max_bytes {
                    let mb = meta.len() as f64 / (1024.0 * 1024.0);
                    match size_limit {
                        SizeLimit::Block => hard_blocks.push(format!(
                            "File exceeds {:.1} MB limit: {} ({:.2} MB)",
                            repo_cfg.max_file_size_mb, rel, mb
                        )),
                        SizeLimit::Warn => warnings.push(format!(
                            "{rel} 有 {mb:.1} MB，超过 {:.1} MB，没有检查里面有没有密钥。",
                            repo_cfg.max_file_size_mb
                        )),
                    }
                } else if meta.len() <= secret_scan_cap {
                    size_ok_for_scan = true;
                }
            }
        }
        if size_ok_for_scan {
            if let Ok(bytes) = std::fs::read(&fpath) {
                if !bytes.contains(&0) {
                    let text = String::from_utf8_lossy(&bytes);
                    for line in text.lines() {
                        if let Some(label) = scan_secret_line(line) {
                            hard_blocks.push(format!(
                                "Potential secret ({label}) detected in {}",
                                rel.replace('\\', "/")
                            ));
                            break;
                        }
                    }
                }
            }
        }
    }

    (hard_blocks, warnings)
}

fn readonly_left_warning(rel: &str) -> String {
    format!("只读路径里的 {} 被改动，没能自动恢复，请自己看一下。", rel.replace('\\', "/"))
}

pub(crate) fn readonly_undone_warning(undone: &[String], copies: Option<&Path>) -> String {
    let names: Vec<&str> = undone.iter().take(5).map(String::as_str).collect();
    let more = if undone.len() > 5 { "…" } else { "" };
    let kept = copies
        .map(|d| format!("改过的版本留在 {}。", d.display()))
        .unwrap_or_default();
    format!(
        "这一轮改了 {} 个只读路径里的文件（{}{more}），已经恢复成原样。{kept}",
        undone.len(),
        names.join("、")
    )
}

/// Put staged changes under `readonly_paths` back to `HEAD` (index and disk), so one stray write
/// does not cost the rest of the turn. Returns the paths that were put back.
fn undo_staged_readonly_changes(
    worktree_path: &Path,
    staged: &[String],
    readonly_paths: &[String],
) -> Vec<String> {
    let mut undone = Vec::new();
    for rel in staged {
        if !is_readonly_path(rel, readonly_paths) {
            continue;
        }
        let ok = |args: &[&str]| {
            run_git(worktree_path, args, false).is_ok_and(|r| r.exit_code == 0)
        };
        let in_head = ok(&["cat-file", "-e", &format!("HEAD:{rel}")]);
        let restored = if in_head {
            ok(&["checkout", "-q", "HEAD", "--", rel])
        } else {
            ok(&["rm", "-q", "--cached", "--", rel])
                && std::fs::remove_file(worktree_path.join(rel)).is_ok()
        };
        if restored {
            undone.push(rel.clone());
        }
    }
    undone
}

/// Strictly executes: `git add -A` -> scan `git diff --cached` -> block+patch+reset OR commit.
#[allow(clippy::too_many_arguments)]
pub fn stage_scan_and_commit(
    worktree_path: &Path,
    job_id: &str,
    turn_no: i64,
    vendor: &str,
    is_wip: bool,
    repo_cfg: &RepoConfig,
    allowed_paths: &[String],
    job_dir: &Path,
) -> Result<SafetyVerdict> {
    run_git(worktree_path, &["add", "-A"], true)?;

    let ns = run_git(
        worktree_path,
        &["diff", "--cached", "--name-status", "--no-renames"],
        true,
    )?;
    let entries: Vec<&str> = ns
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if entries.is_empty() {
        return Ok(SafetyVerdict {
            passed: true,
            has_changes: false,
            staged_files: Vec::new(),
            deleted_files: Vec::new(),
            hard_blocks: Vec::new(),
            warnings: Vec::new(),
            blocked_patch_path: String::new(),
            commit_sha: String::new(),
            worktree_reset_ok: true,
        });
    }

    let mut staged_files: Vec<String> = Vec::new();
    let mut deleted_files: Vec<String> = Vec::new();
    let mut added_or_modified: Vec<String> = Vec::new();

    for line in entries {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.is_empty() {
            continue;
        }
        let status_code = parts[0];
        if (status_code.starts_with('R') || status_code.starts_with('C')) && parts.len() >= 3 {
            if status_code.starts_with('R') {
                deleted_files.push(parts[1].to_string());
            }
            let p = parts[2].to_string();
            staged_files.push(p.clone());
            added_or_modified.push(p);
        } else if parts.len() >= 2 {
            let p = parts[1].to_string();
            staged_files.push(p.clone());
            if status_code == "D" {
                deleted_files.push(p);
            } else {
                added_or_modified.push(p);
            }
        }
    }

    let mut hard_blocks: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let undone = undo_staged_readonly_changes(worktree_path, &staged_files, &repo_cfg.readonly_paths);
    if !undone.is_empty() {
        for list in [&mut staged_files, &mut deleted_files, &mut added_or_modified] {
            list.retain(|rel| !undone.contains(rel));
        }
        warnings.push(readonly_undone_warning(&undone, None));
        if staged_files.is_empty() {
            return Ok(SafetyVerdict {
                passed: true,
                has_changes: false,
                staged_files,
                deleted_files,
                hard_blocks,
                warnings,
                blocked_patch_path: String::new(),
                commit_sha: String::new(),
                worktree_reset_ok: true,
            });
        }
    }
    for rel in &staged_files {
        if is_readonly_path(rel, &repo_cfg.readonly_paths) {
            warnings.push(readonly_left_warning(rel));
        }
    }

    for rel in &added_or_modified {
        let norm = rel.replace('\\', "/");
        if is_sensitive_file(&norm) {
            hard_blocks.push(format!("Sensitive file staged: {norm}"));
        }
    }

    for rel in &deleted_files {
        let norm = rel.replace('\\', "/");
        if is_protected_config_file(&norm) {
            hard_blocks.push(format!("Protected config file deleted: {norm}"));
        }
    }

    if deleted_files.len() > repo_cfg.max_deleted_files {
        hard_blocks.push(format!(
            "Deleted {} files (threshold: {})",
            deleted_files.len(),
            repo_cfg.max_deleted_files
        ));
    }

    let max_bytes = (repo_cfg.max_file_size_mb * 1024.0 * 1024.0) as u64;
    for rel in &added_or_modified {
        let fpath = worktree_path.join(rel);
        if let Ok(meta) = std::fs::metadata(&fpath) {
            if meta.is_file() && meta.len() > max_bytes {
                let mb = meta.len() as f64 / (1024.0 * 1024.0);
                hard_blocks.push(format!(
                    "File exceeds {:.1} MB limit: {} ({:.2} MB)",
                    repo_cfg.max_file_size_mb, rel, mb
                ));
            }
        }
    }

    let diff_res = run_git(
        worktree_path,
        &[
            "diff",
            "--cached",
            "--no-color",
            "-U0",
            "--no-ext-diff",
            "--src-prefix=a/",
            "--dst-prefix=b/",
        ],
        false,
    )?;
    let mut current_file = String::new();
    for line in diff_res.stdout.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            current_file = rest.to_string();
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            let added_line = &line[1..];
            if let Some(label) = scan_secret_line(added_line) {
                let target = if current_file.is_empty() {
                    "<unknown>"
                } else {
                    &current_file
                };
                hard_blocks.push(format!(
                    "Potential secret ({label}) detected in {target}"
                ));
            }
        }
    }

    if !allowed_paths.is_empty() {
        let out_of_scope: Vec<String> = staged_files
            .iter()
            .map(|r| r.replace('\\', "/"))
            .filter(|norm| !matches_allowed(norm, allowed_paths))
            .collect();
        if !out_of_scope.is_empty() {
            let preview: Vec<&str> = out_of_scope.iter().take(10).map(String::as_str).collect();
            warnings.push(format!(
                "Modified files outside allowed_paths ({}): {}",
                out_of_scope.len(),
                preview.join(", ")
            ));
        }
    }

    if !hard_blocks.is_empty() {
        std::fs::create_dir_all(job_dir)?;
        let patch_path = job_dir.join("blocked.patch");
        let (_, patch_bytes, _) = run_git_bytes(
            worktree_path,
            &[
                "diff",
                "--cached",
                "--binary",
                "--no-ext-diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ],
            false,
        )?;
        std::fs::write(&patch_path, &patch_bytes)?;

        // Clean non-ignored untracked files only (-fd, NEVER -fdx!)
        let reset_ok = run_git(worktree_path, &["reset", "--hard", "HEAD"], true).is_ok()
            && run_git(worktree_path, &["clean", "-fd"], true).is_ok();

        return Ok(SafetyVerdict {
            passed: false,
            has_changes: true,
            staged_files,
            deleted_files,
            hard_blocks,
            warnings,
            blocked_patch_path: patch_path.to_string_lossy().to_string(),
            commit_sha: String::new(),
            worktree_reset_ok: reset_ok,
        });
    }

    // Timed-out or cancelled turn: the agent stopped mid-way.
    let wip_tag = if is_wip { " [wip]" } else { "" };
    let msg = format!("parley({job_id}): {vendor} turn {turn_no}{wip_tag}");
    run_git_with_fallback_identity(worktree_path, &["commit", "-m", &msg], true)?;
    let sha = run_git(worktree_path, &["rev-parse", "HEAD"], true)?
        .stdout
        .trim()
        .to_string();

    Ok(SafetyVerdict {
        passed: true,
        has_changes: true,
        staged_files,
        deleted_files,
        hard_blocks: Vec::new(),
        warnings,
        blocked_patch_path: String::new(),
        commit_sha: sha,
        worktree_reset_ok: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_secret_line_and_protected_config_helpers_work() {
        let key = ["sk-ant-", "api03-1122334455abcdefghijklmnop"].concat();
        assert_eq!(scan_secret_line(&format!("TOKEN={key}")), Some("openai_or_anthropic_key"));
        assert_eq!(scan_secret_line("normal code line"), None);

        assert!(is_protected_config_file(".parley.toml"));
        assert!(is_protected_config_path(".claude/settings.local.json"));
        assert!(is_protected_config_file(".codex\\config.toml"));
        assert!(!is_protected_config_file("src/main.rs"));
    }

    #[test]
    fn readonly_paths_match_files_folders_and_globs() {
        let ro: Vec<String> = ["raw_data/", "./release_v1", "*.zmx", "docs\\final.md", " "]
            .map(String::from)
            .to_vec();
        for hit in ["raw_data/x/y.csv", "Raw_Data\\a.csv", "release_v1/a", "lens.ZMX", "docs/final.md"] {
            assert!(is_readonly_path(hit, &ro), "{hit}");
        }
        for miss in ["raw_data2/x", "src/release_v1.txt", "docs/final.md.bak"] {
            assert!(!is_readonly_path(miss, &ro), "{miss}");
        }
    }
}
