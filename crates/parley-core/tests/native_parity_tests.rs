//! Regression tests for the 2026-12-14 native-parity fixes (Claude review of the
//! rm_d65acec6 quota burn): quota readings from `rate_limit_event`, headless `/compact`
//! output parsing, and the idle / cold / quota-brake decisions.

use parley_core::runners::claude::{
    five_hour_utilization, parse_claude_compact_output, ClaudeRunner,
};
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
        r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":53197,"post_tokens":1075,"cumulative_dropped_tokens":52122,"duration_ms":7417}}"#.to_string(),
        r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#.to_string(),
    ];
    assert_eq!(parse_claude_compact_output(&ok), (true, Some(1075), String::new()));

    // Finished without a boundary (e.g. nothing to compact) -> not compacted.
    let no_boundary = vec![r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#.to_string()];
    assert_eq!(parse_claude_compact_output(&no_boundary).0, false);

    // An error result wins even if a boundary line was printed.
    let failed = vec![
        r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":900}}"#.to_string(),
        r#"{"type":"result","is_error":true,"result":"You've hit your 5-hour limit"}"#.to_string(),
    ];
    let (compacted, _, err) = parse_claude_compact_output(&failed);
    assert!(!compacted);
    assert!(err.contains("5-hour limit"));
}
