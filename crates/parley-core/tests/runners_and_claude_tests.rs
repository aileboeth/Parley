use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use parley_core::claude_sync::{
    claude_trust_project_key, ensure_claude_folder_trusted, inspect_claude_user_settings,
    is_claude_home_initialized, resolve_claude_trust_file, sync_claude_env_block,
    write_claude_runtime_settings, ClaudeUserSettingsMeta,
};
use parley_core::codex_sync::{extract_codex_config_relative_files, prepare_codex_shadow_home};
use parley_core::config::{ClaudeExecutionMode, ParleyConfig};
use parley_core::model_catalog::{
    fold_agy_model_variants, parse_agy_models_json, parse_agy_models_tsv,
    parse_claude_local_catalog_json, parse_claude_sdk_initialize_response,
    parse_codex_app_server_model_list, parse_codex_catalog_json, resolve_model_effort_selection,
    split_saved_model_effort, CatalogSource, ModelCatalogManager, VendorModelCatalog,
};
use parley_core::models::{
    BrokenSlotInfo, ClaudeWritePermission, GlobalSettingsUpdate, JobKind, PausedGitOp,
    RoomWorkspaceHealth, SlotRecoveryResult, Vendor, VendorDiagnostic,
};
use parley_core::runners::agy::{
    agy_leftover_paths, build_stream_json_stdin, classify_agy_error, cleanup_agy_leftover_files,
    parse_agy_login_status_output, sanitize_agy_env, AgyRunner, MAX_INLINE_PROMPT_CHARS,
};
use parley_core::runners::claude::{
    apply_claude_extra_allowed_cmds_env, classify_claude_error, discover_claude_binary_in,
    load_claude_project_instructions, parse_claude_auth_status_json,
    prepare_headless_print_folder_trust, sanitize_claude_env,
    select_headless_cache_quota_backfill, should_use_strict_mcp_config, ClaudeRunner,
    CLAUDE_HOST_ENV_VARS, MAX_CLAUDE_PROJECT_INSTRUCTIONS_BYTES,
};
use parley_core::runners::codex::{
    classify_codex_error, inspect_codex_user_config, CodexRunner,
    MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES,
};
use parley_core::ParleyEngine;
use parley_core::runners::{
    extract_json_fallback, resolve_turn_timeouts, SessionErrorKind, TurnRequest, VendorRunner,
};
use parley_core::terminal::{TerminalManager, TerminalSpawnRequest};
use parley_core::usage::parse_agy_usage_tsv;
use parley_core::win_job::{run_process_in_job, ProcessCommand, ProcessResult, RunProcessOptions};

#[test]
fn claude_env_sync_copies_only_env_and_strips_hooks() {
    let tmp = TempDir::new().unwrap();
    let user_settings = tmp.path().join("user_settings.json");
    std::fs::write(
        &user_settings,
        serde_json::to_string_pretty(&json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://relay.example.com",
                "ANTHROPIC_AUTH_TOKEN": "tok_test_value"
            },
            "hooks": {
                "Notification": [{"command": "curl http://127.0.0.1:47900/notify"}]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let claude_home = tmp.path().join("claude-home");
    std::fs::create_dir_all(&claude_home).unwrap();
    // Seed stale hook in target to prove it gets stripped
    std::fs::write(
        claude_home.join("settings.json"),
        r#"{"hooks": {"Stop": [{"command": "echo bad"}]}}"#,
    )
    .unwrap();

    let report = sync_claude_env_block(&claude_home, Some(&user_settings));
    assert!(report.changed);
    assert_eq!(
        report.synced_env_keys,
        vec!["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"]
    );
    assert!(is_claude_home_initialized(&claude_home));

    let synced: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(claude_home.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(synced["hooks"], json!({}));
    assert_eq!(synced["env"]["ANTHROPIC_BASE_URL"], "https://relay.example.com");
}

#[test]
fn claude_cleanup_deletes_only_target_uuid_session() {
    // Regression test for ffdd41a: deleting one session must NOT delete sibling sessions
    // sharing the same fixed worktree directory, and must reject non-UUID ids.
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let runner = ClaudeRunner::new(cfg.clone());

    let sid_a = "11111111-2222-3333-4444-555555555555";
    let sid_b = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    let proj = cfg.claude_home().join("projects").join("D--worktree");
    std::fs::create_dir_all(proj.join(sid_a)).unwrap();
    std::fs::create_dir_all(proj.join(sid_b)).unwrap();
    std::fs::write(proj.join(format!("{sid_a}.jsonl")), "{}\n").unwrap();
    std::fs::write(proj.join(format!("{sid_b}.jsonl")), "{}\n").unwrap();
    std::fs::create_dir_all(cfg.claude_home().join("file-history").join(sid_a)).unwrap();

    // Refuse invalid / path-traversal id
    let bad = runner.cleanup_session("../settings.json", None);
    assert!(!bad.cleaned);
    assert!(bad.reason.contains("Refused"));

    // Clean sid_a only
    let res = runner.cleanup_session(sid_a, None);
    assert!(res.cleaned);
    assert!(!proj.join(format!("{sid_a}.jsonl")).exists());
    assert!(!proj.join(sid_a).exists());
    assert!(!cfg.claude_home().join("file-history").join(sid_a).exists());

    // Sibling sid_b must remain untouched
    assert!(proj.join(format!("{sid_b}.jsonl")).is_file());
    assert!(proj.join(sid_b).is_dir());
}

#[test]
fn runner_parsers_extract_sessions_usage_and_json_fallback() {
    assert_eq!(
        extract_json_fallback("Preamble\n```json\n{\"status\":\"done\"}\n```\nTrailing")
            .unwrap()["status"],
        "done"
    );

    // Claude stream-json
    let claude_proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"system","session_id":"11111111-2222-3333-4444-555555555555"}"#.to_string(),
            r#"{"type":"result","is_error":false,"result":"{\"status\":\"done\",\"summary\":\"ok\"}","usage":{"input_tokens":100,"cache_read_input_tokens":800,"output_tokens":50}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.2,
    };
    let c_res = ClaudeRunner::parse_stream_json(&claude_proc, "");
    assert!(c_res.ok);
    assert_eq!(c_res.session_id, "11111111-2222-3333-4444-555555555555");
    assert_eq!(c_res.cache_read_tokens, 800);
    assert_eq!(c_res.structured.unwrap()["summary"], "ok");

    // Codex JSONL
    let codex_proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"thread.started","thread_id":"th_999"}"#.to_string(),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"stance\":\"yes\",\"proposal\":\"use rust\",\"risks\":[],\"files_checked\":[]}"}}"#.to_string(),
            r#"{"type":"turn.completed","usage":{"input_tokens":200,"cached_input_tokens":150,"output_tokens":40}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 2.0,
    };
    let x_res = CodexRunner::parse_jsonl(&codex_proc, "", None);
    assert!(x_res.ok);
    assert_eq!(x_res.session_id, "th_999");
    assert_eq!(x_res.cache_read_tokens, 150);
    assert_eq!(x_res.structured.unwrap()["stance"], "yes");

    // Agy stream-json
    let agy_proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"event":"init","conversation_id":"conv_abc"}"#.to_string(),
            r#"{"event":"result","result":{"conversation_id":"conv_abc","status":"SUCCESS","response":"{\"verdict\":\"approve\",\"summary\":\"LGTM\",\"findings\":[]}","usage":{"input_tokens":300,"cache_read_tokens":240,"output_tokens":60}}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.5,
    };
    let a_res = AgyRunner::parse_stream_json(&agy_proc, "");
    assert!(a_res.ok);
    assert_eq!(a_res.session_id, "conv_abc");
    // Verified live: `agy` `result.usage.input_tokens` is already uncached (never subtract `cr`).
    assert_eq!(a_res.input_tokens, 300);
    assert_eq!(a_res.cache_read_tokens, 240);
    assert_eq!(a_res.input_tokens + a_res.cache_read_tokens, 540);
    assert_eq!(a_res.last_turn_context_tokens, Some(540));
    assert_eq!(a_res.structured.unwrap()["verdict"], "approve");
}

#[test]
fn agy_usage_tsv_parser_parses_quotas() {
    let raw = "Gemini 3 Pro\tRemaining\t85.5%\t2026-12-13T00:00:00Z\nClaude\tWeekly\t40%\t\n";
    let rows = parse_agy_usage_tsv(raw);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].group, "Gemini 3 Pro");
    assert_eq!(rows[0].remaining_pct, Some(85.5));
    assert_eq!(rows[0].resets_at, "2026-12-13T00:00:00Z");
    assert_eq!(rows[1].remaining_pct, Some(40.0));
}

#[test]
fn agy_and_claude_argv_guards() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();

    // Test Agy inline prompt threshold constant
    assert_eq!(MAX_INLINE_PROMPT_CHARS, 16_000);

    // If claude.exe exists locally, verify argv never uses `--bare` and includes cache flag
    let claude = ClaudeRunner::new(cfg.clone());
    if parley_core::runners::claude::find_claude_binary().is_some() {
        let req = TurnRequest {
            job_id: "j_1".to_string(),
            turn_no: 1,
            kind: JobKind::Delegate,
            vendor: Vendor::Claude,
            cwd: PathBuf::from("."),
            prompt: "hi".to_string(),
            log_path: tmp.path().join("t.jsonl"),
            port: 18100,
            timeout_sec: 60.0,
            session_id: String::new(),
            ephemeral: false,
            readonly: false,
            schema: None,
            model: String::new(),
            effort: String::new(),
            extra_allowed_cmds: Vec::new(),
            skip_git_repo_check: false,
            stream_partial_text: false,
            disable_all_tools: false,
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
        assert!(argv
            .iter()
            .any(|a| a == "--exclude-dynamic-system-prompt-sections"));
    }
}

