//! Regression tests for the 2026-12-14 native-parity fixes (Claude review of the
//! rm_d65acec6 quota burn): quota readings from `rate_limit_event`, headless `/compact`
//! output parsing, and the idle / cold / quota-brake decisions.

use parley_core::runners::claude::{
    five_hour_utilization, load_claude_project_instructions_excluding, parse_claude_compact_output,
    ClaudeRunner,
};
use parley_core::runners::{QuotaObservation, SessionErrorKind};
use parley_core::win_job::ProcessResult;

fn proc(lines: &[&str]) -> ProcessResult {
    ProcessResult {
        exit_code: 0,
        stdout_lines: lines.iter().map(|s| s.to_string()).collect(),
        stderr_text: String::new(),
        timed_out: false,
        timed_out_idle: false,
        cancelled: false,
        duration_sec: 1.0,
    }
}

/// Shapes copied from the real msg_7 / msg_8 logs (Claude Code 2.1.346).
#[test]
fn claude_turn_reports_five_hour_quota_from_rate_limit_events() {
    let res = ClaudeRunner::parse_stream_json(
        &proc(&[
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1797263400,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":0.18,"resetsAt":1797263400,"status":"allowed"},"seven_day":{"utilization":0.11,"resetsAt":1797685200,"status":"allowed"}}}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1797263400,"rateLimitType":"five_hour","utilization":0.95,"unifiedWindows":{"five_hour":{"utilization":0.95,"resetsAt":1797263400,"status":"allowed_warning"}}}}"#,
            r#"{"type":"result","is_error":false,"result":"done","usage":{"input_tokens":2,"cache_read_input_tokens":10,"output_tokens":3}}"#,
        ]),
        "11111111-2222-3333-4444-555555555555",
    );
    let q = res.quota.expect("quota reading");
    assert!((q.five_hour_start - 0.18).abs() < 1e-9);
    assert!((q.five_hour_end - 0.95).abs() < 1e-9);
    assert_eq!(q.resets_at, 1797263400);

    // No rate-limit events -> no reading (Codex/agy style output, API-key users).
    let none = ClaudeRunner::parse_stream_json(
        &proc(&[r#"{"type":"result","is_error":false,"result":"ok"}"#]),
        "11111111-2222-3333-4444-555555555555",
    );
    assert!(none.quota.is_none());

    // Older event shape without `unifiedWindows`, only the top-level five-hour fields.
    let info: serde_json::Value = serde_json::json!({
        "rateLimitType": "five_hour", "utilization": 0.4, "resetsAt": 1797263400u64
    });
    assert_eq!(
        five_hour_utilization(info.as_object().unwrap()),
        Some((0.4, 1797263400))
    );
    let seven_day_only: serde_json::Value =
        serde_json::json!({ "rateLimitType": "seven_day", "utilization": 0.4 });
    assert_eq!(five_hour_utilization(seven_day_only.as_object().unwrap()), None);
}

/// Output of `claude -p -r <sid>` fed `/compact`, as recorded on 2.1.346.
#[test]
fn headless_compact_output_is_recognised() {
    let ok = vec![
        r#"{"type":"system","subtype":"init","session_id":"ea415beb-635a-4858-b3d7-c7380afcc1a5"}"#.to_string(),
        r#"{"type":"system","subtype":"status","status":"compacting"}"#.to_string(),
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1797263400,"unifiedWindows":{"five_hour":{"utilization":0.41,"resetsAt":1797263400}}}}"#.to_string(),
        r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":53197,"post_tokens":1075,"cumulative_dropped_tokens":52122,"duration_ms":7417}}"#.to_string(),
        r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#.to_string(),
    ];
    let out = parse_claude_compact_output(&ok);
    assert!(out.compacted);
    assert_eq!(out.post_tokens, Some(1075));
    assert!(out.error.is_empty());
    let q = out.quota.expect("the compaction's own quota reading");
    assert!((q.five_hour_end - 0.41).abs() < 1e-9);

    // Finished without a boundary (e.g. nothing to compact) -> not compacted.
    let no_boundary = vec![r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#.to_string()];
    assert!(!parse_claude_compact_output(&no_boundary).compacted);

    // An error result wins even if a boundary line was printed; `errors: [...]` is read too.
    let failed = vec![
        r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":900}}"#.to_string(),
        r#"{"type":"result","is_error":true,"result":"","errors":["You've hit your 5-hour limit"]}"#.to_string(),
    ];
    let out = parse_claude_compact_output(&failed);
    assert!(!out.compacted);
    assert!(out.error.contains("5-hour limit"));
}

/// Gemini review H1: subscription accounts get "allowed" rate_limit_events (with resetsAt) on
/// normal turns. A later timeout / network error must not be classified as a rate limit.
#[test]
fn normal_quota_events_do_not_turn_later_failures_into_rate_limits() {
    let mut timed_out = proc(&[
        r#"{"type":"system","subtype":"init","session_id":"11111111-2222-3333-4444-555555555555"}"#,
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1797263400,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":0.3,"resetsAt":1797263400}}}}"#,
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1797263400,"rateLimitType":"five_hour","utilization":0.91}}"#,
    ]);
    timed_out.exit_code = 1;
    timed_out.timed_out = true;
    let res = ClaudeRunner::parse_stream_json(&timed_out, "11111111-2222-3333-4444-555555555555");
    assert!(!res.ok);
    assert!(
        !matches!(res.session_error_kind, Some(SessionErrorKind::RateLimited { .. })),
        "a timeout after normal quota events is not a rate limit: {:?}",
        res.session_error_kind
    );
    assert!((res.quota.unwrap().five_hour_end - 0.91).abs() < 1e-9);

    let mut rejected = proc(&[
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1797263400,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"status":"rejected","resetsAt":1797263400}}}}"#,
        r#"{"type":"result","is_error":true,"result":"You've hit your 5-hour limit"}"#,
    ]);
    rejected.exit_code = 1;
    let res = ClaudeRunner::parse_stream_json(&rejected, "11111111-2222-3333-4444-555555555555");
    assert!(matches!(res.session_error_kind, Some(SessionErrorKind::RateLimited { .. })));
    // A rejected window without a number counts as full (the brake must not miss it).
    assert_eq!(res.quota.unwrap().five_hour_end, 1.0);
}

#[test]
fn reset_times_in_milliseconds_or_strings_are_normalised_and_unknown_resets_expire() {
    let ms: serde_json::Value = serde_json::json!({
        "unifiedWindows": { "five_hour": { "utilization": 0.95, "resetsAt": 1797263400000u64 } }
    });
    assert_eq!(five_hour_utilization(ms.as_object().unwrap()), Some((0.95, 1797263400)));
    let s: serde_json::Value = serde_json::json!({
        "rateLimitType": "five_hour", "utilization": 0.5, "resetsAt": "1797263400"
    });
    assert_eq!(five_hour_utilization(s.as_object().unwrap()), Some((0.5, 1797263400)));

    let now = 1_800_000_000u64;
    let known = QuotaObservation { five_hour_start: 0.9, five_hour_end: 0.95, resets_at: now + 60, observed_at: now };
    assert!(known.still_current(now));
    assert!(!known.still_current(now + 61));
    // Unknown reset time: trusted for at most five hours after the reading.
    let unknown = QuotaObservation { resets_at: 0, ..known };
    assert!(unknown.still_current(now + 4 * 3600));
    assert!(!unknown.still_current(now + 5 * 3600 + 1));
}

/// Under `--setting-sources user` Claude Code loads ~/.claude/CLAUDE.md itself; a room folder that
/// is the home directory must not get that same file injected again as `<cwd>/.claude/CLAUDE.md`.
#[test]
fn the_natively_loaded_global_claude_md_is_never_injected_again() {
    let tmp = tempfile::TempDir::new().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude").join("CLAUDE.md"), "GLOBAL RULE").unwrap();
    std::fs::write(home.join("CLAUDE.md"), "HOME REPO RULE").unwrap();
    let with_dupe = load_claude_project_instructions_excluding(home, None, None).unwrap();
    assert!(with_dupe.contains("GLOBAL RULE"));
    let deduped = load_claude_project_instructions_excluding(
        home,
        None,
        Some(&home.join(".claude").join("CLAUDE.md")),
    )
    .unwrap();
    assert!(!deduped.contains("GLOBAL RULE"));
    assert!(deduped.contains("HOME REPO RULE"));
}

#[test]
fn usage_log_appends_json_lines_and_rotates() {
    use parley_core::config::ParleyConfig;
    use parley_core::usage_log::{append_usage_event, usage_log_path, USAGE_LOG_MAX_BYTES};
    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().to_path_buf());
    append_usage_event(&cfg, "room_turn", serde_json::json!({ "room_id": "rm_1", "output_tokens": 5 }));
    append_usage_event(&cfg, "compaction", serde_json::json!({ "mode": "native_compact" }));
    let path = usage_log_path(&cfg);
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["kind"], "room_turn");
    assert_eq!(lines[0]["room_id"], "rm_1");
    assert!(lines[0]["ts"].as_str().unwrap().ends_with('Z') || lines[0]["ts"].as_str().unwrap().contains('+'));
    assert_eq!(lines[1]["mode"], "native_compact");

    // Past the size cap the file moves to `.1` and a fresh one starts.
    let big = vec![b'x'; (USAGE_LOG_MAX_BYTES + 1) as usize];
    std::fs::write(&path, big).unwrap();
    append_usage_event(&cfg, "rollover", serde_json::json!({}));
    let rotated = path.with_file_name("usage-events.1.jsonl");
    assert!(std::fs::metadata(&rotated).unwrap().len() > USAGE_LOG_MAX_BYTES);
    assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
}

/// Gemini review #3 H2: the `<synthetic>` rate-limit notice carries all-zero usage and must not
/// overwrite the real context; cut-off requests still count as API calls.
#[test]
fn synthetic_zero_usage_messages_do_not_erase_the_real_context() {
    let mut p = proc(&[
        r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":2,"cache_read_input_tokens":400000,"cache_creation_input_tokens":20000}}}}"#,
        r#"{"type":"assistant","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"text","text":"working"}],"usage":{"input_tokens":2,"cache_read_input_tokens":400000,"cache_creation_input_tokens":20000,"output_tokens":50}}}"#,
        r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_2","usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}}"#,
        r#"{"type":"assistant","message":{"id":"synthetic_1","model":"<synthetic>","content":[{"type":"text","text":"You've hit your 5-hour limit"}],"usage":{"input_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":0}}}"#,
        r#"{"type":"result","is_error":true,"result":"You've hit your 5-hour limit","total_cost_usd":12.5}"#,
    ]);
    p.exit_code = 1;
    let res = ClaudeRunner::parse_stream_json(&p, "11111111-2222-3333-4444-555555555555");
    assert_eq!(res.last_turn_context_tokens, Some(420_002));
    assert_eq!(res.api_calls, Some(2), "msg_1 + the cut-off msg_2; the synthetic notice is not a call");
    assert_eq!(res.session_cost_usd, Some(12.5));
    assert!(matches!(res.session_error_kind, Some(SessionErrorKind::RateLimited { .. })));
}

