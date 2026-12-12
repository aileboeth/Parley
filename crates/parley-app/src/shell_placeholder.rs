//! Minimal bootable GPUI placeholder shell for backend verification.
//!
//! === FRONTEND HANDOFF BOUNDARY ===
//! Claude owns the full desktop UI design and implementation.
//! Replace this placeholder module with the full Parley Workbench views, theme, motion,
//! lobe-icons brand SVGs, Diff viewer, Consult side-by-side pane, and ConPTY terminal widget.
//! Access all in-process backend capabilities through `cx.global::<ParleyHost>()`.

use gpui::{div, prelude::*, px, rgb, Context, Window};

use crate::host::ParleyHost;

pub struct WorkbenchShell {
    parley_home: String,
    pipe_name: String,
    version: String,
    repo_count: usize,
    active_jobs: usize,
    total_jobs: usize,
    ipc_online: bool,
}

impl WorkbenchShell {
    pub fn new(cx: &mut Context<Self>, ipc_online: bool) -> Self {
        let host = cx.global::<ParleyHost>();
        let health = host.engine.health().ok();
        let repos = host.engine.list_repos().unwrap_or_default();

        Self {
            parley_home: health
                .as_ref()
                .map(|h| h.parley_home.clone())
                .unwrap_or_default(),
            pipe_name: host.pipe_name.clone(),
            version: health
                .as_ref()
                .map(|h| h.version.clone())
                .unwrap_or_else(|| "0.2.0".to_string()),
            repo_count: repos.len(),
            active_jobs: health.as_ref().map(|h| h.active_jobs).unwrap_or(0),
            total_jobs: health.as_ref().map(|h| h.total_jobs).unwrap_or(0),
            ipc_online,
        }
    }
}

impl Render for WorkbenchShell {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0xf4f5f7))
            .text_color(rgb(0x181d26))
            .p(px(28.0))
            .gap(px(14.0))
            .child(
                div()
                    .text_xl()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(format!("Parley Native Engine v{} (Backend Ready)", self.version)),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x4b5563))
                    .child("Minimal GPUI placeholder shell — UI design & implementation handed off to Claude (see docs/CLAUDE_GPUI_HANDOFF.md)."),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(16.0))
                    .bg(rgb(0xffffff))
                    .border_1()
                    .border_color(rgb(0xd1d5db))
                    .rounded(px(8.0))
                    .text_sm()
                    .child(format!("PARLEY_HOME: {}", self.parley_home))
                    .child(format!(
                        "Named Pipe IPC: {} ({})",
                        self.pipe_name,
                        if self.ipc_online { "listening" } else { "offline / secondary instance" }
                    ))
                    .child(format!(
                        "Registered Repos: {}  |  Active Jobs: {}  |  Total Jobs: {}",
                        self.repo_count, self.active_jobs, self.total_jobs
                    )),
            )
    }
}
