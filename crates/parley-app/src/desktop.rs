//! Windows native desktop helpers: system tray, configurable global hotkey (unbound by default),
//! and native Win32 folder picker (`rfd`).

#![allow(dead_code)] // Bridge helpers exposed for the GPUI frontend (owned by Claude).

use std::path::PathBuf;
use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCommand {
    ShowOrFocus,
    ToggleWindow,
    UpdateHotkey(String),
    Quit,
}

/// Open a native OS folder picker dialog (call on a background thread to keep GPUI 120fps smooth).
pub fn pick_folder_blocking(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

#[cfg(windows)]
mod win_desktop {
    use std::str::FromStr;

    use global_hotkey::hotkey::HotKey;
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use tokio::sync::broadcast;
    use tracing::{info, warn};
    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use super::DesktopCommand;

    const MENU_SHOW_ID: &str = "parley.tray.show";
    const MENU_QUIT_ID: &str = "parley.tray.quit";

    fn build_fallback_tray_icon() -> Option<Icon> {
        // 16x16 minimal neutral graphite rounded square icon (Claude may replace with brand asset).
        let w = 16u32;
        let h = 16u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let border = x == 0 || y == 0 || x == w - 1 || y == h - 1;
                let corner = (x <= 1 || x >= w - 2) && (y <= 1 || y >= h - 2);
                if corner {
                    rgba.extend_from_slice(&[0, 0, 0, 0]);
                } else if border {
                    rgba.extend_from_slice(&[45, 55, 72, 255]);
                } else {
                    let inner_p = (x >= 5 && x <= 6 && y >= 4 && y <= 11)
                        || (x >= 7 && x <= 10 && (y == 4 || y == 8))
                        || (x == 10 && y >= 4 && y <= 8);
                    if inner_p {
                        rgba.extend_from_slice(&[248, 250, 252, 255]);
                    } else {
                        rgba.extend_from_slice(&[24, 29, 38, 255]);
                    }
                }
            }
        }
        Icon::from_rgba(rgba, w, h).ok()
    }

    pub struct DesktopIntegration {
        _tray: Option<TrayIcon>,
        hotkey_manager: Option<GlobalHotKeyManager>,
        registered_hotkey: Option<HotKey>,
        cmd_tx: broadcast::Sender<DesktopCommand>,
    }

    impl DesktopIntegration {
        /// Initialize system tray & optional global hotkey on the UI thread (Win32 message loop).
        pub fn init(initial_hotkey: &str, cmd_tx: broadcast::Sender<DesktopCommand>) -> Self {
            let menu = Menu::new();
            let show_item = MenuItem::with_id(MenuId::new(MENU_SHOW_ID), "Show Parley", true, None);
            let quit_item = MenuItem::with_id(MenuId::new(MENU_QUIT_ID), "Quit Parley", true, None);
            let _ = menu.append(&show_item);
            let _ = menu.append(&quit_item);

            let tray = build_fallback_tray_icon().and_then(|icon| {
                TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_tooltip("Parley Workbench")
                    .with_icon(icon)
                    .build()
                    .map_err(|e| warn!("Tray icon init skipped: {e}"))
                    .ok()
            });

            let tx_menu = cmd_tx.clone();
            MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
                if event.id.0 == MENU_SHOW_ID {
                    let _ = tx_menu.send(DesktopCommand::ShowOrFocus);
                } else if event.id.0 == MENU_QUIT_ID {
                    let _ = tx_menu.send(DesktopCommand::Quit);
                }
            }));

            let tx_tray = cmd_tx.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    let _ = tx_tray.send(DesktopCommand::ToggleWindow);
                }
            }));

            let hotkey_manager = GlobalHotKeyManager::new()
                .map_err(|e| warn!("GlobalHotKeyManager init skipped: {e}"))
                .ok();

            let tx_hk = cmd_tx.clone();
            GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
                if event.state == HotKeyState::Pressed {
                    let _ = tx_hk.send(DesktopCommand::ToggleWindow);
                }
            }));

            let mut integration = Self {
                _tray: tray,
                hotkey_manager,
                registered_hotkey: None,
                cmd_tx,
            };
            if !initial_hotkey.trim().is_empty() {
                if let Err(e) = integration.set_hotkey(initial_hotkey) {
                    warn!("Failed to register configured global hotkey `{initial_hotkey}`: {e}");
                }
            }
            integration
        }

        pub fn set_hotkey(&mut self, spec: &str) -> Result<(), String> {
            let Some(mgr) = self.hotkey_manager.as_ref() else {
                return Err("Global hotkey manager is unavailable".to_string());
            };
            let trimmed = spec.trim();
            if trimmed.is_empty() {
                if let Some(prev) = self.registered_hotkey.take() {
                    let _ = mgr.unregister(prev);
                }
                info!("Global hotkey unbound");
                return Ok(());
            }
            // Parse before unregistering the currently working hotkey so invalid specs
            // never leave the user without a binding.
            let parsed = HotKey::from_str(trimmed)
                .map_err(|e| format!("Invalid hotkey `{trimmed}`: {e}"))?;
            if self.registered_hotkey == Some(parsed) {
                return Ok(());
            }
            let prev = self.registered_hotkey.take();
            if let Some(old) = prev {
                let _ = mgr.unregister(old);
            }
            if let Err(e) = mgr.register(parsed) {
                if let Some(old) = prev {
                    if mgr.register(old).is_ok() {
                        self.registered_hotkey = Some(old);
                    }
                }
                return Err(format!("Could not register hotkey `{trimmed}`: {e}"));
            }
            info!("Registered global hotkey: {trimmed}");
            self.registered_hotkey = Some(parsed);
            Ok(())
        }

        pub fn subscribe(&self) -> broadcast::Receiver<DesktopCommand> {
            self.cmd_tx.subscribe()
        }

        /// Update the tray tooltip with privacy-safe status metadata (never message or code content).
        pub fn set_tray_tooltip(&self, text: &str) {
            if let Some(tray) = self._tray.as_ref() {
                let _ = tray.set_tooltip(Some(text));
            }
        }
    }
}

