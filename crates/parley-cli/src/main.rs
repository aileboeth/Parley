//! Native `parley` CLI (`parley.exe`).
//!
//! Connects to the running `parley-desktop` main workbench over Windows Named Pipe IPC
//! (zero port contention, immune to HTTP_PROXY), or runs in-process with `--standalone`.

use std::future::Future;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::str::FromStr;
use std::time::Instant;

use clap::{Parser, Subcommand};
use serde_json::{json, Value};

use parley_core::{
    default_parley_home, normalize_path, updater, ArbiterApiProvider, ArbiterMode,
    ArbiterTestRequest, CompactMemberResult, ConsultRequest, CreateRoomRequest, DelegateRequest,
    DeleteMessageScope, DeleteRoomMessageRequest, ForkRoomRequest, GlobalSettingsUpdate, JobFilter,
    JobKind, JobRecord, MergeRequest, ModelCatalogSnapshot, ParleyConfig, ParleyEngine,
    ParleyError, ReadRoomFileRequest, ReviewRequest, RoomCollabMode, RoomDetail, RoomEditMode,
    RoomFilePreview, RoomGcReport, RoomGcRequest, RoomMemberRecord, RoomMergeRequest, RoomRecord,
    RoomSearchRequest, RoomSearchResult, RoomWaitRequest, RoomWorkspaceHealth,
    SendRoomMessageRequest, SlotRecoveryResult, UnblockAction, UpdateRoomMemberRequest,
    UpdateRoomRequest, Vendor, WaitMode, WaitRequest,
};
use parley_ipc::{normalize_pipe_name, pipe_name_for_home, IpcClient};

#[derive(Parser, Debug)]
#[command(
    name = "parley-cli",
    version,
    about = "Parley native multi-agent coding workbench CLI"
)]
struct Cli {
    /// Override Parley data home (default: PARLEY_HOME or %LOCALAPPDATA%\Parley)
    #[arg(long, global = true)]
    parley_home: Option<PathBuf>,

    /// Explicit Windows Named Pipe name (overrides PARLEY_HOME-derived pipe)
    #[arg(long, global = true)]
    pipe: Option<String>,

    /// Run directly in-process using parley-core when the desktop app is not running
    #[arg(long, global = true)]
    standalone: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Check desktop workbench / engine health
    Health,

    /// Inspect Claude Code, Codex CLI, Antigravity binaries, auth, and proxy config
    Doctor,

    /// Show local Claude/Codex/Antigravity quota and Parley token/cache telemetry
    Usage {
        #[arg(long)]
        refresh: bool,
    },

    /// Inspect or update global Parley settings (including Claude options and Smart Arbiter config)
    Settings {
        /// Set Claude execution mode (`interactive_pty` or `headless_print`)
        #[arg(long)]
        claude_execution_mode: Option<String>,
        /// Set Claude unattended auto-relay cap per chain (`0` = unlimited, `1..=20`)
        #[arg(long, value_parser = clap::value_parser!(u32).range(0..=20))]
        claude_auto_relay_max_rounds: Option<u32>,
        /// Set Claude auto-compact window in tokens (`0` = native auto; non-zero values are clamped to `100_000..=1_000_000`)
        #[arg(long)]
        claude_autocompact_tokens: Option<u64>,
        /// Set whether Claude inherits user MCP servers, skills & plugins
        #[arg(long)]
        claude_inherit_user_mcp_and_skills: Option<bool>,
        /// Set Smart Arbiter backend mode (`off`, `cli`, or `api`)
        #[arg(long)]
        arbiter_mode: Option<String>,
        /// Set Local CLI arbiter vendor (`claude`, `codex`, or `agy`)
        #[arg(long)]
        arbiter_cli_vendor: Option<String>,
        /// Set Local CLI arbiter model ID
        #[arg(long)]
        arbiter_cli_model: Option<String>,
        /// Set Local CLI arbiter reasoning effort
        #[arg(long)]
        arbiter_cli_effort: Option<String>,
        /// Set External API arbiter provider (`openai_compat`, `gemini`, or `anthropic`)
        #[arg(long)]
        arbiter_api_provider: Option<String>,
        /// Set External API arbiter base URL
        #[arg(long)]
        arbiter_api_base_url: Option<String>,
        /// Set External API arbiter model ID
        #[arg(long)]
        arbiter_api_model: Option<String>,
        /// Save External API arbiter key via Windows DPAPI (pass "" to clear)
        #[arg(long)]
        arbiter_api_key: Option<String>,
        /// Set Smart Arbiter decision timeout in seconds (`3..=60`)
        #[arg(long, value_parser = clap::value_parser!(u64).range(3..=60))]
        arbiter_timeout_sec: Option<u64>,
        /// Test the configured Smart Arbiter connection (`arbiter.test`)
        #[arg(long)]
        arbiter_test: bool,
    },

    /// List or refresh detected models & reasoning-effort capabilities across Claude, Codex, and Antigravity
    Models {
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        vendor: Option<String>,
        #[arg(long)]
        json: bool,
    },

    /// List or register git repositories
    Repos {
        #[arg(long, conflicts_with_all = ["trust_status", "trust", "clear_local"])]
        add: Option<PathBuf>,
        #[arg(long, default_value = "")]
        name: String,
        /// Show whether this repository's .parley.toml commands may run
        #[arg(long, conflicts_with_all = ["add", "trust", "clear_local"])]
        trust_status: Option<PathBuf>,
        /// Trust the commands in this repository's .parley.toml as they are now
        #[arg(long, conflicts_with_all = ["add", "trust_status", "clear_local"])]
        trust: Option<PathBuf>,
        /// Optional SHA-256 fingerprint from `--trust-status` to guard against TOCTOU edits
        #[arg(long, requires = "trust", conflicts_with_all = ["add", "trust_status", "clear_local"])]
        fingerprint: Option<String>,
        /// Remove the off-repo local configuration override for this repository
        #[arg(long, conflicts_with_all = ["add", "trust_status", "trust", "fingerprint"])]
        clear_local: Option<PathBuf>,
    },

    /// Delegate a coding task (or follow up in the same native session with --job)
    Delegate {
        vendor: String,
        /// Task text or '-' to read from stdin
        prompt: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        verbatim_file: Option<PathBuf>,
        #[arg(long)]
        job: Option<String>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long)]
        base: Option<String>,
        #[arg(long = "allow")]
        allow: Vec<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },

    /// Parallel read-only blind consultation across vendors (e.g. codex,agy)
    Consult {
        vendors: String,
        /// Question text or '-' to read from stdin
        prompt: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        verbatim_file: Option<PathBuf>,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long, default_value = "")]
        files: String,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },

    /// Cross-vendor read-only review of a delegate job
    Review {
        job_id: String,
        reviewer: String,
        #[arg(long, default_value = "")]
        instructions: String,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },

    /// Non-blocking status check for jobs
    Status {
        job_ids: Vec<String>,
        #[arg(long)]
        group: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },

    /// Blocking wait until jobs settle (ideal for background auto-wakeup)
    Wait {
        #[arg(long, conflicts_with = "any")]
        all: bool,
        #[arg(long, conflicts_with = "all")]
        any: bool,
        #[arg(required = true)]
        job_ids: Vec<String>,
        #[arg(long, default_value_t = 0.0)]
        timeout: f64,
        #[arg(long)]
        json: bool,
    },

    /// Tail live JSONL log of a job
    Log {
        job_id: String,
        #[arg(long, default_value_t = 80)]
        tail: usize,
    },

    /// Show diff of a job branch against base
    Diff {
        job_id: String,
        #[arg(long)]
        json: bool,
    },

    /// Preview or merge a completed delegate branch into clean main repo
    Merge {
        job_id: String,
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        ff: bool,
        #[arg(long)]
        cleanup: bool,
        #[arg(long)]
        delete_branch: bool,
    },

    /// Clean up native vendor session for a finished job
    Cleanup { job_id: String },

    /// Cancel a queued or running job and kill its process tree
    Cancel { job_id: String },

    /// Resolve a safety-blocked job (discard or apply_patch)
    Unblock { job_id: String, action: String },

    /// Garbage-collect old events, expired spills, orphan room branches, and orphan sessions
    Gc {
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_events: bool,
        #[arg(long)]
        no_spills: bool,
        #[arg(long)]
        no_branches: bool,
        #[arg(long)]
        no_sessions: bool,
        #[arg(long)]
        json: bool,
    },

    /// Check GitHub Releases for a newer Parley version (and optionally download + verify SHA-256)
    Update {
        /// Bypass short-term update cache and query GitHub Releases immediately
        #[arg(long)]
        force: bool,
        /// Download the matching Windows release asset and verify it against SHA256SUMS.txt
        #[arg(long)]
        download: bool,
        #[arg(long)]
        json: bool,
    },

    /// Multi-AI group chat room operations
    Room {
        #[command(subcommand)]
        action: RoomCommands,
    },
}

