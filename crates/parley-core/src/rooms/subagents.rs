//! Subagents a member starts during its turn.
//!
//! Each one is a step of kind [`SUBAGENT_STEP`]: the label is its name, the detail a small JSON
//! ([`SubagentInfo`]). What it was asked, what it did and what it answered is kept beside the
//! message as one file per subagent, because the vendors clean up their own transcripts.

use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::engine::ParleyEngine;
use crate::error::{ParleyError, Result};
use crate::events::EventBus;
use crate::models::Vendor;
use crate::rooms::models::RoomStepRecord;
use crate::storage::{utc_now_iso, Storage};

pub const SUBAGENT_STEP: &str = "subagent";

const MAX_STEPS: usize = 400;
const MAX_TEXT_CHARS: usize = 20_000;
const MAX_ARGS_CHARS: usize = 4_000;
/// Transcripts can hold inlined images and request dumps; such lines are skipped.
const MAX_LOG_LINE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    #[default]
    Running,
    Done,
    Failed,
    /// The turn is over and nothing said how this one ended.
    Ended,
}

/// List entry, stored as the step's detail.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentInfo {
    pub agent_type: String,
    pub status: SubagentStatus,
    pub tools: usize,
    /// What it is doing, for the list.
    pub latest: String,
    pub started_at: String,
    pub finished_at: String,
}

impl SubagentInfo {
    pub fn of_step(step: &RoomStepRecord) -> Option<Self> {
        (step.kind == SUBAGENT_STEP)
            .then(|| serde_json::from_str(&step.detail).ok())
            .flatten()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentAction {
    /// `thinking` | `tool` | `error`
    pub kind: String,
    pub label: String,
    pub detail: String,
}

/// Everything known about one subagent.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentDetail {
    pub name: String,
    pub info: SubagentInfo,
    pub prompt: String,
    pub actions: Vec<SubagentAction>,
    /// Actions dropped from the start of a very long run.
    pub dropped: usize,
    pub result: String,
}

/// What one line of a vendor's stream says about a subagent. Empty fields say nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SubagentUpdate {
    /// Id of the call that started it.
    pub call_id: String,
    /// Its own id.
    pub agent_id: String,
    pub name: String,
    pub agent_type: String,
    pub prompt: String,
    pub status: Option<SubagentStatus>,
    pub result: String,
    pub log_path: String,
    /// Only meaningful for a subagent that is already known.
    pub known_only: bool,
}

fn cap(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).map(str::trim).unwrap_or("")
}

/// Text of a message or tool result: a string, or the text blocks of a list.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| str_of(b, "type") == "text")
            .map(|b| str_of(b, "text"))
            // Claude Code appends a block with ids and token counts for the calling model.
            .filter(|t| !t.is_empty() && !t.starts_with("agentId:") && !t.starts_with("<usage>"))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn first_line(text: &str, max: usize) -> String {
    cap(
        text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(""),
        max,
    )
}

/// Subagent news in one line of a vendor's stream.
pub(crate) fn updates_from_line(vendor: Vendor, obj: &Value) -> Vec<SubagentUpdate> {
    match vendor {
        Vendor::Claude => claude_updates(obj),
        Vendor::Agy => agy_updates(obj),
        Vendor::Codex => codex_updates(obj),
    }
}