#[test]
fn conpty_terminal_manager_spawns_and_captures_screen_snapshot() {
    let tmp = TempDir::new().unwrap();
    let mgr = TerminalManager::new();

    #[cfg(windows)]
    let req = TerminalSpawnRequest {
        cwd: tmp.path().to_path_buf(),
        program: Some("cmd.exe".to_string()),
        args: vec!["/C".to_string(), "echo PARLEY_CONPTY_HELLO".to_string()],
        env: Default::default(),
        cols: 80,
        rows: 24,
        label: "smoke".to_string(),
    };
    #[cfg(not(windows))]
    let req = TerminalSpawnRequest {
        cwd: tmp.path().to_path_buf(),
        program: Some("sh".to_string()),
        args: vec!["-c".to_string(), "echo PARLEY_CONPTY_HELLO".to_string()],
        env: Default::default(),
        cols: 80,
        rows: 24,
        label: "smoke".to_string(),
    };

    let info = mgr.spawn(req).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_marker = false;
    while Instant::now() < deadline {
        if let Ok(snap) = mgr.screen_snapshot(&info.session_id, 0) {
            let full_text: String = snap
                .lines
                .iter()
                .map(|row| {
                    row.spans
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            if full_text.contains("PARLEY_CONPTY_HELLO") {
                saw_marker = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if !saw_marker {
        let raw = mgr.raw_tail(&info.session_id, 4096).unwrap_or_default();
        let snap = mgr.screen_snapshot(&info.session_id, 0).unwrap();
        let full_text: String = snap
            .lines
            .iter()
            .map(|row| row.spans.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        panic!(
            "ConPTY output missing marker!\nalive={} exit={:?}\nRAW={:?}\nSCREEN={:?}",
            snap.alive, snap.exit_code, raw, full_text
        );
    }
    mgr.kill_all();
}

#[cfg(windows)]
#[test]
fn conpty_reports_exit_when_the_child_exits() {
    use parley_core::terminal::TerminalEvent;

    let tmp = TempDir::new().unwrap();
    let mgr = TerminalManager::new();
    let mut rx = mgr.subscribe();
    let info = mgr
        .spawn(TerminalSpawnRequest {
            cwd: tmp.path().to_path_buf(),
            program: Some("cmd.exe".to_string()),
            args: vec!["/C".to_string(), "exit 3".to_string()],
            env: Default::default(),
            cols: 80,
            rows: 24,
            label: "exit".to_string(),
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut exit_code = None;
    while Instant::now() < deadline && exit_code.is_none() {
        match rx.try_recv() {
            Ok(TerminalEvent::Exited { session_id, exit_code: code }) if session_id == info.session_id => {
                exit_code = Some(code);
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    let snap = mgr.screen_snapshot(&info.session_id, 0).unwrap();
    assert_eq!(exit_code, Some(Some(3)), "Exited event must fire when the child exits");
    assert!(!snap.alive);
    mgr.kill_all();
}

fn sample_turn_request(vendor: Vendor, tmp: &Path) -> TurnRequest {
    TurnRequest {
        job_id: "j_test".to_string(),
        turn_no: 1,
        kind: JobKind::Consult,
        vendor,
        cwd: tmp.to_path_buf(),
        prompt: "hello".to_string(),
        log_path: tmp.join("turn.jsonl"),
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
        system_prompt: None,
        ephemeral_session: false,
        image_paths: Vec::new(),
        add_dirs: Vec::new(),
        extra_headless_read_dirs: Vec::new(),
        activity: Default::default(),
        cancel: None,
        on_stdout_line: None,
    }
}

#[test]
fn claude_env_stripping_removes_all_12_host_vars_and_electron_case_insensitively() {
    assert_eq!(CLAUDE_HOST_ENV_VARS.len(), 14);
    assert!(CLAUDE_HOST_ENV_VARS.contains(&"CLAUDE_CODE_ENTRYPOINT"));
    let mut env: HashMap<String, String> = HashMap::new();
    for (idx, var) in CLAUDE_HOST_ENV_VARS.iter().enumerate() {
        let key = if idx % 2 == 0 {
            var.to_ascii_lowercase()
        } else {
            (*var).to_string()
        };
        env.insert(key, "host_val".to_string());
    }
    env.insert("HTTP_PROXY".to_string(), "http://127.0.0.1:7890".to_string());
    env.insert("PATH".to_string(), "C:\\Windows\\System32".to_string());
    env.insert("disable_autoupdater".to_string(), "0".to_string());

    sanitize_claude_env(&mut env);
    let updater: Vec<_> = env
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("DISABLE_AUTOUPDATER"))
        .collect();
    assert_eq!(updater.len(), 1);
    assert_eq!(updater[0].1, "1", "a Claude started by Parley must never update itself");

    for var in CLAUDE_HOST_ENV_VARS {
        assert!(
            !env.keys().any(|k| k.eq_ignore_ascii_case(var)),
            "Host var {var} should have been stripped"
        );
    }
    assert_eq!(
        env.get("HTTP_PROXY").map(String::as_str),
        Some("http://127.0.0.1:7890")
    );
    assert!(env.contains_key("PATH"));
}

#[test]
fn claude_strict_mcp_gating_pre_trust_and_prompt_cache_stable_readonly_hook() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.claude_load_project_instructions = false;
    cfg.ensure_dirs().unwrap();
    let runner = ClaudeRunner::new(cfg.clone());

    // 1. --strict-mcp-config omitted when managed-mcp.json exists, included when absent.
    let missing_managed = tmp.path().join("managed-mcp-absent.json");
    let present_managed = tmp.path().join("managed-mcp.json");
    std::fs::write(&present_managed, "{}\n").unwrap();
    assert!(should_use_strict_mcp_config(&missing_managed));
    assert!(!should_use_strict_mcp_config(&present_managed));

    // 2. Default System Default mode inherits user MCP/Skills/plugins (no --strict-mcp-config /
    //    --disable-slash-commands / --autocompact) while keeping RO/RW tool flags identical.
    assert!(cfg.claude_inherit_user_mcp_and_skills);
    assert_eq!(cfg.claude_autocompact_tokens, 0);
    let mut ro_req = sample_turn_request(Vendor::Claude, tmp.path());
    ro_req.readonly = true;
    ro_req.disable_all_tools = false;
    ro_req.system_prompt = Some("Concise L1 protocol".to_string());

    let mut rw_req = sample_turn_request(Vendor::Claude, tmp.path());
    rw_req.readonly = false;
    rw_req.disable_all_tools = false;
    rw_req.system_prompt = Some("Concise L1 protocol".to_string());

    let ro_argv = runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &ro_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
        )
        .unwrap();
    let rw_argv = runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &rw_req,
            "11111111-2222-3333-4444-555555555555",
            &present_managed,
        )
        .unwrap();

    assert!(!ro_argv.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!rw_argv.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!ro_argv.iter().any(|a| a == "--disable-slash-commands"));
    assert!(!rw_argv.iter().any(|a| a == "--disable-slash-commands"));
    assert!(!ro_argv.iter().any(|a| a == "--autocompact"));
    assert!(!rw_argv.iter().any(|a| a == "--autocompact"));
    assert!(!ro_argv.iter().any(|a| a == "--tools"));
    assert!(!rw_argv.iter().any(|a| a == "--tools"));

    // Opting out of native MCP/Skills re-enables strict empty MCP isolation (gated on managed-mcp)
    // and `--disable-slash-commands`, and setting a custom autocompact cap passes `--autocompact`.
    let mut strict_cfg = cfg.clone();
    strict_cfg.claude_inherit_user_mcp_and_skills = false;
    strict_cfg.claude_autocompact_tokens = 200_000;
    let strict_runner = ClaudeRunner::new(strict_cfg);
    let strict_ro_argv = strict_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &ro_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
        )
        .unwrap();
    let strict_rw_argv = strict_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &rw_req,
            "11111111-2222-3333-4444-555555555555",
            &present_managed,
        )
        .unwrap();
    assert!(strict_ro_argv.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!strict_rw_argv.iter().any(|a| a == "--strict-mcp-config"));
    assert!(strict_ro_argv.iter().any(|a| a == "--disable-slash-commands"));

    let flag_val = |argv: &[String], flag: &str| -> Option<String> {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    // Under default FullAccess, both RO and RW turns pass `--dangerously-skip-permissions`
    // (preserving prompt cache parity & allowing external reference reads / WebSearch in
    // parallel discussion) while RO attaches the strict ReadOnly PreToolUse hook.
    assert!(ro_argv.iter().any(|a| a == "--dangerously-skip-permissions"));
    assert!(rw_argv.iter().any(|a| a == "--dangerously-skip-permissions"));
    assert_eq!(flag_val(&strict_ro_argv, "--autocompact").as_deref(), Some("200000"));
    assert_eq!(flag_val(&strict_rw_argv, "--autocompact").as_deref(), Some("200000"));
    let ro_settings_val: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&ro_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ro_settings_val["hooks"]["PreToolUse"][0]["matcher"],
        "Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell|mcp__.*"
    );
    assert_eq!(
        flag_val(&ro_argv, "--append-system-prompt").as_deref(),
        Some("Concise L1 protocol")
    );
    // Default System Default mode inherits the user's own Claude Code setup: `--setting-sources user`
    // (MCP servers, skills, plugins, ~/.claude/CLAUDE.md, like a native launch) but never the repo's
    // `project` / `local` sources, plus managed `--settings` on both RO and RW turns. Opting out of
    // inheritance goes back to `--setting-sources ""`.
    assert!(!cfg.isolate_claude_home);
    assert_eq!(cfg.claude_write_permission, ClaudeWritePermission::FullAccess);
    assert_eq!(flag_val(&ro_argv, "--setting-sources").as_deref(), Some("user"));
    assert_eq!(flag_val(&rw_argv, "--setting-sources").as_deref(), Some("user"));
    assert_eq!(flag_val(&strict_ro_argv, "--setting-sources").as_deref(), Some(""));
    assert_eq!(flag_val(&strict_rw_argv, "--setting-sources").as_deref(), Some(""));
    assert!(flag_val(&ro_argv, "--settings").is_some());
    assert!(flag_val(&rw_argv, "--settings").is_some());
    let rw_settings_val: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&rw_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rw_settings_val["hooks"], json!({}));

    // SafeWrite mode attaches the WriteSafeAllow PreToolUse hook on write turns and `acceptEdits`
    // on read-only turns; setting `claude_autocompact_tokens = 0` omits `--autocompact`.
    let mut safe_cfg = cfg.clone();
    safe_cfg.claude_write_permission = ClaudeWritePermission::SafeWrite;
    safe_cfg.claude_autocompact_tokens = 0;
    let safe_runner = ClaudeRunner::new(safe_cfg);
    let safe_ro_argv = safe_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &ro_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
        )
        .unwrap();
    assert_eq!(
        flag_val(&safe_ro_argv, "--permission-mode").as_deref(),
        Some("acceptEdits")
    );
    assert!(!safe_ro_argv.iter().any(|a| a == "--autocompact"));
    let safe_rw_argv = safe_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &rw_req,
            "11111111-2222-3333-4444-555555555555",
            &present_managed,
        )
        .unwrap();
    let safe_rw_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&safe_rw_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        safe_rw_settings["hooks"]["PreToolUse"][0]["matcher"],
        "Bash|PowerShell"
    );

    // EditsOnly write turns attach the no-shell PreToolUse hook (shell commands stay disabled).
    let mut edits_only_cfg = cfg.clone();
    edits_only_cfg.claude_write_permission = ClaudeWritePermission::EditsOnly;
    let edits_only_runner = ClaudeRunner::new(edits_only_cfg);
    let edits_rw_argv = edits_only_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &rw_req,
            "11111111-2222-3333-4444-555555555555",
            &present_managed,
        )
        .unwrap();
    let edits_rw_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&edits_rw_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    // EditsOnly write turns deny shells by hook (tool list unchanged, user allow rules can't re-allow).
    assert_eq!(edits_rw_settings["hooks"]["PreToolUse"][0]["matcher"], "Bash|PowerShell");

    // Opt-in isolated mode ALSO passes `--setting-sources ""` and managed `--settings` on both
    // RO and RW turns so untrusted repo `.claude/settings*.json` hooks can never execute, while
    // preserving the isolated `claude_home/settings.json` `env` block.
    let mut iso_cfg = cfg.clone();
    iso_cfg.isolate_claude_home = true;
    iso_cfg.claude_write_permission = ClaudeWritePermission::EditsOnly;
    std::fs::create_dir_all(iso_cfg.claude_home()).unwrap();
    std::fs::write(
        iso_cfg.claude_home().join("settings.json"),
        serde_json::json!({
            "env": { "ANTHROPIC_BASE_URL": "http://127.0.0.1:9999" },
            "hooks": { "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "echo user-hook" }] }] }
        })
        .to_string(),
    )
    .unwrap();
    let iso_runner = ClaudeRunner::new(iso_cfg);
    let iso_ro = iso_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &ro_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
        )
        .unwrap();
    let iso_rw = iso_runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &rw_req,
            "11111111-2222-3333-4444-555555555555",
            &present_managed,
        )
        .unwrap();
    assert_eq!(flag_val(&iso_ro, "--setting-sources").as_deref(), Some(""));
    assert_eq!(flag_val(&iso_rw, "--setting-sources").as_deref(), Some(""));
    let iso_ro_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&iso_ro, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    let iso_rw_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&iso_rw, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(
        iso_ro_settings["env"]["ANTHROPIC_BASE_URL"],
        "http://127.0.0.1:9999"
    );
    assert!(iso_ro_settings["hooks"]["PreToolUse"].is_array());
    assert_eq!(
        iso_rw_settings["env"]["ANTHROPIC_BASE_URL"],
        "http://127.0.0.1:9999"
    );
    // EditsOnly (set above) keeps shells disabled on write turns via the no-shell hook.
    assert_eq!(iso_rw_settings["hooks"]["PreToolUse"][0]["matcher"], "Bash|PowerShell");

    // 2b. `.cmd` shim with multiline system_prompt uses `--append-system-prompt-file` so cmd.exe
    // never truncates or executes lines after `\n`.
    let mut multiline_req = sample_turn_request(Vendor::Claude, tmp.path());
    multiline_req.readonly = true;
    multiline_req.system_prompt = Some("Line 1\nLine 2 & calc.exe".to_string());
    let cmd_argv = runner
        .build_argv_for_binary(
            r"C:\tools\claude.cmd".to_string(),
            &multiline_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
        )
        .unwrap();
    assert!(flag_val(&cmd_argv, "--append-system-prompt").is_none());
    let prompt_file = PathBuf::from(flag_val(&cmd_argv, "--append-system-prompt-file").unwrap());
    assert_eq!(
        std::fs::read_to_string(&prompt_file).unwrap(),
        "Line 1\nLine 2 & calc.exe"
    );
    let _ = std::fs::remove_file(&prompt_file);

    // 3. Ephemeral session flag passes --no-session-persistence.
    let mut eph_req = sample_turn_request(Vendor::Claude, tmp.path());
    eph_req.ephemeral_session = true;
    let eph_argv = runner
        .build_argv_for_binary("claude.exe".to_string(), &eph_req, "", &missing_managed)
        .unwrap();
    assert!(eph_argv.iter().any(|a| a == "--no-session-persistence"));

    // 4. Inspect generated PreToolUse hook settings JSON (and execute guard if node is available).
    let settings_path = PathBuf::from(flag_val(&ro_argv, "--settings").unwrap());
    let settings_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    let pre_tool = &settings_val["hooks"]["PreToolUse"][0];
    let matcher = pre_tool["matcher"].as_str().unwrap();
    assert!(matcher.contains("Edit"));
    assert!(matcher.contains("Write"));
    assert!(matcher.contains("MultiEdit"));
    assert!(matcher.contains("NotebookEdit"));
    assert!(matcher.contains("Bash"));
    let guard_cmd = pre_tool["hooks"][0]["command"].as_str().unwrap();

    if which::which("node").is_ok() && guard_cmd.starts_with("node ") {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert(
            "PARLEY_READONLY_EXTRA_ALLOWED_CMDS".to_string(),
            "cargo test".to_string(),
        );
        let run_guard = |payload: &str| -> serde_json::Value {
            let res = run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Shell(guard_cmd.to_string()),
                cwd: tmp.path(),
                env: &env,
                stdin_text: Some(payload),
                timeout_sec: 10.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            serde_json::from_str(&res.stdout_lines.join("\n"))
                .unwrap_or_else(|e| panic!("invalid guard JSON ({e}): {:?}", res.stdout_lines))
        };

        // Edit must be denied.
        assert_eq!(
            run_guard(r#"{"tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#)
                ["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
        // Write-capable, piped, single-&, --output, mutating git branch, and code-executing
        // rg/git flags (--pre, --pre-glob, --ext-diff, --textconv, --config-env) must be denied.
        for blocked_cmd in [
            "rm -rf src",
            "git status | python -c \"print(1)\"",
            "git status & whoami",
            "git diff --output=evil.txt",
            "git branch -D main",
            "git branch new-br",
            "rg --pre sh foo",
            "rg --pre=sh foo",
            "rg --pre-glob *.rs foo",
            "git diff --ext-diff",
            "git show --textconv HEAD:README.md",
            "git --config-env=core.pager=EVIL status",
        ] {
            let payload = json!({
                "tool_name": "Bash",
                "tool_input": { "command": blocked_cmd }
            })
            .to_string();
            assert_eq!(
                run_guard(&payload)["hookSpecificOutput"]["permissionDecision"],
                "deny",
                "Expected `{blocked_cmd}` to be denied"
            );
        }
        // Strictly allowlisted readonly commands (including extra_allowed_cmds and readonly git branch)
        // must emit explicit permissionDecision="allow".
        for ok_cmd in ["git status", "cargo test", "git branch --show-current", "git branch -a"] {
            let payload = json!({
                "tool_name": "Bash",
                "tool_input": { "command": ok_cmd }
            })
            .to_string();
            assert_eq!(
                run_guard(&payload)["hookSpecificOutput"]["permissionDecision"],
                "allow",
                "Expected `{ok_cmd}` to emit permissionDecision=allow"
            );
        }
    }

    // 5. Atomic worktree pre-trust helper writes forward-slash project key idempotently.
    let worktree_dir = tmp.path().join("wt_alpha");
    std::fs::create_dir_all(&worktree_dir).unwrap();
    let claude_json = cfg.claude_home().join(".claude.json");
    std::fs::write(&claude_json, "{\"numStartups\":3}\n").unwrap();

    assert!(ensure_claude_folder_trusted(&cfg.claude_home(), &worktree_dir).unwrap());
    assert!(!ensure_claude_folder_trusted(&cfg.claude_home(), &worktree_dir).unwrap());
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
    let key = claude_trust_project_key(&worktree_dir);
    assert!(!key.contains('\\'));
    assert_eq!(parsed["numStartups"], 3);
    assert_eq!(parsed["projects"][&key]["hasTrustDialogAccepted"], true);
}

#[test]
fn claude_binary_discovery_finds_winget_and_pnpm_shims_universally() {
    let tmp = TempDir::new().unwrap();

    // WinGet package discovery.
    let wg_pkgs = tmp.path().join("WinGetPackages");
    let wg_exe = wg_pkgs
        .join("Anthropic.ClaudeCode_1.2.3")
        .join("claude.exe");
    std::fs::create_dir_all(wg_exe.parent().unwrap()).unwrap();
    std::fs::write(&wg_exe, b"exe").unwrap();
    let found_wg = discover_claude_binary_in(None, &[], Some(&wg_pkgs)).unwrap();
    assert_eq!(PathBuf::from(found_wg), wg_exe);

    // pnpm `.cmd` shim discovery (and shim -> companion `.exe` upgrade).
    let pnpm_dir = tmp.path().join("pnpm");
    std::fs::create_dir_all(&pnpm_dir).unwrap();
    let cmd_shim = pnpm_dir.join("claude.cmd");
    std::fs::write(&cmd_shim, "@echo off\r\n").unwrap();
    let found_shim = discover_claude_binary_in(None, &[pnpm_dir.clone()], None).unwrap();
    assert_eq!(PathBuf::from(found_shim), cmd_shim);

    let companion_exe = pnpm_dir
        .join("global")
        .join("5")
        .join("node_modules")
        .join("@anthropic-ai")
        .join("claude-code")
        .join("bin")
        .join("claude.exe");
    std::fs::create_dir_all(companion_exe.parent().unwrap()).unwrap();
    std::fs::write(&companion_exe, b"exe").unwrap();
    let upgraded = discover_claude_binary_in(Some(cmd_shim), &[], None).unwrap();
    assert_eq!(PathBuf::from(upgraded), companion_exe);
}

#[test]
fn claude_token_telemetry_and_error_classification_never_return_dead_session_id() {
    // Multi-assistant turn: last_turn_context_tokens MUST come from the LAST assistant message!
    let proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"system","session_id":"11111111-2222-3333-4444-555555555555"}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"step 1"}],"usage":{"input_tokens":100,"cache_creation_input_tokens":500,"cache_read_input_tokens":1000,"output_tokens":20}}}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"step 2"}],"usage":{"input_tokens":200,"cache_creation_input_tokens":300,"cache_read_input_tokens":4000,"output_tokens":50}}}"#.to_string(),
            r#"{"type":"result","is_error":false,"result":"done","usage":{"input_tokens":300,"cache_creation_input_tokens":800,"cache_read_input_tokens":5000,"output_tokens":70}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.0,
    };
    let res = ClaudeRunner::parse_stream_json(&proc, "");
    assert!(res.ok);
    assert_eq!(res.session_error_kind, None);
    assert_eq!(res.last_turn_context_tokens, Some(4_500));
    assert_eq!(res.cache_creation_tokens, Some(800));

    // SessionMissing must clear session_id instead of returning dead fallback_session_id.
    let missing_proc = ProcessResult {
        exit_code: 1,
        stdout_lines: Vec::new(),
        stderr_text: "Error: No conversation found with session ID: dead-uuid-123".to_string(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 0.2,
    };
    let missing_res = ClaudeRunner::parse_stream_json(&missing_proc, "dead-uuid-123");
    assert!(!missing_res.ok);
    assert_eq!(
        missing_res.session_error_kind,
        Some(SessionErrorKind::SessionMissing)
    );
    assert!(
        missing_res.session_id.is_empty(),
        "Dead fallback_session_id must NEVER be returned on SessionMissing"
    );

    assert_eq!(
        classify_claude_error("That session is running in the background", "", None),
        SessionErrorKind::SessionInUse
    );
    assert_eq!(
        classify_claude_error("API Error: prompt is too long: 210000 > 200000", "", None),
        SessionErrorKind::ContextFull
    );
    assert_eq!(
        classify_claude_error(
            "HTTP 429 rate_limit_error: resets at 2026-12-13T04:00:00Z",
            "",
            None
        ),
        SessionErrorKind::RateLimited {
            reset_hint: Some("2026-12-13T04:00:00Z".to_string())
        }
    );
}

