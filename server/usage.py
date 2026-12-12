"""Read-only Antigravity `agy usage` quota reader (cached) + local Parley token telemetry."""

from __future__ import annotations

import os
import re
import subprocess
import threading
import time
from typing import Any

from server.runners.agy_runner import find_agy_binary
from server.storage import Storage, utc_now_iso

_PCT_RE = re.compile(r"(\d+(?:\.\d+)?)%")


def parse_agy_usage_tsv(raw_text: str) -> list[dict[str, Any]]:
    """Parse tab-separated `agy usage` rows into structured quota entries."""
    items: list[dict[str, Any]] = []
    for line in (raw_text or "").splitlines():
        if not line.strip():
            continue
        parts = [p.strip() for p in line.split("\t")]
        if len(parts) < 3:
            continue
        group, metric, value = parts[0], parts[1], parts[2]
        resets_at = parts[3] if len(parts) >= 4 else ""
        pct: float | None = None
        m = _PCT_RE.search(value)
        if m:
            try:
                pct = float(m.group(1))
            except ValueError:
                pct = None
        items.append(
            {
                "group": group,
                "metric": metric,
                "value": value,
                "remaining_pct": pct,
                "resets_at": resets_at,
            }
        )
    return items


class UsageMonitor:
    """Cached, non-blocking-friendly quota & local token usage collector.

    Strictly never touches Claude/Codex OAuth tokens; only runs official `agy usage`
    for Antigravity quota and aggregates Parley's own SQLite token counters.
    """

    def __init__(self, storage: Storage, cache_ttl_sec: float = 60.0) -> None:
        self.storage = storage
        self.cache_ttl_sec = cache_ttl_sec
        self._lock = threading.Lock()
        self._cached_agy: dict[str, Any] | None = None
        self._cached_at: float = 0.0

    def fetch_agy_usage(self, *, force_refresh: bool = False, timeout_sec: float = 30.0) -> dict[str, Any]:
        with self._lock:
            now = time.monotonic()
            if not force_refresh and self._cached_agy is not None and (now - self._cached_at) < self.cache_ttl_sec:
                return dict(self._cached_agy)

        exe = find_agy_binary()
        if not exe:
            res_obj: dict[str, Any] = {
                "available": False,
                "fetched_at": utc_now_iso(),
                "quotas": [],
                "raw": "",
                "error": "agy binary not found",
            }
        else:
            env = os.environ.copy()
            env["NO_PROXY"] = "127.0.0.1,localhost,::1"
            env["no_proxy"] = "127.0.0.1,localhost,::1"
            try:
                proc = subprocess.run(
                    [exe, "usage"],
                    env=env,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=timeout_sec,
                )
                raw = proc.stdout.strip()
                quotas = parse_agy_usage_tsv(raw)
                res_obj = {
                    "available": proc.returncode == 0,
                    "fetched_at": utc_now_iso(),
                    "quotas": quotas,
                    "raw": raw,
                    "error": "" if proc.returncode == 0 else (proc.stderr.strip() or raw or f"exit {proc.returncode}"),
                }
            except subprocess.TimeoutExpired:
                res_obj = {
                    "available": False,
                    "fetched_at": utc_now_iso(),
                    "quotas": [],
                    "raw": "",
                    "error": f"agy usage timed out after {timeout_sec}s",
                }
            except Exception as exc:
                res_obj = {
                    "available": False,
                    "fetched_at": utc_now_iso(),
                    "quotas": [],
                    "raw": "",
                    "error": str(exc),
                }

        with self._lock:
            self._cached_agy = dict(res_obj)
            self._cached_at = time.monotonic()
        return res_obj

    def snapshot(self, *, force_refresh: bool = False, repo_path: str | None = None) -> dict[str, Any]:
        return {
            "agy": self.fetch_agy_usage(force_refresh=force_refresh),
            "local_stats": self.storage.vendor_stats(repo_path=repo_path),
            "note": (
                "Claude Code and Codex quotas are never probed via OAuth scraping; "
                "local_stats tracks all tokens and cache hits recorded by Parley."
            ),
        }
