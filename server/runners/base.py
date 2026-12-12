"""Common runner contract and resilient JSON fallback parser."""

from __future__ import annotations

import json
import re
import threading
from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable

_FENCED_JSON_RE = re.compile(r"```(?:json)?\s*(\{.*?\})\s*```", re.DOTALL)


def extract_json_fallback(text: str) -> dict[str, Any] | None:
    """Parse a JSON object from raw model output with graceful fallback.

    Returns None instead of raising so callers degrade cleanly to plain text + git diff.
    """
    stripped = (text or "").strip()
    if not stripped:
        return None
    try:
        parsed = json.loads(stripped)
        if isinstance(parsed, dict):
            return parsed
    except Exception:
        pass

    for candidate in reversed(_FENCED_JSON_RE.findall(stripped)):
        try:
            parsed = json.loads(candidate)
            if isinstance(parsed, dict):
                return parsed
        except Exception:
            continue

    start = stripped.find("{")
    end = stripped.rfind("}")
    if start != -1 and end > start:
        try:
            parsed = json.loads(stripped[start : end + 1])
            if isinstance(parsed, dict):
                return parsed
        except Exception:
            pass
    return None


@dataclass(slots=True)
class TurnRequest:
    job_id: str
    turn_no: int
    kind: str  # delegate | consult | review
    vendor: str  # claude | codex | agy
    cwd: Path
    prompt: str
    log_path: Path
    port: int
    timeout_sec: float = 600.0
    session_id: str = ""
    ephemeral: bool = False
    readonly: bool = False
    schema: dict[str, Any] | None = None
    model: str = ""
    effort: str = ""
    extra_allowed_cmds: list[str] = field(default_factory=list)
    cancel_event: threading.Event | None = None
    on_stdout_line: Callable[[int, str], None] | None = None


@dataclass(slots=True)
class TurnResult:
    ok: bool
    exit_code: int
    timed_out: bool
    session_id: str
    raw_text: str
    structured: dict[str, Any] | None
    input_tokens: int = 0
    cache_read_tokens: int = 0
    output_tokens: int = 0
    duration_sec: float = 0.0
    error: str = ""


class BaseRunner(ABC):
    vendor: str = ""

    @abstractmethod
    def detect(self) -> dict[str, Any]:
        """Return availability and diagnostic info for `/api/v1/doctor`."""

    @abstractmethod
    def run_turn(self, req: TurnRequest) -> TurnResult:
        """Execute one synchronous turn inside a managed process tree."""

    @abstractmethod
    def cleanup_session(self, session_id: str, worktree_path: Path | None = None) -> dict[str, Any]:
        """Permanently clean up a native session without touching user main sessions."""
