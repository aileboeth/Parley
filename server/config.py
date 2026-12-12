"""Configuration, `PARLEY_HOME` layout, global settings, and per-repo `.parley.toml` I/O."""

from __future__ import annotations

import hashlib
import json
import os
import re
import tomllib
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

DEFAULT_HOST = "127.0.0.1"
DEFAULT_PORT = 8766
DEFAULT_PARLEY_HOME = Path(r"D:\agent\parley") if os.name == "nt" else Path.home() / ".parley"

DEFAULT_VENDOR_PORTS: dict[str, int] = {
    "claude": 18100,
    "codex": 18200,
    "agy": 18300,
}

DEFAULT_LOCKFILES: list[str] = [
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "uv.lock",
    "poetry.lock",
    "Cargo.lock",
]

DEFAULT_BOOTSTRAP_FILES: list[str] = [
    ".env.test",
]

DEFAULT_ROUTING_TABLE: list[dict[str, str]] = [
    {"task_type": "frontend_ui", "label": "Frontend / UI / Polish", "vendor": "claude"},
    {"task_type": "backend_cli_tests", "label": "Backend / CLI / Tests", "vendor": "codex"},
    {"task_type": "exploration_qa", "label": "Exploration / Browser QA", "vendor": "agy"},
]


def repo_slug(repo_path: Path) -> str:
    """Deterministic short, Windows-safe slug for a repository path."""
    resolved = str(repo_path.resolve())
    base = re.sub(r"[^A-Za-z0-9._-]+", "-", repo_path.resolve().name).strip("-") or "repo"
    base = base[:24]
    digest = hashlib.sha1(resolved.lower().encode("utf-8")).hexdigest()[:8]
    return f"{base}-{digest}"


def _toml_str(val: str) -> str:
    return json.dumps(val, ensure_ascii=False)


def _toml_str_list(items: list[str]) -> str:
    return "[" + ", ".join(_toml_str(x) for x in items) + "]"


