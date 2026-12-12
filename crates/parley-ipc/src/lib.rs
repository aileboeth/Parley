//! `parley-ipc`: lightweight Windows Named Pipe IPC bridge between `parley-desktop` and `parley-cli`.

pub mod client;
pub mod protocol;
pub mod server;

pub use client::IpcClient;
pub use protocol::{
    normalize_pipe_name, pipe_name_for_home, IpcError, IpcEventFrame, IpcRequest, IpcResponse,
    IpcResult,
};
pub use server::{
    start_named_pipe_server, start_named_pipe_server_with_hook, AppCommandHook, IpcServerHandle,
};
