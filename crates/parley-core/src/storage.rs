//! SQLite WAL persistence for repos, jobs, turns, worktree slots, durable events, and stats.
//!
//! Schema is 100% compatible with existing `D:\agent\parley\data\parley.db` databases.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Mutex;

use chrono::{SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::Value;

use crate::error::Result;
use crate::models::{
    ConsultGroup, JobFilter, JobKind, JobRecord, JobStatus, JobTurn, ParleyEvent, RepoRecord,
    StatsSnapshot, Vendor, VendorStats, WorktreeSlot,
};

pub fn utc_now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(Debug, Clone)]
pub struct NewJobRecord {
    pub job_id: String,
    pub group_id: String,
    pub kind: JobKind,
    pub vendor: Vendor,
    pub repo_path: String,
    pub base_branch: String,
    pub branch_name: String,
    pub worktree_path: String,
    pub target_job_id: String,
    pub status: JobStatus,
    pub prompt: String,
    pub user_verbatim: String,
    pub allowed_paths: Vec<String>,
    pub files: Vec<String>,
    pub native_session_id: String,
    pub turn_count: i64,
}

#[derive(Debug, Default, Clone)]
pub struct JobUpdate {
    pub status: Option<JobStatus>,
    pub worktree_path: Option<String>,
    pub native_session_id: Option<String>,
    pub turn_count: Option<i64>,
    pub summary: Option<String>,
    pub raw_text: Option<String>,
    pub structured: Option<Option<Value>>,
    pub diff_stat: Option<String>,
    pub test_output: Option<String>,
    pub test_exit_code: Option<Option<i32>>,
    pub warnings: Option<Vec<String>>,
    pub blocked_reason: Option<String>,
    pub blocked_patch_path: Option<String>,
    pub error: Option<String>,
    pub last_active_at: Option<String>,
    pub total_input_tokens: Option<i64>,
    pub total_cache_read_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub session_cleaned: Option<bool>,
}

#[derive(Debug, Default, Clone)]
pub struct TurnFinish {
    pub status: String,
    pub exit_code: Option<i32>,
    pub commit_sha: String,
    pub is_wip: bool,
    pub duration_sec: f64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub raw_text: String,
    pub structured: Option<Value>,
    pub error: String,
}

pub struct Storage {
    pub db_path: PathBuf,
    pub jobs_dir: PathBuf,
    conn: Mutex<Connection>,
}

impl Storage {
    pub fn open(db_path: PathBuf, jobs_dir: PathBuf) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(&jobs_dir)?;

