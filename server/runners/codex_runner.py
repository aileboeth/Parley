"""Codex CLI headless runner (AppX `codex.exe exec` / `exec resume` / `delete --force`)."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tomllib
from pathlib import Path
from typing import Any

from server.config import ServerConfig
from server.git_ops import build_seat_env
from server.runners.base import BaseRunner, TurnRequest, TurnResult, extract_json_fallback
from server.win_job import run_process_in_job


def find_codex_binary() -> str | None:
    """Locate `codex.exe` from PATH or dynamically from the Windows OpenAI.Codex AppX package."""
    on_path = shutil.which("codex")
    if on_path:
        return on_path

    if os.name == "nt":
        try:
            res = subprocess.run(
                [
                    "powershell",
                    "-NoProfile",
                    "-Command",
                    "(Get-AppxPackage OpenAI.Codex | Select-Object -First 1).InstallLocation",
                ],
                capture_output=True,
                text=True,
                timeout=10,
            )
            install_loc = res.stdout.strip()
            if install_loc:
                candidate = Path(install_loc) / "app" / "resources" / "codex.exe"
                if candidate.is_file():
                    return str(candidate)
        except Exception:
            pass
    return None


def inspect_codex_user_config(config_path: Path | None = None) -> dict[str, str]:
    """Read ONLY sanitized non-secret model metadata from `~/.codex/config.toml`."""
    p = config_path or (Path.home() / ".codex" / "config.toml")
    if not p.is_file():
        return {}
    try:
        data = tomllib.loads(p.read_text(encoding="utf-8-sig"))
    except Exception:
        return {}
    if not isinstance(data, dict):
        return {}
    return {
        "configured_model": str(data.get("model", "") or ""),
        "model_provider": str(data.get("model_provider", "") or ""),
        "model_reasoning_effort": str(data.get("model_reasoning_effort", "") or ""),
    }


class CodexRunner(BaseRunner):
    vendor = "codex"

    def __init__(self, config: ServerConfig) -> None:
        self.config = config
        self._cached_binary: str | None = None

    def _binary(self) -> str | None:
        if self._cached_binary and Path(self._cached_binary).is_file():
            return self._cached_binary
        self._cached_binary = find_codex_binary()
        return self._cached_binary

    def detect(self) -> dict[str, Any]:
        exe = self._binary()
        meta = inspect_codex_user_config()
        return {
            "vendor": self.vendor,
            "available": bool(exe),
            "binary": exe or "",
            "uses_user_config_toml": True,
            **meta,
            "hint": "" if exe else "Install OpenAI Codex CLI or OpenAI.Codex desktop package.",
        }

    def _write_schema_file(self, kind: str, schema: dict[str, Any]) -> Path:
        self.config.schemas_dir.mkdir(parents=True, exist_ok=True)
        path = self.config.schemas_dir / f"codex_{kind}_schema.json"
        content = json.dumps(schema, ensure_ascii=False, sort_keys=True, indent=2) + "\n"
        if not path.is_file() or path.read_text(encoding="utf-8", errors="replace") != content:
            path.write_text(content, encoding="utf-8")
        return path

    def build_argv(
        self,
        req: TurnRequest,
        *,
        schema_file: Path | None,
        last_msg_file: Path,
    ) -> list[str]:
        exe = self._binary()
        if not exe:
            raise FileNotFoundError("Codex CLI (`codex.exe`) not found on PATH or AppX.")

        sandbox = "read-only" if req.readonly else "workspace-write"
        is_resume = bool(req.session_id) and (not req.ephemeral)

        if is_resume:
            argv: list[str] = [exe, "exec", "resume", req.session_id]
        else:
            argv = [exe, "exec"]

        argv.extend(
            [
                "--disable",
                "hooks",
                "-c",
                "notify=[]",
                "-c",
                'approval_policy="never"',
                "-c",
                f'sandbox_mode="{sandbox}"',
                "--json",
                "-o",
                str(last_msg_file),
            ]
        )

        if req.ephemeral and not is_resume:
            argv.append("--ephemeral")
        if req.model:
            argv.extend(["-m", req.model])
        if req.effort:
            argv.extend(["-c", f'model_reasoning_effort="{req.effort}"'])
        if schema_file is not None:
            argv.extend(["--output-schema", str(schema_file)])

        argv.append("-")
        return argv

    def run_turn(self, req: TurnRequest) -> TurnResult:
        schema_file = self._write_schema_file(req.kind, req.schema) if req.schema else None
        last_msg_file = req.log_path.parent / f"turn_{req.turn_no}_last.txt"
        argv = self.build_argv(req, schema_file=schema_file, last_msg_file=last_msg_file)
        env = build_seat_env(
            hooks_dir=self.config.hooks_dir,
            vendor=self.vendor,
            port=req.port,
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
        return self.parse_jsonl(
            proc_res,
            fallback_session_id=req.session_id,
            last_msg_file=last_msg_file,
        )

    @staticmethod
    def parse_jsonl(
        proc_res: Any,
        *,
        fallback_session_id: str = "",
        last_msg_file: Path | None = None,
    ) -> TurnResult:
        thread_id = fallback_session_id
        agent_messages: list[str] = []
        input_tokens = 0
        cache_read_tokens = 0
        output_tokens = 0
        error_msg = ""
        turn_failed = False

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

            ev_type = obj.get("type")
            if ev_type == "thread.started" and obj.get("thread_id"):
                thread_id = str(obj["thread_id"])
            elif ev_type == "item.completed":
                item = obj.get("item")
                if isinstance(item, dict) and item.get("type") in ("agent_message", "message"):
                    txt = item.get("text") or ""
                    if txt:
                        agent_messages.append(str(txt))
            elif ev_type == "turn.completed":
                usage = obj.get("usage")
                if isinstance(usage, dict):
                    input_tokens += int(usage.get("input_tokens", 0) or 0)
                    cache_read_tokens += int(usage.get("cached_input_tokens", 0) or 0)
                    output_tokens += int(usage.get("output_tokens", 0) or 0)
            elif ev_type in ("error", "turn.failed"):
                turn_failed = True
                err_obj = obj.get("error")
                if isinstance(err_obj, dict) and err_obj.get("message"):
                    error_msg = str(err_obj["message"])
                elif obj.get("message"):
                    error_msg = str(obj["message"])

        raw_text = ""
        if last_msg_file is not None and last_msg_file.is_file():
            try:
                raw_text = last_msg_file.read_text(encoding="utf-8", errors="replace").strip()
            except Exception:
                raw_text = ""
        if not raw_text and agent_messages:
            raw_text = agent_messages[-1].strip()

        structured = extract_json_fallback(raw_text) if raw_text else None

        if proc_res.timed_out:
            error_msg = error_msg or f"Codex turn timed out after {proc_res.duration_sec}s"
        elif proc_res.exit_code != 0 and not error_msg:
            error_msg = proc_res.stderr_text.strip()[:500] or f"Codex exited with code {proc_res.exit_code}"

        ok = (proc_res.exit_code == 0) and (not proc_res.timed_out) and (not turn_failed)
        return TurnResult(
            ok=ok,
            exit_code=proc_res.exit_code,
            timed_out=proc_res.timed_out,
            session_id=thread_id,
            raw_text=raw_text,
            structured=structured,
            input_tokens=input_tokens,
            cache_read_tokens=cache_read_tokens,
            output_tokens=output_tokens,
            duration_sec=proc_res.duration_sec,
            error=error_msg,
        )

    def cleanup_session(self, session_id: str, worktree_path: Path | None = None) -> dict[str, Any]:
        exe = self._binary()
        if not exe:
            return {"cleaned": False, "reason": "codex binary not found"}
        if not session_id:
            return {"cleaned": True, "reason": "no session_id to delete"}

        env = os.environ.copy()
        env["NO_PROXY"] = "127.0.0.1,localhost,::1"
        res = subprocess.run(
            [exe, "delete", "--force", session_id],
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