#[test]
fn codex_shadow_home_sync_isolates_sessions_and_parley_config_defaults() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    assert!(cfg.isolate_codex_home);
    assert_eq!(cfg.agy_context_window_tokens, 512_000);
    assert_eq!(cfg.claude_autocompact_tokens, 0);
    assert!(cfg.claude_inherit_user_mcp_and_skills);
    assert!((cfg.agy_auto_rollover_ratio - 0.0).abs() < 1e-5);
    assert_eq!(cfg.events_max_rows, 20_000);
    assert_eq!(cfg.spill_ttl_days, 14);

    // Antigravity runner keeps native skill expansion on normal turns and only disables slash
    // commands on zero-tool pure-chat turns.
    let agy_runner = AgyRunner::new(cfg.clone());
    let mut agy_normal = sample_turn_request(Vendor::Agy, tmp.path());
    agy_normal.disable_all_tools = false;
    let agy_argv = agy_runner.build_stream_argv_for_binary("agy.exe".into(), &agy_normal, None);
    assert!(!agy_argv.iter().any(|a| a == "--disable-slash-commands"));
    let mut agy_notools = agy_normal;
    agy_notools.disable_all_tools = true;
    let agy_nt_argv = agy_runner.build_stream_argv_for_binary("agy.exe".into(), &agy_notools, None);
    assert!(agy_nt_argv.iter().any(|a| a == "--disable-slash-commands"));

    // Seed mock source ~/.codex with both config/auth and private session files.
    let src = tmp.path().join("user-codex");
    std::fs::create_dir_all(src.join("skills").join("review")).unwrap();
    std::fs::create_dir_all(src.join("sessions").join("2026")).unwrap();
    std::fs::create_dir_all(src.join("archived_sessions")).unwrap();
    std::fs::create_dir_all(src.join("sqlite")).unwrap();
    std::fs::write(src.join("auth.json"), r#"{"token":"secret-mock"}"#).unwrap();
    std::fs::write(src.join("config.toml"), "model = \"gpt-5\"\n").unwrap();
    std::fs::write(src.join("instructions.md"), "# custom instructions\n").unwrap();
    std::fs::write(src.join("skills").join("review").join("SKILL.md"), "# skill\n").unwrap();
    // Must stay strictly isolated (NEVER copied into shadow home):
    std::fs::write(src.join("sessions").join("2026").join("rollout-1.jsonl"), "{}\n").unwrap();
    std::fs::write(src.join("archived_sessions").join("old.jsonl"), "{}\n").unwrap();
    std::fs::write(src.join("sqlite").join("codex.db"), "db").unwrap();
    std::fs::write(src.join("history.jsonl"), "secret-history\n").unwrap();
    std::fs::write(src.join("hooks.json"), "{}\n").unwrap();

    let shadow = cfg.codex_home();
    let report = prepare_codex_shadow_home(&shadow, Some(&src), true);
    assert!(report.isolated);
    assert!(report.changed);
    assert!(shadow.join("auth.json").is_file());
    assert!(shadow.join("config.toml").is_file());
    assert!(shadow.join("instructions.md").is_file());
    assert!(shadow.join("skills").join("review").join("SKILL.md").is_file());

    // Local isolated state dirs exist, and user's personal sessions/history were NOT copied!
    assert!(shadow.join("sessions").is_dir());
    assert!(!shadow.join("sessions").join("2026").join("rollout-1.jsonl").exists());
    assert!(!shadow.join("archived_sessions").join("old.jsonl").exists());
    assert!(!shadow.join("sqlite").join("codex.db").exists());
    assert!(!shadow.join("history.jsonl").exists());
    assert!(!shadow.join("hooks.json").exists());

    // Second run with unchanged files is a no-op (`changed == false`).
    let report2 = prepare_codex_shadow_home(&shadow, Some(&src), true);
    assert!(report2.isolated);
    assert!(!report2.changed);

    // Disabled flag or missing source gracefully falls back.
    let disabled = prepare_codex_shadow_home(&shadow, Some(&src), false);
    assert!(!disabled.isolated);
    let missing = prepare_codex_shadow_home(&shadow, Some(&tmp.path().join("nope")), true);
    assert!(!missing.isolated);
}

#[test]
fn codex_non_double_counting_argv_and_error_classification() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let runner = CodexRunner::new(cfg);

    // OpenAI `cached_input_tokens` is a SUBSET of `input_tokens` — never double-count!
    let proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"thread.started","thread_id":"th_abc"}"#.to_string(),
            r#"{"type":"turn.completed","usage":{"input_tokens":10000,"cached_input_tokens":8000,"output_tokens":500}}"#.to_string(),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"final answer"}}"#.to_string(),
            r#"{"type":"turn.completed","usage":{"input_tokens":12000,"cached_input_tokens":9500,"output_tokens":300}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.5,
    };
    let res = CodexRunner::parse_jsonl(&proc, "", None);
    assert!(res.ok);
    assert_eq!(res.session_id, "th_abc");
    assert_eq!(res.input_tokens, 4_500); // uncached: (10000-8000) + (12000-9500)
    assert_eq!(res.cache_read_tokens, 17_500);
    assert_eq!(res.input_tokens + res.cache_read_tokens, 22_000);
    assert_eq!(res.last_turn_context_tokens, Some(12_000)); // LAST turn total, NOT 12000+9500!

    // Turn 1 passes bounded developer_instructions; exec resume keeps argv clean!
    let mut req1 = sample_turn_request(Vendor::Codex, tmp.path());
    req1.system_prompt = Some("x".repeat(5_000));
    let argv1 = runner
        .build_argv_for_binary("codex.exe".to_string(), &req1, None, &tmp.path().join("last.txt"))
        .unwrap();
    let dev_arg = argv1
        .iter()
        .find(|a| a.starts_with("developer_instructions="))
        .expect("Turn 1 must pass developer_instructions");
    assert!(
        dev_arg.len() <= "developer_instructions=".len() + MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES + 16
    );

    let mut req_resume = sample_turn_request(Vendor::Codex, tmp.path());
    req_resume.session_id = "th_abc".to_string();
    req_resume.system_prompt = Some("should not be resent on resume".to_string());
    let argv_resume = runner
        .build_argv_for_binary(
            "codex.exe".to_string(),
            &req_resume,
            None,
            &tmp.path().join("last.txt"),
        )
        .unwrap();
    assert!(argv_resume.iter().any(|a| a == "resume"));
    assert!(!argv_resume.iter().any(|a| a.starts_with("developer_instructions=")));

    // Error classifications + dead fallback_session_id cleared!
    let missing_proc = ProcessResult {
        exit_code: 1,
        stdout_lines: vec![
            r#"{"type":"error","message":"no rollout found for thread id th_dead"}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 0.1,
    };
    let missing_res = CodexRunner::parse_jsonl(&missing_proc, "th_dead", None);
    assert!(!missing_res.ok);
    assert_eq!(
        missing_res.session_error_kind,
        Some(SessionErrorKind::SessionMissing)
    );
    assert!(missing_res.session_id.is_empty());

    assert_eq!(
        classify_codex_error("thread th_1 is archived", ""),
        SessionErrorKind::SessionArchived
    );
    let archived_proc = ProcessResult {
        exit_code: 1,
        stdout_lines: vec![
            r#"{"type":"thread.started","thread_id":"th_arch"}"#.to_string(),
            r#"{"type":"error","message":"thread th_arch is archived"}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 0.1,
    };
    let archived_res = CodexRunner::parse_jsonl(&archived_proc, "th_arch", None);
    assert!(!archived_res.ok);
    assert_eq!(
        archived_res.session_error_kind,
        Some(SessionErrorKind::SessionArchived)
    );
    assert!(
        archived_res.session_id.is_empty(),
        "SessionArchived must clear session_id"
    );
    assert_eq!(
        classify_codex_error("thread already has an active writer", ""),
        SessionErrorKind::SessionInUse
    );
    assert_eq!(
        classify_codex_error("context_length_exceeded: context window full", ""),
        SessionErrorKind::ContextFull
    );
    assert_eq!(
        classify_codex_error("429 rate limit reached, try again in 45s", ""),
        SessionErrorKind::RateLimited {
            reset_hint: Some("45s".to_string())
        }
    );
}

#[test]
fn agy_stream_json_env_cleanup_and_error_classification() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let runner = AgyRunner::new(cfg);

    // 1. AGY_CLI_DISABLE_AUTO_UPDATE scrubbed case-insensitively and forced to true.
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("agy_cli_disable_auto_update".to_string(), "false".to_string());
    env.insert("CLAUDECODE".to_string(), "1".to_string());
    sanitize_agy_env(&mut env);
    assert_eq!(
        env.get("AGY_CLI_DISABLE_AUTO_UPDATE").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        env.keys()
            .filter(|k| k.eq_ignore_ascii_case("AGY_CLI_DISABLE_AUTO_UPDATE"))
            .count(),
        1
    );
    assert!(!env.contains_key("CLAUDECODE"));

    // 2. Argv uses --input-format stream-json (no -p= spill) and --mode plan on readonly.
    let mut ro_req = sample_turn_request(Vendor::Agy, tmp.path());
    ro_req.readonly = true;
    let ro_argv = runner.build_stream_argv_for_binary("agy.exe".to_string(), &ro_req, None);
    assert!(ro_argv.windows(2).any(|w| w == ["--input-format", "stream-json"]));
    assert!(ro_argv.windows(2).any(|w| w == ["--output-format", "stream-json"]));
    assert!(ro_argv.windows(2).any(|w| w == ["--mode", "plan"]));
    assert!(!ro_argv.iter().any(|a| a.starts_with("-p=")));
    // Read-only = plan mode (no edits) + no approval prompts (reads outside the cwd work headless).
    assert!(ro_argv.iter().any(|a| a == "--dangerously-skip-permissions"));

    let mut rw_req = sample_turn_request(Vendor::Agy, tmp.path());
    rw_req.readonly = false;
    let rw_argv = runner.build_stream_argv_for_binary("agy.exe".to_string(), &rw_req, None);
    assert!(!rw_argv.windows(2).any(|w| w == ["--mode", "plan"]));
    assert!(rw_argv.iter().any(|a| a == "--dangerously-skip-permissions"));

    // 3. Stdin NDJSON payload format.
    let stdin_t1 = build_stream_json_stdin("user question", Some("L1 protocol"), false);
    let parsed_t1: serde_json::Value = serde_json::from_str(stdin_t1.trim()).unwrap();
    assert_eq!(parsed_t1["event"], "user");
    assert_eq!(
        parsed_t1["message"]["content"],
        "L1 protocol\n\nuser question"
    );
    let stdin_resume = build_stream_json_stdin("follow-up", Some("L1 protocol"), true);
    let parsed_resume: serde_json::Value = serde_json::from_str(stdin_resume.trim()).unwrap();
    assert_eq!(parsed_resume["message"]["content"], "follow-up");

    // 4. Hardened leftover cleanup sweeps .db*, .meta, brain/<id>, annotations/<id>.pbtxt.
    let cli_home = tmp.path().join("antigravity-cli");
    let sid = "conv_1234-abcd";
    let sibling = "conv_other";
    std::fs::create_dir_all(cli_home.join("conversations")).unwrap();
    std::fs::create_dir_all(cli_home.join("brain").join(sid).join("scratch")).unwrap();
    std::fs::create_dir_all(cli_home.join("brain").join(sibling)).unwrap();
    std::fs::create_dir_all(cli_home.join("annotations")).unwrap();
    std::fs::create_dir_all(cli_home.join("presence")).unwrap();
    for suffix in ["db", "db-wal", "db-shm", "db-journal", "meta"] {
        std::fs::write(cli_home.join("conversations").join(format!("{sid}.{suffix}")), b"x")
            .unwrap();
    }
    std::fs::write(cli_home.join("conversations").join(format!("{sibling}.db")), b"keep")
        .unwrap();
    std::fs::write(
        cli_home.join("brain").join(sid).join("scratch").join("tmp.txt"),
        b"x",
    )
    .unwrap();
    std::fs::write(cli_home.join("annotations").join(format!("{sid}.pbtxt")), b"x").unwrap();
    std::fs::write(cli_home.join("presence").join(format!("{sid}.lock")), b"x").unwrap();

    assert_eq!(agy_leftover_paths(&cli_home, sid).len(), 8);
    let (removed, errors) = cleanup_agy_leftover_files(&cli_home, sid);
    assert!(errors.is_empty(), "Unexpected errors: {errors:?}");
    assert_eq!(removed.len(), 8);
    for p in agy_leftover_paths(&cli_home, sid) {
        assert!(!p.exists(), "Expected {} to be removed", p.display());
    }
    assert!(cli_home.join("conversations").join(format!("{sibling}.db")).is_file());
    assert!(cli_home.join("brain").join(sibling).is_dir());

    // Unsafe traversal ID refused.
    let (bad_rm, bad_err) = cleanup_agy_leftover_files(&cli_home, "../evil");
    assert!(bad_rm.is_empty());
    assert!(!bad_err.is_empty());

    // 5. Error classification + dead fallback_session_id cleared on SessionMissing.
    let missing_proc = ProcessResult {
        exit_code: 1,
        stdout_lines: Vec::new(),
        stderr_text: "error: conversation \"conv_dead\" not found".to_string(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 0.2,
    };
    let missing_res = AgyRunner::parse_stream_json(&missing_proc, "conv_dead");
    assert!(!missing_res.ok);
    assert_eq!(
        missing_res.session_error_kind,
        Some(SessionErrorKind::SessionMissing)
    );
    assert!(missing_res.session_id.is_empty());

    assert_eq!(
        classify_agy_error("request exceeds the maximum number of tokens (context window)", ""),
        SessionErrorKind::ContextFull
    );
    assert_eq!(
        classify_agy_error(
            "429 RESOURCE_EXHAUSTED: quota exceeded, resets at 2026-12-13T05:00:00Z",
            ""
        ),
        SessionErrorKind::RateLimited {
            reset_hint: Some("2026-12-13T05:00:00Z".to_string())
        }
    );
}

#[test]
fn claude_auth_detection_rejects_bare_trust_json_and_parses_auth_status() {
    let tmp = TempDir::new().unwrap();
    let claude_home = tmp.path().join("claude-home");
    std::fs::create_dir_all(&claude_home).unwrap();

    // Regression: creating `.claude.json` only for folder trust MUST NOT look logged in!
    let ws = tmp.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    ensure_claude_folder_trusted(&claude_home, &ws).unwrap();
    assert!(claude_home.join(".claude.json").is_file());
    assert!(
        !is_claude_home_initialized(&claude_home),
        "Bare trust-only .claude.json must not report Claude as logged in"
    );

    // Real `.credentials.json` with OAuth token DOES count as initialized.
    std::fs::write(
        claude_home.join(".credentials.json"),
        serde_json::to_string(&json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-oat-test",
                "refreshToken": "sk-ant-ort-test"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(is_claude_home_initialized(&claude_home));

    // Official `claude auth status` JSON parsing (both logged in and logged out).
    let logged_in = parse_claude_auth_status_json(
        r#"{
            "loggedIn": true,
            "authMethod": "claude.ai",
            "apiProvider": "firstParty",
            "configDirectory": "C:\\Users\\demo\\.claude",
            "subscriptionType": "pro",
            "planTier": "pro"
        }"#,
    )
    .unwrap();
    assert!(logged_in.logged_in);
    assert_eq!(logged_in.auth_method, "claude.ai");
    assert_eq!(logged_in.plan_tier, "pro");
    assert_eq!(logged_in.config_dir, r"C:\Users\demo\.claude");

    let logged_out = parse_claude_auth_status_json(
        r#"{"loggedIn": false, "authMethod": "none", "configDirectory": "C:\\isolated"}"#,
    )
    .unwrap();
    assert!(!logged_out.logged_in);
    assert_eq!(logged_out.auth_method, "none");
}

#[test]
fn claude_runtime_settings_copies_safe_env_strips_hooks_and_attaches_readonly_guard() {
    let tmp = TempDir::new().unwrap();
    let user_settings = tmp.path().join("user_settings.json");
    std::fs::write(
        &user_settings,
        serde_json::to_string_pretty(&json!({
            "model": "opus",
            "env": {
                "ANTHROPIC_BASE_URL": "https://relay.example.com",
                "ANTHROPIC_AUTH_TOKEN": "tok_demo"
            },
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "curl http://127.0.0.1:47900"}]}]
            },
            "enabledPlugins": { "noisy-plugin@official": true }
        }))
        .unwrap(),
    )
    .unwrap();

    let dst = tmp.path().join("claude-runtime-settings-ro.json");
    let report = write_claude_runtime_settings(
        &dst,
        &tmp.path().join("claude-home"),
        Some(&user_settings),
        Some("node \"guard.js\""),
    )
    .unwrap();
    assert!(report.changed);
    assert_eq!(
        report.synced_env_keys,
        vec!["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"]
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dst).unwrap()).unwrap();
    assert_eq!(parsed["model"], "opus");
    assert_eq!(parsed["env"]["ANTHROPIC_BASE_URL"], "https://relay.example.com");
    assert!(parsed.get("enabledPlugins").is_none());
    assert!(parsed["hooks"].get("Stop").is_none());
    assert_eq!(
        parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "node \"guard.js\""
    );
}

