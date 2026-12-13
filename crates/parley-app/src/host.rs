//! `ParleyHost`: GPUI `Global` bridge exposing the in-process `ParleyEngine`, Tokio runtime,
//! Named Pipe IPC server handle, ConPTY `TerminalManager`, and native desktop actions.

#![allow(dead_code)] // Public host bridge consumed by the GPUI frontend (owned by Claude).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui::Global;
use tokio::runtime::Runtime;
use tokio::sync::broadcast;

use parley_core::{ParleyEngine, ParleyEvent, TerminalEvent, TerminalManager};
use parley_ipc::IpcServerHandle;

use crate::desktop::{pick_folder_blocking, DesktopCommand};

pub struct ParleyHost {
    pub runtime: Arc<Runtime>,
    pub engine: ParleyEngine,
    pub pipe_name: String,
    ipc_handle: Mutex<Option<IpcServerHandle>>,
    desktop_cmd_tx: broadcast::Sender<DesktopCommand>,
}

impl Global for ParleyHost {}

impl ParleyHost {
    pub fn new(
        runtime: Arc<Runtime>,
        engine: ParleyEngine,
        pipe_name: String,
        ipc_handle: Option<IpcServerHandle>,
        desktop_cmd_tx: broadcast::Sender<DesktopCommand>,
    ) -> Self {
        Self {
            runtime,
            engine,
            pipe_name,
            ipc_handle: Mutex::new(ipc_handle),
            desktop_cmd_tx,
        }
    }

    pub fn terminals(&self) -> &Arc<TerminalManager> {
        self.engine.terminals()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<ParleyEvent> {
        self.engine.events().subscribe()
    }

    pub fn subscribe_terminal_events(&self) -> broadcast::Receiver<TerminalEvent> {
        self.engine.terminals().subscribe()
    }

    pub fn subscribe_desktop_commands(&self) -> broadcast::Receiver<DesktopCommand> {
        self.desktop_cmd_tx.subscribe()
    }

    /// Dynamically bind (or unbind when empty) the system-wide global hotkey on the UI thread.
    /// Fire-and-forget: failures are only logged. On the UI thread prefer
    /// `crate::desktop::apply_global_hotkey`, which returns the OS result.
    pub fn set_global_hotkey(&self, spec: impl Into<String>) {
        let _ = self
            .desktop_cmd_tx
            .send(DesktopCommand::UpdateHotkey(spec.into()));
    }

    /// Ask the GPUI main loop to quit cleanly (triggers `on_app_quit` -> `shutdown_blocking`).
    pub fn quit_app(&self) {
        let _ = self.desktop_cmd_tx.send(DesktopCommand::Quit);
    }

    /// Spawn a native Win32 folder picker on Tokio's blocking pool without stalling GPUI.
    pub fn pick_repo_folder(
        &self,
        title: impl Into<String>,
    ) -> tokio::task::JoinHandle<Option<PathBuf>> {
        let title = title.into();
        self.runtime
            .spawn_blocking(move || pick_folder_blocking(&title))
    }

    /// Cleanly stop IPC listener, cancel active jobs, and terminate embedded ConPTY shells.
    pub fn shutdown_blocking(&self) {
        let ipc = self
            .ipc_handle
            .lock()
            .expect("ipc_handle lock")
            .take();
        let engine = self.engine.clone();
        self.runtime.block_on(async move {
            if let Some(h) = ipc {
                h.shutdown().await;
            }
            engine.shutdown().await;
        });
    }
}
