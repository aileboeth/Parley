use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tempfile::TempDir;

use parley_core::config::{ParleyConfig, RepoConfig};
use parley_core::diff_parser::parse_unified_diff;
use parley_core::git_ops::{
    build_local_git_env, build_seat_env, delete_branch_if_exists, detach_worktree_from_branch,
    get_dirty_files, is_ignorable_agy_empty_dir, run_git, run_git_with_fallback_identity,
    wait_for_index_lock_with_budget, IndexLockWaitOutcome, WorktreeManager,
};
use parley_core::models::DiffLineKind;
use parley_core::safety::stage_scan_and_commit;
use parley_core::storage::Storage;
use parley_core::win_job::{
    run_process_in_job, ProcessCommand, RunProcessOptions, EXIT_STREAM_DRAIN_MS,
};

fn init_test_repo(dir: &Path) {
    run_git(dir, &["init", "-b", "main"], true).unwrap();
    run_git(dir, &["config", "user.name", "Parley Test"], true).unwrap();
    run_git(dir, &["config", "user.email", "test@parley.local"], true).unwrap();
    std::fs::write(dir.join(".gitignore"), "ignored_cache/\n").unwrap();
    std::fs::write(dir.join("app.txt"), "line1\nline2\nline3\n").unwrap();
    run_git(dir, &["add", "-A"], true).unwrap();
    run_git(dir, &["commit", "-m", "initial commit"], true).unwrap();
}

#[test]
fn diff_parser_preserves_triple_dash_and_plus_lines_inside_hunk() {
    // Regression test for e016bef: deleting `-- comment` produces `--- comment` inside hunk;
    // adding `++ counter` produces `+++ counter`. Neither may be dropped as file headers.
    let unified = "\
diff --git a/sample.sql b/sample.sql
index 1111111..2222222 100644
--- a/sample.sql
+++ b/sample.sql
@@ -1,3 +1,3 @@
 SELECT 1;
--- old comment
+++ new line
 SELECT 2;
";
    let parsed = parse_unified_diff(unified, 2000);
    assert_eq!(parsed.total_files, 1);
    assert_eq!(parsed.total_additions, 1);
    assert_eq!(parsed.total_deletions, 1);
    let lines = &parsed.files[0].hunks[0].lines;
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0].kind, DiffLineKind::Ctx);
    assert_eq!(lines[0].old_no, Some(1));
    assert_eq!(lines[0].new_no, Some(1));
    assert_eq!(lines[1].kind, DiffLineKind::Del);
    assert_eq!(lines[1].old_no, Some(2));
    assert_eq!(lines[1].text, "-- old comment");
    assert_eq!(lines[2].kind, DiffLineKind::Add);
    assert_eq!(lines[2].new_no, Some(2));
    assert_eq!(lines[2].text, "++ new line");
    assert_eq!(lines[3].kind, DiffLineKind::Ctx);
    assert_eq!(lines[3].old_no, Some(3));
    assert_eq!(lines[3].new_no, Some(3));
}

#[test]
fn safety_guard_blocks_env_and_secrets_preserves_ignored_files() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    // Ignored cache dir must survive safety reset (never `git clean -fdx`!)
    let ignored_dir = repo.join("ignored_cache");
    std::fs::create_dir_all(&ignored_dir).unwrap();
    std::fs::write(ignored_dir.join("keep.bin"), b"precious-build-cache").unwrap();

    // Stage a sensitive .env and a leaked key in code
    std::fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
    std::fs::write(
        repo.join("leak.txt"),
        "token = \"sk-ant-1234567890abcdefghij12345\"\n",
    )
    .unwrap();
    let job_dir = tmp.path().join("job_dir");
    let cfg = RepoConfig::default();

    let verdict = stage_scan_and_commit(
        &repo,
        "j_sec01",
        1,
        "codex",
        false,
        &cfg,
        &["allowed/".to_string()],
        &job_dir,
    )
    .unwrap();

    assert!(!verdict.passed);
    assert!(verdict.has_changes);
    assert!(verdict.worktree_reset_ok);
    assert!(verdict
        .hard_blocks
        .iter()
        .any(|b| b.contains("Sensitive file staged: .env")));
    assert!(verdict
        .hard_blocks
        .iter()
        .any(|b| b.contains("openai_or_anthropic_key")));
    assert!(Path::new(&verdict.blocked_patch_path).is_file());
    assert!(!repo.join(".env").exists());
    assert!(!repo.join("leak.txt").exists());
    assert!(
        ignored_dir.join("keep.bin").is_file(),
        "Ignored cache files must NEVER be wiped by safety reset"
    );
}