#[derive(Subcommand, Debug)]
enum RoomCommands {
    /// List group chat rooms
    List {
        #[arg(long)]
        archived: bool,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Create a new group chat room (optionally bound to a git repository)
    Create {
        #[arg(long, default_value = "")]
        title: String,
        #[arg(long)]
        repo: Option<PathBuf>,
        #[arg(long, default_value = "isolated")]
        mode: String,
        #[arg(long)]
        auto_chat: bool,
        #[arg(long, default_value_t = 3)]
        max_rounds: u8,
        #[arg(long, default_value = "")]
        members: String,
        /// Optional room-specific system instructions appended to the L1 protocol
        #[arg(long)]
        system_prompt: Option<String>,
        /// Collaboration mode (`auto`, `discuss`, `parallel_dev`, `sequential_dev`)
        #[arg(long)]
        collab_mode: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Update room metadata, repository binding, edit mode, auto-chat, archive state, or system prompt
    Update {
        room_id: String,
        #[arg(long)]
        title: Option<String>,
        /// Bind to a local git repo path, or pass "" to detach into pure discussion
        #[arg(long)]
        repo: Option<String>,
        /// isolated | direct
        #[arg(long)]
        edit_mode: Option<String>,
        /// auto | discuss | parallel_dev | sequential_dev
        #[arg(long)]
        collab_mode: Option<String>,
        #[arg(long)]
        auto_chat: Option<bool>,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=6))]
        auto_chat_max_rounds: Option<u8>,
        #[arg(long)]
        write_lock_sticky: Option<bool>,
        #[arg(long)]
        archived: Option<bool>,
        /// Set room custom system prompt (pass "" to clear)
        #[arg(long)]
        system_prompt: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Update a room member's enabled flag, model override, or reasoning effort
    Member {
        room_id: String,
        vendor: String,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Compact or roll over a single room member's native CLI session
    Compact {
        room_id: String,
        vendor: String,
        #[arg(long)]
        force_rollover: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show room info, members, and recent messages
    Show {
        room_id: String,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Send a message to a room (no @ mentions = all enabled members in parallel)
    Send {
        room_id: String,
        /// Message text or '-' to read from stdin
        prompt: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        write: bool,
        #[arg(long, default_value = "")]
        targets: String,
        /// Focus file paths (repeatable and/or comma-separated)
        #[arg(long = "files", value_delimiter = ',')]
        files: Vec<String>,
        /// Local image file paths to attach (repeatable, e.g. `-i a.png -i b.jpg`)
        #[arg(short = 'i', long = "image")]
        images: Vec<PathBuf>,
        /// Reply to an existing message ID
        #[arg(long)]
        reply_to: Option<i64>,
        /// Override collaboration mode for this turn (`auto`, `discuss`, `parallel_dev`, `sequential_dev`)
        #[arg(long)]
        collab_mode: Option<String>,
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Block until all active turns and auto-chat rounds in a room settle
    Wait {
        room_id: String,
        #[arg(long, default_value_t = 0.0)]
        timeout: f64,
        #[arg(long)]
        json: bool,
    },
    /// Stop running replies in a room (all members, or one --vendor / --msg-id)
    Stop {
        room_id: String,
        #[arg(long)]
        vendor: Option<String>,
        #[arg(long)]
        msg_id: Option<i64>,
    },
    /// Delete a single room message (or a user turn and its descendant replies with --turn)
    #[command(name = "delete-msg")]
    DeleteMsg {
        room_id: String,
        msg_id: i64,
        /// Delete the user message and all descendant replies chaining to it
        #[arg(long)]
        turn: bool,
        /// Allow deleting messages that carry unsettled code cards or blocked patches
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show diff for a room message code-change or safety-blocked card
    Diff {
        room_id: String,
        msg_id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Preview or merge an isolated-branch change card into the main repo
    Merge {
        room_id: String,
        msg_id: i64,
        #[arg(long)]
        preview: bool,
        #[arg(long)]
        ff: bool,
        #[arg(long)]
        keep_branch: bool,
    },
    /// Discard an isolated-branch change card (and the member's later turns stacked on it)
    Discard { room_id: String, msg_id: i64 },
    /// Revert a direct-edit change card back to its pre-turn snapshot
    Revert {
        room_id: String,
        msg_id: i64,
        /// Overwrite files even if modified after the turn finished
        #[arg(long)]
        force: bool,
    },
    /// Retry a failed, cancelled, or finished AI reply without duplicating the user message
    Retry {
        room_id: String,
        msg_id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Soft-clear native context (/clear) with a visible timeline divider
    Clear {
        room_id: String,
        #[arg(long)]
        vendor: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Fork a room into a new topic room carrying a budgeted context summary
    Fork {
        source_room_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        up_to_msg_id: Option<i64>,
        #[arg(long)]
        no_summary: bool,
        #[arg(long)]
        edit_mode: Option<String>,
        #[arg(long, default_value = "")]
        members: String,
        #[arg(long)]
        json: bool,
    },
    /// Full-text search across room messages (SQLite FTS5 trigram + short-token fallback)
    Search {
        query: String,
        #[arg(long)]
        room_id: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Read-only jailed preview of a file inside a room's workspace/repository
    File {
        room_id: String,
        rel_path: String,
        #[arg(long)]
        start_line: Option<usize>,
        #[arg(long)]
        end_line: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Resolve a safety-blocked room message card (discard or apply_patch)
    Unblock {
        room_id: String,
        msg_id: i64,
        action: String,
    },
    /// Clean up and reset native CLI sessions for a room
    Reset {
        room_id: String,
        #[arg(long)]
        vendor: Option<String>,
    },
    /// Delete a room and clean up all its native CLI sessions
    Delete { room_id: String },
    /// Inspect room repository and isolated worktree slot health
    Health {
        room_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Recover a broken or quarantined vendor worktree slot
    RecoverSlot {
        room_id: String,
        vendor: String,
        /// Skip exporting dirty/untracked changes to a backup patch before resetting
        #[arg(long)]
        no_patch: bool,
        #[arg(long)]
        json: bool,
    },
    /// Abort a paused Git operation (merge/rebase/cherry-pick/revert) in the room's bound repo
    AbortGitOp {
        room_id: String,
        #[arg(long)]
        json: bool,
    },
}

enum Backend {
    Ipc(IpcClient),
    Standalone(ParleyEngine),
}

impl Backend {
    fn call<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + 'a>> {
        Box::pin(async move {
            match self {
                Backend::Ipc(client) => client.call(method, params).await.map_err(|e| {
                    format!(
                        "{e}\nHint: Launch Parley.exe first, or pass --standalone for direct in-process execution."
                    )
                }),
                Backend::Standalone(engine) => dispatch_standalone(engine, method, params).await,
            }
        })
    }

    fn standalone_engine(&self) -> Option<&ParleyEngine> {
        match self {
            Backend::Standalone(engine) => Some(engine),
            Backend::Ipc(_) => None,
        }
    }

    /// Print a submit result. Over IPC the desktop runs the jobs, so the CLI can exit at once.
    /// With `--standalone` the jobs run inside this process: exiting would kill them, so block
    /// until they settle (Ctrl+C cancels them) and print the outcome.
    fn finish_submit<'a>(
        &'a self,
        submitted: Value,
        job_ids: Vec<String>,
        as_json: bool,
        print_brief: impl FnOnce(&Value) + 'a,
    ) -> Pin<Box<dyn Future<Output = Result<i32, String>> + 'a>> {
        Box::pin(async move {
            let Some(engine) = self.standalone_engine() else {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&submitted).unwrap());
                } else {
                    print_brief(&submitted);
                }
                return Ok(0);
            };
            if !as_json {
                print_brief(&submitted);
                eprintln!(
                    "[parley] --standalone: the job runs inside this process; waiting for it to finish (Ctrl+C cancels)..."
                );
            }

            let wait_all = async {
                loop {
                    let res = engine
                        .wait_for_jobs(WaitRequest {
                            job_ids: job_ids.clone(),
                            mode: WaitMode::All,
                            timeout_sec: 25.0,
                        })
                        .await
                        .map_err(|e| e.to_string())?;
                    if res.done {
                        return Ok::<Vec<JobRecord>, String>(res.jobs);
                    }
                }
            };

            tokio::select! {
                settled = wait_all => {
                    let jobs = settled?;
                    if as_json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({ "submitted": submitted, "jobs": jobs })).unwrap()
                        );
                    } else {
                        for j in &jobs {
                            println!("{}\n", format_job_brief(j, true));
                        }
                    }
                    engine.shutdown().await;
                    let failed = jobs.iter().any(|j| j.status == parley_core::JobStatus::Failed);
                    Ok(if failed { 1 } else { 0 })
                }
                _ = tokio::signal::ctrl_c() => {
                    for id in &job_ids {
                        let _ = engine.cancel_job(id).await;
                    }
                    // Give the cancelled turns time to kill their process trees and record status.
                    let _ = engine
                        .wait_for_jobs(WaitRequest {
                            job_ids: job_ids.clone(),
                            mode: WaitMode::All,
                            timeout_sec: 10.0,
                        })
                        .await;
                    engine.shutdown().await;
                    eprintln!("[parley] cancelled");
                    Ok(130)
                }
            }
        })
    }
}

fn dispatch_standalone<'a>(
    engine: &'a ParleyEngine,
    method: &'a str,
    params: Value,
) -> Pin<Box<dyn Future<Output = Result<Value, String>> + 'a>> {
    let map_err = |e: parley_core::ParleyError| e.to_string();
    let json_err = |e: serde_json::Error| e.to_string();
    match method {
        "health" => {
            let res = engine
                .health()
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "doctor" => {
            let res = engine
                .doctor()
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "usage" => {
            let refresh = params.get("refresh").and_then(Value::as_bool).unwrap_or(false);
            let res = engine
                .usage(refresh, None)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "settings.get" | "config.get" => {
            let res = serde_json::to_value(engine.settings()).map_err(json_err);
            Box::pin(std::future::ready(res))
        }
        "settings.update" | "config.update" => {
            let res = serde_json::from_value::<GlobalSettingsUpdate>(params)
                .map_err(json_err)
                .and_then(|req| engine.update_settings(req).map_err(map_err))
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "arbiter.test" => Box::pin(async move {
            let req = if params.is_null() || params.as_object().is_some_and(|m| m.is_empty()) {
                None
            } else {
                Some(serde_json::from_value::<ArbiterTestRequest>(params).map_err(json_err)?)
            };
            let res = engine.test_arbiter_connection(req).await;
            serde_json::to_value(res).map_err(json_err)
        }),
        "models.list" => {
            let res = serde_json::to_value(engine.model_catalog()).map_err(json_err);
            Box::pin(std::future::ready(res))
        }
        "models.refresh" => Box::pin(async move {
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s).map_err(map_err)?),
                _ => None,
            };
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let snap = engine.refresh_model_catalog(vendor, force).await;
            serde_json::to_value(snap).map_err(json_err)
        }),
        "repos.list" => {
            let res = engine
                .list_repos()
                .map_err(map_err)
                .map(|r| json!({ "repos": r }));
            Box::pin(std::future::ready(res))
        }
        "repos.register" => {
            let path = params.get("path").and_then(Value::as_str).unwrap_or("");
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let res = engine
                .register_repo(path, name)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "repos.trust_status" => {
            let path = params.get("path").and_then(Value::as_str).unwrap_or("");
            let res = if path.trim().is_empty() {
                Err("Missing required string `path`".to_string())
            } else {
                engine
                    .repo_config_trust(path)
                    .map_err(map_err)
                    .and_then(|v| serde_json::to_value(v).map_err(json_err))
            };
            Box::pin(std::future::ready(res))
        }
        "repos.trust" => {
            let path = params.get("path").and_then(Value::as_str).unwrap_or("");
            let fp_res: Result<Option<&str>, String> = match params.get("fingerprint") {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.as_str())),
                Some(_) => Err("`fingerprint` must be a string".to_string()),
            };
            let res = if path.trim().is_empty() {
                Err("Missing required string `path`".to_string())
            } else {
                fp_res.and_then(|fingerprint| {
                    engine
                        .trust_repo_config(path, fingerprint)
                        .map_err(map_err)
                        .and_then(|v| serde_json::to_value(v).map_err(json_err))
                })
            };
            Box::pin(std::future::ready(res))
        }
        "repos.config.clear_local" => {
            let path = params
                .get("path")
                .or_else(|| params.get("repo_path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let res = if path.trim().is_empty() {
                Err("Missing required string `path`".to_string())
            } else {
                engine
                    .clear_repo_local_config(Path::new(path))
                    .map_err(map_err)
                    .map(|cleared| json!({ "path": path, "cleared": cleared }))
            };
            Box::pin(std::future::ready(res))
        }
        "delegate" => Box::pin(async move {
            let req: DelegateRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.submit_delegate(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "consult" => Box::pin(async move {
            let req: ConsultRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.submit_consult(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "review" => Box::pin(async move {
            let req: ReviewRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.submit_review(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "wait" => Box::pin(async move {
            let req: WaitRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.wait_for_jobs(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "jobs.list" => {
            let res = serde_json::from_value::<JobFilter>(params)
                .map_err(json_err)
                .and_then(|filter| engine.list_jobs(&filter).map_err(map_err))
                .map(|jobs| json!({ "jobs": jobs }));
            Box::pin(std::future::ready(res))
        }
        "jobs.get" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let res = engine
                .get_job_detail(jid, 60)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "jobs.log" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let tail = params.get("tail").and_then(Value::as_u64).unwrap_or(80) as usize;
            let res = engine
                .get_job_log(jid, tail, None)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "jobs.diff" => {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let fmt = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("structured");
            let res = if fmt == "raw" {
                engine
                    .get_job_raw_diff(jid)
                    .map_err(map_err)
                    .map(|diff| json!({ "format": "raw", "diff": diff }))
            } else {
                engine
                    .get_job_structured_diff(jid)
                    .map_err(map_err)
                    .and_then(|v| serde_json::to_value(v).map_err(json_err))
            };
            Box::pin(std::future::ready(res))
        }
        "jobs.merge_preview" => Box::pin(async move {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.preview_merge(jid).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "jobs.merge" => Box::pin(async move {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let req = MergeRequest {
                no_ff: params.get("no_ff").and_then(Value::as_bool).unwrap_or(true),
                cleanup_session: params
                    .get("cleanup_session")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                delete_branch: params
                    .get("delete_branch")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            serde_json::to_value(engine.merge_job(jid, req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "jobs.cleanup" => Box::pin(async move {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.cleanup_job_session(jid).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "jobs.cancel" => Box::pin(async move {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let ok = engine.cancel_job(jid).await.map_err(map_err)?;
            Ok(json!({ "job_id": jid, "cancel_requested": ok }))
        }),
        "jobs.unblock" => Box::pin(async move {
            let jid = params.get("job_id").and_then(Value::as_str).unwrap_or("");
            let act_str = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("discard");
            let act = UnblockAction::from_str(act_str).map_err(map_err)?;
            serde_json::to_value(engine.unblock_job(jid, act).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "system.gc" | "storage.gc" => Box::pin(async move {
            let req: RoomGcRequest = if params.is_null() {
                RoomGcRequest::default()
            } else {
                serde_json::from_value(params).map_err(json_err)?
            };
            serde_json::to_value(engine.gc_storage(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "system.update.check" => Box::pin(async move {
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let eng = engine.clone();
            let res = tokio::task::spawn_blocking(move || eng.check_for_updates(force))
                .await
                .map_err(|e| e.to_string())?
                .map_err(map_err)?;
            serde_json::to_value(res).map_err(json_err)
        }),
        "system.update.download" => Box::pin(async move {
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let eng = engine.clone();
            tokio::task::spawn_blocking(move || {
                let check = eng.check_for_updates(force).map_err(map_err)?;
                if !check.update_available {
                    return Ok(json!({ "check": check, "staged": Value::Null }));
                }
                let staged = eng.download_update(&check).map_err(map_err)?;
                Ok(json!({ "check": check, "staged": staged }))
            })
            .await
            .map_err(|e| e.to_string())?
        }),
        "rooms.create" => {
            let res = serde_json::from_value::<CreateRoomRequest>(params)
                .map_err(json_err)
                .and_then(|req| engine.create_room(req).map_err(map_err))
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.list" => {
            let include_archived = params
                .get("include_archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let repo_path = params.get("repo_path").and_then(Value::as_str);
            let res = engine
                .list_rooms(include_archived, repo_path)
                .map_err(map_err)
                .map(|rooms| json!({ "rooms": rooms }));
            Box::pin(std::future::ready(res))
        }
        "rooms.get" | "rooms.detail" => {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let before = params.get("before_msg_id").and_then(Value::as_i64);
            let res = engine
                .get_room_detail(rid, limit, before)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.messages.around" => {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let target_msg_id = params
                .get("target_msg_id")
                .or_else(|| params.get("msg_id"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let before = params.get("before").and_then(Value::as_u64).unwrap_or(40) as usize;
            let after = params.get("after").and_then(Value::as_u64).unwrap_or(40) as usize;
            let res = engine
                .get_room_messages_around(rid, target_msg_id, before, after)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.messages.after" => {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let after_msg_id = params
                .get("after_msg_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let res = engine
                .get_room_messages_after(rid, after_msg_id, limit)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.update" => {
            let rid = params
                .get("room_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let res = serde_json::from_value::<UpdateRoomRequest>(params)
                .map_err(json_err)
                .and_then(|req| engine.update_room(&rid, req).map_err(map_err))
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.member.update" => {
            let rid = params
                .get("room_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let vendor_s = params.get("vendor").and_then(Value::as_str).unwrap_or("");
            let res = Vendor::from_str(vendor_s)
                .map_err(map_err)
                .and_then(|v| {
                    let req: UpdateRoomMemberRequest =
                        serde_json::from_value(params).map_err(json_err)?;
                    engine.update_room_member(&rid, v, req).map_err(map_err)
                })
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.send" => Box::pin(async move {
            let req: SendRoomMessageRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.send_room_message(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "rooms.stop" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            if let Some(msg_id) = params.get("msg_id").and_then(Value::as_i64) {
                let stopped = engine
                    .stop_room_message(rid, msg_id)
                    .await
                    .map_err(map_err)?;
                Ok(json!({
                    "room_id": rid,
                    "msg_id": msg_id,
                    "stopped": stopped,
                    "cancelled": if stopped { 1usize } else { 0usize },
                }))
            } else if let Some(vendor_s) = params
                .get("vendor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let vendor = Vendor::from_str(vendor_s).map_err(map_err)?;
                let cancelled = engine
                    .stop_room_member(rid, vendor)
                    .await
                    .map_err(map_err)?;
                Ok(json!({
                    "room_id": rid,
                    "vendor": vendor.as_str(),
                    "cancelled": cancelled,
                }))
            } else {
                let cancelled = engine.stop_room(rid).await.map_err(map_err)?;
                Ok(json!({ "room_id": rid, "cancelled": cancelled }))
            }
        }),
        "rooms.wait" => Box::pin(async move {
            let req: RoomWaitRequest = serde_json::from_value(params).map_err(json_err)?;
            serde_json::to_value(engine.wait_for_room(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "rooms.reset" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s).map_err(map_err)?),
                _ => None,
            };
            serde_json::to_value(
                engine
                    .reset_room_sessions(rid, vendor)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.compact" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let v = Vendor::from_str(params.get("vendor").and_then(Value::as_str).unwrap_or(""))
                .map_err(map_err)?;
            let force_rollover = params
                .get("force_rollover")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            serde_json::to_value(
                engine
                    .compact_room_member(rid, v, force_rollover)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.delete" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            serde_json::to_value(engine.delete_room(rid).await.map_err(map_err)?).map_err(json_err)
        }),
        "rooms.message.delete" => Box::pin(async move {
            let req = serde_json::from_value::<DeleteRoomMessageRequest>(params).map_err(json_err)?;
            serde_json::to_value(engine.delete_room_message(req).await.map_err(map_err)?)
                .map_err(json_err)
        }),
        "rooms.diff" => {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            let fmt = params
                .get("format")
                .and_then(Value::as_str)
                .unwrap_or("structured");
            let res = if fmt == "raw" {
                engine
                    .get_room_message_raw_diff(rid, msg_id)
                    .map_err(map_err)
                    .map(|diff| json!({ "format": "raw", "diff": diff }))
            } else {
                engine
                    .get_room_message_diff(rid, msg_id)
                    .map_err(map_err)
                    .and_then(|v| serde_json::to_value(v).map_err(json_err))
            };
            Box::pin(std::future::ready(res))
        }
        "rooms.merge_preview" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            serde_json::to_value(
                engine
                    .preview_room_merge(rid, msg_id)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.merge" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            let req = RoomMergeRequest {
                no_ff: params.get("no_ff").and_then(Value::as_bool).unwrap_or(true),
                delete_branch: params
                    .get("delete_branch")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            };
            serde_json::to_value(
                engine
                    .merge_room_message(rid, msg_id, req)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.unblock" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            let act_str = params
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("discard");
            let act = UnblockAction::from_str(act_str).map_err(map_err)?;
            serde_json::to_value(
                engine
                    .unblock_room_message(rid, msg_id, act)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.discard" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            serde_json::to_value(
                engine
                    .discard_room_message(rid, msg_id)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.revert" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            let force = params
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            serde_json::to_value(
                engine
                    .revert_room_message_with_options(rid, msg_id, force)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.retry" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let msg_id = params.get("msg_id").and_then(Value::as_i64).unwrap_or(0);
            serde_json::to_value(
                engine
                    .retry_room_message(rid, msg_id)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.clear" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let vendor = match params.get("vendor").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => Some(Vendor::from_str(s).map_err(map_err)?),
                _ => None,
            };
            serde_json::to_value(
                engine
                    .clear_room_context(rid, vendor)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.fork" => {
            let res = serde_json::from_value::<ForkRoomRequest>(params)
                .map_err(json_err)
                .and_then(|req| engine.fork_room(req).map_err(map_err))
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.search" => {
            let res = serde_json::from_value::<RoomSearchRequest>(params)
                .map_err(json_err)
                .and_then(|req| engine.search_room_messages(req).map_err(map_err))
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.file" => {
            let res = serde_json::from_value::<ReadRoomFileRequest>(params)
                .map_err(json_err)
                .and_then(|req| engine.read_room_file(req).map_err(map_err))
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.workspace_health" => {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let res = engine
                .get_room_workspace_health(rid)
                .map_err(map_err)
                .and_then(|v| serde_json::to_value(v).map_err(json_err));
            Box::pin(std::future::ready(res))
        }
        "rooms.recover_slot" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let v = Vendor::from_str(params.get("vendor").and_then(Value::as_str).unwrap_or(""))
                .map_err(map_err)?;
            let save_patch = params
                .get("save_patch")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            serde_json::to_value(
                engine
                    .recover_room_slot(rid, v, save_patch)
                    .await
                    .map_err(map_err)?,
            )
            .map_err(json_err)
        }),
        "rooms.abort_git_op" => Box::pin(async move {
            let rid = params.get("room_id").and_then(Value::as_str).unwrap_or("");
            let aborted_op = engine.abort_main_paused_git_op(rid).await.map_err(map_err)?;
            Ok(json!({ "room_id": rid, "aborted_op": aborted_op }))
        }),
        other => Box::pin(std::future::ready(Err(format!(
            "Unsupported standalone method: {other}"
        )))),
    }
}

fn read_prompt_text(
    inline_arg: Option<&str>,
    file_path: Option<&Path>,
    use_stdin: bool,
) -> Result<String, String> {
    if let Some(p) = file_path {
        let raw = std::fs::read_to_string(p)
            .map_err(|_| format!("Prompt file not found or unreadable: {}", p.display()))?;
        return Ok(raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim().to_string());
    }
    if use_stdin || inline_arg == Some("-") {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("Failed reading stdin: {e}"))?;
        let trimmed = buf.strip_prefix('\u{feff}').unwrap_or(&buf).trim().to_string();
        if trimmed.is_empty() {
            return Err("Empty prompt received from stdin.".to_string());
        }
        return Ok(trimmed);
    }
    if let Some(arg) = inline_arg {
        if !arg.trim().is_empty() {
            return Ok(arg.trim().to_string());
        }
    }
    if !std::io::stdin().is_terminal() {
        let mut buf = String::new();
        if std::io::stdin().read_to_string(&mut buf).is_ok() {
            let trimmed = buf.strip_prefix('\u{feff}').unwrap_or(&buf).trim().to_string();
            if !trimmed.is_empty() {
                return Ok(trimmed);
            }
        }
    }
    Err("Provide prompt text via `-` / `--stdin`, `--file <path>`, or positional argument.".to_string())
}

fn resolve_room_send_prompt_text(
    prompt: Option<&str>,
    file: Option<&Path>,
    stdin: bool,
    has_images: bool,
) -> Result<String, String> {
    if has_images {
        if let Some(p) = file {
            return read_prompt_text(None, Some(p), false);
        }
        if stdin || prompt == Some("-") {
            return read_prompt_text(prompt, None, stdin);
        }
        return Ok(prompt.unwrap_or("").trim().to_string());
    }
    read_prompt_text(prompt, file, stdin)
}

fn read_optional_file(path: Option<&Path>) -> Result<String, String> {
    let Some(p) = path else {
        return Ok(String::new());
    };
    let raw = std::fs::read_to_string(p)
        .map_err(|e| format!("Failed reading {}: {e}", p.display()))?;
    Ok(raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim().to_string())
}

fn format_job_brief(job: &JobRecord, verbose: bool) -> String {
    let mut header = format!(
        "[{}] kind={} vendor={} status={}",
        job.job_id, job.kind, job.vendor, job.status
    );
    if !job.branch_name.is_empty() {
        header.push_str(&format!(" branch={}", job.branch_name));
    }
    if job.turn_count > 0 {
        header.push_str(&format!(" turns={}", job.turn_count));
    }
    let mut lines = vec![header];

    if job.total_input_tokens > 0 || job.total_cache_read_tokens > 0 {
        lines.push(format!(
            "  tokens: in={} cache_read={} out={}",
            job.total_input_tokens, job.total_cache_read_tokens, job.total_output_tokens
        ));
    }
    if !job.blocked_reason.is_empty() {
        lines.push(format!("  BLOCKED: {}", job.blocked_reason));
        if !job.blocked_patch_path.is_empty() {
            lines.push(format!("  patch: {}", job.blocked_patch_path));
        }
    }
    if !job.error.is_empty() {
        lines.push(format!("  ERROR: {}", job.error));
    }
    for w in &job.warnings {
        lines.push(format!("  WARN: {w}"));
    }
    if let Some(code) = job.test_exit_code {
        lines.push(format!("  tests: exit_code={code}"));
    }
    if !job.diff_stat.is_empty() {
        lines.push(format!(
            "  diff_stat:\n    {}",
            job.diff_stat.replace('\n', "\n    ")
        ));
    }

    if job.kind == JobKind::Consult && verbose {
        lines.push("  --- VERBATIM OPINION ---".to_string());
        if let Some(st) = &job.structured {
            lines.push(serde_json::to_string_pretty(st).unwrap_or_default());
        } else if !job.raw_text.is_empty() {
            lines.push(job.raw_text.clone());
        }
    } else if job.kind == JobKind::Review && verbose {
        lines.push("  --- REVIEW ---".to_string());
        if let Some(st) = &job.structured {
            lines.push(serde_json::to_string_pretty(st).unwrap_or_default());
        } else if !job.raw_text.is_empty() {
            lines.push(job.raw_text.clone());
        }
    } else if !job.summary.is_empty() {
        lines.push(format!("  summary: {}", job.summary));
        if verbose {
            if let Some(qs) = job
                .structured
                .as_ref()
                .and_then(|s| s.get("questions"))
                .and_then(Value::as_array)
            {
                let items: Vec<&str> = qs.iter().filter_map(Value::as_str).collect();
                if !items.is_empty() {
                    lines.push(format!("  questions: {}", items.join("; ")));
                }
            }
            if !job.test_output.is_empty() && !matches!(job.test_exit_code, None | Some(0)) {
                let tail: String = job
                    .test_output
                    .chars()
                    .rev()
                    .take(1500)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                lines.push(format!("  test_output_tail:\n{tail}"));
            }
        }
    }

    lines.join("\n")
}

/// Normalize `-` appearing in any position for `delegate`, `consult`, and `room send` into
/// `--stdin` so PowerShell 5.1 piping (`"prompt" | parley delegate codex --repo . -`) always
/// parses cleanly without corrupting unrelated subcommands like `parley room search -`.
fn normalize_stdin_dash(raw: Vec<String>) -> Vec<String> {
    let mut subcmd = String::new();
    let mut subcmd_idx = 0usize;
    let mut i = 1;
    while i < raw.len() {
        let tok = raw[i].as_str();
        if matches!(tok, "--parley-home" | "--pipe") {
            i += 2;
            continue;
        }
        if tok.starts_with("--parley-home=")
            || tok.starts_with("--pipe=")
            || tok == "--standalone"
        {
            i += 1;
            continue;
        }
        subcmd = tok.to_string();
        subcmd_idx = i;
        break;
    }
    let accepts_stdin_dash = if subcmd == "delegate" || subcmd == "consult" {
        true
    } else if subcmd == "room" {
        let mut room_action = String::new();
        let mut j = subcmd_idx + 1;
        while j < raw.len() {
            let tok = raw[j].as_str();
            if matches!(tok, "--parley-home" | "--pipe") {
                j += 2;
                continue;
            }
            if tok.starts_with("--parley-home=")
                || tok.starts_with("--pipe=")
                || tok == "--standalone"
            {
                j += 1;
                continue;
            }
            room_action = tok.to_string();
            break;
        }
        room_action == "send"
    } else {
        false
    };
    if !accepts_stdin_dash {
        return raw;
    }

    let value_flags = [
        "--parley-home",
        "--pipe",
        "--file",
        "--verbatim-file",
        "--job",
        "--repo",
        "--base",
        "--allow",
        "--model",
        "--effort",
        "--timeout",
        "--files",
        "-i",
        "--image",
        "--targets",
        "--reply-to",
        "--collab-mode",
        "--title",
        "--mode",
        "--edit-mode",
        "--members",
        "--vendor",
        "--system-prompt",
        "--auto-chat-max-rounds",
        "--write-lock-sticky",
        "--archived",
        "--enabled",
    ];
    let mut out = Vec::with_capacity(raw.len());
    let mut skip_next = false;
    let mut after_double_dash = false;
    for tok in raw {
        if after_double_dash {
            out.push(tok);
            continue;
        }
        if skip_next {
            out.push(tok);
            skip_next = false;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            out.push(tok);
            continue;
        }
        if value_flags.contains(&tok.as_str()) {
            out.push(tok);
            skip_next = true;
            continue;
        }
        if tok == "-" {
            out.push("--stdin".to_string());
        } else {
            out.push(tok);
        }
    }
    out
}

fn main() {
    // Windows defaults the primary thread stack to 1 MiB, which unoptimized debug builds of
    // clap's derived subcommand builder can exceed (Linux/macOS default to 8 MiB).
    let code = std::thread::Builder::new()
        .name("parley-main".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(run_cli)
        .expect("failed to spawn parley main thread")
        .join()
        .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
    std::process::exit(code);
}

#[inline(never)]
fn run_cli() -> i32 {
    let args_vec = normalize_stdin_dash(std::env::args().collect());
    let cli = Cli::parse_from(args_vec);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| {
            eprintln!("[parley error] Failed to start async runtime: {e}");
            std::process::exit(1);
        });
    rt.block_on(Box::pin(async_main(cli)))
}

async fn async_main(cli: Cli) -> i32 {
    let parley_home = cli.parley_home.unwrap_or_else(default_parley_home);

    // `parley-cli update` works lock-free without requiring the desktop app or --standalone.
    if let Commands::Update {
        force: _,
        download,
        json: as_json,
    } = cli.command
    {
        return match run_update_cli(parley_home, download, as_json).await {
            Ok(code) => code,
            Err(msg) => {
                eprintln!("[parley error] {msg}");
                1
            }
        };
    }

    let backend = if cli.standalone {
        let cfg = ParleyConfig::new(parley_home);
        match ParleyEngine::open(cfg) {
            Ok(eng) => Backend::Standalone(eng),
            Err(ParleyError::AlreadyRunning(detail)) => {
                eprintln!(
                    "[parley error] {detail}.\nDrop --standalone to send this command to the running desktop app."
                );
                return 1;
            }
            Err(e) => {
                eprintln!("[parley error] Failed to initialize standalone engine: {e}");
                return 1;
            }
        }
    } else {
        let pipe = match cli.pipe {
            Some(p) => normalize_pipe_name(&p),
            None => pipe_name_for_home(&parley_home),
        };
        Backend::Ipc(IpcClient::new(pipe))
    };

    let code = match run(cli.command, &backend).await {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("[parley error] {msg}");
            1
        }
    };
    if let Some(eng) = backend.standalone_engine() {
        eng.shutdown().await;
    }
    code
}

fn run<'a>(
    cmd: Commands,
    backend: &'a Backend,
) -> Pin<Box<dyn Future<Output = Result<i32, String>> + 'a>> {
    Box::pin(async move {
        match cmd {
        Commands::Health => {
            let res = backend.call("health", Value::Null).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Doctor => {
            let res = backend.call("doctor", Value::Null).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Usage { refresh } => {
            let res = backend.call("usage", json!({ "refresh": refresh })).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Settings {
            claude_execution_mode,
            claude_auto_relay_max_rounds,
            claude_autocompact_tokens,
            claude_inherit_user_mcp_and_skills,
            arbiter_mode,
            arbiter_cli_vendor,
            arbiter_cli_model,
            arbiter_cli_effort,
            arbiter_api_provider,
            arbiter_api_base_url,
            arbiter_api_model,
            arbiter_api_key,
            arbiter_timeout_sec,
            arbiter_test,
        } => {
            let mut patch = serde_json::Map::new();
            if let Some(raw_mode) = claude_execution_mode {
                let parsed = parse_claude_execution_mode_arg(&raw_mode)?;
                patch.insert(
                    "claude_execution_mode".to_string(),
                    serde_json::to_value(parsed).map_err(|e| e.to_string())?,
                );
            }
            if let Some(rounds) = claude_auto_relay_max_rounds {
                patch.insert("claude_auto_relay_max_rounds".to_string(), json!(rounds));
            }
            if let Some(toks) = claude_autocompact_tokens {
                patch.insert("claude_autocompact_tokens".to_string(), json!(toks));
            }
            if let Some(inherit) = claude_inherit_user_mcp_and_skills {
                patch.insert(
                    "claude_inherit_user_mcp_and_skills".to_string(),
                    json!(inherit),
                );
            }
            let mut arb_patch = serde_json::Map::new();
            if let Some(raw) = arbiter_mode {
                let parsed = parse_arbiter_mode_arg(&raw)?;
                arb_patch.insert(
                    "mode".to_string(),
                    serde_json::to_value(parsed).map_err(|e| e.to_string())?,
                );
            }
            let mut cli_patch = serde_json::Map::new();
            if let Some(raw_v) = arbiter_cli_vendor {
                let parsed = Vendor::from_str(&raw_v).map_err(|e| e.to_string())?;
                cli_patch.insert("vendor".to_string(), json!(parsed.as_str()));
            }
            if let Some(m) = arbiter_cli_model {
                cli_patch.insert("model".to_string(), json!(m));
            }
            if let Some(e) = arbiter_cli_effort {
                cli_patch.insert("effort".to_string(), json!(e));
            }
            if !cli_patch.is_empty() {
                arb_patch.insert("cli".to_string(), Value::Object(cli_patch));
            }
            let mut api_patch = serde_json::Map::new();
            if let Some(raw_p) = arbiter_api_provider {
                let parsed = parse_arbiter_api_provider_arg(&raw_p)?;
                api_patch.insert(
                    "provider".to_string(),
                    serde_json::to_value(parsed).map_err(|e| e.to_string())?,
                );
            }
            if let Some(url) = arbiter_api_base_url {
                api_patch.insert("base_url".to_string(), json!(url));
            }
            if let Some(m) = arbiter_api_model {
                api_patch.insert("model".to_string(), json!(m));
            }
            if let Some(k) = arbiter_api_key {
                api_patch.insert("api_key".to_string(), json!(k));
            }
            if !api_patch.is_empty() {
                arb_patch.insert("api".to_string(), Value::Object(api_patch));
            }
            if let Some(sec) = arbiter_timeout_sec {
                arb_patch.insert("timeout_sec".to_string(), json!(sec));
            }
            if !arb_patch.is_empty() {
                patch.insert("arbiter".to_string(), Value::Object(arb_patch));
            }

            if !patch.is_empty() {
                let res = backend.call("settings.update", Value::Object(patch)).await?;
                if !arbiter_test {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                    return Ok(0);
                }
            }
            if arbiter_test {
                let test_res = backend.call("arbiter.test", Value::Null).await?;
                println!("{}", serde_json::to_string_pretty(&test_res).unwrap());
                let ok = test_res.get("ok").and_then(Value::as_bool).unwrap_or(false);
                return Ok(if ok { 0 } else { 1 });
            }
            let res = backend.call("settings.get", Value::Null).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Models {
            refresh,
            vendor,
            json: as_json,
        } => {
            let parsed_vendor = match vendor {
                Some(ref s) if !s.trim().is_empty() => {
                    Some(Vendor::from_str(s).map_err(|e| e.to_string())?)
                }
                _ => None,
            };
            let res = if refresh {
                backend
                    .call(
                        "models.refresh",
                        json!({
                            "vendor": parsed_vendor.map(|v| v.as_str()),
                            "force": true,
                        }),
                    )
                    .await?
            } else {
                backend.call("models.list", Value::Null).await?
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let snap: ModelCatalogSnapshot =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                for v in Vendor::ALL {
                    if parsed_vendor.is_some_and(|pv| pv != v) {
                        continue;
                    }
                    let Some(cat) = snap.vendors.get(v.as_str()) else {
                        continue;
                    };
                    println!(
                        "[{}] source={:?} default_model={:?} default_effort={:?} ({} models)",
                        v.as_str(),
                        cat.source,
                        cat.default_model,
                        cat.default_effort,
                        cat.models.len()
                    );
                    for m in &cat.models {
                        let star = if m.is_default { "*" } else { " " };
                        let effs = if m.efforts.is_empty() {
                            "-".to_string()
                        } else {
                            m.efforts.join(",")
                        };
                        println!("  {star} {:<28} ({}) efforts=[{effs}]", m.id, m.label);
                    }
                }
            }
            Ok(0)
        }
        Commands::Repos {
            add,
            name,
            trust_status,
            trust,
            fingerprint,
            clear_local,
        } => {
            let require_non_empty_path = |p: &Path, flag: &str| -> Result<String, String> {
                if p.as_os_str().to_string_lossy().trim().is_empty() {
                    return Err(format!("{flag} requires a non-empty repository path"));
                }
                Ok(normalize_path(p).to_string_lossy().to_string())
            };
            if let Some(path) = clear_local {
                let abs = require_non_empty_path(&path, "--clear-local")?;
                let res = backend
                    .call("repos.config.clear_local", json!({ "path": abs }))
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else if let Some(path) = trust_status {
                let abs = require_non_empty_path(&path, "--trust-status")?;
                let res = backend
                    .call("repos.trust_status", json!({ "path": abs }))
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else if let Some(path) = trust {
                let abs = require_non_empty_path(&path, "--trust")?;
                let payload = match fingerprint {
                    Some(fp) => json!({ "path": abs, "fingerprint": fp }),
                    None => json!({ "path": abs }),
                };
                let res = backend.call("repos.trust", payload).await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else if let Some(path) = add {
                let abs = require_non_empty_path(&path, "--add")?;
                let res = backend
                    .call("repos.register", json!({ "path": abs, "name": name }))
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let res = backend.call("repos.list", Value::Null).await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            }
            Ok(0)
        }
        Commands::Delegate {
            vendor,
            prompt,
            stdin,
            file,
            verbatim_file,
            job,
            repo,
            base,
            allow,
            model,
            effort,
            timeout,
            json: as_json,
        } => {
            let v = Vendor::from_str(&vendor).map_err(|e| e.to_string())?;
            let task = read_prompt_text(prompt.as_deref(), file.as_deref(), stdin)?;
            let user_verbatim = read_optional_file(verbatim_file.as_deref())?;
            let repo_path = normalize_path(&repo).to_string_lossy().to_string();

            let req = DelegateRequest {
                vendor: v,
                repo_path,
                task,
                user_verbatim,
                job_id: job,
                base_branch: base,
                allowed_paths: allow,
                model,
                effort,
                timeout_sec: timeout,
            };
            let res = backend
                .call("delegate", serde_json::to_value(&req).unwrap())
                .await?;
            let jid = res.get("job_id").and_then(Value::as_str).unwrap_or("").to_string();
            backend
                .finish_submit(res, vec![jid], as_json, |res| {
                    let jid = res.get("job_id").and_then(Value::as_str).unwrap_or("");
                    let st = res.get("status").and_then(Value::as_str).unwrap_or("");
                    let vstr = res.get("vendor").and_then(Value::as_str).unwrap_or("");
                    let br = res.get("branch_name").and_then(Value::as_str).unwrap_or("");
                    println!("job_id={jid} status={st} vendor={vstr} branch={br}");
                })
                .await
        }
        Commands::Consult {
            vendors,
            prompt,
            stdin,
            file,
            verbatim_file,
            repo,
            files,
            timeout,
            json: as_json,
        } => {
            let question = read_prompt_text(prompt.as_deref(), file.as_deref(), stdin)?;
            let mut user_verbatim = read_optional_file(verbatim_file.as_deref())?;
            if user_verbatim.is_empty() {
                user_verbatim = question.clone();
            }
            let parsed_vendors: Vec<Vendor> = vendors
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Vendor::from_str(s).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let file_list: Vec<String> = files
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let repo_path = normalize_path(&repo).to_string_lossy().to_string();

            let req = ConsultRequest {
                vendors: parsed_vendors,
                repo_path,
                question,
                user_verbatim,
                files: file_list,
                model_overrides: Default::default(),
                timeout_sec: timeout,
            };
            let res = backend
                .call("consult", serde_json::to_value(&req).unwrap())
                .await?;
            let ids: Vec<String> = res
                .get("job_ids")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            backend
                .finish_submit(res, ids, as_json, |res| {
                    let gid = res.get("group_id").and_then(Value::as_str).unwrap_or("");
                    let ids: Vec<&str> = res
                        .get("job_ids")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    println!("group_id={gid} job_ids={}", ids.join(" "));
                })
                .await
        }
        Commands::Review {
            job_id,
            reviewer,
            instructions,
            file,
            model,
            timeout,
            json: as_json,
        } => {
            let rev = Vendor::from_str(&reviewer).map_err(|e| e.to_string())?;
            let inst = if file.is_some() {
                read_optional_file(file.as_deref())?
            } else {
                instructions.trim().to_string()
            };
            let req = ReviewRequest {
                target_job_id: job_id.clone(),
                reviewer: rev,
                instructions: inst,
                model,
                timeout_sec: timeout,
            };
            let res = backend
                .call("review", serde_json::to_value(&req).unwrap())
                .await?;
            let rjid = res.get("job_id").and_then(Value::as_str).unwrap_or("").to_string();
            backend
                .finish_submit(res, vec![rjid], as_json, |res| {
                    let rjid = res.get("job_id").and_then(Value::as_str).unwrap_or("");
                    let vstr = res.get("vendor").and_then(Value::as_str).unwrap_or("");
                    println!("review_job_id={rjid} reviewer={vstr} target={job_id}");
                })
                .await
        }
        Commands::Status {
            job_ids,
            group,
            limit,
            json: as_json,
        } => {
            if job_ids.len() == 1 && group.is_none() {
                let res = backend
                    .call("jobs.get", json!({ "job_id": job_ids[0], "log_tail": 60 }))
                    .await?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                } else {
                    let job: JobRecord = serde_json::from_value(res).map_err(|e| e.to_string())?;
                    println!("{}", format_job_brief(&job, true));
                }
                return Ok(0);
            }

            let filter = JobFilter {
                ids: if job_ids.is_empty() {
                    None
                } else {
                    Some(job_ids.clone())
                },
                group_id: group.clone(),
                limit: Some(limit),
                ..Default::default()
            };
            let res = backend
                .call("jobs.list", serde_json::to_value(&filter).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let jobs: Vec<JobRecord> = serde_json::from_value(
                    res.get("jobs").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| e.to_string())?;
                if jobs.is_empty() {
                    println!("(no jobs)");
                } else {
                    let verbose = !job_ids.is_empty() || group.is_some();
                    for j in &jobs {
                        println!("{}\n", format_job_brief(j, verbose));
                    }
                }
            }
            Ok(0)
        }
        Commands::Wait {
            all: _,
            any,
            job_ids,
            timeout,
            json: as_json,
        } => {
            let mode = if any { WaitMode::Any } else { WaitMode::All };
            let started = Instant::now();
            loop {
                let chunk = if timeout > 0.0 {
                    let rem = timeout - started.elapsed().as_secs_f64();
                    if rem <= 0.0 {
                        let req = WaitRequest {
                            job_ids: job_ids.clone(),
                            mode,
                            timeout_sec: 0.2,
                        };
                        let res = backend
                            .call("wait", serde_json::to_value(&req).unwrap())
                            .await?;
                        if as_json {
                            println!("{}", serde_json::to_string_pretty(&res).unwrap());
                        } else {
                            println!("[parley wait] Timeout reached before completion:");
                            if let Ok(jobs) = serde_json::from_value::<Vec<JobRecord>>(
                                res.get("jobs").cloned().unwrap_or_else(|| json!([])),
                            ) {
                                for j in &jobs {
                                    println!("{}", format_job_brief(j, true));
                                }
                            }
                        }
                        return Ok(2);
                    }
                    rem.clamp(0.2, 25.0)
                } else {
                    25.0
                };

                let req = WaitRequest {
                    job_ids: job_ids.clone(),
                    mode,
                    timeout_sec: chunk,
                };
                let res = backend
                    .call("wait", serde_json::to_value(&req).unwrap())
                    .await?;
                if res.get("done").and_then(Value::as_bool).unwrap_or(false) {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&res).unwrap());
                    } else if let Ok(jobs) = serde_json::from_value::<Vec<JobRecord>>(
                        res.get("jobs").cloned().unwrap_or_else(|| json!([])),
                    ) {
                        for j in &jobs {
                            println!("{}\n", format_job_brief(j, true));
                        }
                    }
                    return Ok(0);
                }
            }
        }
        Commands::Log { job_id, tail } => {
            let res = backend
                .call("jobs.log", json!({ "job_id": job_id, "tail": tail }))
                .await?;
            if let Some(lines) = res.get("lines").and_then(Value::as_array) {
                for l in lines {
                    if let Some(s) = l.as_str() {
                        println!("{s}");
                    }
                }
            }
            Ok(0)
        }
        Commands::Diff {
            job_id,
            json: as_json,
        } => {
            if as_json {
                let res = backend
                    .call("jobs.diff", json!({ "job_id": job_id, "format": "structured" }))
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let res = backend
                    .call("jobs.diff", json!({ "job_id": job_id, "format": "raw" }))
                    .await?;
                if let Some(s) = res.get("diff").and_then(Value::as_str) {
                    print!("{s}");
                }
            }
            Ok(0)
        }
        Commands::Merge {
            job_id,
            preview,
            ff,
            cleanup,
            delete_branch,
        } => {
            let res = if preview {
                backend
                    .call("jobs.merge_preview", json!({ "job_id": job_id }))
                    .await?
            } else {
                backend
                    .call(
                        "jobs.merge",
                        json!({
                            "job_id": job_id,
                            "no_ff": !ff,
                            "cleanup_session": cleanup,
                            "delete_branch": delete_branch
                        }),
                    )
                    .await?
            };
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Cleanup { job_id } => {
            let res = backend
                .call("jobs.cleanup", json!({ "job_id": job_id }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Cancel { job_id } => {
            let res = backend
                .call("jobs.cancel", json!({ "job_id": job_id }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Unblock { job_id, action } => {
            let _ = UnblockAction::from_str(&action).map_err(|e| e.to_string())?;
            let res = backend
                .call("jobs.unblock", json!({ "job_id": job_id, "action": action }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        Commands::Gc {
            dry_run,
            no_events,
            no_spills,
            no_branches,
            no_sessions,
            json: as_json,
        } => {
            let req = RoomGcRequest {
                dry_run,
                prune_events: !no_events,
                prune_spills: !no_spills,
                prune_orphan_branches: !no_branches,
                prune_orphan_sessions: !no_sessions,
            };
            let res = backend
                .call("system.gc", serde_json::to_value(&req).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let report: RoomGcReport =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                let mode = if report.dry_run { "dry-run" } else { "applied" };
                println!(
                    "gc ({mode}): events={} spills={} branches={} orphan_dirs={}",
                    report.pruned_events,
                    report.pruned_spill_files,
                    report.deleted_branches.len(),
                    report.cleaned_orphan_dirs.len(),
                );
                for b in &report.deleted_branches {
                    println!("  branch: {b}");
                }
                for d in &report.cleaned_orphan_dirs {
                    println!("  orphan_dir: {d}");
                }
                for w in &report.warnings {
                    println!("  WARN: {w}");
                }
            }
            Ok(0)
        }
        Commands::Update { .. } => unreachable!("handled lock-free in async_main"),
        Commands::Room { action } => run_room_command(backend, action).await,
        }
    })
}

fn run_room_command<'a>(
    backend: &'a Backend,
    action: RoomCommands,
) -> Pin<Box<dyn Future<Output = Result<i32, String>> + 'a>> {
    Box::pin(async move {
        match action {
        RoomCommands::List {
            archived,
            repo,
            json: as_json,
        } => {
            let repo_path = repo.map(|p| normalize_path(&p).to_string_lossy().to_string());
            let res = backend
                .call(
                    "rooms.list",
                    json!({ "include_archived": archived, "repo_path": repo_path }),
                )
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let rooms: Vec<RoomRecord> = serde_json::from_value(
                    res.get("rooms").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|e| e.to_string())?;
                if rooms.is_empty() {
                    println!("(no rooms)");
                } else {
                    for r in rooms {
                        let scope = if r.repo_path.is_empty() {
                            "pure-chat".to_string()
                        } else {
                            format!("{} [{}]", r.repo_path, r.edit_mode)
                        };
                        println!(
                            "{}  {}  ({} msgs, auto_chat={})  {}",
                            r.room_id, r.title, r.message_count, r.auto_chat_enabled, scope
                        );
                    }
                }
            }
            Ok(0)
        }
        RoomCommands::Create {
            title,
            repo,
            mode,
            auto_chat,
            max_rounds,
            members,
            system_prompt,
            collab_mode,
            json: as_json,
        } => {
            let edit_mode = RoomEditMode::from_str(&mode).map_err(|e| e.to_string())?;
            let parsed_collab_mode = match collab_mode {
                Some(m) => Some(RoomCollabMode::from_str(&m).map_err(|e| e.to_string())?),
                None => None,
            };
            let member_list: Vec<Vendor> = members
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Vendor::from_str(s).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let req = CreateRoomRequest {
                title,
                repo_path: repo
                    .map(|p| normalize_path(&p).to_string_lossy().to_string())
                    .unwrap_or_default(),
                base_branch: String::new(),
                edit_mode,
                members: member_list,
                auto_chat_enabled: auto_chat,
                auto_chat_max_rounds: Some(max_rounds),
                write_lock_sticky: false,
                custom_system_prompt: system_prompt,
                collab_mode: parsed_collab_mode,
            };
            let res = backend
                .call("rooms.create", serde_json::to_value(&req).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let detail: RoomDetail =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "room_id={} title={} mode={} collab={} repo={}",
                    detail.room.room_id,
                    detail.room.title,
                    detail.room.edit_mode,
                    detail.room.collab_mode.as_str(),
                    if detail.room.repo_path.is_empty() {
                        "(pure-chat)"
                    } else {
                        &detail.room.repo_path
                    }
                );
            }
            Ok(0)
        }
        RoomCommands::Update {
            room_id,
            title,
            repo,
            edit_mode,
            collab_mode,
            auto_chat,
            auto_chat_max_rounds,
            write_lock_sticky,
            archived,
            system_prompt,
            json: as_json,
        } => {
            let parsed_edit_mode = match edit_mode {
                Some(m) => Some(RoomEditMode::from_str(&m).map_err(|e| e.to_string())?),
                None => None,
            };
            let parsed_collab_mode = match collab_mode {
                Some(m) => Some(RoomCollabMode::from_str(&m).map_err(|e| e.to_string())?),
                None => None,
            };
            let repo_path = repo.map(|r| {
                let trimmed = r.trim();
                if trimmed.is_empty() {
                    String::new()
                } else {
                    normalize_path(Path::new(trimmed))
                        .to_string_lossy()
                        .to_string()
                }
            });
            let req = UpdateRoomRequest {
                title,
                repo_path,
                base_branch: None,
                edit_mode: parsed_edit_mode,
                auto_chat_enabled: auto_chat,
                auto_chat_max_rounds,
                write_lock_sticky,
                archived,
                custom_system_prompt: system_prompt,
                collab_mode: parsed_collab_mode,
            };
            let mut payload = serde_json::to_value(&req).unwrap();
            payload["room_id"] = json!(room_id);
            let res = backend.call("rooms.update", payload).await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let room: RoomRecord = serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "room_id={} title={} mode={} collab={} archived={} auto_chat={} (max {}) sticky={} repo={}",
                    room.room_id,
                    room.title,
                    room.edit_mode,
                    room.collab_mode.as_str(),
                    room.archived,
                    room.auto_chat_enabled,
                    room.auto_chat_max_rounds,
                    room.write_lock_sticky,
                    if room.repo_path.is_empty() {
                        "(pure-chat)"
                    } else {
                        &room.repo_path
                    }
                );
            }
            Ok(0)
        }
        RoomCommands::Member {
            room_id,
            vendor,
            enabled,
            model,
            effort,
            json: as_json,
        } => {
            let v = Vendor::from_str(&vendor).map_err(|e| e.to_string())?;
            let req = UpdateRoomMemberRequest {
                enabled,
                model,
                effort,
            };
            let mut payload = serde_json::to_value(&req).unwrap();
            payload["room_id"] = json!(room_id);
            payload["vendor"] = json!(v.as_str());
            let res = backend.call("rooms.member.update", payload).await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let m: RoomMemberRecord =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "room_id={} vendor={} enabled={} model={} effort={} ctx={} turns={}",
                    m.room_id,
                    m.vendor,
                    m.enabled,
                    if m.model.is_empty() {
                        "(default)"
                    } else {
                        &m.model
                    },
                    if m.effort.is_empty() {
                        "(default)"
                    } else {
                        &m.effort
                    },
                    m.last_turn_context_tokens,
                    m.turn_count
                );
            }
            Ok(0)
        }
        RoomCommands::Compact {
            room_id,
            vendor,
            force_rollover,
            json: as_json,
        } => {
            let v = Vendor::from_str(&vendor).map_err(|e| e.to_string())?;
            let res = backend
                .call(
                    "rooms.compact",
                    json!({
                        "room_id": room_id,
                        "vendor": v.as_str(),
                        "force_rollover": force_rollover,
                    }),
                )
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let c: CompactMemberResult =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "room_id={} vendor={} mode={} cleared_ctx={} {}",
                    c.room_id, c.vendor, c.mode, c.cleared_context_tokens, c.message
                );
            }
            Ok(0)
        }
        RoomCommands::Show {
            room_id,
            limit,
            json: as_json,
        } => {
            let res = backend
                .call("rooms.get", json!({ "room_id": room_id, "limit": limit }))
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let detail: RoomDetail =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "# {} ({})  mode={}  auto_chat={} (max {})",
                    detail.room.title,
                    detail.room.room_id,
                    detail.room.edit_mode,
                    detail.room.auto_chat_enabled,
                    detail.room.auto_chat_max_rounds
                );
                for m in &detail.messages {
                    println!(
                        "\n[#{id} {sender} · {status} · {mode}]\n{body}",
                        id = m.msg_id,
                        sender = m.sender.display_label(),
                        status = m.status,
                        mode = m.mode,
                        body = m.content_md
                    );
                    if let Some(marker) =
                        parley_core::rooms::images::format_image_markers(&m.images)
                    {
                        println!("  {marker}");
                    }
                    if let Some(att) = &m.attachment {
                        println!(
                            "  [card: {} · {} files +{} -{} · branch={}]",
                            att.kind,
                            att.total_files,
                            att.total_additions,
                            att.total_deletions,
                            att.branch_name
                        );
                    }
                }
            }
            Ok(0)
        }
        RoomCommands::Send {
            room_id,
            prompt,
            stdin,
            file,
            write,
            targets,
            files,
            images,
            reply_to,
            collab_mode,
            timeout,
            json: as_json,
        } => {
            let text = resolve_room_send_prompt_text(
                prompt.as_deref(),
                file.as_deref(),
                stdin,
                !images.is_empty(),
            )?;
            let parsed_collab_mode = match collab_mode {
                Some(m) => Some(RoomCollabMode::from_str(&m).map_err(|e| e.to_string())?),
                None => None,
            };
            let parsed_targets: Vec<Vendor> = targets
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Vendor::from_str(s).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let parsed_files: Vec<String> = files
                .into_iter()
                .flat_map(|item| {
                    item.split(',')
                        .map(|s| s.trim().to_string())
                        .collect::<Vec<_>>()
                })
                .filter(|s| !s.is_empty())
                .collect();
            let cwd = std::env::current_dir().ok();
            let resolved_images: Vec<String> = images
                .into_iter()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| {
                    let abs = if p.is_absolute() {
                        p
                    } else if let Some(ref base) = cwd {
                        base.join(&p)
                    } else {
                        p
                    };
                    abs.to_string_lossy().to_string()
                })
                .collect();
            let req = SendRoomMessageRequest {
                room_id: room_id.clone(),
                text,
                targets: parsed_targets,
                allow_write: write || parsed_collab_mode.is_some_and(|m| m.allows_write()),
                reply_to_msg_id: reply_to,
                files: parsed_files,
                images: resolved_images,
                timeout_sec: timeout,
                collab_mode: parsed_collab_mode,
            };
            let res = backend
                .call("rooms.send", serde_json::to_value(&req).unwrap())
                .await?;
            if let Some(engine) = backend.standalone_engine() {
                if !as_json {
                    eprintln!("[parley] --standalone: waiting for room `{room_id}` to settle (Ctrl+C stops)...");
                }
                let wait_fut = engine.wait_for_room(RoomWaitRequest {
                    room_id: room_id.clone(),
                    timeout_sec: 0.0,
                });
                tokio::select! {
                    r = wait_fut => {
                        let settled = r.map_err(|e| e.to_string())?;
                        if as_json {
                            println!("{}", serde_json::to_string_pretty(&settled).unwrap());
                        } else {
                            for m in settled.latest_messages {
                                println!(
                                    "\n[#{id} {sender} · {status}]\n{body}",
                                    id = m.msg_id,
                                    sender = m.sender.display_label(),
                                    status = m.status,
                                    body = m.content_md
                                );
                            }
                        }
                        Ok(0)
                    }
                    _ = tokio::signal::ctrl_c() => {
                        let _ = engine.stop_room(&room_id).await;
                        engine.shutdown().await;
                        eprintln!("[parley] room stopped");
                        Ok(130)
                    }
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
                Ok(0)
            }
        }
        RoomCommands::Wait {
            room_id,
            timeout,
            json: as_json,
        } => {
            let res = backend
                .call(
                    "rooms.wait",
                    json!({ "room_id": room_id, "timeout_sec": timeout }),
                )
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let settled = res.get("settled").and_then(Value::as_bool).unwrap_or(false);
                println!("room_id={room_id} settled={settled}");
            }
            Ok(0)
        }
        RoomCommands::Stop {
            room_id,
            vendor,
            msg_id,
        } => {
            let mut payload = json!({ "room_id": room_id });
            if let Some(ref v) = vendor {
                let parsed = Vendor::from_str(v).map_err(|e| e.to_string())?;
                payload["vendor"] = json!(parsed.as_str());
            }
            if let Some(mid) = msg_id {
                payload["msg_id"] = json!(mid);
            }
            let res = backend.call("rooms.stop", payload).await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::DeleteMsg {
            room_id,
            msg_id,
            turn,
            force,
            json: as_json,
        } => {
            let req = DeleteRoomMessageRequest {
                room_id: room_id.clone(),
                msg_id,
                scope: if turn {
                    DeleteMessageScope::Turn
                } else {
                    DeleteMessageScope::Single
                },
                allow_unsettled: force,
            };
            let res = backend
                .call("rooms.message.delete", serde_json::to_value(&req).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let ids: Vec<i64> = res
                    .get("deleted_msg_ids")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
                println!("room_id={room_id} deleted_msg_ids={ids:?}");
            }
            Ok(0)
        }
        RoomCommands::Diff {
            room_id,
            msg_id,
            json: as_json,
        } => {
            if as_json {
                let res = backend
                    .call(
                        "rooms.diff",
                        json!({ "room_id": room_id, "msg_id": msg_id, "format": "structured" }),
                    )
                    .await?;
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let res = backend
                    .call(
                        "rooms.diff",
                        json!({ "room_id": room_id, "msg_id": msg_id, "format": "raw" }),
                    )
                    .await?;
                if let Some(s) = res.get("diff").and_then(Value::as_str) {
                    print!("{s}");
                }
            }
            Ok(0)
        }
        RoomCommands::Merge {
            room_id,
            msg_id,
            preview,
            ff,
            keep_branch,
        } => {
            let res = if preview {
                backend
                    .call(
                        "rooms.merge_preview",
                        json!({ "room_id": room_id, "msg_id": msg_id }),
                    )
                    .await?
            } else {
                backend
                    .call(
                        "rooms.merge",
                        json!({
                            "room_id": room_id,
                            "msg_id": msg_id,
                            "no_ff": !ff,
                            "delete_branch": !keep_branch,
                        }),
                    )
                    .await?
            };
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::Discard { room_id, msg_id } => {
            let res = backend
                .call(
                    "rooms.discard",
                    json!({ "room_id": room_id, "msg_id": msg_id }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::Revert {
            room_id,
            msg_id,
            force,
        } => {
            let res = backend
                .call(
                    "rooms.revert",
                    json!({ "room_id": room_id, "msg_id": msg_id, "force": force }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::Retry {
            room_id,
            msg_id,
            json: as_json,
        } => {
            let res = backend
                .call(
                    "rooms.retry",
                    json!({ "room_id": room_id, "msg_id": msg_id }),
                )
                .await?;
            if let Some(engine) = backend.standalone_engine() {
                if !as_json {
                    eprintln!("[parley] --standalone: waiting for retried reply in `{room_id}` (Ctrl+C stops)...");
                }
                let wait_fut = engine.wait_for_room(RoomWaitRequest {
                    room_id: room_id.clone(),
                    timeout_sec: 0.0,
                });
                tokio::select! {
                    r = wait_fut => {
                        let settled = r.map_err(|e| e.to_string())?;
                        if as_json {
                            println!("{}", serde_json::to_string_pretty(&settled).unwrap());
                        } else {
                            for m in settled.latest_messages.into_iter().rev().take(3).rev() {
                                println!(
                                    "\n[#{id} {sender} · {status}]\n{body}",
                                    id = m.msg_id,
                                    sender = m.sender.display_label(),
                                    status = m.status,
                                    body = m.content_md
                                );
                            }
                        }
                        Ok(0)
                    }
                    _ = tokio::signal::ctrl_c() => {
                        let _ = engine.stop_room(&room_id).await;
                        engine.shutdown().await;
                        eprintln!("[parley] room stopped");
                        Ok(130)
                    }
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
                Ok(0)
            }
        }
        RoomCommands::Clear {
            room_id,
            vendor,
            json: as_json,
        } => {
            let res = backend
                .call(
                    "rooms.clear",
                    json!({ "room_id": room_id, "vendor": vendor }),
                )
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let id = res
                    .get("divider_message")
                    .and_then(|m| m.get("msg_id"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                println!("room_id={room_id} context_cleared divider_msg_id={id}");
            }
            Ok(0)
        }
        RoomCommands::Fork {
            source_room_id,
            title,
            up_to_msg_id,
            no_summary,
            edit_mode,
            members,
            json: as_json,
        } => {
            let parsed_mode = match edit_mode {
                Some(ref m) => Some(RoomEditMode::from_str(m).map_err(|e| e.to_string())?),
                None => None,
            };
            let parsed_members: Vec<Vendor> = members
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| Vendor::from_str(s).map_err(|e| e.to_string()))
                .collect::<Result<Vec<_>, _>>()?;
            let req = ForkRoomRequest {
                source_room_id,
                title,
                up_to_msg_id,
                include_summary: !no_summary,
                edit_mode: parsed_mode,
                members: if parsed_members.is_empty() {
                    None
                } else {
                    Some(parsed_members)
                },
            };
            let res = backend
                .call("rooms.fork", serde_json::to_value(&req).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let new_id = res
                    .get("room")
                    .and_then(|r| r.get("room_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let new_title = res
                    .get("room")
                    .and_then(|r| r.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let carried = res
                    .get("carried_message_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                println!("forked room_id={new_id} title={new_title:?} carried_messages={carried}");
            }
            Ok(0)
        }
        RoomCommands::Search {
            query,
            room_id,
            all,
            limit,
            json: as_json,
        } => {
            let req = RoomSearchRequest {
                query,
                room_id,
                include_archived: all,
                limit: Some(limit),
            };
            let res = backend
                .call("rooms.search", serde_json::to_value(&req).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let parsed: RoomSearchResult =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!("Found {} hit(s) for {:?}:", parsed.total, parsed.query);
                for h in parsed.hits {
                    println!(
                        "  [{} #{} · {} · {}] {}",
                        h.room_id,
                        h.msg_id,
                        h.room_title,
                        h.sender.display_label(),
                        h.snippet
                    );
                }
            }
            Ok(0)
        }
        RoomCommands::File {
            room_id,
            rel_path,
            start_line,
            end_line,
            json: as_json,
        } => {
            let req = ReadRoomFileRequest {
                room_id,
                rel_path,
                start_line,
                end_line,
            };
            let res = backend
                .call("rooms.file", serde_json::to_value(&req).unwrap())
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let preview: RoomFilePreview =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "# {} (lines {}-{} of {}, {} bytes)",
                    preview.rel_path,
                    preview.start_line,
                    preview.end_line,
                    preview.total_lines,
                    preview.size_bytes
                );
                for (idx, line) in preview.content.lines().enumerate() {
                    println!("{:>5} | {}", preview.start_line + idx, line);
                }
            }
            Ok(0)
        }
        RoomCommands::Unblock {
            room_id,
            msg_id,
            action,
        } => {
            let _ = UnblockAction::from_str(&action).map_err(|e| e.to_string())?;
            let res = backend
                .call(
                    "rooms.unblock",
                    json!({ "room_id": room_id, "msg_id": msg_id, "action": action }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::Reset { room_id, vendor } => {
            let res = backend
                .call(
                    "rooms.reset",
                    json!({ "room_id": room_id, "vendor": vendor }),
                )
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::Delete { room_id } => {
            let res = backend
                .call("rooms.delete", json!({ "room_id": room_id }))
                .await?;
            println!("{}", serde_json::to_string_pretty(&res).unwrap());
            Ok(0)
        }
        RoomCommands::Health {
            room_id,
            json: as_json,
        } => {
            let res = backend
                .call("rooms.workspace_health", json!({ "room_id": room_id }))
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let health: RoomWorkspaceHealth =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                if health.paused_git_op.is_none() && health.broken_slots.is_empty() {
                    println!("room_id={} status=healthy", health.room_id);
                } else {
                    println!(
                        "room_id={} status=needs_attention repo={}",
                        health.room_id, health.repo_path
                    );
                    if let Some(op) = &health.paused_git_op {
                        println!("  main_paused_op={} ({})", op.kind, op.detail);
                    }
                    for slot in &health.broken_slots {
                        println!(
                            "  slot={} quarantined={} dirty={} paused_op={} reason={}",
                            slot.vendor,
                            slot.quarantined,
                            slot.dirty_files.len(),
                            slot.paused_op.as_deref().unwrap_or("none"),
                            slot.reason
                        );
                    }
                }
            }
            Ok(0)
        }
        RoomCommands::RecoverSlot {
            room_id,
            vendor,
            no_patch,
            json: as_json,
        } => {
            let v = Vendor::from_str(&vendor).map_err(|e| e.to_string())?;
            let res = backend
                .call(
                    "rooms.recover_slot",
                    json!({
                        "room_id": room_id,
                        "vendor": v.as_str(),
                        "save_patch": !no_patch,
                    }),
                )
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let rec: SlotRecoveryResult =
                    serde_json::from_value(res).map_err(|e| e.to_string())?;
                println!(
                    "room_id={} vendor={} cleared_quarantine={} aborted_op={} patch={} {}",
                    rec.room_id,
                    rec.vendor,
                    rec.cleared_quarantine,
                    rec.aborted_op.as_deref().unwrap_or("none"),
                    rec.saved_patch_path.as_deref().unwrap_or("none"),
                    rec.message
                );
            }
            Ok(0)
        }
        RoomCommands::AbortGitOp {
            room_id,
            json: as_json,
        } => {
            let res = backend
                .call("rooms.abort_git_op", json!({ "room_id": room_id }))
                .await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&res).unwrap());
            } else {
                let op = res
                    .get("aborted_op")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                println!("room_id={room_id} aborted_op={op}");
            }
            Ok(0)
        }
        }
    })
}

async fn run_update_cli(
    parley_home: PathBuf,
    download: bool,
    as_json: bool,
) -> Result<i32, String> {
    let check = tokio::task::spawn_blocking(updater::check_for_updates_blocking)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    let mut staged = None;
    if download && check.update_available {
        let updates_dir = ParleyConfig::new(parley_home).updates_dir();
        let check_cl = check.clone();
        let quiet = as_json;
        let dl = tokio::task::spawn_blocking(move || {
            updater::download_and_verify_update(&check_cl, &updates_dir, false, |p| {
                if !quiet && p.phase == "downloading" {
                    if let Some(total) = p.total_bytes.filter(|&t| t > 0) {
                        let pct = ((p.downloaded_bytes as f64 / total as f64) * 100.0).min(100.0);
                        eprint!(
                            "\rDownloading {} ... {:.1}% ({:.2}/{:.2} MB)",
                            p.asset_name,
                            pct,
                            p.downloaded_bytes as f64 / (1024.0 * 1024.0),
                            total as f64 / (1024.0 * 1024.0)
                        );
                    }
                }
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if !as_json {
            eprintln!();
        }
        staged = Some(dl);
    }

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "check": check,
                "staged": staged,
            }))
            .unwrap()
        );
        return Ok(0);
    }

    println!(
        "Parley v{} ({}) · {}",
        check.current_version,
        check.install_kind.as_str(),
        check.repo_url
    );
    if check.update_available {
        println!(
            "Update available: v{} -> v{} ({})",
            check.current_version, check.latest_version, check.release_url
        );
        if let Some(asset) = &check.asset {
            println!(
                "  Asset: {} ({:.2} MB)",
                asset.name,
                asset.size as f64 / (1024.0 * 1024.0)
            );
        }
        if !check.release_notes.is_empty() {
            println!("  Notes:");
            for line in check.release_notes.lines().take(12) {
                println!("    {line}");
            }
        }
        if let Some(s) = &staged {
            println!("  Verified SHA-256: {}", s.sha256);
            println!("  Saved to: {}", s.file_path);
        } else {
            println!("  Run `parley-cli update --download` or update from Parley Settings.");
        }
    } else {
        println!(
            "Up to date (latest published release: {}).",
            check.tag_name
        );
    }
    Ok(0)
}

fn parse_claude_execution_mode_arg(
    raw: &str,
) -> Result<parley_core::config::ClaudeExecutionMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "interactive_pty" | "interactive-pty" | "interactive" | "pty" => {
            Ok(parley_core::config::ClaudeExecutionMode::InteractivePty)
        }
        "headless_print" | "headless-print" | "headless" | "print" => {
            Ok(parley_core::config::ClaudeExecutionMode::HeadlessPrint)
        }
        other => Err(format!(
            "Invalid --claude-execution-mode `{other}` (expected: interactive_pty or headless_print)"
        )),
    }
}

fn parse_arbiter_mode_arg(raw: &str) -> Result<ArbiterMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "manual" | "none" => Ok(ArbiterMode::Off),
        "cli" | "local" | "local_cli" => Ok(ArbiterMode::Cli),
        "api" | "external" | "external_api" => Ok(ArbiterMode::Api),
        other => Err(format!(
            "Invalid --arbiter-mode `{other}` (expected: off, cli, or api)"
        )),
    }
}

fn parse_arbiter_api_provider_arg(raw: &str) -> Result<ArbiterApiProvider, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "openai_compat" | "openai-compat" | "openai" => Ok(ArbiterApiProvider::OpenAiCompat),
        "gemini" | "google" => Ok(ArbiterApiProvider::Gemini),
        "anthropic" | "claude" => Ok(ArbiterApiProvider::Anthropic),
        other => Err(format!(
            "Invalid --arbiter-api-provider `{other}` (expected: openai_compat, gemini, or anthropic)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let raw: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        Cli::try_parse_from(normalize_stdin_dash(raw))
    }

    #[test]
    fn parse_room_create_with_system_prompt() {
        let cli = parse(&[
            "parley",
            "room",
            "create",
            "--title",
            "Arch Review",
            "--mode",
            "direct",
            "--auto-chat",
            "--max-rounds",
            "4",
            "--members",
            "claude,codex",
            "--system-prompt",
            "Be concise and cite line numbers.",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Commands::Room {
                action:
                    RoomCommands::Create {
                        title,
                        mode,
                        auto_chat,
                        max_rounds,
                        members,
                        system_prompt,
                        json,
                        ..
                    },
            } => {
                assert_eq!(title, "Arch Review");
                assert_eq!(mode, "direct");
                assert!(auto_chat);
                assert_eq!(max_rounds, 4);
                assert_eq!(members, "claude,codex");
                assert_eq!(
                    system_prompt.as_deref(),
                    Some("Be concise and cite line numbers.")
                );
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_room_update_all_flags_and_clear_system_prompt() {
        let cli = parse(&[
            "parley",
            "room",
            "update",
            "rm_abc12345",
            "--title",
            "Renamed",
            "--repo",
            "",
            "--edit-mode",
            "direct",
            "--auto-chat",
            "true",
            "--auto-chat-max-rounds",
            "6",
            "--write-lock-sticky",
            "false",
            "--archived",
            "true",
            "--system-prompt",
            "",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Commands::Room {
                action:
                    RoomCommands::Update {
                        room_id,
                        title,
                        repo,
                        edit_mode,
                        collab_mode,
                        auto_chat,
                        auto_chat_max_rounds,
                        write_lock_sticky,
                        archived,
                        system_prompt,
                        json,
                    },
            } => {
                assert_eq!(room_id, "rm_abc12345");
                assert_eq!(title.as_deref(), Some("Renamed"));
                assert_eq!(repo.as_deref(), Some(""));
                assert_eq!(edit_mode.as_deref(), Some("direct"));
                assert_eq!(collab_mode, None);
                assert_eq!(auto_chat, Some(true));
                assert_eq!(auto_chat_max_rounds, Some(6));
                assert_eq!(write_lock_sticky, Some(false));
                assert_eq!(archived, Some(true));
                assert_eq!(system_prompt.as_deref(), Some(""));
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Reject out-of-range auto-chat-max-rounds (valid range is 1..=6).
        assert!(parse(&[
            "parley",
            "room",
            "update",
            "rm_abc12345",
            "--auto-chat-max-rounds",
            "0",
        ])
        .is_err());
        assert!(parse(&[
            "parley",
            "room",
            "update",
            "rm_abc12345",
            "--auto-chat-max-rounds",
            "7",
        ])
        .is_err());
    }

    #[test]
    fn parse_room_member_and_compact() {
        let cli = parse(&[
            "parley",
            "room",
            "member",
            "rm_abc12345",
            "codex",
            "--enabled",
            "false",
            "--model",
            "gpt-5.3-codex",
            "--effort",
            "high",
            "--json",
        ])
        .unwrap();
        match cli.command {
            Commands::Room {
                action:
                    RoomCommands::Member {
                        room_id,
                        vendor,
                        enabled,
                        model,
                        effort,
                        json,
                    },
            } => {
                assert_eq!(room_id, "rm_abc12345");
                assert_eq!(vendor, "codex");
                assert_eq!(enabled, Some(false));
                assert_eq!(model.as_deref(), Some("gpt-5.3-codex"));
                assert_eq!(effort.as_deref(), Some("high"));
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let compact = parse(&[
            "parley",
            "room",
            "compact",
            "rm_abc12345",
            "agy",
            "--force-rollover",
        ])
        .unwrap();
        match compact.command {
            Commands::Room {
                action:
                    RoomCommands::Compact {
                        room_id,
                        vendor,
                        force_rollover,
                        json,
                    },
            } => {
                assert_eq!(room_id, "rm_abc12345");
                assert_eq!(vendor, "agy");
                assert!(force_rollover);
                assert!(!json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_room_send_files_and_reply_to() {
        // Repeatable and comma-separated --files plus --reply-to and positional prompt
        let cli = parse(&[
            "parley",
            "room",
            "send",
            "rm_abc12345",
            "--files",
            "src/a.rs,src/b.rs",
            "--files",
            "src/c.rs",
            "--reply-to",
            "42",
            "--write",
            "Please review these changes",
        ])
        .unwrap();
        match cli.command {
            Commands::Room {
                action:
                    RoomCommands::Send {
                        room_id,
                        prompt,
                        write,
                        files,
                        reply_to,
                        ..
                    },
            } => {
                assert_eq!(room_id, "rm_abc12345");
                assert_eq!(prompt.as_deref(), Some("Please review these changes"));
                assert!(write);
                assert_eq!(files, vec!["src/a.rs", "src/b.rs", "src/c.rs"]);
                assert_eq!(reply_to, Some(42));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_gc_flags() {
        let defaults = parse(&["parley", "gc"]).unwrap();
        match defaults.command {
            Commands::Gc {
                dry_run,
                no_events,
                no_spills,
                no_branches,
                no_sessions,
                json,
            } => {
                assert!(!dry_run);
                assert!(!no_events);
                assert!(!no_spills);
                assert!(!no_branches);
                assert!(!no_sessions);
                assert!(!json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let custom = parse(&[
            "parley",
            "--standalone",
            "gc",
            "--dry-run",
            "--no-events",
            "--no-spills",
            "--no-branches",
            "--no-sessions",
            "--json",
        ])
        .unwrap();
        assert!(custom.standalone);
        match custom.command {
            Commands::Gc {
                dry_run,
                no_events,
                no_spills,
                no_branches,
                no_sessions,
                json,
            } => {
                assert!(dry_run);
                assert!(no_events);
                assert!(no_spills);
                assert!(no_branches);
                assert!(no_sessions);
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parse_phase_b_room_subcommands() {
        let retry = parse(&["parley", "room", "retry", "rm_1234", "42", "--json"]).unwrap();
        assert!(matches!(
            retry.command,
            Commands::Room {
                action: RoomCommands::Retry {
                    ref room_id,
                    msg_id: 42,
                    json: true
                }
            } if room_id == "rm_1234"
        ));

        let clear = parse(&["parley", "room", "clear", "rm_1234", "--vendor", "agy"]).unwrap();
        assert!(matches!(
            clear.command,
            Commands::Room {
                action: RoomCommands::Clear {
                    ref room_id,
                    vendor: Some(ref v),
                    json: false
                }
            } if room_id == "rm_1234" && v == "agy"
        ));

        let fork = parse(&[
            "parley",
            "room",
            "fork",
            "rm_1234",
            "--title",
            "New Branch",
            "--up-to-msg-id",
            "99",
            "--no-summary",
        ])
        .unwrap();
        assert!(matches!(
            fork.command,
            Commands::Room {
                action: RoomCommands::Fork {
                    ref source_room_id,
                    title: Some(ref t),
                    up_to_msg_id: Some(99),
                    no_summary: true,
                    ..
                }
            } if source_room_id == "rm_1234" && t == "New Branch"
        ));

        let search = parse(&["parley", "room", "search", "TokenPulse", "--all", "--limit", "15"]).unwrap();
        assert!(matches!(
            search.command,
            Commands::Room {
                action: RoomCommands::Search {
                    ref query,
                    all: true,
                    limit: 15,
                    ..
                }
            } if query == "TokenPulse"
        ));

        let file = parse(&[
            "parley",
            "room",
            "file",
            "rm_1234",
            "src/lib.rs",
            "--start-line",
            "10",
            "--end-line",
            "50",
        ])
        .unwrap();
        assert!(matches!(
            file.command,
            Commands::Room {
                action: RoomCommands::File {
                    ref room_id,
                    ref rel_path,
                    start_line: Some(10),
                    end_line: Some(50),
                    ..
                }
            } if room_id == "rm_1234" && rel_path == "src/lib.rs"
        ));

        let revert = parse(&["parley", "room", "revert", "rm_1234", "7", "--force"]).unwrap();
        assert!(matches!(
            revert.command,
            Commands::Room {
                action: RoomCommands::Revert {
                    ref room_id,
                    msg_id: 7,
                    force: true
                }
            } if room_id == "rm_1234"
        ));

        let upd = parse(&["parley-cli", "update", "--force", "--download", "--json"]).unwrap();
        assert!(matches!(
            upd.command,
            Commands::Update {
                force: true,
                download: true,
                json: true
            }
        ));
    }

    #[test]
    fn parse_repos_trust_flags_and_conflicts() {
        let trust = parse(&[
            "parley",
            "repos",
            "--trust",
            "C:\\repo",
            "--fingerprint",
            "abcdef1234",
        ])
        .unwrap();
        match trust.command {
            Commands::Repos {
                add,
                trust_status,
                trust,
                fingerprint,
                ..
            } => {
                assert!(add.is_none());
                assert!(trust_status.is_none());
                assert_eq!(trust, Some(PathBuf::from("C:\\repo")));
                assert_eq!(fingerprint.as_deref(), Some("abcdef1234"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // --fingerprint requires --trust and conflicts with --trust-status / --add
        assert!(parse(&["parley", "repos", "--fingerprint", "abc"]).is_err());
        assert!(parse(&[
            "parley",
            "repos",
            "--trust-status",
            "C:\\repo",
            "--fingerprint",
            "abc"
        ])
        .is_err());
        assert!(parse(&[
            "parley",
            "repos",
            "--add",
            "C:\\repo",
            "--fingerprint",
            "abc"
        ])
        .is_err());
        // Mutually exclusive repo actions
        assert!(parse(&["parley", "repos", "--add", ".", "--trust", "."]).is_err());
        assert!(parse(&["parley", "repos", "--trust", ".", "--trust-status", "."]).is_err());
        assert!(parse(&["parley", "repos", "--add", ".", "--trust-status", "."]).is_err());
        assert!(parse(&["parley", "repos", "--clear-local", ".", "--add", "."]).is_err());
        assert!(parse(&["parley", "repos", "--clear-local", ".", "--trust", "."]).is_err());
        assert!(parse(&["parley", "repos", "--clear-local", ".", "--trust-status", "."]).is_err());
        assert!(parse(&["parley", "repos", "--clear-local", ".", "--fingerprint", "abc"]).is_err());

        let clear_local = parse(&["parley", "repos", "--clear-local", "C:\\repo"]).unwrap();
        assert!(matches!(
            clear_local.command,
            Commands::Repos {
                clear_local: Some(ref p),
                ..
            } if p == Path::new("C:\\repo")
        ));
    }

    #[test]
    fn parse_p0_workspace_health_and_recovery_commands() {
        let health = parse(&["parley", "room", "health", "rm_1234", "--json"]).unwrap();
        assert!(matches!(
            health.command,
            Commands::Room {
                action: RoomCommands::Health {
                    ref room_id,
                    json: true
                }
            } if room_id == "rm_1234"
        ));

        let recover = parse(&[
            "parley",
            "room",
            "recover-slot",
            "rm_1234",
            "claude",
            "--no-patch",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            recover.command,
            Commands::Room {
                action: RoomCommands::RecoverSlot {
                    ref room_id,
                    ref vendor,
                    no_patch: true,
                    json: true
                }
            } if room_id == "rm_1234" && vendor == "claude"
        ));

        let recover_default =
            parse(&["parley", "room", "recover-slot", "rm_1234", "codex"]).unwrap();
        assert!(matches!(
            recover_default.command,
            Commands::Room {
                action: RoomCommands::RecoverSlot {
                    ref room_id,
                    ref vendor,
                    no_patch: false,
                    json: false
                }
            } if room_id == "rm_1234" && vendor == "codex"
        ));

        let abort = parse(&["parley", "room", "abort-git-op", "rm_1234", "--json"]).unwrap();
        assert!(matches!(
            abort.command,
            Commands::Room {
                action: RoomCommands::AbortGitOp {
                    ref room_id,
                    json: true
                }
            } if room_id == "rm_1234"
        ));
    }

    #[test]
    fn normalize_stdin_dash_only_rewrites_prompt_subcommands() {
        // `room search -` must NOT turn `-` into `--stdin`
        let search = parse(&["parley", "room", "search", "-"]).unwrap();
        assert!(matches!(
            search.command,
            Commands::Room {
                action: RoomCommands::Search { ref query, .. }
            } if query == "-"
        ));

        // `room send rm_1 -` DOES turn `-` into `--stdin`
        let send = parse(&["parley", "room", "send", "rm_1", "-"]).unwrap();
        assert!(matches!(
            send.command,
            Commands::Room {
                action: RoomCommands::Send {
                    ref room_id,
                    stdin: true,
                    ..
                }
            } if room_id == "rm_1"
        ));

        // `room --standalone send rm_1 -` also rewrites `-`
        let send_standalone =
            parse(&["parley", "room", "--standalone", "send", "rm_1", "-"]).unwrap();
        assert!(send_standalone.standalone);
        assert!(matches!(
            send_standalone.command,
            Commands::Room {
                action: RoomCommands::Send { stdin: true, .. }
            }
        ));
    }

    #[test]
    fn parse_wave1b_models_stop_and_delete_msg_commands() {
        let models = parse(&["parley", "models", "--refresh", "--vendor", "claude", "--json"]).unwrap();
        assert!(matches!(
            models.command,
            Commands::Models {
                refresh: true,
                vendor: Some(ref v),
                json: true,
            } if v == "claude"
        ));

        let stop_vendor = parse(&["parley", "room", "stop", "rm_1234", "--vendor", "codex"]).unwrap();
        assert!(matches!(
            stop_vendor.command,
            Commands::Room {
                action: RoomCommands::Stop {
                    ref room_id,
                    vendor: Some(ref v),
                    msg_id: None,
                }
            } if room_id == "rm_1234" && v == "codex"
        ));

        let del_msg = parse(&[
            "parley",
            "room",
            "delete-msg",
            "rm_1234",
            "42",
            "--turn",
            "--force",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            del_msg.command,
            Commands::Room {
                action: RoomCommands::DeleteMsg {
                    ref room_id,
                    msg_id: 42,
                    turn: true,
                    force: true,
                    json: true,
                }
            } if room_id == "rm_1234"
        ));
    }

    #[test]
    fn parse_settings_command_and_claude_execution_mode() {
        let get = parse(&["parley", "settings"]).unwrap();
        assert!(matches!(
            get.command,
            Commands::Settings {
                claude_execution_mode: None,
                claude_auto_relay_max_rounds: None,
                claude_autocompact_tokens: None,
                claude_inherit_user_mcp_and_skills: None,
                arbiter_mode: None,
                arbiter_test: false,
                ..
            }
        ));

        let arb = parse(&[
            "parley",
            "settings",
            "--arbiter-mode",
            "cli",
            "--arbiter-cli-vendor",
            "claude",
            "--arbiter-cli-model",
            "haiku",
            "--arbiter-cli-effort",
            "low",
            "--arbiter-timeout-sec",
            "15",
            "--arbiter-test",
        ])
        .unwrap();
        assert!(matches!(
            arb.command,
            Commands::Settings {
                arbiter_mode: Some(ref m),
                arbiter_cli_vendor: Some(ref v),
                arbiter_cli_model: Some(ref model),
                arbiter_cli_effort: Some(ref eff),
                arbiter_timeout_sec: Some(15),
                arbiter_test: true,
                ..
            } if m == "cli" && v == "claude" && model == "haiku" && eff == "low"
        ));
        assert_eq!(parse_arbiter_mode_arg("off").unwrap(), ArbiterMode::Off);
        assert_eq!(parse_arbiter_mode_arg("cli").unwrap(), ArbiterMode::Cli);
        assert_eq!(parse_arbiter_mode_arg("api").unwrap(), ArbiterMode::Api);
        assert!(parse_arbiter_mode_arg("bogus").is_err());
        assert_eq!(
            parse_arbiter_api_provider_arg("openai_compat").unwrap(),
            ArbiterApiProvider::OpenAiCompat
        );
        assert_eq!(
            parse_arbiter_api_provider_arg("gemini").unwrap(),
            ArbiterApiProvider::Gemini
        );
        assert_eq!(
            parse_arbiter_api_provider_arg("anthropic").unwrap(),
            ArbiterApiProvider::Anthropic
        );
        assert!(parse_arbiter_api_provider_arg("unknown").is_err());

        // Switching CLI vendor or API provider without specifying model/base_url leaves those
        // fields `None` so backend `apply_arbiter_update` resets stale defaults cleanly.
        let cli_switch = parse(&[
            "parley",
            "settings",
            "--arbiter-mode",
            "cli",
            "--arbiter-cli-vendor",
            "claude",
        ])
        .unwrap();
        assert!(matches!(
            cli_switch.command,
            Commands::Settings {
                arbiter_mode: Some(ref m),
                arbiter_cli_vendor: Some(ref v),
                arbiter_cli_model: None,
                arbiter_cli_effort: None,
                ..
            } if m == "cli" && v == "claude"
        ));
        let api_switch = parse(&[
            "parley",
            "settings",
            "--arbiter-mode",
            "api",
            "--arbiter-api-provider",
            "gemini",
        ])
        .unwrap();
        assert!(matches!(
            api_switch.command,
            Commands::Settings {
                arbiter_mode: Some(ref m),
                arbiter_api_provider: Some(ref p),
                arbiter_api_base_url: None,
                arbiter_api_model: None,
                ..
            } if m == "api" && p == "gemini"
        ));

        let auto_create =
            parse(&["parley", "room", "create", "--collab-mode", "auto"]).unwrap();
        assert!(matches!(
            auto_create.command,
            Commands::Room {
                action: RoomCommands::Create {
                    collab_mode: Some(ref m),
                    ..
                }
            } if m == "auto"
        ));
        let auto_send = parse(&[
            "parley",
            "room",
            "send",
            "rm_1",
            "--collab-mode",
            "auto",
            "hello",
        ])
        .unwrap();
        assert!(matches!(
            auto_send.command,
            Commands::Room {
                action: RoomCommands::Send {
                    collab_mode: Some(ref m),
                    ..
                }
            } if m == "auto"
        ));

        let upd = parse(&[
            "parley",
            "settings",
            "--claude-execution-mode",
            "interactive_pty",
            "--claude-auto-relay-max-rounds",
            "5",
        ])
        .unwrap();
        assert!(matches!(
            upd.command,
            Commands::Settings {
                claude_execution_mode: Some(ref m),
                claude_auto_relay_max_rounds: Some(5),
                ..
            } if m == "interactive_pty"
        ));

        assert!(parse(&["parley", "settings", "--claude-auto-relay-max-rounds", "0"]).is_ok());
        assert!(parse(&["parley", "settings", "--claude-auto-relay-max-rounds", "21"]).is_err());

        assert_eq!(
            parse_claude_execution_mode_arg("interactive_pty").unwrap(),
            parley_core::config::ClaudeExecutionMode::InteractivePty
        );
        assert_eq!(
            parse_claude_execution_mode_arg("headless_print").unwrap(),
            parley_core::config::ClaudeExecutionMode::HeadlessPrint
        );
        assert!(parse_claude_execution_mode_arg("bogus").is_err());
    }

    #[test]
    fn parse_room_send_images_flag_with_and_without_prompt() {
        let with_prompt = parse(&[
            "parley",
            "room",
            "send",
            "rm_1",
            "-i",
            "shot1.png",
            "--image",
            "dir/shot2.jpg",
            "Compare these",
        ])
        .unwrap();
        match with_prompt.command {
            Commands::Room {
                action:
                    RoomCommands::Send {
                        room_id,
                        prompt,
                        images,
                        ..
                    },
            } => {
                assert_eq!(room_id, "rm_1");
                assert_eq!(prompt.as_deref(), Some("Compare these"));
                assert_eq!(
                    images,
                    vec![PathBuf::from("shot1.png"), PathBuf::from("dir/shot2.jpg")]
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let image_only = parse(&[
            "parley",
            "room",
            "send",
            "rm_2",
            "-i",
            "only.webp",
        ])
        .unwrap();
        match image_only.command {
            Commands::Room {
                action:
                    RoomCommands::Send {
                        room_id,
                        prompt,
                        images,
                        ..
                    },
            } => {
                assert_eq!(room_id, "rm_2");
                assert_eq!(prompt, None);
                assert_eq!(images, vec![PathBuf::from("only.webp")]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn resolve_room_send_prompt_text_with_images_handles_empty_prompt_without_blocking_stdin() {
        assert_eq!(
            resolve_room_send_prompt_text(None, None, false, true).unwrap(),
            ""
        );
        assert_eq!(
            resolve_room_send_prompt_text(Some(""), None, false, true).unwrap(),
            ""
        );
        assert_eq!(
            resolve_room_send_prompt_text(Some("   \t\n "), None, false, true).unwrap(),
            ""
        );
        assert_eq!(
            resolve_room_send_prompt_text(Some("  inspect mockup  "), None, false, true).unwrap(),
            "inspect mockup"
        );
        let prompt_file = std::env::temp_dir().join(format!(
            "parley_cli_img_prompt_test_{}.txt",
            std::process::id()
        ));
        std::fs::write(&prompt_file, "\u{feff}from file\n").unwrap();
        let from_file = resolve_room_send_prompt_text(None, Some(&prompt_file), false, true);
        let _ = std::fs::remove_file(&prompt_file);
        assert_eq!(from_file.unwrap(), "from file");
    }
}
