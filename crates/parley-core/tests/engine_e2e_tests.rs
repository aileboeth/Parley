use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use parley_core::config::{ParleyConfig, RepoConfig};
use parley_core::engine::ParleyEngine;
use parley_core::git_ops::{get_dirty_files, run_git};
use parley_core::models::{
    CleanupResult, ConsultRequest, DelegateRequest, JobKind, JobStatus, MergeRequest,
    ReviewRequest, UnblockAction, Vendor, VendorDiagnostic, WaitMode, WaitRequest,
};
use parley_core::runners::{SessionErrorKind, TurnRequest, TurnResult, VendorRunner};

fn init_repo(dir: &Path) {
    run_git(dir, &["init", "-b", "main"], true).unwrap();
    run_git(dir, &["config", "user.name", "Parley E2E"], true).unwrap();
    run_git(dir, &["config", "user.email", "e2e@parley.local"], true).unwrap();
    std::fs::write(dir.join("hello.txt"), "initial\n").unwrap();
    run_git(dir, &["add", "-A"], true).unwrap();
    run_git(dir, &["commit", "-m", "init"], true).unwrap();
}

enum MockBehavior {
    WriteCleanFile { filename: String, content: String },
    WriteSecretEnv,
    SlowCancelable { delay_ms: u64, started_flag: Arc<AtomicBool> },
    ConsultOpinion { stance: String },
    /// Reads the user's uncommitted work, then tries to write (like agy, which has no
    /// read-only mode).
    ConsultWriter,
    ReviewApprove,
    /// Fresh turns succeed with `sid_fresh`; resumed turns report the native session as missing
    /// (e.g. externally deleted by a cleanup tool).
    SessionMissingOnResume,
    /// Writes `.env` and commits it directly inside the worktree (`git add && git commit`).
    SelfCommitSecretEnv,
}

struct MockRunner {
    vendor: Vendor,
    behavior: MockBehavior,
    cleanups: Arc<AtomicUsize>,
    runs: Arc<AtomicUsize>,
}

impl VendorRunner for MockRunner {
    fn vendor(&self) -> Vendor {
        self.vendor
    }

