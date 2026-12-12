//! `parley-desktop`: Single-executable native Parley desktop workbench (GPUI 0.3 + in-process `parley-core` + Named Pipe IPC).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod desktop;
mod host;
mod shell_placeholder;

use std::sync::Arc;

use gpui::{App, Bounds, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_platform::application;
use tracing::{info, warn};

use parley_core::{ParleyConfig, ParleyEngine};
use parley_ipc::{pipe_name_for_home, start_named_pipe_server};

use crate::desktop::{create_desktop_channel, DesktopCommand, DesktopIntegration};
use crate::host::ParleyHost;
use crate::shell_placeholder::WorkbenchShell;

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

fn open_main_window(cx: &mut App, ipc_online: bool) {
    let bounds = Bounds::centered(None, size(px(1180.0), px(760.0)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        },
        move |_, cx| cx.new(|cx| WorkbenchShell::new(cx, ipc_online)),
    )
    .detach_and_log_err(cx);
    cx.activate(true);
}

fn main() {
    init_tracing();

    let headless_ipc_only = std::env::args().any(|a| a == "--headless-ipc-only");

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("parley-engine")
            .build()
            .expect("Failed to create Tokio runtime"),
    );

    let config = ParleyConfig::from_env();
    let pipe_name = pipe_name_for_home(&config.parley_home);
    let initial_hotkey = config.global_hotkey.clone();

    let engine = ParleyEngine::open(config).expect("Failed to initialize ParleyEngine");

    let ipc_handle = {
        let eng = engine.clone();
        let pipe = pipe_name.clone();
        runtime.block_on(async move {
            match start_named_pipe_server(eng, pipe.clone()) {
                Ok(h) => {
                    info!("Parley Named Pipe IPC listening on {pipe}");
                    Some(h)
                }
                Err(e) => {
                    warn!("Could not bind Named Pipe IPC on {pipe}: {e}");
                    None
                }
            }
        })
    };

    if headless_ipc_only {
        info!("Running in --headless-ipc-only mode. Press Ctrl+C to exit.");
        runtime.block_on(async {
            let _ = tokio::signal::ctrl_c().await;
            if let Some(h) = ipc_handle {
                h.shutdown().await;
            }
            engine.shutdown().await;
        });
        return;
    }

    let ipc_online = ipc_handle.is_some();
    let desktop_cmd_tx = create_desktop_channel();
    let host = ParleyHost::new(
        runtime.clone(),
        engine.clone(),
        pipe_name.clone(),
        ipc_handle,
        desktop_cmd_tx.clone(),
    );

    application().run(move |cx: &mut App| {
        cx.set_global(host);

        cx.on_app_quit(|cx| {
            if let Some(h) = cx.try_global::<ParleyHost>() {
                h.shutdown_blocking();
            }
            async {}
        })
        .detach();

        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                let keep_in_tray = cx
                    .try_global::<ParleyHost>()
                    .map(|h| h.engine.settings().minimize_to_tray)
                    .unwrap_or(false);
                if !keep_in_tray {
                    cx.quit();
                }
            }
        })
        .detach();

        // Keep tray icon & global hotkey alive on the GPUI UI thread for the app lifetime.
        let mut desktop_guard = DesktopIntegration::init(&initial_hotkey, desktop_cmd_tx.clone());
        let mut desktop_rx = desktop_guard.subscribe();

        open_main_window(cx, ipc_online);

        cx.spawn(async move |cx| {
            loop {
                match desktop_rx.recv().await {
                    Ok(DesktopCommand::ShowOrFocus | DesktopCommand::ToggleWindow) => {
                        let _ = cx.update(|cx| {
                            if cx.windows().is_empty() {
                                open_main_window(cx, ipc_online);
                            } else {
                                cx.activate(true);
                            }
                        });
                    }
                    Ok(DesktopCommand::UpdateHotkey(spec)) => {
                        if let Err(e) = desktop_guard.set_hotkey(&spec) {
                            warn!("Failed updating global hotkey: {e}");
                        }
                    }
                    Ok(DesktopCommand::Quit) => {
                        let _ = cx.update(|cx| {
                            cx.quit();
                        });
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .detach();
    });
}