@dataclass(slots=True)
class RepoConfig:
    """Per-repository configuration stored in `<repo>/.parley.toml`."""

    test_cmd: str = ""
    bootstrap_files: list[str] = field(default_factory=lambda: list(DEFAULT_BOOTSTRAP_FILES))
    max_deleted_files: int = 15
    max_file_size_mb: float = 5.0
    lockfiles: list[str] = field(default_factory=lambda: list(DEFAULT_LOCKFILES))
    install_cmds: dict[str, str] = field(default_factory=dict)
    review_extra_allowed_cmds: list[str] = field(default_factory=list)
    vendor_models: dict[str, dict[str, str]] = field(default_factory=dict)
    turn_timeout_sec: int = 600
    readonly_timeout_sec: int = 240
    codex_cold_reset_minutes: float = 10.0
    codex_cold_reset_tokens: int = 40000

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    def to_toml(self) -> str:
        lines = [
            "[parley]",
            f"test_cmd = {_toml_str(self.test_cmd)}",
            f"bootstrap_files = {_toml_str_list(self.bootstrap_files)}",
            f"max_deleted_files = {int(self.max_deleted_files)}",
            f"max_file_size_mb = {float(self.max_file_size_mb)}",
            f"lockfiles = {_toml_str_list(self.lockfiles)}",
            f"review_extra_allowed_cmds = {_toml_str_list(self.review_extra_allowed_cmds)}",
            f"turn_timeout_sec = {int(self.turn_timeout_sec)}",
            f"readonly_timeout_sec = {int(self.readonly_timeout_sec)}",
            f"codex_cold_reset_minutes = {float(self.codex_cold_reset_minutes)}",
            f"codex_cold_reset_tokens = {int(self.codex_cold_reset_tokens)}",
        ]
        if self.install_cmds:
            lines.append("")
            lines.append("[parley.install_cmds]")
            for k, v in sorted(self.install_cmds.items()):
                lines.append(f"{_toml_str(k)} = {_toml_str(v)}")
        for vendor, opts in sorted(self.vendor_models.items()):
            clean_opts = {k: v for k, v in opts.items() if str(v).strip()}
            if not clean_opts:
                continue
            lines.append("")
            lines.append(f"[parley.vendor_models.{vendor}]")
            for k, v in sorted(clean_opts.items()):
                lines.append(f"{k} = {_toml_str(str(v))}")
        return "\n".join(lines) + "\n"

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> RepoConfig:
        sec = data.get("parley", data)
        if not isinstance(sec, dict):
            sec = {}

        def _str(key: str, default: str) -> str:
            v = sec.get(key, default)
            return str(v).strip() if v is not None else default

        def _int(key: str, default: int) -> int:
            try:
                return int(sec.get(key, default))
            except Exception:
                return default

        def _float(key: str, default: float) -> float:
            try:
                return float(sec.get(key, default))
            except Exception:
                return default

        def _str_list(key: str, default: list[str]) -> list[str]:
            v = sec.get(key)
            if isinstance(v, list):
                return [str(x).strip() for x in v if str(x).strip()]
            return list(default)

        install_cmds: dict[str, str] = {}
        raw_ic = sec.get("install_cmds")
        if isinstance(raw_ic, dict):
            for k, v in raw_ic.items():
                if str(k).strip() and str(v).strip():
                    install_cmds[str(k).strip()] = str(v).strip()

        vendor_models: dict[str, dict[str, str]] = {}
        raw_vm = sec.get("vendor_models")
        if isinstance(raw_vm, dict):
            for vendor, opts in raw_vm.items():
                if isinstance(opts, dict):
                    vendor_models[str(vendor).strip()] = {
                        str(k): str(v).strip() for k, v in opts.items() if v is not None and str(v).strip()
                    }

        return cls(
            test_cmd=_str("test_cmd", ""),
            bootstrap_files=_str_list("bootstrap_files", DEFAULT_BOOTSTRAP_FILES),
            max_deleted_files=max(1, _int("max_deleted_files", 15)),
            max_file_size_mb=max(0.1, _float("max_file_size_mb", 5.0)),
            lockfiles=_str_list("lockfiles", DEFAULT_LOCKFILES),
            install_cmds=install_cmds,
            review_extra_allowed_cmds=_str_list("review_extra_allowed_cmds", []),
            vendor_models=vendor_models,
            turn_timeout_sec=max(30, _int("turn_timeout_sec", 600)),
            readonly_timeout_sec=max(30, _int("readonly_timeout_sec", 240)),
            codex_cold_reset_minutes=max(1.0, _float("codex_cold_reset_minutes", 10.0)),
            codex_cold_reset_tokens=max(1000, _int("codex_cold_reset_tokens", 40000)),
        )

    @classmethod
    def load(cls, repo_path: Path) -> RepoConfig:
        cfg_file = repo_path / ".parley.toml"
        if not cfg_file.is_file():
            return cls()
        try:
            raw = tomllib.loads(cfg_file.read_text(encoding="utf-8-sig"))
        except Exception:
            return cls()
        return cls.from_dict(raw) if isinstance(raw, dict) else cls()

    def save(self, repo_path: Path) -> Path:
        cfg_file = repo_path / ".parley.toml"
        cfg_file.write_text(self.to_toml(), encoding="utf-8", newline="\n")
        return cfg_file