        let conn = Connection::open(&db_path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA foreign_keys=ON;
            PRAGMA busy_timeout=5000;

            CREATE TABLE IF NOT EXISTS repos (
                repo_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                path TEXT NOT NULL UNIQUE,
                created_at TEXT NOT NULL,
                last_used_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS jobs (
                job_id TEXT PRIMARY KEY,
                group_id TEXT DEFAULT '',
                kind TEXT NOT NULL,
                vendor TEXT NOT NULL,
                repo_path TEXT NOT NULL,
                base_branch TEXT DEFAULT '',
                branch_name TEXT DEFAULT '',
                worktree_path TEXT DEFAULT '',
                target_job_id TEXT DEFAULT '',
                status TEXT NOT NULL,
                prompt TEXT NOT NULL,
                user_verbatim TEXT DEFAULT '',
                allowed_paths_json TEXT DEFAULT '[]',
                files_json TEXT DEFAULT '[]',
                native_session_id TEXT DEFAULT '',
                turn_count INTEGER DEFAULT 0,
                summary TEXT DEFAULT '',
                raw_text TEXT DEFAULT '',
                structured_json TEXT DEFAULT '',
                diff_stat TEXT DEFAULT '',
                test_output TEXT DEFAULT '',
                test_exit_code INTEGER,
                warnings_json TEXT DEFAULT '[]',
                blocked_reason TEXT DEFAULT '',
                blocked_patch_path TEXT DEFAULT '',
                error TEXT DEFAULT '',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_active_at TEXT DEFAULT '',
                total_input_tokens INTEGER DEFAULT 0,
                total_cache_read_tokens INTEGER DEFAULT 0,
                total_output_tokens INTEGER DEFAULT 0,
                session_cleaned INTEGER DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_jobs_created ON jobs(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_jobs_group ON jobs(group_id);
            CREATE INDEX IF NOT EXISTS idx_jobs_target ON jobs(target_job_id);
            CREATE INDEX IF NOT EXISTS idx_jobs_repo ON jobs(repo_path);
            CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);

            CREATE TABLE IF NOT EXISTS job_turns (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL,
                turn_no INTEGER NOT NULL,
                prompt TEXT NOT NULL,
                status TEXT NOT NULL,
                exit_code INTEGER,
                commit_sha TEXT DEFAULT '',
                is_wip INTEGER DEFAULT 0,
                log_path TEXT DEFAULT '',
                started_at TEXT NOT NULL,
                finished_at TEXT DEFAULT '',
                duration_sec REAL DEFAULT 0.0,
                input_tokens INTEGER DEFAULT 0,
                cache_read_tokens INTEGER DEFAULT 0,
                output_tokens INTEGER DEFAULT 0,
                raw_text TEXT DEFAULT '',
                structured_json TEXT DEFAULT '',
                error TEXT DEFAULT '',
                FOREIGN KEY (job_id) REFERENCES jobs(job_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_turns_job ON job_turns(job_id, turn_no);

            CREATE TABLE IF NOT EXISTS worktree_slots (
                repo_path TEXT NOT NULL,
                vendor TEXT NOT NULL,
                worktree_path TEXT NOT NULL,
                port INTEGER NOT NULL,
                lockfile_hashes_json TEXT DEFAULT '{}',
                quarantined INTEGER DEFAULT 0,
                quarantine_job_id TEXT DEFAULT '',
                quarantine_reason TEXT DEFAULT '',
                updated_at TEXT NOT NULL,
                PRIMARY KEY (repo_path, vendor)
            );

            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                event_type TEXT NOT NULL,
                job_id TEXT DEFAULT '',
                payload_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_events_job ON events(job_id);

            CREATE TABLE IF NOT EXISTS rooms (
                room_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                repo_path TEXT DEFAULT '',
                base_branch TEXT DEFAULT '',
                edit_mode TEXT NOT NULL DEFAULT 'isolated',
                auto_chat_enabled INTEGER NOT NULL DEFAULT 0,
                auto_chat_max_rounds INTEGER NOT NULL DEFAULT 3,
                write_lock_sticky INTEGER NOT NULL DEFAULT 0,
                archived INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                last_message_at TEXT DEFAULT '',
                custom_system_prompt TEXT NOT NULL DEFAULT '',
                title_is_default INTEGER NOT NULL DEFAULT 0,
                collab_mode TEXT NOT NULL DEFAULT 'discuss'
            );

            CREATE INDEX IF NOT EXISTS idx_rooms_active
                ON rooms(archived, last_message_at DESC, updated_at DESC);

            CREATE TABLE IF NOT EXISTS room_members (
                room_id TEXT NOT NULL,
                vendor TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 1,
                native_session_id TEXT DEFAULT '',
                session_cwd TEXT DEFAULT '',
                branch_name TEXT DEFAULT '',
                last_seen_msg_id INTEGER NOT NULL DEFAULT 0,
                last_seen_display_seq INTEGER NOT NULL DEFAULT 0,
                model TEXT DEFAULT '',
                effort TEXT DEFAULT '',
                total_input_tokens INTEGER NOT NULL DEFAULT 0,
                total_cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                total_output_tokens INTEGER NOT NULL DEFAULT 0,
                updated_at TEXT NOT NULL,
                frozen_system_prompt TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (room_id, vendor),
                FOREIGN KEY (room_id) REFERENCES rooms(room_id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS room_messages (
                msg_id INTEGER PRIMARY KEY AUTOINCREMENT,
                display_seq INTEGER,
                room_id TEXT NOT NULL,
                sender_type TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'done',
                mode TEXT NOT NULL DEFAULT 'readonly',
                content_md TEXT NOT NULL DEFAULT '',
                mentions_json TEXT NOT NULL DEFAULT '[]',
                reply_to_msg_id INTEGER,
                auto_round INTEGER NOT NULL DEFAULT 0,
                attachment_json TEXT DEFAULT '',
                images_json TEXT NOT NULL DEFAULT '[]',
                duration_sec REAL NOT NULL DEFAULT 0.0,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                cache_read_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                error TEXT DEFAULT '',
                created_at TEXT NOT NULL,
                finished_at TEXT DEFAULT '',
                FOREIGN KEY (room_id) REFERENCES rooms(room_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_room_messages_room
                ON room_messages(room_id, msg_id ASC);

            CREATE TABLE IF NOT EXISTS room_message_steps (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                msg_id INTEGER NOT NULL,
                step_no INTEGER NOT NULL,
                kind TEXT NOT NULL,
                label TEXT NOT NULL,
                detail TEXT DEFAULT '',
                ts TEXT NOT NULL,
                FOREIGN KEY (msg_id) REFERENCES room_messages(msg_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_room_steps_msg
                ON room_message_steps(msg_id, step_no ASC);
            "#,
        )?;

        migrate_room_columns(&conn)?;

        Ok(Self {
            db_path,
            jobs_dir,
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn conn_lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("storage lock poisoned")
    }

    pub fn job_dir(&self, job_id: &str) -> Result<PathBuf> {
        let dir = self.jobs_dir.join(job_id);
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    // --- Repositories ---

    pub fn upsert_repo(&self, repo_id: &str, name: &str, path: &str) -> Result<RepoRecord> {
        let now = utc_now_iso();
        let conn = self.conn.lock().expect("storage lock poisoned");
        let existing: Option<(String, String)> = if cfg!(windows) {
            conn.query_row(
                "SELECT repo_id, name FROM repos WHERE repo_id = ?1 OR path = ?2 OR lower(path) = lower(?2) LIMIT 1",
                params![repo_id, path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        } else {
            conn.query_row(
                "SELECT repo_id, name FROM repos WHERE repo_id = ?1 OR path = ?2 LIMIT 1",
                params![repo_id, path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        };

        let target_id = if let Some((existing_id, existing_name)) = existing {
            let new_name = if name.trim().is_empty() {
                existing_name
            } else {
                name.trim().to_string()
            };
            conn.execute(
                "UPDATE repos SET name = ?1, path = ?2, last_used_at = ?3 WHERE repo_id = ?4",
                params![new_name, path, now, existing_id],
            )?;
            existing_id
        } else {
            conn.execute(
                "INSERT INTO repos (repo_id, name, path, created_at, last_used_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![repo_id, name, path, now, now],
            )?;
            repo_id.to_string()
        };

        let row = conn.query_row(
            "SELECT repo_id, name, path, created_at, last_used_at FROM repos WHERE repo_id = ?1",
            params![target_id],
            row_to_repo,
        )?;
        Ok(row)
    }

    pub fn get_repo(&self, repo_id: &str) -> Result<Option<RepoRecord>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let row = conn
            .query_row(
                "SELECT repo_id, name, path, created_at, last_used_at FROM repos WHERE repo_id = ?1",
                params![repo_id],
                row_to_repo,
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_repo_by_path(&self, path: &str) -> Result<Option<RepoRecord>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let sql = if cfg!(windows) {
            "SELECT repo_id, name, path, created_at, last_used_at FROM repos WHERE path = ?1 OR lower(path) = lower(?1) LIMIT 1"
        } else {
            "SELECT repo_id, name, path, created_at, last_used_at FROM repos WHERE path = ?1"
        };
        let row = conn
            .query_row(sql, params![path], row_to_repo)
            .optional()?;
        Ok(row)
    }

    pub fn list_repos(&self) -> Result<Vec<RepoRecord>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT repo_id, name, path, created_at, last_used_at FROM repos ORDER BY last_used_at DESC",
        )?;
        let rows = stmt
            .query_map([], row_to_repo)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_repo(&self, repo_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let changed = conn.execute("DELETE FROM repos WHERE repo_id = ?1", params![repo_id])?;
        Ok(changed > 0)
    }

    pub fn touch_repo(&self, path: &str) -> Result<()> {
        let now = utc_now_iso();
        let conn = self.conn.lock().expect("storage lock poisoned");
        let sql = if cfg!(windows) {
            "UPDATE repos SET last_used_at = ?1 WHERE path = ?2 OR lower(path) = lower(?2)"
        } else {
            "UPDATE repos SET last_used_at = ?1 WHERE path = ?2"
        };
        conn.execute(sql, params![now, path])?;
        Ok(())
    }

    // --- Durable Events ---

    pub fn append_event(
        &self,
        event_type: &str,
        payload: Value,
        job_id: &str,
    ) -> Result<ParleyEvent> {
        let ts = utc_now_iso();
        let payload_json = serde_json::to_string(&payload)?;
        let conn = self.conn.lock().expect("storage lock poisoned");
        conn.execute(
            "INSERT INTO events (ts, event_type, job_id, payload_json) VALUES (?1, ?2, ?3, ?4)",
            params![ts, event_type, job_id, payload_json],
        )?;
        let seq = conn.last_insert_rowid();
        Ok(ParleyEvent {
            seq: Some(seq),
            stream_seq: None,
            ts,
            event_type: event_type.to_string(),
            job_id: job_id.to_string(),
            payload,
        })
    }

    pub fn list_events_since(&self, since_seq: i64, limit: usize) -> Result<Vec<ParleyEvent>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let mut stmt = conn.prepare(
            "SELECT seq, ts, event_type, job_id, payload_json FROM events WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![since_seq, limit as i64], |r| {
                let raw_payload: String = r.get(4)?;
                let payload = serde_json::from_str(&raw_payload).unwrap_or(Value::Object(Default::default()));
                Ok(ParleyEvent {
                    seq: Some(r.get(0)?),
                    stream_seq: None,
                    ts: r.get(1)?,
                    event_type: r.get(2)?,
                    job_id: r.get(3)?,
                    payload,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn max_event_seq(&self) -> Result<i64> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let max_seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM events",
            [],
            |r| r.get(0),
        )?;
        Ok(max_seq)
    }

    pub fn count_events(&self) -> Result<usize> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        Ok(n.max(0) as usize)
    }

    pub fn count_events_for_entity(&self, entity_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE job_id = ?1",
            params![entity_id],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as usize)
    }

    /// Delete every durable event recorded for `room_id` (room events use the room id as entity id).
    pub fn prune_events_for_room(&self, room_id: &str) -> Result<usize> {
        if room_id.trim().is_empty() {
            return Ok(0);
        }
        let conn = self.conn.lock().expect("storage lock poisoned");
        let n = conn.execute("DELETE FROM events WHERE job_id = ?1", params![room_id])?;
        Ok(n)
    }

    /// Keep only the newest `max_rows` durable events. Returns the number of rows deleted.
    pub fn prune_old_events(&self, max_rows: usize) -> Result<usize> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?;
        if total <= max_rows as i64 {
            return Ok(0);
        }
        if max_rows == 0 {
            return Ok(conn.execute("DELETE FROM events", [])?);
        }
        let cutoff: Option<i64> = conn
            .query_row(
                "SELECT seq FROM events ORDER BY seq DESC LIMIT 1 OFFSET ?1",
                params![(max_rows - 1) as i64],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cutoff) = cutoff else {
            return Ok(0);
        };
        Ok(conn.execute("DELETE FROM events WHERE seq < ?1", params![cutoff])?)
    }

    /// Every native CLI session id still referenced by a room member or a legacy job.
    pub fn list_all_active_session_ids(&self) -> Result<HashSet<String>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let mut out = HashSet::new();
        let mut stmt = conn.prepare(
            r#"
            SELECT native_session_id FROM room_members WHERE COALESCE(native_session_id, '') != ''
            UNION
            SELECT native_session_id FROM jobs WHERE COALESCE(native_session_id, '') != ''
            "#,
        )?;
        for sid in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let sid = sid?;
            let trimmed = sid.trim();
            if !trimmed.is_empty() {
                out.insert(trimmed.to_string());
            }
        }
        Ok(out)
    }

    // --- Jobs ---

    pub fn mark_interrupted_jobs_on_startup(&self) -> Result<usize> {
        let now = utc_now_iso();
        let mut conn = self.conn.lock().expect("storage lock poisoned");
        let tx = conn.transaction()?;
        let count = tx.execute(
            r#"
            UPDATE jobs
            SET status = 'failed',
                error = CASE WHEN error = '' THEN 'App restarted while job was in flight' ELSE error END,
                updated_at = ?1
            WHERE status IN ('queued', 'running')
            "#,
            params![now],
        )?;
        tx.execute(
            r#"
            UPDATE job_turns
            SET status = 'failed',
                finished_at = CASE WHEN COALESCE(finished_at, '') = '' THEN ?1 ELSE finished_at END,
                error = CASE WHEN COALESCE(error, '') = '' THEN 'App restarted while job was in flight' ELSE error END
            WHERE status = 'running'
            "#,
            params![now],
        )?;
        tx.commit()?;
        Ok(count)
    }

    pub fn create_job(&self, rec: NewJobRecord) -> Result<JobRecord> {
        let now = utc_now_iso();
        let allowed_json = serde_json::to_string(&rec.allowed_paths)?;
        let files_json = serde_json::to_string(&rec.files)?;
        let conn = self.conn.lock().expect("storage lock poisoned");
        conn.execute(
            r#"
            INSERT INTO jobs (
                job_id, group_id, kind, vendor, repo_path, base_branch, branch_name,
                worktree_path, target_job_id, status, prompt, user_verbatim,
                allowed_paths_json, files_json, native_session_id, turn_count,
                created_at, updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
            "#,
            params![
                rec.job_id,
                rec.group_id,
                rec.kind.as_str(),
                rec.vendor.as_str(),
                rec.repo_path,
                rec.base_branch,
                rec.branch_name,
                rec.worktree_path,
                rec.target_job_id,
                rec.status.as_str(),
                rec.prompt,
                rec.user_verbatim,
                allowed_json,
                files_json,
                rec.native_session_id,
                rec.turn_count,
                now,
                now
            ],
        )?;
        drop(conn);
        Ok(self.get_job(&rec.job_id)?.expect("created job must exist"))
    }

    pub fn update_job(&self, job_id: &str, u: JobUpdate) -> Result<Option<JobRecord>> {
        let now = utc_now_iso();
        let mut sets: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();

        let mut push = |col: &str, val: rusqlite::types::Value| {
            values.push(val);
            sets.push(format!("{} = ?{}", col, values.len()));
        };

        if let Some(status) = u.status {
            push("status", rusqlite::types::Value::Text(status.as_str().to_string()));
        }
        if let Some(wt) = u.worktree_path {
            push("worktree_path", rusqlite::types::Value::Text(wt));
        }
        if let Some(sid) = u.native_session_id {
            push("native_session_id", rusqlite::types::Value::Text(sid));
        }
        if let Some(tc) = u.turn_count {
            push("turn_count", rusqlite::types::Value::Integer(tc));
        }
        if let Some(s) = u.summary {
            push("summary", rusqlite::types::Value::Text(s));
        }
        if let Some(rt) = u.raw_text {
            push("raw_text", rusqlite::types::Value::Text(rt));
        }
        if let Some(st) = u.structured {
            let s = match st {
                Some(v) => serde_json::to_string(&v)?,
                None => String::new(),
            };
            push("structured_json", rusqlite::types::Value::Text(s));
        }
        if let Some(ds) = u.diff_stat {
            push("diff_stat", rusqlite::types::Value::Text(ds));
        }
        if let Some(to) = u.test_output {
            push("test_output", rusqlite::types::Value::Text(to));
        }
        if let Some(tec) = u.test_exit_code {
            match tec {
                Some(code) => push("test_exit_code", rusqlite::types::Value::Integer(code as i64)),
                None => push("test_exit_code", rusqlite::types::Value::Null),
            }
        }
        if let Some(w) = u.warnings {
            push("warnings_json", rusqlite::types::Value::Text(serde_json::to_string(&w)?));
        }
        if let Some(br) = u.blocked_reason {
            push("blocked_reason", rusqlite::types::Value::Text(br));
        }
        if let Some(bp) = u.blocked_patch_path {
            push("blocked_patch_path", rusqlite::types::Value::Text(bp));
        }
        if let Some(err) = u.error {
            push("error", rusqlite::types::Value::Text(err));
        }
        if let Some(la) = u.last_active_at {
            push("last_active_at", rusqlite::types::Value::Text(la));
        }
        if let Some(v) = u.total_input_tokens {
            push("total_input_tokens", rusqlite::types::Value::Integer(v));
        }
        if let Some(v) = u.total_cache_read_tokens {
            push("total_cache_read_tokens", rusqlite::types::Value::Integer(v));
        }
        if let Some(v) = u.total_output_tokens {
            push("total_output_tokens", rusqlite::types::Value::Integer(v));
        }
        if let Some(v) = u.session_cleaned {
            push("session_cleaned", rusqlite::types::Value::Integer(if v { 1 } else { 0 }));
        }

        drop(push);
        if sets.is_empty() {
            return self.get_job(job_id);
        }

        values.push(rusqlite::types::Value::Text(now));
        sets.push(format!("updated_at = ?{}", values.len()));
        values.push(rusqlite::types::Value::Text(job_id.to_string()));
        let sql = format!("UPDATE jobs SET {} WHERE job_id = ?{}", sets.join(", "), values.len());

        {
            let conn = self.conn.lock().expect("storage lock poisoned");
            conn.execute(&sql, rusqlite::params_from_iter(values.iter()))?;
        }
        self.get_job(job_id)
    }

    pub fn delete_job(&self, job_id: &str) -> Result<bool> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let changed = conn.execute("DELETE FROM jobs WHERE job_id = ?1", params![job_id])?;
        Ok(changed > 0)
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<JobRecord>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let row = conn
            .query_row(
                &format!("SELECT {} FROM jobs WHERE job_id = ?1", JOB_COLUMNS),
                params![job_id],
                row_to_job,
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_jobs(&self, filter: &JobFilter) -> Result<Vec<JobRecord>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        if let Some(ids) = &filter.ids {
            if !ids.is_empty() {
                let placeholders: Vec<String> = (1..=ids.len()).map(|i| format!("?{i}")).collect();
                let sql = format!(
                    "SELECT {} FROM jobs WHERE job_id IN ({}) ORDER BY created_at ASC",
                    JOB_COLUMNS,
                    placeholders.join(",")
                );
                let mut stmt = conn.prepare(&sql)?;
                let params: Vec<rusqlite::types::Value> = ids
                    .iter()
                    .map(|s| rusqlite::types::Value::Text(s.clone()))
                    .collect();
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(params.iter()), row_to_job)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                return Ok(rows);
            }
        }

        let mut where_parts: Vec<String> = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(gid) = &filter.group_id {
            params.push(rusqlite::types::Value::Text(gid.clone()));
            where_parts.push(format!("group_id = ?{}", params.len()));
        }
        if let Some(rp) = &filter.repo_path {
            params.push(rusqlite::types::Value::Text(rp.clone()));
            where_parts.push(format!("repo_path = ?{}", params.len()));
        }
        if let Some(kind) = filter.kind {
            params.push(rusqlite::types::Value::Text(kind.as_str().to_string()));
            where_parts.push(format!("kind = ?{}", params.len()));
        }
        if let Some(status) = filter.status {
            params.push(rusqlite::types::Value::Text(status.as_str().to_string()));
            where_parts.push(format!("status = ?{}", params.len()));
        }
        if let Some(tid) = &filter.target_job_id {
            params.push(rusqlite::types::Value::Text(tid.clone()));
            where_parts.push(format!("target_job_id = ?{}", params.len()));
        }

        let where_clause = if where_parts.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_parts.join(" AND "))
        };
        let order = if filter.group_id.is_some() || filter.target_job_id.is_some() {
            "ASC"
        } else {
            "DESC"
        };
        let limit = filter.limit.unwrap_or(50) as i64;
        params.push(rusqlite::types::Value::Integer(limit));
        let sql = format!(
            "SELECT {} FROM jobs {} ORDER BY created_at {} LIMIT ?{}",
            JOB_COLUMNS,
            where_clause,
            order,
            params.len()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params.iter()), row_to_job)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_jobs(&self) -> Result<(usize, usize)> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let total: i64 = conn.query_row("SELECT COUNT(*) FROM jobs", [], |r| r.get(0))?;
        let active: i64 = conn.query_row(
            "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running')",
            [],
            |r| r.get(0),
        )?;
        Ok((active as usize, total as usize))
    }

    pub fn list_consult_groups(
        &self,
        repo_path: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ConsultGroup>> {
        let raw_groups: Vec<(String, String, String, String, String, String, i64)> = {
            let conn = self.conn.lock().expect("storage lock poisoned");
            if let Some(rp) = repo_path {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT group_id, MIN(created_at), MAX(updated_at),
                           repo_path, prompt, user_verbatim, COUNT(*)
                    FROM jobs
                    WHERE kind = 'consult' AND group_id != '' AND repo_path = ?1
                    GROUP BY group_id
                    ORDER BY MIN(created_at) DESC
                    LIMIT ?2
                    "#,
                )?;
                let rows = stmt
                    .query_map(params![rp, limit as i64], |r| {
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
                rows
            } else {
                let mut stmt = conn.prepare(
                    r#"
                    SELECT group_id, MIN(created_at), MAX(updated_at),
                           repo_path, prompt, user_verbatim, COUNT(*)
                    FROM jobs
                    WHERE kind = 'consult' AND group_id != ''
                    GROUP BY group_id
                    ORDER BY MIN(created_at) DESC
                    LIMIT ?1
                    "#,
                )?;
                let rows = stmt
                    .query_map(params![limit as i64], |r| {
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
                rows
            }
        };

        let mut out = Vec::with_capacity(raw_groups.len());
        for (group_id, created_at, updated_at, rp, prompt, user_verbatim, vendor_count) in
            raw_groups
        {
            let jobs = self.list_jobs(&JobFilter {
                group_id: Some(group_id.clone()),
                limit: Some(20),
                ..Default::default()
            })?;
            out.push(ConsultGroup {
                group_id,
                created_at,
                updated_at,
                repo_path: rp,
                prompt,
                user_verbatim,
                vendor_count,
                jobs,
            });
        }
        Ok(out)
    }

    // --- Turns ---

    pub fn create_turn(
        &self,
        job_id: &str,
        turn_no: i64,
        prompt: &str,
        log_path: &str,
    ) -> Result<i64> {
        let now = utc_now_iso();
        let conn = self.conn.lock().expect("storage lock poisoned");
        conn.execute(
            r#"
            INSERT INTO job_turns (job_id, turn_no, prompt, status, log_path, started_at)
            VALUES (?1, ?2, ?3, 'running', ?4, ?5)
            "#,
            params![job_id, turn_no, prompt, log_path, now],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_turn(&self, turn_id: i64, f: TurnFinish) -> Result<()> {
        let now = utc_now_iso();
        let structured_json = match f.structured {
            Some(v) => serde_json::to_string(&v)?,
            None => String::new(),
        };
        let conn = self.conn.lock().expect("storage lock poisoned");
        conn.execute(
            r#"
            UPDATE job_turns
            SET status = ?1, exit_code = ?2, commit_sha = ?3, is_wip = ?4,
                finished_at = ?5, duration_sec = ?6, input_tokens = ?7,
                cache_read_tokens = ?8, output_tokens = ?9, raw_text = ?10,
                structured_json = ?11, error = ?12
            WHERE id = ?13
            "#,
            params![
                f.status,
                f.exit_code,
                f.commit_sha,
                if f.is_wip { 1i64 } else { 0i64 },
                now,
                f.duration_sec,
                f.input_tokens,
                f.cache_read_tokens,
                f.output_tokens,
                f.raw_text,
                structured_json,
                f.error,
                turn_id
            ],
        )?;
        Ok(())
    }

    pub fn fail_running_turns_for_job(&self, job_id: &str, error: &str) -> Result<usize> {
        let now = utc_now_iso();
        let conn = self.conn.lock().expect("storage lock poisoned");
        let n = conn.execute(
            r#"
            UPDATE job_turns
            SET status = 'failed',
                finished_at = CASE WHEN COALESCE(finished_at, '') = '' THEN ?1 ELSE finished_at END,
                error = CASE WHEN COALESCE(error, '') = '' THEN ?2 ELSE error END
            WHERE job_id = ?3 AND status = 'running'
            "#,
            params![now, error, job_id],
        )?;
        Ok(n)
    }

    pub fn list_turns(&self, job_id: &str) -> Result<Vec<JobTurn>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let mut stmt = conn.prepare(
            r#"
            SELECT id, job_id, turn_no, prompt, status, exit_code, commit_sha, is_wip,
                   log_path, started_at, finished_at, duration_sec, input_tokens,
                   cache_read_tokens, output_tokens, raw_text, structured_json, error
            FROM job_turns
            WHERE job_id = ?1
            ORDER BY turn_no ASC
            "#,
        )?;
        let rows = stmt
            .query_map(params![job_id], row_to_turn)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    // --- Worktree Slots ---

    pub fn get_slot(&self, repo_path: &str, vendor: &str) -> Result<Option<WorktreeSlot>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let row = conn
            .query_row(
                r#"
                SELECT repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                       quarantined, quarantine_job_id, quarantine_reason, updated_at
                FROM worktree_slots
                WHERE repo_path = ?1 AND vendor = ?2
                "#,
                params![repo_path, vendor],
                row_to_slot,
            )
            .optional()?;
        Ok(row)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_slot(
        &self,
        repo_path: &str,
        vendor: &str,
        worktree_path: &str,
        port: u16,
        lockfile_hashes: Option<BTreeMap<String, String>>,
        quarantined: Option<bool>,
        quarantine_job_id: Option<&str>,
        quarantine_reason: Option<&str>,
    ) -> Result<WorktreeSlot> {
        let now = utc_now_iso();
        let conn = self.conn.lock().expect("storage lock poisoned");
        let existing: Option<WorktreeSlot> = conn
            .query_row(
                r#"
                SELECT repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                       quarantined, quarantine_job_id, quarantine_reason, updated_at
                FROM worktree_slots
                WHERE repo_path = ?1 AND vendor = ?2
                "#,
                params![repo_path, vendor],
                row_to_slot,
            )
            .optional()?;
        let hashes = lockfile_hashes
            .or_else(|| existing.as_ref().map(|s| s.lockfile_hashes.clone()))
            .unwrap_or_default();
        let q_flag = quarantined
            .or_else(|| existing.as_ref().map(|s| s.quarantined))
            .unwrap_or(false);
        let q_job = quarantine_job_id
            .map(str::to_string)
            .or_else(|| existing.as_ref().map(|s| s.quarantine_job_id.clone()))
            .unwrap_or_default();
        let q_reason = quarantine_reason
            .map(str::to_string)
            .or_else(|| existing.as_ref().map(|s| s.quarantine_reason.clone()))
            .unwrap_or_default();
        let hashes_json = serde_json::to_string(&hashes)?;

        conn.execute(
            r#"
            INSERT INTO worktree_slots
                (repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                 quarantined, quarantine_job_id, quarantine_reason, updated_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(repo_path, vendor) DO UPDATE SET
                worktree_path = excluded.worktree_path,
                port = excluded.port,
                lockfile_hashes_json = excluded.lockfile_hashes_json,
                quarantined = excluded.quarantined,
                quarantine_job_id = excluded.quarantine_job_id,
                quarantine_reason = excluded.quarantine_reason,
                updated_at = excluded.updated_at
            "#,
            params![
                repo_path,
                vendor,
                worktree_path,
                port as i64,
                hashes_json,
                if q_flag { 1i64 } else { 0i64 },
                q_job,
                q_reason,
                now
            ],
        )?;

        let row = conn
            .query_row(
                r#"
                SELECT repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                       quarantined, quarantine_job_id, quarantine_reason, updated_at
                FROM worktree_slots
                WHERE repo_path = ?1 AND vendor = ?2
                "#,
                params![repo_path, vendor],
                row_to_slot,
            )
            .optional()?
            .expect("upserted slot must exist");
        Ok(row)
    }

    pub fn list_slots(&self, repo_path: Option<&str>) -> Result<Vec<WorktreeSlot>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        if let Some(rp) = repo_path {
            let mut stmt = conn.prepare(
                r#"
                SELECT repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                       quarantined, quarantine_job_id, quarantine_reason, updated_at
                FROM worktree_slots
                WHERE repo_path = ?1
                ORDER BY vendor ASC
                "#,
            )?;
            let rows = stmt
                .query_map(params![rp], row_to_slot)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                       quarantined, quarantine_job_id, quarantine_reason, updated_at
                FROM worktree_slots
                ORDER BY updated_at DESC
                "#,
            )?;
            let rows = stmt
                .query_map([], row_to_slot)?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        }
    }

    // --- Logs & Metrics ---

    pub fn tail_job_log(
        &self,
        job_id: &str,
        max_lines: usize,
        turn_no: Option<i64>,
    ) -> Result<Vec<String>> {
        let turns = self.list_turns(job_id)?;
        if turns.is_empty() {
            return Ok(Vec::new());
        }
        let target = if let Some(tn) = turn_no {
            turns
                .iter()
                .find(|t| t.turn_no == tn)
                .unwrap_or_else(|| turns.last().unwrap())
        } else {
            turns.last().unwrap()
        };
        let path = Path::new(&target.log_path);
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let Ok(bytes) = std::fs::read(path) else {
            return Ok(Vec::new());
        };
        let text = String::from_utf8_lossy(&bytes);
        let all: Vec<String> = text.lines().map(str::to_string).collect();
        let start = all.len().saturating_sub(max_lines);
        Ok(all[start..].to_vec())
    }

    pub fn vendor_stats(&self, repo_path: Option<&str>) -> Result<StatsSnapshot> {
        let jobs = self.list_jobs(&JobFilter {
            repo_path: repo_path.map(str::to_string),
            limit: Some(1000),
            ..Default::default()
        })?;
        let room_runs = self.list_room_run_stats(repo_path)?;
        let mut by_vendor: BTreeMap<String, VendorStats> = BTreeMap::new();
        for v in Vendor::ALL {
            let k = v.as_str().to_string();
            by_vendor.insert(
                k.clone(),
                VendorStats {
                    vendor: k,
                    total_jobs: 0,
                    delegate_jobs: 0,
                    consult_jobs: 0,
                    review_jobs: 0,
                    merged_jobs: 0,
                    blocked_jobs: 0,
                    failed_jobs: 0,
                    tests_passed: 0,
                    tests_failed: 0,
                    total_input_tokens: 0,
                    total_cache_read_tokens: 0,
                    total_output_tokens: 0,
                    cache_hit_ratio: 0.0,
                },
            );
        }

        for j in &jobs {
            if let Some(s) = by_vendor.get_mut(j.vendor.as_str()) {
                s.total_jobs += 1;
                match j.kind {
                    JobKind::Delegate => s.delegate_jobs += 1,
                    JobKind::Consult => s.consult_jobs += 1,
                    JobKind::Review => s.review_jobs += 1,
                }
                match j.status {
                    JobStatus::Merged => s.merged_jobs += 1,
                    JobStatus::Blocked => s.blocked_jobs += 1,
                    JobStatus::Failed => s.failed_jobs += 1,
                    _ => {}
                }
                match j.test_exit_code {
                    Some(0) => s.tests_passed += 1,
                    Some(_) => s.tests_failed += 1,
                    None => {}
                }
                s.total_input_tokens += j.total_input_tokens;
                s.total_cache_read_tokens += j.total_cache_read_tokens;
                s.total_output_tokens += j.total_output_tokens;
            }
        }

        // Group-chat room runs (one AI reply == one run) count alongside legacy jobs.
        for run in &room_runs {
            if let Some(s) = by_vendor.get_mut(run.vendor.as_str()) {
                s.total_jobs += 1;
                if run.write_mode {
                    s.delegate_jobs += 1;
                } else {
                    s.consult_jobs += 1;
                }
                if run.status == "error" {
                    s.failed_jobs += 1;
                }
                match run.attachment_kind.as_str() {
                    "safety_blocked" => s.blocked_jobs += 1,
                    "code_change" if run.merged => s.merged_jobs += 1,
                    _ => {}
                }
                match run.test_exit_code {
                    Some(0) => s.tests_passed += 1,
                    Some(_) => s.tests_failed += 1,
                    None => {}
                }
                s.total_input_tokens += run.input_tokens;
                s.total_cache_read_tokens += run.cache_read_tokens;
                s.total_output_tokens += run.output_tokens;
            }
        }

        for s in by_vendor.values_mut() {
            let denom = s.total_input_tokens + s.total_cache_read_tokens;
            s.cache_hit_ratio = if denom > 0 {
                ((s.total_cache_read_tokens as f64 / denom as f64) * 10_000.0).round() / 10_000.0
            } else {
                0.0
            };
        }

        Ok(StatsSnapshot {
            total_jobs: jobs.len() + room_runs.len(),
            vendors: by_vendor,
        })
    }

    fn list_room_run_stats(&self, repo_path: Option<&str>) -> Result<Vec<RoomRunStat>> {
        let conn = self.conn.lock().expect("storage lock poisoned");
        let base_sql = r#"
            SELECT m.sender_type, m.mode, m.status, m.input_tokens, m.cache_read_tokens,
                   m.output_tokens, COALESCE(m.attachment_json, '')
            FROM room_messages m
            INNER JOIN rooms r ON r.room_id = m.room_id
            WHERE m.sender_type IN ('claude', 'codex', 'agy')
              AND m.status IN ('done', 'error', 'cancelled')
        "#;
        let map_row = |r: &Row<'_>| -> rusqlite::Result<(String, String, String, i64, i64, i64, String)> {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                r.get(6)?,
            ))
        };
        let raw_rows: Vec<(String, String, String, i64, i64, i64, String)> = match repo_path {
            Some(rp) => {
                let sql = if cfg!(windows) {
                    format!("{base_sql} AND (r.repo_path = ?1 OR lower(r.repo_path) = lower(?1))")
                } else {
                    format!("{base_sql} AND r.repo_path = ?1")
                };
                let mut stmt = conn.prepare(&sql)?;
                let rows = stmt
                    .query_map(params![rp], map_row)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            }
            None => {
                let mut stmt = conn.prepare(base_sql)?;
                let rows = stmt
                    .query_map([], map_row)?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            }
        };

        let mut out = Vec::with_capacity(raw_rows.len());
        for (sender, mode, status, inp, cache, outp, att_raw) in raw_rows {
            let Ok(vendor) = Vendor::from_str(&sender) else {
                continue;
            };
            let att: Option<Value> = if att_raw.trim().is_empty() {
                None
            } else {
                serde_json::from_str(&att_raw).ok()
            };
            let attachment_kind = att
                .as_ref()
                .and_then(|a| a.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let merged = att
                .as_ref()
                .and_then(|a| a.get("merged"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let test_exit_code = att
                .as_ref()
                .and_then(|a| a.get("test_exit_code"))
                .and_then(Value::as_i64)
                .map(|c| c as i32);
            out.push(RoomRunStat {
                vendor,
                write_mode: mode == "write",
                status,
                input_tokens: inp,
                cache_read_tokens: cache,
                output_tokens: outp,
                attachment_kind,
                merged,
                test_exit_code,
            });
        }
        Ok(out)
    }
}

struct RoomRunStat {
    vendor: Vendor,
    write_mode: bool,
    status: String,
    input_tokens: i64,
    cache_read_tokens: i64,
    output_tokens: i64,
    attachment_kind: String,
    merged: bool,
    test_exit_code: Option<i32>,
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(names.iter().any(|n| n.eq_ignore_ascii_case(column)))
}

fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    if !table_has_column(conn, table, column)? {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?;
    }
    Ok(())
}

/// Idempotent additive column & index migrations so existing `parley.db` files upgrade in place.
pub(crate) fn migrate_room_columns(conn: &Connection) -> Result<()> {
    ensure_column(conn, "rooms", "custom_system_prompt", "TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "rooms", "title_is_default", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(conn, "rooms", "collab_mode", "TEXT NOT NULL DEFAULT 'discuss'")?;
    ensure_column(
        conn,
        "room_members",
        "last_turn_context_tokens",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(conn, "room_members", "turn_count", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(
        conn,
        "room_members",
        "last_state_fingerprint",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    ensure_column(conn, "room_members", "last_active_at", "TEXT")?;
    ensure_column(
        conn,
        "room_members",
        "frozen_system_prompt",
        "TEXT NOT NULL DEFAULT ''",
    )?;
    let added_last_seen_seq = !table_has_column(conn, "room_members", "last_seen_display_seq")?;
    if added_last_seen_seq {
        conn.execute_batch(
            "ALTER TABLE room_members ADD COLUMN last_seen_display_seq INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    ensure_column(conn, "room_messages", "images_json", "TEXT NOT NULL DEFAULT '[]'")?;
    let added_display_seq = !table_has_column(conn, "room_messages", "display_seq")?;
    if added_display_seq {
        conn.execute_batch("ALTER TABLE room_messages ADD COLUMN display_seq INTEGER;")?;
    }
    // Backfill any pre-existing non-active rows that have NULL display_seq (upgraded DBs or
    // rows written by legacy tests directly via SQL).
    conn.execute(
        "UPDATE room_messages SET display_seq = msg_id \
         WHERE display_seq IS NULL AND status NOT IN ('queued', 'streaming')",
        [],
    )?;
    if added_last_seen_seq {
        conn.execute(
            "UPDATE room_members \
             SET last_seen_display_seq = last_seen_msg_id \
             WHERE last_seen_display_seq = 0 AND last_seen_msg_id > 0",
            [],
        )?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_room_messages_room_display_seq \
             ON room_messages(room_id, display_seq); \
         CREATE INDEX IF NOT EXISTS idx_events_job ON events(job_id);",
    )?;
    ensure_room_messages_fts(conn);
    Ok(())
}

/// Create and backfill a trigram FTS5 index over `room_messages.content_md` with sync triggers.
/// Fails softly if FTS5/trigram is ever unavailable (search falls back to parameterized `LIKE`).
fn ensure_room_messages_fts(conn: &Connection) {
    let existed: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'room_messages_fts'",
            [],
            |_| Ok(true),
        )
        .optional()
        .ok()
        .flatten()
        .unwrap_or(false);

    let ddl = r#"
        CREATE VIRTUAL TABLE IF NOT EXISTS room_messages_fts
            USING fts5(content_md, content='room_messages', content_rowid='msg_id', tokenize='trigram');

        CREATE TRIGGER IF NOT EXISTS trg_room_messages_fts_ai AFTER INSERT ON room_messages BEGIN
            INSERT INTO room_messages_fts(rowid, content_md) VALUES (new.msg_id, new.content_md);
        END;

        CREATE TRIGGER IF NOT EXISTS trg_room_messages_fts_ad AFTER DELETE ON room_messages BEGIN
            INSERT INTO room_messages_fts(room_messages_fts, rowid, content_md)
            VALUES ('delete', old.msg_id, old.content_md);
        END;

        CREATE TRIGGER IF NOT EXISTS trg_room_messages_fts_au AFTER UPDATE OF content_md ON room_messages BEGIN
            INSERT INTO room_messages_fts(room_messages_fts, rowid, content_md)
            VALUES ('delete', old.msg_id, old.content_md);
            INSERT INTO room_messages_fts(rowid, content_md) VALUES (new.msg_id, new.content_md);
        END;
    "#;

    if conn.execute_batch(ddl).is_ok() && !existed {
        let _ = conn.execute(
            "INSERT INTO room_messages_fts(room_messages_fts) VALUES('rebuild')",
            [],
        );
    }
}

const JOB_COLUMNS: &str = "job_id, group_id, kind, vendor, repo_path, base_branch, branch_name, \
worktree_path, target_job_id, status, prompt, user_verbatim, allowed_paths_json, files_json, \
native_session_id, turn_count, summary, raw_text, structured_json, diff_stat, test_output, \
test_exit_code, warnings_json, blocked_reason, blocked_patch_path, error, created_at, \
updated_at, last_active_at, total_input_tokens, total_cache_read_tokens, total_output_tokens, \
session_cleaned";

fn row_to_repo(r: &Row<'_>) -> rusqlite::Result<RepoRecord> {
    Ok(RepoRecord {
        repo_id: r.get(0)?,
        name: r.get(1)?,
        path: r.get(2)?,
        created_at: r.get(3)?,
        last_used_at: r.get(4)?,
    })
}

fn parse_json_str_vec(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .unwrap_or_default()
}

fn parse_json_value(raw: Option<String>) -> Option<Value> {
    raw.filter(|s| !s.trim().is_empty())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
}

fn row_to_job(r: &Row<'_>) -> rusqlite::Result<JobRecord> {
    let kind_str: String = r.get(2)?;
    let vendor_str: String = r.get(3)?;
    let status_str: String = r.get(9)?;
    let cleaned_int: i64 = r.get::<_, Option<i64>>(32)?.unwrap_or(0);

    Ok(JobRecord {
        job_id: r.get(0)?,
        group_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        kind: JobKind::from_str(&kind_str).unwrap_or(JobKind::Delegate),
        vendor: Vendor::from_str(&vendor_str).unwrap_or(Vendor::Codex),
        repo_path: r.get(4)?,
        base_branch: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        branch_name: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        worktree_path: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        target_job_id: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
        status: JobStatus::from_str(&status_str).unwrap_or(JobStatus::Failed),
        prompt: r.get(10)?,
        user_verbatim: r.get::<_, Option<String>>(11)?.unwrap_or_default(),
        allowed_paths: parse_json_str_vec(r.get(12)?),
        files: parse_json_str_vec(r.get(13)?),
        native_session_id: r.get::<_, Option<String>>(14)?.unwrap_or_default(),
        turn_count: r.get::<_, Option<i64>>(15)?.unwrap_or(0),
        summary: r.get::<_, Option<String>>(16)?.unwrap_or_default(),
        raw_text: r.get::<_, Option<String>>(17)?.unwrap_or_default(),
        structured: parse_json_value(r.get(18)?),
        diff_stat: r.get::<_, Option<String>>(19)?.unwrap_or_default(),
        test_output: r.get::<_, Option<String>>(20)?.unwrap_or_default(),
        test_exit_code: r.get(21)?,
        warnings: parse_json_str_vec(r.get(22)?),
        blocked_reason: r.get::<_, Option<String>>(23)?.unwrap_or_default(),
        blocked_patch_path: r.get::<_, Option<String>>(24)?.unwrap_or_default(),
        error: r.get::<_, Option<String>>(25)?.unwrap_or_default(),
        created_at: r.get(26)?,
        updated_at: r.get(27)?,
        last_active_at: r.get::<_, Option<String>>(28)?.unwrap_or_default(),
        total_input_tokens: r.get::<_, Option<i64>>(29)?.unwrap_or(0),
        total_cache_read_tokens: r.get::<_, Option<i64>>(30)?.unwrap_or(0),
        total_output_tokens: r.get::<_, Option<i64>>(31)?.unwrap_or(0),
        session_cleaned: cleaned_int != 0,
    })
}

fn row_to_turn(r: &Row<'_>) -> rusqlite::Result<JobTurn> {
    let is_wip_int: i64 = r.get::<_, Option<i64>>(7)?.unwrap_or(0);
    Ok(JobTurn {
        id: r.get(0)?,
        job_id: r.get(1)?,
        turn_no: r.get(2)?,
        prompt: r.get(3)?,
        status: r.get(4)?,
        exit_code: r.get(5)?,
        commit_sha: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        is_wip: is_wip_int != 0,
        log_path: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
        started_at: r.get(9)?,
        finished_at: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
        duration_sec: r.get::<_, Option<f64>>(11)?.unwrap_or(0.0),
        input_tokens: r.get::<_, Option<i64>>(12)?.unwrap_or(0),
        cache_read_tokens: r.get::<_, Option<i64>>(13)?.unwrap_or(0),
        output_tokens: r.get::<_, Option<i64>>(14)?.unwrap_or(0),
        raw_text: r.get::<_, Option<String>>(15)?.unwrap_or_default(),
        structured: parse_json_value(r.get(16)?),
        error: r.get::<_, Option<String>>(17)?.unwrap_or_default(),
    })
}

fn row_to_slot(r: &Row<'_>) -> rusqlite::Result<WorktreeSlot> {
    let raw_hashes: Option<String> = r.get(4)?;
    let lockfile_hashes = raw_hashes
        .and_then(|s| serde_json::from_str::<BTreeMap<String, String>>(&s).ok())
        .unwrap_or_default();
    let quarantined_int: i64 = r.get::<_, Option<i64>>(5)?.unwrap_or(0);
    let port_i64: i64 = r.get(3)?;
    Ok(WorktreeSlot {
        repo_path: r.get(0)?,
        vendor: r.get(1)?,
        worktree_path: r.get(2)?,
        port: port_i64.clamp(0, u16::MAX as i64) as u16,
        lockfile_hashes,
        quarantined: quarantined_int != 0,
        quarantine_job_id: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        quarantine_reason: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        updated_at: r.get(8)?,
    })
}
