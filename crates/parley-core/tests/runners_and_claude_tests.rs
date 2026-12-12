use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;

use parley_core::claude_sync::{is_claude_home_initialized, sync_claude_env_block};
use parley_core::config::ParleyConfig;
use parley_core::models::{JobKind, Vendor};
use parley_core::runners::agy::{AgyRunner, MAX_INLINE_PROMPT_CHARS};
use parley_core::runners::claude::ClaudeRunner;
use parley_core::runners::codex::CodexRunner;
use parley_core::runners::{extract_json_fallback, TurnRequest, VendorRunner};
use parley_core::terminal::{TerminalManager, TerminalSpawnRequest};
use parley_core::usage::parse_agy_usage_tsv;
use parley_core::win_job::ProcessResult;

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
    assert_eq!(a_res.cache_read_tokens, 240);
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
