//! Strongly-typed domain models, requests, responses, and JSON output schemas.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{ArbiterConfigUpdate, ArbiterConfigView, RepoConfig};
use crate::error::ParleyError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Claude,
    Codex,
    Agy,
}

impl Vendor {
    pub const ALL: [Vendor; 3] = [Vendor::Claude, Vendor::Codex, Vendor::Agy];

    pub fn as_str(&self) -> &'static str {
        match self {
            Vendor::Claude => "claude",
            Vendor::Codex => "codex",
            Vendor::Agy => "agy",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Vendor::Claude => "Claude Code",
            Vendor::Codex => "Codex CLI",
            Vendor::Agy => "Antigravity",
        }
    }
}

impl fmt::Display for Vendor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Vendor {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" => Ok(Vendor::Claude),
            "codex" => Ok(Vendor::Codex),
            "agy" | "antigravity" => Ok(Vendor::Agy),
            other => Err(ParleyError::InvalidInput(format!(
                "Unknown vendor `{other}` (expected: claude, codex, agy)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Delegate,
    Consult,
    Review,
}

impl JobKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobKind::Delegate => "delegate",
            JobKind::Consult => "consult",
            JobKind::Review => "review",
        }
    }
}

impl fmt::Display for JobKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobKind {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "delegate" => Ok(JobKind::Delegate),
            "consult" => Ok(JobKind::Consult),
            "review" => Ok(JobKind::Review),
            other => Err(ParleyError::InvalidInput(format!("Unknown job kind `{other}`"))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    AwaitingReview,
    Completed,
    Blocked,
    Failed,
    Merged,
    Cancelled,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::AwaitingReview => "awaiting_review",
            JobStatus::Completed => "completed",
            JobStatus::Blocked => "blocked",
            JobStatus::Failed => "failed",
            JobStatus::Merged => "merged",
            JobStatus::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobStatus::AwaitingReview
                | JobStatus::Completed
                | JobStatus::Blocked
                | JobStatus::Failed
                | JobStatus::Merged
                | JobStatus::Cancelled
        )
    }

    pub fn is_active(&self) -> bool {
        matches!(self, JobStatus::Queued | JobStatus::Running)
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for JobStatus {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "queued" => Ok(JobStatus::Queued),
            "running" => Ok(JobStatus::Running),
            "awaiting_review" => Ok(JobStatus::AwaitingReview),
            "completed" => Ok(JobStatus::Completed),
            "blocked" => Ok(JobStatus::Blocked),
            "failed" => Ok(JobStatus::Failed),
            "merged" => Ok(JobStatus::Merged),
            "cancelled" => Ok(JobStatus::Cancelled),
            other => Err(ParleyError::InvalidInput(format!("Unknown job status `{other}`"))),
        }
    }
}

pub fn delegate_result_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {"type": "string", "enum": ["done", "blocked", "needs_input"]},
            "summary": {"type": "string"},
            "changed_files": {"type": "array", "items": {"type": "string"}},
            "questions": {"type": "array", "items": {"type": "string"}},
            "notes": {"type": "string"}
        },
        "required": ["status", "summary", "changed_files", "questions", "notes"],
        "additionalProperties": false
    })
}

pub fn consult_result_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "stance": {"type": "string"},
            "proposal": {"type": "string"},
            "risks": {"type": "array", "items": {"type": "string"}},
            "files_checked": {"type": "array", "items": {"type": "string"}}
        },
        "required": ["stance", "proposal", "risks", "files_checked"],
        "additionalProperties": false
    })
}

pub fn review_result_schema() -> Value {
    json!({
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
                        "suggestion": {"type": "string"}
                    },
                    "required": ["severity", "file", "line", "issue", "suggestion"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["verdict", "summary", "findings"],
        "additionalProperties": false
    })
}