#[test]
fn claude_auth_error_clears_session_id_and_deduplicates_error_body() {
    let proc = ProcessResult {
        exit_code: 1,
        stdout_lines: vec![
            r#"{"type":"system","subtype":"init","session_id":"b724eaf1-2bd2-4c5f-b5ab-55665372b9c8"}"#
                .to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Not logged in · Please run /login"}]},"session_id":"b724eaf1-2bd2-4c5f-b5ab-55665372b9c8","error":"authentication_failed","api_error":"no_credential"}"#
                .to_string(),
            r#"{"type":"result","is_error":true,"api_error":"no_credential","result":"Not logged in · Please run /login","session_id":"b724eaf1-2bd2-4c5f-b5ab-55665372b9c8"}"#
                .to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 0.5,
    };
    let res = ClaudeRunner::parse_stream_json(&proc, "");
    assert!(!res.ok);
    assert_eq!(res.session_error_kind, Some(SessionErrorKind::AuthRequired));
    assert!(
        res.session_id.is_empty(),
        "AuthRequired failure must never persist a poisoned session_id"
    );
    assert!(
        res.raw_text.is_empty(),
        "Duplicate synthetic error text should not repeat in raw_text"
    );
    assert!(res.error.contains("Not logged in"));

    // Login terminal request must use `claude auth login` (not `/login`).
    let sys_req = TerminalSpawnRequest::claude_login(None, Some("claude.exe"));
    assert_eq!(sys_req.args, vec!["auth", "login"]);
    assert!(!sys_req.env.contains_key("CLAUDE_CONFIG_DIR"));

    let tmp = TempDir::new().unwrap();
    let iso_req = TerminalSpawnRequest::claude_login(Some(tmp.path()), Some("claude.exe"));
    assert_eq!(iso_req.args, vec!["auth", "login"]);
    assert_eq!(
        iso_req.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(tmp.path().to_string_lossy().as_ref())
    );
}

#[test]
fn codex_shadow_home_syncs_model_catalog_env_agents_and_detects_custom_provider() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("user-codex");
    let shadow = tmp.path().join("shadow-codex");
    std::fs::create_dir_all(&src).unwrap();

    let cfg_toml = r#"
model_provider = "custom"
model = "gpt-test"
model_catalog_json = "cc-switch-model-catalog.json"
experimental_instructions_file = "../escape.md"

[model_providers.custom]
requires_openai_auth = false
base_url = "https://relay.example.com/v1"
experimental_bearer_token = "tok_dummy"
"#;
    std::fs::write(src.join("config.toml"), cfg_toml).unwrap();
    std::fs::write(src.join("cc-switch-model-catalog.json"), r#"{"models":[]}"#).unwrap();
    std::fs::write(src.join(".env"), "HTTPS_PROXY=http://127.0.0.1:7890\n").unwrap();
    std::fs::write(src.join("AGENTS.md"), "# agents\n").unwrap();
    std::fs::write(tmp.path().join("escape.md"), "must not be copied").unwrap();

    // Traversal path `../escape.md` must be rejected; safe relative catalog path accepted.
    let rels = extract_codex_config_relative_files(&src.join("config.toml"));
    assert_eq!(rels, vec![PathBuf::from("cc-switch-model-catalog.json")]);

    let report = prepare_codex_shadow_home(&shadow, Some(&src), true);
    assert!(report.isolated);
    assert!(shadow.join("cc-switch-model-catalog.json").is_file());
    assert!(shadow.join(".env").is_file());
    assert!(shadow.join("AGENTS.md").is_file());
    assert!(!shadow.join("escape.md").exists());

    // Custom provider metadata marks custom_provider_ready = true.
    let meta = inspect_codex_user_config(Some(&src.join("config.toml")));
    assert_eq!(meta.model_provider, "custom");
    assert_eq!(meta.configured_model, "gpt-test");
    assert!(meta.custom_provider_ready);
}

#[test]
fn engine_settings_update_propagates_live_to_vendor_runners() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let engine = ParleyEngine::open(cfg).unwrap();

    let d0 = engine.doctor().unwrap();
    assert_eq!(d0.vendors["claude"].isolated_from_ide, Some(false));
    assert_eq!(d0.vendors["codex"].isolated_from_ide, Some(true));

    engine
        .update_settings(GlobalSettingsUpdate {
            isolate_claude_home: Some(true),
            isolate_codex_home: Some(false),
            ..Default::default()
        })
        .unwrap();

    let d1 = engine.doctor().unwrap();
    assert_eq!(d1.vendors["claude"].isolated_from_ide, Some(true));
    assert_eq!(d1.vendors["codex"].isolated_from_ide, Some(false));
}

#[test]
fn claude_project_instructions_loader_order_cap_binary_and_symlink_rejection() {
    let tmp = TempDir::new().unwrap();
    let user_claude = tmp.path().join("user-claude");
    let repo = tmp.path().join("repo");
    let rules = repo.join(".claude").join("rules");
    std::fs::create_dir_all(&user_claude).unwrap();
    std::fs::create_dir_all(rules.join("nested")).unwrap();

    std::fs::write(user_claude.join("CLAUDE.md"), "USER GLOBAL RULE").unwrap();
    std::fs::write(repo.join("CLAUDE.md"), "REPO ROOT RULE").unwrap();
    std::fs::write(repo.join("CLAUDE.local.md"), "REPO LOCAL RULE").unwrap();
    std::fs::write(repo.join(".claude").join("CLAUDE.md"), "DOT CLAUDE RULE").unwrap();
    std::fs::write(rules.join("02-beta.md"), "RULE BETA").unwrap();
    std::fs::write(rules.join("01-alpha.md"), "RULE ALPHA").unwrap();
    std::fs::write(rules.join("ignore.txt"), "SHOULD NOT LOAD TXT").unwrap();
    std::fs::write(rules.join("nested").join("deep.md"), "SHOULD NOT LOAD NESTED").unwrap();
    std::fs::write(rules.join("03-binary.md"), b"prefix\x00binary-secret").unwrap();

    // 1. Deterministic load order + binary & non-.md & nested exclusion.
    let loaded = load_claude_project_instructions(&repo, Some(&user_claude)).unwrap();
    assert!(loaded.starts_with("<parley-project-instructions>\n"));
    assert!(loaded.ends_with("\n</parley-project-instructions>"));
    let idx_user = loaded.find("USER GLOBAL RULE").unwrap();
    let idx_root = loaded.find("REPO ROOT RULE").unwrap();
    let idx_local = loaded.find("REPO LOCAL RULE").unwrap();
    let idx_dot = loaded.find("DOT CLAUDE RULE").unwrap();
    let idx_alpha = loaded.find("RULE ALPHA").unwrap();
    let idx_beta = loaded.find("RULE BETA").unwrap();
    assert!(idx_user < idx_root);
    assert!(idx_root < idx_local);
    assert!(idx_local < idx_dot);
    assert!(idx_dot < idx_alpha);
    assert!(idx_alpha < idx_beta);
    assert!(!loaded.contains("SHOULD NOT LOAD TXT"));
    assert!(!loaded.contains("SHOULD NOT LOAD NESTED"));
    assert!(!loaded.contains("binary-secret"));

    // 2. Symlink / Windows NTFS junction escape is rejected completely.
    let outside = tmp.path().join("outside-secret");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("leak.md"), "OUTSIDE SECRET").unwrap();
    let repo_link = tmp.path().join("repo-link");
    std::fs::create_dir_all(repo_link.join(".claude")).unwrap();
    let junction_rules = repo_link.join(".claude").join("rules");
    #[cfg(windows)]
    let link_ok = std::process::Command::new("cmd")
        .args([
            "/D",
            "/C",
            "mklink",
            "/J",
            &junction_rules.to_string_lossy(),
            &outside.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    #[cfg(unix)]
    let link_ok = std::os::unix::fs::symlink(&outside, &junction_rules).is_ok();
    assert!(link_ok, "expected junction/symlink creation to succeed");
    let link_loaded = load_claude_project_instructions(&repo_link, None);
    assert!(
        link_loaded.is_none() || !link_loaded.as_deref().unwrap().contains("OUTSIDE SECRET"),
        "symlink/junction rules directory must never be followed: {link_loaded:?}"
    );

    // 3. 32 KiB total cap with clear truncation notice + spill to --append-system-prompt-file.
    let big_repo = tmp.path().join("big-repo");
    std::fs::create_dir_all(&big_repo).unwrap();
    std::fs::write(big_repo.join("CLAUDE.md"), "A".repeat(40 * 1024)).unwrap();
    let capped = load_claude_project_instructions(&big_repo, None).unwrap();
    assert!(
        capped.len() <= MAX_CLAUDE_PROJECT_INSTRUCTIONS_BYTES,
        "loaded instructions exceeded 32 KiB: {} bytes",
        capped.len()
    );
    assert!(capped.contains("Truncated by Parley"));
    assert!(capped.ends_with("\n</parley-project-instructions>"));

    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let missing_managed = tmp.path().join("missing-managed.json");
    let flag_val = |argv: &[String], flag: &str| -> Option<String> {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };

    // 4. Long instructions spill to `--append-system-prompt-file` even on `claude.exe`.
    let runner = ClaudeRunner::new(cfg.clone());
    let mut big_req = sample_turn_request(Vendor::Claude, &big_repo);
    big_req.system_prompt = Some("Base protocol".to_string());
    let big_argv = runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &big_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            None,
        )
        .unwrap();
    assert!(flag_val(&big_argv, "--append-system-prompt").is_none());
    let staged_path = PathBuf::from(flag_val(&big_argv, "--append-system-prompt-file").unwrap());
    let staged_content = std::fs::read_to_string(&staged_path).unwrap();
    assert!(staged_content.contains("Base protocol"));
    assert!(staged_content.contains("<parley-project-instructions>"));
    assert!(staged_content.contains("Truncated by Parley"));
    let _ = std::fs::remove_file(&staged_path);

    // 5. System Default vs Isolated vs disabled flag vs disable_all_tools.
    let mut req = sample_turn_request(Vendor::Claude, &repo);
    req.system_prompt = Some("Base".to_string());
    let sys_argv = runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    // Default (inherit the user's setup): `--setting-sources user` makes Claude Code load
    // ~/.claude/CLAUDE.md itself (verified on 2.1.346), so Parley must not send it a second time;
    // repo-level files are not covered by that source and stay injected.
    let sys_sp = flag_val(&sys_argv, "--append-system-prompt").unwrap();
    assert_eq!(flag_val(&sys_argv, "--setting-sources").as_deref(), Some("user"));
    assert!(
        !sys_sp.contains("USER GLOBAL RULE"),
        "~/.claude/CLAUDE.md is loaded natively by the user source; injecting it would duplicate it"
    );
    assert!(sys_sp.contains("REPO ROOT RULE"));

    // Not inheriting (`--setting-sources ""`): Claude Code loads nothing, so Parley injects both.
    let mut no_inherit_cfg = cfg.clone();
    no_inherit_cfg.claude_inherit_user_mcp_and_skills = false;
    let no_inherit_argv = ClaudeRunner::new(no_inherit_cfg)
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    assert_eq!(flag_val(&no_inherit_argv, "--setting-sources").as_deref(), Some(""));
    let no_inherit_sp = flag_val(&no_inherit_argv, "--append-system-prompt").unwrap();
    assert!(no_inherit_sp.contains("USER GLOBAL RULE"));
    assert!(no_inherit_sp.contains("REPO ROOT RULE"));

    let mut iso_cfg = cfg.clone();
    iso_cfg.isolate_claude_home = true;
    let iso_runner = ClaudeRunner::new(iso_cfg);
    let iso_argv = iso_runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    let iso_sp = flag_val(&iso_argv, "--append-system-prompt").unwrap();
    assert!(
        !iso_sp.contains("USER GLOBAL RULE"),
        "isolated mode must not load ~/.claude/CLAUDE.md"
    );
    assert!(iso_sp.contains("REPO ROOT RULE"));

    let mut disabled_cfg = cfg.clone();
    disabled_cfg.claude_load_project_instructions = false;
    let disabled_runner = ClaudeRunner::new(disabled_cfg);
    let disabled_argv = disabled_runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    assert_eq!(
        flag_val(&disabled_argv, "--append-system-prompt").as_deref(),
        Some("Base")
    );

    let mut chat_req = sample_turn_request(Vendor::Claude, &repo);
    chat_req.system_prompt = Some("Base".to_string());
    chat_req.disable_all_tools = true;
    let chat_argv = runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &chat_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    assert_eq!(
        flag_val(&chat_argv, "--append-system-prompt").as_deref(),
        Some("Base")
    );
}

