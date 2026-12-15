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