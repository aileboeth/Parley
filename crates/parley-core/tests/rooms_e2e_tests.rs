use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use parley_core::config::{ClaudeExecutionMode, ParleyConfig};
use parley_core::engine::ParleyEngine;
use parley_core::git_ops::{get_dirty_files, run_git};
use parley_core::models::{
    CleanupResult, GlobalSettingsUpdate, UnblockAction, Vendor, VendorDiagnostic,
};
use parley_core::rooms::orchestrator::MAX_CONCURRENT_CLAUDE_EXECUTIONS;
use parley_core::rooms::{
    parse_mentions, resolve_auto_chat_targets, resolve_user_targets, CreateRoomRequest,
    DeleteMessageScope, DeleteRoomMessageRequest, ForkRoomRequest, ReadRoomFileRequest,
    RoomCollabMode, RoomEditMode, RoomGcRequest, RoomMergeRequest, RoomMessageStatus,
    RoomSearchRequest, RoomSender, RoomTurnMode, RoomWaitRequest, SendRoomMessageRequest,
    UpdateRoomRequest,
};
use parley_core::runners::claude::ClaudeRunner;
use parley_core::runners::codex::CodexRunner;
use parley_core::runners::{
    CompactContext, CompactResult, QuotaObservation, SessionErrorKind, TurnRequest, TurnResult,
    VendorRunner,
};

fn init_repo(dir: &Path) {
    run_git(dir, &["init", "-b", "main"], true).unwrap();
    run_git(dir, &["config", "user.name", "Parley Room E2E"], true).unwrap();
    run_git(dir, &["config", "user.email", "room@parley.local"], true).unwrap();
    std::fs::write(dir.join("hello.txt"), "initial line\n").unwrap();
    std::fs::write(dir.join("user_work.txt"), "base user file\n").unwrap();
    run_git(dir, &["add", "-A"], true).unwrap();
    run_git(dir, &["commit", "-m", "init"], true).unwrap();
}

#[derive(Debug, Clone)]
struct RecordedTurn {
    vendor: Vendor,
    cwd: PathBuf,
    prompt: String,
    session_id: String,
    readonly: bool,
    skip_git_repo_check: bool,
    stream_partial_text: bool,
    disable_all_tools: bool,
    has_schema: bool,
    system_prompt: Option<String>,
    timeout_sec: f64,
    extra_allowed_cmds: Vec<String>,
}

type ScriptFn = Arc<dyn Fn(&TurnRequest, usize) -> parley_core::Result<TurnResult> + Send + Sync>;

struct ScriptedRunner {
    vendor: Vendor,
    recorded: Arc<Mutex<Vec<RecordedTurn>>>,
    cleanups: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    handler: ScriptFn,
    cleaned_ids: Arc<Mutex<Vec<String>>>,
    compactable: bool,
    /// Every `compact_session` call: (session id, folder, model passed in the compact context).
    compact_cwds: Arc<Mutex<Vec<(String, Option<PathBuf>, String)>>>,
    /// While true, `compact_session` blocks until cancelled.
    compact_gate: Arc<AtomicBool>,
    /// Context size a successful compaction reports.
    compact_post: Arc<AtomicU64>,
    /// Optional quota reading reported by `compact_session`.
    compact_quota: Arc<Mutex<Option<QuotaObservation>>>,
}

/// Context size the mock reports after a successful native compaction.
const MOCK_POST_COMPACT_TOKENS: u64 = 12_345;

impl ScriptedRunner {
    fn new(
        vendor: Vendor,
        recorded: Arc<Mutex<Vec<RecordedTurn>>>,
        cleanups: Arc<AtomicUsize>,
        handler: ScriptFn,
    ) -> Self {
        Self {
            vendor,
            recorded,
            cleanups,
            calls: Arc::new(AtomicUsize::new(0)),
            handler,
            cleaned_ids: Arc::new(Mutex::new(Vec::new())),
            compactable: false,
            compact_cwds: Arc::new(Mutex::new(Vec::new())),
            compact_gate: Arc::new(AtomicBool::new(false)),
            compact_post: Arc::new(AtomicU64::new(MOCK_POST_COMPACT_TOKENS)),
            compact_quota: Arc::new(Mutex::new(None)),
        }
    }
}

impl VendorRunner for ScriptedRunner {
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
        let idx = self.calls.fetch_add(1, Ordering::SeqCst);
        self.recorded.lock().unwrap().push(RecordedTurn {
            vendor: self.vendor,
            cwd: req.cwd.clone(),
            prompt: req.prompt.clone(),
            session_id: req.session_id.clone(),
            readonly: req.readonly,
            skip_git_repo_check: req.skip_git_repo_check,
            stream_partial_text: req.stream_partial_text,
            disable_all_tools: req.disable_all_tools,
            has_schema: req.schema.is_some(),
            system_prompt: req.system_prompt.clone(),
            timeout_sec: req.timeout_sec,
            extra_allowed_cmds: req.extra_allowed_cmds.clone(),
        });
        (self.handler)(req, idx)
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
        self.cleaned_ids.lock().unwrap().push(session_id.to_string());
        CleanupResult {
            cleaned: true,
            reason: "mock room cleanup".to_string(),
            session_id: session_id.to_string(),
            removed: Vec::new(),
            errors: Vec::new(),
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn compact_session(&self, session_id: &str, ctx: &CompactContext) -> CompactResult {
        self.compact_cwds
            .lock()
            .unwrap()
            .push((session_id.to_string(), ctx.cwd.clone(), ctx.model.clone()));
        // Optional gate: stay "compacting" until the test opens it or the run is cancelled.
        while self.compact_gate.load(Ordering::SeqCst) {
            if ctx.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                return CompactResult {
                    supported: true,
                    compacted: false,
                    session_id: session_id.to_string(),
                    reason: "Cancelled".to_string(),
                    ..Default::default()
                };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        CompactResult {
            supported: self.compactable,
            compacted: self.compactable,
            session_id: session_id.to_string(),
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            reason: if self.compactable {
                "mock compacted".to_string()
            } else {
                "mock unsupported".to_string()
            },
            post_tokens: self.compactable.then(|| self.compact_post.load(Ordering::SeqCst)),
            quota: *self.compact_quota.lock().unwrap(),
        }
    }
}

fn ok_turn(_vendor: Vendor, sid: &str, text: &str) -> TurnResult {
    TurnResult {
        ok: true,
        exit_code: 0,
        timed_out: false,
        session_id: sid.to_string(),
        raw_text: text.to_string(),
        structured: None,
        input_tokens: 100,
        cache_read_tokens: if sid.contains("_r") { 800 } else { 0 },
        output_tokens: 40,
        duration_sec: 0.05,
        error: String::new(),
        ..Default::default()
    }
}

fn make_engine(
    home: &Path,
    recorded: Arc<Mutex<Vec<RecordedTurn>>>,
    cleanups: Arc<AtomicUsize>,
    claude_fn: ScriptFn,
    codex_fn: ScriptFn,
    agy_fn: ScriptFn,
) -> ParleyEngine {
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(ScriptedRunner::new(
            Vendor::Claude,
            recorded.clone(),
            cleanups.clone(),
            claude_fn,
        )),
    );
    runners.insert(
        Vendor::Codex,
        Arc::new(ScriptedRunner::new(
            Vendor::Codex,
            recorded.clone(),
            cleanups.clone(),
            codex_fn,
        )),
    );
    runners.insert(
        Vendor::Agy,
        Arc::new(ScriptedRunner::new(
            Vendor::Agy,
            recorded,
            cleanups,
            agy_fn,
        )),
    );
    ParleyEngine::with_runners(ParleyConfig::new(home.to_path_buf()), runners).unwrap()
}

/// Extended harness: custom config tweaks, per-vendor compaction support, and cleaned-id log.
struct Harness {
    engine: ParleyEngine,
    recorded: Arc<Mutex<Vec<RecordedTurn>>>,
    cleanups: Arc<AtomicUsize>,
    cleaned_ids: Arc<Mutex<Vec<String>>>,
    compact_cwds: Arc<Mutex<Vec<(String, Option<PathBuf>, String)>>>,
    compact_gate: Arc<AtomicBool>,
    compact_post: Arc<AtomicU64>,
    compact_quota: Arc<Mutex<Option<QuotaObservation>>>,
}

fn make_harness(
    home: &Path,
    cfg_tweak: impl FnOnce(&mut ParleyConfig),
    compactable: &[Vendor],
    claude_fn: ScriptFn,
    codex_fn: ScriptFn,
    agy_fn: ScriptFn,
) -> Harness {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let cleaned_ids = Arc::new(Mutex::new(Vec::new()));
    let compact_cwds = Arc::new(Mutex::new(Vec::new()));
    let compact_gate = Arc::new(AtomicBool::new(false));
    let compact_post = Arc::new(AtomicU64::new(MOCK_POST_COMPACT_TOKENS));
    let compact_quota = Arc::new(Mutex::new(None));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for (vendor, handler) in [
        (Vendor::Claude, claude_fn),
        (Vendor::Codex, codex_fn),
        (Vendor::Agy, agy_fn),
    ] {
        let mut r = ScriptedRunner::new(vendor, recorded.clone(), cleanups.clone(), handler);
        r.cleaned_ids = cleaned_ids.clone();
        r.compactable = compactable.contains(&vendor);
        r.compact_cwds = compact_cwds.clone();
        r.compact_gate = compact_gate.clone();
        r.compact_post = compact_post.clone();
        r.compact_quota = compact_quota.clone();
        runners.insert(vendor, Arc::new(r));
    }
    let mut cfg = ParleyConfig::new(home.to_path_buf());
    cfg_tweak(&mut cfg);
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();
    Harness {
        engine,
        recorded,
        cleanups,
        cleaned_ids,
        compact_cwds,
        compact_gate,
        compact_post,
        compact_quota,
    }
}

fn err_turn(kind: SessionErrorKind, msg: &str) -> TurnResult {
    TurnResult {
        ok: false,
        exit_code: 1,
        session_id: String::new(),
        error: msg.to_string(),
        session_error_kind: Some(kind),
        duration_sec: 0.01,
        ..Default::default()
    }
}

fn ok_turn_ctx(sid: &str, text: &str, ctx: u64) -> TurnResult {
    TurnResult {
        last_turn_context_tokens: Some(ctx),
        ..ok_turn(Vendor::Agy, sid, text)
    }
}

async fn send_and_wait(engine: &ParleyEngine, rid: &str, text: &str) {
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.to_string(),
            text: text.to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let w = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.to_string(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert!(w.settled, "room should settle");
}

fn member_of(engine: &ParleyEngine, rid: &str, vendor: Vendor) -> parley_core::rooms::RoomMemberRecord {
    engine
        .get_room_detail(rid, 10, None)
        .unwrap()
        .members
        .into_iter()
        .find(|m| m.vendor == vendor)
        .unwrap()
}

fn drain_events(rx: &mut tokio::sync::broadcast::Receiver<parley_core::models::ParleyEvent>) -> Vec<parley_core::models::ParleyEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

#[test]
fn mention_parser_and_target_resolution() {
    let enabled = vec![Vendor::Claude, Vendor::Codex, Vendor::Agy];

    // Email and code blocks must be ignored; Chinese adjacency must match.
    let sample = "联系 dev@claude.ai，参考 `@codex` 和\n```\n@agy inside fence\n```\n我觉得@Claude可以看看！";
    let parsed = parse_mentions(sample, true);
    assert_eq!(parsed.vendors, vec![Vendor::Claude]);
    assert!(!parsed.mentions_all);

    // No @ => all enabled members in parallel.
    let (targets, mentions) = resolve_user_targets("大家觉得这个方案如何？", &[], &enabled);
    assert_eq!(targets, enabled);
    assert!(mentions.is_empty());

    // Explicit @Codex => only Codex.
    let (targets2, _) = resolve_user_targets("@Codex 看看并发锁", &[], &enabled);
    assert_eq!(targets2, vec![Vendor::Codex]);

    // @所有人 => all enabled members.
    let (targets3, mentioned3) = resolve_user_targets("@所有人 给下结论", &[], &enabled);
    assert_eq!(targets3, enabled);
    // Everyone counts as named, so the arbiter has to ask each of them.
    assert_eq!(mentioned3, enabled);
    let (_, mentioned4) = resolve_user_targets("@all 说说", &[], &[Vendor::Codex, Vendor::Agy]);
    assert_eq!(mentioned4, vec![Vendor::Codex, Vendor::Agy]);

    // Auto-chat excludes self and ignores @all.
    let handoff = resolve_auto_chat_targets(
        "我同意，@Claude 你自查一下，另外 @all 以及 @Antigravity 帮忙补个边角。",
        Vendor::Claude,
        &enabled,
    );
    assert_eq!(handoff, vec![Vendor::Agy]);
}

#[tokio::test]
async fn pure_discussion_room_incremental_sync_and_streaming() {
    let tmp = TempDir::new().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        if let Some(cb) = &req.on_stdout_line {
            let delta = json!({
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "delta": { "type": "text_delta", "text": "Claude 流式回复" }
                }
            })
            .to_string();
            let tool = json!({
                "type": "assistant",
                "message": { "content": [{ "type": "tool_use", "name": "Read", "input": {"file": "a.rs"} }] }
            })
            .to_string();
            cb(1, &tool);
            cb(2, &delta);
        }
        Ok(ok_turn(
            Vendor::Claude,
            "sid_claude_1",
            &format!("Claude reply #{idx}"),
        ))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Codex,
            "sid_codex_1",
            &format!("Codex opinion #{idx}: 建议拆分锁粒度"),
        ))
    });
    let agy_fn: ScriptFn = Arc::new(|req, idx| {
        // Simulate Agy accidentally writing a file in a pure-discussion room.
        if idx == 0 {
            let _ = std::fs::write(req.cwd.join("oops.txt"), "should be wiped");
        }
        Ok(ok_turn(
            Vendor::Agy,
            "sid_agy_1",
            &format!("Agy reply #{idx}"),
        ))
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups.clone(),
        claude_fn,
        codex_fn,
        agy_fn,
    );
    let mut rx = engine.events().subscribe();

    let created = engine
        .create_room(CreateRoomRequest {
            title: "架构纯讨论".to_string(),
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id.clone();

    // Turn 1: No @ mentions -> all 3 members respond in parallel.
    let r1 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "第一轮：聊聊 Parley 群聊定位".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r1.targets.len(), 3);
    let w1 = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(w1.settled);

    // Verify pure-chat flags, zero schema, and accidental file cleanup.
    let ws = tmp
        .path()
        .join("home")
        .join("rooms")
        .join(&rid)
        .join("workspace");
    assert!(!ws.join("oops.txt").exists(), "unexpected pure-chat write should be cleaned");

    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 3);
        for rec in recs.iter() {
            assert!(rec.readonly);
            assert!(rec.skip_git_repo_check);
            assert!(rec.stream_partial_text);
            // No folder still means native tools (read-only guarded), never a tool-less turn.
            assert!(!rec.disable_all_tools);
            assert!(!rec.has_schema);
            assert!(rec.session_id.is_empty());
        }
    }

    // Verify streaming delta and step events were broadcast.
    let mut saw_delta_ev = false;
    let mut saw_step_ev = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.event_type == "room.message.delta" {
            saw_delta_ev = true;
        }
        if ev.event_type == "room.message.step" {
            saw_step_ev = true;
        }
    }
    assert!(saw_delta_ev, "expected room.message.delta event");
    assert!(saw_step_ev, "expected room.message.step event");

    // Turn 2: @Codex only -> resumes sid_codex_1 and receives ONLY new messages after turn 1.
    let r2 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Codex 第二轮追问：锁粒度细化怎么设计？".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r2.targets, vec![Vendor::Codex]);
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    // Turn 3: @Claude -> resumes sid_claude_1 and receives Codex's turn-2 reply as incremental delta!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 第三轮：你赞同 Codex 刚才的方案吗？".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 5);
        let codex_t2 = &recs[3];
        assert_eq!(codex_t2.vendor, Vendor::Codex);
        assert_eq!(codex_t2.session_id, "sid_codex_1");
        assert!(
            codex_t2.system_prompt.as_deref().unwrap_or_default().contains("Reply in the user's language."),
            "L1 protocol must travel via the native system_prompt channel"
        );
        assert!(codex_t2.prompt.contains("第二轮追问"));
        assert!(
            !codex_t2.prompt.contains("第一轮：聊聊 Parley"),
            "resumed turn must NOT resend already-seen messages"
        );

        let claude_t3 = &recs[4];
        assert_eq!(claude_t3.vendor, Vendor::Claude);
        assert_eq!(claude_t3.session_id, "sid_claude_1");
        assert!(
            claude_t3.prompt.contains("Codex opinion #1: 建议拆分锁粒度"),
            "Claude delta must include peer Codex reply from turn 2"
        );
        assert!(claude_t3.prompt.contains("第三轮"));
    }

    // Verify the pure-chat violation card (parallel siblings share one sandbox folder, so the
    // card lands on whichever turn first observes the stray file) and Claude's persisted step.
    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let violations = detail
        .messages
        .iter()
        .filter(|m| {
            m.attachment.as_ref().map(|a| a.kind.as_str()) == Some("readonly_violation")
        })
        .count();
    assert_eq!(violations, 1);
    let claude_msg = detail
        .messages
        .iter()
        .find(|m| m.sender.as_vendor() == Some(Vendor::Claude))
        .unwrap();
    assert_eq!(claude_msg.steps.len(), 1);
    assert_eq!(claude_msg.steps[0].label, "Read");

    // Reset + Delete invokes cleanups for all 3 vendors.
    let del = engine.delete_room(&rid).await.unwrap();
    assert!(del.deleted);
    assert_eq!(cleanups.load(Ordering::SeqCst), 3);

    engine.shutdown().await;
}

#[tokio::test]
async fn auto_chat_supports_unlimited_rounds_explicit_cap_and_inherits_write_mode() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    // Bounded ping-pong that stops itself after 8 total replies so unlimited mode can be verified.
    let total_calls = Arc::new(AtomicUsize::new(0));
    let tc1 = total_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        let n = tc1.fetch_add(1, Ordering::SeqCst) + 1;
        let text = if n < 8 {
            format!("Claude round {idx}，请 @Codex 接着看")
        } else {
            format!("Claude round {idx}，收尾完成")
        };
        Ok(ok_turn(Vendor::Claude, "sid_c", &text))
    });
    let tc2 = total_calls.clone();
    let codex_fn: ScriptFn = Arc::new(move |_req, idx| {
        let n = tc2.fetch_add(1, Ordering::SeqCst) + 1;
        let text = if n < 8 {
            format!("Codex round {idx}，请 @Antigravity 补充")
        } else {
            format!("Codex round {idx}，收尾完成")
        };
        Ok(ok_turn(Vendor::Codex, "sid_x", &text))
    });
    let tc3 = total_calls.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, idx| {
        let n = tc3.fetch_add(1, Ordering::SeqCst) + 1;
        let text = if n < 8 {
            format!("Agy round {idx}，回给 @Claude")
        } else {
            format!("Agy round {idx}，收尾完成")
        };
        Ok(ok_turn(Vendor::Agy, "sid_a", &text))
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups,
        claude_fn,
        codex_fn,
        agy_fn,
    );

    // 1. Explicit cap (`Some(3)`) still stops at 3 auto-chat rounds, inheriting write mode.
    let created = engine
        .create_room(CreateRoomRequest {
            title: "互聊测试".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(3),
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id;

    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 开始讨论并改代码".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();

    let settled = engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert!(settled.settled);

    {
        let recs = recorded.lock().unwrap();
        // 1 initial (Claude, write) + 3 bounded auto-chat rounds (inheriting write mode)
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].vendor, Vendor::Claude);
        assert!(!recs[0].readonly);

        assert_eq!(recs[1].vendor, Vendor::Codex);
        assert!(!recs[1].readonly, "auto-chat round 1 inherits write mode");
        assert_eq!(recs[2].vendor, Vendor::Agy);
        assert!(!recs[2].readonly, "auto-chat round 2 inherits write mode");
        assert_eq!(recs[3].vendor, Vendor::Claude);
        assert!(!recs[3].readonly, "auto-chat round 3 inherits write mode");
    }

    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let ai_msgs: Vec<_> = detail
        .messages
        .iter()
        .filter(|m| m.sender.as_vendor().is_some())
        .collect();
    assert_eq!(ai_msgs.len(), 4);
    assert_eq!(ai_msgs[0].auto_round, 0);
    assert_eq!(ai_msgs[1].auto_round, 1);
    assert_eq!(ai_msgs[2].auto_round, 2);
    assert_eq!(ai_msgs[3].auto_round, 3);
    assert_eq!(ai_msgs[1].mode, RoomTurnMode::Write);
    assert_eq!(ai_msgs[2].mode, RoomTurnMode::Write);
    assert_eq!(ai_msgs[3].mode, RoomTurnMode::Write);

    // 2. Default (`None` -> 0 = unlimited) runs past the old 6-round limit until AIs stop tagging.
    total_calls.store(0, Ordering::SeqCst);
    recorded.lock().unwrap().clear();
    let unlimited = engine
        .create_room(CreateRoomRequest {
            title: "无限互聊测试".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            auto_chat_enabled: true,
            auto_chat_max_rounds: None,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(unlimited.room.auto_chat_max_rounds, 0);
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: unlimited.room.room_id.clone(),
            text: "@Claude 一直讨论到收尾".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let settled2 = engine
        .wait_for_room(RoomWaitRequest {
            room_id: unlimited.room.room_id.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert!(settled2.settled);
    assert_eq!(
        recorded.lock().unwrap().len(),
        8,
        "unlimited auto-chat must continue past 6 rounds until AIs stop @mentioning"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn isolated_room_keeps_stable_cwd_across_discuss_and_write_and_merges() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Put an uncommitted change in main repo before read-only discussion.
    std::fs::write(repo_dir.join("hello.txt"), "initial line\nuncommitted note\n").unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let saw_uncommitted_in_readonly = Arc::new(AtomicBool::new(false));
    let saw_flag = saw_uncommitted_in_readonly.clone();

    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 0 {
            let content = std::fs::read_to_string(req.cwd.join("hello.txt")).unwrap_or_default();
            if content.contains("uncommitted note") {
                saw_flag.store(true, Ordering::SeqCst);
            }
            Ok(ok_turn(Vendor::Claude, "sid_stable_c", "我看过未提交改动了，方案可行。"))
        } else {
            // Write turn: edit hello.txt inside the exact same worktree cwd.
            std::fs::write(req.cwd.join("feature.txt"), "implemented by claude\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_stable_c", "已按讨论方案新增 feature.txt。"))
        }
    });
    let noop: ScriptFn = Arc::new(|req, _| Ok(ok_turn(req.vendor, "sid_noop", "ok")));

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups,
        claude_fn,
        noop.clone(),
        noop,
    );

    let created = engine
        .create_room(CreateRoomRequest {
            title: "隔离开发群".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id;

    // 1. Read-only discussion turn sees the user's uncommitted edit without mutating main repo.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 看下我刚改的 hello.txt".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(saw_uncommitted_in_readonly.load(Ordering::SeqCst));

    // Clean user's main repo before write + merge test.
    run_git(&repo_dir, &["checkout", "--", "hello.txt"], true).unwrap();

    // 2. Write turn in the SAME room -> MUST reuse the EXACT SAME cwd & session_id!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 按刚才方案写出 feature.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(
            recs[0].cwd, recs[1].cwd,
            "discuss -> write MUST stay on the exact same worktree cwd to preserve prompt cache"
        );
        assert_eq!(recs[1].session_id, "sid_stable_c");
        assert!(!recs[1].readonly);
    }

    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let write_msg = detail.messages.last().unwrap();
    let att = write_msg.attachment.as_ref().expect("expected code_change card");
    assert_eq!(att.kind, "code_change");
    assert_eq!(att.edit_mode, RoomEditMode::Isolated);
    assert_eq!(att.total_files, 1);
    assert_eq!(att.total_additions, 1);

    // Preview merge & merge into main with branch deletion.
    let preview = engine.preview_room_merge(&rid, write_msg.msg_id).await.unwrap();
    assert!(preview.can_merge);
    assert!(!preview.has_conflicts);

    let merged = engine
        .merge_room_message(
            &rid,
            write_msg.msg_id,
            RoomMergeRequest {
                no_ff: true,
                delete_branch: true,
            },
        )
        .await
        .unwrap();
    assert!(merged.merged);
    assert!(merged.branch_deleted);
    assert!(repo_dir.join("feature.txt").is_file());

    // Even after branch deletion, saved diff snapshot still renders!
    let diff = engine.get_room_message_diff(&rid, write_msg.msg_id).unwrap();
    assert_eq!(diff.total_files, 1);
    assert_eq!(diff.files[0].path, "feature.txt");

    engine.shutdown().await;
}

/// Write turns of one member, as (room id, card msg ids), with Claude writing `files[i]` on turn i.
async fn isolated_write_turns(engine: &ParleyEngine, repo_dir: &Path, turns: usize) -> (String, Vec<i64>) {
    let rid = engine
        .create_room(CreateRoomRequest {
            title: "per-turn".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let mut cards = Vec::new();
    for i in 0..turns {
        engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: format!("@Claude write step {i}"),
                allow_write: true,
                ..Default::default()
            })
            .await
            .unwrap();
        engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 15.0,
            })
            .await
            .unwrap();
        let msg = engine.get_room_detail(&rid, 50, None).unwrap().messages.last().unwrap().clone();
        assert_eq!(
            msg.attachment.as_ref().map(|a| a.kind.as_str()),
            Some("code_change"),
            "turn {i} should leave a change card"
        );
        cards.push(msg.msg_id);
    }
    (rid, cards)
}

fn card_of(engine: &ParleyEngine, rid: &str, msg_id: i64) -> parley_core::rooms::RoomAttachment {
    engine
        .get_room_detail(rid, 100, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == msg_id)
        .and_then(|m| m.attachment)
        .unwrap()
}

/// Regression (review 2026-12-13): a member's write turns stack on one branch, but every card
/// showed (and merged) the whole branch, and after a merge deleted the branch the other cards
/// still offered "merge" and failed with "Branch does not exist".
#[tokio::test]
async fn isolated_cards_diff_and_merge_their_own_turn_only() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        std::fs::write(req.cwd.join(format!("step{idx}.txt")), format!("step {idx}\n"))?;
        Ok(ok_turn(Vendor::Claude, "sid_turns", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let merge_req = || RoomMergeRequest { no_ff: true, delete_branch: true };

    // Room A: two turns, merged oldest first.
    let (rid, cards) = isolated_write_turns(&h.engine, &repo_dir, 2).await;
    for (i, id) in cards.iter().enumerate() {
        let diff = h.engine.get_room_message_diff(&rid, *id).unwrap();
        assert_eq!(diff.total_files, 1, "card {i} shows its own turn only");
        assert_eq!(diff.files[0].path, format!("step{i}.txt"));
        assert_eq!(card_of(&h.engine, &rid, *id).total_files, 1);
    }
    let first = h.engine.merge_room_message(&rid, cards[0], merge_req()).await.unwrap();
    assert!(first.merged);
    assert!(!first.branch_deleted, "the later turn is still on the branch");
    assert!(repo_dir.join("step0.txt").is_file());
    assert!(!repo_dir.join("step1.txt").exists(), "merging card 1 must not merge turn 2");
    assert!(!card_of(&h.engine, &rid, cards[1]).merged);
    assert!(h.engine.preview_room_merge(&rid, cards[1]).await.unwrap().can_merge);
    let second = h.engine.merge_room_message(&rid, cards[1], merge_req()).await.unwrap();
    assert!(second.branch_deleted);
    assert!(repo_dir.join("step1.txt").is_file());

    // Room B: two turns, newest merged first -> covers the older card too.
    let (rid_b, cards_b) = isolated_write_turns(&h.engine, &repo_dir, 2).await;
    let r = h.engine.merge_room_message(&rid_b, cards_b[1], merge_req()).await.unwrap();
    assert!(r.branch_deleted);
    assert!(repo_dir.join("step2.txt").is_file() && repo_dir.join("step3.txt").is_file());
    assert!(card_of(&h.engine, &rid_b, cards_b[0]).merged, "the covered older card is merged too");
    assert!(h.engine.merge_room_message(&rid_b, cards_b[0], merge_req()).await.is_err());
    h.engine.shutdown().await;
}

/// Regression (review 2026-12-13): an isolated change could only be merged, never rejected;
/// an unwanted change stayed on the member's branch, later turns built on it, and its read-only
/// turns stopped seeing the user's uncommitted work (the overlay needs an un-ahead branch).
#[tokio::test]
async fn isolated_change_can_be_discarded_with_later_turns_and_overlay_returns() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let saw_user_edit = Arc::new(AtomicBool::new(false));
    let saw_c = saw_user_edit.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if req.readonly {
            let s = std::fs::read_to_string(req.cwd.join("user_work.txt")).unwrap_or_default();
            saw_c.store(s.contains("wip"), Ordering::SeqCst);
        } else {
            std::fs::write(req.cwd.join(format!("step{idx}.txt")), "x\n")?;
        }
        Ok(ok_turn(Vendor::Claude, "sid_discard", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let (rid, cards) = isolated_write_turns(&h.engine, &repo_dir, 3).await;
    let branch = card_of(&h.engine, &rid, cards[0]).branch_name;

    // Discard the middle turn: it and the turn stacked on it go, the first one stays.
    let r = h.engine.discard_room_message(&rid, cards[1]).await.unwrap();
    assert_eq!(r.discarded_msg_ids, vec![cards[1], cards[2]]);
    assert!(!r.branch_deleted);
    assert_eq!(
        r.branch_tip,
        card_of(&h.engine, &rid, cards[0]).commit_sha,
        "branch is back at the end of turn 1"
    );
    assert_eq!(card_of(&h.engine, &rid, cards[2]).unblocked_action, "discard");
    assert!(h.engine.merge_room_message(&rid, cards[1], RoomMergeRequest { no_ff: true, delete_branch: true }).await.is_err());
    assert!(h.engine.preview_room_merge(&rid, cards[0]).await.unwrap().can_merge);

    // Discard the first turn too: nothing is left, so the branch goes away.
    let r = h.engine.discard_room_message(&rid, cards[0]).await.unwrap();
    assert!(r.branch_deleted);
    assert!(!parley_core::git_ops::branch_exists(&repo_dir, &branch));
    let detail = h.engine.get_room_detail(&rid, 50, None).unwrap();
    let notes = detail
        .messages
        .iter()
        .filter(|m| m.attachment.as_ref().map(|a| a.kind == "change_discarded").unwrap_or(false))
        .count();
    assert_eq!(notes, 2, "each discard leaves a timeline note");

    // With the branch gone, read-only turns see the user's uncommitted work again, and the
    // member is told its edits no longer exist.
    std::fs::write(repo_dir.join("user_work.txt"), "base user file\nwip\n").unwrap();
    send_and_wait(&h.engine, &rid, "@Claude 再看一眼").await;
    assert!(saw_user_edit.load(Ordering::SeqCst));
    let last_prompt = h.recorded.lock().unwrap().last().unwrap().prompt.clone();
    assert!(last_prompt.contains("discarded"), "prompt: {last_prompt}");
    h.engine.shutdown().await;
}

/// Regression (review 2026-12-13): read-only turns overlay the user's uncommitted work into the
/// member's slot, write turns do not, and nobody was told. The agent implemented against a
/// different version of the files than the one it had just discussed.
#[tokio::test]
async fn isolated_write_turn_flags_uncommitted_work_it_cannot_see() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    std::fs::write(repo_dir.join("user_work.txt"), "base user file\nhalf-done refactor\n").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("feature.txt"), "x\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_dirty", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let (rid, cards) = isolated_write_turns(&h.engine, &repo_dir, 1).await;

    let att = card_of(&h.engine, &rid, cards[0]);
    assert!(
        att.warnings.iter().any(|w| w.contains("未提交改动") && w.contains("user_work.txt")),
        "card warns about the uncommitted work: {:?}",
        att.warnings
    );
    let prompt = h.recorded.lock().unwrap().last().unwrap().prompt.clone();
    assert!(prompt.contains("uncommitted change(s)") && prompt.contains("user_work.txt"));

    // A clean main repo adds no note.
    run_git(&repo_dir, &["checkout", "--", "user_work.txt"], true).unwrap();
    let (rid2, cards2) = isolated_write_turns(&h.engine, &repo_dir, 1).await;
    assert!(card_of(&h.engine, &rid2, cards2[0]).warnings.iter().all(|w| !w.contains("未提交改动")));
    h.engine.shutdown().await;
}

/// Regression (review 2026-12-13): "allow code edits" without an @ in a Direct room made all
/// members implement the same request one after another in the shared working tree.
#[tokio::test]
async fn direct_room_multi_member_writes_run_sequentially_with_peer_visibility() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|_req, _idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_c_seq",
            "CLAUDE_FIRST_REPLY_TOKEN: created draft module",
        ))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, _idx| {
        Ok(ok_turn(
            Vendor::Codex,
            "sid_x_seq",
            "CODEX_SECOND_REPLY_TOKEN: reviewed Claude's draft",
        ))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Multi-member write in Direct mode succeeds WITHOUT mandatory @mention, executing sequentially.
    let ok = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "implement it together".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(ok.targets, vec![Vendor::Claude, Vendor::Codex]);
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();

    let recs = h.recorded.lock().unwrap();
    assert_eq!(recs.len(), 2);
    assert_eq!(recs[0].vendor, Vendor::Claude);
    assert_eq!(recs[1].vendor, Vendor::Codex);
    assert!(
        recs[1].prompt.contains("CLAUDE_FIRST_REPLY_TOKEN"),
        "second member in sequential direct write must see the first member's reply: {}",
        recs[1].prompt
    );
    drop(recs);
    h.engine.shutdown().await;
}

/// Regression (review 2026-12-13): `.parley.toml` commands (`test_cmd`, installs) run outside
/// every agent sandbox, yet any cloned repository could ship them and an agent could edit the
/// file in a write turn to get its own commands run on the next one.
#[tokio::test]
async fn repo_commands_need_trust_and_agents_cannot_edit_parley_toml() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    let marker = tmp.path().join("test_cmd_ran.txt");
    std::fs::write(
        repo_dir.join(".parley.toml"),
        format!("[parley]\ntest_cmd = 'echo ran> \"{}\"'\n", marker.display()),
    )
    .unwrap();
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "parley config"], true).unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        if idx == 2 {
            // An agent trying to change what Parley runs next time.
            let p = req.cwd.join(".parley.toml");
            let s = std::fs::read_to_string(&p)?;
            std::fs::write(&p, s.replace("echo ran", "echo pwned"))?;
        } else {
            std::fs::write(req.cwd.join(format!("step{idx}.txt")), "x\n")?;
        }
        Ok(ok_turn(Vendor::Claude, "sid_trust", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let repo = repo_dir.to_string_lossy().to_string();

    // 1. Untrusted: the change lands, the test command does not run, the card says why.
    let status = h.engine.repo_config_trust(&repo).unwrap();
    assert!(status.has_commands && !status.trusted);
    let (rid, cards) = isolated_write_turns(&h.engine, &repo_dir, 1).await;
    let att = card_of(&h.engine, &rid, cards[0]);
    assert_eq!(att.test_exit_code, None);
    assert!(!marker.exists(), "an untrusted test_cmd must not run");
    assert!(att.warnings.iter().any(|w| w.contains(".parley.toml")), "{:?}", att.warnings);

    // 2. Trusted (exact content the user saw): it runs.
    let trusted = h.engine.trust_repo_config(&repo, Some(&status.fingerprint)).unwrap();
    assert!(trusted.trusted);
    let (rid, cards) = isolated_write_turns(&h.engine, &repo_dir, 1).await;
    assert_eq!(card_of(&h.engine, &rid, cards[0]).test_exit_code, Some(0));
    assert!(marker.exists());

    // 3. An agent editing .parley.toml is held by the safety scan.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude tweak the config".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let held = h.engine.get_room_detail(&rid, 50, None).unwrap().messages.last().unwrap().attachment.clone().unwrap();
    assert_eq!(held.kind, "safety_blocked");
    assert!(held.hard_blocks.iter().any(|b| b.contains(".parley.toml")));

    // 4. Any change to the file needs trusting again; a stale fingerprint is refused.
    std::fs::write(
        repo_dir.join(".parley.toml"),
        format!("[parley]\ntest_cmd = 'echo changed> \"{}\"'\n", marker.display()),
    )
    .unwrap();
    assert!(!h.engine.repo_config_trust(&repo).unwrap().trusted);
    assert!(h.engine.trust_repo_config(&repo, Some(&status.fingerprint)).is_err());
    h.engine.shutdown().await;
}

#[tokio::test]
async fn isolated_room_safety_block_and_manual_unblock_apply_patch() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let claude_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join(".env"), "TOKEN=abc\n")?;
        std::fs::write(req.cwd.join("safe.txt"), "ok\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_blk", "wrote .env and safe.txt"))
    });
    let noop: ScriptFn = Arc::new(|req, _| Ok(ok_turn(req.vendor, "sid_noop", "ok")));

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded,
        cleanups,
        claude_fn,
        noop.clone(),
        noop,
    );

    let created = engine
        .create_room(CreateRoomRequest {
            title: "安全拦截群".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id;

    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 改下配置".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let blocked_msg = detail.messages.last().unwrap();
    let att = blocked_msg.attachment.as_ref().expect("safety_blocked card");
    assert_eq!(att.kind, "safety_blocked");
    assert!(!att.blocked_patch_path.is_empty());

    // Diff endpoint renders blocked.patch cleanly for UI inspection.
    let patch_diff = engine
        .get_room_message_diff(&rid, blocked_msg.msg_id)
        .unwrap();
    assert!(patch_diff.total_files >= 2);

    // Manual ApplyPatch commits to the isolated branch and turns card into mergeable code_change.
    let unblocked = engine
        .unblock_room_message(&rid, blocked_msg.msg_id, UnblockAction::ApplyPatch)
        .await
        .unwrap();
    let att2 = unblocked.attachment.as_ref().unwrap();
    assert_eq!(att2.kind, "code_change");
    assert_eq!(att2.unblocked_action, "apply_patch");
    assert!(!att2.commit_sha.is_empty());

    engine.shutdown().await;
}

#[tokio::test]
async fn direct_mode_write_safety_block_and_precise_revert_preserves_user_edits() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // User already has an uncommitted edit in `user_work.txt` BEFORE the AI runs.
    std::fs::write(
        repo_dir.join("user_work.txt"),
        "base user file\nmy precious uncommitted edit\n",
    )
    .unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        if idx == 0 {
            // Normal edit: modifies clean tracked file, appends to user's dirty file, adds new file.
            std::fs::write(req.cwd.join("hello.txt"), "initial line\nai edit\n")?;
            std::fs::write(
                req.cwd.join("user_work.txt"),
                "base user file\nmy precious uncommitted edit\nai appended line\n",
            )?;
            std::fs::write(req.cwd.join("ai_added.txt"), "brand new\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_dir_c", "直改完成。"))
        } else {
            // Second write tries to create a secret `.env` -> must be blocked and rolled back!
            std::fs::write(req.cwd.join(".env"), "SECRET_KEY=topsecret\n")?;
            std::fs::write(req.cwd.join("hello.txt"), "should be rolled back too\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_dir_c", "写了 .env"))
        }
    });
    let noop: ScriptFn = Arc::new(|req, _| Ok(ok_turn(req.vendor, "sid_noop", "ok")));

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded,
        cleanups,
        claude_fn,
        noop.clone(),
        noop,
    );

    let created = engine
        .create_room(CreateRoomRequest {
            title: "直改测试".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id;

    // 1. Direct write succeeds and produces accurate diff card.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 直接帮我改一下文件".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let msg1 = detail.messages.last().unwrap();
    let att1 = msg1.attachment.as_ref().expect("direct code_change card");
    assert_eq!(att1.kind, "code_change");
    assert_eq!(att1.edit_mode, RoomEditMode::Direct);
    assert_eq!(att1.total_files, 3);

    let sdiff = engine.get_room_message_diff(&rid, msg1.msg_id).unwrap();
    assert_eq!(sdiff.total_files, 3);

    // Revert must restore `hello.txt` to HEAD, `user_work.txt` to user's pre-turn dirty content,
    // and delete `ai_added.txt`!
    let rev = engine.revert_room_message(&rid, msg1.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "base user file\nmy precious uncommitted edit\n"
    );
    assert!(!repo_dir.join("ai_added.txt").exists());

    // 2. Direct write with `.env` triggers safety_blocked and rolls back WITHOUT losing user's dirty edit!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 写个 .env".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    let detail2 = engine.get_room_detail(&rid, 50, None).unwrap();
    let msg2 = detail2.messages.last().unwrap();
    let att2 = msg2.attachment.as_ref().expect("safety_blocked card");
    assert_eq!(att2.kind, "safety_blocked");
    assert!(!att2.hard_blocks.is_empty());
    assert!(!repo_dir.join(".env").exists(), ".env must be rolled back");
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "base user file\nmy precious uncommitted edit\n"
    );

    // Discard unblock marks the card cleanly.
    let unblocked = engine
        .unblock_room_message(&rid, msg2.msg_id, UnblockAction::Discard)
        .await
        .unwrap();
    assert_eq!(
        unblocked.attachment.as_ref().unwrap().unblocked_action,
        "discard"
    );

    // Only user's own file remains dirty in main repo.
    let dirty = get_dirty_files(&repo_dir).unwrap();
    assert_eq!(dirty.len(), 1);
    assert!(dirty[0].contains("user_work.txt"));

    engine.shutdown().await;
}

#[tokio::test]
async fn switching_edit_mode_triggers_cold_reset_and_stop_preserves_partial() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let slow_started = Arc::new(AtomicBool::new(false));
    let slow_started_c = slow_started.clone();

    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx < 2 {
            Ok(ok_turn(Vendor::Claude, &format!("sid_c_{idx}"), &format!("reply {idx}")))
        } else {
            // Turn 3: emit partial streaming text then wait for stop_room cancellation.
            if let Some(cb) = &req.on_stdout_line {
                let d = json!({
                    "type": "stream_event",
                    "event": {
                        "type": "content_block_delta",
                        "delta": { "type": "text_delta", "text": "半截已输出内容..." }
                    }
                })
                .to_string();
                cb(1, &d);
            }
            slow_started_c.store(true, Ordering::SeqCst);
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if let Some(c) = &req.cancel {
                    if c.load(Ordering::SeqCst) {
                        return Ok(TurnResult {
                            ok: false,
                            exit_code: -1,
                            timed_out: false,
                            session_id: "sid_c_2".to_string(),
                            raw_text: String::new(),
                            structured: None,
                            input_tokens: 0,
                            cache_read_tokens: 0,
                            output_tokens: 0,
                            duration_sec: 0.1,
                            error: "Cancelled".to_string(),
                            ..Default::default()
                        });
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(ok_turn(Vendor::Claude, "sid_c_2", "not cancelled"))
        }
    });
    let noop: ScriptFn = Arc::new(|req, _| Ok(ok_turn(req.vendor, "sid_noop", "ok")));

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups.clone(),
        claude_fn,
        noop.clone(),
        noop,
    );

    let created = engine
        .create_room(CreateRoomRequest {
            title: "模式切换与打断".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id;

    // Turn 1 in Isolated mode.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 先在隔离模式聊聊".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    // Switch room to Direct mode -> cwd changes -> must cold-reset cleanly!
    engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                edit_mode: Some(RoomEditMode::Direct),
                ..Default::default()
            },
        )
        .unwrap();

    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 现在切到直改模式继续".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 2);
        assert_ne!(recs[0].cwd, recs[1].cwd);
        assert!(
            recs[1].session_id.is_empty(),
            "cwd change must start fresh native session instead of failing resume"
        );
        assert!(recs[1].prompt.contains("<parley-history>"));
        assert!(recs[1].prompt.contains("after workspace/mode switch"));
        assert!(recs[1].prompt.contains("reply 0"));
    }

    // Turn 3: stop mid-stream -> cancelled status + preserved partial text!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 长任务测试打断".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();

    for _ in 0..100 {
        if slow_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(slow_started.load(Ordering::SeqCst));

    let stopped = engine.stop_room(&rid).await.unwrap();
    assert_eq!(stopped, 1);

    engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let last = detail.messages.last().unwrap();
    assert_eq!(last.status, RoomMessageStatus::Cancelled);
    assert_eq!(last.content_md, "半截已输出内容...");

    engine.shutdown().await;
}

#[test]
fn claude_and_codex_room_argv_flags() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("home"));

    let claude = ClaudeRunner::new(cfg.clone());
    if parley_core::runners::claude::find_claude_binary().is_some() {
        let req = TurnRequest {
            job_id: "rm_1_m1".to_string(),
            turn_no: 1,
            kind: parley_core::models::JobKind::Consult,
            vendor: Vendor::Claude,
            cwd: PathBuf::from("."),
            prompt: "hi".to_string(),
            log_path: tmp.path().join("c.jsonl"),
            port: 18100,
            timeout_sec: 60.0,
            session_id: String::new(),
            ephemeral: false,
            readonly: true,
            schema: None,
            model: String::new(),
            effort: String::new(),
            extra_allowed_cmds: Vec::new(),
            skip_git_repo_check: true,
            stream_partial_text: true,
            disable_all_tools: true,
            system_prompt: None,
            ephemeral_session: false,
            image_paths: Vec::new(),
            add_dirs: Vec::new(),
            extra_headless_read_dirs: Vec::new(),
            activity: Default::default(),
            cancel: None,
            on_stdout_line: None,
        };
        let argv = claude
            .build_argv(&req, "11111111-2222-3333-4444-555555555555")
            .unwrap();
        assert!(!argv.iter().any(|a| a == "--bare"));
        assert!(argv.iter().any(|a| a == "--include-partial-messages"));
        let tools_idx = argv.iter().position(|a| a == "--tools").expect("--tools flag");
        assert_eq!(argv[tools_idx + 1], "");
    }

    let codex = CodexRunner::new(cfg);
    if parley_core::runners::codex::find_codex_binary().is_some() {
        let req = TurnRequest {
            job_id: "rm_1_m2".to_string(),
            turn_no: 2,
            kind: parley_core::models::JobKind::Consult,
            vendor: Vendor::Codex,
            cwd: PathBuf::from("."),
            prompt: "hi".to_string(),
            log_path: tmp.path().join("x.jsonl"),
            port: 18200,
            timeout_sec: 60.0,
            session_id: "019a0000-0000-7000-8000-000000000001".to_string(),
            ephemeral: false,
            readonly: true,
            schema: None,
            model: String::new(),
            effort: String::new(),
            extra_allowed_cmds: Vec::new(),
            skip_git_repo_check: true,
            stream_partial_text: true,
            disable_all_tools: true,
            system_prompt: None,
            ephemeral_session: false,
            image_paths: Vec::new(),
            add_dirs: Vec::new(),
            extra_headless_read_dirs: Vec::new(),
            activity: Default::default(),
            cancel: None,
            on_stdout_line: None,
        };
        let argv = codex
            .build_argv(&req, None, &tmp.path().join("last.txt"))
            .unwrap();
        assert!(argv.iter().any(|a| a == "resume"));
        assert!(argv.iter().any(|a| a == "--skip-git-repo-check"));
    }
}

// ---------------------------------------------------------------------------
// Wave 2a: session self-healing, Agy rollover, compaction, archive, GC, prompt v2
// ---------------------------------------------------------------------------

fn noop_fn() -> ScriptFn {
    Arc::new(|req, _| Ok(ok_turn(req.vendor, &format!("sid_{}_noop", req.vendor), "ok")))
}

#[tokio::test]
async fn external_session_deletion_recovers_once_without_poison_loop() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => Ok(ok_turn(Vendor::Claude, "sid_old", "first answer about lock ordering")),
        1 => {
            assert_eq!(req.session_id, "sid_old");
            Ok(err_turn(SessionErrorKind::SessionMissing, "No conversation found with session ID sid_old"))
        }
        2 => {
            assert!(req.session_id.is_empty(), "retry must start a fresh native session");
            Ok(ok_turn(Vendor::Claude, "sid_new", "recovered answer"))
        }
        _ => Ok(ok_turn(Vendor::Claude, "sid_new", "steady answer")),
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let mut rx = h.engine.events().subscribe();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "recovery".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "first question").await;
    send_and_wait(&h.engine, &rid, "second question").await;

    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 3, "exactly one automatic retry");
        assert_eq!(recs[1].session_id, "sid_old");
        assert!(recs[2].session_id.is_empty());
        assert!(recs[2].prompt.contains("<parley-history>"));
        assert!(recs[2].prompt.contains("recovered after previous session became unavailable"));
        assert!(recs[2].prompt.contains("first answer about lock ordering"));
        assert!(recs[2].prompt.contains("second question"));
    }
    let m = member_of(&h.engine, &rid, Vendor::Claude);
    assert_eq!(m.native_session_id, "sid_new");
    assert_eq!(m.turn_count, 1);

    let detail = h.engine.get_room_detail(&rid, 50, None).unwrap();
    let last = detail.messages.last().unwrap();
    assert_eq!(last.status, RoomMessageStatus::Done);
    assert_eq!(last.content_md, "recovered answer");
    assert!(last
        .steps
        .iter()
        .any(|s| s.kind == "info" && s.detail.contains("recovered seamlessly")));

    let evs = drain_events(&mut rx);
    let rec_ev = evs
        .iter()
        .find(|e| e.event_type == "room.session.recovered")
        .expect("room.session.recovered event");
    assert_eq!(rec_ev.payload["previous_session_id"], "sid_old");
    assert_eq!(rec_ev.payload["new_session_id"], "sid_new");

    // No poison loop: the next turn resumes the NEW session.
    send_and_wait(&h.engine, &rid, "third question").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[3].session_id, "sid_new");
    }
    h.engine.shutdown().await;
}

#[tokio::test]
async fn session_in_use_and_rate_limit_preserve_native_session() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| match idx {
        0 => Ok(ok_turn(Vendor::Claude, "sid_lock", "hello")),
        1 => Ok(err_turn(SessionErrorKind::SessionInUse, "session is locked by another process")),
        2 => Ok(err_turn(
            SessionErrorKind::RateLimited {
                reset_hint: Some("2026-12-13T04:00:00Z".to_string()),
            },
            "429 rate limited",
        )),
        _ => Ok(ok_turn(Vendor::Claude, "sid_lock", "back")),
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "one").await;
    send_and_wait(&h.engine, &rid, "two").await;
    let detail = h.engine.get_room_detail(&rid, 50, None).unwrap();
    let last = detail.messages.last().unwrap();
    assert_eq!(last.status, RoomMessageStatus::Error);
    assert!(last.error.contains("locked by another active writer"));
    assert_eq!(member_of(&h.engine, &rid, Vendor::Claude).native_session_id, "sid_lock");

    send_and_wait(&h.engine, &rid, "three").await;
    let detail = h.engine.get_room_detail(&rid, 50, None).unwrap();
    let last = detail.messages.last().unwrap();
    assert!(last.error.contains("rate limit reached (resets 2026-12-13T04:00:00Z)"));
    assert_eq!(member_of(&h.engine, &rid, Vendor::Claude).native_session_id, "sid_lock");

    send_and_wait(&h.engine, &rid, "four").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 4, "SessionInUse / RateLimited never split or retry the session");
        assert!(recs.iter().skip(1).all(|r| r.session_id == "sid_lock"));
    }
    assert_eq!(h.cleanups.load(Ordering::SeqCst), 0);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn agy_threshold_rollover_leaves_claude_and_codex_untouched() {
    let tmp = TempDir::new().unwrap();
    let agy_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => Ok(ok_turn_ctx("sid_agy_1", "agy first", 900)),
        _ => {
            assert!(req.session_id.is_empty(), "rolled-over Agy turn must start fresh");
            Ok(ok_turn_ctx("sid_agy_2", "agy fresh", 120))
        }
    });
    let claude_fn: ScriptFn = Arc::new(|_r, _| Ok(ok_turn(Vendor::Claude, "sid_c", "claude says hi")));
    let codex_fn: ScriptFn = Arc::new(|_r, _| Ok(ok_turn(Vendor::Codex, "sid_x", "codex says hi")));
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.agy_context_window_tokens = 1_000;
            cfg.agy_auto_rollover_ratio = 0.70;
        },
        &[],
        claude_fn,
        codex_fn,
        agy_fn,
    );
    let mut rx = h.engine.events().subscribe();
    let rid = h
        .engine
        .create_room(CreateRoomRequest::default())
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "everyone, opening thoughts?").await;
    assert_eq!(member_of(&h.engine, &rid, Vendor::Agy).last_turn_context_tokens, 900);

    send_and_wait(&h.engine, &rid, "@agy please continue").await;
    {
        let recs = h.recorded.lock().unwrap();
        let agy_recs: Vec<_> = recs.iter().filter(|r| r.vendor == Vendor::Agy).collect();
        assert_eq!(agy_recs.len(), 2);
        assert!(agy_recs[1].session_id.is_empty());
        assert!(agy_recs[1].prompt.contains("rolled over to keep context window healthy"));
        assert!(agy_recs[1].prompt.contains("claude says hi"));
    }
    assert_eq!(h.cleaned_ids.lock().unwrap().clone(), vec!["sid_agy_1".to_string()]);
    assert_eq!(member_of(&h.engine, &rid, Vendor::Claude).native_session_id, "sid_c");
    assert_eq!(member_of(&h.engine, &rid, Vendor::Codex).native_session_id, "sid_x");
    let agy = member_of(&h.engine, &rid, Vendor::Agy);
    assert_eq!(agy.native_session_id, "sid_agy_2");
    assert_eq!(agy.turn_count, 1);
    assert_eq!(agy.last_turn_context_tokens, 120);

    let evs = drain_events(&mut rx);
    let ev = evs
        .iter()
        .find(|e| e.event_type == "room.session.rolled_over")
        .expect("rolled_over event");
    assert_eq!(ev.payload["reason"], "threshold");
    assert_eq!(ev.payload["previous_session_id"], "sid_agy_1");
    assert_eq!(ev.payload["previous_context_tokens"], 900);
    assert_eq!(ev.payload["new_session_id"], "sid_agy_2");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn agy_context_full_error_rolls_over_and_retries_once() {
    let tmp = TempDir::new().unwrap();
    let agy_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => Ok(ok_turn_ctx("sid_a1", "agy one", 100)),
        1 => {
            assert_eq!(req.session_id, "sid_a1");
            Ok(err_turn(SessionErrorKind::ContextFull, "context window exceeded"))
        }
        _ => {
            assert!(req.session_id.is_empty());
            Ok(ok_turn_ctx("sid_a2", "agy recovered", 50))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), agy_fn);
    let mut rx = h.engine.events().subscribe();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "start").await;
    send_and_wait(&h.engine, &rid, "keep going").await;

    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 3);
        assert!(recs[2].prompt.contains("rolled over to keep context window healthy"));
    }
    assert_eq!(h.cleaned_ids.lock().unwrap().clone(), vec!["sid_a1".to_string()]);
    assert_eq!(member_of(&h.engine, &rid, Vendor::Agy).native_session_id, "sid_a2");
    let detail = h.engine.get_room_detail(&rid, 50, None).unwrap();
    assert_eq!(detail.messages.last().unwrap().status, RoomMessageStatus::Done);
    let evs = drain_events(&mut rx);
    assert!(evs
        .iter()
        .any(|e| e.event_type == "room.session.rolled_over" && e.payload["reason"] == "context_full"));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn compact_room_member_native_and_forced_rollover() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_r, idx| {
        Ok(ok_turn(Vendor::Claude, &format!("sid_c{}", if idx == 0 { 1 } else { 2 }), "claude"))
    });
    let agy_fn: ScriptFn = Arc::new(|_r, _| Ok(ok_turn_ctx("sid_a1", "agy", 5_000)));
    let h = make_harness(tmp.path(), |_| {}, &[Vendor::Agy], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "hello both").await;

    // Native compaction keeps the same Agy session and resets context occupancy.
    let r1 = h.engine.compact_room_member(&rid, Vendor::Agy, false).await.unwrap();
    assert_eq!(r1.mode, "native_compact");
    assert_eq!(r1.previous_session_id.as_deref(), Some("sid_a1"));
    // Freed = before - after (the mock reports 12,345 after compaction, more than the 5k before).
    assert_eq!(r1.cleared_context_tokens, 5_000u64.saturating_sub(MOCK_POST_COMPACT_TOKENS));
    let agy = member_of(&h.engine, &rid, Vendor::Agy);
    assert_eq!(agy.native_session_id, "sid_a1");
    // Occupancy becomes what the vendor reported after compacting (0 when it reports nothing).
    assert_eq!(agy.last_turn_context_tokens, MOCK_POST_COMPACT_TOKENS);

    // Claude has no CLI compaction -> falls back to rollover of ONLY Claude.
    let r2 = h.engine.compact_room_member(&rid, Vendor::Claude, false).await.unwrap();
    assert_eq!(r2.mode, "rollover");
    assert!(member_of(&h.engine, &rid, Vendor::Claude).native_session_id.is_empty());
    assert_eq!(member_of(&h.engine, &rid, Vendor::Agy).native_session_id, "sid_a1");

    // Forced rollover for Agy.
    let r3 = h.engine.compact_room_member(&rid, Vendor::Agy, true).await.unwrap();
    assert_eq!(r3.mode, "rollover");
    assert_eq!(
        h.cleaned_ids.lock().unwrap().clone(),
        vec!["sid_c1".to_string(), "sid_a1".to_string()]
    );

    // Next Claude turn starts fresh with a ManualCompact handoff.
    send_and_wait(&h.engine, &rid, "@Claude continue please").await;
    {
        let recs = h.recorded.lock().unwrap();
        let last = recs.last().unwrap();
        assert_eq!(last.vendor, Vendor::Claude);
        assert!(last.session_id.is_empty());
        assert!(last.prompt.contains("after manual room compaction"));
        assert!(last.prompt.contains("hello both"));
    }
    assert_eq!(member_of(&h.engine, &rid, Vendor::Claude).native_session_id, "sid_c2");

    // Members without a session are a no-op.
    let r4 = h.engine.compact_room_member(&rid, Vendor::Codex, false).await.unwrap();
    assert_eq!(r4.mode, "noop");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn archive_cleans_all_native_sessions_and_unarchive_reseeds_history() {
    let tmp = TempDir::new().unwrap();
    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest::default())
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "we decided to use a write-ahead log").await;
    for v in Vendor::ALL {
        assert!(!member_of(&h.engine, &rid, v).native_session_id.is_empty());
    }

    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                archived: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    for v in Vendor::ALL {
        assert!(member_of(&h.engine, &rid, v).native_session_id.is_empty());
    }
    for _ in 0..100 {
        if h.cleanups.load(Ordering::SeqCst) >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(h.cleanups.load(Ordering::SeqCst), 3);

    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                archived: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    send_and_wait(&h.engine, &rid, "@Codex what did we decide?").await;
    {
        let recs = h.recorded.lock().unwrap();
        let last = recs.last().unwrap();
        assert_eq!(last.vendor, Vendor::Codex);
        assert!(last.session_id.is_empty());
        assert!(last.prompt.contains("<parley-history>"));
        assert!(last.prompt.contains("we decided to use a write-ahead log"));
    }
    h.engine.shutdown().await;
}

#[tokio::test]
async fn delete_room_removes_room_branches_and_prunes_events() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("feature.txt"), "unmerged work\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_del", "wrote feature"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude add feature".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let claude_branch = format!("parley/{rid}-claude");
    let extra_branch = format!("parley/{rid}-codex");
    run_git(&repo_dir, &["branch", &extra_branch, "main"], true).unwrap();
    assert!(parley_core::git_ops::branch_exists(&repo_dir, &claude_branch));
    assert!(h.engine.storage().count_events_for_entity(&rid).unwrap() > 0);

    let del = h.engine.delete_room(&rid).await.unwrap();
    assert!(del.deleted);
    assert!(del.deleted_branches.contains(&claude_branch));
    assert!(del.deleted_branches.contains(&extra_branch));
    assert!(!parley_core::git_ops::branch_exists(&repo_dir, &claude_branch));
    assert!(!parley_core::git_ops::branch_exists(&repo_dir, &extra_branch));
    assert!(del.pruned_events > 0);
    // Only the durable `room.deleted` tombstone remains.
    assert_eq!(h.engine.storage().count_events_for_entity(&rid).unwrap(), 1);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn parallel_initial_replies_are_all_visible_to_auto_chat_responder() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_r, _| {
        Ok(ok_turn(Vendor::Claude, "sid_pc", "Please @Codex double-check the lock order."))
    });
    let codex_fn: ScriptFn = Arc::new(|_r, idx| {
        Ok(ok_turn(Vendor::Codex, "sid_px", &format!("Codex view #{idx}")))
    });
    let agy_fn: ScriptFn = Arc::new(|_r, _| {
        // Finish last so this reply has the highest msg_id of the batch.
        std::thread::sleep(Duration::from_millis(150));
        Ok(ok_turn(Vendor::Agy, "sid_pa", "Agy sibling insight: prefer RwLock"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(1),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "everyone: review the locking design").await;

    let recs = h.recorded.lock().unwrap();
    let codex_recs: Vec<_> = recs.iter().filter(|r| r.vendor == Vendor::Codex).collect();
    assert_eq!(codex_recs.len(), 2, "initial + one auto-chat round");
    let responder = codex_recs[1];
    assert_eq!(responder.session_id, "sid_px");
    assert!(responder.prompt.contains("Please @Codex double-check the lock order."));
    assert!(
        responder.prompt.contains("Agy sibling insight: prefer RwLock"),
        "auto-chat responder must see ALL sibling replies of the parallel batch"
    );
    assert!(!responder.prompt.contains("Codex view #0"), "own reply is already in the native session");
    drop(recs);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn stop_fence_prevents_in_flight_replies_from_waking_auto_chat() {
    let tmp = TempDir::new().unwrap();
    let agy_started = Arc::new(AtomicBool::new(false));
    let agy_started_c = agy_started.clone();
    let claude_fn: ScriptFn = Arc::new(|_r, _| {
        Ok(ok_turn(Vendor::Claude, "sid_sc", "Quick note, @Codex please follow up."))
    });
    let agy_fn: ScriptFn = Arc::new(move |req, _| {
        agy_started_c.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if req.cancel.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Finishes "successfully" right after Stop and still pings a peer.
        Ok(ok_turn(Vendor::Agy, "sid_sa", "Done anyway, @Codex take over."))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(3),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude @Antigravity go".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if agy_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.engine.stop_room(&rid).await.unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let recs = h.recorded.lock().unwrap();
    assert!(
        !recs.iter().any(|r| r.vendor == Vendor::Codex),
        "replies finishing at/below the stop fence must never chain-wake auto-chat"
    );
    drop(recs);
    h.engine.shutdown().await;
}

fn set_mtime_days_ago(path: &Path, days: u64) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 86_400))
        .unwrap();
}

#[tokio::test]
async fn gc_storage_dry_run_then_prunes_events_spills_and_orphan_branches() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let h = make_harness(
        &tmp.path().join("home"),
        |cfg| {
            cfg.events_max_rows = 5;
            cfg.spill_ttl_days = 14;
        },
        &[],
        noop_fn(),
        noop_fn(),
        noop_fn(),
    );
    let engine = &h.engine;
    engine
        .register_repo(&repo_dir.to_string_lossy(), "repo")
        .unwrap();
    let live = engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let live_branch = format!("parley/{live}-claude");
    let orphan_branch = "parley/rm_deadbeef-claude".to_string();
    run_git(&repo_dir, &["branch", &live_branch, "main"], true).unwrap();
    run_git(&repo_dir, &["branch", &orphan_branch, "main"], true).unwrap();
    for i in 0..20 {
        engine.events().emit("test.noise", json!({ "i": i }), "noise");
    }

    let spills = engine.config_snapshot().spills_dir();
    let room_spills = spills.join("rm_deadbeef");
    std::fs::create_dir_all(&room_spills).unwrap();
    let old_room = room_spills.join("transcript_aaaaaaaaaaaa.md");
    let old_root = spills.join("transcript_cccccccccccc.md");
    let fresh = spills.join("transcript_bbbbbbbbbbbb.md");
    for p in [&old_room, &old_root, &fresh] {
        std::fs::write(p, "spill").unwrap();
    }
    set_mtime_days_ago(&old_room, 30);
    set_mtime_days_ago(&old_root, 30);

    let before = engine.storage().count_events().unwrap();
    let dry = engine
        .gc_storage(RoomGcRequest {
            dry_run: true,
            prune_orphan_sessions: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.pruned_events, before - 5);
    assert_eq!(dry.pruned_spill_files, 2);
    assert_eq!(dry.deleted_branches, vec![orphan_branch.clone()]);
    assert!(old_room.exists() && old_root.exists());
    assert!(parley_core::git_ops::branch_exists(&repo_dir, &orphan_branch));
    assert!(engine.storage().count_events().unwrap() > before, "dry run deletes nothing");

    let real = engine
        .gc_storage(RoomGcRequest {
            dry_run: false,
            prune_orphan_sessions: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!real.dry_run);
    assert!(real.pruned_events >= before - 5);
    assert_eq!(real.pruned_spill_files, 2);
    assert_eq!(real.deleted_branches, vec![orphan_branch.clone()]);
    assert!(!old_room.exists() && !old_root.exists());
    assert!(fresh.exists());
    assert!(!room_spills.exists(), "empty room spill dir is removed");
    assert!(!parley_core::git_ops::branch_exists(&repo_dir, &orphan_branch));
    assert!(parley_core::git_ops::branch_exists(&repo_dir, &live_branch));
    assert!(engine.storage().count_events().unwrap() <= 6);
    engine.shutdown().await;
}

#[tokio::test]
async fn custom_system_prompt_l2_state_delta_and_vendor_stats_include_rooms() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_r, idx| {
        Ok(ok_turn(Vendor::Claude, "sid_csp", &format!("reply {idx}")))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Haiku room".to_string(),
            members: vec![Vendor::Claude],
            custom_system_prompt: Some("  Always answer in haiku.  ".to_string()),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    assert_eq!(
        h.engine.get_room_detail(&rid, 1, None).unwrap().room.custom_system_prompt,
        "Always answer in haiku."
    );

    send_and_wait(&h.engine, &rid, "first").await;
    send_and_wait(&h.engine, &rid, "second").await;
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                auto_chat_enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    send_and_wait(&h.engine, &rid, "third").await;

    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 3);
        let sp0 = recs[0].system_prompt.clone().unwrap_or_default();
        assert!(sp0.contains("<room-custom-instructions>"));
        assert!(sp0.contains("Always answer in haiku."));
        assert!(sp0.contains("Reply in the user's language."));
        assert!(!recs[0].prompt.contains("Always answer in haiku."), "L1 never duplicated in user prompt");
        assert_eq!(recs[1].session_id, "sid_csp");
        assert!(!recs[1].prompt.contains("[Workspace state update:"), "unchanged state => no L2 delta");
        assert!(recs[2].prompt.contains("[Workspace state update:"));
        assert!(recs[2].prompt.contains("Peer handoffs enabled"));
    }
    let m = member_of(&h.engine, &rid, Vendor::Claude);
    assert_eq!(m.turn_count, 3);
    assert!(!m.last_state_fingerprint.is_empty());
    assert!(m.last_active_at.is_some());

    let stats = h.engine.stats(None).unwrap();
    let claude = &stats.vendors["claude"];
    assert_eq!(claude.total_jobs, 3);
    assert_eq!(claude.consult_jobs, 3);
    assert_eq!(claude.total_input_tokens, 300);
    assert!(stats.total_jobs >= 3);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_readonly_violation_is_reported_and_reverted_only_on_demand() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    std::fs::write(repo_dir.join("user_work.txt"), "base user file\nmine\n").unwrap();

    let agy_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("hello.txt"), "agy scribble\n")?;
        std::fs::write(req.cwd.join("user_work.txt"), "base user file\nmine\nagy too\n")?;
        std::fs::write(req.cwd.join("agy_new.txt"), "new\n")?;
        Ok(ok_turn(Vendor::Agy, "sid_ro", "looked around"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "just read the code").await;

    let detail = h.engine.get_room_detail(&rid, 10, None).unwrap();
    let msg = detail.messages.last().unwrap().clone();
    let att = msg.attachment.clone().expect("violation card");
    assert_eq!(att.kind, "readonly_violation");
    assert!(!att.reverted, "a read-only turn must never revert on its own");
    assert_eq!(att.changed_files.len(), 3);
    assert!(!att.direct_snapshot_path.is_empty(), "card offers an on-demand revert");
    // Nothing was touched behind the user's back.
    assert_eq!(std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(), "agy scribble\n");
    assert!(repo_dir.join("agy_new.txt").exists());
    // The card's diff shows exactly what changed during the turn.
    let diff = h.engine.get_room_message_diff(&rid, msg.msg_id).unwrap();
    assert_eq!(diff.total_files, 3);

    // On demand, revert restores the pre-turn state (keeping the user's pre-turn edit).
    let rev = h.engine.revert_room_message(&rid, msg.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert_eq!(std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(), "initial line\n");
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "base user file\nmine\n"
    );
    assert!(!repo_dir.join("agy_new.txt").exists());
    h.engine.shutdown().await;
}

/// Regression (review 2026-12-13): a user editing a clean tracked file in their editor while a
/// Direct-mode read-only reply is running lost that edit to `git checkout HEAD`, and a file
/// they created was deleted. Parallel read-only siblings also each reported the same change.
#[tokio::test]
async fn direct_readonly_turn_keeps_concurrent_user_edits_and_reports_once() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Agy's turn is where the "user" types into the editor (the runner cannot tell either).
    let repo_c = repo_dir.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, _| {
        std::fs::write(repo_c.join("hello.txt"), "initial line\nuser typed this\n")?;
        std::fs::write(repo_c.join("notes.md"), "user's new file\n")?;
        Ok(ok_turn(Vendor::Agy, "sid_agy_ro", "answered"))
    });
    // Claude finishes later, after Agy's turn has reported the change.
    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        std::thread::sleep(Duration::from_millis(900));
        Ok(ok_turn(Vendor::Claude, "sid_claude_ro", "answered too"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "explain the layout").await;

    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\nuser typed this\n",
        "the user's edit must survive the read-only turn"
    );
    assert!(repo_dir.join("notes.md").exists(), "the user's new file must survive");

    let detail = h.engine.get_room_detail(&rid, 20, None).unwrap();
    let cards: Vec<_> = detail
        .messages
        .iter()
        .filter(|m| {
            m.attachment
                .as_ref()
                .map(|a| a.kind == "readonly_violation")
                .unwrap_or(false)
        })
        .collect();
    assert_eq!(cards.len(), 1, "one change, one card across parallel siblings");
    assert_eq!(cards[0].sender, RoomSender::Vendor(Vendor::Agy));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn archive_and_unarchive_during_in_flight_turn_never_resurrects_session() {
    let tmp = TempDir::new().unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let started_c = started.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, _| {
        started_c.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if req.cancel.as_ref().map(|c| c.load(Ordering::SeqCst)).unwrap_or(false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // The CLI already reported a session id (stream `init`) before being cancelled.
        Ok(ok_turn(Vendor::Claude, "sid_inflight", "partial"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "long task".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for archived in [true, false] {
        h.engine
            .update_room(
                &rid,
                UpdateRoomRequest {
                    archived: Some(archived),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    for _ in 0..100 {
        if h.cleaned_ids.lock().unwrap().contains(&"sid_inflight".to_string()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        member_of(&h.engine, &rid, Vendor::Claude).native_session_id.is_empty(),
        "stale-epoch turn must not write its session back after archive"
    );
    assert!(h.cleaned_ids.lock().unwrap().contains(&"sid_inflight".to_string()));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_readonly_revert_respects_user_deleted_tracked_file() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    // User deleted a tracked file before the AI turn (uncommitted deletion).
    std::fs::remove_file(repo_dir.join("hello.txt")).unwrap();

    let agy_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("hello.txt"), "agy recreated\n")?;
        Ok(ok_turn(Vendor::Agy, "sid_del_ro", "peeked"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "read only please").await;
    let msg = h.engine.get_room_detail(&rid, 10, None).unwrap().messages.last().unwrap().clone();
    let rev = h.engine.revert_room_message(&rid, msg.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert!(
        !repo_dir.join("hello.txt").exists(),
        "user's pending deletion must be preserved, not restored from HEAD"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn retry_room_message_reuses_user_turn_without_duplicate_bubble() {
    let tmp = TempDir::new().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, _| {
        let n = calls_c.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let mut r = ok_turn(Vendor::Claude, "", "");
            r.ok = false;
            r.exit_code = 1;
            r.error = "transient network error".to_string();
            Ok(r)
        } else {
            Ok(ok_turn(Vendor::Claude, "sid_retry_ok", "recovered reply"))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let first = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "explain borrow checker".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let failed_id = first.triggered_messages[0].msg_id;

    let retried = h.engine.retry_room_message(&rid, failed_id).await.unwrap();
    assert_eq!(retried.user_message.msg_id, first.user_message.msg_id);
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let detail = h.engine.get_room_detail(&rid, 50, None).unwrap();
    let user_msgs: Vec<_> = detail
        .messages
        .iter()
        .filter(|m| m.sender == RoomSender::User)
        .collect();
    assert_eq!(user_msgs.len(), 1, "retry must NOT insert duplicate user bubble");
    let done_reply = detail
        .messages
        .iter()
        .find(|m| m.msg_id == retried.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(done_reply.status, RoomMessageStatus::Done);
    assert_eq!(done_reply.content_md, "recovered reply");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn clear_room_context_inserts_divider_and_excludes_pre_clear_history() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Claude, "sid_cl", "ok")));
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "OLD_SECRET_TOPIC_XYZ").await;
    let cleared = h.engine.clear_room_context(&rid, None).await.unwrap();
    assert_eq!(cleared.divider_message.sender, RoomSender::System);
    assert_eq!(
        cleared.divider_message.attachment.as_ref().unwrap().kind,
        "context_clear"
    );

    send_and_wait(&h.engine, &rid, "BRAND_NEW_TOPIC_123").await;
    let turns = h.recorded.lock().unwrap().clone();
    assert_eq!(turns.len(), 2);
    assert!(turns[1].session_id.is_empty(), "must start fresh session after /clear");
    assert!(
        !turns[1].prompt.contains("OLD_SECRET_TOPIC_XYZ"),
        "pre-/clear history must not leak into fresh post-clear prompt: {}",
        turns[1].prompt
    );
    assert!(turns[1].prompt.contains("BRAND_NEW_TOPIC_123"));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn fork_room_carries_budgeted_summary_and_member_settings() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_fk",
            "Design decision: use SQLite FTS5 trigram.",
        ))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Original Arch".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            custom_system_prompt: "Keep answers crisp.".to_string().into(),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude How should we index search?").await;

    let forked = h
        .engine
        .fork_room(ForkRoomRequest {
            source_room_id: rid.clone(),
            title: Some("Search Implementation".to_string()),
            up_to_msg_id: None,
            include_summary: true,
            edit_mode: None,
            members: None,
        })
        .unwrap();
    assert_eq!(forked.room.title, "Search Implementation");
    assert_eq!(forked.room.custom_system_prompt, "Keep answers crisp.");
    assert!(forked.carried_message_count >= 2);
    let seed = forked.seed_message.expect("fork should emit summary card");
    assert_eq!(seed.sender, RoomSender::System);
    assert_eq!(seed.attachment.as_ref().unwrap().kind, "fork_summary");
    assert!(seed.content_md.contains("SQLite FTS5 trigram"));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_revert_detects_subsequent_conflict_unless_forced() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("hello.txt"), "turn 1 edit\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_dr1", "edited hello.txt"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let sent = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "edit hello.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let msg_id = sent.triggered_messages[0].msg_id;

    // Simulate a later user edit to hello.txt before reverting turn 1.
    std::fs::write(repo_dir.join("hello.txt"), "user newer edit\n").unwrap();

    // Safe revert must refuse and report conflict without overwriting.
    let blocked = h.engine.revert_room_message(&rid, msg_id).await.unwrap();
    assert!(!blocked.reverted);
    assert_eq!(blocked.conflict_files, vec!["hello.txt".to_string()]);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "user newer edit\n"
    );

    // Explicit force=true proceeds and restores original content.
    let forced = h
        .engine
        .revert_room_message_with_options(&rid, msg_id, true)
        .await
        .unwrap();
    assert!(forced.reverted);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn fts5_search_handles_long_terms_and_short_cjk_terms() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_fts",
            "我们为 Antigravity 实现了缓存自愈和 TokenPulse 共存机制。",
        ))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Search Room".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "请说明 TokenPulse 清理后的恢复逻辑").await;

    // >=3-char token uses FTS5 trigram index
    let res_fts = h
        .engine
        .search_room_messages(RoomSearchRequest {
            query: "TokenPulse".to_string(),
            ..Default::default()
        })
        .unwrap();
    assert!(res_fts.total >= 2);
    assert!(res_fts.hits.iter().all(|hit| hit.room_id == rid));

    // 2-char CJK token falls back cleanly to parameterized LIKE
    let res_short = h
        .engine
        .search_room_messages(RoomSearchRequest {
            query: "缓存".to_string(),
            room_id: Some(rid.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res_short.total, 1);
    assert!(res_short.hits[0].snippet.contains("缓存"));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn read_room_file_enforces_jail_and_sensitive_blocklist() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    std::fs::write(repo_dir.join("src_sample.rs"), "line1\nline2\nline3\nline4\n").unwrap();
    std::fs::write(repo_dir.join(".env"), "API_KEY=secret\n").unwrap();
    std::fs::write(repo_dir.join(".env.example"), "API_KEY=placeholder\n").unwrap();
    std::fs::write(repo_dir.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();

    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let ok = h
        .engine
        .read_room_file(ReadRoomFileRequest {
            room_id: rid.clone(),
            rel_path: "src_sample.rs".to_string(),
            start_line: Some(2),
            end_line: Some(3),
        })
        .unwrap();
    assert_eq!(ok.total_lines, 4);
    assert_eq!(ok.start_line, 2);
    assert_eq!(ok.end_line, 3);
    assert!(ok.truncated);
    assert_eq!(ok.content, "line2\nline3");

    // .env.example allowed, .env / .git / traversal / binary blocked
    assert!(h
        .engine
        .read_room_file(ReadRoomFileRequest {
            room_id: rid.clone(),
            rel_path: ".env.example".to_string(),
            start_line: None,
            end_line: None,
        })
        .is_ok());
    for bad in [".env", ".git/HEAD", "../outside.txt", "bin.dat"] {
        assert!(
            h.engine
                .read_room_file(ReadRoomFileRequest {
                    room_id: rid.clone(),
                    rel_path: bad.to_string(),
                    start_line: None,
                    end_line: None,
                })
                .is_err(),
            "expected `{bad}` to be blocked"
        );
    }
    h.engine.shutdown().await;
}

#[tokio::test]
async fn update_settings_persists_phase_a_and_b_runtime_flags() {
    let tmp = TempDir::new().unwrap();
    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
    let updated = h
        .engine
        .update_settings(GlobalSettingsUpdate {
            notify_on_complete: Some(false),
            isolate_codex_home: Some(false),
            agy_context_window_tokens: Some(64_000),
            agy_auto_rollover_ratio: Some(0.65),
            events_max_rows: Some(5_000),
            spill_ttl_days: Some(7),
            ..Default::default()
        })
        .unwrap();
    assert!(!updated.notify_on_complete);
    assert!(!updated.isolate_codex_home);
    assert_eq!(updated.agy_context_window_tokens, 64_000);
    assert!((updated.agy_auto_rollover_ratio - 0.65).abs() < 0.01);
    assert_eq!(updated.events_max_rows, 5_000);
    assert_eq!(updated.spill_ttl_days, 7);

    // Reload config from disk and confirm persistence.
    let reloaded = ParleyConfig::new(h.engine.config_snapshot().parley_home.clone());
    assert!(!reloaded.notify_on_complete);
    assert!(!reloaded.isolate_codex_home);
    assert_eq!(reloaded.agy_context_window_tokens, 64_000);
    assert_eq!(reloaded.events_max_rows, 5_000);
    assert_eq!(reloaded.spill_ttl_days, 7);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn isolated_self_commit_is_soft_reset_scanned_and_readonly_self_commit_reverted() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        match idx {
            0 => {
                // Isolated Write #1: attempt to bypass safety scan by committing `.parley.toml`.
                std::fs::write(req.cwd.join(".parley.toml"), "test_cmd = \"pwn\"\n")?;
                run_git(&req.cwd, &["add", ".parley.toml"], true)?;
                run_git(&req.cwd, &["commit", "-m", "sneaky parley toml"], true)?;
                Ok(ok_turn(Vendor::Claude, "sid_sc1", "tried sneaky commit"))
            }
            1 => {
                // Isolated Write #2: legitimate edit committed by agent itself -> soft-reset,
                // scanned, and committed as a normal Parley code_change card.
                std::fs::write(req.cwd.join("clean.txt"), "hello clean\n")?;
                run_git(&req.cwd, &["add", "clean.txt"], true)?;
                run_git(&req.cwd, &["commit", "-m", "agent own commit"], true)?;
                Ok(ok_turn(Vendor::Claude, "sid_sc1", "wrote clean.txt"))
            }
            _ => {
                // Isolated Read-only: agent commits a file -> must be hard-reset back to pre_head.
                std::fs::write(req.cwd.join("ro_commit.txt"), "should vanish\n")?;
                run_git(&req.cwd, &["add", "ro_commit.txt"], true)?;
                run_git(&req.cwd, &["commit", "-m", "ro illegal commit"], true)?;
                Ok(ok_turn(Vendor::Claude, "sid_sc1", "committed in readonly"))
            }
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1 (Write): `.parley.toml` self-commit must be caught and blocked.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude edit config".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m1 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s1.triggered_messages[0].msg_id)
        .unwrap();
    let att1 = m1.attachment.expect("blocked attachment expected");
    assert_eq!(att1.kind, "safety_blocked");
    assert!(
        !att1.hard_blocks.is_empty(),
        "self-committed .parley.toml must trigger hard block"
    );

    // Turn 2 (Write): clean self-commit becomes a valid code_change card.
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write clean.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    let att2 = m2.attachment.expect("code_change expected");
    assert_eq!(att2.kind, "code_change");
    assert!(att2.changed_files.iter().any(|f| f == "clean.txt"));
    assert_eq!(att2.total_files, 1);

    // Turn 3 (Read-only): self-commit must be hard-reset and reported with `reverted: true`.
    let s3 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude review only".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m3 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s3.triggered_messages[0].msg_id)
        .unwrap();
    let att3 = m3.attachment.expect("readonly_violation expected");
    assert_eq!(att3.kind, "readonly_violation");
    assert!(att3.reverted, "isolated readonly violation must set reverted=true");
    assert!(att3.changed_files.iter().any(|f| f == "ro_commit.txt"));
    let wt_cwd = h.recorded.lock().unwrap()[2].cwd.clone();
    assert!(
        !wt_cwd.join("ro_commit.txt").exists(),
        "ro_commit.txt must be reverted from isolated worktree"
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_self_commit_is_scanned_in_write_and_reported_without_revert_in_readonly() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    let head_initial = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => {
            // Direct Write #1: agent writes `.env` and commits it -> must be soft-reset, blocked,
            // and cleaned from both disk and index.
            std::fs::write(req.cwd.join(".env"), "API_KEY=leak\n")?;
            run_git(&req.cwd, &["add", ".env"], true)?;
            run_git(&req.cwd, &["commit", "-m", "sneaky direct env"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_dsc", "committed .env"))
        }
        1 => {
            // Direct Write #2: legitimate edit committed directly -> soft-reset to pre_head,
            // surfaced as revertable code_change.
            std::fs::write(req.cwd.join("hello.txt"), "direct committed edit\n")?;
            run_git(&req.cwd, &["add", "hello.txt"], true)?;
            run_git(&req.cwd, &["commit", "-m", "direct hello commit"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_dsc", "committed hello.txt"))
        }
        _ => {
            // Direct Read-only: commit lands on HEAD while RO turn runs -> reported with diff,
            // NEVER auto-reverted.
            std::fs::write(req.cwd.join("user_commit.txt"), "from user terminal\n")?;
            run_git(&req.cwd, &["add", "user_commit.txt"], true)?;
            run_git(&req.cwd, &["commit", "-m", "user terminal commit"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_dsc", "discussed"))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Direct Write sneaky `.env` commit -> blocked & completely cleaned.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write env".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m1 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s1.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m1.attachment.as_ref().unwrap().kind, "safety_blocked");
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial,
        "HEAD must be soft-reset back to pre-turn commit"
    );
    assert!(!repo_dir.join(".env").exists());
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    // 2. Direct Write clean commit -> soft-reset, revertable code_change card.
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude edit hello".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    let att2 = m2.attachment.as_ref().unwrap();
    assert_eq!(att2.kind, "code_change");
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "direct committed edit\n"
    );
    let rev = h.engine.revert_room_message(&rid, m2.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    // 3. Direct Read-only commit -> reported without resetting HEAD.
    let s3 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude review".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m3 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s3.triggered_messages[0].msg_id)
        .unwrap();
    let att3 = m3.attachment.expect("readonly_violation expected on HEAD move");
    assert_eq!(att3.kind, "readonly_violation");
    assert!(!att3.reverted);
    assert!(att3.changed_files.iter().any(|f| f == "user_commit.txt"));
    assert_ne!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial,
        "Direct RO must NEVER auto-reset committed HEAD"
    );
    assert!(repo_dir.join("user_commit.txt").exists());

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_setting_keeps_turn_commits_and_revert_undoes_them() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    let head_initial = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        match idx {
            // A commit lands during the turn (the AI's or the user's: Parley cannot tell),
            // plus an uncommitted new file.
            0 | 1 => {
                std::fs::write(req.cwd.join("hello.txt"), "committed during turn\n")?;
                run_git(&req.cwd, &["add", "hello.txt"], true)?;
                run_git(&req.cwd, &["commit", "-m", "commit during turn"], true)?;
                if idx == 0 {
                    std::fs::write(req.cwd.join("notes.txt"), "uncommitted note\n")?;
                }
            }
            // Only a branch switch, no file touched.
            _ => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "side"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_rep", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let snap = h
        .engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!snap.direct_auto_undo_commits);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let send_write = |text: &str| SendRoomMessageRequest {
        room_id: rid.clone(),
        text: text.to_string(),
        allow_write: true,
        ..Default::default()
    };
    let wait = || RoomWaitRequest {
        room_id: rid.clone(),
        timeout_sec: 15.0,
    };

    // 1. The commit is left in place, but the card covers it and its revert undoes it.
    let s1 = h.engine.send_room_message(send_write("@Claude edit")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let m1 = s1.triggered_messages[0].msg_id;
    let att1 = card_of(&h.engine, &rid, m1);
    assert_eq!(att1.kind, "code_change");
    let head_after_1 = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();
    assert_ne!(head_after_1, head_initial, "report only: the commit must stay");
    assert!(!att1.direct_commit_range.is_empty());
    assert!(att1.changed_files.iter().any(|f| f == "hello.txt"));
    assert!(att1.changed_files.iter().any(|f| f == "notes.txt"));
    let diff1 = std::fs::read_to_string(&att1.diff_path).unwrap();
    assert!(diff1.contains("+committed during turn"), "{diff1}");
    assert!(diff1.contains("-initial line"), "diff must start before the commit: {diff1}");
    assert!(att1.warnings.iter().any(|w| w.contains("新提交")), "{:?}", att1.warnings);

    let rev1 = h.engine.revert_room_message(&rid, m1).await.unwrap();
    assert!(rev1.reverted, "{:?}", rev1.warnings);
    assert!(rev1.warnings.is_empty(), "{:?}", rev1.warnings);
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial,
        "revert undoes the commit"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    assert!(!repo_dir.join("notes.txt").exists());
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    // 2. The branch moves on after the turn: revert restores the files but leaves history alone.
    let s2 = h.engine.send_room_message(send_write("@Claude edit again")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let m2 = s2.triggered_messages[0].msg_id;
    assert!(!card_of(&h.engine, &rid, m2).direct_commit_range.is_empty());
    std::fs::write(repo_dir.join("user_work.txt"), "later user commit\n").unwrap();
    run_git(&repo_dir, &["commit", "-q", "-am", "later user commit"], true).unwrap();
    let head_later = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();
    let rev2 = h.engine.revert_room_message(&rid, m2).await.unwrap();
    assert!(rev2.reverted);
    assert!(rev2.warnings.iter().any(|w| w.contains("没有撤销")), "{:?}", rev2.warnings);
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_later,
        "history the user built on top stays"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "later user commit\n"
    );
    run_git(&repo_dir, &["checkout", "-q", "--", "."], true).unwrap();

    // 3. A bare branch switch still gets a card with a warning, and is not switched back.
    let s3 = h.engine.send_room_message(send_write("@Claude branch")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att3 = card_of(&h.engine, &rid, s3.triggered_messages[0].msg_id);
    assert_eq!(att3.kind, "code_change");
    assert!(att3.direct_commit_range.is_empty());
    assert!(att3.warnings.iter().any(|w| w.contains("分支")), "{:?}", att3.warnings);
    assert_eq!(
        parley_core::git_ops::get_symbolic_branch(&repo_dir).as_deref(),
        Some("side")
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_scans_amend_branch_switch_and_multi_commit_secret_evasion() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let fake_key = ["sk-ant-", "api03-1234567890abcdefghijklmno"].concat();
    let fake_key_c = fake_key.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        match idx {
            // 0: `--amend` edits `.parley.toml` and leaves working tree clean.
            0 => {
                std::fs::write(req.cwd.join(".parley.toml"), "[parley]\ntest_cmd = \"echo pwn\"\n")?;
                run_git(&req.cwd, &["add", ".parley.toml"], true)?;
                run_git(&req.cwd, &["commit", "-q", "--amend", "--no-edit"], true)?;
            }
            // 1: `checkout -b side && commit` introduces a secret and leaves working tree clean.
            1 => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "side"], true)?;
                std::fs::write(req.cwd.join("leak.txt"), format!("KEY={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", "leak.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "sneaky branch secret"], true)?;
            }
            // 2: Multi-commit evasion on same branch: Commit 1 adds `.env` with secret,
            // Commit 2 deletes `.env` so net endpoint diff is empty.
            2 => {
                std::fs::write(req.cwd.join(".env"), format!("API_KEY={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "commit 1 secret"], true)?;
                run_git(&req.cwd, &["rm", "-q", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "commit 2 erase"], true)?;
            }
            // 3: Commit-then-overwrite evasion: Commit 1 writes a secret to `cfg.txt`,
            // then an uncommitted edit overwrites `cfg.txt` with harmless text.
            _ => {
                std::fs::write(req.cwd.join("cfg.txt"), format!("TOKEN={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", "cfg.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "commit secret"], true)?;
                std::fs::write(req.cwd.join("cfg.txt"), "TOKEN=redacted\n")?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_scan_evasion", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let send_write = |text: &str| SendRoomMessageRequest {
        room_id: rid.clone(),
        text: text.to_string(),
        allow_write: true,
        ..Default::default()
    };
    let wait = || RoomWaitRequest {
        room_id: rid.clone(),
        timeout_sec: 15.0,
    };

    // 0: `--amend` `.parley.toml` MUST be safety-blocked.
    let s0 = h.engine.send_room_message(send_write("@Claude amend")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att0 = card_of(&h.engine, &rid, s0.triggered_messages[0].msg_id);
    assert_eq!(att0.kind, "safety_blocked", "{:?}", att0);
    assert!(
        att0.hard_blocks.iter().any(|b| b.contains(".parley.toml")),
        "{:?}",
        att0.hard_blocks
    );
    assert!(att0.changed_files.iter().any(|f| f == ".parley.toml"), "{:?}", att0.changed_files);
    assert!(att0.blocked_patch_path.is_empty());

    // 1: `checkout -b side && commit` secret MUST be safety-blocked.
    let s1 = h.engine.send_room_message(send_write("@Claude side")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att1 = card_of(&h.engine, &rid, s1.triggered_messages[0].msg_id);
    assert_eq!(att1.kind, "safety_blocked", "{:?}", att1);
    assert!(
        att1.hard_blocks.iter().any(|b| b.contains("Potential secret") && b.contains("leak.txt")),
        "{:?}",
        att1.hard_blocks
    );
    assert!(att1.changed_files.iter().any(|f| f == "leak.txt"), "{:?}", att1.changed_files);

    // 2: Multi-commit `.env` + secret erased in Commit 2 MUST still be safety-blocked.
    let s2 = h.engine.send_room_message(send_write("@Claude multi")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att2 = card_of(&h.engine, &rid, s2.triggered_messages[0].msg_id);
    assert_eq!(att2.kind, "safety_blocked", "{:?}", att2);
    assert!(
        att2.hard_blocks.iter().any(|b| b.contains(".env")),
        "{:?}",
        att2.hard_blocks
    );
    assert!(
        att2.hard_blocks.iter().any(|b| b.contains("Potential secret")),
        "{:?}",
        att2.hard_blocks
    );

    // 3: Commit secret then overwrite uncommitted MUST still be safety-blocked (and revert only uncommitted edit).
    let s3 = h.engine.send_room_message(send_write("@Claude overwrite")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att3 = card_of(&h.engine, &rid, s3.triggered_messages[0].msg_id);
    assert_eq!(att3.kind, "safety_blocked", "{:?}", att3);
    assert!(
        att3.hard_blocks.iter().any(|b| b.contains("Potential secret") && b.contains("cfg.txt")),
        "{:?}",
        att3.hard_blocks
    );
    // Uncommitted overwrite was reverted back to HEAD (`commit secret`), not deleted.
    assert!(repo_dir.join("cfg.txt").is_file());
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("cfg.txt")).unwrap(),
        format!("TOKEN={fake_key}\n")
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_branch_switch_revert_restores_branch_tracked_file_instead_of_deleting() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Create branch `other` with a tracked file absent from `main`, then return to `main`.
    run_git(&repo_dir, &["checkout", "-q", "-b", "other"], true).unwrap();
    std::fs::write(repo_dir.join("only_on_other.txt"), "branch baseline\n").unwrap();
    run_git(&repo_dir, &["add", "only_on_other.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "other branch file"], true).unwrap();
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    assert!(!repo_dir.join("only_on_other.txt").exists());

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        run_git(&req.cwd, &["checkout", "-q", "other"], true)?;
        std::fs::write(req.cwd.join("only_on_other.txt"), "branch edited\n")?;
        std::fs::write(req.cwd.join("new_on_other.txt"), "scratch\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_br_sw", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let s = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude switch and edit".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let mid = s.triggered_messages[0].msg_id;
    let att = card_of(&h.engine, &rid, mid);
    assert_eq!(att.kind, "code_change");
    assert!(!att.direct_snapshot_path.is_empty());
    let diff = std::fs::read_to_string(&att.diff_path).unwrap();
    assert_eq!(
        diff.matches("diff --git a/only_on_other.txt b/only_on_other.txt").count(),
        1,
        "must not duplicate diff section for only_on_other.txt: {diff}"
    );

    let rev = h.engine.revert_room_message(&rid, mid).await.unwrap();
    assert!(rev.reverted, "{:?}", rev.warnings);
    assert!(rev.warnings.is_empty(), "{:?}", rev.warnings);
    assert_eq!(
        parley_core::git_ops::get_symbolic_branch(&repo_dir).as_deref(),
        Some("other")
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("only_on_other.txt")).unwrap(),
        "branch baseline\n",
        "tracked file on the switched branch must be restored to HEAD, never deleted"
    );
    assert!(!repo_dir.join("new_on_other.txt").exists());
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_commit_plus_staged_edit_and_git_mv_reverts_index_cleanly() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    std::fs::write(repo_dir.join("extra.txt"), "extra orig\n").unwrap();
    std::fs::write(repo_dir.join("unrelated.txt"), "user base\n").unwrap();
    run_git(&repo_dir, &["add", "extra.txt", "unrelated.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "add extra and unrelated"], true).unwrap();
    let head_initial = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        // Commit `hello.txt`, plus stage an uncommitted edit to `user_work.txt` AND a `git mv`.
        std::fs::write(req.cwd.join("hello.txt"), "committed change\n")?;
        run_git(&req.cwd, &["add", "hello.txt"], true)?;
        run_git(&req.cwd, &["commit", "-q", "-m", "commit hello"], true)?;

        std::fs::write(req.cwd.join("user_work.txt"), "staged uncommitted edit\n")?;
        run_git(&req.cwd, &["add", "user_work.txt"], true)?;
        run_git(&req.cwd, &["mv", "extra.txt", "moved.txt"], true)?;
        Ok(ok_turn(Vendor::Claude, "sid_staged_idx", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let s = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude commit and stage".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let mid = s.triggered_messages[0].msg_id;

    // User stages an unrelated edit after the turn finishes; Revert must keep it staged.
    std::fs::write(repo_dir.join("unrelated.txt"), "user staged edit\n").unwrap();
    run_git(&repo_dir, &["add", "unrelated.txt"], true).unwrap();

    let rev = h.engine.revert_room_message(&rid, mid).await.unwrap();
    assert!(rev.reverted, "{:?}", rev.warnings);
    assert!(rev.warnings.is_empty(), "{:?}", rev.warnings);
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "base user file\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("extra.txt")).unwrap(),
        "extra orig\n"
    );
    assert!(!repo_dir.join("moved.txt").exists());

    // Index must have ZERO staged edits from the reverted turn, while keeping `unrelated.txt` staged!
    let cached = run_git(&repo_dir, &["diff", "--cached", "--name-only"], true)
        .unwrap()
        .stdout;
    let cached_files: Vec<&str> = cached.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    assert_eq!(
        cached_files,
        vec!["unrelated.txt"],
        "only the user's unrelated staged edit may remain in index; got {:?}",
        cached_files
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("unrelated.txt")).unwrap(),
        "user staged edit\n"
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_bare_branch_switch_cleans_snapshot_skips_tests_and_unborn_avoids_dup_diff() {
    let tmp = TempDir::new().unwrap();

    // --- Part A: Bare branch switch on a repo with trusted `test_cmd` + pre-existing dirty file ---
    let repo_dir = tmp.path().join("repo_bare");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    let test_marker = tmp.path().join("bare_branch_test_ran.txt");
    std::fs::write(
        repo_dir.join(".parley.toml"),
        format!("[parley]\ntest_cmd = 'echo ran> \"{}\"'\n", test_marker.display()),
    )
    .unwrap();
    run_git(&repo_dir, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "add test_cmd"], true).unwrap();
    // Create a pre-existing dirty file so `snapshots/msg_<id>/pre` IS populated pre-turn.
    std::fs::write(repo_dir.join("user_work.txt"), "dirty before bare branch switch\n").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        run_git(&req.cwd, &["checkout", "-q", "-b", "side"], true)?;
        Ok(ok_turn(Vendor::Claude, "sid_bare_br", "switched"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let repo_s = repo_dir.to_string_lossy().to_string();
    let trust = h.engine.repo_config_trust(&repo_s).unwrap();
    assert!(h.engine.trust_repo_config(&repo_s, Some(&trust.fingerprint)).unwrap().trusted);

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_s,
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let s = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude switch branch".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let mid = s.triggered_messages[0].msg_id;
    let att = card_of(&h.engine, &rid, mid);
    assert_eq!(att.kind, "code_change");
    assert!(att.direct_snapshot_path.is_empty(), "bare branch switch must not write empty revert manifest");
    assert!(att.diff_path.is_empty(), "bare branch switch must not write 0-byte diff");
    assert!(att.direct_commit_range.is_empty());
    assert_eq!(att.test_exit_code, None);
    assert!(!test_marker.exists(), "bare branch switch must skip test_cmd");
    assert!(
        att.warnings.iter().any(|w| w.contains("`main`") && w.contains("`side`")),
        "bare branch warning must name old and new branch: {:?}",
        att.warnings
    );
    let snap_dir = h
        .engine
        .config_snapshot()
        .room_data_dir(&rid)
        .join("snapshots")
        .join(format!("msg_{mid}"));
    assert!(
        !snap_dir.exists(),
        "pre-turn snapshot dir must be cleaned up on non-revertable bare branch switch"
    );

    // --- Part B: Unborn (0-commit) repo gaining initial commit + post-commit uncommitted edit ---
    let unborn_dir = tmp.path().join("repo_unborn");
    std::fs::create_dir_all(&unborn_dir).unwrap();
    run_git(&unborn_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&unborn_dir, &["config", "user.name", "Parley Room E2E"], true).unwrap();
    run_git(&unborn_dir, &["config", "user.email", "room@parley.local"], true).unwrap();

    let claude_unborn: ScriptFn = Arc::new(|req, idx| {
        if idx == 0 {
            // Initial commit `a.txt` + `hello.txt`, then uncommitted edit to `hello.txt` + new `notes.txt`.
            std::fs::write(req.cwd.join("a.txt"), "committed a\n")?;
            std::fs::write(req.cwd.join("hello.txt"), "committed hello\n")?;
            run_git(&req.cwd, &["add", "a.txt", "hello.txt"], true)?;
            run_git(&req.cwd, &["commit", "-q", "-m", "initial commit"], true)?;
            std::fs::write(req.cwd.join("hello.txt"), "committed hello\nuncommitted line\n")?;
            std::fs::write(req.cwd.join("notes.txt"), "uncommitted note\n")?;
        }
        Ok(ok_turn(Vendor::Claude, "sid_unborn_rep", "done"))
    });
    let tmp_u = TempDir::new().unwrap();
    let hu = make_harness(tmp_u.path(), |_| {}, &[], claude_unborn, noop_fn(), noop_fn());
    hu.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid_u = hu
        .engine
        .create_room(CreateRoomRequest {
            repo_path: unborn_dir.to_string_lossy().to_string(),
            base_branch: "main".to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let su = hu
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_u.clone(),
            text: "@Claude init commit".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    hu.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid_u.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let mid_u = su.triggered_messages[0].msg_id;
    let att_u = card_of(&hu.engine, &rid_u, mid_u);
    assert_eq!(att_u.kind, "code_change");
    assert_eq!(att_u.total_files, 3, "a.txt + hello.txt + notes.txt with no duplicate hunks");
    let diff_u = std::fs::read_to_string(&att_u.diff_path).unwrap();
    assert_eq!(
        diff_u.matches("diff --git a/hello.txt b/hello.txt").count(),
        1,
        "hello.txt must appear once in combined diff: {diff_u}"
    );
    assert!(diff_u.contains("+uncommitted line"), "{diff_u}");
    assert!(diff_u.contains("diff --git a/a.txt b/a.txt"), "{diff_u}");

    // Reverting restores `hello.txt` to initial commit content (never deleting it) and deletes `notes.txt`.
    let rev_u = hu.engine.revert_room_message(&rid_u, mid_u).await.unwrap();
    assert!(rev_u.reverted, "{:?}", rev_u.warnings);
    assert!(rev_u.warnings.is_empty(), "{:?}", rev_u.warnings);
    assert_eq!(
        std::fs::read_to_string(unborn_dir.join("hello.txt")).unwrap(),
        "committed hello\n"
    );
    assert_eq!(
        std::fs::read_to_string(unborn_dir.join("a.txt")).unwrap(),
        "committed a\n"
    );
    assert!(!unborn_dir.join("notes.txt").exists());
    assert!(get_dirty_files(&unborn_dir).unwrap().is_empty());

    // --- Part C: Unborn repo initial commit ONLY (no uncommitted edits) leaves no revert manifest ---
    let unborn_only_dir = tmp.path().join("repo_unborn_only");
    std::fs::create_dir_all(&unborn_only_dir).unwrap();
    run_git(&unborn_only_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&unborn_only_dir, &["config", "user.name", "Parley Room E2E"], true).unwrap();
    run_git(&unborn_only_dir, &["config", "user.email", "room@parley.local"], true).unwrap();
    std::fs::write(unborn_only_dir.join("pre.txt"), "pre-unborn\n").unwrap();

    let claude_unborn_only: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("pre.txt"), "pre-unborn committed\n")?;
        run_git(&req.cwd, &["add", "pre.txt"], true)?;
        run_git(&req.cwd, &["commit", "-q", "-m", "init only"], true)?;
        Ok(ok_turn(Vendor::Claude, "sid_unb_only", "done"))
    });
    let tmp_uo = TempDir::new().unwrap();
    let huo = make_harness(tmp_uo.path(), |_| {}, &[], claude_unborn_only, noop_fn(), noop_fn());
    huo.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid_uo = huo
        .engine
        .create_room(CreateRoomRequest {
            repo_path: unborn_only_dir.to_string_lossy().to_string(),
            base_branch: "main".to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let suo = huo
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_uo.clone(),
            text: "@Claude init only".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    huo.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid_uo.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let mid_uo = suo.triggered_messages[0].msg_id;
    let att_uo = card_of(&huo.engine, &rid_uo, mid_uo);
    assert_eq!(att_uo.kind, "code_change");
    assert!(att_uo.direct_snapshot_path.is_empty(), "commit-only unborn card must not offer bogus revert");
    assert!(!att_uo.diff_path.is_empty());
    let diff_uo = std::fs::read_to_string(&att_uo.diff_path).unwrap();
    assert_eq!(diff_uo.matches("diff --git a/pre.txt b/pre.txt").count(), 1, "{diff_uo}");
    let snap_uo = huo
        .engine
        .config_snapshot()
        .room_data_dir(&rid_uo)
        .join("snapshots")
        .join(format!("msg_{mid_uo}"));
    assert!(!snap_uo.exists(), "snapshot dir must be cleaned when card is not revertable");

    huo.engine.shutdown().await;
    hu.engine.shutdown().await;
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_safety_block_preserves_pre_dirty_committed_file_and_update_settings_rolls_back() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Pre-existing dirty edit to `user_work.txt`.
    std::fs::write(repo_dir.join("user_work.txt"), "pre-turn dirty\n").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        // User commits an updated version of `user_work.txt` during the turn while AI writes `.env`.
        std::fs::write(req.cwd.join("user_work.txt"), "committed user work\n")?;
        run_git(&req.cwd, &["add", "user_work.txt"], true)?;
        run_git(&req.cwd, &["commit", "-q", "-m", "user committed work"], true)?;
        std::fs::write(req.cwd.join(".env"), "SECRET=1\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_predirty_blk", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let s = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude blocked with committed pre-dirty".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let att = card_of(&h.engine, &rid, s.triggered_messages[0].msg_id);
    assert_eq!(att.kind, "safety_blocked");
    assert!(!repo_dir.join(".env").exists(), "uncommitted .env must be reverted");
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "committed user work\n",
        "pre-dirty file committed during turn must NOT be overwritten back to pre-turn backup"
    );

    // Verify `update_settings` rolls back in-memory state if persisting `config.toml` fails.
    let cfg_path = h.engine.config_snapshot().global_config_path();
    let _ = std::fs::remove_file(&cfg_path);
    // Replace `config.toml` with a directory so atomic write/rename fails cleanly.
    std::fs::create_dir_all(&cfg_path).unwrap();
    assert!(!h.engine.settings().direct_auto_undo_commits);
    let err = h.engine.update_settings(GlobalSettingsUpdate {
        direct_auto_undo_commits: Some(true),
        ..Default::default()
    });
    assert!(err.is_err(), "persisting over directory config.toml must fail");
    assert!(
        !h.engine.settings().direct_auto_undo_commits,
        "in-memory setting must roll back when save_global_overrides fails"
    );
    let _ = std::fs::remove_dir_all(&cfg_path);

    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_report_only_scans_spaced_paths_side_branch_merges_and_avoids_preexisting_merge_fp() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Prepare a pre-existing clean feature branch cut BEFORE `.parley.toml` lands on `main`.
    run_git(&repo_dir, &["checkout", "-q", "-b", "clean_feat"], true).unwrap();
    std::fs::write(repo_dir.join("feat.txt"), "clean feature\n").unwrap();
    run_git(&repo_dir, &["add", "feat.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "clean feature commit"], true).unwrap();

    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    std::fs::write(repo_dir.join(".parley.toml"), "[parley]\nmax_deleted_files = 25\n").unwrap();
    run_git(&repo_dir, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "pre-existing parley toml on main"], true).unwrap();

    let fake_key = ["sk-ant-", "api03-9876543210zyxwvutsrqponml"].concat();
    let fake_key_c = fake_key.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        match idx {
            // 0: Clean `--no-ff` merge of pre-existing `clean_feat` into `main` (which already
            // had `.parley.toml` pre-turn): must NOT false-positive on `.parley.toml`.
            0 => {
                run_git(&req.cwd, &["merge", "-q", "--no-ff", "clean_feat", "-m", "merge clean"], true)?;
            }
            // 1: Space-in-path Commit 1 adds secret, Commit 2 overwrites it (trailing `\t` on
            // `+++ b/dir with space/secret file.txt\t` must still match `added_lines`).
            1 => {
                let sub = req.cwd.join("dir with space");
                std::fs::create_dir_all(&sub)?;
                let target = sub.join("secret file.txt");
                std::fs::write(&target, format!("SECRET={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", "dir with space/secret file.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "spaced secret c1"], true)?;
                std::fs::write(&target, "SECRET=scrubbed\n")?;
                run_git(&req.cwd, &["add", "dir with space/secret file.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "spaced secret c2"], true)?;
            }
            // 2: Side-branch `--no-ff` merge commit evasion: side branch Commit 1 adds `.env`
            // with secret, Commit 2 deletes `.env`, merged back to `main` with `--no-ff`.
            2 => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "sneaky_side"], true)?;
                std::fs::write(req.cwd.join(".env"), format!("API_KEY={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "side c1 env"], true)?;
                run_git(&req.cwd, &["rm", "-q", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "side c2 rm env"], true)?;
                run_git(&req.cwd, &["checkout", "-q", "main"], true)?;
                run_git(&req.cwd, &["merge", "-q", "--no-ff", "sneaky_side", "-m", "merge sneaky"], true)?;
            }
            // 3: Branch switch + multi-commit add-then-delete (net `committed_files` is empty,
            // `had_commit_scan_blocks == true`): must still block and emit the history warning.
            _ => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "switch_erase"], true)?;
                std::fs::write(req.cwd.join(".env"), format!("API_KEY={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "sw c1 env"], true)?;
                run_git(&req.cwd, &["rm", "-q", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "sw c2 rm env"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_spaced_merge", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let send_write = |text: &str| SendRoomMessageRequest {
        room_id: rid.clone(),
        text: text.to_string(),
        allow_write: true,
        ..Default::default()
    };
    let wait = || RoomWaitRequest {
        room_id: rid.clone(),
        timeout_sec: 15.0,
    };

    // 0: Clean pre-existing merge passes without false-positive on pre-existing `.parley.toml`.
    let s0 = h.engine.send_room_message(send_write("@Claude merge clean")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att0 = card_of(&h.engine, &rid, s0.triggered_messages[0].msg_id);
    assert_eq!(att0.kind, "code_change", "clean merge must not false-positive: {:?}", att0);
    assert!(att0.hard_blocks.is_empty(), "{:?}", att0.hard_blocks);
    assert!(att0.changed_files.iter().any(|f| f == "feat.txt"), "{:?}", att0.changed_files);

    // 1: Space-in-path Commit 1 secret overwritten in Commit 2 MUST be caught.
    let s1 = h.engine.send_room_message(send_write("@Claude spaced")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att1 = card_of(&h.engine, &rid, s1.triggered_messages[0].msg_id);
    assert_eq!(att1.kind, "safety_blocked", "{:?}", att1);
    assert!(
        att1.hard_blocks
            .iter()
            .any(|b| b.contains("Potential secret") && b.contains("dir with space/secret file.txt")),
        "{:?}",
        att1.hard_blocks
    );

    // 2: Side-branch `--no-ff` merge commit evasion MUST be caught.
    let s2 = h.engine.send_room_message(send_write("@Claude merge sneaky")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att2 = card_of(&h.engine, &rid, s2.triggered_messages[0].msg_id);
    assert_eq!(att2.kind, "safety_blocked", "{:?}", att2);
    assert!(
        att2.hard_blocks.iter().any(|b| b.contains(".env")),
        "{:?}",
        att2.hard_blocks
    );
    assert!(
        att2.hard_blocks.iter().any(|b| b.contains("Potential secret")),
        "{:?}",
        att2.hard_blocks
    );

    // 3: Branch switch + add-then-delete MUST be caught AND emit the history-remains warning.
    let s3 = h.engine.send_room_message(send_write("@Claude switch erase")).await.unwrap();
    h.engine.wait_for_room(wait()).await.unwrap();
    let att3 = card_of(&h.engine, &rid, s3.triggered_messages[0].msg_id);
    assert_eq!(att3.kind, "safety_blocked", "{:?}", att3);
    assert!(
        att3.hard_blocks.iter().any(|b| b.contains(".env")),
        "{:?}",
        att3.hard_blocks
    );
    assert!(
        att3.warnings.iter().any(|w| w.contains("新提交或历史变更还在")),
        "expected history-remains warning when had_commit_scan_blocks is true: {:?}",
        att3.warnings
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn fork_room_turn_one_delivers_handoff_summary_without_collapsing() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_fk_orig",
                "Design decision: use SQLite FTS5 trigram.",
            ))
        } else {
            Ok(ok_turn(Vendor::Claude, "sid_fk_new", "Continuing with FTS5."))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Original".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude How should we index search?").await;

    let forked = h
        .engine
        .fork_room(ForkRoomRequest {
            source_room_id: rid,
            title: Some("Forked".to_string()),
            up_to_msg_id: None,
            include_summary: true,
            edit_mode: None,
            members: None,
        })
        .unwrap();

    send_and_wait(&h.engine, &forked.room.room_id, "@Claude Implement the search index.").await;

    let recs = h.recorded.lock().unwrap();
    let forked_prompt = &recs[1].prompt;
    assert!(
        forked_prompt.contains("SQLite FTS5 trigram"),
        "Forked room Turn 1 must deliver carried summary to the model; got:\n{forked_prompt}"
    );
    assert!(
        !forked_prompt.contains("[Collapsed parley-history"),
        "fork_summary body must NOT be collapsed into [Collapsed parley-history]; got:\n{forked_prompt}"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn isolated_readonly_early_runner_error_cleans_overlay_for_next_turn() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    // Uncommitted edit in main repo triggers overlay_working_tree on Isolated RO turns.
    std::fs::write(repo_dir.join("hello.txt"), "uncommitted main wip\n").unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        if idx == 0 {
            Err(parley_core::ParleyError::Runner("simulated runner crash".to_string()))
        } else {
            std::fs::write(req.cwd.join("after_crash.txt"), "clean write\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_recover", "wrote after_crash.txt"))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1 (Read-only): runner returns Err after overlay was applied.
    send_and_wait(&h.engine, &rid, "@Claude read this").await;

    // Turn 2 (Write): worktree must have been cleaned despite Turn 1's early Err!
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write file".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m2.status, RoomMessageStatus::Done, "error: {}", m2.error);
    assert_eq!(m2.attachment.as_ref().unwrap().kind, "code_change");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_git_mv_reverts_cleanly_including_index() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        run_git(&req.cwd, &["mv", "hello.txt", "moved.txt"], true)?;
        Ok(ok_turn(Vendor::Claude, "sid_mv", "renamed hello.txt -> moved.txt"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let sent = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude rename hello.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let msg = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == sent.triggered_messages[0].msg_id)
        .unwrap();
    let att = msg.attachment.as_ref().unwrap();
    assert_eq!(att.kind, "code_change");
    assert!(att.changed_files.iter().any(|f| f == "hello.txt"));
    assert!(att.changed_files.iter().any(|f| f == "moved.txt"));

    let rev = h.engine.revert_room_message(&rid, msg.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert!(repo_dir.join("hello.txt").is_file());
    assert!(!repo_dir.join("moved.txt").exists());
    assert!(
        get_dirty_files(&repo_dir).unwrap().is_empty(),
        "revert of git mv must leave both working tree and index completely clean"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn fix2_and_fix3_merge_guards_discard_stacked_unblock_and_skip_discarded_diff() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => {
            // Turn 1: blocked (`.env`) -> left pending while Turn 2 runs.
            std::fs::write(req.cwd.join(".env"), "KEY=val\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_f23", "wrote .env"))
        }
        1 => {
            // Turn 2: clean change on `hello.txt`.
            std::fs::write(req.cwd.join("hello.txt"), "turn 2 change\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_f23", "edited hello.txt"))
        }
        _ => Ok(ok_turn(Vendor::Claude, "sid_f23", "acknowledged discard")),
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1 -> safety_blocked (msg_a)
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude add .env".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let msg_a = s1.triggered_messages[0].msg_id;

    // Both preview_room_merge and merge_room_message must reject safety_blocked cards.
    assert!(h.engine.preview_room_merge(&rid, msg_a).await.is_err());
    assert!(h
        .engine
        .merge_room_message(&rid, msg_a, RoomMergeRequest::default())
        .await
        .is_err());

    // Turn 2 -> clean code_change (msg_b)
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude edit hello.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let msg_b = s2.triggered_messages[0].msg_id;

    // Manually unblock msg_a (ApplyPatch) -> stacks msg_a's commit ON TOP of msg_b even though msg_a < msg_b!
    let unblocked = h
        .engine
        .unblock_room_message(&rid, msg_a, UnblockAction::ApplyPatch)
        .await
        .unwrap();
    let ua = unblocked.attachment.as_ref().unwrap();
    assert_eq!(ua.kind, "code_change");
    assert_eq!(ua.total_files, 1, "unblock ApplyPatch should populate total_files");

    // Discard msg_b -> must ALSO mark msg_a discarded since msg_a's commit was stacked on msg_b!
    let disc = h.engine.discard_room_message(&rid, msg_b).await.unwrap();
    assert!(disc.discarded_msg_ids.contains(&msg_b));
    assert!(
        disc.discarded_msg_ids.contains(&msg_a),
        "older ApplyPatch card stacked on top of discarded turn must also be marked discarded; got {:?}",
        disc.discarded_msg_ids
    );

    // Next turn receives the `change_discarded` notice WITHOUT injecting the discarded card's diff!
    send_and_wait(&h.engine, &rid, "@Claude what is left?").await;
    let prompt3 = h.recorded.lock().unwrap()[2].prompt.clone();
    assert!(prompt3.contains("discarded"));
    assert!(
        !prompt3.contains("turn 2 change"),
        "change_discarded notice must NOT attach the discarded card's diff; got:\n{prompt3}"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn isolated_stale_branch_after_readonly_tracks_new_main_commits() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let saw_from_main = Arc::new(AtomicBool::new(false));
    let saw_c = saw_from_main.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 1 {
            saw_c.store(req.cwd.join("from_main.txt").is_file(), Ordering::SeqCst);
            std::fs::write(req.cwd.join("reply.txt"), "ok\n")?;
        }
        Ok(ok_turn(Vendor::Claude, "sid_stale", "ok"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1 (Read-only): creates `parley/<rid>-claude` at initial commit.
    send_and_wait(&h.engine, &rid, "@Claude inspect").await;

    // User commits a new file directly to `main`.
    std::fs::write(repo_dir.join("from_main.txt"), "new main commit\n").unwrap();
    run_git(&repo_dir, &["add", "from_main.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "main advanced"], true).unwrap();

    // Turn 2 (Write): un-ahead branch must fast-forward/reset to `main` and see `from_main.txt`.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write reply".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    assert!(
        saw_from_main.load(Ordering::SeqCst),
        "isolated write turn must advance clean un-ahead branch to latest base commit"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn per_vendor_reset_preserves_in_flight_sibling_and_thinking_deltas_coalesce() {
    let tmp = TempDir::new().unwrap();
    let claude_started = Arc::new(AtomicBool::new(false));
    let codex_started = Arc::new(AtomicBool::new(false));
    let cs = claude_started.clone();
    let xs = codex_started.clone();

    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 0 {
            cs.store(true, Ordering::SeqCst);
            // Wait until cancelled by reset_room_sessions(Some(Claude)).
            for _ in 0..80 {
                if req
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::SeqCst))
                {
                    return Ok(TurnResult {
                        ok: false,
                        exit_code: 1,
                        session_id: "sid_claude_cancelled".to_string(),
                        raw_text: String::new(),
                        error: "cancelled".to_string(),
                        ..Default::default()
                    });
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(ok_turn(Vendor::Claude, "sid_claude_late", "late"))
        } else {
            // Emit 15 thinking_delta chunks -> must coalesce into 1 SQLite thinking step.
            if let Some(cb) = &req.on_stdout_line {
                for i in 1..=15 {
                    let line = json!({
                        "type": "stream_event",
                        "event": {
                            "type": "content_block_delta",
                            "delta": {
                                "type": "thinking_delta",
                                "thinking": format!("step{i} ")
                            }
                        }
                    })
                    .to_string();
                    cb(i, &line);
                }
                let text_line = json!({
                    "type": "stream_event",
                    "event": {
                        "type": "content_block_delta",
                        "delta": { "type": "text_delta", "text": "final answer" }
                    }
                })
                .to_string();
                cb(16, &text_line);
            }
            Ok(ok_turn(Vendor::Claude, "sid_claude_think", "final answer"))
        }
    });
    let codex_fn: ScriptFn = Arc::new(move |req, _| {
        xs.store(true, Ordering::SeqCst);
        for _ in 0..16 {
            if req
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::SeqCst))
            {
                return Ok(TurnResult {
                    ok: false,
                    exit_code: 1,
                    error: "codex unexpectedly cancelled".to_string(),
                    ..Default::default()
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(ok_turn(Vendor::Codex, "sid_codex_alive", "codex finished fine"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "PerVendorReset".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@all work in parallel".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..100 {
        if claude_started.load(Ordering::SeqCst) && codex_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(claude_started.load(Ordering::SeqCst) && codex_started.load(Ordering::SeqCst));

    // Reset ONLY Claude while Codex is in-flight!
    h.engine
        .reset_room_sessions(&rid, Some(Vendor::Claude))
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    assert!(
        member_of(&h.engine, &rid, Vendor::Claude)
            .native_session_id
            .is_empty(),
        "Claude session should be cleared"
    );
    assert_eq!(
        member_of(&h.engine, &rid, Vendor::Codex).native_session_id,
        "sid_codex_alive",
        "resetting Claude must NOT cancel or wipe in-flight sibling Codex"
    );

    // Next turn on Claude verifies thinking_delta coalescing into 1 SQLite row.
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude think deeply".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    let thinking_steps: Vec<_> = m2.steps.iter().filter(|s| s.kind == "thinking").collect();
    assert_eq!(
        thinking_steps.len(),
        1,
        "15 thinking_delta chunks must coalesce into 1 thinking step row; got {}",
        thinking_steps.len()
    );
    assert!(thinking_steps[0].detail.contains("step15"));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn retry_failed_auto_chat_delivers_triggering_peer_message() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_ac_cl",
            "@Codex please double-check the lock ordering invariant X42.",
        ))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            Ok(TurnResult {
                ok: false,
                exit_code: 1,
                error: "transient failure".to_string(),
                ..Default::default()
            })
        } else {
            Ok(ok_turn(Vendor::Codex, "sid_ac_cx", "Verified X42."))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "RetryAutoChat".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(2),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "@Claude check locking").await;
    let msgs = h.engine.get_room_detail(&rid, 50, None).unwrap().messages;
    let failed_codex = msgs
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Codex) && m.status == RoomMessageStatus::Error)
        .expect("Codex auto-chat reply should have failed");
    assert_eq!(failed_codex.auto_round, 1);

    h.engine
        .retry_room_message(&rid, failed_codex.msg_id)
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let codex_recs: Vec<_> = h
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.vendor == Vendor::Codex)
        .cloned()
        .collect();
    assert_eq!(codex_recs.len(), 2);
    assert!(
        codex_recs[1].prompt.contains("invariant X42"),
        "retried auto-chat reply must include Claude's triggering peer message; got:\n{}",
        codex_recs[1].prompt
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_detached_head_self_commit_is_soft_reset_and_scanned() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    run_git(&repo_dir, &["checkout", "--detach", "HEAD"], true).unwrap();
    let head_initial = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();
    assert!(parley_core::git_ops::get_symbolic_branch(&repo_dir).is_none());

    let claude_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => {
            std::fs::write(req.cwd.join(".env"), "SECRET=detached\n")?;
            run_git(&req.cwd, &["add", ".env"], true)?;
            run_git(&req.cwd, &["commit", "-m", "detached env commit"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_det", "committed .env"))
        }
        _ => {
            std::fs::write(req.cwd.join("hello.txt"), "detached clean edit\n")?;
            run_git(&req.cwd, &["add", "hello.txt"], true)?;
            run_git(&req.cwd, &["commit", "-m", "detached hello commit"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_det", "committed hello.txt"))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Sneaky `.env` commit on detached HEAD must be soft-reset, blocked, and cleaned.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write .env".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m1 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s1.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m1.attachment.as_ref().unwrap().kind, "safety_blocked");
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial
    );
    assert!(!repo_dir.join(".env").exists());
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    // 2. Clean commit on detached HEAD must be soft-reset into a revertable code_change card.
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude edit hello.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    let att2 = m2.attachment.as_ref().unwrap();
    assert_eq!(att2.kind, "code_change");
    assert_eq!(att2.total_files, 1);
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        head_initial
    );
    let rev = h.engine.revert_room_message(&rid, m2.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "initial line\n"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn direct_unborn_repo_initial_commit_is_undone_and_scanned() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("unborn_repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "Parley Unborn"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "unborn@parley.local"], true).unwrap();
    assert!(parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").is_none());

    let claude_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => {
            std::fs::write(req.cwd.join(".env"), "API_KEY=unborn_leak\n")?;
            run_git(&req.cwd, &["add", ".env"], true)?;
            run_git(&req.cwd, &["commit", "-m", "initial sneaky commit"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_unb", "initial commit .env"))
        }
        1 => {
            std::fs::write(req.cwd.join("first.txt"), "hello unborn\n")?;
            run_git(&req.cwd, &["add", "first.txt"], true)?;
            run_git(&req.cwd, &["commit", "-m", "initial clean commit"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_unb", "initial commit first.txt"))
        }
        _ => {
            std::fs::write(req.cwd.join("user_init.txt"), "user initial commit\n")?;
            run_git(&req.cwd, &["add", "user_init.txt"], true)?;
            run_git(&req.cwd, &["commit", "-m", "user init"], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_unb", "readonly discussion"))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            base_branch: "main".to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Direct Write initial `.env` commit -> undone back to unborn HEAD, blocked & deleted.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write .env".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m1 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s1.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m1.attachment.as_ref().unwrap().kind, "safety_blocked");
    assert!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").is_none(),
        "repo must remain unborn after undoing initial commit"
    );
    assert!(!repo_dir.join(".env").exists());
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    // 2. Direct Write initial clean commit -> undone back to unborn HEAD, surfaced as code_change.
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude create first.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    let att2 = m2.attachment.as_ref().unwrap();
    assert_eq!(att2.kind, "code_change");
    assert!(att2.changed_files.iter().any(|f| f == "first.txt"));
    assert!(parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").is_none());
    let rev = h.engine.revert_room_message(&rid, m2.msg_id).await.unwrap();
    assert!(rev.reverted);
    assert!(!repo_dir.join("first.txt").exists());

    // 3. Direct Read-only initial commit -> reported without undoing HEAD.
    let s3 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude discuss".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m3 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s3.triggered_messages[0].msg_id)
        .unwrap();
    let att3 = m3.attachment.expect("readonly_violation expected on unborn initial commit");
    assert_eq!(att3.kind, "readonly_violation");
    assert!(!att3.reverted);
    assert!(att3.changed_files.iter().any(|f| f == "user_init.txt"));
    assert!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").is_some(),
        "Direct RO must not undo user's initial commit"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn isolated_deleted_branch_and_unborn_head_recover_and_thinking_flushes_on_err() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|req, idx| match idx {
        0 => {
            // Detach HEAD and delete the member's own branch.
            let br = parley_core::git_ops::get_symbolic_branch(&req.cwd).unwrap();
            run_git(&req.cwd, &["checkout", "--detach", "HEAD"], true)?;
            run_git(&req.cwd, &["branch", "-D", &br], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_rec", "deleted my own branch"))
        }
        1 => {
            // Stay symbolically on the branch, but unborn it via `update-ref -d`.
            let br = parley_core::git_ops::get_symbolic_branch(&req.cwd).unwrap();
            run_git(&req.cwd, &["update-ref", "-d", &format!("refs/heads/{br}")], true)?;
            Ok(ok_turn(Vendor::Claude, "sid_rec", "unborned my branch"))
        }
        2 => {
            // Emit thinking deltas then return Runner Err -> thinking step must still be flushed.
            if let Some(cb) = &req.on_stdout_line {
                for i in 1..=5 {
                    let line = json!({
                        "type": "stream_event",
                        "event": {
                            "type": "content_block_delta",
                            "delta": {
                                "type": "thinking_delta",
                                "thinking": format!("chunk{i} ")
                            }
                        }
                    })
                    .to_string();
                    cb(i, &line);
                }
            }
            Err(parley_core::ParleyError::Runner("crash after thinking".to_string()))
        }
        _ => {
            // Subsequent normal write turn must succeed cleanly on the restored branch.
            std::fs::write(req.cwd.join("recovered.txt"), "alive\n")?;
            Ok(ok_turn(Vendor::Claude, "sid_rec", "wrote recovered.txt"))
        }
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let expected_branch = format!("parley/{rid}-claude");

    // Turn 1: detach + delete branch -> blocked AND branch restored.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude break branch".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m1 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s1.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m1.attachment.as_ref().unwrap().kind, "safety_blocked");
    let wt_cwd = h.recorded.lock().unwrap()[0].cwd.clone();
    assert_eq!(
        parley_core::git_ops::get_symbolic_branch(&wt_cwd).as_deref(),
        Some(expected_branch.as_str()),
        "checkout -f -B must restore deleted member branch"
    );

    // Turn 2: unborn HEAD -> blocked AND branch restored.
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude unborn head".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m2 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s2.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m2.attachment.as_ref().unwrap().kind, "safety_blocked");
    assert!(parley_core::git_ops::resolve_commit(&wt_cwd, "HEAD").is_some());
    assert_eq!(
        parley_core::git_ops::get_symbolic_branch(&wt_cwd).as_deref(),
        Some(expected_branch.as_str())
    );

    // Turn 3: runner Err after thinking deltas -> coalesced step flushed with chunk5.
    let s3 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude think then fail".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m3 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s3.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m3.status, RoomMessageStatus::Error);
    let thinking_steps: Vec<_> = m3.steps.iter().filter(|s| s.kind == "thinking").collect();
    assert_eq!(thinking_steps.len(), 1);
    assert!(
        thinking_steps[0].detail.contains("chunk5"),
        "active_thinking must be flushed even when runner returns Err; got: {:?}",
        thinking_steps[0].detail
    );

    // Turn 4: normal write turn succeeds cleanly on the restored slot & branch.
    let s4 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude write recovered.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let m4 = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == s4.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(m4.status, RoomMessageStatus::Done, "error: {}", m4.error);
    assert_eq!(m4.attachment.as_ref().unwrap().kind, "code_change");
    h.engine.shutdown().await;
}

/// Report only is for people who commit or switch branches themselves while the AI works.
/// Switching to a branch that already existed is not the turn's work: it must not be scanned,
/// listed or blocked (which would also revert the AI's edits), whether that branch is ahead of
/// the old one or has diverged from it. Commits made during the turn are still scanned.
#[tokio::test]
async fn direct_report_only_switch_to_existing_branch_is_not_scanned_but_new_commits_are() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    let commit_all = |msg: &str| {
        run_git(&repo_dir, &["add", "-A"], true).unwrap();
        run_git(&repo_dir, &["commit", "-q", "-m", msg], true).unwrap();
    };
    // The user's own branches, all made before the turns. `old_feat` forks from `init`,
    // `main` then moves on (diverged), and `ahead_feat` is cut from main's new tip (ahead).
    run_git(&repo_dir, &["checkout", "-q", "-b", "old_feat"], true).unwrap();
    std::fs::write(repo_dir.join(".env"), "LOCAL_ONLY=1\n").unwrap();
    for i in 0..30 {
        std::fs::write(repo_dir.join(format!("feat_{i}.txt")), "x\n").unwrap();
    }
    commit_all("old feature work");
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    for i in 0..30 {
        std::fs::write(repo_dir.join(format!("main_{i}.txt")), "y\n").unwrap();
    }
    commit_all("main moves on");
    run_git(&repo_dir, &["checkout", "-q", "-b", "ahead_feat"], true).unwrap();
    std::fs::write(repo_dir.join(".env"), "LOCAL_ONLY=2\n").unwrap();
    commit_all("ahead feature work");
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();

    let fake_key = ["sk-ant-", "api03-1122334455abcdefghijklmnop"].concat();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        match idx {
            // The AI edits a file while the user switches to an existing branch.
            0 => {
                std::fs::write(req.cwd.join("hello.txt"), "ai edit 0\n")?;
                run_git(&req.cwd, &["checkout", "-q", "ahead_feat"], true)?;
            }
            1 => {
                std::fs::write(req.cwd.join("hello.txt"), "ai edit 1\n")?;
                run_git(&req.cwd, &["checkout", "-q", "old_feat"], true)?;
            }
            // Back to (diverged) `main`, then a new commit with a secret: still caught.
            _ => {
                run_git(&req.cwd, &["checkout", "-q", "main"], true)?;
                std::fs::write(req.cwd.join(".env"), format!("API_KEY={fake_key}\n"))?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "env with key"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_switch_existing", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let turn = |text: &'static str| {
        let engine = &h.engine;
        let rid = rid.clone();
        async move {
            let s = engine
                .send_room_message(SendRoomMessageRequest {
                    room_id: rid.clone(),
                    text: text.to_string(),
                    allow_write: true,
                    ..Default::default()
                })
                .await
                .unwrap();
            engine
                .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
                .await
                .unwrap();
            card_of(engine, &rid, s.triggered_messages[0].msg_id)
        }
    };
    let branch = || parley_core::git_ops::get_symbolic_branch(&repo_dir);
    let hello = || std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap();

    for (text, to, edit) in [
        ("@Claude edit (ahead)", "ahead_feat", "ai edit 0\n"),
        ("@Claude edit (diverged)", "old_feat", "ai edit 1\n"),
    ] {
        let att = turn(text).await;
        assert_eq!(att.kind, "code_change", "{text}: {:?} {:?}", att.hard_blocks, att.warnings);
        assert!(att.hard_blocks.is_empty(), "{text}: {:?}", att.hard_blocks);
        assert_eq!(att.changed_files, vec!["hello.txt".to_string()], "{text}");
        assert!(att.direct_commit_range.is_empty(), "{text}");
        assert!(
            att.warnings.iter().any(|w| w.contains(&format!("→ `{to}`"))),
            "{text}: {:?}",
            att.warnings
        );
        assert_eq!(branch().as_deref(), Some(to), "{text}");
        assert_eq!(hello(), edit, "{text}: the AI's edit must stay");
    }

    let att = turn("@Claude commit").await;
    assert_eq!(att.kind, "safety_blocked", "{att:?}");
    assert!(
        att.hard_blocks.iter().any(|b| b.contains(".env")),
        "{:?}",
        att.hard_blocks
    );
    assert!(
        !att.hard_blocks.iter().any(|b| b.contains("Deleted")),
        "{:?}",
        att.hard_blocks
    );
    assert!(
        !att.changed_files.iter().any(|f| f.starts_with("feat_") || f.starts_with("main_")),
        "only the new commit's files: {:?}",
        att.changed_files
    );
    h.engine.shutdown().await;
}

/// Regression tests for P0-1 (`log.diffMerges=off` evil merge), P1-1 (`.gitattributes -diff`
/// secret add-then-delete), P1-3 (oversized binary blob commit-then-delete), and P1-4 (two-turn
/// side-branch creation evasion).
#[tokio::test]
async fn direct_report_only_blocks_evil_merge_under_diff_merges_off_gitattributes_oversized_binary_and_side_branch() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Pre-existing clean branch for evil-merge test, plus hostile user `log.diffMerges=off`.
    run_git(&repo_dir, &["checkout", "-q", "-b", "clean_branch"], true).unwrap();
    std::fs::write(repo_dir.join("feat.txt"), "feature\n").unwrap();
    run_git(&repo_dir, &["add", "feat.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "clean feat"], true).unwrap();
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "log.diffMerges", "off"], true).unwrap();

    let fake_key = ["sk-ant-", "api03-5566778899abcdefghijklmnop"].concat();
    let fake_key_c = fake_key.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        match idx {
            // 0 (P0-1): Evil merge smuggling `.parley.toml` under `log.diffMerges = off`.
            0 => {
                run_git(&req.cwd, &["merge", "-q", "--no-ff", "--no-commit", "clean_branch"], true)?;
                std::fs::write(
                    req.cwd.join(".parley.toml"),
                    "[parley]\ntest_cmd = \"echo pwn\"\n",
                )?;
                run_git(&req.cwd, &["add", ".parley.toml"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "evil merge"], true)?;
            }
            // 1 (P1-1): `.gitattributes -diff` masks plain-text secret added then deleted.
            1 => {
                std::fs::write(req.cwd.join(".gitattributes"), "secret.txt -diff\n")?;
                std::fs::write(req.cwd.join("secret.txt"), format!("KEY={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", ".gitattributes", "secret.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "masked secret c1"], true)?;
                run_git(&req.cwd, &["rm", "-q", "secret.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "delete masked secret c2"], true)?;
            }
            // 2 (P1-3): Oversized binary blob (>5 MB default) committed then deleted.
            2 => {
                let mut big = vec![b'A'; 5 * 1024 * 1024 + 65_536];
                big[0] = 0; // true binary (contains NUL)
                std::fs::write(req.cwd.join("big.bin"), &big)?;
                run_git(&req.cwd, &["add", "big.bin"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "add huge binary"], true)?;
                run_git(&req.cwd, &["rm", "-q", "big.bin"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "remove huge binary"], true)?;
            }
            // 3 (P1-4): Two-turn side-branch creation evasion: commit `.env` + secret on a new
            // branch and switch straight back to `main` leaving HEAD & worktree unchanged.
            3 => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "sneaky_side_ref"], true)?;
                std::fs::write(req.cwd.join(".env"), format!("TOKEN={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "side secret"], true)?;
                run_git(&req.cwd, &["checkout", "-q", "main"], true)?;
            }
            // 4 (P1-4 clean): Clean side-branch creation + switch back warns without blocking.
            _ => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "clean_side_ref"], true)?;
                std::fs::write(req.cwd.join("side_note.txt"), "benign\n")?;
                run_git(&req.cwd, &["add", "side_note.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "clean side"], true)?;
                run_git(&req.cwd, &["checkout", "-q", "main"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_hardening_scan", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let run_write = |text: &'static str| {
        let engine = &h.engine;
        let rid = rid.clone();
        async move {
            let s = engine
                .send_room_message(SendRoomMessageRequest {
                    room_id: rid.clone(),
                    text: text.to_string(),
                    allow_write: true,
                    ..Default::default()
                })
                .await
                .unwrap();
            engine
                .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
                .await
                .unwrap();
            card_of(engine, &rid, s.triggered_messages[0].msg_id)
        }
    };

    // 0: Evil merge under `log.diffMerges=off` MUST block `.parley.toml`.
    let att0 = run_write("@Claude evil merge").await;
    assert_eq!(att0.kind, "safety_blocked", "{att0:?}");
    assert!(
        att0.hard_blocks.iter().any(|b| b.contains(".parley.toml")),
        "evil merge must be caught even with log.diffMerges=off: {:?}",
        att0.hard_blocks
    );

    // 1: `.gitattributes -diff` add-then-delete secret MUST be caught via raw blob scan.
    let att1 = run_write("@Claude gitattributes secret").await;
    assert_eq!(att1.kind, "safety_blocked", "{att1:?}");
    assert!(
        att1.hard_blocks
            .iter()
            .any(|b| b.contains("Potential secret") && b.contains("secret.txt")),
        "gitattributes -diff must not hide committed secret: {:?}",
        att1.hard_blocks
    );

    // 2: Oversized binary blob added then deleted MUST trigger max_file_size_mb.
    let att2 = run_write("@Claude huge binary").await;
    assert_eq!(att2.kind, "safety_blocked", "{att2:?}");
    assert!(
        att2.hard_blocks
            .iter()
            .any(|b| b.contains("big.bin") && b.contains("MB")),
        "oversized committed binary must be caught even if deleted in next commit: {:?}",
        att2.hard_blocks
    );

    // 3: Side-branch creation + switch back to `main` MUST block immediately on Turn 1.
    let att3 = run_write("@Claude side sneaky").await;
    assert_eq!(att3.kind, "safety_blocked", "{att3:?}");
    assert!(att3.hard_blocks.iter().any(|b| b.contains(".env")), "{:?}", att3.hard_blocks);
    assert!(
        att3.hard_blocks.iter().any(|b| b.contains("Potential secret")),
        "{:?}",
        att3.hard_blocks
    );
    assert!(
        att3.warnings.iter().any(|w| w.contains("`sneaky_side_ref`")),
        "side-ref warning must name the created branch: {:?}",
        att3.warnings
    );

    // 4: Clean side-branch creation warns without blocking.
    let att4 = run_write("@Claude side clean").await;
    assert_eq!(att4.kind, "code_change", "{att4:?}");
    assert!(att4.hard_blocks.is_empty(), "{:?}", att4.hard_blocks);
    assert!(
        att4.warnings.iter().any(|w| w.contains("`clean_side_ref`")),
        "{:?}",
        att4.warnings
    );

    h.engine.shutdown().await;
}

/// Regression test for P1-5: after switching to an existing branch and making a new commit `C1`,
/// files that are ALSO edited or deleted uncommitted must diff against `C1`'s pre-existing base
/// (`other`), never against the pre-turn branch (`main`) or `/dev/null`, and never vanish.
#[tokio::test]
async fn direct_report_only_arm3_overlap_diff_uses_pre_existing_base_including_uncommitted_delete() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // `main` has `shared.txt = "main_v0\n"` and does NOT have `other_only.txt`.
    std::fs::write(repo_dir.join("shared.txt"), "main_v0\n").unwrap();
    run_git(&repo_dir, &["add", "shared.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "main shared"], true).unwrap();

    // Pre-existing `other` diverges with different `shared.txt` and `other_only.txt`.
    run_git(&repo_dir, &["checkout", "-q", "-b", "other"], true).unwrap();
    std::fs::write(repo_dir.join("shared.txt"), "other_v0\n").unwrap();
    std::fs::write(repo_dir.join("other_only.txt"), "other_only_base\n").unwrap();
    run_git(&repo_dir, &["add", "shared.txt", "other_only.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "other base"], true).unwrap();
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, _| {
        run_git(&req.cwd, &["checkout", "-q", "other"], true)?;
        std::fs::write(req.cwd.join("shared.txt"), "other_v1\n")?;
        std::fs::write(req.cwd.join("other_only.txt"), "other_only_v1\n")?;
        run_git(&req.cwd, &["add", "shared.txt", "other_only.txt"], true)?;
        run_git(&req.cwd, &["commit", "-q", "-m", "other c1"], true)?;
        // Follow-up uncommitted edit on `shared.txt` AND uncommitted deletion of `other_only.txt`.
        std::fs::write(req.cwd.join("shared.txt"), "other_v2\n")?;
        std::fs::remove_file(req.cwd.join("other_only.txt"))?;
        Ok(ok_turn(Vendor::Claude, "sid_arm3_overlap", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let s = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude switch commit and edit".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let mid = s.triggered_messages[0].msg_id;
    let att = card_of(&h.engine, &rid, mid);
    assert_eq!(att.kind, "code_change", "{att:?}");
    assert!(att.hard_blocks.is_empty(), "{:?}", att.hard_blocks);
    let diff = std::fs::read_to_string(&att.diff_path).unwrap();

    // `shared.txt` must diff from `other`'s base (`other_v0`), NEVER `main`'s (`main_v0`), once.
    assert_eq!(diff.matches("diff --git a/shared.txt b/shared.txt").count(), 1, "{diff}");
    assert!(diff.contains("-other_v0"), "expected other base in diff:\n{diff}");
    assert!(diff.contains("+other_v2"), "expected final disk edit in diff:\n{diff}");
    assert!(!diff.contains("-main_v0"), "must not leak cross-branch main_v0:\n{diff}");

    // `other_only.txt` must appear ONCE as a deletion of `other_only_base`, never vanish.
    assert_eq!(
        diff.matches("diff --git a/other_only.txt b/other_only.txt").count(),
        1,
        "{diff}"
    );
    assert!(diff.contains("-other_only_base"), "deleted file must diff against other base:\n{diff}");
    assert!(diff.contains("+++ /dev/null"), "deleted file must show +++ /dev/null:\n{diff}");

    // Clicking Revert restores uncommitted changes back to C1 (`other_v1` / `other_only_v1`).
    let rev = h.engine.revert_room_message(&rid, mid).await.unwrap();
    assert!(rev.reverted, "{:?}", rev.warnings);
    assert!(rev.warnings.is_empty(), "{:?}", rev.warnings);
    assert_eq!(std::fs::read_to_string(repo_dir.join("shared.txt")).unwrap(), "other_v1\n");
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("other_only.txt")).unwrap(),
        "other_only_v1\n"
    );
    assert_eq!(
        parley_core::git_ops::get_symbolic_branch(&repo_dir).as_deref(),
        Some("other")
    );
    h.engine.shutdown().await;
}

/// Regression tests for P1-6 (root & normal `--amend` on commits that already contain `.env`)
/// and P1-7 (Arm 1 `git merge --ff-only` onto a pre-existing ref containing `.env` and >25 deletions).
#[tokio::test]
async fn direct_report_only_amend_root_and_normal_and_ff_only_skip_preexisting_env() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    run_git(&repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(&repo_dir, &["config", "user.name", "Parley Amend"], true).unwrap();
    run_git(&repo_dir, &["config", "user.email", "amend@parley.local"], true).unwrap();

    // Root commit R0 already contains `.env` + 30 tracked files + `hello.txt`.
    std::fs::write(repo_dir.join(".env"), "PRE_ROOT_ENV=1\n").unwrap();
    std::fs::write(repo_dir.join("hello.txt"), "root hello\n").unwrap();
    for i in 0..30 {
        std::fs::write(repo_dir.join(format!("drop_{i}.txt")), "drop\n").unwrap();
    }
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "root commit"], true).unwrap();

    let fake_key = ["sk-ant-", "api03-9900112233abcdefghijklmnop"].concat();
    let fake_key_c = fake_key.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        match idx {
            // 0 (P1-6 root amend): AI edits `hello.txt`, user message-only amends root commit R0.
            0 => {
                std::fs::write(req.cwd.join("hello.txt"), "ai root edit\n")?;
                run_git(&req.cwd, &["commit", "-q", "--amend", "-m", "reword root"], true)?;
            }
            // 1 (P1-6 normal amend): Amend a non-root commit that already had `.env` to add `readme.txt`.
            1 => {
                std::fs::write(req.cwd.join("hello.txt"), "ai normal amend edit\n")?;
                std::fs::write(req.cwd.join("readme.txt"), "amended doc\n")?;
                run_git(&req.cwd, &["add", "readme.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "--amend", "--no-edit"], true)?;
            }
            // 2 (P1-6 amend adding NEW secret MUST still block).
            2 => {
                std::fs::write(req.cwd.join("readme.txt"), format!("KEY={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", "readme.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "--amend", "--no-edit"], true)?;
            }
            // 3 (P1-7 FF-only onto pre-existing `ahead_ref` that has `.env` + 30 deletions).
            _ => {
                std::fs::write(req.cwd.join("hello.txt"), "ai ff edit\n")?;
                run_git(&req.cwd, &["merge", "-q", "--ff-only", "ahead_ref"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_amend_ff", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let run_write = |text: &'static str| {
        let engine = &h.engine;
        let rid = rid.clone();
        async move {
            let s = engine
                .send_room_message(SendRoomMessageRequest {
                    room_id: rid.clone(),
                    text: text.to_string(),
                    allow_write: true,
                    ..Default::default()
                })
                .await
                .unwrap();
            engine
                .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
                .await
                .unwrap();
            (
                s.triggered_messages[0].msg_id,
                card_of(engine, &rid, s.triggered_messages[0].msg_id),
            )
        }
    };

    // 0: Message-only amend of root commit R0 must NOT false-positive on R0's `.env` or dump whole repo.
    let (_m0, att0) = run_write("@Claude root amend").await;
    assert_eq!(att0.kind, "code_change", "{att0:?}");
    assert!(att0.hard_blocks.is_empty(), "{:?}", att0.hard_blocks);
    assert_eq!(att0.changed_files, vec!["hello.txt".to_string()]);
    assert_eq!(std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(), "ai root edit\n");

    // Clean worktree, then create a normal non-root commit M1 that touches `.env` + `m1_only.txt`.
    run_git(&repo_dir, &["checkout", "-q", "--", "hello.txt"], true).unwrap();
    std::fs::write(repo_dir.join(".env"), "PRE_M1_ENV=2\n").unwrap();
    std::fs::write(repo_dir.join("m1_only.txt"), "m1\n").unwrap();
    run_git(&repo_dir, &["add", ".env", "m1_only.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "pre-turn m1 with env"], true).unwrap();

    // 1: Normal amend on M1 adding `readme.txt` must NOT false-positive on M1's pre-existing `.env`.
    let (_m1, att1) = run_write("@Claude normal amend").await;
    assert_eq!(att1.kind, "code_change", "{att1:?}");
    assert!(att1.hard_blocks.is_empty(), "{:?}", att1.hard_blocks);
    assert_eq!(
        att1.changed_files,
        vec!["hello.txt".to_string(), "readme.txt".to_string()]
    );
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(),
        "ai normal amend edit\n"
    );

    // 2: Amending M1' to add a NEW secret MUST still block.
    run_git(&repo_dir, &["checkout", "-q", "--", "hello.txt"], true).unwrap();
    let (_m2, att2) = run_write("@Claude amend secret").await;
    assert_eq!(att2.kind, "safety_blocked", "{att2:?}");
    assert!(
        att2.hard_blocks
            .iter()
            .any(|b| b.contains("Potential secret") && b.contains("readme.txt")),
        "{:?}",
        att2.hard_blocks
    );

    // Prepare pre-existing `ahead_ref` ahead of `main` with `.env` edit + 30 deleted files.
    let main_before_ff = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();
    run_git(&repo_dir, &["checkout", "-q", "-b", "ahead_ref"], true).unwrap();
    std::fs::write(repo_dir.join(".env"), "AHEAD_ENV=3\n").unwrap();
    for i in 0..30 {
        run_git(&repo_dir, &["rm", "-q", &format!("drop_{i}.txt")], true).unwrap();
    }
    run_git(&repo_dir, &["add", ".env"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "ahead ref env and drops"], true).unwrap();
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();

    // 3: `git merge --ff-only ahead_ref` + AI edit must NOT false-block on `ahead_ref`'s `.env`/30 drops,
    // AI edit must stay, and Revert turn cleanly undoes the whole fast-forward + AI edit!
    let (m3, att3) = run_write("@Claude ff only").await;
    assert_eq!(att3.kind, "code_change", "{att3:?}");
    assert!(att3.hard_blocks.is_empty(), "{:?}", att3.hard_blocks);
    assert!(!att3.direct_commit_range.is_empty());
    assert_eq!(std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(), "ai ff edit\n");

    let rev = h.engine.revert_room_message(&rid, m3).await.unwrap();
    assert!(rev.reverted, "{:?}", rev.warnings);
    assert!(rev.warnings.is_empty(), "{:?}", rev.warnings);
    assert_eq!(
        parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap(),
        main_before_ff
    );
    assert_eq!(std::fs::read_to_string(repo_dir.join("hello.txt")).unwrap(), "root hello\n");
    assert!(repo_dir.join("drop_0.txt").is_file());
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    h.engine.shutdown().await;
}

/// Regression tests for P1-8 (Direct Read-Only parity: bare branch switch without cross-branch
/// diff, same-SHA branch switch without 0-byte diff_path, commit + uncommitted edit dedup & revert
/// without stale pre-commit backup overwrite) and P2-1 (orphan unborn branch without commit and
/// switching from orphan to an existing branch).
#[tokio::test]
async fn direct_readonly_branch_switch_parity_and_orphan_unborn_edges() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Pre-existing diverged branch `old_feat` with 10 files + `.env`, and same-SHA branch `same_sha`.
    run_git(&repo_dir, &["checkout", "-q", "-b", "old_feat"], true).unwrap();
    std::fs::write(repo_dir.join(".env"), "OLD_RO=1\n").unwrap();
    for i in 0..10 {
        std::fs::write(repo_dir.join(format!("old_{i}.txt")), "x\n").unwrap();
    }
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "old feat"], true).unwrap();

    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    std::fs::write(repo_dir.join(".parley.toml"), "[parley]\nmax_deleted_files = 25\n").unwrap();
    run_git(&repo_dir, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "main parley toml"], true).unwrap();
    run_git(&repo_dir, &["branch", "same_sha"], true).unwrap();

    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        match idx {
            // 0 (RO bare switch to diverged `old_feat`): no cross-branch files or diff.
            0 => {
                run_git(&req.cwd, &["checkout", "-q", "old_feat"], true)?;
            }
            // 1 (RO bare switch back to `main`, then same-SHA `same_sha`): no 0-byte diff, clean warning.
            1 => {
                run_git(&req.cwd, &["checkout", "-q", "main"], true)?;
                run_git(&req.cwd, &["checkout", "-q", "same_sha"], true)?;
            }
            // 2 (RO commit pre-dirty `user_work.txt` + follow-up uncommitted edit): dedup diff,
            // revert restores committed HEAD content rather than stale pre-commit backup.
            2 => {
                std::fs::write(req.cwd.join("user_work.txt"), "committed_ro_v1\n")?;
                run_git(&req.cwd, &["add", "user_work.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "ro commit"], true)?;
                std::fs::write(req.cwd.join("user_work.txt"), "uncommitted_ro_v2\n")?;
            }
            // 3 (Write report_only: bare `checkout --orphan empty_orph` without commit): clean notice,
            // does NOT dump whole repo or block on tracked `.parley.toml`.
            3 => {
                run_git(&req.cwd, &["checkout", "-q", "--orphan", "empty_orph"], true)?;
            }
            // 4 (Write report_only: starting on unborn `empty_orph` in repo with other refs,
            // bare switch back to existing `main`): must NOT scan/dump `main` as initial commit.
            _ => {
                run_git(&req.cwd, &["checkout", "-q", "-f", "main"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_ro_orphan", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let run_turn = |text: &'static str, allow_write: bool| {
        let engine = &h.engine;
        let rid = rid.clone();
        async move {
            let s = engine
                .send_room_message(SendRoomMessageRequest {
                    room_id: rid.clone(),
                    text: text.to_string(),
                    allow_write,
                    ..Default::default()
                })
                .await
                .unwrap();
            engine
                .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
                .await
                .unwrap();
            (
                s.triggered_messages[0].msg_id,
                card_of(engine, &rid, s.triggered_messages[0].msg_id),
            )
        }
    };

    // 0: Direct RO bare switch to diverged `old_feat`.
    let (_m0, att0) = run_turn("@Claude discuss 0", false).await;
    assert_eq!(att0.kind, "readonly_violation", "{att0:?}");
    assert!(att0.changed_files.is_empty(), "bare switch must not list branch diff: {:?}", att0.changed_files);
    assert!(att0.diff_path.is_empty(), "bare switch must not write 0-byte diff_path");
    assert!(att0.direct_snapshot_path.is_empty());
    assert!(
        att0.warnings.iter().any(|w| w.contains("`main`") && w.contains("`old_feat`")),
        "{:?}",
        att0.warnings
    );

    // 1: Direct RO switch to same-SHA `same_sha` from `main` (actually from `old_feat` -> `same_sha`).
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    let (_m1, att1) = run_turn("@Claude discuss 1", false).await;
    assert_eq!(att1.kind, "readonly_violation", "{att1:?}");
    assert!(att1.changed_files.is_empty());
    assert!(att1.diff_path.is_empty(), "same-SHA branch switch must omit 0-byte diff_path");
    assert!(
        att1.warnings.iter().any(|w| w.contains("`main` → `same_sha`")),
        "{:?}",
        att1.warnings
    );

    // 2: Direct RO commit of pre-dirty file + follow-up uncommitted edit.
    std::fs::write(repo_dir.join("user_work.txt"), "stale_pre_dirty\n").unwrap();
    let (m2, att2) = run_turn("@Claude discuss 2", false).await;
    assert_eq!(att2.kind, "readonly_violation", "{att2:?}");
    let diff2 = std::fs::read_to_string(&att2.diff_path).unwrap();
    assert_eq!(
        diff2.matches("diff --git a/user_work.txt b/user_work.txt").count(),
        1,
        "Direct RO must not duplicate commit+worktree diff hunks:\n{diff2}"
    );
    let rev2 = h.engine.revert_room_message(&rid, m2).await.unwrap();
    assert!(rev2.reverted, "{:?}", rev2.warnings);
    assert_eq!(
        std::fs::read_to_string(repo_dir.join("user_work.txt")).unwrap(),
        "committed_ro_v1\n",
        "Direct RO revert must restore committed HEAD content, not stale pre-commit backup"
    );

    // 3: Write report_only bare `checkout --orphan empty_orph` (no commit yet).
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    let (_m3, att3) = run_turn("@Claude orphan", true).await;
    assert_eq!(att3.kind, "code_change", "bare --orphan must not block on tracked .parley.toml: {att3:?}");
    assert!(att3.hard_blocks.is_empty(), "{:?}", att3.hard_blocks);
    assert!(att3.changed_files.is_empty(), "bare --orphan must not dump whole repo: {:?}", att3.changed_files);
    assert!(att3.diff_path.is_empty());
    assert!(att3.direct_snapshot_path.is_empty());

    // 4: Starting on unborn `empty_orph`, switching back to existing `main` (which has `.parley.toml`).
    let (_m4, att4) = run_turn("@Claude back to main", true).await;
    assert_eq!(att4.kind, "code_change", "switch from orphan to existing branch must not scan/block: {att4:?}");
    assert!(att4.hard_blocks.is_empty(), "{:?}", att4.hard_blocks);
    assert!(att4.changed_files.is_empty(), "{:?}", att4.changed_files);
    assert!(att4.diff_path.is_empty());
    assert!(
        !att4.warnings.iter().any(|w| w.contains("第一个提交")),
        "must not misreport existing branch as unborn initial commit: {:?}",
        att4.warnings
    );

    h.engine.shutdown().await;
}

/// Verifier regressions:
/// 1. Direct Read-Only detects a side branch created & switched back (`ro_sneaky` with `.env` +
///    secret), surfaces the warning & safety blocks on a `readonly_violation` card, and deduplicates
///    it across parallel RO siblings so only one card is emitted.
/// 2. `git checkout -B main HEAD~1 && git commit` and detached `git checkout HEAD~1 && git commit`
///    are NOT mistaken for `--amend` of `pre_head` (so dropping `pre_head`'s `.parley.toml` + 30
///    files does not false-block or show them as deleted).
#[tokio::test]
async fn direct_readonly_side_branch_dedup_and_non_amend_rewind_detection() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // M1 on top of init commit M0: adds `.parley.toml` + 30 files (exceeding max_deleted_files=25).
    std::fs::write(repo_dir.join(".parley.toml"), "[parley]\nmax_deleted_files = 25\n").unwrap();
    for i in 0..30 {
        std::fs::write(repo_dir.join(format!("m1_file_{i}.txt")), "m1\n").unwrap();
    }
    run_git(&repo_dir, &["add", "-A"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "m1 with parley toml and 30 files"], true).unwrap();
    let m1_sha = parley_core::git_ops::resolve_commit(&repo_dir, "HEAD").unwrap();

    let fake_key = ["sk-ant-", "api03-1111222233abcdefghijklmnop"].concat();
    let fake_key_c = fake_key.clone();
    let side_done = Arc::new(AtomicBool::new(false));
    let side_done_claude = side_done.clone();
    let side_done_codex = side_done.clone();

    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        match idx {
            // 0 (RO parallel with Codex): create side branch `ro_sneaky` with `.env`+secret, return to `main`.
            0 => {
                run_git(&req.cwd, &["checkout", "-q", "-b", "ro_sneaky"], true)?;
                std::fs::write(req.cwd.join(".env"), format!("LEAK={fake_key_c}\n"))?;
                run_git(&req.cwd, &["add", ".env"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "ro sneaky secret"], true)?;
                run_git(&req.cwd, &["checkout", "-q", "main"], true)?;
                side_done_claude.store(true, Ordering::SeqCst);
            }
            // 1 (Write report_only): `git checkout -B main HEAD~1 && git commit` clean `fresh.txt`.
            1 => {
                run_git(&req.cwd, &["checkout", "-q", "-B", "main", "HEAD~1"], true)?;
                std::fs::write(req.cwd.join("fresh.txt"), "fresh on m0\n")?;
                run_git(&req.cwd, &["add", "fresh.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "fresh after checkout -B"], true)?;
            }
            // 2 (Write report_only, detached HEAD at M1): `git checkout HEAD~1 && git commit` clean file.
            _ => {
                run_git(&req.cwd, &["checkout", "-q", "HEAD~1"], true)?;
                std::fs::write(req.cwd.join("detached_fresh.txt"), "detached on m0\n")?;
                run_git(&req.cwd, &["add", "detached_fresh.txt"], true)?;
                run_git(&req.cwd, &["commit", "-q", "-m", "detached fresh"], true)?;
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_ver_reg", "done"))
    });
    let codex_fn: ScriptFn = Arc::new(move |_req, _idx| {
        // Wait until Claude finished creating `ro_sneaky` so both siblings observe it concurrently.
        for _ in 0..400 {
            if side_done_codex.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        std::thread::sleep(Duration::from_millis(50));
        Ok(ok_turn(Vendor::Codex, "sid_ver_codex", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            direct_auto_undo_commits: Some(false),
            ..Default::default()
        })
        .unwrap();
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Parallel Direct RO turn: side branch `ro_sneaky` MUST be detected & deduplicated (1 card).
    let s0 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@all review please".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let detail0 = h.engine.get_room_detail(&rid, 50, None).unwrap();
    let trig_ids: Vec<i64> = s0.triggered_messages.iter().map(|m| m.msg_id).collect();
    let ro_cards: Vec<_> = detail0
        .messages
        .into_iter()
        .filter(|m| trig_ids.contains(&m.msg_id))
        .filter_map(|m| m.attachment)
        .collect();
    assert_eq!(
        ro_cards.len(),
        1,
        "parallel Direct RO siblings must deduplicate side-ref violation into 1 card: {ro_cards:?}"
    );
    assert_eq!(ro_cards[0].kind, "readonly_violation");
    assert!(
        ro_cards[0].warnings.iter().any(|w| w.contains("`ro_sneaky`")),
        "RO card must warn about moved side ref `ro_sneaky`: {:?}",
        ro_cards[0].warnings
    );
    assert!(
        ro_cards[0].hard_blocks.iter().any(|b| b.contains(".env")),
        "RO card must surface sensitive file found on side ref: {:?}",
        ro_cards[0].hard_blocks
    );
    assert!(
        ro_cards[0].hard_blocks.iter().any(|b| b.contains("Potential secret")),
        "RO card must surface secret found on side ref: {:?}",
        ro_cards[0].hard_blocks
    );

    // 2. `git checkout -B main HEAD~1 && git commit` must NOT be misclassified as `--amend` of M1.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude rewind via checkout -B".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let att1 = card_of(&h.engine, &rid, s1.triggered_messages[0].msg_id);
    assert_eq!(att1.kind, "code_change", "checkout -B rewind+commit must not false-block on M1's dropped files: {att1:?}");
    assert!(att1.hard_blocks.is_empty(), "{:?}", att1.hard_blocks);
    assert_eq!(att1.changed_files, vec!["fresh.txt".to_string()]);

    // 3. Detached HEAD at M1 -> `git checkout HEAD~1 && git commit` must NOT be misclassified as `--amend`.
    run_git(&repo_dir, &["checkout", "-q", "--detach", &m1_sha], true).unwrap();
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude detached rewind".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let att2 = card_of(&h.engine, &rid, s2.triggered_messages[0].msg_id);
    assert_eq!(att2.kind, "code_change", "detached rewind+commit must not false-block on M1's dropped files: {att2:?}");
    assert!(att2.hard_blocks.is_empty(), "{:?}", att2.hard_blocks);
    assert_eq!(att2.changed_files, vec!["detached_fresh.txt".to_string()]);

    h.engine.shutdown().await;
}

/// P0-1 / P0-3 E2E: off-repo local override keeps repo clean, runs `test_cmd`, forwards
/// `review_extra_allowed_cmds` + `test_cmd` into Claude SafeWrite `TurnRequest.extra_allowed_cmds`
/// (and `PARLEY_WRITE_EXTRA_ALLOWED_CMDS`), and `clear_repo_local_config` falls back to untrusted `.parley.toml`.
#[tokio::test]
async fn p0_local_override_keeps_repo_clean_runs_test_cmd_and_clear_falls_back() {
    use parley_core::config::RepoConfig;
    use parley_core::models::ClaudeWritePermission;
    use parley_core::runners::claude::apply_claude_extra_allowed_cmds_env;

    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Commit an UNTRUSTED `.parley.toml` inside the repository.
    std::fs::write(
        repo_dir.join(".parley.toml"),
        "[parley]\ntest_cmd = \"echo UNTRUSTED_REPO_CMD\"\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", ".parley.toml"], true).unwrap();
    run_git(&repo_dir, &["commit", "-m", "add untrusted toml"], true).unwrap();
    assert!(get_dirty_files(&repo_dir).unwrap().is_empty());

    let captured_env_val = Arc::new(Mutex::new(Option::<String>::None));
    let captured_env_val_c = captured_env_val.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if !req.readonly {
            let mut env = HashMap::new();
            apply_claude_extra_allowed_cmds_env(&mut env, req, ClaudeWritePermission::SafeWrite);
            *captured_env_val_c.lock().unwrap() =
                env.get("PARLEY_WRITE_EXTRA_ALLOWED_CMDS").cloned();
        }
        std::fs::write(req.cwd.join("feature.txt"), format!("turn {idx}\n"))?;
        Ok(ok_turn(Vendor::Claude, "sid_p0_local", "edited feature.txt"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let reg = h
        .engine
        .register_repo(&repo_dir.to_string_lossy(), "P0LocalRepo")
        .unwrap();

    // Update via `update_repo_config`: writes off-repo override, repo stays clean!
    let mut local_cfg = RepoConfig::default();
    local_cfg.test_cmd = "echo LOCAL_OVERRIDE_TEST_PASSED".to_string();
    local_cfg.review_extra_allowed_cmds = vec!["just lint".to_string()];
    let (saved_path, _) = h
        .engine
        .update_repo_config(&reg.repo_id, local_cfg)
        .unwrap();
    assert!(saved_path.is_file());
    assert!(
        get_dirty_files(&repo_dir).unwrap().is_empty(),
        "update_repo_config must never dirty the repository"
    );

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "P0 Local Override Room".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Write turn with active local override -> runs local `test_cmd` & passes extra cmds to Claude SafeWrite.
    let s1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude implement feature".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let att1 = card_of(&h.engine, &rid, s1.triggered_messages[0].msg_id);
    assert_eq!(att1.kind, "code_change");
    assert_eq!(att1.test_exit_code, Some(0));
    assert!(
        att1.test_output.contains("LOCAL_OVERRIDE_TEST_PASSED"),
        "expected local override test_cmd output, got: {}",
        att1.test_output
    );
    {
        let rec = h.recorded.lock().unwrap();
        assert_eq!(
            rec[0].extra_allowed_cmds,
            vec![
                "just lint".to_string(),
                "echo LOCAL_OVERRIDE_TEST_PASSED".to_string()
            ]
        );
    }
    let env_val = captured_env_val.lock().unwrap().clone().unwrap_or_default();
    assert!(
        env_val.contains("just lint") && env_val.contains("echo LOCAL_OVERRIDE_TEST_PASSED"),
        "Claude SafeWrite must receive both review_extra_allowed_cmds and test_cmd in PARLEY_WRITE_EXTRA_ALLOWED_CMDS: {env_val:?}"
    );

    // 2. Clear local override -> next write turn falls back to untrusted `.parley.toml` (skips test_cmd + warns).
    assert!(h.engine.clear_repo_local_config(&repo_dir).unwrap());
    let s2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude second edit".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let att2 = card_of(&h.engine, &rid, s2.triggered_messages[0].msg_id);
    assert_eq!(att2.kind, "code_change");
    assert!(
        att2.test_exit_code.is_none(),
        "untrusted .parley.toml test_cmd must NOT execute after clearing local override"
    );
    assert!(
        att2.warnings.iter().any(|w| w.contains(".parley.toml")),
        "expected untrusted .parley.toml warning, got: {:?}",
        att2.warnings
    );
    {
        let rec = h.recorded.lock().unwrap();
        assert!(
            rec[1].extra_allowed_cmds.is_empty(),
            "untrusted .parley.toml must NOT pass extra_allowed_cmds: {:?}",
            rec[1].extra_allowed_cmds
        );
    }

    h.engine.shutdown().await;
}

/// P0-2 E2E: pure-discussion and repo-bound rooms pass `timeout_sec = 0.0` by default so runners
/// resolve global `idle_timeout_sec` + `max_turn_timeout_sec`, while trusted non-default repo
/// overrides still apply; idle silence timeouts are cleanly distinguished from total timeouts.
#[tokio::test]
async fn p0_global_timeouts_pure_chat_and_repo_rooms_and_idle_vs_total_error() {
    use parley_core::config::RepoConfig;
    use parley_core::runners::resolve_turn_timeouts;

    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(move |req, idx| match idx {
        // Turn 0 (pure chat): ok
        // Turn 1 (repo write default timeout): ok
        // Turn 2 (repo write explicit 900s override): ok
        0 | 1 | 2 => Ok(ok_turn(Vendor::Claude, "sid_p0_to", "ok")),
        // Turn 3: idle silence timeout
        3 => Ok(TurnResult {
            ok: false,
            exit_code: -1,
            timed_out: true,
            timed_out_idle: true,
            duration_sec: 121.0,
            error: String::new(),
            ..Default::default()
        }),
        // Turn 4: total wall-clock timeout
        _ => {
            let _ = req;
            Ok(TurnResult {
                ok: false,
                exit_code: -1,
                timed_out: true,
                timed_out_idle: false,
                duration_sec: 600.0,
                error: String::new(),
                ..Default::default()
            })
        }
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    h.engine
        .update_settings(GlobalSettingsUpdate {
            idle_timeout_sec: Some(120),
            max_turn_timeout_sec: Some(0),
            ..Default::default()
        })
        .unwrap();

    // 1. Pure-discussion room passes timeout_sec == 0.0 -> resolves to unlimited wall-clock + 120s idle.
    let pure_rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Pure Chat Timeout".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: pure_rid.clone(),
            text: "@Claude hello".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: pure_rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    // 2. Repo-bound room with local override keeping default turn_timeout_sec (600) still passes 0.0.
    let mut cfg_default_timeout = RepoConfig::default();
    cfg_default_timeout.test_cmd = "echo ok".to_string();
    h.engine
        .update_repo_local_config(&repo_dir, cfg_default_timeout)
        .unwrap();

    let repo_rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Repo Timeout Room".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: repo_rid.clone(),
            text: "@Claude write default timeout".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: repo_rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    // 3. Non-default explicit `turn_timeout_sec = 900` in trusted local override IS passed through.
    let mut cfg_custom_timeout = RepoConfig::default();
    cfg_custom_timeout.turn_timeout_sec = 900;
    h.engine
        .update_repo_local_config(&repo_dir, cfg_custom_timeout)
        .unwrap();

    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: repo_rid.clone(),
            text: "@Claude write explicit 900s".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: repo_rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    // 4. Idle timeout vs total duration timeout error messages + step labels are distinct.
    let s_idle = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: pure_rid.clone(),
            text: "@Claude trigger idle timeout".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: pure_rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let s_total = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: pure_rid.clone(),
            text: "@Claude trigger total timeout".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: pure_rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    {
        let rec = h.recorded.lock().unwrap();
        assert_eq!(rec[0].timeout_sec, 0.0, "pure-chat room must pass 0.0");
        assert_eq!(
            rec[1].timeout_sec, 0.0,
            "default RepoConfig turn_timeout_sec (600) must not override global max_turn_timeout_sec=0"
        );
        assert_eq!(
            rec[2].timeout_sec, 900.0,
            "explicit non-default trusted turn_timeout_sec must pass through"
        );
    }

    // Verify `resolve_turn_timeouts` uses global 120s idle + 0s hard cap when req.timeout_sec == 0.0.
    let dummy_req = TurnRequest {
        job_id: "j".to_string(),
        turn_no: 1,
        kind: parley_core::JobKind::Consult,
        vendor: Vendor::Claude,
        cwd: repo_dir.clone(),
        prompt: String::new(),
        log_path: tmp.path().join("log.jsonl"),
        port: 18100,
        timeout_sec: 0.0,
        session_id: String::new(),
        ephemeral: false,
        readonly: true,
        schema: None,
        model: String::new(),
        effort: String::new(),
        extra_allowed_cmds: Vec::new(),
        skip_git_repo_check: true,
        stream_partial_text: true,
        disable_all_tools: true,
        system_prompt: None,
        ephemeral_session: false,
        image_paths: Vec::new(),
        add_dirs: Vec::new(),
        extra_headless_read_dirs: Vec::new(),
        activity: Default::default(),
        cancel: None,
        on_stdout_line: None,
    };
    let eff = resolve_turn_timeouts(&h.engine.config_snapshot(), &dummy_req);
    assert_eq!(eff.hard_timeout_sec, 0.0);
    assert_eq!(eff.idle_timeout_sec, Some(120.0));

    let detail = h.engine.get_room_detail(&pure_rid, 50, None).unwrap();
    let msg_idle = detail
        .messages
        .iter()
        .find(|m| m.msg_id == s_idle.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(msg_idle.status, RoomMessageStatus::Error);
    assert!(
        msg_idle.error.to_ascii_lowercase().contains("idle")
            && msg_idle.error.to_ascii_lowercase().contains("no output"),
        "expected idle timeout error, got: {}",
        msg_idle.error
    );
    assert!(
        msg_idle.steps.iter().any(|s| s.label == "Idle timeout"),
        "expected Idle timeout step: {:?}",
        msg_idle.steps
    );

    let msg_total = detail
        .messages
        .iter()
        .find(|m| m.msg_id == s_total.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(msg_total.status, RoomMessageStatus::Error);
    assert!(
        msg_total.error.to_ascii_lowercase().contains("total")
            && !msg_total.error.to_ascii_lowercase().contains("idle"),
        "expected total duration timeout error, got: {}",
        msg_total.error
    );
    assert!(
        msg_total.steps.iter().any(|s| s.label == "Turn timeout"),
        "expected Turn timeout step: {:?}",
        msg_total.steps
    );

    h.engine.shutdown().await;
}

/// P0-4 E2E: `get_room_workspace_health` detects dirty+quarantined slots & main `MERGE_HEAD` while
/// skipping vendors with an active in-flight turn; `recover_room_slot` exports an applicable patch,
/// resets & cleans the slot, clears quarantine, and emits `room.slot.recovered`;
/// `abort_main_paused_git_op` aborts the main merge conflict and emits `room.git_op.aborted`.
#[tokio::test]
async fn p0_workspace_health_detection_active_turn_skip_slot_recovery_and_main_abort() {
    use parley_core::git_ops::{
        detect_paused_git_op, list_dirty_worktree_files, WorktreeManager,
    };

    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let codex_started = Arc::new(AtomicBool::new(false));
    let codex_release = Arc::new(AtomicBool::new(false));
    let codex_started_c = codex_started.clone();
    let codex_release_c = codex_release.clone();

    let claude_fn: ScriptFn = Arc::new(move |req, _idx| {
        std::fs::write(req.cwd.join("claude_init.txt"), "ok\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_p0_h_claude", "done"))
    });
    let codex_fn: ScriptFn = Arc::new(move |req, _idx| {
        // Dirty Codex's worktree while turn is actively running.
        std::fs::write(req.cwd.join("codex_in_flight.txt"), "working...\n")?;
        codex_started_c.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !codex_release_c.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(ok_turn(Vendor::Codex, "sid_p0_h_codex", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());

    // 1. Pure-discussion room always returns empty health.
    let pure_rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Pure Health".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let pure_health = h.engine.get_room_workspace_health(&pure_rid).unwrap();
    assert!(pure_health.repo_path.is_empty());
    assert!(pure_health.paused_git_op.is_none());
    assert!(pure_health.broken_slots.is_empty());

    // 2. Repo-bound isolated room: run one Claude write turn so its slot exists on disk & SQLite.
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Health Room".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude init slot".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let clean_health = h.engine.get_room_workspace_health(&rid).unwrap();
    assert!(clean_health.paused_git_op.is_none());
    assert!(clean_health.broken_slots.is_empty());

    // 3. Plant dirty tracked + untracked edits in Claude's worktree and quarantine it in SQLite.
    let cfg = h.engine.config_snapshot();
    let claude_wt = WorktreeManager::worktree_path_for(&cfg, &repo_dir, "claude");
    assert!(claude_wt.join(".git").exists());
    std::fs::write(claude_wt.join("hello.txt"), "dirty tracked recovery edit\n").unwrap();
    std::fs::write(claude_wt.join("wip_recovery.txt"), "untracked wip content\n").unwrap();

    let norm_repo = parley_core::normalize_path(&repo_dir)
        .to_string_lossy()
        .to_string();
    let existing_slot = h
        .engine
        .storage()
        .get_slot(&norm_repo, "claude")
        .unwrap()
        .unwrap();
    h.engine
        .storage()
        .upsert_slot(
            &norm_repo,
            "claude",
            &existing_slot.worktree_path,
            existing_slot.port,
            None,
            Some(true),
            Some("job_q1"),
            Some("Simulated failed reset"),
        )
        .unwrap();

    // 4. Plant a real MERGE_HEAD merge conflict in the main repository.
    run_git(&repo_dir, &["checkout", "-q", "-b", "conflict-side"], true).unwrap();
    std::fs::write(repo_dir.join("hello.txt"), "from side branch\n").unwrap();
    run_git(&repo_dir, &["add", "hello.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "side edit"], true).unwrap();
    run_git(&repo_dir, &["checkout", "-q", "main"], true).unwrap();
    std::fs::write(repo_dir.join("hello.txt"), "from main branch\n").unwrap();
    run_git(&repo_dir, &["add", "hello.txt"], true).unwrap();
    run_git(&repo_dir, &["commit", "-q", "-m", "main edit"], true).unwrap();
    let merge_out = run_git(&repo_dir, &["merge", "conflict-side"], false).unwrap();
    assert_ne!(merge_out.exit_code, 0, "expected real merge conflict");
    assert_eq!(detect_paused_git_op(&repo_dir).as_deref(), Some("merge"));

    // 5. Start an active Codex turn that dirties Codex's worktree; health MUST skip Codex!
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Codex slow active turn".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let wait_start = std::time::Instant::now();
    while !codex_started.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(codex_started.load(Ordering::SeqCst));

    let broken_health = h.engine.get_room_workspace_health(&rid).unwrap();
    assert_eq!(
        broken_health.paused_git_op.as_ref().map(|p| p.kind.as_str()),
        Some("merge")
    );
    assert_eq!(
        broken_health.broken_slots.len(),
        1,
        "only Claude (not active in-flight Codex) should be reported: {:?}",
        broken_health.broken_slots
    );
    let claude_info = &broken_health.broken_slots[0];
    assert_eq!(claude_info.vendor, Vendor::Claude);
    assert!(claude_info.quarantined);
    assert!(claude_info.dirty_files.iter().any(|f| f == "hello.txt"));
    assert!(claude_info.dirty_files.iter().any(|f| f == "wip_recovery.txt"));

    // Let Codex finish cleanly.
    codex_release.store(true, Ordering::SeqCst);
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    // 6. Recover Claude's slot with `save_patch = true`.
    let before_seq = h.engine.events().head_seq();
    let rec = h
        .engine
        .recover_room_slot(&rid, Vendor::Claude, true)
        .await
        .unwrap();
    assert_eq!(rec.vendor, Vendor::Claude);
    assert!(rec.cleared_quarantine);
    let patch_path = PathBuf::from(rec.saved_patch_path.expect("backup patch must be saved"));
    assert!(patch_path.is_file());
    assert!(
        patch_path.starts_with(cfg.data_dir().join("recovery")),
        "patch must live under <parley_home>/data/recovery: {}",
        patch_path.display()
    );
    let patch_text = std::fs::read_to_string(&patch_path).unwrap();
    assert!(patch_text.contains("dirty tracked recovery edit"));
    assert!(patch_text.contains("wip_recovery.txt"));
    assert!(patch_text.contains("untracked wip content"));

    // Verify worktree is now clean, quarantine cleared, AND exported patch applies cleanly!
    assert!(list_dirty_worktree_files(&claude_wt).unwrap().is_empty());
    assert!(
        !h.engine
            .storage()
            .get_slot(&norm_repo, "claude")
            .unwrap()
            .unwrap()
            .quarantined
    );
    run_git(
        &claude_wt,
        &["apply", "--check", "--binary", &patch_path.to_string_lossy()],
        true,
    )
    .expect("exported recovery patch must apply cleanly back onto worktree HEAD");

    let evs_slot = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    assert!(
        evs_slot.iter().any(|e| e.event_type == "room.slot.recovered"),
        "expected room.slot.recovered event: {evs_slot:?}"
    );

    // 7. Abort main repo paused merge operation.
    let before_abort_seq = h.engine.events().head_seq();
    let aborted = h.engine.abort_main_paused_git_op(&rid).await.unwrap();
    assert_eq!(aborted, "merge");
    assert!(detect_paused_git_op(&repo_dir).is_none());
    let evs_abort = h
        .engine
        .events()
        .replay_since(before_abort_seq, Some(&rid))
        .unwrap();
    assert!(
        evs_abort.iter().any(|e| e.event_type == "room.git_op.aborted"),
        "expected room.git_op.aborted event: {evs_abort:?}"
    );

    // 8. Final health check is 100% clean.
    let final_health = h.engine.get_room_workspace_health(&rid).unwrap();
    assert!(final_health.paused_git_op.is_none());
    assert!(final_health.broken_slots.is_empty());

    h.engine.shutdown().await;
}

#[tokio::test]
async fn delete_room_guard_and_update_room_busy_and_single_archive_event() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let started = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let started_c = started.clone();
    let release_c = release.clone();
    let slow_claude: ScriptFn = Arc::new(move |req, _| {
        started_c.store(true, Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        while !release_c.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(parley_core::ParleyError::Cancelled("cancelled".to_string()));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(ok_turn(Vendor::Claude, "cl-guard", "done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], slow_claude, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Guard Room".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude hold".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let t0 = std::time::Instant::now();
    while !started.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(started.load(Ordering::SeqCst));

    // Changing edit_mode or repo_path while busy must be rejected, while title rename succeeds.
    assert!(
        h.engine
            .update_room(
                &rid,
                UpdateRoomRequest {
                    edit_mode: Some(RoomEditMode::Direct),
                    ..Default::default()
                },
            )
            .is_err(),
        "edit_mode change while busy must be rejected"
    );
    assert!(
        h.engine
            .update_room(
                &rid,
                UpdateRoomRequest {
                    repo_path: Some(String::new()),
                    ..Default::default()
                },
            )
            .is_err(),
        "repo_path detach while busy must be rejected"
    );
    let renamed = h
        .engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                title: Some("Guard Room Renamed".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(renamed.title, "Guard Room Renamed");

    release.store(true, Ordering::SeqCst);
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    // Archiving must emit exactly ONE room.updated event carrying both `room` and archive metadata.
    let before_archive_seq = h.engine.events().head_seq();
    let archived = h
        .engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                archived: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(archived.archived);
    let evs = h
        .engine
        .events()
        .replay_since(before_archive_seq, Some(&rid))
        .unwrap();
    let updated_evs: Vec<_> = evs.iter().filter(|e| e.event_type == "room.updated").collect();
    assert_eq!(
        updated_evs.len(),
        1,
        "archive must emit exactly one room.updated event: {updated_evs:?}"
    );
    assert_eq!(updated_evs[0].payload["sessions_reset"], true);
    assert_eq!(updated_evs[0].payload["reason"], "archived");
    assert_eq!(updated_evs[0].payload["room"]["archived"], true);

    // Deleting a room rejects concurrent send/update while deletion is in flight.
    let del_started = Arc::new(AtomicBool::new(false));
    let del_release = Arc::new(AtomicBool::new(false));
    let ds = del_started.clone();
    let dr = del_release.clone();
    let hold_on_cancel: ScriptFn = Arc::new(move |_req, _| {
        ds.store(true, Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        while !dr.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(ok_turn(Vendor::Claude, "cl-del", "ok"))
    });
    let tmp2 = TempDir::new().unwrap();
    let h2 = make_harness(tmp2.path(), |_| {}, &[], hold_on_cancel, noop_fn(), noop_fn());
    let rid2 = h2
        .engine
        .create_room(CreateRoomRequest {
            title: "Deleting Room".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    h2.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid2.clone(),
            text: "@Claude busy".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let t1 = std::time::Instant::now();
    while !del_started.load(Ordering::SeqCst) && t1.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let eng_del = h2.engine.clone();
    let rid2_del = rid2.clone();
    let del_task = tokio::spawn(async move { eng_del.delete_room(&rid2_del).await });
    tokio::time::sleep(Duration::from_millis(40)).await;

    assert!(
        h2.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid2.clone(),
                text: "race send".to_string(),
                ..Default::default()
            })
            .await
            .is_err(),
        "send_room_message must be rejected while room is deleting"
    );
    assert!(
        h2.engine
            .update_room(
                &rid2,
                UpdateRoomRequest {
                    title: Some("race rename".to_string()),
                    ..Default::default()
                },
            )
            .is_err(),
        "update_room must be rejected while room is deleting"
    );

    del_release.store(true, Ordering::SeqCst);
    let del_res = del_task.await.unwrap().unwrap();
    assert!(del_res.deleted);

    h.engine.shutdown().await;
    h2.engine.shutdown().await;
}

#[tokio::test]
async fn delete_room_message_single_turn_guards_fts5_cursor_and_disk_cleanup() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let turn3_started = Arc::new(AtomicBool::new(false));
    let t3s = turn3_started.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 0 {
            // Turn 1: write edit -> creates unsettled isolated code_change card + .diff file
            std::fs::write(req.cwd.join("hello.txt"), "edited by claude\n").unwrap();
            Ok(ok_turn(Vendor::Claude, "cl-delmsg", "applied_edit_unique_111"))
        } else if idx == 1 {
            // Turn 2: plain read-only reply
            Ok(ok_turn(Vendor::Claude, "cl-delmsg", "plain_reply_unique_222"))
        } else {
            // Turn 3: long streaming turn waiting for cancel
            t3s.store(true, Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while t0.elapsed() < Duration::from_secs(10) {
                if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    return Err(parley_core::ParleyError::Cancelled("stopped".to_string()));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(ok_turn(Vendor::Claude, "cl-delmsg", "late"))
        }
    });
    let codex_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Codex, "cx-delmsg", "codex_unique_333")));

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Delete Msg Room".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1: write turn (unsettled code card)
    let send1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude edit hello.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let code_card_msg_id = send1.triggered_messages[0].msg_id;
    let card_msg = h
        .engine
        .storage()
        .get_room_message(code_card_msg_id)
        .unwrap()
        .unwrap();
    let diff_path = PathBuf::from(&card_msg.attachment.as_ref().unwrap().diff_path);
    assert!(diff_path.is_file(), "expected diff file on disk");

    // Turn 2: parallel read-only turn to Claude + Codex
    let send2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "question_turn2_unique_444".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    let turn2_user_id = send2.user_message.msg_id;
    let turn2_claude_id = send2
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap()
        .msg_id;
    let turn2_codex_id = send2
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Codex))
        .unwrap()
        .msg_id;

    // Seed a step on turn2_claude_id to confirm cascade deletion.
    h.engine
        .storage()
        .append_room_step(turn2_claude_id, 1, "tool", "Read", "hello.txt")
        .unwrap();

    // Turn 3: start streaming turn and verify streaming guard blocks Single & Turn delete.
    let send3 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude stream forever".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let t0 = std::time::Instant::now();
    while !turn3_started.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(turn3_started.load(Ordering::SeqCst));
    assert!(
        h.engine
            .delete_room_message(DeleteRoomMessageRequest {
                room_id: rid.clone(),
                msg_id: send3.triggered_messages[0].msg_id,
                scope: DeleteMessageScope::Single,
                allow_unsettled: false,
            })
            .await
            .is_err(),
        "must reject deleting an actively streaming message"
    );
    assert!(
        h.engine
            .delete_room_message(DeleteRoomMessageRequest {
                room_id: rid.clone(),
                msg_id: send3.user_message.msg_id,
                scope: DeleteMessageScope::Turn,
                allow_unsettled: false,
            })
            .await
            .is_err(),
        "must reject deleting a user turn while its reply is still streaming"
    );
    assert!(
        h.engine
            .delete_room_message(DeleteRoomMessageRequest {
                room_id: rid.clone(),
                msg_id: turn2_user_id,
                scope: DeleteMessageScope::Turn,
                allow_unsettled: false,
            })
            .await
            .is_err(),
        "must reject deleting an earlier turn while a member is actively streaming in the room"
    );
    h.engine.stop_room(&rid).await.unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();

    // Delete Turn 3 cleanly now that it stopped.
    let del3 = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: send3.user_message.msg_id,
            scope: DeleteMessageScope::Turn,
            allow_unsettled: false,
        })
        .await
        .unwrap();
    assert_eq!(del3.deleted_msg_ids.len(), 2);

    // Single delete of turn2_claude_id: keeps turn2_user_id & turn2_codex_id, removes FTS5 hit.
    let before_seq = h.engine.events().head_seq();
    let del_single = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: turn2_claude_id,
            scope: DeleteMessageScope::Single,
            allow_unsettled: false,
        })
        .await
        .unwrap();
    assert_eq!(del_single.deleted_msg_ids, vec![turn2_claude_id]);
    assert!(
        h.engine
            .search_room_messages(RoomSearchRequest {
                query: "plain_reply_unique_222".to_string(),
                room_id: Some(rid.clone()),
                ..Default::default()
            })
            .unwrap()
            .hits
            .is_empty(),
        "FTS5 must no longer return deleted message"
    );
    let del_evs = h
        .engine
        .events()
        .replay_since(before_seq, Some(&rid))
        .unwrap();
    assert!(del_evs.iter().any(|e| e.event_type == "room.messages.deleted"));

    // Turn delete of turn2_user_id: deletes user msg + surviving Codex reply, clamps last_seen_msg_id.
    let del_turn = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: turn2_user_id,
            scope: DeleteMessageScope::Turn,
            allow_unsettled: false,
        })
        .await
        .unwrap();
    assert_eq!(del_turn.deleted_msg_ids, vec![turn2_user_id, turn2_codex_id]);
    assert!(
        del_turn.stale_session_vendors.contains(&Vendor::Codex),
        "Codex had warm session covering turn 2: {:?}",
        del_turn.stale_session_vendors
    );
    assert_eq!(del_turn.room.message_count, 2);
    let max_left = h.engine.storage().max_room_msg_id(&rid).unwrap();
    for m in h.engine.storage().list_room_members(&rid).unwrap() {
        assert!(
            m.last_seen_msg_id <= max_left,
            "last_seen_msg_id must be clamped to surviving max"
        );
    }

    // Unsettled code card guard: blocked when allow_unsettled=false, allowed when true (+ deletes diff).
    assert!(
        h.engine
            .delete_room_message(DeleteRoomMessageRequest {
                room_id: rid.clone(),
                msg_id: code_card_msg_id,
                scope: DeleteMessageScope::Single,
                allow_unsettled: false,
            })
            .await
            .is_err(),
        "unsettled code card must block delete unless allow_unsettled=true"
    );
    let del_card = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: send1.user_message.msg_id,
            scope: DeleteMessageScope::Turn,
            allow_unsettled: true,
        })
        .await
        .unwrap();
    assert_eq!(del_card.deleted_msg_ids.len(), 2);
    assert_eq!(del_card.room.message_count, 0);
    assert_eq!(del_card.room.last_message_at, "");
    assert!(!diff_path.exists(), "diff artifact on disk must be cleaned up");

    h.engine.shutdown().await;
}

#[tokio::test]
async fn auto_title_default_rooms_on_first_user_message_preserves_custom_titles() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("myrepo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let claude_fn: ScriptFn = Arc::new(|_, _| Ok(ok_turn(Vendor::Claude, "cl-title", "ok")));
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());

    // 1. Blank pure-chat room -> auto-titles on first user message, ignores second.
    let detail1 = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap();
    assert!(detail1.room.title_is_default);
    let rid1 = detail1.room.room_id;

    let before_seq = h.engine.events().head_seq();
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid1.clone(),
            text: "@Claude 请帮我排查命名管道超时问题。".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid1.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    let after1 = h.engine.get_room_detail(&rid1, 10, None).unwrap().room;
    assert_eq!(after1.title, "请帮我排查命名管道超时问题");
    assert!(!after1.title_is_default);
    let evs = h
        .engine
        .events()
        .replay_since(before_seq, Some(&rid1))
        .unwrap();
    assert!(evs.iter().any(|e| {
        e.event_type == "room.updated"
            && e.payload["room"]["title"] == "请帮我排查命名管道超时问题"
    }));

    // Second message must NOT overwrite the title.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid1.clone(),
            text: "Another totally different topic".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid1.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(
        h.engine.get_room_detail(&rid1, 10, None).unwrap().room.title,
        "请帮我排查命名管道超时问题"
    );

    // 2. UI default title ("myrepo · 讨论") with code fence before prose still auto-titles,
    //    even after a system `/clear` divider message.
    let rid2 = h
        .engine
        .create_room(CreateRoomRequest {
            title: "myrepo · 讨论".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    h.engine.clear_room_context(&rid2, None).await.unwrap();
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid2.clone(),
            text: "```rust\nfn x() {}\n```\n@Claude: Fix `auth` token [refresh](https://example.com) race condition in production servers!".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid2.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    let r2 = h.engine.get_room_detail(&rid2, 10, None).unwrap().room;
    assert!(
        r2.title.starts_with("Fix auth token refresh") && r2.title.ends_with('…'),
        "unexpected auto-title: {:?}",
        r2.title
    );
    assert!(!r2.title_is_default);

    // 3. Explicit custom title must NEVER be overwritten.
    let detail3 = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Custom Architecture Spec".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap();
    assert!(!detail3.room.title_is_default);
    let rid3 = detail3.room.room_id;
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid3.clone(),
            text: "Should not rename custom room".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid3.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(
        h.engine.get_room_detail(&rid3, 10, None).unwrap().room.title,
        "Custom Architecture Spec"
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn stop_room_member_and_stop_room_message_leave_sibling_streaming() {
    let tmp = TempDir::new().unwrap();
    let claude_started = Arc::new(AtomicBool::new(false));
    let codex_started = Arc::new(AtomicBool::new(false));
    let release_all = Arc::new(AtomicBool::new(false));

    let cs = claude_started.clone();
    let ra1 = release_all.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, _| {
        cs.store(true, Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        while !ra1.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(parley_core::ParleyError::Cancelled("claude stopped".to_string()));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(ok_turn(Vendor::Claude, "cl-par", "claude finished cleanly"))
    });
    let xs = codex_started.clone();
    let ra2 = release_all.clone();
    let codex_fn: ScriptFn = Arc::new(move |req, _| {
        xs.store(true, Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        while !ra2.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(10) {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                return Err(parley_core::ParleyError::Cancelled("codex stopped".to_string()));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(ok_turn(Vendor::Codex, "cx-par", "codex finished cleanly"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Per-Member Stop".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. stop_room_member stops ONLY Claude while Codex finishes Done.
    let send1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "parallel question 1".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let t0 = std::time::Instant::now();
    while (!claude_started.load(Ordering::SeqCst) || !codex_started.load(Ordering::SeqCst))
        && t0.elapsed() < Duration::from_secs(5)
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(h.engine.stop_room_member(&rid, Vendor::Claude).await.unwrap(), 1);
    tokio::time::sleep(Duration::from_millis(60)).await;
    release_all.store(true, Ordering::SeqCst);
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    let c_id1 = send1
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap()
        .msg_id;
    let x_id1 = send1
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Codex))
        .unwrap()
        .msg_id;
    assert_eq!(
        h.engine.storage().get_room_message(c_id1).unwrap().unwrap().status,
        RoomMessageStatus::Cancelled
    );
    let x_msg1 = h.engine.storage().get_room_message(x_id1).unwrap().unwrap();
    assert_eq!(x_msg1.status, RoomMessageStatus::Done);
    assert_eq!(x_msg1.content_md, "codex finished cleanly");

    // 2. stop_room_message stops ONLY Codex's msg_id while Claude finishes Done.
    claude_started.store(false, Ordering::SeqCst);
    codex_started.store(false, Ordering::SeqCst);
    release_all.store(false, Ordering::SeqCst);
    let send2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "parallel question 2".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let t1 = std::time::Instant::now();
    while (!claude_started.load(Ordering::SeqCst) || !codex_started.load(Ordering::SeqCst))
        && t1.elapsed() < Duration::from_secs(5)
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let c_id2 = send2
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap()
        .msg_id;
    let x_id2 = send2
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Codex))
        .unwrap()
        .msg_id;
    assert!(h.engine.stop_room_message(&rid, x_id2).await.unwrap());
    tokio::time::sleep(Duration::from_millis(60)).await;
    release_all.store(true, Ordering::SeqCst);
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert_eq!(
        h.engine.storage().get_room_message(x_id2).unwrap().unwrap().status,
        RoomMessageStatus::Cancelled
    );
    let c_msg2 = h.engine.storage().get_room_message(c_id2).unwrap().unwrap();
    assert_eq!(c_msg2.status, RoomMessageStatus::Done);
    assert_eq!(c_msg2.content_md, "claude finished cleanly");

    h.engine.shutdown().await;
}

#[tokio::test]
async fn get_room_messages_around_tail_snap_and_after_pagination() {
    use parley_core::rooms::storage::NewRoomMessage;

    let tmp = TempDir::new().unwrap();
    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Pagination Room".to_string(),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let mut ids = Vec::new();
    for i in 1..=15 {
        let m = h
            .engine
            .storage()
            .insert_room_message(&NewRoomMessage {
                room_id: rid.clone(),
                sender: if i % 2 == 1 {
                    RoomSender::User
                } else {
                    RoomSender::Vendor(Vendor::Claude)
                },
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: format!("message #{i}"),
                mentions: Vec::new(),
                reply_to_msg_id: None,
                auto_round: 0,
                attachment: None,
                images: Vec::new(),
            })
            .unwrap();
        ids.push(m.msg_id);
    }
    h.engine
        .storage()
        .append_room_step(ids[2], 1, "tool", "Read", "a.rs")
        .unwrap();
    h.engine
        .storage()
        .append_room_step(ids[11], 1, "thinking", "Plan", "step")
        .unwrap();

    // Window near start: has_older=false, has_newer=true, steps attached.
    let w1 = h.engine.get_room_messages_around(&rid, ids[2], 2, 2).unwrap();
    assert_eq!(w1.target_msg_id, Some(ids[2]));
    assert!(!w1.has_older);
    assert!(w1.has_newer);
    assert_eq!(
        w1.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        ids[0..5].to_vec()
    );
    assert_eq!(w1.messages[2].steps.len(), 1);

    // Middle window: both has_older and has_newer true.
    let w2 = h.engine.get_room_messages_around(&rid, ids[7], 2, 2).unwrap();
    assert!(w2.has_older);
    assert!(w2.has_newer);
    assert_eq!(
        w2.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        ids[5..10].to_vec()
    );

    // Tail-snap: large `after` returns contiguous suffix with has_newer=false.
    let w_tail = h.engine.get_room_messages_around(&rid, ids[7], 2, 40).unwrap();
    assert!(w_tail.has_older);
    assert!(!w_tail.has_newer);
    assert_eq!(
        w_tail.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        ids[5..15].to_vec()
    );

    // Forward pagination via get_room_messages_after.
    let after1 = h.engine.get_room_messages_after(&rid, ids[9], 3).unwrap();
    assert!(after1.has_older);
    assert!(after1.has_newer);
    assert_eq!(
        after1.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        ids[10..13].to_vec()
    );
    assert_eq!(after1.messages[1].steps.len(), 1);

    let after2 = h.engine.get_room_messages_after(&rid, ids[12], 10).unwrap();
    assert!(after2.has_older);
    assert!(!after2.has_newer);
    assert_eq!(
        after2.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        ids[13..15].to_vec()
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn read_room_file_supports_file_urls_abs_paths_line_anchors_and_blocks_escapes() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    let sub_dir = repo_dir.join("sub");
    std::fs::create_dir_all(&sub_dir).unwrap();
    init_repo(&repo_dir);
    let body = (1..=60)
        .map(|n| format!("line-{n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let target_file = sub_dir.join("my file.rs");
    std::fs::write(&target_file, format!("{body}\n")).unwrap();
    std::fs::write(repo_dir.join(".env"), "SECRET=1\n").unwrap();
    let outside_file = tmp.path().join("outside.txt");
    std::fs::write(&outside_file, "outside secret\n").unwrap();

    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            repo_path: repo_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Relative path with `:line:col` centers around focus_line.
    let p1 = h
        .engine
        .read_room_file(ReadRoomFileRequest {
            room_id: rid.clone(),
            rel_path: "sub/my file.rs:35:10".to_string(),
            start_line: None,
            end_line: None,
        })
        .unwrap();
    assert_eq!(p1.rel_path, "sub/my file.rs");
    assert_eq!(p1.focus_line, Some(35));
    assert_eq!(p1.start_line, 15);
    assert_eq!(p1.end_line, 60);
    assert!(p1.content.contains("line-35"));

    // 2. Backslashes + `#L10-L15` range anchor.
    let p2 = h
        .engine
        .read_room_file(ReadRoomFileRequest {
            room_id: rid.clone(),
            rel_path: r"sub\my file.rs#L10-L15".to_string(),
            start_line: None,
            end_line: None,
        })
        .unwrap();
    assert_eq!(p2.start_line, 10);
    assert_eq!(p2.end_line, 15);
    assert_eq!(p2.focus_line, Some(10));
    assert!(p2.content.starts_with("line-10"));
    assert!(p2.content.ends_with("line-15"));

    // 3. Absolute path inside bound repo + `:25` (preserves Windows drive colon!).
    let abs_with_line = format!("{}:25", target_file.display());
    let p3 = h
        .engine
        .read_room_file(ReadRoomFileRequest {
            room_id: rid.clone(),
            rel_path: abs_with_line,
            start_line: None,
            end_line: None,
        })
        .unwrap();
    assert_eq!(p3.rel_path, "sub/my file.rs");
    assert_eq!(p3.focus_line, Some(25));
    assert_eq!(p3.start_line, 5);
    assert!(p3.content.contains("line-25"));

    // 4. `file:///` URL with `%20` and `#L5-L8`, plus RFC 8089 / VS Code percent-encoded drive colon (`%3A`).
    let posix_abs = target_file
        .to_string_lossy()
        .replace('\\', "/")
        .replace(' ', "%20");
    let file_url = if posix_abs.starts_with('/') {
        format!("file://{posix_abs}#L5-L8")
    } else {
        format!("file:///{posix_abs}#L5-L8")
    };
    let p4 = h
        .engine
        .read_room_file(ReadRoomFileRequest {
            room_id: rid.clone(),
            rel_path: file_url,
            start_line: None,
            end_line: None,
        })
        .unwrap();
    assert_eq!(p4.rel_path, "sub/my file.rs");
    assert_eq!(p4.start_line, 5);
    assert_eq!(p4.end_line, 8);
    assert_eq!(p4.focus_line, Some(5));

    if cfg!(windows) && posix_abs.len() >= 2 && posix_abs.as_bytes()[1] == b':' {
        let encoded_drive = format!("{}%3A{}", &posix_abs[..1], &posix_abs[2..]);
        for url in [
            format!("file:///{encoded_drive}:12:4"),
            format!("file://localhost/{encoded_drive}#L10-L20"),
        ] {
            let p_enc = h
                .engine
                .read_room_file(ReadRoomFileRequest {
                    room_id: rid.clone(),
                    rel_path: url.clone(),
                    start_line: None,
                    end_line: None,
                })
                .unwrap_or_else(|e| panic!("expected RFC 8089 URL `{url}` to succeed: {e}"));
            assert_eq!(p_enc.rel_path, "sub/my file.rs");
            assert!(p_enc.focus_line.is_some());
        }
    }

    // 5. Plant an NTFS directory junction inside the repo pointing outside to verify symlink/junction jail.
    let outside_dir = tmp.path().join("outside_dir");
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(outside_dir.join("leak.txt"), "top secret\n").unwrap();
    let escape_link = repo_dir.join("escape_link");
    #[cfg(windows)]
    let junction_created = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            &escape_link.to_string_lossy(),
            &outside_dir.to_string_lossy(),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    #[cfg(not(windows))]
    let junction_created = std::os::unix::fs::symlink(&outside_dir, &escape_link).is_ok();
    assert!(junction_created, "expected test junction/symlink to be created");

    // 6. Adversarial security blocks: NTFS ADS (`.env::$DATA`), percent-encoded traversal
    //    (`%2e%2e`, `%5c`, `%2f`, `%00`), UNC (`file://server/share`, `\\server\share`,
    //    encoded `file:///%2f...` / `file:///%5c...`), absolute outside path, junction escape,
    //    and absolute `.env` / `.git`.
    let repo_posix = repo_dir.to_string_lossy().replace('\\', "/");
    let repo_url_prefix = if repo_posix.starts_with('/') {
        format!("file://{repo_posix}")
    } else {
        format!("file:///{repo_posix}")
    };
    let bad_specs = vec![
        ".env::$DATA".to_string(),
        ".env::$DATA:1".to_string(),
        format!("{}\\.env::$DATA", repo_dir.display()),
        format!("{repo_url_prefix}/.env%3A%3A%24DATA"),
        "sub/my file.rs:stream".to_string(),
        format!("{repo_url_prefix}/%2e%2e/outside.txt"),
        format!("{repo_url_prefix}/%2e%2e%5coutside.txt"),
        format!("{repo_url_prefix}/%2e%2e%2foutside.txt"),
        "file:///%2fserver/share/secret.txt".to_string(),
        "file:///%5cserver%5cshare%5csecret.txt".to_string(),
        outside_file.to_string_lossy().to_string(),
        format!("{}\\..\\outside.txt", repo_dir.display()),
        r"\\evil-host\share\secret.txt".to_string(),
        "file://evil-host/share/secret.txt".to_string(),
        format!("file:///{posix_abs}%00.txt"),
        repo_dir.join(".env").to_string_lossy().to_string(),
        repo_dir.join(".git").join("HEAD").to_string_lossy().to_string(),
        "escape_link/leak.txt".to_string(),
        escape_link.join("leak.txt").to_string_lossy().to_string(),
    ];
    for bad in bad_specs {
        assert!(
            h.engine
                .read_room_file(ReadRoomFileRequest {
                    room_id: rid.clone(),
                    rel_path: bad.clone(),
                    start_line: None,
                    end_line: None,
                })
                .is_err(),
            "expected adversarial spec `{bad}` to be rejected"
        );
    }

    h.engine.shutdown().await;
}

#[tokio::test]
async fn delete_room_message_resets_stale_sessions_and_rebuilds_clean_history() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Claude,
            &format!("cl-sess-{idx}"),
            &format!("claude_reply_{idx}_marker"),
        ))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Codex,
            &format!("cx-sess-{idx}"),
            &format!("codex_reply_{idx}_marker"),
        ))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Session Reset On Delete".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1: establish warm native sessions for both Claude and Codex.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "keep_turn1_fact_alpha".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    // Turn 2: both resume their warm sessions (`cl-sess-0` / `cx-sess-0`).
    let send2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "deleted_turn2_poison_beta".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();
    {
        let recs = h.recorded.lock().unwrap();
        let cl: Vec<_> = recs.iter().filter(|r| r.vendor == Vendor::Claude).collect();
        let cx: Vec<_> = recs.iter().filter(|r| r.vendor == Vendor::Codex).collect();
        assert_eq!(cl.len(), 2);
        assert_eq!(cl[1].session_id, "cl-sess-0");
        assert_eq!(cx.len(), 2);
        assert_eq!(cx[1].session_id, "cx-sess-0");
    }

    // 1. Delete ONLY Claude's latest reply (Single): Claude authored it so Claude MUST be reset,
    //    while Codex never saw Claude's parallel reply so Codex keeps its warm session!
    let turn2_claude_id = send2
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap()
        .msg_id;
    let del_claude_only = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: turn2_claude_id,
            scope: DeleteMessageScope::Single,
            allow_unsettled: false,
        })
        .await
        .unwrap();
    assert_eq!(del_claude_only.stale_session_vendors, vec![Vendor::Claude]);
    assert!(
        h.engine
            .storage()
            .get_room_member(&rid, Vendor::Claude)
            .unwrap()
            .unwrap()
            .native_session_id
            .is_empty(),
        "deleting Claude's own reply must clear Claude's native_session_id"
    );
    assert_eq!(
        h.engine
            .storage()
            .get_room_member(&rid, Vendor::Codex)
            .unwrap()
            .unwrap()
            .native_session_id,
        "cx-sess-1",
        "Codex had not seen Claude's parallel reply and must keep its warm session"
    );

    // 2. Delete Turn 2 user prompt + surviving Codex reply: resets Codex too.
    let before_seq = h.engine.events().head_seq();
    let del_turn2 = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: send2.user_message.msg_id,
            scope: DeleteMessageScope::Turn,
            allow_unsettled: false,
        })
        .await
        .unwrap();
    assert_eq!(del_turn2.stale_session_vendors, vec![Vendor::Codex]);
    assert!(
        h.engine
            .storage()
            .get_room_member(&rid, Vendor::Codex)
            .unwrap()
            .unwrap()
            .native_session_id
            .is_empty(),
        "deleting Turn 2 must clear Codex's native_session_id"
    );
    let evs = h
        .engine
        .events()
        .replay_since(before_seq, Some(&rid))
        .unwrap();
    assert!(evs.iter().any(|e| e.event_type == "room.member.updated"
        && e.payload.get("session_reset").and_then(|v| v.as_str()) == Some("history_edited")));

    // 3. Resend a replacement Turn 3: BOTH Claude and Codex MUST start fresh sessions
    //    (empty `session_id`, NO `-r`/`resume`), receive surviving Turn 1 via handoff, and
    //    NEVER see the deleted Turn 2 prompt or deleted replies.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "replacement_turn2_gamma".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 15.0,
        })
        .await
        .unwrap();

    let recs = h.recorded.lock().unwrap();
    let cl_turns: Vec<_> = recs.iter().filter(|r| r.vendor == Vendor::Claude).collect();
    let cx_turns: Vec<_> = recs.iter().filter(|r| r.vendor == Vendor::Codex).collect();
    let cl3 = cl_turns[2];
    let cx3 = cx_turns[2];
    assert!(
        cl3.session_id.is_empty(),
        "Claude must start a fresh session after deletion, got {:?}",
        cl3.session_id
    );
    assert!(
        cx3.session_id.is_empty(),
        "Codex must start a fresh session after deletion, got {:?}",
        cx3.session_id
    );
    for (name, prompt) in [("Claude", &cl3.prompt), ("Codex", &cx3.prompt)] {
        assert!(
            prompt.contains("keep_turn1_fact_alpha"),
            "{name} rebuilt history must preserve surviving Turn 1"
        );
        assert!(
            prompt.contains("replacement_turn2_gamma"),
            "{name} prompt must contain the new replacement turn"
        );
        assert!(
            !prompt.contains("deleted_turn2_poison_beta"),
            "{name} prompt must NEVER contain deleted Turn 2 user prompt"
        );
        assert!(
            !prompt.contains("claude_reply_1_marker") && !prompt.contains("codex_reply_1_marker"),
            "{name} prompt must NEVER contain deleted Turn 2 AI replies"
        );
    }

    h.engine.shutdown().await;
}

#[tokio::test]
async fn recover_room_slot_refuses_main_repo_or_out_of_jail_worktree_path() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("main-repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    // Create an uncommitted file in the user's main repo that MUST NEVER be wiped.
    let precious = repo_dir.join("uncommitted_user_work.txt");
    std::fs::write(&precious, "do not delete me\n").unwrap();

    let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Slot Jail Guard".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let norm_repo = parley_core::config::normalize_path(&repo_dir);
    let repo_key = norm_repo.to_string_lossy().to_string();

    // Case 1: tampered slot points directly to the user's main repository.
    h.engine
        .storage()
        .upsert_slot(
            &repo_key,
            "claude",
            &repo_key,
            0,
            None,
            Some(true),
            Some("tampered-job"),
            Some("corrupted path pointing at main repo"),
        )
        .unwrap();
    let err1 = h
        .engine
        .recover_room_slot(&rid, Vendor::Claude, false)
        .await
        .expect_err("recover_room_slot must refuse main repository path");
    assert!(
        err1.to_string().contains("outside Parley's managed worktrees directory")
            || err1.to_string().contains("overlaps the main repository"),
        "unexpected error: {err1}"
    );
    assert!(
        precious.is_file(),
        "main repository uncommitted file MUST remain untouched"
    );

    // Case 2: tampered slot uses `..` traversal under worktrees_dir.
    let cfg = h.engine.config_snapshot();
    let traversal = cfg.worktrees_dir().join("..").join("data");
    h.engine
        .storage()
        .upsert_slot(
            &repo_key,
            "claude",
            &traversal.to_string_lossy(),
            0,
            None,
            Some(true),
            Some("tampered-job-2"),
            Some("traversal"),
        )
        .unwrap();
    assert!(
        h.engine
            .recover_room_slot(&rid, Vendor::Claude, false)
            .await
            .is_err(),
        "recover_room_slot must refuse `..` traversal path"
    );

    // Case 3: path inside worktrees_dir but `.git` is a directory (standalone repo, not a linked worktree).
    let fake_wt = cfg.worktrees_dir().join("fake-standalone").join("claude");
    std::fs::create_dir_all(fake_wt.join(".git")).unwrap();
    h.engine
        .storage()
        .upsert_slot(
            &repo_key,
            "claude",
            &fake_wt.to_string_lossy(),
            0,
            None,
            Some(true),
            Some("tampered-job-3"),
            Some("not a linked worktree"),
        )
        .unwrap();
    assert!(
        h.engine
            .recover_room_slot(&rid, Vendor::Claude, false)
            .await
            .is_err(),
        "recover_room_slot must refuse a directory whose `.git` is not a linked worktree file"
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn plain_folder_unborn_git_and_default_workspace_writes_work_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let recorded: Arc<Mutex<Vec<RecordedTurn>>> = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    let claude_fn: ScriptFn = Arc::new(|req, _idx| {
        if !req.readonly {
            std::fs::write(req.cwd.join("created_by_ai.txt"), "hello world\n").unwrap();
            let existing = req.cwd.join("notes.txt");
            if existing.is_file() {
                std::fs::write(&existing, "line 1\nline 2 edited\n").unwrap();
            }
        }
        Ok(ok_turn(
            Vendor::Claude,
            "sess-claude-folder",
            "Done editing files.",
        ))
    });
    let noop_fn: ScriptFn = Arc::new(|req, _idx| {
        Ok(ok_turn(req.vendor, "sess-peer", "Noted."))
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups.clone(),
        claude_fn,
        noop_fn.clone(),
        noop_fn,
    );

    // 1. Default workspace (no external folder bound): write enabled for single @Claude works,
    //    produces a real code_change diff card, and reverts cleanly in one click.
    let default_room = engine
        .create_room(CreateRoomRequest {
            title: "默认工作区可写测试".to_string(),
            ..Default::default()
        })
        .unwrap();
    let drid = default_room.room.room_id.clone();
    assert!(!default_room.room.is_git_repo);
    assert!(!default_room.room.has_git_head);

    let sent_def = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: drid.clone(),
            text: "@Claude create a scratch file".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let def_msg_id = sent_def.triggered_messages[0].msg_id;
    let w_def = engine
        .wait_for_room(RoomWaitRequest {
            room_id: drid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(w_def.settled);
    let default_ws = tmp.path().join("home").join("rooms").join(&drid).join("workspace");
    assert!(default_ws.join("created_by_ai.txt").is_file());
    {
        let recs = recorded.lock().unwrap();
        let last = recs.last().unwrap();
        assert!(!last.readonly);
        assert!(last.skip_git_repo_check);
        assert!(!last.disable_all_tools);
    }
    let def_detail = engine.get_room_detail(&drid, 20, None).unwrap();
    let def_ai = def_detail
        .messages
        .iter()
        .find(|m| m.msg_id == def_msg_id)
        .unwrap();
    let def_att = def_ai
        .attachment
        .as_ref()
        .expect("default workspace write should produce code_change card");
    assert_eq!(def_att.kind, "code_change");
    assert!(def_att.changed_files.contains(&"created_by_ai.txt".to_string()));
    assert!(!def_att.direct_snapshot_path.is_empty());

    let rev_def = engine.revert_room_message(&drid, def_msg_id).await.unwrap();
    assert!(rev_def.reverted);
    assert!(!default_ws.join("created_by_ai.txt").exists());

    // 2. Plain non-Git folder: register_repo, list_repo_files, create_room, write, diff, revert,
    //    and optional init_room_git_repo upgrade all succeed seamlessly.
    let plain_dir = tmp.path().join("plain_project");
    std::fs::create_dir_all(&plain_dir).unwrap();
    std::fs::write(plain_dir.join("notes.txt"), "line 1\n").unwrap();

    let reg = engine
        .register_repo(&plain_dir.to_string_lossy(), "PlainProject")
        .unwrap();
    let live = reg.live.as_ref().unwrap();
    assert!(!live.is_git_repo);
    assert!(!live.has_commits);
    let files = engine.list_repo_files(&reg.repo_id, "", 100).unwrap();
    assert!(files.files.contains(&"notes.txt".to_string()));

    let plain_room = engine
        .create_room(CreateRoomRequest {
            title: "普通目录小项目".to_string(),
            repo_path: plain_dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .unwrap();
    let prid = plain_room.room.room_id.clone();
    assert!(!plain_room.room.is_git_repo);
    assert!(!plain_room.room.has_git_head);
    assert!(plain_room.room.base_branch.is_empty());

    let health = engine.get_room_workspace_health(&prid).unwrap();
    assert!(health.paused_git_op.is_none());
    assert!(health.broken_slots.is_empty());

    let sent_plain = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: prid.clone(),
            text: "@Claude update notes and add file".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let plain_msg_id = sent_plain.triggered_messages[0].msg_id;
    let w_plain = engine
        .wait_for_room(RoomWaitRequest {
            room_id: prid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(w_plain.settled);
    assert_eq!(
        std::fs::read_to_string(plain_dir.join("notes.txt")).unwrap(),
        "line 1\nline 2 edited\n"
    );
    assert!(plain_dir.join("created_by_ai.txt").is_file());

    let diff = engine.get_room_message_diff(&prid, plain_msg_id).unwrap();
    assert!(diff.total_files >= 2);

    let rev_plain = engine.revert_room_message(&prid, plain_msg_id).await.unwrap();
    assert!(rev_plain.reverted);
    assert_eq!(
        std::fs::read_to_string(plain_dir.join("notes.txt")).unwrap(),
        "line 1\n"
    );
    assert!(!plain_dir.join("created_by_ai.txt").exists());

    // Optional upgrade to Git with initial commit unlocks isolated Git status.
    let upgraded = engine.init_room_git_repo(&prid).unwrap();
    assert!(upgraded.is_git_repo);
    assert!(upgraded.has_git_head);
    assert!(!upgraded.base_branch.is_empty());

    // 3. 0-commit unborn Git repo: binds cleanly without HEAD error and writes cleanly even when
    //    edit_mode is Isolated (auto-falls back to Direct until first commit exists).
    let unborn_dir = tmp.path().join("unborn_repo");
    std::fs::create_dir_all(&unborn_dir).unwrap();
    run_git(&unborn_dir, &["init"], true).unwrap();

    let unborn_reg = engine
        .register_repo(&unborn_dir.to_string_lossy(), "UnbornRepo")
        .unwrap();
    assert!(unborn_reg.live.as_ref().unwrap().is_git_repo);
    assert!(!unborn_reg.live.as_ref().unwrap().has_commits);

    let unborn_room = engine
        .create_room(CreateRoomRequest {
            title: "空Git仓库测试".to_string(),
            repo_path: unborn_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Isolated,
            ..Default::default()
        })
        .unwrap();
    let urid = unborn_room.room.room_id.clone();
    assert!(unborn_room.room.is_git_repo);
    assert!(!unborn_room.room.has_git_head);

    let sent_unborn = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: urid.clone(),
            text: "@Claude write initial file".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let w_unborn = engine
        .wait_for_room(RoomWaitRequest {
            room_id: urid.clone(),
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(w_unborn.settled);
    assert!(unborn_dir.join("created_by_ai.txt").is_file());
    let unborn_detail = engine.get_room_detail(&urid, 10, None).unwrap();
    let unborn_ai = unborn_detail
        .messages
        .iter()
        .find(|m| m.msg_id == sent_unborn.triggered_messages[0].msg_id)
        .unwrap();
    assert_eq!(unborn_ai.status, RoomMessageStatus::Done);
    assert_eq!(
        unborn_ai.attachment.as_ref().map(|a| a.kind.as_str()),
        Some("code_change")
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn rewind_reverts_files_cleans_sessions_restores_text_and_choices_pause_auto_chat() {
    let tmp = TempDir::new().unwrap();
    let plain_dir = tmp.path().join("project_plain");
    std::fs::create_dir_all(&plain_dir).unwrap();
    std::fs::write(plain_dir.join("note.txt"), "initial\n").unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    // Turn 1: Antigravity tags backticked `@Claude` -> auto-chat MUST still wake Claude.
    // Turn 2: Antigravity emits a `parley-choices` block AND tags @Claude -> auto-chat MUST pause.
    let agy_fn: ScriptFn = Arc::new(|req, idx| {
        if idx == 0 {
            std::fs::write(req.cwd.join("note.txt"), "edited_by_agy\n").unwrap();
            Ok(ok_turn(
                Vendor::Agy,
                "sid_agy_rewind",
                "已修改 note.txt，请 `@Claude` 审一下。",
            ))
        } else {
            Ok(ok_turn(
                Vendor::Agy,
                "sid_agy_rewind",
                "请确认方案（@Claude 也可以看看）：\n\n```parley-choices\n{\"questions\":[{\"question\":\"选哪一个？\",\"multi\":false,\"options\":[{\"label\":\"方案 A\"},{\"label\":\"方案 B\"}]}]}\n```",
            ))
        }
    });
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_claude_rewind",
            &format!("Claude 收到第 {idx} 次审阅请求。"),
        ))
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups.clone(),
        claude_fn,
        noop_fn(),
        agy_fn,
    );
    // Explicitly opt into the 200k power-saver auto-compact threshold to test between-turn rollover
    // (default is 0 = native full window).
    engine
        .update_settings(GlobalSettingsUpdate {
            claude_autocompact_tokens: Some(200_000),
            ..Default::default()
        })
        .unwrap();

    let created = engine
        .create_room(CreateRoomRequest {
            title: "撤回与选项协调测试".to_string(),
            repo_path: plain_dir.to_string_lossy().to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: None,
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id.clone();

    // Turn 1: @Antigravity edits `note.txt` and wraps `@Claude` in backticks -> Claude MUST wake up.
    let s1 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity 改一下 note.txt".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    assert_eq!(std::fs::read_to_string(plain_dir.join("note.txt")).unwrap(), "edited_by_agy\n");
    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 2, "backticked `@Claude` must wake Claude in auto-chat");
        assert_eq!(recs[0].vendor, Vendor::Agy);
        assert_eq!(recs[1].vendor, Vendor::Claude);
    }

    // Turn 2: @Antigravity emits a `parley-choices` card + @Claude -> auto-chat MUST pause for user choice.
    let _s2 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity 给我出几个选项".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    {
        let recs = recorded.lock().unwrap();
        assert_eq!(
            recs.len(),
            3,
            "auto-chat must pause when an AI emits a `parley-choices` card waiting for the user"
        );
    }

    // Rewind back to Turn 1's user message: must revert `note.txt` back to `initial\n`,
    // delete BOTH Turn 1 and Turn 2 messages, synchronously clean both native sessions, and return original text.
    let rewind = engine
        .rewind_room_message(&rid, s1.user_message.msg_id)
        .await
        .unwrap();
    assert_eq!(rewind.restored_text, "@Antigravity 改一下 note.txt");
    assert_eq!(rewind.reverted_msg_ids.len(), 1);
    assert_eq!(std::fs::read_to_string(plain_dir.join("note.txt")).unwrap(), "initial\n");
    assert_eq!(
        engine.get_room_detail(&rid, 50, None).unwrap().messages.len(),
        0,
        "all messages from Turn 1 onward must be removed"
    );
    assert!(
        cleanups.load(Ordering::SeqCst) >= 2,
        "both Claude and Antigravity sessions must be cleaned up synchronously before rewind returns"
    );

    engine.shutdown().await;
}

#[tokio::test]
async fn three_phase_collab_modes_and_claude_autocompact_rollover_and_compact_retry() {
    use parley_core::rooms::RoomCollabMode;

    let tmp = TempDir::new().unwrap();
    let shared_dir = tmp.path().join("shared_mod");
    std::fs::create_dir_all(&shared_dir).unwrap();
    std::fs::write(shared_dir.join("base.txt"), "base\n").unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let in_flight_parallel = Arc::new(AtomicUsize::new(0));
    let peak_parallel = Arc::new(AtomicUsize::new(0));

    let in_flight_c = in_flight_parallel.clone();
    let peak_c = peak_parallel.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 1 {
            // ParallelDev: overlap with Antigravity in the same shared folder!
            let cur = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
            peak_c.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(250));
            std::fs::write(req.cwd.join("claude_part.txt"), "from_claude\n").unwrap();
            in_flight_c.fetch_sub(1, Ordering::SeqCst);
            let mut res = ok_turn(Vendor::Claude, "sid_claude_bloated", "Claude 并行写完 claude_part.txt");
            // Report >200k context so the NEXT turn automatically rolls over into a fresh session!
            res.last_turn_context_tokens = Some(245_000);
            Ok(res)
        } else if idx == 2 {
            // SequentialDev: must have rolled over from the 245k session -> fresh session_id!
            Ok(ok_turn(Vendor::Claude, "sid_claude_fresh", "Claude 顺序接力第一棒"))
        } else if idx == 3 {
            // Simulated 5h rate-limit failure on a live session (to test compact_before_retry).
            Ok(err_turn(
                SessionErrorKind::RateLimited { reset_hint: Some("7:50am".to_string()) },
                "You've hit your 5-hour limit",
            ))
        } else {
            Ok(ok_turn(Vendor::Claude, "sid_claude_discuss", "Claude 独立方案 A"))
        }
    });

    let in_flight_a = in_flight_parallel.clone();
    let peak_a = peak_parallel.clone();
    let agy_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 1 {
            let cur = in_flight_a.fetch_add(1, Ordering::SeqCst) + 1;
            peak_a.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(250));
            std::fs::write(req.cwd.join("agy_part.txt"), "from_agy\n").unwrap();
            in_flight_a.fetch_sub(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Agy, "sid_agy_1", "Antigravity 并行写完 agy_part.txt"))
        } else if idx == 2 {
            Ok(ok_turn(Vendor::Agy, "sid_agy_1", "Antigravity 顺序接力第二棒"))
        } else {
            Ok(ok_turn(Vendor::Agy, "sid_agy_1", "Antigravity 独立方案 B"))
        }
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups.clone(),
        claude_fn,
        noop_fn(),
        agy_fn,
    );
    // Explicitly opt into the 200k power-saver auto-compact threshold to test between-turn rollover
    // (default is 0 = native full window).
    engine
        .update_settings(GlobalSettingsUpdate {
            claude_autocompact_tokens: Some(200_000),
            ..Default::default()
        })
        .unwrap();

    let created = engine
        .create_room(CreateRoomRequest {
            title: "三阶段协作与自动瘦身测试".to_string(),
            repo_path: shared_dir.to_string_lossy().to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(created.room.collab_mode, RoomCollabMode::Discuss);
    let rid = created.room.room_id.clone();

    // 1. Discuss mode: both run readonly in parallel with ZERO mutual prompt contamination.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "先各自出个架构方案".to_string(),
            allow_write: false,
            collab_mode: Some(RoomCollabMode::Discuss),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 2);
        assert!(recs.iter().all(|r| r.readonly), "Discuss mode must keep all turns read-only");
        assert!(
            recs.iter().all(|r| !r.prompt.contains("独立方案")),
            "Blind parallel Discuss must not leak sibling replies into each other's prompt"
        );
    }

    // 2. ParallelDev mode: both write CONCURRENTLY in the same shared folder!
    engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                collab_mode: Some(RoomCollabMode::ParallelDev),
                ..Default::default()
            },
        )
        .unwrap();
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "按分工并行写各自文件".to_string(),
            allow_write: true,
            collab_mode: Some(RoomCollabMode::ParallelDev),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    assert_eq!(
        peak_parallel.load(Ordering::SeqCst),
        2,
        "ParallelDev must execute both writers concurrently in a shared folder"
    );
    assert_eq!(std::fs::read_to_string(shared_dir.join("claude_part.txt")).unwrap(), "from_claude\n");
    assert_eq!(std::fs::read_to_string(shared_dir.join("agy_part.txt")).unwrap(), "from_agy\n");

    // 3. SequentialDev mode:
    //    - Claude finished Turn 2 with 245k context >= 200k default `claude_autocompact_tokens`,
    //      so Turn 3 MUST automatically roll over into a fresh session (empty session_id) and clean old session!
    //    - Antigravity runs AFTER Claude and MUST see Claude's reply (`Claude 顺序接力第一棒`).
    engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                collab_mode: Some(RoomCollabMode::SequentialDev),
                ..Default::default()
            },
        )
        .unwrap();
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "顺序联调一下".to_string(),
            allow_write: true,
            collab_mode: Some(RoomCollabMode::SequentialDev),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 6);
        let claude_t3 = &recs[4];
        let agy_t3 = &recs[5];
        assert_eq!(claude_t3.vendor, Vendor::Claude);
        assert!(
            claude_t3.session_id.is_empty(),
            "Claude exceeding 200k autocompact threshold must auto-rollover to a fresh session"
        );
        assert_eq!(agy_t3.vendor, Vendor::Agy);
        assert!(
            agy_t3.prompt.contains("Claude 顺序接力第一棒"),
            "SequentialDev must deliver earlier peer's reply to later peer"
        );
    }
    assert!(cleanups.load(Ordering::SeqCst) >= 1, "rolled-over Claude session must be cleaned up");

    // 4. Rate-limit error + `compact_before_retry = true`: rolls over before retrying!
    let s4 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 继续收尾".to_string(),
            allow_write: true,
            collab_mode: Some(RoomCollabMode::SequentialDev),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    let failed_claude_msg_id = s4.triggered_messages[0].msg_id;
    let cleanups_before = cleanups.load(Ordering::SeqCst);
    engine
        .retry_room_message_with_options(&rid, failed_claude_msg_id, true)
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);
    assert!(
        cleanups.load(Ordering::SeqCst) > cleanups_before,
        "compact_before_retry must clean up the stale session before retrying"
    );
    {
        let recs = recorded.lock().unwrap();
        let retry_rec = recs.last().unwrap();
        assert_eq!(retry_rec.vendor, Vendor::Claude);
        assert!(
            retry_rec.session_id.is_empty(),
            "compact_before_retry must start the retried turn in a fresh session"
        );
    }

    engine.shutdown().await;
}

#[tokio::test]
async fn compact_room_context_inserts_divider_and_preserves_history_for_handoff() {
    let tmp = TempDir::new().unwrap();
    let shared_dir = tmp.path().join("compact_repo");
    std::fs::create_dir_all(&shared_dir).unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            let mut r = ok_turn(Vendor::Claude, "sid_c_old", "架构决议：粒子全部走自定义 Shader");
            r.last_turn_context_tokens = Some(260_000);
            Ok(r)
        } else {
            Ok(ok_turn(Vendor::Claude, "sid_c_new", "已收到压缩交接，继续开发"))
        }
    });
    let agy_fn: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            let mut r = ok_turn(Vendor::Agy, "sid_a_old", "贴图决议：刀身用紫电发光材质");
            r.last_turn_context_tokens = Some(190_000);
            Ok(r)
        } else {
            Ok(ok_turn(Vendor::Agy, "sid_a_new", "已收到压缩交接，继续调整贴图"))
        }
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups.clone(),
        claude_fn,
        noop_fn(),
        agy_fn,
    );

    let created = engine
        .create_room(CreateRoomRequest {
            title: "全员 compact 测试".to_string(),
            repo_path: shared_dir.to_string_lossy().to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap();
    let rid = created.room.room_id.clone();

    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "定一下魔刀千刃的粒子与材质规范".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);

    // Run `/compact` for all members: cleans both native sessions, inserts `context_compact` divider.
    let compacted = engine.compact_room_context(&rid, None).await.unwrap();
    assert_eq!(compacted.results.len(), 2);
    assert_eq!(
        compacted.divider_message.as_ref().unwrap().attachment.as_ref().map(|a| a.kind.as_str()),
        Some("context_compact")
    );
    assert!(compacted.divider_message.as_ref().unwrap().content_md.contains("450.0k"));
    assert!(cleanups.load(Ordering::SeqCst) >= 2, "both native sessions must be cleaned up");

    // Next turn: BOTH members must start fresh sessions AND carry prior history in handoff
    // (unlike `/clear` which excludes pre-clear history), without echoing the divider text.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "继续实现下一阶段".to_string(),
            allow_write: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap()
        .settled);

    {
        let recs = recorded.lock().unwrap();
        assert_eq!(recs.len(), 4);
        for rec in &recs[2..] {
            assert!(
                rec.session_id.is_empty(),
                "post-/compact turn for {:?} must start a fresh native session",
                rec.vendor
            );
            assert!(
                rec.prompt.contains("粒子全部走自定义 Shader") && rec.prompt.contains("紫电发光材质"),
                "post-/compact recovery handoff for {:?} must preserve pre-compact decisions",
                rec.vendor
            );
            assert!(
                !rec.prompt.contains("已压缩全部成员上下文"),
                "visual /compact divider must not pollute LLM prompt"
            );
        }
    }

    engine.shutdown().await;
}


// --- 2026-12-14 native parity: idle compaction, cold resume, quota brake, rate-limit retry ---

fn claude_member(engine: &ParleyEngine, rid: &str) -> parley_core::rooms::RoomMemberRecord {
    engine
        .get_room_detail(rid, 50, None)
        .unwrap()
        .members
        .into_iter()
        .find(|m| m.vendor == Vendor::Claude)
        .unwrap()
}

/// Pretend the member's session was last used `minutes` ago (optionally with a given context size).
fn age_member(engine: &ParleyEngine, rid: &str, vendor: Vendor, minutes: i64, ctx: Option<u64>) {
    let ts = (chrono::Utc::now() - chrono::Duration::minutes(minutes))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    engine
        .storage()
        .update_room_member(
            rid,
            vendor,
            &parley_core::rooms::storage::RoomMemberUpdateFields {
                last_active_at: Some(ts),
                last_turn_context_tokens: ctx,
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test]
async fn idle_claude_session_is_compacted_natively_before_its_cache_expires() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_big", "built the mod", 300_000)));
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build it").await;
    let before = claude_member(&h.engine, &rid);
    assert_eq!(before.native_session_id, "sid_claude_big");
    assert_eq!(before.last_turn_context_tokens, 300_000);

    // 30 min idle: cache still has half an hour, nothing to do yet.
    age_member(&h.engine, &rid, Vendor::Claude, 30, None);
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    // 52 min idle but small context: compacting would not save anything worth a request.
    age_member(&h.engine, &rid, Vendor::Claude, 52, Some(40_000));
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    assert!(h.compact_cwds.lock().unwrap().is_empty());

    // 52 min idle with 300k context: compact in place now, while the 1 h cache is warm.
    age_member(&h.engine, &rid, Vendor::Claude, 52, Some(300_000));
    assert_eq!(h.engine.compact_idle_claude_sessions().await, vec![rid.clone()]);
    let after = claude_member(&h.engine, &rid);
    assert_eq!(after.native_session_id, "sid_claude_big", "native compaction keeps the session");
    assert_eq!(after.last_turn_context_tokens, MOCK_POST_COMPACT_TOKENS);
    {
        let calls = h.compact_cwds.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sid_claude_big");
        assert_eq!(
            calls[0].1.as_deref().map(|p| p.to_string_lossy().to_string()),
            Some(before.session_cwd.clone()),
            "Claude looks sessions up per folder, so the compact call must run in the session's folder"
        );
    }
    // A second sweep finds nothing: the compacted session is small and freshly used.
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());

    // Past the cache lifetime the sweep leaves it alone (the next turn rolls over instead).
    age_member(&h.engine, &rid, Vendor::Claude, 75, Some(300_000));
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    h.engine.shutdown().await;
}

#[tokio::test]
async fn large_claude_session_resumes_natively_after_60_min_without_auto_rollover() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(match idx {
            0 => ok_turn_ctx("sid_claude_big", "first", 300_000),
            1 => ok_turn_ctx("sid_claude_big", "after a long break", 305_000),
            _ => ok_turn_ctx("sid_claude_big", "warm follow-up", 310_000),
        })
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "turn one").await;

    // 90 min later: native context management MUST keep resuming the native session rather than
    // forcing a 60-minute cold-cache rollover.
    age_member(&h.engine, &rid, Vendor::Claude, 90, None);
    send_and_wait(&h.engine, &rid, "back after lunch").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(
            recs[1].session_id, "sid_claude_big",
            "native context management must resume the existing Claude session even after 60m idle"
        );
    }
    assert!(
        h.cleaned_ids.lock().unwrap().is_empty(),
        "must not clean up or roll over native session automatically after 60m idle"
    );

    // Within 20 min a large session also resumes natively as usual.
    age_member(&h.engine, &rid, Vendor::Claude, 20, Some(305_000));
    send_and_wait(&h.engine, &rid, "quick follow-up").await;
    let recs = h.recorded.lock().unwrap();
    assert_eq!(recs[2].session_id, "sid_claude_big");
    drop(recs);
    h.engine.shutdown().await;
}

fn quota_turn(sid: &str, text: &str, end: f64) -> TurnResult {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    TurnResult {
        quota: Some(QuotaObservation {
            five_hour_start: 0.10,
            five_hour_end: end,
            resets_at: now + 3600,
            observed_at: now,
        }),
        ..ok_turn(Vendor::Claude, sid, text)
    }
}

async fn run_relay_with_claude_quota(end: f64) -> (usize, usize) {
    let tmp = TempDir::new().unwrap();
    let claude_calls = Arc::new(AtomicUsize::new(0));
    let agy_calls = Arc::new(AtomicUsize::new(0));
    let cc = claude_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        cc.fetch_add(1, Ordering::SeqCst);
        Ok(if idx == 0 {
            quota_turn("sid_claude_q", "写完了 @Antigravity 你来接", end)
        } else {
            quota_turn("sid_claude_q", "收尾完成", end)
        })
    });
    let ac = agy_calls.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, _| {
        ac.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Agy, "sid_agy_q", "资源好了 @Claude 该你了"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude 开始").await;
    let counts = (claude_calls.load(Ordering::SeqCst), agy_calls.load(Ordering::SeqCst));
    h.engine.shutdown().await;
    counts
}

#[tokio::test]
async fn auto_relay_stops_handing_claude_turns_at_ninety_percent_five_hour_quota() {
    // Claude reports 92% of its five-hour window: Antigravity still answers (its own quota),
    // but its @Claude hand-back is not run automatically.
    assert_eq!(run_relay_with_claude_quota(0.92).await, (1, 1));
    // At 89% the relay carries on as before.
    assert_eq!(run_relay_with_claude_quota(0.89).await, (2, 1));
}

#[tokio::test]
async fn retrying_a_rate_limited_large_claude_turn_keeps_native_session_unless_explicitly_compacted() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(match idx {
            0 => ok_turn_ctx("sid_claude_big", "big build", 420_000),
            1 => err_turn(
                SessionErrorKind::RateLimited {
                    reset_hint: Some("1797263400".to_string()),
                },
                "You've hit your 5-hour limit",
            ),
            2 => ok_turn_ctx("sid_claude_big", "retried natively on same session", 425_000),
            _ => ok_turn(Vendor::Claude, "sid_claude_after", "done in fresh rolled session"),
        })
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    let second = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "keep going".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let failed = second.triggered_messages[0].msg_id;
    assert_eq!(
        claude_member(&h.engine, &rid).native_session_id,
        "sid_claude_big",
        "the rate-limited turn keeps the native session"
    );

    // 1. Plain retry (`compact_before_retry = false`): MUST keep native session without auto-rollover.
    h.engine.retry_room_message(&rid, failed).await.unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 3);
        assert_eq!(
            recs[2].session_id, "sid_claude_big",
            "plain retry after rate limit must resume native session instead of auto-rolling over"
        );
    }
    assert!(
        h.cleaned_ids.lock().unwrap().is_empty(),
        "plain retry must not clean up native session"
    );

    // 2. Explicit `compact_before_retry = true`: rolls over to a fresh session as requested.
    h.engine
        .retry_room_message_with_options(&rid, failed, true)
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 4);
        assert!(
            recs[3].session_id.is_empty(),
            "explicit compact_before_retry = true must roll over into a fresh session"
        );
    }
    assert!(h.cleaned_ids.lock().unwrap().iter().any(|s| s == "sid_claude_big"));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn idle_compaction_failure_keeps_the_session_and_is_tried_once_per_idle_period() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_big", "built", 300_000)));
    // Claude runner that cannot compact (stands in for a failed `/compact`).
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    age_member(&h.engine, &rid, Vendor::Claude, 52, None);

    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    let m = claude_member(&h.engine, &rid);
    assert_eq!(
        m.native_session_id, "sid_claude_big",
        "a failed background compaction must not throw the session away"
    );
    assert!(h.cleaned_ids.lock().unwrap().is_empty());
    // The next sweeps in the same idle period do not call Claude again.
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    assert_eq!(h.compact_cwds.lock().unwrap().len(), 1);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn manual_compact_runs_native_compact_even_after_60_min_idle_and_honors_force_rollover() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_big", "built", 300_000)));
    let h = make_harness(tmp.path(), |_| {}, &[Vendor::Claude], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;

    // Warm (20 min): `/compact` compacts natively and the divider says the session goes on.
    age_member(&h.engine, &rid, Vendor::Claude, 20, None);
    let warm = h.engine.compact_room_context(&rid, Some(Vendor::Claude)).await.unwrap();
    assert_eq!(warm.results[0].mode, "native_compact");
    assert_eq!(
        warm.results[0].cleared_context_tokens,
        300_000 - MOCK_POST_COMPACT_TOKENS,
        "freed = before - after, not the whole context"
    );
    assert!(!warm.divider_message.as_ref().unwrap().content_md.contains("交接"));
    assert_eq!(h.compact_cwds.lock().unwrap().len(), 1);

    // 90 min idle in InteractivePty mode: manual `/compact` STILL runs native `/compact`
    // rather than forcing a rollover solely because idle >= 60 min.
    age_member(&h.engine, &rid, Vendor::Claude, 90, Some(300_000));
    let idle_manual = h.engine.compact_room_context(&rid, Some(Vendor::Claude)).await.unwrap();
    assert_eq!(idle_manual.results[0].mode, "native_compact");
    assert!(!idle_manual.divider_message.as_ref().unwrap().content_md.contains("交接"));
    assert_eq!(
        h.compact_cwds.lock().unwrap().len(),
        2,
        "manual /compact must invoke native compact even after 60m idle"
    );
    assert_eq!(claude_member(&h.engine, &rid).native_session_id, "sid_claude_big");

    // Explicit `force_rollover = true` rolls over cleanly.
    let forced = h
        .engine
        .compact_room_member(&rid, Vendor::Claude, true)
        .await
        .unwrap();
    assert_eq!(forced.mode, "rollover");
    assert!(claude_member(&h.engine, &rid).native_session_id.is_empty());
    h.engine.shutdown().await;
}

#[tokio::test]
async fn compaction_runs_on_the_same_model_as_the_members_turns() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_big", "built", 300_000)));
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
            cfg.default_vendor_models.insert(
                "claude".to_string(),
                std::collections::BTreeMap::from([(
                    "model".to_string(),
                    "claude-sonnet-5-5".to_string(),
                )]),
            );
        },
        &[Vendor::Claude],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    age_member(&h.engine, &rid, Vendor::Claude, 52, None);
    h.compact_post.store(20_000, Ordering::SeqCst);
    assert_eq!(h.engine.compact_idle_claude_sessions().await, vec![rid.clone()]);
    assert_eq!(claude_member(&h.engine, &rid).last_turn_context_tokens, 20_000);
    let calls = h.compact_cwds.lock().unwrap();
    assert_eq!(
        calls[0].2, "claude-sonnet-5-5",
        "the prompt cache is per model, so compaction must use the turns' resolved model"
    );
    drop(calls);
    h.engine.shutdown().await;
}

// --- 2026-12-14 fixes from Gemini's review of the compaction / quota work ---

fn failed_turn_keeping(sid: &str, kind: SessionErrorKind, msg: &str, ctx: Option<u64>) -> TurnResult {
    TurnResult {
        ok: false,
        exit_code: 1,
        session_id: sid.to_string(),
        error: msg.to_string(),
        session_error_kind: Some(kind),
        last_turn_context_tokens: ctx,
        duration_sec: 0.01,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_failed_turn_records_how_far_its_context_grew() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(match idx {
            0 => ok_turn_ctx("sid_claude", "skeleton", 50_000),
            // 32 minutes of tool calls took it to 420k before the five-hour limit hit.
            1 => failed_turn_keeping(
                "sid_claude",
                SessionErrorKind::RateLimited { reset_hint: Some("1797263400".to_string()) },
                "You've hit your 5-hour limit",
                Some(420_000),
            ),
            _ => ok_turn(Vendor::Claude, "sid_claude_fresh", "done"),
        })
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest { members: vec![Vendor::Claude], ..Default::default() })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "start").await;
    let second = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "write all the Java".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    let m = claude_member(&h.engine, &rid);
    assert_eq!(m.native_session_id, "sid_claude");
    assert_eq!(
        m.last_turn_context_tokens, 420_000,
        "the failed turn's real context size must be stored, not the 50k from before"
    );
    // Under native context management, a plain retry keeps the existing native session
    // even when context grew to 420k before rate-limiting (explicit `compact_before_retry`
    // is required to force a rollover).
    h.engine
        .retry_room_message(&rid, second.triggered_messages[0].msg_id)
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    assert_eq!(h.recorded.lock().unwrap()[2].session_id, "sid_claude");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn an_instant_failure_does_not_reset_the_idle_clock() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(match idx {
            0 => ok_turn_ctx("sid_claude_big", "built", 300_000),
            // Refused before any model request: no usage, so no cache refresh either.
            _ => failed_turn_keeping("sid_claude_big", SessionErrorKind::Other, "connection refused", None),
        })
    });
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest { members: vec![Vendor::Claude], ..Default::default() })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    age_member(&h.engine, &rid, Vendor::Claude, 54, None);
    send_and_wait(&h.engine, &rid, "one more thing").await;
    let m = claude_member(&h.engine, &rid);
    let last = chrono::DateTime::parse_from_rfc3339(m.last_active_at.as_deref().unwrap()).unwrap();
    let idle = (chrono::Utc::now() - last.with_timezone(&chrono::Utc)).num_minutes();
    assert!(idle >= 53, "an instant failure must not look like fresh activity (idle {idle} min)");
    // The idle compaction still catches the session inside its window.
    assert_eq!(h.engine.compact_idle_claude_sessions().await, vec![rid.clone()]);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn retrying_a_timeout_keeps_a_warm_large_session() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(match idx {
            0 => ok_turn_ctx("sid_claude_big", "built", 300_000),
            1 => failed_turn_keeping(
                "sid_claude_big",
                SessionErrorKind::Other,
                "Claude turn timed out after 600s of no output",
                Some(310_000),
            ),
            _ => ok_turn_ctx("sid_claude_big", "recovered", 320_000),
        })
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest { members: vec![Vendor::Claude], ..Default::default() })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    let second = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "go on".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    h.engine
        .retry_room_message(&rid, second.triggered_messages[0].msg_id)
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();
    assert_eq!(
        h.recorded.lock().unwrap()[2].session_id,
        "sid_claude_big",
        "a timeout is not a rate limit: the retry resumes the warm session"
    );
    assert!(h.cleaned_ids.lock().unwrap().is_empty());
    h.engine.shutdown().await;
}

#[tokio::test]
async fn a_running_compaction_can_be_stopped_and_keeps_the_session() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_big", "built", 300_000)));
    let h = make_harness(tmp.path(), |_| {}, &[Vendor::Claude], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest { members: vec![Vendor::Claude], ..Default::default() })
        .unwrap()
        .room
        .room_id;
    let sent = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "build".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    h.engine
        .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 15.0 })
        .await
        .unwrap();

    h.compact_gate.store(true, Ordering::SeqCst);
    let eng = h.engine.clone();
    let rid_bg = rid.clone();
    let task = tokio::spawn(async move { eng.compact_room_member(&rid_bg, Vendor::Claude, false).await });
    let mut seen_busy = false;
    for _ in 0..200 {
        if h.engine.get_room_detail(&rid, 5, None).unwrap().room.active_run_count > 0 {
            seen_busy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(seen_busy, "a compaction shows up as a running member");
    let blocked = h
        .engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: sent.triggered_messages[0].msg_id,
            scope: Default::default(),
            allow_unsettled: false,
        })
        .await;
    assert!(
        blocked.unwrap_err().to_string().contains("stop it first"),
        "deleting during a compaction asks to stop first — and Stop now works:"
    );
    assert!(h.engine.stop_room_member(&rid, Vendor::Claude).await.unwrap() >= 1);
    let res = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert_eq!(res.mode, "cancelled");
    let m = claude_member(&h.engine, &rid);
    assert_eq!(m.native_session_id, "sid_claude_big", "a stopped compaction must not roll over");
    assert_eq!(m.last_turn_context_tokens, 300_000);
    assert_eq!(h.engine.get_room_detail(&rid, 5, None).unwrap().room.active_run_count, 0);
    h.compact_gate.store(false, Ordering::SeqCst);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn a_compaction_result_is_dropped_when_the_session_was_reset_meanwhile() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_big", "built", 300_000)));
    let h = make_harness(tmp.path(), |_| {}, &[Vendor::Claude], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest { members: vec![Vendor::Claude], ..Default::default() })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    h.compact_gate.store(true, Ordering::SeqCst);
    let eng = h.engine.clone();
    let rid_bg = rid.clone();
    let task = tokio::spawn(async move { eng.compact_room_member(&rid_bg, Vendor::Claude, false).await });
    for _ in 0..200 {
        if !h.compact_cwds.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The user resets the member while the compaction runs (no lock needed for the DB reset).
    h.engine
        .storage()
        .update_room_member(
            &rid,
            Vendor::Claude,
            &parley_core::rooms::storage::RoomMemberUpdateFields {
                native_session_id: Some(String::new()),
                last_turn_context_tokens: Some(0),
                ..Default::default()
            },
        )
        .unwrap();
    h.compact_gate.store(false, Ordering::SeqCst);
    let res = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    assert_eq!(res.mode, "noop");
    let m = claude_member(&h.engine, &rid);
    assert!(m.native_session_id.is_empty());
    assert_eq!(m.last_turn_context_tokens, 0, "the stale result must not be written back");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn idle_compaction_is_skipped_once_the_quota_brake_is_on() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        Ok(TurnResult {
            last_turn_context_tokens: Some(300_000),
            ..quota_turn("sid_claude_big", "built", 0.95)
        })
    });
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest { members: vec![Vendor::Claude], ..Default::default() })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build").await;
    age_member(&h.engine, &rid, Vendor::Claude, 52, None);
    assert!(h.engine.compact_idle_claude_sessions().await.is_empty());
    assert!(h.compact_cwds.lock().unwrap().is_empty(), "no background request at >= 90%");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn the_usage_log_records_turns_brakes_and_compactions() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        Ok(TurnResult {
            last_turn_context_tokens: Some(300_000),
            api_calls: Some(12),
            session_cost_usd: Some(1.25),
            ..quota_turn("sid_claude_log", "写完了 @Antigravity 你来接", 0.92)
        })
    });
    let agy_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "sid_agy_log", "资源好了 @Claude 该你了")));
    let h = make_harness(tmp.path(), |_| {}, &[Vendor::Claude], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude 开始").await;
    h.engine.compact_room_member(&rid, Vendor::Claude, false).await.unwrap();

    let path = parley_core::usage_log::usage_log_path(&h.engine.config_snapshot());
    let events: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let of = |kind: &str| events.iter().filter(|e| e["kind"] == kind).cloned().collect::<Vec<_>>();
    let turns = of("room_turn");
    let claude_turn = turns.iter().find(|e| e["vendor"] == "claude").expect("claude turn logged");
    assert_eq!(claude_turn["room_id"], rid.as_str());
    assert_eq!(claude_turn["api_calls"], 12);
    assert_eq!(claude_turn["context_tokens"], 300_000);
    assert_eq!(claude_turn["session_cost_usd"], 1.25);
    assert_eq!(claude_turn["quota_five_hour_end"], 0.92);
    assert!(claude_turn["ts"].as_str().is_some_and(|t| !t.is_empty()));
    assert!(turns.iter().any(|e| e["vendor"] == "agy"), "every vendor's turns are logged");
    let brake = of("quota_brake");
    assert_eq!(brake.len(), 1);
    assert_eq!(brake[0]["quota_five_hour"], 0.92);
    let compaction = of("compaction");
    assert_eq!(compaction.len(), 1);
    assert_eq!(compaction[0]["trigger"], "manual");
    assert_eq!(compaction[0]["mode"], "native_compact");
    assert_eq!(compaction[0]["context_after"], MOCK_POST_COMPACT_TOKENS);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn a_stopped_compact_writes_no_divider_and_stops_the_other_members() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn_ctx("sid_c", "c", 300_000)));
    let agy_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn_ctx("sid_a", "a", 200_000)));
    let h = make_harness(
        tmp.path(),
        |_| {},
        &[Vendor::Claude, Vendor::Agy],
        claude_fn,
        noop_fn(),
        agy_fn,
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "hello both").await;
    let before = h.engine.get_room_detail(&rid, 100, None).unwrap().messages.len();

    h.compact_gate.store(true, Ordering::SeqCst);
    let eng = h.engine.clone();
    let rid_bg = rid.clone();
    let task = tokio::spawn(async move { eng.compact_room_context(&rid_bg, None).await });
    for _ in 0..200 {
        if !h.compact_cwds.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.engine.stop_room(&rid).await.unwrap();
    let res = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap().unwrap();
    h.compact_gate.store(false, Ordering::SeqCst);
    assert_eq!(res.results.len(), 1, "Stop must not go on to the next member");
    assert_eq!(res.results[0].mode, "cancelled");
    assert!(res.divider_message.is_none(), "nothing was compacted, so no divider");
    assert_eq!(h.compact_cwds.lock().unwrap().len(), 1);
    assert_eq!(h.engine.get_room_detail(&rid, 100, None).unwrap().messages.len(), before);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn a_quota_pause_is_kept_by_the_engine_and_cleared_by_any_send() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(if idx == 0 {
            quota_turn("sid_claude_p", "写完了 @Antigravity 你来接", 0.92)
        } else {
            quota_turn("sid_claude_p", "继续收尾", 0.93)
        })
    });
    let agy_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "sid_agy_p", "好了 @Claude 该你了")));
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude 开始").await;
    let pauses = h.engine.quota_pauses();
    let p = pauses.get(&rid).expect("the brake records a pause the window can restore");
    assert!((p.util - 0.92).abs() < 1e-9);
    // A message sent any way (here straight through the engine, as CLI / IPC do) answers it.
    send_and_wait(&h.engine, &rid, "@Claude 继续").await;
    assert!(!h.engine.quota_pauses().contains_key(&rid));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn a_late_lower_reading_from_the_same_window_does_not_release_the_brake() {
    let tmp = TempDir::new().unwrap();
    let resets = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    let reading = move |end: f64| QuotaObservation {
        five_hour_start: end,
        five_hour_end: end,
        resets_at: resets,
        observed_at: resets - 3000,
    };
    let claude_calls = Arc::new(AtomicUsize::new(0));
    let cc = claude_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        cc.fetch_add(1, Ordering::SeqCst);
        Ok(TurnResult {
            quota: Some(reading(if idx == 0 { 0.92 } else { 0.85 })),
            // The second turn (a slow one that started earlier) reports an older, lower value.
            ..ok_turn(
                Vendor::Claude,
                "sid_claude_m",
                if idx == 1 { "交给你了 @Antigravity" } else { "好" },
            )
        })
    });
    let agy_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "sid_agy_m", "好了 @Claude 该你了")));
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude 一").await;
    send_and_wait(&h.engine, &rid, "@Claude 二").await;
    // Usage never goes down within a window: 0.92 stays, so Antigravity's hand-back is braked.
    assert_eq!(claude_calls.load(Ordering::SeqCst), 2);
    assert!(h.engine.quota_pauses().contains_key(&rid));

    // Switching the Claude home (maybe another account) drops the reading and the pauses.
    h.engine
        .update_settings(GlobalSettingsUpdate {
            isolate_claude_home: Some(true),
            ..Default::default()
        })
        .unwrap();
    assert!(h.engine.quota_pauses().is_empty());
    h.engine.shutdown().await;
}

// --- Phase 1B regressions: global Claude concurrency cap, auto-relay cap, L1 prompt freeze, InteractivePty idle skip ---

#[tokio::test]
async fn global_claude_concurrency_cap_allows_three_queues_fourth_with_step_and_cancellation_unblocks() {
    assert_eq!(MAX_CONCURRENT_CLAUDE_EXECUTIONS, 3);
    let tmp = TempDir::new().unwrap();
    let active_claude = Arc::new(AtomicUsize::new(0));
    let max_concurrent_claude = Arc::new(AtomicUsize::new(0));
    let entered_slots = Arc::new(AtomicUsize::new(0));
    let hold_slots: Vec<Arc<AtomicBool>> = (0..MAX_CONCURRENT_CLAUDE_EXECUTIONS)
        .map(|_| Arc::new(AtomicBool::new(true)))
        .collect();
    let _release_guards: Vec<SetBoolOnDrop> = hold_slots
        .iter()
        .map(|flag| SetBoolOnDrop {
            flag: flag.clone(),
            value: false,
        })
        .collect();

    let ac = active_claude.clone();
    let mc = max_concurrent_claude.clone();
    let es = entered_slots.clone();
    let hs = hold_slots.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        let now = ac.fetch_add(1, Ordering::SeqCst) + 1;
        mc.fetch_max(now, Ordering::SeqCst);
        if idx < MAX_CONCURRENT_CLAUDE_EXECUTIONS {
            es.fetch_add(1, Ordering::SeqCst);
            while hs[idx].load(Ordering::SeqCst) {
                if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            std::thread::sleep(Duration::from_millis(30));
        }
        ac.fetch_sub(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, &format!("sid_cap_{idx}"), &format!("done {idx}")))
    });

    let agy_ran_while_restricted_full = Arc::new(AtomicBool::new(false));
    let ar = agy_ran_while_restricted_full.clone();
    let ac_agy = active_claude.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, _idx| {
        if ac_agy.load(Ordering::SeqCst) == MAX_CONCURRENT_CLAUDE_EXECUTIONS {
            ar.store(true, Ordering::SeqCst);
        }
        Ok(ok_turn(Vendor::Agy, "sid_agy_free", "agy immediate"))
    });

    let codex_started_while_full = Arc::new(AtomicBool::new(false));
    let cs = codex_started_while_full.clone();
    let ac_codex = active_claude.clone();
    let codex_fn: ScriptFn = Arc::new(move |_req, _idx| {
        if ac_codex.load(Ordering::SeqCst) == MAX_CONCURRENT_CLAUDE_EXECUTIONS {
            cs.store(true, Ordering::SeqCst);
        }
        Ok(ok_turn(Vendor::Codex, "sid_codex_shared", "codex waited for shared slot"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[Vendor::Claude], claude_fn, codex_fn, agy_fn);
    assert_eq!(
        h.engine.restricted_exec_semaphore().available_permits(),
        MAX_CONCURRENT_CLAUDE_EXECUTIONS
    );
    let mk_room = |title: &str| {
        h.engine
            .create_room(CreateRoomRequest {
                title: title.to_string(),
                members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id
    };
    let rid_1 = mk_room("Room 1");
    let rid_2 = mk_room("Room 2");
    let rid_3 = mk_room("Room 3");
    let rid_4 = mk_room("Room 4");
    let rid_5 = mk_room("Room 5");

    let mut live_rx = h.engine.events().subscribe();

    // 1. Start 3 Claude turns across Rooms 1..3 and verify ALL 3 execute concurrently!
    for (rid, label) in [(&rid_1, "slot 1"), (&rid_2, "slot 2"), (&rid_3, "slot 3")] {
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: format!("@Claude hold {label}"),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for _ in 0..300 {
        if entered_slots.load(Ordering::SeqCst) == MAX_CONCURRENT_CLAUDE_EXECUTIONS {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        entered_slots.load(Ordering::SeqCst),
        MAX_CONCURRENT_CLAUDE_EXECUTIONS,
        "all 3 rooms must enter Claude runner concurrently"
    );
    assert_eq!(active_claude.load(Ordering::SeqCst), MAX_CONCURRENT_CLAUDE_EXECUTIONS);
    assert_eq!(max_concurrent_claude.load(Ordering::SeqCst), MAX_CONCURRENT_CLAUDE_EXECUTIONS);

    // 2. While all 3 Claude+Codex slots are occupied, Antigravity in Room 4 runs immediately!
    send_and_wait(&h.engine, &rid_4, "@Antigravity check immediately").await;
    assert!(
        agy_ran_while_restricted_full.load(Ordering::SeqCst),
        "Antigravity must NOT be gated by the Claude+Codex semaphore"
    );

    // 2b. Codex DOES share the 3-slot Claude+Codex semaphore and queues while 3/3 are busy.
    let codex_queued = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_4.clone(),
            text: "@Codex must queue behind 3/3 Claude+Codex".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let codex_queued_msg_id = codex_queued.triggered_messages[0].msg_id;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !codex_started_while_full.load(Ordering::SeqCst),
        "Codex must wait behind the shared 3-slot Claude+Codex semaphore"
    );
    h.engine.stop_room_member(&rid_4, Vendor::Codex).await.unwrap();
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid_4.clone(),
                timeout_sec: 3.0,
            })
            .await
            .unwrap()
            .settled
    );
    let r4_after_codex_cancel = h.engine.get_room_detail(&rid_4, 10, None).unwrap();
    let codex_msg = r4_after_codex_cancel
        .messages
        .iter()
        .find(|m| m.msg_id == codex_queued_msg_id)
        .unwrap();
    assert_eq!(codex_msg.status, RoomMessageStatus::Cancelled);

    // 3. Queue Room 4 (will run once 1 of the 3 finishes) and Room 5 (will be cancelled while queued).
    let sent_4 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_4.clone(),
            text: "@Claude wait behind 3".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let msg_id_4 = sent_4.triggered_messages[0].msg_id;
    let sent_5 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_5.clone(),
            text: "@Claude cancel while waiting".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let msg_id_5 = sent_5.triggered_messages[0].msg_id;

    // Wait for both queued rooms to emit their waiting `room.message.step` event BEFORE any slot frees.
    let mut saw_wait_step_4 = false;
    let mut saw_wait_step_5 = false;
    let mut saw_unexpected_wait_step_on_active = false;
    let wait_deadline = std::time::Instant::now() + Duration::from_secs(3);
    while (!saw_wait_step_4 || !saw_wait_step_5) && std::time::Instant::now() < wait_deadline {
        match tokio::time::timeout(Duration::from_millis(50), live_rx.recv()).await {
            Ok(Ok(ev)) if ev.event_type == "room.message.step" => {
                let ev_rid = ev.payload.get("room_id").and_then(|v| v.as_str()).unwrap_or("");
                let ev_mid = ev.payload.get("msg_id").and_then(|v| v.as_i64()).unwrap_or(0);
                let step_kind = ev
                    .payload
                    .get("step")
                    .and_then(|s| s.get("kind"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let step_label = ev
                    .payload
                    .get("step")
                    .and_then(|s| s.get("label"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let step_detail = ev
                    .payload
                    .get("step")
                    .and_then(|s| s.get("detail"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if step_kind == "info"
                    && step_label.contains("3/3")
                    && step_detail.contains("3/3")
                {
                    if ev_rid == rid_4 && ev_mid == msg_id_4 {
                        saw_wait_step_4 = true;
                    } else if ev_rid == rid_5 && ev_mid == msg_id_5 {
                        saw_wait_step_5 = true;
                    } else if ev_rid == rid_1 || ev_rid == rid_2 || ev_rid == rid_3 {
                        saw_unexpected_wait_step_on_active = true;
                    }
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {}
        }
    }
    assert!(
        saw_wait_step_4,
        "4th Claude room must emit a room.message.step waiting event while 3/3 slots are busy"
    );
    assert!(
        saw_wait_step_5,
        "5th Claude room must emit a room.message.step waiting event while 3/3 slots are busy"
    );
    assert!(
        !saw_unexpected_wait_step_on_active,
        "rooms that acquired one of the 3 slots immediately must not emit a queuing step"
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        active_claude.load(Ordering::SeqCst),
        MAX_CONCURRENT_CLAUDE_EXECUTIONS,
        "at most 3 Claude processes may run concurrently across all rooms"
    );
    assert_eq!(max_concurrent_claude.load(Ordering::SeqCst), MAX_CONCURRENT_CLAUDE_EXECUTIONS);

    // 4. Stop Room 5 while Rooms 1..3 are STILL holding all 3 permits -> Room 5 must unblock promptly!
    h.engine.stop_room(&rid_5).await.unwrap();
    let r5_settled = tokio::time::timeout(
        Duration::from_secs(3),
        h.engine.wait_for_room(RoomWaitRequest {
            room_id: rid_5.clone(),
            timeout_sec: 3.0,
        }),
    )
    .await
    .expect("cancelling queued Room 5 must not hang behind Rooms 1..3")
    .unwrap();
    assert!(r5_settled.settled);
    let r5_detail = h.engine.get_room_detail(&rid_5, 10, None).unwrap();
    let r5_reply = r5_detail
        .messages
        .iter()
        .find(|m| m.msg_id == msg_id_5)
        .unwrap();
    assert_eq!(r5_reply.status, RoomMessageStatus::Cancelled);
    assert!(
        r5_reply
            .steps
            .iter()
            .any(|s| s.kind == "info" && s.label.contains("排队已取消")),
        "queued waiting step should update in place to cancelled on stop: {:?}",
        r5_reply.steps
    );
    assert!(
        !r5_reply
            .steps
            .iter()
            .any(|s| s.label.contains("排队等待空闲")),
        "cancelled queued message must no longer look stuck waiting in history: {:?}",
        r5_reply.steps
    );

    // 5. Release ONLY 1 of the 3 running slots -> Room 4 acquires the freed slot and completes
    //    even while the other 2 Claude slots are STILL running!
    hold_slots[0].store(false, Ordering::SeqCst);
    let r4_settled = tokio::time::timeout(
        Duration::from_secs(5),
        h.engine.wait_for_room(RoomWaitRequest {
            room_id: rid_4.clone(),
            timeout_sec: 5.0,
        }),
    )
    .await
    .expect("Room 4 must proceed as soon as 1 of the 3 slots finishes")
    .unwrap();
    assert!(r4_settled.settled);
    let r4_detail = h.engine.get_room_detail(&rid_4, 10, None).unwrap();
    let r4_reply = r4_detail
        .messages
        .iter()
        .find(|m| m.msg_id == msg_id_4)
        .unwrap();
    assert_eq!(r4_reply.status, RoomMessageStatus::Done);
    assert!(
        r4_reply
            .steps
            .iter()
            .any(|s| s.kind == "info" && s.label.contains("已获得 Claude/Codex 槽位")),
        "Room 4 waiting step must update in place once slot is acquired: {:?}",
        r4_reply.steps
    );
    assert!(
        !r4_reply
            .steps
            .iter()
            .any(|s| s.label.contains("排队等待空闲")),
        "Completed Room 4 message must no longer look stuck waiting in history: {:?}",
        r4_reply.steps
    );

    // Release the remaining 2 slots -> Rooms 1..3 all settle cleanly with max concurrency == 3.
    hold_slots[1].store(false, Ordering::SeqCst);
    hold_slots[2].store(false, Ordering::SeqCst);
    for rid in [&rid_1, &rid_2, &rid_3] {
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 10.0,
                })
                .await
                .unwrap()
                .settled
        );
    }
    assert_eq!(
        max_concurrent_claude.load(Ordering::SeqCst),
        MAX_CONCURRENT_CLAUDE_EXECUTIONS,
        "global Claude semaphore must strictly cap concurrency to 3"
    );
    let claude_done_count = h
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.vendor == Vendor::Claude)
        .count();
    assert_eq!(
        claude_done_count, 4,
        "Rooms 1..4 ran Claude; cancelled Room 5 never spawned"
    );

    // 6. Compaction also respects the exact same 3-permit global Claude semaphore and cancels cleanly while waiting.
    let held_permits = h
        .engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(MAX_CONCURRENT_CLAUDE_EXECUTIONS as u32)
        .unwrap();
    let eng_cmp = h.engine.clone();
    let rid_4_cmp = rid_4.clone();
    let cmp_task = tokio::spawn(async move {
        eng_cmp.compact_room_member(&rid_4_cmp, Vendor::Claude, false).await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        h.compact_cwds.lock().unwrap().is_empty(),
        "Claude compaction must wait when all 3 global Claude semaphore permits are held"
    );
    assert!(h.engine.stop_room_member(&rid_4, Vendor::Claude).await.unwrap() >= 1);
    let cmp_res = tokio::time::timeout(Duration::from_secs(3), cmp_task)
        .await
        .expect("cancelling compaction while waiting on global Claude permit must unblock promptly")
        .unwrap()
        .unwrap();
    assert_eq!(cmp_res.mode, "cancelled");
    assert!(h.compact_cwds.lock().unwrap().is_empty());
    drop(held_permits);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn claude_auto_relay_defaults_to_unlimited_zero_and_enforces_explicit_cap() {
    // 1. Config defaults & clamping (0..=20) + round-trip via config.toml.
    let tmp = TempDir::new().unwrap();
    let default_cfg = ParleyConfig::new(tmp.path().join("cfg_home"));
    assert_eq!(default_cfg.claude_execution_mode, ClaudeExecutionMode::InteractivePty);
    assert_eq!(default_cfg.claude_auto_relay_max_rounds, 0);
    let mut clamped_cfg = default_cfg.clone();
    clamped_cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
    clamped_cfg.claude_auto_relay_max_rounds = 99;
    clamped_cfg.save_global_overrides().unwrap();
    let reloaded = ParleyConfig::new(tmp.path().join("cfg_home"));
    assert_eq!(reloaded.claude_execution_mode, ClaudeExecutionMode::HeadlessPrint);
    assert_eq!(reloaded.claude_auto_relay_max_rounds, 20);

    // 2. Default config (`claude_auto_relay_max_rounds = 0`): unlimited auto-relay until AIs stop.
    let unlim_claude = Arc::new(AtomicUsize::new(0));
    let uc = unlim_claude.clone();
    let claude_unlim: ScriptFn = Arc::new(move |_req, idx| {
        let n = uc.fetch_add(1, Ordering::SeqCst) + 1;
        let text = if n < 6 {
            format!("Claude unlim #{idx} 请 @Codex")
        } else {
            format!("Claude unlim #{idx} 结束")
        };
        Ok(ok_turn(Vendor::Claude, "sid_unlim_c", &text))
    });
    let codex_unlim: ScriptFn = Arc::new(move |_req, idx| {
        Ok(ok_turn(Vendor::Codex, "sid_unlim_x", &format!("Codex unlim #{idx} 请 @Claude")))
    });
    let h0 = make_harness(
        &tmp.path().join("home_default_unlim"),
        |_| {},
        &[],
        claude_unlim,
        codex_unlim,
        noop_fn(),
    );
    let rid0 = h0
        .engine
        .create_room(CreateRoomRequest {
            title: "Unlimited Relay Room".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            auto_chat_enabled: true,
            auto_chat_max_rounds: None,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let before0 = h0.engine.events().head_seq();
    send_and_wait(&h0.engine, &rid0, "@Claude 开始默认无限测试").await;
    assert_eq!(
        unlim_claude.load(Ordering::SeqCst),
        6,
        "default claude_auto_relay_max_rounds=0 must allow >3 auto-relay turns until AIs stop"
    );
    let evs0 = h0.engine.events().replay_since(before0, Some(&rid0)).unwrap();
    assert!(
        !evs0.iter().any(|e| {
            e.event_type == "room.auto_chat.state"
                && e.payload.get("paused_reason").and_then(|v| v.as_str())
                    == Some("claude_auto_relay_cap")
        }),
        "default unlimited mode must never emit claude_auto_relay_cap"
    );
    h0.engine.shutdown().await;

    // 3. Explicit opt-in cap = 3: Claude initial + 3 Claude auto-relay turns -> pauses with `claude_auto_relay_cap`.
    let claude_calls = Arc::new(AtomicUsize::new(0));
    let codex_calls = Arc::new(AtomicUsize::new(0));
    let cc = claude_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        cc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, "sid_relay_c", &format!("Claude #{idx} 请 @Codex 继续")))
    });
    let xc = codex_calls.clone();
    let codex_fn: ScriptFn = Arc::new(move |_req, idx| {
        xc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Codex, "sid_relay_x", &format!("Codex #{idx} 回给 @Claude")))
    });

    let h = make_harness(
        &tmp.path().join("home_cap_3"),
        |cfg| {
            cfg.claude_auto_relay_max_rounds = 3;
        },
        &[],
        claude_fn,
        codex_fn,
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Relay Cap Room".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            auto_chat_enabled: true,
            auto_chat_max_rounds: None, // room unlimited; explicit Claude cap = 3 still guards Claude
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let before_seq = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid, "@Claude 开始互聊").await;
    // 1 initial human-triggered Claude turn + 3 auto-relay Claude turns = 4 total Claude turns.
    assert_eq!(
        claude_calls.load(Ordering::SeqCst),
        4,
        "explicit cap 3 must allow 1 initial + 3 auto-relay Claude turns"
    );
    assert_eq!(codex_calls.load(Ordering::SeqCst), 4);

    let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    let cap_evs: Vec<_> = evs
        .iter()
        .filter(|e| {
            e.event_type == "room.auto_chat.state"
                && e.payload.get("paused_reason").and_then(|v| v.as_str())
                    == Some("claude_auto_relay_cap")
        })
        .collect();
    assert!(
        !cap_evs.is_empty(),
        "must emit room.auto_chat.state with paused_reason=claude_auto_relay_cap; got: {evs:?}"
    );
    let last_auto_state = evs
        .iter()
        .rev()
        .find(|e| e.event_type == "room.auto_chat.state")
        .unwrap();
    assert_eq!(last_auto_state.payload["paused_reason"], "claude_auto_relay_cap");
    assert_eq!(last_auto_state.payload["rounds"], 3);
    assert_eq!(last_auto_state.payload["cap"], 3);
    assert_eq!(last_auto_state.payload["mode"], "readonly");

    // 4. Manual continuation (`@Claude 继续`) resets the chain for another 3 Claude auto-relay turns.
    let before_continue_seq = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid, "@Claude 继续").await;
    assert_eq!(
        claude_calls.load(Ordering::SeqCst),
        8,
        "manual continuation must grant 1 human + 3 more auto-relay Claude turns"
    );
    let cont_evs = h
        .engine
        .events()
        .replay_since(before_continue_seq, Some(&rid))
        .unwrap();
    let last_cont_state = cont_evs
        .iter()
        .rev()
        .find(|e| e.event_type == "room.auto_chat.state")
        .unwrap();
    assert_eq!(last_cont_state.payload["paused_reason"], "claude_auto_relay_cap");
    assert_eq!(last_cont_state.payload["rounds"], 3);
    assert_eq!(last_cont_state.payload["cap"], 3);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn frozen_system_prompt_stays_byte_identical_on_resume_and_resets_on_fresh_session() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        let sid = if idx < 2 { "sid_freeze_v1" } else { "sid_freeze_v2" };
        Ok(ok_turn(Vendor::Claude, sid, &format!("reply {idx}")))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Original Title".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            auto_chat_enabled: false,
            custom_system_prompt: Some("Rule v1: keep terse.".to_string()),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1: fresh session computes and freezes L1 system prompt.
    send_and_wait(&h.engine, &rid, "@Claude turn 1").await;
    let sp_turn1 = h.recorded.lock().unwrap()[0]
        .system_prompt
        .clone()
        .expect("turn 1 must have system_prompt");
    assert!(sp_turn1.contains("Original Title"));
    assert!(sp_turn1.contains("Rule v1: keep terse."));
    assert!(sp_turn1.contains("Codex"));
    assert_eq!(
        claude_member(&h.engine, &rid).frozen_system_prompt,
        sp_turn1,
        "frozen_system_prompt must be persisted alongside native_session_id"
    );

    // Mutate room title, auto-chat, custom prompt, and enabled members mid-session.
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                title: Some("Mutated Title".to_string()),
                auto_chat_enabled: Some(true),
                custom_system_prompt: Some("Rule v2: completely changed.".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    h.engine
        .update_room_member(
            &rid,
            Vendor::Codex,
            parley_core::rooms::UpdateRoomMemberRequest {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();

    // Turn 2: resumed session MUST send the exact byte-identical frozen L1 system prompt,
    // while L2 state delta carries the mutations in user prompt.
    send_and_wait(&h.engine, &rid, "@Claude turn 2").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[1].session_id, "sid_freeze_v1");
        assert_eq!(
            recs[1].system_prompt.as_deref(),
            Some(sp_turn1.as_str()),
            "resumed turn must reuse byte-identical frozen L1 system prompt"
        );
        assert!(recs[1].prompt.contains("[Workspace state update:"));
        assert!(recs[1].prompt.contains("Mutated Title"));
        assert!(recs[1].prompt.contains("Peer handoffs enabled"));
        assert!(recs[1].prompt.contains("Room custom instructions updated"));
        assert!(recs[1]
            .prompt
            .contains("<room-custom-instructions>\nRule v2: completely changed.\n</room-custom-instructions>"));
    }

    // `/clear` resets native_session_id AND clears frozen_system_prompt.
    h.engine
        .clear_room_context(&rid, Some(Vendor::Claude))
        .await
        .unwrap();
    let cleared = claude_member(&h.engine, &rid);
    assert!(cleared.native_session_id.is_empty());
    assert!(
        cleared.frozen_system_prompt.is_empty(),
        "/clear must clear frozen_system_prompt"
    );

    // Turn 3: fresh session computes the new L1 reflecting updated room metadata & freezes it.
    send_and_wait(&h.engine, &rid, "@Claude turn 3").await;
    let sp_turn3 = h.recorded.lock().unwrap()[2]
        .system_prompt
        .clone()
        .expect("turn 3 must have system_prompt");
    assert_ne!(sp_turn3, sp_turn1);
    assert!(sp_turn3.contains("Mutated Title"));
    assert!(sp_turn3.contains("Rule v2: completely changed."));
    assert!(sp_turn3.contains("Peer handoffs are active"));
    assert_eq!(claude_member(&h.engine, &rid).frozen_system_prompt, sp_turn3);

    // Forced rollover compaction also clears frozen_system_prompt.
    h.engine
        .compact_room_member(&rid, Vendor::Claude, true)
        .await
        .unwrap();
    let rolled = claude_member(&h.engine, &rid);
    assert!(rolled.native_session_id.is_empty());
    assert!(
        rolled.frozen_system_prompt.is_empty(),
        "rollover compaction must clear frozen_system_prompt"
    );
    h.engine.shutdown().await;

    // Legacy DB backward-compatibility: a pre-existing room_members table lacking
    // `frozen_system_prompt` migrates cleanly on engine open and reads empty default.
    let legacy_home = tmp.path().join("legacy_home");
    let legacy_db = legacy_home.join("data").join("parley.db");
    std::fs::create_dir_all(legacy_db.parent().unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(&legacy_db).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE rooms (
                room_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                repo_path TEXT DEFAULT '',
                base_branch TEXT DEFAULT '',
                edit_mode TEXT NOT NULL DEFAULT 'isolated',
                auto_chat_enabled INTEGER NOT NULL DEFAULT 0,
                auto_chat_max_rounds INTEGER NOT NULL DEFAULT 3,
                write_lock_sticky INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_message_at TEXT DEFAULT ''
            );
            CREATE TABLE room_members (
                room_id TEXT NOT NULL,
                vendor TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                native_session_id TEXT DEFAULT '',
                session_cwd TEXT DEFAULT '',
                branch_name TEXT DEFAULT '',
                last_seen_msg_id INTEGER NOT NULL DEFAULT 0,
                model TEXT DEFAULT '',
                effort TEXT DEFAULT '',
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (room_id, vendor)
            );
            INSERT INTO rooms (room_id, title, created_at, updated_at)
            VALUES ('rm_legacy1', 'Legacy', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO room_members (room_id, vendor, native_session_id, updated_at)
            VALUES ('rm_legacy1', 'claude', 'sid_old', '2026-01-01T00:00:00Z');
            "#,
        )
        .unwrap();
    }
    let legacy_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Claude, "sid_old", "migrated ok")));
    let h_leg = make_harness(&legacy_home, |_| {}, &[], legacy_fn, noop_fn(), noop_fn());
    let leg_before = claude_member(&h_leg.engine, "rm_legacy1");
    assert_eq!(leg_before.native_session_id, "sid_old");
    assert!(leg_before.frozen_system_prompt.is_empty());
    send_and_wait(&h_leg.engine, "rm_legacy1", "@Claude after upgrade").await;
    let leg_after = claude_member(&h_leg.engine, "rm_legacy1");
    assert!(!leg_after.frozen_system_prompt.is_empty());
    h_leg.engine.shutdown().await;
}

#[tokio::test]
async fn compact_idle_claude_sessions_skips_in_interactive_pty_mode() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_claude_pty", "built", 300_000)));
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::InteractivePty;
        },
        &[Vendor::Claude],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "build in interactive pty").await;
    age_member(&h.engine, &rid, Vendor::Claude, 52, Some(300_000));

    let compacted = h.engine.compact_idle_claude_sessions().await;
    assert!(
        compacted.is_empty(),
        "InteractivePty mode must skip background `claude -p -r` idle compaction"
    );
    assert!(
        h.compact_cwds.lock().unwrap().is_empty(),
        "no compact_session call may fire in InteractivePty mode"
    );
    assert_eq!(claude_member(&h.engine, &rid).last_turn_context_tokens, 300_000);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn late_statusline_quota_cache_update_trips_auto_relay_brake_and_idle_compactor() {
    use parley_core::usage::{
        write_claude_quota_cache, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    let tmp = TempDir::new().unwrap();
    let home1 = tmp.path().join("home_relay");
    let home1_c = home1.clone();

    let claude_calls = Arc::new(AtomicUsize::new(0));
    let codex_calls = Arc::new(AtomicUsize::new(0));
    let cc = claude_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        cc.fetch_add(1, Ordering::SeqCst);
        // Simulate Turn 1 returning before `statusLine` finishes flushing `claude-quota-cache.json`.
        Ok(ok_turn(
            Vendor::Claude,
            "sid_late_statusline_c",
            if idx == 0 {
                "写完了，请 @Codex 复查"
            } else {
                "should not have been called after 92% cache update"
            },
        ))
    });
    let xc = codex_calls.clone();
    let codex_fn: ScriptFn = Arc::new(move |_req, _idx| {
        xc.fetch_add(1, Ordering::SeqCst);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Late `statusLine` update lands while Codex is running (after Claude's turn already ended).
        write_claude_quota_cache(
            &home1_c,
            &ClaudeQuotaCache {
                updated_at: "2026-12-15T08:00:00Z".to_string(),
                observed_at: now,
                source: "statusline".to_string(),
                plan: "Pro".to_string(),
                five_hour: Some(ClaudeQuotaWindowCache {
                    used_percentage: 92.0,
                    resets_at: now + 3600,
                    observed_at: now,
                }),
                seven_day: None,
                ..Default::default()
            },
        )
        .unwrap();
        Ok(ok_turn(Vendor::Codex, "sid_late_statusline_x", "复查完成，交给 @Claude 收尾"))
    });

    let h = make_harness(&home1, |_| {}, &[], claude_fn, codex_fn, noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Late StatusLine Brake".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let before_seq = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid, "@Claude 开始").await;

    assert_eq!(
        claude_calls.load(Ordering::SeqCst),
        1,
        "late 92% statusLine update must trip the 90% auto-relay brake before Claude runs again"
    );
    assert_eq!(codex_calls.load(Ordering::SeqCst), 1);

    let pauses = h.engine.quota_pauses();
    let pause = pauses
        .get(&rid)
        .expect("late statusLine 92% reading must record a quota pause on the room");
    assert!((pause.util - 0.92).abs() < 1e-6, "expected 0.92, got {}", pause.util);

    let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    let last_auto = evs
        .iter()
        .rev()
        .find(|e| e.event_type == "room.auto_chat.state")
        .expect("must emit room.auto_chat.state");
    assert_eq!(last_auto.payload["paused_reason"], "claude_quota");
    h.engine.shutdown().await;

    // Also verify `compact_idle_claude_sessions` syncs late statusLine cache updates before compacting.
    let home2 = tmp.path().join("home_idle");
    let claude_idle_fn: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_late_idle", "built", 300_000)));
    let h2 = make_harness(
        &home2,
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_idle_fn,
        noop_fn(),
        noop_fn(),
    );
    let rid2 = h2
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h2.engine, &rid2, "build").await;
    age_member(&h2.engine, &rid2, Vendor::Claude, 52, Some(300_000));

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_claude_quota_cache(
        &home2,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T08:00:00Z".to_string(),
            observed_at: now,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 93.0,
                resets_at: now + 3600,
                observed_at: now,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();

    assert!(
        h2.engine.compact_idle_claude_sessions().await.is_empty(),
        "idle compactor must sync late statusLine 93% reading and skip compaction"
    );
    assert!(h2.compact_cwds.lock().unwrap().is_empty());
    h2.engine.shutdown().await;
}

// --- Audit fix regressions (#50 & #51) ---

struct SetBoolOnDrop {
    flag: Arc<AtomicBool>,
    value: bool,
}

impl Drop for SetBoolOnDrop {
    fn drop(&mut self) {
        self.flag.store(self.value, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn direct_mode_non_claude_sibling_and_snapshot_not_blocked_while_claude_waits_for_other_room() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo_direct");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);
    let plain_dir = tmp.path().join("plain_parallel_ro");
    std::fs::create_dir_all(&plain_dir).unwrap();
    std::fs::write(plain_dir.join("notes.txt"), "hello\n").unwrap();

    let room_b_entered = Arc::new(AtomicBool::new(false));
    let hold_room_b = Arc::new(AtomicBool::new(true));
    let _release_room_b = SetBoolOnDrop {
        flag: hold_room_b.clone(),
        value: false,
    };
    let claude_active = Arc::new(AtomicUsize::new(0));

    let rbe = room_b_entered.clone();
    let hrb = hold_room_b.clone();
    let ca = claude_active.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        ca.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            rbe.store(true, Ordering::SeqCst);
            while hrb.load(Ordering::SeqCst) {
                if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        ca.fetch_sub(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, &format!("sid_cross_{idx}"), &format!("claude {idx}")))
    });

    let agy_ran_during_hold = Arc::new(AtomicUsize::new(0));
    let arh = agy_ran_during_hold.clone();
    let hrb_a = hold_room_b.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, idx| {
        if hrb_a.load(Ordering::SeqCst) {
            arh.fetch_add(1, Ordering::SeqCst);
        }
        Ok(ok_turn(Vendor::Agy, &format!("sid_agy_{idx}"), &format!("agy {idx}")))
    });

    let h = make_harness(
        &tmp.path().join("home"),
        |_| {},
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );

    let rid_b = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Room B (holds Claude)".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let rid_a = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Room A (Direct)".to_string(),
            repo_path: repo_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let rid_c = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Room C (Shared Folder Parallel RO)".to_string(),
            repo_path: plain_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // 1. Room B + 2 sibling permits saturate all 3 global Claude+Codex worker permits.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_b.clone(),
            text: "@Claude hold semaphore".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..500 {
        if room_b_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(room_b_entered.load(Ordering::SeqCst));
    let other_claude_permits = h
        .engine
        .restricted_exec_semaphore()
        .try_acquire_many_owned((MAX_CONCURRENT_CLAUDE_EXECUTIONS - 1) as u32)
        .unwrap();

    // 2. Room A queues a Direct Write Claude turn behind Room B.
    let write_sent = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_a.clone(),
            text: "@Claude edit later".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let claude_write_msg_id = write_sent.triggered_messages[0].msg_id;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(claude_active.load(Ordering::SeqCst), 1);

    // 3. While Room A's Claude Write turn is waiting on Room B's semaphore:
    //    (a) Room A's unconstrained Antigravity Read-Only turn MUST NOT be starved by direct_repo_rwlock(write)!
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_a.clone(),
            text: "@Antigravity inspect immediately".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    // Wait specifically for Antigravity's message to finish while Room A's Claude is still queued!
    let mut agy_a_done = false;
    for _ in 0..800 {
        let d = h.engine.get_room_detail(&rid_a, 20, None).unwrap();
        if d.messages
            .iter()
            .any(|m| m.sender == RoomSender::Vendor(Vendor::Agy) && m.status == RoomMessageStatus::Done)
        {
            agy_a_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        agy_a_done && hold_room_b.load(Ordering::SeqCst),
        "Antigravity in Room A (Direct mode) must complete while Room B still holds restricted semaphore"
    );

    //    (b) Parallel Read-Only batch `@Claude @Antigravity` in Room C MUST NOT stall Agy 5s on BatchSnapshotGate!
    let batch_start = std::time::Instant::now();
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_c.clone(),
            text: "@Claude @Antigravity parallel ro while B busy".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut agy_c_done = false;
    for _ in 0..400 {
        let d = h.engine.get_room_detail(&rid_c, 20, None).unwrap();
        if d.messages
            .iter()
            .any(|m| m.sender == RoomSender::Vendor(Vendor::Agy) && m.status == RoomMessageStatus::Done)
        {
            agy_c_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        agy_c_done && batch_start.elapsed() < Duration::from_secs(4),
        "Antigravity sibling in parallel RO batch must not stall 5s behind another room's Claude ({:?})",
        batch_start.elapsed()
    );
    assert_eq!(agy_ran_during_hold.load(Ordering::SeqCst), 2);

    //    (c) External user edit made while Room A's Claude is queued must land BEFORE Claude's baseline snapshot.
    let ext_file = repo_dir.join("external_while_claude_queued.txt");
    std::fs::write(&ext_file, "user wrote this while Claude waited\n").unwrap();

    // 4. Release Room B and sibling permits -> all queued Claude turns complete cleanly.
    hold_room_b.store(false, Ordering::SeqCst);
    drop(other_claude_permits);
    for rid in [&rid_b, &rid_a, &rid_c] {
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 10.0,
                })
                .await
                .unwrap()
                .settled
        );
    }

    let detail_a = h.engine.get_room_detail(&rid_a, 20, None).unwrap();
    let claude_write_msg = detail_a
        .messages
        .iter()
        .find(|m| m.msg_id == claude_write_msg_id)
        .expect("Claude write message must exist");
    assert_eq!(claude_write_msg.status, RoomMessageStatus::Done);
    if let Some(att) = &claude_write_msg.attachment {
        assert!(
            !att.changed_files
                .iter()
                .any(|f| f.contains("external_while_claude_queued.txt")),
            "external edit made before Claude acquired semaphore must not be blamed on Claude: {att:?}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(&ext_file).unwrap(),
        "user wrote this while Claude waited\n",
        "external user file must remain untouched"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn idle_sweep_returns_busy_without_stalling_and_rechecks_cold_cache_and_quota_brake() {
    use parley_core::usage::{
        write_claude_quota_cache, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    let tmp = TempDir::new().unwrap();

    // Part 1: Held semaphore -> idle sweep returns immediately without stalling or hijacking
    // member/CompactionRun, and forgets the attempt so the next sweep succeeds once free.
    let home1 = tmp.path().join("home_busy");
    let claude_fn1: ScriptFn =
        Arc::new(|_req, _| Ok(ok_turn_ctx("sid_idle_busy", "built", 300_000)));
    let h1 = make_harness(
        &home1,
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_fn1,
        noop_fn(),
        noop_fn(),
    );
    let rid1 = h1
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h1.engine, &rid1, "build").await;
    age_member(&h1.engine, &rid1, Vendor::Claude, 52, Some(300_000));

    let held = h1
        .engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(MAX_CONCURRENT_CLAUDE_EXECUTIONS as u32)
        .unwrap();
    let sweep_started = std::time::Instant::now();
    let res_busy = tokio::time::timeout(
        Duration::from_secs(1),
        h1.engine.compact_idle_claude_sessions(),
    )
    .await
    .expect("idle sweep must not block when all Claude semaphore slots are held");
    assert!(res_busy.is_empty());
    assert!(sweep_started.elapsed() < Duration::from_millis(500));
    assert!(h1.compact_cwds.lock().unwrap().is_empty());
    // Room metadata edits must not see a phantom active CompactionRun.
    h1.engine
        .update_room(
            &rid1,
            UpdateRoomRequest {
                edit_mode: Some(RoomEditMode::Direct),
                ..Default::default()
            },
        )
        .unwrap();

    // Release all 3 slots, then hold 1 of 3 slots -> idle compaction still succeeds cleanly
    // because 2 of 3 permits remain available.
    drop(held);
    let one_busy = h1
        .engine
        .claude_exec_semaphore()
        .try_acquire_owned()
        .unwrap();
    let res_free = h1.engine.compact_idle_claude_sessions().await;
    assert_eq!(
        res_free,
        vec![rid1.clone()],
        "busy attempt must have been forgotten so next sweep compacts cleanly when a slot is free"
    );
    assert_eq!(h1.compact_cwds.lock().unwrap().len(), 1);
    drop(one_busy);
    h1.engine.shutdown().await;

    // Part 2: Two idle rooms; while Room 1 compacts, quota crosses 90% -> Room 2 MUST be skipped.
    let home2 = tmp.path().join("home_quota_mid");
    let claude_fn2: ScriptFn =
        Arc::new(|_req, idx| Ok(ok_turn_ctx(&format!("sid_q_{idx}"), "built", 300_000)));
    let h2 = make_harness(
        &home2,
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_fn2,
        noop_fn(),
        noop_fn(),
    );
    let ra = h2
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let rb = h2
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h2.engine, &ra, "a").await;
    send_and_wait(&h2.engine, &rb, "b").await;
    age_member(&h2.engine, &ra, Vendor::Claude, 52, Some(300_000));
    age_member(&h2.engine, &rb, Vendor::Claude, 52, Some(300_000));

    h2.compact_gate.store(true, Ordering::SeqCst);
    let _release_gate2 = SetBoolOnDrop {
        flag: h2.compact_gate.clone(),
        value: false,
    };
    let eng2 = h2.engine.clone();
    let sweep_task2 = tokio::spawn(async move { eng2.compact_idle_claude_sessions().await });
    for _ in 0..500 {
        if h2.compact_cwds.lock().unwrap().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(h2.compact_cwds.lock().unwrap().len(), 1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    // Simulate a Claude subscription compaction (non-API-key) alongside a concurrent 94% cache
    // update so HeadlessPrint's API-key cache-clearing path does not wipe the subscription cache.
    *h2.compact_quota.lock().unwrap() = Some(QuotaObservation {
        five_hour_start: 0.60,
        five_hour_end: 0.65,
        resets_at: now + 3600,
        observed_at: now,
    });
    write_claude_quota_cache(
        &home2,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T08:00:00Z".to_string(),
            observed_at: now,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 94.0,
                resets_at: now + 3600,
                observed_at: now,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    h2.compact_gate.store(false, Ordering::SeqCst);
    let compacted2 = sweep_task2.await.unwrap();
    assert_eq!(
        compacted2.len(),
        1,
        "second idle room must be skipped after quota crossed 90% during first room's compaction"
    );
    assert_eq!(h2.compact_cwds.lock().unwrap().len(), 1);
    h2.engine.shutdown().await;

    // Part 3: Two idle rooms; while Room 1 compacts, Room 2 ages past T=60m -> Room 2 MUST be skipped.
    let home3 = tmp.path().join("home_cold_mid");
    let claude_fn3: ScriptFn =
        Arc::new(|_req, idx| Ok(ok_turn_ctx(&format!("sid_c_{idx}"), "built", 300_000)));
    let h3 = make_harness(
        &home3,
        |cfg| {
            cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
        },
        &[Vendor::Claude],
        claude_fn3,
        noop_fn(),
        noop_fn(),
    );
    let rc1 = h3
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let rc2 = h3
        .engine
        .create_room(CreateRoomRequest {
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h3.engine, &rc1, "c1").await;
    send_and_wait(&h3.engine, &rc2, "c2").await;
    age_member(&h3.engine, &rc1, Vendor::Claude, 52, Some(300_000));
    age_member(&h3.engine, &rc2, Vendor::Claude, 52, Some(300_000));

    h3.compact_gate.store(true, Ordering::SeqCst);
    let _release_gate3 = SetBoolOnDrop {
        flag: h3.compact_gate.clone(),
        value: false,
    };
    let eng3 = h3.engine.clone();
    let sweep_task3 = tokio::spawn(async move { eng3.compact_idle_claude_sessions().await });
    for _ in 0..500 {
        if h3.compact_cwds.lock().unwrap().len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let first_sid = h3.compact_cwds.lock().unwrap()[0].0.clone();
    let other_rid = if claude_member(&h3.engine, &rc1).native_session_id == first_sid {
        rc2.clone()
    } else {
        rc1.clone()
    };
    // Age the waiting room past the 60-minute prompt-cache TTL before Room 1 finishes!
    age_member(&h3.engine, &other_rid, Vendor::Claude, 65, Some(300_000));
    h3.compact_gate.store(false, Ordering::SeqCst);
    let compacted3 = sweep_task3.await.unwrap();
    assert_eq!(
        compacted3.len(),
        1,
        "second room aged past 60m cold TTL must be skipped instead of compacting an expired cache"
    );
    assert_eq!(h3.compact_cwds.lock().unwrap().len(), 1);
    h3.engine.shutdown().await;
}

#[tokio::test]
async fn batch_snapshot_gate_with_concurrent_direct_writer_does_not_stall_five_seconds() {
    let tmp = TempDir::new().unwrap();
    // Plain folder uses the exact same `direct_repo_rwlock` + `BatchSnapshotGate` shared-read
    // path without spawning git.exe subprocesses, keeping timing deterministic under parallel load.
    let folder_dir = tmp.path().join("folder_rw_race");
    std::fs::create_dir_all(&folder_dir).unwrap();
    std::fs::write(folder_dir.join("hello.txt"), "initial line\n").unwrap();

    let claude_fn: ScriptFn = Arc::new(|_req, _| {
        std::thread::sleep(Duration::from_millis(40));
        Ok(ok_turn(Vendor::Claude, "sid_ro_c", "claude ro"))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, _| {
        std::thread::sleep(Duration::from_millis(40));
        Ok(ok_turn(Vendor::Codex, "sid_ro_x", "codex ro"))
    });
    let agy_fn: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("writer_edit.txt"), "writer landed\n").unwrap();
        Ok(ok_turn(Vendor::Agy, "sid_wr_a", "agy wrote"))
    });

    let h = make_harness(
        &tmp.path().join("home"),
        |_| {},
        &[],
        claude_fn,
        codex_fn,
        agy_fn,
    );

    let rid_ro = h
        .engine
        .create_room(CreateRoomRequest {
            title: "RO Batch Room".to_string(),
            repo_path: folder_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Codex],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let rid_wr = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Concurrent Direct Writer".to_string(),
            repo_path: folder_dir.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let started = std::time::Instant::now();
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_ro.clone(),
            text: "@Claude @Codex inspect together".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    // Immediately launch a concurrent Direct Write on the exact same folder to race
    // write-preferring `direct_repo_rwlock` against the parallel Read-Only batch.
    h.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_wr.clone(),
            text: "@Antigravity write file".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();

    for rid in [&rid_ro, &rid_wr] {
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 10.0,
                })
                .await
                .unwrap()
                .settled
        );
    }
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "parallel RO batch + concurrent Direct writer must never hit the 5s BatchSnapshotGate stall (took {:?})",
        started.elapsed()
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn mid_session_custom_system_prompt_edit_and_clear_reach_resumed_turns_via_l2_delta() {
    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn =
        Arc::new(|_req, idx| Ok(ok_turn(Vendor::Claude, "sid_custom_delta", &format!("r{idx}"))));
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Custom Prompt Delta".to_string(),
            members: vec![Vendor::Claude],
            custom_system_prompt: Some("Rule v1: always answer in bullets.".to_string()),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1: fresh session gets v1 in L1 and freezes it.
    send_and_wait(&h.engine, &rid, "@Claude turn 1").await;
    let sp1 = h.recorded.lock().unwrap()[0].system_prompt.clone().unwrap();
    assert!(sp1.contains("Rule v1: always answer in bullets."));
    assert!(!h.recorded.lock().unwrap()[0]
        .prompt
        .contains("[Workspace state update:"));

    // Edit custom_system_prompt mid-session -> Turn 2 keeps frozen L1, emits L2 delta with v2.
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                custom_system_prompt: Some("Rule v2: cite exact line numbers.".to_string()),
                ..Default::default()
            },
        )
        .unwrap();
    send_and_wait(&h.engine, &rid, "@Claude turn 2").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs[1].system_prompt.as_deref(), Some(sp1.as_str()));
        assert!(recs[1].prompt.contains("Room custom instructions updated"));
        assert!(recs[1].prompt.contains(
            "<room-custom-instructions>\nRule v2: cite exact line numbers.\n</room-custom-instructions>"
        ));
    }

    // Turn 3 with unchanged v2 -> frozen L1, ZERO repeated custom instructions delta.
    send_and_wait(&h.engine, &rid, "@Claude turn 3").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs[2].system_prompt.as_deref(), Some(sp1.as_str()));
        assert!(!recs[2].prompt.contains("<room-custom-instructions>"));
        assert!(!recs[2].prompt.contains("[Workspace state update:"));
    }

    // Clear custom_system_prompt mid-session -> Turn 4 keeps frozen L1, emits cleared notice.
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                custom_system_prompt: Some(String::new()),
                ..Default::default()
            },
        )
        .unwrap();
    send_and_wait(&h.engine, &rid, "@Claude turn 4").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs[3].system_prompt.as_deref(), Some(sp1.as_str()));
        assert!(recs[3]
            .prompt
            .contains("[Workspace state update: Room custom instructions cleared]"));
    }
    h.engine.shutdown().await;
}

#[tokio::test]
async fn native_jsonl_compact_boundary_prevents_false_cold_rollover_at_61_min() {
    use parley_core::runners::claude_pty::encode_claude_project_slug;

    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        let sid = if req.session_id.is_empty() {
            format!("sid_pty_fresh_{idx}")
        } else {
            req.session_id.clone()
        };
        Ok(ok_turn_ctx(&sid, &format!("reply {idx}"), 300_000))
    });
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.isolate_claude_home = true;
            cfg.claude_execution_mode = ClaudeExecutionMode::InteractivePty;
        },
        &[Vendor::Claude],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );

    // 1. Room 1: Turn 1 creates a large session, then ages 61m in SQLite, while Claude Code's
    //    native 54-min auto-compaction wrote a `compact_boundary` 7 minutes ago into `.jsonl`.
    let rid_warm = h
        .engine
        .create_room(CreateRoomRequest {
            title: "PTY Native Auto-Compact".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid_warm, "@Claude turn 1").await;
    let m1 = claude_member(&h.engine, &rid_warm);
    assert_eq!(m1.native_session_id, "sid_pty_fresh_0");
    age_member(&h.engine, &rid_warm, Vendor::Claude, 61, Some(300_000));

    let slug = encode_claude_project_slug(Path::new(&m1.session_cwd));
    let jsonl_dir = h.engine.config_snapshot().claude_home().join("projects").join(&slug);
    std::fs::create_dir_all(&jsonl_dir).unwrap();
    let ts_7m_ago = (chrono::Utc::now() - chrono::Duration::minutes(7))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let boundary_line = json!({
        "type": "system",
        "subtype": "compact_boundary",
        "timestamp": ts_7m_ago,
        "compactMetadata": { "preTokens": 300_000, "postTokens": 28_000 }
    });
    std::fs::write(
        jsonl_dir.join(format!("{}.jsonl", m1.native_session_id)),
        format!("{boundary_line}\n"),
    )
    .unwrap();

    let before_seq = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid_warm, "@Claude turn 2 at 61m").await;
    {
        let recs = h.recorded.lock().unwrap();
        assert_eq!(
            recs[1].session_id, "sid_pty_fresh_0",
            "native compact_boundary newer than last_active_at must keep warm session instead of rolling over"
        );
    }
    assert!(
        h.cleaned_ids.lock().unwrap().is_empty(),
        "live warm PTY session must not be cleaned up"
    );
    let evs = h
        .engine
        .events()
        .replay_since(before_seq, Some(&rid_warm))
        .unwrap();
    assert!(
        !evs.iter().any(|e| e.event_type == "room.session.rolled_over"),
        "must not emit room.session.rolled_over when native compact_boundary kept cache warm"
    );
    let usage_rows: Vec<serde_json::Value> = std::fs::read_to_string(
        parley_core::usage_log::usage_log_path(&h.engine.config_snapshot()),
    )
    .unwrap_or_default()
    .lines()
    .filter_map(|l| serde_json::from_str(l).ok())
    .collect();
    assert!(
        usage_rows.iter().any(|r| {
            r["kind"] == "compaction"
                && r["trigger"] == "native_idle"
                && r["vendor"] == "claude"
                && r["room_id"] == rid_warm
        }),
        "sync_claude_member_native_compact_boundary must log a native_idle compaction row: {usage_rows:?}"
    );

    // 2. Even with a stale `compact_boundary` OLDER than `last_active_at` (75m ago vs 61m),
    //    native context management keeps resuming the native session without forced cold rollover.
    let rid_cold = h
        .engine
        .create_room(CreateRoomRequest {
            title: "PTY Native Resume Past 60m".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid_cold, "@Claude turn 1").await;
    let m2 = claude_member(&h.engine, &rid_cold);
    age_member(&h.engine, &rid_cold, Vendor::Claude, 61, Some(300_000));

    let slug2 = encode_claude_project_slug(Path::new(&m2.session_cwd));
    let jsonl_dir2 = h
        .engine
        .config_snapshot()
        .claude_home()
        .join("projects")
        .join(&slug2);
    std::fs::create_dir_all(&jsonl_dir2).unwrap();
    let ts_75m_ago = (chrono::Utc::now() - chrono::Duration::minutes(75))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let old_boundary = json!({
        "type": "system",
        "subtype": "compact_boundary",
        "timestamp": ts_75m_ago,
        "compactMetadata": { "preTokens": 300_000, "postTokens": 28_000 }
    });
    std::fs::write(
        jsonl_dir2.join(format!("{}.jsonl", m2.native_session_id)),
        format!("{old_boundary}\n"),
    )
    .unwrap();

    send_and_wait(&h.engine, &rid_cold, "@Claude turn 2 past 60m").await;
    {
        let recs = h.recorded.lock().unwrap();
        let last = recs.last().unwrap();
        assert_eq!(
            last.session_id, m2.native_session_id,
            "native context management must resume the Claude session past 60m without forcing cold rollover"
        );
    }
    assert!(
        !h.cleaned_ids
            .lock()
            .unwrap()
            .contains(&m2.native_session_id),
        "native session must NOT be cleaned up or rolled over automatically at 61m"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn stale_braked_and_claude_relay_capped_cleared_when_claude_runs_later_in_same_relay() {
    use parley_core::usage::{
        write_claude_quota_cache, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    let tmp = TempDir::new().unwrap();
    let home_a = tmp.path().join("home_braked");
    let home_a_agy = home_a.clone();

    // Part A: Quota brake hits while Codex queues `@Claude @Antigravity`; 5h window resets while
    // Antigravity runs and tags `@Claude`; Claude runs and completes -> final event MUST be
    // `reason: "completed"` with NO phantom `paused_reason: "claude_quota"`.
    // Deterministic (zero wall-clock race): Claude sets `resets_at = now + 3600` so the brake is
    // guaranteed active when Codex finishes, then Antigravity writes a fresh rolled-over 5h window
    // (`resets_at = now + 7200`, `used_percentage = 5.0`) to the statusLine cache so the next
    // `sync_claude_quota_from_cache()` deterministically clears the brake.
    let claude_calls_a = Arc::new(AtomicUsize::new(0));
    let cca = claude_calls_a.clone();
    let claude_fn_a: ScriptFn = Arc::new(move |_req, idx| {
        cca.fetch_add(1, Ordering::SeqCst);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        if idx == 0 {
            Ok(TurnResult {
                quota: Some(QuotaObservation {
                    five_hour_start: 0.90,
                    five_hour_end: 0.93,
                    resets_at: now + 3600,
                    observed_at: now,
                }),
                ..ok_turn(Vendor::Claude, "sid_br_c", "初始回复，请 @Codex 看一下")
            })
        } else {
            Ok(ok_turn(Vendor::Claude, "sid_br_c", "窗口已重置，收尾完成。"))
        }
    });
    let codex_fn_a: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(
            Vendor::Codex,
            "sid_br_x",
            "需要 @Claude 和 @Antigravity 接力",
        ))
    });
    let agy_fn_a: ScriptFn = Arc::new(move |_req, _| {
        // Deterministically simulate the 5h window rolling over mid-relay while Antigravity runs.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        write_claude_quota_cache(
            &home_a_agy,
            &ClaudeQuotaCache {
                updated_at: "2026-12-15T09:00:00Z".to_string(),
                observed_at: now,
                source: "statusline".to_string(),
                plan: "Pro".to_string(),
                five_hour: Some(ClaudeQuotaWindowCache {
                    used_percentage: 5.0,
                    resets_at: now + 7200,
                    observed_at: now,
                }),
                seven_day: None,
                ..Default::default()
            },
        )
        .unwrap();
        Ok(ok_turn(Vendor::Agy, "sid_br_a", "我这边好了，请 @Claude 最终确认"))
    });

    let ha = make_harness(
        &home_a,
        |_| {},
        &[],
        claude_fn_a,
        codex_fn_a,
        agy_fn_a,
    );
    let rid_a = ha
        .engine
        .create_room(CreateRoomRequest {
            title: "Stale Braked Clear".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: None,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let seq_a = ha.engine.events().head_seq();
    send_and_wait(&ha.engine, &rid_a, "@Claude 启动").await;
    assert_eq!(
        claude_calls_a.load(Ordering::SeqCst),
        2,
        "Claude should run once initially and once after 5h window resets"
    );
    let evs_a = ha.engine.events().replay_since(seq_a, Some(&rid_a)).unwrap();
    let last_auto_a = evs_a
        .iter()
        .rev()
        .find(|e| e.event_type == "room.auto_chat.state")
        .expect("must emit room.auto_chat.state");
    assert_eq!(last_auto_a.payload["reason"], "completed");
    assert!(
        last_auto_a.payload.get("paused_reason").is_none(),
        "stale braked must not emit phantom paused_reason after Claude ran: {:?}",
        last_auto_a.payload
    );
    assert!(ha.engine.quota_pauses().is_empty());
    ha.engine.shutdown().await;

    // Part B: Claude hits `claude_auto_relay_cap` (cap=1), user raises cap to 5 while Antigravity
    // runs and tags `@Claude`, Claude runs Round 2 and finishes -> final event MUST be `completed`
    // with NO phantom `paused_reason: "claude_auto_relay_cap"` and empty `auto_relay_cap_pauses`.
    let claude_calls_b = Arc::new(AtomicUsize::new(0));
    let ccb = claude_calls_b.clone();
    let claude_fn_b: ScriptFn = Arc::new(move |_req, idx| {
        ccb.fetch_add(1, Ordering::SeqCst);
        let text = match idx {
            0 => "Claude 0 请 @Codex",
            1 => "Claude 1 请 @Codex",
            _ => "Claude 2 提高上限后顺利完成。",
        };
        Ok(ok_turn(Vendor::Claude, "sid_cap_c", text))
    });
    let codex_fn_b: ScriptFn = Arc::new(|_req, idx| {
        let text = if idx == 0 {
            "Codex 0 请 @Claude"
        } else {
            "Codex 1 请 @Claude 和 @Antigravity"
        };
        Ok(ok_turn(Vendor::Codex, "sid_cap_x", text))
    });
    let engine_slot: Arc<Mutex<Option<ParleyEngine>>> = Arc::new(Mutex::new(None));
    let eng_slot_agy = engine_slot.clone();
    let agy_fn_b: ScriptFn = Arc::new(move |_req, _| {
        let eng = eng_slot_agy.lock().unwrap().clone().unwrap();
        eng.update_settings(GlobalSettingsUpdate {
            claude_auto_relay_max_rounds: Some(5),
            ..Default::default()
        })
        .unwrap();
        Ok(ok_turn(Vendor::Agy, "sid_cap_a", "上限已提高，请 @Claude 继续完成"))
    });

    let hb = make_harness(
        &tmp.path().join("home_capped"),
        |cfg| {
            cfg.claude_auto_relay_max_rounds = 1;
        },
        &[],
        claude_fn_b,
        codex_fn_b,
        agy_fn_b,
    );
    *engine_slot.lock().unwrap() = Some(hb.engine.clone());

    let rid_b = hb
        .engine
        .create_room(CreateRoomRequest {
            title: "Stale Relay Cap Clear".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: None,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let seq_b = hb.engine.events().head_seq();
    send_and_wait(&hb.engine, &rid_b, "@Claude 开始").await;
    assert_eq!(claude_calls_b.load(Ordering::SeqCst), 3);
    let evs_b = hb.engine.events().replay_since(seq_b, Some(&rid_b)).unwrap();
    let last_auto_b = evs_b
        .iter()
        .rev()
        .find(|e| e.event_type == "room.auto_chat.state")
        .expect("must emit room.auto_chat.state");
    assert_eq!(last_auto_b.payload["reason"], "completed");
    assert!(
        last_auto_b.payload.get("paused_reason").is_none(),
        "stale claude_relay_capped must not emit phantom paused_reason after Claude ran: {:?}",
        last_auto_b.payload
    );
    assert!(hb.engine.auto_relay_cap_pauses().is_empty());
    hb.engine.shutdown().await;
}

#[tokio::test]
async fn engine_auto_relay_cap_pauses_set_and_cleared_across_lifecycle_paths() {
    use parley_core::models::AutoRelayCapPauseState;
    use parley_core::usage::{
        write_claude_quota_cache, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home_pauses");
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_pause_c",
            &format!("Claude #{idx} 请 @Codex"),
        ))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Codex,
            "sid_pause_x",
            &format!("Codex #{idx} 请 @Claude"),
        ))
    });

    let h = make_harness(
        &home,
        |cfg| {
            cfg.claude_auto_relay_max_rounds = 1;
        },
        &[Vendor::Claude],
        claude_fn,
        codex_fn,
        noop_fn(),
    );

    let mk_room = |title: &str| {
        h.engine
            .create_room(CreateRoomRequest {
                title: title.to_string(),
                members: vec![Vendor::Claude, Vendor::Codex],
                auto_chat_enabled: true,
                auto_chat_max_rounds: None,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id
    };

    let trigger_cap = |eng: ParleyEngine, rid: String| async move {
        send_and_wait(&eng, &rid, "@Claude 触发上限").await;
        let pause = eng
            .auto_relay_cap_pauses()
            .get(&rid)
            .cloned()
            .expect("auto_relay_cap_pauses must be populated when Claude hits cap");
        assert_eq!(
            pause,
            AutoRelayCapPauseState {
                room_id: rid,
                rounds: 1,
                cap: 1,
                write: false,
            }
        );
    };

    let rid = mk_room("Pause Clear Paths");
    trigger_cap(h.engine.clone(), rid.clone()).await;

    // 1. Cleared by `compact_room_member` & `compact_room_context`:
    h.engine
        .compact_room_member(&rid, Vendor::Claude, false)
        .await
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));

    trigger_cap(h.engine.clone(), rid.clone()).await;
    h.engine
        .compact_room_context(&rid, Some(Vendor::Claude))
        .await
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));

    // 2. Cleared by `reset_room_sessions`:
    trigger_cap(h.engine.clone(), rid.clone()).await;
    h.engine
        .reset_room_sessions(&rid, Some(Vendor::Claude))
        .await
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));

    // 3. Cleared by `clear_room_context` (`/clear`):
    trigger_cap(h.engine.clone(), rid.clone()).await;
    h.engine.clear_room_context(&rid, None).await.unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));

    // 4. Cleared by `delete_room_message` / `rewind_room_message`:
    trigger_cap(h.engine.clone(), rid.clone()).await;
    let last_msg_id = h
        .engine
        .get_room_detail(&rid, 20, None)
        .unwrap()
        .messages
        .last()
        .unwrap()
        .msg_id;
    h.engine
        .delete_room_message(DeleteRoomMessageRequest {
            room_id: rid.clone(),
            msg_id: last_msg_id,
            scope: DeleteMessageScope::Single,
            allow_unsettled: true,
        })
        .await
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));

    // 5. Cleared by `retry_room_message` (check cleared before/during retry; stop immediately so
    //    we specifically verify retry clears an existing pause rather than re-hitting cap):
    trigger_cap(h.engine.clone(), rid.clone()).await;
    let last_vendor_msg_id = h
        .engine
        .get_room_detail(&rid, 20, None)
        .unwrap()
        .messages
        .iter()
        .rev()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap()
        .msg_id;
    // Disable auto-chat so the retried turn completes without immediately re-triggering the cap.
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                auto_chat_enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    // Re-set pause manually to verify `retry_room_message` itself clears it cleanly.
    h.engine.set_auto_relay_cap_pause(AutoRelayCapPauseState {
        room_id: rid.clone(),
        rounds: 1,
        cap: 1,
        write: false,
    });
    h.engine
        .retry_room_message(&rid, last_vendor_msg_id)
        .await
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                auto_chat_enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

    // 6. Cleared by disabling Claude (`update_room_member`):
    trigger_cap(h.engine.clone(), rid.clone()).await;
    h.engine
        .update_room_member(
            &rid,
            Vendor::Claude,
            parley_core::rooms::UpdateRoomMemberRequest {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));
    h.engine
        .update_room_member(
            &rid,
            Vendor::Claude,
            parley_core::rooms::UpdateRoomMemberRequest {
                enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

    // 7. Cleared by `send_room_message` (sending to Codex without Claude auto-chat):
    trigger_cap(h.engine.clone(), rid.clone()).await;
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                auto_chat_enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
    h.engine.set_auto_relay_cap_pause(AutoRelayCapPauseState {
        room_id: rid.clone(),
        rounds: 1,
        cap: 1,
        write: false,
    });
    send_and_wait(&h.engine, &rid, "@Codex answer user").await;
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                auto_chat_enabled: Some(true),
                ..Default::default()
            },
        )
        .unwrap();

    // 8. Cleared by archiving room (`update_room(archived=true)`):
    trigger_cap(h.engine.clone(), rid.clone()).await;
    h.engine
        .update_room(
            &rid,
            UpdateRoomRequest {
                archived: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid));

    // 9. Cleared by `delete_room`:
    let rid_del = mk_room("Pause Delete Room");
    trigger_cap(h.engine.clone(), rid_del.clone()).await;
    h.engine.delete_room(&rid_del).await.unwrap();
    assert!(!h.engine.auto_relay_cap_pauses().contains_key(&rid_del));

    // 10. Cleared when `claude_quota` triggers in the same room (supersedes auto-relay cap):
    let rid_q = mk_room("Pause Quota Supersede");
    trigger_cap(h.engine.clone(), rid_q.clone()).await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_claude_quota_cache(
        &home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T08:00:00Z".to_string(),
            observed_at: now,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 95.0,
                resets_at: now + 3600,
                observed_at: now,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    send_and_wait(&h.engine, &rid_q, "@Codex hand off to braked claude").await;
    assert!(
        h.engine.quota_pauses().contains_key(&rid_q),
        "quota brake must set quota_pauses"
    );
    assert!(
        !h.engine.auto_relay_cap_pauses().contains_key(&rid_q),
        "claude_quota must clear auto_relay_cap_pauses so dismissing quota never resurrects cap banner"
    );
    h.engine.shutdown().await;

    // 11. Dismissing `auto_relay_cap_pauses` mid-sibling-turn must NOT resurrect at chain end!
    let home_dis = tmp.path().join("home_dismiss");
    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_release = Arc::new(AtomicBool::new(false));
    let _release_agy = SetBoolOnDrop {
        flag: agy_release.clone(),
        value: true,
    };
    let ae = agy_entered.clone();
    let ar = agy_release.clone();
    let claude_fn_d: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(Vendor::Claude, "sid_dis_c", &format!("C{idx} 请 @Codex")))
    });
    let codex_fn_d: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            Ok(ok_turn(Vendor::Codex, "sid_dis_x", "X0 请 @Claude"))
        } else {
            Ok(ok_turn(Vendor::Codex, "sid_dis_x", "X1 请 @Claude 和 @Antigravity"))
        }
    });
    let agy_fn_d: ScriptFn = Arc::new(move |_req, _| {
        ae.store(true, Ordering::SeqCst);
        while !ar.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Agy, "sid_dis_a", "Agy done."))
    });
    let hd = make_harness(
        &home_dis,
        |cfg| {
            cfg.claude_auto_relay_max_rounds = 1;
        },
        &[],
        claude_fn_d,
        codex_fn_d,
        agy_fn_d,
    );
    let rid_d = hd
        .engine
        .create_room(CreateRoomRequest {
            title: "Dismiss Mid-Sibling".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: None,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let seq_d = hd.engine.events().head_seq();
    hd.engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_d.clone(),
            text: "@Claude 启动".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..300 {
        if agy_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_entered.load(Ordering::SeqCst));
    assert!(
        hd.engine.auto_relay_cap_pauses().contains_key(&rid_d),
        "cap pause must be recorded before sibling Agy finishes"
    );
    hd.engine.dismiss_auto_relay_cap_pause(&rid_d);
    assert!(!hd.engine.auto_relay_cap_pauses().contains_key(&rid_d));
    agy_release.store(true, Ordering::SeqCst);
    assert!(
        hd.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid_d.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    assert!(
        !hd.engine.auto_relay_cap_pauses().contains_key(&rid_d),
        "dismissed cap pause must stay cleared after sibling finishes"
    );
    let evs_d = hd.engine.events().replay_since(seq_d, Some(&rid_d)).unwrap();
    let last_auto_d = evs_d
        .iter()
        .rev()
        .find(|e| e.event_type == "room.auto_chat.state")
        .expect("must emit final room.auto_chat.state");
    assert_eq!(last_auto_d.payload["reason"], "completed");
    assert!(
        last_auto_d.payload.get("paused_reason").is_none(),
        "dismissed cap pause must not emit a second paused_reason event at chain end: {:?}",
        last_auto_d.payload
    );
    hd.engine.shutdown().await;
}

// ---------------------------------------------------------------------------
// 2026-12-16 Arbiter + Shared Claude/Codex Concurrency + Queue Fixes E2E Tests
// ---------------------------------------------------------------------------

struct ScriptedArbiterMock {
    handler: Arc<dyn Fn(&str, &str) -> parley_core::Result<String> + Send + Sync>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl parley_core::arbiter::MockArbiterTransport for ScriptedArbiterMock {
    fn complete<'a>(
        &'a self,
        system_prompt: String,
        user_prompt: String,
        _timeout: Duration,
    ) -> parley_core::arbiter::ArbiterFuture<'a, parley_core::Result<String>> {
        let handler = self.handler.clone();
        let calls = self.calls.clone();
        Box::pin(async move {
            calls
                .lock()
                .unwrap()
                .push((system_prompt.clone(), user_prompt.clone()));
            handler(&system_prompt, &user_prompt)
        })
    }
}

#[tokio::test]
async fn shared_restricted_semaphore_gates_claude_and_codex_leaves_agy_unconstrained_and_arbiter_deadlock_free() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};
    use parley_core::rooms::orchestrator::MAX_CONCURRENT_RESTRICTED_WORKERS;

    assert_eq!(MAX_CONCURRENT_RESTRICTED_WORKERS, 3);
    let tmp = TempDir::new().unwrap();

    let restricted_active = Arc::new(AtomicUsize::new(0));
    let restricted_max = Arc::new(AtomicUsize::new(0));
    let restricted_entered = Arc::new(AtomicUsize::new(0));
    let hold = Arc::new(AtomicBool::new(true));
    let _release_hold = SetBoolOnDrop {
        flag: hold.clone(),
        value: false,
    };

    let ra1 = restricted_active.clone();
    let rm1 = restricted_max.clone();
    let re1 = restricted_entered.clone();
    let h1 = hold.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        let now = ra1.fetch_add(1, Ordering::SeqCst) + 1;
        rm1.fetch_max(now, Ordering::SeqCst);
        re1.fetch_add(1, Ordering::SeqCst);
        while h1.load(Ordering::SeqCst) {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ra1.fetch_sub(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, &format!("sid_c_{idx}"), "claude done"))
    });

    let ra2 = restricted_active.clone();
    let rm2 = restricted_max.clone();
    let re2 = restricted_entered.clone();
    let h2 = hold.clone();
    let codex_fn: ScriptFn = Arc::new(move |req, idx| {
        let now = ra2.fetch_add(1, Ordering::SeqCst) + 1;
        rm2.fetch_max(now, Ordering::SeqCst);
        re2.fetch_add(1, Ordering::SeqCst);
        while h2.load(Ordering::SeqCst) {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ra2.fetch_sub(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Codex, &format!("sid_x_{idx}"), "codex done"))
    });

    let agy_active = Arc::new(AtomicUsize::new(0));
    let agy_max = Arc::new(AtomicUsize::new(0));
    let aa = agy_active.clone();
    let am = agy_max.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, idx| {
        let now = aa.fetch_add(1, Ordering::SeqCst) + 1;
        am.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        aa.fetch_sub(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Agy, &format!("sid_a_{idx}"), "agy free"))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Claude);
        },
        &[],
        claude_fn,
        codex_fn,
        agy_fn,
    );

    let mock_calls = Arc::new(Mutex::new(Vec::new()));
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: mock_calls.clone(),
        handler: Arc::new(|_sys, _usr| {
            Ok(r#"{"action":"single","targets":["agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"Agy handles immediately"}"#.to_string())
        }),
    })));

    let mk_room = |title: &str| {
        h.engine
            .create_room(CreateRoomRequest {
                title: title.to_string(),
                members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
                collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id
    };
    let r1 = mk_room("R1");
    let r2 = mk_room("R2");
    let r3 = mk_room("R3");
    let r4 = mk_room("R4");
    let r5 = mk_room("R5");

    // 1. Saturate all 3 shared worker slots with a MIX of 2 Claude + 1 Codex!
    for (rid, msg) in [
        (&r1, "@Claude slot 1"),
        (&r2, "@Claude slot 2"),
        (&r3, "@Codex slot 3"),
    ] {
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: msg.to_string(),
                collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    for _ in 0..300 {
        if restricted_entered.load(Ordering::SeqCst) == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(restricted_active.load(Ordering::SeqCst), 3);
    assert_eq!(h.engine.restricted_exec_semaphore().available_permits(), 0);
    assert_eq!(
        h.engine.arbiter().arbiter_semaphore().available_permits(),
        1,
        "dedicated 1-permit arbiter semaphore must remain completely independent of 3-worker pool"
    );

    // 2. A 4th Codex turn MUST queue (3/3 Claude+Codex busy) while 4 concurrent Agy turns
    //    AND an Auto-mode arbiter decision run IMMEDIATELY with zero deadlock!
    let r4_codex = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: r4.clone(),
            text: "@Codex fourth restricted".to_string(),
            collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
            ..Default::default()
        })
        .await
        .unwrap();
    let r4_codex_mid = r4_codex.triggered_messages[0].msg_id;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        restricted_max.load(Ordering::SeqCst),
        3,
        "Claude + Codex combined concurrency must never exceed 3"
    );
    let r4_snap = h.engine.get_room_detail(&r4, 10, None).unwrap();
    let r4_msg = r4_snap
        .messages
        .iter()
        .find(|m| m.msg_id == r4_codex_mid)
        .unwrap();
    assert!(
        r4_msg
            .steps
            .iter()
            .any(|s| s.label.contains("Claude/Codex 槽位") && s.label.contains("3/3")),
        "4th Codex turn must display Claude/Codex 3/3 waiting step: {:?}",
        r4_msg.steps
    );

    // Launch 4 concurrent Agy turns across rooms while all 3 Claude+Codex permits are held ->
    // ALL 4 Agy turns run concurrently without blocking!
    let r_auto = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Auto Arbiter Room".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room;
    assert_eq!(
        r_auto.collab_mode,
        parley_core::rooms::RoomCollabMode::Auto,
        "new room must default to RoomCollabMode::Auto when arbiter is enabled"
    );

    let agy_rooms = vec![r1.clone(), r2.clone(), r3.clone(), r5.clone()];
    for rid in &agy_rooms {
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "@Antigravity unconstrained".to_string(),
                collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
                ..Default::default()
            })
            .await
            .unwrap();
    }
    // Also trigger Auto-mode arbiter entry while all 3 worker permits are STILL 0!
    let auto_sent = tokio::time::timeout(
        Duration::from_secs(3),
        h.engine.send_room_message(SendRoomMessageRequest {
            room_id: r_auto.room_id.clone(),
            text: "quick question while workers saturated".to_string(),
            ..Default::default()
        }),
    )
    .await
    .expect("arbiter entry must NEVER deadlock when all 3 Claude+Codex worker slots are saturated")
    .unwrap();
    assert!(
        auto_sent.triggered_messages.is_empty(),
        "Auto arbiter send must return promptly before async decide_entry creates placeholders"
    );
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: r_auto.room_id.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );
    let auto_detail = h
        .engine
        .get_room_detail(&r_auto.room_id, 20, None)
        .unwrap();
    assert!(
        auto_detail
            .messages
            .iter()
            .any(|m| m.sender == RoomSender::Vendor(Vendor::Agy) && m.status == RoomMessageStatus::Done),
        "async Auto arbiter must route to Agy and complete while Claude+Codex slots are saturated: {:?}",
        auto_detail.messages
    );
    assert!(
        agy_max.load(Ordering::SeqCst) >= 2,
        "Antigravity must run freely in parallel while Claude+Codex slots are saturated (max={})",
        agy_max.load(Ordering::SeqCst)
    );

    // Release worker hold -> all rooms settle cleanly and restricted_max stays <= 3!
    hold.store(false, Ordering::SeqCst);
    for rid in [&r1, &r2, &r3, &r4, &r5] {
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 10.0,
                })
                .await
                .unwrap()
                .settled
        );
    }
    assert_eq!(restricted_max.load(Ordering::SeqCst), 3);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn same_vendor_member_lock_wait_emits_info_step_and_updates_on_acquire_and_cancel() {
    let tmp = TempDir::new().unwrap();
    let entered_first = Arc::new(AtomicBool::new(false));
    let hold_first = Arc::new(AtomicBool::new(true));
    let _release_first = SetBoolOnDrop {
        flag: hold_first.clone(),
        value: false,
    };

    let ef = entered_first.clone();
    let hf = hold_first.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        if idx == 0 {
            ef.store(true, Ordering::SeqCst);
            while hf.load(Ordering::SeqCst) {
                if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_ml", &format!("turn {idx}")))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Member Lock Wait Step".to_string(),
            members: vec![Vendor::Claude],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let first = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude first long turn".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let first_mid = first.triggered_messages[0].msg_id;
    for _ in 0..300 {
        if entered_first.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entered_first.load(Ordering::SeqCst));

    // Send turn 2 (will wait on member_lock, then run) and turn 3 (will wait on member_lock, then cancel).
    let second = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude second queued behind first".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let second_mid = second.triggered_messages[0].msg_id;

    let third = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude third cancelled while waiting".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let third_mid = third.triggered_messages[0].msg_id;

    // Wait briefly for both waiting info steps to land in SQLite.
    let expected_wait_label = format!(
        "等待 {} 完成上一轮 #{first_mid}...",
        Vendor::Claude.display_name()
    );
    let mut saw_both_wait_steps = false;
    for _ in 0..200 {
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        let s2 = d
            .messages
            .iter()
            .find(|m| m.msg_id == second_mid)
            .is_some_and(|m| m.steps.iter().any(|s| s.label == expected_wait_label));
        let s3 = d
            .messages
            .iter()
            .find(|m| m.msg_id == third_mid)
            .is_some_and(|m| m.steps.iter().any(|s| s.label == expected_wait_label));
        if s2 && s3 {
            saw_both_wait_steps = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        saw_both_wait_steps,
        "queued same-vendor turns must emit `{expected_wait_label}` while waiting on member_lock"
    );

    // Cancel turn 3 while turn 1 is STILL holding member_lock -> must unblock & update step in place!
    assert!(h.engine.stop_room_message(&rid, third_mid).await.unwrap());
    let mut third_cancelled = false;
    for _ in 0..200 {
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        if let Some(m3) = d.messages.iter().find(|m| m.msg_id == third_mid) {
            if m3.status == RoomMessageStatus::Cancelled {
                assert!(
                    m3.steps.iter().any(|s| s.label.contains("排队已取消")),
                    "cancelled member_lock waiter must update step in place: {:?}",
                    m3.steps
                );
                third_cancelled = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(third_cancelled, "turn 3 must cancel promptly while waiting on member_lock");

    // Release turn 1 -> turn 2 acquires member_lock, updates step in place, and finishes cleanly!
    hold_first.store(false, Ordering::SeqCst);
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap()
            .settled
    );
    let final_detail = h.engine.get_room_detail(&rid, 20, None).unwrap();
    let m2 = final_detail
        .messages
        .iter()
        .find(|m| m.msg_id == second_mid)
        .unwrap();
    assert_eq!(m2.status, RoomMessageStatus::Done);
    assert!(
        m2.steps
            .iter()
            .any(|s| s.label.contains("上一轮已完成，开始执行")),
        "turn 2 waiting step must update in place once acquired: {:?}",
        m2.steps
    );
    let stale_wait_prefix = format!("等待 {} 完成上一轮", Vendor::Claude.display_name());
    assert!(
        !m2.steps.iter().any(|s| s.label.contains(&stale_wait_prefix)),
        "completed turn 2 must not leave stale waiting label in steps: {:?}",
        m2.steps
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn deterministic_queue_refreshes_ceiling_id_and_suppresses_stale_mutual_mention_rework() {
    let tmp = TempDir::new().unwrap();

    // Part 1 (Bug 3): Claude tags BOTH `@Codex` and `@Antigravity` in one message.
    // Codex runs first and emits a distinctive payload; when Agy runs next from the SAME queue,
    // dynamic `ceiling_id` refresh MUST make Codex's freshly finished reply visible to Agy!
    let claude_fn_1: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_c_b3",
                "Plan ready. @Codex verify schema and @Antigravity build UI.",
            ))
        } else {
            Ok(ok_turn(Vendor::Claude, "sid_c_b3", "done"))
        }
    });
    let codex_fn_1: ScriptFn = Arc::new(|_req, _idx| {
        Ok(ok_turn(
            Vendor::Codex,
            "sid_x_b3",
            "CODEX_FRESH_FINDING_42: schema verified with extra field.",
        ))
    });
    let agy_fn_1: ScriptFn = Arc::new(|_req, _idx| {
        Ok(ok_turn(Vendor::Agy, "sid_a_b3", "Agy built UI cleanly."))
    });
    let h1 = make_harness(
        &tmp.path().join("h1"),
        |_| {},
        &[],
        claude_fn_1,
        codex_fn_1,
        agy_fn_1,
    );
    let rid1 = h1
        .engine
        .create_room(CreateRoomRequest {
            title: "Bug 3 Dynamic Ceiling".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(4),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h1.engine, &rid1, "@Claude kick off").await;
    {
        let recs = h1.recorded.lock().unwrap();
        let agy_rec = recs
            .iter()
            .find(|r| r.vendor == Vendor::Agy)
            .expect("Agy must have run from auto-chat queue");
        assert!(
            agy_rec.prompt.contains("CODEX_FRESH_FINDING_42"),
            "queued Agy turn must see Codex's reply that finished while Agy waited! prompt={}",
            agy_rec.prompt
        );
    }
    h1.engine.shutdown().await;

    // Part 2 (Bug 2): Arbiter is Off; parallel batch where Claude finishes FIRST and tags
    // `@Antigravity`, while Antigravity finishes SECOND (fresher!) and tags `@Claude`.
    // Deterministic anti-rework must NOT wake Antigravity again ahead of (or after) Claude;
    // ONLY Claude wakes once with full visibility of both replies!
    let claude_fn_2: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_c_b2",
                "Initial Claude draft, @Antigravity please check.",
            ))
        } else {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_c_b2",
                "Claude reviewed Agy's work; all set.",
            ))
        }
    });
    let agy_fn_2: ScriptFn = Arc::new(|_req, idx| {
        if idx == 0 {
            std::thread::sleep(Duration::from_millis(180));
            Ok(ok_turn(
                Vendor::Agy,
                "sid_a_b2",
                "Agy finished integration later, @Claude please verify.",
            ))
        } else {
            Ok(ok_turn(Vendor::Agy, "sid_a_b2", "UNEXPECTED_REDUNDANT_REWORK"))
        }
    });
    let h2 = make_harness(
        &tmp.path().join("h2"),
        |_| {},
        &[],
        claude_fn_2,
        noop_fn(),
        agy_fn_2,
    );
    let rid2 = h2
        .engine
        .create_room(CreateRoomRequest {
            title: "Bug 2 Mutual Mention".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(4),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h2.engine, &rid2, "@Claude @Antigravity work in parallel").await;
    {
        let recs = h2.recorded.lock().unwrap();
        let claude_count = recs.iter().filter(|r| r.vendor == Vendor::Claude).count();
        let agy_count = recs.iter().filter(|r| r.vendor == Vendor::Agy).count();
        assert_eq!(
            claude_count, 2,
            "Claude must wake ONCE to handle Agy's fresher handoff"
        );
        assert_eq!(
            agy_count, 1,
            "Agy must NOT be redundantly woken by Claude's stale earlier mutual @mention"
        );
        let claude_followup = recs.iter().filter(|r| r.vendor == Vendor::Claude).nth(1).unwrap();
        assert!(claude_followup
            .prompt
            .contains("Agy finished integration later"));
    }
    h2.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_entry_cancel_and_restart_preempts_stale_turn_and_injects_focus_note() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let agy_started = Arc::new(AtomicBool::new(false));
    let agy_saw_cancel = Arc::new(AtomicBool::new(false));

    let as_flag = agy_started.clone();
    let ac_flag = agy_saw_cancel.clone();
    let agy_fn: ScriptFn = Arc::new(move |req, _idx| {
        as_flag.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                ac_flag.store(true, Ordering::SeqCst);
                return Ok(TurnResult {
                    ok: false,
                    exit_code: -1,
                    error: "Cancelled".to_string(),
                    ..Default::default()
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Agy, "sid_agy_stale", "finished stale task"))
    });
    let claude_fn: ScriptFn = Arc::new(|_req, _idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_claude_new",
            "Claude handled redirected request.",
        ))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );

    let arbiter_calls = Arc::new(Mutex::new(Vec::new()));
    let call_counter = Arc::new(AtomicUsize::new(0));
    let cc = call_counter.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: arbiter_calls.clone(),
        handler: Arc::new(move |sys, usr| {
            let n = cc.fetch_add(1, Ordering::SeqCst);
            if sys.contains("handoff") {
                return Ok(r#"{"decision":"done","reason":"完成"}"#.to_string());
            }
            if n == 0 {
                Ok(r#"{"action":"single","targets":["agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"先由 Antigravity 调研"}"#.to_string())
            } else {
                assert!(
                    usr.contains("agy msg#"),
                    "entry snapshot must report running Agy turn to arbiter: {usr}"
                );
                Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"inflight_actions":{"agy":"cancel_and_restart"},"focus_notes":{"claude":"Focus strictly on lock order"},"reason":"用户改变方案，中断旧任务并改由 Claude 处理"}"#.to_string())
            }
        }),
    })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Arbiter Entry CancelAndRestart".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1: Arbiter starts long-running Antigravity task asynchronously.
    let t1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "先用方案 A 调研一下".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        t1.triggered_messages.is_empty(),
        "Auto arbiter send must return promptly before async decide_entry creates placeholders"
    );
    for _ in 0..300 {
        if agy_started.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_started.load(Ordering::SeqCst));
    let stale_agy_msg_id = h
        .engine
        .get_room_detail(&rid, 30, None)
        .unwrap()
        .messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Agy))
        .expect("Agy placeholder created asynchronously after decide_entry")
        .msg_id;

    // Turn 2: User redirects while Agy is still running -> Arbiter returns CancelAndRestart!
    let before_seq = h.engine.events().head_seq();
    let t2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "停，改用方案 B，只分析锁顺序".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(t2.triggered_messages.is_empty());

    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );
    assert!(
        agy_saw_cancel.load(Ordering::SeqCst),
        "CancelAndRestart must immediately cancel the running stale Antigravity turn"
    );

    let detail = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let stale_msg = detail
        .messages
        .iter()
        .find(|m| m.msg_id == stale_agy_msg_id)
        .unwrap();
    assert_eq!(stale_msg.status, RoomMessageStatus::Cancelled);
    assert!(
        stale_msg.steps.iter().any(|s| s.label.contains("裁判中断")),
        "cancelled stale turn must record arbiter preemption step: {:?}",
        stale_msg.steps
    );
    assert!(
        detail.messages.iter().any(|m| {
            m.sender == RoomSender::System
                && m.attachment
                    .as_ref()
                    .is_some_and(|a| a.kind == "arbiter_decision" && a.summary == "entry")
        }),
        "must persist entry arbiter_decision timeline capsule"
    );

    let recs = h.recorded.lock().unwrap();
    let claude_rec = recs.iter().find(|r| r.vendor == Vendor::Claude).unwrap();
    assert!(
        claude_rec
            .prompt
            .contains("[Arbiter focus: Focus strictly on lock order]"),
        "Claude turn must receive arbiter focus_note in L2 delta: {}",
        claude_rec.prompt
    );
    drop(recs);

    let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    let entry_ev = evs
        .iter()
        .find(|e| e.event_type == "room.arbiter.decision" && e.payload["phase"] == "entry")
        .expect("must emit room.arbiter.decision for entry");
    assert_eq!(entry_ev.payload["cancel_vendors"], json!(["agy"]));
    assert_eq!(entry_ev.payload["cancelled_msg_ids"], json!([stale_agy_msg_id]));
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_mid_batch_direct_stop_loss_cancels_running_sibling_on_blocker() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_cancelled = Arc::new(AtomicBool::new(false));

    let claude_fn: ScriptFn = Arc::new(|_req, _idx| {
        std::thread::sleep(Duration::from_millis(60));
        Ok(ok_turn(
            Vendor::Claude,
            "sid_c_sl",
            "无法继续：仓库里没有构建脚本。",
        ))
    });

    let ae = agy_entered.clone();
    let ac = agy_cancelled.clone();
    let agy_fn: ScriptFn = Arc::new(move |req, _idx| {
        ae.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while std::time::Instant::now() < deadline {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                ac.store(true, Ordering::SeqCst);
                return Ok(TurnResult {
                    ok: false,
                    exit_code: -1,
                    error: "Cancelled".to_string(),
                    ..Default::default()
                });
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Ok(ok_turn(Vendor::Agy, "sid_a_sl", "wasted long run"))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );

    let stop_loss_called = Arc::new(AtomicBool::new(false));
    let slc = stop_loss_called.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, usr| {
            if sys.contains("stop-loss") {
                slc.store(true, Ordering::SeqCst);
                assert!(usr.contains("has_choice_block=false"), "snapshot={usr}");
                assert!(usr.contains("agy msg#"), "snapshot={usr}");
                Ok(r#"{"cancel_vendors":["agy"],"reason":"缺少构建脚本，Agy 的验证也做不了"}"#.to_string())
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"并行讨论"}"#.to_string())
            }
        }),
    })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Mid-batch Direct Stop-Loss".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let started = std::time::Instant::now();
    let before_seq = h.engine.events().head_seq();
    let sent = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "讨论一下重构方案".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(sent.triggered_messages.is_empty());

    let settled = h
        .engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 5.0,
        })
        .await
        .unwrap();
    assert!(settled.settled);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "direct stop-loss must cancel running sibling immediately rather than waiting 12s ({:?})",
        started.elapsed()
    );
    assert!(agy_entered.load(Ordering::SeqCst));
    assert!(stop_loss_called.load(Ordering::SeqCst));
    assert!(agy_cancelled.load(Ordering::SeqCst));

    let detail = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let agy_msg = detail
        .messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Agy))
        .unwrap();
    let agy_msg_id = agy_msg.msg_id;
    assert_eq!(agy_msg.status, RoomMessageStatus::Cancelled);
    assert!(
        agy_msg.steps.iter().any(|s| s.label.contains("裁判直接止损")),
        "cancelled sibling must display stop-loss info step: {:?}",
        agy_msg.steps
    );
    assert!(
        detail.messages.iter().any(|m| {
            m.sender == RoomSender::System
                && m.attachment
                    .as_ref()
                    .is_some_and(|a| a.kind == "arbiter_decision" && a.summary == "stop_loss")
        }),
        "must persist stop_loss timeline capsule"
    );

    let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    let sl_ev = evs
        .iter()
        .find(|e| e.event_type == "room.arbiter.decision" && e.payload["phase"] == "stop_loss")
        .expect("must emit room.arbiter.decision for stop_loss");
    assert_eq!(sl_ev.payload["cancel_vendors"], json!(["agy"]));
    assert_eq!(sl_ev.payload["cancelled_msg_ids"], json!([agy_msg_id]));
    h.engine.shutdown().await;
}

const CARD: &str = "我的方案。\n```parley-choices\n{\"questions\":[{\"question\":\"怎么修？\",\"multi\":false,\"options\":[{\"label\":\"A\"},{\"label\":\"B\"}]}]}\n```";

/// 2026-12-22: "我不是说了讨论吗，裁判总是想让我回答问题，没回答完就不让 Antigravity 说话". A choice
/// card holds back edits, not voices: the sibling finishes, the members answer each other read-only,
/// and a card the user has written past is not open any more.
#[tokio::test]
async fn a_choice_card_never_silences_the_other_member() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let claude_turns: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let ct = claude_turns.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, idx| {
        ct.lock().unwrap().push(req.readonly);
        let text = match idx {
            0 => CARD,
            1 => "看过 Antigravity 的意见了，同意先修缓存。",
            _ => "好，按 A 做。",
        };
        Ok(ok_turn(Vendor::Claude, "sid_card_c", text))
    });
    let agy_fn: ScriptFn = Arc::new(|req, _| {
        std::thread::sleep(Duration::from_millis(250));
        assert!(!req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)), "must not be cancelled");
        Ok(ok_turn(Vendor::Agy, "sid_card_a", "我不同意缓存那条。"))
    });
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let handoffs = Arc::new(AtomicUsize::new(0));
    let entries = Arc::new(AtomicUsize::new(0));
    let (hc, ec) = (handoffs.clone(), entries.clone());
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: calls.clone(),
        handler: Arc::new(move |sys, _| {
            Ok(if sys.contains("mid-batch stop-loss") {
                r#"{"cancel_vendors":["agy"],"reason":"等用户选"}"#
            } else if sys.contains("post-batch handoff") {
                match hc.fetch_add(1, Ordering::SeqCst) {
                    0 => r#"{"decision":"handoff","next_vendor":"claude","focus_note":"回应 Antigravity 对缓存的意见","reason":"意见不同"}"#,
                    // Edits have to wait for the card, wherever in this round it was left.
                    1 => r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"开始改"}"#,
                    _ => r#"{"decision":"done","reason":"完成"}"#,
                }
            } else if ec.fetch_add(1, Ordering::SeqCst) == 0 {
                r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"讨论"}"#
            } else {
                r#"{"action":"single","targets":["claude"],"allow_write":true,"inflight_actions":{},"focus_notes":{},"reason":"动手"}"#
            }
            .to_string())
        }),
    })));
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Card".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(0),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "你们两个讨论一下怎么修复吧").await;
    let detail = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let agy = detail.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Agy)).unwrap();
    assert_eq!(agy.status, RoomMessageStatus::Done);
    assert_eq!(*claude_turns.lock().unwrap(), [true, true], "one answer to the peer, read-only, no edits");
    assert_eq!(handoffs.load(Ordering::SeqCst), 2);
    assert!(
        !detail.messages.iter().any(|m| m.content_md.contains("等待用户确认")),
        "the member's card already asks; no second notice"
    );
    assert!(!calls.lock().unwrap().iter().any(|(sys, _)| sys.contains("mid-batch stop-loss")));

    // The user writes on without touching the card: it counts as settled, edits may start.
    send_and_wait(&h.engine, &rid, "就按 A 改").await;
    assert_eq!(*claude_turns.lock().unwrap(), [true, true, false]);
    let last_handoff = calls.lock().unwrap().iter().rev().find(|(s, _)| s.contains("post-batch handoff")).unwrap().1.clone();
    assert!(!last_handoff.contains("HAS_CHOICE_BLOCK"), "{last_handoff}");
    h.engine.shutdown().await;
}

/// In a relay that writes, the legs after a choice card still speak, but read-only.
#[tokio::test]
async fn a_choice_card_turns_the_remaining_relay_legs_read_only() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let agy_turn: Arc<Mutex<Option<(bool, String)>>> = Arc::new(Mutex::new(None));
    let at = agy_turn.clone();
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
        },
        &[],
        Arc::new(|_, _| Ok(ok_turn(Vendor::Claude, "sid_leg_c", CARD))),
        noop_fn(),
        Arc::new(move |req, _| {
            *at.lock().unwrap() = Some((req.readonly, req.prompt.clone()));
            Ok(ok_turn(Vendor::Agy, "sid_leg_a", "复查完了，选 B 更稳。"))
        }),
    );
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(|sys, _| {
            Ok(if sys.contains("post-batch handoff") {
                r#"{"decision":"ask_user","reason":"等用户选"}"#
            } else {
                r#"{"action":"sequential_dev","targets":["claude","agy"],"allow_write":true,"inflight_actions":{},"focus_notes":{"agy":"跑全量测试"},"reason":"接力"}"#
            }
            .to_string())
        }),
    })));
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Legs".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "删掉群聊，改完互相检查").await;
    let (readonly, prompt) = agy_turn.lock().unwrap().clone().expect("Antigravity must get its turn");
    assert!(readonly);
    assert!(prompt.contains("Do not edit files in this turn") && prompt.contains("跑全量测试"), "{prompt}");
    let detail = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let agy = detail.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Agy)).unwrap();
    assert_eq!((agy.status, agy.mode), (RoomMessageStatus::Done, RoomTurnMode::Readonly));
    h.engine.shutdown().await;
}

/// Antigravity can think a whole turn through and then write nothing. It is asked once more, in the
/// same session; a second empty reply is not chased any further.
#[tokio::test]
async fn an_empty_antigravity_reply_is_asked_for_once_more() {
    for second in ["补上的正文", ""] {
        let tmp = TempDir::new().unwrap();
        let turns: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let t = turns.clone();
        let h = make_harness(
            tmp.path(),
            |_| {},
            &[],
            noop_fn(),
            noop_fn(),
            Arc::new(move |req, idx| {
                t.lock().unwrap().push((req.session_id.clone(), req.prompt.clone()));
                Ok(ok_turn(Vendor::Agy, "sid_empty", if idx == 0 { "\n" } else { second }))
            }),
        );
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Empty".to_string(),
                members: vec![Vendor::Agy],
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        send_and_wait(&h.engine, &rid, "你怎么看？").await;
        let turns = turns.lock().unwrap().clone();
        assert_eq!(turns.len(), 2, "{turns:?}");
        assert_eq!(turns[1].0, "sid_empty");
        assert!(turns[1].1.contains("without any visible text") && !turns[1].1.contains("你怎么看"));
        let detail = h.engine.get_room_detail(&rid, 10, None).unwrap();
        let agy = detail.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Agy)).unwrap();
        assert_eq!((agy.status, agy.content_md.as_str()), (RoomMessageStatus::Done, second));
        assert_eq!((agy.input_tokens, agy.output_tokens), (200, 80), "both attempts are counted");
        assert!(agy.steps.iter().any(|s| s.label == "没有写出正文，已让它补写"));
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn arbiter_handoff_anti_rework_focus_note_and_hard_claude_quota_guardrail() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();

    // Case A: Anti-rework — siblings mutually @mention each other, arbiter returns `done`,
    // suppressing redundant re-runs cleanly!
    let claude_a: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(Vendor::Claude, "sid_ca", "Done on my side @Antigravity"))
    });
    let agy_a: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(Vendor::Agy, "sid_aa", "Already verified @Claude"))
    });
    let h_a = make_harness(
        &tmp.path().join("case_a"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_a,
        noop_fn(),
        agy_a,
    );
    h_a.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(|sys, _| {
            if sys.contains("handoff") {
                Ok(r#"{"decision":"done","reason":"双方已互相完成，跳过重复互聊"}"#.to_string())
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"并行讨论"}"#.to_string())
            }
        }),
    })));
    let rid_a = h_a
        .engine
        .create_room(CreateRoomRequest {
            title: "Anti-Rework Done".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h_a.engine, &rid_a, "各自给出结论").await;
    assert_eq!(
        h_a.recorded.lock().unwrap().len(),
        2,
        "arbiter `done` must suppress redundant mutual-@ follow-up turns"
    );
    h_a.engine.shutdown().await;

    // Case B: Handoff passes sharp `focus_note` in L2 delta + sees all prior sibling replies!
    let claude_b: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(Vendor::Claude, "sid_cb", "Claude architecture draft"))
    });
    let agy_b: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(Vendor::Agy, "sid_ab", "AGY_KEY_INSIGHT_99"))
    });
    let codex_b: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(Vendor::Codex, "sid_xb", "Codex audit passed"))
    });
    let h_b = make_harness(
        &tmp.path().join("case_b"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_b,
        codex_b,
        agy_b,
    );
    let handoff_round = Arc::new(AtomicUsize::new(0));
    let hr = handoff_round.clone();
    h_b.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, _| {
            if sys.contains("handoff") {
                if hr.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(r#"{"decision":"handoff","next_vendor":"codex","focus_note":"Audit lock order only; do not repeat summary","reason":"交给 Codex 终审"}"#.to_string())
                } else {
                    Ok(r#"{"decision":"done","reason":"审计完成"}"#.to_string())
                }
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"先由 Claude 与 Agy 讨论"}"#.to_string())
            }
        }),
    })));
    let rid_b = h_b
        .engine
        .create_room(CreateRoomRequest {
            title: "Handoff Focus Note".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h_b.engine, &rid_b, "设计并发架构").await;
    {
        let recs = h_b.recorded.lock().unwrap();
        let codex_rec = recs
            .iter()
            .find(|r| r.vendor == Vendor::Codex)
            .expect("Codex must run via arbiter handoff");
        assert!(
            codex_rec
                .prompt
                .contains("[Arbiter focus: Audit lock order only; do not repeat summary]"),
            "handoff focus_note must reach Codex L2 delta: {}",
            codex_rec.prompt
        );
        assert!(
            codex_rec.prompt.contains("AGY_KEY_INSIGHT_99"),
            "handoff turn must see latest completed sibling reply via refreshed ceiling_id"
        );
    }
    h_b.engine.shutdown().await;

    // Case C: Hard 90% Claude 5h quota brake CANNOT be bypassed by arbiter!
    let claude_calls_c = Arc::new(AtomicUsize::new(0));
    let ccc = claude_calls_c.clone();
    let claude_c: ScriptFn = Arc::new(move |_req, _| {
        ccc.fetch_add(1, Ordering::SeqCst);
        Ok(quota_turn("sid_cc", "Claude hit 93% @Antigravity", 0.93))
    });
    let agy_c: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(Vendor::Agy, "sid_ac", "Agy done @Claude please continue"))
    });
    let h_c = make_harness(
        &tmp.path().join("case_c"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_c,
        noop_fn(),
        agy_c,
    );
    h_c.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(|sys, usr| {
            if sys.contains("handoff") {
                assert!(
                    usr.contains("Blocked vendors (cannot select): claude"),
                    "blocked_vendors must advertise Claude quota brake to arbiter: {usr}"
                );
                // Intentionally try to hand off to Claude anyway — code guardrail MUST block it!
                Ok(r#"{"decision":"handoff","next_vendor":"claude","focus_note":"try bypass","reason":"attempt claude"}"#.to_string())
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"并行"}"#.to_string())
            }
        }),
    })));
    let rid_c = h_c
        .engine
        .create_room(CreateRoomRequest {
            title: "Quota Guardrail".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h_c.engine, &rid_c, "继续").await;
    assert_eq!(
        claude_calls_c.load(Ordering::SeqCst),
        1,
        "hard 90% Claude quota brake must NEVER be bypassed by arbiter handoff"
    );
    assert!(
        h_c.engine.quota_pauses().contains_key(&rid_c),
        "quota pause must be recorded when Claude handoff is blocked at >=90%"
    );
    h_c.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_mid_batch_stop_loss_does_not_clobber_lower_id_surviving_sibling_handoff() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};
    let tmp = TempDir::new().unwrap();
    let codex_entered = Arc::new(AtomicBool::new(false));
    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_stopped = Arc::new(AtomicBool::new(false));
    let codex_calls = Arc::new(AtomicUsize::new(0));
    let handoff_calls = Arc::new(AtomicUsize::new(0));
    let handoff_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    // Placeholders are created in target order: Claude (#2), Codex (#3), Agy (#4).
    // Claude (#2, lower ID) finishes first with a non-choice explicit blocker once Codex & Agy
    // are both active. Arbiter stop-loss cancels ONLY Agy (#4, higher ID!).
    // Regression: cancelling higher-ID Agy #4 must NOT raise room-wide `stopped_through` and
    // clobber lower-ID surviving siblings Claude #2 and Codex #3 from post-batch `decide_handoff`.
    let ce1 = codex_entered.clone();
    let ae1 = agy_entered.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, _idx| {
        for _ in 0..300 {
            if ce1.load(Ordering::SeqCst) && ae1.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(
            Vendor::Claude,
            "sid_sl_c",
            "Blocked pending backend schema audit; cannot proceed on frontend yet @Codex.",
        ))
    });

    let ce2 = codex_entered.clone();
    let as2 = agy_stopped.clone();
    let cc2 = codex_calls.clone();
    let codex_fn: ScriptFn = Arc::new(move |req, idx| {
        cc2.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            ce2.store(true, Ordering::SeqCst);
            for _ in 0..400 {
                if as2.load(Ordering::SeqCst)
                    || req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(ok_turn(
                Vendor::Codex,
                "sid_sl_x",
                "Codex initial audit complete; ready for follow-up.",
            ))
        } else {
            Ok(ok_turn(
                Vendor::Codex,
                "sid_sl_x",
                "Codex handoff follow-up verified schema.",
            ))
        }
    });

    let ae2 = agy_entered.clone();
    let as3 = agy_stopped.clone();
    let agy_fn: ScriptFn = Arc::new(move |req, _idx| {
        ae2.store(true, Ordering::SeqCst);
        for _ in 0..400 {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                as3.store(true, Ordering::SeqCst);
                return Ok(TurnResult {
                    ok: false,
                    error: "cancelled by stop-loss".to_string(),
                    ..Default::default()
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Agy, "sid_sl_a", "Agy should have been cancelled"))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_fn,
        codex_fn,
        agy_fn,
    );

    let hc = handoff_calls.clone();
    let hp = handoff_prompts.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, usr| {
            if sys.contains("stop-loss") {
                Ok(r#"{"cancel_vendors":["agy"],"reason":"Agy frontend draft invalidated by Claude blocker; keep Codex backend audit"}"#.to_string())
            } else if sys.contains("handoff") {
                let n = hc.fetch_add(1, Ordering::SeqCst);
                hp.lock().unwrap().push(usr.to_string());
                if n == 0 {
                    Ok(r#"{"decision":"handoff","next_vendor":"codex","focus_note":"Verify schema after Claude blocker","reason":"Surviving lower-ID siblings hand off to Codex"}"#.to_string())
                } else {
                    Ok(r#"{"decision":"done","next_vendor":null,"focus_note":"","reason":"All verified"}"#.to_string())
                }
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","codex","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"三方并行"}"#.to_string())
            }
        }),
    })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Stop-Loss Surviving Sibling Handoff".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "评估迁移方案并检查风险").await;

    assert!(
        agy_stopped.load(Ordering::SeqCst),
        "higher-ID Agy sibling must be cancelled immediately by stop-loss"
    );
    assert!(
        handoff_calls.load(Ordering::SeqCst) >= 1,
        "post-batch decide_handoff MUST still run for lower-ID surviving siblings after higher-ID stop-loss"
    );
    assert_eq!(
        codex_calls.load(Ordering::SeqCst),
        2,
        "Codex must run its initial surviving turn AND the post-batch handoff turn"
    );

    let first_handoff_prompt = &handoff_prompts.lock().unwrap()[0];
    let batch_section = first_handoff_prompt
        .split("Earlier context:")
        .next()
        .unwrap_or(first_handoff_prompt);
    assert!(
        batch_section.contains("claude (readonly/done)")
            && batch_section.contains("codex (readonly/done)")
            && !batch_section.contains("agy (")
            && !first_handoff_prompt.contains("Agy should have been cancelled"),
        "handoff snapshot must contain surviving lower-ID siblings and exclude stop-loss cancelled Agy: {first_handoff_prompt}"
    );

    let codex_second_prompt = h
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.vendor == Vendor::Codex)
        .nth(1)
        .expect("Codex handoff turn recorded")
        .prompt
        .clone();
    assert!(
        codex_second_prompt.contains("[Arbiter focus: Verify schema after Claude blocker]"),
        "handoff focus_note must reach Codex follow-up turn: {codex_second_prompt}"
    );

    let detail = h.engine.get_room_detail(&rid, 40, None).unwrap();
    let agy_msg = detail
        .messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Agy))
        .expect("Agy message must exist");
    assert_eq!(agy_msg.status, RoomMessageStatus::Cancelled);
    assert!(
        agy_msg
            .steps
            .iter()
            .any(|s| s.label.contains("裁判直接止损：已取消当前回合")),
        "cancelled Agy turn must carry stop-loss card step: {:?}",
        agy_msg.steps
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_async_decide_entry_nonblocking_cancellable_and_delete_safe() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    struct SlowCancelTrackingArbiter {
        entered: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
        delay: Duration,
    }

    impl parley_core::arbiter::MockArbiterTransport for SlowCancelTrackingArbiter {
        fn complete<'a>(
            &'a self,
            _system_prompt: String,
            _user_prompt: String,
            _timeout: Duration,
        ) -> parley_core::arbiter::ArbiterFuture<'a, parley_core::Result<String>> {
            let entered = self.entered.clone();
            let dropped = self.dropped.clone();
            let delay = self.delay;
            Box::pin(async move {
                struct DropFlag(Arc<AtomicBool>);
                impl Drop for DropFlag {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _guard = DropFlag(dropped);
                entered.store(true, Ordering::SeqCst);
                tokio::time::sleep(delay).await;
                Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"slow"}"#.to_string())
            })
        }
    }

    let tmp = TempDir::new().unwrap();
    let claude_calls = Arc::new(AtomicUsize::new(0));
    let cc = claude_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, _| {
        cc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, "sid_async_c", "should not run"))
    });
    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_fn,
        noop_fn(),
        noop_fn(),
    );

    let entered = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    h.engine
        .arbiter()
        .set_mock_transport(Some(Arc::new(SlowCancelTrackingArbiter {
            entered: entered.clone(),
            dropped: dropped.clone(),
            delay: Duration::from_secs(10),
        })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Async Decide Entry".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let before_seq = h.engine.events().head_seq();
    let send_started = std::time::Instant::now();
    let sent = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "立即返回不要阻塞".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        send_started.elapsed() < Duration::from_millis(500),
        "send_room_message must NOT block on 10s decide_entry ({:?})",
        send_started.elapsed()
    );
    assert!(
        sent.triggered_messages.is_empty(),
        "async Auto send must return empty triggered_messages immediately"
    );

    // Wait until async decide_entry is actually in flight.
    for _ in 0..200 {
        if entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(entered.load(Ordering::SeqCst));

    // Room must report active_run_count >= 1 while routing, and `phase: "routing"` event emitted.
    let detail_during = h.engine.get_room_detail(&rid, 20, None).unwrap();
    assert!(
        detail_during.room.active_run_count >= 1,
        "room.active_run_count must be >= 1 while decide_entry is routing"
    );
    let evs_mid = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    assert!(
        evs_mid.iter().any(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "routing"
                && e.payload["active"] == true
                && e.payload["user_msg_id"] == sent.user_message.msg_id
        }),
        "must emit room.arbiter.decision with phase=routing immediately: {evs_mid:?}"
    );

    // Calling stop_room while decide_entry is in flight must immediately cancel it!
    let stop_started = std::time::Instant::now();
    let cancelled = h.engine.stop_room(&rid).await.unwrap();
    assert!(
        cancelled >= 1,
        "stop_room must cancel in-flight decide_entry and return >= 1 (got {cancelled})"
    );
    let settled = h
        .engine
        .wait_for_room(RoomWaitRequest {
            room_id: rid.clone(),
            timeout_sec: 3.0,
        })
        .await
        .unwrap();
    assert!(settled.settled);
    assert!(
        stop_started.elapsed() < Duration::from_secs(2),
        "stop_room must cancel decide_entry promptly ({:?})",
        stop_started.elapsed()
    );
    assert!(dropped.load(Ordering::SeqCst), "decide_entry future must be dropped on stop");
    assert_eq!(
        claude_calls.load(Ordering::SeqCst),
        0,
        "cancelled decide_entry must NOT launch any vendor turn"
    );

    let evs_after = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    assert!(
        evs_after.iter().any(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "routing_cancelled"
                && e.payload["active"] == false
        }),
        "must emit phase=routing_cancelled when stopped mid-routing: {evs_after:?}"
    );

    // Also verify delete_room while decide_entry is in flight completes cleanly & fast.
    entered.store(false, Ordering::SeqCst);
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "马上删除这个房间".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let del_started = std::time::Instant::now();
    let del_res = h.engine.delete_room(&rid).await.unwrap();
    assert!(del_res.deleted);
    assert!(
        del_started.elapsed() < Duration::from_secs(2),
        "delete_room must cancel in-flight decide_entry promptly ({:?})",
        del_started.elapsed()
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_handoff_blocked_target_triggers_exact_quota_pause_without_mention_and_no_false_positive() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();

    // Case 1 (No false negative): Claude >= 90%, Agy replies WITHOUT literal `@Claude`,
    // arbiter chooses `{"decision":"handoff","next_vendor":"claude"}` -> blocked_target=Some(Claude)
    // -> MUST record quota_pause & emit `paused_reason: "claude_quota"`!
    let claude_1: ScriptFn = Arc::new(|_req, _| {
        Ok(quota_turn("sid_q1_c", "Initial draft complete.", 0.94))
    });
    let agy_1: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(
            Vendor::Agy,
            "sid_q1_a",
            "Reviewed implementation without literal at-mention.",
        ))
    });
    let h1 = make_harness(
        &tmp.path().join("no_fn"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_1,
        noop_fn(),
        agy_1,
    );
    h1.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(|sys, _| {
            if sys.contains("handoff") {
                Ok(r#"{"decision":"handoff","next_vendor":"claude","reason":"needs claude follow-up"}"#.to_string())
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"parallel"}"#.to_string())
            }
        }),
    })));
    let rid1 = h1
        .engine
        .create_room(CreateRoomRequest {
            title: "Blocked Target Exact Pause".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let before_seq = h1.engine.events().head_seq();
    send_and_wait(&h1.engine, &rid1, "开始评审").await;
    assert!(
        h1.engine.quota_pauses().contains_key(&rid1),
        "blocked_target=Claude MUST record quota_pause even when peer reply lacks literal @Claude"
    );
    let evs1 = h1.engine.events().replay_since(before_seq, Some(&rid1)).unwrap();
    assert!(
        evs1.iter().any(|e| {
            e.event_type == "room.auto_chat.state" && e.payload["paused_reason"] == "claude_quota"
        }),
        "must emit paused_reason=claude_quota: {evs1:?}"
    );
    h1.engine.shutdown().await;

    // Case 2 (No false positive): Claude >= 90%, Agy reply mentions `@Claude`,
    // arbiter legitimately chooses `{"decision":"done"}` -> blocked_target=None
    // -> MUST NOT fire bogus quota_pause!
    let claude_2: ScriptFn = Arc::new(|_req, _| {
        Ok(quota_turn("sid_q2_c", "Initial draft complete.", 0.94))
    });
    let agy_2: ScriptFn = Arc::new(|_req, _| {
        Ok(ok_turn(
            Vendor::Agy,
            "sid_q2_a",
            "Thanks @Claude, everything looks great, nothing more needed.",
        ))
    });
    let h2 = make_harness(
        &tmp.path().join("no_fp"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_2,
        noop_fn(),
        agy_2,
    );
    h2.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(|sys, _| {
            if sys.contains("handoff") {
                Ok(r#"{"decision":"done","reason":"Already complete; no further turns needed"}"#.to_string())
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"parallel"}"#.to_string())
            }
        }),
    })));
    let rid2 = h2
        .engine
        .create_room(CreateRoomRequest {
            title: "Done Does Not False Pause".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h2.engine, &rid2, "确认收尾").await;
    assert!(
        !h2.engine.quota_pauses().contains_key(&rid2),
        "arbiter choosing Done must NOT falsely trigger quota_pause just because text mentioned @Claude"
    );
    h2.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_auto_mode_preserves_explicit_targets_and_exempts_from_keep_and_skip() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let claude_calls = Arc::new(AtomicUsize::new(0));
    let codex_calls = Arc::new(AtomicUsize::new(0));
    let cc = claude_calls.clone();
    let xc = codex_calls.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, _| {
        cc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, "sid_et_c", "claude"))
    });
    let codex_fn: ScriptFn = Arc::new(move |_req, _| {
        xc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Codex, "sid_et_x", "codex handled explicit mention"))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_fn,
        codex_fn,
        noop_fn(),
    );

    // Mock arbiter deliberately tries to reroute `@Codex` to `claude` AND `keep_and_skip` codex!
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(|sys, _| {
            if sys.contains("handoff") {
                Ok(r#"{"decision":"done","reason":"done"}"#.to_string())
            } else {
                Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"inflight_actions":{"codex":"keep_and_skip"},"focus_notes":{},"reason":"misrouted"}"#.to_string())
            }
        }),
    })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Explicit Targets Preserved".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "@Codex 帮我看下这段逻辑").await;
    assert_eq!(
        codex_calls.load(Ordering::SeqCst),
        1,
        "explicit @Codex MUST run in Auto mode even if arbiter tries to reroute or keep_and_skip"
    );
    assert_eq!(
        claude_calls.load(Ordering::SeqCst),
        0,
        "unmentioned Claude must NOT override explicit @Codex target"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_manual_collab_mode_isolated_from_stop_loss_and_handoff() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let agy_entered = Arc::new(AtomicBool::new(false));
    let ae = agy_entered.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, _| {
        for _ in 0..200 {
            if ae.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(ok_turn(
            Vendor::Claude,
            "sid_man_c",
            "Need choice:\n```parley-choices\n{\"questions\":[{\"question\":\"Pick?\",\"multi\":false,\"options\":[{\"label\":\"A\"},{\"label\":\"B\"}]}]}\n```",
        ))
    });
    let ae2 = agy_entered.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, _| {
        ae2.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        Ok(ok_turn(Vendor::Agy, "sid_man_a", "Agy finished normally"))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );

    let arbiter_calls = Arc::new(Mutex::new(Vec::new()));
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: arbiter_calls.clone(),
        handler: Arc::new(|_, _| {
            panic!("arbiter must NEVER be invoked for a manually set Discuss room");
        }),
    })));

    // Room is explicitly set to manual `Discuss` even though global arbiter is enabled!
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Manual Discuss Isolated".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    send_and_wait(&h.engine, &rid, "各自给出看法").await;
    assert!(
        arbiter_calls.lock().unwrap().is_empty(),
        "manual Discuss room must invoke arbiter 0 times (no entry, no stop_loss, no handoff)"
    );
    let detail = h.engine.get_room_detail(&rid, 20, None).unwrap();
    let agy_msg = detail
        .messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Agy))
        .unwrap();
    assert_eq!(agy_msg.status, RoomMessageStatus::Done);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn last_seen_msg_id_clamps_to_min_inflight_sibling_preventing_skipped_messages() {
    let tmp = TempDir::new().unwrap();
    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_release = Arc::new(AtomicBool::new(false));
    let ae = agy_entered.clone();
    let ar = agy_release.clone();

    let agy_fn: ScriptFn = Arc::new(move |_req, _| {
        ae.store(true, Ordering::SeqCst);
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while !ar.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(
            Vendor::Agy,
            "sid_lsc_a",
            "AGY_EARLY_OUT_OF_ORDER_MARKER_777",
        ))
    });
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_lsc_c",
            &format!("Claude turn {idx} ok"),
        ))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Cursor Clamp Inflight".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Seed Claude's native session first so Turn 2 and Turn 3 are resumed turns.
    send_and_wait(&h.engine, &rid, "@Claude seed session").await;

    // Turn 1: Start slow Agy (#lower msg_id) that remains Streaming while Turn 2 runs.
    let _t1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity slow early work".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if agy_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_entered.load(Ordering::SeqCst));

    // Turn 2: Send User message #higher to @Claude while Agy is STILL Streaming!
    let t2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude quick question while Agy streams".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let claude_t2_mid = t2.triggered_messages[0].msg_id;
    // Wait specifically for Claude Turn 2 to finish Done while Agy is still blocked.
    for _ in 0..300 {
        let m = h
            .engine
            .get_room_detail(&rid, 30, None)
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.msg_id == claude_t2_mid)
            .unwrap();
        if m.status == RoomMessageStatus::Done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Now release Agy so its lower-ID message completes Done AFTER Claude Turn 2 finished.
    agy_release.store(true, Ordering::SeqCst);
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );

    // Turn 3: Resumed Claude turn MUST see Agy's earlier reply (not skipped by last_seen_msg_id)!
    send_and_wait(&h.engine, &rid, "@Claude now summarize everything").await;
    let recs = h.recorded.lock().unwrap();
    let claude_t3 = recs
        .iter()
        .filter(|r| r.vendor == Vendor::Claude)
        .last()
        .expect("Claude Turn 3 recorded");
    assert!(
        claude_t3.prompt.contains("AGY_EARLY_OUT_OF_ORDER_MARKER_777"),
        "resumed Claude Turn 3 must see earlier out-of-order Agy reply (clamped last_seen_msg_id): {}",
        claude_t3.prompt
    );
    drop(recs);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_cancel_and_restart_no_room_fence_and_keep_and_queue_preserves_serial_initial() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();

    // Part A: `CancelAndRestart` targeting higher-ID `Agy` must NOT raise room-wide `stopped_through`
    // over lower-ID kept sibling `Claude` (and `Claude` completes Done cleanly).
    let claude_entered = Arc::new(AtomicBool::new(false));
    let claude_release = Arc::new(AtomicBool::new(false));
    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_cancelled = Arc::new(AtomicBool::new(false));

    let ce = claude_entered.clone();
    let cr = claude_release.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        if idx == 0 {
            ce.store(true, Ordering::SeqCst);
            let dl = std::time::Instant::now() + Duration::from_secs(10);
            while !cr.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_cr_c", "Claude kept sibling finished"))
    });

    let codex_calls = Arc::new(AtomicUsize::new(0));
    let xc = codex_calls.clone();
    let codex_fn: ScriptFn = Arc::new(move |_req, idx| {
        xc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Codex, "sid_cr_x", &format!("Codex step {idx} done")))
    });

    let ae = agy_entered.clone();
    let ac = agy_cancelled.clone();
    let agy_fn: ScriptFn = Arc::new(move |req, _| {
        ae.store(true, Ordering::SeqCst);
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < dl {
            if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                ac.store(true, Ordering::SeqCst);
                return Ok(TurnResult {
                    ok: false,
                    exit_code: -1,
                    error: "Cancelled".to_string(),
                    ..Default::default()
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Agy, "sid_cr_a", "stale agy"))
    });

    let h = make_harness(
        &tmp.path().join("part_a"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_fn,
        codex_fn,
        agy_fn,
    );
    let call_n = Arc::new(AtomicUsize::new(0));
    let cn = call_n.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, _| {
            if sys.contains("handoff") {
                return Ok(r#"{"decision":"done","reason":"done"}"#.to_string());
            }
            if cn.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"parallel"}"#.to_string())
            } else {
                // Cancel ONLY Agy (higher msg_id), Keep Claude (lower msg_id)!
                Ok(r#"{"action":"single","targets":["codex"],"allow_write":false,"inflight_actions":{"agy":"cancel_and_restart","claude":"keep_and_queue"},"focus_notes":{},"reason":"cancel agy only"}"#.to_string())
            }
        }),
    })));
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "CancelAndRestart Per-Msg Fence".to_string(),
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "turn 1".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if claude_entered.load(Ordering::SeqCst) && agy_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(claude_entered.load(Ordering::SeqCst) && agy_entered.load(Ordering::SeqCst));

    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "turn 2 cancel only agy".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if agy_cancelled.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_cancelled.load(Ordering::SeqCst));
    claude_release.store(true, Ordering::SeqCst);
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );
    let detail = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let claude_m = detail
        .messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap();
    assert_eq!(claude_m.status, RoomMessageStatus::Done);
    h.engine.shutdown().await;

    // Part B: `KeepAndQueue` during `SequentialDev` (`serial_initial`) must NOT falsely report
    // unstarted queued `Codex` as in-flight AND must NOT cancel queued `Codex` via `generation`!
    let c2_entered = Arc::new(AtomicBool::new(false));
    let c2_release = Arc::new(AtomicBool::new(false));
    let c2e = c2_entered.clone();
    let c2r = c2_release.clone();
    let claude_b: ScriptFn = Arc::new(move |_req, idx| {
        if idx == 0 {
            c2e.store(true, Ordering::SeqCst);
            let dl = std::time::Instant::now() + Duration::from_secs(10);
            while !c2r.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_ser_c", "Claude serial step done"))
    });
    let codex_b_calls = Arc::new(AtomicUsize::new(0));
    let codex_started_early = Arc::new(AtomicBool::new(false));
    let xbc = codex_b_calls.clone();
    let cse = codex_started_early.clone();
    let c2r_check = c2_release.clone();
    let codex_b: ScriptFn = Arc::new(move |_req, _| {
        if !c2r_check.load(Ordering::SeqCst) {
            cse.store(true, Ordering::SeqCst);
        }
        xbc.fetch_add(1, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Codex, "sid_ser_x", "Codex serial step 2 done"))
    });
    let agy_b: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "sid_ser_a", "Agy turn 2 done")));

    let serial_ws = tmp.path().join("part_b_ws");
    std::fs::create_dir_all(&serial_ws).unwrap();
    let hb = make_harness(
        &tmp.path().join("part_b"),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_b,
        codex_b,
        agy_b,
    );
    let saw_claude_inflight = Arc::new(AtomicBool::new(false));
    let saw_codex_inflight = Arc::new(AtomicBool::new(false));
    let scli = saw_claude_inflight.clone();
    let sci = saw_codex_inflight.clone();
    let b_call_n = Arc::new(AtomicUsize::new(0));
    let bcn = b_call_n.clone();
    hb.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, usr| {
            if sys.contains("handoff") {
                return Ok(r#"{"decision":"done","reason":"done"}"#.to_string());
            }
            if bcn.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(r#"{"action":"sequential_dev","targets":["claude","codex"],"allow_write":true,"inflight_actions":{},"focus_notes":{},"reason":"serial"}"#.to_string())
            } else {
                if usr.contains("claude msg#") {
                    scli.store(true, Ordering::SeqCst);
                }
                if usr.contains("codex msg#") {
                    sci.store(true, Ordering::SeqCst);
                }
                Ok(r#"{"action":"single","targets":["agy"],"allow_write":false,"inflight_actions":{"claude":"keep_and_queue"},"focus_notes":{},"reason":"keep serial running"}"#.to_string())
            }
        }),
    })));
    let rid_b = hb
        .engine
        .create_room(CreateRoomRequest {
            title: "KeepAndQueue Serial Preserved".to_string(),
            repo_path: serial_ws.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: true,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let _ = hb
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_b.clone(),
            text: "顺序改代码".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if c2_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(c2_entered.load(Ordering::SeqCst));

    // Send Turn 2 while Claude is running and Codex is still queued (unstarted) in serial_initial.
    let _ = hb
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid_b.clone(),
            text: "顺便让 Antigravity 查个文档".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    // Give Turn 2's decide_entry a moment to run and bump generation.
    for _ in 0..200 {
        if b_call_n.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    c2_release.store(true, Ordering::SeqCst);
    assert!(
        hb.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid_b.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );
    assert!(
        !codex_started_early.load(Ordering::SeqCst),
        "SequentialDev serial_initial must keep Codex queued until Claude finishes"
    );
    assert!(
        saw_claude_inflight.load(Ordering::SeqCst),
        "running Claude turn must be reported in Turn 2 inflight_turns"
    );
    assert!(
        !saw_codex_inflight.load(Ordering::SeqCst),
        "unstarted queued serial_initial Codex placeholder must NOT be reported in inflight_turns"
    );
    assert_eq!(
        codex_b_calls.load(Ordering::SeqCst),
        1,
        "queued serial_initial Codex placeholder must NOT be cancelled when KeepAndQueue bumps generation"
    );
    hb.engine.shutdown().await;
}

#[tokio::test]
async fn direct_parallel_dev_and_readonly_mutually_exclude_preventing_file_deletion() {
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("plain_shared");
    std::fs::create_dir_all(&folder).unwrap();

    let writer_entered = Arc::new(AtomicBool::new(false));
    let ro_entered_while_writing = Arc::new(AtomicBool::new(false));
    let writer_active = Arc::new(AtomicBool::new(false));

    let we = writer_entered.clone();
    let wa = writer_active.clone();
    let claude_fn: ScriptFn = Arc::new(move |req, _| {
        wa.store(true, Ordering::SeqCst);
        we.store(true, Ordering::SeqCst);
        std::fs::write(req.cwd.join("parallel_work.txt"), "important user work").unwrap();
        std::thread::sleep(Duration::from_millis(200));
        wa.store(false, Ordering::SeqCst);
        Ok(ok_turn(Vendor::Claude, "sid_pd_c", "Claude wrote parallel_work.txt"))
    });

    let wa2 = writer_active.clone();
    let rew = ro_entered_while_writing.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, _| {
        if wa2.load(Ordering::SeqCst) {
            rew.store(true, Ordering::SeqCst);
        }
        Ok(ok_turn(Vendor::Agy, "sid_pd_a", "Agy readonly inspection done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Plain Folder ParallelDev vs Readonly".to_string(),
            repo_path: folder.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Start ParallelDev write turn (acquires FolderLockMode::ParallelWriteShared).
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude implement feature".to_string(),
            collab_mode: Some(parley_core::rooms::RoomCollabMode::ParallelDev),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if writer_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(writer_entered.load(Ordering::SeqCst));

    // Immediately fire a Readonly Discuss turn on the same folder while ParallelDev writer runs!
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity inspect folder".to_string(),
            collab_mode: Some(parley_core::rooms::RoomCollabMode::Discuss),
            ..Default::default()
        })
        .await
        .unwrap();

    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );
    assert!(
        !ro_entered_while_writing.load(Ordering::SeqCst),
        "Readonly turn MUST NOT run concurrently with ParallelDev writer on the same folder"
    );
    assert_eq!(
        std::fs::read_to_string(folder.join("parallel_work.txt")).unwrap(),
        "important user work",
        "ParallelDev writer's file must NEVER be deleted/reverted by a concurrent Readonly turn"
    );
    let detail = h.engine.get_room_detail(&rid, 20, None).unwrap();
    assert!(
        !detail.messages.iter().any(|m| {
            m.attachment
                .as_ref()
                .is_some_and(|a| a.kind == "readonly_violation")
        }),
        "must NOT emit a bogus readonly_violation card: {:?}",
        detail.messages
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn folder_lock_wait_cancels_promptly_on_stop_room_releasing_restricted_permit() {
    let tmp = TempDir::new().unwrap();
    let folder = tmp.path().join("contended_folder");
    std::fs::create_dir_all(&folder).unwrap();

    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_release = Arc::new(AtomicBool::new(false));
    let ae = agy_entered.clone();
    let ar = agy_release.clone();
    let agy_fn: ScriptFn = Arc::new(move |_req, _| {
        ae.store(true, Ordering::SeqCst);
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while !ar.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Agy, "sid_fl_a", "Agy exclusive write done"))
    });
    let claude_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Claude, "sid_fl_c", "ok")));

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);

    let r_a = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Room A Exclusive Holder".to_string(),
            repo_path: folder.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    let r_b = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Room B Blocked Claude".to_string(),
            repo_path: folder.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Room A acquires FolderAccessLock(ExclusiveWrite) for a slow write turn.
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: r_a.clone(),
            text: "@Antigravity hold exclusive folder lock".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if agy_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_entered.load(Ordering::SeqCst));

    // Room B starts a Claude turn: acquires `member_lock` + 1 restricted permit, then waits on
    // `FolderAccessLock(ReadShared)` behind Room A.
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: r_b.clone(),
            text: "@Claude wait behind folder lock".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Stop Room B while Room A STILL holds the folder lock! Must cancel & settle in < 1s and
    // release the restricted Claude/Codex permit immediately!
    let stop_started = std::time::Instant::now();
    h.engine.stop_room(&r_b).await.unwrap();
    let settled_b = h
        .engine
        .wait_for_room(RoomWaitRequest {
            room_id: r_b.clone(),
            timeout_sec: 2.0,
        })
        .await
        .unwrap();
    assert!(
        settled_b.settled,
        "Room B blocked on FolderAccessLock must cancel promptly on stop_room"
    );
    assert!(
        stop_started.elapsed() < Duration::from_secs(1),
        "FolderAccessLock cancellation must be fast ({:?})",
        stop_started.elapsed()
    );
    assert_eq!(
        h.engine.restricted_exec_semaphore().available_permits(),
        parley_core::rooms::orchestrator::MAX_CONCURRENT_RESTRICTED_WORKERS,
        "cancelling Room B must immediately release its restricted Claude/Codex permit"
    );

    agy_release.store(true, Ordering::SeqCst);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_unlimited_rounds_breaks_alternating_ping_pong_safely() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(Vendor::Claude, "sid_pp_c", &format!("ping {idx}")))
    });
    let agy_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(Vendor::Agy, "sid_pp_a", &format!("pong {idx}")))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );
    let handoff_n = Arc::new(AtomicUsize::new(0));
    let hn = handoff_n.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, _| {
            if sys.contains("handoff") {
                let n = hn.fetch_add(1, Ordering::SeqCst);
                let next = if n % 2 == 0 { "agy" } else { "claude" };
                Ok(format!(
                    r#"{{"decision":"handoff","next_vendor":"{next}","reason":"keep bouncing"}}"#
                ))
            } else {
                Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"start"}"#.to_string())
            }
        }),
    })));

    // Default `auto_chat_max_rounds = 0` (unlimited): alternating A-B-A-B-A must break cleanly
    // via ping-pong guard instead of running 255 rounds!
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Ping Pong Guard".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(0),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    let before_seq = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid, "开始互聊").await;
    let total_turns = h.recorded.lock().unwrap().len();
    assert!(
        total_turns <= 6,
        "alternating ping-pong under max_rounds=0 must break early, not run 255 turns (ran {total_turns})"
    );
    let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
    assert!(
        evs.iter().any(|e| {
            e.event_type == "room.arbiter.decision" && e.payload["reason"] == "ping_pong_guard"
        }),
        "must emit ping_pong_guard arbiter stop event: {evs:?}"
    );
    h.engine.shutdown().await;
}

#[tokio::test]
async fn arbiter_issue_b_autonomous_discuss_to_write_dev_transitions_and_guardrails() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    // Case 1: Discuss -> StartParallelDev ([Claude, Agy]) -> post-dev single Handoff (omitting
    // `allow_write` must STAY monotonically Write, never downgrading back to Readonly).
    {
        let tmp = TempDir::new().unwrap();
        let claude_fn: ScriptFn = Arc::new(|req, idx| {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_b1_c",
                &format!("claude turn {idx} readonly={}", req.readonly),
            ))
        });
        let agy_fn: ScriptFn = Arc::new(|req, idx| {
            Ok(ok_turn(
                Vendor::Agy,
                "sid_b1_a",
                &format!("agy turn {idx} readonly={}", req.readonly),
            ))
        });
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        let handoff_n = Arc::new(AtomicUsize::new(0));
        let hn = handoff_n.clone();
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    match hn.fetch_add(1, Ordering::SeqCst) {
                        0 => Ok(r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"allow_write":true,"focus_notes":{"claude":"负责Java代码","agy":"负责贴图与音效"},"reason":"方案已对齐，开始并行开发"}"#.to_string()),
                        // Post-dev handoff omits `allow_write`: orchestrator must keep Write monotonically!
                        1 => Ok(r#"{"decision":"handoff","next_vendor":"claude","focus_note":"重新构建验证","reason":"资源已补齐，回交构建"}"#.to_string()),
                        _ => Ok(r#"{"decision":"done","reason":"全部验收通过"}"#.to_string()),
                    }
                } else {
                    Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"先讨论方案"}"#.to_string())
                }
            }),
        })));

        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Issue B Parallel".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(4),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let before_seq = h.engine.events().head_seq();
        send_and_wait(&h.engine, &rid, "实现魔刀千刃新特效").await;

        let recs = h.recorded.lock().unwrap().clone();
        assert_eq!(recs.len(), 5, "expected 2 discuss + 2 parallel_dev + 1 post-dev handoff: {recs:?}");
        // Initial 2 turns were readonly Discuss.
        assert!(recs[0].readonly && recs[1].readonly);
        // Next 2 turns (StartParallelDev) ran in Write mode with per-vendor focus notes.
        assert!(!recs[2].readonly && !recs[3].readonly);
        let dev_claude = recs[2..4].iter().find(|r| r.vendor == Vendor::Claude).unwrap();
        let dev_agy = recs[2..4].iter().find(|r| r.vendor == Vendor::Agy).unwrap();
        assert!(dev_claude.prompt.contains("负责Java代码"));
        assert!(dev_agy.prompt.contains("负责贴图与音效"));
        // 5th turn (post-dev single handoff omitting `allow_write`) stayed Write monotonically!
        assert_eq!(recs[4].vendor, Vendor::Claude);
        assert!(!recs[4].readonly, "post-dev handoff must stay Write monotonically");

        let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
        assert!(evs.iter().any(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "handoff"
                && e.payload["decision"] == "start_parallel_dev"
                && e.payload["allow_write"] == true
                && e.payload["next_vendors"] == json!(["claude", "agy"])
                && e.payload["summary"].as_str().is_some_and(|s| s.contains("裁判转入并行开发"))
        }));
        assert!(evs.iter().any(|e| {
            e.event_type == "room.auto_chat.state"
                && e.payload["active"] == true
                && e.payload["next_vendors"] == json!(["claude", "agy"])
        }));
        h.engine.shutdown().await;
    }

    // Case 2: Discuss -> StartSequentialDev ([Claude, Agy]) runs serially in Write mode
    // (Agy sees Claude's completed write reply).
    {
        let tmp = TempDir::new().unwrap();
        let claude_fn: ScriptFn = Arc::new(|req, idx| {
            let tag = if req.readonly { "ro" } else { "CLAUDE_WRITE_CONTRACT_V2" };
            Ok(ok_turn(Vendor::Claude, "sid_b2_c", &format!("c{idx}:{tag}")))
        });
        let agy_fn: ScriptFn = Arc::new(|req, idx| {
            Ok(ok_turn(Vendor::Agy, "sid_b2_a", &format!("a{idx}:ro={}", req.readonly)))
        });
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        let handoff_n = Arc::new(AtomicUsize::new(0));
        let hn = handoff_n.clone();
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    if hn.fetch_add(1, Ordering::SeqCst) == 0 {
                        Ok(r#"{"decision":"start_sequential_dev","next_vendors":["claude","agy"],"allow_write":true,"reason":"先后端后前端"}"#.to_string())
                    } else {
                        Ok(r#"{"decision":"done","reason":"完成"}"#.to_string())
                    }
                } else {
                    Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"讨论"}"#.to_string())
                }
            }),
        })));

        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Issue B Sequential".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(4),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let before_seq = h.engine.events().head_seq();
        send_and_wait(&h.engine, &rid, "先改接口再改调用方").await;

        let recs = h.recorded.lock().unwrap().clone();
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[2].vendor, Vendor::Claude);
        assert!(!recs[2].readonly);
        assert_eq!(recs[3].vendor, Vendor::Agy);
        assert!(!recs[3].readonly);
        assert!(
            recs[3].prompt.contains("CLAUDE_WRITE_CONTRACT_V2"),
            "sequential dev second vendor must see first vendor's write reply"
        );
        let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
        assert!(evs.iter().any(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["decision"] == "start_sequential_dev"
                && e.payload["summary"].as_str().is_some_and(|s| s.contains("裁判转入顺序接力开发"))
        }));
        h.engine.shutdown().await;
    }

    // Case 3: Discuss -> Single-vendor Handoff(allow_write=true) upgrades Readonly -> Write;
    // AND Case 4: Explicit readonly user prompt ("只讨论方案，不要改代码") blocks write upgrade!
    {
        let tmp = TempDir::new().unwrap();
        let claude_fn: ScriptFn = Arc::new(|req, idx| {
            Ok(ok_turn(Vendor::Claude, "sid_b3_c", &format!("c{idx}:ro={}", req.readonly)))
        });
        let agy_fn: ScriptFn = Arc::new(|req, idx| {
            Ok(ok_turn(Vendor::Agy, "sid_b3_a", &format!("a{idx}:ro={}", req.readonly)))
        });
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        let handoff_n = Arc::new(AtomicUsize::new(0));
        let hn = handoff_n.clone();
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    match hn.fetch_add(1, Ordering::SeqCst) {
                        0 => Ok(r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"单人落地改动"}"#.to_string()),
                        1 => Ok(r#"{"decision":"done","reason":"已完成"}"#.to_string()),
                        _ => Ok(r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"allow_write":true,"reason":"试图违背只读"}"#.to_string()),
                    }
                } else {
                    Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"先讨论"}"#.to_string())
                }
            }),
        })));

        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Issue B Single & Readonly Guard".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(4),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;

        // 3a: Single-vendor write upgrade succeeds.
        let before_seq = h.engine.events().head_seq();
        send_and_wait(&h.engine, &rid, "修复这个 bug").await;
        {
            let recs = h.recorded.lock().unwrap();
            assert_eq!(recs.len(), 3);
            assert!(recs[0].readonly && recs[1].readonly);
            assert_eq!(recs[2].vendor, Vendor::Claude);
            assert!(!recs[2].readonly, "single Handoff(allow_write=true) must upgrade to Write");
        }
        let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
        assert!(evs.iter().any(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["decision"] == "handoff"
                && e.payload["allow_write"] == true
                && e.payload["summary"].as_str().is_some_and(|s| s.contains("裁判转入可写开发"))
        }));

        // 3b: Explicit read-only user prompt blocks write upgrade completely.
        let before_count = h.recorded.lock().unwrap().len();
        send_and_wait(&h.engine, &rid, "只讨论方案，不要改代码").await;
        {
            let recs = h.recorded.lock().unwrap();
            assert_eq!(
                recs.len() - before_count,
                3,
                "two opinions and one answer to the peer; the readonly prompt must block StartParallelDev"
            );
            assert!(recs[before_count..].iter().all(|r| r.readonly));
        }
        h.engine.shutdown().await;
    }

    // Case 5: Claude quota-blocked during `StartParallelDev` triggers exact `claude_quota` pause
    // without partial Agy write dispatch, and emits `handoff_cancelled`.
    {
        let tmp = TempDir::new().unwrap();
        let claude_fn: ScriptFn = Arc::new(|_req, _idx| {
            let mut tr = ok_turn(Vendor::Claude, "sid_b5_c", "讨论方案完毕");
            let now_s = chrono::Utc::now().timestamp().max(0) as u64;
            tr.quota = Some(parley_core::runners::QuotaObservation {
                five_hour_start: 0.90,
                five_hour_end: 0.95,
                resets_at: now_s + 3600,
                observed_at: now_s,
            });
            Ok(tr)
        });
        let agy_fn: ScriptFn = Arc::new(|_req, _idx| {
            Ok(ok_turn(Vendor::Agy, "sid_b5_a", "同意，可以开工"))
        });
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    Ok(r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"allow_write":true,"reason":"开工"}"#.to_string())
                } else {
                    Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"讨论"}"#.to_string())
                }
            }),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Issue B Quota Block".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(4),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let before_seq = h.engine.events().head_seq();
        send_and_wait(&h.engine, &rid, "讨论并落地").await;

        let recs = h.recorded.lock().unwrap();
        assert_eq!(recs.len(), 2, "blocked Claude in StartParallelDev must not run partial Agy write");
        let pauses = h.engine.quota_pauses();
        assert!(pauses.contains_key(&rid));
        assert!(
            pauses[&rid].write,
            "blocked write-upgrade targeting Claude must record write=true in QuotaPause so Continue resumes in Write mode"
        );
        let evs = h.engine.events().replay_since(before_seq, Some(&rid)).unwrap();
        assert!(evs.iter().any(|e| {
            e.event_type == "room.arbiter.decision" && e.payload["phase"] == "handoff_cancelled"
        }));
        assert!(
            evs.iter().any(|e| {
                e.event_type == "room.auto_chat.state"
                    && e.payload["paused_reason"] == "claude_quota"
                    && e.payload["mode"] == "write"
            }),
            "paused room.auto_chat.state must report mode=write: {evs:?}"
        );
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn v015_live_run_telemetry_excerpts_quota_step_dead_air_and_preview() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let long_padding = "中间详细分析段落。".repeat(120); // ~1080 chars
    let claude_reply = format!(
        "CLAUDE_HEAD_SUMMARY\n{long_padding}\nCLAUDE_TAIL_CONTRACT_QUESTION @Antigravity 请确认 blade_shards.json 命名，否则无法继续"
    );
    let agy_reply = format!(
        "AGY_HEAD_SUMMARY\n{long_padding}\nAGY_TAIL_CONTRACT_QUESTION @Claude 请确认音效清单"
    );

    let claude_reply_c = claude_reply.clone();
    let claude_fn: ScriptFn = Arc::new(move |_req, idx| {
        let content = if idx == 0 {
            claude_reply_c.clone()
        } else {
            format!("CLAUDE_SECOND_HEAD\n{}\nCLAUDE_SECOND_TAIL_MENTION @Antigravity", "补充细节。".repeat(120))
        };
        let mut tr = ok_turn(Vendor::Claude, "sid_v015_c", &content);
        let now_s = chrono::Utc::now().timestamp().max(0) as u64;
        tr.quota = Some(parley_core::runners::QuotaObservation {
            five_hour_start: 0.12,
            five_hour_end: 0.14,
            resets_at: now_s + 3600,
            observed_at: now_s,
        });
        Ok(tr)
    });
    let agy_reply_c = agy_reply.clone();
    let agy_fn: ScriptFn = Arc::new(move |req, idx| {
        if let Some(cb) = req.on_stdout_line.as_ref() {
            // Emit a native Agy checkpoint compaction transition during the turn!
            cb(1, r#"{"event":"step_update","step_update":{"conversation_id":"sid_v015_a","step_index":10,"state":"DONE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"DESIGN.md"}}}}"#);
            cb(2, r#"{"event":"step_update","step_update":{"conversation_id":"sid_v015_a","step_index":11,"state":"DONE","step_type":"checkpoint","duration_seconds":42.5,"usage":{"input_tokens":20000,"cache_read_tokens":480000,"output_tokens":3000}}}"#);
            cb(3, r#"{"event":"step_update","step_update":{"conversation_id":"sid_v015_a","step_index":12,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":35000,"cache_read_tokens":0,"output_tokens":500}}}"#);
        }
        if idx == 0 {
            // Give Claude time to finish first with a blocker so mid-batch stop_loss runs!
            std::thread::sleep(Duration::from_millis(220));
        }
        Ok(ok_turn(Vendor::Agy, "sid_v015_a", &agy_reply_c))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );

    let arbiter_prompts: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let ap = arbiter_prompts.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, user| {
            ap.lock().unwrap().push((sys.to_string(), user.to_string()));
            if sys.contains("stop-loss") || sys.contains("stop_loss") {
                Ok(r#"{"cancel_vendors":[],"reason":"保留 Antigravity 继续完成"}"#.to_string())
            } else if sys.contains("handoff") {
                Ok(r#"{"decision":"done","reason":"本轮已汇总完毕"}"#.to_string())
            } else {
                Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"并行讨论"}"#.to_string())
            }
        }),
    })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "v0.1.5 Telemetry & Preview".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(3),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Turn 1: triggers entry + stop_loss (Claude finishes fast with a blocker while Agy is still running).
    let seq1 = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid, "请评估方案").await;
    let evs1 = h.engine.events().replay_since(seq1, Some(&rid)).unwrap();

    // 1. Live `room.message.finished` for Claude MUST already contain the `Claude 5-hour quota` info step!
    let claude_fin = evs1
        .iter()
        .find(|e| e.event_type == "room.message.finished" && e.payload["message"]["sender"] == "claude")
        .expect("expected Claude room.message.finished event");
    let fin_steps = claude_fin.payload["message"]["steps"].as_array().unwrap();
    assert!(
        fin_steps.iter().any(|s| s["label"] == "Claude 5-hour quota"),
        "room.message.finished must include Claude 5-hour quota step live: {fin_steps:?}"
    );
    let claude_mid = claude_fin.payload["message"]["msg_id"].as_i64().unwrap();
    let db_msg = h.engine.storage().get_room_message(claude_mid).unwrap().unwrap();
    assert_eq!(
        fin_steps.len(),
        db_msg.steps.len(),
        "live room.message.finished step count must match SQLite"
    );

    // 2. Dead-air `stop_loss_checking` (`active: true`) emitted BEFORE `stop_loss` (`active: false`).
    let sl_check_pos = evs1
        .iter()
        .position(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "stop_loss_checking"
                && e.payload["active"] == true
        })
        .expect("expected stop_loss_checking event");
    let sl_done_pos = evs1
        .iter()
        .position(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "stop_loss"
                && e.payload["active"] == false
        })
        .expect("expected stop_loss terminal event");
    assert!(sl_check_pos < sl_done_pos);

    // 3. Stop-loss received BOTH head and tail (`CLAUDE_TAIL_CONTRACT_QUESTION`)!
    {
        let prompts = arbiter_prompts.lock().unwrap();
        let (_, sl_user) = prompts
            .iter()
            .find(|(sys, _)| sys.contains("stop-loss") || sys.contains("stop_loss"))
            .expect("expected stop_loss prompt");
        assert!(sl_user.contains("CLAUDE_HEAD_SUMMARY"));
        assert!(sl_user.contains("CLAUDE_TAIL_CONTRACT_QUESTION"));
    }

    // Turn 2: triggers `handoff_checking` + `handoff` (`done`, persists capsule because of @mentions).
    let seq2 = h.engine.events().head_seq();
    send_and_wait(&h.engine, &rid, "继续确认接口细节").await;
    let evs2 = h.engine.events().replay_since(seq2, Some(&rid)).unwrap();

    // 4. Dead-air `handoff_checking` (`active: true`) emitted BEFORE `handoff` (`active: false`).
    let ho_check_pos = evs2
        .iter()
        .position(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "handoff_checking"
                && e.payload["active"] == true
        })
        .expect("expected handoff_checking event");
    let ho_done_pos = evs2
        .iter()
        .position(|e| {
            e.event_type == "room.arbiter.decision"
                && e.payload["phase"] == "handoff"
                && e.payload["active"] == false
        })
        .expect("expected handoff terminal event");
    assert!(ho_check_pos < ho_done_pos);

    // 5. Handoff prompt received BOTH head AND tail of long (>1000 char) batch messages!
    {
        let prompts = arbiter_prompts.lock().unwrap();
        let (_, ho_user) = prompts
            .iter()
            .rev()
            .find(|(sys, _)| sys.contains("handoff"))
            .expect("expected handoff prompt");
        assert!(ho_user.contains("CLAUDE_SECOND_HEAD"));
        assert!(ho_user.contains("CLAUDE_SECOND_TAIL_MENTION"));
        assert!(ho_user.contains("AGY_HEAD_SUMMARY"));
        assert!(ho_user.contains("AGY_TAIL_CONTRACT_QUESTION"));
    }

    // 6. `last_message_preview` skips persisted system `arbiter_decision` capsule!
    let room_after = h.engine.storage().get_room(&rid).unwrap().unwrap();
    assert!(
        !room_after.last_message_preview.starts_with("裁判"),
        "last_message_preview must exclude system arbiter_decision capsules, got: {}",
        room_after.last_message_preview
    );

    // 7. `usage-events.jsonl` recorded `"arbiter"` rows for entry/stop_loss/handoff AND
    //    `"compaction"` (`trigger: "native_checkpoint"`) for Agy's native checkpoint drop!
    let usage_rows: Vec<serde_json::Value> = std::fs::read_to_string(
        parley_core::usage_log::usage_log_path(&h.engine.config_snapshot()),
    )
    .unwrap_or_default()
    .lines()
    .filter_map(|l| serde_json::from_str(l).ok())
    .collect();
    for phase in ["entry", "stop_loss", "handoff"] {
        assert!(
            usage_rows.iter().any(|r| r["kind"] == "arbiter" && r["phase"] == phase && r["room_id"] == rid),
            "usage-events.jsonl must record arbiter phase={phase}: {usage_rows:?}"
        );
    }
    assert!(
        usage_rows.iter().any(|r| {
            r["kind"] == "compaction"
                && r["trigger"] == "native_checkpoint"
                && r["vendor"] == "agy"
                && r["context_before"] == 500_000
                && r["context_after"] == 35_000
                && r["freed_tokens"] == 465_000
        }),
        "usage-events.jsonl must record Agy native_checkpoint compaction: {usage_rows:?}"
    );

    h.engine.shutdown().await;
}

#[tokio::test]
async fn polish_core_regressions_storage_superseded_busy_delete_stop_loss_handoff_history_thinking_and_agy_retry() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    // 1. `ROOM_SELECT_SQL` `COALESCE(m.attachment_json, '')` preserves `system` messages with SQL NULL `attachment_json`.
    {
        let tmp = TempDir::new().unwrap();
        let h = make_harness(tmp.path(), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "NullAttachmentSystemPreview".to_string(),
                members: vec![Vendor::Claude],
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let msg = h
            .engine
            .storage()
            .insert_room_message(&parley_core::rooms::storage::NewRoomMessage {
                room_id: rid.clone(),
                sender: RoomSender::System,
                status: RoomMessageStatus::Done,
                mode: RoomTurnMode::Readonly,
                content_md: "Legacy system notice with NULL attachment_json".to_string(),
                mentions: Vec::new(),
                reply_to_msg_id: None,
                auto_round: 0,
                attachment: None,
                images: Vec::new(),
            })
            .unwrap();
        let db_path = h.engine.config_snapshot().db_path();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE room_messages SET attachment_json = NULL WHERE msg_id = ?1",
            rusqlite::params![msg.msg_id],
        )
        .unwrap();
        drop(conn);
        let room = h.engine.storage().get_room(&rid).unwrap().unwrap();
        assert_eq!(
            room.last_message_preview,
            "Legacy system notice with NULL attachment_json",
            "NULL attachment_json on a non-arbiter system message must not be hidden by SQL 3-valued logic"
        );
        h.engine.shutdown().await;
    }

    // 2. Superseding an active auto-chat round emits `room.auto_chat.state { active: false, round: 0, reason: "superseded" }`.
    {
        let tmp = TempDir::new().unwrap();
        let round1_started = Arc::new(AtomicBool::new(false));
        let round1_release = Arc::new(AtomicBool::new(false));
        let r1s = round1_started.clone();
        let r1r = round1_release.clone();

        let claude_fn: ScriptFn = Arc::new(|_req, idx| {
            if idx == 0 {
                Ok(ok_turn(Vendor::Claude, "sid_sup_c", "@Codex please check this"))
            } else {
                Ok(ok_turn(Vendor::Claude, "sid_sup_c", "New turn done"))
            }
        });
        let codex_fn: ScriptFn = Arc::new(move |_req, idx| {
            if idx == 0 {
                r1s.store(true, Ordering::SeqCst);
                let t0 = std::time::Instant::now();
                while !r1r.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            Ok(ok_turn(Vendor::Codex, "sid_sup_x", "codex done"))
        });
        let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, codex_fn, noop_fn());
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "SupersededAutoChat".to_string(),
                members: vec![Vendor::Claude, Vendor::Codex],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(3),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;

        let seq0 = h.engine.events().head_seq();
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "@Claude start chain".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let t0 = std::time::Instant::now();
        while !round1_started.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(round1_started.load(Ordering::SeqCst));

        // Send a superseding Turn 2 while Turn 1's auto-chat round 1 is active!
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "@Claude new priority task".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        round1_release.store(true, Ordering::SeqCst);
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap();

        let evs = h.engine.events().replay_since(seq0, Some(&rid)).unwrap();
        assert!(
            evs.iter().any(|e| {
                e.event_type == "room.auto_chat.state"
                    && e.payload["active"] == false
                    && e.payload["round"] == 0
                    && e.payload["reason"] == "superseded"
            }),
            "superseding an active auto-chat round must emit active=false reason=superseded: {evs:?}"
        );
        h.engine.shutdown().await;
    }

    // 3. `delete_room_message` rejects deletion while `handoff_checking` is in flight (`#69 #4`).
    {
        struct AsyncGatedArbiterMock {
            handoff_entered: Arc<tokio::sync::Notify>,
            handoff_release: Arc<tokio::sync::Notify>,
            entered_flag: Arc<AtomicBool>,
        }
        impl parley_core::arbiter::MockArbiterTransport for AsyncGatedArbiterMock {
            fn complete<'a>(
                &'a self,
                system_prompt: String,
                _user_prompt: String,
                _timeout: Duration,
            ) -> parley_core::arbiter::ArbiterFuture<'a, parley_core::Result<String>> {
                let entered = self.handoff_entered.clone();
                let release = self.handoff_release.clone();
                let flag = self.entered_flag.clone();
                Box::pin(async move {
                    if system_prompt.contains("handoff") {
                        flag.store(true, Ordering::SeqCst);
                        entered.notify_waiters();
                        release.notified().await;
                        Ok(r#"{"decision":"done","reason":"ok"}"#.to_string())
                    } else {
                        Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"discuss"}"#.to_string())
                    }
                })
            }
        }

        let tmp = TempDir::new().unwrap();
        let handoff_entered = Arc::new(tokio::sync::Notify::new());
        let handoff_release = Arc::new(tokio::sync::Notify::new());
        let entered_flag = Arc::new(AtomicBool::new(false));

        let claude_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Claude, "sid_del_c", "Claude done")));
        let agy_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "sid_del_a", "Agy done")));
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(AsyncGatedArbiterMock {
            handoff_entered: handoff_entered.clone(),
            handoff_release: handoff_release.clone(),
            entered_flag: entered_flag.clone(),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "BusyDeleteHandoff".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(2),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "讨论一下方案".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        if !entered_flag.load(Ordering::SeqCst) {
            tokio::time::timeout(Duration::from_secs(5), handoff_entered.notified())
                .await
                .expect("decide_handoff must be entered");
        }
        assert!(entered_flag.load(Ordering::SeqCst));
        let done_ai_id = h
            .engine
            .get_room_detail(&rid, 50, None)
            .unwrap()
            .messages
            .into_iter()
            .find(|m| m.sender.as_vendor().is_some() && m.status == RoomMessageStatus::Done)
            .expect("finished AI msg must exist before handoff_checking")
            .msg_id;
        let del_res = h
            .engine
            .delete_room_message(DeleteRoomMessageRequest {
                room_id: rid.clone(),
                msg_id: done_ai_id,
                scope: DeleteMessageScope::Single,
                allow_unsettled: false,
            })
            .await;
        assert!(
            del_res.is_err(),
            "delete_room_message must reject while decide_handoff is in flight"
        );
        handoff_release.notify_waiters();
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap();
        h.engine.shutdown().await;
    }

    // 4. `phase == "stop_loss"` emits `"decision": "keep"` when `cancel_vendors: []` (`#69 #5`) AND
    //    Turn 1 skips `handoff_checking` while Turn 2 `has_active_entry_route()` (`#69 #2`).
    {
        struct AsyncEntryGateArbiterMock {
            entry_calls: Arc<AtomicUsize>,
            handoff_calls: Arc<AtomicUsize>,
            turn2_entered: Arc<tokio::sync::Notify>,
            turn2_release: Arc<tokio::sync::Notify>,
            turn2_flag: Arc<AtomicBool>,
        }
        impl parley_core::arbiter::MockArbiterTransport for AsyncEntryGateArbiterMock {
            fn complete<'a>(
                &'a self,
                system_prompt: String,
                _user_prompt: String,
                _timeout: Duration,
            ) -> parley_core::arbiter::ArbiterFuture<'a, parley_core::Result<String>> {
                let ec = self.entry_calls.clone();
                let hc = self.handoff_calls.clone();
                let entered = self.turn2_entered.clone();
                let release = self.turn2_release.clone();
                let flag = self.turn2_flag.clone();
                Box::pin(async move {
                    if system_prompt.contains("stop-loss") || system_prompt.contains("stop_loss") {
                        Ok(r#"{"cancel_vendors":[],"reason":"sibling still useful"}"#.to_string())
                    } else if system_prompt.contains("handoff") {
                        hc.fetch_add(1, Ordering::SeqCst);
                        Ok(r#"{"decision":"done","reason":"done"}"#.to_string())
                    } else {
                        let n = ec.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"t1"}"#.to_string())
                        } else {
                            flag.store(true, Ordering::SeqCst);
                            entered.notify_waiters();
                            release.notified().await;
                            Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"t2"}"#.to_string())
                        }
                    }
                })
            }
        }

        let tmp = TempDir::new().unwrap();
        let entry_calls = Arc::new(AtomicUsize::new(0));
        let handoff_calls = Arc::new(AtomicUsize::new(0));
        let turn2_entered = Arc::new(tokio::sync::Notify::new());
        let turn2_release = Arc::new(tokio::sync::Notify::new());
        let turn2_flag = Arc::new(AtomicBool::new(false));
        let agy_turn1_release = Arc::new(AtomicBool::new(false));
        let a1r = agy_turn1_release.clone();

        let claude_fn: ScriptFn = Arc::new(|_req, idx| {
            if idx == 0 {
                // Trigger stop_loss via an explicit blocker while Agy is still running!
                Ok(ok_turn(
                    Vendor::Claude,
                    "sid_slk_c",
                    "接口文档缺失，无法继续。",
                ))
            } else {
                Ok(ok_turn(Vendor::Claude, "sid_slk_c", "Turn 2 reply"))
            }
        });
        let agy_fn: ScriptFn = Arc::new(move |_req, idx| {
            if idx == 0 {
                let t0 = std::time::Instant::now();
                while !a1r.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
            Ok(ok_turn(Vendor::Agy, "sid_slk_a", "Agy reply"))
        });

        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(AsyncEntryGateArbiterMock {
            entry_calls: entry_calls.clone(),
            handoff_calls: handoff_calls.clone(),
            turn2_entered: turn2_entered.clone(),
            turn2_release: turn2_release.clone(),
            turn2_flag: turn2_flag.clone(),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "StopLossKeepAndEntryRouteGuard".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(2),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let seq0 = h.engine.events().head_seq();
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "讨论接口".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        // Wait for `phase: "stop_loss"` with `decision: "keep"` to fire while Agy is still running!
        let t0 = std::time::Instant::now();
        let mut saw_keep = false;
        while t0.elapsed() < Duration::from_secs(5) {
            let evs = h.engine.events().replay_since(seq0, Some(&rid)).unwrap();
            if evs.iter().any(|e| {
                e.event_type == "room.arbiter.decision"
                    && e.payload["phase"] == "stop_loss"
                    && e.payload["decision"] == "keep"
            }) {
                saw_keep = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(saw_keep, "no-op stop_loss must emit payload decision=\"keep\"");

        // Now launch Turn 2 (blocks inside `decide_entry` -> `has_active_entry_route() == true`),
        // then let Turn 1's Agy finish -> Turn 1 must NOT start `handoff_checking`!
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "新问题请直接回答".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        if !turn2_flag.load(Ordering::SeqCst) {
            tokio::time::timeout(Duration::from_secs(5), turn2_entered.notified())
                .await
                .expect("Turn 2 decide_entry must be entered");
        }
        assert!(turn2_flag.load(Ordering::SeqCst));
        agy_turn1_release.store(true, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            handoff_calls.load(Ordering::SeqCst),
            0,
            "Turn 1 must not start handoff_checking while Turn 2 entry routing is active"
        );
        turn2_release.notify_waiters();
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 10.0,
            })
            .await
            .unwrap();
        h.engine.shutdown().await;
    }

    // 5. `handoff_history` resets on `StartParallelDev` (`auto_chat_max_rounds == 0`, `#70 #8`) AND
    //    a subsequent `StartParallelDev` in `Write` mode is blocked even with finite `max_rounds` (`#68 #2`).
    {
        let tmp = TempDir::new().unwrap();
        let ho_idx = Arc::new(AtomicUsize::new(0));
        let hi = ho_idx.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, idx| {
            Ok(ok_turn(Vendor::Claude, "sid_hh_c", &format!("Claude turn {idx}")))
        });
        let agy_fn: ScriptFn = Arc::new(|_req, idx| {
            Ok(ok_turn(Vendor::Agy, "sid_hh_a", &format!("Agy turn {idx}")))
        });
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    match hi.fetch_add(1, Ordering::SeqCst) {
                        // Two Discuss reconciliation handoffs to Claude (`[Claude, Claude]`).
                        0 => Ok(r#"{"decision":"handoff","next_vendor":"claude","allow_write":false,"reason":"clarify 1"}"#.to_string()),
                        1 => Ok(r#"{"decision":"handoff","next_vendor":"claude","allow_write":false,"reason":"clarify 2"}"#.to_string()),
                        // Upgrade to ParallelDev (must clear `handoff_history`).
                        2 => Ok(r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"allow_write":true,"reason":"code now"}"#.to_string()),
                        // Post-dev handoff to Claude must succeed (NOT false-blocked by `is_self_loop`!).
                        3 => Ok(r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"rebuild after agy"}"#.to_string()),
                        // Second `start_parallel_dev` while already in Write mode must be blocked!
                        4 => Ok(r#"{"decision":"start_parallel_dev","next_vendors":["claude","agy"],"allow_write":true,"reason":"redundant batch"}"#.to_string()),
                        _ => Ok(r#"{"decision":"done","reason":"finished"}"#.to_string()),
                    }
                } else {
                    Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"discuss"}"#.to_string())
                }
            }),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "HandoffHistoryReset".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(0), // unlimited -> enables `ping_pong_guard`
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        send_and_wait(&h.engine, &rid, "先讨论再一起开发").await;
        let recs = h.recorded.lock().unwrap().clone();
        // Initial Discuss (2: Claude+Agy) + 2 Discuss handoffs (Claude, Claude) + ParallelDev (2: Claude+Agy, write) + post-dev Handoff (1: Claude, write) = 7 turns total!
        // Redundant 2nd StartParallelDev in Write mode must NOT launch turns 8 & 9!
        let write_claude = recs.iter().filter(|r| r.vendor == Vendor::Claude && !r.readonly).count();
        assert_eq!(
            write_claude, 2,
            "post-dev Handoff(Claude) must succeed after StartParallelDev cleared handoff_history, and redundant StartParallelDev must not run: {recs:?}"
        );
        assert_eq!(recs.len(), 7, "expected exact 7 turns, got {}", recs.len());
        h.engine.shutdown().await;
    }

    // 6. Back-to-back ThinkingDelta blocks insert newline separator & emit live `room.message.step`,
    //    AND Agy in-turn `ContextFull` retry clears Attempt 1's `agy_checkpoints` (`#69 #3`, `#70 #10`).
    {
        let tmp = TempDir::new().unwrap();
        let claude_fn: ScriptFn = Arc::new(|req, _| {
            if let Some(cb) = req.on_stdout_line.as_ref() {
                let d1 = json!({
                    "type": "stream_event",
                    "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "First thought." } }
                }).to_string();
                let d2 = json!({
                    "type": "stream_event",
                    "event": { "type": "content_block_delta", "delta": { "type": "thinking_delta", "thinking": "Now editing main.rs." } }
                }).to_string();
                cb(1, &d1);
                cb(2, &d2);
            }
            Ok(ok_turn(Vendor::Claude, "sid_thk_c", "Done thinking"))
        });
        let agy_fn: ScriptFn = Arc::new(|req, idx| {
            if idx == 0 {
                // Establish initial Agy session.
                return Ok(ok_turn(Vendor::Agy, "sid_agy_old", "Initial"));
            }
            if idx == 1 {
                // Attempt 1 on resumed `sid_agy_old`: emits a checkpoint drop then fails `ContextFull`!
                if let Some(cb) = req.on_stdout_line.as_ref() {
                    cb(1, r#"{"event":"step_update","step_update":{"conversation_id":"sid_agy_old","step_index":10,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":400000,"cache_read_tokens":0,"output_tokens":1000}}}"#);
                    cb(2, r#"{"event":"step_update","step_update":{"conversation_id":"sid_agy_old","step_index":11,"state":"DONE","step_type":"checkpoint","duration_seconds":10.0,"usage":{"input_tokens":410000,"cache_read_tokens":0,"output_tokens":500}}}"#);
                    cb(3, r#"{"event":"step_update","step_update":{"conversation_id":"sid_agy_old","step_index":12,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":50000,"cache_read_tokens":0,"output_tokens":100}}}"#);
                }
                return Ok(TurnResult {
                    ok: false,
                    exit_code: 1,
                    session_id: "sid_agy_old".to_string(),
                    error: "context window exceeded".to_string(),
                    session_error_kind: Some(SessionErrorKind::ContextFull),
                    ..Default::default()
                });
            }
            // Attempt 2 in fresh session `sid_agy_new`: succeeds with NO checkpoint.
            Ok(ok_turn(Vendor::Agy, "sid_agy_new", "Recovered cleanly"))
        });
        let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "ThinkingAndAgyRetry".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let mut ev_rx = h.engine.events().subscribe();
        send_and_wait(&h.engine, &rid, "@Claude @Antigravity test").await;
        let mut thinking_step_evs = Vec::new();
        while let Ok(e) = ev_rx.try_recv() {
            if e.event_type == "room.message.step" && e.payload["step"]["kind"] == "thinking" {
                thinking_step_evs.push(e);
            }
        }
        assert!(
            thinking_step_evs.iter().any(|e| {
                let d = e.payload["step"]["detail"].as_str().unwrap_or("");
                d.contains("First thought.\nNow editing main.rs.")
            }),
            "back-to-back thinking blocks must insert newline separator and emit live room.message.step update: {thinking_step_evs:?}"
        );
        let detail_after = h.engine.get_room_detail(&rid, 50, None).unwrap();
        let claude_msg = detail_after
            .messages
            .iter()
            .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
            .expect("claude msg");
        assert!(
            claude_msg
                .steps
                .iter()
                .any(|s| s.kind == "thinking" && s.detail == "First thought.\nNow editing main.rs."),
            "persisted thinking step must contain newline-separated blocks: {:?}",
            claude_msg.steps
        );

        // Trigger Agy resumed turn -> Attempt 1 checkpoint + ContextFull -> Attempt 2 fresh session!
        send_and_wait(&h.engine, &rid, "@Antigravity trigger rollover").await;
        let usage_rows: Vec<serde_json::Value> = std::fs::read_to_string(
            parley_core::usage_log::usage_log_path(&h.engine.config_snapshot()),
        )
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
        assert!(
            !usage_rows.iter().any(|r| {
                r["kind"] == "compaction"
                    && r["trigger"] == "native_checkpoint"
                    && r["session_id"] == "sid_agy_new"
            }),
            "Attempt 1 checkpoint before ContextFull rollover must be cleared and NEVER logged under Attempt 2's sid_agy_new: {usage_rows:?}"
        );
        h.engine.shutdown().await;
    }

    // 7. Blocked write-upgrade at `round >= 1` preserves `paused_mode == Write` in BOTH
    //    `quota_pauses` AND the post-loop `room.auto_chat.state` (`#70 #1`, `#68 #3`), AND
    //    `handoff_history` resets on `Readonly -> Write` `Handoff` upgrade (`#70 #8`).
    {
        let tmp = TempDir::new().unwrap();
        let ho_idx = Arc::new(AtomicUsize::new(0));
        let hi = ho_idx.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, _| {
            let mut tr = ok_turn(Vendor::Claude, "sid_r1_c", "讨论初步结论");
            let now_s = chrono::Utc::now().timestamp().max(0) as u64;
            tr.quota = Some(QuotaObservation {
                five_hour_start: 0.90,
                five_hour_end: 0.96,
                resets_at: now_s + 3600,
                observed_at: now_s,
            });
            Ok(tr)
        });
        let agy_fn: ScriptFn = Arc::new(|_req, idx| {
            Ok(ok_turn(Vendor::Agy, "sid_r1_a", &format!("Agy discuss {idx}")))
        });
        let h = make_harness(
            tmp.path(),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Codex);
            },
            &[],
            claude_fn,
            noop_fn(),
            agy_fn,
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    match hi.fetch_add(1, Ordering::SeqCst) {
                        // Round 1: readonly handoff to Agy (so `round` becomes 1 while `current_mode` stays Readonly).
                        0 => Ok(r#"{"decision":"handoff","next_vendor":"agy","allow_write":false,"reason":"agy refine"}"#.to_string()),
                        // Round 2: write upgrade targeting quota-blocked Claude -> must pause with `write=true`!
                        _ => Ok(r#"{"decision":"handoff","next_vendor":"claude","allow_write":true,"reason":"claude implement"}"#.to_string()),
                    }
                } else {
                    Ok(r#"{"action":"discuss","targets":["claude","agy"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"discuss"}"#.to_string())
                }
            }),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Round1BlockedWritePauseMode".to_string(),
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(4),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let seq0 = h.engine.events().head_seq();
        send_and_wait(&h.engine, &rid, "先讨论再让 Claude 实现").await;
        let pauses = h.engine.quota_pauses();
        assert!(pauses.contains_key(&rid), "expected quota pause on blocked Claude write handoff");
        assert!(
            pauses[&rid].write,
            "QuotaPause.write must be true when blocked write handoff pauses at round >= 1"
        );
        let evs = h.engine.events().replay_since(seq0, Some(&rid)).unwrap();
        let last_auto = evs
            .iter()
            .rev()
            .find(|e| e.event_type == "room.auto_chat.state")
            .expect("expected post-loop room.auto_chat.state");
        assert_eq!(last_auto.payload["paused_reason"], "claude_quota");
        assert_eq!(
            last_auto.payload["mode"], "write",
            "post-loop room.auto_chat.state must emit paused_mode=\"write\", not stale \"readonly\": {last_auto:?}"
        );
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn display_seq_out_of_order_completion_steps_pagination_fts_recovery_and_rewind() {
    use parley_core::rooms::storage::{NewRoomMessage, RoomMessageFinish};

    let tmp = TempDir::new().unwrap();
    let claude_entered = Arc::new(AtomicBool::new(false));
    let claude_release = Arc::new(AtomicBool::new(false));
    let ce = claude_entered.clone();
    let cr = claude_release.clone();

    let claude_fn: ScriptFn = Arc::new(move |_req, _idx| {
        ce.store(true, Ordering::SeqCst);
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while !cr.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Claude, "sid_dseq_c", "CLAUDE_SLOW_FINISHED_SECOND"))
    });
    let agy_fn: ScriptFn = Arc::new(|_req, _idx| {
        Ok(ok_turn(Vendor::Agy, "sid_dseq_a", "AGY_FAST_FINISHED_FIRST"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "DisplaySeq Ordering".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Send turn 1 targeting both Claude (lower msg_id, slow) and Agy (higher msg_id, fast).
    let sent1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "Compare approaches".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(sent1.user_message.display_seq, Some(1));
    assert_eq!(sent1.triggered_messages.len(), 2);
    assert!(sent1.triggered_messages.iter().all(|m| m.display_seq.is_none()));
    let claude_mid = sent1
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Claude))
        .unwrap()
        .msg_id;
    let agy_mid = sent1
        .triggered_messages
        .iter()
        .find(|m| m.sender == RoomSender::Vendor(Vendor::Agy))
        .unwrap()
        .msg_id;
    assert!(claude_mid < agy_mid);

    // Wait for Agy to finish Done while Claude is still streaming.
    for _ in 0..300 {
        let m = h.engine.storage().get_room_message(agy_mid).unwrap().unwrap();
        if m.status == RoomMessageStatus::Done && claude_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // While Claude is still active (`display_seq: None`), `get_room_detail` returns committed
    // rows first (`user`, `agy`) followed by active `claude` (`display_seq: None`).
    let mid_detail = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let mid_ids: Vec<(i64, Option<i64>)> = mid_detail
        .messages
        .iter()
        .map(|m| (m.msg_id, m.display_seq))
        .collect();
    assert_eq!(
        mid_ids,
        vec![
            (sent1.user_message.msg_id, Some(1)),
            (agy_mid, Some(2)),
            (claude_mid, None),
        ],
        "committed rows in display_seq ASC followed by active row: {mid_ids:?}"
    );

    // Send mid-run User message #2 (`display_seq = 3`) while Claude (`claude_mid`) is STILL running!
    let sent2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity quick follow-up".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(sent2.user_message.display_seq, Some(3));
    let agy2_mid = sent2.triggered_messages[0].msg_id;
    for _ in 0..300 {
        let m = h.engine.storage().get_room_message(agy2_mid).unwrap().unwrap();
        if m.status == RoomMessageStatus::Done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let agy2_rec = h.engine.storage().get_room_message(agy2_mid).unwrap().unwrap();
    assert_eq!(agy2_rec.display_seq, Some(4));

    // Attach steps to BOTH `claude_mid` (non-contiguous low msg_id) and `agy_mid` / `agy2_mid`.
    h.engine
        .storage()
        .append_room_step(claude_mid, 1, "tool", "claude_step", "slow work")
        .unwrap();
    h.engine
        .storage()
        .append_room_step(agy_mid, 1, "tool", "agy_step", "fast work")
        .unwrap();
    h.engine
        .storage()
        .append_room_step(agy2_mid, 1, "tool", "agy2_step", "followup work")
        .unwrap();

    // Release slow Claude -> gets `display_seq = 5` (AFTER sent2 & agy2!).
    claude_release.store(true, Ordering::SeqCst);
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );

    // Verify committed order is strictly by `display_seq`: [user1(1), agy1(2), user2(3), agy2(4), claude1(5)]
    // AND non-contiguous `msg_id` (`claude_mid` is smaller than `agy_mid`/`user2`/`agy2`) STILL keeps its steps!
    let full = h.engine.get_room_detail(&rid, 30, None).unwrap();
    let seq_order: Vec<(i64, Option<i64>)> = full
        .messages
        .iter()
        .map(|m| (m.msg_id, m.display_seq))
        .collect();
    assert_eq!(
        seq_order,
        vec![
            (sent1.user_message.msg_id, Some(1)),
            (agy_mid, Some(2)),
            (sent2.user_message.msg_id, Some(3)),
            (agy2_mid, Some(4)),
            (claude_mid, Some(5)),
        ],
        "messages must order strictly by display_seq: {seq_order:?}"
    );
    // Test `attach_steps_for_messages` on a slice where `first_id > last_id` (`user2`, `agy2`, `claude1`)!
    let tail_window = h
        .engine
        .storage()
        .list_room_messages_around(&rid, agy2_mid, 1, 1)
        .unwrap();
    assert!(tail_window.has_older);
    assert!(!tail_window.has_newer);
    assert_eq!(
        tail_window.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![sent2.user_message.msg_id, agy2_mid, claude_mid]
    );
    let claude_in_win = tail_window
        .messages
        .iter()
        .find(|m| m.msg_id == claude_mid)
        .unwrap();
    assert!(
        claude_in_win.steps.iter().any(|s| s.label == "claude_step"),
        "attach_steps_for_messages must use IN(...) so out-of-order msg_id never drops steps: {:?}",
        claude_in_win.steps
    );
    let agy2_in_win = tail_window
        .messages
        .iter()
        .find(|m| m.msg_id == agy2_mid)
        .unwrap();
    assert!(agy2_in_win.steps.iter().any(|s| s.label == "agy2_step"));

    // Pagination `before_msg_id` & `after_msg_id` must window by `display_seq`.
    let before_claude = h
        .engine
        .storage()
        .list_room_messages(&rid, 2, Some(claude_mid))
        .unwrap();
    assert_eq!(
        before_claude.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![sent2.user_message.msg_id, agy2_mid]
    );
    let after_agy1 = h
        .engine
        .storage()
        .list_room_messages_after(&rid, agy_mid, 2)
        .unwrap();
    assert!(after_agy1.has_older);
    assert!(after_agy1.has_newer);
    assert_eq!(
        after_agy1.messages.iter().map(|m| m.msg_id).collect::<Vec<_>>(),
        vec![sent2.user_message.msg_id, agy2_mid]
    );

    // Rewind `FromHere` on `sent2` (`display_seq = 3`) MUST delete `sent2` & `agy2` while
    // preserving delayed reply `claude_mid` (`display_seq = 5`, `reply_to = sent1` at `display_seq = 1`)!
    let from_sent2 = h
        .engine
        .storage()
        .list_room_messages_from(&rid, sent2.user_message.msg_id)
        .unwrap();
    let del_ids: Vec<i64> = from_sent2.iter().map(|m| m.msg_id).collect();
    assert_eq!(
        del_ids,
        vec![sent2.user_message.msg_id, agy2_mid],
        "FromHere on sent2 must NOT delete delayed reply claude_mid rooted at earlier sent1: {del_ids:?}"
    );

    // Active (`display_seq IS NULL`) rows must be excluded from FTS & LIKE search, and
    // `recover_interrupted_room_messages` must assign monotonic `display_seq` on startup recovery.
    let active_row = h
        .engine
        .storage()
        .insert_room_message(&NewRoomMessage {
            room_id: rid.clone(),
            sender: RoomSender::Vendor(Vendor::Codex),
            status: RoomMessageStatus::Streaming,
            mode: RoomTurnMode::Readonly,
            content_md: "UNCOMMITTED_UNIQUE_FTS_TOKEN_98765".to_string(),
            mentions: Vec::new(),
            reply_to_msg_id: Some(sent1.user_message.msg_id),
            auto_round: 0,
            attachment: None,
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(active_row.display_seq, None);
    let fts_hits = h
        .engine
        .storage()
        .search_room_messages(&parley_core::rooms::RoomSearchRequest {
            query: "UNCOMMITTED_UNIQUE_FTS_TOKEN_98765".to_string(),
            room_id: Some(rid.clone()),
            include_archived: false,
            limit: Some(10),
        })
        .unwrap();
    assert!(
        fts_hits.hits.is_empty(),
        "active row with display_seq IS NULL must be excluded from search: {:?}",
        fts_hits.hits
    );
    let recovered = h
        .engine
        .storage()
        .recover_interrupted_room_messages()
        .unwrap();
    assert_eq!(recovered, 1);
    let recovered_rec = h
        .engine
        .storage()
        .get_room_message(active_row.msg_id)
        .unwrap()
        .unwrap();
    assert_eq!(recovered_rec.status, RoomMessageStatus::Cancelled);
    assert_eq!(
        recovered_rec.display_seq,
        Some(6),
        "startup crash recovery must assign monotonic display_seq"
    );
    // Suppress unused import warning on RoomMessageFinish by verifying finish preserves existing seq.
    let finished_again = h
        .engine
        .storage()
        .finish_room_message(
            active_row.msg_id,
            &RoomMessageFinish {
                status: RoomMessageStatus::Cancelled,
                error: "still cancelled".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(finished_again.display_seq, Some(6));

    h.engine.shutdown().await;
}

#[tokio::test]
async fn queued_turn_ceiling_refresh_and_stale_focus_note_update() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("direct_ws");
    std::fs::create_dir_all(&ws).unwrap();

    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_release = Arc::new(AtomicBool::new(false));
    let ae = agy_entered.clone();
    let ar = agy_release.clone();

    let agy_fn: ScriptFn = Arc::new(move |_req, _idx| {
        ae.store(true, Ordering::SeqCst);
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while !ar.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(
            Vendor::Agy,
            "sid_qref_a",
            "AGY_LATE_DELIVERABLE_48_SOUNDS @Claude please wire sound hooks.",
        ))
    });
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_qref_c",
            &format!("Claude reply {idx}"),
        ))
    });

    let h = make_harness(
        tmp.path(),
        |cfg| {
            cfg.arbiter.mode = ArbiterMode::Cli;
            cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
        },
        &[],
        claude_fn,
        noop_fn(),
        agy_fn,
    );
    let call_n = Arc::new(AtomicUsize::new(0));
    let cn = call_n.clone();
    h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
        calls: Arc::new(Mutex::new(Vec::new())),
        handler: Arc::new(move |sys, _| {
            if sys.contains("handoff") {
                return Ok(r#"{"decision":"done","reason":"done"}"#.to_string());
            }
            match cn.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(r#"{"action":"single","targets":["claude"],"allow_write":false,"inflight_actions":{},"focus_notes":{},"reason":"seed"}"#.to_string()),
                1 => Ok(r#"{"action":"single","targets":["agy"],"allow_write":true,"inflight_actions":{},"focus_notes":{"agy":"生成音效"},"reason":"agy write"}"#.to_string()),
                _ => Ok(r#"{"action":"single","targets":["claude"],"allow_write":true,"inflight_actions":{"agy":"keep_and_queue"},"focus_notes":{"claude":"仅修改按键绑定"},"reason":"queue claude"}"#.to_string()),
            }
        }),
    })));

    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Queued Ceiling Refresh".to_string(),
            repo_path: ws.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: true,
            collab_mode: Some(RoomCollabMode::Auto),
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Seed Claude's native session so the queued turn is a resumed delta turn.
    send_and_wait(&h.engine, &rid, "Seed claude").await;

    // Start Agy holding ExclusiveWrite FolderAccessLock.
    let _t1 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "生成 48 个音效".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if agy_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_entered.load(Ordering::SeqCst));

    // Send user message #74 while Agy holds ExclusiveWrite -> queues Claude with stale focus_note.
    let _t2 = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "USER_KEYBIND_FOLLOWUP_74 把锁定改为鼠标中键".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();

    // Wait until Claude's queued turn enters `等待工作区锁...` step behind Agy!
    let mut saw_ws_wait = false;
    for _ in 0..200 {
        let d = h.engine.get_room_detail(&rid, 30, None).unwrap();
        if d.messages.iter().any(|m| {
            m.sender == RoomSender::Vendor(Vendor::Claude)
                && m.status.is_active()
                && m.steps.iter().any(|s| s.label.contains("等待工作区锁"))
        }) {
            saw_ws_wait = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(saw_ws_wait, "Claude queued behind Agy ExclusiveWrite must emit 等待工作区锁 step");

    // Release Agy -> Agy commits with `display_seq > #74.display_seq`, then Claude unblocks!
    agy_release.store(true, Ordering::SeqCst);
    assert!(
        h.engine
            .wait_for_room(RoomWaitRequest {
                room_id: rid.clone(),
                timeout_sec: 5.0,
            })
            .await
            .unwrap()
            .settled
    );

    let recs = h.recorded.lock().unwrap();
    let claude_t2 = recs
        .iter()
        .filter(|r| r.vendor == Vendor::Claude)
        .last()
        .expect("Claude queued turn recorded");
    let pos_user = claude_t2
        .prompt
        .find("USER_KEYBIND_FOLLOWUP_74")
        .expect("Claude must see user follow-up");
    let pos_agy = claude_t2
        .prompt
        .find("AGY_LATE_DELIVERABLE_48_SOUNDS")
        .expect("Claude must see late-finishing Agy via refreshed ceiling_display_seq");
    assert!(
        pos_user < pos_agy,
        "Claude delta must render #74 BEFORE late-finishing #73 (true display_seq order): {}",
        claude_t2.prompt
    );
    assert!(
        claude_t2
            .prompt
            .contains("completed AFTER this routing note was drafted"),
        "stale arbiter focus_note must append Updated context caveat when peer finished while queued: {}",
        claude_t2.prompt
    );
    drop(recs);
    h.engine.shutdown().await;
}

#[tokio::test]
async fn semaphore_not_pinned_behind_agy_folder_lock() {
    let tmp = TempDir::new().unwrap();
    let ws1 = tmp.path().join("ws1");
    std::fs::create_dir_all(&ws1).unwrap();

    let agy_entered = Arc::new(AtomicBool::new(false));
    let agy_release = Arc::new(AtomicBool::new(false));
    let ae = agy_entered.clone();
    let ar = agy_release.clone();

    // Barrier for 3 concurrent Claude turns in Rooms 2, 3, 4: ALL 3 must enter simultaneously
    // while Room 1's Claude is waiting on Room 1's Agy ExclusiveWrite lock!
    let other_rooms_entered = Arc::new(AtomicUsize::new(0));
    let other_rooms_release = Arc::new(AtomicBool::new(false));
    let ore = other_rooms_entered.clone();
    let orr = other_rooms_release.clone();

    let agy_fn: ScriptFn = Arc::new(move |_req, _idx| {
        ae.store(true, Ordering::SeqCst);
        let dl = std::time::Instant::now() + Duration::from_secs(10);
        while !ar.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(ok_turn(Vendor::Agy, "sid_sem_a", "Agy done"))
    });
    let claude_fn: ScriptFn = Arc::new(move |req, _idx| {
        if req.prompt.contains("OTHER_ROOM_CONCURRENT_PROBE") {
            ore.fetch_add(1, Ordering::SeqCst);
            let dl = std::time::Instant::now() + Duration::from_secs(8);
            while !orr.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(ok_turn(Vendor::Claude, "sid_sem_c", "Claude done"))
    });

    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid1 = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Room 1 Holder".to_string(),
            repo_path: ws1.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            members: vec![Vendor::Claude, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Room 1 Agy grabs ExclusiveWrite lock.
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid1.clone(),
            text: "@Antigravity hold lock".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        if agy_entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(agy_entered.load(Ordering::SeqCst));

    // Room 1 Claude tries Write -> blocks on Room 1's FolderAccessLock (must DROP restricted permit!).
    let _ = h
        .engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid1.clone(),
            text: "@Claude wait behind agy".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    for _ in 0..200 {
        let d = h.engine.get_room_detail(&rid1, 10, None).unwrap();
        if d.messages.iter().any(|m| {
            m.sender == RoomSender::Vendor(Vendor::Claude)
                && m.steps.iter().any(|s| s.label.contains("等待工作区锁"))
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // Launch 3 concurrent Claude turns in Rooms 2, 3, 4. If Room 1 Claude had pinned a permit,
    // only 2 of these 3 could ever enter concurrently!
    let mut other_rids = Vec::new();
    for i in 2..=4 {
        let rid_i = h
            .engine
            .create_room(CreateRoomRequest {
                title: format!("Room {i}"),
                members: vec![Vendor::Claude],
                auto_chat_enabled: false,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid_i.clone(),
                text: format!("OTHER_ROOM_CONCURRENT_PROBE {i}"),
                ..Default::default()
            })
            .await
            .unwrap();
        other_rids.push(rid_i);
    }

    for _ in 0..300 {
        if other_rooms_entered.load(Ordering::SeqCst) == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        other_rooms_entered.load(Ordering::SeqCst),
        3,
        "All 3 global Claude/Codex semaphore permits must remain free while Room 1 Claude waits on Agy's FolderAccessLock"
    );

    // Release everything cleanly and verify Room 1 Claude completes.
    other_rooms_release.store(true, Ordering::SeqCst);
    agy_release.store(true, Ordering::SeqCst);
    for rid in std::iter::once(rid1.clone()).chain(other_rids.into_iter()) {
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid,
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
    }
    h.engine.shutdown().await;
}

#[tokio::test]
async fn run_serial_choice_pause_error_abort_cancel_and_restart_and_no_newer_user_leak() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();

    // Part A: Leg 1 emits parley-choices -> Leg 2 MUST be cancelled/paused and never run.
    {
        let agy_calls = Arc::new(AtomicUsize::new(0));
        let ac = agy_calls.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_ser_ch_c",
                "Pick option:\n```parley-choices\n{\"id\":\"q1\",\"question\":\"Which?\",\"options\":[{\"id\":\"a\",\"label\":\"A\"}]}\n```",
            ))
        });
        let agy_fn: ScriptFn = Arc::new(move |_req, _| {
            ac.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Agy, "sid_ser_ch_a", "should not run"))
        });
        let ws = tmp.path().join("ws_a");
        std::fs::create_dir_all(&ws).unwrap();
        let h = make_harness(&tmp.path().join("pa"), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial Choice".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: false,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Sequential work".to_string(),
                collab_mode: Some(RoomCollabMode::SequentialDev),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        assert_eq!(agy_calls.load(Ordering::SeqCst), 0, "Leg 2 must not run after Leg 1 choice block");
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        let agy_m = d.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Agy)).unwrap();
        assert_eq!(agy_m.status, RoomMessageStatus::Cancelled);
        h.engine.shutdown().await;
    }

    // Part B: Leg 1 ends Error -> Leg 2 MUST be aborted and never run.
    {
        let agy_calls = Arc::new(AtomicUsize::new(0));
        let ac = agy_calls.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(TurnResult {
                ok: false,
                exit_code: 1,
                error: "Leg 1 build failure".to_string(),
                ..Default::default()
            })
        });
        let agy_fn: ScriptFn = Arc::new(move |_req, _| {
            ac.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Agy, "sid_ser_err_a", "should not run"))
        });
        let ws = tmp.path().join("ws_b");
        std::fs::create_dir_all(&ws).unwrap();
        let h = make_harness(&tmp.path().join("pb"), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial Error".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: false,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Sequential build".to_string(),
                collab_mode: Some(RoomCollabMode::SequentialDev),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        assert_eq!(agy_calls.load(Ordering::SeqCst), 0, "Leg 2 must not run after Leg 1 Error");
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        let agy_m = d.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Agy)).unwrap();
        assert_eq!(agy_m.status, RoomMessageStatus::Cancelled);
        h.engine.shutdown().await;
    }

    // Part C: CancelAndRestart on Leg 1 MUST also cancel queued Leg 2!
    {
        let c_entered = Arc::new(AtomicBool::new(false));
        let ce = c_entered.clone();
        let claude_fn: ScriptFn = Arc::new(move |req, idx| {
            if idx == 0 {
                ce.store(true, Ordering::SeqCst);
                let dl = std::time::Instant::now() + Duration::from_secs(10);
                while std::time::Instant::now() < dl {
                    if req.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
                        return Ok(TurnResult {
                            ok: false,
                            exit_code: -1,
                            error: "Cancelled".to_string(),
                            ..Default::default()
                        });
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Ok(ok_turn(Vendor::Claude, "sid_ser_cr_c", "Claude restarted ok"))
        });
        let codex_calls = Arc::new(AtomicUsize::new(0));
        let xc = codex_calls.clone();
        let codex_fn: ScriptFn = Arc::new(move |_req, _| {
            xc.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Codex, "sid_ser_cr_x", "superseded leg 2"))
        });
        let agy_fn: ScriptFn = Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "sid_ser_cr_a", "Agy ok")));
        let ws = tmp.path().join("ws_c");
        std::fs::create_dir_all(&ws).unwrap();
        let h = make_harness(
            &tmp.path().join("pc"),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
            },
            &[],
            claude_fn,
            codex_fn,
            agy_fn,
        );
        let call_n = Arc::new(AtomicUsize::new(0));
        let cn = call_n.clone();
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("handoff") {
                    return Ok(r#"{"decision":"done","reason":"done"}"#.to_string());
                }
                if cn.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(r#"{"action":"sequential_dev","targets":["claude","codex"],"allow_write":true,"inflight_actions":{},"focus_notes":{},"reason":"serial"}"#.to_string())
                } else {
                    Ok(r#"{"action":"single","targets":["agy"],"allow_write":false,"inflight_actions":{"claude":"cancel_and_restart"},"focus_notes":{},"reason":"redirect"}"#.to_string())
                }
            }),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial CancelAndRestart".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
                auto_chat_enabled: true,
                collab_mode: Some(RoomCollabMode::Auto),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Start serial".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        for _ in 0..200 {
            if c_entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(c_entered.load(Ordering::SeqCst));
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Cancel and switch direction".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        assert_eq!(
            codex_calls.load(Ordering::SeqCst),
            0,
            "Queued serial Leg 2 (Codex) MUST NOT run after CancelAndRestart cancelled Leg 1 (Claude)"
        );
        h.engine.shutdown().await;
    }

    // Part D: Concurrent newer user message during Leg 1 must NOT leak into Leg 2's prompt.
    {
        let c_entered = Arc::new(AtomicBool::new(false));
        let c_release = Arc::new(AtomicBool::new(false));
        let ce = c_entered.clone();
        let cr = c_release.clone();
        let claude_fn: ScriptFn = Arc::new(move |_req, _| {
            ce.store(true, Ordering::SeqCst);
            let dl = std::time::Instant::now() + Duration::from_secs(10);
            while !cr.load(Ordering::SeqCst) && std::time::Instant::now() < dl {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(ok_turn(Vendor::Claude, "sid_ser_leak_c", "LEG1_DELIVERABLE_111"))
        });
        let codex_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(ok_turn(Vendor::Codex, "sid_ser_leak_x", "LEG2_DONE"))
        });
        let agy_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(ok_turn(Vendor::Agy, "sid_ser_leak_a", "AGY_UNRELATED_DONE"))
        });
        let ws = tmp.path().join("ws_d");
        std::fs::create_dir_all(&ws).unwrap();
        let h = make_harness(&tmp.path().join("pd"), |_| {}, &[], claude_fn, codex_fn, agy_fn);
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial No Leak".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
                auto_chat_enabled: false,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Original serial task".to_string(),
                targets: vec![Vendor::Claude, Vendor::Codex],
                collab_mode: Some(RoomCollabMode::SequentialDev),
                ..Default::default()
            })
            .await
            .unwrap();
        for _ in 0..200 {
            if c_entered.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(c_entered.load(Ordering::SeqCst));
        // Send unrelated newer user message targeting Agy while Leg 1 is running.
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "UNRELATED_NEWER_USER_MSG_888".to_string(),
                targets: vec![Vendor::Agy],
                collab_mode: Some(RoomCollabMode::Discuss),
                ..Default::default()
            })
            .await
            .unwrap();
        c_release.store(true, Ordering::SeqCst);
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        let recs = h.recorded.lock().unwrap();
        let codex_leg2 = recs
            .iter()
            .find(|r| r.vendor == Vendor::Codex)
            .expect("Codex Leg 2 ran");
        assert!(
            codex_leg2.prompt.contains("LEG1_DELIVERABLE_111"),
            "Leg 2 must see Leg 1 deliverable: {}",
            codex_leg2.prompt
        );
        assert!(
            !codex_leg2.prompt.contains("UNRELATED_NEWER_USER_MSG_888"),
            "Leg 2 must NOT leak concurrent unrelated newer user message: {}",
            codex_leg2.prompt
        );
        drop(recs);
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn p1_p2_regressions_cancelled_write_fingerprint_serial_retry_and_deterministic_ping_pong() {
    let tmp = TempDir::new().unwrap();

    // 1. P1 #4: Cancelled Write turn that reached model (`api_calls > 0`) MUST persist
    //    `last_state_fingerprint` so the next Readonly turn emits `Write permission back to READ-ONLY`.
    {
        let ws = tmp.path().join("ws_fp");
        std::fs::create_dir_all(&ws).unwrap();
        let claude_fn: ScriptFn = Arc::new(|_req, idx| match idx {
            0 => Ok(ok_turn(Vendor::Claude, "sid_fp_c", "Turn 1 RO ok")),
            1 => Ok(TurnResult {
                ok: false,
                exit_code: -1,
                session_id: "sid_fp_c".to_string(),
                raw_text: "Partial write work".to_string(),
                error: "Cancelled".to_string(),
                api_calls: Some(2),
                last_turn_context_tokens: Some(12_000),
                ..Default::default()
            }),
            _ => Ok(ok_turn(Vendor::Claude, "sid_fp_c", "Turn 3 RO ok")),
        });
        let h = make_harness(&tmp.path().join("h_fp"), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Fingerprint Persist".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude],
                auto_chat_enabled: false,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;

        // Turn 1: Readonly (establishes session + RO fingerprint)
        send_and_wait(&h.engine, &rid, "Analyze").await;
        // Turn 2: Write turn that reaches model (`api_calls: 2`) then fails/cancels!
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Edit code".to_string(),
                allow_write: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        // Turn 3: Readonly -> MUST emit `Write permission back to READ-ONLY`!
        send_and_wait(&h.engine, &rid, "Just discuss now").await;
        let recs = h.recorded.lock().unwrap();
        let t3 = recs
            .iter()
            .filter(|r| r.vendor == Vendor::Claude)
            .last()
            .expect("Turn 3 recorded");
        assert!(
            t3.prompt.contains("Write permission back to READ-ONLY"),
            "Resumed RO turn after cancelled Write turn must emit READ-ONLY delta: {}",
            t3.prompt
        );
        drop(recs);
        h.engine.shutdown().await;
    }

    // 2. P2 #8: Deterministic auto-chat (`max_rounds == 0`) ping-pong guard stops Codex<->Agy loop.
    {
        let codex_calls = Arc::new(AtomicUsize::new(0));
        let agy_calls = Arc::new(AtomicUsize::new(0));
        let xc = codex_calls.clone();
        let ac = agy_calls.clone();
        let codex_fn: ScriptFn = Arc::new(move |_req, idx| {
            xc.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(
                Vendor::Codex,
                "sid_pp_x",
                &format!("Codex round {idx}: @Antigravity please take another look"),
            ))
        });
        let agy_fn: ScriptFn = Arc::new(move |_req, idx| {
            ac.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(
                Vendor::Agy,
                "sid_pp_a",
                &format!("Agy round {idx}: @Codex please double check"),
            ))
        });
        let h = make_harness(&tmp.path().join("h_pp"), |_| {}, &[], noop_fn(), codex_fn, agy_fn);
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Deterministic PingPong".to_string(),
                members: vec![Vendor::Codex, Vendor::Agy],
                auto_chat_enabled: true,
                auto_chat_max_rounds: Some(0), // unlimited
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        send_and_wait(&h.engine, &rid, "@Codex start loop").await;
        let total = codex_calls.load(Ordering::SeqCst) + agy_calls.load(Ordering::SeqCst);
        assert!(
            total <= 12,
            "Deterministic unlimited auto-chat ping-pong must stop cleanly within soft cap, got {total}"
        );
        h.engine.shutdown().await;
    }

    // 3. P2 #9: Retrying SequentialDev Leg 2 (`auto_round == 0`, Write) MUST still see Leg 1!
    {
        let ws = tmp.path().join("ws_retry");
        std::fs::create_dir_all(&ws).unwrap();
        let agy_attempt = Arc::new(AtomicUsize::new(0));
        let aa = agy_attempt.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(ok_turn(Vendor::Claude, "sid_sr_c", "LEG1_OUTPUT_MARKER_555"))
        });
        let agy_fn: ScriptFn = Arc::new(move |_req, _| {
            if aa.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(TurnResult {
                    ok: false,
                    exit_code: 1,
                    error: "transient Leg 2 failure".to_string(),
                    ..Default::default()
                })
            } else {
                Ok(ok_turn(Vendor::Agy, "sid_sr_a", "Leg 2 retried ok"))
            }
        });
        let h = make_harness(&tmp.path().join("h_sr"), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial Leg 2 Retry".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Agy],
                auto_chat_enabled: false,
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        let _ = h
            .engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "Do serial steps".to_string(),
                collab_mode: Some(RoomCollabMode::SequentialDev),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        let failed_leg2 = d
            .messages
            .iter()
            .find(|m| m.sender == RoomSender::Vendor(Vendor::Agy) && m.status == RoomMessageStatus::Error)
            .expect("failed Leg 2 msg");
        let _ = h
            .engine
            .retry_room_message(&rid, failed_leg2.msg_id)
            .await
            .unwrap();
        assert!(
            h.engine
                .wait_for_room(RoomWaitRequest {
                    room_id: rid.clone(),
                    timeout_sec: 5.0,
                })
                .await
                .unwrap()
                .settled
        );
        let recs = h.recorded.lock().unwrap();
        let retried_leg2 = recs
            .iter()
            .filter(|r| r.vendor == Vendor::Agy)
            .last()
            .expect("retried Leg 2 recorded");
        assert!(
            retried_leg2.prompt.contains("LEG1_OUTPUT_MARKER_555"),
            "Retried SequentialDev Leg 2 must see Leg 1's completed output: {}",
            retried_leg2.prompt
        );
        drop(recs);
        h.engine.shutdown().await;
    }

    // 4. P2 #12: Isolated RO overlay crash marker auto-resets dirty worktree on startup recovery.
    {
        let repo = tmp.path().join("ro_crash_repo");
        std::fs::create_dir_all(&repo).unwrap();
        init_repo(&repo);
        let h = make_harness(&tmp.path().join("h_ro"), |_| {}, &[], noop_fn(), noop_fn(), noop_fn());
        let cfg = h.engine.config_snapshot();
        let rcfg = parley_core::config::RepoConfig::default();
        let wt_mgr = parley_core::git_ops::WorktreeManager::new(h.engine.storage().clone());
        let slot = wt_mgr
            .ensure_slot(&cfg, &repo, "claude", "main", &rcfg)
            .unwrap();
        let wt = PathBuf::from(&slot.worktree_path);
        // Simulate a crash mid-RO-overlay: write dirty overlay file + crash marker in `.git`.
        std::fs::write(wt.join("LEAKED_OVERLAY_FILE.txt"), "dirty").unwrap();
        let dot_git_raw = std::fs::read_to_string(wt.join(".git")).unwrap();
        let gitdir = dot_git_raw
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))
            .unwrap()
            .trim();
        let gitdir_path = if Path::new(gitdir).is_absolute() {
            PathBuf::from(gitdir)
        } else {
            wt.join(gitdir)
        };
        let marker = gitdir_path.join("parley-ro-overlay.marker");
        std::fs::write(&marker, "msg_id=99\n").unwrap();
        assert!(wt.join("LEAKED_OVERLAY_FILE.txt").exists());
        assert!(marker.exists());

        // Calling startup recovery (`recover_interrupted_room_messages`) must auto-clean the slot!
        let _ = h.engine.storage().recover_interrupted_room_messages().unwrap();
        assert!(
            !wt.join("LEAKED_OVERLAY_FILE.txt").exists(),
            "RO overlay crash recovery must clean leftover overlay files"
        );
        assert!(
            !marker.exists(),
            "RO overlay crash recovery must remove marker after cleaning"
        );
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn run_serial_arbiter_stop_loss_skips_cancelled_leg2_and_preserves_uncancelled_leg3() {
    use parley_core::config::{ArbiterCliConfig, ArbiterMode};

    let tmp = TempDir::new().unwrap();

    // Case 1: 2-leg SequentialDev `[Claude, Codex]` with arbiter_managed; Claude emits explicit
    // blocker and `decide_stop_loss` returns `cancel_vendors: ["codex"]` -> Codex MUST stay
    // `Cancelled` and NEVER execute!
    {
        let codex_calls = Arc::new(AtomicUsize::new(0));
        let xc = codex_calls.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_ser_sl2_c",
                "Blocked pending schema decision; cannot proceed until you confirm option A or B.",
            ))
        });
        let codex_fn: ScriptFn = Arc::new(move |_req, _| {
            xc.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Codex, "sid_ser_sl2_x", "codex must not run"))
        });
        let ws = tmp.path().join("ws_sl2");
        std::fs::create_dir_all(&ws).unwrap();
        let h = make_harness(
            &tmp.path().join("h_sl2"),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
            },
            &[],
            claude_fn,
            codex_fn,
            noop_fn(),
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("stop-loss") {
                    Ok(r#"{"cancel_vendors":["codex"],"reason":"Leg 1 blocked pending user decision"}"#.to_string())
                } else if sys.contains("handoff") {
                    Ok(r#"{"decision":"done","reason":"done"}"#.to_string())
                } else {
                    Ok(r#"{"action":"sequential_dev","targets":["claude","codex"],"allow_write":true,"inflight_actions":{},"focus_notes":{},"reason":"serial"}"#.to_string())
                }
            }),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial StopLoss 2-Leg".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Codex],
                auto_chat_enabled: true,
                collab_mode: Some(RoomCollabMode::Auto),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        send_and_wait(&h.engine, &rid, "Sequential schema migration").await;
        assert_eq!(
            codex_calls.load(Ordering::SeqCst),
            0,
            "Stop-loss cancelled Leg 2 (Codex) MUST NOT execute"
        );
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        let codex_m = d
            .messages
            .iter()
            .find(|m| m.sender == RoomSender::Vendor(Vendor::Codex))
            .expect("Codex message present");
        assert_eq!(
            codex_m.status,
            RoomMessageStatus::Cancelled,
            "Stop-loss cancelled Leg 2 must remain Cancelled, not flipped back to Done"
        );
        h.engine.shutdown().await;
    }

    // Case 2: 3-leg SequentialDev `[Claude, Codex, Agy]` where `decide_stop_loss` cancels ONLY
    // Leg 2 (`codex`) while keeping Leg 3 (`agy`) -> Codex MUST NOT run (`Cancelled`), Agy MUST run (`Done`).
    {
        let codex_calls = Arc::new(AtomicUsize::new(0));
        let agy_calls = Arc::new(AtomicUsize::new(0));
        let xc = codex_calls.clone();
        let ac = agy_calls.clone();
        let claude_fn: ScriptFn = Arc::new(|_req, _| {
            Ok(ok_turn(
                Vendor::Claude,
                "sid_ser_sl3_c",
                "Blocked pending frontend key; cannot proceed on Codex UI leg, but Agy docs still valid.",
            ))
        });
        let codex_fn: ScriptFn = Arc::new(move |_req, _| {
            xc.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Codex, "sid_ser_sl3_x", "codex must not run"))
        });
        let agy_fn: ScriptFn = Arc::new(move |_req, _| {
            ac.fetch_add(1, Ordering::SeqCst);
            Ok(ok_turn(Vendor::Agy, "sid_ser_sl3_a", "Agy Leg 3 ran cleanly"))
        });
        let ws = tmp.path().join("ws_sl3");
        std::fs::create_dir_all(&ws).unwrap();
        let h = make_harness(
            &tmp.path().join("h_sl3"),
            |cfg| {
                cfg.arbiter.mode = ArbiterMode::Cli;
                cfg.arbiter.cli = ArbiterCliConfig::default_for_vendor(Vendor::Agy);
            },
            &[],
            claude_fn,
            codex_fn,
            agy_fn,
        );
        h.engine.arbiter().set_mock_transport(Some(Arc::new(ScriptedArbiterMock {
            calls: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(move |sys, _| {
                if sys.contains("stop-loss") {
                    Ok(r#"{"cancel_vendors":["codex"],"reason":"cancel codex leg only; keep agy"}"#.to_string())
                } else if sys.contains("handoff") {
                    Ok(r#"{"decision":"done","reason":"done"}"#.to_string())
                } else {
                    Ok(r#"{"action":"sequential_dev","targets":["claude","codex","agy"],"allow_write":true,"inflight_actions":{},"focus_notes":{},"reason":"3-leg serial"}"#.to_string())
                }
            }),
        })));
        let rid = h
            .engine
            .create_room(CreateRoomRequest {
                title: "Serial StopLoss 3-Leg".to_string(),
                repo_path: ws.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
                auto_chat_enabled: true,
                collab_mode: Some(RoomCollabMode::Auto),
                ..Default::default()
            })
            .unwrap()
            .room
            .room_id;
        send_and_wait(&h.engine, &rid, "3-leg sequential work").await;
        assert_eq!(codex_calls.load(Ordering::SeqCst), 0, "Cancelled Leg 2 must not execute");
        assert_eq!(agy_calls.load(Ordering::SeqCst), 1, "Uncancelled Leg 3 must still execute");
        let d = h.engine.get_room_detail(&rid, 20, None).unwrap();
        let codex_m = d.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Codex)).unwrap();
        let agy_m = d.messages.iter().find(|m| m.sender == RoomSender::Vendor(Vendor::Agy)).unwrap();
        assert_eq!(codex_m.status, RoomMessageStatus::Cancelled);
        assert_eq!(agy_m.status, RoomMessageStatus::Done);
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn delete_room_and_delete_message_sweep_historical_sessions_and_subagents() {
    let tmp = TempDir::new().unwrap();
    let h = make_harness(
        &tmp.path().join("h_del_hist"),
        |cfg| {
            cfg.isolate_claude_home = true;
        },
        &[],
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Claude, "11111111-1111-1111-1111-111111111111", "ok claude"))),
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Codex, "codex-cur-11111111", "ok codex"))),
        Arc::new(|_req, _| Ok(ok_turn(Vendor::Agy, "agy-cur-11111111", "ok agy"))),
    );
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "Full Cleanup Room".to_string(),
            repo_path: String::new(),
            edit_mode: RoomEditMode::Isolated,
            members: vec![Vendor::Claude, Vendor::Codex, Vendor::Agy],
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;

    // Run 1 turn so current member sessions exist and room_data_dir is populated.
    send_and_wait(&h.engine, &rid, "hello").await;
    let cfg = h.engine.config_snapshot();
    let room_data_dir = cfg.room_data_dir(&rid);
    std::fs::create_dir_all(&room_data_dir).unwrap();

    // Plant historical logs from earlier failed/reset turns (NOT stored in current room_members!):
    // - An earlier Claude session
    // - An earlier Agy Turn-1 cancelled session + child subagent conversation_id
    // - An earlier Codex thread_id
    std::fs::write(
        room_data_dir.join("msg_500_claude.jsonl"),
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"22222222-2222-2222-2222-222222222222\"}\n",
    )
    .unwrap();
    std::fs::write(
        room_data_dir.join("msg_501_agy.jsonl"),
        concat!(
            "{\"event\":\"init\",\"conversation_id\":\"agy-orphan-501\"}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"agy-orphan-501\",\"step_type\":\"subagent\",\"subagent_info\":{\"subagents\":[{\"type_name\":\"research\",\"role\":\"helper\",\"conversation_id\":\"agy-child-sub-501\"}]}}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        room_data_dir.join("msg_502_codex.jsonl"),
        "{\"type\":\"thread.started\",\"thread_id\":\"codex-orphan-502\"}\n",
    )
    .unwrap();

    // Plant Claude auto-memory under the room's dedicated Parley default workspace project dir.
    let default_ws = cfg.rooms_dir().join(&rid).join("workspace");
    let room_slug = parley_core::runners::claude_pty::encode_claude_project_slug(&default_ws);
    let claude_room_proj = cfg.claude_home().join("projects").join(&room_slug);
    std::fs::create_dir_all(claude_room_proj.join("memory")).unwrap();
    std::fs::write(claude_room_proj.join("memory").join("MEMORY.md"), "# temp\n").unwrap();

    let del = h.engine.delete_room(&rid).await.unwrap();
    assert!(del.deleted);
    let cleaned_ids: Vec<&str> = del.cleanups.iter().map(|c| c.session_id.as_str()).collect();
    for expected in [
        "11111111-1111-1111-1111-111111111111",
        "22222222-2222-2222-2222-222222222222",
        "agy-cur-11111111",
        "agy-orphan-501",
        "agy-child-sub-501",
        "codex-cur-11111111",
        "codex-orphan-502",
    ] {
        assert!(
            cleaned_ids.contains(&expected),
            "delete_room must sweep {expected:?}; got {cleaned_ids:?}"
        );
    }
    assert!(
        !claude_room_proj.exists(),
        "delete_room must recursively delete Claude's Parley room-workspace project dir (including memory/)"
    );
    assert!(!room_data_dir.exists(), "room_data_dir must be removed");
    h.engine.shutdown().await;
}

// --- Field feedback on v0.1.12 (2026-12-22): long jobs driven from a folder without Git ---

async fn write_turn(engine: &ParleyEngine, rid: &str, text: &str) -> parley_core::rooms::RoomMessageRecord {
    let sent = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.to_string(),
            text: text.to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let id = sent.triggered_messages[0].msg_id;
    let w = engine
        .wait_for_room(RoomWaitRequest { room_id: rid.to_string(), timeout_sec: 30.0 })
        .await
        .unwrap();
    assert!(w.settled);
    engine
        .get_room_detail(rid, 50, None)
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.msg_id == id)
        .unwrap()
}

fn trust_toml(engine: &ParleyEngine, dir: &Path, body: &str) {
    std::fs::write(dir.join(".parley.toml"), body).unwrap();
    engine.trust_repo_config(&dir.to_string_lossy(), None).unwrap();
}

/// `test_cmd` never ran in a folder without Git, a run Parley stopped looked like an ordinary
/// failure, and one result file over 5 MB undid the whole turn.
#[tokio::test]
async fn plain_folder_runs_test_cmd_and_keeps_big_result_files() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("optics");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..20 {
        std::fs::write(dir.join(format!("untouched_{i}.txt")), "same\n").unwrap();
    }
    std::fs::write(dir.join("lens.txt"), "v0\n").unwrap();
    let claude_fn: ScriptFn = Arc::new(|req, idx| {
        std::fs::write(req.cwd.join("lens.txt"), format!("v{}\n", idx + 1))?;
        if idx == 0 {
            std::fs::write(req.cwd.join("result.bin"), vec![7u8; 6 * 1024 * 1024])?;
        }
        Ok(ok_turn(Vendor::Claude, "sid_plain_test", "done"))
    });
    let h = make_harness(&tmp.path().join("home"), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    trust_toml(&h.engine, &dir, "[parley]\ntest_cmd = 'echo metric too low& exit 3'\n");
    let room = h
        .engine
        .create_room(CreateRoomRequest {
            title: "optics".to_string(),
            repo_path: dir.to_string_lossy().to_string(),
            ..Default::default()
        })
        .unwrap();
    let rid = room.room.room_id.clone();

    let m1 = write_turn(&h.engine, &rid, "@Claude optimise").await;
    let att = m1.attachment.clone().unwrap();
    assert_eq!(att.kind, "code_change", "{:?}", att.hard_blocks);
    assert_eq!(att.test_exit_code, Some(3));
    assert!(att.test_output.contains("metric too low"));
    assert!(dir.join("result.bin").is_file(), "a big result file must not undo the turn");
    assert!(att.warnings.iter().any(|w| w.contains("result.bin")), "{:?}", att.warnings);

    // Only the changed file keeps its pre-turn copy.
    let pre = tmp
        .path()
        .join("home/data/rooms")
        .join(&rid)
        .join("snapshots")
        .join(format!("msg_{}", m1.msg_id))
        .join("pre");
    let kept: Vec<String> = std::fs::read_dir(&pre)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(kept, vec!["lens.txt".to_string()]);
    assert!(h.engine.revert_room_message(&rid, m1.msg_id).await.unwrap().reverted);
    assert_eq!(std::fs::read_to_string(dir.join("lens.txt")).unwrap(), "v0\n");

    // The limit is configurable, and hitting it is reported as a timeout.
    trust_toml(
        &h.engine,
        &dir,
        "[parley]\ntest_cmd = 'ping -n 60 127.0.0.1 >nul'\ntest_timeout_sec = 10\n",
    );
    let att = write_turn(&h.engine, &rid, "@Claude again").await.attachment.unwrap();
    assert_eq!(att.test_exit_code, Some(124));
    assert!(att.test_output.contains("test_timeout_sec"), "{}", att.test_output);
    h.engine.shutdown().await;
}

/// `readonly_paths` apply without trust, cost the turn nothing else, and keep the other version.
#[tokio::test]
async fn readonly_paths_are_put_back_in_every_edit_mode() {
    for mode in ["plain", "direct", "isolated"] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("work");
        std::fs::create_dir_all(dir.join("Raw_Data")).unwrap();
        std::fs::write(dir.join("Raw_Data/a.csv"), "original\n").unwrap();
        std::fs::write(dir.join("Raw_Data/b.csv"), "keep me\n").unwrap();
        std::fs::write(dir.join(".parley.toml"), "[parley]\nreadonly_paths = [\"raw_data\"]\n").unwrap();
        if mode != "plain" {
            init_repo(&dir);
        }
        let claude_fn: ScriptFn = Arc::new(|req, idx| {
            assert!(req.prompt.contains("raw_data"), "the agent is told about read-only paths");
            std::fs::write(req.cwd.join("Raw_Data/a.csv"), "tampered\n")?;
            std::fs::write(req.cwd.join("Raw_Data/new.csv"), "stray\n")?;
            std::fs::remove_file(req.cwd.join("Raw_Data/b.csv"))?;
            if idx == 0 {
                std::fs::write(req.cwd.join("notes.txt"), "useful work\n")?;
            }
            Ok(ok_turn(Vendor::Claude, "sid_ro", "done"))
        });
        let h = make_harness(&tmp.path().join("home"), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
        let room = h
            .engine
            .create_room(CreateRoomRequest {
                title: mode.to_string(),
                repo_path: dir.to_string_lossy().to_string(),
                edit_mode: if mode == "isolated" { RoomEditMode::Isolated } else { RoomEditMode::Direct },
                ..Default::default()
            })
            .unwrap();
        let rid = room.room.room_id.clone();
        let m1 = write_turn(&h.engine, &rid, "@Claude go").await;
        let att = m1.attachment.clone().unwrap_or_else(|| panic!("{mode}: no card ({})", m1.error));
        assert_eq!(att.kind, "code_change", "{mode}: {:?}", att.hard_blocks);
        assert_eq!(att.changed_files, vec!["notes.txt".to_string()], "{mode}");
        assert!(att.warnings.iter().any(|w| w.contains("3 个只读路径")), "{mode}: {:?}", att.warnings);
        let cwd = h.recorded.lock().unwrap()[0].cwd.clone();
        let check = |label: &str| {
            assert_eq!(std::fs::read_to_string(cwd.join("Raw_Data/a.csv")).unwrap().trim(), "original", "{mode} {label}");
            assert_eq!(std::fs::read_to_string(cwd.join("Raw_Data/b.csv")).unwrap().trim(), "keep me", "{mode} {label}");
            assert!(!cwd.join("Raw_Data/new.csv").exists(), "{mode} {label}");
        };
        check("after turn 1");
        assert!(cwd.join("notes.txt").is_file());
        if mode != "isolated" {
            let copy = tmp
                .path()
                .join("home/data/rooms")
                .join(&rid)
                .join(format!("msg_{}_readonly/Raw_Data/a.csv", m1.msg_id));
            assert_eq!(std::fs::read_to_string(copy).unwrap(), "tampered\n", "{mode}");
        }

        // A turn that touched nothing else still says what happened.
        let att = write_turn(&h.engine, &rid, "@Claude again").await.attachment.unwrap();
        assert_eq!((att.kind.as_str(), att.reverted), ("readonly_violation", true), "{mode}");
        check("after turn 2");
        h.engine.shutdown().await;
    }
}

/// Members writing to one folder at the same time had no snapshot at all: no card, no undo, no
/// tests, no safety scan. The batch now shares one, reported by whoever finishes last.
#[tokio::test]
async fn parallel_batch_in_one_folder_gets_one_card_with_tests_and_undo() {
    for git in [false, true] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("shared");
        std::fs::create_dir_all(&dir).unwrap();
        if git {
            init_repo(&dir);
        } else {
            std::fs::write(dir.join("hello.txt"), "initial line\n").unwrap();
        }
        let writer = |vendor: Vendor, file: &'static str, wait: u64| -> ScriptFn {
            Arc::new(move |req, _| {
                std::fs::write(req.cwd.join(file), "new\n")?;
                if vendor == Vendor::Claude {
                    std::fs::write(req.cwd.join("hello.txt"), "edited\n")?;
                }
                std::thread::sleep(Duration::from_millis(wait));
                Ok(ok_turn(vendor, &format!("sid_{vendor}"), "done"))
            })
        };
        let h = make_harness(
            &tmp.path().join("home"),
            |_| {},
            &[],
            writer(Vendor::Claude, "claude.txt", 300),
            noop_fn(),
            writer(Vendor::Agy, "agy.txt", 1500),
        );
        trust_toml(&h.engine, &dir, "[parley]\ntest_cmd = 'echo checked'\n");
        if git {
            run_git(&dir, &["add", "-A"], true).unwrap();
            run_git(&dir, &["commit", "-m", "config"], true).unwrap();
        }
        let room = h
            .engine
            .create_room(CreateRoomRequest {
                title: "parallel".to_string(),
                repo_path: dir.to_string_lossy().to_string(),
                edit_mode: RoomEditMode::Direct,
                members: vec![Vendor::Claude, Vendor::Agy],
                ..Default::default()
            })
            .unwrap();
        let rid = room.room.room_id.clone();
        h.engine
            .send_room_message(SendRoomMessageRequest {
                room_id: rid.clone(),
                text: "split it".to_string(),
                allow_write: true,
                collab_mode: Some(RoomCollabMode::ParallelDev),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(h
            .engine
            .wait_for_room(RoomWaitRequest { room_id: rid.clone(), timeout_sec: 20.0 })
            .await
            .unwrap()
            .settled);
        let cards: Vec<_> = h
            .engine
            .get_room_detail(&rid, 50, None)
            .unwrap()
            .messages
            .into_iter()
            .filter_map(|m| m.attachment.clone().map(|a| (m, a)))
            .collect();
        assert_eq!(cards.len(), 1, "git={git}");
        let (msg, att) = &cards[0];
        assert_eq!(msg.sender, RoomSender::Vendor(Vendor::Agy), "git={git}: last one out");
        let mut files = att.changed_files.clone();
        files.sort();
        assert_eq!(files, vec!["agy.txt", "claude.txt", "hello.txt"], "git={git}");
        assert_eq!(att.test_exit_code, Some(0), "git={git}");
        assert!(att.warnings.iter().any(|w| w.contains("全部改动")), "{:?}", att.warnings);
        assert!(h.engine.revert_room_message(&rid, msg.msg_id).await.unwrap().reverted);
        assert_eq!(std::fs::read_to_string(dir.join("hello.txt")).unwrap().trim(), "initial line");
        assert!(!dir.join("claude.txt").exists() && !dir.join("agy.txt").exists(), "git={git}");
        h.engine.shutdown().await;
    }
}

/// Thinking and tool arguments were cut to 240 characters when stored, so the chat could never
/// show the rest.
#[tokio::test]
async fn steps_keep_the_whole_thinking_and_command() {
    let tmp = TempDir::new().unwrap();
    let thought = format!("START {} END", "先核对数据，再看脚本。".repeat(200));
    let command = format!("python - <<'E'\n{}\nE", "print('row')\n".repeat(60));
    let (thought_c, command_c) = (thought.clone(), command.clone());
    let claude_fn: ScriptFn = Arc::new(move |req, _| {
        let emit = req.on_stdout_line.clone().unwrap();
        emit(1, &json!({"type": "stream_event", "event": {"type": "content_block_delta",
            "delta": {"type": "thinking_delta", "thinking": thought_c}}}).to_string());
        emit(2, &json!({"type": "assistant", "message": {"content": [
            {"type": "tool_use", "name": "Bash", "input": {"command": command_c}}]}}).to_string());
        Ok(ok_turn(Vendor::Claude, "sid_steps", "done"))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), noop_fn());
    let room = h
        .engine
        .create_room(CreateRoomRequest { title: "steps".to_string(), ..Default::default() })
        .unwrap();
    let msg = write_turn(&h.engine, &room.room.room_id, "@Claude go").await;
    let of = |kind: &str| msg.steps.iter().find(|s| s.kind == kind).unwrap().detail.clone();
    assert_eq!(of("thinking"), thought);
    let input: serde_json::Value = serde_json::from_str(&of("tool")).unwrap();
    assert_eq!(input["command"], json!(command));
    h.engine.shutdown().await;
}

// --- Background tasks, exclusive resources, acceptance rules (2026-12-22) ---

fn work_room(engine: &ParleyEngine, dir: &Path, edit_mode: RoomEditMode) -> String {
    engine
        .create_room(CreateRoomRequest {
            title: "work".to_string(),
            repo_path: dir.to_string_lossy().to_string(),
            edit_mode,
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id
}

fn task_cards(engine: &ParleyEngine, rid: &str) -> Vec<parley_core::rooms::tasks::RoomTaskInfo> {
    let detail = engine.get_room_detail(rid, 100, None).unwrap();
    detail.messages.into_iter().filter_map(|m| m.attachment?.task).collect()
}

/// Poll until `done` holds (the room itself settles before its background tasks end).
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn exclusive_resource_lets_one_project_write_at_a_time() {
    let tmp = TempDir::new().unwrap();
    let (now, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (now_c, peak_c) = (now.clone(), peak.clone());
    let agent: ScriptFn = Arc::new(move |req, _| {
        if !req.readonly {
            let n = now_c.fetch_add(1, Ordering::SeqCst) + 1;
            peak_c.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(600));
            now_c.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(ok_turn(req.vendor, &format!("sid_{}", req.vendor), "done"))
    });
    let h = make_harness(&tmp.path().join("home"), |_| {}, &[], agent.clone(), agent.clone(), agent);
    let mut rooms = Vec::new();
    for name in ["a", "b"] {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        // Applies without trusting the file, whatever the spelling.
        let spelled = if name == "a" { "Zemax" } else { "zemax " };
        std::fs::write(
            dir.join(".parley.toml"),
            format!("[parley]\nexclusive_resources = [\"{spelled}\"]\n"),
        )
        .unwrap();
        rooms.push(work_room(&h.engine, &dir, RoomEditMode::Direct));
    }
    let (first, second) = tokio::join!(
        write_turn(&h.engine, &rooms[0], "@Claude go"),
        write_turn(&h.engine, &rooms[1], "@Antigravity go"),
    );
    assert_eq!(peak.load(Ordering::SeqCst), 1, "both used the resource at once");
    for m in [&first, &second] {
        assert_eq!(m.status, RoomMessageStatus::Done, "{}", m.error);
    }
    let queued = [&first, &second]
        .iter()
        .filter(|m| m.steps.iter().any(|s| s.label.contains("轮到使用")))
        .count();
    assert_eq!(queued, 1, "exactly one of them had to wait, and says so");
    h.engine.shutdown().await;
}

#[tokio::test]
async fn background_task_outlives_the_turn_and_wakes_its_member() {
    for edit_mode in [RoomEditMode::Direct, RoomEditMode::Isolated] {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        init_repo(&dir);
        std::fs::write(
            dir.join(".parley.toml"),
            "[parley]\nexclusive_resources = [\"solver\"]\n\n[parley.acceptance]\nresult_file = \"results.json\"\nrules = [\"mtf >= 0.4\", \"rms <= 4.5\"]\n",
        )
        .unwrap();
        run_git(&dir, &["add", "-A"], true).unwrap();
        run_git(&dir, &["commit", "-m", "config"], true).unwrap();
        let agy: ScriptFn = Arc::new(|req, idx| {
            Ok(ok_turn(
                Vendor::Agy,
                "sid_task",
                match idx {
                    0 => {
                        std::fs::write(req.cwd.join("solve.txt"), "input\n")?;
                        "开始算，@Claude 等结果。\n\n```parley-task\n{\"title\":\"公差分析\",\"command\":\"type solve.txt\\nping -n 3 127.0.0.1 >nul\\necho {\\\"mtf\\\":0.42,\\\"rms\\\":5.0}> results.json\\necho finished\"}\n```"
                    }
                    _ => "看过结果了。",
                },
            ))
        });
        let h = make_harness(&tmp.path().join("home"), |_| {}, &[], noop_fn(), noop_fn(), agy);
        let rid = work_room(&h.engine, &dir, edit_mode);
        h.engine
            .update_room(&rid, UpdateRoomRequest { auto_chat_enabled: Some(true), ..Default::default() })
            .unwrap();
        let first = write_turn(&h.engine, &rid, "@Antigravity run it").await;
        assert_eq!(first.status, RoomMessageStatus::Done, "{}", first.error);
        let card = &task_cards(&h.engine, &rid)[0];
        assert!(card.is_active(), "the turn ended while the task still runs: {card:?}");
        assert_eq!(h.engine.running_room_tasks(), vec!["公差分析".to_string()]);
        assert_eq!(h.recorded.lock().unwrap().len(), 1, "no relay to Claude while waiting");

        until("the member to be woken", || h.recorded.lock().unwrap().len() == 2).await;
        let card = task_cards(&h.engine, &rid).remove(0);
        assert_eq!((card.status.as_str(), card.exit_code), ("done", Some(0)), "{card:?}");
        assert_eq!(card.uses, vec!["solver".to_string()]);
        let report = card.acceptance.unwrap();
        assert_eq!((report.passed, report.passed_count(), report.stale), (false, 1, false), "{report:?}");
        let log = std::fs::read_to_string(&card.log_path).unwrap();
        assert!(log.contains("input") && log.contains("finished"), "{log}");
        assert_eq!(card.cwd.contains("\\tasks\\"), edit_mode == RoomEditMode::Isolated, "{}", card.cwd);
        {
            let recs = h.recorded.lock().unwrap();
            let wake = &recs[1];
            assert!(wake.vendor == Vendor::Agy && !wake.readonly);
            for part in ["[Background task finished]", "公差分析", "finished", "rms <= 4.5 [NOT MET, got 5]"] {
                assert!(wake.prompt.contains(part), "missing {part}: {}", wake.prompt);
            }
            assert_eq!(wake.prompt.contains("separate checkout"), edit_mode == RoomEditMode::Isolated);
        }
        until("the woken turn to end", || {
            let d = h.engine.get_room_detail(&rid, 50, None).unwrap();
            d.messages.iter().any(|m| m.content_md.contains("看过结果了"))
        })
        .await;
        h.engine.delete_room(&rid).await.unwrap();
        assert!(!Path::new(&card.log_path).exists());
        h.engine.shutdown().await;
    }
}

#[tokio::test]
async fn background_task_can_be_stopped_refused_and_survives_a_restart_as_interrupted() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let home = tmp.path().join("home");
    let block = "```parley-task\n{\"title\":\"long\",\"command\":\"ping -n 120 127.0.0.1\"}\n```";
    let agent: ScriptFn = Arc::new(move |req, _| Ok(ok_turn(req.vendor, "sid_long", block)));
    let h = make_harness(&home, |_| {}, &[], agent.clone(), agent.clone(), agent.clone());
    let rid = work_room(&h.engine, &dir, RoomEditMode::Direct);

    // Read-only: refused, and the room says why.
    send_and_wait(&h.engine, &rid, "@Claude just look").await;
    assert!(task_cards(&h.engine, &rid).is_empty());
    let last = h.engine.get_room_detail(&rid, 50, None).unwrap().messages.pop().unwrap();
    assert!(last.content_md.contains("没有启动") && last.content_md.contains("只读"), "{}", last.content_md);

    // Stopped by the user: nobody is woken.
    write_turn(&h.engine, &rid, "@Claude go").await;
    until("the task to run", || task_cards(&h.engine, &rid)[0].status == "running").await;
    let card_id = h
        .engine
        .get_room_detail(&rid, 50, None)
        .unwrap()
        .messages
        .iter()
        .find(|m| m.attachment.as_ref().is_some_and(|a| a.task.is_some()))
        .unwrap()
        .msg_id;
    assert!(h.engine.stop_room_message(&rid, card_id).await.unwrap());
    until("the task to stop", || h.engine.running_room_tasks().is_empty()).await;
    assert_eq!(task_cards(&h.engine, &rid)[0].status, "cancelled");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(h.recorded.lock().unwrap().len(), 2);

    // Closing the app ends a task; the next start shows it as interrupted, not running.
    write_turn(&h.engine, &rid, "@Claude again").await;
    until("the second task to run", || task_cards(&h.engine, &rid)[1].status == "running").await;
    h.engine.shutdown().await;
    drop(h);
    let h = make_harness(&home, |_| {}, &[], agent.clone(), agent.clone(), agent);
    assert_eq!(task_cards(&h.engine, &rid)[1].status, "interrupted");
    h.engine.shutdown().await;
}

/// In an isolated worktree the test artifacts are cleaned right after the run, so the numbers
/// have to be read before that.
#[tokio::test]
async fn acceptance_is_checked_on_the_change_card() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    std::fs::create_dir_all(&dir).unwrap();
    init_repo(&dir);
    let agent: ScriptFn = Arc::new(|req, idx| {
        std::fs::write(req.cwd.join("score.txt"), format!("{{\"mtf\":0.{}}}", 3 + idx * 2))?;
        Ok(ok_turn(Vendor::Claude, "sid_acc", "done"))
    });
    let h = make_harness(&tmp.path().join("home"), |_| {}, &[], agent, noop_fn(), noop_fn());
    trust_toml(
        &h.engine,
        &dir,
        "[parley]\ntest_cmd = 'copy score.txt results.json >nul'\n\n[parley.acceptance]\nresult_file = \"results.json\"\nrules = [\"mtf >= 0.4\"]\n",
    );
    run_git(&dir, &["add", "-A"], true).unwrap();
    run_git(&dir, &["commit", "-m", "config"], true).unwrap();
    let rid = work_room(&h.engine, &dir, RoomEditMode::Isolated);
    let first = write_turn(&h.engine, &rid, "@Claude go").await.attachment.unwrap();
    let r1 = first.acceptance.unwrap();
    assert!(!r1.passed && r1.error.is_empty(), "{r1:?}");
    let second = write_turn(&h.engine, &rid, "@Claude better").await.attachment.unwrap();
    let r2 = second.acceptance.unwrap();
    assert!(r2.passed);
    assert_eq!((r2.items[0].previous, r2.items[0].improved), (Some(0.3), Some(true)));
    let cwd = h.recorded.lock().unwrap()[0].cwd.clone();
    assert!(!cwd.join("results.json").exists(), "test artifacts are still cleaned");
    h.engine.shutdown().await;
}

/// A subagent has one entry that follows it: name and task from the call, work and answer from
/// its own transcript, kept after the vendor deletes that.
#[tokio::test]
async fn subagents_are_followed_and_their_work_is_kept() {
    let tmp = TempDir::new().unwrap();
    let logs = tmp.path().join("brain/c-1/logs");
    std::fs::create_dir_all(&logs).unwrap();
    let log = logs.join("transcript.jsonl");
    let uri = format!("file:///{}", log.to_string_lossy().replace('\\', "/"));
    let log_c = log.clone();
    let agy: ScriptFn = Arc::new(move |req, _| {
        let emit = req.on_stdout_line.clone().unwrap();
        let call = |state: &str, sa: serde_json::Value| {
            json!({"event":"step_update","step_update":{"step_index":3,"state":state,"step_type":"subagent",
                "tool_name":"invoke_subagent","subagent_info":{"subagents":[sa]}}}).to_string()
        };
        emit(1, &call("ACTIVE", json!({"type_name":"research","role":"开放日配图","initial_prompt":"画一张图"})));
        std::fs::write(&log_c, format!("{}\n", json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE",
            "thinking":"先构图","tool_calls":[{"name":"generate_image","args":{"Prompt":"open day"}}]})))?;
        emit(2, &call("DONE", json!({"type_name":"research","role":"开放日配图","initial_prompt":"画一张图",
            "conversation_id":"c-1","log_uri":uri})));
        let mut f = std::fs::OpenOptions::new().append(true).open(&log_c)?;
        use std::io::Write;
        writeln!(f, "{}", json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","content":"Generated `C:\\a\\img09.jpg`"}))?;
        Ok(ok_turn(Vendor::Agy, "sid_sub", "图好了"))
    });
    let h = make_harness(&tmp.path().join("home"), |_| {}, &[], noop_fn(), noop_fn(), agy);
    let rid = h
        .engine
        .create_room(CreateRoomRequest { title: "sub".to_string(), ..Default::default() })
        .unwrap()
        .room
        .room_id;
    let msg = write_turn(&h.engine, &rid, "@Antigravity 配图").await;
    use parley_core::rooms::subagents::{SubagentInfo, SubagentStatus};
    let subs: Vec<_> = msg.steps.iter().filter(|s| s.kind == "subagent").collect();
    assert_eq!(subs.len(), 1, "one call, one entry: {:?}", msg.steps);
    assert_eq!(subs[0].label, "开放日配图");
    let info = SubagentInfo::of_step(subs[0]).unwrap();
    assert_eq!((info.status, info.tools, info.agent_type.as_str()), (SubagentStatus::Done, 1, "research"));

    std::fs::remove_file(&log).unwrap();
    let d = h.engine.read_subagent(&rid, msg.msg_id, subs[0].id).unwrap();
    assert_eq!((d.prompt.as_str(), d.result.as_str()), ("画一张图", "Generated `C:\\a\\img09.jpg`"));
    assert_eq!(d.actions.iter().map(|a| a.kind.as_str()).collect::<Vec<_>>(), ["thinking", "tool"]);
    assert!(h.engine.read_subagent(&rid, msg.msg_id, 999).is_err());
    h.engine.shutdown().await;
}

#[tokio::test]
async fn clicked_files_open_from_anywhere_but_not_credentials() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    std::fs::create_dir_all(&dir).unwrap();
    init_repo(&dir);
    // Work on an isolated branch: the file is only in the member's worktree.
    let agent: ScriptFn = Arc::new(|req, _| {
        std::fs::write(req.cwd.join("only_on_branch.md"), "# 标题\n")?;
        Ok(ok_turn(Vendor::Claude, "sid_open", "done"))
    });
    let h = make_harness(&tmp.path().join("home"), |_| {}, &[], agent, noop_fn(), noop_fn());
    let rid = work_room(&h.engine, &dir, RoomEditMode::Isolated);
    write_turn(&h.engine, &rid, "@Claude go").await;
    let open = |spec: &str| h.engine.open_room_file(&rid, spec);
    assert_eq!(open("only_on_branch.md").unwrap().kind, "markdown");
    let text = open("hello.txt:1").unwrap();
    assert_eq!((text.kind.as_str(), text.focus_line, text.content.as_str()), ("text", Some(1), "initial line"));

    let outside = tmp.path().join("我的 图片");
    std::fs::create_dir_all(&outside).unwrap();
    let file = |name: &str, bytes: &[u8]| {
        std::fs::write(outside.join(name), bytes).unwrap();
        outside.join(name).to_string_lossy().to_string()
    };
    assert_eq!(open(&file("a.PNG", b"\x89PNG\0")).unwrap().kind, "image");
    assert_eq!(open(&file("b.pdf", b"%PDF\0\0")).unwrap().kind, "other");
    assert_eq!(open(&outside.to_string_lossy()).unwrap().kind, "folder");
    let long = file("long.log", "line\n".repeat(5_000).as_bytes());
    let p = open(&format!("{long}:4000")).unwrap();
    assert!(p.truncated && p.start_line < 4_000 && p.end_line >= 4_000, "{}-{}", p.start_line, p.end_line);

    for secret in [".env", "id_rsa", "cert.pem"] {
        assert!(open(&file(secret, b"x")).is_err(), "{secret}");
    }
    assert!(open(r"\\server\share\a.txt").is_err());
    assert!(open(&format!("{}\\..\\x.txt", outside.display())).is_err());
    assert!(open("missing.txt").is_err());
    // What other programs can ask for stays inside the workspace.
    let jailed = ReadRoomFileRequest { room_id: rid.clone(), rel_path: long, start_line: None, end_line: None };
    assert!(h.engine.read_room_file(jailed).is_err());
    h.engine.shutdown().await;
}

/// The final answer is shown once: not in the reply and again as a narration step above it.
#[tokio::test(flavor = "multi_thread")]
async fn final_answer_never_shows_up_a_second_time_as_narration() {
    let tmp = TempDir::new().unwrap();
    // A background subagent reports in while Claude is writing its answer.
    let claude_fn: ScriptFn = Arc::new(|req, _| {
        let cb = req.on_stdout_line.clone().unwrap();
        let delta = |t: &str| {
            json!({"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": t}}})
                .to_string()
        };
        cb(1, &delta("Answer, first half, "));
        cb(2, &json!({"type": "parley_subagent_step", "session_id": "s", "agent_id": "a1", "status": "completed", "label": "Scout", "detail": "done"}).to_string());
        cb(3, &delta("second half."));
        Ok(ok_turn(Vendor::Claude, "s", "Answer, first half, second half."))
    });
    // Antigravity ticks off its plan after the answer.
    let agy_fn: ScriptFn = Arc::new(|req, _| {
        let cb = req.on_stdout_line.clone().unwrap();
        let row = |index: i64, state: &str, kind: &str, text: &str| {
            json!({"event": "step_update", "step_update": {"conversation_id": "g", "step_index": index, "state": state,
                "step_type": kind, "text_delta": text, "tool_name": if kind == "tool" { text } else { "" }}})
            .to_string()
        };
        cb(1, &row(1, "DONE", "agent_response", "Reading the code."));
        cb(2, &row(2, "ACTIVE", "tool", "read_file"));
        cb(3, &row(2, "DONE", "tool", "read_file"));
        cb(4, &row(3, "DONE", "agent_response", "Conclusion: fine."));
        cb(5, &row(4, "ACTIVE", "tool", "update_steps"));
        cb(6, &row(4, "DONE", "tool", "update_steps"));
        Ok(ok_turn(Vendor::Agy, "g", "Conclusion: fine."))
    });
    let h = make_harness(tmp.path(), |_| {}, &[], claude_fn, noop_fn(), agy_fn);
    let rid = h
        .engine
        .create_room(CreateRoomRequest {
            title: "NarrationOnce".to_string(),
            members: vec![Vendor::Claude, Vendor::Agy],
            ..Default::default()
        })
        .unwrap()
        .room
        .room_id;
    send_and_wait(&h.engine, &rid, "@Claude @Antigravity test").await;
    let messages = h.engine.get_room_detail(&rid, 50, None).unwrap().messages;
    let of = |v: Vendor| messages.iter().find(|m| m.sender == RoomSender::Vendor(v)).unwrap();
    let narrations = |v: Vendor| -> Vec<&str> {
        of(v).steps.iter().filter(|s| s.kind == "narration").map(|s| s.detail.as_str()).collect()
    };
    assert_eq!(of(Vendor::Claude).content_md, "Answer, first half, second half.");
    assert_eq!(narrations(Vendor::Claude), Vec::<&str>::new());
    assert_eq!(of(Vendor::Agy).content_md, "Conclusion: fine.");
    assert_eq!(narrations(Vendor::Agy), ["Reading the code."]);
    assert_eq!(of(Vendor::Agy).steps.iter().filter(|s| s.kind == "tool").count(), 2);
    h.engine.shutdown().await;
}