#[test]
fn safety_guard_allows_env_example_and_warns_out_of_scope() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    std::fs::write(repo.join(".env.example"), "API_URL=http://localhost\n").unwrap();
    let job_dir = tmp.path().join("job_dir");
    let cfg = RepoConfig::default();

    let verdict = stage_scan_and_commit(
        &repo,
        "j_ok01",
        1,
        "claude",
        false,
        &cfg,
        &["src/**".to_string()],
        &job_dir,
    )
    .unwrap();

    assert!(verdict.passed);
    assert!(verdict.has_changes);
    assert!(!verdict.commit_sha.is_empty());
    assert_eq!(verdict.warnings.len(), 1);
    assert!(verdict.warnings[0].contains(".env.example"));
}

#[test]
fn fresh_slot_installs_dependencies_and_failed_installs_retry() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);
    std::fs::write(repo.join("deps.lock"), "dep-a 1.0\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git(&repo, &["commit", "-m", "lockfile"], true).unwrap();

    let ok_log = tmp.path().join("ok_installs.txt");
    let fail_log = tmp.path().join("failed_installs.txt");
    let mut ok_cfg = RepoConfig::default();
    ok_cfg.lockfiles = vec!["deps.lock".to_string()];
    // Unquoted on purpose (temp paths have no spaces); quoting is covered separately.
    ok_cfg
        .install_cmds
        .insert("deps.lock".to_string(), format!("echo x>>{}", ok_log.display()));
    let mut fail_cfg = ok_cfg.clone();
    fail_cfg.install_cmds.insert(
        "deps.lock".to_string(),
        format!("echo x>>{} & exit 1", fail_log.display()),
    );
    let lines = |p: &Path| {
        std::fs::read_to_string(p)
            .map(|s| s.lines().count())
            .unwrap_or(0)
    };

    // A brand-new slot has no dependencies installed: the first turn installs them once.
    let first = wm
        .prepare_branch_for_turn(&cfg, &repo, "codex", "parley/j_dep1", "main", true, &ok_cfg)
        .unwrap();
    assert_eq!(first.installed_lockfiles, vec!["deps.lock".to_string()]);
    let again = wm
        .prepare_branch_for_turn(&cfg, &repo, "codex", "parley/j_dep1", "main", false, &ok_cfg)
        .unwrap();
    assert!(again.installed_lockfiles.is_empty());
    assert_eq!(lines(&ok_log), 1);

    // A failed install is not recorded as synced, so every turn retries it.
    for _ in 0..2 {
        let prep = wm
            .prepare_branch_for_turn(&cfg, &repo, "agy", "parley/j_dep2", "main", true, &fail_cfg)
            .unwrap();
        assert!(prep.installed_lockfiles.is_empty());
    }
    assert_eq!(lines(&fail_log), 2);
}

