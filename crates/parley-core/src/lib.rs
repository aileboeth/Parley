//! `parley-core`: zero-UI-dependency in-process native engine for Parley.
//!
//! Owns SQLite WAL storage, per-vendor Git worktree slots, stage-then-scan safety guards,
//! Win32 Job Object process trees, official Claude/Codex/Antigravity CLI runners,
//! `agy usage` quota telemetry, structured unified diffs, and ConPTY pseudo-terminals.

pub mod acceptance;
pub mod arbiter;
pub mod claude_sync;
pub mod codex_sync;
pub mod config;
pub mod diff_parser;
pub mod engine;
pub mod error;
pub mod events;
pub mod git_ops;
pub mod model_catalog;
pub mod models;
pub mod network;
pub mod rooms;
pub mod runners;
pub mod safety;
pub mod skills;
pub mod storage;
pub mod terminal;
pub mod updater;
pub mod usage;
pub mod usage_log;
pub mod win_job;

pub use arbiter::*;
pub use config::{
    default_parley_home, normalize_path, repo_slug, ArbiterApiConfig, ArbiterApiConfigUpdate,
    ArbiterApiProvider, ArbiterCliConfig, ArbiterCliConfigUpdate, ArbiterConfig,
    ArbiterConfigUpdate, ArbiterConfigView, ArbiterMode, ParleyConfig, RepoConfig,
};
pub use engine::{ParleyEngine, ENGINE_VERSION};
pub use error::{ParleyError, Result};
pub use events::{
    parse_live_log_line, parse_room_stream_line, room_stream_step_key, EventBus, RoomStreamChunk,
};
pub use model_catalog::*;
pub use models::*;
pub use rooms::*;
pub use runners::{
    CompactResult, RunnerTurnRequest, RunnerTurnResult, SessionErrorKind, TurnRequest, TurnResult,
    VendorRunner,
};
pub use skills::{
    build_project_skills_catalog, expand_skill_prompt, fuzzy_match_skill,
    parse_skill_frontmatter, parse_skill_invocation, resolve_skill_in_catalog,
    ExpandedSkillPrompt, ListSkillsRequest, SkillCatalogSnapshot, SkillDescriptor, SkillFormat,
    SkillFrontmatter, SkillHookSummary, SkillInvocation, SkillOrigin, SkillRegistry, SkillRoots,
    SkillScope, LARGE_SKILL_EXCERPT_BYTES, MAX_INLINE_SKILL_BODY_BYTES, MAX_PROJECT_CATALOG_BYTES,
    MAX_PROJECT_CATALOG_ENTRIES, MAX_SKILL_FILE_BYTES,
};
pub use terminal::{
    TermColor, TerminalEvent, TerminalManager, TerminalRow, TerminalScreenSnapshot,
    TerminalSessionInfo, TerminalSpan, TerminalSpawnRequest,
};
pub use updater::{
    cleanup_old_portable_backups, detect_install_kind, is_newer_version, open_external_url,
    ApplyUpdateResult, InstallKind, StagedUpdate, UpdateAsset, UpdateCheckResult,
    UpdateDownloadProgress, ISSUES_URL, LATEST_RELEASE_API_URL, RELEASES_URL, REPO_NAME,
    REPO_OWNER, REPO_URL,
};
