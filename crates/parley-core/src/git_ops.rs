//! Git worktree manager, branch-based task state, dry-run `merge-tree` conflict preview,
//! lockfile hash sync, and non-invasive `GIT_CONFIG_COUNT=2` push blocking.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::config::{normalize_path, repo_slug, to_posix_string, ParleyConfig, RepoConfig};
use crate::diff_parser::parse_unified_diff;
use crate::error::{ParleyError, Result};
use crate::models::{MergePreview, MergeResult, RepoLiveState, StructuredDiff, WorktreeSlot};
use crate::storage::Storage;
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

#[derive(Debug, Clone)]
pub struct GitOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Create the global seat-only pre-push rejection hook (never modifies any target repo).
pub fn ensure_pre_push_hook(hooks_dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(hooks_dir)?;
    let hook_file = hooks_dir.join("pre-push");
    let content = concat!(
        "#!/bin/sh\n",
        "# Managed by Parley: unconditionally blocks git push from headless agent seats.\n",
        "echo \"[Parley] git push is blocked for agent seat (${PARLEY_SEAT:-unknown}).\" >&2\n",
        "exit 1\n"
    );
    let needs_write = match std::fs::read_to_string(&hook_file) {
        Ok(existing) => existing != content,
        Err(_) => true,
    };
    if needs_write {
        std::fs::write(&hook_file, content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&hook_file, std::fs::Permissions::from_mode(0o755));
        }
    }
    Ok(hook_file)
}

/// Build subprocess environment for a headless agent seat.
///
/// - Preserves upstream `HTTP_PROXY`/`HTTPS_PROXY` so official APIs stay reachable.
/// - Forces `NO_PROXY` for loopback.
/// - Non-invasively injects `core.hooksPath` + empty `credential.helper` to block `git push`.
pub fn build_seat_env(
    hooks_dir: &Path,
    vendor: &str,
    port: u16,
    extra: Option<&[(&str, String)]>,
) -> Result<HashMap<String, String>> {
    build_seat_env_with_options(hooks_dir, vendor, port, extra, true)
}

/// Build subprocess environment for a headless agent seat, optionally injecting the `pre-push`
/// rejection hook when `block_git_push` is `true`.
pub fn build_seat_env_with_options(
    hooks_dir: &Path,
    vendor: &str,
    port: u16,
    extra: Option<&[(&str, String)]>,
    block_git_push: bool,
) -> Result<HashMap<String, String>> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    remove_env_key_ci(&mut env, "GIT_ASK_YESNO");
    set_env_key_canonical(&mut env, "NO_PROXY", "127.0.0.1,localhost,::1".to_string());
    #[cfg(not(windows))]
    {
        env.insert("no_proxy".to_string(), "127.0.0.1,localhost,::1".to_string());
    }
    set_env_key_canonical(&mut env, "GIT_TERMINAL_PROMPT", "0".to_string());
    set_env_key_canonical(&mut env, "PYTHONUTF8", "1".to_string());
    set_env_key_canonical(&mut env, "PYTHONIOENCODING", "utf-8".to_string());
    set_env_key_canonical(&mut env, "PARLEY_SEAT", vendor.to_string());
    let (key, value) = crate::runners::claude::CLAUDE_NO_SELF_UPDATE;
    set_env_key_canonical(&mut env, key, value.to_string());
    set_env_key_canonical(&mut env, "PORT", port.to_string());
    if block_git_push {
        ensure_pre_push_hook(hooks_dir)?;
        set_env_key_canonical(&mut env, "GIT_CONFIG_COUNT", "2".to_string());
        set_env_key_canonical(&mut env, "GIT_CONFIG_KEY_0", "core.hooksPath".to_string());
        set_env_key_canonical(
            &mut env,
            "GIT_CONFIG_VALUE_0",
            to_posix_string(&normalize_path(hooks_dir)),
        );
        set_env_key_canonical(
            &mut env,
            "GIT_CONFIG_KEY_1",
            "credential.helper".to_string(),
        );
        set_env_key_canonical(&mut env, "GIT_CONFIG_VALUE_1", String::new());
    }

    if let Some(pairs) = extra {
        for (k, v) in pairs {
            set_env_key_canonical(&mut env, k, v.clone());
        }
    }
    Ok(env)
}

pub const INDEX_LOCK_MAX_WAIT_MS: u64 = 1_000;
pub const INDEX_LOCK_POLL_MS: u64 = 50;

const PATHSPEC_ENV_VARS: &[&str] = &[
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexLockWaitOutcome {
    NoLock,
    Cleared,
    StaleKnown,
    TimedOutStale,
}

fn stale_index_locks() -> &'static Mutex<HashMap<PathBuf, String>> {
    static STALE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    STALE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn remove_env_key_ci(env: &mut HashMap<String, String>, key: &str) {
    env.retain(|k, _| !k.eq_ignore_ascii_case(key));
}

fn set_env_key_canonical(env: &mut HashMap<String, String>, key: &str, val: String) {
    remove_env_key_ci(env, key);
    env.insert(key.to_string(), val);
}

fn has_nonempty_env_ci(key: &str) -> bool {
    std::env::vars().any(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty())
}

/// Build a hardened environment map for local orchestrator `git` commands.
///
/// - Forces English/C output (`LC_ALL=C`, `LANG=C`) and non-interactive prompts (`GIT_TERMINAL_PROMPT=0`).
/// - Strips `GIT_ASK_YESNO` (case-insensitively on Windows) and `GIT_*_PATHSPECS`.
/// - On read-only commands, sets `GIT_OPTIONAL_LOCKS=0`, `GIT_NO_LAZY_FETCH=1`, and `GIT_ALLOW_PROTOCOL=""`.
pub fn build_local_git_env(readonly: bool) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    remove_env_key_ci(&mut env, "GIT_ASK_YESNO");
    remove_env_key_ci(&mut env, "GIT_EXTERNAL_DIFF");
    for ps in PATHSPEC_ENV_VARS {
        remove_env_key_ci(&mut env, ps);
    }
    set_env_key_canonical(&mut env, "GIT_TERMINAL_PROMPT", "0".to_string());
    set_env_key_canonical(&mut env, "LC_ALL", "C".to_string());
    set_env_key_canonical(&mut env, "LANG", "C".to_string());
    if readonly {
        set_env_key_canonical(&mut env, "GIT_OPTIONAL_LOCKS", "0".to_string());
        set_env_key_canonical(&mut env, "GIT_NO_LAZY_FETCH", "1".to_string());
        set_env_key_canonical(&mut env, "GIT_ALLOW_PROTOCOL", String::new());
    }
    env
}

fn is_readonly_git_args(args: &[&str]) -> bool {
    let mut idx = 0usize;
    while idx < args.len() {
        let tok = args[idx];
        if tok == "-c" || tok == "-C" || tok == "--git-dir" || tok == "--work-tree" {
            idx += 2;
            continue;
        }
        if tok.starts_with('-') {
            idx += 1;
            continue;
        }
        return match tok {
            "status" | "diff" | "diff-tree" | "rev-parse" | "show-ref" | "for-each-ref"
            | "ls-files" | "ls-tree" | "symbolic-ref" | "merge-tree" | "log" | "show"
            | "merge-base" | "rev-list" | "check-ignore" | "cat-file" => true,
            "config" => args[idx + 1..]
                .iter()
                .any(|a| matches!(*a, "--get" | "--get-all" | "-l" | "--list")),
            "worktree" => args.get(idx + 1).copied() == Some("list"),
            _ => false,
        };
    }
    false
}

fn resolve_git_index_lock_path(cwd: &Path) -> Option<PathBuf> {
    let dot_git = cwd.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git.join("index.lock"));
    }
    if dot_git.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let line = raw.lines().find(|l| l.trim_start().starts_with("gitdir:"))?;
        let dir_str = line.trim_start().strip_prefix("gitdir:")?.trim();
        if dir_str.is_empty() {
            return None;
        }
        let git_dir = PathBuf::from(dir_str);
        let resolved = if git_dir.is_absolute() {
            git_dir
        } else {
            cwd.join(git_dir)
        };
        return Some(resolved.join("index.lock"));
    }
    None
}

fn index_lock_fingerprint(lock_path: &Path) -> Option<String> {
    let meta = std::fs::metadata(lock_path).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let len = meta.len();
    #[cfg(unix)]
    let extra = {
        use std::os::unix::fs::MetadataExt;
        meta.ino() as u128
    };
    #[cfg(not(unix))]
    let extra = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(format!("{mtime_ns}:{len}:{extra}"))
}

/// Wait briefly for an active `.git/index.lock` to clear, fingerprinting unchanged locks as stale
/// so crashed locks do not stall subsequent operations repeatedly.
pub fn wait_for_index_lock_with_budget(
    cwd: &Path,
    max_wait_ms: u64,
    poll_ms: u64,
) -> IndexLockWaitOutcome {
    let Some(lock_path) = resolve_git_index_lock_path(cwd) else {
        return IndexLockWaitOutcome::NoLock;
    };
    if !lock_path.exists() {
        if let Ok(mut map) = stale_index_locks().lock() {
            map.remove(&lock_path);
        }
        return IndexLockWaitOutcome::NoLock;
    }

    let mut current_fp = index_lock_fingerprint(&lock_path);
    if let (Some(fp), Ok(map)) = (&current_fp, stale_index_locks().lock()) {
        if map.get(&lock_path) == Some(fp) {
            return IndexLockWaitOutcome::StaleKnown;
        }
    }

    let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
    let poll = Duration::from_millis(poll_ms.max(1));
    while Instant::now() < deadline {
        if !lock_path.exists() {
            if let Ok(mut map) = stale_index_locks().lock() {
                map.remove(&lock_path);
            }
            return IndexLockWaitOutcome::Cleared;
        }
        std::thread::sleep(poll);
        if let Some(next_fp) = index_lock_fingerprint(&lock_path) {
            current_fp = Some(next_fp);
        }
    }

    if !lock_path.exists() {
        if let Ok(mut map) = stale_index_locks().lock() {
            map.remove(&lock_path);
        }
        return IndexLockWaitOutcome::Cleared;
    }

    if let (Some(fp), Ok(mut map)) = (current_fp, stale_index_locks().lock()) {
        map.insert(lock_path, fp);
    }
    IndexLockWaitOutcome::TimedOutStale
}

fn wait_for_index_lock(cwd: &Path) -> IndexLockWaitOutcome {
    wait_for_index_lock_with_budget(cwd, INDEX_LOCK_MAX_WAIT_MS, INDEX_LOCK_POLL_MS)
}

fn run_git_raw_inner(
    cwd: &Path,
    args: &[&str],
    readonly: bool,
    extra_env: Option<&[(&str, &str)]>,
) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    run_git_raw_inner_stdin(cwd, args, readonly, extra_env, None)
}

