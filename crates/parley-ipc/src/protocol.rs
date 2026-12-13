//! Windows Named Pipe IPC wire types and deterministic pipe name derivation.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use thiserror::Error;

use parley_core::{normalize_path, ParleyEvent};

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC connection failed ({pipe}): {source}")]
    Connect {
        pipe: String,
        #[source]
        source: std::io::Error,
    },

    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Remote error: {0}")]
    Remote(String),

    #[error("IPC protocol error: {0}")]
    Protocol(String),
}

pub type IpcResult<T> = std::result::Result<T, IpcError>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEventFrame {
    pub event: ParleyEvent,
}

impl IpcResponse {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error.into()),
        }
    }
}

/// Derive a deterministic Windows Named Pipe path for a given `PARLEY_HOME`,
/// or use explicit `PARLEY_PIPE` override.
pub fn pipe_name_for_home(parley_home: &Path) -> String {
    if let Ok(explicit) = std::env::var("PARLEY_PIPE") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return normalize_pipe_name(trimmed);
        }
    }
    let norm = normalize_path(parley_home).to_string_lossy().to_lowercase();
    let mut hasher = Sha1::new();
    hasher.update(norm.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    format!(r"\\.\pipe\parley-v2-{}", &digest[..12])
}

pub fn normalize_pipe_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(r"\\.\pipe\"))
    {
        format!(r"\\.\pipe\{}", &trimmed[9..])
    } else {
        format!(r"\\.\pipe\{trimmed}")
    }
}
