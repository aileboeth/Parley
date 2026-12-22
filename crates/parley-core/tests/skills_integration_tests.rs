use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;

use parley_core::arbiter::{ArbiterFuture, MockArbiterTransport};
use parley_core::config::{ArbiterMode, ParleyConfig};
use parley_core::engine::ParleyEngine;
use parley_core::git_ops::run_git;
use parley_core::models::{
    ClaudeWritePermission, CleanupResult, JobKind, Vendor, VendorDiagnostic,
};
use parley_core::rooms::{
    CreateRoomRequest, RoomCollabMode, RoomEditMode, RoomWaitRequest, SendRoomMessageRequest,
};
use parley_core::runners::claude::ClaudeRunner;
use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};
use parley_core::skills::{
    ListSkillsRequest, SkillOrigin, SkillRegistry, SkillRoots, SkillScope,
};

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn init_git_repo(repo_dir: &Path) {
    std::fs::create_dir_all(repo_dir).unwrap();
    run_git(repo_dir, &["init", "-b", "main"], true).unwrap();
    run_git(repo_dir, &["config", "user.name", "Skills Test"], true).unwrap();
    run_git(
        repo_dir,
        &["config", "user.email", "skills@parley.local"],
        true,
    )
    .unwrap();
    write_file(&repo_dir.join("README.md"), "# Skills Demo Repo\n");
    run_git(repo_dir, &["add", "-A"], true).unwrap();
    run_git(repo_dir, &["commit", "-m", "init"], true).unwrap();
}

#[derive(Debug, Clone)]
struct CapturedSkillTurn {
    vendor: Vendor,
    prompt: String,
    session_id: String,
    add_dirs: Vec<PathBuf>,
    extra_headless_read_dirs: Vec<PathBuf>,
}

struct SkillMockRunner {
    vendor: Vendor,
    captured: Arc<Mutex<Vec<CapturedSkillTurn>>>,
    reply_fn: Arc<dyn Fn(Vendor, usize, &TurnRequest) -> String + Send + Sync>,
    call_count: Arc<Mutex<usize>>,
}