fn run_git_raw_inner_stdin(
    cwd: &Path,
    args: &[&str],
    readonly: bool,
    extra_env: Option<&[(&str, &str)]>,
    stdin_data: Option<&[u8]>,
) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    if !readonly {
        let _ = wait_for_index_lock(cwd);
    }

    let mut env = build_local_git_env(readonly);
    if let Some(pairs) = extra_env {
        for (k, v) in pairs {
            set_env_key_canonical(&mut env, k, (*v).to_string());
        }
    }

    let mut cmd = Command::new("git");
    cmd.arg("-c")
        .arg("core.quotepath=false")
        .arg("-c")
        .arg("diff.noprefix=false")
        .arg("-c")
        .arg("diff.mnemonicPrefix=false");
    #[cfg(windows)]
    {
        cmd.arg("-c").arg("core.longpaths=true");
    }
    // Disable user-configured `diff.external` (on `git diff`) and `diff.<driver>.textconv` (on
    // both `git diff` and `git log`) without setting an empty `diff.external=""` (which Git treats
    // as invoking an external diff command named `""`).
    let mut diff_or_log_cmd: Option<(usize, &str)> = None;
    {
        let mut idx = 0usize;
        while idx < args.len() {
            let tok = args[idx];
            if tok == "--" {
                break;
            }
            if tok == "-c" || tok == "-C" || tok == "--git-dir" || tok == "--work-tree" {
                idx += 2;
                continue;
            }
            if tok.starts_with('-') {
                idx += 1;
                continue;
            }
            if tok == "diff" || tok == "log" {
                diff_or_log_cmd = Some((idx, tok));
            }
            break;
        }
    }
    if let Some((si, subcmd)) = diff_or_log_cmd {
        let has_flag = |flag: &str| {
            args[si + 1..]
                .iter()
                .take_while(|a| **a != "--")
                .any(|a| *a == flag)
        };
        let inject_no_ext_diff = subcmd == "diff" && !has_flag("--no-ext-diff");
        let inject_no_textconv = !has_flag("--no-textconv");
        if !inject_no_ext_diff && !inject_no_textconv {
            cmd.args(args);
        } else {
            cmd.args(&args[..=si]);
            if inject_no_ext_diff {
                cmd.arg("--no-ext-diff");
            }
            if inject_no_textconv {
                cmd.arg("--no-textconv");
            }
            cmd.args(&args[si + 1..]);
        }
    } else {
        cmd.args(args);
    }
    cmd.current_dir(cwd)
        .env_clear()
        .envs(&env)
        .stdin(if stdin_data.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let exec_err =
        |e: std::io::Error| ParleyError::Git(format!("Failed to execute git {}: {}", args.join(" "), e));
    let output = match stdin_data {
        None => cmd.output().map_err(exec_err)?,
        Some(data) => {
            let mut child = cmd.spawn().map_err(exec_err)?;
            // Feed stdin from its own thread while `wait_with_output` drains stdout/stderr, so
            // neither side can block on a full pipe; dropping the handle sends EOF.
            let writer = match child.stdin.take() {
                Some(mut sin) => {
                    let data = data.to_vec();
                    let handle = std::thread::Builder::new()
                        .name("parley-git-stdin".into())
                        .spawn(move || {
                            use std::io::Write;
                            let _ = sin.write_all(&data);
                        })
                        .map_err(|e| {
                            let _ = child.kill();
                            let _ = child.wait();
                            exec_err(e)
                        })?;
                    Some(handle)
                }
                None => None,
            };
            let wait_res = child.wait_with_output();
            if let Some(w) = writer {
                let _ = w.join();
            }
            wait_res.map_err(exec_err)?
        }
    };

    let exit_code = output.status.code().unwrap_or(-1);
    Ok((exit_code, output.stdout, output.stderr))
}

fn run_git_inner(
    cwd: &Path,
    args: &[&str],
    check: bool,
    readonly: bool,
    extra_env: Option<&[(&str, &str)]>,
) -> Result<GitOutput> {
    let (exit_code, raw_stdout, raw_stderr) = run_git_raw_inner(cwd, args, readonly, extra_env)?;
    let stdout = String::from_utf8_lossy(&raw_stdout).into_owned();
    let stderr = String::from_utf8_lossy(&raw_stderr).into_owned();

    if check && exit_code != 0 {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(ParleyError::Git(format!(
            "git {} failed (rc={}): {}",
            args.join(" "),
            exit_code,
            detail
        )));
    }

    Ok(GitOutput {
        exit_code,
        stdout,
        stderr,
    })
}

/// Execute `git` with hardened diff/env flags and return raw stdout bytes (lossless for
/// non-UTF-8 files such as GBK/GB18030/Latin-1 when producing patches).
pub fn run_git_bytes(cwd: &Path, args: &[&str], check: bool) -> Result<(i32, Vec<u8>, String)> {
    let readonly = is_readonly_git_args(args);
    let (exit_code, raw_stdout, raw_stderr) = run_git_raw_inner(cwd, args, readonly, None)?;
    let stderr = String::from_utf8_lossy(&raw_stderr).into_owned();
    if check && exit_code != 0 {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            String::from_utf8_lossy(&raw_stdout).trim().to_string()
        };
        return Err(ParleyError::Git(format!(
            "git {} failed (rc={}): {}",
            args.join(" "),
            exit_code,
            detail
        )));
    }
    Ok((exit_code, raw_stdout, stderr))
}

/// Execute `git -c core.quotepath=false <args>` in hardened orchestrator environment.
pub fn run_git(cwd: &Path, args: &[&str], check: bool) -> Result<GitOutput> {
    let readonly = is_readonly_git_args(args);
    run_git_inner(cwd, args, check, readonly, None)
}

/// Like [`run_git`] (never checks the exit code), feeding `input` on stdin: for `--stdin`
/// commands whose argument list (one revision per ref, say) could outgrow a command line.
pub fn run_git_with_stdin(cwd: &Path, args: &[&str], input: &[u8]) -> Result<GitOutput> {
    let readonly = is_readonly_git_args(args);
    let (exit_code, raw_stdout, raw_stderr) =
        run_git_raw_inner_stdin(cwd, args, readonly, None, Some(input))?;
    Ok(GitOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&raw_stdout).into_owned(),
        stderr: String::from_utf8_lossy(&raw_stderr).into_owned(),
    })
}

/// Like [`run_git_with_stdin`], returning raw stdout bytes without UTF-8 lossy replacement
/// (required for `git cat-file --batch`, where binary/non-UTF-8 blob byte lengths must stay exact).
pub fn run_git_bytes_with_stdin(
    cwd: &Path,
    args: &[&str],
    input: &[u8],
) -> Result<(i32, Vec<u8>, String)> {
    let readonly = is_readonly_git_args(args);
    let (exit_code, raw_stdout, raw_stderr) =
        run_git_raw_inner_stdin(cwd, args, readonly, None, Some(input))?;
    Ok((
        exit_code,
        raw_stdout,
        String::from_utf8_lossy(&raw_stderr).into_owned(),
    ))
}

fn git_config_value_present(cwd: &Path, key: &str) -> bool {
    run_git_inner(cwd, &["config", "--get", key], false, true, None)
        .map(|r| r.exit_code == 0 && !r.stdout.trim().is_empty())
        .unwrap_or(false)
}

/// Run a mutating git command (such as Parley internal `commit` or `merge`) with fallback
/// `GIT_AUTHOR_*` / `GIT_COMMITTER_*` environment variables when the user's git identity
/// is unset — without ever mutating the user's git config.
pub fn run_git_with_fallback_identity(
    cwd: &Path,
    args: &[&str],
    check: bool,
) -> Result<GitOutput> {
    let has_name = git_config_value_present(cwd, "user.name");
    let has_email = git_config_value_present(cwd, "user.email");

    let mut extras: Vec<(&str, &str)> = Vec::new();
    if !has_name {
        if !has_nonempty_env_ci("GIT_AUTHOR_NAME") {
            extras.push(("GIT_AUTHOR_NAME", "Parley"));
        }
        if !has_nonempty_env_ci("GIT_COMMITTER_NAME") {
            extras.push(("GIT_COMMITTER_NAME", "Parley"));
        }
    }
    if !has_email {
        if !has_nonempty_env_ci("GIT_AUTHOR_EMAIL") {
            extras.push(("GIT_AUTHOR_EMAIL", "parley@local"));
        }
        if !has_nonempty_env_ci("GIT_COMMITTER_EMAIL") {
            extras.push(("GIT_COMMITTER_EMAIL", "parley@local"));
        }
    }

    run_git_inner(
        cwd,
        args,
        check,
        false,
        if extras.is_empty() {
            None
        } else {
            Some(&extras)
        },
    )
}

pub fn validate_git_repo(repo_path: &Path) -> Result<PathBuf> {
    let resolved = normalize_path(repo_path);
    if !resolved.is_dir() {
        return Err(ParleyError::Git(format!(
            "Repository path does not exist: {}",
            resolved.display()
        )));
    }
    let res = run_git(&resolved, &["rev-parse", "--show-toplevel"], false)?;
    if res.exit_code != 0 {
        return Err(ParleyError::Git(format!(
            "Not a git repository: {}",
            resolved.display()
        )));
    }
    Ok(normalize_path(Path::new(res.stdout.trim())))
}

/// Validate any local workspace directory: accepts a Git repository (resolving to its top-level
/// root) as well as a plain non-Git folder.
pub fn validate_workspace_dir(path: &Path) -> Result<PathBuf> {
    let resolved = normalize_path(path);
    if !resolved.is_dir() {
        return Err(ParleyError::InvalidInput(format!(
            "Folder path does not exist: {}",
            resolved.display()
        )));
    }
    if let Ok(git_root) = validate_git_repo(&resolved) {
        return Ok(git_root);
    }
    Ok(resolved)
}

/// Returns `true` if `path` is inside a Git working tree.
pub fn is_git_repo(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    run_git(path, &["rev-parse", "--show-toplevel"], false)
        .map(|r| r.exit_code == 0)
        .unwrap_or(false)
}

/// Returns `true` if `path` is a Git repository whose `HEAD` resolves to an existing commit
/// (false for plain folders and 0-commit unborn Git repositories).
pub fn has_git_head(path: &Path) -> bool {
    is_git_repo(path) && resolve_commit(path, "HEAD").is_some()
}

