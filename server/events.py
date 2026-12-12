"""Real-time thread-safe EventBus for WebSocket streaming and reconnect replay."""

from __future__ import annotations

import asyncio
import json
import threading
from collections import deque
from dataclasses import dataclass
from typing import Any

from server.storage import Storage, utc_now_iso


def parse_live_log_line(vendor: str, raw_line: str) -> dict[str, Any]:
    """Extract a lightweight display-friendly summary from a single JSONL log line."""
    s = raw_line.strip()
    if not s.startswith("{"):
        return {"kind": "raw", "text": s[:500]}
    try:
        obj = json.loads(s)
    except Exception:
        return {"kind": "raw", "text": s[:500]}
    if not isinstance(obj, dict):
        return {"kind": "raw", "text": s[:500]}

    # Claude Code stream-json
    if vendor == "claude":
        ev_type = obj.get("type", "")
        if ev_type == "system":
            return {"kind": "init", "session_id": obj.get("session_id", ""), "text": f"init session={obj.get('session_id', '')}"}
        if ev_type == "assistant":
            msg = obj.get("message") or {}
            blocks = msg.get("content") if isinstance(msg, dict) else []
            parts: list[str] = []
            tools: list[str] = []
            if isinstance(blocks, list):
                for b in blocks:
                    if not isinstance(b, dict):
                        continue
                    if b.get("type") == "text" and b.get("text"):
                        parts.append(str(b["text"]))
                    elif b.get("type") == "tool_use" and b.get("name"):
                        tools.append(str(b["name"]))
            if tools:
                return {"kind": "tool_use", "tools": tools, "text": f"tool: {', '.join(tools)}"}
            if parts:
                return {"kind": "assistant", "text": " ".join(parts)[:600]}
        if ev_type == "result":
            return {
                "kind": "result",
                "is_error": bool(obj.get("is_error")),
                "usage": obj.get("usage") or {},
                "text": str(obj.get("result") or obj.get("error") or "")[:400],
            }

    # Codex JSONL
    if vendor == "codex":
        ev_type = obj.get("type", "")
        if ev_type == "thread.started":
            return {"kind": "init", "session_id": obj.get("thread_id", ""), "text": f"thread={obj.get('thread_id', '')}"}
        if ev_type == "item.completed":
            item = obj.get("item") or {}
            itype = item.get("type", "item") if isinstance(item, dict) else "item"
            txt = (item.get("text") or item.get("command") or "") if isinstance(item, dict) else ""
            return {"kind": str(itype), "text": str(txt)[:500]}
        if ev_type == "turn.completed":
            return {"kind": "result", "usage": obj.get("usage") or {}, "text": "turn.completed"}
        if ev_type in ("turn.failed", "error"):
            err = obj.get("error")
            msg = err.get("message") if isinstance(err, dict) else obj.get("message")
            return {"kind": "error", "text": str(msg or s)[:500]}

    # Antigravity CLI stream-json
    if vendor == "agy":
        ev = obj.get("event", "")
        if ev == "init":
            return {"kind": "init", "session_id": obj.get("conversation_id", ""), "text": f"conv={obj.get('conversation_id', '')}"}
        if ev == "step_update":
            su = obj.get("step_update") or {}
            if isinstance(su, dict):
                if su.get("text_delta"):
                    return {"kind": "delta", "step_type": su.get("step_type", ""), "text": str(su["text_delta"])}
                return {
                    "kind": "step",
                    "step_type": su.get("step_type", ""),
                    "state": su.get("state", ""),
                    "text": f"{su.get('step_type', '')} ({su.get('state', '')})",
                }
        if ev == "result":
            res = obj.get("result") or {}
            if isinstance(res, dict):
                return {
                    "kind": "result",
                    "status": res.get("status", ""),
                    "usage": res.get("usage") or {},
                    "text": str(res.get("response") or res.get("error") or "")[:400],
                }

    return {"kind": "json", "text": s[:400]}


@dataclass(slots=True, eq=False)
class Subscriber:
    queue: asyncio.Queue[dict[str, Any]]
    job_id_filter: str | None = None


class EventBus:
    """Broadcasts durable milestones (SQLite-backed) and live stream lines to WebSocket clients."""

    def __init__(self, storage: Storage, ring_size: int = 2000) -> None:
        self.storage = storage
        self._loop: asyncio.AbstractEventLoop | None = None
        self._subscribers: set[Subscriber] = set()
        self._ring: deque[dict[str, Any]] = deque(maxlen=ring_size)
        self._lock = threading.Lock()
        self._ephemeral_seq = 0

    def attach_loop(self, loop: asyncio.AbstractEventLoop) -> None:
        self._loop = loop

    def head_seq(self) -> int:
        return self.storage.max_event_seq()

    def subscribe(self, job_id_filter: str | None = None) -> Subscriber:
        sub = Subscriber(queue=asyncio.Queue(maxsize=500), job_id_filter=job_id_filter)
        self._subscribers.add(sub)
        return sub

    def unsubscribe(self, sub: Subscriber) -> None:
        self._subscribers.discard(sub)

    def replay_since(self, since_seq: int, job_id_filter: str | None = None) -> list[dict[str, Any]]:
        """Replay durable milestone events after `since_seq` on WebSocket reconnect."""
        events = self.storage.list_events_since(since_seq, limit=500)
        if job_id_filter:
            events = [e for e in events if not e.get("job_id") or e.get("job_id") == job_id_filter]
        return events

    def emit(self, event_type: str, payload: dict[str, Any], *, job_id: str = "") -> dict[str, Any]:
        """Persist a durable milestone event to SQLite and broadcast to all WebSocket clients."""
        ev = self.storage.append_event(event_type, payload, job_id=job_id)
        with self._lock:
            self._ring.append(ev)
        self._fanout(ev)
        return ev

    def emit_live_log(
        self,
        *,
        job_id: str,
        turn_no: int,
        vendor: str,
        line_no: int,
        raw_line: str,
    ) -> None:
        """Broadcast a high-frequency live stdout line without bloating SQLite."""
        with self._lock:
            self._ephemeral_seq += 1
            ephemeral_id = self._ephemeral_seq
        parsed = parse_live_log_line(vendor, raw_line)
        ev = {
            "seq": None,
            "stream_seq": ephemeral_id,
            "ts": utc_now_iso(),
            "type": "job.log_line",
            "job_id": job_id,
            "payload": {
                "job_id": job_id,
                "turn_no": turn_no,
                "vendor": vendor,
                "line_no": line_no,
                "parsed": parsed,
                "raw": raw_line[:2000],
            },
        }
        self._fanout(ev)

    def _fanout(self, ev: dict[str, Any]) -> None:
        loop = self._loop
        if loop is None or loop.is_closed():
            return

        def _deliver() -> None:
            ev_job = ev.get("job_id", "")
            for sub in list(self._subscribers):
                if sub.job_id_filter and ev_job and sub.job_id_filter != ev_job:
                    continue
                if sub.queue.full():
                    try:
                        sub.queue.get_nowait()
                    except asyncio.QueueEmpty:
                        pass
                try:
                    sub.queue.put_nowait(ev)
                except asyncio.QueueFull:
                    pass

        try:
            loop.call_soon_threadsafe(_deliver)
        except RuntimeError:
            pass