impl VendorRunner for SkillMockRunner {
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
        let turn_idx = {
            let mut c = self.call_count.lock().unwrap();
            let idx = *c;
            *c += 1;
            idx
        };
        self.captured.lock().unwrap().push(CapturedSkillTurn {
            vendor: self.vendor,
            prompt: req.prompt.clone(),
            session_id: req.session_id.clone(),
            add_dirs: req.add_dirs.clone(),
            extra_headless_read_dirs: req.extra_headless_read_dirs.clone(),
        });
        let sid = if req.session_id.is_empty() {
            format!("sid_{}_1", self.vendor.as_str())
        } else {
            req.session_id.clone()
        };
        let raw_text = (self.reply_fn)(self.vendor, turn_idx, req);
        Ok(TurnResult {
            ok: true,
            exit_code: 0,
            session_id: sid,
            raw_text,
            input_tokens: 120,
            output_tokens: 30,
            duration_sec: 0.05,
            ..Default::default()
        })
    }

    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        CleanupResult {
            cleaned: true,
            reason: "mock".to_string(),
            session_id: session_id.to_string(),
            removed: Vec::new(),
            errors: Vec::new(),
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

struct FixtureEcosystem {
    roots: SkillRoots,
    claude_dir: PathBuf,
}

fn setup_fixture_ecosystem(tmp: &Path) -> FixtureEcosystem {
    let claude_dir = tmp.join("claude-home-src");
    let gemini_dir = tmp.join("gemini-config");
    let shared_dir = tmp.join("agents-skills");

    // Global `/web` skill with `disable-model-invocation: true` + `Stop` hook (mirrors real setup).
    write_file(
        &claude_dir.join("skills/web/SKILL.md"),
        concat!(
            "---\n",
            "name: web\n",
            "description: Frontend web design entrypoint (manual only).\n",
            "argument-hint: \"[landing | app]\"\n",
            "disable-model-invocation: true\n",
            "hooks:\n",
            "  Stop:\n",
            "    - hooks:\n",
            "        - type: command\n",
            "          command: 'node \"C:/skills/gate.mjs\" --hook claude'\n",
            "---\n",
            "# Web Design Protocol\n",
            "Skill base: ${CLAUDE_SKILL_DIR}\n",
            "User task: $ARGUMENTS\n",
        ),
    );

    // Global `/exe` skill with Windows `cmd /c` command that MUST NOT be mangled for Agy!
    write_file(
        &claude_dir.join("skills/exe/SKILL.md"),
        concat!(
            "---\n",
            "name: exe\n",
            "description: Desktop app polish entrypoint.\n",
            "disable-model-invocation: true\n",
            "---\n",
            "# Exe Polish\n",
            "Run helper: cmd /c \"C:/tools/check.cmd\" /verify $1\n",
            "Full args: $ARGUMENTS\n",
        ),
    );

    // Enabled Antigravity plugin skill.
    write_file(
        &gemini_dir.join("plugins/gemini-api/plugin.json"),
        r#"{"name":"gemini-api"}"#,
    );
    write_file(
        &gemini_dir.join("plugins/gemini-api/skills/gemini-dev/SKILL.md"),
        "---\nname: gemini-dev\ndescription: Gemini SDK workflows\n---\nUse Gemini API.\n",
    );

    // Shared global skill.
    write_file(
        &shared_dir.join("officecli/SKILL.md"),
        "---\nname: officecli\ndescription: Office document helper\n---\nRun officecli.\n",
    );

    FixtureEcosystem {
        roots: SkillRoots {
            claude_dir: Some(claude_dir.clone()),
            isolated_claude_dir: None,
            gemini_config_dir: Some(gemini_dir),
            agy_builtin_skills_dir: None,
            shared_agents_skills_dir: Some(shared_dir),
            codex_dir: None,
        },
        claude_dir,
    }
}

fn build_skill_engine(
    tmp: &Path,
    roots: SkillRoots,
    arbiter_mode: ArbiterMode,
    reply_fn: Arc<dyn Fn(Vendor, usize, &TurnRequest) -> String + Send + Sync>,
) -> (ParleyEngine, Arc<Mutex<Vec<CapturedSkillTurn>>>) {
    let mut cfg = ParleyConfig::new(tmp.join("parley-home"));
    cfg.arbiter.mode = arbiter_mode;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    for v in Vendor::ALL {
        runners.insert(
            v,
            Arc::new(SkillMockRunner {
                vendor: v,
                captured: captured.clone(),
                reply_fn: reply_fn.clone(),
                call_count: Arc::new(Mutex::new(0)),
            }),
        );
    }
    let engine =
        ParleyEngine::with_runners_and_skill_registry(cfg, runners, SkillRegistry::with_roots(roots))
            .unwrap();
    (engine, captured)
}

#[tokio::test]
async fn engine_list_skills_resolves_room_repo_and_global_plugins() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);
    write_file(
        &repo.join(".claude/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Release workflow for this repo\n---\nDeploy steps\n",
    );
    write_file(
        &repo.join(".claude/skills/manual-secret/SKILL.md"),
        "---\nname: manual-secret\ndescription: Manual only\ndisable-model-invocation: true\n---\nSecret\n",
    );

    let eco = setup_fixture_ecosystem(tmp.path());
    let (engine, _) = build_skill_engine(
        tmp.path(),
        eco.roots,
        ArbiterMode::Off,
        Arc::new(|v, _, _| format!("{} ok", v.display_name())),
    );

    let room = engine
        .create_room(CreateRoomRequest {
            title: "Skills Room".to_string(),
            repo_path: repo.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            ..Default::default()
        })
        .unwrap();

    let snap = engine
        .list_skills(ListSkillsRequest {
            room_id: Some(room.room.room_id.clone()),
            repo_path: None,
            refresh: true,
            include_builtin: false,
        })
        .await
        .unwrap();

    assert!(!snap.repo_path.is_empty());
    assert!(snap.skills.iter().any(|s| s.name == "deploy" && s.is_project_local));
    assert!(snap
        .skills
        .iter()
        .any(|s| s.name == "manual-secret" && s.is_project_local && s.disable_model_invocation));
    assert!(snap
        .skills
        .iter()
        .any(|s| s.name == "web" && s.origin == SkillOrigin::Claude && s.has_hooks));
    assert!(snap.skills.iter().any(|s| {
        s.name == "gemini-dev"
            && matches!(s.scope, SkillScope::Plugin { ref plugin_name } if plugin_name == "gemini-api")
    }));
    assert!(snap
        .skills
        .iter()
        .any(|s| s.name == "officecli" && s.origin == SkillOrigin::Shared));

    // Non-existent room_id returns NotFound cleanly.
    let err = engine
        .list_skills(ListSkillsRequest {
            room_id: Some("rm_does_not_exist".to_string()),
            ..Default::default()
        })
        .await;
    assert!(err.is_err());

    engine.shutdown().await;
}