// --- Settings & Diagnostics ---

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingRule {
    pub task_type: String,
    #[serde(default)]
    pub label: String,
    pub vendor: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeWritePermission {
    #[default]
    SafeWrite,
    EditsOnly,
    FullAccess,
}

impl ClaudeWritePermission {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClaudeWritePermission::SafeWrite => "safe_write",
            ClaudeWritePermission::EditsOnly => "edits_only",
            ClaudeWritePermission::FullAccess => "full_access",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "edits_only" | "edits-only" | "edits" => ClaudeWritePermission::EditsOnly,
            "full_access" | "full-access" | "full" => ClaudeWritePermission::FullAccess,
            _ => ClaudeWritePermission::SafeWrite,
        }
    }
}

impl fmt::Display for ClaudeWritePermission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsSnapshot {
    pub parley_home: String,
    pub vendor_ports: BTreeMap<String, u16>,
    pub vendor_models: BTreeMap<String, BTreeMap<String, String>>,
    pub routing_table: Vec<RoutingRule>,
    pub global_hotkey: String,
    pub minimize_to_tray: bool,
    #[serde(default = "default_true")]
    pub notify_on_complete: bool,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    /// Fixed HTTP proxy for all of Parley's traffic; empty follows the system.
    #[serde(default)]
    pub network_proxy: String,
    #[serde(default = "default_true")]
    pub isolate_codex_home: bool,
    #[serde(default)]
    pub isolate_claude_home: bool,
    #[serde(default = "default_agy_window")]
    pub agy_context_window_tokens: u64,
    #[serde(default = "default_agy_ratio")]
    pub agy_auto_rollover_ratio: f32,
    #[serde(default = "default_events_cap")]
    pub events_max_rows: usize,
    #[serde(default = "default_spill_days")]
    pub spill_ttl_days: u64,
    #[serde(default = "default_true")]
    pub direct_auto_undo_commits: bool,
    #[serde(default)]
    pub claude_write_permission: ClaudeWritePermission,
    #[serde(default = "default_true")]
    pub claude_load_project_instructions: bool,
    #[serde(default = "default_idle_timeout_sec")]
    pub idle_timeout_sec: u64,
    #[serde(default)]
    pub max_turn_timeout_sec: u64,
    #[serde(default = "default_claude_autocompact_tokens")]
    pub claude_autocompact_tokens: u64,
    #[serde(default = "default_true")]
    pub claude_inherit_user_mcp_and_skills: bool,
    #[serde(default = "crate::config::default_claude_execution_mode")]
    pub claude_execution_mode: crate::config::ClaudeExecutionMode,
    #[serde(default = "crate::config::default_claude_auto_relay_max_rounds")]
    pub claude_auto_relay_max_rounds: u32,
    #[serde(default)]
    pub arbiter: ArbiterConfigView,
}

fn default_agy_window() -> u64 {
    512_000
}

fn default_claude_autocompact_tokens() -> u64 {
    0
}

fn default_agy_ratio() -> f32 {
    0.0
}

fn default_events_cap() -> usize {
    20_000
}

fn default_spill_days() -> u64 {
    14
}