#[test]
fn worktree_push_is_blocked_non_invasively_and_merge_preview_detects_conflicts() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("parley-home");
    let cfg = ParleyConfig::new(home.clone());
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let bare = tmp.path().join("remote.git");
    std::fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare"], true).unwrap();

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);
    run_git(
        &repo,
        &["remote", "add", "origin", &bare.to_string_lossy()],
        true,
    )
    .unwrap();

    let repo_cfg = RepoConfig::default();
    let prep = wm
        .prepare_branch_for_turn(&cfg, &repo, "codex", "parley/j_wt1", "main", true, &repo_cfg)
        .unwrap();

    // Commit a change in worktree
    std::fs::write(prep.worktree_path.join("app.txt"), "line1\nfrom-codex\nline3\n").unwrap();
    run_git(&prep.worktree_path, &["add", "-A"], true).unwrap();
    run_git(&prep.worktree_path, &["commit", "-m", "codex edit"], true).unwrap();

    // Attempt `git push` using Parley seat env -> MUST be rejected by global hooksPath
    let seat_env = build_seat_env(&cfg.hooks_dir(), "codex", 18200, None).unwrap();
    let push_res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Argv(vec![
            "git".to_string(),
            "push".to_string(),
            "origin".to_string(),
            "parley/j_wt1".to_string(),
        ]),
        cwd: &prep.worktree_path,
        env: &seat_env,
        stdin_text: None,
        timeout_sec: 15.0,
        log_path: None,
        cancel: None,
        on_stdout_line: None,
    })
    .unwrap();
    assert_ne!(push_res.exit_code, 0, "Seat git push must be blocked");
    assert!(
        push_res.stderr_text.contains("git push is blocked"),
        "stderr was: {}",
        push_res.stderr_text
    );
    // Main repo's own .git/hooks/pre-push must NOT have been touched
    assert!(!repo.join(".git").join("hooks").join("pre-push").exists());

    // Clean merge preview succeeds
    let preview_ok = wm.preview_merge(&repo, "parley/j_wt1").unwrap();
    assert!(preview_ok.can_merge);
    assert!(!preview_ok.has_conflicts);

    // Introduce conflicting commit on main
    std::fs::write(repo.join("app.txt"), "line1\nfrom-main\nline3\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git(&repo, &["commit", "-m", "main conflicting edit"], true).unwrap();

    let preview_conflict = wm.preview_merge(&repo, "parley/j_wt1").unwrap();
    assert!(!preview_conflict.can_merge);
    assert!(preview_conflict.has_conflicts);
    assert!(preview_conflict.conflict_files.contains(&"app.txt".to_string()));
    // Main repo working tree stays 100% clean after preview_merge
    assert!(parley_core::git_ops::get_dirty_files(&repo).unwrap().is_empty());
}

#[test]
fn win_job_cancels_process_tree_cleanly() {
    let tmp = TempDir::new().unwrap();
    let env: HashMap<String, String> = std::env::vars().collect();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_trigger = cancel.clone();

    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(250));
        cancel_trigger.store(true, Ordering::SeqCst);
    });

    #[cfg(windows)]
    let script = "ping -n 15 127.0.0.1 > nul".to_string();
    #[cfg(not(windows))]
    let script = "sleep 15".to_string();

    let res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Shell(script),
        cwd: tmp.path(),
        env: &env,
        stdin_text: None,
        timeout_sec: 20.0,
        log_path: None,
        cancel: Some(cancel),
        on_stdout_line: None,
    })
    .unwrap();

    assert!(res.cancelled);
    assert!(!res.timed_out, "a cancel is not a timeout");
    assert!(res.duration_sec < 5.0, "Process tree should terminate rapidly on cancel");
}

#[cfg(windows)]
#[test]
fn shell_commands_keep_their_quotes() {
    // test_cmd / install_cmds go through cmd.exe; inner quotes must survive (`pytest -k "a or b"`,
    // paths with spaces).
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("dir with space");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.txt");
    let env: HashMap<String, String> = std::env::vars().collect();
    let res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Shell(format!(
            "echo hello \"quoted arg\"> \"{}\" && type \"{}\"",
            out.display(),
            out.display()
        )),
        cwd: tmp.path(),
        env: &env,
        stdin_text: None,
        timeout_sec: 20.0,
        log_path: None,
        cancel: None,
        on_stdout_line: None,
    })
    .unwrap();
    assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
    assert_eq!(
        std::fs::read_to_string(&out).unwrap().trim(),
        "hello \"quoted arg\""
    );
    assert!(res.stdout_lines.iter().any(|l| l.contains("hello \"quoted arg\"")));
}

#[test]
fn git_merge_non_conflict_error_does_not_misreport_merge_conflict() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    // Create a clean non-conflicting branch.
    run_git(&repo, &["switch", "-c", "parley/clean-feat"], true).unwrap();
    std::fs::write(repo.join("feature.txt"), "clean feature\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git(&repo, &["commit", "-m", "add feature"], true).unwrap();
    run_git(&repo, &["switch", "main"], true).unwrap();

    // Force a NON-conflict git merge failure via broken gpg signing config.
    run_git(&repo, &["config", "--local", "commit.gpgsign", "true"], true).unwrap();
    run_git(
        &repo,
        &["config", "--local", "gpg.program", "nonexistent-parley-gpg-bin"],
        true,
    )
    .unwrap();

    let err = wm
        .merge_branch_into_main(&repo, "parley/clean-feat", "main", true)
        .unwrap_err()
        .to_string();
    assert!(
        !err.contains("Merge conflict"),
        "Non-conflict merge failure must NOT be misreported as Merge conflict; got: {err}"
    );
    assert!(
        err.contains("git merge parley/clean-feat into main failed"),
        "Expected real git merge failure error; got: {err}"
    );
    assert!(
        get_dirty_files(&repo).unwrap().is_empty(),
        "Main repo must stay clean after failed non-conflict merge"
    );
}

