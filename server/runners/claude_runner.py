"""Claude Code headless runner (`claude.exe -p`) with isolated `CLAUDE_CONFIG_DIR`."""

from __future__ import annotations

import json
import re
import shutil
import uuid
from pathlib import Path
from typing import Any

from server.claude_sync import is_claude_home_initialized, sync_claude_env_block
from server.config import ServerConfig
from server.git_ops import build_seat_env
from server.runners.base import BaseRunner, TurnRequest, TurnResult, extract_json_fallback
from server.win_job import run_process_in_job

_SESSION_ID_RE = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")


def find_claude_binary() -> str | None:
    """Prefer native `claude.exe` over `claude.ps1` wrapper on Windows."""
    candidates: list[Path] = []
    which_claude = shutil.which("claude")
    if which_claude:
        p = Path(which_claude)
        if p.suffix.lower() == ".exe":
            return str(p)
        candidates.append(
            p.parent / "node_modules" / "@anthropic-ai" / "claude-code" / "bin" / "claude.exe"
        )
    for base in (
        Path(r"D:\Development\npm-global\node_modules\@anthropic-ai\claude-code\bin\claude.exe"),
        Path.home()
        / "AppData"
        / "Roaming"
        / "npm"
        / "node_modules"
        / "@anthropic-ai"
        / "claude-code"
        / "bin"
        / "claude.exe",
    ):
        candidates.append(base)
    for c in candidates:
        if c.is_file():
            return str(c)
    return which_claude


