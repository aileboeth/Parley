//! Opening a file the user clicked in a message.
//!
//! Unlike [`ParleyEngine::read_room_file`] (which other programs can call and which stays inside
//! the workspace), this follows a click in the window: any local file, except credentials.

use std::path::{Path, PathBuf};

use crate::config::strip_verbatim_prefix;
use crate::engine::ParleyEngine;
use crate::error::{ParleyError, Result};
use crate::rooms::models::RoomFilePreview;
use crate::rooms::orchestrator::{is_sensitive_preview_path, parse_room_file_spec};

const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 40 * 1024 * 1024;
/// Lines shown at once; the window draws them all.
const MAX_LINES: usize = 2_000;

pub const KIND_TEXT: &str = "text";
pub const KIND_MARKDOWN: &str = "markdown";
pub const KIND_IMAGE: &str = "image";
pub const KIND_FOLDER: &str = "folder";
/// Shown with its name and size only; opens in its own program.
pub const KIND_OTHER: &str = "other";

fn refuse(why: &str) -> ParleyError {
    ParleyError::InvalidInput(why.to_string())
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

impl ParleyEngine {
    /// Preview of `spec`: a path, optionally with `:line`, `#L10-L20` or as a `file://` link.
    /// Relative paths are looked up in the room's folder, then in the members' own worktrees
    /// (work on an isolated branch that has not been merged yet).
    pub fn open_room_file(&self, room_id: &str, spec: &str) -> Result<RoomFilePreview> {
        let Some(room) = self.inner.storage.get_room(room_id)? else {
            return Err(ParleyError::NotFound(format!("Room `{room_id}` not found")));
        };
        let parsed = parse_room_file_spec(spec)?;
        let wanted = parsed.cleaned_path.clone();
        // Merely looking at `\\server\share` would sign in to that server.
        if wanted.starts_with("//") {
            return Err(refuse("不能打开网络路径"));
        }
        if is_sensitive_preview_path(&wanted) {
            return Err(refuse("这个文件可能存着密钥，不在这里打开"));
        }
        let mut places: Vec<PathBuf> = Vec::new();
        if parsed.is_absolute {
            places.push(PathBuf::from(&wanted));
        } else {
            places.push(if room.repo_path.is_empty() {
                self.config_snapshot().rooms_dir().join(room_id).join("workspace")
            } else {
                PathBuf::from(&room.repo_path)
            });
            for member in self.inner.storage.list_room_members(room_id)? {
                if !member.session_cwd.is_empty() {
                    places.push(PathBuf::from(member.session_cwd));
                }
            }
            for place in &mut places {
                place.push(&wanted);
            }
        }
        let found = places
            .iter()
            .find_map(|p| std::fs::canonicalize(p).ok())
            .ok_or_else(|| ParleyError::NotFound(format!("找不到 {wanted}")))?;
        let path = strip_verbatim_prefix(found);
        let shown = path.to_string_lossy().replace('\\', "/");
        // A link may lead somewhere else than its name says.
        if shown.starts_with("//") {
            return Err(refuse("不能打开网络路径"));
        }
        if is_sensitive_preview_path(&shown) {
            return Err(refuse("这个文件可能存着密钥，不在这里打开"));
        }

        let meta = std::fs::metadata(&path)?;
        let mut preview = RoomFilePreview {
            room_id: room_id.to_string(),
            rel_path: wanted,
            abs_path: path.to_string_lossy().to_string(),
            total_lines: 0,
            start_line: 1,
            end_line: 0,
            truncated: false,
            size_bytes: meta.len(),
            content: String::new(),
            focus_line: parsed.focus_line,
            kind: KIND_OTHER.to_string(),
        };
        if meta.is_dir() {
            preview.kind = KIND_FOLDER.to_string();
            return Ok(preview);
        }
        let ext = extension(&path);
        let image = matches!(
            ext.as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "svg"
        );
        if image && meta.len() <= MAX_IMAGE_BYTES {
            preview.kind = KIND_IMAGE.to_string();
            return Ok(preview);
        }
        if meta.len() > MAX_TEXT_BYTES {
            return Ok(preview);
        }
        let Some(text) = decode_text(&std::fs::read(&path)?) else {
            return Ok(preview);
        };
        let markdown = matches!(ext.as_str(), "md" | "markdown" | "mdx");
        preview.kind = if markdown { KIND_MARKDOWN } else { KIND_TEXT }.to_string();
        let lines: Vec<&str> = text.lines().collect();
        preview.total_lines = lines.len();
        let target = parsed.focus_line.or(parsed.parsed_start).unwrap_or(1).max(1);
        // Everything when it fits; otherwise the part around the line asked for.
        let start = if lines.len() <= MAX_LINES {
            0
        } else {
            target.saturating_sub(MAX_LINES / 3).min(lines.len() - MAX_LINES)
        };
        let end = (start + MAX_LINES).min(lines.len());
        preview.start_line = start + 1;
        preview.end_line = end;
        preview.truncated = end - start < lines.len();
        preview.content = lines[start..end].join("\n");
        if preview.focus_line.is_none() {
            preview.focus_line = parsed.parsed_start;
        }
        Ok(preview)
    }
}

/// Text in UTF-8, UTF-16 with a byte order mark, or the system's code page (GBK on Chinese
/// Windows). `None` for binary data.
fn decode_text(bytes: &[u8]) -> Option<String> {
    let utf16 = |body: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = body.chunks_exact(2).map(|c| unit([c[0], c[1]])).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, body @ ..] => return Some(utf16(body, u16::from_le_bytes)),
        [0xFE, 0xFF, body @ ..] => return Some(utf16(body, u16::from_be_bytes)),
        _ => {}
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if body.iter().take(64 * 1024).any(|b| *b == 0) {
        return None;
    }
    match std::str::from_utf8(body) {
        Ok(s) => Some(s.to_string()),
        Err(_) => decode_system_code_page(body),
    }
}

#[cfg(windows)]
fn decode_system_code_page(bytes: &[u8]) -> Option<String> {
    use windows::Win32::Globalization::{MultiByteToWideChar, CP_ACP, MB_ERR_INVALID_CHARS};
    unsafe {
        let len = MultiByteToWideChar(CP_ACP, MB_ERR_INVALID_CHARS, bytes, None);
        if len <= 0 {
            return None;
        }
        let mut wide = vec![0u16; len as usize];
        let len = MultiByteToWideChar(CP_ACP, MB_ERR_INVALID_CHARS, bytes, Some(&mut wide));
        (len > 0).then(|| String::from_utf16_lossy(&wide[..len as usize]))
    }
}

#[cfg(not(windows))]
fn decode_system_code_page(_bytes: &[u8]) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_in_common_encodings_is_read_and_binary_is_not() {
        assert_eq!(decode_text("\u{feff}你好".as_bytes()).unwrap(), "你好");
        let wide: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain("镜头 1".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(decode_text(&wide).unwrap(), "镜头 1");
        assert!(decode_text(b"PK\x03\x04\x00\x00").is_none());
    }
}