#[test]
fn git_merge_real_conflict_reports_conflict_and_aborts_cleanly() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    run_git(&repo, &["switch", "-c", "parley/conflict-branch"], true).unwrap();
    std::fs::write(repo.join("app.txt"), "line1\nfrom-branch\nline3\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git(&repo, &["commit", "-m", "branch edit"], true).unwrap();

    run_git(&repo, &["switch", "main"], true).unwrap();
    std::fs::write(repo.join("app.txt"), "line1\nfrom-main\nline3\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git(&repo, &["commit", "-m", "main edit"], true).unwrap();

    let err = wm
        .merge_branch_into_main(&repo, "parley/conflict-branch", "main", true)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("Merge conflict") && err.contains("app.txt"),
        "Real conflict must report Merge conflict with unmerged file; got: {err}"
    );
    assert!(get_dirty_files(&repo).unwrap().is_empty());
}

#[test]
fn internal_commit_and_merge_supply_fallback_identity_without_mutating_git_config() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    // Mask global git identity locally with empty values so raw `git commit` would fail.
    run_git(&repo, &["config", "--local", "user.name", ""], true).unwrap();
    run_git(&repo, &["config", "--local", "user.email", ""], true).unwrap();
    let config_before = std::fs::read_to_string(repo.join(".git").join("config")).unwrap();

    // stage_scan_and_commit must succeed using fallback identity without mutating .git/config.
    run_git(&repo, &["switch", "-c", "parley/no-ident"], true).unwrap();
    std::fs::write(repo.join("hello.txt"), "hello world\n").unwrap();
    let verdict = stage_scan_and_commit(
        &repo,
        "j_noident",
        1,
        "codex",
        false,
        &RepoConfig::default(),
        &[],
        &tmp.path().join("job"),
    )
    .unwrap();
    assert!(verdict.passed);
    assert!(!verdict.commit_sha.is_empty());

    let author = run_git(&repo, &["log", "-1", "--format=%an <%ae>"], true)
        .unwrap()
        .stdout;
    assert_eq!(author.trim(), "Parley <parley@local>");

    // Merging back into main with empty identity must also succeed via fallback identity.
    run_git(&repo, &["switch", "main"], true).unwrap();
    let merge_res = wm
        .merge_branch_into_main(&repo, "parley/no-ident", "main", true)
        .unwrap();
    assert!(merge_res.merged);

    let config_after = std::fs::read_to_string(repo.join(".git").join("config")).unwrap();
    assert!(
        !config_after.contains("parley@local"),
        "Fallback identity must NEVER be written to user's .git/config"
    );
    assert!(config_before.contains("name = "));

    // Direct helper smoke check.
    std::fs::write(repo.join("hello2.txt"), "second\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git_with_fallback_identity(&repo, &["commit", "-m", "fallback direct"], true).unwrap();
}

#[test]
fn local_git_env_hardening_and_bounded_index_lock_wait() {
    let ro_env = build_local_git_env(true);
    assert_eq!(ro_env.get("GIT_OPTIONAL_LOCKS").map(String::as_str), Some("0"));
    assert_eq!(ro_env.get("GIT_NO_LAZY_FETCH").map(String::as_str), Some("1"));
    assert_eq!(ro_env.get("GIT_ALLOW_PROTOCOL").map(String::as_str), Some(""));
    assert_eq!(ro_env.get("GIT_TERMINAL_PROMPT").map(String::as_str), Some("0"));
    assert_eq!(ro_env.get("LC_ALL").map(String::as_str), Some("C"));
    assert_eq!(ro_env.get("LANG").map(String::as_str), Some("C"));
    assert!(!ro_env.keys().any(|k| k.eq_ignore_ascii_case("GIT_ASK_YESNO")));
    for ps in [
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        assert!(!ro_env.keys().any(|k| k.eq_ignore_ascii_case(ps)));
    }

    let rw_env = build_local_git_env(false);
    assert_eq!(rw_env.get("GIT_TERMINAL_PROMPT").map(String::as_str), Some("0"));
    assert_eq!(rw_env.get("LC_ALL").map(String::as_str), Some("C"));

    // Bounded index.lock wait + stale lock fingerprinting.
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);
    assert_eq!(
        wait_for_index_lock_with_budget(&repo, 200, 20),
        IndexLockWaitOutcome::NoLock
    );

    let lock = repo.join(".git").join("index.lock");
    std::fs::write(&lock, b"live-lock").unwrap();
    let lock_clone = lock.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        let _ = std::fs::remove_file(lock_clone);
    });
    assert_eq!(
        wait_for_index_lock_with_budget(&repo, 500, 20),
        IndexLockWaitOutcome::Cleared
    );

    // Stale lock: first call waits and fingerprints it; second call short-circuits immediately.
    std::fs::write(&lock, b"stale-lock").unwrap();
    assert_eq!(
        wait_for_index_lock_with_budget(&repo, 80, 20),
        IndexLockWaitOutcome::TimedOutStale
    );
    let t0 = std::time::Instant::now();
    assert_eq!(
        wait_for_index_lock_with_budget(&repo, 1_000, 50),
        IndexLockWaitOutcome::StaleKnown
    );
    assert!(
        t0.elapsed() < std::time::Duration::from_millis(50),
        "Known stale lock must not stall subsequent polls"
    );
    let _ = std::fs::remove_file(&lock);
}

