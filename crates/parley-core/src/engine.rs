//! In-process native Parley engine & async multi-vendor orchestrator.
//!
//! Designed as a zero-UI-dependency handle (`Clone` backed by `Arc<EngineInner>`) that can be
//! embedded directly inside the GPUI desktop app, served over Windows Named Pipe IPC, or run
//! standalone from `parley-cli`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::arbiter::{ArbiterService, ArbiterTestRequest, ArbiterTestResult};
use crate::claude_sync::{
    ensure_claude_statusline_script, sync_claude_env_block, write_claude_runtime_settings_full,
    ClaudeManagedSettingsExtras,
};
use crate::config::{normalize_path, repo_slug, ParleyConfig, RepoConfig};
use crate::error::{ParleyError, Result};
use crate::events::{parse_live_log_line, EventBus};
use crate::git_ops::{
    build_seat_env, ensure_pre_push_hook, get_current_branch, get_symbolic_branch,
    inspect_repo_live, is_ancestor, list_parley_branches, list_tracked_files, resolve_commit,
    run_git, validate_git_repo, validate_workspace_dir, ReadonlySnapshot, SnapshotBase,
    WorktreeManager,
};
use crate::model_catalog::{ModelCatalogManager, ModelCatalogSnapshot};
use crate::models::{
    consult_result_schema, delegate_result_schema, review_result_schema, AutoRelayCapPauseState,
    CleanupResult, ConsultGroup, ConsultRequest, ConsultSubmitResult, DelegateRequest,
    DoctorReport, GlobalSettingsUpdate, HealthSnapshot, JobDetail, JobFilter, JobKind,
    JobLogSnapshot, JobRecord, JobStatus, MergePreview, MergeRequest, MergeResult, ParsedLogEntry,
    ProxyEnvSnapshot, RepoDetail, RepoFilesResult, ReviewRequest, SettingsSnapshot, StatsSnapshot,
    StructuredDiff, UnblockAction, UsageSnapshot, Vendor, WaitMode, WaitRequest, WaitResult,
    WorktreeSlot,
};
use crate::rooms::context::prune_spill_dir;
use crate::rooms::models::{RoomGcReport, RoomGcRequest};
use crate::rooms::orchestrator::{
    delete_branches_detaching_slots, is_live_batch_snapshot, repo_test_report, FolderAccessLock,
    FolderLockMode, RoomControl,
};
use crate::runners::agy::{cleanup_agy_leftover_files, resolve_agy_cli_home, AgyRunner};
use crate::runners::claude::ClaudeRunner;
use crate::runners::claude_pty::{
    ClaudePtyArbiterTransport, ClaudePtyPoolOptions, MAX_WORKER_PTY_SESSIONS,
};
use crate::runners::codex::CodexRunner;
use crate::runners::{TurnRequest, TurnResult, VendorRunner};
use crate::safety::{stage_scan_and_commit, SafetyVerdict};
use crate::skills::{ListSkillsRequest, SkillCatalogSnapshot, SkillRegistry};
use crate::storage::{utc_now_iso, JobUpdate, NewJobRecord, Storage, TurnFinish};
use crate::terminal::TerminalManager;
use crate::updater::{
    apply_staged_update as apply_staged_update_impl, check_for_updates_blocking,
    download_and_verify_update, ApplyUpdateResult, StagedUpdate, UpdateCheckResult, REPO_URL,
};
use crate::usage::UsageMonitor;
use crate::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");

fn short_id(prefix: &str) -> String {
    let hex = Uuid::new_v4().simple().to_string();
    format!("{prefix}_{}", &hex[..8])
}

