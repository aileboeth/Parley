//! `parley-desktop`: Single-executable native Parley desktop workbench (GPUI 0.3 + in-process `parley-core` + Named Pipe IPC).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod desktop;
mod host;
mod ui;

use std::sync::Arc;

use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};
use gpui_platform::application;
use serde_json::Value;
use tracing::{error, info, warn};

use parley_core::{ParleyConfig, ParleyEngine, ParleyError};
use parley_ipc::{pipe_name_for_home, start_named_pipe_server_with_hook, AppCommandHook, IpcClient};

use crate::desktop::{create_desktop_channel, DesktopCommand, DesktopIntegration};
use crate::host::ParleyHost;

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

/// Report a startup failure. Release builds have no console, so also show a native dialog.
fn fatal(message: &str, headless: bool) -> ! {
    error!("{message}");
    if !headless {
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Parley")
            .set_description(message)
            .show();
    }
    std::process::exit(1);
}

fn open_main_window_with_room(cx: &mut App, ipc_online: bool, focus_room: Option<String>) {
    // A large workbench window, but never larger than the work area of the primary display.
    let (mut w, mut h) = (px(1440.0), px(900.0));
    if let Some(display) = cx.primary_display() {
        let area = display.visible_bounds().size;
        w = w.min(area.width * 0.94);
        h = h.min(area.height * 0.92);
    }
    let bounds = Bounds::centered(None, size(w, h), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("Parley".into()),
                // The UI draws its own title bar (ui/titlebar.rs) so the sidebar reaches the top.
                appears_transparent: true,
                ..Default::default()
            }),
            window_min_size: Some(size(px(900.0), px(580.0))),
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| {
                cx.observe_window_activation(window, |_, window, cx| {
                    crate::desktop::note_window_activation(cx, window.is_window_active());
                })
                .detach();
                let mut wb = ui::Workbench::new(window, cx, ipc_online);
                if let Some(rid) = focus_room {
                    wb.focus_room_from_notification(rid, window, cx);
                }
                wb
            })
        },
    )
    .detach_and_log_err(cx);
    cx.activate(true);
}

fn open_main_window(cx: &mut App, ipc_online: bool) {
    open_main_window_with_room(cx, ipc_online, None);
}

/// Bring the existing workbench window to the foreground (tray click, hotkey, second launch).
fn show_main_window(cx: &mut App, ipc_online: bool) {
    match cx.windows().first().copied() {
        Some(handle) => {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            cx.activate(true);
        }
        None => open_main_window(cx, ipc_online),
    }
}

/// Toggle the workbench window: minimize if currently visible & focused, else show & focus.
fn toggle_main_window(cx: &mut App, ipc_online: bool) {
    match cx.windows().first().copied() {
        Some(handle) => {
            let gpui_active = handle
                .update(cx, |_, window, _| window.is_window_active())
                .unwrap_or(false);
            if crate::desktop::should_minimize_on_toggle(cx, gpui_active) {
                let _ = handle.update(cx, |_, window, _| window.minimize_window());
            } else {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
                cx.activate(true);
            }
        }
        None => open_main_window(cx, ipc_online),
    }
}

/// Show & focus the workbench window and jump directly to the notified room.
fn focus_room_in_main_window(cx: &mut App, ipc_online: bool, room_id: String) {
    match cx.windows().first().copied() {
        Some(handle) => {
            if let Some(wb_handle) = handle.downcast::<ui::Workbench>() {
                let _ = wb_handle.update(cx, |wb, window, cx| {
                    window.activate_window();
                    wb.focus_room_from_notification(room_id, window, cx);
                });
            } else {
                let _ = handle.update(cx, |_, window, _| window.activate_window());
            }
            cx.activate(true);
        }
        None => open_main_window_with_room(cx, ipc_online, Some(room_id)),
    }
}