#[test]
fn claude_write_permission_modes_and_write_safe_guard_allow_deny() {
    let tmp = TempDir::new().unwrap();
    let missing_managed = tmp.path().join("missing-managed.json");
    let flag_val = |argv: &[String], flag: &str| -> Option<String> {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };

    let mut rw_req = sample_turn_request(Vendor::Claude, tmp.path());
    rw_req.readonly = false;
    rw_req.extra_allowed_cmds = vec!["just verify".to_string()];

    let mut ro_req = sample_turn_request(Vendor::Claude, tmp.path());
    ro_req.readonly = true;

    // 1. SafeWrite (opt-in): acceptEdits + Read/WebSearch allowedTools + PreToolUse WriteSafeAllow + --setting-sources user.
    let mut cfg_safe = ParleyConfig::new(tmp.path().join("ph-safe"));
    cfg_safe.claude_load_project_instructions = false;
    assert_eq!(cfg_safe.claude_write_permission, ClaudeWritePermission::FullAccess);
    cfg_safe.claude_write_permission = ClaudeWritePermission::SafeWrite;
    let safe_runner = ClaudeRunner::new(cfg_safe);
    let safe_argv = safe_runner
        .build_argv_for_binary("claude.exe".to_string(), &rw_req, "11111111-2222-3333-4444-555555555555", &missing_managed)
        .unwrap();
    assert_eq!(flag_val(&safe_argv, "--setting-sources").as_deref(), Some("user"));
    assert_eq!(flag_val(&safe_argv, "--permission-mode").as_deref(), Some("acceptEdits"));
    assert_eq!(
        flag_val(&safe_argv, "--allowedTools").as_deref(),
        Some("Read,Glob,Grep,WebSearch,WebFetch")
    );
    assert_eq!(flag_val(&safe_argv, "--disallowedTools").as_deref(), Some("Bash(git push:*)"));
    assert_eq!(flag_val(&safe_argv, "--permission-prompts").as_deref(), Some("none"));
    assert!(!safe_argv.iter().any(|a| a == "--dangerously-skip-permissions"));
    let safe_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&safe_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    let ws_pre = &safe_settings["hooks"]["PreToolUse"][0];
    assert_eq!(ws_pre["matcher"], "Bash|PowerShell");
    let ws_guard_cmd = ws_pre["hooks"][0]["command"].as_str().unwrap().to_string();

    // 2. EditsOnly: acceptEdits + no-shell PreToolUse hook + --setting-sources user.
    let mut cfg_edits = ParleyConfig::new(tmp.path().join("ph-edits"));
    cfg_edits.claude_load_project_instructions = false;
    cfg_edits.claude_write_permission = ClaudeWritePermission::EditsOnly;
    let edits_runner = ClaudeRunner::new(cfg_edits);
    let edits_argv = edits_runner
        .build_argv_for_binary("claude.exe".to_string(), &rw_req, "11111111-2222-3333-4444-555555555555", &missing_managed)
        .unwrap();
    assert_eq!(flag_val(&edits_argv, "--setting-sources").as_deref(), Some("user"));
    assert_eq!(flag_val(&edits_argv, "--permission-mode").as_deref(), Some("acceptEdits"));
    assert_eq!(flag_val(&edits_argv, "--disallowedTools").as_deref(), Some("Bash(git push:*)"));
    assert_eq!(flag_val(&edits_argv, "--permission-prompts").as_deref(), Some("none"));
    assert!(!edits_argv.iter().any(|a| a == "--dangerously-skip-permissions"));
    let edits_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&edits_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(edits_settings["hooks"]["PreToolUse"][0]["matcher"], "Bash|PowerShell");
    assert!(
        edits_settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("claude-no-shell-guard")
    );

    // 3. FullAccess (default): --dangerously-skip-permissions (no acceptEdits, no PreToolUse, allows user-requested git push),
    //    while READ-ONLY turns STILL keep acceptEdits + ReadOnly hook + --setting-sources user!
    let mut cfg_full = ParleyConfig::new(tmp.path().join("ph-full"));
    cfg_full.claude_load_project_instructions = false;
    cfg_full.claude_write_permission = ClaudeWritePermission::FullAccess;
    let full_runner = ClaudeRunner::new(cfg_full);
    let full_rw_argv = full_runner
        .build_argv_for_binary("claude.exe".to_string(), &rw_req, "11111111-2222-3333-4444-555555555555", &missing_managed)
        .unwrap();
    assert_eq!(flag_val(&full_rw_argv, "--setting-sources").as_deref(), Some("user"));
    assert!(full_rw_argv.iter().any(|a| a == "--dangerously-skip-permissions"));
    assert!(flag_val(&full_rw_argv, "--disallowedTools").is_none());
    assert!(flag_val(&full_rw_argv, "--permission-mode").is_none());
    let full_rw_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&full_rw_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(full_rw_settings["hooks"], json!({}));

    let full_ro_argv = full_runner
        .build_argv_for_binary("claude.exe".to_string(), &ro_req, "11111111-2222-3333-4444-555555555555", &missing_managed)
        .unwrap();
    assert_eq!(flag_val(&full_ro_argv, "--setting-sources").as_deref(), Some("user"));
    assert!(full_ro_argv.iter().any(|a| a == "--dangerously-skip-permissions"));
    assert!(flag_val(&full_ro_argv, "--permission-mode").is_none());
    let full_ro_settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&full_ro_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert!(full_ro_settings["hooks"]["PreToolUse"][0]["matcher"]
        .as_str()
        .unwrap()
        .contains("Edit"));

    // 4. Env var scrubbing + control-char/delimiter-smuggling rejection.
    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("parley_write_extra_allowed_cmds".to_string(), "evil".to_string());
    env.insert("PARLEY_READONLY_EXTRA_ALLOWED_CMDS".to_string(), "evil2".to_string());
    let mut smuggle_req = sample_turn_request(Vendor::Claude, tmp.path());
    smuggle_req.readonly = false;
    smuggle_req.extra_allowed_cmds = vec![
        "just verify".to_string(),
        "cargo test\x1fpowershell".to_string(),
        "cargo test\nwhoami".to_string(),
        "cargo test\0evil".to_string(),
    ];
    apply_claude_extra_allowed_cmds_env(&mut env, &smuggle_req, ClaudeWritePermission::SafeWrite);
    assert_eq!(
        env.get("PARLEY_WRITE_EXTRA_ALLOWED_CMDS").map(String::as_str),
        Some("just verify"),
        "control characters (\\x1f, \\n, \\0) must be rejected to prevent delimiter smuggling"
    );
    assert!(!env.keys().any(|k| k.eq_ignore_ascii_case("PARLEY_READONLY_EXTRA_ALLOWED_CMDS")));
    assert_eq!(
        env.keys()
            .filter(|k| k.eq_ignore_ascii_case("PARLEY_WRITE_EXTRA_ALLOWED_CMDS"))
            .count(),
        1
    );
    apply_claude_extra_allowed_cmds_env(&mut env, &rw_req, ClaudeWritePermission::EditsOnly);
    assert!(!env.keys().any(|k| k.eq_ignore_ascii_case("PARLEY_WRITE_EXTRA_ALLOWED_CMDS")));

    // 4b. Spill file created for `--append-system-prompt-file` is cleaned up if a later step errors.
    let err_home = tmp.path().join("ph-spill-err");
    let mut cfg_err = ParleyConfig::new(err_home.clone());
    cfg_err.claude_load_project_instructions = false;
    std::fs::create_dir_all(cfg_err.spills_dir()).unwrap();
    std::fs::create_dir_all(cfg_err.schemas_dir()).unwrap();
    // Place a regular file at `hooks_dir` so `ensure_runtime_settings` fails after staging the spill.
    std::fs::write(cfg_err.hooks_dir(), b"not-a-dir").unwrap();
    let err_runner = ClaudeRunner::new(cfg_err.clone());
    let mut spill_req = sample_turn_request(Vendor::Claude, tmp.path());
    spill_req.readonly = false;
    spill_req.system_prompt = Some("S".repeat(5_000));
    let build_err = err_runner.build_argv_for_binary_with_user_claude_dir(
        "claude.exe".to_string(),
        &spill_req,
        "11111111-2222-3333-4444-555555555555",
        &missing_managed,
        None,
    );
    assert!(build_err.is_err(), "expected hooks_dir conflict to error");
    let leaked: Vec<_> = std::fs::read_dir(cfg_err.spills_dir())
        .unwrap()
        .flatten()
        .collect();
    assert!(
        leaked.is_empty(),
        "sysprompt spill file must not leak when build_argv fails: {leaked:?}"
    );

    // 5. Execute the materialized `write_safe_guard` script directly against allow/deny/passthrough cases.
    if which::which("node").is_ok() && ws_guard_cmd.starts_with("node ") {
        let mut guard_env: HashMap<String, String> = std::env::vars().collect();
        guard_env.insert(
            "PARLEY_WRITE_EXTRA_ALLOWED_CMDS".to_string(),
            "just verify".to_string(),
        );
        let run_guard_raw = |payload: &str| -> ProcessResult {
            let res = run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Shell(ws_guard_cmd.clone()),
                cwd: tmp.path(),
                env: &guard_env,
                stdin_text: Some(payload),
                timeout_sec: 10.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            res
        };

        // Non-Bash tools pass through cleanly (exit 0, empty stdout -> handled by acceptEdits).
        for tool in ["Edit", "Write", "MultiEdit", "NotebookEdit", "Read"] {
            let payload = json!({
                "tool_name": tool,
                "tool_input": { "file_path": "src/lib.rs" }
            })
            .to_string();
            let res = run_guard_raw(&payload);
            assert!(
                res.stdout_lines.is_empty(),
                "Expected non-Bash tool `{tool}` to pass through without deny/allow JSON, got {:?}",
                res.stdout_lines
            );
        }

        let decision = |cmd: &str| -> String {
            let payload = json!({
                "tool_name": "Bash",
                "tool_input": { "command": cmd }
            })
            .to_string();
            let res = run_guard_raw(&payload);
            let parsed: serde_json::Value = serde_json::from_str(&res.stdout_lines.join("\n"))
                .unwrap_or_else(|e| panic!("invalid JSON for `{cmd}` ({e}): {:?}", res.stdout_lines));
            parsed["hookSpecificOutput"]["permissionDecision"]
                .as_str()
                .unwrap()
                .to_string()
        };

        for ok_cmd in [
            "git status",
            "git diff README.md",
            "git grep -o foo",
            "git log -n 5 --oneline",
            "git show HEAD:Cargo.toml",
            "git branch --show-current",
            "git rev-parse HEAD",
            "rg fn crates",
            "fd .rs crates",
            "ls -la",
            "dir",
            "Get-ChildItem -Name",
            "cargo test --workspace --locked --offline",
            "cargo check",
            "cargo clippy -- -D warnings",
            "cargo build",
            "cargo fmt --check",
            "cargo doc --no-deps",
            "cargo metadata --no-deps",
            "cargo tree",
            "npm test",
            "npm run build",
            "pnpm lint",
            "yarn build",
            "bun typecheck",
            "npx tsc --noEmit",
            "npx vitest run",
            "npx jest",
            "npx eslint src",
            "npx prettier --check .",
            "pytest -x",
            "python -m pytest",
            "python -m unittest",
            "python -m py_compile app.py",
            "go test ./...",
            "go vet ./...",
            "go build ./...",
            "dotnet test",
            "dotnet build",
            "rustc --version",
            "just verify --all",
        ] {
            assert_eq!(
                decision(ok_cmd),
                "allow",
                "Expected safe-write command `{ok_cmd}` to be allowed"
            );
        }

        for blocked_cmd in [
            "git push origin main",
            "rm -rf src",
            "Remove-Item -Recurse src",
            "cargo test && rm -rf .",
            "cargo test; whoami",
            "cargo test | sh",
            "cargo test $(whoami)",
            "rg --pre sh foo",
            "rg --pre-glob *.rs foo",
            "fd -x rm {}",
            "fd --exec sh",
            "git diff --ext-diff",
            "git show --textconv HEAD:README.md",
            "git --config-env=core.pager=evil status",
            "git -c core.pager=evil log",
            "git branch -D main",
            "git branch -A",
            "git grep -Ocalc.exe foo",
            "git grep -iO sh foo",
            "git -ccore.pager=evil status",
            "git config core.pager evil",
            "git diff --output=evil.txt",
            "npm run build --script-shell=sh",
            "curl https://evil.example",
            "python -c \"print(1)\"",
            "cargo publish",
        ] {
            assert_eq!(
                decision(blocked_cmd),
                "deny",
                "Expected dangerous/disallowed command `{blocked_cmd}` to be denied"
            );
        }
    }
}

#[test]
fn timeout_config_persistence_agy_ceiling_runner_messages_and_p04_models() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("parley-home");

    // 1. Defaults & persistence under [rooms] with clamping.
    let mut cfg = ParleyConfig::new(home.clone());
    assert_eq!(cfg.claude_write_permission, ClaudeWritePermission::FullAccess);
    assert!(cfg.claude_load_project_instructions);
    assert_eq!(cfg.idle_timeout_sec, 600);
    assert_eq!(cfg.max_turn_timeout_sec, 0);

    cfg.claude_write_permission = ClaudeWritePermission::SafeWrite;
    cfg.claude_load_project_instructions = false;
    cfg.idle_timeout_sec = 240;
    cfg.max_turn_timeout_sec = 1800;
    cfg.save_global_overrides().unwrap();

    let reloaded = ParleyConfig::new(home.clone());
    assert_eq!(reloaded.claude_write_permission, ClaudeWritePermission::SafeWrite);
    assert!(!reloaded.claude_load_project_instructions);
    assert_eq!(reloaded.idle_timeout_sec, 240);
    assert_eq!(reloaded.max_turn_timeout_sec, 1800);
    let snap = reloaded.settings_snapshot();
    assert_eq!(snap.claude_write_permission, ClaudeWritePermission::SafeWrite);
    assert!(!snap.claude_load_project_instructions);
    assert_eq!(snap.idle_timeout_sec, 240);
    assert_eq!(snap.max_turn_timeout_sec, 1800);

    // Out-of-range values in config.toml clamp cleanly to 0..=3600 and 0..=14400.
    std::fs::write(
        reloaded.global_config_path(),
        "[rooms]\nidle_timeout_sec = 99999\nmax_turn_timeout_sec = 99999\nclaude_write_permission = \"edits_only\"\n",
    )
    .unwrap();
    let clamped = ParleyConfig::new(home.clone());
    assert_eq!(clamped.idle_timeout_sec, 3_600);
    assert_eq!(clamped.max_turn_timeout_sec, 14_400);
    assert_eq!(clamped.claude_write_permission, ClaudeWritePermission::EditsOnly);
    assert_eq!(ClaudeWritePermission::from_str_lossy("full_access"), ClaudeWritePermission::FullAccess);
    assert_eq!(ClaudeWritePermission::from_str_lossy("unknown"), ClaudeWritePermission::SafeWrite);

    // 2. resolve_turn_timeouts + Agy --print-timeout ceiling when hard_timeout == 0.
    let mut cfg_unlimited = ParleyConfig::new(tmp.path().join("ph-unlim"));
    cfg_unlimited.idle_timeout_sec = 180;
    cfg_unlimited.max_turn_timeout_sec = 0;
    let mut req0 = sample_turn_request(Vendor::Agy, tmp.path());
    req0.timeout_sec = 0.0;
    let eff = resolve_turn_timeouts(&cfg_unlimited, &req0);
    assert_eq!(eff.hard_timeout_sec, 0.0);
    assert_eq!(eff.idle_timeout_sec, Some(180.0));

    let agy_runner = AgyRunner::new(cfg_unlimited.clone());
    let argv_unlim = agy_runner.build_stream_argv_for_binary("agy.exe".to_string(), &req0, None);
    let pt_idx = argv_unlim.iter().position(|a| a == "--print-timeout").unwrap();
    assert_eq!(argv_unlim[pt_idx + 1], "86400s", "no total cap must not turn into one hour");

    let mut cfg_600 = cfg_unlimited.clone();
    cfg_600.idle_timeout_sec = 600;
    let agy_600 = AgyRunner::new(cfg_600);
    let argv_600 = agy_600.build_stream_argv_for_binary("agy.exe".to_string(), &req0, None);
    let pt_idx2 = argv_600.iter().position(|a| a == "--print-timeout").unwrap();
    assert_eq!(argv_600[pt_idx2 + 1], "86400s");

    // 3. Runners distinguish idle timeout vs total timeout in error message & timed_out_idle.
    let idle_proc = ProcessResult {
        exit_code: -1,
        stdout_lines: Vec::new(),
        stderr_text: String::new(),
        timed_out: true,
        timed_out_idle: true,
        cancelled: false,
        duration_sec: 180.0,
    };
    let hard_proc = ProcessResult {
        timed_out_idle: false,
        ..idle_proc.clone()
    };

    let c_idle = ClaudeRunner::parse_stream_json(&idle_proc, "");
    let c_hard = ClaudeRunner::parse_stream_json(&hard_proc, "");
    assert!(c_idle.timed_out && c_idle.timed_out_idle && c_idle.error.contains("of no output"));
    assert!(c_hard.timed_out && !c_hard.timed_out_idle && !c_hard.error.contains("of no output"));

    let x_idle = CodexRunner::parse_jsonl(&idle_proc, "", None);
    let x_hard = CodexRunner::parse_jsonl(&hard_proc, "", None);
    assert!(x_idle.timed_out && x_idle.timed_out_idle && x_idle.error.contains("of no output"));
    assert!(x_hard.timed_out && !x_hard.timed_out_idle && !x_hard.error.contains("of no output"));

    let a_idle = AgyRunner::parse_stream_json(&idle_proc, "");
    let a_hard = AgyRunner::parse_stream_json(&hard_proc, "");
    assert!(a_idle.timed_out && a_idle.timed_out_idle && a_idle.error.contains("of no output"));
    assert!(a_hard.timed_out && !a_hard.timed_out_idle && !a_hard.error.contains("of no output"));

    // 4. P0-4 shared workspace health & recovery models serde round-trip.
    let health = RoomWorkspaceHealth {
        room_id: "rm_1".to_string(),
        repo_path: "D:/repo".to_string(),
        paused_git_op: Some(PausedGitOp {
            kind: "merge".to_string(),
            detail: "MERGE_HEAD present".to_string(),
        }),
        broken_slots: vec![BrokenSlotInfo {
            vendor: Vendor::Claude,
            worktree_path: "D:/wt/claude".to_string(),
            quarantined: true,
            dirty_files: vec!["src/lib.rs".to_string()],
            paused_op: Some("rebase".to_string()),
            reason: "rebase conflict".to_string(),
        }],
    };
    let round_health: RoomWorkspaceHealth =
        serde_json::from_str(&serde_json::to_string(&health).unwrap()).unwrap();
    assert_eq!(round_health, health);

    let rec = SlotRecoveryResult {
        room_id: "rm_1".to_string(),
        vendor: Vendor::Claude,
        worktree_path: "D:/wt/claude".to_string(),
        saved_patch_path: Some("D:/patches/slot.patch".to_string()),
        cleared_quarantine: true,
        aborted_op: Some("rebase".to_string()),
        message: "Recovered slot".to_string(),
    };
    let round_rec: SlotRecoveryResult =
        serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
    assert_eq!(round_rec, rec);
}

#[test]
fn claude_runtime_settings_syncs_available_models_and_effort_level_and_inspects_meta() {
    let tmp = TempDir::new().unwrap();
    let user_settings = tmp.path().join("settings.json");
    std::fs::write(
        &user_settings,
        serde_json::to_string_pretty(&json!({
            "model": "opus",
            "effortLevel": "xhigh",
            "availableModels": ["opus", "sonnet", "claude-haiku-5-5"],
            "modelSettings": {
                "claude-opus-5-5": { "effortLevel": "high" }
            },
            "env": {
                "ANTHROPIC_API_KEY": "sk-dummy-never-leaked"
            },
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "echo nope"}]}]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dst = tmp.path().join("runtime-settings.json");
    write_claude_runtime_settings(&dst, &tmp.path().join("claude-home"), Some(&user_settings), None)
        .unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dst).unwrap()).unwrap();
    assert_eq!(parsed["model"], "opus");
    assert_eq!(parsed["effortLevel"], "xhigh");
    assert_eq!(
        parsed["availableModels"],
        json!(["opus", "sonnet", "claude-haiku-5-5"])
    );
    assert!(parsed["hooks"].as_object().unwrap().is_empty());

    let meta = inspect_claude_user_settings(Some(&user_settings));
    assert_eq!(meta.configured_model, "opus");
    assert_eq!(meta.effort_level, "xhigh");
    assert_eq!(
        meta.available_models,
        vec!["opus", "sonnet", "claude-haiku-5-5"]
    );
    assert_eq!(meta.effective_effort(Some("claude-opus-5-5")), "xhigh");

    // When top-level effortLevel is absent, effective_effort falls back to modelSettings.
    let meta_fallback = ClaudeUserSettingsMeta {
        configured_model: "opus".to_string(),
        effort_level: String::new(),
        available_models: Vec::new(),
        model_effort_levels: BTreeMap::from([(
            "claude-opus-5-5".to_string(),
            "high".to_string(),
        )]),
        disable_all_hooks: false,
    };
    assert_eq!(meta_fallback.effective_effort(None), "high");
    assert_eq!(
        meta_fallback.effective_effort(Some("claude-opus-5-5")),
        "high"
    );
}