pub(crate) fn parse_iso_utc(ts: &str) -> Option<DateTime<Utc>> {
    if ts.trim().is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Compute `TurnRequest.timeout_sec`:
/// - Explicit per-call `timeout_sec` always wins (passing `0` defers to global settings).
/// - Otherwise defaults to `0.0` (so runners resolve global `max_turn_timeout_sec` +
///   `idle_timeout_sec` via `resolve_turn_timeouts`), UNLESS a trusted repo config (valid
///   off-repo local override or trusted `.parley.toml`) explicitly overrides `turn_timeout_sec`
///   / `readonly_timeout_sec` to a non-default value.
pub(crate) fn resolve_effective_req_timeout_sec(
    cfg: &ParleyConfig,
    repo_path: Option<&Path>,
    repo_cfg: &RepoConfig,
    untrusted_cfg_warning: Option<&str>,
    explicit_timeout_sec: Option<u64>,
    is_write: bool,
) -> f64 {
    if let Some(explicit) = explicit_timeout_sec {
        return explicit as f64;
    }
    let Some(rp) = repo_path else {
        return 0.0;
    };
    if untrusted_cfg_warning.is_some() {
        return 0.0;
    }
    let trusted = RepoConfig::local_override_path(&cfg.parley_home, rp).is_file()
        || crate::config::repo_config_trust(cfg, rp).trusted;
    if !trusted {
        return 0.0;
    }
    let defaults = RepoConfig::default();
    if is_write {
        if repo_cfg.turn_timeout_sec != defaults.turn_timeout_sec {
            repo_cfg.turn_timeout_sec as f64
        } else {
            0.0
        }
    } else if repo_cfg.readonly_timeout_sec != defaults.readonly_timeout_sec {
        repo_cfg.readonly_timeout_sec as f64
    } else {
        0.0
    }
}

/// Collect trusted extra allowed commands for write turns (and reviews):
/// `repo_cfg.review_extra_allowed_cmds` plus non-empty `repo_cfg.test_cmd` (deduplicated).
pub(crate) fn build_write_extra_allowed_cmds(repo_cfg: &RepoConfig) -> Vec<String> {
    let mut extra_cmds = repo_cfg.review_extra_allowed_cmds.clone();
    let tc = repo_cfg.test_cmd.trim();
    if !tc.is_empty() && !extra_cmds.iter().any(|c| c == tc) {
        extra_cmds.push(tc.to_string());
    }
    extra_cmds
}

/// Format a clear timeout error message distinguishing idle (no-output silence) vs total duration
/// timeout whenever `t_res.timed_out` is true.
pub(crate) fn format_turn_timeout_error_for_engine(
    vendor: Vendor,
    t_res: &TurnResult,
    cfg: &ParleyConfig,
) -> String {
    let existing = t_res.error.trim();
    let lower = existing.to_ascii_lowercase();
    if t_res.timed_out_idle {
        if existing.is_empty() {
            if cfg.idle_timeout_sec > 0 {
                format!(
                    "{} idle timeout: no output for {}s (total {:.1}s)",
                    vendor.display_name(),
                    cfg.idle_timeout_sec,
                    t_res.duration_sec
                )
            } else {
                format!(
                    "{} idle timeout: no output ({:.1}s)",
                    vendor.display_name(),
                    t_res.duration_sec
                )
            }
        } else if !lower.contains("no output") && !lower.contains("idle") {
            format!("Idle timeout (no output): {existing}")
        } else {
            existing.to_string()
        }
    } else if existing.is_empty() {
        format!(
            "{} turn exceeded total duration timeout ({:.1}s)",
            vendor.display_name(),
            t_res.duration_sec
        )
    } else if !lower.contains("timed out") && !lower.contains("timeout") && !lower.contains("total")
    {
        format!("Total duration timeout: {existing}")
    } else {
        existing.to_string()
    }
}

fn build_delegate_prompt(
    task: &str,
    user_verbatim: &str,
    allowed_paths: &[String],
    branch_name: &str,
    is_resume: bool,
    cold_reset_diff: &str,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    if is_resume && cold_reset_diff.is_empty() {
        sections.push(format!("[Parley Follow-up on branch `{branch_name}`]"));
    } else if !cold_reset_diff.is_empty() {
        sections.push(format!(
            "[Parley Fresh Session Continuation on branch `{branch_name}`]\n\
             Your previous session went cold and was reset cleanly. Current branch diff is attached below."
        ));
    } else {
        sections.push(format!(
            "[Parley Task on isolated branch `{branch_name}`]\n\
             Work directly in the current git worktree. Do NOT run `git push`. \
             Leave edits in the working tree (Parley will safety-scan, commit, and run repo tests)."
        ));
    }

    if !user_verbatim.trim().is_empty() {
        sections.push(format!(
            "=== Original User Request (verbatim) ===\n{}",
            user_verbatim.trim()
        ));
    }

    sections.push(format!("=== Task Instructions ===\n{}", task.trim()));

    if !allowed_paths.is_empty() {
        let list = allowed_paths
            .iter()
            .map(|p| format!("- {p}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!(
            "=== Expected Scope (soft boundary; touching files outside emits a warning) ===\n{list}"
        ));
    }

    if !cold_reset_diff.is_empty() {
        sections.push(format!(
            "=== Current Branch Diff ===\n```diff\n{cold_reset_diff}\n```"
        ));
    }

    sections.push(
        "When finished (or if blocked needing clarification), return a concise summary with \
         `status` (`done`/`blocked`/`needs_input`), `summary`, `changed_files`, `questions`, and `notes`."
            .to_string(),
    );
    sections.join("\n\n")
}

fn build_consult_prompt(question: &str, user_verbatim: &str, files: &[String]) -> String {
    let mut sections = vec![
        "[Parley Parallel Read-Only Consultation]\n\
         You are giving an independent architectural / engineering opinion BEFORE implementation.\n\
         RULES: STRICTLY READ-ONLY. Do NOT modify, create, or delete any repository files. \
         Inspect the relevant code directly and give an honest, direct assessment."
            .to_string(),
    ];
    if !user_verbatim.trim().is_empty() && user_verbatim.trim() != question.trim() {
        sections.push(format!(
            "=== Original User Words (verbatim) ===\n{}",
            user_verbatim.trim()
        ));
    }
    sections.push(format!("=== Question ===\n{}", question.trim()));
    if !files.is_empty() {
        let list = files
            .iter()
            .map(|f| format!("- {f}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("=== Focus Files ===\n{list}"));
    }
    sections.push(
        "Respond concisely with `stance`, `proposal`, `risks` (concrete technical risks), and `files_checked`."
            .to_string(),
    );
    sections.join("\n\n")
}

fn build_review_prompt(
    target_job: &JobRecord,
    diff_stat: &str,
    diff_text: &str,
    instructions: &str,
) -> String {
    let mut sections = vec![format!(
        "[Parley Cross-Vendor Code Review for job `{}` (author: `{}`, branch: `{}`)]\n\
         RULES: STRICTLY READ-ONLY. Inspect the diff, test output, and surrounding codebase to catch \
         real bugs, edge cases, contract mismatches, or security regressions.\n\
         Your working directory is a checkout of `{}` with the author's changes applied.",
        target_job.job_id, target_job.vendor, target_job.branch_name, target_job.branch_name
    )];
    if !target_job.user_verbatim.is_empty() {
        sections.push(format!(
            "=== Original User Request ===\n{}",
            target_job.user_verbatim
        ));
    }
    sections.push(format!("=== Author Task ===\n{}", target_job.prompt));
    if !instructions.trim().is_empty() {
        sections.push(format!(
            "=== Specific Review Focus ===\n{}",
            instructions.trim()
        ));
    }
    sections.push(format!(
        "=== Diff Stat (`{}...{}`) ===\n{}",
        target_job.base_branch,
        target_job.branch_name,
        if diff_stat.is_empty() {
            "(empty)"
        } else {
            diff_stat
        }
    ));
    if let Some(code) = target_job.test_exit_code {
        let tail: String = target_job
            .test_output
            .chars()
            .rev()
            .take(4000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        sections.push(format!(
            "=== Automated Test Result (exit_code={code}) ===\n{tail}"
        ));
    }
    sections.push(format!(
        "=== Diff ===\n```diff\n{}\n```",
        if diff_text.is_empty() {
            "(no diff)"
        } else {
            diff_text
        }
    ));
    sections.push(
        "Return `verdict` (`approve` or `request_changes`), `summary`, and `findings` \
         (each with `severity`: `blocker`/`warning`/`nit`, `file`, `line`, `issue`, `suggestion`)."
            .to_string(),
    );
    sections.join("\n\n")
}

/// Take the per-`PARLEY_HOME` engine lock. Only one engine may own a home at a time: the
/// startup recovery marks every queued/running job as interrupted, and the per-vendor locks
/// that keep two agents out of one worktree slot only exist inside a single process.
fn acquire_instance_lock(config: &ParleyConfig) -> Result<std::fs::File> {
    let path = config.data_dir().join("engine.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(ParleyError::AlreadyRunning(format!(
            "another Parley engine (desktop app or `parley --standalone`) owns {}",
            config.parley_home.display()
        ))),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(crate) struct EngineInner {
    /// Held for the engine's lifetime; released by the OS when the process exits.
    _instance_lock: std::fs::File,
    pub(crate) config: Arc<RwLock<ParleyConfig>>,
    pub(crate) storage: Arc<Storage>,
    pub(crate) events: Arc<EventBus>,
    pub(crate) worktrees: WorktreeManager,
    pub(crate) usage: UsageMonitor,
    pub(crate) model_catalog: Arc<ModelCatalogManager>,
    pub(crate) skill_registry: Arc<SkillRegistry>,
    pub(crate) terminals: Arc<TerminalManager>,
    pub(crate) runners: HashMap<Vendor, Arc<dyn VendorRunner>>,
    pub(crate) vendor_locks: HashMap<Vendor, Arc<AsyncMutex<()>>>,
    /// Shared per-engine worker concurrency semaphore for `Claude` + `Codex`
    /// (`MAX_CONCURRENT_RESTRICTED_WORKERS = 3`). `Vendor::Agy` is unconstrained.
    pub(crate) restricted_exec_sem: Arc<tokio::sync::Semaphore>,
    /// Room collaboration arbiter service (with its own dedicated 1-permit CLI gate, keeping
    /// total local `Claude + Codex` concurrency strictly `3 workers + 1 arbiter <= 4`).
    pub(crate) arbiter: ArbiterService,
    /// Dedicated lightweight zero-tool interactive ConPTY transport for Claude CLI arbiter.
    pub(crate) claude_arbiter_transport: Arc<ClaudePtyArbiterTransport>,
    pub(crate) resource_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    pub(crate) direct_repo_rwlocks: Mutex<HashMap<String, Arc<FolderAccessLock>>>,
    pub(crate) room_controls: Mutex<HashMap<String, Arc<RoomControl>>>,
    pub(crate) cancel_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
    pub(crate) bg_tasks: Mutex<HashMap<String, JoinHandle<()>>>,
    pub(crate) update_cache: Mutex<Option<(Instant, UpdateCheckResult)>>,
    pub(crate) state_notify: Notify,
    /// Latest Claude five-hour quota reading from any turn (the quota is account-wide).
    pub(crate) claude_quota: Mutex<Option<crate::runners::QuotaObservation>>,
    /// Monotonic epoch bumped whenever Claude home or execution mode switches so late/stale
    /// telemetry from pre-switch turns or cache reads cannot resurrect old-account quota.
    pub(crate) claude_config_epoch: AtomicU64,
    /// Idle periods (`session@last_active_at`) the idle-compaction sweep already tried.
    pub(crate) idle_compact_attempts: Mutex<std::collections::HashSet<String>>,
    /// Rooms whose auto-relay skipped Claude at the quota brake and still wait for the user.
    /// Kept here (not only in a window) so it survives the window being rebuilt from the tray.
    pub(crate) quota_pauses: Mutex<HashMap<String, QuotaPause>>,
    /// Rooms whose auto-relay paused because Claude reached the configured auto-relay round cap.
    /// Kept in-memory on the engine (mirroring `quota_pauses`) so UI/IPC never block on SQLite
    /// event replay and survive window rebuilds / broadcast lag cleanly.
    pub(crate) auto_relay_cap_pauses: Mutex<HashMap<String, AutoRelayCapPauseState>>,
    /// Background tasks started by room replies.
    pub(crate) room_tasks: Mutex<crate::rooms::tasks::RoomTasks>,
    /// Who holds each exclusive resource, for the queue message.
    pub(crate) exclusive_holders: Mutex<HashMap<String, String>>,
}

/// A room whose auto-relay stopped handing turns to Claude at the 90% five-hour quota brake.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QuotaPause {
    /// Five-hour utilization (0..1) when the relay paused.
    pub util: f64,
    /// Window reset as unix seconds (0 = unknown).
    pub resets_at: u64,
    /// Unix seconds when the pause was recorded (bounds a pause whose reset time is unknown).
    pub observed_at: u64,
    /// The skipped relay was a write turn.
    pub write: bool,
}

impl QuotaPause {
    /// Still relevant: its five-hour window has not reset (unknown reset: at most five hours).
    pub fn still_current(&self, now_unix: u64) -> bool {
        if self.resets_at > 0 {
            now_unix < self.resets_at
        } else {
            now_unix < self.observed_at.saturating_add(5 * 3600)
        }
    }
}

/// `bg_tasks` key of the endless idle-compaction sweep (aborted, not awaited, on shutdown).
pub(crate) const IDLE_COMPACTOR_TASK: &str = "room_idle_compactor";

/// Primary in-process handle to the native Parley backend engine.
#[derive(Clone)]
pub struct ParleyEngine {
    pub(crate) inner: Arc<EngineInner>,
}

impl ParleyEngine {
    pub fn open(mut config: ParleyConfig) -> Result<Self> {
        config.ensure_dirs()?;
        config.load_global_overrides();
        crate::network::apply(&config.network_proxy);
        let shared_config = Arc::new(RwLock::new(config));
        let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
        runners.insert(
            Vendor::Claude,
            Arc::new(ClaudeRunner::with_shared_config_and_pty_options(
                shared_config.clone(),
                ClaudePtyPoolOptions {
                    max_live_sessions: MAX_WORKER_PTY_SESSIONS,
                    ..Default::default()
                },
            )),
        );
        runners.insert(
            Vendor::Codex,
            Arc::new(CodexRunner::with_shared_config(shared_config.clone())),
        );
        runners.insert(
            Vendor::Agy,
            Arc::new(AgyRunner::with_shared_config(shared_config.clone())),
        );
        Self::with_shared_config_and_runners(shared_config, runners)
    }

    pub fn with_runners(
        mut config: ParleyConfig,
        runners: HashMap<Vendor, Arc<dyn VendorRunner>>,
    ) -> Result<Self> {
        config.ensure_dirs()?;
        config.load_global_overrides();
        let shared_config = Arc::new(RwLock::new(config));
        Self::with_shared_config_and_runners_and_skills(
            shared_config,
            runners,
            SkillRegistry::new(),
        )
    }

    pub fn with_runners_and_skill_registry(
        mut config: ParleyConfig,
        runners: HashMap<Vendor, Arc<dyn VendorRunner>>,
        skill_registry: SkillRegistry,
    ) -> Result<Self> {
        config.ensure_dirs()?;
        config.load_global_overrides();
        let shared_config = Arc::new(RwLock::new(config));
        Self::with_shared_config_and_runners_and_skills(shared_config, runners, skill_registry)
    }

    fn with_shared_config_and_runners(
        shared_config: Arc<RwLock<ParleyConfig>>,
        runners: HashMap<Vendor, Arc<dyn VendorRunner>>,
    ) -> Result<Self> {
        Self::with_shared_config_and_runners_and_skills(
            shared_config,
            runners,
            SkillRegistry::new(),
        )
    }

    fn with_shared_config_and_runners_and_skills(
        shared_config: Arc<RwLock<ParleyConfig>>,
        runners: HashMap<Vendor, Arc<dyn VendorRunner>>,
        skill_registry: SkillRegistry,
    ) -> Result<Self> {
        let config = shared_config.read().expect("config read lock").clone();
        config.ensure_dirs()?;
        let instance_lock = acquire_instance_lock(&config)?;
        ensure_pre_push_hook(&config.hooks_dir())?;

        let storage = Arc::new(Storage::open(config.db_path(), config.jobs_dir())?);
        let events = Arc::new(EventBus::new(storage.clone(), 2000));
        let worktrees = WorktreeManager::new(storage.clone());
        let usage = UsageMonitor::with_parley_home(storage.clone(), config.parley_home.clone(), 60);
        let model_catalog = Arc::new(ModelCatalogManager::new(shared_config.clone()));
        let skill_registry = Arc::new(skill_registry);
        let terminals = Arc::new(TerminalManager::new());

        let mut vendor_locks = HashMap::new();
        for v in Vendor::ALL {
            vendor_locks.insert(v, Arc::new(AsyncMutex::new(())));
        }

        let claude_arbiter_transport =
            Arc::new(ClaudePtyArbiterTransport::new(shared_config.clone()));
        let arbiter = ArbiterService::new(
            shared_config.clone(),
            Some(claude_arbiter_transport.clone()),
        );

        let engine = Self {
            inner: Arc::new(EngineInner {
                _instance_lock: instance_lock,
                config: shared_config,
                storage,
                events,
                worktrees,
                usage,
                model_catalog,
                skill_registry,
                terminals,
                runners,
                vendor_locks,
                restricted_exec_sem: Arc::new(tokio::sync::Semaphore::new(
                    crate::rooms::orchestrator::MAX_CONCURRENT_RESTRICTED_WORKERS,
                )),
                arbiter,
                claude_arbiter_transport,
                resource_locks: Mutex::new(HashMap::new()),
                room_tasks: Mutex::new(Default::default()),
                exclusive_holders: Mutex::new(HashMap::new()),
                direct_repo_rwlocks: Mutex::new(HashMap::new()),
                room_controls: Mutex::new(HashMap::new()),
                cancel_flags: Mutex::new(HashMap::new()),
                bg_tasks: Mutex::new(HashMap::new()),
                update_cache: Mutex::new(None),
                state_notify: Notify::new(),
                claude_quota: Mutex::new(None),
                claude_config_epoch: AtomicU64::new(0),
                idle_compact_attempts: Mutex::new(std::collections::HashSet::new()),
                quota_pauses: Mutex::new(HashMap::new()),
                auto_relay_cap_pauses: Mutex::new(HashMap::new()),
            }),
        };
        engine.startup()?;
        Ok(engine)
    }

    pub fn startup(&self) -> Result<()> {
        let _ = self.inner.storage.ensure_room_ux_columns()?;
        let _ = self.inner.storage.mark_interrupted_jobs_on_startup()?;
        let _ = self.inner.storage.recover_interrupted_room_messages()?;
        self.inner.storage.recover_interrupted_room_tasks()?;
        let cfg = self.config_snapshot();
        if cfg.isolate_claude_home {
            sync_claude_env_block(&cfg.claude_home(), None);
        } else {
            let statusline_cmd = ensure_claude_statusline_script(&cfg.parley_home).ok();
            let _ = write_claude_runtime_settings_full(
                &cfg.hooks_dir().join("claude-runtime-settings.json"),
                &cfg.claude_home(),
                None,
                None,
                cfg.claude_inherit_user_mcp_and_skills,
                ClaudeManagedSettingsExtras {
                    status_line_command: statusline_cmd.as_deref(),
                    stop_hook_command: None,
                    ..Default::default()
                },
            );
        }
        let _ = self.sync_claude_quota_from_cache();
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.close_room_tasks();
        {
            let flags = self.inner.cancel_flags.lock().expect("cancel_flags lock");
            for flag in flags.values() {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut map = self.inner.bg_tasks.lock().expect("bg_tasks lock");
            // The idle-compaction sweep never finishes on its own; awaiting it would hold exit
            // until the deadline below. Its in-flight compactions run as their own tasks and are
            // registered as room runs, so `shutdown_rooms` below cancels them (kills claude.exe).
            if let Some(sweep) = map.remove(IDLE_COMPACTOR_TASK) {
                sweep.abort();
            }
            map.drain().map(|(_, h)| h).collect()
        };
        // Let cancelled turns kill their process trees and record `cancelled` (runners poll
        // the flag every 80 ms; a tree kill waits up to 5 s). Aborting first left those jobs
        // `running` in the database, to be reported as "App restarted" on the next start.
        let deadline = Instant::now() + Duration::from_secs(8);
        self.shutdown_rooms(deadline).await;
        for mut h in handles {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if tokio::time::timeout(remaining, &mut h).await.is_err() {
                h.abort();
            }
        }
        let runners: Vec<Arc<dyn VendorRunner>> = self.inner.runners.values().cloned().collect();
        let arbiter_pty = self.inner.claude_arbiter_transport.clone();
        let _ = tokio::task::spawn_blocking(move || {
            arbiter_pty.shutdown();
            for runner in runners {
                runner.shutdown();
            }
        })
        .await;
        self.inner.terminals.kill_all();
    }

    /// Access the engine's unified multi-vendor skill discovery registry.
    pub fn skill_registry(&self) -> &Arc<SkillRegistry> {
        &self.inner.skill_registry
    }

    /// Discover global, plugin, and optional project-local skills across Claude, Antigravity,
    /// Codex, and shared `~/.agents` roots (runs filesystem scan inside `spawn_blocking`).
    pub async fn list_skills(&self, req: ListSkillsRequest) -> Result<SkillCatalogSnapshot> {
        let explicit_repo = req
            .repo_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let repo_path = match explicit_repo {
            Some(p) => Some(p),
            None => {
                if let Some(rid) = req
                    .room_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let Some(room) = self.inner.storage.get_room(rid)? else {
                        return Err(ParleyError::NotFound(format!("Room `{rid}` not found")));
                    };
                    let rp = room.repo_path.trim();
                    if rp.is_empty() {
                        None
                    } else {
                        Some(PathBuf::from(rp))
                    }
                } else {
                    None
                }
            }
        };

        let cfg = self.config_snapshot();
        let registry = self.inner.skill_registry.clone();
        let refresh = req.refresh;
        let include_builtin = req.include_builtin;
        tokio::task::spawn_blocking(move || {
            registry.list_skills(&cfg, repo_path.as_deref(), refresh, include_builtin)
        })
        .await
        .map_err(|e| ParleyError::Runner(format!("skill scan task failed: {e}")))
    }

    /// Access the engine's room collaboration arbiter service (dedicated 1-permit CLI gate +
    /// external API client; tests may attach a mock transport via `set_mock_transport`).
    pub fn arbiter(&self) -> &ArbiterService {
        &self.inner.arbiter
    }

    /// Test arbiter connectivity against the saved arbiter config or an unsaved Settings draft.
    pub async fn test_arbiter_connection(
        &self,
        req: Option<ArbiterTestRequest>,
    ) -> ArbiterTestResult {
        self.inner.arbiter.test_connection(req).await
    }

    /// Current monotonic Claude configuration epoch (bumped when `isolate_claude_home` or
    /// `claude_execution_mode` switches).
    pub fn claude_config_epoch(&self) -> u64 {
        self.inner.claude_config_epoch.load(Ordering::SeqCst)
    }

    /// Keep the account-wide Claude five-hour reading current from any Claude turn (rooms and
    /// delegate / consult / review jobs alike); a successful turn reporting none clears it.
    #[allow(dead_code)]
    pub(crate) fn note_claude_quota(&self, vendor: Vendor, t_res: &crate::runners::TurnResult) {
        if vendor == Vendor::Claude {
            self.note_claude_reading(t_res.quota, t_res.ok);
        }
    }

    /// Epoch-checked variant of [`note_claude_quota`]: silently drops readings belonging to an
    /// older Claude configuration epoch (e.g. a turn started before an `isolate_claude_home` switch).
    pub(crate) fn note_claude_quota_for_epoch(
        &self,
        vendor: Vendor,
        t_res: &crate::runners::TurnResult,
        epoch: u64,
    ) {
        if vendor == Vendor::Claude {
            self.note_claude_reading_for_epoch(t_res.quota, t_res.ok, epoch);
        }
    }

    /// The one place Claude's five-hour reading is updated (turns, jobs, compactions, and
    /// `statusLine` cache syncs).
    /// `ok` = the run succeeded, so a missing reading means "no subscription quota" (API key).
    /// Readings are parsed only after claude.exe exits (or asynchronously via `statusLine`), so
    /// arrival order says little: within one five-hour window (±120s jitter tolerance) usage
    /// never goes down, so the higher reading wins; a reading from an older window is ignored.
    #[allow(dead_code)]
    pub(crate) fn note_claude_reading(
        &self,
        reading: Option<crate::runners::QuotaObservation>,
        ok: bool,
    ) {
        let epoch = self.claude_config_epoch();
        let _ = self.note_claude_reading_with_source_for_epoch(
            reading,
            ok,
            Some("turn_telemetry"),
            epoch,
        );
    }

    /// Epoch-checked variant of [`note_claude_reading`].
    pub(crate) fn note_claude_reading_for_epoch(
        &self,
        reading: Option<crate::runners::QuotaObservation>,
        ok: bool,
        epoch: u64,
    ) {
        let _ = self.note_claude_reading_with_source_for_epoch(
            reading,
            ok,
            Some("turn_telemetry"),
            epoch,
        );
    }

    fn note_claude_reading_with_source_for_epoch(
        &self,
        reading: Option<crate::runners::QuotaObservation>,
        ok: bool,
        persist_source: Option<&str>,
        expected_epoch: u64,
    ) -> Option<crate::runners::QuotaObservation> {
        if self.claude_config_epoch() != expected_epoch {
            return None;
        }
        let cfg = self.config_snapshot();
        let is_interactive_pty =
            cfg.claude_execution_mode == crate::config::ClaudeExecutionMode::InteractivePty;
        let cached_fallback = if reading.is_none() && ok && is_interactive_pty {
            crate::usage::quota_observation_from_claude_cache_for_mode(
                &cfg.parley_home,
                cfg.isolate_claude_home,
            )
        } else {
            None
        };
        let effective_reading = reading.or(cached_fallback);
        let now_unix = crate::runners::claude::unix_now_secs();

        let (current, state_changed, cleared_intentionally) = {
            let mut slot = self.inner.claude_quota.lock().expect("claude_quota lock");
            if self.claude_config_epoch() != expected_epoch {
                return None;
            }
            let prev = *slot;
            let mut changed = false;
            let mut intentional_clear = false;

            match (effective_reading, *slot) {
                (Some(mut new), Some(old)) => {
                    if new.observed_at == 0 {
                        new.observed_at = now_unix;
                    }
                    let old_obs_at = if old.observed_at > 0 {
                        old.observed_at
                    } else {
                        now_unix
                    };
                    let old_pct = if old.five_hour_end <= 1.0 {
                        (old.five_hour_end * 100.0).clamp(0.0, 100.0)
                    } else {
                        old.five_hour_end.clamp(0.0, 100.0)
                    };
                    let new_pct = if new.five_hour_end <= 1.0 {
                        (new.five_hour_end * 100.0).clamp(0.0, 100.0)
                    } else {
                        new.five_hour_end.clamp(0.0, 100.0)
                    };
                    let old_w = crate::usage::ClaudeQuotaWindowCache {
                        used_percentage: old_pct,
                        resets_at: old.resets_at,
                        observed_at: old_obs_at,
                    };
                    let new_w = crate::usage::ClaudeQuotaWindowCache {
                        used_percentage: new_pct,
                        resets_at: new.resets_at,
                        observed_at: new.observed_at,
                    };
                    let (merged_opt, accepted) = crate::usage::merge_quota_window(
                        Some(old_w),
                        Some(new_w),
                        old_obs_at,
                        new.observed_at,
                        now_unix,
                        5 * 3600,
                    );
                    if accepted {
                        if let Some(merged_w) = merged_opt {
                            let merged_end = (merged_w.used_percentage / 100.0).clamp(0.0, 1.0);
                            let merged_obs = crate::runners::QuotaObservation {
                                five_hour_start: if new.five_hour_start.is_finite() {
                                    new.five_hour_start.clamp(0.0, 1.0)
                                } else {
                                    merged_end
                                },
                                five_hour_end: merged_end,
                                resets_at: merged_w.resets_at,
                                observed_at: merged_w.observed_at,
                            };
                            *slot = Some(merged_obs);
                            changed = prev != *slot;
                        }
                    }
                }
                (Some(mut new), None) => {
                    if new.five_hour_end.is_finite() {
                        new.five_hour_end = if new.five_hour_end <= 1.0 {
                            new.five_hour_end.clamp(0.0, 1.0)
                        } else {
                            (new.five_hour_end / 100.0).clamp(0.0, 1.0)
                        };
                        new.five_hour_start = if new.five_hour_start.is_finite() {
                            if new.five_hour_start <= 1.0 {
                                new.five_hour_start.clamp(0.0, 1.0)
                            } else {
                                (new.five_hour_start / 100.0).clamp(0.0, 1.0)
                            }
                        } else {
                            new.five_hour_end
                        };
                        if new.observed_at == 0 {
                            new.observed_at = now_unix;
                        }
                        *slot = Some(new);
                        changed = true;
                    }
                }
                (None, Some(old)) if ok && is_interactive_pty && old.still_current(now_unix) => {
                    // In InteractivePty mode quota arrives asynchronously via official `statusLine`
                    // rather than per-turn `rate_limit_event`; never wipe a still-current reading.
                }
                (None, prev_val) if ok => {
                    *slot = None;
                    intentional_clear = !is_interactive_pty && reading.is_none();
                    changed = prev_val.is_some();
                }
                (None, _) => {}
            }
            (*slot, changed, intentional_clear)
        };

        if let (Some(new_obs), Some(src)) = (reading, persist_source) {
            crate::usage::record_claude_quota_observation_for_mode_if(
                &cfg.parley_home,
                cfg.isolate_claude_home,
                new_obs,
                src,
                || self.claude_config_epoch() == expected_epoch,
            );
        } else if cleared_intentionally {
            // In HeadlessPrint mode, a successful API-key turn reporting no quota clears the
            // persisted subscription cache under lock so `sync_claude_quota_from_cache()` cannot
            // immediately resurrect a stale >=90% reading from disk.
            crate::usage::delete_claude_quota_cache_for_mode_if(
                &cfg.parley_home,
                cfg.isolate_claude_home,
                || self.claude_config_epoch() == expected_epoch,
            );
        }

        // A fresh accepted reading under the brake (or intentional API-key clear) ends every
        // pending quota pause.
        let fresh = (state_changed && effective_reading.is_some())
            || (ok && current.is_none() && (state_changed || cleared_intentionally));
        if fresh
            && current.map_or(true, |q| {
                q.five_hour_end < crate::rooms::orchestrator::AUTO_CHAT_CLAUDE_QUOTA_BRAKE
            })
        {
            let rooms: Vec<String> = self
                .inner
                .quota_pauses
                .lock()
                .expect("quota_pauses lock")
                .keys()
                .cloned()
                .collect();
            for room_id in rooms {
                self.clear_quota_pause(&room_id);
            }
        }
        // Only broadcast `claude.quota` when state actually changed so rejected/unchanged
        // readings do not spam duplicate UI updates.
        if state_changed {
            if let Some(q) = current {
                self.inner.events.emit_ephemeral(
                    "claude.quota",
                    serde_json::json!({
                        "five_hour_end": q.five_hour_end,
                        "resets_at": q.resets_at,
                        "observed_at": q.observed_at,
                    }),
                    "",
                );
            } else {
                self.inner.events.emit_ephemeral(
                    "claude.quota",
                    serde_json::json!({ "cleared": true }),
                    "",
                );
            }
        }
        current
    }

    /// Synchronize the engine's in-memory five-hour Claude quota state from
    /// `<parley_home>/data/claude-quota-cache.json` (written by Claude Code's official
    /// `statusLine` hook or prior turn telemetry), feeding updates into `note_claude_reading`
    /// so the 90% auto-relay brake and `claude.quota` UI events stay current.
    ///
    /// When the cached window is absent/expired and the in-memory reading has expired, prunes
    /// the expired in-memory slot and emits `claude.quota { "cleared": true }`.
    pub fn sync_claude_quota_from_cache(&self) -> Option<crate::runners::QuotaObservation> {
        let epoch = self.claude_config_epoch();
        let cfg = self.config_snapshot();
        let now_unix = crate::runners::claude::unix_now_secs();
        let obs_opt = crate::usage::quota_observation_from_claude_cache_for_mode(
            &cfg.parley_home,
            cfg.isolate_claude_home,
        );
        if self.claude_config_epoch() != epoch {
            return None;
        }
        match obs_opt {
            Some(obs) => {
                self.note_claude_reading_with_source_for_epoch(Some(obs), false, None, epoch)
            }
            None => {
                let mut cleared_expired = false;
                let current = {
                    let mut slot = self.inner.claude_quota.lock().expect("claude_quota lock");
                    if self.claude_config_epoch() != epoch {
                        return None;
                    }
                    if let Some(old) = *slot {
                        if !old.still_current(now_unix) {
                            *slot = None;
                            cleared_expired = true;
                        }
                    }
                    *slot
                };
                if cleared_expired {
                    let rooms: Vec<String> = self
                        .inner
                        .quota_pauses
                        .lock()
                        .expect("quota_pauses lock")
                        .keys()
                        .cloned()
                        .collect();
                    for room_id in rooms {
                        self.clear_quota_pause(&room_id);
                    }
                    self.inner.events.emit_ephemeral(
                        "claude.quota",
                        serde_json::json!({ "cleared": true }),
                        "",
                    );
                }
                current
            }
        }
    }

    /// Rooms currently paused at the Claude quota brake (expired pauses are dropped).
    pub fn quota_pauses(&self) -> HashMap<String, QuotaPause> {
        let now = crate::runners::claude::unix_now_secs();
        let mut map = self.inner.quota_pauses.lock().expect("quota_pauses lock");
        map.retain(|_, p| p.still_current(now));
        map.clone()
    }

    /// Record a quota pause for a room (auto-relay skipped Claude).
    /// Also supersedes any pending auto-relay cap pause for that room.
    pub(crate) fn set_quota_pause(&self, room_id: &str, pause: QuotaPause) {
        {
            self.inner
                .quota_pauses
                .lock()
                .expect("quota_pauses lock")
                .insert(room_id.to_string(), pause);
        }
        self.clear_auto_relay_cap_pause(room_id);
    }

    /// Drop a room's quota pause (the user answered it, or the room went away) and tell windows.
    /// Also clears any superseded auto-relay cap pause for that room.
    pub fn clear_quota_pause(&self, room_id: &str) {
        let removed = self
            .inner
            .quota_pauses
            .lock()
            .expect("quota_pauses lock")
            .remove(room_id)
            .is_some();
        if removed {
            self.inner.events.emit_ephemeral(
                "room.quota_pause.cleared",
                serde_json::json!({ "room_id": room_id }),
                room_id,
            );
        }
        self.clear_auto_relay_cap_pause(room_id);
    }

    /// Public UI Dismiss wrapper for a room's quota pause (also clears any auto-relay cap pause).
    pub fn dismiss_quota_pause(&self, room_id: &str) {
        self.clear_quota_pause(room_id);
    }

    /// Rooms currently paused at the Claude auto-relay round cap.
    pub fn auto_relay_cap_pauses(&self) -> HashMap<String, AutoRelayCapPauseState> {
        self.inner
            .auto_relay_cap_pauses
            .lock()
            .expect("auto_relay_cap_pauses lock")
            .clone()
    }

    /// Record an auto-relay round-cap pause for a room.
    pub fn set_auto_relay_cap_pause(&self, pause: AutoRelayCapPauseState) {
        self.inner
            .auto_relay_cap_pauses
            .lock()
            .expect("auto_relay_cap_pauses lock")
            .insert(pause.room_id.clone(), pause);
    }

    /// Clear a room's auto-relay round-cap pause and broadcast an ephemeral clear event if present.
    pub fn clear_auto_relay_cap_pause(&self, room_id: &str) {
        let removed = self
            .inner
            .auto_relay_cap_pauses
            .lock()
            .expect("auto_relay_cap_pauses lock")
            .remove(room_id)
            .is_some();
        if removed {
            self.inner.events.emit_ephemeral(
                "room.auto_relay_cap.cleared",
                serde_json::json!({ "room_id": room_id }),
                room_id,
            );
        }
    }

    /// Public UI Dismiss wrapper for a room's auto-relay round-cap pause.
    pub fn dismiss_auto_relay_cap_pause(&self, room_id: &str) {
        self.clear_auto_relay_cap_pause(room_id);
    }

    /// Quota note + usage-log line for a delegate / consult / review turn.
    pub(crate) fn record_job_turn_for_epoch(
        &self,
        kind: &str,
        job_id: &str,
        vendor: Vendor,
        t_res: &crate::runners::TurnResult,
        claude_epoch: u64,
    ) {
        self.note_claude_quota_for_epoch(vendor, t_res, claude_epoch);
        crate::usage_log::append_usage_event(
            &self.config_snapshot(),
            "job_turn",
            crate::usage_log::with_fields(
                crate::usage_log::turn_usage_fields(t_res),
                serde_json::json!({ "job_kind": kind, "job_id": job_id, "vendor": vendor.as_str() }),
            ),
        );
    }

    pub fn config_snapshot(&self) -> ParleyConfig {
        self.inner.config.read().expect("config read lock").clone()
    }

    pub fn events(&self) -> &Arc<EventBus> {
        &self.inner.events
    }

    pub fn terminals(&self) -> &Arc<TerminalManager> {
        &self.inner.terminals
    }

    /// Return read-only screen snapshots of all live interactive Claude ConPTY sessions
    /// managed by the engine (used by the desktop terminal drawer's read-only preview).
    pub fn active_claude_pty_snapshots(
        &self,
    ) -> Vec<crate::runners::claude_pty::ClaudePtySnapshot> {
        self.inner
            .runners
            .get(&Vendor::Claude)
            .map(|r| r.active_pty_snapshots())
            .unwrap_or_default()
    }

    pub fn storage(&self) -> &Arc<Storage> {
        &self.inner.storage
    }

    pub(crate) fn notify_state_change(&self) {
        self.inner.state_notify.notify_waiters();
    }

    /// Acquire a global per-engine restricted-vendor (`Claude` + `Codex`) execution permit from
    /// `restricted_exec_semaphore()` (shared across rooms and delegate/consult/review jobs) with
    /// cooperative cancellation support. Returns `Ok(None)` immediately for `Vendor::Agy`.
    async fn acquire_job_restricted_permit(
        &self,
        vendor: Vendor,
        cancel: &AtomicBool,
    ) -> Result<Option<tokio::sync::OwnedSemaphorePermit>> {
        if !crate::rooms::orchestrator::is_restricted_concurrency_vendor(vendor) {
            return Ok(None);
        }
        if cancel.load(Ordering::SeqCst) {
            return Err(ParleyError::Cancelled("Cancelled".to_string()));
        }
        let sem = self.restricted_exec_semaphore();
        if let Ok(permit) = sem.clone().try_acquire_owned() {
            return Ok(Some(permit));
        }
        let acquire_fut = sem.acquire_owned();
        tokio::pin!(acquire_fut);
        loop {
            tokio::select! {
                biased;
                res = &mut acquire_fut => {
                    let permit = res.map_err(|_| {
                        ParleyError::Runner("Restricted execution semaphore closed".to_string())
                    })?;
                    if cancel.load(Ordering::SeqCst) {
                        drop(permit);
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                    return Ok(Some(permit));
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(ParleyError::Cancelled("Cancelled".to_string()));
                    }
                }
            }
        }
    }

    async fn prepare_readonly_snapshot(
        &self,
        repo_path: &Path,
        vendor: Vendor,
        base: SnapshotBase,
    ) -> Result<ReadonlySnapshot> {
        let eng = self.clone();
        let cfg = self.config_snapshot();
        let rp = repo_path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            eng.inner
                .worktrees
                .prepare_readonly_snapshot(&cfg, &rp, vendor.as_str(), &base)
        })
        .await
        .map_err(|e| ParleyError::Git(format!("snapshot join error: {e}")))?
    }

    /// Reset the snapshot after a read-only turn and turn any write the agent made into a
    /// warning (the user's repository was never exposed to it).
    async fn finish_readonly_snapshot(
        &self,
        job_id: &str,
        vendor: Vendor,
        snap: ReadonlySnapshot,
    ) -> Vec<String> {
        let eng = self.clone();
        let mut warnings = snap.warnings.clone();
        let touched = tokio::task::spawn_blocking(move || {
            eng.inner.worktrees.finish_readonly_snapshot(&snap)
        })
        .await
        .unwrap_or_default();
        if !touched.is_empty() {
            let preview: Vec<&str> = touched.iter().take(10).map(String::as_str).collect();
            warnings.push(format!(
                "{} wrote {} file(s) during a read-only turn; the writes stayed in Parley's snapshot and were discarded: {}",
                vendor.display_name(),
                touched.len(),
                preview.join(", ")
            ));
        }
        if !warnings.is_empty() {
            self.inner.events.emit(
                "job.safety_warning",
                json!({"job_id": job_id, "warnings": warnings}),
                job_id,
            );
        }
        warnings
    }

    fn resolve_model_effort(
        &self,
        vendor: Vendor,
        repo_cfg: &RepoConfig,
        req_model: Option<&str>,
        req_effort: Option<&str>,
    ) -> (String, String) {
        let cfg = self.config_snapshot();
        let vkey = vendor.as_str();
        let g_opts = cfg.default_vendor_models.get(vkey);
        let r_opts = repo_cfg.vendor_models.get(vkey);

        let model = req_model
            .filter(|s| !s.trim().is_empty())
            .or_else(|| r_opts.and_then(|m| m.get("model")).map(String::as_str))
            .or_else(|| g_opts.and_then(|m| m.get("model")).map(String::as_str))
            .unwrap_or("")
            .trim()
            .to_string();

        let effort = req_effort
            .filter(|s| !s.trim().is_empty())
            .or_else(|| r_opts.and_then(|m| m.get("effort")).map(String::as_str))
            .or_else(|| g_opts.and_then(|m| m.get("effort")).map(String::as_str))
            .unwrap_or("")
            .trim()
            .to_string();

        (model, effort)
    }

    fn auto_register_repo(&self, repo_path: &Path) -> Result<()> {
        let resolved = validate_git_repo(repo_path)?;
        let rid = repo_slug(&resolved);
        let name = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo");
        let _ = self
            .inner
            .storage
            .upsert_repo(&rid, name, &resolved.to_string_lossy())?;
        Ok(())
    }

    // --- System, Health, Doctor, Usage, Settings ---

    pub fn health(&self) -> Result<HealthSnapshot> {
        let cfg = self.config_snapshot();
        let (active_jobs, total_jobs) = self.inner.storage.count_jobs()?;
        Ok(HealthSnapshot {
            ok: true,
            version: ENGINE_VERSION.to_string(),
            repository: REPO_URL.to_string(),
            pid: std::process::id(),
            parley_home: cfg.parley_home.to_string_lossy().to_string(),
            head_seq: self.inner.events.head_seq(),
            active_jobs,
            total_jobs,
        })
    }

    pub fn doctor(&self) -> Result<DoctorReport> {
        let cfg = self.config_snapshot();
        let claude_sync = if cfg.isolate_claude_home {
            sync_claude_env_block(&cfg.claude_home(), None)
        } else {
            let statusline_cmd = ensure_claude_statusline_script(&cfg.parley_home).ok();
            write_claude_runtime_settings_full(
                &cfg.hooks_dir().join("claude-runtime-settings.json"),
                &cfg.claude_home(),
                None,
                None,
                cfg.claude_inherit_user_mcp_and_skills,
                ClaudeManagedSettingsExtras {
                    status_line_command: statusline_cmd.as_deref(),
                    stop_hook_command: None,
                    ..Default::default()
                },
            )
            .unwrap_or_else(|_| crate::models::ClaudeEnvSyncReport {
                synced_env_keys: Vec::new(),
                settings_path: cfg
                    .hooks_dir()
                    .join("claude-runtime-settings.json")
                    .to_string_lossy()
                    .to_string(),
                changed: false,
            })
        };
        let mut vendors = BTreeMap::new();
        for v in Vendor::ALL {
            if let Some(runner) = self.inner.runners.get(&v) {
                vendors.insert(v.as_str().to_string(), runner.detect());
            }
        }
        Ok(DoctorReport {
            parley_home: cfg.parley_home.to_string_lossy().to_string(),
            hooks_pre_push: cfg.hooks_dir().join("pre-push").to_string_lossy().to_string(),
            claude_env_sync: claude_sync,
            proxy_env: ProxyEnvSnapshot {
                http_proxy: std::env::var("HTTP_PROXY").unwrap_or_default(),
                https_proxy: std::env::var("HTTPS_PROXY").unwrap_or_default(),
                no_proxy: std::env::var("NO_PROXY").unwrap_or_default(),
            },
            vendors,
            slots: self.inner.storage.list_slots(None)?,
            routing_table: cfg.routing_table,
        })
    }

    pub fn usage(&self, force_refresh: bool, repo_path: Option<&str>) -> Result<UsageSnapshot> {
        let _ = self.sync_claude_quota_from_cache();
        let claude_obs = *self.inner.claude_quota.lock().expect("claude_quota lock");
        let isolate = self.config_snapshot().isolate_claude_home;
        let norm_repo = repo_path
            .filter(|s| !s.trim().is_empty())
            .map(|s| normalize_path(Path::new(s)).to_string_lossy().to_string());
        self.inner.usage.snapshot_with_claude_observation_for_mode(
            force_refresh,
            norm_repo.as_deref(),
            claude_obs,
            isolate,
        )
    }

    /// Fast local-only usage refresh: reads Claude's local quota cache + Codex's offline session
    /// logs immediately (bypassing Codex's 5s local TTL when `bypass_codex_ttl == true`) and
    /// reuses any cached Antigravity snapshot without spawning a 30s `agy usage` subprocess.
    pub fn usage_local_refresh(
        &self,
        repo_path: Option<&str>,
        bypass_codex_ttl: bool,
    ) -> Result<UsageSnapshot> {
        let _ = self.sync_claude_quota_from_cache();
        let claude_obs = *self.inner.claude_quota.lock().expect("claude_quota lock");
        let isolate = self.config_snapshot().isolate_claude_home;
        let norm_repo = repo_path
            .filter(|s| !s.trim().is_empty())
            .map(|s| normalize_path(Path::new(s)).to_string_lossy().to_string());
        self.inner
            .usage
            .local_snapshot_with_claude_observation_for_mode(
                norm_repo.as_deref(),
                claude_obs,
                bypass_codex_ttl,
                isolate,
            )
    }

    /// Instant (`< 2ms`), zero-subprocess Tier 0 model & effort catalog snapshot.
    pub fn model_catalog(&self) -> ModelCatalogSnapshot {
        self.inner.model_catalog.snapshot()
    }

    /// Refresh live model catalogs in parallel across `vendor` (or all 3 vendors when `None`),
    /// emitting `"models.updated"` (`{ "vendor", "catalog" }`) as each vendor completes.
    pub async fn refresh_model_catalog(
        &self,
        vendor: Option<Vendor>,
        force: bool,
    ) -> ModelCatalogSnapshot {
        let targets: Vec<Vendor> = match vendor {
            Some(v) => vec![v],
            None => Vendor::ALL.to_vec(),
        };
        let mut handles = Vec::with_capacity(targets.len());
        for v in targets {
            let mgr = self.inner.model_catalog.clone();
            let runner = self.inner.runners.get(&v).cloned();
            let events = self.inner.events.clone();
            handles.push(tokio::task::spawn_blocking(move || {
                if !force {
                    if let Some(cached) = mgr.get_fresh_cached_vendor(v) {
                        return cached;
                    }
                }
                let diag = runner.as_ref().map(|r| r.detect());
                let (catalog, refreshed) = mgr.refresh_vendor_with_status(v, force, diag.as_ref());
                if refreshed || force {
                    events.emit(
                        "models.updated",
                        json!({
                            "vendor": v.as_str(),
                            "catalog": catalog,
                        }),
                        "",
                    );
                }
                catalog
            }));
        }
        for h in handles {
            let _ = h.await;
        }
        self.inner.model_catalog.snapshot()
    }

    pub fn stats(&self, repo_path: Option<&str>) -> Result<StatsSnapshot> {
        let norm_repo = repo_path
            .filter(|s| !s.trim().is_empty())
            .map(|s| normalize_path(Path::new(s)).to_string_lossy().to_string());
        self.inner.storage.vendor_stats(norm_repo.as_deref())
    }

    pub fn settings(&self) -> SettingsSnapshot {
        self.config_snapshot().settings_snapshot()
    }

    pub fn update_settings(&self, req: GlobalSettingsUpdate) -> Result<SettingsSnapshot> {
        let mut claude_home_switched = false;
        let mut claude_mode_switched = false;
        let mut proxy_switched = false;
        let (snap, prev_isolate_claude_home, next_isolate_claude_home) = {
            let mut cfg = self.inner.config.write().expect("config write lock");
            let mut next = cfg.clone();
            let prev_iso = next.isolate_claude_home;
            if let Some(ports) = req.vendor_ports {
                for (k, v) in ports {
                    next.vendor_ports.insert(k, v);
                }
            }
            if let Some(models) = req.vendor_models {
                next.default_vendor_models = models
                    .into_iter()
                    .filter_map(|(vendor, opts)| {
                        let clean: BTreeMap<String, String> = opts
                            .into_iter()
                            .filter_map(|(k, v)| {
                                let v = v.trim().to_string();
                                if v.is_empty() { None } else { Some((k, v)) }
                            })
                            .collect();
                        if clean.is_empty() {
                            None
                        } else {
                            Some((vendor, clean))
                        }
                    })
                    .collect();
            }
            if let Some(rt) = req.routing_table {
                if !rt.is_empty() {
                    next.routing_table = rt;
                }
            }
            if let Some(hk) = req.global_hotkey {
                next.global_hotkey = hk.trim().to_string();
            }
            if let Some(min_tray) = req.minimize_to_tray {
                next.minimize_to_tray = min_tray;
            }
            if let Some(notify) = req.notify_on_complete {
                next.notify_on_complete = notify;
            }
            if let Some(auto_upd) = req.auto_check_updates {
                next.auto_check_updates = auto_upd;
            }
            if let Some(proxy) = req.network_proxy {
                next.network_proxy = crate::network::normalize_proxy(&proxy)
                    .map_err(|e| ParleyError::InvalidInput(e.to_string()))?;
                proxy_switched = next.network_proxy != cfg.network_proxy;
            }
            if let Some(iso) = req.isolate_codex_home {
                next.isolate_codex_home = iso;
            }
            if let Some(iso) = req.isolate_claude_home {
                claude_home_switched = iso != next.isolate_claude_home;
                next.isolate_claude_home = iso;
            }
            if let Some(win) = req.agy_context_window_tokens {
                next.agy_context_window_tokens = win.clamp(16_000, 2_000_000);
            }
            if let Some(ratio) = req.agy_auto_rollover_ratio {
                if ratio.is_finite() {
                    next.agy_auto_rollover_ratio = if ratio <= 0.0 {
                        0.0
                    } else {
                        ratio.clamp(0.30, 0.95)
                    };
                }
            }
            if let Some(max_rows) = req.events_max_rows {
                next.events_max_rows = max_rows.clamp(1_000, 500_000);
            }
            if let Some(ttl) = req.spill_ttl_days {
                next.spill_ttl_days = ttl.clamp(1, 365);
            }
            if let Some(undo) = req.direct_auto_undo_commits {
                next.direct_auto_undo_commits = undo;
            }
            if let Some(perm) = req.claude_write_permission {
                next.claude_write_permission = perm;
            }
            if let Some(load_instr) = req.claude_load_project_instructions {
                next.claude_load_project_instructions = load_instr;
            }
            if let Some(idle) = req.idle_timeout_sec {
                next.idle_timeout_sec = idle.clamp(0, 3_600);
            }
            if let Some(max_t) = req.max_turn_timeout_sec {
                next.max_turn_timeout_sec = max_t.clamp(0, 14_400);
            }
            if let Some(compact_toks) = req.claude_autocompact_tokens {
                next.claude_autocompact_tokens = if compact_toks == 0 {
                    0
                } else {
                    compact_toks.clamp(100_000, 1_000_000)
                };
            }
            if let Some(inherit_mcp) = req.claude_inherit_user_mcp_and_skills {
                next.claude_inherit_user_mcp_and_skills = inherit_mcp;
            }
            if let Some(exec_mode) = req.claude_execution_mode {
                claude_mode_switched = exec_mode != next.claude_execution_mode;
                next.claude_execution_mode = exec_mode;
            }
            if let Some(relay_cap) = req.claude_auto_relay_max_rounds {
                next.claude_auto_relay_max_rounds = relay_cap.min(20);
            }
            if let Some(arb_upd) = req.arbiter {
                next.apply_arbiter_update(arb_upd)?;
            }
            // Persist before swapping in-memory state so disk-write failures never leave
            // unsaved settings active in memory/UI.
            next.save_global_overrides()?;
            let next_iso = next.isolate_claude_home;
            let snap = next.settings_snapshot();
            *cfg = next;
            if claude_home_switched || claude_mode_switched {
                self.inner.claude_config_epoch.fetch_add(1, Ordering::SeqCst);
            }
            (snap, prev_iso, next_iso)
        };
        if claude_home_switched {
            // Another Claude home can mean another account: its reading, persisted quota cache,
            // cached model catalog, and quota pauses recorded under the old one no longer apply.
            // Clear both the old and new mode-scoped cache files so neither a stale pre-existing
            // target cache nor a legacy unscoped file can bleed across the home switch.
            let parley_home = self.config_snapshot().parley_home;
            crate::usage::delete_claude_quota_cache_for_mode(
                &parley_home,
                prev_isolate_claude_home,
            );
            crate::usage::delete_claude_quota_cache_for_mode(
                &parley_home,
                next_isolate_claude_home,
            );
            *self.inner.claude_quota.lock().expect("claude_quota lock") = None;
            self.inner.model_catalog.invalidate_claude_cache();
            let rooms: Vec<String> = self
                .inner
                .quota_pauses
                .lock()
                .expect("quota_pauses lock")
                .keys()
                .cloned()
                .collect();
            for room_id in rooms {
                self.clear_quota_pause(&room_id);
            }
            self.inner.events.emit_ephemeral(
                "claude.quota",
                serde_json::json!({ "cleared": true }),
                "",
            );
        }
        if proxy_switched {
            crate::network::apply(&snap.network_proxy);
        }
        // Warm Claude sessions keep the environment they were started with, so a new proxy retires
        // them too; a running turn finishes first.
        if claude_home_switched || claude_mode_switched || proxy_switched {
            // Synchronously detach / bump PTY pool generation BEFORE `update_settings` returns so
            // any turn started immediately after the switch is never retired by a delayed shutdown.
            if let Some(runner) = self.inner.runners.get(&Vendor::Claude) {
                runner.shutdown_nonblocking();
            }
        }
        self.inner
            .events
            .emit("settings.updated", serde_json::to_value(&snap)?, "");
        Ok(snap)
    }

    /// Check GitHub Releases for a newer Parley version (caches results for 10 minutes unless `force`).
    pub fn check_for_updates(&self, force: bool) -> Result<UpdateCheckResult> {
        const CACHE_TTL: Duration = Duration::from_secs(600);
        if !force {
            let guard = self.inner.update_cache.lock().expect("update_cache lock");
            if let Some((at, cached)) = guard.as_ref() {
                if at.elapsed() < CACHE_TTL {
                    return Ok(cached.clone());
                }
            }
        }
        let res = check_for_updates_blocking()?;
        {
            let mut guard = self.inner.update_cache.lock().expect("update_cache lock");
            *guard = Some((Instant::now(), res.clone()));
        }
        if let Ok(payload) = serde_json::to_value(&res) {
            self.inner
                .events
                .emit_ephemeral("app.update.checked", payload, "");
        }
        Ok(res)
    }

    /// Download the matching update asset and strictly verify it against `SHA256SUMS.txt`.
    /// Streams ephemeral `app.update.progress` events for UI progress bars.
    pub fn download_update(&self, check: &UpdateCheckResult) -> Result<StagedUpdate> {
        let updates_root = self.config_snapshot().updates_dir();
        let events = self.inner.events.clone();
        let staged = download_and_verify_update(check, &updates_root, false, move |progress| {
            if let Ok(val) = serde_json::to_value(&progress) {
                events.emit_ephemeral("app.update.progress", val, "");
            }
        })?;
        if let Ok(val) = serde_json::to_value(&staged) {
            self.inner
                .events
                .emit_ephemeral("app.update.ready", val, "");
        }
        Ok(staged)
    }

    /// Re-verify and launch the detached updater helper so it can apply `staged` right after
    /// `parent_pid` exits cleanly.
    pub fn apply_staged_update(
        &self,
        staged: &StagedUpdate,
        parent_pid: u32,
    ) -> Result<ApplyUpdateResult> {
        let updates_root = self.config_snapshot().updates_dir();
        apply_staged_update_impl(staged, &updates_root, parent_pid)
    }

    // --- Repository Management ---

    fn load_repo_config_with_override(&self, repo_path: &Path) -> RepoConfig {
        let parley_home = self.config_snapshot().parley_home;
        match RepoConfig::load_local_override(&parley_home, repo_path) {
            Ok(Some(cfg)) => cfg,
            Ok(None) | Err(_) => RepoConfig::load(repo_path),
        }
    }

    /// Inspect effective repository configuration, preferring the user's off-repo local override
    /// under `<parley_home>/data/repos/` and falling back to `<repo>/.parley.toml`.
    pub fn get_repo_config(&self, repo_path: &Path) -> Result<RepoConfig> {
        let p = validate_workspace_dir(repo_path)?;
        let parley_home = self.config_snapshot().parley_home;
        if let Some(cfg) = RepoConfig::load_local_override(&parley_home, &p)? {
            return Ok(cfg);
        }
        Ok(RepoConfig::load(&p))
    }

    pub fn register_repo(&self, path_str: &str, name: &str) -> Result<RepoDetail> {
        let resolved = validate_workspace_dir(Path::new(path_str))?;
        let rid = repo_slug(&resolved);
        let fallback_name = resolved
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("repo");
        let display = if name.trim().is_empty() {
            fallback_name
        } else {
            name.trim()
        };
        let row = self
            .inner
            .storage
            .upsert_repo(&rid, display, &resolved.to_string_lossy())?;
        let live = inspect_repo_live(&resolved, &self.inner.storage)?;
        let config = self.load_repo_config_with_override(&resolved);
        self.inner.events.emit(
            "repo.updated",
            json!({"action": "registered", "repo_id": row.repo_id, "path": row.path}),
            "",
        );
        Ok(RepoDetail {
            repo_id: row.repo_id,
            name: row.name,
            path: row.path,
            created_at: row.created_at,
            last_used_at: row.last_used_at,
            exists: true,
            live: Some(live),
            config: Some(config),
            error: None,
        })
    }

    pub fn list_repos(&self) -> Result<Vec<RepoDetail>> {
        let rows = self.inner.storage.list_repos()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let p = PathBuf::from(&row.path);
            match inspect_repo_live(&p, &self.inner.storage) {
                Ok(live) => {
                    let config = self.load_repo_config_with_override(&p);
                    out.push(RepoDetail {
                        repo_id: row.repo_id,
                        name: row.name,
                        path: row.path,
                        created_at: row.created_at,
                        last_used_at: row.last_used_at,
                        exists: true,
                        live: Some(live),
                        config: Some(config),
                        error: None,
                    });
                }
                Err(err) => {
                    out.push(RepoDetail {
                        repo_id: row.repo_id,
                        name: row.name,
                        path: row.path,
                        created_at: row.created_at,
                        last_used_at: row.last_used_at,
                        exists: p.is_dir(),
                        live: None,
                        config: None,
                        error: Some(err.to_string()),
                    });
                }
            }
        }
        Ok(out)
    }

    pub fn get_repo(&self, repo_id: &str) -> Result<RepoDetail> {
        let row = self
            .inner
            .storage
            .get_repo(repo_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Repository not found: {repo_id}")))?;
        let p = PathBuf::from(&row.path);
        let live = inspect_repo_live(&p, &self.inner.storage)?;
        let config = self.load_repo_config_with_override(&p);
        Ok(RepoDetail {
            repo_id: row.repo_id,
            name: row.name,
            path: row.path,
            created_at: row.created_at,
            last_used_at: row.last_used_at,
            exists: true,
            live: Some(live),
            config: Some(config),
            error: None,
        })
    }

    /// Persist a user-owned off-repo local configuration override under
    /// `<parley_home>/data/repos/<repo_slug>.toml` (never creating or dirtying `<repo>/.parley.toml`).
    pub fn update_repo_local_config(
        &self,
        repo_path: &Path,
        cfg: RepoConfig,
    ) -> Result<(PathBuf, RepoConfig)> {
        let p = validate_workspace_dir(repo_path)?;
        let clean = cfg.sanitized();
        let parley_home = self.config_snapshot().parley_home;
        let saved = clean.save_local_override(&parley_home, &p)?;
        let repo_id = repo_slug(&p);
        self.inner.events.emit(
            "repo.config.updated",
            json!({
                "action": "local_config_updated",
                "repo_id": repo_id,
                "path": p.to_string_lossy(),
                "config_path": saved.to_string_lossy(),
            }),
            "",
        );
        self.inner.events.emit(
            "repo.updated",
            json!({
                "action": "config_updated",
                "repo_id": repo_id,
                "path": p.to_string_lossy(),
            }),
            "",
        );
        Ok((saved, clean))
    }

    pub fn update_repo_config(&self, repo_id: &str, cfg: RepoConfig) -> Result<(PathBuf, RepoConfig)> {
        let row = self
            .inner
            .storage
            .get_repo(repo_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Repository not found: {repo_id}")))?;
        self.update_repo_local_config(Path::new(&row.path), cfg)
    }

    /// Remove the off-repo local override for `repo_path` so runs fall back to `<repo>/.parley.toml`.
    /// Returns `Ok(true)` if an override existed and was deleted, `Ok(false)` otherwise.
    pub fn clear_repo_local_config(&self, repo_path: &Path) -> Result<bool> {
        let p = validate_workspace_dir(repo_path)?;
        let parley_home = self.config_snapshot().parley_home;
        let cleared = RepoConfig::clear_local_override(&parley_home, &p)?;
        let repo_id = repo_slug(&p);
        self.inner.events.emit(
            "repo.config.updated",
            json!({
                "action": "local_config_cleared",
                "repo_id": repo_id,
                "path": p.to_string_lossy(),
                "cleared": cleared,
            }),
            "",
        );
        if cleared {
            self.inner.events.emit(
                "repo.updated",
                json!({
                    "action": "local_config_cleared",
                    "repo_id": repo_id,
                    "path": p.to_string_lossy(),
                }),
                "",
            );
        }
        Ok(cleared)
    }

    /// Whether the commands in `<repo>/.parley.toml` may run (and what they are).
    pub fn repo_config_trust(&self, repo_path: &str) -> Result<crate::config::RepoConfigTrust> {
        let p = validate_workspace_dir(Path::new(repo_path))?;
        Ok(crate::config::repo_config_trust(&self.config_snapshot(), &p))
    }

    /// Trust the commands in `<repo>/.parley.toml` as they are now; with `fingerprint`, only if
    /// the file still has the content the user reviewed.
    pub fn trust_repo_config(
        &self,
        repo_path: &str,
        fingerprint: Option<&str>,
    ) -> Result<crate::config::RepoConfigTrust> {
        let p = validate_workspace_dir(Path::new(repo_path))?;
        let trust = crate::config::trust_repo_config(&self.config_snapshot(), &p, fingerprint)?;
        self.inner.events.emit(
            "repo.updated",
            json!({"action": "config_trusted", "path": p.to_string_lossy()}),
            "",
        );
        Ok(trust)
    }

    pub fn list_repo_files(
        &self,
        repo_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<RepoFilesResult> {
        let row = self
            .inner
            .storage
            .get_repo(repo_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Repository not found: {repo_id}")))?;
        let p = validate_workspace_dir(Path::new(&row.path))?;
        let files = list_tracked_files(&p, query, limit);
        let count = files.len();
        Ok(RepoFilesResult {
            repo_id: repo_id.to_string(),
            path: p.to_string_lossy().to_string(),
            files,
            count,
        })
    }

    pub fn delete_repo(&self, repo_id: &str) -> Result<bool> {
        let ok = self.inner.storage.delete_repo(repo_id)?;
        if ok {
            self.inner.events.emit(
                "repo.updated",
                json!({"action": "removed", "repo_id": repo_id}),
                "",
            );
        }
        Ok(ok)
    }

    // --- Job Queries, Diff, Logs ---

    pub fn list_jobs(&self, filter: &JobFilter) -> Result<Vec<JobRecord>> {
        let mut f = filter.clone();
        if let Some(rp) = f.repo_path.take() {
            if !rp.trim().is_empty() {
                f.repo_path = Some(normalize_path(Path::new(&rp)).to_string_lossy().to_string());
            }
        }
        self.inner.storage.list_jobs(&f)
    }

    pub fn get_job_detail(&self, job_id: &str, log_tail: usize) -> Result<JobDetail> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        let turns = self.inner.storage.list_turns(job_id)?;
        let reviews = self.inner.storage.list_jobs(&JobFilter {
            target_job_id: Some(job_id.to_string()),
            limit: Some(50),
            ..Default::default()
        })?;
        let raw_lines = self.inner.storage.tail_job_log(job_id, log_tail, None)?;
        let tail = raw_lines
            .into_iter()
            .map(|raw| {
                let parsed = parse_live_log_line(job.vendor, &raw);
                ParsedLogEntry { raw, parsed }
            })
            .collect();
        Ok(JobDetail {
            job,
            turns,
            reviews,
            log_tail: tail,
        })
    }

    pub fn delete_job(&self, job_id: &str) -> Result<bool> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.status.is_active() {
            return Err(ParleyError::Conflict(format!(
                "Cannot delete active job {job_id} (status={}); cancel first.",
                job.status
            )));
        }
        self.inner.storage.delete_job(job_id)
    }

    pub fn get_job_log(
        &self,
        job_id: &str,
        tail: usize,
        turn_no: Option<i64>,
    ) -> Result<JobLogSnapshot> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        let lines = self.inner.storage.tail_job_log(job_id, tail, turn_no)?;
        let parsed_lines = lines
            .iter()
            .map(|l| parse_live_log_line(job.vendor, l))
            .collect();
        Ok(JobLogSnapshot {
            job_id: job.job_id,
            vendor: job.vendor,
            status: job.status,
            lines,
            parsed_lines,
        })
    }

    pub fn get_job_structured_diff(&self, job_id: &str) -> Result<StructuredDiff> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.branch_name.is_empty() || job.base_branch.is_empty() {
            return Err(ParleyError::InvalidInput(format!(
                "Job {job_id} has no git diff branch."
            )));
        }
        Ok(self.inner.worktrees.get_structured_diff(
            Path::new(&job.repo_path),
            &job.base_branch,
            &job.branch_name,
            240_000,
        ))
    }

    pub fn get_job_raw_diff(&self, job_id: &str) -> Result<String> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.branch_name.is_empty() || job.base_branch.is_empty() {
            return Err(ParleyError::InvalidInput(format!(
                "Job {job_id} has no git diff branch."
            )));
        }
        let (text, _) = self.inner.worktrees.get_diff_text(
            Path::new(&job.repo_path),
            &job.base_branch,
            &job.branch_name,
            240_000,
        );
        Ok(text)
    }

    pub fn get_job_blocked_patch(&self, job_id: &str) -> Result<String> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.blocked_patch_path.is_empty() {
            return Err(ParleyError::NotFound(format!(
                "No blocked.patch recorded for job {job_id}"
            )));
        }
        let p = Path::new(&job.blocked_patch_path);
        if !p.is_file() {
            return Err(ParleyError::NotFound(format!(
                "blocked.patch file missing: {}",
                p.display()
            )));
        }
        Ok(std::fs::read_to_string(p)?)
    }

    pub fn list_consults(
        &self,
        repo_path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ConsultGroup>> {
        let norm_repo = repo_path
            .filter(|s| !s.trim().is_empty())
            .map(|s| normalize_path(Path::new(s)).to_string_lossy().to_string());
        self.inner
            .storage
            .list_consult_groups(norm_repo.as_deref(), limit)
    }

    pub fn get_consult(&self, group_id: &str) -> Result<ConsultGroup> {
        let jobs = self.inner.storage.list_jobs(&JobFilter {
            group_id: Some(group_id.to_string()),
            limit: Some(20),
            ..Default::default()
        })?;
        if jobs.is_empty() {
            return Err(ParleyError::NotFound(format!(
                "Consult group not found: {group_id}"
            )));
        }
        let first = &jobs[0];
        let created_at = jobs
            .iter()
            .map(|j| j.created_at.as_str())
            .min()
            .unwrap_or("")
            .to_string();
        let updated_at = jobs
            .iter()
            .map(|j| j.updated_at.as_str())
            .max()
            .unwrap_or("")
            .to_string();
        Ok(ConsultGroup {
            group_id: group_id.to_string(),
            created_at,
            updated_at,
            repo_path: first.repo_path.clone(),
            prompt: first.prompt.clone(),
            user_verbatim: first.user_verbatim.clone(),
            vendor_count: jobs.len() as i64,
            jobs,
        })
    }

    pub fn list_slots(&self, repo_path: Option<&str>) -> Result<Vec<WorktreeSlot>> {
        let norm_repo = repo_path
            .filter(|s| !s.trim().is_empty())
            .map(|s| normalize_path(Path::new(s)).to_string_lossy().to_string());
        self.inner.storage.list_slots(norm_repo.as_deref())
    }

    pub fn clear_slot_quarantine(
        &self,
        repo_path: &str,
        vendor: Vendor,
    ) -> Result<WorktreeSlot> {
        let resolved = normalize_path(Path::new(repo_path))
            .to_string_lossy()
            .to_string();
        let slot = self
            .inner
            .storage
            .get_slot(&resolved, vendor.as_str())?
            .ok_or_else(|| {
                ParleyError::NotFound(format!("Slot not found for ({resolved}, {vendor})"))
            })?;
        let updated = self.inner.storage.upsert_slot(
            &resolved,
            vendor.as_str(),
            &slot.worktree_path,
            slot.port,
            None,
            Some(false),
            Some(""),
            Some(""),
        )?;
        self.inner.events.emit(
            "slot.updated",
            json!({"repo_path": resolved, "vendor": vendor.as_str(), "quarantined": false}),
            "",
        );
        Ok(updated)
    }

    // --- Dispatch Submissions ---

    pub async fn submit_delegate(&self, req: DelegateRequest) -> Result<JobRecord> {
        if req.task.trim().is_empty() {
            return Err(ParleyError::InvalidInput("task cannot be empty".to_string()));
        }
        let repo_path = validate_git_repo(Path::new(&req.repo_path))?;
        self.auto_register_repo(&repo_path)?;

        let is_resume = req.job_id.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false);
        let job = if is_resume {
            let jid = req.job_id.as_deref().unwrap().trim();
            let existing = self
                .inner
                .storage
                .get_job(jid)?
                .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {jid}")))?;
            if existing.kind != JobKind::Delegate {
                return Err(ParleyError::InvalidInput(format!(
                    "Only delegate jobs can be resumed (got kind={}).",
                    existing.kind
                )));
            }
            if existing.vendor != req.vendor {
                return Err(ParleyError::InvalidInput(format!(
                    "Job {jid} belongs to vendor `{}`, not `{}`.",
                    existing.vendor, req.vendor
                )));
            }
            if normalize_path(Path::new(&existing.repo_path)) != repo_path {
                return Err(ParleyError::InvalidInput(format!(
                    "Job {jid} belongs to repository `{}`, not `{}`.",
                    existing.repo_path,
                    repo_path.display()
                )));
            }
            if existing.status.is_active() {
                return Err(ParleyError::Conflict(format!(
                    "Job {jid} is currently {}.",
                    existing.status
                )));
            }
            if existing.status == JobStatus::Merged {
                return Err(ParleyError::Conflict(format!(
                    "Job {jid} is already merged."
                )));
            }
            let old_status = existing.status;
            let updated = self
                .inner
                .storage
                .update_job(
                    jid,
                    JobUpdate {
                        status: Some(JobStatus::Queued),
                        error: Some(String::new()),
                        blocked_reason: Some(String::new()),
                        ..Default::default()
                    },
                )?
                .expect("resumed job must exist");
            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": jid,
                    "old_status": old_status.as_str(),
                    "new_status": "queued",
                    "vendor": req.vendor.as_str()
                }),
                jid,
            );
            updated
        } else {
            let job_id = short_id("j");
            let base_branch = match req.base_branch.as_deref().filter(|s| !s.trim().is_empty()) {
                Some(b) => b.trim().to_string(),
                None => get_current_branch(&repo_path)?,
            };
            let branch_name = format!("parley/{job_id}");
            let created = self.inner.storage.create_job(NewJobRecord {
                job_id: job_id.clone(),
                group_id: String::new(),
                kind: JobKind::Delegate,
                vendor: req.vendor,
                repo_path: repo_path.to_string_lossy().to_string(),
                base_branch,
                branch_name,
                worktree_path: String::new(),
                target_job_id: String::new(),
                status: JobStatus::Queued,
                prompt: req.task.clone(),
                user_verbatim: req.user_verbatim.clone(),
                allowed_paths: req.allowed_paths.clone(),
                files: Vec::new(),
                native_session_id: String::new(),
                turn_count: 0,
            })?;
            self.inner.events.emit(
                "job.created",
                json!({"job": serde_json::to_value(&created)?}),
                &job_id,
            );
            created
        };

        let engine = self.clone();
        let job_id = job.job_id.clone();
        let task_job_id = job_id.clone();
        let user_verbatim = if req.user_verbatim.trim().is_empty() {
            job.user_verbatim.clone()
        } else {
            req.user_verbatim.clone()
        };

        let handle = tokio::spawn(async move {
            engine
                .run_delegate_task(
                    task_job_id.clone(),
                    repo_path,
                    req.task,
                    user_verbatim,
                    is_resume,
                    req.model,
                    req.effort,
                    req.timeout_sec,
                )
                .await;
            engine
                .inner
                .bg_tasks
                .lock()
                .expect("bg_tasks lock")
                .remove(&task_job_id);
        });
        self.inner
            .bg_tasks
            .lock()
            .expect("bg_tasks lock")
            .insert(job_id, handle);
        self.notify_state_change();
        Ok(job)
    }

    pub async fn submit_consult(&self, req: ConsultRequest) -> Result<ConsultSubmitResult> {
        if req.vendors.is_empty() {
            return Err(ParleyError::InvalidInput(
                "At least one vendor is required for consult".to_string(),
            ));
        }
        if req.question.trim().is_empty() {
            return Err(ParleyError::InvalidInput(
                "question cannot be empty".to_string(),
            ));
        }

        let repo_path = validate_git_repo(Path::new(&req.repo_path))?;
        self.auto_register_repo(&repo_path)?;
        let group_id = short_id("c");
        let base_branch = get_current_branch(&repo_path)?;

        let mut unique_vendors: Vec<Vendor> = Vec::new();
        for v in &req.vendors {
            if !unique_vendors.contains(v) {
                unique_vendors.push(*v);
            }
        }

        let verbatim = if req.user_verbatim.trim().is_empty() {
            req.question.clone()
        } else {
            req.user_verbatim.clone()
        };

        let mut created_jobs = Vec::with_capacity(unique_vendors.len());
        for vendor in unique_vendors {
            let job_id = short_id("j");
            let job = self.inner.storage.create_job(NewJobRecord {
                job_id: job_id.clone(),
                group_id: group_id.clone(),
                kind: JobKind::Consult,
                vendor,
                repo_path: repo_path.to_string_lossy().to_string(),
                base_branch: base_branch.clone(),
                branch_name: String::new(),
                worktree_path: String::new(),
                target_job_id: String::new(),
                status: JobStatus::Queued,
                prompt: req.question.clone(),
                user_verbatim: verbatim.clone(),
                allowed_paths: Vec::new(),
                files: req.files.clone(),
                native_session_id: String::new(),
                turn_count: 0,
            })?;
            self.inner.events.emit(
                "job.created",
                json!({"job": serde_json::to_value(&job)?}),
                &job_id,
            );
            created_jobs.push(job);

            let engine = self.clone();
            let task_jid = job_id.clone();
            let rp = repo_path.clone();
            let q = req.question.clone();
            let uv = verbatim.clone();
            let files = req.files.clone();
            let req_model = req.model_overrides.get(vendor.as_str()).cloned();
            let timeout_sec = req.timeout_sec;

            let handle = tokio::spawn(async move {
                engine
                    .run_consult_task(
                        task_jid.clone(),
                        vendor,
                        rp,
                        q,
                        uv,
                        files,
                        req_model,
                        timeout_sec,
                    )
                    .await;
                engine
                    .inner
                    .bg_tasks
                    .lock()
                    .expect("bg_tasks lock")
                    .remove(&task_jid);
            });
            self.inner
                .bg_tasks
                .lock()
                .expect("bg_tasks lock")
                .insert(job_id, handle);
        }

        self.notify_state_change();
        let job_ids = created_jobs.iter().map(|j| j.job_id.clone()).collect();
        Ok(ConsultSubmitResult {
            group_id,
            job_ids,
            jobs: created_jobs,
        })
    }

    pub async fn submit_review(&self, req: ReviewRequest) -> Result<JobRecord> {
        let target = self
            .inner
            .storage
            .get_job(&req.target_job_id)?
            .ok_or_else(|| {
                ParleyError::NotFound(format!("Target job not found: {}", req.target_job_id))
            })?;
        if target.kind != JobKind::Delegate {
            return Err(ParleyError::InvalidInput(format!(
                "Target job {} is not a delegate coding job.",
                req.target_job_id
            )));
        }
        if target.branch_name.is_empty() {
            return Err(ParleyError::InvalidInput(format!(
                "Target job {} has no branch.",
                req.target_job_id
            )));
        }

        let repo_path = validate_git_repo(Path::new(&target.repo_path))?;
        let job_id = short_id("r");
        let prompt = if req.instructions.trim().is_empty() {
            format!("Review job {} ({})", target.job_id, target.branch_name)
        } else {
            req.instructions.clone()
        };

        let job = self.inner.storage.create_job(NewJobRecord {
            job_id: job_id.clone(),
            group_id: String::new(),
            kind: JobKind::Review,
            vendor: req.reviewer,
            repo_path: repo_path.to_string_lossy().to_string(),
            base_branch: target.base_branch.clone(),
            branch_name: target.branch_name.clone(),
            worktree_path: String::new(),
            target_job_id: target.job_id.clone(),
            status: JobStatus::Queued,
            prompt,
            user_verbatim: target.user_verbatim.clone(),
            allowed_paths: Vec::new(),
            files: Vec::new(),
            native_session_id: String::new(),
            turn_count: 0,
        })?;
        self.inner.events.emit(
            "job.created",
            json!({"job": serde_json::to_value(&job)?}),
            &job_id,
        );

        let engine = self.clone();
        let task_jid = job_id.clone();
        let handle = tokio::spawn(async move {
            engine
                .run_review_task(
                    task_jid.clone(),
                    req.reviewer,
                    target,
                    repo_path,
                    req.instructions,
                    req.model,
                    req.timeout_sec,
                )
                .await;
            engine
                .inner
                .bg_tasks
                .lock()
                .expect("bg_tasks lock")
                .remove(&task_jid);
        });
        self.inner
            .bg_tasks
            .lock()
            .expect("bg_tasks lock")
            .insert(job_id, handle);
        self.notify_state_change();
        Ok(job)
    }

    // --- Worker Helpers & Execution ---

    /// True when a queued job was cancelled (or deleted) before acquiring its vendor slot.
    fn cancelled_before_start(
        &self,
        job_id: &str,
        job: Option<&JobRecord>,
        cancel_flag: &AtomicBool,
    ) -> bool {
        let Some(j) = job else {
            return true;
        };
        if j.status != JobStatus::Cancelled && !cancel_flag.load(Ordering::SeqCst) {
            return false;
        }
        if j.status != JobStatus::Cancelled {
            let _ = self.inner.storage.update_job(
                job_id,
                JobUpdate {
                    status: Some(JobStatus::Cancelled),
                    ..Default::default()
                },
            );
            self.inner.events.emit(
                "job.status_changed",
                json!({"job_id": job_id, "new_status": "cancelled"}),
                job_id,
            );
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_delegate_task(
        &self,
        job_id: String,
        repo_path: PathBuf,
        turn_task: String,
        user_verbatim: String,
        is_resume: bool,
        req_model: Option<String>,
        req_effort: Option<String>,
        timeout_sec: Option<u64>,
    ) {
        let Ok(Some(initial_job)) = self.inner.storage.get_job(&job_id) else {
            return;
        };
        let vendor = initial_job.vendor;
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .insert(job_id.clone(), cancel_flag.clone());

        let result: Result<()> = async {
            // Strict global lock hierarchy: vendor_locks -> restricted_exec_sem -> slot_lock.
            // Acquiring the shared Claude/Codex semaphore BEFORE `slot_lock` and `prepare_branch_for_turn`
            // prevents cross-repo starvation and avoids AB-BA deadlocks with room turns.
            let vlock = self.inner.vendor_locks[&vendor].clone();
            let _guard = vlock.lock().await;

            let job_opt = self.inner.storage.get_job(&job_id)?;
            if self.cancelled_before_start(&job_id, job_opt.as_ref(), &cancel_flag) {
                return Ok(());
            }

            let restricted_permit = match self
                .acquire_job_restricted_permit(vendor, &cancel_flag)
                .await
            {
                Ok(permit) => permit,
                Err(ParleyError::Cancelled(_)) => {
                    let cur = self.inner.storage.get_job(&job_id)?;
                    cancel_flag.store(true, Ordering::SeqCst);
                    let _ = self.cancelled_before_start(&job_id, cur.as_ref(), &cancel_flag);
                    return Ok(());
                }
                Err(e) => return Err(e),
            };

            let slot_lock = self.slot_resource_lock(&repo_path, vendor);
            let _slot_guard = match Self::acquire_mutex_cancellable(&slot_lock, &cancel_flag).await
            {
                Ok(g) => g,
                Err(ParleyError::Cancelled(_)) => {
                    drop(restricted_permit);
                    let cur = self.inner.storage.get_job(&job_id)?;
                    cancel_flag.store(true, Ordering::SeqCst);
                    let _ = self.cancelled_before_start(&job_id, cur.as_ref(), &cancel_flag);
                    return Ok(());
                }
                Err(e) => return Err(e),
            };

            let job_opt = self.inner.storage.get_job(&job_id)?;
            if self.cancelled_before_start(&job_id, job_opt.as_ref(), &cancel_flag) {
                return Ok(());
            }
            let job = job_opt.expect("job checked above");

            let cfg = self.config_snapshot();
            let (repo_cfg, untrusted_cfg_warning) = RepoConfig::load_for_run(&cfg, &repo_path);

            let turn_no = job.turn_count + 1;
            let job_dir = self.inner.storage.job_dir(&job_id)?;
            let log_path = job_dir.join(format!("turn_{turn_no}.jsonl"));

            self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(JobStatus::Running),
                    turn_count: Some(turn_no),
                    ..Default::default()
                },
            )?;
            self.inner.events.emit(
                "job.turn_started",
                json!({
                    "job_id": job_id,
                    "turn_no": turn_no,
                    "vendor": vendor.as_str(),
                    "branch_name": job.branch_name
                }),
                &job_id,
            );
            self.notify_state_change();

            let (prep, pre_head) = {
                let eng = self.clone();
                let cfg_c = cfg.clone();
                let rp = repo_path.clone();
                let bn = job.branch_name.clone();
                let bb = job.base_branch.clone();
                let rcfg = repo_cfg.clone();
                let cf = cancel_flag.clone();
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let prep = eng.inner.worktrees.prepare_branch_for_turn_with_cancel(
                        &cfg_c,
                        &rp,
                        vendor.as_str(),
                        &bn,
                        &bb,
                        turn_no == 1,
                        &rcfg,
                        Some(cf),
                    )?;
                    let head = resolve_commit(&prep.worktree_path, "HEAD").unwrap_or_default();
                    Ok((prep, head))
                })
                .await
                .map_err(|e| ParleyError::Runner(format!("join error: {e}")))??
            };

            self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    worktree_path: Some(prep.worktree_path.to_string_lossy().to_string()),
                    ..Default::default()
                },
            )?;

            let mut session_id = if is_resume {
                job.native_session_id.clone()
            } else {
                String::new()
            };
            let mut cold_reset_diff = String::new();
            if is_resume && vendor == Vendor::Codex && !session_id.is_empty() {
                if let Some(last_dt) = parse_iso_utc(&job.last_active_at) {
                    let idle_min = (Utc::now() - last_dt).num_seconds() as f64 / 60.0;
                    if idle_min >= repo_cfg.codex_cold_reset_minutes
                        && job.total_input_tokens >= repo_cfg.codex_cold_reset_tokens
                    {
                        session_id.clear();
                        let eng = self.clone();
                        let wt = prep.worktree_path.clone();
                        let bb = job.base_branch.clone();
                        let (diff_txt, _) = tokio::task::spawn_blocking(move || {
                            eng.inner.worktrees.get_diff_text(&wt, &bb, "HEAD", 20_000)
                        })
                        .await
                        .unwrap_or_default();
                        cold_reset_diff = diff_txt;
                    }
                }
            }

            let full_prompt = build_delegate_prompt(
                &turn_task,
                &user_verbatim,
                &job.allowed_paths,
                &job.branch_name,
                is_resume,
                &cold_reset_diff,
            );
            let turn_id = self.inner.storage.create_turn(
                &job_id,
                turn_no,
                &full_prompt,
                &log_path.to_string_lossy(),
            )?;

            let (model, effort) = self.resolve_model_effort(
                vendor,
                &repo_cfg,
                req_model.as_deref(),
                req_effort.as_deref(),
            );

            let events_for_line = self.inner.events.clone();
            let jid_for_line = job_id.clone();
            let on_line: Arc<dyn Fn(usize, &str) + Send + Sync> =
                Arc::new(move |line_no, raw_line| {
                    events_for_line.emit_live_log(&jid_for_line, turn_no, vendor, line_no, raw_line);
                });

            let effective_timeout_sec = resolve_effective_req_timeout_sec(
                &cfg,
                Some(&repo_path),
                &repo_cfg,
                untrusted_cfg_warning.as_deref(),
                timeout_sec,
                true,
            );
            let write_extra_cmds = build_write_extra_allowed_cmds(&repo_cfg);

            let t_req = TurnRequest {
                job_id: job_id.clone(),
                turn_no,
                kind: JobKind::Delegate,
                vendor,
                cwd: prep.worktree_path.clone(),
                prompt: full_prompt,
                log_path: log_path.clone(),
                port: prep.port,
                timeout_sec: effective_timeout_sec,
                session_id: session_id.clone(),
                ephemeral: false,
                readonly: false,
                schema: Some(delegate_result_schema()),
                model,
                effort,
                extra_allowed_cmds: write_extra_cmds,
                skip_git_repo_check: false,
                stream_partial_text: true,
                disable_all_tools: false,
                system_prompt: None,
                ephemeral_session: false,
                image_paths: Vec::new(),
                add_dirs: Vec::new(),
                extra_headless_read_dirs: Vec::new(),
                activity: Default::default(),
                cancel: Some(cancel_flag.clone()),
                on_stdout_line: Some(on_line),
            };

            let runner = self.inner.runners[&vendor].clone();
            let claude_epoch = self.claude_config_epoch();
            let t_res = tokio::task::spawn_blocking(move || {
                let _restricted_permit = restricted_permit;
                runner.run_turn(&t_req)
            })
            .await
            .map_err(|e| ParleyError::Runner(format!("runner join error: {e}")))??;
            self.record_job_turn_for_epoch("delegate", &job_id, vendor, &t_res, claude_epoch);
            // The agent stopped mid-way (timeout or cancel): its partial edits are WIP.
            let interrupted = t_res.timed_out || cancel_flag.load(Ordering::SeqCst);

            let verdict = {
                let wt = prep.worktree_path.clone();
                let jid = job_id.clone();
                let rcfg = repo_cfg.clone();
                let ap = job.allowed_paths.clone();
                let jdir = job_dir.clone();
                let bn = job.branch_name.clone();
                let pre_head_c = pre_head.clone();
                tokio::task::spawn_blocking(move || -> Result<SafetyVerdict> {
                    if !pre_head_c.is_empty() {
                        let cur_branch = get_symbolic_branch(&wt);
                        let after_head = resolve_commit(&wt, "HEAD");
                        if cur_branch.as_deref() != Some(bn.as_str()) {
                            let reset_ok = run_git(
                                &wt,
                                &["checkout", "--quiet", "-f", "-B", &bn, &pre_head_c],
                                false,
                            )
                            .map(|r| r.exit_code == 0)
                            .unwrap_or(false);
                            let clean_ok = run_git(&wt, &["clean", "-fdq"], false)
                                .map(|r| r.exit_code == 0)
                                .unwrap_or(false);
                            return Ok(SafetyVerdict {
                                passed: false,
                                has_changes: false,
                                staged_files: Vec::new(),
                                deleted_files: Vec::new(),
                                commit_sha: String::new(),
                                hard_blocks: vec![format!(
                                    "Unauthorized branch switch detected in delegate worktree (expected `{bn}`, found `{}`). Worktree reset.",
                                    cur_branch.as_deref().unwrap_or("detached"),
                                )],
                                warnings: Vec::new(),
                                blocked_patch_path: String::new(),
                                worktree_reset_ok: reset_ok && clean_ok,
                            });
                        }
                        match after_head {
                            Some(ah) if ah == pre_head_c => {}
                            Some(ah) if is_ancestor(&wt, &pre_head_c, &ah) => {
                                // Agent ran `git commit` directly: soft-reset back to pre_head
                                // so every committed change passes through safety scanning.
                                run_git(&wt, &["reset", "--soft", &pre_head_c], true)?;
                            }
                            other => {
                                let reset_ok = run_git(
                                    &wt,
                                    &["checkout", "--quiet", "-f", "-B", &bn, &pre_head_c],
                                    false,
                                )
                                .map(|r| r.exit_code == 0)
                                .unwrap_or(false);
                                let clean_ok = run_git(&wt, &["clean", "-fdq"], false)
                                    .map(|r| r.exit_code == 0)
                                    .unwrap_or(false);
                                let after_label = other
                                    .as_deref()
                                    .map(|s| &s[..s.len().min(10)])
                                    .unwrap_or("unborn/none");
                                return Ok(SafetyVerdict {
                                    passed: false,
                                    has_changes: false,
                                    staged_files: Vec::new(),
                                    deleted_files: Vec::new(),
                                    commit_sha: String::new(),
                                    hard_blocks: vec![format!(
                                        "Unauthorized git history rewrite detected in delegate worktree (HEAD {} -> {after_label}). Worktree reset.",
                                        &pre_head_c[..pre_head_c.len().min(10)],
                                    )],
                                    warnings: Vec::new(),
                                    blocked_patch_path: String::new(),
                                    worktree_reset_ok: reset_ok && clean_ok,
                                });
                            }
                        }
                    }
                    stage_scan_and_commit(
                        &wt,
                        &jid,
                        turn_no,
                        vendor.as_str(),
                        interrupted,
                        &rcfg,
                        &ap,
                        &jdir,
                    )
                })
                .await
                .map_err(|e| ParleyError::Runner(format!("safety scan join error: {e}")))??
            };

            if !verdict.warnings.is_empty() {
                self.inner.events.emit(
                    "job.safety_warning",
                    json!({"job_id": job_id, "warnings": verdict.warnings}),
                    &job_id,
                );
            }

            if !verdict.passed {
                self.inner.events.emit(
                    "job.safety_blocked",
                    json!({
                        "job_id": job_id,
                        "hard_blocks": verdict.hard_blocks,
                        "blocked_patch_path": verdict.blocked_patch_path
                    }),
                    &job_id,
                );
                if !verdict.worktree_reset_ok {
                    let repo_str = repo_path.to_string_lossy().to_string();
                    let wt_str = prep.worktree_path.to_string_lossy().to_string();
                    let reason = verdict.hard_blocks.join("; ");
                    self.inner.storage.upsert_slot(
                        &repo_str,
                        vendor.as_str(),
                        &wt_str,
                        prep.port,
                        None,
                        Some(true),
                        Some(&job_id),
                        Some(&reason),
                    )?;
                    self.inner.events.emit(
                        "slot.updated",
                        json!({"repo_path": repo_str, "vendor": vendor.as_str(), "quarantined": true}),
                        "",
                    );
                }
            }

            let mut test_exit_code: Option<i32> = None;
            let mut test_output = String::new();
            if verdict.passed
                && verdict.has_changes
                && !interrupted
                && !repo_cfg.test_cmd.trim().is_empty()
                && !cancel_flag.load(Ordering::SeqCst)
            {
                self.inner.events.emit(
                    "job.test_started",
                    json!({"job_id": job_id, "cmd": repo_cfg.test_cmd}),
                    &job_id,
                );
                let t_env = build_seat_env(&cfg.hooks_dir(), vendor.as_str(), prep.port, None)?;

                let cmd_str = repo_cfg.test_cmd.clone();
                let test_timeout_sec = repo_cfg.test_timeout_sec;
                let wt = prep.worktree_path.clone();
                let cf = cancel_flag.clone();
                let test_res = tokio::task::spawn_blocking(move || {
                    let res = run_process_in_job(RunProcessOptions {
                        cmd: ProcessCommand::Shell(cmd_str),
                        cwd: &wt,
                        env: &t_env,
                        stdin_text: None,
                        timeout_sec: test_timeout_sec as f64,
                        log_path: None,
                        cancel: Some(cf),
                        on_stdout_line: None,
                    });
                    // Always clean test artifacts so the worktree slot stays clean for the next turn.
                    let _ = run_git(&wt, &["reset", "--hard", "--quiet"], false);
                    let _ = run_git(&wt, &["clean", "-fdq"], false);
                    res
                })
                .await
                .map_err(|e| ParleyError::Runner(format!("test join error: {e}")))??;

                let (code, output) = repo_test_report(&test_res, test_timeout_sec);
                test_exit_code = Some(code);
                test_output = output;
                self.inner.events.emit(
                    "job.test_finished",
                    json!({
                        "job_id": job_id,
                        "exit_code": test_exit_code,
                        "output_tail": tail_chars(&test_output, 1500)
                    }),
                    &job_id,
                );
            }

            let diff_stat = {
                let eng = self.clone();
                let wt = prep.worktree_path.clone();
                let bb = job.base_branch.clone();
                tokio::task::spawn_blocking(move || eng.inner.worktrees.get_diff_stat(&wt, &bb, "HEAD"))
                    .await
                    .unwrap_or_default()
            };

            let mut warnings = verdict.warnings.clone();
            if let Some(w) = untrusted_cfg_warning {
                warnings.push(w);
            }
            if t_res.structured.is_none() && !t_res.raw_text.is_empty() {
                warnings.push(
                    "Structured JSON output unavailable; degraded gracefully to plain text + git diff."
                        .to_string(),
                );
            }

            let summary = t_res
                .structured
                .as_ref()
                .and_then(|s| s.get("summary"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| t_res.raw_text.chars().take(800).collect());

            let mut blocked_reason = String::new();
            let cancelled = cancel_flag.load(Ordering::SeqCst);
            let final_status = if cancelled {
                JobStatus::Cancelled
            } else if !verdict.passed {
                blocked_reason = format!("Safety hard block: {}", verdict.hard_blocks.join("; "));
                JobStatus::Blocked
            } else if t_res.timed_out || !t_res.ok {
                JobStatus::Failed
            } else if let Some(st) = t_res
                .structured
                .as_ref()
                .and_then(|s| s.get("status"))
                .and_then(Value::as_str)
                .filter(|st| matches!(*st, "blocked" | "needs_input"))
            {
                let qs: Vec<String> = t_res
                    .structured
                    .as_ref()
                    .and_then(|s| s.get("questions"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                blocked_reason = if !qs.is_empty() {
                    qs.join("; ")
                } else if !summary.is_empty() {
                    summary.clone()
                } else {
                    format!("Agent reported status={st}")
                };
                JobStatus::Blocked
            } else {
                JobStatus::AwaitingReview
            };

            let turn_error = if !cancelled && t_res.timed_out {
                format_turn_timeout_error_for_engine(vendor, &t_res, &cfg)
            } else {
                t_res.error.clone()
            };

            self.inner.storage.finish_turn(
                turn_id,
                TurnFinish {
                    status: final_status.as_str().to_string(),
                    exit_code: Some(t_res.exit_code),
                    commit_sha: verdict.commit_sha,
                    is_wip: interrupted,
                    duration_sec: t_res.duration_sec,
                    input_tokens: t_res.input_tokens,
                    cache_read_tokens: t_res.cache_read_tokens,
                    output_tokens: t_res.output_tokens,
                    raw_text: t_res.raw_text.clone(),
                    structured: t_res.structured.clone(),
                    error: if turn_error.is_empty() {
                        blocked_reason.clone()
                    } else {
                        turn_error.clone()
                    },
                },
            )?;

            // Never write a dead native session id back (prevents resume poison loops when the
            // CLI session was deleted/archived externally); otherwise keep the last known id.
            let final_sid = match t_res.session_error_kind {
                Some(crate::runners::SessionErrorKind::SessionMissing)
                | Some(crate::runners::SessionErrorKind::SessionArchived) => String::new(),
                _ => {
                    if t_res.session_id.is_empty() {
                        session_id
                    } else {
                        t_res.session_id
                    }
                }
            };

            let updated = self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(final_status),
                    native_session_id: Some(final_sid),
                    summary: Some(summary.clone()),
                    raw_text: Some(t_res.raw_text),
                    structured: Some(t_res.structured),
                    diff_stat: Some(diff_stat),
                    test_output: Some(test_output),
                    test_exit_code: Some(test_exit_code),
                    warnings: Some(warnings),
                    blocked_reason: Some(blocked_reason),
                    blocked_patch_path: Some(verdict.blocked_patch_path),
                    error: Some(turn_error),
                    last_active_at: Some(utc_now_iso()),
                    total_input_tokens: Some(job.total_input_tokens + t_res.input_tokens),
                    total_cache_read_tokens: Some(
                        job.total_cache_read_tokens + t_res.cache_read_tokens,
                    ),
                    total_output_tokens: Some(job.total_output_tokens + t_res.output_tokens),
                    ..Default::default()
                },
            )?;

            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": job_id,
                    "old_status": "running",
                    "new_status": final_status.as_str(),
                    "vendor": vendor.as_str(),
                    "summary": summary.chars().take(280).collect::<String>(),
                    "test_exit_code": test_exit_code,
                    "job": updated
                }),
                &job_id,
            );
            Ok(())
        }
        .await;

        if let Err(err) = result {
            let msg = err.to_string();
            let _ = self.inner.storage.fail_running_turns_for_job(&job_id, &msg);
            let _ = self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(JobStatus::Failed),
                    error: Some(msg.clone()),
                    ..Default::default()
                },
            );
            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": job_id,
                    "new_status": "failed",
                    "vendor": vendor.as_str(),
                    "error": msg
                }),
                &job_id,
            );
        }

        self.inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .remove(&job_id);
        self.notify_state_change();
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_consult_task(
        &self,
        job_id: String,
        vendor: Vendor,
        repo_path: PathBuf,
        question: String,
        user_verbatim: String,
        files: Vec<String>,
        req_model: Option<String>,
        timeout_sec: Option<u64>,
    ) {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .insert(job_id.clone(), cancel_flag.clone());

        let result: Result<()> = async {
            // Strict global lock hierarchy: vendor_locks -> restricted_exec_sem -> workspace snapshot/locks.
            // Acquiring the shared Claude/Codex semaphore BEFORE marking the job running and capturing
            // `ReadonlySnapshot` ensures queued consults stay `queued` until a slot opens and
            // capture a fresh post-queue working-tree baseline.
            let vlock = self.inner.vendor_locks[&vendor].clone();
            let _guard = vlock.lock().await;

            let job_opt = self.inner.storage.get_job(&job_id)?;
            if self.cancelled_before_start(&job_id, job_opt.as_ref(), &cancel_flag) {
                return Ok(());
            }

            let restricted_permit = match self
                .acquire_job_restricted_permit(vendor, &cancel_flag)
                .await
            {
                Ok(permit) => permit,
                Err(ParleyError::Cancelled(_)) => {
                    let cur = self.inner.storage.get_job(&job_id)?;
                    cancel_flag.store(true, Ordering::SeqCst);
                    let _ = self.cancelled_before_start(&job_id, cur.as_ref(), &cancel_flag);
                    return Ok(());
                }
                Err(e) => return Err(e),
            };

            let job_opt = self.inner.storage.get_job(&job_id)?;
            if self.cancelled_before_start(&job_id, job_opt.as_ref(), &cancel_flag) {
                return Ok(());
            }

            let cfg = self.config_snapshot();
            let (repo_cfg, untrusted_cfg_warning) = RepoConfig::load_for_run(&cfg, &repo_path);

            let log_path = self.inner.storage.job_dir(&job_id)?.join("turn_1.jsonl");
            self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(JobStatus::Running),
                    turn_count: Some(1),
                    ..Default::default()
                },
            )?;
            self.inner.events.emit(
                "job.turn_started",
                json!({"job_id": job_id, "turn_no": 1, "vendor": vendor.as_str()}),
                &job_id,
            );
            self.notify_state_change();

            let snapshot = self
                .prepare_readonly_snapshot(&repo_path, vendor, SnapshotBase::WorkingTree)
                .await?;

            let prompt = build_consult_prompt(&question, &user_verbatim, &files);
            let turn_id = self.inner.storage.create_turn(
                &job_id,
                1,
                &prompt,
                &log_path.to_string_lossy(),
            )?;
            let (model, effort) =
                self.resolve_model_effort(vendor, &repo_cfg, req_model.as_deref(), None);

            let events_for_line = self.inner.events.clone();
            let jid_for_line = job_id.clone();
            let on_line: Arc<dyn Fn(usize, &str) + Send + Sync> =
                Arc::new(move |line_no, raw_line| {
                    events_for_line.emit_live_log(&jid_for_line, 1, vendor, line_no, raw_line);
                });

            let port = cfg.port_for_vendor(vendor.as_str());
            let effective_timeout_sec = resolve_effective_req_timeout_sec(
                &cfg,
                Some(&repo_path),
                &repo_cfg,
                untrusted_cfg_warning.as_deref(),
                timeout_sec,
                false,
            );
            let t_req = TurnRequest {
                job_id: job_id.clone(),
                turn_no: 1,
                kind: JobKind::Consult,
                vendor,
                cwd: snapshot.path.clone(),
                prompt,
                log_path,
                port,
                timeout_sec: effective_timeout_sec,
                session_id: String::new(),
                ephemeral: true,
                readonly: true,
                schema: Some(consult_result_schema()),
                model,
                effort,
                extra_allowed_cmds: repo_cfg.review_extra_allowed_cmds.clone(),
                skip_git_repo_check: false,
                stream_partial_text: true,
                disable_all_tools: false,
                system_prompt: None,
                ephemeral_session: false,
                image_paths: Vec::new(),
                add_dirs: Vec::new(),
                extra_headless_read_dirs: Vec::new(),
                activity: Default::default(),
                cancel: Some(cancel_flag.clone()),
                on_stdout_line: Some(on_line),
            };

            let runner = self.inner.runners[&vendor].clone();
            let claude_epoch = self.claude_config_epoch();
            let t_res = if cancel_flag.load(Ordering::SeqCst) {
                drop(restricted_permit);
                Ok(TurnResult {
                    ok: false,
                    exit_code: -1,
                    error: "Cancelled".to_string(),
                    ..Default::default()
                })
            } else {
                tokio::task::spawn_blocking(move || {
                    let _restricted_permit = restricted_permit;
                    runner.run_turn(&t_req)
                })
                .await
                .map_err(|e| ParleyError::Runner(format!("consult join error: {e}")))?
            };
            let mut warnings = self.finish_readonly_snapshot(&job_id, vendor, snapshot).await;
            if let Some(w) = untrusted_cfg_warning {
                warnings.push(w);
            }
            let t_res = t_res?;
            self.record_job_turn_for_epoch("consult", &job_id, vendor, &t_res, claude_epoch);

            let cancelled = cancel_flag.load(Ordering::SeqCst);
            let status = if cancelled {
                JobStatus::Cancelled
            } else if t_res.ok && !t_res.timed_out {
                JobStatus::Completed
            } else {
                JobStatus::Failed
            };
            let turn_error = if !cancelled && t_res.timed_out {
                format_turn_timeout_error_for_engine(vendor, &t_res, &cfg)
            } else {
                t_res.error.clone()
            };

            let summary = t_res
                .structured
                .as_ref()
                .and_then(|s| s.get("stance"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| t_res.raw_text.chars().take(800).collect());

            self.inner.storage.finish_turn(
                turn_id,
                TurnFinish {
                    status: status.as_str().to_string(),
                    exit_code: Some(t_res.exit_code),
                    commit_sha: String::new(),
                    is_wip: false,
                    duration_sec: t_res.duration_sec,
                    input_tokens: t_res.input_tokens,
                    cache_read_tokens: t_res.cache_read_tokens,
                    output_tokens: t_res.output_tokens,
                    raw_text: t_res.raw_text.clone(),
                    structured: t_res.structured.clone(),
                    error: turn_error.clone(),
                },
            )?;

            let updated = self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(status),
                    summary: Some(summary),
                    raw_text: Some(t_res.raw_text),
                    structured: Some(t_res.structured),
                    warnings: Some(warnings),
                    error: Some(turn_error),
                    last_active_at: Some(utc_now_iso()),
                    total_input_tokens: Some(t_res.input_tokens),
                    total_cache_read_tokens: Some(t_res.cache_read_tokens),
                    total_output_tokens: Some(t_res.output_tokens),
                    session_cleaned: Some(true),
                    ..Default::default()
                },
            )?;

            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": job_id,
                    "old_status": "running",
                    "new_status": status.as_str(),
                    "vendor": vendor.as_str(),
                    "job": updated
                }),
                &job_id,
            );
            Ok(())
        }
        .await;

        if let Err(err) = result {
            let msg = err.to_string();
            let _ = self.inner.storage.fail_running_turns_for_job(&job_id, &msg);
            let _ = self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(JobStatus::Failed),
                    error: Some(msg.clone()),
                    ..Default::default()
                },
            );
            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": job_id,
                    "new_status": "failed",
                    "vendor": vendor.as_str(),
                    "error": msg
                }),
                &job_id,
            );
        }

        self.inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .remove(&job_id);
        self.notify_state_change();
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_review_task(
        &self,
        job_id: String,
        reviewer: Vendor,
        target_job: JobRecord,
        repo_path: PathBuf,
        instructions: String,
        req_model: Option<String>,
        timeout_sec: Option<u64>,
    ) {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .insert(job_id.clone(), cancel_flag.clone());

        let result: Result<()> = async {
            // Strict global lock hierarchy: vendor_locks -> restricted_exec_sem -> workspace snapshot/locks.
            // Acquiring the shared Claude/Codex semaphore BEFORE marking the job running, computing the
            // diff, and capturing `ReadonlySnapshot` keeps queued reviews in `queued` status until
            // a slot opens and prevents stale pre-queue snapshots.
            let vlock = self.inner.vendor_locks[&reviewer].clone();
            let _guard = vlock.lock().await;

            let job_opt = self.inner.storage.get_job(&job_id)?;
            if self.cancelled_before_start(&job_id, job_opt.as_ref(), &cancel_flag) {
                return Ok(());
            }

            let restricted_permit = match self
                .acquire_job_restricted_permit(reviewer, &cancel_flag)
                .await
            {
                Ok(permit) => permit,
                Err(ParleyError::Cancelled(_)) => {
                    let cur = self.inner.storage.get_job(&job_id)?;
                    cancel_flag.store(true, Ordering::SeqCst);
                    let _ = self.cancelled_before_start(&job_id, cur.as_ref(), &cancel_flag);
                    return Ok(());
                }
                Err(e) => return Err(e),
            };

            let job_opt = self.inner.storage.get_job(&job_id)?;
            if self.cancelled_before_start(&job_id, job_opt.as_ref(), &cancel_flag) {
                return Ok(());
            }

            let cfg = self.config_snapshot();
            let (repo_cfg, untrusted_cfg_warning) = RepoConfig::load_for_run(&cfg, &repo_path);

            let log_path = self.inner.storage.job_dir(&job_id)?.join("turn_1.jsonl");
            self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(JobStatus::Running),
                    turn_count: Some(1),
                    ..Default::default()
                },
            )?;
            self.inner.events.emit(
                "job.turn_started",
                json!({"job_id": job_id, "turn_no": 1, "vendor": reviewer.as_str()}),
                &job_id,
            );
            self.notify_state_change();

            let (diff_stat, diff_text) = {
                let eng = self.clone();
                let rp = repo_path.clone();
                let bb = target_job.base_branch.clone();
                let bn = target_job.branch_name.clone();
                tokio::task::spawn_blocking(move || {
                    let stat = eng.inner.worktrees.get_diff_stat(&rp, &bb, &bn);
                    let (txt, _) = eng.inner.worktrees.get_diff_text(&rp, &bb, &bn, 36_000);
                    (stat, txt)
                })
                .await
                .unwrap_or_default()
            };

            let snapshot = self
                .prepare_readonly_snapshot(
                    &repo_path,
                    reviewer,
                    SnapshotBase::Ref(target_job.branch_name.clone()),
                )
                .await?;

            let prompt = build_review_prompt(&target_job, &diff_stat, &diff_text, &instructions);
            let turn_id = self.inner.storage.create_turn(
                &job_id,
                1,
                &prompt,
                &log_path.to_string_lossy(),
            )?;
            let (model, effort) =
                self.resolve_model_effort(reviewer, &repo_cfg, req_model.as_deref(), None);

            let extra_cmds = build_write_extra_allowed_cmds(&repo_cfg);

            let events_for_line = self.inner.events.clone();
            let jid_for_line = job_id.clone();
            let on_line: Arc<dyn Fn(usize, &str) + Send + Sync> =
                Arc::new(move |line_no, raw_line| {
                    events_for_line.emit_live_log(&jid_for_line, 1, reviewer, line_no, raw_line);
                });

            let port = cfg.port_for_vendor(reviewer.as_str());
            let effective_timeout_sec = resolve_effective_req_timeout_sec(
                &cfg,
                Some(&repo_path),
                &repo_cfg,
                untrusted_cfg_warning.as_deref(),
                timeout_sec,
                false,
            );
            let t_req = TurnRequest {
                job_id: job_id.clone(),
                turn_no: 1,
                kind: JobKind::Review,
                vendor: reviewer,
                cwd: snapshot.path.clone(),
                prompt,
                log_path,
                port,
                timeout_sec: effective_timeout_sec,
                session_id: String::new(),
                ephemeral: true,
                readonly: true,
                schema: Some(review_result_schema()),
                model,
                effort,
                extra_allowed_cmds: extra_cmds,
                skip_git_repo_check: false,
                stream_partial_text: true,
                disable_all_tools: false,
                system_prompt: None,
                ephemeral_session: false,
                image_paths: Vec::new(),
                add_dirs: Vec::new(),
                extra_headless_read_dirs: Vec::new(),
                activity: Default::default(),
                cancel: Some(cancel_flag.clone()),
                on_stdout_line: Some(on_line),
            };

            let runner = self.inner.runners[&reviewer].clone();
            let claude_epoch = self.claude_config_epoch();
            let t_res = if cancel_flag.load(Ordering::SeqCst) {
                drop(restricted_permit);
                Ok(TurnResult {
                    ok: false,
                    exit_code: -1,
                    error: "Cancelled".to_string(),
                    ..Default::default()
                })
            } else {
                tokio::task::spawn_blocking(move || {
                    let _restricted_permit = restricted_permit;
                    runner.run_turn(&t_req)
                })
                .await
                .map_err(|e| ParleyError::Runner(format!("review join error: {e}")))?
            };
            let mut warnings = self
                .finish_readonly_snapshot(&job_id, reviewer, snapshot)
                .await;
            if let Some(w) = untrusted_cfg_warning {
                warnings.push(w);
            }
            let t_res = t_res?;
            self.record_job_turn_for_epoch("review", &job_id, reviewer, &t_res, claude_epoch);

            let cancelled = cancel_flag.load(Ordering::SeqCst);
            let status = if cancelled {
                JobStatus::Cancelled
            } else if t_res.ok && !t_res.timed_out {
                JobStatus::Completed
            } else {
                JobStatus::Failed
            };
            let turn_error = if !cancelled && t_res.timed_out {
                format_turn_timeout_error_for_engine(reviewer, &t_res, &cfg)
            } else {
                t_res.error.clone()
            };

            let summary = if let Some(s) = t_res
                .structured
                .as_ref()
                .and_then(|v| v.get("summary"))
                .and_then(Value::as_str)
            {
                let verdict_label = t_res
                    .structured
                    .as_ref()
                    .and_then(|v| v.get("verdict"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if verdict_label.is_empty() {
                    s.to_string()
                } else {
                    format!("[{verdict_label}] {s}")
                }
            } else {
                t_res.raw_text.chars().take(800).collect()
            };

            self.inner.storage.finish_turn(
                turn_id,
                TurnFinish {
                    status: status.as_str().to_string(),
                    exit_code: Some(t_res.exit_code),
                    commit_sha: String::new(),
                    is_wip: false,
                    duration_sec: t_res.duration_sec,
                    input_tokens: t_res.input_tokens,
                    cache_read_tokens: t_res.cache_read_tokens,
                    output_tokens: t_res.output_tokens,
                    raw_text: t_res.raw_text.clone(),
                    structured: t_res.structured.clone(),
                    error: turn_error.clone(),
                },
            )?;

            let updated = self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(status),
                    summary: Some(summary),
                    raw_text: Some(t_res.raw_text),
                    structured: Some(t_res.structured),
                    diff_stat: Some(diff_stat),
                    warnings: Some(warnings),
                    error: Some(turn_error),
                    last_active_at: Some(utc_now_iso()),
                    total_input_tokens: Some(t_res.input_tokens),
                    total_cache_read_tokens: Some(t_res.cache_read_tokens),
                    total_output_tokens: Some(t_res.output_tokens),
                    session_cleaned: Some(true),
                    ..Default::default()
                },
            )?;

            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": job_id,
                    "old_status": "running",
                    "new_status": status.as_str(),
                    "vendor": reviewer.as_str(),
                    "job": updated
                }),
                &job_id,
            );
            Ok(())
        }
        .await;

        if let Err(err) = result {
            let msg = err.to_string();
            let _ = self.inner.storage.fail_running_turns_for_job(&job_id, &msg);
            let _ = self.inner.storage.update_job(
                &job_id,
                JobUpdate {
                    status: Some(JobStatus::Failed),
                    error: Some(msg.clone()),
                    ..Default::default()
                },
            );
            self.inner.events.emit(
                "job.status_changed",
                json!({
                    "job_id": job_id,
                    "new_status": "failed",
                    "vendor": reviewer.as_str(),
                    "error": msg
                }),
                &job_id,
            );
        }

        self.inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .remove(&job_id);
        self.notify_state_change();
    }

    // --- Wait, Preview, Merge, Cleanup, Cancel, Unblock ---

    pub async fn wait_for_jobs(&self, req: WaitRequest) -> Result<WaitResult> {
        if req.job_ids.is_empty() {
            return Err(ParleyError::InvalidInput(
                "job_ids cannot be empty".to_string(),
            ));
        }
        let clamped_sec = req.timeout_sec.clamp(0.2, 60.0);
        let deadline = Instant::now() + Duration::from_secs_f64(clamped_sec);

        loop {
            // Register waiter BEFORE reading storage to avoid missed notifications.
            let notified = self.inner.state_notify.notified();

            let jobs = self.inner.storage.list_jobs(&JobFilter {
                ids: Some(req.job_ids.clone()),
                ..Default::default()
            })?;
            let by_id: HashMap<&str, &JobRecord> =
                jobs.iter().map(|j| (j.job_id.as_str(), j)).collect();

            let missing: Vec<&str> = req
                .job_ids
                .iter()
                .map(String::as_str)
                .filter(|id| !by_id.contains_key(id))
                .collect();
            if !missing.is_empty() {
                return Err(ParleyError::NotFound(format!(
                    "Unknown job_id(s): {}",
                    missing.join(", ")
                )));
            }

            let ordered: Vec<JobRecord> = req
                .job_ids
                .iter()
                .map(|id| by_id[id.as_str()].clone())
                .collect();
            let settled_count = ordered.iter().filter(|j| j.status.is_terminal()).count();
            let done = match req.mode {
                WaitMode::All => settled_count == ordered.len(),
                WaitMode::Any => settled_count > 0,
            };
            if done {
                return Ok(WaitResult {
                    done: true,
                    mode: req.mode,
                    jobs: ordered,
                });
            }

            let now = Instant::now();
            if now >= deadline {
                return Ok(WaitResult {
                    done: false,
                    mode: req.mode,
                    jobs: ordered,
                });
            }

            let remaining = deadline - now;
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    pub async fn preview_merge(&self, job_id: &str) -> Result<MergePreview> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.kind != JobKind::Delegate || job.branch_name.is_empty() {
            return Err(ParleyError::InvalidInput(format!(
                "Job {job_id} is not a mergeable delegate job."
            )));
        }
        let eng = self.clone();
        let rp = PathBuf::from(job.repo_path);
        let bn = job.branch_name;
        let bb = job.base_branch;
        tokio::task::spawn_blocking(move || eng.inner.worktrees.preview_merge_into(&rp, &bn, &bb))
            .await
            .map_err(|e| ParleyError::Git(format!("merge preview join error: {e}")))?
    }

    pub async fn merge_job(&self, job_id: &str, req: MergeRequest) -> Result<MergeResult> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.kind != JobKind::Delegate || job.branch_name.is_empty() {
            return Err(ParleyError::InvalidInput(format!(
                "Job {job_id} is not a mergeable coding job."
            )));
        }
        if job.status.is_active() {
            return Err(ParleyError::Conflict(format!(
                "Job {job_id} is still {}.",
                job.status
            )));
        }
        if job.status == JobStatus::Blocked {
            return Err(ParleyError::Conflict(format!(
                "Job {job_id} is blocked ({}); resolve before merging.",
                job.blocked_reason
            )));
        }

        let eng = self.clone();
        let rp = PathBuf::from(&job.repo_path);
        let bn = job.branch_name.clone();
        let bb = job.base_branch.clone();
        // Acquire direct repo write lock ONLY around merging into the main working tree and drop
        // it BEFORE `delete_merged_branch` (which try-locks vendor_locks -> slot_lock) to preserve
        // strict global lock ordering.
        let mut res = {
            let direct_rw = self.direct_repo_rwlock(&rp);
            let _direct_write_guard = direct_rw.acquire(FolderLockMode::ExclusiveWrite).await;
            let rp_c = rp.clone();
            tokio::task::spawn_blocking(move || {
                eng.inner
                    .worktrees
                    .merge_branch_into_main(&rp_c, &bn, &bb, req.no_ff)
            })
            .await
            .map_err(|e| ParleyError::Git(format!("merge join error: {e}")))??
        };

        let updated = self.inner.storage.update_job(
            job_id,
            JobUpdate {
                status: Some(JobStatus::Merged),
                ..Default::default()
            },
        )?;

        if req.delete_branch {
            match self.delete_merged_branch(&job).await {
                Ok(()) => res.branch_deleted = true,
                Err(e) => res.warnings.push(format!(
                    "Merged, but branch {} was kept: {e}",
                    job.branch_name
                )),
            }
        }

        self.inner.events.emit(
            "job.merged",
            json!({
                "job_id": job_id,
                "merged": res.merged,
                "merge_commit": res.merge_commit,
                "branch": res.branch,
                "branch_deleted": res.branch_deleted,
                "warnings": res.warnings,
                "job": updated
            }),
            job_id,
        );

        if req.cleanup_session {
            res.cleanup = Some(self.cleanup_job_session(job_id).await?);
        }
        self.notify_state_change();
        Ok(res)
    }

    /// Delete a merged job branch, detaching the vendor slot first when it still has the
    /// branch checked out. The slot is only touched while its vendor lock is free: if another
    /// job holds it, that job has switched the slot to its own branch already.
    async fn delete_merged_branch(&self, job: &JobRecord) -> std::result::Result<(), String> {
        let rp = PathBuf::from(&job.repo_path);
        let vlock = self.inner.vendor_locks[&job.vendor].clone();
        let vguard = vlock.try_lock_owned().ok();
        let sguard = if vguard.is_some() {
            self.slot_resource_lock(&rp, job.vendor)
                .try_lock_owned()
                .ok()
        } else {
            None
        };
        let slot = if vguard.is_some() && sguard.is_some() && !job.worktree_path.is_empty() {
            Some(PathBuf::from(&job.worktree_path))
        } else {
            None
        };
        let eng = self.clone();
        let bn = job.branch_name.clone();
        let res = tokio::task::spawn_blocking(move || {
            let r = eng.inner.worktrees.delete_merged_branch(&rp, &bn, slot.as_deref());
            drop(sguard);
            drop(vguard);
            r
        })
        .await
        .map_err(|e| format!("join error: {e}"))?;
        res
    }

    pub async fn cleanup_job_session(&self, job_id: &str) -> Result<CleanupResult> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.status.is_active() {
            return Err(ParleyError::Conflict(format!(
                "Cannot clean up session while job {job_id} is {}.",
                job.status
            )));
        }

        let vendor = job.vendor;
        let sid = job.native_session_id.clone();
        let wt = if job.worktree_path.is_empty() {
            None
        } else {
            Some(PathBuf::from(job.worktree_path))
        };
        let runner = self.inner.runners[&vendor].clone();
        let res = tokio::task::spawn_blocking(move || runner.cleanup_session(&sid, wt.as_deref()))
            .await
            .map_err(|e| ParleyError::Runner(format!("cleanup join error: {e}")))?;

        if res.cleaned {
            self.inner.storage.update_job(
                job_id,
                JobUpdate {
                    session_cleaned: Some(true),
                    ..Default::default()
                },
            )?;
            self.inner.events.emit(
                "job.cleaned",
                json!({"job_id": job_id, "vendor": vendor.as_str()}),
                job_id,
            );
        }
        Ok(res)
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<bool> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if let Some(flag) = self
            .inner
            .cancel_flags
            .lock()
            .expect("cancel_flags lock")
            .get(job_id)
            .cloned()
        {
            flag.store(true, Ordering::SeqCst);
        }
        if job.status == JobStatus::Queued {
            self.inner.storage.update_job(
                job_id,
                JobUpdate {
                    status: Some(JobStatus::Cancelled),
                    ..Default::default()
                },
            )?;
            self.inner.events.emit(
                "job.status_changed",
                json!({"job_id": job_id, "new_status": "cancelled"}),
                job_id,
            );
            self.notify_state_change();
        }
        Ok(true)
    }

    pub async fn unblock_job(&self, job_id: &str, action: UnblockAction) -> Result<JobRecord> {
        let job = self
            .inner
            .storage
            .get_job(job_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
        if job.status != JobStatus::Blocked {
            return Err(ParleyError::Conflict(format!(
                "Job {job_id} is not blocked (status={}).",
                job.status
            )));
        }

        if action == UnblockAction::ApplyPatch {
            if job.blocked_patch_path.is_empty() || !Path::new(&job.blocked_patch_path).is_file() {
                return Err(ParleyError::InvalidInput(
                    "No blocked.patch file found for this job.".to_string(),
                ));
            }
            if job.worktree_path.is_empty() {
                return Err(ParleyError::InvalidInput(
                    "No worktree_path recorded for this job.".to_string(),
                ));
            }
        }

        let vendor = job.vendor;
        let repo_str = job.repo_path.clone();
        let wt_str = job.worktree_path.clone();
        let branch_name = job.branch_name.clone();
        let patch_str = job.blocked_patch_path.clone();

        let updated = {
            // Strict global lock hierarchy: vendor_locks -> slot_lock.
            let vlock = self.inner.vendor_locks[&vendor].clone();
            let _guard = vlock.lock().await;
            let slot_lock = self.slot_resource_lock(Path::new(&repo_str), vendor);
            let _slot_guard = slot_lock.lock().await;

            // Re-read job under lock to prevent concurrent unblock/double-apply races.
            let latest_job = self
                .inner
                .storage
                .get_job(job_id)?
                .ok_or_else(|| ParleyError::NotFound(format!("Job not found: {job_id}")))?;
            if latest_job.status != JobStatus::Blocked {
                return Err(ParleyError::Conflict(format!(
                    "Job {job_id} is not blocked (status={}).",
                    latest_job.status
                )));
            }

            let wt_opt = if wt_str.is_empty() {
                None
            } else {
                Some(PathBuf::from(&wt_str))
            };

            if let Some(wt) = wt_opt.clone() {
                if wt.join(".git").exists() {
                    // Always reset worktree to HEAD and clean non-ignored untracked files under
                    // vendor + slot lock for both actions; blocked content remains preserved in blocked.patch.
                    tokio::task::spawn_blocking(move || -> Result<()> {
                        run_git(&wt, &["reset", "--hard", "HEAD"], true)?;
                        run_git(&wt, &["clean", "-fd"], true)?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| ParleyError::Git(format!("reset join error: {e}")))??;
                }
            }

            if action == UnblockAction::ApplyPatch {
                let wt = wt_opt.expect("checked non-empty");
                let jid = job_id.to_string();
                tokio::task::spawn_blocking(move || -> Result<()> {
                    run_git(&wt, &["switch", &branch_name], true)?;
                    let apply_res = (|| -> Result<()> {
                        run_git(&wt, &["apply", "--check", "--binary", &patch_str], true)?;
                        run_git(&wt, &["apply", "--binary", &patch_str], true)?;
                        run_git(&wt, &["add", "-A"], true)?;
                        let msg = format!("parley({jid}): human-approved blocked patch");
                        crate::git_ops::run_git_with_fallback_identity(
                            &wt,
                            &["commit", "-m", &msg],
                            true,
                        )?;
                        Ok(())
                    })();
                    if let Err(err) = apply_res {
                        let _ = run_git(&wt, &["reset", "--hard", "HEAD"], false);
                        let _ = run_git(&wt, &["clean", "-fd"], false);
                        return Err(err);
                    }
                    Ok(())
                })
                .await
                .map_err(|e| ParleyError::Git(format!("apply_patch join error: {e}")))??;
            }

            self.inner
                .storage
                .update_job(
                    job_id,
                    JobUpdate {
                        status: Some(JobStatus::AwaitingReview),
                        blocked_reason: Some(String::new()),
                        ..Default::default()
                    },
                )?
                .expect("unblocked job must exist")
        };

        if let Some(slot) = self.inner.storage.get_slot(&repo_str, vendor.as_str())? {
            if slot.quarantined && slot.quarantine_job_id == job_id {
                self.inner.storage.upsert_slot(
                    &repo_str,
                    vendor.as_str(),
                    &slot.worktree_path,
                    slot.port,
                    None,
                    Some(false),
                    Some(""),
                    Some(""),
                )?;
                self.inner.events.emit(
                    "slot.updated",
                    json!({"repo_path": repo_str, "vendor": vendor.as_str(), "quarantined": false}),
                    "",
                );
            }
        }

        self.inner.events.emit(
            "job.status_changed",
            json!({
                "job_id": job_id,
                "old_status": "blocked",
                "new_status": "awaiting_review",
                "job": updated
            }),
            job_id,
        );
        self.notify_state_change();
        Ok(updated)
    }

    /// Storage & orphan garbage collection: trims the durable `events` table, expired spill
    /// transcripts, orphan `parley/rm_*` branches of deleted rooms, and (very conservatively)
    /// leftover Antigravity CLI `brain/<uuid>` folders no longer backed by any conversation.
    pub async fn gc_storage(&self, req: RoomGcRequest) -> Result<RoomGcReport> {
        let cfg = self.config_snapshot();
        let dry_run = req.dry_run;
        let mut report = RoomGcReport {
            dry_run,
            ..Default::default()
        };

        if req.prune_events {
            let total = self.inner.storage.count_events()?;
            let excess = total.saturating_sub(cfg.events_max_rows);
            report.pruned_events = if dry_run {
                excess
            } else {
                self.inner.storage.prune_old_events(cfg.events_max_rows)?
            };
        }

        if req.prune_spills {
            let spills = cfg.spills_dir();
            let jobs_dir = cfg.jobs_dir();
            let rooms_data = cfg.data_dir().join("rooms");
            let staging_dir = cfg.staging_dir();
            let ttl = cfg.spill_ttl_days;
            let referenced_snaps = self
                .inner
                .storage
                .list_referenced_direct_snapshots()
                .unwrap_or_default();
            let referenced_images = self
                .inner
                .storage
                .list_referenced_room_image_files()
                .unwrap_or_default();
            report.pruned_spill_files = tokio::task::spawn_blocking(move || {
                gc_spill_tree(&spills, ttl, dry_run, 0)
                    + gc_legacy_prompt_files(&jobs_dir, ttl, dry_run, 0)
                    + gc_legacy_prompt_files(&rooms_data, ttl, dry_run, 0)
                    + gc_orphan_direct_snapshots(&rooms_data, &referenced_snaps, dry_run)
                    + crate::rooms::images::gc_orphan_room_attachments(
                        &rooms_data,
                        &referenced_images,
                        dry_run,
                    )
                    + crate::rooms::images::gc_staging_dir(&staging_dir, 24 * 3600, dry_run)
            })
            .await
            .unwrap_or(0);
        }

        if req.prune_orphan_branches {
            let live_rooms = self.inner.storage.list_all_room_ids()?;
            let mut raw_repos: Vec<String> = Vec::new();
            for r in self.inner.storage.list_repos()? {
                raw_repos.push(r.path);
            }
            for s in self.inner.storage.list_slots(None)? {
                raw_repos.push(s.repo_path);
            }
            raw_repos.extend(self.inner.storage.list_room_repo_paths()?);
            // Deduplicate equivalent spellings of the same repository path.
            let repos: BTreeSet<String> = raw_repos
                .into_iter()
                .filter(|p| !p.trim().is_empty())
                .map(|p| normalize_path(Path::new(p.trim())).to_string_lossy().to_string())
                .collect();
            for repo in repos {
                if repo.trim().is_empty() || !Path::new(&repo).is_dir() {
                    continue;
                }
                let repo_p = PathBuf::from(&repo);
                let orphans: Vec<String> = list_parley_branches(&repo_p)
                    .into_iter()
                    .filter(|b| is_orphan_room_branch(b, &live_rooms))
                    .collect();
                if orphans.is_empty() {
                    continue;
                }
                if dry_run {
                    report.deleted_branches.extend(orphans);
                    continue;
                }
                let mut guards = Vec::new();
                for v in Vendor::ALL {
                    let lock = self.slot_resource_lock(&repo_p, v);
                    guards.push(lock.lock_owned().await);
                }
                let cfg_c = cfg.clone();
                let (deleted, warns) = tokio::task::spawn_blocking(move || {
                    delete_branches_detaching_slots(&cfg_c, &repo_p, &orphans)
                })
                .await
                .unwrap_or_default();
                drop(guards);
                report.deleted_branches.extend(deleted);
                report.warnings.extend(warns);
            }
        }

        if req.prune_orphan_sessions {
            if let Some(agy_home) = resolve_agy_cli_home() {
                let referenced = self.inner.storage.list_all_active_session_ids()?;
                let (cleaned, warns) = tokio::task::spawn_blocking(move || {
                    gc_orphan_agy_brain_dirs(&agy_home, &referenced, dry_run)
                })
                .await
                .unwrap_or_default();
                report.cleaned_orphan_dirs.extend(cleaned);
                report.warnings.extend(warns);
            }
        }

        self.inner
            .events
            .emit("storage.gc", json!({ "report": report }), "");
        Ok(report)
    }
}

/// Remove orphan Direct-mode `data/rooms/<room_id>/snapshots/msg_<id>` directories that are no
/// longer referenced by any active or un-reverted message (skipping symlinks/junctions and recent
/// directories created within the last 10 minutes to avoid racing newly started turns).
fn gc_orphan_direct_snapshots(
    rooms_data_dir: &Path,
    referenced: &HashSet<(String, i64)>,
    dry_run: bool,
) -> usize {
    let Ok(room_entries) = std::fs::read_dir(rooms_data_dir) else {
        return 0;
    };
    let min_age = Duration::from_secs(600);
    let mut removed = 0usize;
    for room_entry in room_entries.flatten() {
        let room_dir = room_entry.path();
        let Ok(rm_meta) = std::fs::symlink_metadata(&room_dir) else {
            continue;
        };
        if !rm_meta.is_dir() || is_link_like(&rm_meta) {
            continue;
        }
        let Some(room_id) = room_dir.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let snaps_dir = room_dir.join("snapshots");
        let Ok(snaps_meta) = std::fs::symlink_metadata(&snaps_dir) else {
            continue;
        };
        if !snaps_meta.is_dir() || is_link_like(&snaps_meta) {
            continue;
        }
        let Ok(snap_entries) = std::fs::read_dir(&snaps_dir) else {
            continue;
        };
        for snap_entry in snap_entries.flatten() {
            let snap_path = snap_entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&snap_path) else {
                continue;
            };
            if !meta.is_dir() || is_link_like(&meta) {
                continue;
            }
            let Some(name) = snap_path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(msg_id) = name.strip_prefix("msg_").and_then(|s| s.parse::<i64>().ok()) else {
                continue;
            };
            if referenced.contains(&(room_id.to_string(), msg_id))
                || is_live_batch_snapshot(&snap_path)
            {
                continue;
            }
            if !file_older_than(&meta, min_age) {
                continue;
            }
            if dry_run || std::fs::remove_dir_all(&snap_path).is_ok() {
                removed += 1;
            }
        }
        if !dry_run {
            let _ = std::fs::remove_dir(&snaps_dir);
        }
    }
    removed
}

