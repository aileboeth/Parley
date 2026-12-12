"""Real-Git tests for WorktreeManager, structured diff parser, merge-tree preview, and safety guard."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from server.config import RepoConfig, ServerConfig
from server.diff_parser import parse_unified_diff
from server.git_ops import (
    GitError,
    WorktreeManager,
    build_seat_env,
    ensure_pre_push_hook,
    get_dirty_files,
    run_git,
)
from server.safety import stage_scan_and_commit
from server.storage import Storage


def _init_repo(tmp_path: Path) -> tuple[Path, Path]:
    bare = tmp_path / "origin.git"
    repo = tmp_path / "sample-repo"
    subprocess.run(["git", "init", "--bare", str(bare)], check=True, capture_output=True)
    subprocess.run(["git", "init", "-b", "main", str(repo)], check=True, capture_output=True)
    run_git(repo, ["config", "user.name", "tester"])
    run_git(repo, ["config", "user.email", "tester@local"])
    run_git(repo, ["remote", "add", "origin", str(bare)])
    (repo / ".gitignore").write_text("node_modules/\n.env.test\n", encoding="utf-8")
    (repo / "app.py").write_text("line1 = 1\nline2 = 2\nline3 = 3\n", encoding="utf-8")
    (repo / ".env.test").write_text("TEST_MODE=1\n", encoding="utf-8")
    run_git(repo, ["add", "-A"])
    run_git(repo, ["commit", "-m", "initial"])
    return repo, bare


def test_worktree_branch_switching_preserves_ignored_deps_and_bootstrap(tmp_path: Path) -> None:
    repo, _ = _init_repo(tmp_path)
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    storage = Storage(cfg.db_path, cfg.jobs_dir)
    wm = WorktreeManager(cfg, storage)
    rcfg = RepoConfig.load(repo)

    p1 = wm.prepare_branch_for_turn(
        repo_path=repo,
        vendor="codex",
        branch_name="parley/job-1",
        base_branch="main",
        is_new_job=True,
        repo_cfg=rcfg,
    )
    assert (p1.worktree_path / ".env.test").is_file()
    nm = p1.worktree_path / "node_modules"
    nm.mkdir()
    (nm / "keep.txt").write_text("cached-dep\n", encoding="utf-8")

    (p1.worktree_path / "feature1.py").write_text("x = 1\n", encoding="utf-8")
    v1 = stage_scan_and_commit(
        worktree_path=p1.worktree_path,
        job_id="job-1",
        turn_no=1,
        vendor="codex",
        is_wip=False,
        repo_cfg=rcfg,
        allowed_paths=["feature1.py"],
        job_dir=storage.job_dir("job-1"),
    )
    assert v1.passed and v1.commit_sha and not v1.warnings

    p2 = wm.prepare_branch_for_turn(
        repo_path=repo,
        vendor="codex",
        branch_name="parley/job-2",
        base_branch="main",
        is_new_job=True,
        repo_cfg=rcfg,
    )
    assert p2.worktree_path == p1.worktree_path
    assert (p2.worktree_path / "node_modules" / "keep.txt").is_file()
    assert not (p2.worktree_path / "feature1.py").exists()

    wm.prepare_branch_for_turn(
        repo_path=repo,
        vendor="codex",
        branch_name="parley/job-1",
        base_branch="main",
        is_new_job=False,
        repo_cfg=rcfg,
    )
    assert (p1.worktree_path / "feature1.py").is_file()
    assert (p1.worktree_path / "node_modules" / "keep.txt").is_file()
    storage.close()


def test_non_invasive_pre_push_hook_preserves_repo_hooks(tmp_path: Path) -> None:
    repo, _ = _init_repo(tmp_path)
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    ensure_pre_push_hook(cfg.hooks_dir)

    marker = tmp_path / "repo_pre_commit_ran"
    repo_hook = repo / ".git" / "hooks" / "pre-commit"
    repo_hook.write_text(f"#!/bin/sh\necho ok > '{marker.as_posix()}'\nexit 0\n", encoding="utf-8", newline="\n")

    seat_env = build_seat_env(hooks_dir=cfg.hooks_dir, vendor="codex", port=18200)
    assert seat_env["NO_PROXY"] == "127.0.0.1,localhost,::1"
    assert seat_env["PARLEY_SEAT"] == "codex"
    res = run_git(repo, ["push", "-u", "origin", "main"], check=False, env=seat_env)
    assert res.returncode != 0
    assert "Parley" in res.stderr
    assert not (repo / ".git" / "hooks" / "pre-push").exists()

    (repo / "b.py").write_text("b = 2\n", encoding="utf-8")
    run_git(repo, ["add", "b.py"])
    run_git(repo, ["commit", "-m", "orchestrator commit"])
    assert marker.is_file()

    res_ok = run_git(repo, ["push", "-u", "origin", "main"], check=False)
    assert res_ok.returncode == 0


def test_safety_hard_blocks_and_soft_warns(tmp_path: Path) -> None:
    repo, _ = _init_repo(tmp_path)
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    storage = Storage(cfg.db_path, cfg.jobs_dir)
    wm = WorktreeManager(cfg, storage)
    rcfg = RepoConfig(max_deleted_files=2, max_file_size_mb=0.2)

    prep = wm.prepare_branch_for_turn(
        repo_path=repo,
        vendor="claude",
        branch_name="parley/sec-1",
        base_branch="main",
        is_new_job=True,
        repo_cfg=rcfg,
    )
    wt = prep.worktree_path
    (wt / "node_modules").mkdir()
    (wt / "node_modules" / "stay.txt").write_text("1", encoding="utf-8")

    (wt / ".env").write_text("SECRET=123\n", encoding="utf-8")
    (wt / "leak.py").write_text("TOKEN = 'sk-ant-1234567890abcdefghijklmno'\n", encoding="utf-8")
    v = stage_scan_and_commit(
        worktree_path=wt,
        job_id="sec-1",
        turn_no=1,
        vendor="claude",
        is_wip=False,
        repo_cfg=rcfg,
        allowed_paths=[],
        job_dir=storage.job_dir("sec-1"),
    )
    assert not v.passed
    assert any(".env" in b for b in v.hard_blocks)
    assert any("openai_or_anthropic_key" in b for b in v.hard_blocks)
    assert Path(v.blocked_patch_path).is_file()
    assert not (wt / ".env").exists()
    assert (wt / "node_modules" / "stay.txt").is_file()

    (wt / "huge.bin").write_bytes(b"A" * 300_000)
    v2 = stage_scan_and_commit(
        worktree_path=wt,
        job_id="sec-2",
        turn_no=1,
        vendor="claude",
        is_wip=False,
        repo_cfg=rcfg,
        allowed_paths=[],
        job_dir=storage.job_dir("sec-2"),
    )
    assert not v2.passed
    assert any("MB limit" in b for b in v2.hard_blocks)

    (wt / "shared_types.py").write_text("X = 1\n", encoding="utf-8")
    v3 = stage_scan_and_commit(
        worktree_path=wt,
        job_id="sec-3",
        turn_no=1,
        vendor="claude",
        is_wip=False,
        repo_cfg=rcfg,
        allowed_paths=["web/**"],
        job_dir=storage.job_dir("sec-3"),
    )
    assert v3.passed and v3.commit_sha
    assert len(v3.warnings) == 1 and "shared_types.py" in v3.warnings[0]
    storage.close()


def test_structured_diff_and_merge_tree_preview(tmp_path: Path) -> None:
    repo, _ = _init_repo(tmp_path)
    cfg = ServerConfig(parley_home=tmp_path / "parley")
    cfg.ensure_dirs()
    storage = Storage(cfg.db_path, cfg.jobs_dir)
    wm = WorktreeManager(cfg, storage)
    rcfg = RepoConfig.load(repo)

    # Branch 1: modifies app.py + adds helper.py
    prep = wm.prepare_branch_for_turn(
        repo_path=repo,
        vendor="agy",
        branch_name="parley/m-1",
        base_branch="main",
        is_new_job=True,
        repo_cfg=rcfg,
    )
    (prep.worktree_path / "app.py").write_text("line1 = 100\nline2 = 2\nline3 = 3\n", encoding="utf-8")
    (prep.worktree_path / "helper.py").write_text("def hi():\n    return 'hi'\n", encoding="utf-8")
    stage_scan_and_commit(
        worktree_path=prep.worktree_path,
        job_id="m-1",
        turn_no=1,
        vendor="agy",
        is_wip=False,
        repo_cfg=rcfg,
        allowed_paths=[],
        job_dir=storage.job_dir("m-1"),
    )

    sdiff = wm.get_structured_diff(repo, "main", "parley/m-1")
    assert sdiff["total_files"] == 2
    assert sdiff["total_additions"] == 3
    assert sdiff["total_deletions"] == 1
    by_path = {f["path"]: f for f in sdiff["files"]}
    assert by_path["app.py"]["status"] == "M"
    assert by_path["helper.py"]["status"] == "A"
    assert len(by_path["app.py"]["hunks"]) == 1

    # Dry-run merge preview when clean & no conflicts
    prev_ok = wm.preview_merge(repo_path=repo, branch_name="parley/m-1")
    assert prev_ok["can_merge"] is True
    assert prev_ok["has_conflicts"] is False
    assert prev_ok["main_is_clean"] is True

    # Introduce a conflicting commit on main -> preview detects conflict WITHOUT dirtying main!
    (repo / "app.py").write_text("line1 = 999\nline2 = 2\nline3 = 3\n", encoding="utf-8")
    run_git(repo, ["add", "app.py"])
    run_git(repo, ["commit", "-m", "main conflict"])

    prev_bad = wm.preview_merge(repo_path=repo, branch_name="parley/m-1")
    assert prev_bad["can_merge"] is False
    assert prev_bad["has_conflicts"] is True
    assert "app.py" in prev_bad["conflict_files"]
    assert get_dirty_files(repo) == []

    # Direct parser sanity test
    parsed = parse_unified_diff("")
    assert parsed["total_files"] == 0
    storage.close()


def test_diff_parser_keeps_lines_that_look_like_file_headers() -> None:
    # A deleted `-- comment` shows up as `--- comment`, an added `++ x` as `+++ x`.
    diff = (
        "diff --git a/q.sql b/q.sql\n"
        "index 1111111..2222222 100644\n"
        "--- a/q.sql\n"
        "+++ b/q.sql\n"
        "@@ -1,3 +1,3 @@\n"
        " select 1;\n"
        "--- old comment\n"
        "+++ counter\n"
        " select 2;\n"
        "\\ No newline at end of file\n"
        "diff --git a/b.txt b/b.txt\n"
        "--- a/b.txt\n"
        "+++ b/b.txt\n"
        "@@ -1 +1 @@\n"
        "-a\n"
        "+b\n"
    )
    parsed = parse_unified_diff(diff)
    assert parsed["total_files"] == 2
    assert parsed["total_additions"] == 2
    assert parsed["total_deletions"] == 2
    q = parsed["files"][0]
    assert (q["additions"], q["deletions"]) == (1, 1)
    lines = q["hunks"][0]["lines"]
    assert [ln["kind"] for ln in lines] == ["ctx", "del", "add", "ctx", "meta"]
    assert lines[1] == {"kind": "del", "old_no": 2, "new_no": None, "text": "-- old comment"}
    assert lines[2] == {"kind": "add", "old_no": None, "new_no": 2, "text": "++ counter"}
    assert (lines[3]["old_no"], lines[3]["new_no"]) == (3, 3)
    b = parsed["files"][1]
    assert b["path"] == "b.txt" and (b["additions"], b["deletions"]) == (1, 1)
