"""Stage-then-scan safety guard, business-path warnings, and blocked.patch recovery."""

from __future__ import annotations

import fnmatch
import re
from dataclasses import dataclass, field
from pathlib import Path

from server.config import RepoConfig
from server.git_ops import run_git

ALLOWED_ENV_NAMES = {
    ".env.example",
    ".env.sample",
    ".env.template",
    ".env.test",
}

SENSITIVE_FILENAME_PATTERNS = (
    re.compile(r"(^|/)\.env(\..+)?$", re.IGNORECASE),
    re.compile(r"(^|/)(id_rsa|id_ed25519|id_ecdsa)(\.pub)?$", re.IGNORECASE),
    re.compile(r"\.(pem|key|p12|pfx|jks)$", re.IGNORECASE),
)

SECRET_CONTENT_PATTERNS: list[tuple[str, re.Pattern[str]]] = [
    ("private_key_header", re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")),
    ("openai_or_anthropic_key", re.compile(r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}\b")),
    ("github_token", re.compile(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{30,}\b")),
    ("github_pat", re.compile(r"\bgithub_pat_[A-Za-z0-9_]{30,}\b")),
    ("aws_access_key", re.compile(r"\bAKIA[0-9A-Z]{16}\b")),
    ("slack_token", re.compile(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b")),
    ("google_api_key", re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b")),
]


@dataclass(slots=True)
class SafetyVerdict:
    passed: bool
    has_changes: bool
    staged_files: list[str] = field(default_factory=list)
    deleted_files: list[str] = field(default_factory=list)
    hard_blocks: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    blocked_patch_path: str = ""
    commit_sha: str = ""
    worktree_reset_ok: bool = True


def _is_sensitive_file(rel_posix: str) -> bool:
    name = rel_posix.rsplit("/", 1)[-1].lower()
    if name in ALLOWED_ENV_NAMES:
        return False
    return any(pat.search(rel_posix) for pat in SENSITIVE_FILENAME_PATTERNS)


def _matches_allowed(rel_posix: str, allowed_paths: list[str]) -> bool:
    for pattern in allowed_paths:
        norm = pattern.replace("\\", "/").strip()
        if not norm:
            continue
        if norm.endswith("/") and rel_posix.startswith(norm):
            return True
        if fnmatch.fnmatch(rel_posix, norm) or rel_posix == norm:
            return True
        if norm.endswith("/**") and rel_posix.startswith(norm[:-3]):
            return True
    return False


def stage_scan_and_commit(
    *,
    worktree_path: Path,
    job_id: str,
    turn_no: int,
    vendor: str,
    is_wip: bool,
    repo_cfg: RepoConfig,
    allowed_paths: list[str],
    job_dir: Path,
) -> SafetyVerdict:
    """Strictly executes: `git add -A` -> scan `git diff --cached` -> block+patch+reset OR commit."""
    run_git(worktree_path, ["add", "-A"])

    ns = run_git(worktree_path, ["diff", "--cached", "--name-status"])
    entries = [line for line in ns.stdout.splitlines() if line.strip()]
    if not entries:
        return SafetyVerdict(passed=True, has_changes=False)

    staged_files: list[str] = []
    deleted_files: list[str] = []
    added_or_modified: list[str] = []

    for line in entries:
        parts = line.split("\t")
        status_code = parts[0]
        if status_code.startswith("R") and len(parts) >= 3:
            path_str = parts[2]
            staged_files.append(path_str)
            added_or_modified.append(path_str)
        elif len(parts) >= 2:
            path_str = parts[1]
            staged_files.append(path_str)
            if status_code == "D":
                deleted_files.append(path_str)
            else:
                added_or_modified.append(path_str)

    hard_blocks: list[str] = []
    warnings: list[str] = []

    for rel in added_or_modified:
        norm = rel.replace("\\", "/")
        if _is_sensitive_file(norm):
            hard_blocks.append(f"Sensitive file staged: {norm}")

    if len(deleted_files) > repo_cfg.max_deleted_files:
        hard_blocks.append(
            f"Deleted {len(deleted_files)} files (threshold: {repo_cfg.max_deleted_files})"
        )

    max_bytes = int(repo_cfg.max_file_size_mb * 1024 * 1024)
    for rel in added_or_modified:
        fpath = worktree_path / rel
        if fpath.is_file():
            size = fpath.stat().st_size
            if size > max_bytes:
                mb = size / (1024 * 1024)
                hard_blocks.append(
                    f"File exceeds {repo_cfg.max_file_size_mb:.1f} MB limit: {rel} ({mb:.2f} MB)"
                )

    diff_res = run_git(worktree_path, ["diff", "--cached", "--no-color", "-U0"], check=False)
    current_file = ""
    for line in diff_res.stdout.splitlines():
        if line.startswith("+++ b/"):
            current_file = line[6:]
            continue
        if line.startswith("+") and not line.startswith("+++"):
            added_line = line[1:]
            for label, pat in SECRET_CONTENT_PATTERNS:
                if pat.search(added_line):
                    hard_blocks.append(f"Potential secret ({label}) detected in {current_file or '<unknown>'}")
                    break

    if allowed_paths:
        out_of_scope = [
            rel.replace("\\", "/")
            for rel in staged_files
            if not _matches_allowed(rel.replace("\\", "/"), allowed_paths)
        ]
        if out_of_scope:
            warnings.append(
                f"Modified files outside allowed_paths ({len(out_of_scope)}): "
                + ", ".join(out_of_scope[:10])
            )

    if hard_blocks:
        job_dir.mkdir(parents=True, exist_ok=True)
        patch_path = job_dir / "blocked.patch"
        patch_res = run_git(worktree_path, ["diff", "--cached", "--binary"], check=False)
        patch_path.write_text(patch_res.stdout, encoding="utf-8", errors="replace")

        reset_ok = True
        try:
            run_git(worktree_path, ["reset", "--hard", "HEAD"])
            # Clean non-ignored untracked files only (-fd, NEVER -fdx!)
            run_git(worktree_path, ["clean", "-fd"])
        except Exception:
            reset_ok = False

        return SafetyVerdict(
            passed=False,
            has_changes=True,
            staged_files=staged_files,
            deleted_files=deleted_files,
            hard_blocks=hard_blocks,
            warnings=warnings,
            blocked_patch_path=str(patch_path),
            worktree_reset_ok=reset_ok,
        )

    wip_tag = " [wip-timeout]" if is_wip else ""
    msg = f"parley({job_id}): {vendor} turn {turn_no}{wip_tag}"
    run_git(worktree_path, ["commit", "-m", msg])
    sha = run_git(worktree_path, ["rev-parse", "HEAD"]).stdout.strip()

    return SafetyVerdict(
        passed=True,
        has_changes=True,
        staged_files=staged_files,
        deleted_files=deleted_files,
        hard_blocks=[],
        warnings=warnings,
        commit_sha=sha,
    )
