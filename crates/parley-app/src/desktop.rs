//! Windows native desktop helpers: Win32 `Shell_NotifyIconW` system tray with localized popup
//! menu and native Win11 toast notifications (`NIF_INFO`), configurable global hotkey (unbound
//! by default), and native Win32 folder picker (`rfd`).

#![allow(dead_code)] // Bridge helpers exposed for the GPUI frontend.

use std::path::PathBuf;
use tokio::sync::broadcast;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCommand {
    ShowOrFocus,
    ToggleWindow,
    FocusRoom(String),
    UpdateHotkey(String),
    Quit,
}

/// Open a native OS folder picker dialog (call on a background thread to keep GPUI 120fps smooth).
pub fn pick_folder_blocking(title: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_title(title).pick_folder()
}

/// Open a native OS multi-file image picker dialog (call on a background thread).
pub fn pick_images_blocking(title: &str) -> Vec<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Images", &["png", "jpg", "jpeg", "webp", "gif", "bmp"])
        .pick_files()
        .unwrap_or_default()
}

/// Strip Windows verbatim prefix (`\\?\` / `\\?\UNC\`) before passing a path to `ShellExecuteW`,
/// since shell handlers (e.g. Photos) reject verbatim-prefixed paths.
fn strip_verbatim_prefix_for_shell(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    }
}

fn is_symlink_or_reparse_meta(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Open a local file with the OS default application (via `ShellExecuteW` on Windows, avoiding
/// `cmd.exe` shell parsing and `DETACHED_PROCESS`). Rejects missing files and symlinks /
/// Windows reparse points.
pub fn open_file_default(path: &std::path::Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|_| format!("File does not exist: {}", path.display()))?;
    if is_symlink_or_reparse_meta(&meta) {
        return Err(format!("Refusing to open symlink or reparse point: {}", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("Path is not a regular file: {}", path.display()));
    }
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let clean = strip_verbatim_prefix_for_shell(path);
        let verb_w: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let file_w: Vec<u16> = clean.encode_utf16().chain(std::iter::once(0)).collect();
        let res = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(file_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = res.0 as isize;
        if code <= 32 {
            return Err(format!("Failed to open file (ShellExecuteW code {code})"));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Opening files is only supported on Windows".to_string())
    }
}

/// Prepend a 14-byte `BITMAPFILEHEADER` to a Win32 `CF_DIB` buffer.
///
/// Only adds 12 bytes of `BI_BITFIELDS` masks for 40-byte `BITMAPINFOHEADER` (V3); V4 (108-byte)
/// and V5 (124-byte) headers embed the masks inside the header itself.
fn convert_dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    const MAX_BMP_BYTES: usize = 64 * 1024 * 1024;
    if dib.len() < 40 || dib.len() > MAX_BMP_BYTES.saturating_sub(14) {
        return None;
    }

    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?);
    if header_size < 40 || (header_size as usize) > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes(dib[14..16].try_into().ok()?);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);

    let color_table_size: u32 = if bit_count <= 8 {
        let colors_used = u32::from_le_bytes(dib[32..36].try_into().ok()?);
        let entries = if colors_used == 0 {
            1u32.checked_shl(bit_count as u32)?
        } else {
            colors_used
        };
        entries.checked_mul(4)?
    } else if compression == 3 && header_size == 40 {
        12 // BI_BITFIELDS masks only follow BITMAPINFOHEADER (40 bytes), not V4/V5
    } else {
        0
    };

    let pixel_offset = 14u32.checked_add(header_size)?.checked_add(color_table_size)?;
    let file_size = 14u32.checked_add(u32::try_from(dib.len()).ok()?)?;
    if pixel_offset > file_size {
        return None;
    }

    let mut bmp = Vec::with_capacity(file_size as usize);
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&file_size.to_le_bytes());
    bmp.extend_from_slice(&[0u8; 4]);
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