/// Fast zero-subprocess filesystem probe returning `(is_git_repo, has_git_head)` suitable for
/// hot paths such as `decorate_room` / `list_rooms`.
pub fn fast_git_workspace_status(path: &Path) -> (bool, bool) {
    if !path.is_dir() {
        return (false, false);
    }
    // Walk upwards to find `.git` (directory or gitdir file).
    let mut cur = Some(path);
    let mut git_dir: Option<PathBuf> = None;
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            git_dir = Some(dot_git);
            break;
        }
        if dot_git.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&dot_git) {
                if let Some(rest) = raw
                    .lines()
                    .next()
                    .and_then(|l| l.trim().strip_prefix("gitdir:"))
                {
                    let gd = PathBuf::from(rest.trim());
                    let resolved = if gd.is_absolute() { gd } else { dir.join(gd) };
                    if resolved.is_dir() {
                        git_dir = Some(resolved);
                        break;
                    }
                }
            }
        }
        cur = dir.parent();
    }
    let Some(gd) = git_dir else {
        return (false, false);
    };
    let Ok(head_raw) = std::fs::read_to_string(gd.join("HEAD")) else {
        return (true, false);
    };
    let head = head_raw.trim();
    if head.is_empty() {
        return (true, false);
    }
    let Some(ref_name) = head.strip_prefix("ref:").map(str::trim) else {
        // Detached HEAD pointing directly at an object hash.
        let hex_ok = head.len() >= 40 && head.bytes().all(|b| b.is_ascii_hexdigit());
        return (true, hex_ok);
    };
    if gd.join(ref_name).is_file() {
        return (true, true);
    }
    let common_dir = std::fs::read_to_string(gd.join("commondir"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|rel| {
            let p = PathBuf::from(&rel);
            if p.is_absolute() { p } else { gd.join(p) }
        });
    if let Some(ref cd) = common_dir {
        if cd.join(ref_name).is_file() {
            return (true, true);
        }
    }
    for base in [Some(&gd), common_dir.as_ref()].into_iter().flatten() {
        if let Ok(packed) = std::fs::read_to_string(base.join("packed-refs")) {
            if packed.lines().any(|line| {
                let l = line.trim();
                !l.starts_with('#')
                    && !l.starts_with('^')
                    && l.split_whitespace().nth(1) == Some(ref_name)
            }) {
                return (true, true);
            }
        }
    }
    (true, false)
}

/// Returns the current branch/HEAD label, falling back to the unborn symbolic branch name
/// (e.g. `"main"`) when the repository has 0 commits, or `""` for plain non-Git folders.
pub fn get_branch_or_symbolic(path: &Path) -> String {
    if let Ok(b) = get_current_branch(path) {
        return b;
    }
    get_symbolic_branch(path).unwrap_or_default()
}

/// Initialize a folder as a Git repository (if not already one) and ensure at least one initial
/// commit exists so isolated worktree branches can be created immediately.
pub fn init_git_repo_with_initial_commit(path: &Path) -> Result<String> {
    let resolved = normalize_path(path);
    if !resolved.is_dir() {
        return Err(ParleyError::InvalidInput(format!(
            "Folder path does not exist: {}",
            resolved.display()
        )));
    }
    if !is_git_repo(&resolved) {
        run_git(&resolved, &["init"], true)?;
    }
    if resolve_commit(&resolved, "HEAD").is_none() {
        run_git_with_fallback_identity(
            &resolved,
            &["commit", "--allow-empty", "-m", "chore: initial commit"],
            true,
        )?;
    }
    Ok(get_branch_or_symbolic(&resolved))
}

pub fn get_current_branch(repo_path: &Path) -> Result<String> {
    let res = run_git(repo_path, &["rev-parse", "--abbrev-ref", "HEAD"], true)?;
    let branch = res.stdout.trim().to_string();
    if branch == "HEAD" {
        let sha = run_git(repo_path, &["rev-parse", "HEAD"], true)?;
        return Ok(sha.stdout.trim().to_string());
    }
    Ok(branch)
}

/// Returns the short symbolic branch name (`Some("main")`) if `HEAD` is on a branch (including
/// unborn branches with 0 commits), or `None` when `HEAD` is detached or unreadable.
pub fn get_symbolic_branch(repo_path: &Path) -> Option<String> {
    run_git(
        repo_path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        false,
    )
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| r.stdout.trim().to_string())
    .filter(|s| !s.is_empty())
}

pub fn get_head_sha(repo_path: &Path) -> String {
    run_git(repo_path, &["rev-parse", "--short", "HEAD"], false)
        .ok()
        .filter(|r| r.exit_code == 0)
        .map(|r| r.stdout.trim().to_string())
        .unwrap_or_default()
}

/// Returns `true` when `rel_path` refers to an empty `.gemini/skills` or `.agents/skills`
/// directory (or parent `.gemini` / `.agents` containing ONLY an empty `skills` subdir)
/// created automatically by `agy`. Never ignores directories that contain actual files.
pub fn is_ignorable_agy_empty_dir(repo_path: &Path, rel_path: &str) -> bool {
    let norm = rel_path
        .trim()
        .trim_matches('"')
        .replace('\\', "/");
    let trimmed = norm.trim_end_matches('/');
    match trimmed {
        ".gemini/skills" | ".agents/skills" => is_empty_dir_strict(&repo_path.join(trimmed)),
        ".gemini" | ".agents" => {
            let dir = repo_path.join(trimmed);
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return false;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy() != "skills" {
                    return false;
                }
                if !is_empty_dir_strict(&entry.path()) {
                    return false;
                }
            }
            dir.is_dir()
        }
        _ => false,
    }
}

fn is_empty_dir_strict(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let Ok(mut entries) = std::fs::read_dir(path) else {
        return false;
    };
    entries.next().is_none()
}

pub fn get_dirty_files(repo_path: &Path) -> Result<Vec<String>> {
    let res = run_git(repo_path, &["status", "--porcelain"], true)?;
    Ok(res
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| {
            if let Some(rest) = l.strip_prefix("?? ") {
                !is_ignorable_agy_empty_dir(repo_path, rest)
            } else {
                true
            }
        })
        .map(str::to_string)
        .collect())
}

/// List dirty/untracked repo-relative file paths in `wt_path` using `git status --porcelain -z`
/// (readonly). Preserves spaces in filenames, consumes rename/copy (`R`/`C`) source pairs
/// cleanly without misparsing them, and ignores empty `.gemini/skills` / `.agents/skills` dirs.
pub fn list_dirty_worktree_files(wt_path: &Path) -> Result<Vec<String>> {
    let res = run_git(wt_path, &["status", "--porcelain", "-z"], true)?;
    let mut out = Vec::new();
    let mut entries = res.stdout.split('\0');
    while let Some(entry) = entries.next() {
        let bytes = entry.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' || !bytes[0].is_ascii() || !bytes[1].is_ascii() {
            continue;
        }
        let code = &entry[..2];
        let rel = &entry[3..];
        let is_rename_or_copy =
            matches!(bytes[0], b'R' | b'C') || matches!(bytes[1], b'R' | b'C');
        if is_rename_or_copy {
            // In `-z` format, `R`/`C` emits `XY NEW_PATH\0OLD_PATH\0`; consume OLD_PATH.
            let _ = entries.next();
        }
        if code == "??" && is_ignorable_agy_empty_dir(wt_path, rel) {
            continue;
        }
        if !rel.is_empty() {
            out.push(rel.to_string());
        }
    }
    Ok(out)
}

fn resolve_git_dir(repo_or_wt: &Path) -> Option<PathBuf> {
    let res = run_git(repo_or_wt, &["rev-parse", "--git-dir"], true).ok()?;
    let raw = res.stdout.trim();
    if raw.is_empty() {
        return None;
    }
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(repo_or_wt.join(p))
    }
}

/// Detect whether `repo_or_wt` (main repository or linked worktree) currently has a paused Git
/// operation in progress: `"merge"`, `"rebase"`, `"cherry-pick"`, or `"revert"`.
pub fn detect_paused_git_op(repo_or_wt: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(repo_or_wt)?;
    if git_dir.join("MERGE_HEAD").exists() {
        return Some("merge".to_string());
    }
    if git_dir.join("rebase-merge").is_dir()
        || git_dir.join("rebase-apply").is_dir()
        || git_dir.join("REBASE_HEAD").exists()
    {
        return Some("rebase".to_string());
    }
    if git_dir.join("CHERRY_PICK_HEAD").exists() {
        return Some("cherry-pick".to_string());
    }
    if git_dir.join("REVERT_HEAD").exists() {
        return Some("revert".to_string());
    }
    None
}

/// Abort a currently paused Git operation (`merge`, `rebase`, `cherry-pick`, or `revert`) in
/// `repo_or_wt` and return the aborted operation kind.
pub fn abort_paused_git_op(repo_or_wt: &Path) -> Result<String> {
    let Some(op) = detect_paused_git_op(repo_or_wt) else {
        return Err(ParleyError::InvalidInput(
            "No paused git operation found".to_string(),
        ));
    };
    let args: &[&str] = match op.as_str() {
        "merge" => &["merge", "--abort"],
        "rebase" => &["rebase", "--abort"],
        "cherry-pick" => &["cherry-pick", "--abort"],
        "revert" => &["revert", "--abort"],
        other => {
            return Err(ParleyError::Git(format!(
                "Unsupported paused git operation `{other}` in {}",
                repo_or_wt.display()
            )));
        }
    };
    let res = run_git(repo_or_wt, args, false)?;
    if res.exit_code != 0 {
        let detail = if !res.stderr.trim().is_empty() {
            res.stderr.trim()
        } else {
            res.stdout.trim()
        };
        return Err(ParleyError::Git(format!(
            "Failed to abort paused git {op} in {} (rc={}): {detail}",
            repo_or_wt.display(),
            res.exit_code
        )));
    }
    Ok(op)
}

const EXPORT_PATCH_UNTRACKED_MAX_BYTES: u64 = 20 * 1024 * 1024;

fn is_symlink_or_reparse_point(meta: &std::fs::Metadata) -> bool {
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

fn has_symlink_or_reparse_ancestor(root: &Path, rel: &Path) -> bool {
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(part) => {
                cur.push(part);
                if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                    if is_symlink_or_reparse_point(&meta) {
                        return true;
                    }
                }
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return true,
            Component::CurDir => {}
        }
    }
    false
}

fn append_patch_chunk(dst: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    if !dst.is_empty() && !dst.ends_with(b"\n") {
        dst.push(b'\n');
    }
    dst.extend_from_slice(chunk);
}

fn replace_subslice(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return haystack.to_vec();
    }
    let Some(idx) = haystack.windows(needle.len()).position(|w| w == needle) else {
        return haystack.to_vec();
    };
    let mut out = Vec::with_capacity(haystack.len() - needle.len() + replacement.len());
    out.extend_from_slice(&haystack[..idx]);
    out.extend_from_slice(replacement);
    out.extend_from_slice(&haystack[idx + needle.len()..]);
    out
}