#[test]
fn dirty_and_readonly_helpers_ignore_empty_agy_skill_dirs() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    std::fs::create_dir_all(repo.join(".gemini").join("skills")).unwrap();
    std::fs::create_dir_all(repo.join(".agents").join("skills")).unwrap();
    assert!(is_ignorable_agy_empty_dir(&repo, ".gemini/skills"));
    assert!(is_ignorable_agy_empty_dir(&repo, ".gemini/"));
    assert!(is_ignorable_agy_empty_dir(&repo, ".agents/skills"));
    assert!(is_ignorable_agy_empty_dir(&repo, ".agents"));
    assert!(get_dirty_files(&repo).unwrap().is_empty());

    // Once a real file exists inside `.gemini/skills`, it MUST NOT be ignored!
    std::fs::write(repo.join(".gemini").join("skills").join("custom.md"), "# skill\n").unwrap();
    assert!(!is_ignorable_agy_empty_dir(&repo, ".gemini/skills"));
    assert!(!is_ignorable_agy_empty_dir(&repo, ".gemini"));
    assert!(!get_dirty_files(&repo).unwrap().is_empty());
}

#[test]
fn detach_worktree_and_delete_unmerged_branch_helpers() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    let prep = wm
        .prepare_branch_for_turn(
            &cfg,
            &repo,
            "claude",
            "parley/rm_clean-claude",
            "main",
            true,
            &RepoConfig::default(),
        )
        .unwrap();
    std::fs::write(prep.worktree_path.join("unmerged.txt"), "wip\n").unwrap();
    run_git(&prep.worktree_path, &["add", "-A"], true).unwrap();
    run_git(&prep.worktree_path, &["commit", "-m", "unmerged wip"], true).unwrap();

    assert!(detach_worktree_from_branch(&prep.worktree_path, "parley/rm_clean-claude").unwrap());
    assert!(!detach_worktree_from_branch(&prep.worktree_path, "parley/rm_clean-claude").unwrap());

    assert!(delete_branch_if_exists(&repo, "parley/rm_clean-claude").unwrap());
    assert!(!delete_branch_if_exists(&repo, "parley/rm_clean-claude").unwrap());

    // Must refuse deleting the repo's currently checked-out branch.
    assert!(delete_branch_if_exists(&repo, "main").is_err());
}

#[test]
fn win_job_flags_and_trailing_stdout_drain() {
    assert_eq!(EXIT_STREAM_DRAIN_MS, 1_000);
    #[cfg(windows)]
    {
        use parley_core::win_job::WIN_SUBPROCESS_CREATION_FLAGS;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        assert_ne!(WIN_SUBPROCESS_CREATION_FLAGS & CREATE_NO_WINDOW, 0);
        assert_eq!(WIN_SUBPROCESS_CREATION_FLAGS & DETACHED_PROCESS, 0);
    }

    let tmp = TempDir::new().unwrap();
    let env: HashMap<String, String> = std::env::vars().collect();
    #[cfg(windows)]
    let script = "echo {\"seq\":1} & echo {\"seq\":2} & echo {\"seq\":3}".to_string();
    #[cfg(not(windows))]
    let script = "printf '{\"seq\":1}\\n{\"seq\":2}\\n{\"seq\":3}\\n'".to_string();

    let res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Shell(script),
        cwd: tmp.path(),
        env: &env,
        stdin_text: None,
        timeout_sec: 15.0,
        log_path: None,
        cancel: None,
        on_stdout_line: None,
    })
    .unwrap();
    assert_eq!(res.exit_code, 0);
    assert!(res.stdout_lines.iter().any(|l| l.contains("\"seq\":3")));
}

