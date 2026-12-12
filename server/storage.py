"""SQLite WAL persistence for repos, jobs, turns, worktree slots, durable events, and stats."""

from __future__ import annotations

import json
import sqlite3
import threading
from datetime import datetime, timezone
from pathlib import Path
from typing import Any


def utc_now_iso() -> str:
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


class Storage:
    """Thread-safe SQLite WAL store for Parley."""

    def __init__(self, db_path: Path, jobs_dir: Path) -> None:
        self.db_path = db_path
        self.jobs_dir = jobs_dir
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self.jobs_dir.mkdir(parents=True, exist_ok=True)
        self._lock = threading.RLock()
        self._conn = sqlite3.connect(str(self.db_path), check_same_thread=False)
        self._conn.row_factory = sqlite3.Row
        self._init_db()

    def _init_db(self) -> None:
        with self._lock:
            cur = self._conn.cursor()
            cur.execute("PRAGMA journal_mode=WAL;")
            cur.execute("PRAGMA synchronous=NORMAL;")
            cur.execute("PRAGMA foreign_keys=ON;")
            cur.executescript(
                """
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
                """
            )
            self._conn.commit()

    def close(self) -> None:
        with self._lock:
            self._conn.close()

    def job_dir(self, job_id: str) -> Path:
        d = self.jobs_dir / job_id
        d.mkdir(parents=True, exist_ok=True)
        return d

    # --- Repositories ---

    def upsert_repo(self, repo_id: str, name: str, path: str) -> dict[str, Any]:
        now = utc_now_iso()
        with self._lock:
            existing = self._conn.execute("SELECT * FROM repos WHERE path = ?", (path,)).fetchone()
            if existing:
                new_name = name or existing["name"]
                self._conn.execute(
                    "UPDATE repos SET name = ?, last_used_at = ? WHERE repo_id = ?",
                    (new_name, now, existing["repo_id"]),
                )
                self._conn.commit()
                return self.get_repo(existing["repo_id"])  # type: ignore[return-value]
            self._conn.execute(
                "INSERT INTO repos (repo_id, name, path, created_at, last_used_at) VALUES (?, ?, ?, ?, ?)",
                (repo_id, name, path, now, now),
            )
            self._conn.commit()
        return self.get_repo(repo_id)  # type: ignore[return-value]

    def get_repo(self, repo_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute("SELECT * FROM repos WHERE repo_id = ?", (repo_id,)).fetchone()
        return dict(row) if row else None

    def get_repo_by_path(self, path: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute("SELECT * FROM repos WHERE path = ?", (path,)).fetchone()
        return dict(row) if row else None

    def list_repos(self) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._conn.execute("SELECT * FROM repos ORDER BY last_used_at DESC").fetchall()
        return [dict(r) for r in rows]

    def delete_repo(self, repo_id: str) -> bool:
        with self._lock:
            cur = self._conn.execute("DELETE FROM repos WHERE repo_id = ?", (repo_id,))
            self._conn.commit()
            return cur.rowcount > 0

    def touch_repo(self, path: str) -> None:
        now = utc_now_iso()
        with self._lock:
            self._conn.execute("UPDATE repos SET last_used_at = ? WHERE path = ?", (now, path))
            self._conn.commit()

    # --- Durable Events ---

    def append_event(self, event_type: str, payload: dict[str, Any], job_id: str = "") -> dict[str, Any]:
        ts = utc_now_iso()
        with self._lock:
            cur = self._conn.execute(
                "INSERT INTO events (ts, event_type, job_id, payload_json) VALUES (?, ?, ?, ?)",
                (ts, event_type, job_id, json.dumps(payload, ensure_ascii=False)),
            )
            self._conn.commit()
            seq = int(cur.lastrowid)
        return {"seq": seq, "ts": ts, "type": event_type, "job_id": job_id, "payload": payload}

    def list_events_since(self, since_seq: int, limit: int = 500) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM events WHERE seq > ? ORDER BY seq ASC LIMIT ?",
                (since_seq, limit),
            ).fetchall()
        out = []
        for r in rows:
            try:
                payload = json.loads(r["payload_json"])
            except Exception:
                payload = {}
            out.append(
                {
                    "seq": int(r["seq"]),
                    "ts": r["ts"],
                    "type": r["event_type"],
                    "job_id": r["job_id"],
                    "payload": payload,
                }
            )
        return out

    def max_event_seq(self) -> int:
        with self._lock:
            row = self._conn.execute("SELECT COALESCE(MAX(seq), 0) AS m FROM events").fetchone()
        return int(row["m"]) if row else 0

    # --- Jobs ---

    def mark_interrupted_jobs_on_startup(self) -> int:
        now = utc_now_iso()
        with self._lock:
            cur = self._conn.execute(
                """
                UPDATE jobs
                SET status = 'failed',
                    error = CASE WHEN error = '' THEN 'Daemon restarted while job was in flight' ELSE error END,
                    updated_at = ?
                WHERE status IN ('queued', 'running')
                """,
                (now,),
            )
            self._conn.commit()
            return cur.rowcount

    def create_job(self, record: dict[str, Any]) -> dict[str, Any]:
        now = utc_now_iso()
        row = {
            "job_id": record["job_id"],
            "group_id": record.get("group_id", ""),
            "kind": record["kind"],
            "vendor": record["vendor"],
            "repo_path": record["repo_path"],
            "base_branch": record.get("base_branch", ""),
            "branch_name": record.get("branch_name", ""),
            "worktree_path": record.get("worktree_path", ""),
            "target_job_id": record.get("target_job_id", ""),
            "status": record.get("status", "queued"),
            "prompt": record["prompt"],
            "user_verbatim": record.get("user_verbatim", ""),
            "allowed_paths_json": json.dumps(record.get("allowed_paths", []), ensure_ascii=False),
            "files_json": json.dumps(record.get("files", []), ensure_ascii=False),
            "native_session_id": record.get("native_session_id", ""),
            "turn_count": record.get("turn_count", 0),
            "created_at": now,
            "updated_at": now,
        }
        cols = ", ".join(row.keys())
        placeholders = ", ".join(["?"] * len(row))
        with self._lock:
            self._conn.execute(f"INSERT INTO jobs ({cols}) VALUES ({placeholders})", tuple(row.values()))
            self._conn.commit()
        return self.get_job(row["job_id"])  # type: ignore[return-value]

    def update_job(self, job_id: str, **fields: Any) -> dict[str, Any] | None:
        if not fields:
            return self.get_job(job_id)
        mapped: dict[str, Any] = {}
        for k, v in fields.items():
            if k in ("allowed_paths", "files", "warnings"):
                mapped[f"{k}_json"] = json.dumps(v, ensure_ascii=False)
            elif k == "structured":
                mapped["structured_json"] = json.dumps(v, ensure_ascii=False) if v is not None else ""
            else:
                mapped[k] = v
        mapped["updated_at"] = utc_now_iso()
        sets = ", ".join(f"{k} = ?" for k in mapped.keys())
        with self._lock:
            self._conn.execute(f"UPDATE jobs SET {sets} WHERE job_id = ?", (*mapped.values(), job_id))
            self._conn.commit()
        return self.get_job(job_id)

    def delete_job(self, job_id: str) -> bool:
        with self._lock:
            cur = self._conn.execute("DELETE FROM jobs WHERE job_id = ?", (job_id,))
            self._conn.commit()
            return cur.rowcount > 0

    def _hydrate_job(self, row: sqlite3.Row) -> dict[str, Any]:
        d = dict(row)
        for src, dst in (
            ("allowed_paths_json", "allowed_paths"),
            ("files_json", "files"),
            ("warnings_json", "warnings"),
        ):
            raw = d.pop(src, "[]")
            try:
                d[dst] = json.loads(raw) if raw else []
            except Exception:
                d[dst] = []
        raw_s = d.pop("structured_json", "")
        try:
            d["structured"] = json.loads(raw_s) if raw_s else None
        except Exception:
            d["structured"] = None
        d["session_cleaned"] = bool(d.get("session_cleaned", 0))
        return d

    def get_job(self, job_id: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute("SELECT * FROM jobs WHERE job_id = ?", (job_id,)).fetchone()
        return self._hydrate_job(row) if row else None

    def list_jobs(
        self,
        *,
        limit: int = 50,
        group_id: str | None = None,
        job_ids: list[str] | None = None,
        repo_path: str | None = None,
        kind: str | None = None,
        status: str | None = None,
        target_job_id: str | None = None,
    ) -> list[dict[str, Any]]:
        with self._lock:
            if job_ids:
                placeholders = ",".join("?" for _ in job_ids)
                rows = self._conn.execute(
                    f"SELECT * FROM jobs WHERE job_id IN ({placeholders}) ORDER BY created_at ASC",
                    tuple(job_ids),
                ).fetchall()
            else:
                where: list[str] = []
                params: list[Any] = []
                if group_id:
                    where.append("group_id = ?")
                    params.append(group_id)
                if repo_path:
                    where.append("repo_path = ?")
                    params.append(repo_path)
                if kind:
                    where.append("kind = ?")
                    params.append(kind)
                if status:
                    where.append("status = ?")
                    params.append(status)
                if target_job_id:
                    where.append("target_job_id = ?")
                    params.append(target_job_id)
                clause = ("WHERE " + " AND ".join(where)) if where else ""
                order = "ASC" if (group_id or target_job_id) else "DESC"
                params.append(limit)
                rows = self._conn.execute(
                    f"SELECT * FROM jobs {clause} ORDER BY created_at {order} LIMIT ?",
                    tuple(params),
                ).fetchall()
        return [self._hydrate_job(r) for r in rows]

    def list_consult_groups(self, *, repo_path: str | None = None, limit: int = 30) -> list[dict[str, Any]]:
        with self._lock:
            where = "WHERE kind = 'consult' AND group_id != ''"
            params: list[Any] = []
            if repo_path:
                where += " AND repo_path = ?"
                params.append(repo_path)
            params.append(limit)
            rows = self._conn.execute(
                f"""
                SELECT group_id, MIN(created_at) AS created_at, MAX(updated_at) AS updated_at,
                       repo_path, prompt, user_verbatim, COUNT(*) AS vendor_count
                FROM jobs {where}
                GROUP BY group_id
                ORDER BY created_at DESC
                LIMIT ?
                """,
                tuple(params),
            ).fetchall()
        out = []
        for r in rows:
            d = dict(r)
            d["jobs"] = self.list_jobs(group_id=d["group_id"])
            out.append(d)
        return out

    # --- Turns ---

    def create_turn(self, job_id: str, turn_no: int, prompt: str, log_path: str) -> int:
        now = utc_now_iso()
        with self._lock:
            cur = self._conn.execute(
                """
                INSERT INTO job_turns (job_id, turn_no, prompt, status, log_path, started_at)
                VALUES (?, ?, ?, 'running', ?, ?)
                """,
                (job_id, turn_no, prompt, log_path, now),
            )
            self._conn.commit()
            return int(cur.lastrowid)

    def finish_turn(self, turn_id: int, **fields: Any) -> None:
        mapped = dict(fields)
        if "structured" in mapped:
            val = mapped.pop("structured")
            mapped["structured_json"] = json.dumps(val, ensure_ascii=False) if val is not None else ""
        mapped.setdefault("finished_at", utc_now_iso())
        sets = ", ".join(f"{k} = ?" for k in mapped.keys())
        with self._lock:
            self._conn.execute(f"UPDATE job_turns SET {sets} WHERE id = ?", (*mapped.values(), turn_id))
            self._conn.commit()

    def list_turns(self, job_id: str) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT * FROM job_turns WHERE job_id = ? ORDER BY turn_no ASC",
                (job_id,),
            ).fetchall()
        out = []
        for r in rows:
            d = dict(r)
            raw_s = d.pop("structured_json", "")
            try:
                d["structured"] = json.loads(raw_s) if raw_s else None
            except Exception:
                d["structured"] = None
            d["is_wip"] = bool(d.get("is_wip", 0))
            out.append(d)
        return out

    # --- Slots ---

    def get_slot(self, repo_path: str, vendor: str) -> dict[str, Any] | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT * FROM worktree_slots WHERE repo_path = ? AND vendor = ?",
                (repo_path, vendor),
            ).fetchone()
        if not row:
            return None
        d = dict(row)
        try:
            d["lockfile_hashes"] = json.loads(d.pop("lockfile_hashes_json", "{}"))
        except Exception:
            d["lockfile_hashes"] = {}
        d["quarantined"] = bool(d.get("quarantined", 0))
        return d

    def upsert_slot(
        self,
        *,
        repo_path: str,
        vendor: str,
        worktree_path: str,
        port: int,
        lockfile_hashes: dict[str, str] | None = None,
        quarantined: bool | None = None,
        quarantine_job_id: str | None = None,
        quarantine_reason: str | None = None,
    ) -> dict[str, Any]:
        existing = self.get_slot(repo_path, vendor)
        hashes = lockfile_hashes if lockfile_hashes is not None else (existing["lockfile_hashes"] if existing else {})
        q_flag = int(quarantined) if quarantined is not None else (int(existing["quarantined"]) if existing else 0)
        q_job = quarantine_job_id if quarantine_job_id is not None else (existing["quarantine_job_id"] if existing else "")
        q_reason = quarantine_reason if quarantine_reason is not None else (existing["quarantine_reason"] if existing else "")
        now = utc_now_iso()
        with self._lock:
            self._conn.execute(
                """
                INSERT INTO worktree_slots
                    (repo_path, vendor, worktree_path, port, lockfile_hashes_json,
                     quarantined, quarantine_job_id, quarantine_reason, updated_at)
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(repo_path, vendor) DO UPDATE SET
                    worktree_path = excluded.worktree_path,
                    port = excluded.port,
                    lockfile_hashes_json = excluded.lockfile_hashes_json,
                    quarantined = excluded.quarantined,
                    quarantine_job_id = excluded.quarantine_job_id,
                    quarantine_reason = excluded.quarantine_reason,
                    updated_at = excluded.updated_at
                """,
                (
                    repo_path,
                    vendor,
                    worktree_path,
                    port,
                    json.dumps(hashes, ensure_ascii=False),
                    q_flag,
                    q_job,
                    q_reason,
                    now,
                ),
            )
            self._conn.commit()
        return self.get_slot(repo_path, vendor)  # type: ignore[return-value]

    def list_slots(self, repo_path: str | None = None) -> list[dict[str, Any]]:
        with self._lock:
            if repo_path:
                rows = self._conn.execute(
                    "SELECT * FROM worktree_slots WHERE repo_path = ? ORDER BY vendor ASC",
                    (repo_path,),
                ).fetchall()
            else:
                rows = self._conn.execute(
                    "SELECT * FROM worktree_slots ORDER BY updated_at DESC"
                ).fetchall()
        out = []
        for r in rows:
            d = dict(r)
            try:
                d["lockfile_hashes"] = json.loads(d.pop("lockfile_hashes_json", "{}"))
            except Exception:
                d["lockfile_hashes"] = {}
            d["quarantined"] = bool(d.get("quarantined", 0))
            out.append(d)
        return out

    # --- Logs & Metrics ---

    def tail_job_log(self, job_id: str, max_lines: int = 80, turn_no: int | None = None) -> list[str]:
        turns = self.list_turns(job_id)
        if not turns:
            return []
        target = turns[-1]
        if turn_no is not None:
            for t in turns:
                if t["turn_no"] == turn_no:
                    target = t
                    break
        log_path = Path(target.get("log_path", ""))
        if not log_path.is_file():
            return []
        try:
            text = log_path.read_text(encoding="utf-8", errors="replace")
        except Exception:
            return []
        return text.splitlines()[-max_lines:]

    def vendor_stats(self, repo_path: str | None = None) -> dict[str, Any]:
        jobs = self.list_jobs(limit=1000, repo_path=repo_path)
        by_vendor: dict[str, dict[str, Any]] = {}
        for v in ("claude", "codex", "agy"):
            by_vendor[v] = {
                "vendor": v,
                "total_jobs": 0,
                "delegate_jobs": 0,
                "consult_jobs": 0,
                "review_jobs": 0,
                "merged_jobs": 0,
                "blocked_jobs": 0,
                "failed_jobs": 0,
                "tests_passed": 0,
                "tests_failed": 0,
                "total_input_tokens": 0,
                "total_cache_read_tokens": 0,
                "total_output_tokens": 0,
                "cache_hit_ratio": 0.0,
            }
        for j in jobs:
            v = j["vendor"]
            if v not in by_vendor:
                continue
            s = by_vendor[v]
            s["total_jobs"] += 1
            if j["kind"] == "delegate":
                s["delegate_jobs"] += 1
            elif j["kind"] == "consult":
                s["consult_jobs"] += 1
            elif j["kind"] == "review":
                s["review_jobs"] += 1
            if j["status"] == "merged":
                s["merged_jobs"] += 1
            elif j["status"] == "blocked":
                s["blocked_jobs"] += 1
            elif j["status"] == "failed":
                s["failed_jobs"] += 1
            if j.get("test_exit_code") == 0:
                s["tests_passed"] += 1
            elif j.get("test_exit_code") is not None:
                s["tests_failed"] += 1
            s["total_input_tokens"] += int(j.get("total_input_tokens") or 0)
            s["total_cache_read_tokens"] += int(j.get("total_cache_read_tokens") or 0)
            s["total_output_tokens"] += int(j.get("total_output_tokens") or 0)

        for s in by_vendor.values():
            denom = s["total_input_tokens"] + s["total_cache_read_tokens"]
            s["cache_hit_ratio"] = round(s["total_cache_read_tokens"] / denom, 4) if denom > 0 else 0.0

        return {"total_jobs": len(jobs), "vendors": by_vendor}