fn normalize_no_index_diff_headers(raw: &[u8], rel: &str, dot_prefixed: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut pos = 0usize;
    while pos < raw.len() {
        let line_end = match raw[pos..].iter().position(|&b| b == b'\n') {
            Some(offset) => pos + offset + 1,
            None => raw.len(),
        };
        let line = &raw[pos..line_end];
        if line.starts_with(b"@@ ") || line.starts_with(b"GIT binary patch") {
            out.extend_from_slice(&raw[pos..]);
            break;
        }
        if line.starts_with(b"diff --git ") {
            let mut rewritten = line.to_vec();
            if dot_prefixed {
                let old_a = format!("a/./{rel}");
                let new_a = format!("a/{rel}");
                let old_b = format!("b/./{rel}");
                let new_b = format!("b/{rel}");
                rewritten = replace_subslice(&rewritten, old_a.as_bytes(), new_a.as_bytes());
                rewritten = replace_subslice(&rewritten, old_b.as_bytes(), new_b.as_bytes());
            }
            if rewritten.starts_with(b"diff --git a//dev/null ") {
                let new_prefix = format!("diff --git a/{rel} ");
                rewritten = replace_subslice(
                    &rewritten,
                    b"diff --git a//dev/null ",
                    new_prefix.as_bytes(),
                );
            }
            out.extend_from_slice(&rewritten);
        } else if line.starts_with(b"+++ ") {
            if dot_prefixed {
                let old_b = format!("+++ b/./{rel}");
                let new_b = format!("+++ b/{rel}");
                let rewritten = replace_subslice(line, old_b.as_bytes(), new_b.as_bytes());
                out.extend_from_slice(&rewritten);
            } else {
                out.extend_from_slice(line);
            }
            out.extend_from_slice(&raw[line_end..]);
            break;
        } else {
            out.extend_from_slice(line);
        }
        pos = line_end;
    }
    out
}

/// Export all uncommitted work in `wt_path` (tracked staged/unstaged edits plus non-ignored
/// untracked regular files) into `out_path` without mutating `wt_path`.
///
/// Uses raw byte git output (`--binary`) so non-UTF-8 (e.g. GBK) and binary files survive
/// losslessly. Skips symlinks/reparse points and untracked files larger than 20 MiB with a
/// comment header note. Returns `Ok(false)` without creating `out_path` when nothing is dirty.
pub fn export_dirty_worktree_patch(wt_path: &Path, out_path: &Path) -> Result<bool> {
    let mut tracked_patch: Vec<u8> = Vec::new();
    if resolve_commit(wt_path, "HEAD").is_some() {
        let (_, bytes, _) = run_git_bytes(
            wt_path,
            &[
                "diff",
                "HEAD",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ],
            true,
        )?;
        append_patch_chunk(&mut tracked_patch, &bytes);
    } else {
        // Unborn HEAD (0 commits yet): combine staged (`--cached`) and unstaged diffs.
        let (_, cached_bytes, _) = run_git_bytes(
            wt_path,
            &[
                "diff",
                "--cached",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ],
            true,
        )?;
        append_patch_chunk(&mut tracked_patch, &cached_bytes);

        let (_, unstaged_bytes, _) = run_git_bytes(
            wt_path,
            &[
                "diff",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
            ],
            true,
        )?;
        append_patch_chunk(&mut tracked_patch, &unstaged_bytes);
    }

    let (_, raw_untracked, _) = run_git_bytes(
        wt_path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
        true,
    )?;

    let mut header_notes: Vec<String> = Vec::new();
    let mut untracked_patches: Vec<Vec<u8>> = Vec::new();

    for entry in raw_untracked.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let rel = match std::str::from_utf8(entry) {
            Ok(s) => s.to_string(),
            Err(_) => {
                let lossy = String::from_utf8_lossy(entry);
                header_notes.push(format!(
                    "# [parley] Skipped untracked path with non-UTF-8 name: {lossy}\n"
                ));
                continue;
            }
        };
        let rel_path = Path::new(&rel);
        let full_path = wt_path.join(rel_path);
        let Ok(meta) = std::fs::symlink_metadata(&full_path) else {
            continue;
        };
        if is_symlink_or_reparse_point(&meta) || has_symlink_or_reparse_ancestor(wt_path, rel_path)
        {
            header_notes.push(format!(
                "# [parley] Skipped untracked symlink/reparse point: {rel}\n"
            ));
            continue;
        }
        if !meta.is_file() {
            header_notes.push(format!(
                "# [parley] Skipped non-regular untracked entry: {rel}\n"
            ));
            continue;
        }
        if meta.len() > EXPORT_PATCH_UNTRACKED_MAX_BYTES {
            header_notes.push(format!(
                "# [parley] Skipped untracked file (> 20 MiB, {} bytes): {rel}\n",
                meta.len()
            ));
            continue;
        }

        let dot_prefixed = rel == "-";
        let target_arg = if dot_prefixed {
            "./-".to_string()
        } else {
            rel.clone()
        };
        let (rc, raw_diff, stderr) = run_git_bytes(
            wt_path,
            &[
                "diff",
                "--no-index",
                "--binary",
                "--no-ext-diff",
                "--no-textconv",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--",
                "/dev/null",
                &target_arg,
            ],
            false,
        )?;
        // `git diff --no-index` exits 1 when differences exist, 0 when identical.
        if rc != 0 && rc != 1 {
            return Err(ParleyError::Git(format!(
                "git diff --no-index failed for `{rel}` in {} (rc={rc}): {}",
                wt_path.display(),
                stderr.trim()
            )));
        }
        if raw_diff.is_empty() {
            if rc != 0 && !stderr.trim().is_empty() {
                return Err(ParleyError::Git(format!(
                    "git diff --no-index failed for `{rel}` in {}: {}",
                    wt_path.display(),
                    stderr.trim()
                )));
            }
            continue;
        }
        untracked_patches.push(normalize_no_index_diff_headers(
            &raw_diff,
            &rel,
            dot_prefixed,
        ));
    }

    let mut combined: Vec<u8> = Vec::new();
    for note in &header_notes {
        combined.extend_from_slice(note.as_bytes());
    }
    append_patch_chunk(&mut combined, &tracked_patch);
    for chunk in &untracked_patches {
        append_patch_chunk(&mut combined, chunk);
    }

    if combined.is_empty() {
        return Ok(false);
    }

    let target = if out_path.parent().is_some_and(|p| p.as_os_str().is_empty()) {
        Path::new(".").join(out_path)
    } else {
        out_path.to_path_buf()
    };
    crate::claude_sync::atomic_write_file(&target, &combined)?;
    Ok(true)
}