/// Fallback Win32 clipboard raster image reader used when GPUI returns `ImageFormat::Svg`
/// (e.g. Figma / Illustrator / Excalidraw placing `image/svg+xml` ahead of `PNG` / `CF_DIB`).
/// Reads `PNG`, `JFIF`, `GIF`, or `CF_DIB` directly without touching clipboard ownership.
pub fn read_clipboard_raster_fallback_bytes() -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

        const CF_DIB: u32 = 8;
        const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;

        struct ClipboardGuard;
        impl Drop for ClipboardGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseClipboard();
                }
            }
        }

        struct LockedGlobal {
            global: HGLOBAL,
            ptr: *const u8,
            len: usize,
        }
        impl LockedGlobal {
            fn lock(global: HGLOBAL) -> Option<Self> {
                let len = unsafe { GlobalSize(global) };
                if len == 0 || len > MAX_CLIPBOARD_BYTES {
                    return None;
                }
                let ptr = unsafe { GlobalLock(global) };
                if ptr.is_null() {
                    return None;
                }
                Some(Self {
                    global,
                    ptr: ptr as *const u8,
                    len,
                })
            }
            fn as_bytes(&self) -> &[u8] {
                unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
            }
        }
        impl Drop for LockedGlobal {
            fn drop(&mut self) {
                unsafe {
                    let _ = GlobalUnlock(self.global);
                }
            }
        }

        fn read_format_bytes(fmt: u32) -> Option<Vec<u8>> {
            if fmt == 0 {
                return None;
            }
            let handle = unsafe { GetClipboardData(fmt).ok()? };
            let locked = LockedGlobal::lock(HGLOBAL(handle.0))?;
            let bytes = locked.as_bytes();
            (!bytes.is_empty()).then(|| bytes.to_vec())
        }

        unsafe { OpenClipboard(None).ok()? };
        let _guard = ClipboardGuard;

        for name in ["PNG", "JFIF", "GIF"] {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let fmt = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
            if let Some(bytes) = read_format_bytes(fmt) {
                return Some(bytes);
            }
        }

        let dib = read_format_bytes(CF_DIB)?;
        convert_dib_to_bmp(&dib)
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Whether opening the file would run it, by what Windows itself considers dangerous plus script
/// types that interpreters register.
pub fn runs_when_opened(path: &std::path::Path) -> bool {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    const SCRIPTS: &[&str] = &[
        "exe", "com", "scr", "pif", "bat", "cmd", "ps1", "psm1", "vbs", "vbe", "js", "jse", "wsf", "wsh",
        "hta", "msi", "msp", "mst", "lnk", "url", "reg", "cpl", "jar", "py", "pyw", "pyz", "rb", "pl", "sh",
        "bash", "chm", "inf", "scf", "appref-ms", "application", "docm", "xlsm", "pptm", "xll", "ahk",
    ];
    if SCRIPTS.contains(&ext.as_str()) {
        return true;
    }
    #[cfg(windows)]
    {
        let wide: Vec<u16> = format!(".{ext}").encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            windows::Win32::UI::Shell::AssocIsDangerous(windows::core::PCWSTR(wide.as_ptr())).as_bool()
        }
    }
    #[cfg(not(windows))]
    false
}

