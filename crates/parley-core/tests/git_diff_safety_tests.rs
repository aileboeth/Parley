use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tempfile::TempDir;

use parley_core::config::{ParleyConfig, RepoConfig};
use parley_core::diff_parser::parse_unified_diff;
use parley_core::git_ops::{build_seat_env, run_git, WorktreeManager};
use parley_core::models::DiffLineKind;
use parley_core::safety::stage_scan_and_commit;
use parley_core::storage::Storage;
use parley_core::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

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
