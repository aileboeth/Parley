use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use parley_core::config::ParleyConfig;
use parley_core::engine::ParleyEngine;
use parley_core::git_ops::{get_dirty_files, run_git};
use parley_core::models::{CleanupResult, UnblockAction, Vendor, VendorDiagnostic};
use parley_core::rooms::{
    parse_mentions, resolve_auto_chat_targets, resolve_user_targets, CreateRoomRequest,
    RoomEditMode, RoomMergeRequest, RoomMessageStatus, RoomTurnMode, RoomWaitRequest,
    SendRoomMessageRequest, UpdateRoomRequest,
};
use parley_core::runners::claude::ClaudeRunner;
use parley_core::runners::codex::CodexRunner;
use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};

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
}

type ScriptFn = Arc<dyn Fn(&TurnRequest, usize) -> parley_core::Result<TurnResult> + Send + Sync>;

struct ScriptedRunner {
    vendor: Vendor,
    recorded: Arc<Mutex<Vec<RecordedTurn>>>,
    cleanups: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    handler: ScriptFn,
}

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
        });
        (self.handler)(req, idx)
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        self.cleanups.fetch_add(1, Ordering::SeqCst);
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
    let (targets3, _) = resolve_user_targets("@所有人 给下结论", &[], &enabled);
    assert_eq!(targets3, enabled);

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

    // Writing in a pure discussion room is rejected cleanly.
    let err = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "改一下代码".to_string(),
            allow_write: true,
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Pure discussion"));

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
            assert!(rec.disable_all_tools);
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
        assert!(codex_t2.prompt.contains("房间新增消息"));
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

    // Verify Agy's violation card and Claude's persisted step.
    let detail = engine.get_room_detail(&rid, 50, None).unwrap();
    let agy_msg = detail
        .messages
        .iter()
        .find(|m| m.sender.as_vendor() == Some(Vendor::Agy))
        .unwrap();
    assert_eq!(
        agy_msg.attachment.as_ref().map(|a| a.kind.as_str()),
        Some("readonly_violation")
    );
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
async fn auto_chat_respects_max_rounds_and_forces_readonly() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).unwrap();
    init_repo(&repo_dir);

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let cleanups = Arc::new(AtomicUsize::new(0));

    // Endless ping-pong mentions: Claude -> Codex -> Agy -> Claude -> Codex ...
    let claude_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Claude,
            "sid_c",
            &format!("Claude round {idx}，请 @Codex 接着看"),
        ))
    });
    let codex_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Codex,
            "sid_x",
            &format!("Codex round {idx}，请 @Antigravity 补充"),
        ))
    });
    let agy_fn: ScriptFn = Arc::new(|_req, idx| {
        Ok(ok_turn(
            Vendor::Agy,
            "sid_a",
            &format!("Agy round {idx}，回给 @Claude"),
        ))
    });

    let engine = make_engine(
        &tmp.path().join("home"),
        recorded.clone(),
        cleanups,
        claude_fn,
        codex_fn,
        agy_fn,
    );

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

    // Even when user grants write for initial turn, all auto-chat rounds MUST stay read-only.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude 开始讨论".to_string(),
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
        // 1 initial (Claude, write) + 3 bounded auto-chat rounds (Codex, Agy, Claude — ALL readonly)
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].vendor, Vendor::Claude);
        assert!(!recs[0].readonly);

        assert_eq!(recs[1].vendor, Vendor::Codex);
        assert!(recs[1].readonly, "auto-chat round 1 MUST be read-only");
        assert_eq!(recs[2].vendor, Vendor::Agy);
        assert!(recs[2].readonly, "auto-chat round 2 MUST be read-only");
        assert_eq!(recs[3].vendor, Vendor::Claude);
        assert!(recs[3].readonly, "auto-chat round 3 MUST be read-only");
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
    assert_eq!(ai_msgs[1].mode, RoomTurnMode::Readonly);
    assert_eq!(ai_msgs[2].mode, RoomTurnMode::Readonly);
    assert_eq!(ai_msgs[3].mode, RoomTurnMode::Readonly);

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
        assert!(recs[1].prompt.contains("会话接续提示"));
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
