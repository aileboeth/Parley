//! SQLite WAL persistence methods for group chat rooms, members, messages, and tool steps.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use rusqlite::{params, OptionalExtension, Row};

use crate::error::{ParleyError, Result};
use crate::models::Vendor;
use crate::rooms::models::{
    RoomAttachment, RoomCollabMode, RoomEditMode, RoomImageAttachment, RoomMemberRecord,
    RoomMessageRecord, RoomMessageStatus, RoomMessageWindow, RoomRecord, RoomSearchHit,
    RoomSearchRequest, RoomSearchResult, RoomSender, RoomStepRecord, RoomTurnMode,
};
use crate::storage::{utc_now_iso, Storage};

#[derive(Debug, Clone)]
pub struct NewRoomRecord {
    pub room_id: String,
    pub title: String,
    pub repo_path: String,
    pub base_branch: String,
    pub edit_mode: RoomEditMode,
    pub auto_chat_enabled: bool,
    pub auto_chat_max_rounds: u8,
    pub write_lock_sticky: bool,
    pub custom_system_prompt: String,
    pub title_is_default: bool,
    pub collab_mode: RoomCollabMode,
}

#[derive(Debug, Default, Clone)]
pub struct RoomUpdateFields {
    pub title: Option<String>,
    pub repo_path: Option<String>,
    pub base_branch: Option<String>,
    pub edit_mode: Option<RoomEditMode>,
    pub auto_chat_enabled: Option<bool>,
    pub auto_chat_max_rounds: Option<u8>,
    pub write_lock_sticky: Option<bool>,
    pub archived: Option<bool>,
    pub custom_system_prompt: Option<String>,
    pub title_is_default: Option<bool>,
    pub collab_mode: Option<RoomCollabMode>,
}

#[derive(Debug, Default, Clone)]
pub struct RoomMemberUpdateFields {
    pub enabled: Option<bool>,
    pub native_session_id: Option<String>,
    pub session_cwd: Option<String>,
    pub branch_name: Option<String>,
    pub last_seen_msg_id: Option<i64>,
    pub last_seen_display_seq: Option<i64>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub add_input_tokens: i64,
    pub add_cache_read_tokens: i64,
    pub add_output_tokens: i64,
    pub last_turn_context_tokens: Option<u64>,
    /// Absolute turn count override (applied before `increment_turn_count`).
    pub turn_count: Option<u64>,
    pub increment_turn_count: bool,
    pub last_state_fingerprint: Option<String>,
    pub last_active_at: Option<String>,
    pub frozen_system_prompt: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewRoomMessage {
    pub room_id: String,
    pub sender: RoomSender,
    pub status: RoomMessageStatus,
    pub mode: RoomTurnMode,
    pub content_md: String,
    pub mentions: Vec<Vendor>,
    pub reply_to_msg_id: Option<i64>,
    pub auto_round: u8,
    pub attachment: Option<RoomAttachment>,
    pub images: Vec<RoomImageAttachment>,
}

#[derive(Debug, Default, Clone)]
pub struct RoomMessageFinish {
    pub status: RoomMessageStatus,
    pub content_md: String,
    pub mentions: Vec<Vendor>,
    pub attachment: Option<RoomAttachment>,
    pub duration_sec: f64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub error: String,
}

fn parse_mentions_json(raw: &str) -> Vec<Vendor> {
    serde_json::from_str::<Vec<String>>(raw)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|s| Vendor::from_str(&s).ok())
        .collect()
}

fn parse_attachment_json(raw: &str) -> Option<RoomAttachment> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<RoomAttachment>(trimmed).ok()
}

fn parse_images_json(raw: &str) -> Vec<RoomImageAttachment> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "[]" {
        return Vec::new();
    }
    serde_json::from_str::<Vec<RoomImageAttachment>>(trimmed).unwrap_or_default()
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut out: String = single_line.chars().take(max_chars).collect();
    if single_line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn row_to_room(r: &Row<'_>) -> rusqlite::Result<RoomRecord> {
    let edit_mode_s: String = r.get("edit_mode")?;
    let preview_raw: String = r.get("last_message_preview").unwrap_or_default();
    Ok(RoomRecord {
        room_id: r.get("room_id")?,
        title: r.get("title")?,
        repo_path: r.get("repo_path")?,
        base_branch: r.get("base_branch")?,
        edit_mode: RoomEditMode::from_str(&edit_mode_s).unwrap_or(RoomEditMode::Isolated),
        auto_chat_enabled: r.get::<_, i64>("auto_chat_enabled")? != 0,
        auto_chat_max_rounds: r.get::<_, i64>("auto_chat_max_rounds")?.clamp(0, 255) as u8,
        write_lock_sticky: r.get::<_, i64>("write_lock_sticky")? != 0,
        archived: r.get::<_, i64>("archived")? != 0,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        last_message_at: r.get("last_message_at")?,
        message_count: r.get("message_count").unwrap_or(0),
        last_message_preview: truncate_preview(&preview_raw, 100),
        active_run_count: 0,
        auto_chat_round: 0,
        custom_system_prompt: r
            .get::<_, Option<String>>("custom_system_prompt")
            .ok()
            .flatten()
            .unwrap_or_default(),
        title_is_default: r
            .get::<_, Option<i64>>("title_is_default")
            .ok()
            .flatten()
            .unwrap_or(0)
            != 0,
        is_git_repo: false,
        has_git_head: false,
        collab_mode: r
            .get::<_, Option<String>>("collab_mode")
            .ok()
            .flatten()
            .and_then(|s| RoomCollabMode::from_str(&s).ok())
            .unwrap_or_default(),
    })
}

fn row_to_member(r: &Row<'_>) -> rusqlite::Result<RoomMemberRecord> {
    let vendor_s: String = r.get("vendor")?;
    let vendor = Vendor::from_str(&vendor_s).unwrap_or(Vendor::Claude);
    Ok(RoomMemberRecord {
        room_id: r.get("room_id")?,
        vendor,
        enabled: r.get::<_, i64>("enabled")? != 0,
        native_session_id: r.get("native_session_id")?,
        session_cwd: r.get("session_cwd")?,
        branch_name: r.get("branch_name")?,
        last_seen_msg_id: r.get("last_seen_msg_id")?,
        last_seen_display_seq: r
            .get::<_, Option<i64>>("last_seen_display_seq")
            .ok()
            .flatten()
            .unwrap_or_else(|| r.get::<_, i64>("last_seen_msg_id").unwrap_or(0)),
        model: r.get("model")?,
        effort: r.get("effort")?,
        total_input_tokens: r.get("total_input_tokens")?,
        total_cache_read_tokens: r.get("total_cache_read_tokens")?,
        total_output_tokens: r.get("total_output_tokens")?,
        updated_at: r.get("updated_at")?,
        last_turn_context_tokens: r
            .get::<_, Option<i64>>("last_turn_context_tokens")
            .ok()
            .flatten()
            .unwrap_or(0)
            .max(0) as u64,
        turn_count: r
            .get::<_, Option<i64>>("turn_count")
            .ok()
            .flatten()
            .unwrap_or(0)
            .max(0) as u64,
        last_state_fingerprint: r
            .get::<_, Option<String>>("last_state_fingerprint")
            .ok()
            .flatten()
            .unwrap_or_default(),
        last_active_at: r
            .get::<_, Option<String>>("last_active_at")
            .ok()
            .flatten()
            .filter(|s| !s.is_empty()),
        frozen_system_prompt: r
            .get::<_, Option<String>>("frozen_system_prompt")
            .ok()
            .flatten()
            .unwrap_or_default(),
    })
}