fn claude_updates(obj: &Value) -> Vec<SubagentUpdate> {
    if str_of(obj, "type") == "parley_subagent_step" {
        let agent_id = str_of(obj, "agent_id");
        if agent_id.is_empty() {
            return Vec::new();
        }
        return vec![SubagentUpdate {
            call_id: str_of(obj, "tool_use_id").to_string(),
            agent_id: agent_id.to_string(),
            name: str_of(obj, "description").to_string(),
            agent_type: str_of(obj, "agent_type").to_string(),
            status: match str_of(obj, "status") {
                "completed" => Some(SubagentStatus::Done),
                "failed" | "killed" | "stopped" => Some(SubagentStatus::Failed),
                _ => None,
            },
            log_path: str_of(obj, "log_path").to_string(),
            known_only: str_of(obj, "log_path").is_empty(),
            ..Default::default()
        }];
    }
    // Lines written by a subagent itself.
    let nested = obj.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || !str_of(obj, "parent_tool_use_id").is_empty();
    let Some(blocks) = obj
        .pointer("/message/content")
        .and_then(Value::as_array)
        .filter(|_| !nested)
    else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter_map(|b| match (str_of(obj, "type"), str_of(b, "type")) {
            ("assistant", "tool_use") => claude_agent_call(b),
            ("user", "tool_result") => {
                let launched = obj.get("toolUseResult").or_else(|| obj.get("tool_use_result"));
                let agent_id = launched.map(|r| str_of(r, "agentId")).unwrap_or("");
                let in_background = launched.is_some_and(|r| str_of(r, "status") == "async_launched");
                let failed = b.get("is_error").and_then(Value::as_bool) == Some(true);
                Some(SubagentUpdate {
                    call_id: str_of(b, "tool_use_id").to_string(),
                    agent_id: agent_id.to_string(),
                    status: match (in_background, failed) {
                        (true, _) => None,
                        (_, true) => Some(SubagentStatus::Failed),
                        _ => Some(SubagentStatus::Done),
                    },
                    result: if in_background {
                        String::new()
                    } else {
                        text_of(b.get("content").unwrap_or(&Value::Null))
                    },
                    known_only: true,
                    ..Default::default()
                })
            }
            _ => None,
        })
        .collect()
}

/// `Some` when a Claude tool call starts a subagent.
pub(crate) fn claude_agent_call(block: &Value) -> Option<SubagentUpdate> {
    let input = block.get("input")?;
    if !matches!(str_of(block, "name"), "Agent" | "Task") || str_of(input, "prompt").is_empty() {
        return None;
    }
    Some(SubagentUpdate {
        call_id: str_of(block, "id").to_string(),
        name: str_of(input, "description").to_string(),
        agent_type: str_of(input, "subagent_type").to_string(),
        prompt: str_of(input, "prompt").to_string(),
        ..Default::default()
    })
}

fn agy_updates(obj: &Value) -> Vec<SubagentUpdate> {
    let Some(step) = obj.get("step_update") else {
        return Vec::new();
    };
    let list = step
        .get("subagent_info")
        .or_else(|| step.get("subagentInfo"))
        .and_then(|i| i.get("subagents"))
        .and_then(Value::as_array);
    let index = step.get("step_index").and_then(Value::as_i64).unwrap_or(-1);
    let failed = matches!(
        str_of(step, "state").to_ascii_lowercase().as_str(),
        "error" | "failed"
    );
    let either = |v: &Value, a: &str, b: &str| {
        let first = str_of(v, a);
        if first.is_empty() { str_of(v, b).to_string() } else { first.to_string() }
    };
    list.into_iter()
        .flatten()
        .enumerate()
        .map(|(i, sa)| {
            let (role, kind) = (str_of(sa, "role").to_string(), either(sa, "type_name", "typeName"));
            let mut prompt = either(sa, "initial_prompt", "initialPrompt");
            if prompt.is_empty() {
                prompt = str_of(sa, "prompt").to_string();
            }
            SubagentUpdate {
                // The call reports `DONE` as soon as the subagent is started, not when it is done.
                call_id: format!("step-{index}-{i}"),
                agent_id: either(sa, "conversation_id", "conversationId"),
                name: if role.is_empty() { kind.clone() } else { role },
                agent_type: kind,
                prompt,
                status: failed.then_some(SubagentStatus::Failed),
                log_path: file_uri_to_path(&either(sa, "log_uri", "logUri")),
                ..Default::default()
            }
        })
        .collect()
}