/// Open the file's folder with the file selected (a folder opens itself).
pub fn reveal_in_explorer(path: &std::path::Path) -> Result<(), String> {
    if path.is_dir() {
        return open_folder_in_explorer(path);
    }
    if !path.is_file() {
        return Err(format!("File does not exist: {}", path.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Explorer reads its command line itself; a file name cannot contain a quote.
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", strip_verbatim_prefix_for_shell(path)))
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    Err("Opening folders is only supported on Windows".to_string())
}

/// Open a local folder in the native file manager (Windows Explorer).
pub fn open_folder_in_explorer(path: &std::path::Path) -> Result<(), String> {
    if !path.is_dir() {
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Opening folders is only supported on Windows".to_string())
    }
}

/// Copy `src` into a fixed-size null-terminated UTF-16 buffer, never splitting a UTF-16 surrogate
/// pair and always leaving at least one trailing NUL code unit (at most `N - 1` code units).
/// When `src` exceeds `N - 1` UTF-16 code units, truncates cleanly with a trailing `…`.
pub(crate) fn copy_utf16_truncated<const N: usize>(src: &str, dst: &mut [u16; N]) {
    dst.fill(0);
    if N <= 1 {
        return;
    }
    let max_units = N - 1;
    let total_units: usize = src
        .chars()
        .filter(|&ch| ch != '\0')
        .map(char::len_utf16)
        .sum();
    let truncate = total_units > max_units;
    let limit = if truncate && max_units >= 1 {
        max_units - 1
    } else {
        max_units
    };

    let mut written = 0usize;
    let mut enc = [0u16; 2];
    for ch in src.chars() {
        if ch == '\0' {
            continue;
        }
        let encoded = ch.encode_utf16(&mut enc);
        if written + encoded.len() > limit {
            break;
        }
        dst[written..written + encoded.len()].copy_from_slice(encoded);
        written += encoded.len();
    }
    if truncate && written < max_units {
        dst[written] = '…' as u16;
        written += 1;
    }
    dst[written] = 0;
}

#[cfg(windows)]
mod win_desktop {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use global_hotkey::hotkey::HotKey;
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use tokio::sync::broadcast;
    use tracing::{info, warn};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_NONE,
        NIIF_RESPECT_QUIET_TIME, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, GetClassNameW, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
        GetWindowLongPtrW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, LoadIconW,
        LoadImageW, PostMessageW, RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow,
        SetWindowLongPtrW, TrackPopupMenu, GWLP_USERDATA, HICON, IDI_APPLICATION, IMAGE_ICON,
        LR_DEFAULTCOLOR, MF_STRING, SM_CXSMICON, SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL,
        WM_RBUTTONUP, WNDCLASSEXW, WS_OVERLAPPED,
    };

    use super::{copy_utf16_truncated, DesktopCommand};

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    }

    fn current_hinstance() -> Option<HINSTANCE> {
        let ptr = unsafe { GetModuleHandleW(std::ptr::null()) };
        if ptr.is_null() {
            None
        } else {
            Some(HINSTANCE(ptr))
        }
    }

    const TRAY_UID: u32 = 1;
    const WM_PARLEY_TRAY: u32 = WM_APP + 1;
    const MENU_CMD_SHOW: usize = 1001;
    const MENU_CMD_QUIT: usize = 1002;
    const EMBEDDED_ICON_ID: usize = 1;
    const TRAY_CLASS_NAME: &str = "ParleyTrayWindowClass";

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct TrayState {
        cmd_tx: broadcast::Sender<DesktopCommand>,
        zh: AtomicBool,
        last_notification_room: Mutex<Option<String>>,
        tooltip: Mutex<String>,
        taskbar_created_msg: u32,
        hicon_raw: isize,
    }

    impl TrayState {
        fn hicon(&self) -> HICON {
            HICON(self.hicon_raw as *mut c_void)
        }
    }

    fn load_tray_icon(hinstance: HINSTANCE) -> (HICON, bool) {
        unsafe {
            let cx = GetSystemMetrics(SM_CXSMICON).max(16);
            let cy = GetSystemMetrics(SM_CYSMICON).max(16);
            let icon_res = PCWSTR(EMBEDDED_ICON_ID as *const u16);
            if let Ok(handle) = LoadImageW(
                Some(hinstance),
                icon_res,
                IMAGE_ICON,
                cx,
                cy,
                LR_DEFAULTCOLOR,
            ) {
                if !handle.is_invalid() {
                    return (HICON(handle.0), true);
                }
            }
            if let Ok(icon) = LoadIconW(Some(hinstance), icon_res) {
                return (icon, false);
            }
            let fallback = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
            (fallback, false)
        }
    }

    unsafe fn add_tray_icon(hwnd: HWND, hicon: HICON, tooltip: &str) -> bool {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_PARLEY_TRAY,
            hIcon: hicon,
            ..Default::default()
        };
        copy_utf16_truncated(tooltip, &mut nid.szTip);
        unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() }
    }

    unsafe fn show_tray_menu(hwnd: HWND, state: &TrayState) {
        let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
            return;
        };
        let zh = state.zh.load(Ordering::Relaxed);
        let show_label = to_wide_nul(if zh { "显示 Parley" } else { "Show Parley" });
        let quit_label = to_wide_nul(if zh { "退出 Parley" } else { "Quit Parley" });

        let _ = unsafe {
            AppendMenuW(
                menu,
                MF_STRING,
                MENU_CMD_SHOW,
                PCWSTR(show_label.as_ptr()),
            )
        };
        let _ = unsafe {
            AppendMenuW(
                menu,
                MF_STRING,
                MENU_CMD_QUIT,
                PCWSTR(quit_label.as_ptr()),
            )
        };

        let mut pt = POINT::default();
        let _ = unsafe { GetCursorPos(&mut pt) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
        let chosen = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            )
        };
        let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
        let _ = unsafe { DestroyMenu(menu) };

        match chosen.0 as usize {
            MENU_CMD_SHOW => {
                let _ = state.cmd_tx.send(DesktopCommand::ShowOrFocus);
            }
            MENU_CMD_QUIT => {
                let _ = state.cmd_tx.send(DesktopCommand::Quit);
            }
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayState;
            if !ptr.is_null() {
                // Retain an owned Arc before dispatching (especially across TrackPopupMenu's
                // nested modal message loop) so a concurrent NativeTray::drop cannot UAF.
                let state: Arc<TrayState> = unsafe {
                    Arc::increment_strong_count(ptr);
                    Arc::from_raw(ptr)
                };
                if msg == WM_PARLEY_TRAY {
                    let event = (lparam.0 as u32) & 0xFFFF;
                    match event {
                        WM_LBUTTONUP => {
                            let _ = state.cmd_tx.send(DesktopCommand::ToggleWindow);
                            return LRESULT(0);
                        }
                        WM_RBUTTONUP | WM_CONTEXTMENU => {
                            unsafe { show_tray_menu(hwnd, &state) };
                            return LRESULT(0);
                        }
                        NIN_BALLOONUSERCLICK => {
                            let room_id = state
                                .last_notification_room
                                .lock()
                                .ok()
                                .and_then(|mut g| g.take());
                            match room_id {
                                Some(rid) if !rid.is_empty() => {
                                    let _ = state.cmd_tx.send(DesktopCommand::FocusRoom(rid));
                                }
                                _ => {
                                    let _ = state.cmd_tx.send(DesktopCommand::ShowOrFocus);
                                }
                            }
                            return LRESULT(0);
                        }
                        _ => {}
                    }
                } else if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                    let tip = state
                        .tooltip
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_else(|_| "Parley Workbench".to_string());
                    let _ = unsafe { add_tray_icon(hwnd, state.hicon(), &tip) };
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }))
        .unwrap_or(LRESULT(0))
    }

    struct NativeTray {
        hwnd: HWND,
        hicon: HICON,
        owns_icon: bool,
        state: Arc<TrayState>,
        /// Raw `Arc` pointer stored in `GWLP_USERDATA`, reclaimed cleanly in `Drop`.
        userdata_ptr: *const TrayState,
    }

    impl NativeTray {
        fn new(cmd_tx: broadcast::Sender<DesktopCommand>) -> Option<Self> {
            unsafe {
                let hinstance = current_hinstance()?;
                let class_w = to_wide_nul(TRAY_CLASS_NAME);
                let title_w = to_wide_nul("Parley Tray");

                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(tray_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: PCWSTR(class_w.as_ptr()),
                    ..Default::default()
                };
                // May already be registered if re-initialized; ignore duplicate-class error.
                let _ = RegisterClassExW(&wc);

                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(class_w.as_ptr()),
                    PCWSTR(title_w.as_ptr()),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinstance),
                    None,
                )
                .map_err(|e| warn!("Tray hidden window init skipped: {e}"))
                .ok()?;

                let (hicon, owns_icon) = load_tray_icon(hinstance);
                let taskbar_msg_w = to_wide_nul("TaskbarCreated");
                let taskbar_created_msg = RegisterWindowMessageW(PCWSTR(taskbar_msg_w.as_ptr()));

                let state = Arc::new(TrayState {
                    cmd_tx,
                    zh: AtomicBool::new(true),
                    last_notification_room: Mutex::new(None),
                    tooltip: Mutex::new("Parley Workbench".to_string()),
                    taskbar_created_msg,
                    hicon_raw: hicon.0 as isize,
                });
                let userdata_ptr = Arc::into_raw(Arc::clone(&state));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, userdata_ptr as isize);

                if !add_tray_icon(hwnd, hicon, "Parley Workbench") {
                    warn!("Shell_NotifyIconW(NIM_ADD) failed; tray icon unavailable");
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(hwnd);
                    drop(Arc::from_raw(userdata_ptr));
                    if owns_icon && !hicon.is_invalid() {
                        let _ = DestroyIcon(hicon);
                    }
                    return None;
                }

                Some(Self {
                    hwnd,
                    hicon,
                    owns_icon,
                    state,
                    userdata_ptr,
                })
            }
        }

        fn set_tooltip(&self, text: &str) {
            if let Ok(mut g) = self.state.tooltip.lock() {
                *g = text.to_string();
            }
            let mut nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_UID,
                uFlags: NIF_TIP,
                ..Default::default()
            };
            copy_utf16_truncated(text, &mut nid.szTip);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }

        fn set_lang(&self, zh: bool) {
            self.state.zh.store(zh, Ordering::Relaxed);
        }

        fn show_notification(&self, title: &str, body: &str, room_id: Option<String>) {
            if let Ok(mut g) = self.state.last_notification_room.lock() {
                *g = room_id;
            }
            let mut nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_UID,
                uFlags: NIF_INFO,
                dwInfoFlags: NIIF_NONE | NIIF_RESPECT_QUIET_TIME,
                ..Default::default()
            };
            copy_utf16_truncated(title, &mut nid.szInfoTitle);
            copy_utf16_truncated(body, &mut nid.szInfo);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    }

    impl Drop for NativeTray {
        fn drop(&mut self) {
            unsafe {
                let nid = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: self.hwnd,
                    uID: TRAY_UID,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
                drop(Arc::from_raw(self.userdata_ptr));
                if self.owns_icon && !self.hicon.is_invalid() {
                    let _ = DestroyIcon(self.hicon);
                }
            }
        }
    }

    /// True if the current Win32 foreground window belongs to the Windows taskbar or notification
    /// overflow flyout (which steals focus right before a tray left-click fires).
    fn is_foreground_taskbar() -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return false;
            }
            let mut buf = [0u16; 128];
            let len = GetClassNameW(fg, &mut buf);
            if len <= 0 {
                return false;
            }
            let class_name = String::from_utf16_lossy(&buf[..len as usize]);
            matches!(
                class_name.as_str(),
                "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "NotifyIconOverflowWindow"
                    | "TopLevelWindowForOverflowXamlIsland"
            )
        }
    }

    /// True if the foreground window currently belongs to this Parley process and is visible and
    /// not minimized.
    pub fn is_process_window_foreground_visible() -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return false;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut pid));
            pid == std::process::id()
                && IsWindowVisible(fg).as_bool()
                && !IsIconic(fg).as_bool()
        }
    }

    pub struct DesktopIntegration {
        tray: Option<NativeTray>,
        hotkey_manager: Option<GlobalHotKeyManager>,
        registered_hotkey: Option<HotKey>,
        cmd_tx: broadcast::Sender<DesktopCommand>,
        last_deactivated_at: Option<Instant>,
    }

    impl DesktopIntegration {
        /// Initialize system tray & optional global hotkey on the UI thread (Win32 message loop).
        pub fn init(initial_hotkey: &str, cmd_tx: broadcast::Sender<DesktopCommand>) -> Self {
            let tray = NativeTray::new(cmd_tx.clone());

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
                tray,
                hotkey_manager,
                registered_hotkey: None,
                cmd_tx,
                last_deactivated_at: None,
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
            if let Some(tray) = self.tray.as_ref() {
                tray.set_tooltip(text);
            }
        }

        /// Update the tray popup menu language (`true` = Chinese, `false` = English).
        pub fn set_tray_lang(&self, zh: bool) {
            if let Some(tray) = self.tray.as_ref() {
                tray.set_lang(zh);
            }
        }

        /// Show a native Windows 11 toast notification via `Shell_NotifyIconW(NIF_INFO)`.
        pub fn show_notification(&self, title: &str, body: &str, room_id: Option<String>) {
            if let Some(tray) = self.tray.as_ref() {
                tray.show_notification(title, body, room_id);
            }
        }

        pub fn note_window_activation(&mut self, active: bool) {
            if active {
                self.last_deactivated_at = None;
            } else {
                self.last_deactivated_at = Some(Instant::now());
            }
        }

        /// Decide whether `ToggleWindow` should minimize the existing window instead of restoring.
        pub fn should_minimize_on_toggle(&mut self, gpui_active: bool) -> bool {
            let just_blurred_by_taskbar = self
                .last_deactivated_at
                .map(|t| t.elapsed() <= Duration::from_millis(400))
                .unwrap_or(false)
                && is_foreground_taskbar();
            let minimize = gpui_active
                || is_process_window_foreground_visible()
                || just_blurred_by_taskbar;
            if minimize {
                self.last_deactivated_at = None;
            }
            minimize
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
        pub fn set_tray_lang(&self, _zh: bool) {}
        pub fn show_notification(&self, _title: &str, _body: &str, _room_id: Option<String>) {}
        pub fn note_window_activation(&mut self, _active: bool) {}
        pub fn should_minimize_on_toggle(&mut self, gpui_active: bool) -> bool {
            gpui_active
        }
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

/// Show a native desktop notification (Win11 toast via `Shell_NotifyIconW(NIF_INFO)`).
/// Works on both installed and portable `.exe` builds. Privacy rule: pass room/vendor status
/// metadata only — never message or code content.
pub fn show_notification(cx: &mut gpui::App, title: &str, body: &str, room_id: Option<String>) {
    if cx.has_global::<DesktopIntegration>() {
        cx.global::<DesktopIntegration>()
            .show_notification(title, body, room_id);
    }
}

/// Switch the tray popup menu language (`true` = Chinese, `false` = English).
pub fn set_tray_lang(cx: &mut gpui::App, zh: bool) {
    if cx.has_global::<DesktopIntegration>() {
        cx.global::<DesktopIntegration>().set_tray_lang(zh);
    }
}

/// Track main window activation transitions so clicking the tray icon while Parley is active
/// can still distinguish taskbar focus-steal from Parley being in the background.
pub fn note_window_activation(cx: &mut gpui::App, active: bool) {
    if cx.has_global::<DesktopIntegration>() {
        cx.global_mut::<DesktopIntegration>()
            .note_window_activation(active);
    }
}

pub fn should_minimize_on_toggle(cx: &mut gpui::App, gpui_active: bool) -> bool {
    if cx.has_global::<DesktopIntegration>() {
        cx.global_mut::<DesktopIntegration>()
            .should_minimize_on_toggle(gpui_active)
    } else {
        gpui_active
    }
}

pub fn create_desktop_channel() -> broadcast::Sender<DesktopCommand> {
    let (tx, _) = broadcast::channel(64);
    tx
}

#[cfg(test)]
mod tests {
    use super::copy_utf16_truncated;

    fn decode_cstr(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).expect("must be NUL terminated");
        String::from_utf16(&buf[..end]).expect("must be valid UTF-16 without split surrogates")
    }

    #[test]
    fn utf16_truncation_keeps_short_ascii_and_cjk() {
        let mut title = [0u16; 64];
        copy_utf16_truncated("Parley · 代码审查", &mut title);
        assert_eq!(decode_cstr(&title), "Parley · 代码审查");
    }

    #[test]
    fn utf16_truncation_respects_title_and_body_limits_with_surrogates() {
        // 40 emoji = 80 UTF-16 code units (> 63). Must not split a surrogate pair.
        let emojis = "🎉".repeat(40);
        let mut title = [0u16; 64];
        copy_utf16_truncated(&emojis, &mut title);
        let end = title.iter().position(|&c| c == 0).unwrap();
        assert!(end <= 63);
        let decoded = decode_cstr(&title);
        assert!(decoded.ends_with('…'));
        // 31 emojis = 62 code units + '…' (1) = 63 code units.
        assert_eq!(decoded.chars().count(), 32);

        // Odd boundary: 1 ASCII + 35 emoji -> 1 + 60 + '…' = 62 code units, never splits 31st emoji.
        let mixed = format!("a{}", "🚀".repeat(35));
        let mut title2 = [0u16; 64];
        copy_utf16_truncated(&mixed, &mut title2);
        let end2 = title2.iter().position(|&c| c == 0).unwrap();
        assert!(end2 <= 63);
        let decoded2 = decode_cstr(&title2);
        assert!(decoded2.starts_with("a🚀"));
        assert!(decoded2.ends_with('…'));

        // Body limit <= 255 UTF-16 code units.
        let long_body = "你好世界".repeat(80);
        let mut body = [0u16; 256];
        copy_utf16_truncated(&long_body, &mut body);
        let body_end = body.iter().position(|&c| c == 0).unwrap();
        assert!(body_end <= 255);
        assert!(decode_cstr(&body).ends_with('…'));
    }

    #[test]
    fn utf16_truncation_strips_embedded_nuls() {
        let mut buf = [0u16; 16];
        copy_utf16_truncated("ab\0cd", &mut buf);
        assert_eq!(decode_cstr(&buf), "abcd");
    }

    #[test]
    fn shell_path_normalization_strips_verbatim_prefixes() {
        use std::path::Path;
        assert_eq!(
            super::strip_verbatim_prefix_for_shell(Path::new(r"\\?\C:\Users\cys\pic.png")),
            r"C:\Users\cys\pic.png"
        );
        assert_eq!(
            super::strip_verbatim_prefix_for_shell(Path::new(r"\\?\UNC\server\share\pic.png")),
            r"\\server\share\pic.png"
        );
        assert_eq!(
            super::strip_verbatim_prefix_for_shell(Path::new(r"D:\data\pic.png")),
            r"D:\data\pic.png"
        );
    }

    #[test]
    fn open_file_default_rejects_missing_file() {
        let missing = std::env::temp_dir().join("parley-definitely-missing-file-9f8e7d6c.png");
        assert!(super::open_file_default(&missing).is_err());
    }

    #[test]
    fn convert_dib_to_bmp_handles_v3_and_v4_v5_bitfields_headers() {
        // V3 (40-byte) BI_BITFIELDS adds 12 mask bytes -> pixel_offset = 14 + 40 + 12 = 66.
        let mut dib_v3 = vec![0u8; 40 + 12 + 16];
        dib_v3[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib_v3[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib_v3[16..20].copy_from_slice(&3u32.to_le_bytes());
        let bmp_v3 = super::convert_dib_to_bmp(&dib_v3).expect("valid V3 DIB");
        assert_eq!(&bmp_v3[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp_v3[10..14].try_into().unwrap()), 66);

        // V4 (108-byte) BI_BITFIELDS embeds masks -> pixel_offset = 14 + 108 = 122 (no +12).
        let mut dib_v4 = vec![0u8; 108 + 16];
        dib_v4[0..4].copy_from_slice(&108u32.to_le_bytes());
        dib_v4[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib_v4[16..20].copy_from_slice(&3u32.to_le_bytes());
        let bmp_v4 = super::convert_dib_to_bmp(&dib_v4).expect("valid V4 DIB");
        assert_eq!(u32::from_le_bytes(bmp_v4[10..14].try_into().unwrap()), 122);

        // V5 (124-byte) BI_BITFIELDS embeds masks -> pixel_offset = 14 + 124 = 138.
        let mut dib_v5 = vec![0u8; 124 + 16];
        dib_v5[0..4].copy_from_slice(&124u32.to_le_bytes());
        dib_v5[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib_v5[16..20].copy_from_slice(&3u32.to_le_bytes());
        let bmp_v5 = super::convert_dib_to_bmp(&dib_v5).expect("valid V5 DIB");
        assert_eq!(u32::from_le_bytes(bmp_v5[10..14].try_into().unwrap()), 138);

        // Truncated DIB rejected cleanly.
        assert!(super::convert_dib_to_bmp(&[0u8; 20]).is_none());
    }
}
