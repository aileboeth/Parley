//! Real-time thread-safe EventBus for GPUI native subscriptions and Named Pipe IPC replay.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::error::Result;
use crate::models::{ParleyEvent, Vendor};
use crate::rooms::subagents::{claude_agent_call, updates_from_line, SubagentUpdate};
use crate::storage::{utc_now_iso, Storage};

/// Tool arguments and command output kept per step. The chat list shows one line of it and the
/// rest on click.
const MAX_STEP_DETAIL_CHARS: usize = 4_000;
const MAX_REASONING_CHARS: usize = 20_000;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn is_agy_terminal_step_state(state: &str) -> bool {
    let low = state.trim().to_ascii_lowercase();
    matches!(low.as_str(), "" | "done" | "completed" | "error" | "failed")
}

fn is_agy_active_step_state(state: &str) -> bool {
    let low = state.trim().to_ascii_lowercase();
    matches!(low.as_str(), "active" | "running" | "in_progress")
}

fn is_agy_error_step_state(state: &str) -> bool {
    let low = state.trim().to_ascii_lowercase();
    matches!(low.as_str(), "error" | "failed")
}

/// Extract a stable correlation key for a vendor JSONL step update so an in-flight
/// `RoomStreamChunk::StepProgress` row is updated in place when its terminal `Step` arrives.
pub fn room_stream_step_key(vendor: Vendor, raw_line: &str) -> Option<String> {
    if vendor != Vendor::Agy {
        return None;
    }
    let s = raw_line.trim();
    if !s.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(s).ok()?;
    let obj = val.as_object()?;
    if obj.get("event").and_then(Value::as_str) != Some("step_update") {
        return None;
    }
    let su = obj.get("step_update").and_then(Value::as_object)?;
    let idx = su.get("step_index").and_then(Value::as_i64)?;
    Some(format!("agy:{idx}"))
}

fn collapse_single_line(s: &str, max_chars: usize) -> String {
    let single = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    truncate_chars(&single, max_chars)
}

fn get_param_str<'a>(
    params: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a str> {
    for want in keys {
        if let Some(v) = params.get(*want).and_then(Value::as_str) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
        for (k, val) in params {
            if k.eq_ignore_ascii_case(want) {
                if let Some(v) = val.as_str() {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed);
                    }
                }
            }
        }
    }
    None
}

fn summarize_agy_tool_params(
    tool_name: &str,
    params: &serde_json::Map<String, Value>,
) -> String {
    if params.is_empty() {
        return String::new();
    }
    if tool_name.eq_ignore_ascii_case("update_steps") {
        if let Some(steps) = params.get("steps").and_then(Value::as_array) {
            if let Some(active_title) = steps.iter().find_map(|s| {
                let st = s.get("status").and_then(Value::as_str)?;
                if st.eq_ignore_ascii_case("in_progress") {
                    s.get("title").and_then(Value::as_str)
                } else {
                    None
                }
            }) {
                return collapse_single_line(active_title, 200);
            }
            if !steps.is_empty() {
                return format!("{} steps", steps.len());
            }
        }
    }
    if let Some(cmd) = get_param_str(params, &["CommandLine", "command", "cmd"]) {
        return collapse_single_line(cmd, 200);
    }
    if let Some(path) = get_param_str(
        params,
        &[
            "Path",
            "path",
            "file_path",
            "AbsolutePath",
            "TargetFile",
            "DirectoryPath",
        ],
    ) {
        let start = params
            .get("StartLine")
            .or_else(|| params.get("start_line"))
            .and_then(Value::as_i64);
        let end = params
            .get("EndLine")
            .or_else(|| params.get("end_line"))
            .and_then(Value::as_i64);
        let formatted = match (start, end) {
            (Some(s), Some(e)) => format!("{path}:{s}-{e}"),
            (Some(s), None) => format!("{path}:{s}"),
            _ => path.to_string(),
        };
        return collapse_single_line(&formatted, 220);
    }
    if let Some(query) = get_param_str(params, &["Query", "query", "Pattern", "pattern"]) {
        if let Some(scope) =
            get_param_str(params, &["SearchPath", "search_path", "SearchDirectory"])
        {
            return collapse_single_line(&format!("{query} in {scope}"), 220);
        }
        return collapse_single_line(query, 220);
    }
    if let Some(url) = get_param_str(params, &["Url", "url", "focus", "Focus"]) {
        return collapse_single_line(url, 220);
    }
    serde_json::to_string(params)
        .map(|raw| collapse_single_line(&raw, MAX_STEP_DETAIL_CHARS))
        .unwrap_or_default()
}

