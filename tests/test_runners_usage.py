"""Unit tests for runners, Claude env sync, Codex config sanitization, agy usage parser, and Job Object."""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path

from server.claude_sync import sync_claude_env_block
from server.config import ServerConfig
from server.models import DELEGATE_RESULT_SCHEMA
from server.runners.agy_runner import AgyRunner
from server.runners.base import TurnRequest
from server.runners.claude_runner import ClaudeRunner
from server.runners.codex_runner import CodexRunner, inspect_codex_user_config
from server.usage import parse_agy_usage_tsv
from server.win_job import ProcessResult, run_process_in_job


def test_claude_env_sync_and_runner(tmp_path: Path, monkeypatch) -> None:
    user_settings = tmp_path / "user_settings.json"
    claude_home = tmp_path / "claude-home"
    user_settings.write_text(
        json.dumps(
            {
                "env": {"ANTHROPIC_BASE_URL": "https://relay.example/v1"},
                "hooks": {"Stop": [{"command": "curl http://127.0.0.1:47900/stop"}]},
            }
        ),
        encoding="utf-8",
    )
    info = sync_claude_env_block(claude_home, user_claude_settings=user_settings)
    assert info["synced_env_keys"] == ["ANTHROPIC_BASE_URL"]
    synced = json.loads((claude_home / "settings.json").read_text(encoding="utf-8"))
    assert synced["env"]["ANTHROPIC_BASE_URL"] == "https://relay.example/v1"
    assert not synced.get("hooks")

    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    runner = ClaudeRunner(cfg)
    monkeypatch.setattr("server.runners.claude_runner.find_claude_binary", lambda: "claude.exe")

    req1 = TurnRequest(
        job_id="j1",
        turn_no=1,
        kind="delegate",
        vendor="claude",
        cwd=tmp_path,
        prompt="hello",
        log_path=tmp_path / "t1.jsonl",
        port=18100,
        schema=DELEGATE_RESULT_SCHEMA,
        model="claude-opus-4-6",
        effort="high",
    )
    argv1 = runner.build_argv(req1, "11111111-1111-1111-1111-111111111111")
    assert "--bare" not in argv1
    assert "--session-id" in argv1
    assert "--exclude-dynamic-system-prompt-sections" in argv1
    assert "--strict-mcp-config" in argv1

    # Cleanup removes ONE session's data from the isolated claude-home and keeps the
    # other sessions of the same (shared) worktree project resumable.
    sid_a = "aaaaaaaa-1111-2222-3333-444444444444"
    sid_b = "bbbbbbbb-1111-2222-3333-444444444444"
    proj = cfg.claude_home / "projects" / "D--agent-parley-worktrees-demo-claude"
    proj.mkdir(parents=True)
    for sid in (sid_a, sid_b):
        (proj / f"{sid}.jsonl").write_text("{}\n", encoding="utf-8")
        (proj / sid / "subagents").mkdir(parents=True)
        (cfg.claude_home / "file-history" / sid).mkdir(parents=True)
        (cfg.claude_home / "session-env" / sid).mkdir(parents=True)
    res = runner.cleanup_session(sid_a, worktree_path=tmp_path / "anywhere")
    assert res["cleaned"] is True and len(res["removed"]) == 4
    assert not (proj / f"{sid_a}.jsonl").exists() and not (proj / sid_a).exists()
    assert not (cfg.claude_home / "file-history" / sid_a).exists()
    assert (proj / f"{sid_b}.jsonl").is_file() and (proj / sid_b).is_dir()
    assert (cfg.claude_home / "session-env" / sid_b).is_dir()
    # Anything that is not a session UUID (e.g. a path) is refused.
    bad = runner.cleanup_session("..\\..\\x", worktree_path=None)
    assert bad["cleaned"] is False and "Refused" in bad["reason"]


