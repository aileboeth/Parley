#!/usr/bin/env python3
"""Parley zero-dependency local CLI client (`parley`).

Design invariants:
- 100% Python 3.11+ standard library (zero third-party dependencies).
- Direct loopback HTTP via urllib.request.ProxyHandler({}) — bypasses Windows system proxy.
- Full UTF-8 I/O on stdin/stdout/stderr.
- Safe Windows PowerShell 5.1 prompt input via `-` / `--stdin` (in any position) or `--file <path>`.
- Single blocking entrypoint: `parley wait --all|--any <id ...>` for background auto-wakeup.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

DEFAULT_URL = os.environ.get("PARLEY_URL", "http://127.0.0.1:8766")


def configure_utf8_stdio() -> None:
    for stream in (sys.stdin, sys.stdout, sys.stderr):
        reconfigure = getattr(stream, "reconfigure", None)
        if callable(reconfigure):
            try:
                reconfigure(encoding="utf-8", errors="replace")
            except Exception:
                pass


class LocalClient:
    def __init__(self, base_url: str, token: str = "") -> None:
        self.base_url = base_url.strip().rstrip("/")
        self.token = token.strip()
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def _headers(self, *, json_body: bool = False) -> dict[str, str]:
        h = {"Accept": "application/json"}
        if json_body:
            h["Content-Type"] = "application/json; charset=utf-8"
        if self.token:
            h["Authorization"] = f"Bearer {self.token}"
        return h

    def request_json(
        self,
        method: str,
        path: str,
        payload: dict[str, Any] | None = None,
        *,
        timeout: float = 35.0,
    ) -> dict[str, Any]:
        url = f"{self.base_url}{path}"
        data = json.dumps(payload, ensure_ascii=False).encode("utf-8") if payload is not None else None
        req = urllib.request.Request(url, data=data, headers=self._headers(json_body=data is not None), method=method)
        try:
            with self._opener.open(req, timeout=timeout) as resp:
                raw = resp.read().decode("utf-8", errors="replace")
                return json.loads(raw) if raw.strip() else {}
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            try:
                detail = json.loads(body).get("detail", body)
            except Exception:
                detail = body
            raise SystemExit(f"[parley error] HTTP {exc.code}: {detail}") from None
        except urllib.error.URLError as exc:
            raise SystemExit(
                f"[parley error] Cannot reach Parley backend at {self.base_url} ({exc.reason}). "
                "Start it first with scripts\\start-backend.bat (or the Parley desktop app)."
            ) from None

    def request_text(self, path: str, *, timeout: float = 35.0) -> str:
        url = f"{self.base_url}{path}"
        req = urllib.request.Request(url, headers=self._headers(), method="GET")
        try:
            with self._opener.open(req, timeout=timeout) as resp:
                return resp.read().decode("utf-8", errors="replace")
        except urllib.error.HTTPError as exc:
            body = exc.read().decode("utf-8", errors="replace")
            raise SystemExit(f"[parley error] HTTP {exc.code}: {body}") from None
        except urllib.error.URLError as exc:
            raise SystemExit(f"[parley error] Cannot reach Parley backend at {self.base_url}: {exc.reason}") from None


def read_prompt_text(inline_arg: str | None, file_path: str | None, use_stdin: bool = False) -> str:
    if file_path:
        p = Path(file_path)
        if not p.is_file():
            raise SystemExit(f"[parley error] Prompt file not found: {p}")
        return p.read_text(encoding="utf-8-sig").strip()
    if use_stdin or inline_arg == "-":
        text = sys.stdin.read().strip()
        if not text:
            raise SystemExit("[parley error] Empty prompt received from stdin.")
        return text
    if inline_arg and inline_arg.strip():
        return inline_arg.strip()
    if not sys.stdin.isatty():
        text = sys.stdin.read().strip()
        if text:
            return text
    raise SystemExit("[parley error] Provide prompt text via `-` / `--stdin`, `--file <path>`, or positional argument.")


def format_job_brief(job: dict[str, Any], *, verbose: bool = False) -> str:
    lines = [
        f"[{job['job_id']}] kind={job['kind']} vendor={job['vendor']} status={job['status']}"
        + (f" branch={job['branch_name']}" if job.get("branch_name") else "")
        + (f" turns={job['turn_count']}" if job.get("turn_count") else "")
    ]
    if job.get("total_input_tokens") or job.get("total_cache_read_tokens"):
        lines.append(
            f"  tokens: in={job['total_input_tokens']} cache_read={job['total_cache_read_tokens']} "
            f"out={job['total_output_tokens']}"
        )
    if job.get("blocked_reason"):
        lines.append(f"  BLOCKED: {job['blocked_reason']}")
        if job.get("blocked_patch_path"):
            lines.append(f"  patch: {job['blocked_patch_path']}")
    if job.get("error"):
        lines.append(f"  ERROR: {job['error']}")
    for w in job.get("warnings") or []:
        lines.append(f"  WARN: {w}")
    if job.get("test_exit_code") is not None:
        lines.append(f"  tests: exit_code={job['test_exit_code']}")
    if job.get("diff_stat"):
        lines.append("  diff_stat:\n    " + job["diff_stat"].replace("\n", "\n    "))

    if job["kind"] == "consult" and verbose:
        lines.append("  --- VERBATIM OPINION ---")
        if job.get("structured"):
            lines.append(json.dumps(job["structured"], ensure_ascii=False, indent=2))
        elif job.get("raw_text"):
            lines.append(job["raw_text"])
    elif job["kind"] == "review" and verbose:
        lines.append("  --- REVIEW ---")
        if job.get("structured"):
            lines.append(json.dumps(job["structured"], ensure_ascii=False, indent=2))
        elif job.get("raw_text"):
            lines.append(job["raw_text"])
    elif job.get("summary"):
        lines.append(f"  summary: {job['summary']}")
        if verbose and job.get("structured") and job["structured"].get("questions"):
            lines.append("  questions: " + "; ".join(str(q) for q in job["structured"]["questions"]))
        if verbose and job.get("test_output") and job.get("test_exit_code") not in (None, 0):
            lines.append("  test_output_tail:\n" + job["test_output"][-1500:])
    return "\n".join(lines)


def cmd_health(client: LocalClient, args: argparse.Namespace) -> int:
    print(json.dumps(client.request_json("GET", "/api/v1/health"), ensure_ascii=False, indent=2))
    return 0


def cmd_doctor(client: LocalClient, args: argparse.Namespace) -> int:
    print(json.dumps(client.request_json("GET", "/api/v1/doctor"), ensure_ascii=False, indent=2))
    return 0


def cmd_usage(client: LocalClient, args: argparse.Namespace) -> int:
    qs = "?refresh=true" if args.refresh else ""
    print(json.dumps(client.request_json("GET", f"/api/v1/usage{qs}"), ensure_ascii=False, indent=2))
    return 0


def cmd_repos(client: LocalClient, args: argparse.Namespace) -> int:
    if args.add:
        res = client.request_json("POST", "/api/v1/repos", {"path": str(Path(args.add).resolve()), "name": args.name or ""})
        print(json.dumps(res, ensure_ascii=False, indent=2))
        return 0
    print(json.dumps(client.request_json("GET", "/api/v1/repos"), ensure_ascii=False, indent=2))
    return 0


def cmd_delegate(client: LocalClient, args: argparse.Namespace) -> int:
    task = read_prompt_text(args.prompt, args.file, use_stdin=args.stdin)
    verbatim = Path(args.verbatim_file).read_text(encoding="utf-8-sig").strip() if args.verbatim_file else ""
    payload: dict[str, Any] = {
        "vendor": args.vendor,
        "repo_path": str(Path(args.repo).resolve()),
        "task": task,
        "user_verbatim": verbatim,
        "job_id": args.job,
        "base_branch": args.base,
        "allowed_paths": args.allow or [],
        "model": args.model,
        "effort": args.effort,
        "timeout_sec": args.timeout,
    }
    res = client.request_json("POST", "/api/v1/delegate", payload)
    if args.json:
        print(json.dumps(res, ensure_ascii=False, indent=2))
    else:
        print(f"job_id={res['job_id']} status={res['status']} vendor={res['vendor']} branch={res.get('branch_name', '')}")
    return 0


def cmd_consult(client: LocalClient, args: argparse.Namespace) -> int:
    question = read_prompt_text(args.prompt, args.file, use_stdin=args.stdin)
    verbatim = Path(args.verbatim_file).read_text(encoding="utf-8-sig").strip() if args.verbatim_file else question
    vendors = [v.strip() for v in args.vendors.split(",") if v.strip()]
    files = [f.strip() for f in (args.files or "").split(",") if f.strip()]
    payload: dict[str, Any] = {
        "vendors": vendors,
        "repo_path": str(Path(args.repo).resolve()),
        "question": question,
        "user_verbatim": verbatim,
        "files": files,
        "timeout_sec": args.timeout,
    }
    res = client.request_json("POST", "/api/v1/consult", payload)
    if args.json:
        print(json.dumps(res, ensure_ascii=False, indent=2))
    else:
        print(f"group_id={res['group_id']} job_ids={' '.join(res['job_ids'])}")
    return 0


def cmd_review(client: LocalClient, args: argparse.Namespace) -> int:
    instructions = ""
    if args.file:
        instructions = Path(args.file).read_text(encoding="utf-8-sig").strip()
    elif args.instructions:
        instructions = args.instructions.strip()
    res = client.request_json(
        "POST",
        "/api/v1/review",
        {
            "target_job_id": args.job_id,
            "reviewer": args.reviewer,
            "instructions": instructions,
            "model": args.model,
            "timeout_sec": args.timeout,
        },
    )
    if args.json:
        print(json.dumps(res, ensure_ascii=False, indent=2))
    else:
        print(f"review_job_id={res['job_id']} reviewer={res['vendor']} target={args.job_id}")
    return 0


def cmd_status(client: LocalClient, args: argparse.Namespace) -> int:
    if len(args.job_ids) == 1 and not args.group:
        res = client.request_json("GET", f"/api/v1/jobs/{urllib.parse.quote(args.job_ids[0], safe='')}")
        if args.json:
            print(json.dumps(res, ensure_ascii=False, indent=2))
        else:
            print(format_job_brief(res, verbose=True))
        return 0

    params: list[str] = []
    if args.job_ids:
        params.append("ids=" + urllib.parse.quote(",".join(args.job_ids)))
    if args.group:
        params.append("group_id=" + urllib.parse.quote(args.group))
    params.append(f"limit={args.limit}")
    res = client.request_json("GET", "/api/v1/jobs?" + "&".join(params))
    jobs = res.get("jobs", [])
    if args.json:
        print(json.dumps(res, ensure_ascii=False, indent=2))
    else:
        if not jobs:
            print("(no jobs)")
        for j in jobs:
            print(format_job_brief(j, verbose=bool(args.job_ids or args.group)))
            print()
    return 0


def cmd_wait(client: LocalClient, args: argparse.Namespace) -> int:
    mode = "any" if args.any else "all"
    started = time.monotonic()
    total_timeout = float(args.timeout) if args.timeout and args.timeout > 0 else 0.0

    while True:
        chunk = 25.0
        if total_timeout > 0:
            rem = total_timeout - (time.monotonic() - started)
            if rem <= 0:
                res = client.request_json(
                    "POST",
                    "/api/v1/wait",
                    {"job_ids": args.job_ids, "mode": mode, "timeout_sec": 0.5},
                    timeout=10.0,
                )
                if args.json:
                    print(json.dumps(res, ensure_ascii=False, indent=2))
                else:
                    print("[parley wait] Timeout reached before completion:")
                    for j in res.get("jobs", []):
                        print(format_job_brief(j, verbose=True))
                return 2
            chunk = min(25.0, max(0.5, rem))

        res = client.request_json(
            "POST",
            "/api/v1/wait",
            {"job_ids": args.job_ids, "mode": mode, "timeout_sec": chunk},
            timeout=chunk + 15.0,
        )
        if res.get("done"):
            if args.json:
                print(json.dumps(res, ensure_ascii=False, indent=2))
            else:
                for j in res.get("jobs", []):
                    print(format_job_brief(j, verbose=True))
                    print()
            return 0


def cmd_log(client: LocalClient, args: argparse.Namespace) -> int:
    res = client.request_json(
        "GET", f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/log?tail={args.tail}"
    )
    for line in res.get("lines", []):
        print(line)
    return 0


def cmd_diff(client: LocalClient, args: argparse.Namespace) -> int:
    if args.json:
        res = client.request_json(
            "GET", f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/diff?format=structured"
        )
        print(json.dumps(res, ensure_ascii=False, indent=2))
    else:
        print(client.request_text(f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/diff?format=raw"))
    return 0


def cmd_merge(client: LocalClient, args: argparse.Namespace) -> int:
    if args.preview:
        res = client.request_json("GET", f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/merge-preview")
        print(json.dumps(res, ensure_ascii=False, indent=2))
        return 0
    res = client.request_json(
        "POST",
        f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/merge",
        {
            "no_ff": not args.ff,
            "cleanup_session": bool(args.cleanup),
            "delete_branch": bool(args.delete_branch),
        },
    )
    print(json.dumps(res, ensure_ascii=False, indent=2))
    return 0


def cmd_cleanup(client: LocalClient, args: argparse.Namespace) -> int:
    res = client.request_json("POST", f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/cleanup")
    print(json.dumps(res, ensure_ascii=False, indent=2))
    return 0


def cmd_cancel(client: LocalClient, args: argparse.Namespace) -> int:
    res = client.request_json("POST", f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/cancel")
    print(json.dumps(res, ensure_ascii=False, indent=2))
    return 0


def cmd_unblock(client: LocalClient, args: argparse.Namespace) -> int:
    res = client.request_json(
        "POST",
        f"/api/v1/jobs/{urllib.parse.quote(args.job_id, safe='')}/unblock",
        {"action": args.action},
    )
    print(json.dumps(res, ensure_ascii=False, indent=2))
    return 0


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="parley", description="Parley local multi-native-agent coding CLI")
    p.add_argument("--url", default=DEFAULT_URL, help=f"Parley backend URL (default {DEFAULT_URL})")
    p.add_argument("--token", default=os.environ.get("PARLEY_TOKEN", ""), help="Optional API bearer token")
    sub = p.add_subparsers(dest="command", required=True)

    sub.add_parser("health", help="Check backend health").set_defaults(func=cmd_health)
    sub.add_parser("doctor", help="Inspect Claude/Codex/agy binaries, auth, and config").set_defaults(func=cmd_doctor)

    s_u = sub.add_parser("usage", help="Show Antigravity quota and Parley token telemetry")
    s_u.add_argument("--refresh", action="store_true")
    s_u.set_defaults(func=cmd_usage)

    s_rp = sub.add_parser("repos", help="List or register git repositories")
    s_rp.add_argument("--add", default=None, help="Register a local git repository path")
    s_rp.add_argument("--name", default="", help="Optional display name when registering")
    s_rp.set_defaults(func=cmd_repos)

    s_del = sub.add_parser("delegate", help="Delegate coding task (or resume with --job)")
    s_del.add_argument("vendor", choices=["claude", "codex", "agy"])
    s_del.add_argument("prompt", nargs="?", default=None, help="Task text or '-' to read from stdin")
    s_del.add_argument("--stdin", action="store_true", help="Read task text from stdin")
    s_del.add_argument("--file", default=None, help="Read task text from UTF-8 file")
    s_del.add_argument("--verbatim-file", default=None, help="File containing original user words verbatim")
    s_del.add_argument("--job", default=None, help="Existing job_id to resume in its native session")
    s_del.add_argument("--repo", default=".", help="Target git repository path (default cwd)")
    s_del.add_argument("--base", default=None, help="Base branch (default current branch)")
    s_del.add_argument("--allow", action="append", default=[], help="Expected path glob (repeatable, soft warning)")
    s_del.add_argument("--model", default=None)
    s_del.add_argument("--effort", default=None)
    s_del.add_argument("--timeout", type=int, default=None)
    s_del.add_argument("--json", action="store_true")
    s_del.set_defaults(func=cmd_delegate)

    s_con = sub.add_parser("consult", help="Parallel read-only blind consultation across vendors")
    s_con.add_argument("vendors", help="Comma-separated vendors, e.g. codex,agy")
    s_con.add_argument("prompt", nargs="?", default=None, help="Question text or '-' to read from stdin")
    s_con.add_argument("--stdin", action="store_true", help="Read question from stdin")
    s_con.add_argument("--file", default=None, help="Read question from UTF-8 file")
    s_con.add_argument("--verbatim-file", default=None, help="File containing original user words verbatim")
    s_con.add_argument("--repo", default=".", help="Target git repository path")
    s_con.add_argument("--files", default="", help="Comma-separated focus file paths")
    s_con.add_argument("--timeout", type=int, default=None)
    s_con.add_argument("--json", action="store_true")
    s_con.set_defaults(func=cmd_consult)

    s_rev = sub.add_parser("review", help="Cross-vendor read-only review of a delegate job")
    s_rev.add_argument("job_id")
    s_rev.add_argument("reviewer", choices=["claude", "codex", "agy"])
    s_rev.add_argument("--instructions", default="")
    s_rev.add_argument("--file", default=None)
    s_rev.add_argument("--model", default=None)
    s_rev.add_argument("--timeout", type=int, default=None)
    s_rev.add_argument("--json", action="store_true")
    s_rev.set_defaults(func=cmd_review)

    s_st = sub.add_parser("status", help="Non-blocking status check")
    s_st.add_argument("job_ids", nargs="*")
    s_st.add_argument("--group", default=None, help="Filter by consult group_id")
    s_st.add_argument("--limit", type=int, default=20)
    s_st.add_argument("--json", action="store_true")
    s_st.set_defaults(func=cmd_status)

    s_wt = sub.add_parser("wait", help="Blocking wait until jobs finish (run in background in controller)")
    grp = s_wt.add_mutually_exclusive_group()
    grp.add_argument("--all", action="store_true", help="Wait until all listed jobs finish (default)")
    grp.add_argument("--any", action="store_true", help="Return as soon as any listed job finishes")
    s_wt.add_argument("job_ids", nargs="+")
    s_wt.add_argument("--timeout", type=float, default=0.0, help="Overall timeout seconds (0 = unlimited)")
    s_wt.add_argument("--json", action="store_true")
    s_wt.set_defaults(func=cmd_wait)

    s_log = sub.add_parser("log", help="Tail live JSONL log of a job")
    s_log.add_argument("job_id")
    s_log.add_argument("--tail", type=int, default=80)
    s_log.set_defaults(func=cmd_log)

    s_diff = sub.add_parser("diff", help="Show diff of a job branch against base")
    s_diff.add_argument("job_id")
    s_diff.add_argument("--json", action="store_true", help="Return structured file/hunk JSON diff")
    s_diff.set_defaults(func=cmd_diff)

    s_mrg = sub.add_parser("merge", help="Preview or merge a completed job branch into clean main repo")
    s_mrg.add_argument("job_id")
    s_mrg.add_argument("--preview", action="store_true", help="Dry-run merge conflict check without touching main")
    s_mrg.add_argument("--ff", action="store_true", help="Allow fast-forward merge")
    s_mrg.add_argument("--cleanup", action="store_true", help="Also clean up native session after merge")
    s_mrg.add_argument("--delete-branch", action="store_true", help="Delete parley/<job> branch after merge")
    s_mrg.set_defaults(func=cmd_merge)

    s_cln = sub.add_parser("cleanup", help="Clean up native vendor session for a finished job")
    s_cln.add_argument("job_id")
    s_cln.set_defaults(func=cmd_cleanup)

    s_can = sub.add_parser("cancel", help="Cancel a queued or running job and kill its process tree")
    s_can.add_argument("job_id")
    s_can.set_defaults(func=cmd_cancel)

    s_unb = sub.add_parser("unblock", help="Resolve a safety-blocked job (discard or apply_patch)")
    s_unb.add_argument("job_id")
    s_unb.add_argument("action", choices=["discard", "apply_patch"])
    s_unb.set_defaults(func=cmd_unblock)

    return p


def _normalize_stdin_dash(raw_argv: list[str]) -> list[str]:
    if not raw_argv:
        return raw_argv
    subcmd = ""
    i = 0
    while i < len(raw_argv):
        tok = raw_argv[i]
        if tok in ("--url", "--token"):
            i += 2
            continue
        if tok.startswith(("--url=", "--token=")):
            i += 1
            continue
        subcmd = tok
        break
    if subcmd not in ("delegate", "consult"):
        return raw_argv

    value_flags = {
        "--url", "--token", "--file", "--verbatim-file", "--job", "--repo", "--base",
        "--allow", "--model", "--effort", "--timeout", "--files",
    }
    out: list[str] = []
    skip_next = False
    for tok in raw_argv:
        if skip_next:
            out.append(tok)
            skip_next = False
            continue
        if tok in value_flags:
            out.append(tok)
            skip_next = True
            continue
        if tok == "-":
            out.append("--stdin")
        else:
            out.append(tok)
    return out


def main(argv: list[str] | None = None) -> int:
    configure_utf8_stdio()
    parser = build_parser()
    raw = list(sys.argv[1:] if argv is None else argv)
    args = parser.parse_args(_normalize_stdin_dash(raw))
    client = LocalClient(args.url, token=args.token)
    return int(args.func(client, args))


if __name__ == "__main__":
    raise SystemExit(main())
