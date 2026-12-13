use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use parley_core::claude_sync::{
    claude_trust_project_key, ensure_claude_folder_trusted, is_claude_home_initialized,
    sync_claude_env_block, write_claude_runtime_settings,
};
use parley_core::codex_sync::{extract_codex_config_relative_files, prepare_codex_shadow_home};
use parley_core::config::ParleyConfig;
use parley_core::models::{GlobalSettingsUpdate, JobKind, Vendor};
use parley_core::runners::agy::{
    agy_leftover_paths, build_stream_json_stdin, classify_agy_error, cleanup_agy_leftover_files,
    sanitize_agy_env, AgyRunner, MAX_INLINE_PROMPT_CHARS,
};
use parley_core::runners::claude::{
    classify_claude_error, discover_claude_binary_in, parse_claude_auth_status_json,
    sanitize_claude_env, should_use_strict_mcp_config, ClaudeRunner, CLAUDE_HOST_ENV_VARS,
};
use parley_core::runners::codex::{
    classify_codex_error, inspect_codex_user_config, CodexRunner,
    MAX_CODEX_DEVELOPER_INSTRUCTIONS_BYTES,
};
use parley_core::ParleyEngine;
use parley_core::runners::{extract_json_fallback, SessionErrorKind, TurnRequest, VendorRunner};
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
        cancelled: false,
        duration_sec: 1.5,
    };
    let a_res = AgyRunner::parse_stream_json(&agy_proc, "");
    assert!(a_res.ok);
    assert_eq!(a_res.session_id, "conv_abc");
    assert_eq!(a_res.input_tokens, 60);
    assert_eq!(a_res.cache_read_tokens, 240);
    assert_eq!(a_res.input_tokens + a_res.cache_read_tokens, 300);
    assert_eq!(a_res.last_turn_context_tokens, Some(300));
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

    sanitize_claude_env(&mut env);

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
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.ensure_dirs().unwrap();
    let runner = ClaudeRunner::new(cfg.clone());

    // 1. --strict-mcp-config omitted when managed-mcp.json exists, included when absent.
    let missing_managed = tmp.path().join("managed-mcp-absent.json");
    let present_managed = tmp.path().join("managed-mcp.json");
    std::fs::write(&present_managed, "{}\n").unwrap();
    assert!(should_use_strict_mcp_config(&missing_managed));
    assert!(!should_use_strict_mcp_config(&present_managed));

    // 2. Repo-bound Read <-> Write turns keep tool schema flags IDENTICAL (no --tools toggle!).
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

    assert!(ro_argv.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!rw_argv.iter().any(|a| a == "--strict-mcp-config"));
    assert!(!ro_argv.iter().any(|a| a == "--tools"));
    assert!(!rw_argv.iter().any(|a| a == "--tools"));

    let flag_val = |argv: &[String], flag: &str| -> Option<String> {
        argv.iter()
            .position(|a| a == flag)
            .and_then(|i| argv.get(i + 1))
            .cloned()
    };
    assert_eq!(
        flag_val(&ro_argv, "--permission-mode"),
        flag_val(&rw_argv, "--permission-mode")
    );
    assert_eq!(
        flag_val(&ro_argv, "--disallowedTools"),
        flag_val(&rw_argv, "--disallowedTools")
    );
    assert_eq!(
        flag_val(&ro_argv, "--append-system-prompt").as_deref(),
        Some("Concise L1 protocol")
    );
    // Default System Default mode passes `--setting-sources ""` and managed `--settings` on both
    // RO and RW turns (with PreToolUse hook ONLY on RO turns) so user hooks never fire.
    assert!(!cfg.isolate_claude_home);
    assert_eq!(flag_val(&ro_argv, "--setting-sources").as_deref(), Some(""));
    assert_eq!(flag_val(&rw_argv, "--setting-sources").as_deref(), Some(""));
    assert!(flag_val(&ro_argv, "--settings").is_some());
    assert!(flag_val(&rw_argv, "--settings").is_some());
    let rw_settings_val: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(flag_val(&rw_argv, "--settings").unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rw_settings_val["hooks"], json!({}));

    // Opt-in isolated mode ALSO passes `--setting-sources ""` and managed `--settings` on both
    // RO and RW turns so untrusted repo `.claude/settings*.json` hooks can never execute, while
    // preserving the isolated `claude_home/settings.json` `env` block.
    let mut iso_cfg = cfg.clone();
    iso_cfg.isolate_claude_home = true;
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
    assert_eq!(iso_rw_settings["hooks"], json!({}));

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
    assert_eq!(cfg.agy_context_window_tokens, 128_000);
    assert!((cfg.agy_auto_rollover_ratio - 0.70).abs() < 1e-5);
    assert_eq!(cfg.events_max_rows, 20_000);
    assert_eq!(cfg.spill_ttl_days, 14);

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
    assert!(!ro_argv.iter().any(|a| a == "--dangerously-skip-permissions"));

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

    assert_eq!(agy_leftover_paths(&cli_home, sid).len(), 7);
    let (removed, errors) = cleanup_agy_leftover_files(&cli_home, sid);
    assert!(errors.is_empty(), "Unexpected errors: {errors:?}");
    assert_eq!(removed.len(), 7);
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