def test_codex_config_sanitization_and_runner(tmp_path: Path, monkeypatch) -> None:
    fake_toml = tmp_path / "config.toml"
    fake_toml.write_text(
        'model = "gpt-5.3-codex"\n'
        'model_provider = "custom"\n'
        'model_reasoning_effort = "high"\n'
        '[model_providers.custom]\n'
        'api_key = "sk-super-secret-value-never-expose"\n',
        encoding="utf-8",
    )
    meta = inspect_codex_user_config(fake_toml)
    assert meta == {
        "configured_model": "gpt-5.3-codex",
        "model_provider": "custom",
        "model_reasoning_effort": "high",
    }
    assert "secret" not in json.dumps(meta)

    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    runner = CodexRunner(cfg)
    monkeypatch.setattr(runner, "_binary", lambda: "codex.exe")

    req = TurnRequest(
        job_id="j1",
        turn_no=2,
        kind="delegate",
        vendor="codex",
        cwd=tmp_path,
        prompt="fix",
        log_path=tmp_path / "t2.jsonl",
        port=18200,
        session_id="tid-123",
    )
    argv = runner.build_argv(req, schema_file=None, last_msg_file=tmp_path / "last.txt")
    assert argv[:4] == ["codex.exe", "exec", "resume", "tid-123"]
    assert 'approval_policy="never"' in argv
    assert 'sandbox_mode="workspace-write"' in argv
    assert argv[-1] == "-"


def test_agy_runner_and_usage_tsv_parser(tmp_path: Path, monkeypatch) -> None:
    sample_tsv = (
        "Gemini Models\tWeekly Limit Remaining\t15%\t2026-12-13T04:42:14Z\n"
        "Gemini Models\tFive Hour Limit Remaining\t99%\t2026-12-12T12:33:41Z\n"
        "Claude and GPT models\tWeekly Limit Remaining\t96%\t2026-12-18T03:04:05Z\n"
        "Claude and GPT models\tFive Hour Limit Remaining\t100%\t\n"
    )
    quotas = parse_agy_usage_tsv(sample_tsv)
    assert len(quotas) == 4
    assert quotas[0]["group"] == "Gemini Models"
    assert quotas[0]["remaining_pct"] == 15.0
    assert quotas[0]["resets_at"] == "2026-12-13T04:42:14Z"
    assert quotas[3]["remaining_pct"] == 100.0
    assert quotas[3]["resets_at"] == ""

    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    runner = AgyRunner(cfg)
    monkeypatch.setattr("server.runners.agy_runner.find_agy_binary", lambda: "agy.exe")

    proc = ProcessResult(
        exit_code=0,
        stdout_lines=[
            json.dumps({"event": "init", "conversation_id": "conv-abc"}),
            json.dumps(
                {
                    "event": "result",
                    "result": {
                        "conversation_id": "conv-abc",
                        "status": "SUCCESS",
                        "response": "OK",
                        "usage": {"input_tokens": 10000, "cache_read_tokens": 8000, "output_tokens": 50},
                    },
                }
            ),
        ],
        stderr_text="",
        timed_out=False,
        duration_sec=2.0,
    )
    parsed = runner.parse_stream_json(proc)
    assert parsed.ok and parsed.session_id == "conv-abc" and parsed.cache_read_tokens == 8000


def test_win_job_object_streams_callback_and_kills_on_timeout(tmp_path: Path) -> None:
    seen: list[tuple[int, str]] = []
    log_path = tmp_path / "stream.jsonl"
    code = "import time; print('STREAM_A', flush=True); print('STREAM_B', flush=True); time.sleep(20)"
    res = run_process_in_job(
        [sys.executable, "-c", code],
        cwd=tmp_path,
        env=os.environ.copy(),
        timeout_sec=1.2,
        log_path=log_path,
        on_stdout_line=lambda n, line: seen.append((n, line)),
    )
    assert res.timed_out is True
    assert (1, "STREAM_A") in seen and (2, "STREAM_B") in seen
    assert "STREAM_B" in log_path.read_text(encoding="utf-8")
