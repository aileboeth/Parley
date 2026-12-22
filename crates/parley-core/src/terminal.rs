//! Native ConPTY pseudo-terminal manager (`portable-pty` + `vt100` screen buffer).
//!
//! Provides both raw byte events and styled screen snapshots so GPUI frontends can render
//! interactive repo / worktree shells or isolated `claude /login` sessions directly in-app.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::config::ParleyConfig;
use crate::error::{ParleyError, Result};
use crate::models::Vendor;
use crate::storage::utc_now_iso;

const DEFAULT_SCROLLBACK: usize = 2000;
const MAX_RAW_RING_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSpawnRequest {
    pub cwd: PathBuf,
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
    #[serde(default)]
    pub label: String,
}

fn default_cols() -> u16 {
    120
}

fn default_rows() -> u16 {
    32
}

impl TerminalSpawnRequest {
    pub fn shell(cwd: impl Into<PathBuf>, label: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            program: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cols: default_cols(),
            rows: default_rows(),
            label: label.into(),
        }
    }

    /// Spawn an interactive `claude auth login` session in the embedded terminal.
    ///
    /// When `isolated_claude_home` is `Some(dir)`, pins `CLAUDE_CONFIG_DIR` to that isolated
    /// directory; when `None`, signs into the user's System Default Claude Code account.
    pub fn claude_login(isolated_claude_home: Option<&Path>, claude_bin: Option<&str>) -> Self {
        let mut env = BTreeMap::new();
        let (cwd, label) = match isolated_claude_home {
            Some(dir) => {
                let _ = std::fs::create_dir_all(dir);
                env.insert(
                    "CLAUDE_CONFIG_DIR".to_string(),
                    dir.to_string_lossy().to_string(),
                );
                (dir.to_path_buf(), "Claude Seat Login".to_string())
            }
            None => (
                dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
                "Claude Login".to_string(),
            ),
        };
        let program = claude_bin
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "claude".to_string());
        Self {
            cwd,
            program: Some(program),
            args: vec!["auth".to_string(), "login".to_string()],
            env,
            cols: 100,
            rows: 28,
            label,
        }
    }

    /// Spawn an interactive shell pre-configured for one-time isolated Claude seat login.
    pub fn claude_isolated_login(claude_home: &Path, claude_bin: Option<&str>) -> Self {
        Self::claude_login(Some(claude_home), claude_bin)
    }

    /// Spawn an interactive `codex login` session in the embedded terminal.
    ///
    /// Deliberately does NOT pin `CODEX_HOME` to Parley's shadow home: `prepare_codex_shadow_home`
    /// syncs `auth.json` from the user's real `$CODEX_HOME` / `~/.codex` into the shadow home.
    pub fn codex_login(codex_bin: Option<&str>) -> Self {
        let program = codex_bin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "codex".to_string());
        Self {
            cwd: dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            program: Some(program),
            args: vec!["login".to_string()],
            env: BTreeMap::new(),
            cols: 100,
            rows: 28,
            label: "Codex Login".to_string(),
        }
    }

    /// Spawn an interactive `agy login` session in the embedded terminal with auto-update disabled.
    pub fn agy_login(agy_bin: Option<&str>) -> Self {
        let program = agy_bin
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "agy".to_string());
        let mut env = BTreeMap::new();
        env.insert(
            "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
            "true".to_string(),
        );
        Self {
            cwd: dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")),
            program: Some(program),
            args: vec!["login".to_string()],
            env,
            cols: 100,
            rows: 28,
            label: "Antigravity Login".to_string(),
        }
    }

    /// Build the interactive login terminal spawn request for any official vendor CLI.
    pub fn vendor_login(
        vendor: Vendor,
        cfg: &ParleyConfig,
        bin_override: Option<&str>,
    ) -> Self {
        let custom_bin = bin_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match vendor {
            Vendor::Claude => {
                let isolated = cfg.isolate_claude_home.then(|| cfg.claude_home());
                let bin = custom_bin.or_else(crate::runners::claude::find_claude_binary);
                Self::claude_login(isolated.as_deref(), bin.as_deref())
            }
            Vendor::Codex => {
                let bin = custom_bin.or_else(crate::runners::codex::find_codex_binary);
                Self::codex_login(bin.as_deref())
            }
            Vendor::Agy => {
                let bin = custom_bin.or_else(crate::runners::agy::find_agy_binary);
                Self::agy_login(bin.as_deref())
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSessionInfo {
    pub session_id: String,
    pub label: String,
    pub cwd: String,
    pub program: String,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TermColor {
    Default,
    Indexed { index: u8 },
    Rgb { r: u8, g: u8, b: u8 },
}

impl From<vt100::Color> for TermColor {
    fn from(value: vt100::Color) -> Self {
        match value {
            vt100::Color::Default => TermColor::Default,
            vt100::Color::Idx(index) => TermColor::Indexed { index },
            vt100::Color::Rgb(r, g, b) => TermColor::Rgb { r, g, b },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSpan {
    pub text: String,
    pub fg: TermColor,
    pub bg: TermColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRow {
    pub spans: Vec<TerminalSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalScreenSnapshot {
    pub session_id: String,
    pub cols: u16,
    pub rows: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub cursor_visible: bool,
    pub title: String,
    pub alternate_screen: bool,
    pub scrollback_len: usize,
    pub scrollback_offset: usize,
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub lines: Vec<TerminalRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalEvent {
    Output { session_id: String, data: String },
    ScreenUpdated { session_id: String },
    Exited { session_id: String, exit_code: Option<i32> },
}

struct SessionState {
    info: TerminalSessionInfo,
    parser: vt100::Parser,
    raw_ring: VecDeque<u8>,
}

/// Answer the VT status queries ConPTY blocks on (`ESC[6n` cursor position, `ESC[5n` status,
/// `ESC[c` / `ESC[0c` device attributes). `tail` carries up to 3 unanswered bytes between reads
/// so a query split across two reads is still seen; bytes of an answered query are never kept,
/// so a query ending a read is not answered twice.
pub(crate) fn answer_vt_queries(
    tail: &mut Vec<u8>,
    chunk: &[u8],
    cursor_row: u16,
    cursor_col: u16,
) -> Vec<u8> {
    let mut scan = Vec::with_capacity(tail.len() + chunk.len());
    scan.extend_from_slice(tail);
    scan.extend_from_slice(chunk);

    let mut reply: Vec<u8> = Vec::new();
    let mut idx = 0usize;
    let mut consumed = 0usize;
    while idx < scan.len() {
        let rest = &scan[idx..];
        let matched = if rest.starts_with(b"\x1b[6n") {
            reply.extend_from_slice(format!("\x1b[{};{}R", cursor_row + 1, cursor_col + 1).as_bytes());
            4
        } else if rest.starts_with(b"\x1b[5n") {
            reply.extend_from_slice(b"\x1b[0n");
            4
        } else if rest.starts_with(b"\x1b[0c") {
            reply.extend_from_slice(b"\x1b[?62;c");
            4
        } else if rest.starts_with(b"\x1b[c") {
            reply.extend_from_slice(b"\x1b[?62;c");
            3
        } else {
            0
        };
        if matched > 0 {
            idx += matched;
            consumed = idx;
        } else {
            idx += 1;
        }
    }
    let keep_from = consumed.max(scan.len().saturating_sub(3));
    tail.clear();
    tail.extend_from_slice(&scan[keep_from..]);
    reply
}

/// Record the child's exit once. Returns true for the caller that made the transition.
fn mark_exited(state: &Mutex<SessionState>, exit_code: Option<i32>) -> bool {
    let mut st = state.lock().expect("terminal state lock");
    if !st.info.alive {
        return false;
    }
    st.info.alive = false;
    st.info.exit_code = exit_code;
    true
}

struct TerminalSession {
    /// `None` once the child has exited and the pseudoconsole was closed.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    state: Arc<Mutex<SessionState>>,
}

pub struct TerminalManager {
    sessions: Mutex<HashMap<String, Arc<TerminalSession>>>,
    events_tx: broadcast::Sender<TerminalEvent>,
}

impl TerminalManager {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(1024);
        Self {
            sessions: Mutex::new(HashMap::new()),
            events_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TerminalEvent> {
        self.events_tx.subscribe()
    }

    pub fn spawn(&self, req: TerminalSpawnRequest) -> Result<TerminalSessionInfo> {
        if !req.cwd.is_dir() {
            return Err(ParleyError::Terminal(format!(
                "Terminal cwd does not exist: {}",
                req.cwd.display()
            )));
        }

        let cols = req.cols.max(20);
        let rows = req.rows.max(5);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| ParleyError::Terminal(format!("openpty failed: {e}")))?;

        let (program, default_args): (String, Vec<String>) = match req.program {
            Some(ref p) if !p.trim().is_empty() => (p.trim().to_string(), req.args.clone()),
            _ => {
                #[cfg(windows)]
                {
                    (
                        "powershell.exe".to_string(),
                        vec!["-NoLogo".to_string()],
                    )
                }
                #[cfg(not(windows))]
                {
                    let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
                    (sh, Vec::new())
                }
            }
        };

        let mut cmd = CommandBuilder::new(&program);
        for arg in &default_args {
            cmd.arg(arg);
        }
        cmd.cwd(&req.cwd);
        // Preserve proxy safety defaults inside embedded shells as well.
        cmd.env("NO_PROXY", "127.0.0.1,localhost,::1");
        cmd.env("no_proxy", "127.0.0.1,localhost,::1");
        // `portable-pty` starts from the registry's variables, not from this process.
        for (k, v) in crate::network::child_env() {
            cmd.env(k, v);
        }
        cmd.env("TERM", "xterm-256color");
        for blocked in crate::runners::claude::CLAUDE_HOST_ENV_VARS {
            cmd.env_remove(blocked);
        }
        let (key, value) = crate::runners::claude::CLAUDE_NO_SELF_UPDATE;
        cmd.env(key, value);
        for (k, v) in &req.env {
            cmd.env(k, v);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| ParleyError::Terminal(format!("Failed to spawn `{program}`: {e}")))?;
        drop(pair.slave);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| ParleyError::Terminal(format!("Failed to clone PTY reader: {e}")))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| ParleyError::Terminal(format!("Failed to take PTY writer: {e}")))?;

        let session_id = format!("term_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let label = if req.label.trim().is_empty() {
            req.cwd
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("shell")
                .to_string()
        } else {
            req.label.trim().to_string()
        };

        let info = TerminalSessionInfo {
            session_id: session_id.clone(),
            label,
            cwd: req.cwd.to_string_lossy().to_string(),
            program,
            cols,
            rows,
            alive: true,
            exit_code: None,
            created_at: utc_now_iso(),
        };

        let state = Arc::new(Mutex::new(SessionState {
            info: info.clone(),
            parser: vt100::Parser::new(rows, cols, DEFAULT_SCROLLBACK),
            raw_ring: VecDeque::with_capacity(4096),
        }));

        let session = Arc::new(TerminalSession {
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(writer),
            child: Mutex::new(child),
            state: state.clone(),
        });

        self.sessions
            .lock()
            .expect("terminal sessions lock")
            .insert(session_id.clone(), session.clone());

        let events_tx = self.events_tx.clone();
        let sid_clone = session_id.clone();
        let session_weak = Arc::downgrade(&session);

        thread::spawn(move || {
            let mut r = reader;
            let mut buf = [0u8; 4096];
            // Small sliding window to catch VT queries split across read boundaries
            // (Win11 26H2 ConPTY blocks until the terminal answers `ESC[6n` CPR!).
            let mut query_tail: Vec<u8> = Vec::with_capacity(16);
            loop {
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &buf[..n];
                        let (cursor_row, cursor_col) = {
                            let mut st = state.lock().expect("terminal state lock");
                            st.parser.process(chunk);
                            for &b in chunk {
                                if st.raw_ring.len() >= MAX_RAW_RING_BYTES {
                                    st.raw_ring.pop_front();
                                }
                                st.raw_ring.push_back(b);
                            }
                            st.parser.screen().cursor_position()
                        };

                        // Respond to standard VT100/ConPTY status queries so Windows ConPTY
                        // never stalls waiting for a Cursor Position Report.
                        let reply =
                            answer_vt_queries(&mut query_tail, chunk, cursor_row, cursor_col);
                        if !reply.is_empty() {
                            if let Some(sess) = session_weak.upgrade() {
                                if let Ok(mut w) = sess.writer.lock() {
                                    let _ = w.write_all(&reply);
                                    let _ = w.flush();
                                }
                            }
                        }

                        let text = String::from_utf8_lossy(chunk).into_owned();
                        let _ = events_tx.send(TerminalEvent::Output {
                            session_id: sid_clone.clone(),
                            data: text,
                        });
                        let _ = events_tx.send(TerminalEvent::ScreenUpdated {
                            session_id: sid_clone.clone(),
                        });
                    }
                    Err(_) => break,
                }
            }

            // EOF: report the exit unless the waiter already did. Never block on `wait()` while
            // holding the child lock (`kill` needs it).
            let exited = session_weak.upgrade().and_then(|sess| {
                let mut child = sess.child.lock().ok()?;
                child.try_wait().ok().flatten().map(|st| st.exit_code() as i32)
            });
            if let Some(code) = exited {
                if mark_exited(&state, Some(code)) {
                    let _ = events_tx.send(TerminalEvent::Exited {
                        session_id: sid_clone,
                        exit_code: Some(code),
                    });
                }
            }
        });

        // Exit waiter. ConPTY keeps the output pipe open after the child exits (until the
        // pseudoconsole is closed), so the reader above never sees EOF by itself and the
        // session would look alive forever. Poll the child; on exit report it and close the
        // pseudoconsole, which lets the reader drain the remaining output and finish.
        let waiter_session = Arc::downgrade(&session);
        let waiter_tx = self.events_tx.clone();
        let waiter_sid = session_id.clone();
        thread::spawn(move || loop {
            thread::sleep(std::time::Duration::from_millis(100));
            // Gone once `kill` removed it from the manager.
            let Some(sess) = waiter_session.upgrade() else {
                break;
            };
            let status = match sess.child.lock() {
                Ok(mut child) => child.try_wait(),
                Err(_) => break,
            };
            match status {
                Ok(Some(st)) => {
                    let code = Some(st.exit_code() as i32);
                    if mark_exited(&sess.state, code) {
                        let _ = waiter_tx.send(TerminalEvent::Exited {
                            session_id: waiter_sid.clone(),
                            exit_code: code,
                        });
                    }
                    if let Ok(mut master) = sess.master.lock() {
                        master.take();
                    }
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
        });

        Ok(info)
    }

    pub fn list(&self) -> Vec<TerminalSessionInfo> {
        let sessions = self.sessions.lock().expect("terminal sessions lock");
        let mut out: Vec<TerminalSessionInfo> = sessions
            .values()
            .map(|s| s.state.lock().expect("terminal state lock").info.clone())
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        out
    }

    fn get_session(&self, session_id: &str) -> Result<Arc<TerminalSession>> {
        self.sessions
            .lock()
            .expect("terminal sessions lock")
            .get(session_id)
            .cloned()
            .ok_or_else(|| ParleyError::NotFound(format!("Terminal session not found: {session_id}")))
    }

    pub fn write(&self, session_id: &str, data: &[u8]) -> Result<()> {
        let sess = self.get_session(session_id)?;
        let mut writer = sess.writer.lock().expect("terminal writer lock");
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    pub fn resize(&self, session_id: &str, cols: u16, rows: u16) -> Result<()> {
        let cols = cols.max(20);
        let rows = rows.max(5);
        let sess = self.get_session(session_id)?;
        {
            let master = sess.master.lock().expect("terminal master lock");
            let Some(master) = master.as_ref() else {
                return Err(ParleyError::Terminal(format!(
                    "Terminal session {session_id} has exited"
                )));
            };
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|e| ParleyError::Terminal(format!("PTY resize failed: {e}")))?;
        }
        {
            let mut st = sess.state.lock().expect("terminal state lock");
            st.parser.set_size(rows, cols);
            st.info.cols = cols;
            st.info.rows = rows;
        }
        let _ = self.events_tx.send(TerminalEvent::ScreenUpdated {
            session_id: session_id.to_string(),
        });
        Ok(())
    }

    /// Snapshot the current visible terminal grid merged into styled spans per row.
    pub fn screen_snapshot(
        &self,
        session_id: &str,
        scrollback_offset: usize,
    ) -> Result<TerminalScreenSnapshot> {
        let sess = self.get_session(session_id)?;
        let mut st = sess.state.lock().expect("terminal state lock");

        st.parser.set_scrollback(scrollback_offset);
        let actual_offset = st.parser.screen().scrollback();
        // Probe total scrollback capacity by temporarily seeking to max.
        st.parser.set_scrollback(usize::MAX);
        let max_scrollback = st.parser.screen().scrollback();
        st.parser.set_scrollback(actual_offset);

        let screen = st.parser.screen();
        let (rows, cols) = screen.size();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let cursor_visible = !screen.hide_cursor();
        let title = screen.title().to_string();
        let alternate_screen = screen.alternate_screen();

        let mut lines = Vec::with_capacity(rows as usize);
        for r in 0..rows {
            let mut spans: Vec<TerminalSpan> = Vec::new();
            for c in 0..cols {
                let Some(cell) = screen.cell(r, c) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let fg = TermColor::from(cell.fgcolor());
                let bg = TermColor::from(cell.bgcolor());
                let bold = cell.bold();
                let italic = cell.italic();
                let underline = cell.underline();
                let inverse = cell.inverse();
                let text = if cell.has_contents() {
                    cell.contents()
                } else {
                    " ".to_string()
                };

                if let Some(last) = spans.last_mut() {
                    if last.fg == fg
                        && last.bg == bg
                        && last.bold == bold
                        && last.italic == italic
                        && last.underline == underline
                        && last.inverse == inverse
                    {
                        last.text.push_str(&text);
                        continue;
                    }
                }
                spans.push(TerminalSpan {
                    text,
                    fg,
                    bg,
                    bold,
                    italic,
                    underline,
                    inverse,
                });
            }
            lines.push(TerminalRow { spans });
        }

        // Restore live bottom view so future writes advance naturally.
        st.parser.set_scrollback(0);

        Ok(TerminalScreenSnapshot {
            session_id: session_id.to_string(),
            cols,
            rows,
            cursor_row,
            cursor_col,
            cursor_visible,
            title,
            alternate_screen,
            scrollback_len: max_scrollback,
            scrollback_offset: actual_offset,
            alive: st.info.alive,
            exit_code: st.info.exit_code,
            lines,
        })
    }

    pub fn raw_tail(&self, session_id: &str, max_bytes: usize) -> Result<String> {
        let sess = self.get_session(session_id)?;
        let st = sess.state.lock().expect("terminal state lock");
        let len = st.raw_ring.len();
        let start = len.saturating_sub(max_bytes);
        let slice: Vec<u8> = st.raw_ring.iter().skip(start).copied().collect();
        Ok(String::from_utf8_lossy(&slice).into_owned())
    }

    pub fn kill(&self, session_id: &str) -> Result<bool> {
        let removed = self
            .sessions
            .lock()
            .expect("terminal sessions lock")
            .remove(session_id);
        let Some(sess) = removed else {
            return Ok(false);
        };
        if let Ok(mut child) = sess.child.lock() {
            let _ = child.kill();
        }
        Ok(true)
    }

    pub fn kill_all(&self) {
        let all: Vec<Arc<TerminalSession>> = {
            let mut map = self.sessions.lock().expect("terminal sessions lock");
            map.drain().map(|(_, v)| v).collect()
        };
        for sess in all {
            if let Ok(mut child) = sess.child.lock() {
                let _ = child.kill();
            }
        }
    }
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::answer_vt_queries;

    #[test]
    fn vt_queries_are_answered_once_even_across_reads() {
        let mut tail = Vec::new();
        // A device-attributes query that ends one read must not be answered again next read.
        assert_eq!(answer_vt_queries(&mut tail, b"abc\x1b[c", 0, 0), b"\x1b[?62;c");
        assert_eq!(answer_vt_queries(&mut tail, b"xyz", 0, 0), b"");
        // A cursor-position query split across two reads is answered once, on the second.
        assert_eq!(answer_vt_queries(&mut tail, b"..\x1b[", 4, 9), b"");
        assert_eq!(answer_vt_queries(&mut tail, b"6n", 4, 9), b"\x1b[5;10R");
        assert_eq!(answer_vt_queries(&mut tail, b"", 4, 9), b"");
    }
}