fn summarize_agy_subagent_info(su: &serde_json::Map<String, Value>) -> Option<String> {
    let subagents = su
        .get("subagent_info")
        .or_else(|| su.get("subagentInfo"))
        .and_then(|si| si.get("subagents"))
        .and_then(Value::as_array)?;
    let mut parts: Vec<String> = Vec::new();
    for sa in subagents {
        let Some(obj) = sa.as_object() else {
            continue;
        };
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let type_name = obj
            .get("type_name")
            .or_else(|| obj.get("typeName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let prompt = obj
            .get("initial_prompt")
            .or_else(|| obj.get("initialPrompt"))
            .or_else(|| obj.get("prompt"))
            .and_then(Value::as_str)
            .map(|s| collapse_single_line(s, 160))
            .filter(|s| !s.is_empty());
        let header = match (role, type_name) {
            (Some(r), Some(t)) if !r.eq_ignore_ascii_case(t) => format!("{r} ({t})"),
            (Some(r), _) => r.to_string(),
            (None, Some(t)) => t.to_string(),
            (None, None) => "subagent".to_string(),
        };
        let item = match prompt {
            Some(p) => format!("{header}: {p}"),
            None => header,
        };
        parts.push(item);
    }
    if parts.is_empty() {
        None
    } else {
        Some(truncate_chars(&parts.join("; "), MAX_STEP_DETAIL_CHARS))
    }
}

fn extract_agy_error_message_detail(
    su: &serde_json::Map<String, Value>,
    tool_info: Option<&serde_json::Map<String, Value>>,
) -> String {
    let extract_text = |v: &Value| -> Option<String> {
        if let Some(s) = v.as_str() {
            let c = collapse_single_line(s, MAX_STEP_DETAIL_CHARS);
            if !c.is_empty() {
                return Some(c);
            }
        }
        if let Some(o) = v.as_object() {
            for k in [
                "user_error_message",
                "userErrorMessage",
                "message",
                "error_message",
                "errorMessage",
                "error",
                "short_error",
                "detail",
                "text",
            ] {
                if let Some(s) = o.get(k).and_then(Value::as_str) {
                    let c = collapse_single_line(s, MAX_STEP_DETAIL_CHARS);
                    if !c.is_empty() {
                        return Some(c);
                    }
                }
            }
        }
        None
    };

    for key in ["error_message", "errorMessage", "error_info", "error", "message", "text", "text_delta"] {
        if let Some(val) = su.get(key) {
            if let Some(found) = extract_text(val) {
                return found;
            }
        }
    }
    if let Some(ti) = tool_info {
        if let Some(err) = ti.get("error") {
            if let Some(found) = extract_text(err) {
                return found;
            }
        }
    }
    "Antigravity reported an error".to_string()
}

fn is_claude_sidechain_event(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || obj
            .get("parent_tool_use_id")
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()))
}

#[derive(Debug, Clone)]
pub enum RoomStreamChunk {
    /// Incremental text delta (from Claude `--include-partial-messages` or Agy `text_delta`).
    TextDelta(String),
    /// Incremental thinking/reasoning delta (coalesced into one active thinking step per block).
    ThinkingDelta(String),
    /// Mid-turn narration prose spoken between tool calls (persisted as a timestamped `narration`
    /// step, distinct from internal `ThinkingDelta` and the final reply bubble).
    Narration(String),
    /// Completed assistant text block (fallback when the vendor does not emit token deltas).
    AssistantBlockText(String),
    /// Tool call, shell command, or thinking step for the process stream.
    Step {
        kind: String,
        label: String,
        detail: String,
    },
    /// In-flight tool/command step that started (`ACTIVE`) and will be updated in place when its
    /// terminal `Step` arrives.
    StepProgress {
        key: String,
        kind: String,
        label: String,
        detail: String,
    },
    /// Early native session id discovery.
    SessionId(String),
    /// A subagent started, moved on or ended. `fallback` is the step to show when the turn does
    /// not know that subagent.
    Subagent {
        update: SubagentUpdate,
        fallback: Option<(String, String, String)>,
    },
}

