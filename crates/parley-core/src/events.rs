//! Real-time thread-safe EventBus for GPUI native subscriptions and Named Pipe IPC replay.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::error::Result;
use crate::models::{ParleyEvent, Vendor};
use crate::storage::{utc_now_iso, Storage};

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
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
                    return json!({
                        "kind": "step",
                        "step_type": st,
                        "state": state,
                        "text": format!("{st} ({state})"),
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