#[test]
fn rejections_inside_unified_windows_and_limit_texts_are_rate_limits() {
    let mut p = proc(&[
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","unifiedWindows":{"five_hour":{"status":"allowed","utilization":0.5},"seven_day":{"status":"rejected","resetsAt":1797724800}}}}"#,
        r#"{"type":"result","is_error":true,"result":"request failed"}"#,
    ]);
    p.exit_code = 1;
    let res = ClaudeRunner::parse_stream_json(&p, "11111111-2222-3333-4444-555555555555");
    match res.session_error_kind {
        Some(SessionErrorKind::RateLimited { reset_hint }) => {
            assert_eq!(reset_hint.as_deref(), Some("1797724800"))
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert!(matches!(
        parley_core::runners::claude::classify_claude_error("You've hit your 5-hour limit · resets 7:50am", "", None),
        SessionErrorKind::RateLimited { .. }
    ));
}

#[test]
fn a_nested_rejection_takes_the_rejected_windows_reset_time() {
    let mut p = proc(&[
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1111,"unifiedWindows":{"five_hour":{"status":"allowed","utilization":0.4,"resetsAt":1111},"seven_day":{"status":"rejected","resetsAt":2222}}}}"#,
        r#"{"type":"result","is_error":true,"result":"request failed"}"#,
    ]);
    p.exit_code = 1;
    match ClaudeRunner::parse_stream_json(&p, "11111111-2222-3333-4444-555555555555").session_error_kind {
        Some(SessionErrorKind::RateLimited { reset_hint }) => assert_eq!(reset_hint.as_deref(), Some("2222")),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    // An empty hint (rejected without any reset time) is not passed on as a reset time.
    match parley_core::runners::claude::classify_claude_error("rate limit reached", "", Some(String::new())) {
        SessionErrorKind::RateLimited { reset_hint } => {
            assert!(reset_hint.as_deref().map_or(true, |h| !h.is_empty()))
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Phase 1A: Account-Safety Compliance, Local Quota Cache, Trust Fix & Catalog TTL
// ---------------------------------------------------------------------------

#[test]
fn claude_quota_cache_roundtrip_monotonic_merge_and_zero_oauth_pending() {
    use parley_core::usage::{
        claude_quota_cache_path, claude_quota_cache_path_for_mode, fetch_claude_usage_from_home,
        fetch_codex_usage_from_dir, quota_observation_from_claude_cache, read_claude_quota_cache,
        record_claude_quota_observation, write_claude_quota_cache, ClaudeQuotaCache,
        ClaudeQuotaWindowCache,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    std::fs::create_dir_all(&parley_home).unwrap();

    // Even if fake OAuth credentials exist nearby, Claude quota stays strictly offline/pending.
    let fake_claude_dir = tmp.path().join(".claude");
    std::fs::create_dir_all(&fake_claude_dir).unwrap();
    std::fs::write(
        fake_claude_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat-never-read","subscriptionType":"pro"}}"#,
    )
    .unwrap();

    let pending = fetch_claude_usage_from_home(&parley_home, None);
    assert!(!pending.available);
    assert_eq!(pending.status, "pending");
    assert!(pending.windows.is_empty());
    assert!(
        pending.error.to_ascii_lowercase().contains("statusline")
            || pending.error.to_ascii_lowercase().contains("first claude turn"),
        "expected helpful pending message, got: {}",
        pending.error
    );

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let t1 = now_secs + 3 * 3600;
    let t0 = now_secs + 3600;
    let t2 = now_secs + 8 * 3600;
    let w1 = now_secs + 5 * 24 * 3600;

    // Initial write with both five_hour and seven_day.
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 40.0,
                resets_at: t1,
                ..Default::default()
            }),
            seven_day: Some(ClaudeQuotaWindowCache {
                used_percentage: 15.0,
                resets_at: w1,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        claude_quota_cache_path(&parley_home),
        parley_home.join("data").join("claude-quota-cache.json")
    );
    assert_eq!(
        claude_quota_cache_path_for_mode(&parley_home, false),
        parley_home.join("data").join("claude-quota-cache-system.json")
    );
    assert_eq!(
        claude_quota_cache_path_for_mode(&parley_home, true),
        parley_home.join("data").join("claude-quota-cache-isolated.json")
    );
    assert!(claude_quota_cache_path_for_mode(&parley_home, false).is_file());

    // Lower reading in the SAME five_hour window must NOT regress; seven_day is preserved.
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:01:00Z".to_string(),
            observed_at: now_secs + 10,
            source: "turn_telemetry".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 25.0,
                resets_at: t1,
                ..Default::default()
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let after_lower = read_claude_quota_cache(&parley_home).unwrap();
    assert_eq!(after_lower.five_hour.unwrap().used_percentage, 40.0);
    assert_eq!(after_lower.seven_day.unwrap().used_percentage, 15.0);
    assert_eq!(after_lower.plan, "Pro");

    // Older window (t0 < t1) must be ignored even with higher percentage.
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:02:00Z".to_string(),
            observed_at: now_secs + 20,
            source: "turn_telemetry".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 99.0,
                resets_at: t0,
                ..Default::default()
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        read_claude_quota_cache(&parley_home)
            .unwrap()
            .five_hour
            .unwrap()
            .used_percentage,
        40.0
    );

    // Higher reading via record_claude_quota_observation advances five_hour and keeps seven_day.
    record_claude_quota_observation(
        &parley_home,
        QuotaObservation {
            five_hour_start: 0.40,
            five_hour_end: 0.62,
            resets_at: t1,
            observed_at: now_secs + 30,
        },
        "turn_telemetry",
    );
    let after_obs = read_claude_quota_cache(&parley_home).unwrap();
    assert!((after_obs.five_hour.unwrap().used_percentage - 62.0).abs() < 1e-6);
    assert!((after_obs.seven_day.unwrap().used_percentage - 15.0).abs() < 1e-6);

    let obs_back = quota_observation_from_claude_cache(&parley_home).unwrap();
    assert!((obs_back.five_hour_end - 0.62).abs() < 1e-6);
    assert_eq!(obs_back.resets_at, t1);

    let snap = fetch_claude_usage_from_home(&parley_home, None);
    assert!(snap.available);
    assert_eq!(snap.status, "ok");
    assert_eq!(snap.plan, "Pro");
    assert_eq!(snap.windows.len(), 2);
    assert_eq!(snap.windows[0].label, "5h");
    assert!((snap.windows[0].remaining_pct - 38.0).abs() < 1e-6);
    assert_eq!(snap.windows[1].label, "weekly");
    assert!((snap.windows[1].remaining_pct - 85.0).abs() < 1e-6);

    // Newer window (t2 > t1) rolls over cleanly even with lower percentage.
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T17:05:00Z".to_string(),
            observed_at: now_secs + 40,
            source: "statusline".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 5.0,
                resets_at: t2,
                ..Default::default()
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let after_rollover = read_claude_quota_cache(&parley_home).unwrap();
    assert_eq!(after_rollover.five_hour.unwrap().resets_at, t2);
    assert!((after_rollover.five_hour.unwrap().used_percentage - 5.0).abs() < 1e-6);
    assert!((after_rollover.seven_day.unwrap().used_percentage - 15.0).abs() < 1e-6);

    // Codex offline-only reader: ignores auth.json, detects custom provider, reads local sessions.
    let codex_dir = tmp.path().join("codex-home");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("auth.json"),
        r#"{"tokens":{"access_token":"never-polled-token","account_id":"acct_1"}}"#,
    )
    .unwrap();
    let codex_pending = fetch_codex_usage_from_dir(&codex_dir, now_secs * 1000);
    assert!(!codex_pending.available);
    assert_eq!(codex_pending.status, "pending");

    std::fs::write(codex_dir.join("config.toml"), "model_provider = \"myrelay\"\n").unwrap();
    let codex_custom = fetch_codex_usage_from_dir(&codex_dir, now_secs * 1000);
    assert!(!codex_custom.available);
    assert_eq!(codex_custom.status, "custom_provider");
    assert_eq!(codex_custom.plan, "myrelay");

    let sess_dir = codex_dir.join("sessions").join("2026");
    std::fs::create_dir_all(&sess_dir).unwrap();
    let sess_line = serde_json::json!({
        "timestamp": now_secs * 1000,
        "payload": {
            "rate_limits": {
                "primary": {
                    "used_percent": 18.0,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 7200
                },
                "secondary": {
                    "used_percent": 30.0,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 86400
                }
            }
        }
    });
    std::fs::write(sess_dir.join("rollout.jsonl"), format!("{sess_line}\n")).unwrap();
    let codex_ok = fetch_codex_usage_from_dir(&codex_dir, now_secs * 1000);
    assert!(codex_ok.available);
    assert_eq!(codex_ok.status, "ok");
    assert_eq!(codex_ok.source, "Codex session log");
    assert_eq!(codex_ok.windows.len(), 2);
    assert_eq!(codex_ok.windows[0].label, "5h");
    assert!((codex_ok.windows[0].remaining_pct - 82.0).abs() < 1e-6);
    assert_eq!(codex_ok.windows[1].label, "weekly");
    assert!((codex_ok.windows[1].remaining_pct - 70.0).abs() < 1e-6);
}

#[test]
fn usage_rs_contains_no_oauth_credential_or_http_quota_polling_code() {
    let usage_src = include_str!("../src/usage.rs");
    // Strip doc/line comments so we verify actual code paths contain zero OAuth HTTP polling.
    let code_only: String = usage_src
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.starts_with("//")
        })
        .collect::<Vec<_>>()
        .join("\n");
    for forbidden in [
        "api.anthropic.com",
        "/api/oauth/usage",
        "chatgpt.com",
        "/backend-api/wham/usage",
        ".credentials.json",
        "claudeAiOauth",
        "auth.json",
        "WinHttpOpen",
        "winhttp_proxied_https_get",
    ] {
        assert!(
            !code_only.contains(forbidden),
            "usage.rs code must not contain third-party OAuth/HTTP polling token `{forbidden}`"
        );
    }
}

#[test]
fn claude_statusline_scripts_update_quota_cache_from_real_stdin_json() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use parley_core::claude_sync::{
        ensure_claude_statusline_script, CLAUDE_STATUSLINE_SCRIPT_JS, CLAUDE_STATUSLINE_SCRIPT_PS1,
        CLAUDE_STATUSLINE_SCRIPT_PY,
    };
    use parley_core::usage::{claude_quota_cache_path, read_claude_quota_cache};

    let tmp = tempfile::TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley home");
    std::fs::create_dir_all(&parley_home).unwrap();

    // 1. Verify ensure_claude_statusline_script materializes a hook file and command string.
    let cmd_str = ensure_claude_statusline_script(&parley_home).unwrap();
    assert!(!cmd_str.trim().is_empty());
    assert!(cmd_str.contains("claude-statusline-quota."));

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let t1 = now_secs + 4 * 3600;
    let w1_iso = chrono::DateTime::<chrono::Utc>::from_timestamp((now_secs + 6 * 86400) as i64, 0)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let w1_secs = now_secs + 6 * 86400;

    let run_script = |program: &str, args: &[&str], stdin_body: &str| {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {program}: {e}"));
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(stdin_body.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{program} exited non-zero: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{program} must not print garbage stdout, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    };

    let verify_runtime = |label: &str, program: &str, extra_args: &[&str], script_name: &str, script_src: &str| {
        let home = tmp.path().join(format!("home-{label}"));
        let hooks = home.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script_path = hooks.join(script_name);
        std::fs::write(&script_path, script_src).unwrap();
        let script_arg = script_path.to_string_lossy().to_string();
        let mut args: Vec<&str> = extra_args.to_vec();
        args.push(&script_arg);

        // Payload 1: five_hour `used_percentage` in 0..=100 + unix secs; seven_day `utilization` in 0..=1 + ISO timestamp.
        let p1 = serde_json::json!({
            "model": { "id": "claude-opus-4-6" },
            "rate_limits": {
                "five_hour": { "used_percentage": 23.5, "resets_at": t1 },
                "seven_day": { "utilization": 0.41, "resets_at": w1_iso }
            }
        })
        .to_string();
        run_script(program, &args, &p1);
        let c1 = read_claude_quota_cache(&home).unwrap_or_else(|| {
            panic!(
                "{label}: cache missing at {}",
                claude_quota_cache_path(&home).display()
            )
        });
        assert_eq!(c1.source, "statusline", "{label}");
        assert!((c1.five_hour.unwrap().used_percentage - 23.5).abs() < 1e-3, "{label}");
        assert_eq!(c1.five_hour.unwrap().resets_at, t1, "{label}");
        assert!((c1.seven_day.unwrap().used_percentage - 41.0).abs() < 1e-3, "{label}");
        assert_eq!(c1.seven_day.unwrap().resets_at, w1_secs, "{label}");

        // Payload 2: lower same-window five_hour with resets_at in ms -> must NOT regress, retains seven_day.
        let p2 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 10.0, "resets_at": t1 * 1000 }
            }
        })
        .to_string();
        run_script(program, &args, &p2);
        let c2 = read_claude_quota_cache(&home).unwrap();
        assert!((c2.five_hour.unwrap().used_percentage - 23.5).abs() < 1e-3, "{label}");
        assert!((c2.seven_day.unwrap().used_percentage - 41.0).abs() < 1e-3, "{label}");

        // Payload 3: higher same-window five_hour (and verify integer 1% in a new window doesn't become 100%).
        let p3 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 68.25, "resets_at": t1 }
            }
        })
        .to_string();
        run_script(program, &args, &p3);
        let c3 = read_claude_quota_cache(&home).unwrap();
        assert!((c3.five_hour.unwrap().used_percentage - 68.25).abs() < 1e-3, "{label}");
        assert!((c3.seven_day.unwrap().used_percentage - 41.0).abs() < 1e-3, "{label}");

        // Payload 4: new window with fractional used_percentage = 0.95 (MUST stay 0.95%, NEVER 95%!).
        let t_next = t1 + 5 * 3600;
        let p4 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 0.95, "resets_at": t_next }
            }
        })
        .to_string();
        run_script(program, &args, &p4);
        let c4 = read_claude_quota_cache(&home).unwrap();
        assert_eq!(c4.five_hour.unwrap().resets_at, t_next, "{label}");
        assert!(
            (c4.five_hour.unwrap().used_percentage - 0.95).abs() < 1e-3,
            "{label}: fractional used_percentage 0.95 must stay 0.95%, not 95% (got {})",
            c4.five_hour.unwrap().used_percentage
        );

        // Payload 5: same new window advances cleanly to used_percentage = 1 (1%, NOT 100%).
        let p5 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 1, "resets_at": t_next }
            }
        })
        .to_string();
        run_script(program, &args, &p5);
        let c5 = read_claude_quota_cache(&home).unwrap();
        assert_eq!(c5.five_hour.unwrap().resets_at, t_next, "{label}");
        assert!(
            (c5.five_hour.unwrap().used_percentage - 1.0).abs() < 1e-3,
            "{label}: 1% must stay 1%, not 100%"
        );

        // Payload 6: malformed stdin must fail silently (exit 0, no output, cache preserved).
        run_script(program, &args, "{not-valid-json");
        let c6 = read_claude_quota_cache(&home).unwrap();
        assert!((c6.five_hour.unwrap().used_percentage - 1.0).abs() < 1e-3, "{label}");
    };

    let mut tested_any = false;
    if let Ok(node) = which::which("node") {
        tested_any = true;
        verify_runtime(
            "node",
            &node.to_string_lossy(),
            &[],
            "claude-statusline-quota.js",
            CLAUDE_STATUSLINE_SCRIPT_JS,
        );
    }
    let py_bin = ["python3", "python"].iter().find_map(|b| {
        which::which_all(b).ok().and_then(|mut it| {
            it.find(|p| {
                !p.components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("WindowsApps"))
            })
        })
    });
    if let Some(py) = py_bin {
        tested_any = true;
        verify_runtime(
            "python",
            &py.to_string_lossy(),
            &[],
            "claude-statusline-quota.py",
            CLAUDE_STATUSLINE_SCRIPT_PY,
        );
    }
    #[cfg(windows)]
    if let Ok(ps) = which::which("powershell.exe") {
        tested_any = true;
        verify_runtime(
            "powershell",
            &ps.to_string_lossy(),
            &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"],
            "claude-statusline-quota.ps1",
            CLAUDE_STATUSLINE_SCRIPT_PS1,
        );
    }
    assert!(tested_any, "expected at least one of node/python/powershell to run statusLine tests");
}