fn default_idle_timeout_sec() -> u64 {
    600
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GlobalSettingsUpdate {
    pub vendor_ports: Option<BTreeMap<String, u16>>,
    pub vendor_models: Option<BTreeMap<String, BTreeMap<String, String>>>,
    pub routing_table: Option<Vec<RoutingRule>>,
    pub global_hotkey: Option<String>,
    pub minimize_to_tray: Option<bool>,
    #[serde(default)]
    pub notify_on_complete: Option<bool>,
    #[serde(default)]
    pub auto_check_updates: Option<bool>,
    /// A port, `host:port` or `http://host:port`; empty follows the system.
    #[serde(default)]
    pub network_proxy: Option<String>,
    #[serde(default)]
    pub isolate_codex_home: Option<bool>,
    #[serde(default)]
    pub isolate_claude_home: Option<bool>,
    #[serde(default)]
    pub agy_context_window_tokens: Option<u64>,
    #[serde(default)]
    pub agy_auto_rollover_ratio: Option<f32>,
    #[serde(default)]
    pub events_max_rows: Option<usize>,
    #[serde(default)]
    pub spill_ttl_days: Option<u64>,
    #[serde(default)]
    pub direct_auto_undo_commits: Option<bool>,
    #[serde(default)]
    pub claude_write_permission: Option<ClaudeWritePermission>,
    #[serde(default)]
    pub claude_load_project_instructions: Option<bool>,
    #[serde(default)]
    pub idle_timeout_sec: Option<u64>,
    #[serde(default)]
    pub max_turn_timeout_sec: Option<u64>,
    #[serde(default)]
    pub claude_autocompact_tokens: Option<u64>,
    #[serde(default)]
    pub claude_inherit_user_mcp_and_skills: Option<bool>,
    #[serde(default)]
    pub claude_execution_mode: Option<crate::config::ClaudeExecutionMode>,
    #[serde(default)]
    pub claude_auto_relay_max_rounds: Option<u32>,
    #[serde(default)]
    pub arbiter: Option<ArbiterConfigUpdate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub ok: bool,
    pub version: String,
    #[serde(default)]
    pub repository: String,
    pub pid: u32,
    pub parley_home: String,
    pub head_seq: i64,
    pub active_jobs: usize,
    pub total_jobs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaudeEnvSyncReport {
    pub synced_env_keys: Vec<String>,
    pub settings_path: String,
    pub changed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VendorDiagnostic {
    pub vendor: Vendor,
    pub available: bool,
    pub binary: String,
    pub hint: String,
    #[serde(default)]
    pub claude_home: Option<String>,
    #[serde(default)]
    pub auth_initialized: Option<bool>,
    #[serde(default)]
    pub login_command: Option<String>,
    #[serde(default)]
    pub uses_user_config_toml: Option<bool>,
    #[serde(default)]
    pub configured_model: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model_reasoning_effort: Option<String>,
    #[serde(default)]
    pub isolated_from_ide: Option<bool>,
    #[serde(default)]
    pub auth_method: Option<String>,
    #[serde(default)]
    pub plan_tier: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyEnvSnapshot {
    #[serde(rename = "HTTP_PROXY")]
    pub http_proxy: String,
    #[serde(rename = "HTTPS_PROXY")]
    pub https_proxy: String,
    #[serde(rename = "NO_PROXY")]
    pub no_proxy: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub parley_home: String,
    pub hooks_pre_push: String,
    pub claude_env_sync: ClaudeEnvSyncReport,
    pub proxy_env: ProxyEnvSnapshot,
    pub vendors: BTreeMap<String, VendorDiagnostic>,
    pub slots: Vec<WorktreeSlot>,
    pub routing_table: Vec<RoutingRule>,
}

// --- Repositories ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoRecord {
    pub repo_id: String,
    pub name: String,
    pub path: String,
    pub created_at: String,
    pub last_used_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoLiveState {
    pub path: String,
    pub current_branch: String,
    pub head_sha: String,
    pub is_dirty: bool,
    pub dirty_files: Vec<String>,
    pub dirty_count: usize,
    pub parley_branches: Vec<String>,
    pub has_parley_toml: bool,
    pub slots: Vec<WorktreeSlot>,
    #[serde(default)]
    pub is_git_repo: bool,
    #[serde(default)]
    pub has_commits: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoDetail {
    pub repo_id: String,
    pub name: String,
    pub path: String,
    pub created_at: String,
    pub last_used_at: String,
    pub exists: bool,
    pub live: Option<RepoLiveState>,
    pub config: Option<RepoConfig>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoFilesResult {
    pub repo_id: String,
    pub path: String,
    pub files: Vec<String>,
    pub count: usize,
}

// --- Worktree Slots ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeSlot {
    pub repo_path: String,
    pub vendor: String,
    pub worktree_path: String,
    pub port: u16,
    pub lockfile_hashes: BTreeMap<String, String>,
    pub quarantined: bool,
    pub quarantine_job_id: String,
    pub quarantine_reason: String,
    pub updated_at: String,
}

// --- Jobs & Turns ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub group_id: String,
    pub kind: JobKind,
    pub vendor: Vendor,
    pub repo_path: String,
    pub base_branch: String,
    pub branch_name: String,
    pub worktree_path: String,
    pub target_job_id: String,
    pub status: JobStatus,
    pub prompt: String,
    pub user_verbatim: String,
    pub allowed_paths: Vec<String>,
    pub files: Vec<String>,
    pub native_session_id: String,
    pub turn_count: i64,
    pub summary: String,
    pub raw_text: String,
    pub structured: Option<Value>,
    pub diff_stat: String,
    pub test_output: String,
    pub test_exit_code: Option<i32>,
    pub warnings: Vec<String>,
    pub blocked_reason: String,
    pub blocked_patch_path: String,
    pub error: String,
    pub created_at: String,
    pub updated_at: String,
    pub last_active_at: String,
    pub total_input_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_output_tokens: i64,
    pub session_cleaned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobTurn {
    pub id: i64,
    pub job_id: String,
    pub turn_no: i64,
    pub prompt: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub commit_sha: String,
    pub is_wip: bool,
    pub log_path: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_sec: f64,
    pub input_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
    pub raw_text: String,
    pub structured: Option<Value>,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedLogEntry {
    pub raw: String,
    pub parsed: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDetail {
    #[serde(flatten)]
    pub job: JobRecord,
    pub turns: Vec<JobTurn>,
    pub reviews: Vec<JobRecord>,
    pub log_tail: Vec<ParsedLogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLogSnapshot {
    pub job_id: String,
    pub vendor: Vendor,
    pub status: JobStatus,
    pub lines: Vec<String>,
    pub parsed_lines: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsultGroup {
    pub group_id: String,
    pub created_at: String,
    pub updated_at: String,
    pub repo_path: String,
    pub prompt: String,
    pub user_verbatim: String,
    pub vendor_count: i64,
    pub jobs: Vec<JobRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsultSubmitResult {
    pub group_id: String,
    pub job_ids: Vec<String>,
    pub jobs: Vec<JobRecord>,
}

// --- Dispatch Requests ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegateRequest {
    pub vendor: Vendor,
    pub repo_path: String,
    pub task: String,
    #[serde(default)]
    pub user_verbatim: String,
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub allowed_paths: Vec<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsultRequest {
    pub vendors: Vec<Vendor>,
    pub repo_path: String,
    pub question: String,
    #[serde(default)]
    pub user_verbatim: String,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub model_overrides: BTreeMap<String, String>,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewRequest {
    pub target_job_id: String,
    pub reviewer: Vendor,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WaitMode {
    All,
    Any,
}

impl Default for WaitMode {
    fn default() -> Self {
        WaitMode::All
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitRequest {
    pub job_ids: Vec<String>,
    #[serde(default)]
    pub mode: WaitMode,
    #[serde(default = "default_wait_timeout")]
    pub timeout_sec: f64,
}

fn default_wait_timeout() -> f64 {
    25.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WaitResult {
    pub done: bool,
    pub mode: WaitMode,
    pub jobs: Vec<JobRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRequest {
    #[serde(default = "default_true")]
    pub no_ff: bool,
    #[serde(default)]
    pub cleanup_session: bool,
    #[serde(default)]
    pub delete_branch: bool,
}

fn default_true() -> bool {
    true
}

impl Default for MergeRequest {
    fn default() -> Self {
        Self {
            no_ff: true,
            cleanup_session: false,
            delete_branch: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergePreview {
    /// Branch currently checked out in the main repository (the merge would land here).
    pub target_branch: String,
    pub branch_name: String,
    /// Branch the job was started from.
    #[serde(default)]
    pub base_branch: String,
    /// False when the main repository has a different branch checked out than `base_branch`.
    #[serde(default = "default_true")]
    pub on_base_branch: bool,
    pub main_is_clean: bool,
    pub dirty_files: Vec<String>,
    pub has_conflicts: bool,
    pub conflict_files: Vec<String>,
    pub can_merge: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeResult {
    pub merged: bool,
    pub merge_commit: String,
    pub branch: String,
    /// True when `delete_branch` was requested and the job branch is gone.
    #[serde(default)]
    pub branch_deleted: bool,
    /// Non-fatal problems after a successful merge (e.g. the branch could not be deleted).
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub cleanup: Option<CleanupResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupResult {
    pub cleaned: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub removed: Vec<String>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnblockAction {
    Discard,
    ApplyPatch,
}

impl FromStr for UnblockAction {
    type Err = ParleyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "discard" => Ok(UnblockAction::Discard),
            "apply_patch" => Ok(UnblockAction::ApplyPatch),
            other => Err(ParleyError::InvalidInput(format!(
                "Invalid unblock action `{other}` (expected: discard, apply_patch)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobFilter {
    pub ids: Option<Vec<String>>,
    pub group_id: Option<String>,
    pub repo_path: Option<String>,
    pub kind: Option<JobKind>,
    pub status: Option<JobStatus>,
    pub target_job_id: Option<String>,
    pub limit: Option<usize>,
}

// --- Structured Diff ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffLineKind {
    Ctx,
    Add,
    Del,
    Meta,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_no: Option<usize>,
    pub new_no: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub old_path: String,
    pub status: String,
    pub is_binary: bool,
    pub additions: usize,
    pub deletions: usize,
    pub truncated: bool,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StructuredDiff {
    pub base_branch: String,
    pub target_ref: String,
    pub truncated: bool,
    pub total_files: usize,
    pub total_additions: usize,
    pub total_deletions: usize,
    pub files: Vec<DiffFile>,
}

// --- Events ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParleyEvent {
    /// Positive monotonically increasing SQLite sequence for durable milestones,
    /// or `None` for high-frequency live log lines.
    pub seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_seq: Option<u64>,
    pub ts: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub job_id: String,
    pub payload: Value,
}

// --- Usage & Telemetry ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyQuotaRow {
    pub group: String,
    pub metric: String,
    pub value: String,
    pub remaining_pct: Option<f64>,
    pub resets_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgyUsageSnapshot {
    pub available: bool,
    pub fetched_at: String,
    pub quotas: Vec<AgyQuotaRow>,
    pub raw: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VendorStats {
    pub vendor: String,
    pub total_jobs: usize,
    pub delegate_jobs: usize,
    pub consult_jobs: usize,
    pub review_jobs: usize,
    pub merged_jobs: usize,
    pub blocked_jobs: usize,
    pub failed_jobs: usize,
    pub tests_passed: usize,
    pub tests_failed: usize,
    pub total_input_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_output_tokens: i64,
    pub cache_hit_ratio: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub total_jobs: usize,
    pub vendors: BTreeMap<String, VendorStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// Human-readable window label (e.g. "5h", "weekly", "weekly (Opus)").
    pub label: String,
    /// Remaining quota percentage in `0.0..=100.0`.
    pub remaining_pct: f64,
    /// Optional ISO-8601 reset timestamp.
    #[serde(default)]
    pub resets_at: String,
    /// Optional pool/group label.
    #[serde(default)]
    pub group: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VendorQuotaSnapshot {
    pub available: bool,
    /// `"ok"` | `"pending"` | `"custom_provider"` | `"unavailable"` | `"error"`
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub plan: String,
    #[serde(default)]
    pub fetched_at: String,
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub error: String,
}

/// Room paused because Claude reached the configured auto-relay round cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRelayCapPauseState {
    pub room_id: String,
    pub rounds: u32,
    pub cap: u32,
    pub write: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub agy: AgyUsageSnapshot,
    #[serde(default)]
    pub claude: VendorQuotaSnapshot,
    #[serde(default)]
    pub codex: VendorQuotaSnapshot,
    pub local_stats: StatsSnapshot,
    pub note: String,
}

// --- Workspace Health & Recovery ---

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PausedGitOp {
    /// "merge" | "rebase" | "cherry-pick" | "revert"
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrokenSlotInfo {
    pub vendor: Vendor,
    pub worktree_path: String,
    pub quarantined: bool,
    pub dirty_files: Vec<String>,
    pub paused_op: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomWorkspaceHealth {
    pub room_id: String,
    pub repo_path: String,
    pub paused_git_op: Option<PausedGitOp>,
    pub broken_slots: Vec<BrokenSlotInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotRecoveryResult {
    pub room_id: String,
    pub vendor: Vendor,
    pub worktree_path: String,
    pub saved_patch_path: Option<String>,
    pub cleared_quarantine: bool,
    pub aborted_op: Option<String>,
    pub message: String,
}