fn cleanup_leftover_paused_git_state(wt_path: &Path) {
    let Some(git_dir) = resolve_git_dir(wt_path) else {
        return;
    };
    for file in [
        "MERGE_HEAD",
        "MERGE_MODE",
        "MERGE_MSG",
        "AUTO_MERGE",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
    ] {
        let p = git_dir.join(file);
        if p.exists() {
            let _ = std::fs::remove_file(&p);
        }
    }
    for dir in ["rebase-merge", "rebase-apply", "sequencer"] {
        let p = git_dir.join(dir);
        if p.is_dir() {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// Recover a dirty or mid-conflict worktree back to a clean state: aborts any paused Git
/// operation (falling back cleanly to hard reset + leftover marker removal if abort fails),
/// runs `git reset --hard --quiet` and `git clean -fdq` (preserving gitignored files), and
/// verifies `git status --porcelain` is empty.
///
/// Returns `Ok(Some(op))` if a paused operation was detected and cleared, or `Ok(None)`.
pub fn reset_and_clean_worktree(wt_path: &Path) -> Result<Option<String>> {
    let aborted_op = detect_paused_git_op(wt_path);
    if aborted_op.is_some() && abort_paused_git_op(wt_path).is_err() {
        if resolve_commit(wt_path, "HEAD").is_some() {
            run_git(wt_path, &["reset", "--hard", "--quiet"], true)?;
        }
        cleanup_leftover_paused_git_state(wt_path);
    }

    if resolve_commit(wt_path, "HEAD").is_some() {
        run_git(wt_path, &["reset", "--hard", "--quiet"], true)?;
    } else {
        let _ = run_git(wt_path, &["read-tree", "--empty"], false);
    }
    run_git(wt_path, &["clean", "-fdq"], true)?;

    if let Some(remaining_op) = detect_paused_git_op(wt_path) {
        return Err(ParleyError::Git(format!(
            "Worktree {} still has paused git operation `{remaining_op}` after reset and clean",
            wt_path.display()
        )));
    }

    let status = run_git(wt_path, &["status", "--porcelain"], true)?;
    let remaining: Vec<&str> = status
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    if !remaining.is_empty() {
        let preview: Vec<&str> = remaining.iter().take(10).copied().collect();
        return Err(ParleyError::Git(format!(
            "Worktree {} is still dirty after reset and clean ({} remaining entries): {}",
            wt_path.display(),
            remaining.len(),
            preview.join(", ")
        )));
    }

    Ok(aborted_op)
}

/// Detach `worktree_path` from `branch_name` if that branch is currently checked out there.
/// Returns `Ok(true)` if the worktree was detached, `Ok(false)` if not on `branch_name` or missing.
pub fn detach_worktree_from_branch(worktree_path: &Path, branch_name: &str) -> Result<bool> {
    if !worktree_path.join(".git").exists() {
        return Ok(false);
    }
    let on_branch = run_git(
        worktree_path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        false,
    )
    .map(|r| r.exit_code == 0 && r.stdout.trim() == branch_name)
    .unwrap_or(false);
    if !on_branch {
        return Ok(false);
    }
    run_git(worktree_path, &["switch", "--detach", "--quiet"], true)?;
    Ok(true)
}

/// Force-delete `branch_name` if it exists in `repo_path` (used when cleaning up unmerged
/// `parley/<room>-*` branches on room deletion). Refuses to delete `repo_path`'s own checked-out branch.
/// Returns `Ok(true)` if the branch was deleted, `Ok(false)` if it did not exist.
pub fn delete_branch_if_exists(repo_path: &Path, branch_name: &str) -> Result<bool> {
    if !branch_exists(repo_path, branch_name) {
        return Ok(false);
    }
    let current = get_current_branch(repo_path)?;
    if current == branch_name {
        return Err(ParleyError::Git(format!(
            "Refusing to delete currently checked-out branch `{branch_name}` in {}",
            repo_path.display()
        )));
    }
    run_git(repo_path, &["branch", "-D", branch_name], true)?;
    Ok(true)
}

/// Resolve `rev` to a full commit sha, if it names a commit.
pub fn resolve_commit(repo_path: &Path, rev: &str) -> Option<String> {
    let spec = format!("{rev}^{{commit}}");
    run_git(repo_path, &["rev-parse", "--verify", "--quiet", &spec], false)
        .ok()
        .filter(|r| r.exit_code == 0)
        .map(|r| r.stdout.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Whether `ancestor` is `descendant` or one of its ancestors.
pub fn is_ancestor(repo_path: &Path, ancestor: &str, descendant: &str) -> bool {
    run_git(
        repo_path,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        false,
    )
    .map(|r| r.exit_code == 0)
    .unwrap_or(false)
}

/// Number of commits reachable from `target_ref` that are not reachable from `base_branch`.
/// Fails closed (returns `Err`) when git cannot resolve either revision instead of returning `0`.
pub fn branch_ahead_count_checked(
    repo_path: &Path,
    base_branch: &str,
    target_ref: &str,
) -> Result<usize> {
    let range = format!("{base_branch}..{target_ref}");
    let out = run_git(repo_path, &["rev-list", "--count", &range], true)?;
    out.stdout.trim().parse::<usize>().map_err(|e| {
        ParleyError::Git(format!(
            "Unexpected output from `git rev-list --count {range}` ({:?}): {e}",
            out.stdout.trim()
        ))
    })
}

pub fn branch_exists(repo_path: &Path, branch_name: &str) -> bool {
    let ref_name = format!("refs/heads/{branch_name}");
    run_git(repo_path, &["show-ref", "--verify", &ref_name], false)
        .map(|r| r.exit_code == 0)
        .unwrap_or(false)
}

pub fn list_parley_branches(repo_path: &Path) -> Vec<String> {
    run_git(
        repo_path,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/parley/",
        ],
        false,
    )
    .ok()
    .filter(|r| r.exit_code == 0)
    .map(|r| {
        r.stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

fn should_skip_plain_dir_name(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".venv"
            | "venv"
            | "__pycache__"
            | "dist"
            | "build"
            | ".next"
            | ".turbo"
            | ".cache"
    )
}

/// Walk a non-Git (or 0-commit) workspace folder for `@file` completion, skipping heavy build
/// and VCS directories.
pub fn list_workspace_files(root: &Path, query: &str, limit: usize) -> Vec<String> {
    let q = query.trim().to_lowercase();
    let mut out = Vec::new();
    let cap = limit.min(10_000);
    fn walk(base: &Path, dir: &Path, q: &str, cap: usize, visited: &mut usize, out: &mut Vec<String>) {
        if out.len() >= cap || *visited >= 20_000 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut items: Vec<_> = entries.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for entry in items {
            if out.len() >= cap || *visited >= 20_000 {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                let name = entry.file_name();
                if should_skip_plain_dir_name(&name.to_string_lossy()) {
                    continue;
                }
                walk(base, &path, q, cap, visited, out);
            } else if ft.is_file() {
                *visited += 1;
                if let Ok(rel) = path.strip_prefix(base) {
                    let s = to_posix_string(rel);
                    if q.is_empty() || s.to_lowercase().contains(q) {
                        out.push(s);
                    }
                }
            }
        }
    }
    let mut visited = 0usize;
    walk(root, root, &q, cap, &mut visited, &mut out);
    out
}

pub fn list_tracked_files(repo_path: &Path, query: &str, limit: usize) -> Vec<String> {
    if let Ok(res) = run_git(repo_path, &["ls-files"], false) {
        if res.exit_code == 0 {
            let q = query.trim().to_lowercase();
            let tracked: Vec<String> = res
                .stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .filter(|l| q.is_empty() || l.to_lowercase().contains(&q))
                .take(limit)
                .map(str::to_string)
                .collect();
            if !tracked.is_empty() {
                return tracked;
            }
        }
    }
    list_workspace_files(repo_path, query, limit)
}

pub fn inspect_repo_live(repo_path: &Path, storage: &Storage) -> Result<RepoLiveState> {
    let resolved = validate_workspace_dir(repo_path)?;
    let resolved_str = resolved.to_string_lossy().to_string();
    let is_git = is_git_repo(&resolved);
    if !is_git {
        return Ok(RepoLiveState {
            path: resolved_str,
            current_branch: String::new(),
            head_sha: String::new(),
            is_dirty: false,
            dirty_count: 0,
            dirty_files: Vec::new(),
            parley_branches: Vec::new(),
            has_parley_toml: resolved.join(".parley.toml").is_file(),
            slots: Vec::new(),
            is_git_repo: false,
            has_commits: false,
        });
    }
    let has_commits = resolve_commit(&resolved, "HEAD").is_some();
    let dirty = get_dirty_files(&resolved).unwrap_or_default();
    Ok(RepoLiveState {
        path: resolved_str.clone(),
        current_branch: get_branch_or_symbolic(&resolved),
        head_sha: if has_commits {
            get_head_sha(&resolved)
        } else {
            String::new()
        },
        is_dirty: !dirty.is_empty(),
        dirty_count: dirty.len(),
        dirty_files: dirty.into_iter().take(50).collect(),
        parley_branches: if has_commits {
            list_parley_branches(&resolved)
        } else {
            Vec::new()
        },
        has_parley_toml: resolved.join(".parley.toml").is_file(),
        slots: storage.list_slots(Some(&resolved_str))?,
        is_git_repo: true,
        has_commits,
    })
}

/// Compute SHA-256 hashes for lockfiles at root or one level deep (e.g., `web/`).
pub fn compute_lockfile_hashes(
    worktree_path: &Path,
    lockfiles: &[String],
) -> BTreeMap<String, String> {
    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();
    for name in lockfiles {
        let root_f = worktree_path.join(name);
        if root_f.is_file() {
            candidates.insert(root_f);
        }
        if let Ok(entries) = std::fs::read_dir(worktree_path) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    let fname = entry.file_name();
                    let s = fname.to_string_lossy();
                    if s.starts_with('.') || matches!(s.as_ref(), "node_modules" | ".venv" | "target")
                    {
                        continue;
                    }
                    let sub_f = path.join(name);
                    if sub_f.is_file() {
                        candidates.insert(sub_f);
                    }
                }
            }
        }
    }

    let mut hashes = BTreeMap::new();
    for f in candidates {
        if let Ok(bytes) = std::fs::read(&f) {
            if let Ok(rel) = f.strip_prefix(worktree_path) {
                let mut hasher = Sha256::new();
                hasher.update(&bytes);
                hashes.insert(to_posix_string(rel), format!("{:x}", hasher.finalize()));
            }
        }
    }
    hashes
}

/// What a read-only snapshot worktree should contain.
#[derive(Debug, Clone)]
pub enum SnapshotBase {
    /// The main repository as the user sees it: `HEAD` plus uncommitted changes to tracked
    /// files and non-ignored untracked files.
    WorkingTree,
    /// A committed ref (e.g. a job branch under review), checked out detached.
    Ref(String),
}

/// A per-(repo, vendor) detached worktree that read-only turns (consult / review) run in, so
/// a vendor without an enforced read-only mode can never write into the user's repository.
#[derive(Debug, Clone)]
pub struct ReadonlySnapshot {
    pub path: PathBuf,
    /// Content fingerprint of every changed/untracked file right before the turn.
    baseline: BTreeMap<String, String>,
    /// Problems reproducing the working tree (overlay patch failed, files skipped, ...).
    pub warnings: Vec<String>,
}

const SNAPSHOT_UNTRACKED_MAX_FILES: usize = 500;
const SNAPSHOT_UNTRACKED_MAX_BYTES: u64 = 2 * 1024 * 1024;

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

const FINGERPRINT_MAX_BYTES: u64 = 50 * 1024 * 1024;

fn fingerprint_disk_entry(full_path: &Path) -> String {
    match std::fs::symlink_metadata(full_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "<missing>".to_string(),
        Err(_) => "<unreadable>".to_string(),
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return "<symlink>".to_string();
            }
            if meta.is_dir() {
                return "<dir>".to_string();
            }
            if meta.len() > FINGERPRINT_MAX_BYTES {
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                return format!("<large:{}:{mtime_ns}>", meta.len());
            }
            match std::fs::read(full_path) {
                Ok(bytes) => sha256_hex(&bytes),
                Err(_) => "<unreadable>".to_string(),
            }
        }
    }
}

/// Hash every file `git status` reports as changed or untracked (paths relative to `path`).
/// Preserves rename sources (`ORIG_PATH` in `-z` output) so direct-mode diffs and reverts
/// never lose renamed-away files.
pub(crate) fn worktree_fingerprint(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(res) = run_git(
        path,
        &["status", "--porcelain", "-z", "--untracked-files=all"],
        false,
    ) else {
        return out;
    };
    let mut entries = res.stdout.split('\0');
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let code = &entry[..2];
        let rel = &entry[3..];
        let is_rename = code.contains('R');
        let is_copy = code.contains('C');
        let orig_path = if is_rename || is_copy {
            // `-z` puts the rename/copy source in the next NUL-delimited field.
            entries.next()
        } else {
            None
        };
        if code == "??" && is_ignorable_agy_empty_dir(path, rel) {
            continue;
        }
        out.insert(rel.to_string(), fingerprint_disk_entry(&path.join(rel)));
        if is_rename {
            if let Some(orig) = orig_path.filter(|s| !s.is_empty()) {
                out.entry(orig.to_string())
                    .or_insert_with(|| fingerprint_disk_entry(&path.join(orig)));
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct PreparedWorktree {
    pub worktree_path: PathBuf,
    pub port: u16,
    pub branch_name: String,
    pub base_branch: String,
    pub installed_lockfiles: Vec<String>,
}

pub struct WorktreeManager {
    pub storage: Arc<Storage>,
}

impl WorktreeManager {
    pub fn new(storage: Arc<Storage>) -> Self {
        Self { storage }
    }

    pub fn worktree_path_for(config: &ParleyConfig, repo_path: &Path, vendor: &str) -> PathBuf {
        config.worktrees_dir().join(repo_slug(repo_path)).join(vendor)
    }

    pub fn ensure_slot(
        &self,
        config: &ParleyConfig,
        repo_path: &Path,
        vendor: &str,
        base_branch: &str,
        repo_cfg: &RepoConfig,
    ) -> Result<WorktreeSlot> {
        let resolved_repo = normalize_path(repo_path);
        let repo_str = resolved_repo.to_string_lossy().to_string();

        let existing = self.storage.get_slot(&repo_str, vendor)?;
        if let Some(slot) = &existing {
            if slot.quarantined {
                let repo_name = resolved_repo
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("repo");
                return Err(ParleyError::SlotQuarantined(format!(
                    "Worktree slot for ({}, {}) is quarantined by job {}: {}",
                    repo_name, vendor, slot.quarantine_job_id, slot.quarantine_reason
                )));
            }
        }

        let wt_path = Self::worktree_path_for(config, &resolved_repo, vendor);
        let port = config.port_for_vendor(vendor);

        if !wt_path.join(".git").exists() {
            if let Some(parent) = wt_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = run_git(&resolved_repo, &["worktree", "prune"], false);
            if wt_path.exists() {
                let _ = std::fs::remove_dir_all(&wt_path);
            }
            let wt_str = wt_path.to_string_lossy().to_string();
            run_git(
                &resolved_repo,
                &["worktree", "add", "--detach", &wt_str, base_branch],
                true,
            )?;
            self.copy_bootstrap_files(&resolved_repo, &wt_path, &repo_cfg.bootstrap_files);
            // A fresh checkout has no installed dependencies: record no lockfile as synced so
            // the first turn's sync installs them.
            return self.storage.upsert_slot(
                &repo_str,
                vendor,
                &wt_str,
                port,
                Some(BTreeMap::new()),
                Some(false),
                None,
                None,
            );
        }

        if let Some(slot) = existing {
            return Ok(slot);
        }

        let initial_hashes = compute_lockfile_hashes(&wt_path, &repo_cfg.lockfiles);
        let wt_str = wt_path.to_string_lossy().to_string();
        self.storage.upsert_slot(
            &repo_str,
            vendor,
            &wt_str,
            port,
            Some(initial_hashes),
            Some(false),
            None,
            None,
        )
    }

    fn copy_bootstrap_files(&self, repo_path: &Path, wt_path: &Path, rel_paths: &[String]) {
        let canonical_root = normalize_path(repo_path);
        let canonical_wt = normalize_path(wt_path);
        for rel in rel_paths {
            let trimmed = rel.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('/')
                || trimmed.starts_with('\\')
                || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':')
            {
                continue;
            }
            let rel_norm = trimmed.replace('\\', "/");
            let rel_p = Path::new(&rel_norm);
            if rel_p.is_absolute()
                || rel_p.components().any(|c| {
                    matches!(
                        c,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                continue;
            }
            let src_raw = canonical_root.join(rel_p);
            let Ok(src_meta) = std::fs::symlink_metadata(&src_raw) else {
                continue;
            };
            if src_meta.file_type().is_symlink() || !src_meta.is_file() {
                continue;
            }
            let src = normalize_path(&src_raw);
            if !src.starts_with(&canonical_root) || !src.is_file() {
                continue;
            }
            // Only copy gitignored files: tracked or non-ignored files would immediately dirty the
            // fresh worktree slot and block turns.
            let ignored = run_git(&canonical_root, &["check-ignore", "-q", "--", &rel_norm], false)
                .map(|r| r.exit_code == 0)
                .unwrap_or(false);
            if !ignored {
                continue;
            }
            let dst = canonical_wt.join(rel_p);
            if !dst.starts_with(&canonical_wt) {
                continue;
            }
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
                let parent_canon = normalize_path(parent);
                if !parent_canon.starts_with(&canonical_wt) {
                    continue;
                }
            }
            let _ = std::fs::copy(&src, &dst);
        }
    }

    pub fn readonly_snapshot_path_for(
        config: &ParleyConfig,
        repo_path: &Path,
        vendor: &str,
    ) -> PathBuf {
        config
            .worktrees_dir()
            .join(repo_slug(repo_path))
            .join(format!("{vendor}-readonly"))
    }

    /// Create or refresh the read-only snapshot worktree for `(repo, vendor)`.
    /// Callers hold the vendor lock, so one snapshot per vendor is never shared by two turns.
    pub fn prepare_readonly_snapshot(
        &self,
        config: &ParleyConfig,
        repo_path: &Path,
        vendor: &str,
        base: &SnapshotBase,
    ) -> Result<ReadonlySnapshot> {
        let repo = normalize_path(repo_path);
        let snap_path = Self::readonly_snapshot_path_for(config, &repo, vendor);
        let commit = match base {
            SnapshotBase::WorkingTree => "HEAD".to_string(),
            SnapshotBase::Ref(r) => r.clone(),
        };
        // Resolve in the main repository; worktrees share refs and objects.
        let sha = run_git(&repo, &["rev-parse", "--verify", &format!("{commit}^{{commit}}")], true)?
            .stdout
            .trim()
            .to_string();

        if snap_path.join(".git").exists() {
            run_git(&snap_path, &["reset", "--hard", "--quiet"], true)?;
            run_git(&snap_path, &["clean", "-fdq"], true)?;
            run_git(&snap_path, &["checkout", "--detach", "--force", "--quiet", &sha], true)?;
        } else {
            if let Some(parent) = snap_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = run_git(&repo, &["worktree", "prune"], false);
            if snap_path.exists() {
                let _ = std::fs::remove_dir_all(&snap_path);
            }
            let snap_str = snap_path.to_string_lossy().to_string();
            run_git(&repo, &["worktree", "add", "--detach", "--quiet", &snap_str, &sha], true)?;
        }

        let mut warnings = Vec::new();
        if matches!(base, SnapshotBase::WorkingTree) {
            self.overlay_working_tree(&repo, &snap_path, &mut warnings);
        }

        Ok(ReadonlySnapshot {
            baseline: worktree_fingerprint(&snap_path),
            path: snap_path,
            warnings,
        })
    }

    /// Reproduce the user's uncommitted state inside the snapshot: tracked changes as a patch
    /// (left uncommitted, so `git diff` there shows the same thing as in the repository) and
    /// non-ignored untracked files copied over.
    pub(crate) fn overlay_working_tree(&self, repo: &Path, snap: &Path, warnings: &mut Vec<String>) {
        if let Ok((exit_code, raw_patch, _)) = run_git_bytes(repo, &["diff", "HEAD", "--binary"], false) {
            if exit_code == 0 && !raw_patch.iter().all(|b| b.is_ascii_whitespace()) {
                let patch_path = snap.with_extension("overlay.patch");
                let applied = std::fs::write(&patch_path, &raw_patch)
                    .map_err(|e| e.to_string())
                    .and_then(|_| {
                        let p = patch_path.to_string_lossy().to_string();
                        run_git(snap, &["apply", "--binary", "--whitespace=nowarn", &p], true)
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    });
                let _ = std::fs::remove_file(&patch_path);
                if let Err(e) = applied {
                    warnings.push(format!(
                        "Uncommitted changes could not be reproduced in the read-only snapshot; the agent saw HEAD only ({e})"
                    ));
                }
            }
        }

        let Ok(untracked) = run_git(
            repo,
            &["ls-files", "--others", "--exclude-standard", "-z"],
            false,
        ) else {
            return;
        };
        let mut copied = 0usize;
        let mut skipped = 0usize;
        for rel in untracked.stdout.split('\0').filter(|s| !s.is_empty()) {
            let src = repo.join(rel);
            let Ok(meta) = std::fs::metadata(&src) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if copied >= SNAPSHOT_UNTRACKED_MAX_FILES || meta.len() > SNAPSHOT_UNTRACKED_MAX_BYTES {
                skipped += 1;
                continue;
            }
            let dst = snap.join(rel);
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&src, &dst).is_ok() {
                copied += 1;
            }
        }
        if skipped > 0 {
            warnings.push(format!(
                "{skipped} untracked file(s) were too large or too many to copy into the read-only snapshot"
            ));
        }
    }

    /// After a read-only turn: report every file the agent changed in the snapshot, then reset
    /// it. Returns the changed paths (empty when the agent stayed read-only).
    pub fn finish_readonly_snapshot(&self, snap: &ReadonlySnapshot) -> Vec<String> {
        let after = worktree_fingerprint(&snap.path);
        let mut touched: BTreeSet<String> = BTreeSet::new();
        for (rel, hash) in &after {
            if snap.baseline.get(rel) != Some(hash) {
                touched.insert(rel.clone());
            }
        }
        for rel in snap.baseline.keys() {
            if !after.contains_key(rel) {
                touched.insert(rel.clone());
            }
        }
        let _ = run_git(&snap.path, &["reset", "--hard", "--quiet"], false);
        let _ = run_git(&snap.path, &["clean", "-fdq"], false);
        touched.into_iter().collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prepare_branch_for_turn(
        &self,
        config: &ParleyConfig,
        repo_path: &Path,
        vendor: &str,
        branch_name: &str,
        base_branch: &str,
        is_new_job: bool,
        repo_cfg: &RepoConfig,
    ) -> Result<PreparedWorktree> {
        self.prepare_branch_for_turn_with_cancel(
            config,
            repo_path,
            vendor,
            branch_name,
            base_branch,
            is_new_job,
            repo_cfg,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn prepare_branch_for_turn_with_cancel(
        &self,
        config: &ParleyConfig,
        repo_path: &Path,
        vendor: &str,
        branch_name: &str,
        base_branch: &str,
        is_new_job: bool,
        repo_cfg: &RepoConfig,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<PreparedWorktree> {
        let slot = self.ensure_slot(config, repo_path, vendor, base_branch, repo_cfg)?;
        let wt_path = PathBuf::from(&slot.worktree_path);
        let port = slot.port;

        let dirty = get_dirty_files(&wt_path)?;
        if !dirty.is_empty() {
            return Err(ParleyError::Git(format!(
                "Worktree {} has unexpected uncommitted changes ({} entries). Inspect or clear before starting a new turn.",
                wt_path.display(),
                dirty.len()
            )));
        }

        // Decide by the branch, not by the turn number: a job whose first turn failed before
        // the branch was created (quarantined or dirty slot, bad base) is resumed as turn 2+
        // and still needs the branch created.
        let _ = is_new_job;
        if branch_exists(repo_path, branch_name) {
            run_git(&wt_path, &["switch", branch_name], true)?;
            // If the branch has no unmerged commits of its own (e.g. created by an earlier
            // read-only turn or already merged with `--keep-branch`), advance it to the current
            // `base_branch` so commits the user just made or merged are immediately visible.
            if branch_ahead_count_checked(repo_path, base_branch, branch_name).ok() == Some(0) {
                run_git(&wt_path, &["reset", "--hard", "--quiet", base_branch], true)?;
            }
        } else {
            run_git(&wt_path, &["switch", "-c", branch_name, base_branch], true)?;
        }

        let installed = self.sync_lockfiles_if_changed(
            repo_path,
            vendor,
            &wt_path,
            &slot.lockfile_hashes,
            repo_cfg,
            port,
            cancel,
        )?;

        Ok(PreparedWorktree {
            worktree_path: wt_path,
            port,
            branch_name: branch_name.to_string(),
            base_branch: base_branch.to_string(),
            installed_lockfiles: installed,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn sync_lockfiles_if_changed(
        &self,
        repo_path: &Path,
        vendor: &str,
        wt_path: &Path,
        old_hashes: &BTreeMap<String, String>,
        repo_cfg: &RepoConfig,
        port: u16,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Vec<String>> {
        // Never run unsandboxed package-manager installs unless the repository explicitly declared
        // trusted `install_cmds` in `.parley.toml` (gated by `RepoConfig::load_for_run`).
        if repo_cfg.install_cmds.is_empty() {
            return Ok(Vec::new());
        }
        let new_hashes = compute_lockfile_hashes(wt_path, &repo_cfg.lockfiles);
        let changed: Vec<String> = new_hashes
            .iter()
            .filter(|(rel, h)| old_hashes.get(*rel) != Some(*h))
            .map(|(rel, _)| rel.clone())
            .collect();
        if changed.is_empty() {
            return Ok(Vec::new());
        }

        let mut env: HashMap<String, String> = std::env::vars().collect();
        set_env_key_canonical(&mut env, "NO_PROXY", "127.0.0.1,localhost,::1".to_string());
        set_env_key_canonical(&mut env, "GIT_TERMINAL_PROMPT", "0".to_string());

        // Lockfiles recorded as synced afterwards: unchanged ones, installed ones, and ones no
        // install command applies to. A failed install keeps the old hash so the next turn retries.
        let mut synced: BTreeMap<String, String> = new_hashes
            .iter()
            .filter(|(rel, _)| !changed.contains(rel))
            .map(|(rel, h)| (rel.clone(), h.clone()))
            .collect();
        let keep_old = |rel: &String, synced: &mut BTreeMap<String, String>| {
            if let Some(old) = old_hashes.get(rel) {
                synced.insert(rel.clone(), old.clone());
            }
        };

        let mut installed = Vec::new();
        for rel in &changed {
            let lf_path = wt_path.join(rel);
            let lf_dir = lf_path.parent().unwrap_or(wt_path);
            let lf_name = lf_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");

            let custom_cmd = repo_cfg
                .install_cmds
                .get(rel)
                .or_else(|| repo_cfg.install_cmds.get(lf_name));

            let proc_cmd = if let Some(cmd_str) = custom_cmd {
                ProcessCommand::Shell(cmd_str.clone())
            } else {
                // No trusted custom install command applies to this lockfile: do not run implicit
                // unsandboxed package managers (`npm ci`, `uv sync`, etc.).
                synced.insert(rel.clone(), new_hashes[rel].clone());
                continue;
            };

            let ok = run_process_in_job(RunProcessOptions {
                cmd: proc_cmd,
                cwd: lf_dir,
                env: &env,
                stdin_text: None,
                timeout_sec: 300.0,
                log_path: None,
                cancel: cancel.clone(),
                on_stdout_line: None,
            })
            .map(|res| res.exit_code == 0 && !res.timed_out && !res.cancelled)
            .unwrap_or(false);
            if ok {
                installed.push(rel.clone());
                synced.insert(rel.clone(), new_hashes[rel].clone());
            } else {
                keep_old(rel, &mut synced);
            }
        }

        let repo_str = normalize_path(repo_path).to_string_lossy().to_string();
        let wt_str = wt_path.to_string_lossy().to_string();
        self.storage.upsert_slot(
            &repo_str,
            vendor,
            &wt_str,
            port,
            Some(synced),
            None,
            None,
            None,
        )?;

        Ok(installed)
    }

    pub fn get_diff_stat(
        &self,
        repo_or_wt: &Path,
        base_branch: &str,
        target_ref: &str,
    ) -> String {
        let range = format!("{base_branch}...{target_ref}");
        run_git(repo_or_wt, &["diff", "--stat", &range], false)
            .map(|r| r.stdout.trim().to_string())
            .unwrap_or_default()
    }

    pub fn get_diff_text(
        &self,
        repo_or_wt: &Path,
        base_branch: &str,
        target_ref: &str,
        max_chars: usize,
    ) -> (String, bool) {
        let range = format!("{base_branch}...{target_ref}");
        let text = run_git(repo_or_wt, &["diff", &range], false)
            .map(|r| r.stdout)
            .unwrap_or_default();
        if text.chars().count() > max_chars {
            let truncated: String = text.chars().take(max_chars).collect();
            (truncated, true)
        } else {
            (text, false)
        }
    }

    pub fn get_structured_diff(
        &self,
        repo_or_wt: &Path,
        base_branch: &str,
        target_ref: &str,
        max_chars: usize,
    ) -> StructuredDiff {
        let (text, truncated) = self.get_diff_text(repo_or_wt, base_branch, target_ref, max_chars);
        let mut parsed = parse_unified_diff(&text, 2000);
        parsed.base_branch = base_branch.to_string();
        parsed.target_ref = target_ref.to_string();
        parsed.truncated = truncated;
        parsed
    }

    /// Non-destructive dry-run merge conflict check using `git merge-tree --write-tree`.
    pub fn preview_merge(&self, repo_path: &Path, branch_name: &str) -> Result<MergePreview> {
        self.preview_merge_into(repo_path, branch_name, "")
    }

    /// Like [`Self::preview_merge`], also checking that the main repository still has the
    /// job's base branch checked out (the merge lands on whatever is checked out).
    pub fn preview_merge_into(
        &self,
        repo_path: &Path,
        branch_name: &str,
        base_branch: &str,
    ) -> Result<MergePreview> {
        if !branch_exists(repo_path, branch_name) {
            return Err(ParleyError::Git(format!(
                "Branch {branch_name} does not exist."
            )));
        }
        self.preview_merge_ref_into(repo_path, branch_name, branch_name, base_branch)
    }

    /// Like [`Self::preview_merge_into`] for any commit-ish `merge_ref` (e.g. one turn's commit
    /// on a branch that has later turns too); `label` names it in the result (the branch).
    pub fn preview_merge_ref_into(
        &self,
        repo_path: &Path,
        merge_ref: &str,
        label: &str,
        base_branch: &str,
    ) -> Result<MergePreview> {
        let dirty = get_dirty_files(repo_path)?;
        let current_branch = get_current_branch(repo_path)?;
        let on_base_branch = !base_branch_mismatch(repo_path, &current_branch, base_branch);
        if resolve_commit(repo_path, merge_ref).is_none() {
            return Err(ParleyError::Git(format!("{label} ({merge_ref}) does not exist.")));
        }
        let branch_name = label;

        let res = run_git(
            repo_path,
            &["merge-tree", "--write-tree", "--name-only", "HEAD", merge_ref],
            false,
        )?;
        let has_conflicts = res.exit_code != 0;
        let mut conflict_files: Vec<String> = Vec::new();
        if has_conflicts {
            let lines: Vec<&str> = res
                .stdout
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            for ln in lines.iter().skip(1) {
                if ln.starts_with("CONFLICT ") || ln.starts_with("Auto-merging ") {
                    continue;
                }
                let s = (*ln).to_string();
                if !conflict_files.contains(&s) {
                    conflict_files.push(s);
                }
            }
        }

        let main_is_clean = dirty.is_empty();
        Ok(MergePreview {
            target_branch: current_branch,
            branch_name: branch_name.to_string(),
            base_branch: base_branch.to_string(),
            on_base_branch,
            main_is_clean,
            dirty_files: dirty.into_iter().take(30).collect(),
            has_conflicts,
            conflict_files,
            can_merge: main_is_clean && !has_conflicts && on_base_branch,
        })
    }

    /// Merge `branch_name` into the main repository's checked-out branch, which must be the
    /// job's `base_branch` when that names a branch.
    pub fn merge_branch_into_main(
        &self,
        repo_path: &Path,
        branch_name: &str,
        base_branch: &str,
        no_ff: bool,
    ) -> Result<MergeResult> {
        self.merge_ref_into_main(repo_path, branch_name, branch_name, base_branch, no_ff)
    }

    /// Like [`Self::merge_branch_into_main`] for any commit-ish `merge_ref` (e.g. one turn's
    /// commit on a branch that has later turns too); `label` names it (the branch).
    pub fn merge_ref_into_main(
        &self,
        repo_path: &Path,
        merge_ref: &str,
        label: &str,
        base_branch: &str,
        no_ff: bool,
    ) -> Result<MergeResult> {
        let branch_name = label;
        let current = get_current_branch(repo_path)?;
        if base_branch_mismatch(repo_path, &current, base_branch) {
            return Err(ParleyError::Conflict(format!(
                "The main repository has `{current}` checked out, but this job was based on `{base_branch}`. \
                 Switch to `{base_branch}` before merging."
            )));
        }
        let dirty = get_dirty_files(repo_path)?;
        if !dirty.is_empty() {
            let sample: Vec<&str> = dirty.iter().take(15).map(String::as_str).collect();
            return Err(ParleyError::Git(format!(
                "Main repository {} is dirty ({} uncommitted items). Commit or stash changes before merging.\n{}",
                repo_path.display(),
                dirty.len(),
                sample.join("\n")
            )));
        }
        let exists = if merge_ref == branch_name {
            branch_exists(repo_path, branch_name)
        } else {
            resolve_commit(repo_path, merge_ref).is_some()
        };
        if !exists {
            return Err(ParleyError::Git(format!(
                "Branch {branch_name} does not exist."
            )));
        }

        let msg = format!("Merge {branch_name} via Parley");
        let args: Vec<&str> = if no_ff {
            vec!["merge", "--no-ff", "-m", &msg, merge_ref]
        } else {
            vec!["merge", "--no-edit", merge_ref]
        };

        let res = run_git_with_fallback_identity(repo_path, &args, false)?;
        if res.exit_code != 0 {
            let unmerged_files: Vec<String> =
                run_git(repo_path, &["diff", "--name-only", "--diff-filter=U"], false)
                    .ok()
                    .filter(|r| r.exit_code == 0)
                    .map(|r| {
                        r.stdout
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
            let merge_in_progress =
                run_git(repo_path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"], false)
                    .map(|r| r.exit_code == 0)
                    .unwrap_or(false);
            let combined_conflict = !unmerged_files.is_empty()
                || res.stdout.contains("CONFLICT (")
                || res.stderr.contains("CONFLICT (")
                || res.stdout.contains("Automatic merge failed");

            if merge_in_progress {
                let _ = run_git(repo_path, &["merge", "--abort"], false);
            }

            let cur = get_current_branch(repo_path).unwrap_or_else(|_| "HEAD".to_string());
            let detail = if !res.stderr.trim().is_empty() {
                res.stderr.trim()
            } else {
                res.stdout.trim()
            };

            if combined_conflict {
                let files_note = if unmerged_files.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", unmerged_files.join(", "))
                };
                return Err(ParleyError::Git(format!(
                    "Merge conflict merging {branch_name} into {cur}{files_note}; aborted cleanly:\n{detail}"
                )));
            }

            return Err(ParleyError::Git(format!(
                "git merge {branch_name} into {cur} failed (rc={}):\n{detail}",
                res.exit_code
            )));
        }

        let merge_sha = run_git(repo_path, &["rev-parse", "HEAD"], true)?
            .stdout
            .trim()
            .to_string();

        Ok(MergeResult {
            merged: true,
            merge_commit: merge_sha,
            branch: branch_name.to_string(),
            branch_deleted: false,
            warnings: Vec::new(),
            cleanup: None,
        })
    }

    /// Delete a merged job branch. The vendor slot that ran the job usually still has it
    /// checked out (git refuses to delete such a branch), so detach the slot first when given.
    /// Callers pass `slot_worktree` only while holding that vendor's lock.
    pub fn delete_merged_branch(
        &self,
        repo_path: &Path,
        branch_name: &str,
        slot_worktree: Option<&Path>,
    ) -> std::result::Result<(), String> {
        if let Some(wt) = slot_worktree {
            detach_worktree_from_branch(wt, branch_name).map_err(|e| e.to_string())?;
        }
        run_git(repo_path, &["branch", "-d", branch_name], true)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// True when `base_branch` names a branch and a different one is checked out. A job started
/// from a detached HEAD records a commit sha instead; there is no branch to compare against.
fn base_branch_mismatch(repo_path: &Path, current: &str, base_branch: &str) -> bool {
    let base = base_branch.trim();
    !base.is_empty() && current != base && branch_exists(repo_path, base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_tmp_repo() -> TempDir {
        let tmp = TempDir::new().unwrap();
        run_git(tmp.path(), &["init", "-q", "-b", "main"], true).unwrap();
        run_git(tmp.path(), &["config", "user.name", "Test"], true).unwrap();
        run_git(tmp.path(), &["config", "user.email", "t@t.local"], true).unwrap();
        tmp
    }

    #[test]
    fn is_readonly_git_args_covers_plumbing_readers() {
        assert!(is_readonly_git_args(&["cat-file", "--batch-check"]));
        assert!(is_readonly_git_args(&["ls-tree", "-r", "HEAD"]));
        assert!(is_readonly_git_args(&["diff-tree", "--no-commit-id", "HEAD"]));
        assert!(is_readonly_git_args(&["-c", "log.diffMerges=first-parent", "log", "--stdin"]));
        assert!(is_readonly_git_args(&["rev-list", "--stdin"]));
        assert!(is_readonly_git_args(&["for-each-ref"]));
        assert!(!is_readonly_git_args(&["commit", "-m", "x"]));
    }

    #[test]
    fn run_git_injects_no_textconv_on_diff_and_log() {
        let tmp = init_tmp_repo();
        let marker = tmp.path().join("textconv_ran.txt");
        // Configure a textconv driver that would both mask blob content and leave a marker.
        let cmd = format!("echo MASKED_BY_TEXTCONV && echo ran > \"{}\"", marker.display());
        run_git(tmp.path(), &["config", "diff.mask.textconv", &cmd], true).unwrap();
        std::fs::write(tmp.path().join(".gitattributes"), "secret.txt diff=mask\n").unwrap();
        std::fs::write(tmp.path().join("secret.txt"), "REAL_CONTENT_LINE\n").unwrap();
        run_git(tmp.path(), &["add", ".gitattributes", "secret.txt"], true).unwrap();
        run_git(tmp.path(), &["commit", "-q", "-m", "initial"], true).unwrap();
        let sha = run_git(tmp.path(), &["rev-parse", "HEAD"], true)
            .unwrap()
            .stdout
            .trim()
            .to_string();

        // Modify working tree and inspect via `git diff` -> must bypass textconv.
        std::fs::write(tmp.path().join("secret.txt"), "REAL_CONTENT_LINE\nSECOND_REAL_LINE\n")
            .unwrap();
        let diff_out = run_git(tmp.path(), &["diff", "--no-color", "-U0"], true).unwrap();
        assert!(diff_out.stdout.contains("+SECOND_REAL_LINE"), "{}", diff_out.stdout);
        assert!(!diff_out.stdout.contains("MASKED_BY_TEXTCONV"), "{}", diff_out.stdout);

        // Inspect commit via `git log -p --stdin` -> must also bypass textconv.
        let log_out = run_git_with_stdin(
            tmp.path(),
            &["log", "--no-walk=unsorted", "--stdin", "--format=", "-p", "--no-color", "-U0"],
            format!("{sha}\n").as_bytes(),
        )
        .unwrap();
        assert_eq!(log_out.exit_code, 0, "{}", log_out.stderr);
        assert!(log_out.stdout.contains("+REAL_CONTENT_LINE"), "{}", log_out.stdout);
        assert!(!log_out.stdout.contains("MASKED_BY_TEXTCONV"), "{}", log_out.stdout);
        assert!(!marker.exists(), "textconv command must never execute");
    }

    #[test]
    fn run_git_with_stdin_handles_large_payload_and_bytes_preserves_binary() {
        let tmp = init_tmp_repo();
        std::fs::write(tmp.path().join("bin.dat"), b"abc\x00\xff\xfeEND").unwrap();
        run_git(tmp.path(), &["add", "bin.dat"], true).unwrap();
        run_git(tmp.path(), &["commit", "-q", "-m", "c1"], true).unwrap();
        let c1 = run_git(tmp.path(), &["rev-parse", "HEAD"], true)
            .unwrap()
            .stdout
            .trim()
            .to_string();
        std::fs::write(tmp.path().join("next.txt"), "hello\n").unwrap();
        run_git(tmp.path(), &["add", "next.txt"], true).unwrap();
        run_git(tmp.path(), &["commit", "-q", "-m", "c2"], true).unwrap();
        let c2 = run_git(tmp.path(), &["rev-parse", "HEAD"], true)
            .unwrap()
            .stdout
            .trim()
            .to_string();

        // >200 KB stdin payload to verify no pipe deadlock on Windows.
        let mut big = format!("{c2}\n^{c1}\n");
        for i in 0..5000u32 {
            big.push_str(&format!("^{i:040x}\n"));
        }
        let rev = run_git_with_stdin(
            tmp.path(),
            &["rev-list", "--ignore-missing", "--stdin"],
            big.as_bytes(),
        )
        .unwrap();
        assert_eq!(rev.exit_code, 0, "{}", rev.stderr);
        assert_eq!(rev.stdout.trim(), c2);

        // Raw byte-preserving cat-file --batch.
        let blob_oid = run_git(tmp.path(), &["rev-parse", &format!("{c1}:bin.dat")], true)
            .unwrap()
            .stdout
            .trim()
            .to_string();
        let (rc, raw, err) = run_git_bytes_with_stdin(
            tmp.path(),
            &["cat-file", "--batch"],
            format!("{blob_oid}\n").as_bytes(),
        )
        .unwrap();
        assert_eq!(rc, 0, "{err}");
        let header = format!("{blob_oid} blob 9\n");
        assert!(raw.starts_with(header.as_bytes()));
        assert_eq!(&raw[header.len()..header.len() + 9], b"abc\x00\xff\xfeEND");
    }

    #[test]
    fn normalize_no_index_diff_headers_rewrites_dot_prefix_and_preserves_raw_bytes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"diff --git a/./- b/./-\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/./-\n@@ -0,0 +1 @@\n+",
        );
        raw.extend_from_slice(&[0xC4, 0xE3, 0xFF, 0xFE, b'\n']);
        let norm = normalize_no_index_diff_headers(&raw, "-", true);
        let expected_prefix = b"diff --git a/- b/-\nnew file mode 100644\nindex 0000000..1111111\n--- /dev/null\n+++ b/-\n@@ -0,0 +1 @@\n+";
        assert!(norm.starts_with(expected_prefix));
        assert_eq!(&norm[expected_prefix.len()..], &[0xC4, 0xE3, 0xFF, 0xFE, b'\n']);

        let alt = b"diff --git a//dev/null b/foo.txt\nnew file mode 100644\n--- /dev/null\n+++ b/foo.txt\n@@ -0,0 +1 @@\n+ok\n";
        let alt_norm = normalize_no_index_diff_headers(alt, "foo.txt", false);
        assert!(alt_norm.starts_with(b"diff --git a/foo.txt b/foo.txt\n"));
    }

    #[test]
    fn list_dirty_worktree_files_preserves_spaces_and_handles_renames() {
        let tmp = init_tmp_repo();
        std::fs::write(tmp.path().join("old name.txt"), "alpha\nbeta\ngamma\n").unwrap();
        std::fs::write(tmp.path().join("space file.txt"), "v1\n").unwrap();
        run_git(tmp.path(), &["add", "-A"], true).unwrap();
        run_git(tmp.path(), &["commit", "-q", "-m", "init"], true).unwrap();

        assert!(list_dirty_worktree_files(tmp.path()).unwrap().is_empty());

        // Rename with spaces + modify renamed file + modify file with spaces + untracked file with spaces.
        run_git(tmp.path(), &["mv", "old name.txt", "new name.txt"], true).unwrap();
        std::fs::write(tmp.path().join("new name.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
        std::fs::write(tmp.path().join("space file.txt"), "v2\n").unwrap();
        std::fs::write(tmp.path().join("untracked with space.txt"), "u\n").unwrap();
        std::fs::create_dir_all(tmp.path().join(".gemini").join("skills")).unwrap();

        let dirty = list_dirty_worktree_files(tmp.path()).unwrap();
        assert_eq!(dirty.len(), 3, "unexpected dirty list: {dirty:?}");
        assert!(dirty.contains(&"new name.txt".to_string()), "{dirty:?}");
        assert!(dirty.contains(&"space file.txt".to_string()), "{dirty:?}");
        assert!(
            dirty.contains(&"untracked with space.txt".to_string()),
            "{dirty:?}"
        );
        // Ensure rename source `old name.txt` was consumed rather than sliced into ` name.txt`.
        assert!(!dirty.iter().any(|p| p.contains("old name") || p.starts_with(' ')));
    }

    #[test]
    fn export_dirty_worktree_patch_handles_unborn_head_and_oversized_file_note() {
        let tmp = init_tmp_repo();
        let out_dir = TempDir::new().unwrap();
        let patch_path = out_dir.path().join("nested").join("unborn.patch");

        // Clean unborn repo: must return Ok(false) and not create patch_path.
        assert!(!export_dirty_worktree_patch(tmp.path(), &patch_path).unwrap());
        assert!(!patch_path.exists());

        // Stage a file, modify it further unstaged, and add a >20 MiB untracked file.
        std::fs::write(tmp.path().join("staged.txt"), "v1\n").unwrap();
        run_git(tmp.path(), &["add", "staged.txt"], true).unwrap();
        std::fs::write(tmp.path().join("staged.txt"), "v2\n").unwrap();
        let big_file = std::fs::File::create(tmp.path().join("huge.bin")).unwrap();
        big_file.set_len(EXPORT_PATCH_UNTRACKED_MAX_BYTES + 1).unwrap();
        drop(big_file);

        assert!(export_dirty_worktree_patch(tmp.path(), &patch_path).unwrap());
        assert!(patch_path.is_file());
        let patch_text = String::from_utf8_lossy(&std::fs::read(&patch_path).unwrap()).into_owned();
        assert!(
            patch_text.contains("# [parley] Skipped untracked file (> 20 MiB"),
            "missing oversized file header note: {patch_text}"
        );
        assert!(patch_text.contains("huge.bin"), "{patch_text}");

        // Reset unborn repo and verify `git apply --binary` restores `staged.txt` to v2.
        assert_eq!(reset_and_clean_worktree(tmp.path()).unwrap(), None);
        assert!(!tmp.path().join("staged.txt").exists());
        assert!(!tmp.path().join("huge.bin").exists());
        let p_str = patch_path.to_string_lossy().to_string();
        run_git(tmp.path(), &["apply", "--binary", "--whitespace=nowarn", &p_str], true).unwrap();
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("staged.txt"))
                .unwrap()
                .replace("\r\n", "\n"),
            "v2\n"
        );
    }
}