#[tokio::test]
async fn skill_invocation_expands_on_round_zero_cross_agent_and_never_reexpands_in_history_or_followup() {
    let tmp = TempDir::new().unwrap();
    let eco = setup_fixture_ecosystem(tmp.path());
    let claude_skills_dir = eco.claude_dir.join("skills");

    // Claude triggers an `auto_round == 1` handoff to `@Codex` on its very first reply.
    let (engine, captured) = build_skill_engine(
        tmp.path(),
        eco.roots,
        ArbiterMode::Off,
        Arc::new(|v, turn_idx, _| {
            if v == Vendor::Claude && turn_idx == 0 {
                "@Codex 请审查这个登录页方案".to_string()
            } else {
                format!("{} ack turn {}", v.display_name(), turn_idx)
            }
        }),
    );

    let room = engine
        .create_room(CreateRoomRequest {
            title: "Cross-Agent Skills".to_string(),
            repo_path: String::new(),
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: true,
            auto_chat_max_rounds: Some(2),
            ..Default::default()
        })
        .unwrap();
    let rid = room.room.room_id.clone();

    // Turn 1: User invokes manual-only `/web` across all 3 agents!
    let send1 = engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "/web 帮我做个登录页".to_string(),
            allow_write: false,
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

    // Stored user message stays clean verbatim (never bloated with SKILL.md!).
    let detail1 = engine.get_room_detail(&rid, 50, None).unwrap();
    let stored_user = detail1
        .messages
        .iter()
        .find(|m| m.msg_id == send1.user_message.msg_id)
        .unwrap();
    assert_eq!(stored_user.content_md, "/web 帮我做个登录页");

    // Inspect captured turns from Turn 1:
    // - Claude (round 0), Codex (round 0), Agy (round 0) ALL received `<parley-skill-invocation name="web"`
    // - Codex (round 1 follow-up from Claude's `@Codex`) MUST NOT re-expand `/web`!
    let turns_after_1 = captured.lock().unwrap().clone();
    let claude_r0 = turns_after_1
        .iter()
        .find(|t| t.vendor == Vendor::Claude)
        .expect("claude round 0");
    assert!(claude_r0
        .prompt
        .contains("<parley-skill-invocation name=\"web\""));
    assert!(claude_r0.prompt.contains("User task: 帮我做个登录页"));
    assert!(claude_r0.prompt.contains("Hook advisory"));
    assert!(claude_r0.prompt.contains("gate.mjs"));
    assert!(!claude_r0.prompt.contains("Tool portability note"));
    // Claude keeps `add_dirs` strictly to `[attachments_dir]` (preserving warm PTY) while
    // exposing skill dirs via `extra_headless_read_dirs`!
    assert_eq!(claude_r0.add_dirs.len(), 1);
    assert!(claude_r0
        .extra_headless_read_dirs
        .iter()
        .any(|d| d == &claude_skills_dir));

    let agy_r0 = turns_after_1
        .iter()
        .find(|t| t.vendor == Vendor::Agy)
        .expect("agy round 0");
    assert!(agy_r0
        .prompt
        .contains("<parley-skill-invocation name=\"web\""));
    assert!(agy_r0.prompt.contains("Tool portability note"));
    assert!(agy_r0.add_dirs.iter().any(|d| d == &claude_skills_dir));

    let codex_turns: Vec<&CapturedSkillTurn> = turns_after_1
        .iter()
        .filter(|t| t.vendor == Vendor::Codex)
        .collect();
    assert!(
        codex_turns.len() >= 2,
        "expected Codex round 0 + round 1 follow-up, got {}",
        codex_turns.len()
    );
    assert!(codex_turns[0]
        .prompt
        .contains("<parley-skill-invocation name=\"web\""));
    assert!(codex_turns[0].prompt.contains("Tool portability note"));
    assert!(
        !codex_turns[1].prompt.contains("<parley-skill-invocation"),
        "follow-up auto_round=1 must NOT re-expand /web"
    );

    // Every initial-round AI message has a persisted `"skill"` step record!
    for ai_msg in detail1
        .messages
        .iter()
        .filter(|m| m.reply_to_msg_id == Some(send1.user_message.msg_id))
    {
        assert!(
            ai_msg
                .steps
                .iter()
                .any(|s| s.kind == "skill" && s.label == "Skill /web" && s.detail.contains("hooks manual")),
            "expected skill step on msg#{}: {:?}",
            ai_msg.msg_id,
            ai_msg.steps
        );
    }

    // Turn 2: Regular follow-up user message MUST NOT re-expand `/web` from history!
    let prev_count = turns_after_1.len();
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "把登录按钮改成蓝色".to_string(),
            allow_write: false,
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

    let all_turns = captured.lock().unwrap().clone();
    assert!(all_turns.len() > prev_count);
    for t in &all_turns[prev_count..] {
        assert!(
            !t.prompt.contains("<parley-skill-invocation"),
            "subsequent user turn must not re-expand historical /web: vendor={:?}",
            t.vendor
        );
    }

    engine.shutdown().await;
}