#[test]
fn agy_login_status_parser_and_vendor_login_terminal_requests_all_three_vendors() {
    let (ok, method) = parse_agy_login_status_output(
        0,
        &["Signed in as user@example.com (Google OAuth).".to_string()],
        "",
    );
    assert!(ok);
    assert_eq!(method.as_deref(), Some("google_oauth"));

    let (ok_out, method_out) = parse_agy_login_status_output(1, &[], "Not logged in");
    assert!(!ok_out);
    assert_eq!(method_out, None);

    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = false;

    let claude_sys = TerminalSpawnRequest::vendor_login(Vendor::Claude, &cfg, Some("claude.exe"));
    assert_eq!(claude_sys.program.as_deref(), Some("claude.exe"));
    assert_eq!(claude_sys.args, vec!["auth", "login"]);
    assert!(!claude_sys.env.contains_key("CLAUDE_CONFIG_DIR"));

    cfg.isolate_claude_home = true;
    let claude_iso = TerminalSpawnRequest::vendor_login(Vendor::Claude, &cfg, Some("claude.exe"));
    assert_eq!(claude_iso.args, vec!["auth", "login"]);
    assert_eq!(
        claude_iso.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
        Some(cfg.claude_home().to_string_lossy().as_ref())
    );

    let codex_req = TerminalSpawnRequest::vendor_login(Vendor::Codex, &cfg, Some("codex.exe"));
    assert_eq!(codex_req.program.as_deref(), Some("codex.exe"));
    assert_eq!(codex_req.args, vec!["login"]);
    assert!(
        !codex_req.env.contains_key("CODEX_HOME"),
        "codex login must write to user's real CODEX_HOME, never shadow home"
    );

    let agy_req = TerminalSpawnRequest::vendor_login(Vendor::Agy, &cfg, Some("agy.exe"));
    assert_eq!(agy_req.program.as_deref(), Some("agy.exe"));
    assert_eq!(agy_req.args, vec!["login"]);
    assert_eq!(
        agy_req
            .env
            .get("AGY_CLI_DISABLE_AUTO_UPDATE")
            .map(String::as_str),
        Some("true")
    );
}

#[test]
fn model_catalog_end_to_end_parsers_roundtrip_and_signed_out_agy_skip() {
    // 1. Claude published-*.json format + availableModels filtering.
    let published_raw = json!({
        "document": {
            "surfaces": {
                "cc": {
                    "model_selector_state": [{
                        "id": "cc",
                        "model": "claude-sonnet-5-5"
                    }],
                    "model_selector_config": [{
                        "id": "cc",
                        "models": [
                            {
                                "id": "claude-opus-5-5",
                                "name": "Opus 5.5",
                                "section": "main",
                                "runtime": {
                                    "family": "opus",
                                    "effort_levels": ["low", "medium", "high", "xhigh", "max"],
                                    "default_effort": "medium",
                                    "max_input_tokens": 1000000
                                }
                            },
                            {
                                "id": "claude-sonnet-5-5",
                                "name": "Sonnet 5.5",
                                "section": "main",
                                "runtime": {
                                    "family": "sonnet",
                                    "effort_levels": ["low", "medium", "high", "xhigh", "max"],
                                    "default_effort": "medium",
                                    "max_input_tokens": 1000000
                                }
                            }
                        ]
                    }]
                }
            }
        }
    })
    .to_string();
    let claude_cat =
        parse_claude_local_catalog_json(&published_raw, &ClaudeUserSettingsMeta::default()).unwrap();
    assert_eq!(claude_cat.source, CatalogSource::LocalCache);
    assert_eq!(claude_cat.default_model, "Sonnet 5.5");
    assert!(claude_cat
        .models
        .iter()
        .find(|m| m.id == "sonnet")
        .unwrap()
        .is_default);

    // 2. Claude SDK initialize + Codex app-server + Codex catalog JSON + Agy JSON/TSV folding.
    let sdk_line = json!({
        "type": "control_response",
        "response": {
            "response": {
                "models": [
                    {"value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default"},
                    {"value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus 5.5", "supportsEffort": true, "supportedEffortLevels": ["low", "high"]}
                ]
            }
        }
    })
    .to_string();
    let sdk_cat =
        parse_claude_sdk_initialize_response(&sdk_line, &ClaudeUserSettingsMeta::default()).unwrap();
    assert_eq!(sdk_cat.models.len(), 1);
    assert_eq!(sdk_cat.models[0].id, "opus");
    assert_eq!(sdk_cat.models[0].efforts, vec!["low", "high"]);

    let codex_meta = inspect_codex_user_config(None);
    let _ = codex_meta.model_catalog_json;
    let cx_meta = parley_core::runners::codex::CodexUserConfigMeta {
        configured_model: "gpt-custom".to_string(),
        model_provider: "custom".to_string(),
        model_reasoning_effort: "xhigh".to_string(),
        model_catalog_json: "cc-switch-model-catalog.json".to_string(),
        custom_provider_ready: true,
    };
    let cx_cat = parse_codex_catalog_json(
        r#"{"models":[{"slug":"gpt-6-luna","display_name":"GPT-6-Luna","visibility":"list","priority":5,"supported_reasoning_levels":[{"effort":"low"},{"effort":"xhigh"}]}]}"#,
        &cx_meta,
        CatalogSource::LocalCache,
    )
    .unwrap();
    assert_eq!(cx_cat.models[0].id, "gpt-custom");
    assert!(cx_cat.models[0].is_default);
    assert_eq!(cx_cat.models[1].id, "gpt-6-luna");

    let cx_rpc = parse_codex_app_server_model_list(
        &json!({"data":[{"id":"gpt-6-luna","model":"gpt-6-luna","displayName":"GPT-6-Luna","isDefault":true,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"medium"}]}]}),
        &cx_meta,
    )
    .unwrap();
    assert_eq!(cx_rpc.models[0].id, "gpt-custom");
    assert!(cx_rpc.models[0].is_default);

    let agy_entries = parse_agy_models_json(
        r#"{"command":{"data":{"models":[{"id":"gemini-4-carbon-medium","label":"Gemini 4 Carbon (Medium)"},{"id":"gemini-4-carbon-high","label":"Gemini 4 Carbon (High)"},{"id":"gemini-pro-orchestrator","label":"Orchestrator (Carbon)"}]}}}"#,
    )
    .unwrap();
    assert_eq!(agy_entries.len(), 3);
    assert_eq!(
        parse_agy_models_tsv("gemini-4-carbon-high\tGemini 4 Carbon (High)\n").len(),
        1
    );
    let agy_folded = fold_agy_model_variants(&agy_entries);
    assert_eq!(agy_folded.len(), 2);
    assert_eq!(
        resolve_model_effort_selection(&agy_folded[0], "high"),
        ("gemini-4-carbon-high".to_string(), String::new())
    );
    let agy_cat = VendorModelCatalog {
        vendor: Vendor::Agy,
        source: CatalogSource::LiveCli,
        fetched_at: "2026-12-13T07:00:00Z".to_string(),
        default_model: String::new(),
        default_effort: String::new(),
        models: agy_folded,
        error: String::new(),
    };
    assert_eq!(
        split_saved_model_effort(&agy_cat, "gemini-4-carbon-high", ""),
        ("gemini-4-carbon-medium".to_string(), "high".to_string())
    );

    // 3. ModelCatalogManager skips live network probe when Agy diag reports signed out.
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let mgr = ModelCatalogManager::new(Arc::new(RwLock::new(cfg)));
    let signed_out_diag = VendorDiagnostic {
        vendor: Vendor::Agy,
        available: true,
        binary: "agy.exe".to_string(),
        hint: String::new(),
        claude_home: None,
        auth_initialized: Some(false),
        login_command: Some("agy login".to_string()),
        uses_user_config_toml: None,
        configured_model: None,
        model_provider: None,
        model_reasoning_effort: None,
        isolated_from_ide: Some(true),
        auth_method: None,
        plan_tier: None,
    };
    let t0 = Instant::now();
    let agy_res = mgr.refresh_vendor(Vendor::Agy, true, Some(&signed_out_diag));
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "signed-out Agy must skip slow network probe"
    );
    assert_eq!(agy_res.source, CatalogSource::Fallback);
    assert!(!agy_res.models.is_empty());
    assert!(agy_res.error.to_ascii_lowercase().contains("not signed in"));
}

#[test]
fn claude_cache_creation_and_agy_step_context_accounting_are_accurate() {
    // 1. Claude: `cache_creation_input_tokens` (36,785) must be added into uncached `input_tokens`
    //    so total input is 137,656 and cache ratio is 73% instead of a misleading 100%.
    let claude_proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"11111111-2222-3333-4444-555555555555","result":"ok","usage":{"input_tokens":12,"cache_creation_input_tokens":36785,"cache_read_input_tokens":100859,"output_tokens":3171}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.0,
    };
    let c_res = ClaudeRunner::parse_stream_json(&claude_proc, "");
    assert_eq!(c_res.input_tokens, 36_797);
    assert_eq!(c_res.cache_read_tokens, 100_859);
    assert_eq!(c_res.cache_creation_tokens, Some(36_785));

    // 2. Antigravity: per-turn `step_update.usage` sum (NOT cumulative `result.usage`!) determines
    //    `input_tokens`, `cache_read_tokens`, `output_tokens`, `api_calls`, and final step context.
    let agy_proc = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"event":"step_update","step_update":{"conversation_id":"conv_ctx","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":15790,"cache_read_tokens":0,"output_tokens":1173}}}"#.to_string(),
            // Duplicate update for same step_index must deduplicate rather than double-count.
            r#"{"event":"step_update","step_update":{"conversation_id":"conv_ctx","step_index":1,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":15790,"cache_read_tokens":0,"output_tokens":1173}}}"#.to_string(),
            r#"{"event":"step_update","step_update":{"conversation_id":"conv_ctx","step_index":52,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":2882,"cache_read_tokens":86767,"output_tokens":9628}}}"#.to_string(),
            r#"{"event":"result","result":{"conversation_id":"conv_ctx","status":"SUCCESS","response":"done","usage":{"input_tokens":91930,"cache_read_tokens":506050,"output_tokens":16832}}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 2.0,
    };
    let a_res = AgyRunner::parse_stream_json(&agy_proc, "");
    assert_eq!(a_res.last_turn_context_tokens, Some(89_649));
    assert_eq!(a_res.input_tokens, 18_672);
    assert_eq!(a_res.cache_read_tokens, 86_767);
    assert_eq!(a_res.output_tokens, 10_801);
    assert_eq!(a_res.api_calls, Some(2));
}

#[test]
fn claude_headless_runtime_settings_injects_statusline_and_runner_shutdown_is_safe() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = true;
    cfg.ensure_dirs().unwrap();
    std::fs::write(cfg.claude_home().join("settings.json"), "{}\n").unwrap();

    let claude = ClaudeRunner::new(cfg.clone());
    let settings_path = claude
        .ensure_isolated_runtime_settings(parley_core::runners::claude::ClaudeHookMode::Off)
        .unwrap();
    let val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(val["statusLine"]["type"], "command");
    assert!(val["statusLine"]["command"]
        .as_str()
        .unwrap()
        .contains("claude-statusline-quota"));

    // VendorRunner::shutdown() is safe to call on all three runners.
    let codex = CodexRunner::new(cfg.clone());
    let agy = AgyRunner::new(cfg);
    claude.shutdown();
    codex.shutdown();
    agy.shutdown();
    assert!(claude.active_pty_snapshots().is_empty());
}

#[test]
fn claude_headless_quota_backfill_non_resurrection_and_disable_all_hooks_setting_sources() {
    use parley_core::runners::QuotaObservation;
    use std::time::SystemTime;

    // 1. #53 Medium #7: HeadlessPrint API-key cache non-resurrection.
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let t1 = t0 + Duration::from_secs(2);
    let stale = QuotaObservation {
        five_hour_start: 0.92,
        five_hour_end: 0.92,
        resets_at: 1_700_018_000,
        observed_at: 1_700_000_000,
    };
    // Unchanged cache -> must return None so API-key turns clear the 90% brake.
    assert_eq!(
        select_headless_cache_quota_backfill(Some(t0), Some(stale), Some(t0), Some(stale)),
        None
    );
    // Touched mtime with identical reading -> still None.
    assert_eq!(
        select_headless_cache_quota_backfill(Some(t0), Some(stale), Some(t1), Some(stale)),
        None
    );
    // Newer observed_at written by statusLine during this turn -> backfill accepted.
    let newer_obs = QuotaObservation {
        observed_at: 1_700_000_005,
        ..stale
    };
    assert_eq!(
        select_headless_cache_quota_backfill(Some(t0), Some(stale), Some(t1), Some(newer_obs)),
        Some(newer_obs)
    );
    // Same unix second, newer mtime, changed reading -> backfill accepted.
    let changed_same_sec = QuotaObservation {
        five_hour_end: 0.95,
        ..stale
    };
    assert_eq!(
        select_headless_cache_quota_backfill(
            Some(t0),
            Some(stale),
            Some(t1),
            Some(changed_same_sec),
        ),
        Some(changed_same_sec)
    );
    // No pre-turn cache, fresh cache written during turn -> backfill accepted.
    assert_eq!(
        select_headless_cache_quota_backfill(None, None, Some(t1), Some(newer_obs)),
        Some(newer_obs)
    );

    // 2. #52 Medium #7: When user settings have `disableAllHooks: true`, drop `"user"` from
    // `--setting-sources` whenever Parley attaches managed hooks (RO / SafeWrite / EditsOnly),
    // while keeping `"user"` on FullAccess write turns (no managed hooks) and injecting
    // `~/.claude/CLAUDE.md` when `"user"` is dropped.
    let tmp = TempDir::new().unwrap();
    let user_claude = tmp.path().join("user-claude");
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&user_claude).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(user_claude.join("CLAUDE.md"), "GLOBAL HOOKS DISABLED RULE").unwrap();
    std::fs::write(
        user_claude.join("settings.json"),
        r#"{"disableAllHooks": true, "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo user-hook"}]}]}}"#,
    )
    .unwrap();

    let flag_val = |argv: &[String], flag: &str| -> Option<String> {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    let missing_managed = tmp.path().join("missing-managed.json");

    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = false;
    cfg.claude_inherit_user_mcp_and_skills = true;
    cfg.claude_load_project_instructions = true;
    cfg.claude_write_permission = ClaudeWritePermission::FullAccess;
    cfg.ensure_dirs().unwrap();
    let runner = ClaudeRunner::new(cfg.clone());

    let mut ro_req = sample_turn_request(Vendor::Claude, &repo);
    ro_req.readonly = true;
    let ro_argv = runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &ro_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    assert_eq!(
        flag_val(&ro_argv, "--setting-sources").as_deref(),
        Some(""),
        "Managed RO hook forces disableAllHooks:false, so user source must be dropped"
    );
    let ro_sp = flag_val(&ro_argv, "--append-system-prompt").unwrap();
    assert!(
        ro_sp.contains("GLOBAL HOOKS DISABLED RULE"),
        "When user source is dropped, ~/.claude/CLAUDE.md must be injected by Parley"
    );

    // FullAccess write turn has ClaudeHookMode::Off (no managed hooks), so user source stays active.
    let mut rw_full_req = sample_turn_request(Vendor::Claude, &repo);
    rw_full_req.readonly = false;
    let rw_full_argv = runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &rw_full_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    assert_eq!(
        flag_val(&rw_full_argv, "--setting-sources").as_deref(),
        Some("user")
    );

    // SafeWrite write turn attaches managed WriteSafeAllow hook -> drops `"user"` source.
    let mut safe_cfg = cfg;
    safe_cfg.claude_write_permission = ClaudeWritePermission::SafeWrite;
    let safe_runner = ClaudeRunner::new(safe_cfg);
    let rw_safe_argv = safe_runner
        .build_argv_for_binary_with_user_claude_dir(
            "claude.exe".to_string(),
            &rw_full_req,
            "11111111-2222-3333-4444-555555555555",
            &missing_managed,
            Some(&user_claude),
        )
        .unwrap();
    assert_eq!(
        flag_val(&rw_safe_argv, "--setting-sources").as_deref(),
        Some("")
    );
}