fn main() {
    init_tracing();
    parley_core::cleanup_old_portable_backups();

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

    // The engine takes the per-home instance lock before touching any job state, so a second
    // launch never marks the running instance's jobs as interrupted.
    let engine = match ParleyEngine::open(config) {
        Ok(engine) => engine,
        Err(ParleyError::AlreadyRunning(detail)) => {
            info!("{detail}; asking the running instance to show its window");
            let shown = runtime
                .block_on(IpcClient::new(pipe_name.clone()).call("app.show", Value::Null));
            match shown {
                Ok(_) => return,
                Err(e) => fatal(
                    &format!(
                        "Parley is already running for this data folder, but its window could not be shown \
                         (a `parley --standalone` command may be using it).\n\n{e}"
                    ),
                    headless_ipc_only,
                ),
            }
        }
        Err(e) => fatal(
            &format!("Parley could not start its engine.\n\n{e}"),
            headless_ipc_only,
        ),
    };

    let desktop_cmd_tx = create_desktop_channel();
    let app_hook: Option<AppCommandHook> = if headless_ipc_only {
        None
    } else {
        let tx = desktop_cmd_tx.clone();
        Some(Arc::new(move |cmd: &str| match cmd {
            "show" => tx.send(DesktopCommand::ShowOrFocus).is_ok(),
            _ => false,
        }))
    };

    {
        // Compact idle Claude room sessions before their prompt cache expires (native parity).
        let eng = engine.clone();
        runtime.block_on(async move { eng.spawn_idle_compactor() });
    }

    let ipc_handle = {
        let eng = engine.clone();
        let pipe = pipe_name.clone();
        runtime.block_on(async move {
            match start_named_pipe_server_with_hook(eng, pipe.clone(), app_hook) {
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
    let shutdown_runtime = runtime.clone();
    let host = ParleyHost::new(
        runtime.clone(),
        engine.clone(),
        pipe_name.clone(),
        ipc_handle,
        desktop_cmd_tx.clone(),
    );

    application().with_assets(ui::assets::Assets).run(move |cx: &mut App| {
        cx.set_global(host);
        ui::init(cx);

        cx.on_app_quit(|cx| {
            // Clean up any temporary staged composer images still held by open workbench windows.
            for win in cx.windows() {
                if let Some(wb_handle) = win.downcast::<ui::Workbench>() {
                    let _ = wb_handle.update(cx, |wb, _, _| {
                        wb.cleanup_all_staged_temp_images();
                    });
                }
            }
            // Remove the Win32 tray icon immediately so no ghost icon lingers during exit.
            if cx.has_global::<DesktopIntegration>() {
                let _ = cx.remove_global::<DesktopIntegration>();
            }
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
        cx.set_global(DesktopIntegration::init(&initial_hotkey, desktop_cmd_tx.clone()));
        let mut desktop_rx = cx.global::<DesktopIntegration>().subscribe();

        open_main_window(cx, ipc_online);

        cx.spawn(async move |cx| {
            loop {
                match desktop_rx.recv().await {
                    Ok(DesktopCommand::ShowOrFocus) => {
                        let _ = cx.update(|cx| show_main_window(cx, ipc_online));
                    }
                    Ok(DesktopCommand::ToggleWindow) => {
                        let _ = cx.update(|cx| toggle_main_window(cx, ipc_online));
                    }
                    Ok(DesktopCommand::FocusRoom(room_id)) => {
                        let _ = cx.update(|cx| focus_room_in_main_window(cx, ipc_online, room_id));
                    }
                    Ok(DesktopCommand::UpdateHotkey(spec)) => {
                        let _ = cx.update(|cx| {
                            if let Err(e) = crate::desktop::apply_global_hotkey(cx, &spec) {
                                warn!("Failed updating global hotkey: {e}");
                            }
                        });
                    }
                    Ok(DesktopCommand::Quit) => {
                        let _ = cx.update(|cx| {
                            // Close all visible windows BEFORE `cx.quit()` stops the Win32
                            // message loop, so Windows never marks a still-visible window as
                            // "Not Responding" while shutdown drains active jobs.
                            for handle in cx.windows() {
                                let _ = handle.update(cx, |_, window, _| {
                                    window.remove_window();
                                });
                            }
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

    // Clean shutdown (`on_app_quit` -> tray removal, IPC stop, active turn cancellation,
    // ConPTY cleanup) has already completed. Do not let `tokio::runtime::Runtime::drop` block
    // indefinitely on detached read-only CLI probes (`agy usage` / `agy models` / `doctor`),
    // which would leave `Parley.exe` alive and locked during self-update.
    drop(runtime);
    if let Ok(rt) = Arc::try_unwrap(shutdown_runtime) {
        rt.shutdown_timeout(std::time::Duration::from_millis(300));
    }
    std::process::exit(0);
}
