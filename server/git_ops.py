"""Git worktree manager, branch-based task state, dry-run merge preview, and non-invasive push guard."""

from __future__ import annotations

import hashlib
import os
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from server.config import RepoConfig, ServerConfig, repo_slug
from server.diff_parser import parse_unified_diff
from server.storage import Storage
from server.win_job import run_process_in_job


class GitError(RuntimeError):
    """Raised on git command failures or safety refusals."""


class SlotQuarantinedError(GitError):
    """Raised when a vendor worktree slot is quarantined due to an unresolved safety failure."""


DEFAULT_LOCKFILE_INSTALL_CMDS: dict[str, list[str]] = {
    "package-lock.json": ["npm", "ci"],
    "pnpm-lock.yaml": ["pnpm", "install", "--frozen-lockfile"],
    "yarn.lock": ["yarn", "install", "--frozen-lockfile"],
    "uv.lock": ["uv", "sync"],
}


def ensure_pre_push_hook(hooks_dir: Path) -> Path:
    """Create the global seat-only pre-push rejection hook (never modifies any target repo)."""
    hooks_dir.mkdir(parents=True, exist_ok=True)
    hook_file = hooks_dir / "pre-push"
    content = (
        "#!/bin/sh\n"
        "# Managed by Parley: unconditionally blocks git push from headless agent seats.\n"
        "echo \"[Parley] git push is blocked for agent seat (${PARLEY_SEAT:-unknown}).\" >&2\n"
        "exit 1\n"
    )
    if not hook_file.is_file() or hook_file.read_text(encoding="utf-8", errors="replace") != content:
        hook_file.write_text(content, encoding="utf-8", newline="\n")
        try:
            os.chmod(hook_file, 0o755)
        except Exception:
            pass
    return hook_file


def build_seat_env(
    *,
    hooks_dir: Path,
    vendor: str,
    port: int,
    extra: dict[str, str] | None = None,
) -> dict[str, str]:
    """Build subprocess environment for a headless agent seat.

    - Preserves upstream HTTP_PROXY/HTTPS_PROXY so official APIs stay reachable.
    - Forces NO_PROXY for loopback.
    - Non-invasively injects `core.hooksPath` + empty `credential.helper` to block `git push`.
    """
    ensure_pre_push_hook(hooks_dir)
    env = os.environ.copy()
    env["NO_PROXY"] = "127.0.0.1,localhost,::1"
    env["no_proxy"] = "127.0.0.1,localhost,::1"
    env["GIT_TERMINAL_PROMPT"] = "0"
    env["PYTHONUTF8"] = "1"
    env["PYTHONIOENCODING"] = "utf-8"
    env["PARLEY_SEAT"] = vendor
    env["PORT"] = str(port)
    env["GIT_CONFIG_COUNT"] = "2"
    env["GIT_CONFIG_KEY_0"] = "core.hooksPath"
    env["GIT_CONFIG_VALUE_0"] = hooks_dir.resolve().as_posix()
    env["GIT_CONFIG_KEY_1"] = "credential.helper"
    env["GIT_CONFIG_VALUE_1"] = ""
    if extra:
        env.update(extra)
    return env


def run_git(
    cwd: Path,
    args: list[str],
    *,
    check: bool = True,
    env: dict[str, str] | None = None,
    timeout_sec: float = 60.0,
) -> subprocess.CompletedProcess[str]:
    """Execute git with UTF-8 output and quotepath disabled (orchestrator environment)."""
    cmd = ["git", "-c", "core.quotepath=false", *args]
    run_env = (env or os.environ).copy()
    run_env["GIT_TERMINAL_PROMPT"] = "0"
    res = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=run_env,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout_sec,
    )
    if check and res.returncode != 0:
        raise GitError(
            f"git {' '.join(args)} failed (rc={res.returncode}): {res.stderr.strip() or res.stdout.strip()}"
        )
    return res


def validate_git_repo(repo_path: Path) -> Path:
    resolved = repo_path.resolve()
    if not resolved.is_dir():
        raise GitError(f"Repository path does not exist: {resolved}")
    res = run_git(resolved, ["rev-parse", "--show-toplevel"], check=False)
    if res.returncode != 0:
        raise GitError(f"Not a git repository: {resolved}")
    return Path(res.stdout.strip()).resolve()