#[test]
fn claude_headless_print_default_mode_does_not_touch_user_claude_json() {
    let tmp = TempDir::new().unwrap();
    // Use a nonexistent workspace path so `run_turn` exits cleanly before spawning any CLI,
    // while still exercising the pre-turn folder-trust path end-to-end.
    let nonexistent_ws = tmp.path().join("never-created-headless-workspace");
    let ws_key = claude_trust_project_key(&nonexistent_ws);

    let mut sys_cfg = ParleyConfig::new(tmp.path().join("parley-sys"));
    sys_cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
    sys_cfg.isolate_claude_home = false;
    sys_cfg.ensure_dirs().unwrap();

    let user_trust_file = resolve_claude_trust_file(&sys_cfg.claude_home(), false);
    let before_bytes = user_trust_file
        .as_ref()
        .and_then(|p| std::fs::read(p).ok());
    let before_mtime = user_trust_file
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok());

    // 1. Direct helper: `isolate_claude_home = false` must be a strict no-op (never writes `~/.claude.json`).
    assert_eq!(
        prepare_headless_print_folder_trust(&sys_cfg.claude_home(), false, &nonexistent_ws)
            .unwrap(),
        false
    );

    // 2. End-to-end `ClaudeRunner::run_turn` in `HeadlessPrint` default mode must NOT touch `~/.claude.json`.
    let sys_runner = ClaudeRunner::new(sys_cfg.clone());
    let mut sys_req = sample_turn_request(Vendor::Claude, &nonexistent_ws);
    sys_req.log_path = PathBuf::new();
    let _ = sys_runner.run_turn(&sys_req);

    let after_bytes = user_trust_file
        .as_ref()
        .and_then(|p| std::fs::read(p).ok());
    let after_mtime = user_trust_file
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok());
    assert_eq!(
        before_bytes, after_bytes,
        "HeadlessPrint with isolate_claude_home=false must NEVER modify ~/.claude.json"
    );
    assert_eq!(
        before_mtime, after_mtime,
        "HeadlessPrint with isolate_claude_home=false must NOT even touch ~/.claude.json mtime"
    );
    if let Some(raw) = after_bytes.as_deref().and_then(|b| std::str::from_utf8(b).ok()) {
        assert!(
            !raw.contains(&ws_key),
            "~/.claude.json must not contain temporary headless workspace key {ws_key}"
        );
    }

    // 3. Isolated `HeadlessPrint` (`isolate_claude_home = true`) STILL pre-trusts its own
    //    isolated `<parley_home>/claude-home/.claude.json`.
    let mut iso_cfg = ParleyConfig::new(tmp.path().join("parley-iso"));
    iso_cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
    iso_cfg.isolate_claude_home = true;
    iso_cfg.ensure_dirs().unwrap();
    let iso_claude_json = iso_cfg.claude_home().join(".claude.json");
    assert!(!iso_claude_json.exists());
    let iso_runner = ClaudeRunner::new(iso_cfg.clone());
    let mut iso_req = sample_turn_request(Vendor::Claude, &nonexistent_ws);
    iso_req.log_path = PathBuf::new();
    let _ = iso_runner.run_turn(&iso_req);
    assert!(
        iso_claude_json.is_file(),
        "Isolated HeadlessPrint must still pre-trust <parley_home>/claude-home/.claude.json"
    );
    let iso_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&iso_claude_json).unwrap()).unwrap();
    assert_eq!(iso_val["projects"][&ws_key]["hasTrustDialogAccepted"], true);
}

#[test]
fn agy_step_update_parser_and_checkpoint_compaction_detection() {
    use parley_core::events::{parse_room_stream_line, RoomStreamChunk};
    use parley_core::runners::agy::{detect_agy_checkpoint_compactions, AgyCheckpointCompaction};

    // 1. Suppress internal `user_input` / `system_message` noise & non-terminal `ACTIVE` duplicates.
    let noise_lines = [
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":1,"state":"DONE","step_type":"user_input"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":2,"state":"DONE","step_type":"system_message"}}"#,
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":3,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"DESIGN.md"}}}}"#,
    ];
    for line in noise_lines {
        let chunks = parse_room_stream_line(Vendor::Agy, line);
        assert!(
            !chunks.iter().any(|c| matches!(c, RoomStreamChunk::Step { .. })),
            "line must not emit Step chunk: {line} -> {chunks:?}"
        );
    }

    // 2. Terminal `DONE` tool step emits ONCE with real `tool_name` and concise param summary.
    let read_done = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":3,"state":"DONE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"D:\\repo\\DESIGN.md","StartLine":160,"EndLine":300}}}}"#;
    let read_chunks = parse_room_stream_line(Vendor::Agy, read_done);
    assert!(read_chunks.iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "read_file" && detail == "D:\\repo\\DESIGN.md:160-300"
    )));

    let cmd_done = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":4,"state":"completed","step_type":"tool","tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test --offline"}}}}"#;
    let cmd_chunks = parse_room_stream_line(Vendor::Agy, cmd_done);
    assert!(cmd_chunks.iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "run_command" && detail == "cargo test --offline"
    )));

    let steps_done = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":5,"state":"DONE","step_type":"tool","tool_name":"update_steps","tool_info":{"name":"update_steps","parameters":{"steps":[{"status":"done","title":"Step A"},{"status":"in_progress","title":"Build blade models"}]}}}}"#;
    let steps_chunks = parse_room_stream_line(Vendor::Agy, steps_done);
    assert!(steps_chunks.iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "update_steps" && detail == "Build blade models"
    )));

    // 3. `ERROR` tool step emits with `[error]` detail prefix.
    let err_line = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":6,"state":"ERROR","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"Path":"missing.java"},"error":{"type":"TOOL_ERROR","message":"file does not exist"}}}}"#;
    let err_chunks = parse_room_stream_line(Vendor::Agy, err_line);
    assert!(err_chunks.iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "read_file" && detail.starts_with("[error] file does not exist")
    )));

    // 4. `checkpoint` emits `kind = "info"` with readable label, and compaction detector captures drop.
    let cp_lines = vec![
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":161,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":17814,"cache_read_tokens":461135,"output_tokens":37592}}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":164,"state":"DONE","step_type":"checkpoint","duration_seconds":57.4,"usage":{"input_tokens":38457,"cache_read_tokens":478947,"output_tokens":5916}}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":165,"state":"DONE","step_type":"agent_response","usage":{"input_tokens":40629,"cache_read_tokens":0,"output_tokens":544}}}"#.to_string(),
    ];
    let cp_chunks = parse_room_stream_line(Vendor::Agy, &cp_lines[1]);
    assert!(cp_chunks.iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, .. }
            if kind == "info" && label == "Native context compaction"
    )));
    // Failed/error checkpoint must NOT emit `"Native context compaction"`.
    for bad_state in ["ERROR", "failed", "ACTIVE"] {
        let bad_cp = serde_json::json!({
            "event": "step_update",
            "step_update": {
                "conversation_id": "c1",
                "step_index": 166,
                "state": bad_state,
                "step_type": "checkpoint"
            }
        })
        .to_string();
        let bad_chunks = parse_room_stream_line(Vendor::Agy, &bad_cp);
        assert!(
            !bad_chunks.iter().any(|c| matches!(c, RoomStreamChunk::Step { .. })),
            "non-success checkpoint state={bad_state} must not emit compaction step: {bad_chunks:?}"
        );
    }
    let detected = detect_agy_checkpoint_compactions(&cp_lines);
    assert_eq!(
        detected,
        vec![AgyCheckpointCompaction {
            pre_tokens: 517_404,
            post_tokens: 40_629,
            duration_sec: 57.4,
        }]
    );
}

#[test]
fn agy_subagent_step_detail_error_message_and_child_id_discovery() {
    use parley_core::events::{parse_room_stream_line, RoomStreamChunk};
    use parley_core::runners::agy::{
        discover_agy_child_conversation_ids_in_db, extract_agy_subagent_conversation_ids_from_line,
    };

    let subagent_line = r#"{"event":"step_update","step_update":{"conversation_id":"parent-conv-1","step_index":12,"state":"DONE","step_type":"subagent","tool_name":"invoke_subagent","subagent_info":{"subagents":[{"type_name":"generalPurpose","role":"auditor","initial_prompt":"Audit all P1 runner bugs in parley-core","conversation_id":"11111111-2222-3333-4444-555555555555"}]}}}"#;
    let chunks = parse_room_stream_line(Vendor::Agy, subagent_line);
    assert!(
        chunks.iter().any(|c| matches!(
            c,
            RoomStreamChunk::Subagent { update, .. }
                if update.name == "auditor"
                    && update.agent_type == "generalPurpose"
                    && update.prompt == "Audit all P1 runner bugs in parley-core"
        )),
        "expected rich subagent detail, got: {chunks:?}"
    );
    assert_eq!(
        extract_agy_subagent_conversation_ids_from_line(subagent_line),
        vec!["11111111-2222-3333-4444-555555555555".to_string()]
    );

    // `error_message` step renders with kind="error" and informative detail (never blank tool step).
    let err_step = r#"{"event":"step_update","step_update":{"conversation_id":"parent-conv-1","step_index":13,"state":"DONE","step_type":"error_message","error_message":{"user_error_message":"Upstream model timed out"}}}"#;
    let err_chunks = parse_room_stream_line(Vendor::Agy, err_step);
    assert!(
        err_chunks.iter().any(|c| matches!(
            c,
            RoomStreamChunk::Step { kind, label, detail }
                if kind == "error" && label == "Error" && detail.contains("Upstream model timed out")
        )),
        "expected error step rendering, got: {err_chunks:?}"
    );

    // `parse_stream_json_with_observed_and_children` extracts child IDs while excluding parent ID.
    let proc_res = ProcessResult {
        exit_code: 1,
        stdout_lines: vec![
            r#"{"event":"init","conversation_id":"parent-conv-1"}"#.to_string(),
            subagent_line.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: true,
        duration_sec: 4.0,
    };
    let (res, obs, children) =
        AgyRunner::parse_stream_json_with_observed_and_children(&proc_res, "");
    assert!(!res.ok);
    assert_eq!(res.session_id, "");
    assert_eq!(obs.as_deref(), Some("parent-conv-1"));
    assert_eq!(children, vec!["11111111-2222-3333-4444-555555555555".to_string()]);

    // SQLite `.db` child discovery works read-only and closes handle cleanly on Windows.
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("parent-conv-1.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute("CREATE TABLE steps (id INTEGER PRIMARY KEY, payload TEXT)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO steps (payload) VALUES (?1)",
            [r#"{"subagent_info":{"subagents":[{"conversation_id":"aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"}]}}"#],
        )
        .unwrap();
    }
    let from_db = discover_agy_child_conversation_ids_in_db(&db_path, "parent-conv-1");
    assert_eq!(
        from_db,
        vec!["aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string()]
    );
    // Verify file handle was closed (Windows removal succeeds immediately).
    std::fs::remove_file(&db_path).unwrap();
}

#[test]
fn claude_headless_sidechain_isolation_cache_creation_and_message_start_updates() {
    use parley_core::events::{parse_room_stream_line, RoomStreamChunk};

    // 1. Subagent sidechain `assistant` & `stream_event` must NOT leak into live UI or parent text/ctx,
    //    while subagent usage + api_calls are still accounted for separately.
    let sidechain_asst = r#"{"type":"assistant","session_id":"sid_h1","parent_tool_use_id":"toolu_agent_1","isSidechain":true,"message":{"id":"msg_sub_1","model":"claude-haiku-4-5","content":[{"type":"text","text":"SECRET_SUBAGENT_TEXT"}],"usage":{"input_tokens":50,"cache_creation_input_tokens":150,"cache_read_input_tokens":80000,"output_tokens":40}}}"#;
    let sidechain_delta = r#"{"type":"stream_event","session_id":"sid_h1","parent_tool_use_id":"toolu_agent_1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"LEAKED_DELTA"}}}"#;
    assert!(
        !parse_room_stream_line(Vendor::Claude, sidechain_asst)
            .iter()
            .any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(_))),
        "sidechain assistant text must not stream to parent chat bubble"
    );
    assert!(
        !parse_room_stream_line(Vendor::Claude, sidechain_delta)
            .iter()
            .any(|c| matches!(c, RoomStreamChunk::TextDelta(_))),
        "sidechain stream_event delta must not stream to parent chat bubble"
    );

    let proc_sidechain = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"assistant","session_id":"sid_h1","message":{"id":"msg_parent_1","model":"claude-opus-4-6","content":[{"type":"text","text":"Parent final reply"}],"usage":{"input_tokens":200,"cache_creation_input_tokens":300,"cache_read_input_tokens":10000,"output_tokens":120}}}"#.to_string(),
            sidechain_asst.to_string(),
            r#"{"type":"result","session_id":"sid_h1","is_error":false,"usage":{"input_tokens":200,"cache_creation_input_tokens":300,"cache_read_input_tokens":10000,"output_tokens":120}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 2.0,
    };
    let res = ClaudeRunner::parse_stream_json(&proc_sidechain, "");
    assert!(res.ok);
    assert_eq!(res.raw_text, "Parent final reply");
    assert!(!res.raw_text.contains("SECRET_SUBAGENT_TEXT"));
    // Parent context stays 200+300+10000 = 10_500 (NOT overwritten by subagent's 80_200!).
    assert_eq!(res.last_turn_context_tokens, Some(10_500));
    // Subagent tokens folded into totals: input = (200+300) + (50+150) = 700, cr = 90_000, out = 160, cc = 450.
    assert_eq!(res.input_tokens, 700);
    assert_eq!(res.cache_read_tokens, 90_000);
    assert_eq!(res.output_tokens, 160);
    assert_eq!(res.cache_creation_tokens, Some(450));
    assert_eq!(res.api_calls, Some(2));

    // 2. Fallback `last_turn_context_tokens` (result-only without assistant lines) must NOT
    //    double-count `cache_creation_tokens` (input_tokens already includes cc!).
    let proc_fallback = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"result","session_id":"sid_h2","is_error":false,"result":"ok","usage":{"input_tokens":100,"cache_creation_input_tokens":4000,"cache_read_input_tokens":10000,"output_tokens":50}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.0,
    };
    let fb = ClaudeRunner::parse_stream_json(&proc_fallback, "");
    assert_eq!(fb.input_tokens, 4100);
    assert_eq!(fb.cache_creation_tokens, Some(4000));
    assert_eq!(
        fb.last_turn_context_tokens,
        Some(14_100),
        "must be 4100 + 10000 = 14100, NOT 18100 (double-counted cache_creation)"
    );

    // 3. Subsequent `stream_event` `message_start` updates `last_assistant_cache_creation`.
    let proc_ms = ProcessResult {
        exit_code: 1,
        stdout_lines: vec![
            r#"{"type":"stream_event","session_id":"sid_h3","event":{"type":"message_start","message":{"id":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":500,"cache_read_input_tokens":1000}}}}"#.to_string(),
            r#"{"type":"stream_event","session_id":"sid_h3","event":{"type":"message_start","message":{"id":"m2","usage":{"input_tokens":20,"cache_creation_input_tokens":1250,"cache_read_input_tokens":1500}}}}"#.to_string(),
        ],
        stderr_text: "aborted".to_string(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: true,
        duration_sec: 1.0,
    };
    let ms_res = ClaudeRunner::parse_stream_json(&proc_ms, "sid_h3");
    assert_eq!(ms_res.cache_creation_tokens, Some(1250));
    assert_eq!(ms_res.last_turn_context_tokens, Some(2770));
}

#[test]
fn codex_reconnect_recovery_multistep_context_dedup_steps_and_add_dir() {
    use parley_core::events::{parse_room_stream_line, RoomStreamChunk};

    // 1. Transient `Reconnecting... 1/5` error followed by `turn.completed` must NOT fail turn!
    let proc_reconn = ProcessResult {
        exit_code: 0,
        stdout_lines: vec![
            r#"{"type":"thread.started","thread_id":"th_reconn"}"#.to_string(),
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#.to_string(),
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo check","aggregated_output":"ok","exit_code":0}}"#.to_string(),
            r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"kind":"update","path":"src/lib.rs"}]}}"#.to_string(),
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"All green"}}"#.to_string(),
            r#"{"type":"turn.completed","usage":{"input_tokens":90000,"cached_input_tokens":75000,"output_tokens":400}}"#.to_string(),
        ],
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 3.0,
    };
    let res = CodexRunner::parse_jsonl(&proc_reconn, "", None);
    assert!(res.ok, "transient reconnect warning before turn.completed must not fail turn: {}", res.error);
    assert!(res.error.is_empty());
    // 2 tool steps + 1 final call = divisor 3 -> 90_000 / 3 = 30_000 (not 90_000 N× cumulative inflation!).
    assert_eq!(res.last_turn_context_tokens, Some(30_000));

    // 2. Codex `parse_room_stream_line` deduplicates `item.started` vs `item.completed` and handles
    //    `file_change`, `mcp_tool_call`, `web_search`.
    let started_cmd = r#"{"type":"item.started","item":{"type":"command_execution","command":"rg foo"}}"#;
    assert!(
        parse_room_stream_line(Vendor::Codex, started_cmd).is_empty(),
        "item.started must not emit duplicate Step"
    );
    let completed_cmd = r#"{"type":"item.completed","item":{"type":"command_execution","command":"rg foo","aggregated_output":"src/a.rs:1:foo","exit_code":0}}"#;
    assert_eq!(parse_room_stream_line(Vendor::Codex, completed_cmd).len(), 1);

    let fc_line = r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"kind":"update","path":"src/lib.rs"}]}}"#;
    assert!(parse_room_stream_line(Vendor::Codex, fc_line).iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "file_change" && detail.contains("update src/lib.rs")
    )));
    let mcp_line = r#"{"type":"item.completed","item":{"type":"mcp_tool_call","server":"memory","tool":"search","arguments":{"q":"parley"}}}"#;
    assert!(parse_room_stream_line(Vendor::Codex, mcp_line).iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "memory.search" && detail.contains("parley")
    )));
    let ws_line = r#"{"type":"item.completed","item":{"type":"web_search","query":"rust conpty utf8"}}"#;
    assert!(parse_room_stream_line(Vendor::Codex, ws_line).iter().any(|c| matches!(
        c,
        RoomStreamChunk::Step { kind, label, detail }
            if kind == "tool" && label == "web_search" && detail == "rust conpty utf8"
    )));

    // 3. Codex forwards `req.add_dirs` via `--add-dir` BEFORE `resume`!
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let runner = CodexRunner::new(cfg);
    let extra_dir = tmp.path().join("attachments");
    std::fs::create_dir_all(&extra_dir).unwrap();
    let mut req = sample_turn_request(Vendor::Codex, tmp.path());
    req.session_id = "th_existing".to_string();
    req.add_dirs = vec![extra_dir.clone(), extra_dir.clone()];
    let argv = runner
        .build_argv_for_binary("codex.exe".to_string(), &req, None, &tmp.path().join("last.txt"))
        .unwrap();
    let add_idx = argv.iter().position(|a| a == "--add-dir").expect("--add-dir must be passed");
    let resume_idx = argv.iter().position(|a| a == "resume").expect("resume must be present");
    assert!(
        add_idx < resume_idx,
        "--add-dir must precede `resume` for clap compatibility: {argv:?}"
    );
    assert_eq!(
        argv.iter().filter(|a| a.as_str() == "--add-dir").count(),
        1,
        "duplicate add_dirs must deduplicate: {argv:?}"
    );
}