/// `parley/rm_<id>-<vendor>` whose room id no longer exists.
fn is_orphan_room_branch(branch: &str, live_rooms: &HashSet<String>) -> bool {
    let Some(rest) = branch.strip_prefix("parley/") else {
        return false;
    };
    if !rest.starts_with("rm_") {
        return false;
    }
    let Some((room_id, vendor)) = rest.rsplit_once('-') else {
        return false;
    };
    use std::str::FromStr;
    Vendor::from_str(vendor).is_ok() && !room_id.is_empty() && !live_rooms.contains(room_id)
}

fn file_older_than(meta: &std::fs::Metadata, age: Duration) -> bool {
    match (meta.modified().ok(), std::time::SystemTime::now().checked_sub(age)) {
        (Some(mtime), Some(limit)) => mtime < limit,
        _ => false,
    }
}

/// Count expired spill files in `dir` with the same rules as `prune_spill_dir` (dry-run).
fn count_expired_spills(dir: &Path, ttl_days: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let md_age = Duration::from_secs(ttl_days.saturating_mul(86_400));
    let tmp_age = Duration::from_secs(60);
    let mut n = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("transcript_") {
            continue;
        }
        let expired = if name.ends_with(".md") {
            ttl_days == 0 || file_older_than(&meta, md_age)
        } else if name.ends_with(".tmp") {
            ttl_days == 0 || file_older_than(&meta, tmp_age)
        } else {
            false
        };
        if expired {
            n += 1;
        }
    }
    n
}

