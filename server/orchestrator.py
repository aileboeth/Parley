"""Async multi-vendor orchestrator with real-time WebSocket EventBus and per-vendor concurrency=1."""

from __future__ import annotations

import asyncio
import os
import secrets
import threading
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from server.claude_sync import sync_claude_env_block
from server.config import RepoConfig, ServerConfig, repo_slug
from server.events import EventBus
from server.git_ops import (
    GitError,
    WorktreeManager,
    ensure_pre_push_hook,
    get_current_branch,
    inspect_repo_live,
    list_tracked_files,
    run_git,
    validate_git_repo,
)
from server.models import (
    CONSULT_RESULT_SCHEMA,
    DELEGATE_RESULT_SCHEMA,
    REVIEW_RESULT_SCHEMA,
    TERMINAL_STATUSES,
    ConsultRequest,
    DelegateRequest,
    MergeRequest,
    ReviewRequest,
)
from server.runners import AgyRunner, BaseRunner, ClaudeRunner, CodexRunner, TurnRequest
from server.safety import stage_scan_and_commit
from server.storage import Storage, utc_now_iso
from server.usage import UsageMonitor
from server.win_job import run_process_in_job


def _parse_iso(ts: str) -> datetime | None:
    if not ts:
        return None
    try:
        return datetime.fromisoformat(ts)
    except Exception:
        return None


def _build_delegate_prompt(
    *,
    task: str,
    user_verbatim: str,
    allowed_paths: list[str],
    branch_name: str,
    is_resume: bool,
    cold_reset_diff: str = "",
) -> str:
    sections: list[str] = []
    if is_resume and not cold_reset_diff:
        sections.append(f"[Parley Follow-up on branch `{branch_name}`]")
    elif cold_reset_diff:
        sections.append(
            f"[Parley Fresh Session Continuation on branch `{branch_name}`]\n"
            "Your previous session went cold and was reset cleanly. Current branch diff is attached below."
        )
    else:
        sections.append(
            f"[Parley Task on isolated branch `{branch_name}`]\n"
            "Work directly in the current git worktree. Do NOT run `git push`. "
            "Leave edits in the working tree (Parley will safety-scan, commit, and run repo tests)."
        )

    if user_verbatim.strip():
        sections.append(f"=== Original User Request (verbatim) ===\n{user_verbatim.strip()}")

    sections.append(f"=== Task Instructions ===\n{task.strip()}")

    if allowed_paths:
        sections.append(
            "=== Expected Scope (soft boundary; touching files outside emits a warning) ===\n"
            + "\n".join(f"- {p}" for p in allowed_paths)
        )

    if cold_reset_diff:
        sections.append(f"=== Current Branch Diff ===\n```diff\n{cold_reset_diff}\n```")

    sections.append(
        "When finished (or if blocked needing clarification), return a concise summary with "
        "`status` (`done`/`blocked`/`needs_input`), `summary`, `changed_files`, `questions`, and `notes`."
    )
    return "\n\n".join(sections)


def _build_consult_prompt(*, question: str, user_verbatim: str, files: list[str]) -> str:
    sections = [
        "[Parley Parallel Read-Only Consultation]\n"
        "You are giving an independent architectural / engineering opinion BEFORE implementation.\n"
        "RULES: STRICTLY READ-ONLY. Do NOT modify, create, or delete any repository files. "
        "Inspect the relevant code directly and give an honest, direct assessment."
    ]
    if user_verbatim.strip() and user_verbatim.strip() != question.strip():
        sections.append(f"=== Original User Words (verbatim) ===\n{user_verbatim.strip()}")
    sections.append(f"=== Question ===\n{question.strip()}")
    if files:
        sections.append("=== Focus Files ===\n" + "\n".join(f"- {f}" for f in files))
    sections.append(
        "Respond concisely with `stance`, `proposal`, `risks` (concrete technical risks), and `files_checked`."
    )
    return "\n\n".join(sections)


def _build_review_prompt(
    *,
    target_job: dict[str, Any],
    diff_stat: str,
    diff_text: str,
    instructions: str,
) -> str:
    sections = [
        f"[Parley Cross-Vendor Code Review for job `{target_job['job_id']}` "
        f"(author: `{target_job['vendor']}`, branch: `{target_job['branch_name']}`)]\n"
        "RULES: STRICTLY READ-ONLY. Inspect the diff, test output, and surrounding codebase to catch "
        "real bugs, edge cases, contract mismatches, or security regressions."
    ]
    if target_job.get("user_verbatim"):
        sections.append(f"=== Original User Request ===\n{target_job['user_verbatim']}")
    sections.append(f"=== Author Task ===\n{target_job['prompt']}")
    if instructions.strip():
        sections.append(f"=== Specific Review Focus ===\n{instructions.strip()}")
    sections.append(
        f"=== Diff Stat (`{target_job['base_branch']}...{target_job['branch_name']}`) ===\n"
        f"{diff_stat or '(empty)'}"
    )
    if target_job.get("test_exit_code") is not None:
        sections.append(
            f"=== Automated Test Result (exit_code={target_job['test_exit_code']}) ===\n"
            f"{(target_job.get('test_output') or '')[-4000:]}"
        )
    sections.append(f"=== Diff ===\n```diff\n{diff_text or '(no diff)'}\n```")
    sections.append(
        "Return `verdict` (`approve` or `request_changes`), `summary`, and `findings` "
        "(each with `severity`: `blocker`/`warning`/`nit`, `file`, `line`, `issue`, `suggestion`)."
    )
    return "\n\n".join(sections)