#[test]
fn copy_bootstrap_files_rejects_traversal_and_non_ignored_files() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    // Add `.env.local` to .gitignore, keep `plain.txt` non-ignored, and put a file outside repo.
    std::fs::write(repo.join(".gitignore"), "ignored_cache/\n.env.local\n").unwrap();
    run_git(&repo, &["add", ".gitignore"], true).unwrap();
    run_git(&repo, &["commit", "-m", "ignore env local"], true).unwrap();

    std::fs::write(repo.join(".env.local"), "LOCAL_PORT=9999\n").unwrap();
    std::fs::write(repo.join("plain.txt"), "not ignored\n").unwrap();
    std::fs::write(tmp.path().join("outside_secret.txt"), "outside\n").unwrap();

    let mut rcfg = RepoConfig::default();
    rcfg.bootstrap_files = vec![
        "../outside_secret.txt".to_string(),
        "plain.txt".to_string(),
        ".env.local".to_string(),
    ];

    let prep = wm
        .prepare_branch_for_turn(&cfg, &repo, "claude", "parley/boot-test", "main", true, &rcfg)
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(prep.worktree_path.join(".env.local")).unwrap(),
        "LOCAL_PORT=9999\n"
    );
    assert!(
        !prep.worktree_path.join("plain.txt").exists(),
        "non-gitignored bootstrap file must NOT be copied into a fresh slot"
    );
    assert!(
        !prep.worktree_path.join("outside_secret.txt").exists(),
        "path traversal outside repo must be rejected"
    );
    assert!(
        get_dirty_files(&prep.worktree_path).unwrap().is_empty(),
        "fresh slot must remain clean after copying gitignored bootstrap files"
    );
}

#[test]
fn overlay_working_tree_preserves_non_utf8_bytes_and_no_implicit_lockfile_install() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let storage = Arc::new(Storage::open(cfg.db_path(), cfg.jobs_dir()).unwrap());
    let wm = WorktreeManager::new(storage);

    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_test_repo(&repo);

    // Commit a lockfile AND a binary/non-UTF-8 file; default RepoConfig has empty install_cmds,
    // so preparing a branch must NEVER run an implicit package installer.
    std::fs::write(repo.join("package-lock.json"), "{\"lockfileVersion\":3}\n").unwrap();
    std::fs::write(repo.join("gbk.txt"), b"ascii-init\n").unwrap();
    run_git(&repo, &["add", "-A"], true).unwrap();
    run_git(&repo, &["commit", "-m", "add lockfile and gbk"], true).unwrap();

    let rcfg = RepoConfig::default();
    assert!(rcfg.install_cmds.is_empty());
    let prep = wm
        .prepare_branch_for_turn(&cfg, &repo, "codex", "parley/no-auto-install", "main", true, &rcfg)
        .unwrap();
    assert!(
        !prep.worktree_path.join("node_modules").exists(),
        "must not auto-execute implicit npm ci when install_cmds is empty"
    );

    // Modify gbk.txt with raw non-UTF-8 GBK bytes (no trailing LF so Windows core.autocrlf
    // does not alter line endings) and verify the non-UTF-8 bytes survive losslessly (no U+FFFD).
    let raw_bytes: Vec<u8> = vec![0xC4, 0xE3, 0xBA, 0xC3, 0xFF, 0xFE];
    std::fs::write(repo.join("gbk.txt"), &raw_bytes).unwrap();
    let snap = wm
        .prepare_readonly_snapshot(
            &cfg,
            &repo,
            "codex",
            &parley_core::git_ops::SnapshotBase::WorkingTree,
        )
        .unwrap();
    assert!(
        snap.warnings.is_empty(),
        "unexpected overlay warnings: {:?}",
        snap.warnings
    );
    assert_eq!(
        std::fs::read(snap.path.join("gbk.txt")).unwrap(),
        raw_bytes,
        "non-UTF-8 tracked edits must overlay losslessly without UTF-8 replacement corruption"
    );
}