/// `true` for symlinks AND Windows reparse points (NTFS directory junctions / mount points),
/// which `FileType::is_symlink()` does not report.
fn is_link_like(meta: &std::fs::Metadata) -> bool {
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

/// Recursively prune expired spill transcripts under `dir` (per-room subfolders included),
/// never following symlinks; removes room spill folders left empty.
fn gc_spill_tree(dir: &Path, ttl_days: u64, dry_run: bool, depth: usize) -> usize {
    if depth > 4 {
        return 0;
    }
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return 0;
    };
    if !meta.is_dir() || is_link_like(&meta) {
        return 0;
    }
    let mut n = if dry_run {
        count_expired_spills(dir, ttl_days)
    } else {
        prune_spill_dir(dir, ttl_days)
    };
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(m) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if m.is_dir() && !is_link_like(&m) {
                n += gc_spill_tree(&p, ttl_days, dry_run, depth + 1);
                if !dry_run && depth == 0 {
                    let _ = std::fs::remove_dir(&p);
                }
            }
        }
    }
    n
}

/// Legacy per-turn prompt dumps (`turn_*_prompt.md`) older than the spill TTL.
fn gc_legacy_prompt_files(dir: &Path, ttl_days: u64, dry_run: bool, depth: usize) -> usize {
    if depth > 4 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let age = Duration::from_secs(ttl_days.max(1).saturating_mul(86_400));
    let mut n = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if is_link_like(&meta) {
            continue;
        }
        if meta.is_dir() {
            n += gc_legacy_prompt_files(&p, ttl_days, dry_run, depth + 1);
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if name.starts_with("turn_") && name.ends_with("_prompt.md") && file_older_than(&meta, age) {
            if dry_run || std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
    }
    n
}

fn is_uuid_like(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Remove `brain/<uuid>` leftovers only when: the name is a UUID, no Parley room member or job
/// references it, Antigravity CLI no longer has a `conversations/<uuid>.db`/`.meta` for it, it is
/// not a symlink/junction, and it has not been modified within the last 10 minutes.
fn gc_orphan_agy_brain_dirs(
    agy_home: &Path,
    referenced: &HashSet<String>,
    dry_run: bool,
) -> (Vec<String>, Vec<String>) {
    let mut cleaned = Vec::new();
    let mut warnings = Vec::new();
    let brain = agy_home.join("brain");
    let Ok(entries) = std::fs::read_dir(&brain) else {
        return (cleaned, warnings);
    };
    let convs = agy_home.join("conversations");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !is_uuid_like(&name) || referenced.contains(&name) {
            continue;
        }
        if convs.join(format!("{name}.db")).exists() || convs.join(format!("{name}.meta")).exists() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() || is_link_like(&meta) {
            continue;
        }
        if !file_older_than(&meta, Duration::from_secs(600)) {
            continue;
        }
        if dry_run {
            cleaned.push(format!("brain/{name}"));
            continue;
        }
        let (removed, errors) = cleanup_agy_leftover_files(agy_home, &name);
        if !removed.is_empty() {
            cleaned.push(format!("brain/{name}"));
        }
        warnings.extend(errors);
    }
    (cleaned, warnings)
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        return s.to_string();
    }
    s.chars().skip(total - max_chars).collect()
}