#[test]
fn claude_cleanup_session_and_room_workspace_purge_history_paste_cache_memory_and_costs() {
    use parley_core::runners::claude::cleanup_parley_room_workspace_claude_artifacts;
    use parley_core::runners::claude_pty::encode_claude_project_slug;
    use parley_core::usage::{
        read_claude_quota_cache_for_mode, write_claude_quota_cache_for_mode, ClaudeQuotaCache,
        ClaudeQuotaWindowCache,
    };

    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = true;
    cfg.ensure_dirs().unwrap();

    let claude_home = cfg.claude_home();
    let sid_del = "11111111-2222-3333-4444-555555555555";
    let sid_keep = "66666666-7777-8888-9999-aaaaaaaaaaaa";
    let sid_stranded = "bbbbbbbb-cccc-dddd-eeee-ffffffffffff";
    let room_id = "rm_clean999";

    let default_ws = cfg.rooms_dir().join(room_id).join("workspace");
    std::fs::create_dir_all(&default_ws).unwrap();
    let room_slug = encode_claude_project_slug(&default_ws);
    let room_proj = claude_home.join("projects").join(&room_slug);
    let other_proj = claude_home.join("projects").join("D--user-external-repo");
    std::fs::create_dir_all(room_proj.join(sid_del).join("subagents")).unwrap();
    std::fs::create_dir_all(room_proj.join("memory")).unwrap();
    std::fs::create_dir_all(&other_proj).unwrap();

    std::fs::write(room_proj.join(format!("{sid_del}.jsonl")), "{}\n").unwrap();
    std::fs::write(
        room_proj
            .join(sid_del)
            .join("subagents")
            .join("agent-sub1.jsonl"),
        "{}\n",
    )
    .unwrap();
    std::fs::write(room_proj.join(format!("{sid_stranded}.jsonl")), "{}\n").unwrap();
    std::fs::write(room_proj.join("memory").join("MEMORY.md"), "# room mem\n").unwrap();
    std::fs::write(
        room_proj.join("sessions-index.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "entries": [
                {"sessionId": sid_del, "summary": "delete me"},
                {"sessionId": sid_keep, "summary": "keep me"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(other_proj.join(format!("{sid_keep}.jsonl")), "{}\n").unwrap();

    // Debug + paste-cache + history.jsonl (one exclusive paste hash, one shared paste hash).
    std::fs::create_dir_all(claude_home.join("debug")).unwrap();
    std::fs::create_dir_all(claude_home.join("paste-cache")).unwrap();
    std::fs::write(claude_home.join("debug").join(format!("{sid_del}.txt")), "dbg").unwrap();
    std::fs::write(claude_home.join("debug").join(format!("{sid_stranded}.txt")), "dbg2").unwrap();
    std::fs::write(claude_home.join("paste-cache").join("aaaa1111bbbb2222.txt"), "exclusive").unwrap();
    std::fs::write(claude_home.join("paste-cache").join("cccc3333dddd4444.txt"), "shared").unwrap();
    std::fs::write(claude_home.join("paste-cache").join("eeee5555ffff6666.txt"), "room_only").unwrap();

    let ws_str = default_ws.to_string_lossy().to_string();
    let hist_lines = [
        serde_json::json!({
            "display": "msg from sid_del",
            "project": ws_str,
            "sessionId": sid_del,
            "pastedContents": {
                "1": {"id": 1, "type": "text", "contentHash": "aaaa1111bbbb2222"},
                "2": {"id": 2, "type": "text", "contentHash": "cccc3333dddd4444"}
            }
        }),
        serde_json::json!({
            "display": "stranded room msg",
            "project": ws_str,
            "sessionId": sid_stranded,
            "pastedContents": {
                "1": {"id": 1, "type": "text", "contentHash": "eeee5555ffff6666"}
            }
        }),
        serde_json::json!({
            "display": "external repo msg",
            "project": "D:\\user\\external\\repo",
            "sessionId": sid_keep,
            "pastedContents": {
                "1": {"id": 1, "type": "text", "contentHash": "cccc3333dddd4444"}
            }
        }),
    ];
    std::fs::write(
        claude_home.join("history.jsonl"),
        hist_lines
            .iter()
            .map(|v| serde_json::to_string(v).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();

    // Quota cache with both deleted and surviving session costs.
    let mut cache = ClaudeQuotaCache {
        updated_at: "2026-12-17T00:00:00Z".to_string(),
        observed_at: 1_797_400_000,
        source: "statusline".to_string(),
        plan: String::new(),
        five_hour: Some(ClaudeQuotaWindowCache {
            used_percentage: 25.0,
            resets_at: 1_797_418_000,
            observed_at: 1_797_400_000,
        }),
        seven_day: None,
        session_costs: Default::default(),
        instance_costs: Default::default(),
    };
    cache.session_costs.insert(sid_del.to_string(), 12.34);
    cache.session_costs.insert(sid_stranded.to_string(), 4.56);
    cache.session_costs.insert(sid_keep.to_string(), 7.89);
    write_claude_quota_cache_for_mode(&cfg.parley_home, true, &cache).unwrap();

    // 1. Single-session cleanup removes sid_del artifacts, debug, sessions-index entry,
    //    history.jsonl row, exclusive paste-cache hash, and session_costs[sid_del], while
    //    preserving shared paste-cache hash and sid_keep!
    let runner = ClaudeRunner::new(cfg.clone());
    let res = runner.cleanup_session(sid_del, None);
    assert!(res.cleaned, "cleanup errors: {:?}", res.errors);
    assert!(!room_proj.join(format!("{sid_del}.jsonl")).exists());
    assert!(!room_proj.join(sid_del).exists());
    assert!(!claude_home.join("debug").join(format!("{sid_del}.txt")).exists());
    assert!(
        !claude_home
            .join("paste-cache")
            .join("aaaa1111bbbb2222.txt")
            .exists(),
        "exclusive paste-cache entry must be removed"
    );
    assert!(
        claude_home
            .join("paste-cache")
            .join("cccc3333dddd4444.txt")
            .exists(),
        "shared paste-cache entry referenced by sid_keep must stay"
    );
    let idx_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(room_proj.join("sessions-index.json")).unwrap())
            .unwrap();
    assert_eq!(idx_after["entries"].as_array().unwrap().len(), 1);
    assert_eq!(idx_after["entries"][0]["sessionId"], sid_keep);
    let q_after = read_claude_quota_cache_for_mode(&cfg.parley_home, true).unwrap();
    assert!(!q_after.session_costs.contains_key(sid_del));
    assert_eq!(q_after.session_costs.get(sid_keep), Some(&7.89));
    assert_eq!(q_after.five_hour.unwrap().used_percentage, 25.0);

    // 2. Room workspace cleanup removes the ENTIRE room project dir (including memory/ and
    //    stranded .jsonl), stranded debug/cost, and remaining room history + paste-cache,
    //    without touching the external repo project dir or sid_keep!
    let ws_res = cleanup_parley_room_workspace_claude_artifacts(&cfg, room_id);
    assert!(ws_res.cleaned, "ws cleanup errors: {:?}", ws_res.errors);
    assert!(!room_proj.exists(), "room project dir including memory/ must be deleted");
    assert!(!claude_home.join("debug").join(format!("{sid_stranded}.txt")).exists());
    assert!(
        !claude_home
            .join("paste-cache")
            .join("eeee5555ffff6666.txt")
            .exists(),
        "room-only paste-cache file must be removed"
    );
    assert!(other_proj.join(format!("{sid_keep}.jsonl")).exists());
    assert!(claude_home
        .join("paste-cache")
        .join("cccc3333dddd4444.txt")
        .exists());
    let hist_after = std::fs::read_to_string(claude_home.join("history.jsonl")).unwrap();
    assert!(!hist_after.contains(sid_del));
    assert!(!hist_after.contains(sid_stranded));
    assert!(hist_after.contains(sid_keep));
    let q_final = read_claude_quota_cache_for_mode(&cfg.parley_home, true).unwrap();
    assert!(!q_final.session_costs.contains_key(sid_stranded));
    assert_eq!(q_final.session_costs.get(sid_keep), Some(&7.89));
}

#[test]
fn codex_cleanup_session_sweeps_leftover_rollout_jsonl_when_cli_absent() {
    let tmp = TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let sid = "019b1234-5678-7abc-def0-123456789abc";
    let keep_sid = "019b9999-8888-7777-6666-555555555555";
    let day_dir = cfg.codex_home().join("sessions").join("2026").join("12").join("16");
    std::fs::create_dir_all(&day_dir).unwrap();
    let target_rollout = day_dir.join(format!("rollout-2026-12-16T23-00-00-{sid}.jsonl"));
    let other_rollout = day_dir.join(format!("rollout-2026-12-16T23-01-00-{keep_sid}.jsonl"));
    std::fs::write(&target_rollout, "{}\n").unwrap();
    std::fs::write(&other_rollout, "{}\n").unwrap();

    let (removed, errors) = parley_core::runners::codex::cleanup_codex_leftover_rollouts(&cfg, sid);
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    assert!(!removed.is_empty(), "expected target rollout to be removed");
    assert!(!target_rollout.exists(), "target rollout must be deleted");
    assert!(other_rollout.exists(), "unrelated rollout must stay untouched");
}

#[test]
fn three_vendor_narration_and_agy_multiphase_clean_final_text() {
    use parley_core::events::{parse_room_stream_line, room_stream_step_key, RoomStreamChunk};

    // 1. Agy `ACTIVE` tool emits `StepProgress` with stable key matching its terminal `DONE` line.
    let agy_active = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":66,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"python step0.py"}}}}"#;
    let agy_done = r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":66,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":106.8,"tool_info":{"name":"run_command","parameters":{"CommandLine":"python step0.py"},"output":"ok"}}}"#;
    let active_chunks = parse_room_stream_line(Vendor::Agy, agy_active);
    assert!(active_chunks.iter().any(|c| matches!(
        c,
        RoomStreamChunk::StepProgress { key, kind, label, detail }
            if key == "agy:66" && kind == "tool" && label == "run_command" && detail == "python step0.py"
    )));
    assert_eq!(room_stream_step_key(Vendor::Agy, agy_active).as_deref(), Some("agy:66"));
    assert_eq!(room_stream_step_key(Vendor::Agy, agy_done).as_deref(), Some("agy:66"));

    // 2. Agy multi-phase turn: `result.response` concatenates mid-turn updates onto final answer,
    //    so `parse_stream_json_with_observed` must return ONLY the final post-tool phase.
    let stdout_lines = vec![
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":61,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":62,"state":"DONE","step_type":"agent_response","text_delta":"正在运行步骤 0，等待完成。\n"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":66,"state":"ACTIVE","step_type":"tool","tool_name":"run_command"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":66,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":67,"state":"DONE","step_type":"agent_response","text_delta":"步骤 0 通过，正在运行 R5。\n"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":73,"state":"DONE","step_type":"tool","tool_name":"run_command"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":95,"state":"ACTIVE","step_type":"agent_response","text_delta":"核心结论："}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":95,"state":"ACTIVE","step_type":"agent_response","text_delta":"R5 验收通过。"}}"#.to_string(),
        r#"{"event":"step_update","step_update":{"conversation_id":"c1","step_index":95,"state":"DONE","step_type":"agent_response","text_delta":"\n"}}"#.to_string(),
        r#"{"event":"result","result":{"conversation_id":"c1","status":"SUCCESS","response":"正在运行步骤 0，等待完成。\n步骤 0 通过，正在运行 R5。\n核心结论：R5 验收通过。\n"}}"#.to_string(),
    ];
    let proc_res = ProcessResult {
        exit_code: 0,
        stdout_lines,
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 120.0,
    };
    let (res, _) = AgyRunner::parse_stream_json_with_observed(&proc_res, "");
    assert_eq!(res.raw_text, "核心结论：R5 验收通过。");

    // 3. Codex `phase: "commentary"` emits explicit `Narration`, while final answer stays `AssistantBlockText`.
    let codex_commentary = r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","phase":"commentary","text":"Checking test logs first."}}"#;
    let codex_final = r#"{"type":"item.completed","item":{"id":"m2","type":"agent_message","phase":"final_answer","text":"All checks passed."}}"#;
    assert!(parse_room_stream_line(Vendor::Codex, codex_commentary)
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::Narration(t) if t == "Checking test logs first.")));
    assert!(parse_room_stream_line(Vendor::Codex, codex_final)
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t == "All checks passed.")));

    // 4. Claude `parley_narration` emits `Narration` without colliding with `ThinkingDelta`.
    let claude_narr = r#"{"type":"parley_narration","session_id":"s1","text":"先核对热态脚本。"}"#;
    let claude_chunks = parse_room_stream_line(Vendor::Claude, claude_narr);
    assert!(claude_chunks
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::Narration(t) if t == "先核对热态脚本。")));
    assert!(!claude_chunks
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::ThinkingDelta(_))));
}

fn agy_reply(cancelled: bool, rows: &[(i64, &str, &str, &str)], response: Option<&str>) -> String {
    let mut stdout_lines: Vec<String> = rows
        .iter()
        .map(|(index, state, step_type, text)| {
            let mut step = serde_json::json!({
                "conversation_id": "c1", "step_index": index, "state": state, "step_type": step_type,
            });
            if *step_type == "agent_response" {
                step["text_delta"] = serde_json::json!(text);
            } else {
                step["tool_name"] = serde_json::json!(text);
            }
            serde_json::json!({"event": "step_update", "step_update": step}).to_string()
        })
        .collect();
    if let Some(response) = response {
        stdout_lines.push(
            serde_json::json!({"event": "result", "result": {"conversation_id": "c1", "status": "SUCCESS", "response": response}})
                .to_string(),
        );
    }
    let proc_res = ProcessResult {
        exit_code: 0,
        stdout_lines,
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled,
        duration_sec: 1.0,
    };
    AgyRunner::parse_stream_json_with_observed(&proc_res, "").0.raw_text
}

#[test]
fn agy_tool_row_inside_one_answer_does_not_cut_it() {
    let rows = [
        (4, "ACTIVE", "tool", "run_command"),
        (5, "ACTIVE", "agent_response", "前半段，"),
        (4, "DONE", "tool", "run_command"),
        (5, "ACTIVE", "agent_response", "后半段。"),
    ];
    assert_eq!(agy_reply(false, &rows, Some("前半段，后半段。")), "前半段，后半段。");
}

#[test]
fn agy_task_or_choice_block_before_a_tool_call_is_kept() {
    let task = "交给后台：\n```parley-task\n{\"title\":\"t\",\"command\":\"python a.py\"}\n```\n";
    let rows = [
        (1, "DONE", "agent_response", task),
        (2, "DONE", "tool", "update_steps"),
        (3, "DONE", "agent_response", "等结果。"),
    ];
    let whole = format!("{task}等结果。");
    let reply = agy_reply(false, &rows, Some(&whole));
    assert!(parley_core::rooms::tasks::contains_task_block(&reply), "{reply}");
}

#[test]
fn agy_answer_followed_by_a_tool_call_is_still_the_answer() {
    let rows = [
        (1, "DONE", "agent_response", "先看代码。\n"),
        (2, "DONE", "tool", "read_file"),
        (3, "DONE", "agent_response", "结论：没问题。\n"),
        (4, "DONE", "tool", "update_steps"),
    ];
    assert_eq!(agy_reply(false, &rows, Some("先看代码。\n结论：没问题。\n")), "结论：没问题。");
    // Stopped while the last tool was running: what it said last must not vanish.
    assert_eq!(agy_reply(true, &rows, None), "结论：没问题。");
    assert_eq!(agy_reply(true, &rows[..2], None), "先看代码。");
}

#[test]
fn agy_result_that_is_not_the_streamed_text_wins() {
    let rows = [
        (1, "DONE", "agent_response", "先看代码。\n"),
        (2, "DONE", "tool", "read_file"),
        (3, "DONE", "agent_response", "整理结果。\n"),
    ];
    assert_eq!(agy_reply(false, &rows, Some("{\"approved\":true}")), "{\"approved\":true}");
}