class ClaudeRunner(BaseRunner):
    vendor = "claude"

    def __init__(self, config: ServerConfig) -> None:
        self.config = config
        self._empty_mcp_path = self.config.schemas_dir / "empty_mcp.json"

    def _ensure_empty_mcp(self) -> Path:
        self._empty_mcp_path.parent.mkdir(parents=True, exist_ok=True)
        if not self._empty_mcp_path.is_file():
            self._empty_mcp_path.write_text('{"mcpServers":{}}\n', encoding="utf-8")
        return self._empty_mcp_path

    def detect(self) -> dict[str, Any]:
        exe = find_claude_binary()
        auth_ready = is_claude_home_initialized(self.config.claude_home)
        return {
            "vendor": self.vendor,
            "available": bool(exe),
            "binary": exe or "",
            "claude_home": str(self.config.claude_home),
            "auth_initialized": auth_ready,
            "login_command": f'$env:CLAUDE_CONFIG_DIR="{self.config.claude_home}"; claude /login',
            "hint": (
                ""
                if auth_ready
                else (
                    "Isolated Claude seat home is not logged in yet. Run once in PowerShell: "
                    f'$env:CLAUDE_CONFIG_DIR="{self.config.claude_home}"; claude /login'
                )
            ),
        }

    def build_argv(self, req: TurnRequest, assigned_session_id: str) -> list[str]:
        exe = find_claude_binary()
        if not exe:
            raise FileNotFoundError("Claude Code CLI (`claude.exe`) not found on PATH.")
        empty_mcp = self._ensure_empty_mcp()

        argv: list[str] = [
            exe,
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--mcp-config",
            str(empty_mcp),
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--exclude-dynamic-system-prompt-sections",
        ]

        if req.ephemeral:
            argv.append("--no-session-persistence")
        elif req.session_id:
            argv.extend(["-r", req.session_id])
        else:
            argv.extend(["--session-id", assigned_session_id])

        if req.readonly:
            allowed_tools = [
                "Read",
                "Grep",
                "Glob",
                "Bash(git diff:*)",
                "Bash(git log:*)",
                "Bash(git show:*)",
                "Bash(git status:*)",
            ]
            for extra_cmd in req.extra_allowed_cmds:
                cmd_clean = extra_cmd.strip()
                if cmd_clean:
                    allowed_tools.append(f"Bash({cmd_clean}:*)")
            argv.extend(
                [
                    "--tools",
                    "Read,Grep,Glob,Bash",
                    "--allowedTools",
                    ",".join(allowed_tools),
                    "--disallowedTools",
                    "Edit,Write,NotebookEdit,Bash(git push:*),Bash(git commit:*)",
                    "--permission-prompts",
                    "none",
                ]
            )
        else:
            argv.extend(
                [
                    "--permission-mode",
                    "acceptEdits",
                    "--disallowedTools",
                    "Bash(git push:*)",
                    "--permission-prompts",
                    "none",
                ]
            )

        if req.model:
            argv.extend(["--model", req.model])
        if req.effort:
            argv.extend(["--effort", req.effort])
        if req.schema:
            argv.extend(["--json-schema", json.dumps(req.schema, ensure_ascii=False, sort_keys=True)])

        return argv

    def run_turn(self, req: TurnRequest) -> TurnResult:
        sync_claude_env_block(self.config.claude_home)

        assigned_sid = req.session_id or ("" if req.ephemeral else str(uuid.uuid4()))
        argv = self.build_argv(req, assigned_sid)
        env = build_seat_env(
            hooks_dir=self.config.hooks_dir,
            vendor=self.vendor,
            port=req.port,
            extra={"CLAUDE_CONFIG_DIR": str(self.config.claude_home)},
        )

        proc_res = run_process_in_job(
            argv,
            cwd=req.cwd,
            env=env,
            stdin_text=req.prompt,
            timeout_sec=req.timeout_sec,
            log_path=req.log_path,
            on_stdout_line=req.on_stdout_line,
            cancel_event=req.cancel_event,
        )
        return self.parse_stream_json(proc_res, fallback_session_id=assigned_sid)

    @staticmethod
    def parse_stream_json(proc_res: Any, *, fallback_session_id: str = "") -> TurnResult:
        session_id = fallback_session_id
        result_text = ""
        assistant_texts: list[str] = []
        structured: dict[str, Any] | None = None
        input_tokens = 0
        cache_read_tokens = 0
        output_tokens = 0
        error_msg = ""
        is_error_event = False

        for line in proc_res.stdout_lines:
            s = line.strip()
            if not s or not s.startswith("{"):
                continue
            try:
                obj = json.loads(s)
            except Exception:
                continue
            if not isinstance(obj, dict):
                continue

            if obj.get("session_id"):
                session_id = str(obj["session_id"])

            ev_type = obj.get("type")
            if ev_type == "assistant":
                msg = obj.get("message")
                if isinstance(msg, dict) and isinstance(msg.get("content"), list):
                    for block in msg["content"]:
                        if isinstance(block, dict) and block.get("type") == "text" and block.get("text"):
                            assistant_texts.append(str(block["text"]))
            elif ev_type == "result":
                if obj.get("is_error"):
                    is_error_event = True
                if isinstance(obj.get("structured_output"), dict):
                    structured = obj["structured_output"]
                res_val = obj.get("result")
                if isinstance(res_val, str) and res_val:
                    result_text = res_val
                elif isinstance(res_val, dict):
                    structured = structured or res_val
                    result_text = json.dumps(res_val, ensure_ascii=False)
                usage = obj.get("usage")
                if isinstance(usage, dict):
                    input_tokens = int(usage.get("input_tokens", 0) or 0)
                    cache_read_tokens = int(usage.get("cache_read_input_tokens", 0) or 0)
                    output_tokens = int(usage.get("output_tokens", 0) or 0)
                if obj.get("error"):
                    error_msg = str(obj["error"])
                elif is_error_event and result_text:
                    error_msg = result_text

        raw_text = result_text or ("\n".join(assistant_texts).strip())
        if structured is None and raw_text:
            structured = extract_json_fallback(raw_text)

        if proc_res.timed_out:
            error_msg = error_msg or f"Claude turn timed out after {proc_res.duration_sec}s"
        elif proc_res.exit_code != 0 and not error_msg:
            error_msg = proc_res.stderr_text.strip()[:500] or f"Claude exited with code {proc_res.exit_code}"

        ok = (proc_res.exit_code == 0) and (not proc_res.timed_out) and (not is_error_event)
        return TurnResult(
            ok=ok,
            exit_code=proc_res.exit_code,
            timed_out=proc_res.timed_out,
            session_id=session_id,
            raw_text=raw_text,
            structured=structured,
            input_tokens=input_tokens,
            cache_read_tokens=cache_read_tokens,
            output_tokens=output_tokens,
            duration_sec=proc_res.duration_sec,
            error=error_msg,
        )

    def cleanup_session(self, session_id: str, worktree_path: Path | None = None) -> dict[str, Any]:
        """Delete ONE session's data from the isolated claude-home.

        `claude purge <worktree>` would delete every session of that project directory, and
        all Claude delegate jobs of a repo share one fixed worktree, so purging after one job
        would break follow-ups on the others. Only files named by this session id are removed,
        and only inside Parley's own `CLAUDE_CONFIG_DIR` (never the user's ~/.claude).
        """
        sid = (session_id or "").strip()
        if not sid:
            return {"cleaned": True, "reason": "no session_id to delete"}
        if not _SESSION_ID_RE.fullmatch(sid):
            return {"cleaned": False, "reason": f"Refused: unexpected session id format: {sid!r}"}

        home = self.config.claude_home.resolve()
        targets: list[Path] = []
        projects = home / "projects"
        if projects.is_dir():
            for proj in projects.iterdir():
                if proj.is_dir():
                    targets.extend(p for p in (proj / f"{sid}.jsonl", proj / sid) if p.exists())
        for sub in ("file-history", "session-env"):
            p = home / sub / sid
            if p.exists():
                targets.append(p)

        removed: list[str] = []
        errors: list[str] = []
        for p in targets:
            try:
                p.resolve().relative_to(home)
            except ValueError:
                errors.append(f"outside claude-home: {p}")
                continue
            try:
                if p.is_dir():
                    shutil.rmtree(p)
                else:
                    p.unlink()
                removed.append(p.relative_to(home).as_posix())
            except OSError as exc:
                errors.append(f"{p.name}: {exc}")
        return {
            "cleaned": not errors,
            "session_id": sid,
            "removed": removed,
            "errors": errors,
        }
