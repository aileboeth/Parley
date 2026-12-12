"""End-to-end tests: Tauri CORS/token guard, repos/.parley.toml, WebSocket live streaming, and CLI."""

from __future__ import annotations

import json
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

import uvicorn
from fastapi.testclient import TestClient

from server.app import create_app
from server.config import ServerConfig
from server.git_ops import run_git
from server.runners.base import BaseRunner, TurnRequest, TurnResult


class MockRunner(BaseRunner):
    def __init__(self, vendor: str, behavior: dict[str, Any] | None = None) -> None:
        self.vendor = vendor
        self.behavior = behavior or {}
        self.active = 0
        self.max_concurrent = 0
        self.calls: list[TurnRequest] = []
        self.cleaned_sessions: list[str] = []
        self._lock = threading.Lock()

    def detect(self) -> dict[str, Any]:
        return {"vendor": self.vendor, "available": True, "binary": f"mock-{self.vendor}"}

    def run_turn(self, req: TurnRequest) -> TurnResult:
        with self._lock:
            self.active += 1
            self.max_concurrent = max(self.max_concurrent, self.active)
            self.calls.append(req)
        try:
            req.log_path.parent.mkdir(parents=True, exist_ok=True)
            line1 = json.dumps({"type": "system", "session_id": f"sid-{self.vendor}-{req.job_id}"})
            line2 = json.dumps({"type": "result", "result": f"{self.vendor} finished"})
            req.log_path.write_text(line1 + "\n" + line2 + "\n", encoding="utf-8")
            if req.on_stdout_line is not None:
                req.on_stdout_line(1, line1)
                req.on_stdout_line(2, line2)

            delay = float(self.behavior.get("delay", 0.05))
            if delay > 0:
                time.sleep(delay)

            sid = req.session_id or f"sid-{self.vendor}-{req.job_id}"

            if req.kind == "consult":
                structured = {
                    "stance": f"{self.vendor} recommends modular backend",
                    "proposal": f"Proposal from {self.vendor}",
                    "risks": [f"{self.vendor} risk"],
                    "files_checked": ["app.py"],
                }
                return TurnResult(
                    ok=True,
                    exit_code=0,
                    timed_out=False,
                    session_id="",
                    raw_text=json.dumps(structured),
                    structured=structured,
                    input_tokens=1000,
                    cache_read_tokens=0,
                    output_tokens=100,
                    duration_sec=delay,
                )

            if req.kind == "review":
                structured = {
                    "verdict": "approve",
                    "summary": f"{self.vendor} reviewed diff cleanly",
                    "findings": [],
                }
                return TurnResult(
                    ok=True,
                    exit_code=0,
                    timed_out=False,
                    session_id="",
                    raw_text=json.dumps(structured),
                    structured=structured,
                    input_tokens=800,
                    cache_read_tokens=0,
                    output_tokens=60,
                    duration_sec=delay,
                )

            if self.behavior.get("trigger_secret_block"):
                (req.cwd / ".env").write_text("API_KEY=secret\n", encoding="utf-8")
                (req.cwd / "good.py").write_text("OK = True\n", encoding="utf-8")
            else:
                fname = f"{self.vendor}_turn_{req.turn_no}.py"
                (req.cwd / fname).write_text(f"# job={req.job_id}\nVAL = {req.turn_no}\n", encoding="utf-8")

            structured = {
                "status": "done",
                "summary": f"{self.vendor} turn {req.turn_no} complete",
                "changed_files": [f"{self.vendor}_turn_{req.turn_no}.py"],
                "questions": [],
                "notes": "",
            }
            return TurnResult(
                ok=True,
                exit_code=0,
                timed_out=False,
                session_id=sid,
                raw_text=json.dumps(structured),
                structured=structured,
                input_tokens=2000,
                cache_read_tokens=1600 if req.turn_no > 1 else 0,
                output_tokens=90,
                duration_sec=delay,
            )
        finally:
            with self._lock:
                self.active -= 1

    def cleanup_session(self, session_id: str, worktree_path: Path | None = None) -> dict[str, Any]:
        self.cleaned_sessions.append(session_id)
        return {"cleaned": True, "session_id": session_id}


