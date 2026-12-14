//! Multi-AI group chat room domain, persistence, context budgeting, incremental sync prompts, and orchestrator.

pub mod context;
pub mod models;
pub mod orchestrator;
pub mod prompt;
pub mod storage;

pub use context::{
    allocate_diff_budget_fairly, build_recovery_handoff, collapse_nested_references,
    estimate_tokens, excerpt_around_mention, format_incremental_deltas, markdown_fence_for,
    neutralize_slash_commands, prune_spill_dir, truncate_tail_chars, truncate_utf8_head_tail,
    write_spill_transcript, HandoffInput, HandoffOutput, HandoffReason, IncrementalDeltaInput,
    IncrementalDeltaOutput, VendorContextProfile,
};
pub use models::*;
pub use prompt::{
    blank_markdown_non_prose, build_room_turn_prompt, build_room_turn_prompt_v2, build_state_delta,
    build_system_protocol, contains_choice_block, parse_mentions, resolve_auto_chat_targets,
    resolve_user_targets, ParsedMentions, RoomStateFingerprint, RoomTurnPromptV2Input,
    RoomTurnPromptV2Output, SystemProtocolInput, MAX_CODEX_SECTION_BYTES, MAX_CORE_PROTOCOL_BYTES,
    MAX_CUSTOM_SYSTEM_PROMPT_CHARS,
};