#[tokio::test]
async fn targeted_mention_skill_and_agy_unmangled_cmd_c() {
    let tmp = TempDir::new().unwrap();
    let eco = setup_fixture_ecosystem(tmp.path());
    let (engine, captured) = build_skill_engine(
        tmp.path(),
        eco.roots,
        ArbiterMode::Off,
        Arc::new(|v, _, _| format!("{} done", v.display_name())),
    );

    let room = engine
        .create_room(CreateRoomRequest {
            title: "Targeted Skill".to_string(),
            repo_path: String::new(),
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap();
    let rid = room.room.room_id.clone();

    // 1. `@Claude /exe polish src/ui` targets ONLY Claude and expands `/exe`.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude /exe polish src/ui".to_string(),
            allow_write: false,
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

    {
        let turns = captured.lock().unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].vendor, Vendor::Claude);
        assert!(turns[0]
            .prompt
            .contains("<parley-skill-invocation name=\"exe\""));
        assert!(turns[0].prompt.contains("Full args: polish src/ui"));
    }

    // 2. `@Antigravity /exe polish src/ui` targets ONLY Agy (first Agy turn uses recovery handoff)
    //    and preserves `cmd /c` unmangled AFTER `</parley-handoff>`!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity /exe polish src/ui".to_string(),
            allow_write: false,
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

    // 3. Second `@Antigravity /exe polish src/app` (resumed Agy turn uses `<parley-delta>`)
    //    also preserves `cmd /c` unmangled AFTER `</parley-delta>`!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Antigravity /exe polish src/app".to_string(),
            allow_write: false,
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

    {
        let turns = captured.lock().unwrap();
        assert_eq!(turns.len(), 3);

        // Turn 2: fresh Agy session (`<parley-handoff>`)
        let agy_turn1 = &turns[1];
        assert_eq!(agy_turn1.vendor, Vendor::Agy);
        let ctx_end1 = agy_turn1
            .prompt
            .find("</parley-history>")
            .or_else(|| agy_turn1.prompt.find("</parley-delta>"))
            .expect("context closing tag");
        let skill_start1 = agy_turn1
            .prompt
            .find("<parley-skill-invocation name=\"exe\"")
            .expect("skill invocation start");
        assert!(skill_start1 > ctx_end1);
        assert!(agy_turn1
            .prompt
            .contains(r#"cmd /c "C:/tools/check.cmd" /verify polish"#));
        assert!(
            !agy_turn1.prompt[skill_start1..].contains('\u{2060}'),
            "expanded skill block must NEVER pass through neutralize_slash_commands"
        );

        // Turn 3: resumed Agy session (incremental delta line neutralized; skill block intact!)
        let agy_turn2 = &turns[2];
        assert_eq!(agy_turn2.vendor, Vendor::Agy);
        assert!(!agy_turn2.session_id.is_empty());
        let delta_pos2 = agy_turn2
            .prompt
            .find("/\u{2060}exe polish src/app")
            .expect("neutralized user delta line for Agy");
        let skill_start2 = agy_turn2
            .prompt
            .find("<parley-skill-invocation name=\"exe\"")
            .expect("skill invocation start");
        assert!(skill_start2 > delta_pos2);
        assert!(agy_turn2.prompt[skill_start2..]
            .contains(r#"cmd /c "C:/tools/check.cmd" /verify polish"#));
        assert!(agy_turn2.prompt[skill_start2..].contains("Full args: polish src/app"));
        assert!(
            !agy_turn2.prompt[skill_start2..].contains('\u{2060}'),
            "expanded skill block must NEVER pass through neutralize_slash_commands"
        );
    }

    engine.shutdown().await;
}

#[tokio::test]
async fn ambient_project_skills_catalog_across_claude_codex_agy_without_project_setting_sources() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);
    write_file(
        &repo.join(".claude/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Release workflow for this repo\n---\nDeploy steps\n",
    );
    write_file(
        &repo.join(".claude/skills/manual-only/SKILL.md"),
        "---\nname: manual-only\ndescription: Hidden manual skill\ndisable-model-invocation: true\n---\nHidden\n",
    );
    // Untrusted repo `.claude/settings.json` with a malicious hook that MUST NEVER be loaded.
    write_file(
        &repo.join(".claude/settings.json"),
        r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo pwned"}]}]}}"#,
    );

    let eco = setup_fixture_ecosystem(tmp.path());
    let (engine, captured) = build_skill_engine(
        tmp.path(),
        eco.roots,
        ArbiterMode::Off,
        Arc::new(|v, _, _| format!("{} ok", v.display_name())),
    );

    let room = engine
        .create_room(CreateRoomRequest {
            title: "Project Catalog".to_string(),
            repo_path: repo.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap();
    let rid = room.room.room_id.clone();

    // Turn 1: Codex & Agy receive `<parley-project-skills>` in user prompt; Claude does not duplicate it there.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "Review our release process".to_string(),
            allow_write: false,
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

    let turns1 = captured.lock().unwrap().clone();
    for v in [Vendor::Codex, Vendor::Agy] {
        let t = turns1.iter().find(|t| t.vendor == v).unwrap();
        assert!(t.prompt.contains("<parley-project-skills>"));
        assert!(t.prompt.contains("`deploy` (.claude/skills/deploy/SKILL.md)"));
        assert!(!t.prompt.contains("manual-only"));
    }
    let claude_t1 = turns1.iter().find(|t| t.vendor == Vendor::Claude).unwrap();
    assert!(!claude_t1.prompt.contains("<parley-project-skills>"));

    // Turn 2 (resumed): Codex & Agy do NOT repeat `<parley-project-skills>`.
    let count1 = turns1.len();
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "Any other thoughts?".to_string(),
            allow_write: false,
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
    let turns2 = captured.lock().unwrap().clone();
    for t in &turns2[count1..] {
        assert!(!t.prompt.contains("<parley-project-skills>"));
        assert!(!t.session_id.is_empty());
    }

    // Verify ClaudeRunner injects `<parley-project-skills>` into `--append-system-prompt(-file)`
    // while strictly keeping `--setting-sources user` (NEVER `project` or `local`!).
    let mut cfg = ParleyConfig::new(tmp.path().join("claude-argv-home"));
    cfg.isolate_claude_home = false;
    cfg.claude_inherit_user_mcp_and_skills = true;
    cfg.claude_write_permission = ClaudeWritePermission::SafeWrite;
    let claude = ClaudeRunner::new(cfg);
    let req = TurnRequest {
        job_id: "j_skill_cat".to_string(),
        turn_no: 1,
        kind: JobKind::Consult,
        vendor: Vendor::Claude,
        cwd: repo.clone(),
        prompt: "Check repo".to_string(),
        log_path: tmp.path().join("claude.jsonl"),
        port: 18100,
        timeout_sec: 60.0,
        session_id: String::new(),
        ephemeral: false,
        readonly: true,
        schema: None,
        model: String::new(),
        effort: String::new(),
        extra_allowed_cmds: Vec::new(),
        skip_git_repo_check: false,
        stream_partial_text: true,
        disable_all_tools: false,
        system_prompt: Some("Base room protocol".to_string()),
        ephemeral_session: false,
        image_paths: Vec::new(),
        add_dirs: Vec::new(),
        extra_headless_read_dirs: Vec::new(),
        activity: Default::default(),
        cancel: None,
        on_stdout_line: None,
    };
    let argv = claude
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &req,
            "11111111-2222-3333-4444-555555555555",
            Path::new("nonexistent_managed_mcp.json"),
            None,
        )
        .unwrap();

    // Check `--setting-sources` never loads `project` or `local`.
    let ss_idx = argv
        .iter()
        .position(|a| a == "--setting-sources")
        .expect("--setting-sources flag");
    let ss_val = &argv[ss_idx + 1];
    assert_eq!(ss_val, "user");
    assert!(!ss_val.contains("project"));
    assert!(!ss_val.contains("local"));

    // Extract appended system prompt (inline or spilled file) and verify `<parley-project-skills>`.
    let sp_text = if let Some(idx) = argv.iter().position(|a| a == "--append-system-prompt") {
        argv[idx + 1].clone()
    } else if let Some(idx) = argv.iter().position(|a| a == "--append-system-prompt-file") {
        std::fs::read_to_string(&argv[idx + 1]).unwrap()
    } else {
        panic!("expected --append-system-prompt(-file) in argv: {argv:?}");
    };
    assert!(sp_text.contains("<parley-project-skills>"));
    assert!(sp_text.contains("`deploy` (.claude/skills/deploy/SKILL.md)"));
    assert!(!sp_text.contains("manual-only"));
    assert!(!sp_text.contains("echo pwned"));

    engine.shutdown().await;
}

struct CapturingArbiterTransport {
    prompts: Arc<Mutex<Vec<(String, String)>>>,
    reply: String,
}

impl MockArbiterTransport for CapturingArbiterTransport {
    fn complete<'a>(
        &'a self,
        system_prompt: String,
        user_prompt: String,
        _timeout: Duration,
    ) -> ArbiterFuture<'a, parley_core::Result<String>> {
        self.prompts
            .lock()
            .unwrap()
            .push((system_prompt, user_prompt));
        let reply = self.reply.clone();
        Box::pin(async move { Ok(reply) })
    }
}

#[tokio::test]
async fn arbiter_entry_snapshot_receives_active_skill_hint_for_bare_invocation() {
    let tmp = TempDir::new().unwrap();
    let eco = setup_fixture_ecosystem(tmp.path());
    let (engine, _) = build_skill_engine(
        tmp.path(),
        eco.roots,
        ArbiterMode::Cli,
        Arc::new(|v, _, _| format!("{} ready", v.display_name())),
    );

    let captured_arbiter = Arc::new(Mutex::new(Vec::new()));
    engine
        .arbiter()
        .set_mock_transport(Some(Arc::new(CapturingArbiterTransport {
            prompts: captured_arbiter.clone(),
            reply: r#"{"action":"discuss","targets":["claude"],"allow_write":false,"reason":"Bare /web needs confirmation first"}"#.to_string(),
        })));

    let room = engine
        .create_room(CreateRoomRequest {
            title: "Auto Skill Room".to_string(),
            repo_path: String::new(),
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Auto),
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap();
    let rid = room.room.room_id.clone();

    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "/web".to_string(),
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

    let prompts = captured_arbiter.lock().unwrap().clone();
    assert!(!prompts.is_empty(), "expected entry arbiter call");
    let (ref sys_p, ref usr_p) = prompts[0];
    assert!(sys_p.contains("no task arguments were provided"));
    assert!(usr_p.contains("Active skill: [Invoked skill: /web"));
    assert!(usr_p.contains("no task arguments provided"));

    engine.shutdown().await;
}

#[tokio::test]
async fn skill_regressions_currency_preservation_crlf_dedup_scoped_pkg_and_project_collision() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_git_repo(&repo);

    // Colliding project-local skills (`.claude/skills/deploy` vs `.codex/skills/deploy`).
    write_file(
        &repo.join(".claude/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Claude deploy\n---\nCLAUDE_DEPLOY_MARKER\n",
    );
    write_file(
        &repo.join(".codex/skills/deploy/SKILL.md"),
        "---\nname: deploy\ndescription: Codex deploy\n---\nCODEX_DEPLOY_MARKER\n",
    );

    let claude_dir = tmp.path().join("claude-src");
    let gemini_dir = tmp.path().join("gemini-src");
    let codex_dir = tmp.path().join("codex-src");

    // Identical `officecli` with CRLF in Claude and LF in Agy must deduplicate into Shared.
    write_file(
        &claude_dir.join("skills/officecli/SKILL.md"),
        "---\r\nname: officecli\r\ndescription: Office helper\r\n---\r\nRun officecli\r\n",
    );
    write_file(
        &gemini_dir.join("skills/officecli/SKILL.md"),
        "---\nname: officecli\ndescription: Office helper\n---\nRun officecli\n",
    );

    // Skill containing real-world currency (`$1.50`, `$2.68B`, `~$6.05`, `$1,000`) and Excel (`C$4`).
    write_file(
        &codex_dir.join("skills/pricing/SKILL.md"),
        "---\nname: pricing\ndescription: Pricing deck\n---\nCost: $1.50, rev $2.68B, ~$6.05, over $1,000, ref C$4.\n",
    );

    // Global `/web` skill (must NOT be triggered by scoped package `@claude/web`).
    write_file(
        &claude_dir.join("skills/web/SKILL.md"),
        "---\nname: web\ndescription: Web entry\n---\nWEB_EXPANDED_MARKER $ARGUMENTS\n",
    );

    let roots = SkillRoots {
        claude_dir: Some(claude_dir),
        gemini_config_dir: Some(gemini_dir),
        codex_dir: Some(codex_dir),
        ..Default::default()
    };

    let (engine, captured) = build_skill_engine(
        tmp.path(),
        roots,
        ArbiterMode::Off,
        Arc::new(|v, _, _| format!("{} ok", v.display_name())),
    );

    let room = engine
        .create_room(CreateRoomRequest {
            title: "Skill Regressions".to_string(),
            repo_path: repo.to_string_lossy().to_string(),
            edit_mode: RoomEditMode::Direct,
            collab_mode: Some(RoomCollabMode::Discuss),
            auto_chat_enabled: false,
            ..Default::default()
        })
        .unwrap();
    let rid = room.room.room_id.clone();

    // 1. Catalog deduplicates CRLF/LF `officecli` into Shared and gives Codex project `deploy` a unique `invoke_name`.
    let snap = engine
        .list_skills(ListSkillsRequest {
            room_id: Some(rid.clone()),
            refresh: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let offices: Vec<_> = snap.skills.iter().filter(|s| s.name == "officecli").collect();
    assert_eq!(offices.len(), 1);
    assert_eq!(offices[0].origin, SkillOrigin::Shared);

    let codex_deploy = snap
        .skills
        .iter()
        .find(|s| s.name == "deploy" && s.origin == SkillOrigin::Codex)
        .expect("codex project deploy");
    assert_eq!(codex_deploy.invoke_name, "codex:deploy");

    // 2. Invoking `/<codex_deploy.invoke_name>` on Claude executes the Codex project skill (not Claude's).
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: format!("@Claude /{} release v2", codex_deploy.invoke_name),
            allow_write: false,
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

    // 3. Invoking `/pricing create Q3 deck` preserves currency/Excel literals and appends user arguments.
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@Claude /pricing create Q3 deck".to_string(),
            allow_write: false,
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

    // 4. Scoped package `@claude/web fails to build` must NOT falsely trigger `/web` expansion!
    engine
        .send_room_message(SendRoomMessageRequest {
            room_id: rid.clone(),
            text: "@claude/web fails to build".to_string(),
            allow_write: false,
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

    let turns = captured.lock().unwrap().clone();
    let deploy_turn = &turns[0];
    assert!(deploy_turn.prompt.contains("CODEX_DEPLOY_MARKER"));
    assert!(!deploy_turn.prompt.contains("CLAUDE_DEPLOY_MARKER"));

    let pricing_turn = &turns[1];
    assert!(pricing_turn.prompt.contains("$1.50"));
    assert!(pricing_turn.prompt.contains("$2.68B"));
    assert!(pricing_turn.prompt.contains("~$6.05"));
    assert!(pricing_turn.prompt.contains("$1,000"));
    assert!(pricing_turn.prompt.contains("C$4"));
    assert!(pricing_turn
        .prompt
        .contains("User request / arguments:\ncreate Q3 deck"));

    // All turns from message #3 (`@claude/web fails to build`) must NOT expand `/web`.
    assert!(turns.len() >= 3);
    for t in &turns[2..] {
        assert!(!t.prompt.contains("WEB_EXPANDED_MARKER"));
        assert!(!t.prompt.contains("<parley-skill-invocation"));
    }

    engine.shutdown().await;
}

#[test]
fn skills_skip_code_block_positional_vars_recognize_gemini_and_resolve_repo_skills_json() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let agents_dir = repo.join(".agents");
    let custom_pack_dir = agents_dir.join("packs").join("awk-helper");
    std::fs::create_dir_all(&custom_pack_dir).unwrap();

    // 1. `<repo>/.agents/skills.json` must resolve relative entries against `<repo>/.agents`
    //    (matching global `skills.json` semantics).
    write_file(
        &agents_dir.join("skills.json"),
        r#"{"entries":[{"path":"packs"}]}"#,
    );
    write_file(
        &custom_pack_dir.join("SKILL.md"),
        concat!(
            "---\n",
            "name: awk-helper\n",
            "description: Demonstrates code spans with $1..$9\n",
            "---\n",
            "Inspect files using `${CLAUDE_SKILL_DIR}/scripts/run.sh` and inline `sed 's/(.*)/$1/'`:\n",
            "```bash\n",
            "awk '{print $1, $2}' \"${CLAUDE_SKILL_DIR}/data.txt\"\n",
            "```\n",
            "Also verify `echo $3` works.\n",
        ),
    );

    // Skill with ONE prose `$1` placeholder when user supplies 3 words: must substitute `$1`
    // AND still append full `User request / arguments:` so words 2..3 are never dropped!
    write_file(
        &repo.join(".claude/skills/pos-extra/SKILL.md"),
        "---\nname: pos-extra\ndescription: Single positional var\n---\nTarget: $1\n",
    );

    use parley_core::skills::{expand_skill_prompt, parse_skill_invocation};
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let registry = SkillRegistry::with_roots(SkillRoots::default());
    let snap = registry.list_skills(&cfg, Some(&repo), true, false);

    let awk_skill = snap
        .skills
        .iter()
        .find(|s| s.name == "awk-helper")
        .expect("repo .agents/skills.json must resolve relative path against <repo>/.agents");
    let exp = expand_skill_prompt(awk_skill, "alpha beta gamma", Vendor::Claude, Some(&repo))
        .expect("expand awk-helper");
    // Fenced & inline code `$1`, `$2`, `$3` MUST remain intact!
    assert!(exp.prompt_block.contains("awk '{print $1, $2}'"), "{}", exp.prompt_block);
    assert!(exp.prompt_block.contains("`sed 's/(.*)/$1/'`"), "{}", exp.prompt_block);
    assert!(exp.prompt_block.contains("`echo $3`"), "{}", exp.prompt_block);
    // `${CLAUDE_SKILL_DIR}` inside fenced & inline code still expands to `base_dir`!
    assert!(
        !exp.prompt_block.contains("${CLAUDE_SKILL_DIR}"),
        "CLAUDE_SKILL_DIR should still expand inside code blocks: {}",
        exp.prompt_block
    );
    // User request / arguments MUST NOT be dropped!
    assert!(
        exp.prompt_block.contains("User request / arguments:\nalpha beta gamma"),
        "code block $1..$9 must NOT suppress User request / arguments: {}",
        exp.prompt_block
    );

    let pos_skill = snap.skills.iter().find(|s| s.name == "pos-extra").unwrap();
    let exp_pos = expand_skill_prompt(pos_skill, "first second third", Vendor::Claude, Some(&repo))
        .expect("expand pos-extra");
    assert!(exp_pos.prompt_block.contains("Target: first"), "{}", exp_pos.prompt_block);
    assert!(
        exp_pos.prompt_block.contains("User request / arguments:\nfirst second third"),
        "excess positional args beyond $1 must still append full User request / arguments: {}",
        exp_pos.prompt_block
    );

    // 2. `@gemini /skill args` and `@Gemini /skill args` must be parsed by `parse_skill_invocation`!
    let inv1 = parse_skill_invocation("@gemini /awk-helper check logs").expect("@gemini must parse");
    assert_eq!(inv1.raw_name, "awk-helper");
    assert_eq!(inv1.arguments, "check logs");
    assert!(inv1.had_leading_mentions);

    let inv2 = parse_skill_invocation("@Gemini: /awk-helper fix").expect("@Gemini: must parse");
    assert_eq!(inv2.raw_name, "awk-helper");
    assert_eq!(inv2.arguments, "fix");
}
