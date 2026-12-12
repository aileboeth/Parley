"""Antigravity CLI headless runner (`agy.exe -p=...` / `--conversation` / `conversations clean`)."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

from server.config import ServerConfig
from server.git_ops import build_seat_env
from server.runners.base import BaseRunner, TurnRequest, TurnResult, extract_json_fallback
from server.win_job import run_process_in_job

MAX_INLINE_PROMPT_CHARS = 16000


def find_agy_binary() -> str | None:
    on_path = shutil.which("agy")
    if on_path:
        return on_path
    default_win = Path.home() / "AppData" / "Local" / "agy" / "bin" / "agy.exe"
    if default_win.is_file():
        return str(default_win)
    return None


class AgyRunner(BaseRunner):
    vendor = "agy"

    def __init__(self, config: ServerConfig) -> None:
        self.config = config

    def detect(self) -> dict[str, Any]:
        exe = find_agy_binary()
        return {
            "vendor": self.vendor,
            "available": bool(exe),
            "binary": exe or "",
            "isolated_from_ide": True,
            "hint": "" if exe else "Install Antigravity CLI (`agy.exe`).",
        }

    def _write_schema_file(self, kind: str, schema: dict[str, Any]) -> Path:
        self.config.schemas_dir.mkdir(parents=True, exist_ok=True)
        path = self.config.schemas_dir / f"agy_{kind}_schema.json"
        content = json.dumps(schema, ensure_ascii=False, sort_keys=True, indent=2) + "\n"
        if not path.is_file() or path.read_text(encoding="utf-8", errors="replace") != content:
            path.write_text(content, encoding="utf-8")
        return path

    def build_argv(self, req: TurnRequest, *, prompt_arg: str, schema_file: Path | None) -> list[str]:
        exe = find_agy_binary()
        if not exe:
            raise FileNotFoundError("Antigravity CLI (`agy.exe`) not found.")

        argv: list[str] = [
            exe,
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--print-timeout",
            f"{max(30, int(req.timeout_sec))}s",
        ]

        if req.session_id and not req.ephemeral:
            argv.extend(["--conversation", req.session_id])

        if req.readonly:
            argv.append("--sandbox")
        else:
            argv.extend(["--sandbox", "--dangerously-skip-permissions"])

        if req.model:
            argv.extend(["--model", req.model])
        if req.effort:
            argv.extend(["--effort", req.effort])
        if schema_file is not None:
            argv.extend(["--json-schema", str(schema_file)])

        argv.append(f"-p={prompt_arg}")
        return argv

    def run_turn(self, req: TurnRequest) -> TurnResult:
        prompt_arg = req.prompt
        if len(prompt_arg) > MAX_INLINE_PROMPT_CHARS or "\x00" in prompt_arg:
            prompt_file = req.log_path.parent / f"turn_{req.turn_no}_prompt.md"
            prompt_file.parent.mkdir(parents=True, exist_ok=True)
            prompt_file.write_text(req.prompt, encoding="utf-8")
            prompt_arg = (
                f"Read and execute the complete task instructions in {prompt_file.resolve().as_posix()}. "
                "Follow all constraints inside that file."
            )

        schema_file = self._write_schema_file(req.kind, req.schema) if req.schema else None
        argv = self.build_argv(req, prompt_arg=prompt_arg, schema_file=schema_file)
        env = build_seat_env(
            hooks_dir=self.config.hooks_dir,
            vendor=self.vendor,
            port=req.port,
        )

        proc_res = run_process_in_job(
            argv,
            cwd=req.cwd,
            env=env,
            stdin_text=None,
            timeout_sec=req.timeout_sec + 15.0,
            log_path=req.log_path,
            on_stdout_line=req.on_stdout_line,
            cancel_event=req.cancel_event,
        )
        result = self.parse_stream_json(proc_res, fallback_session_id=req.session_id)

        if req.ephemeral and result.session_id:
            self.cleanup_session(result.session_id, None)
        return result

    @staticmethod
    def parse_stream_json(proc_res: Any, *, fallback_session_id: str = "") -> TurnResult:
        conv_id = fallback_session_id
        response_text = ""
        deltas: list[str] = []
        input_tokens = 0
        cache_read_tokens = 0
        output_tokens = 0
        status_str = ""
        error_msg = ""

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

            if obj.get("conversation_id"):
                conv_id = str(obj["conversation_id"])

            ev = obj.get("event")
            if ev == "step_update":
                su = obj.get("step_update")
                if isinstance(su, dict):
                    if su.get("conversation_id"):
                        conv_id = str(su["conversation_id"])
                    if su.get("step_type") == "agent_response" and su.get("text_delta"):
                        deltas.append(str(su["text_delta"]))
            elif ev == "result":
                res = obj.get("result")
                if isinstance(res, dict):
                    if res.get("conversation_id"):
                        conv_id = str(res["conversation_id"])
                    status_str = str(res.get("status", ""))
                    if res.get("response"):
                        response_text = str(res["response"])
                    if res.get("error"):
                        error_msg = str(res["error"])
                    usage = res.get("usage")
                    if isinstance(usage, dict):
                        input_tokens = int(usage.get("input_tokens", 0) or 0)
                        cache_read_tokens = int(usage.get("cache_read_tokens", 0) or 0)
                        output_tokens = int(usage.get("output_tokens", 0) or 0)

        raw_text = (response_text or "".join(deltas)).strip()
        structured = extract_json_fallback(raw_text) if raw_text else None

        if proc_res.timed_out:
            error_msg = error_msg or f"Antigravity turn timed out after {proc_res.duration_sec}s"
        elif proc_res.exit_code != 0 and not error_msg:
            error_msg = proc_res.stderr_text.strip()[:500] or f"agy exited with code {proc_res.exit_code}"
        elif status_str and status_str.upper() not in ("SUCCESS", "OK"):
            error_msg = error_msg or f"agy returned status={status_str}"

        ok = (
            proc_res.exit_code == 0
            and not proc_res.timed_out
            and (not status_str or status_str.upper() in ("SUCCESS", "OK"))
        )
        return TurnResult(
            ok=ok,
            exit_code=proc_res.exit_code,
            timed_out=proc_res.timed_out,
            session_id=conv_id,
            raw_text=raw_text,
            structured=structured,
            input_tokens=input_tokens,
            cache_read_tokens=cache_read_tokens,
            output_tokens=output_tokens,
            duration_sec=proc_res.duration_sec,
            error=error_msg,
        )

    def cleanup_session(self, session_id: str, worktree_path: Path | None = None) -> dict[str, Any]:
        exe = find_agy_binary()
        if not exe:
            return {"cleaned": False, "reason": "agy binary not found"}
        if not session_id:
            return {"cleaned": True, "reason": "no conversation_id to delete"}

        env = os.environ.copy()
        env["NO_PROXY"] = "127.0.0.1,localhost,::1"
        res = subprocess.run(
            [exe, "conversations", "clean", "-y", session_id],
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=30,
        )
        return {
            "cleaned": res.returncode == 0,
            "exit_code": res.returncode,
            "stdout": res.stdout.strip()[:300],
            "stderr": res.stderr.strip()[:300],
        }
