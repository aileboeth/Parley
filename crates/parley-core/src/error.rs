use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParleyError {
    #[error("Invalid input: {0}")]
    InvalidInput(String),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Conflict / state error: {0}")]
    Conflict(String),

    #[error("Git error: {0}")]
    Git(String),

    #[error("Worktree slot quarantined: {0}")]
    SlotQuarantined(String),

    #[error("Vendor CLI error: {0}")]
    Runner(String),

    #[error("Terminal error: {0}")]
    Terminal(String),

    #[error("Storage error: {0}")]
    Storage(#[from] rusqlite::Error),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, ParleyError>;
