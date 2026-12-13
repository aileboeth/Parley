//! Async Windows Named Pipe IPC client for `parley-cli` and integration tests.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::protocol::{IpcError, IpcRequest, IpcResponse, IpcResult};

/// Maximum response line length accepted by the client (64 MiB).
const MAX_IPC_RESPONSE_LINE_BYTES: usize = 64 * 1024 * 1024;

static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct IpcClient {
    pipe_name: String,
}

impl IpcClient {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    #[cfg(windows)]
    pub async fn call(&self, method: &str, params: Value) -> IpcResult<Value> {
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;

        let mut client = None;
        for attempt in 0..25 {
            match ClientOptions::new().open(&self.pipe_name) {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempt < 24 => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => {
                    return Err(IpcError::Connect {
                        pipe: self.pipe_name.clone(),
                        source: e,
                    });
                }
            }
        }
        let stream = client.ok_or_else(|| {
            IpcError::Protocol(format!("Timed out waiting for busy pipe {}", self.pipe_name))
        })?;

        let (read_half, mut write_half) = tokio::io::split(stream);
        let req_id = NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed);
        let req = IpcRequest {
            id: req_id,
            method: method.to_string(),
            params,
        };
        let mut bytes = serde_json::to_vec(&req)?;
        bytes.push(b'\n');
        write_half.write_all(&bytes).await?;
        write_half.flush().await?;

        let reader = BufReader::new(read_half);
        let mut buf = Vec::new();
        let n = {
            let mut limited = reader.take((MAX_IPC_RESPONSE_LINE_BYTES + 1) as u64);
            limited.read_until(b'\n', &mut buf).await?
        };
        if n == 0 {
            return Err(IpcError::Protocol(
                "IPC server closed connection before responding".to_string(),
            ));
        }
        if buf.len() > MAX_IPC_RESPONSE_LINE_BYTES {
            return Err(IpcError::Protocol(format!(
                "IPC response exceeds maximum line length ({MAX_IPC_RESPONSE_LINE_BYTES} bytes)"
            )));
        }
        let line = String::from_utf8(buf)
            .map_err(|e| IpcError::Protocol(format!("Invalid UTF-8 in IPC response: {e}")))?;

        let resp: IpcResponse = serde_json::from_str(line.trim())?;
        if resp.ok {
            Ok(resp.result.unwrap_or(Value::Null))
        } else {
            Err(IpcError::Remote(
                resp.error.unwrap_or_else(|| "Unknown remote error".to_string()),
            ))
        }
    }

    #[cfg(not(windows))]
    pub async fn call(&self, _method: &str, _params: Value) -> IpcResult<Value> {
        Err(IpcError::Protocol(
            "Windows Named Pipe IPC client is only available on Windows".to_string(),
        ))
    }
}
