"""Pydantic schemas and headless structured JSON output contracts for Parley."""

from __future__ import annotations

from typing import Any, Literal

from pydantic import BaseModel, Field

Vendor = Literal["claude", "codex", "agy"]
JobKind = Literal["delegate", "consult", "review"]
JobStatus = Literal[
    "queued",
    "running",
    "awaiting_review",
    "completed",
    "blocked",
    "failed",
    "merged",
    "cancelled",
]

TERMINAL_STATUSES: set[str] = {
    "awaiting_review",
    "completed",
    "blocked",
    "failed",
    "merged",
    "cancelled",
}

DELEGATE_RESULT_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "status": {"type": "string", "enum": ["done", "blocked", "needs_input"]},
        "summary": {"type": "string"},
        "changed_files": {"type": "array", "items": {"type": "string"}},
        "questions": {"type": "array", "items": {"type": "string"}},
        "notes": {"type": "string"},
    },
    "required": ["status", "summary", "changed_files", "questions", "notes"],
    "additionalProperties": False,
}

CONSULT_RESULT_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "stance": {"type": "string"},
        "proposal": {"type": "string"},
        "risks": {"type": "array", "items": {"type": "string"}},
        "files_checked": {"type": "array", "items": {"type": "string"}},
    },
    "required": ["stance", "proposal", "risks", "files_checked"],
    "additionalProperties": False,
}

REVIEW_RESULT_SCHEMA: dict[str, Any] = {
    "type": "object",
    "properties": {
        "verdict": {"type": "string", "enum": ["approve", "request_changes"]},
        "summary": {"type": "string"},
        "findings": {
            "type": "array",
            "items": {
                "type": "object",
                "properties": {
                    "severity": {"type": "string", "enum": ["blocker", "warning", "nit"]},
                    "file": {"type": "string"},
                    "line": {"type": "integer"},
                    "issue": {"type": "string"},
                    "suggestion": {"type": "string"},
                },
                "required": ["severity", "file", "line", "issue", "suggestion"],
                "additionalProperties": False,
            },
        },
    },
    "required": ["verdict", "summary", "findings"],
    "additionalProperties": False,
}


# --- API Request Models ---


class RepoRegisterRequest(BaseModel):
    path: str = Field(..., min_length=1)
    name: str = ""


class RepoConfigUpdateRequest(BaseModel):
    test_cmd: str = ""
    bootstrap_files: list[str] = Field(default_factory=lambda: [".env.test"])
    max_deleted_files: int = Field(default=15, ge=1, le=5000)
    max_file_size_mb: float = Field(default=5.0, ge=0.1, le=500.0)
    lockfiles: list[str] = Field(
        default_factory=lambda: [
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "uv.lock",
            "poetry.lock",
            "Cargo.lock",
        ]
    )
    install_cmds: dict[str, str] = Field(default_factory=dict)
    review_extra_allowed_cmds: list[str] = Field(default_factory=list)
    vendor_models: dict[str, dict[str, str]] = Field(default_factory=dict)
    turn_timeout_sec: int = Field(default=600, ge=30, le=7200)
    readonly_timeout_sec: int = Field(default=240, ge=30, le=3600)
    codex_cold_reset_minutes: float = Field(default=10.0, ge=1.0, le=120.0)
    codex_cold_reset_tokens: int = Field(default=40000, ge=1000, le=500000)


class GlobalSettingsUpdateRequest(BaseModel):
    vendor_ports: dict[str, int] | None = None
    vendor_models: dict[str, dict[str, str]] | None = None
    routing_table: list[dict[str, str]] | None = None


class DelegateRequest(BaseModel):
    vendor: Vendor
    repo_path: str
    task: str = Field(..., min_length=1)
    user_verbatim: str = ""
    job_id: str | None = None
    base_branch: str | None = None
    allowed_paths: list[str] = Field(default_factory=list)
    model: str | None = None
    effort: str | None = None
    timeout_sec: int | None = None


class ConsultRequest(BaseModel):
    vendors: list[Vendor] = Field(..., min_length=1)
    repo_path: str
    question: str = Field(..., min_length=1)
    user_verbatim: str = ""
    files: list[str] = Field(default_factory=list)
    model_overrides: dict[str, str] = Field(default_factory=dict)
    timeout_sec: int | None = None


class ReviewRequest(BaseModel):
    target_job_id: str
    reviewer: Vendor
    instructions: str = ""
    model: str | None = None
    timeout_sec: int | None = None


class MergeRequest(BaseModel):
    no_ff: bool = True
    cleanup_session: bool = False
    delete_branch: bool = False


class UnblockRequest(BaseModel):
    action: Literal["discard", "apply_patch"] = "discard"


class SlotClearQuarantineRequest(BaseModel):
    repo_path: str
    vendor: Vendor


class WaitRequest(BaseModel):
    job_ids: list[str] = Field(..., min_length=1)
    mode: Literal["all", "any"] = "all"
    timeout_sec: float = 25.0