#[test]
fn claude_trust_file_resolution_atomic_write_and_managed_settings_extras() {
    use parley_core::claude_sync::{
        claude_trust_project_key, ensure_claude_folder_trusted_at_file,
        format_python_hook_command, resolve_claude_trust_file, write_claude_runtime_settings_full,
        write_claude_runtime_settings_with_options, ClaudeManagedSettingsExtras,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let isolated_claude_home = tmp.path().join("parley-home").join("claude-home");

    // 1. Isolated mode ALWAYS resolves to <parley_claude_home>/.claude.json.
    assert_eq!(
        resolve_claude_trust_file(&isolated_claude_home, true).unwrap(),
        isolated_claude_home.join(".claude.json")
    );

    // 2. Non-isolated mode resolves to <CLAUDE_CONFIG_DIR>/.claude.json when externally set,
    //    otherwise <home_dir>/.claude.json (NEVER <home_dir>/.claude/.claude.json).
    let non_iso = resolve_claude_trust_file(&isolated_claude_home, false).unwrap();
    assert_eq!(non_iso.file_name().and_then(|s| s.to_str()), Some(".claude.json"));
    let external_cfg_dir = std::env::vars()
        .find(|(k, v)| k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") && !v.trim().is_empty())
        .map(|(_, v)| std::path::PathBuf::from(v.trim()));
    if let Some(ext) = external_cfg_dir {
        assert_eq!(non_iso, ext.join(".claude.json"));
    } else if let Some(home) = dirs::home_dir() {
        assert_eq!(non_iso, home.join(".claude.json"));
        assert_ne!(non_iso, home.join(".claude").join(".claude.json"));
    }

    // 3. ensure_claude_folder_trusted_at_file atomically updates a ~/.claude.json-style file.
    let fake_home_claude_json = tmp.path().join("user-home").join(".claude.json");
    std::fs::create_dir_all(fake_home_claude_json.parent().unwrap()).unwrap();
    std::fs::write(
        &fake_home_claude_json,
        r#"{"numStartups": 7, "oauthAccount": {"emailAddress": "dev@example.com"}}"#,
    )
    .unwrap();
    let ws = tmp.path().join("workspace-repo");
    std::fs::create_dir_all(&ws).unwrap();

    assert!(ensure_claude_folder_trusted_at_file(&fake_home_claude_json, &ws).unwrap());
    assert!(!ensure_claude_folder_trusted_at_file(&fake_home_claude_json, &ws).unwrap());
    let parsed_trust: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&fake_home_claude_json).unwrap()).unwrap();
    let key = claude_trust_project_key(&ws);
    assert_eq!(parsed_trust["numStartups"], 7);
    assert_eq!(parsed_trust["oauthAccount"]["emailAddress"], "dev@example.com");
    assert_eq!(parsed_trust["projects"][&key]["hasTrustDialogAccepted"], true);

    // Invalid JSON must be rejected rather than overwritten.
    let bad_json = tmp.path().join("bad.claude.json");
    std::fs::write(&bad_json, "{corrupt").unwrap();
    assert!(ensure_claude_folder_trusted_at_file(&bad_json, &ws).is_err());

    // 4. write_claude_runtime_settings_full merges PreToolUse, Stop, and statusLine cleanly.
    let user_settings = tmp.path().join("user-settings.json");
    std::fs::write(
        &user_settings,
        serde_json::to_string_pretty(&serde_json::json!({
            "model": "opus",
            "hooks": {
                "Stop": [{"hooks": [{"type": "command", "command": "echo user-hook-must-be-stripped"}]}]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dst_full = tmp.path().join("runtime-full.json");
    let report = write_claude_runtime_settings_full(
        &dst_full,
        &isolated_claude_home,
        Some(&user_settings),
        Some(("Bash|PowerShell", "node \"guard.js\"")),
        false,
        ClaudeManagedSettingsExtras {
            status_line_command: Some("node \"statusline.js\""),
            stop_hook_command: Some("node \"stop.js\""),
            permission_request_hook_command: Some("node \"permission.js\""),
            skip_dangerous_mode_permission_prompt: true,
        },
    )
    .unwrap();
    assert!(report.changed);
    let parsed_full: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dst_full).unwrap()).unwrap();
    assert_eq!(parsed_full["model"], "opus");
    assert_eq!(
        parsed_full["hooks"]["PreToolUse"][0]["matcher"],
        "Bash|PowerShell"
    );
    assert_eq!(
        parsed_full["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "node \"guard.js\""
    );
    assert_eq!(
        parsed_full["hooks"]["Stop"][0]["hooks"][0]["command"],
        "node \"stop.js\""
    );
    assert_eq!(
        parsed_full["hooks"]["PermissionRequest"][0]["hooks"][0]["command"],
        "node \"permission.js\""
    );
    assert_eq!(parsed_full["disableAllHooks"], false);
    assert_eq!(parsed_full["skipDangerousModePermissionPrompt"], true);
    assert_eq!(parsed_full["statusLine"]["type"], "command");
    assert_eq!(parsed_full["statusLine"]["command"], "node \"statusline.js\"");

    // 5. disableAllHooks: true in user settings suppresses statusLine, yet managed PreToolUse/Stop
    //    hooks still emit `disableAllHooks: false` so Parley's security hooks cannot be silenced.
    let disabled_user_settings = tmp.path().join("user-settings-disabled.json");
    std::fs::write(&disabled_user_settings, r#"{"disableAllHooks": true}"#).unwrap();
    let dst_disabled = tmp.path().join("runtime-disabled.json");
    write_claude_runtime_settings_full(
        &dst_disabled,
        &isolated_claude_home,
        Some(&disabled_user_settings),
        Some(("Edit|Write", "node \"guard.js\"")),
        false,
        ClaudeManagedSettingsExtras {
            status_line_command: Some("node \"statusline.js\""),
            stop_hook_command: Some("node \"stop.js\""),
            permission_request_hook_command: Some("node \"permission.js\""),
            skip_dangerous_mode_permission_prompt: false,
        },
    )
    .unwrap();
    let parsed_disabled: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dst_disabled).unwrap()).unwrap();
    assert!(parsed_disabled.get("statusLine").is_none());
    assert_eq!(parsed_disabled["disableAllHooks"], false);
    assert!(parsed_disabled.get("skipDangerousModePermissionPrompt").is_none());

    // 6. Python fallback hook command never starts AND ends with `"` (safe under cmd.exe /c).
    let py_plain = format_python_hook_command(
        std::path::Path::new("C:/Python312/python.exe"),
        std::path::Path::new("C:/Users/demo user/hooks/claude-statusline-quota.py"),
    );
    assert!(!(py_plain.starts_with('"') && py_plain.ends_with('"')));
    let py_spaced = format_python_hook_command(
        std::path::Path::new("C:/Program Files/Python312/python.exe"),
        std::path::Path::new("C:/Users/demo user/hooks/claude-statusline-quota.py"),
    );
    assert!(!(py_spaced.starts_with('"') && py_spaced.ends_with('"')));
    assert!(py_spaced.contains("C:/Program Files/Python312/python.exe"));

    // 7. write_claude_runtime_settings_with_options remains backward-compatible (no statusLine / Stop).
    let dst_legacy = tmp.path().join("runtime-legacy.json");
    write_claude_runtime_settings_with_options(
        &dst_legacy,
        &isolated_claude_home,
        Some(&user_settings),
        None,
        false,
    )
    .unwrap();
    let parsed_legacy: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&dst_legacy).unwrap()).unwrap();
    assert!(parsed_legacy.get("statusLine").is_none());
    assert!(parsed_legacy["hooks"].as_object().unwrap().is_empty());
}

#[test]
fn engine_sync_claude_quota_from_cache_feeds_events_and_clears_on_home_switch() {
    use std::collections::HashMap;
    use parley_core::config::ParleyConfig;
    use parley_core::engine::ParleyEngine;
    use parley_core::models::GlobalSettingsUpdate;
    use parley_core::usage::{
        claude_quota_cache_path_for_mode, write_claude_quota_cache, ClaudeQuotaCache,
        ClaudeQuotaWindowCache,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let cfg = ParleyConfig::new(parley_home.clone());
    let engine = ParleyEngine::with_runners(cfg, HashMap::new()).unwrap();

    // No cache yet -> sync returns None.
    assert!(engine.sync_claude_quota_from_cache().is_none());

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let t1 = now_secs + 4 * 3600;
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 92.5,
                resets_at: t1,
                ..Default::default()
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();

    let mut rx = engine.events().subscribe();
    let synced = engine.sync_claude_quota_from_cache().expect("synced observation");
    assert!((synced.five_hour_end - 0.925).abs() < 1e-6);
    assert_eq!(synced.resets_at, t1);

    let ev = rx.try_recv().expect("claude.quota event emitted");
    assert_eq!(ev.event_type, "claude.quota");
    assert!((ev.payload["five_hour_end"].as_f64().unwrap() - 0.925).abs() < 1e-6);

    // Calling again with unchanged cache returns the same observation without re-emitting.
    let synced_again = engine.sync_claude_quota_from_cache().unwrap();
    assert_eq!(synced_again.resets_at, t1);
    assert!(rx.try_recv().is_err());

    // Switching isolate_claude_home / claude_execution_mode clears cached quota and persists cleanly.
    assert_eq!(
        engine.settings().claude_execution_mode,
        parley_core::config::ClaudeExecutionMode::InteractivePty
    );
    assert!(claude_quota_cache_path_for_mode(&parley_home, false).is_file());
    let mut upd = GlobalSettingsUpdate::default();
    upd.isolate_claude_home = Some(true);
    upd.claude_execution_mode = Some(parley_core::config::ClaudeExecutionMode::HeadlessPrint);
    upd.claude_auto_relay_max_rounds = Some(99);
    let snap = engine.update_settings(upd).unwrap();
    assert!(!claude_quota_cache_path_for_mode(&parley_home, false).exists());
    assert!(!claude_quota_cache_path_for_mode(&parley_home, true).exists());
    assert_eq!(
        snap.claude_execution_mode,
        parley_core::config::ClaudeExecutionMode::HeadlessPrint
    );
    assert_eq!(snap.claude_auto_relay_max_rounds, 20);
    assert_eq!(engine.settings().claude_auto_relay_max_rounds, 20);
}

#[tokio::test]
async fn engine_active_claude_pty_snapshots_and_settings_switch_trigger_runner_shutdown() {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use parley_core::config::{ClaudeExecutionMode, ParleyConfig};
    use parley_core::engine::ParleyEngine;
    use parley_core::error::Result;
    use parley_core::models::{CleanupResult, GlobalSettingsUpdate, Vendor, VendorDiagnostic};
    use parley_core::runners::claude_pty::ClaudePtySnapshot;
    use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};

    struct SpyClaudeRunner {
        shutdown_calls: Arc<AtomicUsize>,
    }

    impl VendorRunner for SpyClaudeRunner {
        fn vendor(&self) -> Vendor {
            Vendor::Claude
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: Vendor::Claude,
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
                isolated_from_ide: None,
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, _req: &TurnRequest) -> Result<TurnResult> {
            Ok(TurnResult::default())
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
        fn active_pty_snapshots(&self) -> Vec<ClaudePtySnapshot> {
            vec![ClaudePtySnapshot {
                session_id: "11111111-2222-3333-4444-555555555555".to_string(),
                cwd: "D:/demo".to_string(),
                model: "opus".to_string(),
                alive: true,
                screen_lines: vec!["claude ready".to_string()],
                updated_at: "2026-12-15T12:00:00Z".to_string(),
            }]
        }
        fn shutdown(&self) {
            self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    let shutdown_calls = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(SpyClaudeRunner {
            shutdown_calls: shutdown_calls.clone(),
        }),
    );
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();

    // 1. active_claude_pty_snapshots delegates cleanly through VendorRunner -> ClaudeRunner.
    let snaps = engine.active_claude_pty_snapshots();
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].session_id, "11111111-2222-3333-4444-555555555555");
    assert_eq!(snaps[0].screen_lines, vec!["claude ready"]);

    // 2. Switching claude_execution_mode away from InteractivePty triggers runner.shutdown().
    engine
        .update_settings(GlobalSettingsUpdate {
            claude_execution_mode: Some(ClaudeExecutionMode::HeadlessPrint),
            ..Default::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while shutdown_calls.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(shutdown_calls.load(Ordering::SeqCst), 1);

    // 3. Switching isolate_claude_home also triggers runner.shutdown().
    engine
        .update_settings(GlobalSettingsUpdate {
            isolate_claude_home: Some(true),
            ..Default::default()
        })
        .unwrap();
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while shutdown_calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline2 {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(shutdown_calls.load(Ordering::SeqCst), 2);

    // 4. Engine shutdown calls runner.shutdown() cleanly as well.
    engine.shutdown().await;
    assert_eq!(shutdown_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn non_room_claude_consult_respects_global_semaphore_and_preserves_interactive_pty_quota() {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use parley_core::config::ParleyConfig;
    use parley_core::engine::ParleyEngine;
    use parley_core::error::Result;
    use parley_core::git_ops::run_git;
    use parley_core::models::{
        CleanupResult, ConsultRequest, JobStatus, Vendor, VendorDiagnostic, WaitMode, WaitRequest,
    };
    use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};
    use parley_core::usage::{
        write_claude_quota_cache, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    struct SerialSpyRunner {
        started: Arc<AtomicUsize>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    impl VendorRunner for SerialSpyRunner {
        fn vendor(&self) -> Vendor {
            Vendor::Claude
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: Vendor::Claude,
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
                isolated_from_ide: None,
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, _req: &TurnRequest) -> Result<TurnResult> {
            self.started.fetch_add(1, Ordering::SeqCst);
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(40));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(TurnResult {
                ok: true,
                exit_code: 0,
                raw_text: "consult ok".to_string(),
                quota: None,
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

    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-b", "main"], true).unwrap();
    run_git(&repo, &["config", "user.email", "test@example.com"], true).unwrap();
    run_git(&repo, &["config", "user.name", "Test"], true).unwrap();
    std::fs::write(repo.join("README.md"), "hello\n").unwrap();
    run_git(&repo, &["add", "."], true).unwrap();
    run_git(&repo, &["commit", "-m", "init"], true).unwrap();

    let parley_home = tmp.path().join("parley-home");
    let cfg = ParleyConfig::new(parley_home.clone());
    let started = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(SerialSpyRunner {
            started: started.clone(),
            active: active.clone(),
            max_active: max_active.clone(),
        }),
    );
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();

    // Seed a valid current-window statusLine reading in InteractivePty mode.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let resets_at = now_secs + 4 * 3600;
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 93.0,
                resets_at,
                ..Default::default()
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let seeded = engine.sync_claude_quota_from_cache().unwrap();
    assert!((seeded.five_hour_end - 0.93).abs() < 1e-6);

    // Hold all global Claude semaphore permits (simulating full concurrency across room turns).
    let held = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(
            parley_core::rooms::orchestrator::MAX_CONCURRENT_CLAUDE_EXECUTIONS as u32,
        )
        .unwrap();
    let sub = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "check architecture".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: None,
        })
        .await
        .unwrap();
    let job_id = sub.job_ids[0].clone();

    // While the semaphore is held, the consult job MUST wait and never enter run_turn.
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(started.load(Ordering::SeqCst), 0, "consult must wait for global Claude semaphore");

    // Release the semaphore -> consult runs cleanly and completes.
    drop(held);
    let wait = engine
        .wait_for_jobs(WaitRequest {
            job_ids: vec![job_id.clone()],
            mode: WaitMode::All,
            timeout_sec: 10.0,
        })
        .await
        .unwrap();
    assert!(wait.done);
    assert_eq!(wait.jobs[0].status, JobStatus::Completed);
    assert_eq!(started.load(Ordering::SeqCst), 1);
    assert_eq!(max_active.load(Ordering::SeqCst), 1);

    // Even though the turn returned `quota: None, ok: true`, InteractivePty mode MUST NOT wipe
    // the valid current-window statusLine quota reading!
    let mut rx = engine.events().subscribe();
    let still_there = engine.sync_claude_quota_from_cache().unwrap();
    assert!((still_there.five_hour_end - 0.93).abs() < 1e-6);
    assert!(
        rx.try_recv().is_err(),
        "in-memory quota must still hold 0.93 so sync_claude_quota_from_cache is a no-op"
    );

    // Cancelling a consult waiting on the semaphore unblocks promptly with Cancelled status.
    let held2 = engine
        .claude_exec_semaphore()
        .try_acquire_many_owned(
            parley_core::rooms::orchestrator::MAX_CONCURRENT_CLAUDE_EXECUTIONS as u32,
        )
        .unwrap();
    let sub2 = engine
        .submit_consult(ConsultRequest {
            vendors: vec![Vendor::Claude],
            repo_path: repo.to_string_lossy().to_string(),
            question: "cancel while waiting".to_string(),
            user_verbatim: String::new(),
            files: Vec::new(),
            model_overrides: Default::default(),
            timeout_sec: None,
        })
        .await
        .unwrap();
    let job2_id = sub2.job_ids[0].clone();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(started.load(Ordering::SeqCst), 1);
    let _ = engine.cancel_job(&job2_id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut cancelled_ok = false;
    while Instant::now() < deadline {
        let d = engine.get_job_detail(&job2_id, 5).unwrap();
        if d.job.status == JobStatus::Cancelled {
            cancelled_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cancelled_ok, "consult waiting on Claude semaphore must cancel promptly");
    assert_eq!(started.load(Ordering::SeqCst), 1, "cancelled consult must never invoke run_turn");
    drop(held2);
    engine.shutdown().await;
}

#[test]
fn model_catalog_throttles_claude_live_probe_when_disk_cache_is_fresh() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, RwLock};

    use parley_core::config::ParleyConfig;
    use parley_core::model_catalog::{
        CatalogSource, ModelCatalogManager, ModelCatalogSnapshot, VendorModelCatalog,
        VendorModelOption, CLAUDE_LIVE_PROBE_TTL_SEC,
    };
    use parley_core::models::Vendor;

    assert_eq!(CLAUDE_LIVE_PROBE_TTL_SEC, 24 * 60 * 60);

    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = true;
    cfg.ensure_dirs().unwrap();

    let cache_path = cfg.data_dir().join("model-catalog-cache.json");
    let make_snap = |fetched_at: String, source: CatalogSource| ModelCatalogSnapshot {
        vendors: BTreeMap::from([(
            "claude".to_string(),
            VendorModelCatalog {
                vendor: Vendor::Claude,
                source,
                fetched_at,
                default_model: "Opus 5.5".to_string(),
                default_effort: "high".to_string(),
                models: vec![VendorModelOption {
                    id: "opus".to_string(),
                    label: "Opus 5.5".to_string(),
                    resolved_id: Some("claude-opus-5-5".to_string()),
                    description: "Cached".to_string(),
                    efforts: vec!["low".to_string(), "high".to_string()],
                    default_effort: Some("high".to_string()),
                    is_default: true,
                    overflow: false,
                    effort_model_ids: BTreeMap::new(),
                    context_window: None,
                }],
                error: String::new(),
            },
        )]),
    };

    // 1. Fresh persisted disk catalog (< 24h) skips probe_claude_live completely on cold startup.
    let fresh_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    std::fs::write(
        &cache_path,
        serde_json::to_string_pretty(&make_snap(fresh_iso, CatalogSource::LiveCli)).unwrap(),
    )
    .unwrap();
    let mgr = ModelCatalogManager::new(Arc::new(RwLock::new(cfg.clone())));
    assert!(mgr.has_fresh_claude_disk_cache(None));
    let (cat, refreshed) = mgr.refresh_vendor_with_status(Vendor::Claude, false, None);
    assert!(!refreshed, "fresh 24h disk cache must prevent spawning probe_claude_live");
    assert_eq!(cat.source, CatalogSource::LocalCache);
    assert!(cat.error.is_empty());
    assert_eq!(cat.models.len(), 1);
    assert_eq!(cat.models[0].id, "opus");

    // 2. Stale (> 24h) disk catalog is NOT considered fresh.
    let stale_iso = (chrono::Utc::now() - chrono::Duration::hours(25))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    std::fs::write(
        &cache_path,
        serde_json::to_string_pretty(&make_snap(stale_iso, CatalogSource::LiveCli)).unwrap(),
    )
    .unwrap();
    let mgr_stale = ModelCatalogManager::new(Arc::new(RwLock::new(cfg.clone())));
    assert!(!mgr_stale.has_fresh_claude_disk_cache(None));

    // 3. Fallback-only cache is NOT treated as a fresh live cache.
    let fresh_iso2 = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    std::fs::write(
        &cache_path,
        serde_json::to_string_pretty(&make_snap(fresh_iso2, CatalogSource::Fallback)).unwrap(),
    )
    .unwrap();
    let mgr_fallback = ModelCatalogManager::new(Arc::new(RwLock::new(cfg)));
    assert!(!mgr_fallback.has_fresh_claude_disk_cache(None));
}

// ---------------------------------------------------------------------------
// Audit #52 / #50 / #51 Regression Tests
// ---------------------------------------------------------------------------

#[test]
fn claude_quota_jitter_tolerance_and_per_window_observed_at_across_usage_and_scripts() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use parley_core::claude_sync::{
        CLAUDE_STATUSLINE_SCRIPT_JS, CLAUDE_STATUSLINE_SCRIPT_PS1, CLAUDE_STATUSLINE_SCRIPT_PY,
    };
    use parley_core::usage::{
        claude_quota_cache_path, fetch_claude_usage_from_home, quota_observation_from_claude_cache,
        read_claude_quota_cache, write_claude_quota_cache, ClaudeQuotaCache,
        ClaudeQuotaWindowCache,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // 1. usage.rs: ±120s resets_at jitter stays in the same window (never drops 95% on -30s jitter
    //    and never rolls back to 40% on +30s jitter); >120s rolls over cleanly.
    let home = tmp.path().join("usage-jitter");
    let t_base = now_secs + 3 * 3600;
    write_claude_quota_cache(
        &home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 20.0,
                resets_at: t_base + 30,
                observed_at: now_secs,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();

    // -30s jitter with higher 95% reading MUST be accepted as same window, keeping max(resets_at).
    write_claude_quota_cache(
        &home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:01:00Z".to_string(),
            observed_at: now_secs + 10,
            source: "turn_telemetry".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 95.0,
                resets_at: t_base,
                observed_at: now_secs + 10,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let c = read_claude_quota_cache(&home).unwrap();
    assert!((c.five_hour.unwrap().used_percentage - 95.0).abs() < 1e-6);
    assert_eq!(c.five_hour.unwrap().resets_at, t_base + 30);
    assert_eq!(c.five_hour.unwrap().observed_at, now_secs + 10);

    // +30s jitter (within 120s of t_base + 30) with lower 40% MUST NOT regress to 40% and MUST NOT
    // advance five_hour.observed_at!
    write_claude_quota_cache(
        &home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:02:00Z".to_string(),
            observed_at: now_secs + 50,
            source: "turn_telemetry".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 40.0,
                resets_at: t_base + 60,
                observed_at: now_secs + 50,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let c2 = read_claude_quota_cache(&home).unwrap();
    assert!((c2.five_hour.unwrap().used_percentage - 95.0).abs() < 1e-6);
    assert_eq!(c2.five_hour.unwrap().resets_at, t_base + 60);
    assert_eq!(
        c2.five_hour.unwrap().observed_at,
        now_secs + 10,
        "non-increasing jitter reading must not slide observed_at forward"
    );

    // >120s future resets_at triggers clean window rollover.
    write_claude_quota_cache(
        &home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T17:05:00Z".to_string(),
            observed_at: now_secs + 100,
            source: "statusline".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 12.0,
                resets_at: t_base + 60 + 300,
                observed_at: now_secs + 100,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let c3 = read_claude_quota_cache(&home).unwrap();
    assert!((c3.five_hour.unwrap().used_percentage - 12.0).abs() < 1e-6);
    assert_eq!(c3.five_hour.unwrap().resets_at, t_base + 360);

    // 2. usage.rs: per-window observed_at prevents infinite lockout when resets_at == 0.
    let home_obs = tmp.path().join("usage-per-win-obs");
    let t_old = now_secs - 4 * 3600;
    write_claude_quota_cache(
        &home_obs,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T08:00:00Z".to_string(),
            observed_at: t_old,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 95.0,
                resets_at: 0,
                observed_at: t_old,
            }),
            seven_day: Some(ClaudeQuotaWindowCache {
                used_percentage: 10.0,
                resets_at: now_secs + 5 * 86400,
                observed_at: t_old,
            }),
            ..Default::default()
        },
    )
    .unwrap();

    // Updating ONLY seven_day or sending equal/lower five_hour MUST NOT slide five_hour.observed_at!
    write_claude_quota_cache(
        &home_obs,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: String::new(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 95.0,
                resets_at: 0,
                observed_at: now_secs,
            }),
            seven_day: Some(ClaudeQuotaWindowCache {
                used_percentage: 25.0,
                resets_at: now_secs + 5 * 86400,
                observed_at: now_secs,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    let c_obs = read_claude_quota_cache(&home_obs).unwrap();
    assert_eq!(
        c_obs.five_hour.unwrap().observed_at,
        t_old,
        "equal five_hour and seven_day increase must NOT advance five_hour.observed_at"
    );
    assert_eq!(c_obs.seven_day.unwrap().observed_at, now_secs);

    // Once five_hour's own observed_at is >5h old, it expires even if seven_day updated just now!
    let expired_obs = now_secs - 5 * 3600 - 10;
    let home_exp = tmp.path().join("usage-per-win-exp");
    std::fs::create_dir_all(home_exp.join("data")).unwrap();
    std::fs::write(
        claude_quota_cache_path(&home_exp),
        serde_json::to_string_pretty(&ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 95.0,
                resets_at: 0,
                observed_at: expired_obs,
            }),
            seven_day: Some(ClaudeQuotaWindowCache {
                used_percentage: 25.0,
                resets_at: now_secs + 5 * 86400,
                observed_at: now_secs,
            }),
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    assert!(
        quota_observation_from_claude_cache(&home_exp).is_none(),
        "five_hour with resets_at=0 and expired per-window observed_at must expire despite fresh seven_day"
    );
    let snap = fetch_claude_usage_from_home(&home_exp, None);
    assert!(snap.available);
    assert_eq!(snap.windows.len(), 1);
    assert_eq!(snap.windows[0].label, "weekly");

    // 3. Verify ±120s jitter, skip-rewrite on unchanged reading, and edge-case parsing across
    //    real JS / PY / PS1 runtimes (including genuinely console-less FreeConsole() PS1!).
    assert!(
        !CLAUDE_STATUSLINE_SCRIPT_PS1.contains("[Console]::InputEncoding"),
        "PS1 statusLine script must never touch [Console]::InputEncoding (crashes without a console)"
    );
    let run_script = |program: &str, args: &[&str], stdin_body: &str| {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {program}: {e}"));
        {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(stdin_body.as_bytes()).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{program} exited non-zero: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{program} stdout must be empty, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    };

    let verify_script_fixes = |label: &str,
                               program: &str,
                               extra_args: &[&str],
                               script_name: &str,
                               script_src: &str| {
        let home = tmp.path().join(format!("script-{label}"));
        let hooks = home.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script_path = hooks.join(script_name);
        std::fs::write(&script_path, script_src).unwrap();
        let script_arg = script_path.to_string_lossy().to_string();
        let mut args: Vec<&str> = extra_args.to_vec();
        args.push(&script_arg);

        // Seed 20% at t_base + 45.
        let p1 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 20.0, "resets_at": t_base + 45 }
            }
        })
        .to_string();
        run_script(program, &args, &p1);
        let c1 = read_claude_quota_cache(&home).unwrap_or_else(|| {
            panic!("{label}: cache not written");
        });
        assert!((c1.five_hour.unwrap().used_percentage - 20.0).abs() < 1e-3, "{label}");
        assert_eq!(c1.five_hour.unwrap().resets_at, t_base + 45, "{label}");
        assert!(c1.five_hour.unwrap().observed_at > 0, "{label}");

        // -45s jitter with 95% -> accepted as same window, max(resets_at) = t_base + 45!
        let p2 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 95.0, "resets_at": t_base }
            }
        })
        .to_string();
        run_script(program, &args, &p2);
        let c2 = read_claude_quota_cache(&home).unwrap();
        assert!((c2.five_hour.unwrap().used_percentage - 95.0).abs() < 1e-3, "{label}");
        assert_eq!(c2.five_hour.unwrap().resets_at, t_base + 45, "{label}");

        // +30s jitter with lower 35% -> stays 95%, does NOT roll over!
        let p3 = serde_json::json!({
            "rate_limits": {
                "five_hour": { "used_percentage": 35.0, "resets_at": t_base + 75 }
            }
        })
        .to_string();
        run_script(program, &args, &p3);
        let c3 = read_claude_quota_cache(&home).unwrap();
        assert!((c3.five_hour.unwrap().used_percentage - 95.0).abs() < 1e-3, "{label}");
        assert_eq!(c3.five_hour.unwrap().resets_at, t_base + 75, "{label}");

        // Unchanged reading -> script must NOT rewrite the cache file (mtime/bytes unchanged).
        let cache_file = claude_quota_cache_path(&home);
        let before_raw = std::fs::read_to_string(&cache_file).unwrap();
        let before_mtime = std::fs::metadata(&cache_file).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));
        run_script(program, &args, &p3);
        let after_mtime = std::fs::metadata(&cache_file).unwrap().modified().unwrap();
        let after_raw = std::fs::read_to_string(&cache_file).unwrap();
        assert_eq!(
            before_mtime, after_mtime,
            "{label}: unchanged statusLine tick must skip rewriting cache file"
        );
        assert_eq!(before_raw, after_raw, "{label}");

        // Edge-case payload: explicit null used_percentage, non-numeric used_percentage falling
        // through to utilization, NaN/Infinity string in resets_at & utilization must not crash.
        let p_edge = serde_json::json!({
            "rate_limits": {
                "five_hour": {
                    "used_percentage": "not-a-number",
                    "utilization": 0.97,
                    "resets_at": "Infinity"
                },
                "seven_day": {
                    "used_percentage": null,
                    "usedPercentage": 55.5,
                    "resets_at": null,
                    "resetsAt": now_secs + 4 * 86400
                }
            }
        })
        .to_string();
        run_script(program, &args, &p_edge);
        let c_edge = read_claude_quota_cache(&home).unwrap();
        assert!(
            (c_edge.five_hour.unwrap().used_percentage - 97.0).abs() < 1e-3,
            "{label}: non-numeric used_percentage must fall through to utilization=0.97"
        );
        assert_eq!(
            c_edge.five_hour.unwrap().resets_at,
            t_base + 75,
            "{label}: Infinity resets_at -> 0 must preserve active resets_at"
        );
        assert!(
            (c_edge.seven_day.unwrap().used_percentage - 55.5).abs() < 1e-3,
            "{label}: null used_percentage must fall back to usedPercentage"
        );
        assert_eq!(
            c_edge.seven_day.unwrap().resets_at,
            now_secs + 4 * 86400,
            "{label}: null resets_at must fall back to resetsAt"
        );
    };

    if let Ok(node) = which::which("node") {
        verify_script_fixes(
            "node",
            &node.to_string_lossy(),
            &[],
            "claude-statusline-quota.js",
            CLAUDE_STATUSLINE_SCRIPT_JS,
        );
    }
    let py_bin = ["python3", "python"].iter().find_map(|b| {
        which::which_all(b).ok().and_then(|mut it| {
            it.find(|p| {
                !p.components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("WindowsApps"))
            })
        })
    });
    if let Some(py) = py_bin {
        verify_script_fixes(
            "python",
            &py.to_string_lossy(),
            &[],
            "claude-statusline-quota.py",
            CLAUDE_STATUSLINE_SCRIPT_PY,
        );
    }
    #[cfg(windows)]
    if let Ok(ps) = which::which("powershell.exe") {
        // Prepend FreeConsole() so the PowerShell process genuinely has NO console handle
        // (matching `#![windows_subsystem = "windows"]` release GUI builds where touching
        // `[Console]::InputEncoding` throws `The handle is invalid`).
        let no_console_ps1 = format!(
            "Add-Type -TypeDefinition 'using System.Runtime.InteropServices; public class ParleyNoCon {{ [DllImport(\"kernel32.dll\")] public static extern bool FreeConsole(); }}'\n[void][ParleyNoCon]::FreeConsole()\n{}",
            CLAUDE_STATUSLINE_SCRIPT_PS1
        );
        verify_script_fixes(
            "powershell-noconsole",
            &ps.to_string_lossy(),
            &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"],
            "claude-statusline-quota.ps1",
            &no_console_ps1,
        );
    }
}