fn file_uri_to_path(uri: &str) -> String {
    let Some(rest) = uri.strip_prefix("file:///") else {
        return String::new();
    };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| rest.get(i + 1..i + 3))
            .flatten()
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(b) => {
                out.push(b);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Codex reports its agent threads through `collab_tool_call` items, with each thread's state and
/// last message.
fn codex_updates(obj: &Value) -> Vec<SubagentUpdate> {
    let Some(item) = obj
        .get("item")
        .filter(|i| str_of(i, "type") == "collab_tool_call")
    else {
        return Vec::new();
    };
    let spawned = str_of(item, "tool") == "spawn_agent";
    let prompt = if spawned { str_of(item, "prompt") } else { "" };
    let states = item.get("agents_states").and_then(Value::as_object);
    let mut ids: Vec<&str> = item
        .get("receiver_thread_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for id in states.into_iter().flat_map(|m| m.keys()) {
        if !ids.contains(&id.as_str()) {
            ids.push(id);
        }
    }
    ids.into_iter()
        .map(|id| {
            let state = states.and_then(|m| m.get(id));
            let status = match state.map(|s| str_of(s, "status")).unwrap_or("") {
                "completed" | "shutdown" => Some(SubagentStatus::Done),
                "errored" | "interrupted" | "not_found" => Some(SubagentStatus::Failed),
                _ => None,
            };
            SubagentUpdate {
                agent_id: id.to_string(),
                name: first_line(prompt, 40),
                prompt: prompt.to_string(),
                status,
                result: state
                    .filter(|_| status.is_some())
                    .map(|s| str_of(s, "message").to_string())
                    .unwrap_or_default(),
                known_only: !spawned,
                ..Default::default()
            }
        })
        .collect()
}

/// Incremental reader of a subagent's own transcript.
#[derive(Default)]
struct Transcript {
    path: PathBuf,
    offset: u64,
    /// `(step index in the transcript, action)`; Antigravity rewrites a step until it is final.
    actions: Vec<(i64, SubagentAction)>,
    dropped: usize,
    tools: usize,
    prompt: String,
    last_text: String,
    /// The last thing it did was to answer.
    answered: bool,
}

impl Transcript {
    /// Read what was added. `true` when something was.
    fn poll(&mut self) -> bool {
        let Ok(mut file) = std::fs::File::open(&self.path) else {
            return false;
        };
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len <= self.offset || file.seek(SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut any = false;
        loop {
            let mut line: Vec<u8> = Vec::new();
            let mut size = 0u64;
            let mut whole = false;
            loop {
                let Ok(buf) = reader.fill_buf() else { break };
                if buf.is_empty() {
                    break;
                }
                let end = buf.iter().position(|b| *b == b'\n');
                let take = end.map_or(buf.len(), |i| i + 1);
                if line.len() + take <= MAX_LOG_LINE_BYTES {
                    line.extend_from_slice(&buf[..take]);
                }
                size += take as u64;
                reader.consume(take);
                if end.is_some() {
                    whole = true;
                    break;
                }
            }
            if !whole {
                // A line still being written: read it again next time.
                return any;
            }
            self.offset += size;
            if line.len() as u64 != size {
                continue;
            }
            if let Ok(row) = serde_json::from_slice::<Value>(&line) {
                any |= self.claude_row(&row) || self.agy_row(&row);
            }
        }
    }

    fn push(&mut self, index: i64, kind: &str, label: &str, detail: String) {
        if detail.trim().is_empty() && kind != "tool" {
            return;
        }
        if kind == "tool" {
            self.tools += 1;
        }
        self.actions.push((
            index,
            SubagentAction {
                kind: kind.to_string(),
                label: label.to_string(),
                detail,
            },
        ));
        if self.actions.len() > MAX_STEPS {
            self.actions.remove(0);
            self.dropped += 1;
        }
    }

    fn claude_row(&mut self, row: &Value) -> bool {
        let content = row.pointer("/message/content");
        match (str_of(row, "type"), content) {
            ("user", Some(content)) => {
                let text = text_of(content);
                if self.prompt.is_empty() && !text.is_empty() {
                    self.prompt = cap(&text, MAX_TEXT_CHARS);
                }
                self.answered = false;
                true
            }
            ("assistant", Some(Value::Array(blocks))) => {
                let final_message = str_of(&row["message"], "stop_reason") == "end_turn";
                for b in blocks {
                    match str_of(b, "type") {
                        "thinking" => {
                            self.push(-1, "thinking", "Thinking", cap(str_of(b, "thinking"), MAX_TEXT_CHARS));
                        }
                        "tool_use" => {
                            let args = b.get("input").map(Value::to_string).unwrap_or_default();
                            self.push(-1, "tool", str_of(b, "name"), cap(&args, MAX_ARGS_CHARS));
                            self.answered = false;
                        }
                        "text" => {
                            let text = cap(str_of(b, "text"), MAX_TEXT_CHARS);
                            if !final_message {
                                self.push(-1, "thinking", "Thinking", text.clone());
                            }
                            self.last_text = text;
                            self.answered = final_message;
                        }
                        _ => {}
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn agy_row(&mut self, row: &Value) -> bool {
        let Some(index) = row.get("step_index").and_then(Value::as_i64) else {
            return false;
        };
        let content = cap(str_of(row, "content"), MAX_TEXT_CHARS);
        let status = str_of(row, "status");
        match str_of(row, "type") {
            "USER_INPUT" => {
                if self.prompt.is_empty() {
                    self.prompt = content;
                }
                self.answered = false;
            }
            "PLANNER_RESPONSE" => {
                let again: Vec<_> = self.actions.iter().filter(|(i, _)| *i == index).collect();
                self.tools -= again.iter().filter(|(_, a)| a.kind == "tool").count();
                self.actions.retain(|(i, _)| *i != index);
                let calls = row.get("tool_calls").and_then(Value::as_array);
                let thinking = cap(str_of(row, "thinking"), MAX_TEXT_CHARS);
                self.push(index, "thinking", "Thinking", thinking);
                let calls = calls.map(Vec::as_slice).unwrap_or_default();
                for call in calls {
                    let args = call.get("args").map(Value::to_string).unwrap_or_default();
                    self.push(index, "tool", str_of(call, "name"), cap(&args, MAX_ARGS_CHARS));
                }
                if !content.is_empty() {
                    if !calls.is_empty() {
                        self.push(index, "thinking", "Thinking", content.clone());
                    }
                    self.last_text = content;
                }
                self.answered = calls.is_empty() && status == "DONE";
            }
            "ERROR_MESSAGE" => {
                self.push(index, "error", "Error", cap(str_of(row, "error"), MAX_ARGS_CHARS));
                self.answered = false;
            }
            _ => self.answered = false,
        }
        true
    }

    fn latest(&self) -> String {
        let Some((_, a)) = self.actions.last() else {
            return String::new();
        };
        match a.kind.as_str() {
            "tool" => a.label.clone(),
            _ => a.detail.trim().lines().last().map(|l| cap(l, 120)).unwrap_or_default(),
        }
    }
}

struct Entry {
    call_id: String,
    agent_id: String,
    step: RoomStepRecord,
    detail: SubagentDetail,
    log: Option<Transcript>,
}

/// The subagents of one running turn.
pub(crate) struct SubagentBoard {
    storage: Arc<Storage>,
    events: Arc<EventBus>,
    room_id: String,
    msg_id: i64,
    vendor: Vendor,
    counter: Arc<AtomicU64>,
    dir: PathBuf,
    entries: Vec<Entry>,
}

pub(crate) fn subagent_dir(room_data_dir: &Path, msg_id: i64) -> PathBuf {
    room_data_dir.join(format!("msg_{msg_id}_agents"))
}

impl SubagentBoard {
    pub(crate) fn new(
        storage: Arc<Storage>,
        events: Arc<EventBus>,
        room_id: &str,
        msg_id: i64,
        vendor: Vendor,
        counter: Arc<AtomicU64>,
        room_data_dir: &Path,
    ) -> Self {
        Self {
            storage,
            events,
            room_id: room_id.to_string(),
            msg_id,
            vendor,
            counter,
            dir: subagent_dir(room_data_dir, msg_id),
            entries: Vec::new(),
        }
    }

    /// Take in news. `false` when it concerns a subagent this turn does not know.
    pub(crate) fn apply(&mut self, up: SubagentUpdate) -> bool {
        let same = |a: &str, b: &str| !a.is_empty() && a == b;
        let found = self
            .entries
            .iter()
            .position(|e| same(&e.agent_id, &up.agent_id) || same(&e.call_id, &up.call_id))
            // Its transcript turned up before the file that says which call started it.
            .or_else(|| {
                let unlinked = !up.log_path.is_empty() && up.call_id.is_empty();
                self.entries.iter().position(|e| {
                    unlinked
                        && e.agent_id.is_empty()
                        && (up.name.is_empty() || e.detail.name == up.name)
                })
            });
        let ix = match found {
            Some(ix) => ix,
            None if up.known_only => return false,
            None => {
                let mut detail = SubagentDetail::default();
                detail.info.started_at = utc_now_iso();
                let no = (self.counter.fetch_add(1, Ordering::SeqCst) + 1) as i64;
                let Ok(step) =
                    self.storage
                        .append_room_step(self.msg_id, no, SUBAGENT_STEP, "", "{}")
                else {
                    return false;
                };
                self.entries.push(Entry {
                    call_id: String::new(),
                    agent_id: String::new(),
                    step,
                    detail,
                    log: None,
                });
                self.entries.len() - 1
            }
        };
        let e = &mut self.entries[ix];
        let fill = |to: &mut String, from: String| {
            if to.is_empty() {
                *to = from;
            }
        };
        fill(&mut e.call_id, up.call_id);
        fill(&mut e.agent_id, up.agent_id);
        fill(&mut e.detail.name, cap(&first_line(&up.name, 120), 120));
        fill(&mut e.detail.info.agent_type, up.agent_type);
        fill(&mut e.detail.prompt, cap(&up.prompt, MAX_TEXT_CHARS));
        if !up.result.is_empty() {
            e.detail.result = cap(&up.result, MAX_TEXT_CHARS);
        }
        if e.log.is_none() && !up.log_path.is_empty() {
            e.log = Some(Transcript {
                path: PathBuf::from(up.log_path),
                ..Default::default()
            });
        }
        if let Some(status) = up.status {
            e.set_status(status);
        }
        self.refresh(ix);
        true
    }

    /// Read what the running subagents wrote to their transcripts.
    pub(crate) fn poll(&mut self) {
        for ix in 0..self.entries.len() {
            self.refresh(ix);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The turn is over.
    pub(crate) fn finish(&mut self) {
        self.poll();
        for ix in 0..self.entries.len() {
            if self.entries[ix].detail.info.status == SubagentStatus::Running {
                self.entries[ix].set_status(SubagentStatus::Ended);
                self.save(ix);
            }
        }
    }

    fn refresh(&mut self, ix: usize) {
        self.entries[ix].read_log(self.vendor);
        self.save(ix);
    }

    /// Write the entry when it changed, and tell the window.
    fn save(&mut self, ix: usize) {
        let e = &mut self.entries[ix];
        let name = if e.detail.name.is_empty() {
            format!("Subagent {}", ix + 1)
        } else {
            e.detail.name.clone()
        };
        let file = self.dir.join(format!("{}.json", e.step.id));
        if let Ok(bytes) = serde_json::to_vec(&e.detail) {
            let _ = std::fs::create_dir_all(&self.dir);
            if std::fs::read(&file).ok().as_deref() != Some(&bytes) {
                let _ = std::fs::write(&file, bytes);
            }
        }
        let info = serde_json::to_string(&e.detail.info).unwrap_or_default();
        if e.step.label == name && e.step.detail == info {
            return;
        }
        if let Ok(Some(step)) = self.storage.update_room_step(e.step.id, &name, &info) {
            e.step = step;
            self.events.emit_ephemeral(
                "room.message.step",
                json!({
                    "room_id": self.room_id,
                    "msg_id": self.msg_id,
                    "vendor": self.vendor.as_str(),
                    "step": e.step,
                }),
                &self.room_id,
            );
        }
    }
}

impl Entry {
    fn set_status(&mut self, status: SubagentStatus) {
        let info = &mut self.detail.info;
        if info.status != status {
            info.status = status;
            info.finished_at = if status == SubagentStatus::Running {
                String::new()
            } else {
                utc_now_iso()
            };
        }
    }

    fn read_log(&mut self, vendor: Vendor) {
        let Some(log) = self.log.as_mut() else {
            return;
        };
        // Antigravity shortens long texts in `transcript.jsonl` and keeps the whole ones beside it.
        if log.offset == 0 {
            let full = log.path.with_file_name("transcript_full.jsonl");
            if log.path.file_name().is_some_and(|n| n == "transcript.jsonl") && full.is_file() {
                log.path = full;
            }
        }
        if !log.poll() {
            return;
        }
        let d = &mut self.detail;
        d.actions = log.actions.iter().map(|(_, a)| a.clone()).collect();
        d.dropped = log.dropped;
        d.info.tools = log.tools;
        d.info.latest = log.latest();
        if d.prompt.is_empty() {
            d.prompt = log.prompt.clone();
        }
        let answered = log.answered && !log.last_text.is_empty();
        if answered {
            d.result = log.last_text.clone();
        }
        match (answered, self.detail.info.status) {
            (true, SubagentStatus::Running) => self.set_status(SubagentStatus::Done),
            // Antigravity can give a finished subagent more to do.
            (false, SubagentStatus::Done) if vendor == Vendor::Agy => {
                self.set_status(SubagentStatus::Running)
            }
            _ => {}
        }
    }
}

impl ParleyEngine {
    /// What a subagent was asked, did and answered. `step_id` is its entry in the message's steps.
    pub fn read_subagent(&self, room_id: &str, msg_id: i64, step_id: i64) -> Result<SubagentDetail> {
        let known = self
            .inner
            .storage
            .get_room_message(msg_id)?
            .is_some_and(|m| m.room_id == room_id && m.steps.iter().any(|s| s.id == step_id));
        if !known {
            return Err(ParleyError::NotFound(format!("Subagent `{step_id}` not found")));
        }
        let dir = subagent_dir(&self.config_snapshot().room_data_dir(room_id), msg_id);
        let bytes = std::fs::read(dir.join(format!("{step_id}.json")))?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn updates(vendor: Vendor, line: &Value) -> Vec<SubagentUpdate> {
        updates_from_line(vendor, line)
    }

    #[test]
    fn claude_calls_results_and_tracker_lines_name_the_same_subagent() {
        let call = json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":"toolu_1","name":"Agent","input":{"description":"查资料","subagent_type":"Explore","prompt":"找出入口"}},
            {"type":"tool_use","id":"toolu_2","name":"Read","input":{"file_path":"a.rs"}}]}});
        let up = updates(Vendor::Claude, &call);
        assert_eq!(up.len(), 1);
        assert_eq!((up[0].call_id.as_str(), up[0].name.as_str()), ("toolu_1", "查资料"));

        let launched = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1",
            "content":[{"type":"text","text":"Async agent launched"}]}]},
            "toolUseResult":{"status":"async_launched","agentId":"a58"}});
        let up = updates(Vendor::Claude, &launched);
        assert_eq!((up[0].agent_id.as_str(), up[0].status, up[0].result.as_str()), ("a58", None, ""));

        let done = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_1",
            "content":[{"type":"text","text":"入口是 main.rs"},{"type":"text","text":"agentId: a58 (for SendMessage)"}]}]}});
        let up = updates(Vendor::Claude, &done);
        assert_eq!((up[0].status, up[0].result.as_str()), (Some(SubagentStatus::Done), "入口是 main.rs"));
        assert!(up[0].known_only, "every tool result looks like this");

        // A subagent's own lines are not the member's.
        let nested = json!({"type":"assistant","parent_tool_use_id":"toolu_1","message":call["message"]});
        assert!(updates(Vendor::Claude, &nested).is_empty());
    }

    #[test]
    fn agy_and_codex_updates() {
        let line = json!({"event":"step_update","step_update":{"step_index":7,"state":"DONE","step_type":"subagent",
            "subagent_info":{"subagents":[{"type_name":"research","role":"B2B Visual","initial_prompt":"画图",
            "conversation_id":"c-1","log_uri":"file:///C:/Users/a%20b/brain/c-1/transcript.jsonl"}]}}});
        let up = &updates(Vendor::Agy, &line)[0];
        assert_eq!(up.name, "B2B Visual");
        assert_eq!(up.log_path, "C:/Users/a b/brain/c-1/transcript.jsonl");
        assert_eq!(up.status, None, "started is not finished");

        let line = json!({"type":"item.completed","item":{"type":"collab_tool_call","tool":"wait",
            "receiver_thread_ids":["t1"],"agents_states":{"t1":{"status":"completed","message":"好了"}}}});
        let up = &updates(Vendor::Codex, &line)[0];
        assert_eq!((up.agent_id.as_str(), up.status, up.result.as_str()), ("t1", Some(SubagentStatus::Done), "好了"));
        assert!(up.known_only);
    }

    #[test]
    fn transcripts_are_read_as_they_grow() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("transcript.jsonl");
        let row = |v: Value| format!("{v}\n");
        let mut text = row(json!({"step_index":0,"type":"USER_INPUT","status":"DONE","content":"画一张图"}));
        text += &row(json!({"step_index":1,"type":"PLANNER_RESPONSE","status":"DONE","thinking":"先想构图",
            "tool_calls":[{"name":"generate_image","args":{"Prompt":"x"}}]}));
        text += "{\"step_index\":2,\"type\":\"PLANNER_RESP";
        std::fs::write(&path, &text).unwrap();
        let mut t = Transcript { path: path.clone(), ..Default::default() };
        assert!(t.poll());
        assert_eq!((t.prompt.as_str(), t.tools, t.answered), ("画一张图", 1, false));
        assert_eq!(t.latest(), "generate_image");
        assert!(!t.poll(), "half a line is not news");

        let rest = "ONSE\",\"status\":\"DONE\",\"content\":\"Generated a.jpg\"}\n";
        std::fs::write(&path, format!("{text}{rest}")).unwrap();
        assert!(t.poll());
        assert!(t.answered);
        assert_eq!(t.last_text, "Generated a.jpg");

        // Claude's format, with a line too big to keep.
        let path = tmp.path().join("agent-1.jsonl");
        let mut text = row(json!({"type":"user","message":{"content":"找入口"}}));
        text += &row(json!({"type":"api-request-blob","message":"x".repeat(MAX_LOG_LINE_BYTES + 10)}));
        text += &row(json!({"type":"assistant","message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Grep","input":{"pattern":"main"}}]}}));
        text += &row(json!({"type":"assistant","message":{"stop_reason":"end_turn","content":[{"type":"text","text":"在 main.rs"}]}}));
        std::fs::write(&path, text).unwrap();
        let mut t = Transcript { path, ..Default::default() };
        assert!(t.poll());
        assert_eq!((t.prompt.as_str(), t.tools, t.answered, t.last_text.as_str()), ("找入口", 1, true, "在 main.rs"));
    }
}