fn row_to_message(r: &Row<'_>) -> rusqlite::Result<RoomMessageRecord> {
    let sender_s: String = r.get("sender_type")?;
    let status_s: String = r.get("status")?;
    let mode_s: String = r.get("mode")?;
    let mentions_raw: String = r.get("mentions_json")?;
    let attachment_raw: String = r
        .get::<_, Option<String>>("attachment_json")
        .ok()
        .flatten()
        .unwrap_or_default();
    let images_raw: String = r
        .get::<_, Option<String>>("images_json")
        .ok()
        .flatten()
        .unwrap_or_default();
    Ok(RoomMessageRecord {
        msg_id: r.get("msg_id")?,
        display_seq: r.get::<_, Option<i64>>("display_seq").ok().flatten(),
        room_id: r.get("room_id")?,
        sender: RoomSender::from_str(&sender_s).unwrap_or(RoomSender::System),
        status: RoomMessageStatus::from_str(&status_s).unwrap_or(RoomMessageStatus::Done),
        mode: RoomTurnMode::from_str(&mode_s).unwrap_or(RoomTurnMode::Readonly),
        content_md: r.get("content_md")?,
        mentions: parse_mentions_json(&mentions_raw),
        reply_to_msg_id: r.get("reply_to_msg_id")?,
        auto_round: r.get::<_, i64>("auto_round")?.clamp(0, 255) as u8,
        attachment: parse_attachment_json(&attachment_raw),
        images: parse_images_json(&images_raw),
        steps: Vec::new(),
        duration_sec: r.get("duration_sec")?,
        input_tokens: r.get("input_tokens")?,
        cache_read_tokens: r.get("cache_read_tokens")?,
        output_tokens: r.get("output_tokens")?,
        error: r.get("error")?,
        created_at: r.get("created_at")?,
        finished_at: r.get("finished_at")?,
    })
}

fn row_to_step(r: &Row<'_>) -> rusqlite::Result<RoomStepRecord> {
    Ok(RoomStepRecord {
        id: r.get("id")?,
        msg_id: r.get("msg_id")?,
        step_no: r.get("step_no")?,
        kind: r.get("kind")?,
        label: r.get("label")?,
        detail: r.get("detail")?,
        ts: r.get("ts")?,
    })
}

const ROOM_SELECT_SQL: &str = r#"
SELECT
    r.*,
    (SELECT COUNT(*) FROM room_messages m WHERE m.room_id = r.room_id) AS message_count,
    COALESCE(
        (SELECT CASE
                    WHEN m.content_md != '' THEN m.content_md
                    ELSE '[Image]'
                END
         FROM room_messages m
         WHERE m.room_id = r.room_id
           AND m.display_seq IS NOT NULL
           AND (
               m.content_md != ''
               OR (COALESCE(m.images_json, '[]') != '' AND COALESCE(m.images_json, '[]') != '[]')
           )
           AND NOT (
               m.sender_type = 'system'
               AND (
                   COALESCE(m.attachment_json, '') LIKE '%"kind":"arbiter_decision"%'
                   OR COALESCE(m.attachment_json, '') LIKE '%"kind": "arbiter_decision"%'
               )
           )
         ORDER BY m.display_seq DESC, m.msg_id DESC LIMIT 1),
        ''
    ) AS last_message_preview
FROM rooms r
"#;

fn attach_steps_for_messages(
    conn: &rusqlite::Connection,
    room_id: &str,
    msgs: &mut [RoomMessageRecord],
) -> Result<()> {
    if msgs.is_empty() {
        return Ok(());
    }
    let mut step_map: HashMap<i64, Vec<RoomStepRecord>> = HashMap::new();
    for chunk in msgs.chunks(400) {
        let placeholders = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            r#"
            SELECT s.* FROM room_message_steps s
            INNER JOIN room_messages m ON m.msg_id = s.msg_id
            WHERE m.room_id = ?1 AND s.msg_id IN ({placeholders})
            ORDER BY s.msg_id ASC, s.step_no ASC, s.id ASC
            "#
        );
        let mut vals: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        vals.push(room_id.to_string().into());
        for m in chunk {
            vals.push(m.msg_id.into());
        }
        let mut step_stmt = conn.prepare(&sql)?;
        for s in step_stmt.query_map(rusqlite::params_from_iter(vals.iter()), row_to_step)? {
            let step = s?;
            step_map.entry(step.msg_id).or_default().push(step);
        }
    }
    for m in msgs.iter_mut() {
        if let Some(steps) = step_map.remove(&m.msg_id) {
            m.steps = steps;
        }
    }
    Ok(())
}