def _make_repo(tmp_path: Path) -> Path:
    repo = tmp_path / "demo-repo"
    subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, capture_output=True)
    run_git(repo, ["config", "user.name", "demo"])
    run_git(repo, ["config", "user.email", "demo@local"])
    (repo / "app.py").write_text("def add(a, b):\n    return a + b\n", encoding="utf-8")
    py_cmd = f'"{sys.executable}" -c "print(98765)"'
    (repo / ".parley.toml").write_text(f"[parley]\ntest_cmd = {json.dumps(py_cmd)}\n", encoding="utf-8")
    run_git(repo, ["add", "-A"])
    run_git(repo, ["commit", "-m", "init"])
    return repo


def test_tauri_cors_repos_config_ws_streaming_and_full_flow(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    runners = {
        "claude": MockRunner("claude", {"delay": 0.08}),
        "codex": MockRunner("codex", {"delay": 0.1}),
        "agy": MockRunner("agy", {"delay": 0.08}),
    }
    app = create_app(cfg, runners=runners)

    with TestClient(app) as client:
        # 1. Tauri 2 origins allowed; external origins & hosts blocked
        assert client.get("/api/v1/health", headers={"Origin": "http://tauri.localhost"}).status_code == 200
        assert client.get("/api/v1/health", headers={"Origin": "https://tauri.localhost"}).status_code == 200
        assert client.get("/api/v1/health", headers={"Origin": "tauri://localhost"}).status_code == 200
        assert client.get("/api/v1/health", headers={"Origin": "https://evil.example.com"}).status_code == 403
        assert client.get("/api/v1/health", headers={"Host": "evil.example.com"}).status_code == 403

        # 2. Repo registration, file listing, and `.parley.toml` PUT/GET roundtrip
        r_reg = client.post("/api/v1/repos", json={"path": str(repo), "name": "Demo"}).json()
        repo_id = r_reg["repo_id"]
        assert r_reg["live"]["current_branch"] == "main"
        assert r_reg["live"]["has_parley_toml"] is True

        files_res = client.get(f"/api/v1/repos/{repo_id}/files?q=app").json()
        assert "app.py" in files_res["files"]

        cfg_old = client.get(f"/api/v1/repos/{repo_id}/config").json()["config"]
        cfg_old["max_deleted_files"] = 22
        cfg_new = client.put(f"/api/v1/repos/{repo_id}/config", json=cfg_old).json()["config"]
        assert cfg_new["max_deleted_files"] == 22

        # 3. Global settings PUT/GET persistence
        s_put = client.put(
            "/api/v1/settings",
            json={"vendor_models": {"codex": {"model": "gpt-5.3-codex"}}},
        ).json()
        assert s_put["vendor_models"]["codex"]["model"] == "gpt-5.3-codex"
        assert (cfg.parley_home / "config.toml").is_file()

        # 4. WebSocket live streaming during a delegate job
        with client.websocket_connect("/ws/events") as ws:
            hello = ws.receive_json()
            assert hello["type"] == "hello"
            start_seq = hello["head_seq"]

            d1 = client.post(
                "/api/v1/delegate",
                json={
                    "vendor": "codex",
                    "repo_path": str(repo),
                    "task": "Write backend service",
                    "user_verbatim": "后端加一个服务",
                },
            ).json()
            jid = d1["job_id"]

            seen_types: set[str] = set()
            seen_live_log = False
            for _ in range(40):
                ev = ws.receive_json()
                seen_types.add(ev["type"])
                if ev["type"] == "job.log_line" and ev["job_id"] == jid:
                    seen_live_log = True
                if ev["type"] == "job.status_changed" and ev["job_id"] == jid and ev["payload"]["new_status"] == "awaiting_review":
                    break
            assert "job.created" in seen_types
            assert "job.turn_started" in seen_types
            assert "job.test_finished" in seen_types
            assert seen_live_log is True

        # Verify WebSocket reconnect replay via since_seq
        with client.websocket_connect(f"/ws/events?since_seq={start_seq}") as ws2:
            h2 = ws2.receive_json()
            assert h2["head_seq"] > start_seq
            replayed = ws2.receive_json()
            assert replayed["seq"] > start_seq

        # 5. Structured diff, merge preview, cross-vendor review, linked reviews[], stats, merge + cleanup
        sdiff = client.get(f"/api/v1/jobs/{jid}/diff?format=structured").json()
        assert sdiff["total_files"] == 1
        assert sdiff["files"][0]["path"] == "codex_turn_1.py"

        # Editing `.parley.toml` earlier left main dirty -> merge-preview catches it!
        prev_dirty = client.get(f"/api/v1/jobs/{jid}/merge-preview").json()
        assert prev_dirty["main_is_clean"] is False
        assert prev_dirty["can_merge"] is False
        assert prev_dirty["has_conflicts"] is False

        # Commit `.parley.toml` on main -> merge-preview now reports can_merge=True
        run_git(repo, ["add", ".parley.toml"])
        run_git(repo, ["commit", "-m", "update parley config"])
        prev = client.get(f"/api/v1/jobs/{jid}/merge-preview").json()
        assert prev["can_merge"] is True and prev["has_conflicts"] is False

        rev = client.post("/api/v1/review", json={"target_job_id": jid, "reviewer": "claude"}).json()
        client.post("/api/v1/wait", json={"job_ids": [rev["job_id"]], "mode": "all", "timeout_sec": 10})
        detail = client.get(f"/api/v1/jobs/{jid}").json()
        assert len(detail["reviews"]) == 1
        assert detail["reviews"][0]["structured"]["verdict"] == "approve"
        assert detail["test_exit_code"] == 0 and "98765" in detail["test_output"]

        # Parallel consult group endpoint
        c_res = client.post(
            "/api/v1/consult",
            json={"vendors": ["claude", "agy"], "repo_path": str(repo), "question": "Best desktop IPC?"},
        ).json()
        client.post("/api/v1/wait", json={"job_ids": c_res["job_ids"], "mode": "all", "timeout_sec": 10})
        grp = client.get(f"/api/v1/consults/{c_res['group_id']}").json()
        assert len(grp["jobs"]) == 2
        assert all(j["status"] == "completed" for j in grp["jobs"])

        # Merge + cleanup + stats
        m = client.post(f"/api/v1/jobs/{jid}/merge", json={"no_ff": True, "cleanup_session": True})
        assert m.status_code == 200
        assert (repo / "codex_turn_1.py").is_file()
        stats = client.get("/api/v1/stats").json()
        assert stats["vendors"]["codex"]["merged_jobs"] == 1


def test_cancel_skips_tests_and_cancelled_queued_job_never_runs(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)  # .parley.toml has a test_cmd
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    runners = {
        "claude": MockRunner("claude", {"delay": 1.0}),
        "codex": MockRunner("codex"),
        "agy": MockRunner("agy"),
    }
    with TestClient(create_app(cfg, runners=runners)) as client:
        body = {"vendor": "claude", "repo_path": str(repo)}
        j1 = client.post("/api/v1/delegate", json={**body, "task": "long turn"}).json()["job_id"]
        j2 = client.post("/api/v1/delegate", json={**body, "task": "waits for the seat"}).json()["job_id"]
        for _ in range(200):
            if client.get(f"/api/v1/jobs/{j1}").json()["status"] == "running":
                break
            time.sleep(0.02)
        client.post(f"/api/v1/jobs/{j2}/cancel")
        client.post(f"/api/v1/jobs/{j1}/cancel")
        client.post("/api/v1/wait", json={"job_ids": [j1, j2], "mode": "all", "timeout_sec": 15})

        d1 = client.get(f"/api/v1/jobs/{j1}").json()
        d2 = client.get(f"/api/v1/jobs/{j2}").json()
        assert d1["status"] == "cancelled"
        assert d1["test_exit_code"] is None and d1["test_output"] == ""
        assert d2["status"] == "cancelled" and d2["turn_count"] == 0
        assert [c.job_id for c in runners["claude"].calls] == [j1]


def test_unblock_discard_resets_a_quarantined_worktree(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    runners = {
        "claude": MockRunner("claude", {"trigger_secret_block": True}),
        "codex": MockRunner("codex"),
        "agy": MockRunner("agy"),
    }
    app = create_app(cfg, runners=runners)
    with TestClient(app) as client:
        jid = client.post(
            "/api/v1/delegate", json={"vendor": "claude", "repo_path": str(repo), "task": "leaks a secret"}
        ).json()["job_id"]
        client.post("/api/v1/wait", json={"job_ids": [jid], "mode": "all", "timeout_sec": 10})
        job = client.get(f"/api/v1/jobs/{jid}").json()
        assert job["status"] == "blocked"
        wt = Path(job["worktree_path"])

        # Simulate the case where the post-block reset failed: content left behind + quarantine.
        (wt / ".env").write_text("API_KEY=secret\n", encoding="utf-8")
        storage = app.state.storage
        slot = storage.get_slot(job["repo_path"], "claude")
        storage.upsert_slot(
            repo_path=job["repo_path"], vendor="claude", worktree_path=slot["worktree_path"],
            port=int(slot["port"]), quarantined=True, quarantine_job_id=jid, quarantine_reason="test",
        )

        res = client.post(f"/api/v1/jobs/{jid}/unblock", json={"action": "discard"})
        assert res.status_code == 200 and res.json()["status"] == "awaiting_review"
        assert not (wt / ".env").exists()
        assert run_git(wt, ["status", "--porcelain"]).stdout.strip() == ""
        assert storage.get_slot(job["repo_path"], "claude")["quarantined"] is False


def test_shutdown_endpoint_asks_uvicorn_to_exit_gracefully(tmp_path: Path) -> None:
    from types import SimpleNamespace

    cfg = ServerConfig(parley_home=tmp_path / "parley", allow_shutdown=True)
    app = create_app(cfg, runners={v: MockRunner(v) for v in ("claude", "codex", "agy")})
    fake_server = SimpleNamespace(should_exit=False)
    app.state.uvicorn_server = fake_server
    with TestClient(app) as client:
        assert client.post("/api/v1/system/shutdown").json()["shutting_down"] is True
        for _ in range(40):
            if fake_server.should_exit:
                break
            time.sleep(0.05)
    assert fake_server.should_exit is True


def test_optional_api_token_and_cli_roundtrip(tmp_path: Path) -> None:
    repo = _make_repo(tmp_path)
    token = "parley-test-secret-token"
    cfg = ServerConfig(parley_home=tmp_path / "parley", api_token=token)
    runners = {
        "claude": MockRunner("claude", {"trigger_secret_block": True, "delay": 0.02}),
        "codex": MockRunner("codex", {"delay": 0.02}),
        "agy": MockRunner("agy", {"delay": 0.02}),
    }
    # Quick auth check with its own fresh app instance (lifespan closes storage on exit)
    with TestClient(create_app(cfg, runners=runners)) as tc:
        assert tc.get("/api/v1/health").status_code == 200
        assert tc.get("/api/v1/jobs").status_code == 401
        assert tc.get("/api/v1/jobs", headers={"Authorization": f"Bearer {token}"}).status_code == 200

    # Real Uvicorn + `cli/parley.py` CLI roundtrip on a fresh app instance
    app = create_app(cfg, runners=runners)
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()

    server = uvicorn.Server(uvicorn.Config(app, host="127.0.0.1", port=port, log_level="error"))
    thread = threading.Thread(target=server.run, daemon=True)
    thread.start()

    url = f"http://127.0.0.1:{port}"
    parley_py = Path(__file__).resolve().parent.parent / "cli" / "parley.py"

    for _ in range(40):
        res = subprocess.run([sys.executable, "-X", "utf8", str(parley_py), "--url", url, "health"], capture_output=True, text=True)
        if res.returncode == 0:
            break
        time.sleep(0.1)
    else:
        server.should_exit = True
        raise AssertionError("Test uvicorn server did not start")

    try:
        prompt_text = '请保留“中文弯引号”和 `反引号`\n多行任务内容'
        d = subprocess.run(
            [
                sys.executable, "-X", "utf8", str(parley_py),
                "--url", url, "--token", token,
                "delegate", "codex", "--repo", str(repo), "--json", "-",
            ],
            input=prompt_text,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=True,
        )
        jid = json.loads(d.stdout)["job_id"]

        w = subprocess.run(
            [sys.executable, "-X", "utf8", str(parley_py), "--url", url, "--token", token, "wait", "--all", jid, "--json"],
            capture_output=True, text=True, encoding="utf-8", check=True,
        )
        assert json.loads(w.stdout)["done"] is True

        mp = subprocess.run(
            [sys.executable, "-X", "utf8", str(parley_py), "--url", url, "--token", token, "merge", jid, "--preview"],
            capture_output=True, text=True, encoding="utf-8", check=True,
        )
        assert json.loads(mp.stdout)["can_merge"] is True

        m = subprocess.run(
            [sys.executable, "-X", "utf8", str(parley_py), "--url", url, "--token", token, "merge", jid, "--cleanup"],
            capture_output=True, text=True, encoding="utf-8", check=True,
        )
        assert json.loads(m.stdout)["merged"] is True
        assert (repo / "codex_turn_1.py").is_file()
    finally:
        server.should_exit = True
        thread.join(timeout=5.0)
