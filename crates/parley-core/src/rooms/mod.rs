//! Multi-AI group chat room domain, persistence, context budgeting, incremental sync prompts, and orchestrator.

pub mod context;
pub mod images;
pub mod models;
pub mod orchestrator;
pub mod files;
pub mod subagents;
pub mod tasks;
pub mod prompt;
pub mod storage;

pub use context::{
    allocate_diff_budget_fairly, build_recovery_handoff, collapse_nested_references,
    estimate_tokens, excerpt_around_mention, format_incremental_deltas, markdown_fence_for,
    neutralize_slash_commands, prune_spill_dir, truncate_tail_chars, truncate_utf8_head_tail,
    write_spill_transcript, HandoffInput, HandoffOutput, HandoffReason, IncrementalDeltaInput,
    IncrementalDeltaOutput, VendorContextProfile,
};
pub use images::{
    cleanup_ingested_room_images, detect_image_format, expected_room_image_path,
    format_image_markers, gc_orphan_room_attachments, gc_staging_dir, ingest_room_images,
    is_safe_staged_image_path, is_supported_image_extension, remove_staged_image_if_temp,
    resolve_room_image_path, sanitize_dib_v4v5_bmp_header, sanitize_image_filename,
    stage_clipboard_image_bytes, stage_existing_room_attachments, stage_local_image_file,
    validate_image_file_for_external_open, DetectedImageFormat, StagedImage, ATTACHMENTS_SUBDIR,
    MAX_ACTIVE_TURN_IMAGES, MAX_ANIMATION_DECODED_BYTES, MAX_ANIMATION_FRAMES,
    MAX_BMP_DECODE_PIXELS, MAX_IMAGES_PER_MESSAGE, MAX_IMAGE_BYTES, MAX_IMAGE_DIMENSION,
    MAX_IMAGE_PIXELS,
};
pub use models::*;
pub use prompt::{
    blank_markdown_non_prose, build_room_turn_prompt, build_room_turn_prompt_v2, build_state_delta,
    build_system_protocol, contains_choice_block, parse_mentions, resolve_auto_chat_targets,
    resolve_user_targets, ParsedMentions, RoomStateFingerprint, RoomTurnPromptV2Input,
    RoomTurnPromptV2Output, SystemProtocolInput, MAX_CODEX_SECTION_BYTES, MAX_CORE_PROTOCOL_BYTES,
    MAX_CUSTOM_SYSTEM_PROMPT_CHARS,
};