@dataclass(slots=True)
class ServerConfig:
    """Global daemon configuration rooted at `PARLEY_HOME` (default `D:\\agent\\parley`)."""

    parley_home: Path = field(
        default_factory=lambda: Path(os.environ.get("PARLEY_HOME", str(DEFAULT_PARLEY_HOME)))
    )
    host: str = field(default_factory=lambda: os.environ.get("PARLEY_HOST", DEFAULT_HOST))
    port: int = field(default_factory=lambda: int(os.environ.get("PARLEY_PORT", str(DEFAULT_PORT))))
    api_token: str = field(default_factory=lambda: os.environ.get("PARLEY_TOKEN", "").strip())
    allow_shutdown: bool = False
    vendor_ports: dict[str, int] = field(default_factory=lambda: dict(DEFAULT_VENDOR_PORTS))
    default_vendor_models: dict[str, dict[str, str]] = field(default_factory=dict)
    routing_table: list[dict[str, str]] = field(
        default_factory=lambda: [dict(item) for item in DEFAULT_ROUTING_TABLE]
    )

    @property
    def data_dir(self) -> Path:
        return self.parley_home / "data"

    @property
    def db_path(self) -> Path:
        return self.data_dir / "parley.db"

    @property
    def jobs_dir(self) -> Path:
        return self.data_dir / "jobs"

    @property
    def worktrees_dir(self) -> Path:
        return self.parley_home / "worktrees"

    @property
    def hooks_dir(self) -> Path:
        return self.parley_home / "hooks"

    @property
    def claude_home(self) -> Path:
        return self.parley_home / "claude-home"

    @property
    def schemas_dir(self) -> Path:
        return self.parley_home / "schemas"

    @property
    def global_config_path(self) -> Path:
        return self.parley_home / "config.toml"

    def ensure_dirs(self) -> None:
        for d in (
            self.parley_home,
            self.data_dir,
            self.jobs_dir,
            self.worktrees_dir,
            self.hooks_dir,
            self.claude_home,
            self.schemas_dir,
        ):
            d.mkdir(parents=True, exist_ok=True)

    def load_global_overrides(self) -> None:
        """Load optional user-level `D:\\agent\\parley\\config.toml` overrides."""
        if not self.global_config_path.is_file():
            return
        try:
            raw: dict[str, Any] = tomllib.loads(
                self.global_config_path.read_text(encoding="utf-8-sig")
            )
        except Exception:
            return
        vm = raw.get("vendor_models")
        if isinstance(vm, dict):
            self.default_vendor_models = {}
            for vendor, opts in vm.items():
                if isinstance(opts, dict):
                    self.default_vendor_models[str(vendor)] = {
                        str(k): str(v).strip() for k, v in opts.items() if v is not None and str(v).strip()
                    }
        vp = raw.get("vendor_ports")
        if isinstance(vp, dict):
            for vendor, port in vp.items():
                try:
                    self.vendor_ports[str(vendor)] = int(port)
                except Exception:
                    pass
        rt = raw.get("routing_table")
        if isinstance(rt, list) and rt:
            cleaned: list[dict[str, str]] = []
            for item in rt:
                if isinstance(item, dict) and item.get("task_type") and item.get("vendor"):
                    cleaned.append(
                        {
                            "task_type": str(item["task_type"]).strip(),
                            "label": str(item.get("label", item["task_type"])).strip(),
                            "vendor": str(item["vendor"]).strip(),
                        }
                    )
            if cleaned:
                self.routing_table = cleaned

    def save_global_overrides(self) -> Path:
        """Persist editable global settings (vendor_models, vendor_ports, routing_table) to config.toml."""
        self.ensure_dirs()
        lines: list[str] = ["# Parley global configuration"]
        lines.append("")
        lines.append("[vendor_ports]")
        for v, port in sorted(self.vendor_ports.items()):
            lines.append(f"{v} = {int(port)}")

        for v, opts in sorted(self.default_vendor_models.items()):
            clean_opts = {k: val for k, val in opts.items() if str(val).strip()}
            if not clean_opts:
                continue
            lines.append("")
            lines.append(f"[vendor_models.{v}]")
            for k, val in sorted(clean_opts.items()):
                lines.append(f"{k} = {_toml_str(str(val))}")

        for item in self.routing_table:
            lines.append("")
            lines.append("[[routing_table]]")
            lines.append(f"task_type = {_toml_str(item['task_type'])}")
            lines.append(f"label = {_toml_str(item.get('label', item['task_type']))}")
            lines.append(f"vendor = {_toml_str(item['vendor'])}")

        self.global_config_path.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
        return self.global_config_path

    def settings_snapshot(self) -> dict[str, Any]:
        return {
            "parley_home": str(self.parley_home),
            "host": self.host,
            "port": self.port,
            "vendor_ports": dict(self.vendor_ports),
            "vendor_models": {k: dict(v) for k, v in self.default_vendor_models.items()},
            "routing_table": [dict(r) for r in self.routing_table],
        }

    def port_for_vendor(self, vendor: str) -> int:
        return self.vendor_ports.get(vendor, 18400)