def get_current_branch(repo_path: Path) -> str:
    res = run_git(repo_path, ["rev-parse", "--abbrev-ref", "HEAD"])
    branch = res.stdout.strip()
    if branch == "HEAD":
        return run_git(repo_path, ["rev-parse", "HEAD"]).stdout.strip()
    return branch


def get_head_sha(repo_path: Path) -> str:
    res = run_git(repo_path, ["rev-parse", "--short", "HEAD"], check=False)
    return res.stdout.strip() if res.returncode == 0 else ""


def get_dirty_files(repo_path: Path) -> list[str]:
    res = run_git(repo_path, ["status", "--porcelain"])
    return [line for line in res.stdout.splitlines() if line.strip()]


def branch_exists(repo_path: Path, branch_name: str) -> bool:
    res = run_git(repo_path, ["show-ref", "--verify", f"refs/heads/{branch_name}"], check=False)
    return res.returncode == 0


def list_parley_branches(repo_path: Path) -> list[str]:
    res = run_git(repo_path, ["for-each-ref", "--format=%(refname:short)", "refs/heads/parley/"], check=False)
    if res.returncode != 0:
        return []
    return [line.strip() for line in res.stdout.splitlines() if line.strip()]


def list_tracked_files(repo_path: Path, *, query: str = "", limit: int = 300) -> list[str]:
    res = run_git(repo_path, ["ls-files"], check=False)
    if res.returncode != 0:
        return []
    q = query.strip().lower()
    files = [line.strip() for line in res.stdout.splitlines() if line.strip()]
    if q:
        files = [f for f in files if q in f.lower()]
    return files[:limit]


def inspect_repo_live(repo_path: Path, storage: Storage) -> dict[str, Any]:
    resolved = validate_git_repo(repo_path)
    dirty = get_dirty_files(resolved)
    return {
        "path": str(resolved),
        "current_branch": get_current_branch(resolved),
        "head_sha": get_head_sha(resolved),
        "is_dirty": bool(dirty),
        "dirty_files": dirty[:50],
        "dirty_count": len(dirty),
        "parley_branches": list_parley_branches(resolved),
        "has_parley_toml": (resolved / ".parley.toml").is_file(),
        "slots": storage.list_slots(repo_path=str(resolved)),
    }


def compute_lockfile_hashes(worktree_path: Path, lockfiles: list[str]) -> dict[str, str]:
    """Compute SHA-256 hashes for lockfiles at root or one level deep (e.g., `web/`)."""
    hashes: dict[str, str] = {}
    candidates: list[Path] = []
    for name in lockfiles:
        root_f = worktree_path / name
        if root_f.is_file():
            candidates.append(root_f)
        for child in worktree_path.iterdir():
            if child.is_dir() and not child.name.startswith(".") and child.name not in ("node_modules", ".venv", "target"):
                sub_f = child / name
                if sub_f.is_file():
                    candidates.append(sub_f)
    for f in sorted(set(candidates)):
        rel = f.relative_to(worktree_path).as_posix()
        hashes[rel] = hashlib.sha256(f.read_bytes()).hexdigest()
    return hashes


@dataclass(slots=True)
class PreparedWorktree:
    worktree_path: Path
    port: int
    branch_name: str
    base_branch: str
    installed_lockfiles: list[str]