class Orchestrator:
    """Core job coordinator for Parley."""

    def __init__(
        self,
        config: ServerConfig,
        storage: Storage,
        event_bus: EventBus,
        runners: dict[str, BaseRunner] | None = None,
    ) -> None:
        self.config = config
        self.storage = storage
        self.event_bus = event_bus
        self.config.ensure_dirs()
        self.config.load_global_overrides()
        ensure_pre_push_hook(self.config.hooks_dir)

        self.worktrees = WorktreeManager(config, storage)
        self.usage = UsageMonitor(storage)
        self.runners: dict[str, BaseRunner] = runners or {
            "claude": ClaudeRunner(config),
            "codex": CodexRunner(config),
            "agy": AgyRunner(config),
        }

        self._vendor_locks: dict[str, asyncio.Lock] = {
            v: asyncio.Lock() for v in ("claude", "codex", "agy")
        }
        self._cancel_events: dict[str, threading.Event] = {}
        self._bg_tasks: set[asyncio.Task[Any]] = set()
        self._state_event: asyncio.Event | None = None

    def startup(self, loop: asyncio.AbstractEventLoop | None = None) -> None:
        if loop is not None:
            self.event_bus.attach_loop(loop)
        self.storage.mark_interrupted_jobs_on_startup()
        sync_claude_env_block(self.config.claude_home)

    async def shutdown(self) -> None:
        for ev in list(self._cancel_events.values()):
            ev.set()
        for task in list(self._bg_tasks):
            task.cancel()
        if self._bg_tasks:
            await asyncio.gather(*self._bg_tasks, return_exceptions=True)

    def _get_state_event(self) -> asyncio.Event:
        if self._state_event is None:
            self._state_event = asyncio.Event()
        return self._state_event

    def _notify_state_change(self) -> None:
        ev = self._state_event
        if ev is not None:
            ev.set()
            self._state_event = asyncio.Event()

    def _cancelled_before_start(
        self, job_id: str, job: dict[str, Any] | None, cancel_ev: threading.Event
    ) -> bool:
        """True when a queued job was cancelled (or deleted) before it got its vendor slot.

        Checks the stored status too: a cancel that lands before the background task has
        registered its cancel event only updates the DB row.
        """
        if job is not None and job["status"] != "cancelled" and not cancel_ev.is_set():
            return False
        if job is not None and job["status"] != "cancelled":
            self.storage.update_job(job_id, status="cancelled")
            self.event_bus.emit(
                "job.status_changed", {"job_id": job_id, "new_status": "cancelled"}, job_id=job_id
            )
        return True

    def _spawn_bg(self, coro: Any) -> None:
        task = asyncio.create_task(coro)
        self._bg_tasks.add(task)
        task.add_done_callback(self._bg_tasks.discard)

    def _resolve_model_effort(
        self,
        vendor: str,
        repo_cfg: RepoConfig,
        req_model: str | None = None,
        req_effort: str | None = None,
    ) -> tuple[str, str]:
        g_opts = self.config.default_vendor_models.get(vendor, {})
        r_opts = repo_cfg.vendor_models.get(vendor, {})
        model = (req_model or r_opts.get("model") or g_opts.get("model") or "").strip()
        effort = (req_effort or r_opts.get("effort") or g_opts.get("effort") or "").strip()
        return model, effort

    def _auto_register_repo(self, repo_path: Path) -> dict[str, Any]:
        resolved = validate_git_repo(repo_path)
        rid = repo_slug(resolved)
        return self.storage.upsert_repo(rid, resolved.name, str(resolved))

    # --- Repo Management ---

    def register_repo(self, path_str: str, name: str = "") -> dict[str, Any]:
        resolved = validate_git_repo(Path(path_str))
        rid = repo_slug(resolved)
        row = self.storage.upsert_repo(rid, name.strip() or resolved.name, str(resolved))
        live = inspect_repo_live(resolved, self.storage)
        out = {**row, "live": live, "config": RepoConfig.load(resolved).to_dict()}
        self.event_bus.emit("repo.updated", {"action": "registered", "repo_id": row["repo_id"], "path": str(resolved)})
        return out

    def list_repos_enriched(self) -> list[dict[str, Any]]:
        out: list[dict[str, Any]] = []
        for row in self.storage.list_repos():
            p = Path(row["path"])
            try:
                live = inspect_repo_live(p, self.storage)
                cfg = RepoConfig.load(p).to_dict()
                out.append({**row, "exists": True, "live": live, "config": cfg})
            except Exception as exc:
                out.append({**row, "exists": p.is_dir(), "live": None, "config": None, "error": str(exc)})
        return out

    def get_repo_detail(self, repo_id: str) -> dict[str, Any]:
        row = self.storage.get_repo(repo_id)
        if not row:
            raise ValueError(f"Repository not found: {repo_id}")
        p = Path(row["path"])
        live = inspect_repo_live(p, self.storage)
        cfg = RepoConfig.load(p).to_dict()
        return {**row, "exists": True, "live": live, "config": cfg}

    def update_repo_config(self, repo_id: str, data: dict[str, Any]) -> dict[str, Any]:
        row = self.storage.get_repo(repo_id)
        if not row:
            raise ValueError(f"Repository not found: {repo_id}")
        p = validate_git_repo(Path(row["path"]))
        rcfg = RepoConfig.from_dict(data)
        saved_path = rcfg.save(p)
        self.event_bus.emit("repo.updated", {"action": "config_updated", "repo_id": repo_id, "path": str(p)})
        return {"repo_id": repo_id, "config_path": str(saved_path), "config": rcfg.to_dict()}

    def list_repo_files(self, repo_id: str, query: str = "", limit: int = 300) -> dict[str, Any]:
        row = self.storage.get_repo(repo_id)
        if not row:
            raise ValueError(f"Repository not found: {repo_id}")
        p = validate_git_repo(Path(row["path"]))
        files = list_tracked_files(p, query=query, limit=limit)
        return {"repo_id": repo_id, "path": str(p), "files": files, "count": len(files)}

    def delete_repo(self, repo_id: str) -> bool:
        ok = self.storage.delete_repo(repo_id)
        if ok:
            self.event_bus.emit("repo.updated", {"action": "removed", "repo_id": repo_id})
        return ok

    # --- Diagnostics & Usage ---

    def doctor(self) -> dict[str, Any]:
        claude_sync_res = sync_claude_env_block(self.config.claude_home)
        vendors = {name: runner.detect() for name, runner in self.runners.items()}
        return {
            "parley_home": str(self.config.parley_home),
            "hooks_pre_push": str(self.config.hooks_dir / "pre-push"),
            "claude_env_sync": claude_sync_res,
            "proxy_env": {
                "HTTP_PROXY": os.environ.get("HTTP_PROXY", ""),
                "HTTPS_PROXY": os.environ.get("HTTPS_PROXY", ""),
                "NO_PROXY": os.environ.get("NO_PROXY", ""),
            },
            "vendors": vendors,
            "slots": self.storage.list_slots(),
            "routing_table": self.config.routing_table,
        }

    # --- Job Submissions ---

    async def submit_delegate(self, req: DelegateRequest) -> dict[str, Any]:
        repo_path = validate_git_repo(Path(req.repo_path))
        self._auto_register_repo(repo_path)
        repo_cfg = RepoConfig.load(repo_path)

        is_resume = bool(req.job_id)
        if is_resume:
            assert req.job_id is not None
            job = self.storage.get_job(req.job_id)
            if not job:
                raise ValueError(f"Job not found: {req.job_id}")
            if job["kind"] != "delegate":
                raise ValueError(f"Only delegate jobs can be resumed (got kind={job['kind']}).")
            if job["vendor"] != req.vendor:
                raise ValueError(
                    f"Job {req.job_id} belongs to vendor `{job['vendor']}`, not `{req.vendor}`."
                )
            if job["status"] in ("queued", "running"):
                raise ValueError(f"Job {req.job_id} is currently {job['status']}.")
            if job["status"] == "merged":
                raise ValueError(f"Job {req.job_id} is already merged.")
            job_id = job["job_id"]
            old_status = job["status"]
            self.storage.update_job(job_id, status="queued", error="", blocked_reason="")
            job = self.storage.get_job(job_id)
            assert job is not None
            self.event_bus.emit(
                "job.status_changed",
                {"job_id": job_id, "old_status": old_status, "new_status": "queued", "vendor": req.vendor},
                job_id=job_id,
            )
        else:
            job_id = f"j_{secrets.token_hex(4)}"
            base_branch = req.base_branch or get_current_branch(repo_path)
            branch_name = f"parley/{job_id}"
            job = self.storage.create_job(
                {
                    "job_id": job_id,
                    "kind": "delegate",
                    "vendor": req.vendor,
                    "repo_path": str(repo_path),
                    "base_branch": base_branch,
                    "branch_name": branch_name,
                    "status": "queued",
                    "prompt": req.task,
                    "user_verbatim": req.user_verbatim,
                    "allowed_paths": req.allowed_paths,
                }
            )
            self.event_bus.emit("job.created", {"job": job}, job_id=job_id)

        self._spawn_bg(
            self._run_delegate_task(
                job_id=job_id,
                repo_path=repo_path,
                repo_cfg=repo_cfg,
                turn_task=req.task,
                user_verbatim=req.user_verbatim or job.get("user_verbatim", ""),
                is_resume=is_resume,
                req_model=req.model,
                req_effort=req.effort,
                timeout_sec=req.timeout_sec,
            )
        )
        self._notify_state_change()
        return job

    async def submit_consult(self, req: ConsultRequest) -> dict[str, Any]:
        repo_path = validate_git_repo(Path(req.repo_path))
        self._auto_register_repo(repo_path)
        repo_cfg = RepoConfig.load(repo_path)
        group_id = f"c_{secrets.token_hex(4)}"

        seen: list[str] = []
        for v in req.vendors:
            if v not in seen:
                seen.append(v)

        created_jobs: list[dict[str, Any]] = []
        for vendor in seen:
            job_id = f"j_{secrets.token_hex(4)}"
            job = self.storage.create_job(
                {
                    "job_id": job_id,
                    "group_id": group_id,
                    "kind": "consult",
                    "vendor": vendor,
                    "repo_path": str(repo_path),
                    "base_branch": get_current_branch(repo_path),
                    "status": "queued",
                    "prompt": req.question,
                    "user_verbatim": req.user_verbatim or req.question,
                    "files": req.files,
                }
            )
            created_jobs.append(job)
            self.event_bus.emit("job.created", {"job": job}, job_id=job_id)
            self._spawn_bg(
                self._run_consult_task(
                    job_id=job_id,
                    vendor=vendor,
                    repo_path=repo_path,
                    repo_cfg=repo_cfg,
                    question=req.question,
                    user_verbatim=req.user_verbatim or req.question,
                    files=req.files,
                    req_model=req.model_overrides.get(vendor),
                    timeout_sec=req.timeout_sec,
                )
            )
        self._notify_state_change()
        return {"group_id": group_id, "job_ids": [j["job_id"] for j in created_jobs], "jobs": created_jobs}

    async def submit_review(self, req: ReviewRequest) -> dict[str, Any]:
        target = self.storage.get_job(req.target_job_id)
        if not target:
            raise ValueError(f"Target job not found: {req.target_job_id}")
        if target["kind"] != "delegate":
            raise ValueError(f"Target job {req.target_job_id} is not a delegate coding job.")
        if not target.get("branch_name"):
            raise ValueError(f"Target job {req.target_job_id} has no branch.")

        repo_path = validate_git_repo(Path(target["repo_path"]))
        repo_cfg = RepoConfig.load(repo_path)
        job_id = f"r_{secrets.token_hex(4)}"

        job = self.storage.create_job(
            {
                "job_id": job_id,
                "kind": "review",
                "vendor": req.reviewer,
                "repo_path": str(repo_path),
                "base_branch": target["base_branch"],
                "branch_name": target["branch_name"],
                "target_job_id": target["job_id"],
                "status": "queued",
                "prompt": req.instructions or f"Review job {target['job_id']} ({target['branch_name']})",
                "user_verbatim": target.get("user_verbatim", ""),
            }
        )
        self.event_bus.emit("job.created", {"job": job}, job_id=job_id)
        self._spawn_bg(
            self._run_review_task(
                job_id=job_id,
                reviewer=req.reviewer,
                target_job=target,
                repo_path=repo_path,
                repo_cfg=repo_cfg,
                instructions=req.instructions,
                req_model=req.model,
                timeout_sec=req.timeout_sec,
            )
        )
        self._notify_state_change()
        return job

    # --- Background Execution Workers ---

    async def _run_delegate_task(
        self,
        *,
        job_id: str,
        repo_path: Path,
        repo_cfg: RepoConfig,
        turn_task: str,
        user_verbatim: str,
        is_resume: bool,
        req_model: str | None,
        req_effort: str | None,
        timeout_sec: int | None,
    ) -> None:
        job = self.storage.get_job(job_id)
        if not job:
            return
        vendor = job["vendor"]
        cancel_ev = threading.Event()
        self._cancel_events[job_id] = cancel_ev

        try:
            async with self._vendor_locks[vendor]:
                job = self.storage.get_job(job_id)
                if self._cancelled_before_start(job_id, job, cancel_ev):
                    return
                assert job is not None

                turn_no = int(job["turn_count"]) + 1
                log_path = self.storage.job_dir(job_id) / f"turn_{turn_no}.jsonl"
                self.storage.update_job(job_id, status="running", turn_count=turn_no)
                self.event_bus.emit(
                    "job.turn_started",
                    {"job_id": job_id, "turn_no": turn_no, "vendor": vendor, "branch_name": job["branch_name"]},
                    job_id=job_id,
                )
                self._notify_state_change()

                prep = await asyncio.to_thread(
                    self.worktrees.prepare_branch_for_turn,
                    repo_path=repo_path,
                    vendor=vendor,
                    branch_name=job["branch_name"],
                    base_branch=job["base_branch"],
                    is_new_job=(turn_no == 1),
                    repo_cfg=repo_cfg,
                )
                self.storage.update_job(job_id, worktree_path=str(prep.worktree_path))

                session_id = job.get("native_session_id", "") if is_resume else ""
                cold_reset_diff = ""
                if is_resume and vendor == "codex" and session_id:
                    last_dt = _parse_iso(job.get("last_active_at", ""))
                    if last_dt is not None:
                        idle_min = (datetime.now(timezone.utc) - last_dt).total_seconds() / 60.0
                        if (
                            idle_min >= repo_cfg.codex_cold_reset_minutes
                            and int(job.get("total_input_tokens", 0)) >= repo_cfg.codex_cold_reset_tokens
                        ):
                            session_id = ""
                            cold_reset_diff, _ = await asyncio.to_thread(
                                self.worktrees.get_diff_text,
                                prep.worktree_path,
                                job["base_branch"],
                                "HEAD",
                                20000,
                            )

                full_prompt = _build_delegate_prompt(
                    task=turn_task,
                    user_verbatim=user_verbatim,
                    allowed_paths=list(job.get("allowed_paths", [])),
                    branch_name=job["branch_name"],
                    is_resume=is_resume,
                    cold_reset_diff=cold_reset_diff,
                )
                turn_id = self.storage.create_turn(job_id, turn_no, full_prompt, str(log_path))

                model, effort = self._resolve_model_effort(vendor, repo_cfg, req_model, req_effort)

                def _on_line(line_no: int, raw_line: str) -> None:
                    self.event_bus.emit_live_log(
                        job_id=job_id, turn_no=turn_no, vendor=vendor, line_no=line_no, raw_line=raw_line
                    )

                t_req = TurnRequest(
                    job_id=job_id,
                    turn_no=turn_no,
                    kind="delegate",
                    vendor=vendor,
                    cwd=prep.worktree_path,
                    prompt=full_prompt,
                    log_path=log_path,
                    port=prep.port,
                    timeout_sec=float(timeout_sec or repo_cfg.turn_timeout_sec),
                    session_id=session_id,
                    ephemeral=False,
                    readonly=False,
                    schema=DELEGATE_RESULT_SCHEMA,
                    model=model,
                    effort=effort,
                    cancel_event=cancel_ev,
                    on_stdout_line=_on_line,
                )

                t_res = await asyncio.to_thread(self.runners[vendor].run_turn, t_req)

                verdict = await asyncio.to_thread(
                    stage_scan_and_commit,
                    worktree_path=prep.worktree_path,
                    job_id=job_id,
                    turn_no=turn_no,
                    vendor=vendor,
                    is_wip=t_res.timed_out,
                    repo_cfg=repo_cfg,
                    allowed_paths=list(job.get("allowed_paths", [])),
                    job_dir=self.storage.job_dir(job_id),
                )

                if verdict.warnings:
                    self.event_bus.emit(
                        "job.safety_warning",
                        {"job_id": job_id, "warnings": verdict.warnings},
                        job_id=job_id,
                    )

                if not verdict.passed:
                    self.event_bus.emit(
                        "job.safety_blocked",
                        {
                            "job_id": job_id,
                            "hard_blocks": verdict.hard_blocks,
                            "blocked_patch_path": verdict.blocked_patch_path,
                        },
                        job_id=job_id,
                    )
                    if not verdict.worktree_reset_ok:
                        self.storage.upsert_slot(
                            repo_path=str(repo_path),
                            vendor=vendor,
                            worktree_path=str(prep.worktree_path),
                            port=prep.port,
                            quarantined=True,
                            quarantine_job_id=job_id,
                            quarantine_reason="; ".join(verdict.hard_blocks),
                        )
                        self.event_bus.emit(
                            "slot.updated",
                            {"repo_path": str(repo_path), "vendor": vendor, "quarantined": True},
                        )

                test_exit_code: int | None = None
                test_output = ""
                if verdict.passed and repo_cfg.test_cmd and not cancel_ev.is_set():
                    self.event_bus.emit("job.test_started", {"job_id": job_id, "cmd": repo_cfg.test_cmd}, job_id=job_id)
                    t_env = os.environ.copy()
                    t_env["NO_PROXY"] = "127.0.0.1,localhost,::1"
                    t_env["PYTHONUTF8"] = "1"
                    t_env["PORT"] = str(prep.port)
                    test_res = await asyncio.to_thread(
                        run_process_in_job,
                        repo_cfg.test_cmd,
                        cwd=prep.worktree_path,
                        env=t_env,
                        timeout_sec=300.0,
                        shell=True,
                        cancel_event=cancel_ev,
                    )
                    test_exit_code = test_res.exit_code
                    combined_test = "\n".join(test_res.stdout_lines)
                    if test_res.stderr_text.strip():
                        combined_test = (combined_test + "\n" + test_res.stderr_text).strip()
                    test_output = combined_test[-12000:]
                    self.event_bus.emit(
                        "job.test_finished",
                        {"job_id": job_id, "exit_code": test_exit_code, "output_tail": test_output[-1500:]},
                        job_id=job_id,
                    )

                diff_stat = await asyncio.to_thread(
                    self.worktrees.get_diff_stat,
                    prep.worktree_path,
                    job["base_branch"],
                    "HEAD",
                )

                warnings = list(verdict.warnings)
                if not t_res.structured and t_res.raw_text:
                    warnings.append("Structured JSON output unavailable; degraded gracefully to plain text + git diff.")

                summary = ""
                if t_res.structured and isinstance(t_res.structured.get("summary"), str):
                    summary = t_res.structured["summary"]
                elif t_res.raw_text:
                    summary = t_res.raw_text[:800]

                blocked_reason = ""
                if cancel_ev.is_set():
                    final_status = "cancelled"
                elif not verdict.passed:
                    final_status = "blocked"
                    blocked_reason = "Safety hard block: " + "; ".join(verdict.hard_blocks)
                elif not t_res.ok:
                    final_status = "failed"
                elif t_res.structured and t_res.structured.get("status") in ("blocked", "needs_input"):
                    final_status = "blocked"
                    qs = t_res.structured.get("questions") or []
                    blocked_reason = (
                        "; ".join(str(q) for q in qs)
                        if qs
                        else (summary or f"Agent reported status={t_res.structured.get('status')}")
                    )
                else:
                    final_status = "awaiting_review"

                self.storage.finish_turn(
                    turn_id,
                    status=final_status,
                    exit_code=t_res.exit_code,
                    commit_sha=verdict.commit_sha,
                    is_wip=int(t_res.timed_out),
                    duration_sec=t_res.duration_sec,
                    input_tokens=t_res.input_tokens,
                    cache_read_tokens=t_res.cache_read_tokens,
                    output_tokens=t_res.output_tokens,
                    raw_text=t_res.raw_text,
                    structured=t_res.structured,
                    error=t_res.error or blocked_reason,
                )

                updated = self.storage.update_job(
                    job_id,
                    status=final_status,
                    native_session_id=t_res.session_id or session_id,
                    summary=summary,
                    raw_text=t_res.raw_text,
                    structured=t_res.structured,
                    diff_stat=diff_stat,
                    test_output=test_output,
                    test_exit_code=test_exit_code,
                    warnings=warnings,
                    blocked_reason=blocked_reason,
                    blocked_patch_path=verdict.blocked_patch_path,
                    error=t_res.error,
                    last_active_at=utc_now_iso(),
                    total_input_tokens=int(job.get("total_input_tokens", 0)) + t_res.input_tokens,
                    total_cache_read_tokens=int(job.get("total_cache_read_tokens", 0)) + t_res.cache_read_tokens,
                    total_output_tokens=int(job.get("total_output_tokens", 0)) + t_res.output_tokens,
                )
                self.event_bus.emit(
                    "job.status_changed",
                    {
                        "job_id": job_id,
                        "old_status": "running",
                        "new_status": final_status,
                        "vendor": vendor,
                        "summary": summary[:280],
                        "test_exit_code": test_exit_code,
                        "job": updated,
                    },
                    job_id=job_id,
                )
        except Exception as exc:
            self.storage.update_job(job_id, status="failed", error=str(exc))
            self.event_bus.emit(
                "job.status_changed",
                {"job_id": job_id, "new_status": "failed", "vendor": vendor, "error": str(exc)},
                job_id=job_id,
            )
        finally:
            self._cancel_events.pop(job_id, None)
            self._notify_state_change()

    async def _run_consult_task(
        self,
        *,
        job_id: str,
        vendor: str,
        repo_path: Path,
        repo_cfg: RepoConfig,
        question: str,
        user_verbatim: str,
        files: list[str],
        req_model: str | None,
        timeout_sec: int | None,
    ) -> None:
        cancel_ev = threading.Event()
        self._cancel_events[job_id] = cancel_ev
        try:
            async with self._vendor_locks[vendor]:
                if self._cancelled_before_start(job_id, self.storage.get_job(job_id), cancel_ev):
                    return
                log_path = self.storage.job_dir(job_id) / "turn_1.jsonl"
                self.storage.update_job(job_id, status="running", turn_count=1)
                self.event_bus.emit("job.turn_started", {"job_id": job_id, "turn_no": 1, "vendor": vendor}, job_id=job_id)
                self._notify_state_change()

                prompt = _build_consult_prompt(question=question, user_verbatim=user_verbatim, files=files)
                turn_id = self.storage.create_turn(job_id, 1, prompt, str(log_path))
                model, effort = self._resolve_model_effort(vendor, repo_cfg, req_model, None)

                def _on_line(line_no: int, raw_line: str) -> None:
                    self.event_bus.emit_live_log(
                        job_id=job_id, turn_no=1, vendor=vendor, line_no=line_no, raw_line=raw_line
                    )

                t_req = TurnRequest(
                    job_id=job_id,
                    turn_no=1,
                    kind="consult",
                    vendor=vendor,
                    cwd=repo_path,
                    prompt=prompt,
                    log_path=log_path,
                    port=self.config.port_for_vendor(vendor),
                    timeout_sec=float(timeout_sec or repo_cfg.readonly_timeout_sec),
                    ephemeral=True,
                    readonly=True,
                    schema=CONSULT_RESULT_SCHEMA,
                    model=model,
                    effort=effort,
                    cancel_event=cancel_ev,
                    on_stdout_line=_on_line,
                )
                t_res = await asyncio.to_thread(self.runners[vendor].run_turn, t_req)

                status = "cancelled" if cancel_ev.is_set() else ("completed" if t_res.ok else "failed")
                summary = ""
                if t_res.structured and isinstance(t_res.structured.get("stance"), str):
                    summary = t_res.structured["stance"]
                elif t_res.raw_text:
                    summary = t_res.raw_text[:800]

                self.storage.finish_turn(
                    turn_id,
                    status=status,
                    exit_code=t_res.exit_code,
                    duration_sec=t_res.duration_sec,
                    input_tokens=t_res.input_tokens,
                    cache_read_tokens=t_res.cache_read_tokens,
                    output_tokens=t_res.output_tokens,
                    raw_text=t_res.raw_text,
                    structured=t_res.structured,
                    error=t_res.error,
                )
                updated = self.storage.update_job(
                    job_id,
                    status=status,
                    summary=summary,
                    raw_text=t_res.raw_text,
                    structured=t_res.structured,
                    error=t_res.error,
                    last_active_at=utc_now_iso(),
                    total_input_tokens=t_res.input_tokens,
                    total_cache_read_tokens=t_res.cache_read_tokens,
                    total_output_tokens=t_res.output_tokens,
                    session_cleaned=1,
                )
                self.event_bus.emit(
                    "job.status_changed",
                    {"job_id": job_id, "old_status": "running", "new_status": status, "vendor": vendor, "job": updated},
                    job_id=job_id,
                )
        except Exception as exc:
            self.storage.update_job(job_id, status="failed", error=str(exc))
            self.event_bus.emit(
                "job.status_changed",
                {"job_id": job_id, "new_status": "failed", "vendor": vendor, "error": str(exc)},
                job_id=job_id,
            )
        finally:
            self._cancel_events.pop(job_id, None)
            self._notify_state_change()

    async def _run_review_task(
        self,
        *,
        job_id: str,
        reviewer: str,
        target_job: dict[str, Any],
        repo_path: Path,
        repo_cfg: RepoConfig,
        instructions: str,
        req_model: str | None,
        timeout_sec: int | None,
    ) -> None:
        cancel_ev = threading.Event()
        self._cancel_events[job_id] = cancel_ev
        try:
            async with self._vendor_locks[reviewer]:
                if self._cancelled_before_start(job_id, self.storage.get_job(job_id), cancel_ev):
                    return
                log_path = self.storage.job_dir(job_id) / "turn_1.jsonl"
                self.storage.update_job(job_id, status="running", turn_count=1)
                self.event_bus.emit("job.turn_started", {"job_id": job_id, "turn_no": 1, "vendor": reviewer}, job_id=job_id)
                self._notify_state_change()

                diff_stat = await asyncio.to_thread(
                    self.worktrees.get_diff_stat,
                    repo_path,
                    target_job["base_branch"],
                    target_job["branch_name"],
                )
                diff_text, _ = await asyncio.to_thread(
                    self.worktrees.get_diff_text,
                    repo_path,
                    target_job["base_branch"],
                    target_job["branch_name"],
                    36000,
                )
                prompt = _build_review_prompt(
                    target_job=target_job,
                    diff_stat=diff_stat,
                    diff_text=diff_text,
                    instructions=instructions,
                )
                turn_id = self.storage.create_turn(job_id, 1, prompt, str(log_path))
                model, effort = self._resolve_model_effort(reviewer, repo_cfg, req_model, None)

                extra_cmds = list(repo_cfg.review_extra_allowed_cmds)
                if repo_cfg.test_cmd:
                    first_tok = repo_cfg.test_cmd.split()[0]
                    if first_tok and first_tok not in extra_cmds:
                        extra_cmds.append(first_tok)

                def _on_line(line_no: int, raw_line: str) -> None:
                    self.event_bus.emit_live_log(
                        job_id=job_id, turn_no=1, vendor=reviewer, line_no=line_no, raw_line=raw_line
                    )

                t_req = TurnRequest(
                    job_id=job_id,
                    turn_no=1,
                    kind="review",
                    vendor=reviewer,
                    cwd=repo_path,
                    prompt=prompt,
                    log_path=log_path,
                    port=self.config.port_for_vendor(reviewer),
                    timeout_sec=float(timeout_sec or repo_cfg.readonly_timeout_sec),
                    ephemeral=True,
                    readonly=True,
                    schema=REVIEW_RESULT_SCHEMA,
                    model=model,
                    effort=effort,
                    extra_allowed_cmds=extra_cmds,
                    cancel_event=cancel_ev,
                    on_stdout_line=_on_line,
                )
                t_res = await asyncio.to_thread(self.runners[reviewer].run_turn, t_req)

                status = "cancelled" if cancel_ev.is_set() else ("completed" if t_res.ok else "failed")
                summary = ""
                if t_res.structured and isinstance(t_res.structured.get("summary"), str):
                    verdict_label = t_res.structured.get("verdict", "")
                    summary = f"[{verdict_label}] {t_res.structured['summary']}".strip()
                elif t_res.raw_text:
                    summary = t_res.raw_text[:800]

                self.storage.finish_turn(
                    turn_id,
                    status=status,
                    exit_code=t_res.exit_code,
                    duration_sec=t_res.duration_sec,
                    input_tokens=t_res.input_tokens,
                    cache_read_tokens=t_res.cache_read_tokens,
                    output_tokens=t_res.output_tokens,
                    raw_text=t_res.raw_text,
                    structured=t_res.structured,
                    error=t_res.error,
                )
                updated = self.storage.update_job(
                    job_id,
                    status=status,
                    summary=summary,
                    raw_text=t_res.raw_text,
                    structured=t_res.structured,
                    diff_stat=diff_stat,
                    error=t_res.error,
                    last_active_at=utc_now_iso(),
                    total_input_tokens=t_res.input_tokens,
                    total_cache_read_tokens=t_res.cache_read_tokens,
                    total_output_tokens=t_res.output_tokens,
                    session_cleaned=1,
                )
                self.event_bus.emit(
                    "job.status_changed",
                    {"job_id": job_id, "old_status": "running", "new_status": status, "vendor": reviewer, "job": updated},
                    job_id=job_id,
                )
        except Exception as exc:
            self.storage.update_job(job_id, status="failed", error=str(exc))
            self.event_bus.emit(
                "job.status_changed",
                {"job_id": job_id, "new_status": "failed", "vendor": reviewer, "error": str(exc)},
                job_id=job_id,
            )
        finally:
            self._cancel_events.pop(job_id, None)
            self._notify_state_change()

    # --- Wait, Merge Preview, Merge, Cancel, Unblock, Cleanup ---

    async def wait_for_jobs(
        self,
        job_ids: list[str],
        *,
        mode: str = "all",
        timeout_sec: float = 25.0,
    ) -> dict[str, Any]:
        deadline = asyncio.get_running_loop().time() + max(0.5, min(float(timeout_sec or 25.0), 60.0))
        while True:
            jobs = self.storage.list_jobs(job_ids=job_ids)
            by_id = {j["job_id"]: j for j in jobs}
            missing = [jid for jid in job_ids if jid not in by_id]
            if missing:
                raise ValueError(f"Unknown job_id(s): {', '.join(missing)}")

            ordered = [by_id[jid] for jid in job_ids]
            settled = [j for j in ordered if j["status"] in TERMINAL_STATUSES]
            done = (len(settled) == len(ordered)) if mode == "all" else (len(settled) > 0)
            if done:
                return {"done": True, "mode": mode, "jobs": ordered}

            remaining = deadline - asyncio.get_running_loop().time()
            if remaining <= 0:
                return {"done": False, "mode": mode, "jobs": ordered}

            ev = self._get_state_event()
            try:
                await asyncio.wait_for(ev.wait(), timeout=remaining)
            except asyncio.TimeoutError:
                pass

    async def preview_merge(self, job_id: str) -> dict[str, Any]:
        job = self.storage.get_job(job_id)
        if not job:
            raise ValueError(f"Job not found: {job_id}")
        if job["kind"] != "delegate" or not job.get("branch_name"):
            raise ValueError(f"Job {job_id} is not a mergeable delegate job.")
        return await asyncio.to_thread(
            self.worktrees.preview_merge,
            repo_path=Path(job["repo_path"]),
            branch_name=job["branch_name"],
        )

    async def merge_job(self, job_id: str, req: MergeRequest) -> dict[str, Any]:
        job = self.storage.get_job(job_id)
        if not job:
            raise ValueError(f"Job not found: {job_id}")
        if job["kind"] != "delegate" or not job.get("branch_name"):
            raise ValueError(f"Job {job_id} is not a mergeable coding job.")
        if job["status"] in ("queued", "running"):
            raise ValueError(f"Job {job_id} is still {job['status']}.")
        if job["status"] == "blocked":
            raise ValueError(f"Job {job_id} is blocked ({job.get('blocked_reason')}); resolve before merging.")

        res = await asyncio.to_thread(
            self.worktrees.merge_branch_into_main,
            repo_path=Path(job["repo_path"]),
            branch_name=job["branch_name"],
            no_ff=req.no_ff,
            delete_branch=req.delete_branch,
        )
        updated = self.storage.update_job(job_id, status="merged")
        self.event_bus.emit("job.merged", {"job_id": job_id, **res, "job": updated}, job_id=job_id)
        if req.cleanup_session:
            res["cleanup"] = await self.cleanup_job_session(job_id)
        self._notify_state_change()
        return res

    async def cleanup_job_session(self, job_id: str) -> dict[str, Any]:
        job = self.storage.get_job(job_id)
        if not job:
            raise ValueError(f"Job not found: {job_id}")
        if job["status"] in ("queued", "running"):
            raise ValueError(f"Cannot clean up session while job {job_id} is {job['status']}.")

        vendor = job["vendor"]
        sid = job.get("native_session_id", "")
        wt = Path(job["worktree_path"]) if job.get("worktree_path") else None
        res = await asyncio.to_thread(self.runners[vendor].cleanup_session, sid, wt)
        if res.get("cleaned"):
            self.storage.update_job(job_id, session_cleaned=1)
            self.event_bus.emit("job.cleaned", {"job_id": job_id, "vendor": vendor}, job_id=job_id)
        return res

    async def cancel_job(self, job_id: str) -> dict[str, Any]:
        job = self.storage.get_job(job_id)
        if not job:
            raise ValueError(f"Job not found: {job_id}")
        ev = self._cancel_events.get(job_id)
        if ev is not None:
            ev.set()
        if job["status"] == "queued":
            self.storage.update_job(job_id, status="cancelled")
            self.event_bus.emit("job.status_changed", {"job_id": job_id, "new_status": "cancelled"}, job_id=job_id)
            self._notify_state_change()
        return {"job_id": job_id, "cancel_requested": True}

    async def unblock_job(self, job_id: str, action: str) -> dict[str, Any]:
        job = self.storage.get_job(job_id)
        if not job:
            raise ValueError(f"Job not found: {job_id}")
        if job["status"] != "blocked":
            raise ValueError(f"Job {job_id} is not blocked (status={job['status']}).")

        wt_str = job.get("worktree_path", "")
        repo_str = job["repo_path"]
        vendor = job["vendor"]
        patch_str = job.get("blocked_patch_path", "")
        if action == "apply_patch":
            if not patch_str or not Path(patch_str).is_file():
                raise ValueError("No blocked.patch file found for this job.")
            if not wt_str:
                raise ValueError("No worktree_path recorded for this job.")

        async with self._vendor_locks[vendor]:
            wt = Path(wt_str) if wt_str else None
            if wt is not None and (wt / ".git").exists():
                # A hard block whose reset failed leaves the blocked content (possibly secrets)
                # in the worktree and quarantines the slot. Its full content is in
                # blocked.patch, so put the worktree back to its last commit for either action.
                try:
                    await asyncio.to_thread(run_git, wt, ["reset", "--hard", "HEAD"])
                    await asyncio.to_thread(run_git, wt, ["clean", "-fd"])
                except GitError as exc:
                    raise ValueError(f"Could not reset worktree {wt}: {exc}") from exc
            if action == "apply_patch":
                assert wt is not None
                await asyncio.to_thread(run_git, wt, ["switch", job["branch_name"]])
                await asyncio.to_thread(run_git, wt, ["apply", "--binary", patch_str])
                await asyncio.to_thread(run_git, wt, ["add", "-A"])
                await asyncio.to_thread(
                    run_git, wt, ["commit", "-m", f"parley({job_id}): human-approved blocked patch"]
                )
            updated = self.storage.update_job(job_id, status="awaiting_review", blocked_reason="")

        slot = self.storage.get_slot(repo_str, vendor)
        if slot and slot["quarantined"] and slot["quarantine_job_id"] == job_id:
            self.storage.upsert_slot(
                repo_path=repo_str,
                vendor=vendor,
                worktree_path=slot["worktree_path"],
                port=int(slot["port"]),
                quarantined=False,
                quarantine_job_id="",
                quarantine_reason="",
            )
            self.event_bus.emit("slot.updated", {"repo_path": repo_str, "vendor": vendor, "quarantined": False})

        self.event_bus.emit(
            "job.status_changed",
            {"job_id": job_id, "old_status": "blocked", "new_status": "awaiting_review", "job": updated},
            job_id=job_id,
        )
        self._notify_state_change()
        return updated or {}

    def clear_slot_quarantine(self, repo_path: str, vendor: str) -> dict[str, Any]:
        resolved = str(Path(repo_path).resolve())
        slot = self.storage.get_slot(resolved, vendor)
        if not slot:
            raise ValueError(f"Slot not found for ({resolved}, {vendor})")
        updated = self.storage.upsert_slot(
            repo_path=resolved,
            vendor=vendor,
            worktree_path=slot["worktree_path"],
            port=int(slot["port"]),
            quarantined=False,
            quarantine_job_id="",
            quarantine_reason="",
        )
        self.event_bus.emit("slot.updated", {"repo_path": resolved, "vendor": vendor, "quarantined": False})
        return updated
