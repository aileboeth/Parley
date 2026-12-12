"""Parley FastAPI + WebSocket local backend (`127.0.0.1:8766`), Tauri 2 desktop ready."""

from __future__ import annotations

import argparse
import asyncio
import os
import signal
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import uvicorn
from fastapi import FastAPI, HTTPException, Query, Request, WebSocket, WebSocketDisconnect
from fastapi.middleware.cors import CORSMiddleware
from fastapi.responses import JSONResponse, PlainTextResponse

from server import __version__
from server.config import ServerConfig
from server.events import EventBus, parse_live_log_line
from server.git_ops import GitError
from server.models import (
    ConsultRequest,
    DelegateRequest,
    GlobalSettingsUpdateRequest,
    MergeRequest,
    RepoConfigUpdateRequest,
    RepoRegisterRequest,
    ReviewRequest,
    SlotClearQuarantineRequest,
    UnblockRequest,
    WaitRequest,
)
from server.orchestrator import Orchestrator
from server.runners import BaseRunner
from server.storage import Storage

ALLOWED_HOSTS = {"127.0.0.1", "localhost", "[::1]", "testserver"}
ALLOWED_ORIGIN_PREFIXES = (
    "http://127.0.0.1",
    "http://localhost",
    "http://[::1]",
    "http://tauri.localhost",
    "https://tauri.localhost",
    "tauri://localhost",
)


def _host_without_port(raw_host: str) -> str:
    h = (raw_host or "").strip().lower()
    if h.startswith("["):
        end = h.find("]")
        return h[: end + 1] if end != -1 else h
    return h.split(":", 1)[0]


def _is_allowed_origin(origin: str) -> bool:
    low = (origin or "").strip().lower()
    if not low:
        return True
    return any(low == p or low.startswith(p + ":") or low.startswith(p + "/") for p in ALLOWED_ORIGIN_PREFIXES)