class WorktreeManager:
    """Manages one fixed worktree per (repo, vendor) and one `parley/<job>` branch per task."""

    def __init__(self, config: ServerConfig, storage: Storage) -> None:
        self.config = config
        self.storage = storage

    def worktree_path_for(self, repo_path: Path, vendor: str) -> Path:
        return self.config.worktrees_dir / repo_slug(repo_path) / vendor

    def ensure_slot(
        self,
        *,
        repo_path: Path,
        vendor: str,
        base_branch: str,
        repo_cfg: RepoConfig,
    ) -> dict[str, Any]:
        repo_str = str(repo_path.resolve())
        slot = self.storage.get_slot(repo_str, vendor)
        if slot and slot["quarantined"]:
            raise SlotQuarantinedError(
                f"Worktree slot for ({repo_path.name}, {vendor}) is quarantined by job "
                f"{slot['quarantine_job_id']}: {slot['quarantine_reason']}"
            )

        wt_path = self.worktree_path_for(repo_path, vendor)
        port = self.config.port_for_vendor(vendor)

        if not (wt_path / ".git").exists():
            wt_path.parent.mkdir(parents=True, exist_ok=True)
            run_git(repo_path, ["worktree", "prune"], check=False)
            if wt_path.exists():
                shutil.rmtree(wt_path, ignore_errors=True)
            run_git(repo_path, ["worktree", "add", "--detach", str(wt_path), base_branch])
            self._copy_bootstrap_files(repo_path, wt_path, repo_cfg.bootstrap_files)
            initial_hashes = compute_lockfile_hashes(wt_path, repo_cfg.lockfiles)
            slot = self.storage.upsert_slot(
                repo_path=repo_str,
                vendor=vendor,
                worktree_path=str(wt_path),
                port=port,
                lockfile_hashes=initial_hashes,
                quarantined=False,
            )
        elif slot is None:
            initial_hashes = compute_lockfile_hashes(wt_path, repo_cfg.lockfiles)
            slot = self.storage.upsert_slot(
                repo_path=repo_str,
                vendor=vendor,
                worktree_path=str(wt_path),
                port=port,
                lockfile_hashes=initial_hashes,
                quarantined=False,
            )
        return slot

    def _copy_bootstrap_files(self, repo_path: Path, wt_path: Path, rel_paths: list[str]) -> None:
        for rel in rel_paths:
            src = (repo_path / rel).resolve()
            try:
                src.relative_to(repo_path.resolve())
            except ValueError:
                continue
            if src.is_file():
                dst = wt_path / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(src, dst)

    def prepare_branch_for_turn(
        self,
        *,
        repo_path: Path,
        vendor: str,
        branch_name: str,
        base_branch: str,
        is_new_job: bool,
        repo_cfg: RepoConfig,
    ) -> PreparedWorktree:
        slot = self.ensure_slot(
            repo_path=repo_path,
            vendor=vendor,
            base_branch=base_branch,
            repo_cfg=repo_cfg,
        )
        wt_path = Path(str(slot["worktree_path"]))
        port = int(slot["port"])

        dirty = get_dirty_files(wt_path)
        if dirty:
            raise GitError(
                f"Worktree {wt_path} has unexpected uncommitted changes ({len(dirty)} entries). "
                "Inspect or clear before starting a new turn."
            )

        if is_new_job:
            if branch_exists(repo_path, branch_name):
                run_git(wt_path, ["switch", branch_name])
            else:
                run_git(wt_path, ["switch", "-c", branch_name, base_branch])
        else:
            run_git(wt_path, ["switch", branch_name])

        installed = self._sync_lockfiles_if_changed(
            repo_path=repo_path,
            vendor=vendor,
            wt_path=wt_path,
            old_hashes=dict(slot.get("lockfile_hashes", {})),
            repo_cfg=repo_cfg,
            port=port,
        )

        return PreparedWorktree(
            worktree_path=wt_path,
            port=port,
            branch_name=branch_name,
            base_branch=base_branch,
            installed_lockfiles=installed,
        )

    def _sync_lockfiles_if_changed(
        self,
        *,
        repo_path: Path,
        vendor: str,
        wt_path: Path,
        old_hashes: dict[str, str],
        repo_cfg: RepoConfig,
        port: int,
    ) -> list[str]:
        new_hashes = compute_lockfile_hashes(wt_path, repo_cfg.lockfiles)
        changed = [rel for rel, h in new_hashes.items() if old_hashes.get(rel) != h]
        if not changed:
            return []

        installed: list[str] = []
        env = os.environ.copy()
        env["NO_PROXY"] = "127.0.0.1,localhost,::1"
        env["GIT_TERMINAL_PROMPT"] = "0"

        for rel in changed:
            lf_path = wt_path / rel
            lf_dir = lf_path.parent
            lf_name = lf_path.name
            custom_cmd = repo_cfg.install_cmds.get(rel) or repo_cfg.install_cmds.get(lf_name)
            if custom_cmd:
                res = run_process_in_job(custom_cmd, cwd=lf_dir, env=env, timeout_sec=300.0, shell=True)
            else:
                default_argv = DEFAULT_LOCKFILE_INSTALL_CMDS.get(lf_name)
                if not default_argv or shutil.which(default_argv[0]) is None:
                    continue
                argv = ["cmd", "/c", *default_argv] if os.name == "nt" else list(default_argv)
                res = run_process_in_job(argv, cwd=lf_dir, env=env, timeout_sec=300.0)
            if res.exit_code == 0:
                installed.append(rel)

        self.storage.upsert_slot(
            repo_path=str(repo_path.resolve()),
            vendor=vendor,
            worktree_path=str(wt_path),
            port=port,
            lockfile_hashes=new_hashes,
        )
        return installed

    def get_diff_stat(self, repo_or_wt: Path, base_branch: str, target_ref: str = "HEAD") -> str:
        res = run_git(repo_or_wt, ["diff", "--stat", f"{base_branch}...{target_ref}"], check=False)
        return res.stdout.strip()

    def get_diff_text(
        self,
        repo_or_wt: Path,
        base_branch: str,
        target_ref: str = "HEAD",
        max_chars: int = 120000,
    ) -> tuple[str, bool]:
        res = run_git(repo_or_wt, ["diff", f"{base_branch}...{target_ref}"], check=False)
        text = res.stdout
        if len(text) > max_chars:
            return text[:max_chars], True
        return text, False

    def get_structured_diff(
        self,
        repo_or_wt: Path,
        base_branch: str,
        target_ref: str = "HEAD",
        max_chars: int = 240000,
    ) -> dict[str, Any]:
        text, truncated = self.get_diff_text(repo_or_wt, base_branch, target_ref, max_chars=max_chars)
        parsed = parse_unified_diff(text)
        parsed["base_branch"] = base_branch
        parsed["target_ref"] = target_ref
        parsed["truncated"] = truncated
        return parsed

    def preview_merge(self, *, repo_path: Path, branch_name: str) -> dict[str, Any]:
        """Non-destructive dry-run merge conflict check using `git merge-tree --write-tree`."""
        dirty = get_dirty_files(repo_path)
        current_branch = get_current_branch(repo_path)
        if not branch_exists(repo_path, branch_name):
            raise GitError(f"Branch {branch_name} does not exist.")

        res = run_git(
            repo_path,
            ["merge-tree", "--write-tree", "--name-only", "HEAD", branch_name],
            check=False,
        )
        has_conflicts = res.returncode != 0
        conflict_files: list[str] = []
        if has_conflicts:
            lines = [ln.strip() for ln in res.stdout.splitlines() if ln.strip()]
            # Format: line 0 = tree OID, subsequent non-CONFLICT lines before blank/messages are conflicted filenames
            for ln in lines[1:]:
                if ln.startswith("CONFLICT ") or ln.startswith("Auto-merging "):
                    continue
                if ln not in conflict_files:
                    conflict_files.append(ln)

        return {
            "target_branch": current_branch,
            "branch_name": branch_name,
            "main_is_clean": not bool(dirty),
            "dirty_files": dirty[:30],
            "has_conflicts": has_conflicts,
            "conflict_files": conflict_files,
            "can_merge": (not bool(dirty)) and (not has_conflicts),
        }

    def merge_branch_into_main(
        self,
        *,
        repo_path: Path,
        branch_name: str,
        no_ff: bool = True,
        delete_branch: bool = False,
    ) -> dict[str, Any]:
        dirty = get_dirty_files(repo_path)
        if dirty:
            raise GitError(
                f"Main repository {repo_path} is dirty ({len(dirty)} uncommitted items). "
                "Commit or stash changes before merging.\n"
                + "\n".join(dirty[:15])
            )
        if not branch_exists(repo_path, branch_name):
            raise GitError(f"Branch {branch_name} does not exist.")

        args = ["merge"]
        if no_ff:
            args.extend(["--no-ff", "-m", f"Merge {branch_name} via Parley"])
        args.append(branch_name)
        res = run_git(repo_path, args, check=False)
        if res.returncode != 0:
            run_git(repo_path, ["merge", "--abort"], check=False)
            raise GitError(
                f"Merge conflict merging {branch_name} into {get_current_branch(repo_path)}; "
                f"aborted cleanly:\n{res.stderr.strip() or res.stdout.strip()}"
            )
        merge_sha = run_git(repo_path, ["rev-parse", "HEAD"]).stdout.strip()
        if delete_branch:
            run_git(repo_path, ["branch", "-d", branch_name], check=False)
        return {"merged": True, "merge_commit": merge_sha, "branch": branch_name}