/// Parse a vendor JSONL stdout line into normalized real-time chat chunks for room streaming.
pub fn parse_room_stream_line(vendor: Vendor, raw_line: &str) -> Vec<RoomStreamChunk> {
    let s = raw_line.trim();
    if !s.starts_with('{') {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(s) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };

    let mut out = Vec::new();
    match vendor {
        Vendor::Claude => {
            if let Some(sid) = obj.get("session_id").and_then(Value::as_str) {
                if !sid.is_empty() {
                    out.push(RoomStreamChunk::SessionId(sid.to_string()));
                }
            }
            let is_sidechain = is_claude_sidechain_event(obj);
            match obj.get("type").and_then(Value::as_str) {
                Some("stream_event") if !is_sidechain => {
                    if let Some(ev) = obj.get("event").and_then(Value::as_object) {
                        if ev.get("type").and_then(Value::as_str) == Some("content_block_delta") {
                            if let Some(delta) = ev.get("delta").and_then(Value::as_object) {
                                match delta.get("type").and_then(Value::as_str) {
                                    Some("text_delta") => {
                                        if let Some(txt) = delta.get("text").and_then(Value::as_str)
                                        {
                                            if !txt.is_empty() {
                                                out.push(RoomStreamChunk::TextDelta(
                                                    txt.to_string(),
                                                ));
                                            }
                                        }
                                    }
                                    Some("thinking_delta") => {
                                        if let Some(txt) =
                                            delta.get("thinking").and_then(Value::as_str)
                                        {
                                            if !txt.is_empty() {
                                                out.push(RoomStreamChunk::ThinkingDelta(
                                                    txt.to_string(),
                                                ));
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Some("assistant") if !is_sidechain => {
                    if let Some(blocks) = obj
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for b in blocks {
                            let Some(bo) = b.as_object() else {
                                continue;
                            };
                            match bo.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = bo.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            out.push(RoomStreamChunk::AssistantBlockText(
                                                t.to_string(),
                                            ));
                                        }
                                    }
                                }
                                Some("tool_use") if claude_agent_call(b).is_some() => {
                                    out.extend(claude_agent_call(b).map(|update| {
                                        RoomStreamChunk::Subagent { update, fallback: None }
                                    }));
                                }
                                Some("tool_use") => {
                                    let name = bo
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool");
                                    let detail = bo
                                        .get("input")
                                        .map(|v| truncate_chars(&v.to_string(), MAX_STEP_DETAIL_CHARS))
                                        .unwrap_or_default();
                                    out.push(RoomStreamChunk::Step {
                                        kind: "tool".to_string(),
                                        label: name.to_string(),
                                        detail,
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Some("user") if !is_sidechain => {
                    let row = Value::Object(obj.clone());
                    out.extend(updates_from_line(vendor, &row).into_iter().map(|update| {
                        RoomStreamChunk::Subagent { update, fallback: None }
                    }));
                }
                Some("parley_narration") => {
                    if let Some(txt) = obj.get("text").and_then(Value::as_str) {
                        let trimmed = txt.trim();
                        if !trimmed.is_empty() {
                            out.push(RoomStreamChunk::Narration(trimmed.to_string()));
                        }
                    }
                }
                Some("parley_subagent_step") => {
                    let update = updates_from_line(vendor, &Value::Object(obj.clone())).pop();
                    let kind = obj
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let label = obj
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("Subagent")
                        .to_string();
                    let detail = obj
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if let Some(update) = update {
                        out.push(RoomStreamChunk::Subagent {
                            update,
                            fallback: Some((kind, label, detail)),
                        });
                    } else if !label.is_empty() || !detail.is_empty() {
                        out.push(RoomStreamChunk::Step {
                            kind,
                            label,
                            detail,
                        });
                    }
                }
                _ => {}
            }
        }
        Vendor::Codex => match obj.get("type").and_then(Value::as_str) {
            Some("thread.started") => {
                if let Some(tid) = obj.get("thread_id").and_then(Value::as_str) {
                    if !tid.is_empty() {
                        out.push(RoomStreamChunk::SessionId(tid.to_string()));
                    }
                }
            }
            Some("item.started" | "item.updated" | "item.completed")
                if obj.get("item").and_then(|i| i.get("type")).and_then(Value::as_str)
                    == Some("collab_tool_call") =>
            {
                let row = Value::Object(obj.clone());
                out.extend(updates_from_line(vendor, &row).into_iter().map(|update| {
                    RoomStreamChunk::Subagent { update, fallback: None }
                }));
            }
            // Emit steps strictly on `item.completed` (never on BOTH `item.started` and
            // `item.completed`, which duplicated every shell command and reasoning step).
            Some("item.completed") => {
                if let Some(item) = obj.get("item").and_then(Value::as_object) {
                    let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                    match itype {
                        "agent_message" | "message" => {
                            if let Some(txt) = item.get("text").and_then(Value::as_str) {
                                if !txt.is_empty() {
                                    let is_commentary = item
                                        .get("phase")
                                        .and_then(Value::as_str)
                                        .is_some_and(|p| p.eq_ignore_ascii_case("commentary"));
                                    if is_commentary {
                                        let trimmed = txt.trim();
                                        if !trimmed.is_empty() {
                                            out.push(RoomStreamChunk::Narration(
                                                trimmed.to_string(),
                                            ));
                                        }
                                    } else {
                                        out.push(RoomStreamChunk::AssistantBlockText(
                                            txt.to_string(),
                                        ));
                                    }
                                }
                            }
                        }
                        "command_execution" => {
                            let cmd = item
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or("command");
                            let output = item
                                .get("aggregated_output")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .unwrap_or("");
                            let exit_code = item.get("exit_code").and_then(Value::as_i64);
                            let detail = match (exit_code, output.is_empty()) {
                                (Some(code), false) if code != 0 => {
                                    truncate_chars(&format!("[exit {code}] {output}"), MAX_STEP_DETAIL_CHARS)
                                }
                                (Some(code), true) if code != 0 => format!("[exit {code}]"),
                                (_, false) => truncate_chars(output, MAX_STEP_DETAIL_CHARS),
                                (_, true) => truncate_chars(cmd, MAX_STEP_DETAIL_CHARS),
                            };
                            out.push(RoomStreamChunk::Step {
                                kind: "command".to_string(),
                                label: truncate_chars(cmd, 2_000),
                                detail,
                            });
                        }
                        "reasoning" => {
                            if let Some(txt) = item.get("text").and_then(Value::as_str) {
                                if !txt.trim().is_empty() {
                                    out.push(RoomStreamChunk::Step {
                                        kind: "thinking".to_string(),
                                        label: "Reasoning".to_string(),
                                        detail: truncate_chars(txt.trim(), MAX_REASONING_CHARS),
                                    });
                                }
                            }
                        }
                        "file_change" => {
                            let mut parts: Vec<String> = Vec::new();
                            if let Some(changes) = item.get("changes").and_then(Value::as_array) {
                                for ch in changes {
                                    if let Some(co) = ch.as_object() {
                                        let path = co
                                            .get("path")
                                            .or_else(|| co.get("file_path"))
                                            .and_then(Value::as_str)
                                            .map(str::trim)
                                            .unwrap_or("");
                                        let kind = co
                                            .get("kind")
                                            .and_then(Value::as_str)
                                            .map(str::trim)
                                            .unwrap_or("");
                                        if !path.is_empty() && !kind.is_empty() {
                                            parts.push(format!("{kind} {path}"));
                                        } else if !path.is_empty() {
                                            parts.push(path.to_string());
                                        }
                                    }
                                }
                            }
                            if parts.is_empty() {
                                if let Some(p) = item
                                    .get("path")
                                    .or_else(|| item.get("file_path"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    parts.push(p.to_string());
                                }
                            }
                            out.push(RoomStreamChunk::Step {
                                kind: "tool".to_string(),
                                label: "file_change".to_string(),
                                detail: truncate_chars(&parts.join(", "), MAX_STEP_DETAIL_CHARS),
                            });
                        }
                        "mcp_tool_call" => {
                            let server = item
                                .get("server")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let tool = item
                                .get("tool")
                                .or_else(|| item.get("name"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let label = match (server, tool) {
                                (Some(s), Some(t)) => format!("{s}.{t}"),
                                (None, Some(t)) => t.to_string(),
                                (Some(s), None) => s.to_string(),
                                (None, None) => "mcp_tool_call".to_string(),
                            };
                            let detail = if let Some(err) = item.get("error").and_then(|e| {
                                e.as_str()
                                    .or_else(|| e.get("message").and_then(Value::as_str))
                            }) {
                                truncate_chars(&format!("[error] {}", err.trim()), MAX_STEP_DETAIL_CHARS)
                            } else if let Some(args) = item.get("arguments") {
                                if args.is_null() {
                                    String::new()
                                } else {
                                    collapse_single_line(&args.to_string(), MAX_STEP_DETAIL_CHARS)
                                }
                            } else {
                                String::new()
                            };
                            out.push(RoomStreamChunk::Step {
                                kind: "tool".to_string(),
                                label: truncate_chars(&label, 120),
                                detail,
                            });
                        }
                        "web_search" => {
                            let query = item
                                .get("query")
                                .or_else(|| item.get("text"))
                                .and_then(Value::as_str)
                                .map(|q| collapse_single_line(q, MAX_STEP_DETAIL_CHARS))
                                .unwrap_or_default();
                            out.push(RoomStreamChunk::Step {
                                kind: "tool".to_string(),
                                label: "web_search".to_string(),
                                detail: query,
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        },
        Vendor::Agy => {
            if let Some(cid) = obj.get("conversation_id").and_then(Value::as_str) {
                if !cid.is_empty() {
                    out.push(RoomStreamChunk::SessionId(cid.to_string()));
                }
            }
            if obj.get("event").and_then(Value::as_str) == Some("step_update") {
                if let Some(su) = obj.get("step_update").and_then(Value::as_object) {
                    if let Some(cid) = su.get("conversation_id").and_then(Value::as_str) {
                        if !cid.is_empty() {
                            out.push(RoomStreamChunk::SessionId(cid.to_string()));
                        }
                    }
                    let st = su.get("step_type").and_then(Value::as_str).unwrap_or("");
                    let subagents = updates_from_line(vendor, &Value::Object(obj.clone()));
                    if !subagents.is_empty() {
                        out.extend(subagents.into_iter().map(|update| {
                            RoomStreamChunk::Subagent { update, fallback: None }
                        }));
                    } else if st.eq_ignore_ascii_case("agent_response") {
                        if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                            if !delta.is_empty() {
                                out.push(RoomStreamChunk::TextDelta(delta.to_string()));
                            }
                        }
                    } else if st.eq_ignore_ascii_case("user_input")
                        || st.eq_ignore_ascii_case("system_message")
                    {
                        // Internal Agy protocol bookkeeping; never emit as user-facing tool steps.
                    } else if st.eq_ignore_ascii_case("checkpoint") {
                        let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                        if is_agy_terminal_step_state(state) && !is_agy_error_step_state(state) {
                            out.push(RoomStreamChunk::Step {
                                kind: "info".to_string(),
                                label: "Native context compaction".to_string(),
                                detail: "Antigravity checkpoint compacted session context."
                                    .to_string(),
                            });
                        }
                    } else if st.eq_ignore_ascii_case("error_message") {
                        let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                        if is_agy_terminal_step_state(state) {
                            let tool_info = su.get("tool_info").and_then(Value::as_object);
                            let detail = extract_agy_error_message_detail(su, tool_info);
                            out.push(RoomStreamChunk::Step {
                                kind: "error".to_string(),
                                label: "Error".to_string(),
                                detail,
                            });
                        }
                    } else if !st.is_empty() {
                        let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                        let is_terminal = is_agy_terminal_step_state(state);
                        let is_active = !is_terminal && is_agy_active_step_state(state);
                        if is_terminal || is_active {
                            let tool_info = su.get("tool_info").and_then(Value::as_object);
                            let label = su
                                .get("tool_name")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    tool_info
                                        .and_then(|ti| ti.get("name"))
                                        .and_then(Value::as_str)
                                })
                                .map(str::trim)
                                .filter(|n| !n.is_empty())
                                .unwrap_or(st)
                                .to_string();
                            let param_summary = if st.eq_ignore_ascii_case("subagent") {
                                summarize_agy_subagent_info(su).unwrap_or_else(|| {
                                    tool_info
                                        .and_then(|ti| ti.get("parameters"))
                                        .and_then(Value::as_object)
                                        .map(|p| summarize_agy_tool_params(&label, p))
                                        .unwrap_or_default()
                                })
                            } else {
                                tool_info
                                    .and_then(|ti| ti.get("parameters"))
                                    .and_then(Value::as_object)
                                    .map(|p| summarize_agy_tool_params(&label, p))
                                    .unwrap_or_default()
                            };
                            let step_kind = if st.to_ascii_lowercase().contains("think") {
                                "thinking".to_string()
                            } else {
                                "tool".to_string()
                            };
                            if is_terminal {
                                let detail = if is_agy_error_step_state(state) {
                                    let err_msg = tool_info
                                        .and_then(|ti| ti.get("error"))
                                        .and_then(|e| {
                                            e.as_str().or_else(|| {
                                                e.get("message").and_then(Value::as_str)
                                            })
                                        })
                                        .or_else(|| su.get("error").and_then(Value::as_str))
                                        .map(str::trim)
                                        .filter(|e| !e.is_empty());
                                    match (err_msg, param_summary.is_empty()) {
                                        (Some(msg), false) => truncate_chars(
                                            &format!("[error] {msg} ({param_summary})"),
                                            MAX_STEP_DETAIL_CHARS,
                                        ),
                                        (Some(msg), true) => truncate_chars(
                                            &format!("[error] {msg}"),
                                            MAX_STEP_DETAIL_CHARS,
                                        ),
                                        (None, false) => truncate_chars(
                                            &format!("[error] {param_summary}"),
                                            MAX_STEP_DETAIL_CHARS,
                                        ),
                                        (None, true) => "[error]".to_string(),
                                    }
                                } else {
                                    param_summary
                                };
                                out.push(RoomStreamChunk::Step {
                                    kind: step_kind,
                                    label,
                                    detail,
                                });
                            } else if let Some(idx) = su.get("step_index").and_then(Value::as_i64) {
                                out.push(RoomStreamChunk::StepProgress {
                                    key: format!("agy:{idx}"),
                                    kind: step_kind,
                                    label,
                                    detail: param_summary,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Extract a lightweight display-friendly summary from a single vendor JSONL log line.
pub fn parse_live_log_line(vendor: Vendor, raw_line: &str) -> Value {
    let s = raw_line.trim();
    if !s.starts_with('{') {
        return json!({"kind": "raw", "text": truncate_chars(s, 500)});
    }
    let Ok(val) = serde_json::from_str::<Value>(s) else {
        return json!({"kind": "raw", "text": truncate_chars(s, 500)});
    };
    let Some(obj) = val.as_object() else {
        return json!({"kind": "raw", "text": truncate_chars(s, 500)});
    };

    match vendor {
        Vendor::Claude => {
            let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if ev_type == "system" {
                let sid = obj.get("session_id").and_then(Value::as_str).unwrap_or("");
                return json!({"kind": "init", "session_id": sid, "text": format!("init session={sid}")});
            }
            if ev_type == "stream_event" {
                if let Some(delta) = obj
                    .get("event")
                    .and_then(|e| e.get("delta"))
                    .and_then(Value::as_object)
                {
                    if let Some(txt) = delta.get("text").and_then(Value::as_str) {
                        return json!({"kind": "delta", "text": truncate_chars(txt, 400)});
                    }
                }
            }
            if ev_type == "assistant" {
                let mut parts = Vec::new();
                let mut tools = Vec::new();
                if let Some(blocks) = obj
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for b in blocks {
                        if let Some(bo) = b.as_object() {
                            match bo.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(t) = bo.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            parts.push(t.to_string());
                                        }
                                    }
                                }
                                Some("tool_use") => {
                                    if let Some(name) = bo.get("name").and_then(Value::as_str) {
                                        if !name.is_empty() {
                                            tools.push(name.to_string());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if !tools.is_empty() {
                    let joined = tools.join(", ");
                    return json!({"kind": "tool_use", "tools": tools, "text": format!("tool: {joined}")});
                }
                if !parts.is_empty() {
                    return json!({"kind": "assistant", "text": truncate_chars(&parts.join(" "), 600)});
                }
            }
            if ev_type == "parley_subagent_step" {
                let label = obj.get("label").and_then(Value::as_str).unwrap_or("Subagent");
                let detail = obj.get("detail").and_then(Value::as_str).unwrap_or("");
                let text = if detail.is_empty() {
                    label.to_string()
                } else {
                    format!("{label}: {detail}")
                };
                return json!({"kind": "subagent", "text": truncate_chars(&text, 400)});
            }
            if ev_type == "result" {
                let text = obj
                    .get("result")
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("error").and_then(Value::as_str))
                    .unwrap_or("");
                return json!({
                    "kind": "result",
                    "is_error": obj.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    "usage": obj.get("usage").cloned().unwrap_or_else(|| json!({})),
                    "text": truncate_chars(text, 400),
                });
            }
        }
        Vendor::Codex => {
            let ev_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
            if ev_type == "thread.started" {
                let tid = obj.get("thread_id").and_then(Value::as_str).unwrap_or("");
                return json!({"kind": "init", "session_id": tid, "text": format!("thread={tid}")});
            }
            if ev_type == "item.completed" {
                if let Some(item) = obj.get("item").and_then(Value::as_object) {
                    let itype = item.get("type").and_then(Value::as_str).unwrap_or("item");
                    let txt = item
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("command").and_then(Value::as_str))
                        .unwrap_or("");
                    return json!({"kind": itype, "text": truncate_chars(txt, 500)});
                }
            }
            if ev_type == "turn.completed" {
                return json!({
                    "kind": "result",
                    "usage": obj.get("usage").cloned().unwrap_or_else(|| json!({})),
                    "text": "turn.completed",
                });
            }
            if ev_type == "turn.failed" || ev_type == "error" {
                let msg = obj
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| obj.get("message").and_then(Value::as_str))
                    .unwrap_or(s);
                return json!({"kind": "error", "text": truncate_chars(msg, 500)});
            }
        }
        Vendor::Agy => {
            let ev = obj.get("event").and_then(Value::as_str).unwrap_or("");
            if ev == "init" {
                let cid = obj
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                return json!({"kind": "init", "session_id": cid, "text": format!("conv={cid}")});
            }
            if ev == "step_update" {
                if let Some(su) = obj.get("step_update").and_then(Value::as_object) {
                    if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            return json!({
                                "kind": "delta",
                                "step_type": su.get("step_type").and_then(Value::as_str).unwrap_or(""),
                                "text": delta,
                            });
                        }
                    }
                    let st = su.get("step_type").and_then(Value::as_str).unwrap_or("");
                    let state = su.get("state").and_then(Value::as_str).unwrap_or("");
                    let tool_name = su
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            su.get("tool_info")
                                .and_then(|ti| ti.get("name"))
                                .and_then(Value::as_str)
                        })
                        .filter(|n| !n.trim().is_empty());
                    let display = tool_name.unwrap_or(st);
                    let extra_summary = if st.eq_ignore_ascii_case("subagent") {
                        summarize_agy_subagent_info(su)
                    } else if st.eq_ignore_ascii_case("error_message") {
                        Some(extract_agy_error_message_detail(
                            su,
                            su.get("tool_info").and_then(Value::as_object),
                        ))
                    } else {
                        None
                    };
                    let text = match extra_summary {
                        Some(summary) if !summary.is_empty() => {
                            format!("{display} ({state}): {summary}")
                        }
                        _ => format!("{display} ({state})"),
                    };
                    return json!({
                        "kind": "step",
                        "step_type": st,
                        "tool_name": tool_name,
                        "state": state,
                        "text": truncate_chars(&text, 400),
                    });
                }
            }
            if ev == "result" {
                if let Some(res) = obj.get("result").and_then(Value::as_object) {
                    let text = res
                        .get("response")
                        .and_then(Value::as_str)
                        .or_else(|| res.get("error").and_then(Value::as_str))
                        .unwrap_or("");
                    return json!({
                        "kind": "result",
                        "status": res.get("status").and_then(Value::as_str).unwrap_or(""),
                        "usage": res.get("usage").cloned().unwrap_or_else(|| json!({})),
                        "text": truncate_chars(text, 400),
                    });
                }
            }
        }
    }

    json!({"kind": "json", "text": truncate_chars(s, 400)})
}

pub struct EventBus {
    storage: Arc<Storage>,
    tx: broadcast::Sender<ParleyEvent>,
    ring: Mutex<VecDeque<ParleyEvent>>,
    ring_capacity: usize,
    ephemeral_seq: AtomicU64,
}

impl EventBus {
    pub fn new(storage: Arc<Storage>, ring_capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(2048);
        Self {
            storage,
            tx,
            ring: Mutex::new(VecDeque::with_capacity(ring_capacity)),
            ring_capacity,
            ephemeral_seq: AtomicU64::new(0),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ParleyEvent> {
        self.tx.subscribe()
    }

    pub fn head_seq(&self) -> i64 {
        self.storage.max_event_seq().unwrap_or(0)
    }

    pub fn replay_since(&self, since_seq: i64, job_id_filter: Option<&str>) -> Result<Vec<ParleyEvent>> {
        let mut events = self.storage.list_events_since(since_seq, 500)?;
        if let Some(filter) = job_id_filter {
            if !filter.is_empty() {
                events.retain(|e| e.job_id.is_empty() || e.job_id == filter);
            }
        }
        Ok(events)
    }

    pub fn recent_events(&self) -> Vec<ParleyEvent> {
        self.ring
            .lock()
            .expect("ring lock poisoned")
            .iter()
            .cloned()
            .collect()
    }

    /// Persist a durable milestone event to SQLite and broadcast to all subscribers.
    pub fn emit(&self, event_type: &str, payload: Value, job_id: &str) -> ParleyEvent {
        let ev = self
            .storage
            .append_event(event_type, payload.clone(), job_id)
            .unwrap_or_else(|_| ParleyEvent {
                seq: None,
                stream_seq: None,
                ts: utc_now_iso(),
                event_type: event_type.to_string(),
                job_id: job_id.to_string(),
                payload,
            });
        {
            let mut ring = self.ring.lock().expect("ring lock poisoned");
            if ring.len() >= self.ring_capacity {
                ring.pop_front();
            }
            ring.push_back(ev.clone());
        }
        let _ = self.tx.send(ev.clone());
        ev
    }

    /// Broadcast a high-frequency ephemeral event (e.g. `room.message.delta`) without writing to SQLite.
    pub fn emit_ephemeral(&self, event_type: &str, payload: Value, entity_id: &str) {
        let stream_seq = self.ephemeral_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ev = ParleyEvent {
            seq: None,
            stream_seq: Some(stream_seq),
            ts: utc_now_iso(),
            event_type: event_type.to_string(),
            job_id: entity_id.to_string(),
            payload,
        };
        let _ = self.tx.send(ev);
    }

    /// Broadcast a high-frequency live stdout line without writing to SQLite.
    pub fn emit_live_log(
        &self,
        job_id: &str,
        turn_no: i64,
        vendor: Vendor,
        line_no: usize,
        raw_line: &str,
    ) {
        let stream_seq = self.ephemeral_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let parsed = parse_live_log_line(vendor, raw_line);
        let ev = ParleyEvent {
            seq: None,
            stream_seq: Some(stream_seq),
            ts: utc_now_iso(),
            event_type: "job.log_line".to_string(),
            job_id: job_id.to_string(),
            payload: json!({
                "job_id": job_id,
                "turn_no": turn_no,
                "vendor": vendor.as_str(),
                "line_no": line_no,
                "parsed": parsed,
                "raw": truncate_chars(raw_line, 2000),
            }),
        };
        let _ = self.tx.send(ev);
    }
}
