"""Claude Code isolated `CLAUDE_CONFIG_DIR` env-block sync (strictly excluding hooks)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any


def sync_claude_env_block(
    claude_home: Path,
    user_claude_settings: Path | None = None,
) -> dict[str, Any]:
    """Sync ONLY the `env` block from `~/.claude/settings.json` into isolated `claude-home`.

    - Never copies `hooks` (prevents headless turns from firing MicaBar notifications).
    - Never copies OAuth credentials or `.claude.json`.
    """
    src = user_claude_settings or (Path.home() / ".claude" / "settings.json")
    claude_home.mkdir(parents=True, exist_ok=True)
    dst = claude_home / "settings.json"

    src_env: dict[str, Any] | None = None
    if src.is_file():
        try:
            src_data = json.loads(src.read_text(encoding="utf-8-sig"))
            if isinstance(src_data, dict) and isinstance(src_data.get("env"), dict):
                src_env = dict(src_data["env"])
        except Exception:
            src_env = None

    dst_data: dict[str, Any] = {}
    if dst.is_file():
        try:
            loaded = json.loads(dst.read_text(encoding="utf-8-sig"))
            if isinstance(loaded, dict):
                dst_data = loaded
        except Exception:
            dst_data = {}

    changed = False
    if src_env:
        if dst_data.get("env") != src_env:
            dst_data["env"] = src_env
            changed = True
    elif "env" in dst_data:
        dst_data.pop("env", None)
        changed = True

    if dst_data.get("hooks"):
        dst_data["hooks"] = {}
        changed = True

    if changed or not dst.is_file():
        dst.write_text(json.dumps(dst_data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    return {
        "synced_env_keys": sorted(src_env.keys()) if src_env else [],
        "settings_path": str(dst),
        "changed": changed,
    }


def is_claude_home_initialized(claude_home: Path) -> bool:
    """Best-effort check whether isolated `claude-home` has login/credentials or relay env config."""
    if not claude_home.is_dir():
        return False
    for candidate in (".credentials.json", ".claude.json"):
        if (claude_home / candidate).is_file():
            return True
    settings = claude_home / "settings.json"
    if settings.is_file():
        try:
            data = json.loads(settings.read_text(encoding="utf-8-sig"))
            env = data.get("env") if isinstance(data, dict) else None
            if isinstance(env, dict) and any(
                k in env for k in ("ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN")
            ):
                return True
        except Exception:
            pass
    return False