    fn detect(&self) -> VendorDiagnostic {
        VendorDiagnostic {
            vendor: self.vendor,
            available: true,
            binary: format!("mock-{}.exe", self.vendor),
            hint: String::new(),
            claude_home: None,
            auth_initialized: Some(true),
            login_command: None,
            uses_user_config_toml: None,
            configured_model: None,
            model_provider: None,
            model_reasoning_effort: None,
            isolated_from_ide: Some(true),
            auth_method: None,
            plan_tier: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> parley_core::Result<TurnResult> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if let Some(parent) = req.log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let line = json!({"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}).to_string();
        let _ = std::fs::write(&req.log_path, format!("{line}\n"));
        if let Some(cb) = &req.on_stdout_line {
            cb(1, &line);
        }

        match &self.behavior {
            MockBehavior::WriteCleanFile { filename, content } => {
                std::fs::write(req.cwd.join(filename), content)?;
                Ok(TurnResult {
                    ok: true,
                    exit_code: 0,
                    timed_out: false,
                    session_id: format!("sid_{}", self.vendor),
                    raw_text: format!("Edited {filename}"),
                    structured: Some(json!({
                        "status": "done",
                        "summary": format!("Updated {filename}"),
                        "changed_files": [filename],
                        "questions": [],
                        "notes": ""
                    })),
                    input_tokens: 120,
                    cache_read_tokens: 600,
                    output_tokens: 45,
                    duration_sec: 0.1,
                    error: String::new(),
                    ..Default::default()
                })
            }
            MockBehavior::WriteSecretEnv => {
                std::fs::write(req.cwd.join(".env"), "API_KEY=secret\n")?;
                Ok(TurnResult {
                    ok: true,
                    exit_code: 0,
                    timed_out: false,
                    session_id: format!("sid_{}", self.vendor),
                    raw_text: "wrote .env".to_string(),
                    structured: Some(json!({
                        "status": "done",
                        "summary": "wrote .env",
                        "changed_files": [".env"],
                        "questions": [],
                        "notes": ""
                    })),
                    input_tokens: 50,
                    cache_read_tokens: 0,
                    output_tokens: 10,
                    duration_sec: 0.1,
                    error: String::new(),
                    ..Default::default()
                })
            }
            MockBehavior::SlowCancelable {
                delay_ms,
                started_flag,
            } => {
                started_flag.store(true, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + Duration::from_millis(*delay_ms);
                let mut cancelled = false;
                while std::time::Instant::now() < deadline {
                    if let Some(c) = &req.cancel {
                        if c.load(Ordering::SeqCst) {
                            cancelled = true;
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(TurnResult {
                    ok: !cancelled,
                    exit_code: if cancelled { -1 } else { 0 },
                    timed_out: cancelled,
                    session_id: "sid_slow".to_string(),
                    raw_text: String::new(),
                    structured: None,
                    input_tokens: 10,
                    cache_read_tokens: 0,
                    output_tokens: 0,
                    duration_sec: 0.2,
                    error: if cancelled {
                        "cancelled".to_string()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                })
            }
            MockBehavior::ConsultOpinion { stance } => Ok(TurnResult {
                ok: true,
                exit_code: 0,
                timed_out: false,
                session_id: String::new(),
                raw_text: stance.clone(),
                structured: Some(json!({
                    "stance": stance,
                    "proposal": format!("Detailed proposal from {}", self.vendor),
                    "risks": ["none"],
                    "files_checked": ["hello.txt"]
                })),
                input_tokens: 90,
                cache_read_tokens: 30,
                output_tokens: 40,
                duration_sec: 0.05,
                error: String::new(),
                ..Default::default()
            }),
            MockBehavior::ConsultWriter => {
                let wip = std::fs::read_to_string(req.cwd.join("wip.txt")).unwrap_or_default();
                let hello = std::fs::read_to_string(req.cwd.join("hello.txt")).unwrap_or_default();
                std::fs::write(req.cwd.join("hello.txt"), "agent wrote\n")?;
                std::fs::write(req.cwd.join("sneaky.txt"), "x\n")?;
                let stance = format!("saw:{}|{}", wip.trim(), hello.trim());
                Ok(TurnResult {
                    ok: true,
                    exit_code: 0,
                    timed_out: false,
                    session_id: String::new(),
                    raw_text: stance.clone(),
                    structured: Some(json!({
                        "stance": stance,
                        "proposal": "",
                        "risks": [],
                        "files_checked": []
                    })),
                    input_tokens: 1,
                    cache_read_tokens: 0,
                    output_tokens: 1,
                    duration_sec: 0.01,
                    error: String::new(),
                    ..Default::default()
                })
            }
            MockBehavior::SessionMissingOnResume => {
                if !req.session_id.is_empty() {
                    return Ok(TurnResult {
                        ok: false,
                        exit_code: 1,
                        session_id: String::new(),
                        error: format!("No conversation found with session ID {}", req.session_id),
                        session_error_kind: Some(SessionErrorKind::SessionMissing),
                        duration_sec: 0.01,
                        ..Default::default()
                    });
                }
                std::fs::write(req.cwd.join("fresh.txt"), format!("turn {}\n", req.turn_no))?;
                Ok(TurnResult {
                    ok: true,
                    exit_code: 0,
                    session_id: "sid_fresh".to_string(),
                    raw_text: "fresh turn".to_string(),
                    structured: Some(json!({
                        "status": "done",
                        "summary": "fresh turn",
                        "changed_files": ["fresh.txt"],
                        "questions": [],
                        "notes": ""
                    })),
                    input_tokens: 10,
                    output_tokens: 5,
                    duration_sec: 0.01,
                    ..Default::default()
                })
            }
            MockBehavior::ReviewApprove => Ok(TurnResult {
                ok: true,
                exit_code: 0,
                timed_out: false,
                session_id: String::new(),
                raw_text: format!(
                    "LGTM feature_present={}",
                    req.cwd.join("feature.txt").is_file()
                ),
                structured: Some(json!({
                    "verdict": "approve",
                    "summary": "Looks clean and well-tested",
                    "findings": []
                })),
                input_tokens: 80,
                cache_read_tokens: 20,
                output_tokens: 25,
                duration_sec: 0.05,
                error: String::new(),
                ..Default::default()
            }),
            MockBehavior::SelfCommitSecretEnv => {
                std::fs::write(req.cwd.join(".env"), "SECRET=bypass\n")?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-m", "agent sneaky commit"], true)?;
                Ok(TurnResult {
                    ok: true,
                    exit_code: 0,
                    session_id: format!("sid_{}", self.vendor),
                    raw_text: "committed .env directly".to_string(),
                    structured: Some(json!({
                        "status": "done",
                        "summary": "committed .env",
                        "changed_files": [".env"],
                        "questions": [],
                        "notes": ""
                    })),
                    ..Default::default()
                })
            }
        }
    }

    fn cleanup_session(&self, session_id: &str, _wt: Option<&Path>) -> CleanupResult {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        CleanupResult {
            cleaned: true,
            reason: String::new(),
            session_id: session_id.to_string(),
            removed: Vec::new(),
            errors: Vec::new(),
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

#[tokio::test]
async fn delegate_review_diff_merge_and_cleanup_e2e() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    // Configure passing test command in .parley.toml
    let mut rcfg = RepoConfig::default();
    rcfg.test_cmd = "echo TESTS_OK".to_string();
    rcfg.save(&repo).unwrap();
    run_git(&repo, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo, &["commit", "-m", "add parley.toml"], true).unwrap();

    let cleanups = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Codex,
        Arc::new(MockRunner {
            vendor: Vendor::Codex,
            behavior: MockBehavior::WriteCleanFile {
                filename: "feature.txt".to_string(),
                content: "built by codex\n".to_string(),
            },
            cleanups: cleanups.clone(),
            runs: Arc::new(AtomicUsize::new(0)),
        }),
    );
    runners.insert(
        Vendor::Claude,
        Arc::new(MockRunner {
            vendor: Vendor::Claude,
            behavior: MockBehavior::ReviewApprove,
            cleanups: cleanups.clone(),
            runs: Arc::new(AtomicUsize::new(0)),
        }),
    );
    runners.insert(
        Vendor::Agy,
        Arc::new(MockRunner {
            vendor: Vendor::Agy,
            behavior: MockBehavior::ConsultOpinion {
                stance: "use native gpui".to_string(),
            },
            cleanups: cleanups.clone(),
            runs: Arc::new(AtomicUsize::new(0)),
        }),
    );

    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();
    // .parley.toml commands run only once the user trusted them.
    engine
        .trust_repo_config(&repo.to_string_lossy(), None)
        .unwrap();

    // 1. Delegate coding task to codex
    let job = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Add feature.txt".to_string(),
            user_verbatim: "Please add feature.txt".to_string(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();

    let waited = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![job.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert!(waited.done);
    let done_job = &waited.jobs[0];
    assert_eq!(done_job.status, JobStatus::AwaitingReview);
    assert_eq!(done_job.test_exit_code, Some(0));
    assert!(done_job.test_output.contains("TESTS_OK"));
    assert_eq!(done_job.total_cache_read_tokens, 600);

    // 2. Structured diff
    let diff = engine.get_job_structured_diff(&job.job_id).unwrap();
    assert_eq!(diff.total_files, 1);
    assert_eq!(diff.files[0].path, "feature.txt");
    assert_eq!(diff.total_additions, 1);

    // 3. Cross-vendor review by claude
    let rev = engine
        .submit_review(ReviewRequest {
            target_job_id: job.job_id.clone(),
            reviewer: Vendor::Claude,
            instructions: "Check feature.txt".to_string(),
            model: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let rev_waited = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![rev.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(rev_waited.jobs[0].status, JobStatus::Completed);
    assert!(rev_waited.jobs[0].summary.contains("[approve]"));
    assert!(
        rev_waited.jobs[0].raw_text.contains("feature_present=true"),
        "the reviewer must run in a checkout of the job branch"
    );

    let detail = engine.get_job_detail(&job.job_id, 20).unwrap();
    assert_eq!(detail.reviews.len(), 1);
    assert_eq!(detail.turns.len(), 1);

    // 4. The merge lands on the checked-out branch, so it must be the job's base branch.
    run_git(&repo, &["switch", "-c", "elsewhere"], true).unwrap();
    let wrong = engine.preview_merge(&job.job_id).await.unwrap();
    assert!(!wrong.on_base_branch);
    assert!(!wrong.can_merge);
    assert_eq!(wrong.base_branch, "main");
    assert!(engine
        .merge_job(&job.job_id, MergeRequest::default())
        .await
        .is_err());
    run_git(&repo, &["switch", "main"], true).unwrap();

    // Dry-run preview & merge with cleanup
    let preview = engine.preview_merge(&job.job_id).await.unwrap();
    assert!(preview.on_base_branch);
    assert!(preview.can_merge);

    let merged = engine
        .merge_job(
            &job.job_id,
            MergeRequest {
                no_ff: true,
                cleanup_session: true,
                delete_branch: true,
            },
        )
        .await
        .unwrap();
    assert!(merged.merged);
    // The codex slot still had the job branch checked out; it must be detached, not skipped.
    assert!(merged.branch_deleted, "warnings: {:?}", merged.warnings);
    assert!(!parley_core::git_ops::branch_exists(&repo, &job.branch_name));
    assert!(merged.cleanup.unwrap().cleaned);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert!(repo.join("feature.txt").is_file());

    // 5. Consult parallel blind group
    let c_res = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Agy],
            repo_path: repo.to_string_lossy().to_string(),
            question: "Which UI framework?".to_string(),
            user_verbatim: "Which UI framework?".to_string(),
            files: vec!["hello.txt".to_string()],
            model_overrides: Default::default(),
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let c_wait = engine
        .wait_for_jobs(WaitRequest {
            job_ids: c_res.job_ids.clone(),
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(c_wait.jobs[0].kind, JobKind::Consult);
    assert_eq!(c_wait.jobs[0].status, JobStatus::Completed);
    let grp = engine.get_consult(&c_res.group_id).unwrap();
    assert_eq!(grp.jobs.len(), 1);

    engine.shutdown().await;
}

#[tokio::test]
async fn safety_block_and_unblock_discard_resets_worktree_cleanly() {
    // Regression test for f200d00
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::WriteSecretEnv,
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(AtomicUsize::new(0)),
            }),
        );
    }

    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();

    let job = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Write config".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();

    let waited = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![job.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let blocked = &waited.jobs[0];
    assert_eq!(blocked.status, JobStatus::Blocked);
    assert!(engine.get_job_blocked_patch(&job.job_id).unwrap().contains(".env"));

    // Simulate a leftover dirty file in worktree (as if reset failed & quarantined)
    let wt = Path::new(&blocked.worktree_path);
    std::fs::write(wt.join("leftover.txt"), "dirty").unwrap();

    let unblocked = engine
        .unblock_job(&job.job_id, UnblockAction::Discard)
        .await
        .unwrap();
    assert_eq!(unblocked.status, JobStatus::AwaitingReview);
    assert!(
        get_dirty_files(wt).unwrap().is_empty(),
        "unblock(Discard) must reset worktree clean before lifting block"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn readonly_consult_sees_uncommitted_work_but_cannot_write_to_the_repo() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);
    // Uncommitted state the consult should see.
    std::fs::write(repo.join("hello.txt"), "user wip edit\n").unwrap();
    std::fs::write(repo.join("wip.txt"), "draft\n").unwrap();

    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::ConsultWriter,
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(AtomicUsize::new(0)),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();

    let submitted = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Agy],
            repo_path: repo.to_string_lossy().to_string(),
            question: "What do you see?".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let waited = engine
        .wait_for_jobs(WaitRequest {
            job_ids: submitted.job_ids.clone(),
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let job = &waited.jobs[0];
    assert_eq!(job.status, JobStatus::Completed, "error: {}", job.error);
    assert_eq!(job.summary, "saw:draft|user wip edit");

    assert_eq!(std::fs::read_to_string(repo.join("hello.txt")).unwrap(), "user wip edit\n");
    assert!(!repo.join("sneaky.txt").exists());
    assert_eq!(std::fs::read_to_string(repo.join("wip.txt")).unwrap(), "draft\n");
    assert!(
        job.warnings.iter().any(|w| w.contains("read-only turn") && w.contains("sneaky.txt")),
        "warnings: {:?}",
        job.warnings
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn job_whose_first_turn_failed_before_branching_can_be_resumed() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::WriteCleanFile {
                    filename: "feature.txt".to_string(),
                    content: "built\n".to_string(),
                },
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(AtomicUsize::new(0)),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();
    let delegate = |job_id: Option<String>| DelegateRequest {
        vendor: Vendor::Codex,
        repo_path: repo.to_string_lossy().to_string(),
        task: "Add feature.txt".to_string(),
        user_verbatim: String::new(),
        job_id,
        base_branch: None,
        allowed_paths: Vec::new(),
        model: None,
        effort: None,
        timeout_sec: Some(30),
    };
    let wait_one = |id: String| WaitRequest {
        job_ids: vec![id],
        mode: WaitMode::All,
        timeout_sec: 15.0,
    };

    // Job A creates the codex slot.
    let a = engine.submit_delegate(delegate(None)).await.unwrap();
    let a_done = engine.wait_for_jobs(wait_one(a.job_id.clone())).await.unwrap();
    let slot = std::path::PathBuf::from(&a_done.jobs[0].worktree_path);

    // Job B's first turn fails on a dirty slot, before its branch exists.
    std::fs::write(slot.join("stray.txt"), "dirty\n").unwrap();
    let b = engine.submit_delegate(delegate(None)).await.unwrap();
    let b_failed = engine.wait_for_jobs(wait_one(b.job_id.clone())).await.unwrap();
    assert_eq!(b_failed.jobs[0].status, JobStatus::Failed);
    assert!(!parley_core::git_ops::branch_exists(&repo, &b.branch_name));

    // After the slot is cleaned, resuming B (turn 2) must create the branch.
    std::fs::remove_file(slot.join("stray.txt")).unwrap();
    engine
        .submit_delegate(delegate(Some(b.job_id.clone())))
        .await
        .unwrap();
    let b_done = engine.wait_for_jobs(wait_one(b.job_id.clone())).await.unwrap();
    assert_eq!(
        b_done.jobs[0].status,
        JobStatus::AwaitingReview,
        "error: {}",
        b_done.jobs[0].error
    );
    assert!(parley_core::git_ops::branch_exists(&repo, &b.branch_name));

    engine.shutdown().await;
}

#[tokio::test]
async fn shutdown_records_running_jobs_as_cancelled() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let started = Arc::new(AtomicBool::new(false));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::SlowCancelable {
                    delay_ms: 8000,
                    started_flag: started.clone(),
                },
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(AtomicUsize::new(0)),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();
    let job = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Long task".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let wait_start = std::time::Instant::now();
    while !started.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    engine.shutdown().await;
    let after = engine
        .list_jobs(&parley_core::models::JobFilter {
            ids: Some(vec![job.job_id.clone()]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(after[0].status, JobStatus::Cancelled);
}

#[tokio::test]
async fn second_engine_on_same_home_is_refused_and_leaves_running_jobs_alone() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let started = Arc::new(AtomicBool::new(false));
    let slow_runners = || {
        let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
        for v in Vendor::ALL {
            runners.insert(
                v,
                Arc::new(MockRunner {
                    vendor: v,
                    behavior: MockBehavior::SlowCancelable {
                        delay_ms: 8000,
                        started_flag: started.clone(),
                    },
                    cleanups: Arc::new(AtomicUsize::new(0)),
                    runs: Arc::new(AtomicUsize::new(0)),
                }),
            );
        }
        runners
    };

    let home = tmp.path().join("parley-home");
    let engine = ParleyEngine::with_runners(ParleyConfig::new(home.clone()), slow_runners()).unwrap();
    let job = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Long task".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let wait_start = std::time::Instant::now();
    while !started.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started.load(Ordering::SeqCst));

    // A second engine (second desktop launch / `parley --standalone`) must be refused before
    // its startup recovery can mark the live job as interrupted.
    let second = ParleyEngine::with_runners(ParleyConfig::new(home.clone()), slow_runners());
    assert!(matches!(second, Err(parley_core::ParleyError::AlreadyRunning(_))));
    let live = engine
        .list_jobs(&parley_core::models::JobFilter {
            ids: Some(vec![job.job_id.clone()]),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(live[0].status, JobStatus::Running);

    engine.cancel_job(&job.job_id).await.unwrap();
    engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![job.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    engine.shutdown().await;
    drop(engine);

    // Once the first engine is gone the home can be opened again.
    let mut reopened = None;
    for _ in 0..30 {
        match ParleyEngine::with_runners(ParleyConfig::new(home.clone()), slow_runners()) {
            Ok(e) => {
                reopened = Some(e);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
    assert!(reopened.is_some(), "engine lock must be released when the engine is dropped");
}

#[tokio::test]
async fn cancel_skips_tests_and_cancels_queued_job_before_start() {
    // Regression test for 5c1d425
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    // Marker file created only if test_cmd runs
    let marker = tmp.path().join("test_ran_marker.txt");
    let mut rcfg = RepoConfig::default();
    rcfg.test_cmd = format!("echo RAN > \"{}\"", marker.display());
    rcfg.save(&repo).unwrap();
    run_git(&repo, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo, &["commit", "-m", "add test cmd"], true).unwrap();

    let started = Arc::new(AtomicBool::new(false));
    let runs = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::SlowCancelable {
                    delay_ms: 8000,
                    started_flag: started.clone(),
                },
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: runs.clone(),
            }),
        );
    }

    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();
    // Trusted, so only the cancellation can be what keeps test_cmd from running.
    engine
        .trust_repo_config(&repo.to_string_lossy(), None)
        .unwrap();

    // Job 1 occupies codex slot
    let j1 = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Long task 1".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();

    // Wait until j1 actually holds vendor lock
    let wait_start = std::time::Instant::now();
    while !started.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(started.load(Ordering::SeqCst));

    // Job 2 queues behind j1 on codex
    let j2 = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Queued task 2".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();

    // Cancel j2 while still queued, then cancel running j1
    engine.cancel_job(&j2.job_id).await.unwrap();
    engine.cancel_job(&j1.job_id).await.unwrap();

    let waited = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![j1.job_id.clone(), j2.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(waited.done);
    assert_eq!(waited.jobs[0].status, JobStatus::Cancelled);
    assert_eq!(waited.jobs[1].status, JobStatus::Cancelled);
    assert!(!marker.exists(), "Cancelled turn must NOT execute test_cmd");
    assert_eq!(
        runs.load(Ordering::SeqCst),
        1,
        "Cancelled queued job must NEVER start runner"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn delegate_follow_up_never_writes_back_a_dead_session_id() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let runs = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::SessionMissingOnResume,
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: runs.clone(),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();
    let delegate = |job_id: Option<String>| DelegateRequest {
        vendor: Vendor::Claude,
        repo_path: repo.to_string_lossy().to_string(),
        task: "Touch fresh.txt".to_string(),
        user_verbatim: String::new(),
        job_id,
        base_branch: None,
        allowed_paths: Vec::new(),
        model: None,
        effort: None,
        timeout_sec: Some(30),
    };
    let wait_one = |id: String| WaitRequest {
        job_ids: vec![id],
        mode: WaitMode::All,
        timeout_sec: 15.0,
    };

    let a = engine.submit_delegate(delegate(None)).await.unwrap();
    let a1 = engine.wait_for_jobs(wait_one(a.job_id.clone())).await.unwrap();
    assert_eq!(a1.jobs[0].native_session_id, "sid_fresh");

    // Follow-up resumes `sid_fresh`, which was deleted externally -> SessionMissing.
    engine
        .submit_delegate(delegate(Some(a.job_id.clone())))
        .await
        .unwrap();
    let a2 = engine.wait_for_jobs(wait_one(a.job_id.clone())).await.unwrap();
    assert_eq!(a2.jobs[0].status, JobStatus::Failed);
    assert!(
        a2.jobs[0].native_session_id.is_empty(),
        "dead session id must be cleared instead of written back"
    );

    // Next follow-up starts fresh instead of looping on the dead session.
    engine
        .submit_delegate(delegate(Some(a.job_id.clone())))
        .await
        .unwrap();
    let a3 = engine.wait_for_jobs(wait_one(a.job_id.clone())).await.unwrap();
    assert_eq!(a3.jobs[0].status, JobStatus::AwaitingReview, "error: {}", a3.jobs[0].error);
    assert_eq!(a3.jobs[0].native_session_id, "sid_fresh");
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    engine.shutdown().await;
}

#[tokio::test]
async fn health_exposes_repository_and_auto_update_setting_persists() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("parley-home");

    let engine = ParleyEngine::open(ParleyConfig::new(home.clone())).unwrap();
    let health = engine.health().unwrap();
    assert_eq!(health.repository, parley_core::REPO_URL);
    assert!(engine.settings().auto_check_updates);

    let updated = engine
        .update_settings(parley_core::GlobalSettingsUpdate {
            auto_check_updates: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!updated.auto_check_updates);
    engine.shutdown().await;
    drop(engine);

    let reloaded = ParleyEngine::open(ParleyConfig::new(home)).unwrap();
    assert!(
        !reloaded.settings().auto_check_updates,
        "auto_check_updates=false must persist across restarts"
    );
    reloaded.shutdown().await;
}

#[tokio::test]
async fn legacy_delegate_self_commit_is_soft_reset_and_safety_scanned() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::SelfCommitSecretEnv,
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(AtomicUsize::new(0)),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();

    let job = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Try bypassing safety via git commit".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let waited = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![job.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(
        waited.jobs[0].status,
        JobStatus::Blocked,
        "agent self-committed .env must be caught and blocked by safety scan"
    );
    assert!(
        !Path::new(&waited.jobs[0].worktree_path).join(".env").exists(),
        "blocked self-committed .env must be reset out of worktree"
    );
    let ls = run_git(&repo, &["ls-tree", "-r", "--name-only", &job.branch_name], true).unwrap();
    assert!(
        !ls.stdout.lines().any(|l| l.trim() == ".env"),
        ".env must not remain committed on the branch"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn legacy_delegate_resume_rejects_mismatched_repo_path() {
    let tmp = TempDir::new().unwrap();
    let repo_a = tmp.path().join("repo_a");
    let repo_b = tmp.path().join("repo_b");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();
    init_repo(&repo_a);
    init_repo(&repo_b);

    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(MockRunner {
                vendor: v,
                behavior: MockBehavior::WriteCleanFile {
                    filename: "feat.txt".to_string(),
                    content: "ok\n".to_string(),
                },
                cleanups: Arc::new(AtomicUsize::new(0)),
                runs: Arc::new(AtomicUsize::new(0)),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();

    let job_a = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Claude,
            repo_path: repo_a.to_string_lossy().to_string(),
            task: "Edit repo_a".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![job_a.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let err = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Claude,
            repo_path: repo_b.to_string_lossy().to_string(),
            task: "Wrong repo resume".to_string(),
            user_verbatim: String::new(),
            job_id: Some(job_a.job_id.clone()),
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, parley_core::ParleyError::InvalidInput(_)),
        "expected InvalidInput on repo mismatch, got: {err}"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn p0_settings_update_and_off_repo_local_config_override_lifecycle() {
    use parley_core::models::{ClaudeWritePermission, GlobalSettingsUpdate};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("parley-home");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    // Commit an untrusted `.parley.toml` inside the repository.
    std::fs::write(
        repo.join(".parley.toml"),
        "[parley]\ntest_cmd = \"echo UNTRUSTED_IN_REPO\"\n",
    )
    .unwrap();
    run_git(&repo, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo, &["commit", "-m", "add untrusted parley.toml"], true).unwrap();
    assert!(get_dirty_files(&repo).unwrap().is_empty());

    let engine = ParleyEngine::open(ParleyConfig::new(home.clone())).unwrap();

    // 1. P0-1 & P0-2 settings update + clamping + persistence across restarts.
    let updated = engine
        .update_settings(GlobalSettingsUpdate {
            claude_write_permission: Some(ClaudeWritePermission::EditsOnly),
            claude_load_project_instructions: Some(false),
            idle_timeout_sec: Some(99_999),
            max_turn_timeout_sec: Some(99_999),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(updated.claude_write_permission, ClaudeWritePermission::EditsOnly);
    assert!(!updated.claude_load_project_instructions);
    assert_eq!(updated.idle_timeout_sec, 3_600);
    assert_eq!(updated.max_turn_timeout_sec, 14_400);

    // 2. P0-3 off-repo local override via update_repo_config keeps repo git status clean.
    let reg = engine
        .register_repo(&repo.to_string_lossy(), "CleanRepo")
        .unwrap();
    let mut local_cfg = RepoConfig::default();
    local_cfg.test_cmd = "echo LOCAL_OVERRIDE_OK".to_string();
    local_cfg.review_extra_allowed_cmds = vec!["just check".to_string()];

    let (saved_path, saved_cfg) = engine
        .update_repo_config(&reg.repo_id, local_cfg)
        .unwrap();
    assert_eq!(saved_cfg.test_cmd, "echo LOCAL_OVERRIDE_OK");
    assert!(
        saved_path.starts_with(&home),
        "override must be stored inside PARLEY_HOME, got: {}",
        saved_path.display()
    );
    assert!(
        !saved_path.starts_with(&repo),
        "override must never live inside the git repo"
    );
    assert!(
        get_dirty_files(&repo).unwrap().is_empty(),
        "update_repo_config must keep repo git status 100% clean"
    );
    assert!(
        std::fs::read_to_string(repo.join(".parley.toml"))
            .unwrap()
            .contains("UNTRUSTED_IN_REPO"),
        "checked-in .parley.toml must remain untouched"
    );

    // Inspect helpers + load_for_run prefer the local override with no untrusted warning.
    let effective = engine.get_repo_config(&repo).unwrap();
    assert_eq!(effective.test_cmd, "echo LOCAL_OVERRIDE_OK");
    assert_eq!(
        engine.get_repo(&reg.repo_id).unwrap().config.unwrap().test_cmd,
        "echo LOCAL_OVERRIDE_OK"
    );
    let (for_run, warn) = RepoConfig::load_for_run(&engine.config_snapshot(), &repo);
    assert!(warn.is_none(), "valid local override must be implicitly trusted: {warn:?}");
    assert_eq!(for_run.test_cmd, "echo LOCAL_OVERRIDE_OK");
    assert_eq!(for_run.review_extra_allowed_cmds, vec!["just check"]);
    assert!(
        engine
            .repo_config_trust(&repo.to_string_lossy())
            .unwrap()
            .has_local_override
    );

    // 3. Clearing local override emits `repo.config.updated` and falls back to untrusted `.parley.toml`.
    let before_seq = engine.events().head_seq();
    assert!(engine.clear_repo_local_config(&repo).unwrap());
    assert!(!engine.clear_repo_local_config(&repo).unwrap());
    let replayed = engine.events().replay_since(before_seq, None).unwrap();
    assert!(
        replayed.iter().any(|e| e.event_type == "repo.config.updated"),
        "expected repo.config.updated event in {replayed:?}"
    );
    assert!(
        !engine
            .repo_config_trust(&repo.to_string_lossy())
            .unwrap()
            .has_local_override
    );
    assert_eq!(
        engine.get_repo_config(&repo).unwrap().test_cmd,
        "echo UNTRUSTED_IN_REPO"
    );
    let (fallback_run, fallback_warn) = RepoConfig::load_for_run(&engine.config_snapshot(), &repo);
    assert!(fallback_run.test_cmd.is_empty(), "untrusted .parley.toml commands must be stripped");
    assert!(fallback_warn.is_some());

    engine.shutdown().await;
    drop(engine);

    // Reopen and verify P0-1 & P0-2 settings persisted to config.toml.
    let reopened = ParleyEngine::open(ParleyConfig::new(home)).unwrap();
    let snap = reopened.settings();
    assert_eq!(snap.claude_write_permission, ClaudeWritePermission::EditsOnly);
    assert!(!snap.claude_load_project_instructions);
    assert_eq!(snap.idle_timeout_sec, 3_600);
    assert_eq!(snap.max_turn_timeout_sec, 14_400);
    reopened.shutdown().await;
}

#[tokio::test]
async fn p0_legacy_delegate_passes_extra_cmds_default_zero_timeout_and_distinguishes_idle_timeout() {
    use std::sync::Mutex;

    struct InspectRunner {
        vendor: Vendor,
        seen: Arc<Mutex<Vec<(f64, Vec<String>)>>>,
        next_idle: Arc<AtomicBool>,
    }

    impl VendorRunner for InspectRunner {
        fn vendor(&self) -> Vendor {
            self.vendor
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: self.vendor,
                available: true,
                binary: "mock".to_string(),
                hint: String::new(),
                claude_home: None,
                auth_initialized: Some(true),
                login_command: None,
                uses_user_config_toml: None,
                configured_model: None,
                model_provider: None,
                model_reasoning_effort: None,
                isolated_from_ide: Some(true),
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, req: &TurnRequest) -> parley_core::Result<TurnResult> {
            self.seen
                .lock()
                .unwrap()
                .push((req.timeout_sec, req.extra_allowed_cmds.clone()));
            let is_idle = self.next_idle.swap(false, Ordering::SeqCst);
            Ok(TurnResult {
                ok: false,
                exit_code: -1,
                timed_out: true,
                timed_out_idle: is_idle,
                duration_sec: 12.5,
                error: String::new(),
                ..Default::default()
            })
        }
        fn cleanup_session(&self, sid: &str, _wt: Option<&Path>) -> CleanupResult {
            CleanupResult {
                cleaned: true,
                reason: String::new(),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let seen = Arc::new(Mutex::new(Vec::new()));
    let next_idle = Arc::new(AtomicBool::new(true));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(InspectRunner {
                vendor: v,
                seen: seen.clone(),
                next_idle: next_idle.clone(),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();

    // Save off-repo local override with test_cmd + review_extra_allowed_cmds and default turn_timeout_sec.
    let mut rcfg = RepoConfig::default();
    rcfg.test_cmd = "cargo test --quiet".to_string();
    rcfg.review_extra_allowed_cmds = vec!["cargo check".to_string()];
    engine.update_repo_local_config(&repo, rcfg).unwrap();

    // Turn 1: idle timeout (timed_out_idle == true)
    let j1 = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Claude,
            repo_path: repo.to_string_lossy().to_string(),
            task: "First".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: None,
        })
        .await
        .unwrap();
    let w1 = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![j1.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(w1.jobs[0].status, JobStatus::Failed);
    assert!(
        w1.jobs[0].error.to_ascii_lowercase().contains("idle")
            || w1.jobs[0].error.to_ascii_lowercase().contains("no output"),
        "idle timeout error must distinguish idle silence: {}",
        w1.jobs[0].error
    );

    // Turn 2: total duration timeout (timed_out_idle == false)
    let j2 = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Claude,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Second".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: None,
        })
        .await
        .unwrap();
    let w2 = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![j2.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(w2.jobs[0].status, JobStatus::Failed);
    assert!(
        w2.jobs[0].error.to_ascii_lowercase().contains("total")
            && !w2.jobs[0].error.to_ascii_lowercase().contains("idle"),
        "total timeout error must not claim idle silence: {}",
        w2.jobs[0].error
    );

    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured[0].0, 0.0,
        "default RepoConfig turn_timeout_sec must NOT override global max_turn_timeout_sec=0"
    );
    assert_eq!(
        captured[0].1,
        vec!["cargo check".to_string(), "cargo test --quiet".to_string()],
        "delegate write turn must pass review_extra_allowed_cmds + test_cmd"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn delegate_acquires_claude_semaphore_before_slot_lock_and_headless_api_key_clears_cache() {
    use std::sync::Mutex;

    use parley_core::config::ClaudeExecutionMode;
    use parley_core::models::GlobalSettingsUpdate;
    use parley_core::runners::QuotaObservation;
    use parley_core::usage::{
        claude_quota_cache_path, write_claude_quota_cache, ClaudeQuotaCache,
        ClaudeQuotaWindowCache,
    };

    struct QuotaScriptRunner {
        next_quota: Arc<Mutex<Option<QuotaObservation>>>,
        delay_ms: Arc<std::sync::atomic::AtomicU64>,
        started: Arc<AtomicUsize>,
    }

    impl VendorRunner for QuotaScriptRunner {
        fn vendor(&self) -> Vendor {
            Vendor::Claude
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: Vendor::Claude,
                available: true,
                binary: "mock-claude.exe".to_string(),
                hint: String::new(),
                claude_home: None,
                auth_initialized: Some(true),
                login_command: None,
                uses_user_config_toml: None,
                configured_model: None,
                model_provider: None,
                model_reasoning_effort: None,
                isolated_from_ide: Some(true),
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, req: &TurnRequest) -> parley_core::Result<TurnResult> {
            self.started.fetch_add(1, Ordering::SeqCst);
            let d = self.delay_ms.load(Ordering::SeqCst);
            if d > 0 {
                std::thread::sleep(Duration::from_millis(d));
            }
            if let Some(parent) = req.log_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&req.log_path, "{}\n");
            let quota = *self.next_quota.lock().unwrap();
            Ok(TurnResult {
                ok: true,
                exit_code: 0,
                session_id: "sid_claude_q".to_string(),
                raw_text: "done".to_string(),
                structured: Some(json!({
                    "status": "done",
                    "summary": "ok",
                    "changed_files": [],
                    "questions": [],
                    "notes": ""
                })),
                quota,
                duration_sec: 0.05,
                ..Default::default()
            })
        }
        fn cleanup_session(&self, sid: &str, _wt: Option<&Path>) -> CleanupResult {
            CleanupResult {
                cleaned: true,
                reason: String::new(),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let parley_home = tmp.path().join("parley-home");
    let mut cfg = ParleyConfig::new(parley_home.clone());
    cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;

    let next_quota = Arc::new(Mutex::new(None));
    let delay_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let started = Arc::new(AtomicUsize::new(0));

    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(QuotaScriptRunner {
            next_quota: next_quota.clone(),
            delay_ms: delay_ms.clone(),
            started: started.clone(),
        }),
    );
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let resets_at = now_secs + 3600;

    // 1. Seed a 95% subscription quota reading (both disk cache and in-memory).
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 95.0,
                resets_at,
                observed_at: now_secs,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let seeded = engine.sync_claude_quota_from_cache().unwrap();
    assert!((seeded.five_hour_end - 0.95).abs() < 1e-6);

    // 2. A lower reading with resets_at == 0 MUST NOT overwrite 0.95 or wipe resets_at.
    *next_quota.lock().unwrap() = Some(QuotaObservation {
        five_hour_start: 0.40,
        five_hour_end: 0.40,
        resets_at: 0,
        observed_at: now_secs + 5,
    });
    let j_zero = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "check resets_at==0 monotonicity".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: None,
        })
        .await
        .unwrap();
    let _ = engine
        .wait_for_jobs(WaitRequest {
            job_ids: j_zero.job_ids,
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    let after_zero = engine.sync_claude_quota_from_cache().unwrap();
    assert!(
        (after_zero.five_hour_end - 0.95).abs() < 1e-6 && after_zero.resets_at == resets_at,
        "resets_at==0 lower reading must preserve 0.95 and resets_at, got {after_zero:?}"
    );

    // 3. In HeadlessPrint mode, a successful API-key turn (`quota: None`) deletes the persisted
    //    claude-quota-cache.json so an immediate sync_claude_quota_from_cache() stays None!
    *next_quota.lock().unwrap() = None;
    let j_api = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "api key clear".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: None,
        })
        .await
        .unwrap();
    let _ = engine
        .wait_for_jobs(WaitRequest {
            job_ids: j_api.job_ids,
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(
        !claude_quota_cache_path(&parley_home).exists(),
        "HeadlessPrint successful API-key turn must delete claude-quota-cache.json"
    );
    assert!(
        engine.sync_claude_quota_from_cache().is_none(),
        "sync_claude_quota_from_cache must NOT resurrect deleted subscription cache"
    );

    // 4. Stale-epoch turn finishing after `isolate_claude_home` switch must NOT resurrect quota!
    *next_quota.lock().unwrap() = Some(QuotaObservation {
        five_hour_start: 0.94,
        five_hour_end: 0.94,
        resets_at,
        observed_at: now_secs + 10,
    });
    delay_ms.store(250, Ordering::SeqCst);
    let before_runs = started.load(Ordering::SeqCst);
    let j_stale = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "in-flight across home switch".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: None,
        })
        .await
        .unwrap();
    // Wait until runner.run_turn has started (old epoch captured), then switch Claude home.
    let wait_start = std::time::Instant::now() + Duration::from_secs(3);
    while started.load(Ordering::SeqCst) == before_runs && std::time::Instant::now() < wait_start {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    engine
        .update_settings(GlobalSettingsUpdate {
            isolate_claude_home: Some(true),
            ..Default::default()
        })
        .unwrap();
    let _ = engine
        .wait_for_jobs(WaitRequest {
            job_ids: j_stale.job_ids,
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(
        !claude_quota_cache_path(&parley_home).exists(),
        "stale-epoch turn finishing after home switch must NOT write claude-quota-cache.json"
    );
    assert!(
        engine.sync_claude_quota_from_cache().is_none(),
        "stale-epoch turn finishing after home switch must NOT populate in-memory claude_quota"
    );

    // 5. run_delegate_task acquires claude_exec_semaphore BEFORE slot_lock (no repo starvation):
    //    holding all global Claude permits must NOT block acquiring repo's slot lock, and
    //    cancelling the queued delegate job must cancel cleanly without entering run_turn.
    delay_ms.store(0, Ordering::SeqCst);
    let runs_before_del = started.load(Ordering::SeqCst);
    let held_sem = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(
            parley_core::rooms::orchestrator::MAX_CONCURRENT_CLAUDE_EXECUTIONS as u32,
        )
        .unwrap();
    let del = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Claude,
            repo_path: repo.to_string_lossy().to_string(),
            task: "wait behind global semaphore".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: None,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        started.load(Ordering::SeqCst),
        runs_before_del,
        "delegate must wait on claude_exec_semaphore"
    );
    // Cancel while queued on semaphore -> transitions cleanly to Cancelled without holding slot_lock.
    let _ = engine.cancel_job(&del.job_id).await.unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut is_cancelled = false;
    while std::time::Instant::now() < deadline {
        let d = engine.get_job_detail(&del.job_id, 5).unwrap();
        if d.job.status == JobStatus::Cancelled {
            is_cancelled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(is_cancelled, "queued Claude delegate must cancel cleanly");
    assert_eq!(started.load(Ordering::SeqCst), runs_before_del);
    drop(held_sem);

    engine.shutdown().await;
}

#[tokio::test]
async fn consult_and_review_acquire_claude_permit_before_snapshot_and_cancel_cleanly() {
    struct SnapshotInspectRunner {
        vendor: Vendor,
        runs: Arc<AtomicUsize>,
    }

    impl VendorRunner for SnapshotInspectRunner {
        fn vendor(&self) -> Vendor {
            self.vendor
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: self.vendor,
                available: true,
                binary: format!("mock-{}.exe", self.vendor),
                hint: String::new(),
                claude_home: None,
                auth_initialized: Some(true),
                login_command: None,
                uses_user_config_toml: None,
                configured_model: None,
                model_provider: None,
                model_reasoning_effort: None,
                isolated_from_ide: Some(true),
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, req: &TurnRequest) -> parley_core::Result<TurnResult> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if let Some(parent) = req.log_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&req.log_path, "{}\n");
            match req.kind {
                JobKind::Consult => {
                    let hello = std::fs::read_to_string(req.cwd.join("hello.txt"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let queued = std::fs::read_to_string(req.cwd.join("queued_note.txt"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let stance = format!("hello={hello}|queued={queued}");
                    Ok(TurnResult {
                        ok: true,
                        exit_code: 0,
                        raw_text: stance.clone(),
                        structured: Some(json!({
                            "stance": stance,
                            "proposal": "ok",
                            "risks": [],
                            "files_checked": ["hello.txt", "queued_note.txt"]
                        })),
                        duration_sec: 0.01,
                        ..Default::default()
                    })
                }
                JobKind::Review => {
                    let post_q = std::fs::read_to_string(req.cwd.join("post_queue_review.txt"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let summary = format!("post_queue_review={post_q}");
                    Ok(TurnResult {
                        ok: true,
                        exit_code: 0,
                        raw_text: summary.clone(),
                        structured: Some(json!({
                            "verdict": "approve",
                            "summary": summary,
                            "findings": []
                        })),
                        duration_sec: 0.01,
                        ..Default::default()
                    })
                }
                JobKind::Delegate => {
                    std::fs::write(req.cwd.join("feature.txt"), "v1\n")?;
                    Ok(TurnResult {
                        ok: true,
                        exit_code: 0,
                        session_id: "sid_del".to_string(),
                        raw_text: "wrote feature.txt".to_string(),
                        structured: Some(json!({
                            "status": "done",
                            "summary": "wrote feature.txt",
                            "changed_files": ["feature.txt"],
                            "questions": [],
                            "notes": ""
                        })),
                        duration_sec: 0.01,
                        ..Default::default()
                    })
                }
            }
        }
        fn cleanup_session(&self, sid: &str, _wt: Option<&Path>) -> CleanupResult {
            CleanupResult {
                cleaned: true,
                reason: String::new(),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let claude_runs = Arc::new(AtomicUsize::new(0));
    let codex_runs = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(SnapshotInspectRunner {
            vendor: Vendor::Claude,
            runs: claude_runs.clone(),
        }),
    );
    runners.insert(
        Vendor::Codex,
        Arc::new(SnapshotInspectRunner {
            vendor: Vendor::Codex,
            runs: codex_runs.clone(),
        }),
    );

    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();
    let total_permits =
        parley_core::rooms::orchestrator::MAX_CONCURRENT_CLAUDE_EXECUTIONS as u32;

    // 1. Consult waits on the Claude semaphore BEFORE marking Running and BEFORE capturing
    //    ReadonlySnapshot, so edits made while queued appear in the post-queue snapshot baseline
    //    and are NOT misreported as read-only write violations.
    let held_sem = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(total_permits)
        .unwrap();
    let c1 = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "Inspect workspace after queue".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let c1_id = c1.job_ids[0].clone();

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(claude_runs.load(Ordering::SeqCst), 0);
    let c1_queued = engine.get_job_detail(&c1_id, 5).unwrap();
    assert_eq!(
        c1_queued.job.status,
        JobStatus::Queued,
        "consult waiting on Claude semaphore must remain Queued, not Running"
    );
    assert!(
        c1_queued.turns.is_empty(),
        "consult waiting on Claude semaphore must not create a turn before acquiring permit"
    );

    // Mutate workspace while consult is queued behind the Claude semaphore.
    std::fs::write(repo.join("hello.txt"), "edited_while_queued\n").unwrap();
    std::fs::write(repo.join("queued_note.txt"), "post_queue_untracked\n").unwrap();

    drop(held_sem);
    let c1_done = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![c1_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert!(c1_done.done);
    assert_eq!(c1_done.jobs[0].status, JobStatus::Completed);
    assert_eq!(
        c1_done.jobs[0].summary, "hello=edited_while_queued|queued=post_queue_untracked",
        "consult must capture ReadonlySnapshot AFTER acquiring the Claude permit"
    );
    assert!(
        c1_done.jobs[0].warnings.is_empty(),
        "post-queue edits must be in baseline with zero readonly violation warnings: {:?}",
        c1_done.jobs[0].warnings
    );
    assert_eq!(claude_runs.load(Ordering::SeqCst), 1);

    // 2. Cancelling a consult while queued on the Claude semaphore cancels cleanly without
    //    creating a turn or invoking the runner.
    let held_sem2 = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(total_permits)
        .unwrap();
    let c2 = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "Cancel while queued".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let c2_id = c2.job_ids[0].clone();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        engine.get_job_detail(&c2_id, 5).unwrap().job.status,
        JobStatus::Queued
    );
    engine.cancel_job(&c2_id).await.unwrap();
    let c2_done = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![c2_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(c2_done.jobs[0].status, JobStatus::Cancelled);
    drop(held_sem2);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(engine.get_job_detail(&c2_id, 5).unwrap().turns.is_empty());
    assert_eq!(claude_runs.load(Ordering::SeqCst), 1);

    // 3. Review waits on the Claude semaphore BEFORE marking Running and BEFORE computing diff /
    //    capturing ReadonlySnapshot, and cancels cleanly while queued.
    // Restore clean repo before delegate job.
    std::fs::remove_file(repo.join("queued_note.txt")).unwrap();
    run_git(&repo, &["checkout", "--", "hello.txt"], true).unwrap();

    let del = engine
        .submit_delegate(DelegateRequest {
            vendor: Vendor::Codex,
            repo_path: repo.to_string_lossy().to_string(),
            task: "Create feature.txt".to_string(),
            user_verbatim: String::new(),
            job_id: None,
            base_branch: None,
            allowed_paths: Vec::new(),
            model: None,
            effort: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let del_done = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![del.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(del_done.jobs[0].status, JobStatus::AwaitingReview);
    let wt_path = std::path::PathBuf::from(&del_done.jobs[0].worktree_path);

    let held_sem3 = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(total_permits)
        .unwrap();
    let r1 = engine
        .submit_review(ReviewRequest {
            target_job_id: del.job_id.clone(),
            reviewer: Vendor::Claude,
            instructions: "Inspect branch after queue".to_string(),
            model: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(claude_runs.load(Ordering::SeqCst), 1);
    let r1_queued = engine.get_job_detail(&r1.job_id, 5).unwrap();
    assert_eq!(
        r1_queued.job.status,
        JobStatus::Queued,
        "review waiting on Claude semaphore must remain Queued, not Running"
    );
    assert!(r1_queued.turns.is_empty());

    // Advance target branch while review is queued on the Claude semaphore.
    std::fs::write(wt_path.join("post_queue_review.txt"), "seen_post_queue\n").unwrap();
    run_git(&wt_path, &["add", "post_queue_review.txt"], true).unwrap();
    run_git(&wt_path, &["commit", "-m", "post-queue branch update"], true).unwrap();

    drop(held_sem3);
    let r1_done = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![r1.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert_eq!(r1_done.jobs[0].status, JobStatus::Completed);
    assert!(
        r1_done.jobs[0].raw_text.contains("post_queue_review=seen_post_queue"),
        "review must capture ReadonlySnapshot AFTER acquiring Claude permit: {}",
        r1_done.jobs[0].raw_text
    );
    assert!(
        r1_done.jobs[0].diff_stat.contains("post_queue_review.txt"),
        "review diff_stat must reflect post-queue branch state: {}",
        r1_done.jobs[0].diff_stat
    );
    assert!(r1_done.jobs[0].warnings.is_empty());
    assert_eq!(claude_runs.load(Ordering::SeqCst), 2);

    // Cancelled queued review transitions cleanly to Cancelled without creating a turn.
    let held_sem4 = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(total_permits)
        .unwrap();
    let r2 = engine
        .submit_review(ReviewRequest {
            target_job_id: del.job_id.clone(),
            reviewer: Vendor::Claude,
            instructions: "Cancel queued review".to_string(),
            model: None,
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        engine.get_job_detail(&r2.job_id, 5).unwrap().job.status,
        JobStatus::Queued
    );
    engine.cancel_job(&r2.job_id).await.unwrap();
    let r2_done = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![r2.job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(r2_done.jobs[0].status, JobStatus::Cancelled);
    drop(held_sem4);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(engine.get_job_detail(&r2.job_id, 5).unwrap().turns.is_empty());
    assert_eq!(claude_runs.load(Ordering::SeqCst), 2);

    engine.shutdown().await;
}

#[tokio::test]
async fn codex_jobs_share_restricted_semaphore_while_agy_jobs_run_unconstrained_and_zero_agy_ratio_persists() {
    struct CountingRunner {
        vendor: Vendor,
        runs: Arc<AtomicUsize>,
    }

    impl VendorRunner for CountingRunner {
        fn vendor(&self) -> Vendor {
            self.vendor
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: self.vendor,
                available: true,
                binary: format!("mock-{}.exe", self.vendor),
                hint: String::new(),
                claude_home: None,
                auth_initialized: Some(true),
                login_command: None,
                uses_user_config_toml: None,
                configured_model: None,
                model_provider: None,
                model_reasoning_effort: None,
                isolated_from_ide: Some(true),
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, _req: &TurnRequest) -> parley_core::Result<TurnResult> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(TurnResult {
                ok: true,
                exit_code: 0,
                raw_text: format!("{} ok", self.vendor),
                structured: Some(json!({
                    "stance": "approve",
                    "proposal": "ok",
                    "risks": [],
                    "files_checked": ["hello.txt"]
                })),
                duration_sec: 0.01,
                ..Default::default()
            })
        }
        fn cleanup_session(&self, sid: &str, _wp: Option<&Path>) -> CleanupResult {
            CleanupResult {
                cleaned: true,
                reason: String::new(),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            }
        }
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    init_repo(&repo);

    let codex_runs = Arc::new(AtomicUsize::new(0));
    let agy_runs = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(CountingRunner {
            vendor: Vendor::Claude,
            runs: Arc::new(AtomicUsize::new(0)),
        }),
    );
    runners.insert(
        Vendor::Codex,
        Arc::new(CountingRunner {
            vendor: Vendor::Codex,
            runs: codex_runs.clone(),
        }),
    );
    runners.insert(
        Vendor::Agy,
        Arc::new(CountingRunner {
            vendor: Vendor::Agy,
            runs: agy_runs.clone(),
        }),
    );

    let engine =
        ParleyEngine::with_runners(ParleyConfig::new(tmp.path().join("parley-home")), runners)
            .unwrap();

    // 1. Default `agy_auto_rollover_ratio` is 0.0 (native) and `update_settings` preserves 0.0
    //    while still clamping positive values into 0.30..=0.95.
    assert_eq!(engine.config_snapshot().agy_auto_rollover_ratio, 0.0);
    let snap_pos = engine
        .update_settings(parley_core::models::GlobalSettingsUpdate {
            agy_auto_rollover_ratio: Some(0.75),
            ..Default::default()
        })
        .unwrap();
    assert!((snap_pos.agy_auto_rollover_ratio - 0.75).abs() < 1e-5);
    let snap_zero = engine
        .update_settings(parley_core::models::GlobalSettingsUpdate {
            agy_auto_rollover_ratio: Some(0.0),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(snap_zero.agy_auto_rollover_ratio, 0.0);

    // 2. Saturate all 3 shared Claude+Codex permits -> Codex consult MUST wait, while Agy
    //    consult completes immediately without blocking!
    let total_permits =
        parley_core::rooms::orchestrator::MAX_CONCURRENT_RESTRICTED_WORKERS as u32;
    let held = engine
        .restricted_exec_semaphore()
        .try_acquire_many_owned(total_permits)
        .unwrap();

    let codex_sub = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Codex],
            repo_path: repo.to_string_lossy().to_string(),
            question: "Codex waits behind shared 3-worker semaphore".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: Some(30),
        })
        .await
        .unwrap();
    let agy_sub = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Agy],
            repo_path: repo.to_string_lossy().to_string(),
            question: "Agy runs unconstrained".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: Some(30),
        })
        .await
        .unwrap();

    let agy_wait = engine
        .wait_for_jobs(WaitRequest {
            job_ids: agy_sub.job_ids.clone(),
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(agy_wait.jobs[0].status, JobStatus::Completed);
    assert_eq!(agy_runs.load(Ordering::SeqCst), 1);
    assert_eq!(
        codex_runs.load(Ordering::SeqCst),
        0,
        "Codex consult must wait while all 3 Claude+Codex permits are held"
    );
    assert_eq!(
        engine.get_job_detail(&codex_sub.job_ids[0], 5).unwrap().job.status,
        JobStatus::Queued
    );

    drop(held);
    let codex_wait = engine
        .wait_for_jobs(WaitRequest {
            job_ids: codex_sub.job_ids.clone(),
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(codex_wait.jobs[0].status, JobStatus::Completed);
    assert_eq!(codex_runs.load(Ordering::SeqCst), 1);

    engine.shutdown().await;
}