#[test]
fn claude_trust_file_safety_lock_zero_byte_refusal_case_matching_and_cmd_python_exec() {
    use parley_core::claude_sync::{
        claude_trust_project_key, ensure_claude_folder_trusted_at_file, format_python_hook_command,
        inspect_claude_user_settings, user_claude_hooks_disabled,
        write_claude_runtime_settings_full, ClaudeManagedSettingsExtras,
    };
    use parley_core::config::ParleyConfig;

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = tmp.path().join("MyRepo");
    std::fs::create_dir_all(&ws).unwrap();

    // 1. Existing 0-byte .claude.json MUST be refused (never overwritten with bare `{}`).
    let zero_file = tmp.path().join("zero.claude.json");
    std::fs::write(&zero_file, "").unwrap();
    let err = ensure_claude_folder_trusted_at_file(&zero_file, &ws).unwrap_err();
    assert!(
        err.to_string().to_ascii_lowercase().contains("0-byte")
            || err.to_string().to_ascii_lowercase().contains("empty"),
        "expected 0-byte refusal, got: {err}"
    );
    assert_eq!(std::fs::metadata(&zero_file).unwrap().len(), 0);

    // 2. Active cross-process lockfile blocks mutation cleanly without corrupting target.
    let locked_file = tmp.path().join("locked.claude.json");
    std::fs::write(&locked_file, r#"{"numStartups": 42}"#).unwrap();
    let lockfile = tmp.path().join("locked.claude.json.parley.lock");
    std::fs::write(&lockfile, "pid=999999\n").unwrap();
    assert!(ensure_claude_folder_trusted_at_file(&locked_file, &ws).is_err());
    assert_eq!(
        std::fs::read_to_string(&locked_file).unwrap(),
        r#"{"numStartups": 42}"#
    );
    std::fs::remove_file(&lockfile).unwrap();
    assert!(ensure_claude_folder_trusted_at_file(&locked_file, &ws).unwrap());
    assert!(!lockfile.exists(), "lockfile must be cleaned up on drop");

    // 3. Drive-letter uppercasing when canonicalize fails + Windows case-insensitive key reuse.
    #[cfg(windows)]
    {
        let missing_key = claude_trust_project_key(std::path::Path::new(
            r"d:\nonexistent_dir_xyz\sub\..\repo\",
        ));
        assert_eq!(missing_key, "D:/nonexistent_dir_xyz/repo");

        let ci_file = tmp.path().join("ci.claude.json");
        let canonical_key = claude_trust_project_key(&ws);
        let lower_key = canonical_key.to_ascii_lowercase();
        std::fs::write(
            &ci_file,
            serde_json::to_string_pretty(&serde_json::json!({
                "projects": {
                    &lower_key: {
                        "hasTrustDialogAccepted": false,
                        "allowedTools": ["Read"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(ensure_claude_folder_trusted_at_file(&ci_file, &ws).unwrap());
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ci_file).unwrap()).unwrap();
        let projects = parsed["projects"].as_object().unwrap();
        assert_eq!(
            projects.len(),
            1,
            "Windows case-insensitive matching must reuse existing entry without duplicates: {projects:?}"
        );
        assert_eq!(projects[&lower_key]["hasTrustDialogAccepted"], true);
        assert_eq!(projects[&lower_key]["allowedTools"][0], "Read");

        // NTFS junction pre-trusts BOTH canonical target path and lexical junction path.
        let j_target = tmp.path().join("real-target-dir");
        let j_link = tmp.path().join("junction-link-dir");
        std::fs::create_dir_all(&j_target).unwrap();
        let mk = std::process::Command::new("cmd.exe")
            .args([
                "/c",
                "mklink",
                "/J",
                &j_link.to_string_lossy(),
                &j_target.to_string_lossy(),
            ])
            .output();
        if let Ok(out) = mk {
            if out.status.success() {
                let j_file = tmp.path().join("junction.claude.json");
                assert!(ensure_claude_folder_trusted_at_file(&j_file, &j_link).unwrap());
                let j_parsed: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(&j_file).unwrap()).unwrap();
                let j_projects = j_parsed["projects"].as_object().unwrap();
                let target_key = claude_trust_project_key(&j_target);
                let link_posix = parley_core::config::to_posix_string(&j_link);
                assert!(
                    j_projects
                        .iter()
                        .any(|(k, v)| k.eq_ignore_ascii_case(&target_key)
                            && v["hasTrustDialogAccepted"] == true),
                    "junction pre-trust must include canonical target key `{target_key}`: {j_projects:?}"
                );
                assert!(
                    j_projects
                        .iter()
                        .any(|(k, v)| k.eq_ignore_ascii_case(&link_posix)
                            && v["hasTrustDialogAccepted"] == true),
                    "junction pre-trust must also include lexical junction key `{link_posix}`: {j_projects:?}"
                );
            }
        }
    }

    // 4. disableAllHooks inspection & enabledPlugins suppression when managed hooks exist.
    let user_settings = tmp.path().join("user-disabled.json");
    std::fs::write(
        &user_settings,
        r#"{"disableAllHooks": true, "enabledPlugins": {"my-plugin": true}}"#,
    )
    .unwrap();
    let meta = inspect_claude_user_settings(Some(&user_settings));
    assert!(meta.disable_all_hooks);
    let iso_cfg = {
        let mut c = ParleyConfig::new(tmp.path().join("ph"));
        c.isolate_claude_home = true;
        c
    };
    assert!(!user_claude_hooks_disabled(&iso_cfg));
    let rt_dst = tmp.path().join("rt-disabled-plugins.json");
    write_claude_runtime_settings_full(
        &rt_dst,
        &tmp.path().join("claude-home"),
        Some(&user_settings),
        Some(("Edit|Write", "node \"guard.js\"")),
        true,
        ClaudeManagedSettingsExtras::default(),
    )
    .unwrap();
    let rt_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&rt_dst).unwrap()).unwrap();
    assert_eq!(rt_val["disableAllHooks"], false);
    assert!(
        rt_val.get("enabledPlugins").is_none(),
        "enabledPlugins must not be copied when disableAllHooks=true and managed hooks force disableAllHooks=false"
    );

    // 5. format_python_hook_command executes cleanly under real Windows `cmd.exe /c` when both
    //    the Python binary path and script path contain spaces / metacharacters.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let spaced_dir = tmp.path().join("dir with space & (1)");
        std::fs::create_dir_all(&spaced_dir).unwrap();
        let script = spaced_dir.join("echo script.py");
        std::fs::write(&script, "print('CMD_OK')\n").unwrap();

        let py_real = ["python3", "python"].iter().find_map(|b| {
            which::which_all(b).ok().and_then(|mut it| {
                it.find(|p| {
                    !p.components()
                        .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("WindowsApps"))
                })
            })
        });
        if let Some(py) = py_real {
            let shim_cmd = spaced_dir.join("py launcher.cmd");
            std::fs::write(
                &shim_cmd,
                format!("@echo off\r\n\"{}\" %*\r\n", py.display()),
            )
            .unwrap();
            let cmd_line = format_python_hook_command(&shim_cmd, &script);
            let out = std::process::Command::new("cmd.exe")
                .raw_arg(format!("/c {cmd_line}"))
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "cmd.exe /c `{cmd_line}` failed: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                String::from_utf8_lossy(&out.stdout).contains("CMD_OK"),
                "expected CMD_OK from `{cmd_line}`, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        // Metacharacters without spaces (e.g. `a&b`) must also be quoted / handled safely.
        let meta_cmd = format_python_hook_command(
            std::path::Path::new("C:/Python(312)&test/python.exe"),
            std::path::Path::new("C:/Users/demo user/script.py"),
        );
        assert!(
            meta_cmd.starts_with("call \"") || meta_cmd.starts_with('"'),
            "metacharacter python path must be quoted safely: {meta_cmd}"
        );
    }
}

#[tokio::test]
async fn engine_quota_epoch_rejection_api_key_cache_clear_auto_relay_pauses_and_local_usage() {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use parley_core::config::{ClaudeExecutionMode, ParleyConfig};
    use parley_core::engine::ParleyEngine;
    use parley_core::error::Result;
    use parley_core::models::{
        AutoRelayCapPauseState, CleanupResult, GlobalSettingsUpdate, Vendor, VendorDiagnostic,
    };
    use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};
    use parley_core::usage::{
        claude_quota_cache_path_for_mode, write_claude_quota_cache, ClaudeQuotaCache,
        ClaudeQuotaWindowCache,
    };

    struct DetectCountRunner {
        detect_calls: Arc<AtomicUsize>,
    }

    impl VendorRunner for DetectCountRunner {
        fn vendor(&self) -> Vendor {
            Vendor::Claude
        }
        fn detect(&self) -> VendorDiagnostic {
            self.detect_calls.fetch_add(1, Ordering::SeqCst);
            VendorDiagnostic {
                vendor: Vendor::Claude,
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
                isolated_from_ide: None,
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, _req: &TurnRequest) -> Result<TurnResult> {
            Ok(TurnResult::default())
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

    let tmp = tempfile::TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let cfg = ParleyConfig::new(parley_home.clone());
    let detect_calls = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(DetectCountRunner {
            detect_calls: detect_calls.clone(),
        }),
    );
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();

    // 1. startup() and doctor() write claude-runtime-settings.json WITH statusLine attached.
    let rt_path = parley_home.join("hooks").join("claude-runtime-settings.json");
    assert!(rt_path.is_file(), "startup() must write claude-runtime-settings.json");
    let _ = engine.doctor().unwrap();
    let rt_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&rt_path).unwrap()).unwrap();
    if !parley_core::claude_sync::user_claude_hooks_disabled(&engine.config_snapshot()) {
        assert!(
            rt_json.get("statusLine").is_some(),
            "startup()/doctor() must attach statusLine to claude-runtime-settings.json: {rt_json}"
        );
    }

    // 2. auto_relay_cap_pauses lifecycle + clear on quota_pause dismiss.
    let mut rx = engine.events().subscribe();
    engine.set_auto_relay_cap_pause(AutoRelayCapPauseState {
        room_id: "rm_cap_1".to_string(),
        rounds: 3,
        cap: 3,
        write: true,
    });
    assert_eq!(engine.auto_relay_cap_pauses().len(), 1);
    assert_eq!(engine.auto_relay_cap_pauses()["rm_cap_1"].rounds, 3);

    engine.dismiss_auto_relay_cap_pause("rm_cap_1");
    assert!(engine.auto_relay_cap_pauses().is_empty());
    let ev = rx.try_recv().expect("room.auto_relay_cap.cleared event");
    assert_eq!(ev.event_type, "room.auto_relay_cap.cleared");
    assert_eq!(ev.payload["room_id"], "rm_cap_1");

    // clear_quota_pause / dismiss_quota_pause also clears any superseded auto_relay_cap_pause.
    engine.set_auto_relay_cap_pause(AutoRelayCapPauseState {
        room_id: "rm_cap_2".to_string(),
        rounds: 2,
        cap: 2,
        write: false,
    });
    engine.dismiss_quota_pause("rm_cap_2");
    assert!(engine.auto_relay_cap_pauses().is_empty());
    let ev2 = rx.try_recv().expect("room.auto_relay_cap.cleared via dismiss_quota_pause");
    assert_eq!(ev2.event_type, "room.auto_relay_cap.cleared");
    assert_eq!(ev2.payload["room_id"], "rm_cap_2");

    // 3. usage_local_refresh reads local Claude cache immediately without spawning `agy usage`.
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Max".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 72.0,
                resets_at: now_secs + 3600,
                observed_at: now_secs,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let local_snap = engine.usage_local_refresh(None, true).unwrap();
    assert!(local_snap.claude.available);
    assert_eq!(local_snap.claude.status, "ok");
    assert!((local_snap.claude.windows[0].remaining_pct - 28.0).abs() < 1e-6);
    assert!(
        !local_snap.agy.available && local_snap.agy.error.is_empty(),
        "usage_local_refresh must reuse cached agy (empty on cold start) without spawning agy usage"
    );

    // 4. Switching isolate_claude_home bumps claude_config_epoch, deletes cache, emits
    //    `claude.quota { "cleared": true }`, and invalidates Claude's model catalog cache.
    while rx.try_recv().is_ok() {}
    let epoch_before = engine.claude_config_epoch();
    engine
        .update_settings(GlobalSettingsUpdate {
            isolate_claude_home: Some(true),
            claude_execution_mode: Some(ClaudeExecutionMode::HeadlessPrint),
            ..Default::default()
        })
        .unwrap();
    assert!(engine.claude_config_epoch() > epoch_before);
    assert!(!claude_quota_cache_path_for_mode(&parley_home, false).exists());
    assert!(!claude_quota_cache_path_for_mode(&parley_home, true).exists());
    let mut saw_cleared = false;
    while let Ok(e) = rx.try_recv() {
        if e.event_type == "claude.quota" && e.payload["cleared"] == true {
            saw_cleared = true;
        }
    }
    assert!(
        saw_cleared,
        "switching isolate_claude_home must emit claude.quota {{ cleared: true }}"
    );

    // 5. refresh_model_catalog skips runner.detect() when !force hits a fresh Claude disk cache.
    let cache_path = parley_home.join("data").join("model-catalog-cache.json");
    let fresh_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let active_dir = parley_core::config::to_posix_string(&parley_core::config::normalize_path(
        &engine.config_snapshot().claude_home(),
    ));
    let disk_json = serde_json::json!({
        "claude_dir": active_dir,
        "vendors": {
            "claude": {
                "vendor": "claude",
                "source": "live_cli",
                "fetched_at": fresh_iso,
                "default_model": "Sonnet 5.5",
                "default_effort": "medium",
                "models": [
                    {
                        "id": "opus",
                        "label": "Opus 5.5",
                        "resolved_id": "claude-opus-5-5",
                        "is_default": false
                    },
                    {
                        "id": "sonnet",
                        "label": "Sonnet 5.5",
                        "resolved_id": "claude-sonnet-5-5",
                        "is_default": true
                    }
                ]
            }
        }
    });
    std::fs::write(&cache_path, serde_json::to_string_pretty(&disk_json).unwrap()).unwrap();

    let before_detect = detect_calls.load(Ordering::SeqCst);
    let refreshed_snap = engine
        .refresh_model_catalog(Some(Vendor::Claude), false)
        .await;
    assert_eq!(
        detect_calls.load(Ordering::SeqCst),
        before_detect,
        "refresh_model_catalog(!force) must skip runner.detect() when fresh cache hits"
    );
    let claude_cat = &refreshed_snap.vendors["claude"];
    // Non-first default model (`sonnet`) must stay default even though `default_model` stored label "Sonnet 5.5".
    assert_eq!(claude_cat.default_model, "Sonnet 5.5");
    assert!(
        claude_cat
            .models
            .iter()
            .find(|m| m.id == "sonnet")
            .unwrap()
            .is_default,
        "default_hint must use model ID (`sonnet`), not display label (`Sonnet 5.5`)"
    );

    engine.shutdown().await;
}

#[test]
fn model_catalog_failure_does_not_poison_24h_and_scope_isolation_works() {
    use std::collections::BTreeMap;
    use std::sync::{Arc, RwLock};

    use parley_core::config::ParleyConfig;
    use parley_core::model_catalog::{
        CatalogSource, ModelCatalogManager, ModelCatalogSnapshot, VendorModelCatalog,
        VendorModelOption,
    };
    use parley_core::models::{Vendor, VendorDiagnostic};

    let tmp = tempfile::TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = true;
    cfg.ensure_dirs().unwrap();
    let shared_cfg = Arc::new(RwLock::new(cfg.clone()));
    let mgr = ModelCatalogManager::new(shared_cfg.clone());

    // 1. Failing live probe (stub binary that exits 1) returns Fallback with error, and MUST NOT
    //    poison 24h cache (subsequent `!force` refresh still executes a live probe attempt).
    #[cfg(windows)]
    let failing_bin = {
        let p = tmp.path().join("failing-claude.cmd");
        std::fs::write(&p, "@echo off\r\nexit /b 1\r\n").unwrap();
        p
    };
    #[cfg(not(windows))]
    let failing_bin = {
        use std::os::unix::fs::PermissionsExt;
        let p = tmp.path().join("failing-claude.sh");
        std::fs::write(&p, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };
    let missing_diag = VendorDiagnostic {
        vendor: Vendor::Claude,
        available: true,
        binary: failing_bin.to_string_lossy().to_string(),
        hint: String::new(),
        claude_home: Some(cfg.claude_home().to_string_lossy().to_string()),
        auth_initialized: Some(true),
        login_command: None,
        uses_user_config_toml: None,
        configured_model: None,
        model_provider: None,
        model_reasoning_effort: None,
        isolated_from_ide: Some(true),
        auth_method: None,
        plan_tier: None,
    };
    let (cat1, ran1) = mgr.refresh_vendor_with_status(Vendor::Claude, false, Some(&missing_diag));
    assert!(ran1);
    assert_eq!(cat1.source, CatalogSource::Fallback);
    assert!(!cat1.error.is_empty());
    assert!(
        mgr.get_fresh_cached_vendor(Vendor::Claude).is_none(),
        "failed Fallback probe must not populate fresh cache"
    );
    let (_cat2, ran2) = mgr.refresh_vendor_with_status(Vendor::Claude, false, Some(&missing_diag));
    assert!(
        ran2,
        "second non-forced refresh after a Fallback failure must retry instead of poisoning 24h"
    );

    // 2. Disk cache tagged with another claude_dir is NOT served for a different active claude_dir,
    //    and invalidate_claude_cache removes Claude from memory & disk while keeping other vendors.
    let cache_path = cfg.data_dir().join("model-catalog-cache.json");
    let fresh_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let other_dir_json = serde_json::json!({
        "claude_dir": "D:/some/other/claude-account",
        "vendors": {
            "claude": {
                "vendor": "claude",
                "source": "live_cli",
                "fetched_at": fresh_iso,
                "default_model": "Sonnet 5.5",
                "default_effort": "high",
                "models": [
                    { "id": "opus", "label": "Opus 5.5", "is_default": false },
                    { "id": "sonnet", "label": "Sonnet 5.5", "is_default": true }
                ]
            },
            "codex": {
                "vendor": "codex",
                "source": "live_cli",
                "fetched_at": fresh_iso,
                "default_model": "GPT-5",
                "default_effort": "medium",
                "models": [
                    { "id": "gpt-5", "label": "GPT-5", "is_default": true }
                ]
            }
        }
    });
    std::fs::write(
        &cache_path,
        serde_json::to_string_pretty(&other_dir_json).unwrap(),
    )
    .unwrap();
    assert!(
        !mgr.has_fresh_claude_disk_cache(None),
        "disk cache tagged with a different claude_dir must not satisfy the current home"
    );

    mgr.invalidate_claude_cache();
    let after_inv: ModelCatalogSnapshot =
        serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
    assert!(!after_inv.vendors.contains_key("claude"));
    assert!(after_inv.vendors.contains_key("codex"));

    // 3. Default model ID preservation when default is NOT models[0] (even on legacy cache without claude_dir).
    let snap = ModelCatalogSnapshot {
        vendors: BTreeMap::from([(
            "claude".to_string(),
            VendorModelCatalog {
                vendor: Vendor::Claude,
                source: CatalogSource::LiveCli,
                fetched_at: fresh_iso,
                default_model: "Sonnet 5.5".to_string(),
                default_effort: "medium".to_string(),
                models: vec![
                    VendorModelOption {
                        id: "opus".to_string(),
                        label: "Opus 5.5".to_string(),
                        resolved_id: Some("claude-opus-5-5".to_string()),
                        description: String::new(),
                        efforts: vec!["high".to_string()],
                        default_effort: Some("high".to_string()),
                        is_default: false,
                        overflow: false,
                        effort_model_ids: BTreeMap::new(),
                        context_window: None,
                    },
                    VendorModelOption {
                        id: "sonnet".to_string(),
                        label: "Sonnet 5.5".to_string(),
                        resolved_id: Some("claude-sonnet-5-5".to_string()),
                        description: String::new(),
                        efforts: vec!["medium".to_string()],
                        default_effort: Some("medium".to_string()),
                        is_default: true,
                        overflow: false,
                        effort_model_ids: BTreeMap::new(),
                        context_window: None,
                    },
                ],
                error: String::new(),
            },
        )]),
    };
    std::fs::write(&cache_path, serde_json::to_string_pretty(&snap).unwrap()).unwrap();
    let fresh_cat = mgr
        .get_fresh_cached_vendor(Vendor::Claude)
        .expect("fresh legacy disk cache");
    assert_eq!(fresh_cat.default_model, "Sonnet 5.5");
    assert!(fresh_cat.models[1].is_default);
    assert!(!fresh_cat.models[0].is_default);

    // 4. Claude local *-cc.json with ≤5 min future mtime skew is accepted as fresh.
    let tmp_skew = tempfile::TempDir::new().unwrap();
    let mut cfg_skew = ParleyConfig::new(tmp_skew.path().join("parley-home"));
    cfg_skew.isolate_claude_home = true;
    cfg_skew.ensure_dirs().unwrap();
    let cat_dir = cfg_skew.claude_home().join("cache").join("model-catalog");
    std::fs::create_dir_all(&cat_dir).unwrap();
    let cc_file = cat_dir.join("published-cc.json");
    let cc_body = serde_json::json!({
        "version": 2,
        "catalog": {
            "surface": "cc",
            "config": {
                "id": "cc",
                "models": [
                    {
                        "id": "claude-opus-5-5",
                        "name": "Opus 5.5",
                        "section": "main",
                        "runtime": { "family": "opus", "effort_levels": ["medium", "high"] }
                    }
                ]
            }
        }
    });
    std::fs::write(&cc_file, serde_json::to_string_pretty(&cc_body).unwrap()).unwrap();
    let future_mtime = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&cc_file)
        .unwrap()
        .set_modified(future_mtime)
        .unwrap();
    let mgr_skew = ModelCatalogManager::new(Arc::new(RwLock::new(cfg_skew)));
    assert!(
        mgr_skew.has_fresh_claude_disk_cache(None),
        "local *-cc.json with +120s future clock skew (<=5 min) must be treated as fresh"
    );
}

#[test]
fn sync_claude_quota_from_cache_prunes_expired_in_memory_reading_and_emits_cleared() {
    use std::collections::HashMap;
    use parley_core::config::ParleyConfig;
    use parley_core::engine::ParleyEngine;
    use parley_core::usage::{
        write_claude_quota_cache, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let cfg = ParleyConfig::new(parley_home.clone());
    let engine = ParleyEngine::with_runners(cfg, HashMap::new()).unwrap();

    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_claude_quota_cache(
        &parley_home,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "Pro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 91.0,
                resets_at: now_secs + 1,
                observed_at: now_secs,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let active = engine
        .sync_claude_quota_from_cache()
        .expect("seeded 1s window");
    assert!((active.five_hour_end - 0.91).abs() < 1e-6);

    // Wait for the 1s window to expire, then call sync_claude_quota_from_cache().
    std::thread::sleep(std::time::Duration::from_millis(1300));
    let mut rx = engine.events().subscribe();
    assert!(
        engine.sync_claude_quota_from_cache().is_none(),
        "expired in-memory claude_quota must be pruned"
    );
    let ev = rx.try_recv().expect("claude.quota cleared event");
    assert_eq!(ev.event_type, "claude.quota");
    assert_eq!(ev.payload["cleared"], true);

    // Subsequent call after pruning must not emit duplicate cleared events.
    assert!(engine.sync_claude_quota_from_cache().is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn claude_quota_cache_mode_isolation_legacy_fallback_and_sync_shutdown_nonblocking() {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use parley_core::config::{ClaudeExecutionMode, ParleyConfig};
    use parley_core::engine::ParleyEngine;
    use parley_core::error::Result;
    use parley_core::models::{CleanupResult, GlobalSettingsUpdate, Vendor, VendorDiagnostic};
    use parley_core::runners::{TurnRequest, TurnResult, VendorRunner};
    use parley_core::usage::{
        claude_quota_cache_path, claude_quota_cache_path_for_mode,
        quota_observation_from_claude_cache_for_mode, read_claude_quota_cache_for_mode,
        write_claude_quota_cache_for_mode, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };

    struct NonblockingSpyRunner {
        nonblocking_calls: Arc<AtomicUsize>,
        blocking_calls: Arc<AtomicUsize>,
    }

    impl VendorRunner for NonblockingSpyRunner {
        fn vendor(&self) -> Vendor {
            Vendor::Claude
        }
        fn detect(&self) -> VendorDiagnostic {
            VendorDiagnostic {
                vendor: Vendor::Claude,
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
                isolated_from_ide: None,
                auth_method: None,
                plan_tier: None,
            }
        }
        fn run_turn(&self, _req: &TurnRequest) -> Result<TurnResult> {
            Ok(TurnResult::default())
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
        fn shutdown(&self) {
            self.blocking_calls.fetch_add(1, Ordering::SeqCst);
        }
        fn shutdown_nonblocking(&self) {
            self.nonblocking_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let parley_home = tmp.path().join("parley-home");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let resets_at = now_secs + 3600;

    // 1. Legacy `claude-quota-cache.json` is read ONLY when isolate == false and -system.json
    //    does not exist yet; isolate == true NEVER reads the legacy file.
    std::fs::create_dir_all(parley_home.join("data")).unwrap();
    std::fs::write(
        claude_quota_cache_path(&parley_home),
        serde_json::to_string_pretty(&ClaudeQuotaCache {
            updated_at: "2026-12-15T12:00:00Z".to_string(),
            observed_at: now_secs,
            source: "statusline".to_string(),
            plan: "LegacyPro".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 55.0,
                resets_at,
                observed_at: now_secs,
            }),
            seven_day: None,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    assert!(
        read_claude_quota_cache_for_mode(&parley_home, false)
            .is_some_and(|c| (c.five_hour.unwrap().used_percentage - 55.0).abs() < 1e-6),
        "system mode must fall back to legacy claude-quota-cache.json when -system.json is absent"
    );
    assert!(
        read_claude_quota_cache_for_mode(&parley_home, true).is_none(),
        "isolated mode must NEVER fall back to legacy unscoped claude-quota-cache.json"
    );

    // 2. Engine update_settings calls shutdown_nonblocking() SYNCHRONOUSLY before returning
    //    (zero polling/wait needed!) and isolates retiring old-home statusLine writes!
    let nonblocking_calls = Arc::new(AtomicUsize::new(0));
    let blocking_calls = Arc::new(AtomicUsize::new(0));
    let mut runners: HashMap<Vendor, Arc<dyn VendorRunner>> = HashMap::new();
    runners.insert(
        Vendor::Claude,
        Arc::new(NonblockingSpyRunner {
            nonblocking_calls: nonblocking_calls.clone(),
            blocking_calls: blocking_calls.clone(),
        }),
    );
    let cfg = ParleyConfig::new(parley_home.clone());
    let engine = ParleyEngine::with_runners(cfg, runners).unwrap();
    // Startup hydrated legacy 55% for system mode.
    assert!(engine.sync_claude_quota_from_cache().is_some());

    // Switch isolate_claude_home: false -> true.
    engine
        .update_settings(GlobalSettingsUpdate {
            isolate_claude_home: Some(true),
            ..Default::default()
        })
        .unwrap();
    // Synchronous call MUST already have executed before update_settings returned!
    assert_eq!(nonblocking_calls.load(Ordering::SeqCst), 1);
    assert_eq!(blocking_calls.load(Ordering::SeqCst), 0);
    assert!(!claude_quota_cache_path_for_mode(&parley_home, false).exists());
    assert!(!claude_quota_cache_path_for_mode(&parley_home, true).exists());
    assert!(!claude_quota_cache_path_for_mode(&parley_home, false).exists());
    assert!(!claude_quota_cache_path_for_mode(&parley_home, true).exists());

    // Simulate a retiring old-home (system mode) PTY's statusLine writing 96% to -system.json
    // AFTER the user already switched to isolated mode.
    write_claude_quota_cache_for_mode(
        &parley_home,
        false,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:05:00Z".to_string(),
            observed_at: now_secs + 60,
            source: "statusline".to_string(),
            plan: "OldSystemAccount".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 96.0,
                resets_at,
                observed_at: now_secs + 60,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        engine.sync_claude_quota_from_cache().is_none(),
        "retiring system-mode statusLine write to -system.json must NOT resurrect quota in isolated mode"
    );
    let local_iso = engine.usage_local_refresh(None, false).unwrap();
    assert_eq!(local_iso.claude.status, "pending");

    // Writing to -isolated.json IS visible in isolated mode (and NOT visible in system mode).
    write_claude_quota_cache_for_mode(
        &parley_home,
        true,
        &ClaudeQuotaCache {
            updated_at: "2026-12-15T12:06:00Z".to_string(),
            observed_at: now_secs + 90,
            source: "statusline".to_string(),
            plan: "NewIsolatedAccount".to_string(),
            five_hour: Some(ClaudeQuotaWindowCache {
                used_percentage: 14.0,
                resets_at,
                observed_at: now_secs + 90,
            }),
            seven_day: None,
            ..Default::default()
        },
    )
    .unwrap();
    let iso_obs = engine
        .sync_claude_quota_from_cache()
        .expect("isolated cache visible");
    assert!((iso_obs.five_hour_end - 0.14).abs() < 1e-6);
    assert_eq!(
        quota_observation_from_claude_cache_for_mode(&parley_home, false)
            .unwrap()
            .five_hour_end,
        0.96
    );
    let local_iso2 = engine.usage_local_refresh(None, false).unwrap();
    assert!(local_iso2.claude.available);
    assert_eq!(local_iso2.claude.plan, "NewIsolatedAccount");
    assert!((local_iso2.claude.windows[0].remaining_pct - 86.0).abs() < 1e-6);

    // Switching execution mode also calls shutdown_nonblocking() synchronously.
    engine
        .update_settings(GlobalSettingsUpdate {
            claude_execution_mode: Some(ClaudeExecutionMode::HeadlessPrint),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(nonblocking_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn claude_trust_file_optimistic_concurrency_retries_and_preserves_external_writes() {
    use parley_core::claude_sync::{
        claude_trust_project_key, ensure_claude_folder_trusted_at_file_with_pre_rename_hook,
    };
    use parley_core::error::ParleyError;

    let tmp = tempfile::TempDir::new().unwrap();
    let ws = tmp.path().join("OccWorkspace");
    std::fs::create_dir_all(&ws).unwrap();
    let ws_key = claude_trust_project_key(&ws);

    let assert_no_stray_artifacts = |dir: &std::path::Path| {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            assert!(
                !name.contains(".tmp.") && !name.ends_with(".parley.lock"),
                "stray temp/lock artifact left behind: {name}"
            );
        }
    };

    // 1. External write (e.g. `claude mcp add` + bumped `numStartups`) between read and rename
    //    triggers full read-merge-write retry and preserves BOTH external writes and Parley trust.
    let cfg_merge = tmp.path().join("merge.claude.json");
    std::fs::write(
        &cfg_merge,
        r#"{"numStartups": 10, "mcpServers": {"initial": {}}, "projects": {}}"#,
    )
    .unwrap();
    let mut merge_attempts = Vec::new();
    let updated = ensure_claude_folder_trusted_at_file_with_pre_rename_hook(
        &cfg_merge,
        &ws,
        |attempt| {
            merge_attempts.push(attempt);
            if attempt == 0 {
                std::fs::write(
                    &cfg_merge,
                    serde_json::to_string_pretty(&serde_json::json!({
                        "numStartups": 11,
                        "mcpServers": {
                            "initial": {},
                            "added_by_claude": { "command": "npx" }
                        },
                        "projects": {
                            "C:/OtherRepo": { "hasTrustDialogAccepted": true }
                        }
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
        },
    )
    .unwrap();
    assert!(updated);
    assert_eq!(merge_attempts, vec![0, 1]);
    let merged_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_merge).unwrap()).unwrap();
    assert_eq!(merged_val["numStartups"], 11);
    assert_eq!(merged_val["mcpServers"]["added_by_claude"]["command"], "npx");
    assert_eq!(
        merged_val["projects"]["C:/OtherRepo"]["hasTrustDialogAccepted"],
        true
    );
    assert_eq!(
        merged_val["projects"][&ws_key]["hasTrustDialogAccepted"],
        true
    );
    assert_no_stray_artifacts(tmp.path());

    // 2. Same-length AND identical-mtime mutation is still caught via SHA-256 content hash.
    let cfg_hash = tmp.path().join("same-len-mtime.claude.json");
    std::fs::write(&cfg_hash, r#"{"numStartups": 10}"#).unwrap();
    let orig_mtime = std::fs::metadata(&cfg_hash).unwrap().modified().unwrap();
    let mut hash_attempts = Vec::new();
    let updated_hash = ensure_claude_folder_trusted_at_file_with_pre_rename_hook(
        &cfg_hash,
        &ws,
        |attempt| {
            hash_attempts.push(attempt);
            if attempt == 0 {
                std::fs::write(&cfg_hash, r#"{"numStartups": 11}"#).unwrap();
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&cfg_hash)
                    .and_then(|f| f.set_modified(orig_mtime));
            }
        },
    )
    .unwrap();
    assert!(updated_hash);
    assert_eq!(hash_attempts, vec![0, 1]);
    let hash_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_hash).unwrap()).unwrap();
    assert_eq!(hash_val["numStartups"], 11);
    assert_eq!(hash_val["projects"][&ws_key]["hasTrustDialogAccepted"], true);
    assert_no_stray_artifacts(tmp.path());

    // 3. Previously non-existent file created externally before rename -> retries and merges
    //    rather than clobbering the newly created config.
    let cfg_created = tmp.path().join("created-race.claude.json");
    let mut created_attempts = Vec::new();
    let updated_created = ensure_claude_folder_trusted_at_file_with_pre_rename_hook(
        &cfg_created,
        &ws,
        |attempt| {
            created_attempts.push(attempt);
            if attempt == 0 {
                std::fs::write(
                    &cfg_created,
                    r#"{"numStartups": 1, "oauthAccount": {"email": "dev@example.com"}}"#,
                )
                .unwrap();
            }
        },
    )
    .unwrap();
    assert!(updated_created);
    assert_eq!(created_attempts, vec![0, 1]);
    let created_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_created).unwrap()).unwrap();
    assert_eq!(created_val["oauthAccount"]["email"], "dev@example.com");
    assert_eq!(
        created_val["projects"][&ws_key]["hasTrustDialogAccepted"],
        true
    );
    assert_no_stray_artifacts(tmp.path());

    // 4. External writer concurrently trusts the same workspace -> retry sees already-trusted
    //    and returns Ok(false) without writing or clobbering external fields.
    let cfg_already = tmp.path().join("already-trusted-race.claude.json");
    std::fs::write(&cfg_already, r#"{"numStartups": 5}"#).unwrap();
    let mut already_attempts = Vec::new();
    let updated_already = ensure_claude_folder_trusted_at_file_with_pre_rename_hook(
        &cfg_already,
        &ws,
        |attempt| {
            already_attempts.push(attempt);
            if attempt == 0 {
                std::fs::write(
                    &cfg_already,
                    serde_json::to_string_pretty(&serde_json::json!({
                        "numStartups": 6,
                        "externalTag": "kept",
                        "projects": {
                            &ws_key: { "hasTrustDialogAccepted": true }
                        }
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
        },
    )
    .unwrap();
    assert!(!updated_already);
    assert_eq!(already_attempts, vec![0]);
    let already_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_already).unwrap()).unwrap();
    assert_eq!(already_val["externalTag"], "kept");
    assert_eq!(already_val["numStartups"], 6);
    assert_no_stray_artifacts(tmp.path());

    // 5. Persistent external modifications across all 5 attempts return Conflict cleanly without
    //    clobbering the external writer's latest content or leaving temp/lock artifacts.
    let cfg_exhaust = tmp.path().join("exhaust.claude.json");
    std::fs::write(&cfg_exhaust, r#"{"numStartups": 99}"#).unwrap();
    let mut exhaust_attempts = Vec::new();
    let err = ensure_claude_folder_trusted_at_file_with_pre_rename_hook(
        &cfg_exhaust,
        &ws,
        |attempt| {
            exhaust_attempts.push(attempt);
            std::fs::write(&cfg_exhaust, format!(r#"{{"numStartups": {}}}"#, 100 + attempt))
                .unwrap();
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, ParleyError::Conflict(_)),
        "expected Conflict after 5 concurrent modification attempts, got: {err:?}"
    );
    assert_eq!(exhaust_attempts, vec![0, 1, 2, 3, 4]);
    let final_exhaust: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&cfg_exhaust).unwrap()).unwrap();
    assert_eq!(
        final_exhaust["numStartups"], 104,
        "external writer's latest update must not be clobbered"
    );
    assert!(final_exhaust.get("projects").is_none());
    assert_no_stray_artifacts(tmp.path());
}

#[test]
fn claude_statusline_scripts_capture_session_cost_and_pty_cost_estimator() {
    use parley_core::claude_sync::{
        CLAUDE_STATUSLINE_SCRIPT_JS, CLAUDE_STATUSLINE_SCRIPT_PS1, CLAUDE_STATUSLINE_SCRIPT_PY,
    };
    use parley_core::runners::claude_pty::{
        estimate_claude_tokens_cost_usd, read_statusline_session_cost_usd,
    };
    use parley_core::usage::claude_quota_cache_path_for_mode;
    use std::io::Write;
    use std::process::{Command, Stdio};

    let tmp = tempfile::TempDir::new().unwrap();

    // 1. Direct per-token USD cost estimator (fallback when cost-state & statusLine absent).
    assert_eq!(estimate_claude_tokens_cost_usd("claude-opus-5-5", 0, 0, 0, 0, 0), None);
    let opus_est = estimate_claude_tokens_cost_usd(
        "claude-opus-5-5",
        10_000,    // $0.05
        0,         // $0.00
        100_000,   // $1.00 (1h cache write @ $10/M)
        1_000_000, // $0.50 (cache read @ $0.50/M)
        40_000,    // $1.00 (output @ $25/M)
    )
    .unwrap();
    assert!((opus_est - 2.55).abs() < 1e-6, "got {opus_est}");

    let sonnet_est = estimate_claude_tokens_cost_usd(
        "claude-sonnet-4-5",
        1_000_000, // $3.00
        0,
        0,
        0,
        1_000_000, // $15.00
    )
    .unwrap();
    assert!((sonnet_est - 18.0).abs() < 1e-6, "got {sonnet_est}");

    // 2. StatusLine scripts capture `cost.total_cost_usd` per `session_id` (both with & without rate_limits)
    //    and skip rewriting on unchanged ticks.
    let verify_cost_script = |label: &str,
                              program: &str,
                              extra_args: &[&str],
                              script_name: &str,
                              script_src: &str| {
        let home = tmp.path().join(format!("cost-{label}"));
        let hooks = home.join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script_path = hooks.join(script_name);
        std::fs::write(&script_path, script_src).unwrap();
        let cache_path = claude_quota_cache_path_for_mode(&home, false);
        let script_arg = script_path.to_string_lossy().to_string();
        let mut args: Vec<&str> = extra_args.to_vec();
        args.push(&script_arg);

        let run_one = |body: &str| {
            let mut child = Command::new(program)
                .args(&args)
                .env("PARLEY_CLAUDE_QUOTA_CACHE", &cache_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|e| panic!("failed to spawn {program}: {e}"));
            {
                let mut stdin = child.stdin.take().unwrap();
                stdin.write_all(body.as_bytes()).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{label}: stderr={}", String::from_utf8_lossy(&out.stderr));
        };

        // Cost-only payload (no rate_limits, e.g. API key user) still records session cost.
        let p_cost_only = serde_json::json!({
            "session_id": "sid-cost-1",
            "cost": { "total_cost_usd": 1.25 }
        })
        .to_string();
        run_one(&p_cost_only);
        assert_eq!(
            read_statusline_session_cost_usd(&home, false, "sid-cost-1"),
            Some(1.25),
            "{label}: cost-only payload must persist session_costs"
        );

        // Higher cost + rate_limits updates monotonically.
        let p_higher = serde_json::json!({
            "session_id": "sid-cost-1",
            "cost": { "total_cost_usd": 2.755 },
            "rate_limits": { "five_hour": { "used_percentage": 42.0, "resets_at": 1999999999 } }
        })
        .to_string();
        run_one(&p_higher);
        assert_eq!(
            read_statusline_session_cost_usd(&home, false, "sid-cost-1"),
            Some(2.755),
            "{label}: increased session cost must update"
        );

        // Lower/duplicate tick must NOT regress cost or rewrite cache mtime.
        let before_mtime = std::fs::metadata(&cache_path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(40));
        run_one(&p_higher);
        let after_mtime = std::fs::metadata(&cache_path).unwrap().modified().unwrap();
        assert_eq!(
            before_mtime, after_mtime,
            "{label}: identical cost + quota tick must skip cache rewrite"
        );

        // Rust-side quota cache write MUST preserve `session_costs` written by statusLine!
        parley_core::usage::record_claude_quota_observation_for_mode(
            &home,
            false,
            parley_core::runners::QuotaObservation {
                five_hour_start: 0.42,
                five_hour_end: 0.58,
                resets_at: 1999999999,
                observed_at: 1999990000,
            },
            "turn_telemetry",
        );
        assert_eq!(
            read_statusline_session_cost_usd(&home, false, "sid-cost-1"),
            Some(2.755),
            "{label}: Rust-side quota cache write must NEVER wipe statusLine session_costs"
        );

        // Strict LRU cap of 16 entries (never 17) + recency refresh on updating an older `sid`.
        // Seed 15 additional ephemeral sessions (total 16 with `sid-cost-1` at index 0).
        for i in 1..=15 {
            let p = serde_json::json!({
                "session_id": format!("sid-eph-{i:02}"),
                "cost": { "total_cost_usd": 0.1 * (i as f64) }
            })
            .to_string();
            run_one(&p);
        }
        // Update `sid-cost-1` (previously oldest at index 0) -> must refresh its recency!
        let p_refresh = serde_json::json!({
            "session_id": "sid-cost-1",
            "cost": { "total_cost_usd": 3.5 }
        })
        .to_string();
        run_one(&p_refresh);
        // Add a 17th session -> must cap strictly at 16, evicting `sid-eph-01` (NOT `sid-cost-1`)!
        let p_17 = serde_json::json!({
            "session_id": "sid-eph-16",
            "cost": { "total_cost_usd": 1.6 }
        })
        .to_string();
        run_one(&p_17);
        let cache_after = parley_core::usage::read_claude_quota_cache_for_mode(&home, false).unwrap();
        assert_eq!(
            cache_after.session_costs.len(),
            16,
            "{label}: session_costs must be capped strictly at 16 entries, got {:?}",
            cache_after.session_costs.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            cache_after.session_costs.get("sid-cost-1").copied(),
            Some(3.5),
            "{label}: recency-refreshed sid-cost-1 must survive eviction"
        );
        assert!(
            !cache_after.session_costs.contains_key("sid-eph-01"),
            "{label}: oldest unrefreshed sid-eph-01 must be evicted"
        );
        assert_eq!(
            cache_after.session_costs.get("sid-eph-16").copied(),
            Some(1.6),
            "{label}: newest sid-eph-16 must be kept"
        );

        // Non-object `session_costs` in cache file (e.g. string/array) must not crash or inject junk keys.
        std::fs::write(
            &cache_path,
            serde_json::json!({
                "updated_at": "2026-12-16T00:00:00Z",
                "observed_at": 1999990000,
                "source": "statusline",
                "session_costs": "corrupt-string"
            })
            .to_string(),
        )
        .unwrap();
        let p_recover = serde_json::json!({
            "session_id": "sid-recover",
            "cost": { "total_cost_usd": 0.42 }
        })
        .to_string();
        run_one(&p_recover);
        let recovered = parley_core::usage::read_claude_quota_cache_for_mode(&home, false).unwrap();
        assert_eq!(recovered.session_costs.len(), 1, "{label}: corrupt non-object session_costs must be ignored cleanly");
        assert_eq!(recovered.session_costs.get("sid-recover").copied(), Some(0.42));
    };

    if let Ok(node) = which::which("node") {
        verify_cost_script(
            "node",
            &node.to_string_lossy(),
            &[],
            "claude-statusline-quota.js",
            CLAUDE_STATUSLINE_SCRIPT_JS,
        );
    }
    let py_bin = ["python3", "python"].iter().find_map(|b| {
        which::which_all(b).ok().and_then(|mut it| {
            it.find(|p| {
                !p.components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("WindowsApps"))
            })
        })
    });
    if let Some(py) = py_bin {
        verify_cost_script(
            "python",
            &py.to_string_lossy(),
            &[],
            "claude-statusline-quota.py",
            CLAUDE_STATUSLINE_SCRIPT_PY,
        );
    }
    #[cfg(windows)]
    if let Ok(ps) = which::which("powershell.exe") {
        verify_cost_script(
            "powershell",
            &ps.to_string_lossy(),
            &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File"],
            "claude-statusline-quota.ps1",
            CLAUDE_STATUSLINE_SCRIPT_PS1,
        );
    }
}