#[cfg(not(windows))]
mod win_desktop {
    use tokio::sync::broadcast;

    use super::DesktopCommand;

    pub struct DesktopIntegration {
        cmd_tx: broadcast::Sender<DesktopCommand>,
    }

    impl DesktopIntegration {
        pub fn init(_initial_hotkey: &str, cmd_tx: broadcast::Sender<DesktopCommand>) -> Self {
            Self { cmd_tx }
        }
        pub fn set_hotkey(&mut self, _spec: &str) -> Result<(), String> {
            Ok(())
        }
        pub fn subscribe(&self) -> broadcast::Receiver<DesktopCommand> {
            self.cmd_tx.subscribe()
        }
        pub fn set_tray_tooltip(&self, _text: &str) {}
    }
}

pub use win_desktop::DesktopIntegration;

// Lives on the UI thread as a GPUI global so the frontend can register hotkeys synchronously.
impl gpui::Global for DesktopIntegration {}

/// Register (or clear, with `""`) the system-wide hotkey now and report whether the OS
/// accepted it. Settings UI: call this first and persist with `engine.update_settings` only
/// on `Ok`, so an invalid or already-taken combination is never saved.
pub fn apply_global_hotkey(cx: &mut gpui::App, spec: &str) -> Result<(), String> {
    if !cx.has_global::<DesktopIntegration>() {
        return Err("Desktop integration is not initialised".to_string());
    }
    cx.global_mut::<DesktopIntegration>().set_hotkey(spec)
}

/// Update tray icon tooltip with privacy-safe metadata (room/vendor status only, never content).
pub fn update_tray_tooltip(cx: &mut gpui::App, text: &str) {
    if cx.has_global::<DesktopIntegration>() {
        cx.global::<DesktopIntegration>().set_tray_tooltip(text);
    }
}

pub fn create_desktop_channel() -> broadcast::Sender<DesktopCommand> {
    let (tx, _) = broadcast::channel(64);
    tx
}