def create_app(
    config: ServerConfig | None = None,
    runners: dict[str, BaseRunner] | None = None,
) -> FastAPI:
    cfg = config or ServerConfig()
    cfg.ensure_dirs()
    storage = Storage(cfg.db_path, cfg.jobs_dir)
    event_bus = EventBus(storage)
    orch = Orchestrator(cfg, storage, event_bus, runners=runners)

    @asynccontextmanager
    async def lifespan(_app: FastAPI):
        orch.startup(asyncio.get_running_loop())
        try:
            yield
        finally:
            await orch.shutdown()
            storage.close()

    app = FastAPI(title="Parley Backend", version=__version__, lifespan=lifespan)
    app.state.config = cfg
    app.state.storage = storage
    app.state.event_bus = event_bus
    app.state.orchestrator = orch

    # Tauri 2 WebView2 + local Vite dev CORS support
    app.add_middleware(
        CORSMiddleware,
        allow_origin_regex=r"^(https?://(127\.0\.0\.1|localhost|\[::1\])(:\d+)?|https?://tauri\.localhost|tauri://localhost)$",
        allow_credentials=True,
        allow_methods=["*"],
        allow_headers=["*"],
    )

    @app.middleware("http")
    async def loopback_and_token_guard(request: Request, call_next):
        host = _host_without_port(request.headers.get("host", ""))
        if host and host not in ALLOWED_HOSTS:
            return JSONResponse(status_code=403, content={"detail": f"Forbidden host header: {host}"})

        origin = request.headers.get("origin", "")
        if origin and not _is_allowed_origin(origin):
            return JSONResponse(status_code=403, content={"detail": f"Forbidden origin header: {origin}"})

        if cfg.api_token and request.method != "OPTIONS" and request.url.path != "/api/v1/health":
            auth = request.headers.get("authorization", "")
            header_tok = request.headers.get("x-parley-token", "")
            expected = f"Bearer {cfg.api_token}"
            if auth != expected and header_tok != cfg.api_token:
                return JSONResponse(status_code=401, content={"detail": "Invalid or missing Parley API token"})

        return await call_next(request)

    # --- System & Health ---

    @app.get("/")
    async def root() -> dict[str, Any]:
        return {
            "service": "parley-backend",
            "version": __version__,
            "docs": "/docs",
            "health": "/api/v1/health",
            "ws_events": "/ws/events",
        }

    @app.get("/api/v1/health")
    async def health() -> dict[str, Any]:
        jobs = storage.list_jobs(limit=200)
        running = sum(1 for j in jobs if j["status"] in ("queued", "running"))
        return {
            "ok": True,
            "service": "parley",
            "version": __version__,
            "pid": os.getpid(),
            "parley_home": str(cfg.parley_home),
            "ws_url": f"ws://{cfg.host}:{cfg.port}/ws/events",
            "head_seq": event_bus.head_seq(),
            "active_jobs": running,
            "total_jobs": len(jobs),
        }

    @app.get("/api/v1/doctor")
    async def doctor() -> dict[str, Any]:
        return orch.doctor()

    @app.get("/api/v1/usage")
    async def usage(
        refresh: bool = Query(default=False),
        repo_path: str | None = Query(default=None),
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            orch.usage.snapshot,
            force_refresh=refresh,
            repo_path=repo_path,
        )

    @app.get("/api/v1/stats")
    async def stats(repo_path: str | None = Query(default=None)) -> dict[str, Any]:
        return storage.vendor_stats(repo_path=repo_path)

    @app.get("/api/v1/settings")
    async def get_settings() -> dict[str, Any]:
        return cfg.settings_snapshot()

    @app.put("/api/v1/settings")
    async def put_settings(req: GlobalSettingsUpdateRequest) -> dict[str, Any]:
        if req.vendor_ports is not None:
            for k, v in req.vendor_ports.items():
                cfg.vendor_ports[str(k)] = int(v)
        if req.vendor_models is not None:
            cfg.default_vendor_models = {
                str(v): {str(ik): str(iv).strip() for ik, iv in opts.items() if str(iv).strip()}
                for v, opts in req.vendor_models.items()
            }
        if req.routing_table is not None:
            cfg.routing_table = [
                {
                    "task_type": str(item.get("task_type", "")).strip(),
                    "label": str(item.get("label", item.get("task_type", ""))).strip(),
                    "vendor": str(item.get("vendor", "")).strip(),
                }
                for item in req.routing_table
                if item.get("task_type") and item.get("vendor")
            ]
        cfg.save_global_overrides()
        return cfg.settings_snapshot()

    @app.post("/api/v1/system/shutdown")
    async def shutdown_server() -> dict[str, Any]:
        if not cfg.allow_shutdown:
            raise HTTPException(
                status_code=403,
                detail="Shutdown endpoint disabled (start backend with --allow-shutdown for Tauri sidecar control).",
            )

        async def _exit_soon() -> None:
            await asyncio.sleep(0.15)
            server = getattr(app.state, "uvicorn_server", None)
            if server is not None:
                # Graceful: lifespan shutdown runs (cancel jobs, close SQLite).
                server.should_exit = True
            else:
                # Not started via main(); on Windows this is a hard TerminateProcess.
                os.kill(os.getpid(), signal.SIGTERM)

        asyncio.create_task(_exit_soon())
        return {"shutting_down": True, "pid": os.getpid()}

    # --- Repository Management & `.parley.toml` ---

    @app.get("/api/v1/repos")
    async def list_repos() -> dict[str, Any]:
        repos = await asyncio.to_thread(orch.list_repos_enriched)
        return {"repos": repos}

    @app.post("/api/v1/repos")
    async def register_repo(req: RepoRegisterRequest) -> dict[str, Any]:
        try:
            return await asyncio.to_thread(orch.register_repo, req.path, req.name)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.get("/api/v1/repos/{repo_id}")
    async def get_repo(repo_id: str) -> dict[str, Any]:
        try:
            return await asyncio.to_thread(orch.get_repo_detail, repo_id)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc

    @app.delete("/api/v1/repos/{repo_id}")
    async def delete_repo(repo_id: str) -> dict[str, Any]:
        removed = orch.delete_repo(repo_id)
        if not removed:
            raise HTTPException(status_code=404, detail=f"Repository not found: {repo_id}")
        return {"deleted": True, "repo_id": repo_id}

    @app.get("/api/v1/repos/{repo_id}/config")
    async def get_repo_config(repo_id: str) -> dict[str, Any]:
        try:
            detail = await asyncio.to_thread(orch.get_repo_detail, repo_id)
            return {
                "repo_id": repo_id,
                "path": detail["path"],
                "has_parley_toml": detail["live"]["has_parley_toml"],
                "config": detail["config"],
            }
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc

    @app.put("/api/v1/repos/{repo_id}/config")
    async def put_repo_config(repo_id: str, req: RepoConfigUpdateRequest) -> dict[str, Any]:
        try:
            return await asyncio.to_thread(orch.update_repo_config, repo_id, req.model_dump())
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.get("/api/v1/repos/{repo_id}/files")
    async def get_repo_files(
        repo_id: str,
        q: str = Query(default=""),
        limit: int = Query(default=300, ge=1, le=2000),
    ) -> dict[str, Any]:
        try:
            return await asyncio.to_thread(orch.list_repo_files, repo_id, q, limit)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc

    # --- Dispatch & Orchestration ---

    @app.post("/api/v1/delegate")
    async def post_delegate(req: DelegateRequest) -> dict[str, Any]:
        try:
            return await orch.submit_delegate(req)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.post("/api/v1/consult")
    async def post_consult(req: ConsultRequest) -> dict[str, Any]:
        try:
            return await orch.submit_consult(req)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.post("/api/v1/review")
    async def post_review(req: ReviewRequest) -> dict[str, Any]:
        try:
            return await orch.submit_review(req)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.post("/api/v1/wait")
    async def post_wait(req: WaitRequest) -> dict[str, Any]:
        try:
            return await orch.wait_for_jobs(
                req.job_ids,
                mode=req.mode,
                timeout_sec=req.timeout_sec or 25.0,
            )
        except ValueError as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc

    # --- Consult Group Queries ---

    @app.get("/api/v1/consults")
    async def list_consults(
        repo_path: str | None = Query(default=None),
        limit: int = Query(default=30, ge=1, le=200),
    ) -> dict[str, Any]:
        return {"consults": storage.list_consult_groups(repo_path=repo_path, limit=limit)}

    @app.get("/api/v1/consults/{group_id}")
    async def get_consult_group(group_id: str) -> dict[str, Any]:
        jobs = storage.list_jobs(group_id=group_id)
        if not jobs:
            raise HTTPException(status_code=404, detail=f"Consult group not found: {group_id}")
        first = jobs[0]
        return {
            "group_id": group_id,
            "repo_path": first["repo_path"],
            "question": first["prompt"],
            "user_verbatim": first["user_verbatim"],
            "files": first["files"],
            "created_at": first["created_at"],
            "jobs": jobs,
        }

    # --- Job Queries, Diffs, Merge Preview, Actions ---

    @app.get("/api/v1/jobs")
    async def list_jobs(
        ids: str | None = Query(default=None),
        group_id: str | None = Query(default=None),
        repo_path: str | None = Query(default=None),
        kind: str | None = Query(default=None),
        status: str | None = Query(default=None),
        limit: int = Query(default=50, ge=1, le=500),
    ) -> dict[str, Any]:
        id_list = [x.strip() for x in ids.split(",") if x.strip()] if ids else None
        jobs = storage.list_jobs(
            limit=limit,
            group_id=group_id,
            job_ids=id_list,
            repo_path=repo_path,
            kind=kind,
            status=status,
        )
        return {"jobs": jobs}

    @app.get("/api/v1/jobs/{job_id}")
    async def get_job(job_id: str, log_tail: int = Query(default=60, ge=0, le=500)) -> dict[str, Any]:
        job = storage.get_job(job_id)
        if not job:
            raise HTTPException(status_code=404, detail=f"Job not found: {job_id}")
        out = dict(job)
        out["turns"] = storage.list_turns(job_id)
        out["reviews"] = storage.list_jobs(target_job_id=job_id) if job["kind"] == "delegate" else []
        raw_lines = storage.tail_job_log(job_id, max_lines=log_tail) if log_tail > 0 else []
        out["log_tail"] = [
            {"raw": ln, "parsed": parse_live_log_line(job["vendor"], ln)} for ln in raw_lines
        ]
        return out

    @app.delete("/api/v1/jobs/{job_id}")
    async def delete_job(job_id: str) -> dict[str, Any]:
        job = storage.get_job(job_id)
        if not job:
            raise HTTPException(status_code=404, detail=f"Job not found: {job_id}")
        if job["status"] in ("queued", "running"):
            raise HTTPException(status_code=400, detail="Cancel a running job before deleting it.")
        storage.delete_job(job_id)
        return {"deleted": True, "job_id": job_id}

    @app.get("/api/v1/jobs/{job_id}/log")
    async def get_job_log(
        job_id: str,
        tail: int = Query(default=120, ge=1, le=2000),
        turn_no: int | None = Query(default=None),
    ) -> dict[str, Any]:
        job = storage.get_job(job_id)
        if not job:
            raise HTTPException(status_code=404, detail=f"Job not found: {job_id}")
        raw_lines = storage.tail_job_log(job_id, max_lines=tail, turn_no=turn_no)
        return {
            "job_id": job_id,
            "vendor": job["vendor"],
            "status": job["status"],
            "lines": raw_lines,
            "parsed_lines": [parse_live_log_line(job["vendor"], ln) for ln in raw_lines],
        }

    @app.get("/api/v1/jobs/{job_id}/diff")
    async def get_job_diff(
        job_id: str,
        format: str = Query(default="structured", pattern="^(structured|raw)$"),
    ):
        job = storage.get_job(job_id)
        if not job:
            raise HTTPException(status_code=404, detail=f"Job not found: {job_id}")
        if not job.get("branch_name") or not job.get("base_branch"):
            return PlainTextResponse("") if format == "raw" else {"files": [], "total_files": 0, "total_additions": 0, "total_deletions": 0, "truncated": False}
        if format == "raw":
            text, _ = await asyncio.to_thread(
                orch.worktrees.get_diff_text,
                Path(job["repo_path"]),
                job["base_branch"],
                job["branch_name"],
                120000,
            )
            return PlainTextResponse(text)
        return await asyncio.to_thread(
            orch.worktrees.get_structured_diff,
            Path(job["repo_path"]),
            job["base_branch"],
            job["branch_name"],
            240000,
        )

    @app.get("/api/v1/jobs/{job_id}/patch", response_class=PlainTextResponse)
    async def get_job_patch(job_id: str) -> PlainTextResponse:
        job = storage.get_job(job_id)
        if not job:
            raise HTTPException(status_code=404, detail=f"Job not found: {job_id}")
        patch_path = Path(job.get("blocked_patch_path") or "")
        if not patch_path.is_file():
            raise HTTPException(status_code=404, detail="No blocked.patch for this job.")
        return PlainTextResponse(patch_path.read_text(encoding="utf-8", errors="replace"))

    @app.get("/api/v1/jobs/{job_id}/merge-preview")
    async def get_merge_preview(job_id: str) -> dict[str, Any]:
        try:
            return await orch.preview_merge(job_id)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.post("/api/v1/jobs/{job_id}/merge")
    async def merge_job(job_id: str, req: MergeRequest) -> dict[str, Any]:
        try:
            return await orch.merge_job(job_id, req)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.post("/api/v1/jobs/{job_id}/cleanup")
    async def cleanup_job(job_id: str) -> dict[str, Any]:
        try:
            return await orch.cleanup_job_session(job_id)
        except ValueError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    @app.post("/api/v1/jobs/{job_id}/cancel")
    async def cancel_job(job_id: str) -> dict[str, Any]:
        try:
            return await orch.cancel_job(job_id)
        except ValueError as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc

    @app.post("/api/v1/jobs/{job_id}/unblock")
    async def unblock_job(job_id: str, req: UnblockRequest) -> dict[str, Any]:
        try:
            return await orch.unblock_job(job_id, req.action)
        except (ValueError, GitError) as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

    # --- Slots ---

    @app.get("/api/v1/slots")
    async def list_slots(repo_path: str | None = Query(default=None)) -> dict[str, Any]:
        return {"slots": storage.list_slots(repo_path=repo_path)}

    @app.post("/api/v1/slots/clear-quarantine")
    async def clear_quarantine(req: SlotClearQuarantineRequest) -> dict[str, Any]:
        try:
            return orch.clear_slot_quarantine(req.repo_path, req.vendor)
        except ValueError as exc:
            raise HTTPException(status_code=404, detail=str(exc)) from exc

    # --- Real-Time WebSocket Event Stream ---

    @app.websocket("/ws/events")
    async def ws_events(
        websocket: WebSocket,
        since_seq: int | None = Query(default=None),
        job_id: str | None = Query(default=None),
        token: str | None = Query(default=None),
    ) -> None:
        origin = websocket.headers.get("origin", "")
        if origin and not _is_allowed_origin(origin):
            await websocket.close(code=1008)
            return
        if cfg.api_token:
            auth = websocket.headers.get("authorization", "")
            if token != cfg.api_token and auth != f"Bearer {cfg.api_token}":
                await websocket.close(code=1008)
                return

        await websocket.accept()
        sub = event_bus.subscribe(job_id_filter=job_id)
        try:
            head = event_bus.head_seq()
            await websocket.send_json(
                {
                    "type": "hello",
                    "version": __version__,
                    "head_seq": head,
                    "job_id_filter": job_id,
                }
            )
            if since_seq is not None and since_seq < head:
                for ev in event_bus.replay_since(since_seq, job_id_filter=job_id):
                    await websocket.send_json(ev)

            async def _reader() -> None:
                while True:
                    msg = await websocket.receive_text()
                    if msg.strip().lower() == "ping":
                        await websocket.send_json({"type": "pong", "head_seq": event_bus.head_seq()})

            reader_task = asyncio.create_task(_reader())
            try:
                while True:
                    get_task = asyncio.ensure_future(sub.queue.get())
                    done, _ = await asyncio.wait(
                        {get_task, reader_task}, timeout=20.0, return_when=asyncio.FIRST_COMPLETED
                    )
                    if reader_task in done:
                        # Client went away (or sent a close): stop now, not at the next ping.
                        get_task.cancel()
                        break
                    if get_task in done:
                        await websocket.send_json(get_task.result())
                    else:
                        get_task.cancel()
                        await websocket.send_json({"type": "ping", "head_seq": event_bus.head_seq()})
            finally:
                reader_task.cancel()
                await asyncio.gather(reader_task, return_exceptions=True)
        except (WebSocketDisconnect, RuntimeError):
            pass
        finally:
            event_bus.unsubscribe(sub)

    return app


def main() -> None:
    parser = argparse.ArgumentParser(description="Parley local multi-agent backend daemon")
    parser.add_argument("--host", default=None)
    parser.add_argument("--port", type=int, default=None)
    parser.add_argument("--parley-home", default=None)
    parser.add_argument("--allow-shutdown", action="store_true")
    args = parser.parse_args()

    cfg = ServerConfig()
    if args.host:
        cfg.host = args.host
    if args.port:
        cfg.port = args.port
    if args.parley_home:
        cfg.parley_home = Path(args.parley_home)
    if args.allow_shutdown:
        cfg.allow_shutdown = True

    app = create_app(cfg)
    server = uvicorn.Server(
        uvicorn.Config(
            app,
            host=cfg.host,
            port=cfg.port,
            log_level="info",
            timeout_graceful_shutdown=5,
        )
    )
    app.state.uvicorn_server = server
    server.run()


if __name__ == "__main__":
    main()
