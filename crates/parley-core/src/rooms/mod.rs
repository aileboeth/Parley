//! Multi-AI group chat room domain, persistence, incremental sync prompts, and orchestrator.

pub mod models;
pub mod orchestrator;
pub mod prompt;
pub mod storage;

pub use models::*;
pub use prompt::{
    build_room_turn_prompt, parse_mentions, resolve_auto_chat_targets, resolve_user_targets,
    ParsedMentions,
};