fn fetch_active_room_messages(
    conn: &rusqlite::Connection,
    room_id: &str,
) -> Result<Vec<RoomMessageRecord>> {
    let mut stmt = conn.prepare(
        r#"
        SELECT * FROM room_messages
        WHERE room_id = ?1 AND display_seq IS NULL
        ORDER BY CASE status WHEN 'streaming' THEN 0 ELSE 1 END ASC, created_at ASC, msg_id ASC
        "#,
    )?;
    let rows = stmt
        .query_map(params![room_id], row_to_message)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

impl Storage {
    /// Ensure additive UX columns on `rooms`, `room_members`, and `room_messages` exist.
    /// Safe & idempotent on upgraded DBs (all columns are already migrated once in `Storage::open`).
    pub fn ensure_room_ux_columns(&self) -> Result<()> {
        let conn = self.conn_lock();
        crate::storage::migrate_room_columns(&conn)
    }

    pub fn create_room(&self, rec: &NewRoomRecord, enabled_vendors: &[Vendor]) -> Result<RoomRecord> {
        let now = utc_now_iso();
        {
            let mut conn = self.conn_lock();
            let tx = conn.transaction()?;
            tx.execute(
                r#"
                INSERT INTO rooms (
                    room_id, title, repo_path, base_branch, edit_mode,
                    auto_chat_enabled, auto_chat_max_rounds, write_lock_sticky,
                    archived, created_at, updated_at, last_message_at, custom_system_prompt,
                    title_is_default, collab_mode
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?9, '', ?10, ?11, ?12)
                "#,
                params![
                    rec.room_id,
                    rec.title,
                    rec.repo_path,
                    rec.base_branch,
                    rec.edit_mode.as_str(),
                    if rec.auto_chat_enabled { 1 } else { 0 },
                    rec.auto_chat_max_rounds as i64,
                    if rec.write_lock_sticky { 1 } else { 0 },
                    now,
                    rec.custom_system_prompt,
                    if rec.title_is_default { 1 } else { 0 },
                    rec.collab_mode.as_str(),
                ],
            )?;

            for vendor in Vendor::ALL {
                let enabled = if enabled_vendors.is_empty() {
                    true
                } else {
                    enabled_vendors.contains(&vendor)
                };
                let branch_name = if rec.repo_path.is_empty() {
                    String::new()
                } else {
                    format!("parley/{}-{}", rec.room_id, vendor.as_str())
                };
                tx.execute(
                    r#"
                    INSERT INTO room_members (
                        room_id, vendor, enabled, native_session_id, session_cwd,
                        branch_name, last_seen_msg_id, last_seen_display_seq, model, effort,
                        total_input_tokens, total_cache_read_tokens, total_output_tokens,
                        updated_at
                    ) VALUES (?1, ?2, ?3, '', '', ?4, 0, 0, '', '', 0, 0, 0, ?5)
                    "#,
                    params![
                        rec.room_id,
                        vendor.as_str(),
                        if enabled { 1 } else { 0 },
                        branch_name,
                        now,
                    ],
                )?;
            }
            tx.commit()?;
        }
        self.get_room(&rec.room_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Room `{}` not found after create", rec.room_id)))
    }

    pub fn get_room(&self, room_id: &str) -> Result<Option<RoomRecord>> {
        let conn = self.conn_lock();
        let sql = format!("{ROOM_SELECT_SQL} WHERE r.room_id = ?1");
        let rec = conn
            .query_row(&sql, params![room_id], row_to_room)
            .optional()?;
        Ok(rec)
    }

    pub fn list_rooms(&self, include_archived: bool, repo_path: Option<&str>) -> Result<Vec<RoomRecord>> {
        let conn = self.conn_lock();
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if !include_archived {
            clauses.push("r.archived = 0".to_string());
        }
        if let Some(rp) = repo_path {
            if cfg!(windows) {
                clauses.push("(r.repo_path = ? OR lower(r.repo_path) = lower(?))".to_string());
                values.push(rusqlite::types::Value::Text(rp.to_string()));
                values.push(rusqlite::types::Value::Text(rp.to_string()));
            } else {
                clauses.push("r.repo_path = ?".to_string());
                values.push(rusqlite::types::Value::Text(rp.to_string()));
            }
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let sql = format!(
            "{ROOM_SELECT_SQL}{where_sql} ORDER BY CASE WHEN r.last_message_at != '' THEN r.last_message_at ELSE r.updated_at END DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), row_to_room)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn update_room(&self, room_id: &str, patch: &RoomUpdateFields) -> Result<RoomRecord> {
        let now = utc_now_iso();
        let conn = self.conn_lock();
        let sql = format!("{ROOM_SELECT_SQL} WHERE r.room_id = ?1");
        let Some(mut cur) = conn
            .query_row(&sql, params![room_id], row_to_room)
            .optional()?
        else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        if let Some(t) = &patch.title {
            cur.title = t.clone();
            if patch.title_is_default.is_none() {
                cur.title_is_default = false;
            }
        }
        if let Some(rp) = &patch.repo_path {
            cur.repo_path = rp.clone();
        }
        if let Some(bb) = &patch.base_branch {
            cur.base_branch = bb.clone();
        }
        if let Some(em) = patch.edit_mode {
            cur.edit_mode = em;
        }
        if let Some(ac) = patch.auto_chat_enabled {
            cur.auto_chat_enabled = ac;
        }
        if let Some(mr) = patch.auto_chat_max_rounds {
            cur.auto_chat_max_rounds = mr;
        }
        if let Some(ws) = patch.write_lock_sticky {
            cur.write_lock_sticky = ws;
        }
        if let Some(ar) = patch.archived {
            cur.archived = ar;
        }
        if let Some(csp) = &patch.custom_system_prompt {
            cur.custom_system_prompt = csp.clone();
        }
        if let Some(tid) = patch.title_is_default {
            cur.title_is_default = tid;
        }
        if let Some(cm) = patch.collab_mode {
            cur.collab_mode = cm;
        }
        conn.execute(
            r#"
            UPDATE rooms
            SET title = ?1, repo_path = ?2, base_branch = ?3, edit_mode = ?4,
                auto_chat_enabled = ?5, auto_chat_max_rounds = ?6,
                write_lock_sticky = ?7, archived = ?8, updated_at = ?9,
                custom_system_prompt = ?11, title_is_default = ?12, collab_mode = ?13
            WHERE room_id = ?10
            "#,
            params![
                cur.title,
                cur.repo_path,
                cur.base_branch,
                cur.edit_mode.as_str(),
                if cur.auto_chat_enabled { 1 } else { 0 },
                cur.auto_chat_max_rounds as i64,
                if cur.write_lock_sticky { 1 } else { 0 },
                if cur.archived { 1 } else { 0 },
                now,
                room_id,
                cur.custom_system_prompt,
                if cur.title_is_default { 1 } else { 0 },
                cur.collab_mode.as_str(),
            ],
        )?;
        conn.query_row(&sql, params![room_id], row_to_room)
            .optional()?
            .ok_or_else(|| ParleyError::NotFound(format!("Room `{room_id}` not found")))
    }

    pub fn delete_room(&self, room_id: &str) -> Result<bool> {
        let conn = self.conn_lock();
        let n = conn.execute("DELETE FROM rooms WHERE room_id = ?1", params![room_id])?;
        Ok(n > 0)
    }

    // --- Room Members ---

    pub fn list_room_members(&self, room_id: &str) -> Result<Vec<RoomMemberRecord>> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT * FROM room_members
            WHERE room_id = ?1
            ORDER BY CASE vendor WHEN 'claude' THEN 0 WHEN 'codex' THEN 1 ELSE 2 END
            "#,
        )?;
        let rows = stmt.query_map(params![room_id], row_to_member)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_room_member(&self, room_id: &str, vendor: Vendor) -> Result<Option<RoomMemberRecord>> {
        let conn = self.conn_lock();
        let rec = conn
            .query_row(
                "SELECT * FROM room_members WHERE room_id = ?1 AND vendor = ?2",
                params![room_id, vendor.as_str()],
                row_to_member,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn update_room_member(
        &self,
        room_id: &str,
        vendor: Vendor,
        patch: &RoomMemberUpdateFields,
    ) -> Result<RoomMemberRecord> {
        let now = utc_now_iso();
        let conn = self.conn_lock();
        let Some(mut cur) = conn
            .query_row(
                "SELECT * FROM room_members WHERE room_id = ?1 AND vendor = ?2",
                params![room_id, vendor.as_str()],
                row_to_member,
            )
            .optional()?
        else {
            return Err(ParleyError::NotFound(format!(
                "Member `{}` not found in room `{room_id}`",
                vendor.as_str()
            )));
        };
        if let Some(en) = patch.enabled {
            cur.enabled = en;
        }
        if let Some(sid) = &patch.native_session_id {
            cur.native_session_id = sid.clone();
        }
        if let Some(cwd) = &patch.session_cwd {
            cur.session_cwd = cwd.clone();
        }
        if let Some(br) = &patch.branch_name {
            cur.branch_name = br.clone();
        }
        if let Some(seen) = patch.last_seen_msg_id {
            cur.last_seen_msg_id = seen;
        }
        if let Some(seen_seq) = patch.last_seen_display_seq {
            cur.last_seen_display_seq = seen_seq;
        }
        if let Some(m) = &patch.model {
            cur.model = m.clone();
        }
        if let Some(e) = &patch.effort {
            cur.effort = e.clone();
        }
        cur.total_input_tokens += patch.add_input_tokens;
        cur.total_cache_read_tokens += patch.add_cache_read_tokens;
        cur.total_output_tokens += patch.add_output_tokens;
        if let Some(ctx) = patch.last_turn_context_tokens {
            cur.last_turn_context_tokens = ctx;
        }
        if let Some(tc) = patch.turn_count {
            cur.turn_count = tc;
        }
        if patch.increment_turn_count {
            cur.turn_count = cur.turn_count.saturating_add(1);
        }
        if let Some(fp) = &patch.last_state_fingerprint {
            cur.last_state_fingerprint = fp.clone();
        }
        if let Some(ts) = &patch.last_active_at {
            cur.last_active_at = if ts.is_empty() { None } else { Some(ts.clone()) };
        }
        if let Some(fsp) = &patch.frozen_system_prompt {
            cur.frozen_system_prompt = fsp.clone();
        } else if patch.native_session_id.as_deref() == Some("") {
            cur.frozen_system_prompt.clear();
        }
        conn.execute(
            r#"
            UPDATE room_members
            SET enabled = ?1, native_session_id = ?2, session_cwd = ?3,
                branch_name = ?4, last_seen_msg_id = ?5, model = ?6, effort = ?7,
                total_input_tokens = ?8, total_cache_read_tokens = ?9,
                total_output_tokens = ?10, updated_at = ?11,
                last_turn_context_tokens = ?14, turn_count = ?15,
                last_state_fingerprint = ?16, last_active_at = ?17,
                frozen_system_prompt = ?18, last_seen_display_seq = ?19
            WHERE room_id = ?12 AND vendor = ?13
            "#,
            params![
                if cur.enabled { 1 } else { 0 },
                cur.native_session_id,
                cur.session_cwd,
                cur.branch_name,
                cur.last_seen_msg_id,
                cur.model,
                cur.effort,
                cur.total_input_tokens,
                cur.total_cache_read_tokens,
                cur.total_output_tokens,
                now,
                room_id,
                vendor.as_str(),
                cur.last_turn_context_tokens.min(i64::MAX as u64) as i64,
                cur.turn_count.min(i64::MAX as u64) as i64,
                cur.last_state_fingerprint,
                cur.last_active_at,
                cur.frozen_system_prompt,
                cur.last_seen_display_seq,
            ],
        )?;
        conn.query_row(
            "SELECT * FROM room_members WHERE room_id = ?1 AND vendor = ?2",
            params![room_id, vendor.as_str()],
            row_to_member,
        )
        .optional()?
        .ok_or_else(|| ParleyError::NotFound(format!("Room member not found: {room_id}/{vendor}")))
    }

    pub fn reset_room_member_sessions(&self, room_id: &str, vendors: &[Vendor]) -> Result<()> {
        let now = utc_now_iso();
        let conn = self.conn_lock();
        for v in vendors {
            conn.execute(
                r#"
                UPDATE room_members
                SET native_session_id = '', session_cwd = '', last_seen_msg_id = 0,
                    last_seen_display_seq = 0,
                    total_input_tokens = 0, total_cache_read_tokens = 0, total_output_tokens = 0,
                    last_turn_context_tokens = 0, turn_count = 0, last_state_fingerprint = '',
                    frozen_system_prompt = '', last_active_at = NULL, updated_at = ?1
                WHERE room_id = ?2 AND vendor = ?3
                "#,
                params![now, room_id, v.as_str()],
            )?;
        }
        Ok(())
    }

    /// Drop a single member's native session binding (dead / rolled-over / compacted session)
    /// while keeping cumulative token stats and the incremental cursor.
    pub fn clear_room_member_session(&self, room_id: &str, vendor: Vendor) -> Result<()> {
        let now = utc_now_iso();
        let conn = self.conn_lock();
        conn.execute(
            r#"
            UPDATE room_members
            SET native_session_id = '', session_cwd = '', last_turn_context_tokens = 0,
                turn_count = 0, last_state_fingerprint = '', frozen_system_prompt = '',
                updated_at = ?1
            WHERE room_id = ?2 AND vendor = ?3
            "#,
            params![now, room_id, vendor.as_str()],
        )?;
        Ok(())
    }

    pub fn list_all_room_ids(&self) -> Result<HashSet<String>> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare("SELECT room_id FROM rooms")?;
        let ids = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<HashSet<_>, _>>()?;
        Ok(ids)
    }

    /// Distinct non-empty repository paths bound to any room.
    pub fn list_room_repo_paths(&self) -> Result<Vec<String>> {
        let conn = self.conn_lock();
        let mut stmt =
            conn.prepare("SELECT DISTINCT repo_path FROM rooms WHERE COALESCE(repo_path, '') != ''")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn max_room_display_seq(&self, room_id: &str) -> Result<i64> {
        let conn = self.conn_lock();
        let max_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(display_seq), 0) FROM room_messages WHERE room_id = ?1 AND display_seq IS NOT NULL",
            params![room_id],
            |r| r.get(0),
        )?;
        Ok(max_seq)
    }

    pub fn max_done_room_display_seq(&self, room_id: &str) -> Result<i64> {
        let conn = self.conn_lock();
        let max_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(display_seq), 0) FROM room_messages WHERE room_id = ?1 AND status = 'done' AND display_seq IS NOT NULL",
            params![room_id],
            |r| r.get(0),
        )?;
        Ok(max_seq)
    }

    pub fn room_message_display_seq(&self, room_id: &str, msg_id: i64) -> Result<Option<i64>> {
        let conn = self.conn_lock();
        let seq = conn
            .query_row(
                "SELECT display_seq FROM room_messages WHERE room_id = ?1 AND msg_id = ?2",
                params![room_id, msg_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        Ok(seq)
    }

    /// Advance `base_ceiling_seq` across contiguous committed messages (`display_seq > base_ceiling_seq`),
    /// stopping immediately before any newer `user` message or any message in `stop_at_msg_ids`
    /// (such as blind parallel batch siblings). Keeps the watermark prefix strictly contiguous.
    pub fn refresh_turn_ceiling_display_seq(
        &self,
        room_id: &str,
        base_ceiling_seq: i64,
        stop_at_msg_ids: &HashSet<i64>,
    ) -> Result<i64> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT msg_id, display_seq, sender_type
            FROM room_messages
            WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq > ?2
            ORDER BY display_seq ASC, msg_id ASC
            "#,
        )?;
        let mut ceiling = base_ceiling_seq;
        let rows = stmt.query_map(params![room_id, base_ceiling_seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (mid, dseq, sender_s) = row?;
            if sender_s == "user" || stop_at_msg_ids.contains(&mid) {
                break;
            }
            ceiling = dseq;
        }
        Ok(ceiling)
    }

    pub fn max_room_msg_id(&self, room_id: &str) -> Result<i64> {
        let conn = self.conn_lock();
        let max_id: i64 = conn.query_row(
            "SELECT COALESCE(MAX(msg_id), 0) FROM room_messages WHERE room_id = ?1",
            params![room_id],
            |r| r.get(0),
        )?;
        Ok(max_id)
    }

    pub fn max_done_room_msg_id(&self, room_id: &str) -> Result<i64> {
        let conn = self.conn_lock();
        let max_id: i64 = conn.query_row(
            "SELECT COALESCE(MAX(msg_id), 0) FROM room_messages WHERE room_id = ?1 AND status = 'done'",
            params![room_id],
            |r| r.get(0),
        )?;
        Ok(max_id)
    }

    /// Lowest `msg_id` among currently active (`queued` / `streaming`) messages in `room_id`,
    /// optionally excluding one `msg_id` and/or one `sender_type` (e.g. a vendor's own turns).
    pub fn min_active_room_msg_id(
        &self,
        room_id: &str,
        exclude_msg_id: Option<i64>,
        exclude_sender: Option<&str>,
    ) -> Result<Option<i64>> {
        let conn = self.conn_lock();
        let min_id: Option<i64> = conn.query_row(
            "SELECT MIN(msg_id) FROM room_messages \
             WHERE room_id = ?1 \
               AND status IN ('queued', 'streaming') \
               AND (?2 IS NULL OR msg_id != ?2) \
               AND (?3 IS NULL OR sender_type != ?3)",
            params![room_id, exclude_msg_id, exclude_sender],
            |r| r.get(0),
        )?;
        Ok(min_id)
    }

    // --- Room Messages & Steps ---

    pub fn insert_room_message(&self, msg: &NewRoomMessage) -> Result<RoomMessageRecord> {
        let now = utc_now_iso();
        let mentions_json = serde_json::to_string(
            &msg.mentions
                .iter()
                .map(|v| v.as_str())
                .collect::<Vec<_>>(),
        )?;
        let attachment_json = match &msg.attachment {
            Some(att) => serde_json::to_string(att)?,
            None => String::new(),
        };
        let images_json = if msg.images.is_empty() {
            "[]".to_string()
        } else {
            serde_json::to_string(&msg.images)?
        };
        let finished_at = if msg.status.is_active() {
            String::new()
        } else {
            now.clone()
        };

        let msg_id = {
            let mut conn = self.conn_lock();
            let tx = conn.transaction()?;
            let display_seq: Option<i64> = if msg.status.is_active() {
                None
            } else {
                let next_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(display_seq), 0) + 1 FROM room_messages WHERE room_id = ?1",
                    params![msg.room_id],
                    |r| r.get(0),
                )?;
                Some(next_seq)
            };
            tx.execute(
                r#"
                INSERT INTO room_messages (
                    display_seq, room_id, sender_type, status, mode, content_md, mentions_json,
                    reply_to_msg_id, auto_round, attachment_json, images_json,
                    duration_sec, input_tokens, cache_read_tokens, output_tokens,
                    error, created_at, finished_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0.0, 0, 0, 0, '', ?12, ?13)
                "#,
                params![
                    display_seq,
                    msg.room_id,
                    msg.sender.as_str(),
                    msg.status.as_str(),
                    msg.mode.as_str(),
                    msg.content_md,
                    mentions_json,
                    msg.reply_to_msg_id,
                    msg.auto_round as i64,
                    attachment_json,
                    images_json,
                    now,
                    finished_at,
                ],
            )?;
            let id = tx.last_insert_rowid();
            tx.execute(
                "UPDATE rooms SET last_message_at = ?1, updated_at = ?1 WHERE room_id = ?2",
                params![now, msg.room_id],
            )?;
            tx.commit()?;
            id
        };

        self.get_room_message(msg_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Message {msg_id} missing after insert")))
    }

    pub fn update_room_message_status(&self, msg_id: i64, status: RoomMessageStatus) -> Result<()> {
        let conn = self.conn_lock();
        conn.execute(
            "UPDATE room_messages SET status = ?1 WHERE msg_id = ?2",
            params![status.as_str(), msg_id],
        )?;
        Ok(())
    }

    /// Change the mode of a turn that has not started yet.
    pub fn set_room_message_mode(&self, msg_id: i64, mode: RoomTurnMode) -> Result<()> {
        let conn = self.conn_lock();
        conn.execute(
            "UPDATE room_messages SET mode = ?1 WHERE msg_id = ?2",
            params![mode.as_str(), msg_id],
        )?;
        Ok(())
    }

    pub fn finish_room_message(&self, msg_id: i64, fin: &RoomMessageFinish) -> Result<RoomMessageRecord> {
        let now = utc_now_iso();
        let mentions_json = serde_json::to_string(
            &fin.mentions
                .iter()
                .map(|v| v.as_str())
                .collect::<Vec<_>>(),
        )?;
        let attachment_json = match &fin.attachment {
            Some(att) => serde_json::to_string(att)?,
            None => String::new(),
        };
        {
            let mut conn = self.conn_lock();
            let tx = conn.transaction()?;
            let (room_id, existing_seq): (String, Option<i64>) = tx
                .query_row(
                    "SELECT room_id, display_seq FROM room_messages WHERE msg_id = ?1",
                    params![msg_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| ParleyError::NotFound(format!("Message {msg_id} not found")))?;
            let assigned_seq: Option<i64> = if fin.status.is_active() {
                existing_seq
            } else if let Some(seq) = existing_seq {
                Some(seq)
            } else {
                let next_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(display_seq), 0) + 1 FROM room_messages WHERE room_id = ?1",
                    params![room_id],
                    |r| r.get(0),
                )?;
                Some(next_seq)
            };
            tx.execute(
                r#"
                UPDATE room_messages
                SET status = ?1, content_md = ?2, mentions_json = ?3,
                    attachment_json = ?4, duration_sec = ?5,
                    input_tokens = ?6, cache_read_tokens = ?7, output_tokens = ?8,
                    error = ?9, finished_at = ?10, display_seq = ?11
                WHERE msg_id = ?12
                "#,
                params![
                    fin.status.as_str(),
                    fin.content_md,
                    mentions_json,
                    attachment_json,
                    fin.duration_sec,
                    fin.input_tokens,
                    fin.cache_read_tokens,
                    fin.output_tokens,
                    fin.error,
                    now,
                    assigned_seq,
                    msg_id,
                ],
            )?;
            tx.execute(
                "UPDATE rooms SET last_message_at = ?1, updated_at = ?1 WHERE room_id = ?2",
                params![now, room_id],
            )?;
            tx.commit()?;
        }
        self.get_room_message(msg_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Message {msg_id} not found")))
    }

    pub fn update_room_message_attachment(
        &self,
        msg_id: i64,
        attachment: &RoomAttachment,
    ) -> Result<RoomMessageRecord> {
        let attachment_json = serde_json::to_string(attachment)?;
        {
            let conn = self.conn_lock();
            conn.execute(
                "UPDATE room_messages SET attachment_json = ?1 WHERE msg_id = ?2",
                params![attachment_json, msg_id],
            )?;
        }
        self.get_room_message(msg_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Message {msg_id} not found")))
    }

    pub fn append_room_step(
        &self,
        msg_id: i64,
        step_no: i64,
        kind: &str,
        label: &str,
        detail: &str,
    ) -> Result<RoomStepRecord> {
        let ts = utc_now_iso();
        let conn = self.conn_lock();
        conn.execute(
            r#"
            INSERT INTO room_message_steps (msg_id, step_no, kind, label, detail, ts)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
            params![msg_id, step_no, kind, label, detail, ts],
        )?;
        let id = conn.last_insert_rowid();
        Ok(RoomStepRecord {
            id,
            msg_id,
            step_no,
            kind: kind.to_string(),
            label: label.to_string(),
            detail: detail.to_string(),
            ts,
        })
    }

    pub fn delete_room_step(&self, step_id: i64) -> Result<()> {
        let conn = self.conn_lock();
        conn.execute("DELETE FROM room_message_steps WHERE id = ?1", params![step_id])?;
        Ok(())
    }

    pub fn update_room_step_detail(&self, step_id: i64, detail: &str) -> Result<()> {
        let ts = utc_now_iso();
        let conn = self.conn_lock();
        conn.execute(
            "UPDATE room_message_steps SET detail = ?1, ts = ?2 WHERE id = ?3",
            params![detail, ts, step_id],
        )?;
        Ok(())
    }

    pub fn update_room_step(
        &self,
        step_id: i64,
        label: &str,
        detail: &str,
    ) -> Result<Option<RoomStepRecord>> {
        let ts = utc_now_iso();
        let conn = self.conn_lock();
        let changed = conn.execute(
            "UPDATE room_message_steps SET label = ?1, detail = ?2, ts = ?3 WHERE id = ?4",
            params![label, detail, ts, step_id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let rec = conn
            .query_row(
                "SELECT * FROM room_message_steps WHERE id = ?1",
                params![step_id],
                row_to_step,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn get_room_message(&self, msg_id: i64) -> Result<Option<RoomMessageRecord>> {
        let conn = self.conn_lock();
        let Some(mut msg) = conn
            .query_row(
                "SELECT * FROM room_messages WHERE msg_id = ?1",
                params![msg_id],
                row_to_message,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(
            "SELECT * FROM room_message_steps WHERE msg_id = ?1 ORDER BY step_no ASC, id ASC",
        )?;
        let steps = stmt
            .query_map(params![msg_id], row_to_step)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        msg.steps = steps;
        Ok(Some(msg))
    }

    pub fn list_room_messages(
        &self,
        room_id: &str,
        limit: usize,
        before_msg_id: Option<i64>,
    ) -> Result<Vec<RoomMessageRecord>> {
        let conn = self.conn_lock();
        let limit_i = limit.clamp(1, 500) as i64;
        let mut msgs = if let Some(before) = before_msg_id {
            let anchor_seq: Option<i64> = conn
                .query_row(
                    "SELECT display_seq FROM room_messages WHERE room_id = ?1 AND msg_id = ?2",
                    params![room_id, before],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten();
            if let Some(seq) = anchor_seq {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT * FROM (
                        SELECT * FROM room_messages
                        WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq < ?2
                        ORDER BY display_seq DESC, msg_id DESC
                        LIMIT ?3
                    ) ORDER BY display_seq ASC, msg_id ASC
                    "#,
                )?;
                let rows = stmt
                    .query_map(params![room_id, seq, limit_i], row_to_message)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            } else {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT * FROM (
                        SELECT * FROM room_messages
                        WHERE room_id = ?1 AND display_seq IS NOT NULL AND msg_id < ?2
                        ORDER BY display_seq DESC, msg_id DESC
                        LIMIT ?3
                    ) ORDER BY display_seq ASC, msg_id ASC
                    "#,
                )?;
                let rows = stmt
                    .query_map(params![room_id, before, limit_i], row_to_message)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            }
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM (
                    SELECT * FROM room_messages
                    WHERE room_id = ?1 AND display_seq IS NOT NULL
                    ORDER BY display_seq DESC, msg_id DESC
                    LIMIT ?2
                ) ORDER BY display_seq ASC, msg_id ASC
                "#,
            )?;
            let mut rows = stmt
                .query_map(params![room_id, limit_i], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let active = fetch_active_room_messages(&conn, room_id)?;
            rows.extend(active);
            rows
        };

        if msgs.is_empty() {
            return Ok(msgs);
        }

        attach_steps_for_messages(&conn, room_id, &mut msgs)?;
        Ok(msgs)
    }

    pub fn count_room_user_messages(&self, room_id: &str) -> Result<i64> {
        let conn = self.conn_lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM room_messages WHERE room_id = ?1 AND sender_type = 'user'",
            params![room_id],
            |r| r.get(0),
        )?;
        Ok(n)
    }

    /// Collect `root_msg_id` plus every descendant message in `room_id` whose `reply_to_msg_id`
    /// chains back to `root_msg_id`, ordered by committed `display_seq ASC` followed by active runs.
    pub fn list_room_turn_descendants(
        &self,
        room_id: &str,
        root_msg_id: i64,
    ) -> Result<Vec<RoomMessageRecord>> {
        let conn = self.conn_lock();
        let root_seq_row: Option<Option<i64>> = conn
            .query_row(
                "SELECT display_seq FROM room_messages WHERE room_id = ?1 AND msg_id = ?2",
                params![room_id, root_msg_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        let Some(root_seq_opt) = root_seq_row else {
            return Ok(Vec::new());
        };
        let candidates: Vec<RoomMessageRecord> = if let Some(rseq) = root_seq_opt {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM room_messages
                WHERE room_id = ?1 AND (display_seq IS NULL OR display_seq >= ?2)
                ORDER BY CASE WHEN display_seq IS NULL THEN 1 ELSE 0 END ASC, display_seq ASC, msg_id ASC
                "#,
            )?;
            let rows = stmt
                .query_map(params![room_id, rseq], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM room_messages
                WHERE room_id = ?1 AND (msg_id = ?2 OR display_seq IS NULL)
                ORDER BY msg_id ASC
                "#,
            )?;
            let rows = stmt
                .query_map(params![room_id, root_msg_id], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let mut selected_ids: HashSet<i64> = HashSet::new();
        selected_ids.insert(root_msg_id);
        loop {
            let mut added = false;
            for msg in &candidates {
                if !selected_ids.contains(&msg.msg_id)
                    && msg
                        .reply_to_msg_id
                        .is_some_and(|parent| selected_ids.contains(&parent))
                {
                    selected_ids.insert(msg.msg_id);
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        Ok(candidates
            .into_iter()
            .filter(|m| selected_ids.contains(&m.msg_id))
            .collect())
    }

    /// Collect messages in `room_id` from `from_msg_id` onward in committed `display_seq` order
    /// (plus active runs not rooted strictly before `from_msg_id`), preserving delayed non-user
    /// replies whose causal `reply_to_msg_id` chain originates strictly earlier than `from_msg_id`.
    pub fn list_room_messages_from(
        &self,
        room_id: &str,
        from_msg_id: i64,
    ) -> Result<Vec<RoomMessageRecord>> {
        let conn = self.conn_lock();
        let target_row: Option<Option<i64>> = conn
            .query_row(
                "SELECT display_seq FROM room_messages WHERE room_id = ?1 AND msg_id = ?2",
                params![room_id, from_msg_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        let Some(target_seq_opt) = target_row else {
            return Ok(Vec::new());
        };
        let Some(target_seq) = target_seq_opt else {
            drop(conn);
            return self.list_room_turn_descendants(room_id, from_msg_id);
        };

        let mut meta_map: HashMap<i64, (Option<i64>, Option<i64>, String)> = HashMap::new();
        {
            let mut mstmt = conn.prepare(
                "SELECT msg_id, display_seq, reply_to_msg_id, sender_type FROM room_messages WHERE room_id = ?1",
            )?;
            let rows = mstmt.query_map(params![room_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for r in rows {
                let (mid, dseq, parent, sender_s) = r?;
                meta_map.insert(mid, (dseq, parent, sender_s));
            }
        }

        let mut stmt = conn.prepare(
            r#"
            SELECT * FROM room_messages
            WHERE room_id = ?1 AND (display_seq IS NULL OR display_seq >= ?2)
            ORDER BY CASE WHEN display_seq IS NULL THEN 1 ELSE 0 END ASC, display_seq ASC, msg_id ASC
            "#,
        )?;
        let candidates = stmt
            .query_map(params![room_id, target_seq], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut out = Vec::with_capacity(candidates.len());
        for m in candidates {
            let preserve = if m.msg_id == from_msg_id || m.sender == RoomSender::User {
                false
            } else if let Some(first_parent) = m.reply_to_msg_id {
                let mut cur = Some(first_parent);
                let mut hops = 0usize;
                let mut rooted_strictly_earlier = false;
                while let Some(pid) = cur {
                    if pid == from_msg_id || hops >= 64 {
                        break;
                    }
                    hops += 1;
                    let Some((pseq, pparent, psender)) = meta_map.get(&pid) else {
                        break;
                    };
                    if let Some(seq) = pseq {
                        if *seq < target_seq {
                            rooted_strictly_earlier = true;
                            break;
                        }
                    }
                    if psender == "user" {
                        break;
                    }
                    cur = *pparent;
                }
                rooted_strictly_earlier
            } else {
                false
            };
            if !preserve {
                out.push(m);
            }
        }
        Ok(out)
    }

    /// Atomically delete `msg_ids` from `room_id`: null dangling `reply_to_msg_id`, delete rows
    /// (firing FTS5 delete triggers & `room_message_steps` cascade), recompute `rooms.last_message_at`,
    /// and clamp `room_members.last_seen_msg_id` monotonically.
    pub fn delete_room_messages(
        &self,
        room_id: &str,
        msg_ids: &[i64],
    ) -> Result<(Vec<i64>, RoomRecord)> {
        let mut unique_ids: Vec<i64> = msg_ids.to_vec();
        unique_ids.sort_unstable();
        unique_ids.dedup();
        let now = utc_now_iso();

        let deleted_ids = {
            let mut conn = self.conn_lock();
            let tx = conn.transaction()?;
            let mut existing_ids = Vec::new();
            if !unique_ids.is_empty() {
                let placeholders = (0..unique_ids.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut vals: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(unique_ids.len() + 1);
                vals.push(room_id.to_string().into());
                for id in &unique_ids {
                    vals.push((*id).into());
                }

                let select_sql = format!(
                    "SELECT msg_id FROM room_messages WHERE room_id = ?1 AND msg_id IN ({placeholders}) ORDER BY msg_id ASC"
                );
                {
                    let mut stmt = tx.prepare(&select_sql)?;
                    let rows = stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                        r.get::<_, i64>(0)
                    })?;
                    for r in rows {
                        existing_ids.push(r?);
                    }
                }

                if !existing_ids.is_empty() {
                    let del_placeholders = (0..existing_ids.len())
                        .map(|i| format!("?{}", i + 2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let mut del_vals: Vec<rusqlite::types::Value> =
                        Vec::with_capacity(existing_ids.len() + 1);
                    del_vals.push(room_id.to_string().into());
                    for id in &existing_ids {
                        del_vals.push((*id).into());
                    }

                    let null_sql = format!(
                        "UPDATE room_messages SET reply_to_msg_id = NULL WHERE room_id = ?1 AND reply_to_msg_id IN ({del_placeholders})"
                    );
                    tx.execute(&null_sql, rusqlite::params_from_iter(del_vals.iter()))?;

                    let delete_sql = format!(
                        "DELETE FROM room_messages WHERE room_id = ?1 AND msg_id IN ({del_placeholders})"
                    );
                    tx.execute(&delete_sql, rusqlite::params_from_iter(del_vals.iter()))?;

                    tx.execute(
                        r#"
                        UPDATE rooms
                        SET last_message_at = COALESCE(
                                (SELECT CASE WHEN finished_at != '' THEN finished_at ELSE created_at END
                                 FROM room_messages
                                 WHERE room_id = ?1
                                 ORDER BY COALESCE(display_seq, 0) DESC, msg_id DESC
                                 LIMIT 1),
                                ''
                            ),
                            updated_at = ?2
                        WHERE room_id = ?1
                        "#,
                        params![room_id, now],
                    )?;

                    tx.execute(
                        r#"
                        UPDATE room_members
                        SET last_seen_msg_id = MIN(
                                last_seen_msg_id,
                                COALESCE((SELECT MAX(msg_id) FROM room_messages WHERE room_id = ?1), 0)
                            ),
                            last_seen_display_seq = MIN(
                                last_seen_display_seq,
                                COALESCE((SELECT MAX(display_seq) FROM room_messages WHERE room_id = ?1 AND display_seq IS NOT NULL), 0)
                            )
                        WHERE room_id = ?1
                        "#,
                        params![room_id],
                    )?;
                }
            }
            tx.commit()?;
            existing_ids
        };

        let room = self
            .get_room(room_id)?
            .ok_or_else(|| ParleyError::NotFound(format!("Room `{room_id}` not found")))?;
        Ok((deleted_ids, room))
    }

    /// Fetch a bidirectional window centered on `target_msg_id` (ordered by committed `display_seq`)
    /// with exact committed `has_older` / `has_newer` flags (via `LIMIT + 1` probes) and batched
    /// `room_message_steps`. When `!has_newer`, active (`display_seq IS NULL`) rows are appended.
    pub fn list_room_messages_around(
        &self,
        room_id: &str,
        target_msg_id: i64,
        before: usize,
        after: usize,
    ) -> Result<RoomMessageWindow> {
        let conn = self.conn_lock();
        let target_row: Option<Option<i64>> = conn
            .query_row(
                "SELECT display_seq FROM room_messages WHERE room_id = ?1 AND msg_id = ?2",
                params![room_id, target_msg_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?;
        let Some(target_seq_opt) = target_row else {
            return Err(ParleyError::NotFound(format!(
                "Message `{target_msg_id}` not found in room `{room_id}`"
            )));
        };

        let before_cap = before.min(500);
        let after_cap = after.min(500);

        let Some(target_seq) = target_seq_opt else {
            // Target itself is an active (uncommitted) row: return latest committed `before_cap`
            // rows plus all active runs at the tail.
            let mut older_desc: Vec<RoomMessageRecord> = {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT * FROM room_messages
                    WHERE room_id = ?1 AND display_seq IS NOT NULL
                    ORDER BY display_seq DESC, msg_id DESC
                    LIMIT ?2
                    "#,
                )?;
                let probe = (before_cap + 1) as i64;
                let rows = stmt
                    .query_map(params![room_id, probe], row_to_message)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let has_older = older_desc.len() > before_cap;
            older_desc.truncate(before_cap);
            older_desc.reverse();
            let active = fetch_active_room_messages(&conn, room_id)?;
            older_desc.extend(active);
            attach_steps_for_messages(&conn, room_id, &mut older_desc)?;
            return Ok(RoomMessageWindow {
                room_id: room_id.to_string(),
                target_msg_id: Some(target_msg_id),
                messages: older_desc,
                has_older,
                has_newer: false,
            });
        };

        let mut older_desc: Vec<RoomMessageRecord> = {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM room_messages
                WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq <= ?2
                ORDER BY display_seq DESC, msg_id DESC
                LIMIT ?3
                "#,
            )?;
            let probe = (before_cap + 2) as i64; // target + `before` + 1 probe
            let rows = stmt
                .query_map(params![room_id, target_seq, probe], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let has_older = older_desc.len() > before_cap + 1;
        older_desc.truncate(before_cap + 1);
        older_desc.reverse();

        let (newer_asc, has_newer): (Vec<RoomMessageRecord>, bool) = if after_cap == 0 {
            let any_newer: bool = conn
                .query_row(
                    "SELECT 1 FROM room_messages WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq > ?2 LIMIT 1",
                    params![room_id, target_seq],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            (Vec::new(), any_newer)
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM room_messages
                WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq > ?2
                ORDER BY display_seq ASC, msg_id ASC
                LIMIT ?3
                "#,
            )?;
            let probe = (after_cap + 1) as i64;
            let mut rows = stmt
                .query_map(params![room_id, target_seq, probe], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let more = rows.len() > after_cap;
            rows.truncate(after_cap);
            (rows, more)
        };

        let mut msgs = older_desc;
        msgs.extend(newer_asc);
        if !has_newer {
            msgs.extend(fetch_active_room_messages(&conn, room_id)?);
        }
        attach_steps_for_messages(&conn, room_id, &mut msgs)?;
        Ok(RoomMessageWindow {
            room_id: room_id.to_string(),
            target_msg_id: Some(target_msg_id),
            messages: msgs,
            has_older,
            has_newer,
        })
    }

    /// Fetch newer committed messages strictly after `after_msg_id` (ascending `display_seq`) with
    /// exact committed `has_older`/`has_newer`. Appends active (`display_seq IS NULL`) rows when `!has_newer`.
    pub fn list_room_messages_after(
        &self,
        room_id: &str,
        after_msg_id: i64,
        limit: usize,
    ) -> Result<RoomMessageWindow> {
        let conn = self.conn_lock();
        let limit_cap = limit.clamp(1, 500);
        let probe = (limit_cap + 1) as i64;
        let anchor_seq = conn
            .query_row(
                "SELECT display_seq FROM room_messages WHERE room_id = ?1 AND msg_id = ?2",
                params![room_id, after_msg_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten()
            .unwrap_or(after_msg_id);
        let mut msgs: Vec<RoomMessageRecord> = {
            let mut stmt = conn.prepare(
                r#"
                SELECT * FROM room_messages
                WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq > ?2
                ORDER BY display_seq ASC, msg_id ASC
                LIMIT ?3
                "#,
            )?;
            let rows = stmt
                .query_map(params![room_id, anchor_seq, probe], row_to_message)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let has_newer = msgs.len() > limit_cap;
        msgs.truncate(limit_cap);
        let older_cutoff = msgs
            .first()
            .and_then(|m| m.display_seq)
            .unwrap_or(anchor_seq.saturating_add(1));
        let has_older: bool = conn
            .query_row(
                "SELECT 1 FROM room_messages WHERE room_id = ?1 AND display_seq IS NOT NULL AND display_seq < ?2 LIMIT 1",
                params![room_id, older_cutoff],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_newer {
            msgs.extend(fetch_active_room_messages(&conn, room_id)?);
        }
        attach_steps_for_messages(&conn, room_id, &mut msgs)?;
        Ok(RoomMessageWindow {
            room_id: room_id.to_string(),
            target_msg_id: None,
            messages: msgs,
            has_older,
            has_newer,
        })
    }

    /// Return completed committed messages with `display_seq` strictly after `after_display_seq`
    /// up to and including `before_or_eq_display_seq`, ordered chronologically by `display_seq ASC`.
    pub fn list_room_delta_messages(
        &self,
        room_id: &str,
        after_display_seq: i64,
        before_or_eq_display_seq: i64,
    ) -> Result<Vec<RoomMessageRecord>> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT * FROM room_messages
            WHERE room_id = ?1
              AND display_seq IS NOT NULL
              AND display_seq > ?2
              AND display_seq <= ?3
              AND status IN ('done', 'cancelled')
              AND (
                  content_md != ''
                  OR (COALESCE(images_json, '[]') != '' AND COALESCE(images_json, '[]') != '[]')
              )
            ORDER BY display_seq ASC, msg_id ASC
            "#,
        )?;
        let rows = stmt
            .query_map(
                params![room_id, after_display_seq, before_or_eq_display_seq],
                row_to_message,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Every message in the room that carries a card (attachment), oldest first, without steps.
    pub fn list_room_attachment_messages(&self, room_id: &str) -> Result<Vec<RoomMessageRecord>> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT * FROM room_messages
            WHERE room_id = ?1 AND attachment_json != ''
            ORDER BY CASE WHEN display_seq IS NULL THEN 1 ELSE 0 END ASC, display_seq ASC, msg_id ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![room_id], row_to_message)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// `(room_id, msg_id)` pairs that still reference a Direct-mode revert snapshot on disk
    /// (un-reverted attachments with a non-empty `direct_snapshot_path`), plus active messages.
    pub fn list_referenced_direct_snapshots(&self) -> Result<HashSet<(String, i64)>> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT room_id, msg_id, status, attachment_json
            FROM room_messages
            WHERE status IN ('queued', 'streaming') OR attachment_json != ''
            "#,
        )?;
        let mut out = HashSet::new();
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (room_id, msg_id, status, att_json) = row?;
            if status == "queued" || status == "streaming" {
                out.insert((room_id, msg_id));
                continue;
            }
            if let Some(att) = parse_attachment_json(&att_json) {
                if !att.reverted && !att.direct_snapshot_path.is_empty() {
                    out.insert((room_id, msg_id));
                }
            }
        }
        Ok(out)
    }

    /// `(room_id, filename)` pairs for every user-attached image file still referenced by any
    /// row in `room_messages.images_json`, used by storage GC to safely prune orphans.
    pub fn list_referenced_room_image_files(&self) -> Result<HashSet<(String, String)>> {
        let conn = self.conn_lock();
        let mut stmt = conn.prepare(
            r#"
            SELECT room_id, images_json
            FROM room_messages
            WHERE COALESCE(images_json, '[]') != '' AND COALESCE(images_json, '[]') != '[]'
            "#,
        )?;
        let mut out = HashSet::new();
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (room_id, raw_json) = row?;
            for img in parse_images_json(&raw_json) {
                if let Some(fname) = img.rel_path.strip_prefix("attachments/") {
                    if !fname.is_empty() && !fname.contains(['/', '\\']) {
                        out.insert((room_id.clone(), fname.to_string()));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Background tasks end with the app: mark those that were still running when it closed.
    pub fn recover_interrupted_room_tasks(&self) -> Result<()> {
        let rows: Vec<(i64, String)> = {
            let conn = self.conn_lock();
            let mut stmt = conn.prepare(
                "SELECT msg_id, attachment_json FROM room_messages \
                 WHERE sender_type = 'system' AND attachment_json LIKE '%\"kind\":\"task\"%'",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (msg_id, json) in rows {
            let Some(mut att) = parse_attachment_json(&json) else {
                continue;
            };
            let Some(task) = att.task.as_mut().filter(|t| t.is_active()) else {
                continue;
            };
            task.status = "interrupted".to_string();
            task.waiting_for.clear();
            task.finished_at = utc_now_iso();
            self.update_room_message_attachment(msg_id, &att)?;
        }
        Ok(())
    }

    pub fn recover_interrupted_room_messages(&self) -> Result<usize> {
        let now = utc_now_iso();
        let (count, slot_paths): (usize, Vec<String>) = {
            let mut conn = self.conn_lock();
            let tx = conn.transaction()?;
            let pending: Vec<(i64, String, Option<i64>)> = {
                let mut stmt = tx.prepare(
                    "SELECT msg_id, room_id, display_seq FROM room_messages \
                     WHERE status IN ('queued', 'streaming') \
                     ORDER BY msg_id ASC",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let mut count = 0usize;
            for (msg_id, room_id, existing_seq) in pending {
                let assigned_seq = match existing_seq {
                    Some(seq) => seq,
                    None => tx.query_row(
                        "SELECT COALESCE(MAX(display_seq), 0) + 1 FROM room_messages WHERE room_id = ?1",
                        params![room_id],
                        |r| r.get(0),
                    )?,
                };
                let n = tx.execute(
                    r#"
                    UPDATE room_messages
                    SET status = 'cancelled',
                        display_seq = ?1,
                        error = CASE WHEN error = '' THEN 'Interrupted by Parley restart' ELSE error END,
                        finished_at = ?2
                    WHERE msg_id = ?3
                    "#,
                    params![assigned_seq, now, msg_id],
                )?;
                count += n;
            }
            let slot_paths: Vec<String> = {
                let mut sstmt = tx.prepare(
                    "SELECT DISTINCT worktree_path FROM worktree_slots WHERE COALESCE(worktree_path, '') != ''",
                )?;
                let rows = sstmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .filter_map(std::result::Result::ok)
                    .collect();
                rows
            };
            tx.commit()?;
            (count, slot_paths)
        };
        // Auto-reset any Isolated Readonly worktree slots left dirty by a crash mid-overlay.
        for wt_raw in slot_paths {
            let wt = PathBuf::from(&wt_raw);
            if wt.is_dir() {
                let _ = recover_marked_ro_overlay_worktree(&wt);
            }
        }
        Ok(count)
    }

    /// Full-text search across room message history using FTS5 trigram for >=3-char tokens and
    /// parameterized case-insensitive `LIKE` fallback for short 1–2 char CJK/ASCII queries.
    pub fn search_room_messages(&self, req: &RoomSearchRequest) -> Result<RoomSearchResult> {
        let query = req.query.trim();
        if query.is_empty() {
            return Ok(RoomSearchResult {
                query: String::new(),
                total: 0,
                hits: Vec::new(),
            });
        }
        let tokens: Vec<String> = query
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .take(8)
            .map(str::to_string)
            .collect();
        if tokens.is_empty() {
            return Ok(RoomSearchResult {
                query: query.to_string(),
                total: 0,
                hits: Vec::new(),
            });
        }
        let limit = req.limit.unwrap_or(30).clamp(1, 200) as i64;
        let room_filter = req
            .room_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let use_fts = tokens.iter().all(|t| t.chars().count() >= 3);

        let conn = self.conn_lock();
        let rows: Vec<(String, String, i64, String, String, String, String)> = if use_fts {
            let fts_query = tokens
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ");
            let mut sql = String::from(
                "SELECT m.room_id, r.title, m.msg_id, m.sender_type, m.status, m.content_md, m.created_at \
                 FROM room_messages_fts f \
                 INNER JOIN room_messages m ON m.msg_id = f.rowid \
                 INNER JOIN rooms r ON r.room_id = m.room_id \
                 WHERE room_messages_fts MATCH ?1 AND m.display_seq IS NOT NULL AND m.content_md != ''",
            );
            let mut vals: Vec<rusqlite::types::Value> = vec![fts_query.into()];
            if let Some(ref rid) = room_filter {
                vals.push(rid.clone().into());
                sql.push_str(&format!(" AND m.room_id = ?{}", vals.len()));
            }
            if !req.include_archived {
                sql.push_str(" AND r.archived = 0");
            }
            vals.push(limit.into());
            if room_filter.is_some() {
                sql.push_str(&format!(
                    " ORDER BY m.display_seq DESC, m.msg_id DESC LIMIT ?{}",
                    vals.len()
                ));
            } else {
                sql.push_str(&format!(" ORDER BY m.msg_id DESC LIMIT ?{}", vals.len()));
            }

            match conn.prepare(&sql).and_then(|mut stmt| {
                stmt.query_map(rusqlite::params_from_iter(vals.iter()), |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()
            }) {
                Ok(found) => found,
                Err(_) => search_room_messages_like(
                    &conn,
                    &tokens,
                    room_filter.as_deref(),
                    req.include_archived,
                    limit,
                )?,
            }
        } else {
            search_room_messages_like(
                &conn,
                &tokens,
                room_filter.as_deref(),
                req.include_archived,
                limit,
            )?
        };

        let hits: Vec<RoomSearchHit> = rows
            .into_iter()
            .map(
                |(room_id, room_title, msg_id, sender_s, status_s, content_md, created_at)| {
                    let snippet = build_search_snippet(&content_md, &tokens, 64);
                    RoomSearchHit {
                        room_id,
                        room_title,
                        msg_id,
                        sender: RoomSender::from_str(&sender_s).unwrap_or(RoomSender::System),
                        status: RoomMessageStatus::from_str(&status_s)
                            .unwrap_or(RoomMessageStatus::Done),
                        snippet,
                        created_at,
                    }
                },
            )
            .collect();
        let total = hits.len();
        Ok(RoomSearchResult {
            query: query.to_string(),
            total,
            hits,
        })
    }
}

fn escape_like_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn search_room_messages_like(
    conn: &rusqlite::Connection,
    tokens: &[String],
    room_id: Option<&str>,
    include_archived: bool,
    limit: i64,
) -> Result<Vec<(String, String, i64, String, String, String, String)>> {
    let mut sql = String::from(
        "SELECT m.room_id, r.title, m.msg_id, m.sender_type, m.status, m.content_md, m.created_at \
         FROM room_messages m \
         INNER JOIN rooms r ON r.room_id = m.room_id \
         WHERE m.display_seq IS NOT NULL AND m.content_md != ''",
    );
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    for tok in tokens {
        let pattern = format!("%{}%", escape_like_literal(tok));
        vals.push(pattern.into());
        sql.push_str(&format!(
            " AND lower(m.content_md) LIKE lower(?{}) ESCAPE '\\'",
            vals.len()
        ));
    }
    if let Some(rid) = room_id {
        vals.push(rid.to_string().into());
        sql.push_str(&format!(" AND m.room_id = ?{}", vals.len()));
    }
    if !include_archived {
        sql.push_str(" AND r.archived = 0");
    }
    vals.push(limit.into());
    if room_id.is_some() {
        sql.push_str(&format!(
            " ORDER BY m.display_seq DESC, m.msg_id DESC LIMIT ?{}",
            vals.len()
        ));
    } else {
        sql.push_str(&format!(" ORDER BY m.msg_id DESC LIMIT ?{}", vals.len()));
    }

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(vals.iter()), |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn build_search_snippet(content: &str, tokens: &[String], radius_chars: usize) -> String {
    let collapsed: String = content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let chars: Vec<char> = collapsed.chars().collect();
    if chars.is_empty() {
        return String::new();
    }
    let lowered_chars: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let mut match_char_idx: Option<usize> = None;
    for tok in tokens {
        let needle: Vec<char> = tok.to_lowercase().chars().collect();
        if needle.is_empty() || needle.len() > lowered_chars.len() {
            continue;
        }
        if let Some(pos) = lowered_chars
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
        {
            match_char_idx = Some(match_char_idx.map_or(pos, |prev| prev.min(pos)));
        }
    }
    let center = match_char_idx.unwrap_or(0);
    let start = center.saturating_sub(radius_chars);
    let end = (center + radius_chars * 2).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

const RO_OVERLAY_MARKER_FILENAME: &str = "parley-ro-overlay.marker";

/// Locate the crash-recovery marker path inside a worktree's `.git` metadata directory so it
/// never pollutes `git status` or `worktree_fingerprint`.
pub(crate) fn worktree_ro_overlay_marker_path(wt: &Path) -> Option<PathBuf> {
    let dot_git = wt.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git.join(RO_OVERLAY_MARKER_FILENAME));
    }
    if dot_git.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let line = raw
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let git_dir = PathBuf::from(trimmed);
        let resolved = if git_dir.is_absolute() {
            git_dir
        } else {
            wt.join(git_dir)
        };
        if resolved.is_dir() {
            return Some(resolved.join(RO_OVERLAY_MARKER_FILENAME));
        }
    }
    None
}

pub(crate) fn write_ro_overlay_marker(wt: &Path, msg_id: i64) {
    if let Some(marker) = worktree_ro_overlay_marker_path(wt) {
        let _ = std::fs::write(&marker, format!("msg_id={msg_id}\nts={}\n", utc_now_iso()));
    }
}

pub(crate) fn clear_ro_overlay_marker(wt: &Path) {
    if let Some(marker) = worktree_ro_overlay_marker_path(wt) {
        let _ = std::fs::remove_file(&marker);
    }
}

/// If a previous crash left an Isolated Readonly overlay active in `wt`, reset & clean the
/// worktree and remove the marker. Returns `true` when recovery was performed.
pub(crate) fn recover_marked_ro_overlay_worktree(wt: &Path) -> bool {
    let Some(marker) = worktree_ro_overlay_marker_path(wt) else {
        return false;
    };
    if !marker.is_file() {
        return false;
    }
    let _ = crate::git_ops::run_git(wt, &["reset", "--hard", "--quiet"], false);
    let _ = crate::git_ops::run_git(wt, &["clean", "-fdq"], false);
    let _ = std::fs::remove_file(&marker);
    true
}
