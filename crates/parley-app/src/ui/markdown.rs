//! Block Markdown for chat messages: pulldown-cmark events folded into a small block model,
//! then drawn with GPUI primitives (paragraphs, headings, lists, quotes, inline code, fenced
//! code with a copy button, scrollable tables, rules). `@Claude` / `@Codex` / `@Antigravity` /
//! `@agy` mentions are tinted wherever they appear outside code, and Markdown links, bare URLs,
//! and repo `file:line` / `#L10-L20` references are interactive via `SelectableText` (or GPUI
//! `InteractiveText` when rendered without a `ChatSelectionHandle`).

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, AnyElement, App, ClipboardItem, FontStyle, FontWeight, HighlightStyle,
    Hsla, InteractiveText, SharedString, StrikethroughStyle, StyledText, UnderlineStyle, Window,
};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use super::components::{icon, own_scroll, tip};
use super::scrollbar::scrollbars_for;
use super::i18n::Lang;
use super::motion;
use super::selectable_text::{BlockKey, ChatSelectionHandle, SelectableText};
use super::theme::{self, c};

/// What the text sits on; decides the colours of code, links and quiet marks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ground {
    #[default]
    Page,
    /// A member's light bubble.
    Bubble,
    /// The user's own dark bubble.
    Dark,
}

impl Ground {
    fn code_bg(self) -> u32 {
        match self {
            Ground::Page => theme::p().CODE_BG,
            Ground::Bubble => theme::p().BUBBLE_CODE,
            Ground::Dark => 0x3D3D3A,
        }
    }

    fn code_ink(self) -> u32 {
        match self {
            Ground::Dark => 0xF2F1ED,
            _ => theme::p().TEXT_2,
        }
    }

    pub fn link(self) -> u32 {
        match self {
            Ground::Dark => 0xA9CBFF,
            _ => theme::p().BLUE_INK,
        }
    }

    pub fn quiet(self) -> u32 {
        match self {
            Ground::Dark => 0xB9B8B2,
            _ => theme::p().MUTED,
        }
    }

    pub fn line(self) -> u32 {
        match self {
            Ground::Page => theme::p().BORDER,
            Ground::Bubble => theme::p().BUBBLE_CODE,
            Ground::Dark => 0x4A4A47,
        }
    }
}

#[derive(Clone, Default)]
pub struct MarkdownCallbacks {
    pub ground: Ground,
    /// The last characters of a reply that is being written.
    pub wet: Option<motion::Wet>,
    pub on_open_url: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    pub on_open_file: Option<Rc<dyn Fn(String, &mut Window, &mut App)>>,
    pub selection: Option<ChatSelectionHandle>,
    pub msg_id: Option<i64>,
    /// Starting `BlockKey::block_ix` so multiple markdown regions in one message (e.g. above-bubble
    /// narration prose + final reply bubble) never collide in `ChatSelectionHandle`.
    pub block_ix_offset: usize,
}

impl MarkdownCallbacks {
    pub fn with_selection(mut self, selection: ChatSelectionHandle, msg_id: i64) -> Self {
        self.selection = Some(selection);
        self.msg_id = Some(msg_id);
        self
    }

    pub fn with_block_offset(mut self, offset: usize) -> Self {
        self.block_ix_offset = offset;
        self
    }

    /// For a piece with `chars` characters of the document after it.
    fn before(&self, chars: usize) -> Self {
        Self { wet: self.wet.as_ref().and_then(|w| w.after(chars)), ..self.clone() }
    }

    pub fn on(mut self, ground: Ground) -> Self {
        self.ground = ground;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkTarget {
    Url(String),
    File(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strike: bool,
    pub link: bool,
    pub mention: bool,
}

impl Style {
    fn is_plain(&self) -> bool {
        *self == Style::default()
    }
}

/// A run of text with non-overlapping, ordered style spans and clickable link/file ranges.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Inline {
    pub text: String,
    pub spans: Vec<(Range<usize>, Style)>,
    pub links: Vec<(Range<usize>, LinkTarget)>,
}

impl Inline {
    fn push(&mut self, text: &str, style: Style, active_link: Option<&LinkTarget>) {
        if text.is_empty() {
            return;
        }
        if let Some(target) = active_link {
            let link_start = self.text.len();
            let linked_style = Style { link: true, ..style };
            if style.code {
                self.push_raw(text, linked_style);
            } else {
                // Keep @mentions tinted even inside a link label.
                let mut rest = text;
                while let Some((start, end)) = find_mention(rest) {
                    self.push_raw(&rest[..start], linked_style);
                    self.push_raw(&rest[start..end], Style { mention: true, ..linked_style });
                    rest = &rest[end..];
                }
                self.push_raw(rest, linked_style);
            }
            let link_end = self.text.len();
            self.push_link(link_start..link_end, target.clone());
            return;
        }

        if style.code {
            if let Some((start, end, spec)) = find_inline_code_file_ref(text) {
                self.push_raw(&text[..start], style);
                let link_start = self.text.len();
                self.push_raw(&text[start..end], Style { link: true, ..style });
                let link_end = self.text.len();
                self.push_link(link_start..link_end, LinkTarget::File(spec));
                self.push_raw(&text[end..], style);
            } else {
                self.push_raw(text, style);
            }
            return;
        }

        // Split out bare URLs, @mentions, and bare repo file:line references in earliest-match order.
        let mut rest = text;
        while !rest.is_empty() {
            match next_auto_token(rest) {
                Some((start, end, AutoToken::Url(url))) => {
                    self.push_raw(&rest[..start], style);
                    let link_start = self.text.len();
                    self.push_raw(&rest[start..end], Style { link: true, ..style });
                    let link_end = self.text.len();
                    self.push_link(link_start..link_end, LinkTarget::Url(url));
                    rest = &rest[end..];
                }
                Some((start, end, AutoToken::Mention)) => {
                    self.push_raw(&rest[..start], style);
                    self.push_raw(&rest[start..end], Style { mention: true, ..style });
                    rest = &rest[end..];
                }
                Some((start, end, AutoToken::File(spec))) => {
                    self.push_raw(&rest[..start], style);
                    let link_start = self.text.len();
                    self.push_raw(&rest[start..end], Style { link: true, ..style });
                    let link_end = self.text.len();
                    self.push_link(link_start..link_end, LinkTarget::File(spec));
                    rest = &rest[end..];
                }
                None => {
                    self.push_raw(rest, style);
                    break;
                }
            }
        }
    }

    fn push_raw(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(text);
        let end = self.text.len();
        if style.is_plain() {
            return;
        }
        if let Some((last, s)) = self.spans.last_mut() {
            if last.end == start && *s == style {
                last.end = end;
                return;
            }
        }
        self.spans.push((start..end, style));
    }

    fn push_link(&mut self, range: Range<usize>, target: LinkTarget) {
        if range.start >= range.end {
            return;
        }
        if let Some((last_r, last_t)) = self.links.last_mut() {
            if last_r.end == range.start && *last_t == target {
                last_r.end = range.end;
                return;
            }
        }
        self.links.push((range, target));
    }

    fn trim_end(&mut self) {
        let trimmed = self.text.trim_end().len();
        self.text.truncate(trimmed);
        self.spans.retain_mut(|(r, _)| {
            r.end = r.end.min(trimmed);
            r.start < r.end
        });
        self.links.retain_mut(|(r, _)| {
            r.end = r.end.min(trimmed);
            r.start < r.end
        });
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }
}

enum AutoToken {
    Url(String),
    Mention,
    File(String),
}

fn starts_with_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() > 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/')
}

/// Inline code that is nothing but a path on a drive: `C:\Users\me\My Files\图 1.jpg:12`.
fn is_absolute_path(s: &str) -> bool {
    starts_with_drive(s)
        && s.len() < 400
        && !s.contains("..")
        && !s[2..].contains(['<', '>', '"', '|', '?', '*', '\n', '`'])
        // A `:12` or `#L3` after the name is a line; any other colon is not a path.
        && s[2..].split_once(':').is_none_or(|(_, line)| {
            !line.is_empty() && line.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, ':' | '-'))
        })
}

/// Byte range of the first drive path in prose. Spaces end it; so does the text after a known
/// file extension, because Chinese is written without a space there (`D:\a\图.png里`).
fn find_absolute_path(s: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(colon) = s[from..].find(':').map(|i| from + i) {
        from = colon + 1;
        let Some(start) = colon.checked_sub(1).filter(|i| s.is_char_boundary(*i)) else { continue };
        let left_ok = s[..start].chars().next_back().is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '/');
        if !left_ok || !starts_with_drive(&s[start..]) {
            continue;
        }
        let stop = |ch: char| {
            ch.is_whitespace()
                || matches!(ch, '<' | '>' | '"' | '|' | '?' | '*' | '`' | '\'' | ':' | ';' | ',')
                || matches!(ch, '，' | '。' | '；' | '：' | '、' | '（' | '）' | '「' | '」' | '《' | '》' | '“' | '”' | '！' | '？')
        };
        let body = &s[start + 2..];
        let mut end = start + 2 + body.find(stop).unwrap_or(body.len());
        let mut dot = start;
        let mut known = false;
        while let Some(at) = s[dot..end].find('.').map(|i| dot + i + 1) {
            dot = at;
            let ext_len = s[at..end].find(|ch: char| !ch.is_ascii_alphanumeric()).unwrap_or(end - at);
            let after = s[at + ext_len..end].chars().next();
            let ends_here = after.is_none_or(|ch| !ch.is_ascii() || ch == ')' || ch == ']' || ch == '#');
            if ends_here && is_known_file_ext(&s[at..at + ext_len]) {
                end = at + ext_len;
                known = true;
                break;
            }
        }
        if known {
            end += parse_line_anchor_suffix(&s[end..]);
        } else {
            end = start + s[start..end].trim_end_matches(['.', ')', ']', '-']).len();
            // Without a name we know, Chinese after a folder could be anything.
            if !s[start..end].is_ascii() {
                continue;
            }
        }
        if end > start + 3 && !s[start..end].contains("..") {
            return Some((start, end));
        }
    }
    None
}

fn next_auto_token(s: &str) -> Option<(usize, usize, AutoToken)> {
    let url = find_bare_url(s).map(|(a, b)| (a, b, 0u8, AutoToken::Url(s[a..b].to_string())));
    let mention = find_mention(s).map(|(a, b)| (a, b, 1u8, AutoToken::Mention));
    let file = find_bare_file_ref(s).map(|(a, b)| (a, b, 2u8, AutoToken::File(s[a..b].to_string())));
    let mut best: Option<(usize, usize, u8, AutoToken)> = None;
    let absolute = find_absolute_path(s).map(|(a, b)| (a, b, 1u8, AutoToken::File(s[a..b].to_string())));
    for cand in [url, mention, absolute, file].into_iter().flatten() {
        let replace = match &best {
            None => true,
            Some(cur) => (cand.0, cand.2) < (cur.0, cur.2),
        };
        if replace {
            best = Some(cand);
        }
    }
    best.map(|(a, b, _, tok)| (a, b, tok))
}

const MENTIONS: [&str; 7] = ["antigravity", "claude-code", "claude", "codex", "agy", "all", "everyone"];
const MENTIONS_ZH: [&str; 3] = ["所有人", "全员", "大家"];

/// Byte range of the first `@name` mention in `s` (not inside a word, e-mail, or bare domain).
pub fn find_mention(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut from = 0;
    while let Some((off, at_len)) = s[from..].char_indices().find_map(|(i, ch)| {
        if ch == '@' || ch == '＠' {
            Some((i, ch.len_utf8()))
        } else {
            None
        }
    }) {
        let at = from + off;
        let prev_ok = at == 0
            || !(bytes[at - 1].is_ascii_alphanumeric()
                || bytes[at - 1] == b'_'
                || bytes[at - 1] == b'.');
        let word_start = at + at_len;
        if prev_ok && word_start < s.len() {
            if let Some(kw) = MENTIONS_ZH.iter().find(|k| s[word_start..].starts_with(**k)) {
                return Some((at, word_start + kw.len()));
            }
            let word_end = s[word_start..]
                .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'))
                .map(|i| word_start + i)
                .unwrap_or(s.len());
            let followed_by_domain = s[word_end..]
                .strip_prefix('.')
                .and_then(|rest| rest.chars().next())
                .map(|ch| ch.is_ascii_alphabetic())
                .unwrap_or(false);
            if !followed_by_domain && word_end > word_start {
                let word = s[word_start..word_end].to_ascii_lowercase();
                if MENTIONS.contains(&word.as_str()) {
                    return Some((at, word_end));
                }
            }
        }
        from = word_start;
    }
    None
}

/// Byte range of the first bare `http://` or `https://` URL in `s`.
pub fn find_bare_url(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest_bytes = &bytes[i..];
        let scheme_len = if rest_bytes.len() >= 8
            && rest_bytes[..8].eq_ignore_ascii_case(b"https://")
        {
            8
        } else if rest_bytes.len() >= 7 && rest_bytes[..7].eq_ignore_ascii_case(b"http://") {
            7
        } else {
            // Advance by one UTF-8 char.
            let ch = s[i..].chars().next()?;
            i += ch.len_utf8();
            continue;
        };
        let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if !prev_ok {
            i += scheme_len;
            continue;
        }
        let body_start = i + scheme_len;
        let mut end = body_start;
        for (off, ch) in s[body_start..].char_indices() {
            if !ch.is_ascii()
                || ch.is_ascii_whitespace()
                || ch.is_ascii_control()
                || matches!(ch, '<' | '>' | '"' | '\'' | '`')
            {
                break;
            }
            end = body_start + off + ch.len_utf8();
        }
        // Trim trailing sentence punctuation while preserving balanced parentheses/brackets inside URLs.
        while end > body_start {
            let last = s.as_bytes()[end - 1];
            let trim = match last {
                b'.' | b',' | b';' | b':' | b'!' | b'?' => true,
                b')' => {
                    let slice = &s[i..end];
                    slice.bytes().filter(|&b| b == b')').count()
                        > slice.bytes().filter(|&b| b == b'(').count()
                }
                b']' => {
                    let slice = &s[i..end];
                    slice.bytes().filter(|&b| b == b']').count()
                        > slice.bytes().filter(|&b| b == b'[').count()
                }
                b'}' => {
                    let slice = &s[i..end];
                    slice.bytes().filter(|&b| b == b'}').count()
                        > slice.bytes().filter(|&b| b == b'{').count()
                }
                _ => false,
            };
            if trim {
                end -= 1;
            } else {
                break;
            }
        }
        if end > body_start {
            return Some((i, end));
        }
        i = body_start;
    }
    None
}

const KNOWN_FILE_EXTS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "py", "go", "java", "kt", "kts", "c", "cc",
    "cpp", "cxx", "h", "hpp", "cs", "rb", "php", "swift", "scala", "sh", "bash", "zsh", "ps1",
    "bat", "cmd", "toml", "yaml", "yml", "json", "jsonc", "xml", "html", "htm", "css", "scss",
    "less", "md", "mdx", "txt", "sql", "graphql", "proto", "gradle", "cmake", "ini", "cfg",
    "conf", "env", "lock", "svg", "vue", "svelte", "astro", "lua", "zig", "nim", "ex", "exs",
    "erl", "hs", "ml", "clj", "r", "dart", "tf", "hcl", "nix", "patch", "diff", "rc", "iss",
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx",
    "csv", "tsv", "log", "rtf", "epub", "ipynb", "zip", "7z", "rar", "mp4", "mov", "mp3", "wav",
];

/// Generic property/config words excluded from bare-token (`!has_sep && !has_line_anchor`)
/// extension matching so dotted identifiers like `tooltip.modao.controls.lock` or `app.cfg`
/// never false-link; real lock/env files still match via `BARE_EXPLICIT_BASENAMES` or paths.
const BARE_EXCLUDED_EXTS: &[&str] = &["lock", "cfg", "conf", "env"];

/// Explicit bare basenames (matched case-insensitively) allowed as inline-code file links
/// even when their extension is excluded or stem is empty (e.g. `.env`, `Cargo.lock`).
const BARE_EXPLICIT_BASENAMES: &[&str] = &[
    "cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "uv.lock",
    "gemfile.lock",
    "composer.lock",
    "flake.lock",
    ".env",
];

fn is_known_file_ext(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    KNOWN_FILE_EXTS.contains(&lower.as_str())
}

fn is_bare_excluded_ext(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    BARE_EXCLUDED_EXTS.contains(&lower.as_str())
}

fn is_explicit_bare_basename(filename: &str) -> bool {
    let lower = filename.to_ascii_lowercase();
    BARE_EXPLICIT_BASENAMES.contains(&lower.as_str())
}

/// Allowlisted compound multi-dot suffixes for bare tokens (no path separator or line anchor):
/// `.d.ts`, `.test.*`, `.spec.*`, `.config.*`, `.module.*`, `.stories.*`, `.min.*`, `.tar.*`.
fn has_allowlisted_compound_suffix(stem: &str, ext: &str) -> bool {
    let Some((prefix, mid)) = stem.rsplit_once('.') else {
        return false;
    };
    if prefix.is_empty() || prefix.contains('.') || !prefix.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    let mid_lower = mid.to_ascii_lowercase();
    let ext_lower = ext.to_ascii_lowercase();
    match mid_lower.as_str() {
        "d" => matches!(ext_lower.as_str(), "ts" | "mts" | "cts"),
        "test" | "spec" | "config" | "module" | "stories" | "min" | "tar" => true,
        _ => false,
    }
}

fn is_path_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/' | b'\\')
}

/// Parse an optional `:line`, `:line:col`, `:line-endline`, `#L10`, or `#L10-L20` suffix starting
/// at `rest`. Returns the byte length of the suffix if present and valid.
fn parse_line_anchor_suffix(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    if bytes[0] == b':' {
        let mut p = 1usize;
        let line_start = p;
        while p < bytes.len() && bytes[p].is_ascii_digit() {
            p += 1;
        }
        if p == line_start {
            return 0;
        }
        // Optional `:col` or `-endline`
        if p < bytes.len() && (bytes[p] == b':' || bytes[p] == b'-') {
            let mut q = p + 1;
            let num_start = q;
            while q < bytes.len() && bytes[q].is_ascii_digit() {
                q += 1;
            }
            if q > num_start {
                p = q;
            }
        }
        return p;
    }
    if bytes.len() >= 3 && bytes[0] == b'#' && matches!(bytes[1], b'L' | b'l') && bytes[2].is_ascii_digit() {
        let mut p = 2usize;
        while p < bytes.len() && bytes[p].is_ascii_digit() {
            p += 1;
        }
        // Optional `-L20` or `-20`
        if p < bytes.len() && bytes[p] == b'-' {
            let mut q = p + 1;
            if q < bytes.len() && matches!(bytes[q], b'L' | b'l') {
                q += 1;
            }
            let num_start = q;
            while q < bytes.len() && bytes[q].is_ascii_digit() {
                q += 1;
            }
            if q > num_start {
                p = q;
            }
        }
        return p;
    }
    0
}

/// Validate a candidate file path portion (without line/col anchor).
fn is_valid_repo_file_path(path: &str, has_line_anchor: bool, inside_code: bool) -> bool {
    if path.is_empty() || path.contains("..") || path.contains("://") {
        return false;
    }
    if path.starts_with('/') || path.starts_with('\\') || path.ends_with('/') || path.ends_with('\\') {
        return false;
    }
    let has_sep = path.contains('/') || path.contains('\\');
    let filename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    if is_explicit_bare_basename(filename) {
        return has_line_anchor || has_sep || inside_code;
    }
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || !stem.chars().any(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if !is_known_file_ext(ext) {
        return false;
    }
    if has_line_anchor || has_sep {
        return true;
    }
    // Bare filename with no `/` and no `:line`: only match inside inline code when the extension
    // is at least 2 characters (so struct fields like `rect.h` or `color.r` never false-trigger),
    // not a generic property word (`lock`, `cfg`, `conf`, `env`), and not an arbitrary multi-dot
    // dotted identifier (`tooltip.modao.controls.lock`) outside allowlisted compound suffixes.
    if !inside_code || ext.len() < 2 || is_bare_excluded_ext(ext) {
        return false;
    }
    if stem.contains('.') && !has_allowlisted_compound_suffix(stem, ext) {
        return false;
    }
    true
}

/// Byte range of the first bare repo `file:line(:col)` / `#L10-L20` / `dir/file.ext` reference
/// in prose `s`.
pub fn find_bare_file_ref(s: &str) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = s[i..].chars().next()?;
        if !ch.is_ascii() || !is_path_char(bytes[i]) {
            i += ch.len_utf8();
            continue;
        }
        // Check left boundary: start, whitespace, opener, CJK, or standalone `@path` (not `user@host`).
        let left_ok = if i == 0 {
            true
        } else {
            let prev_ch = s[..i].chars().next_back().unwrap_or(' ');
            if prev_ch == '@' || prev_ch == '＠' {
                let before_at = i - prev_ch.len_utf8();
                before_at == 0
                    || !s[..before_at]
                        .chars()
                        .next_back()
                        .map(|c| c.is_ascii_alphanumeric() || c == '_')
                        .unwrap_or(false)
            } else {
                !prev_ch.is_ascii_alphanumeric() && !matches!(prev_ch, '_' | '/' | '\\' | ':' | '.')
            }
        };
        if !left_ok {
            i += 1;
            continue;
        }
        // Consume candidate path bytes.
        let mut p = i;
        while p < bytes.len() && is_path_char(bytes[p]) {
            p += 1;
        }
        // Strip trailing dots/hyphens that belong to surrounding punctuation.
        let mut path_end = p;
        while path_end > i && matches!(bytes[path_end - 1], b'.' | b'-') {
            path_end -= 1;
        }
        if path_end > i {
            let path = &s[i..path_end];
            // Reject URLs if someone starts scanning inside `http://...`
            let followed_by_scheme = s[path_end..].starts_with("://");
            if !followed_by_scheme {
                let anchor_len = parse_line_anchor_suffix(&s[path_end..]);
                let total_end = path_end + anchor_len;
                let right_ok = total_end >= bytes.len()
                    || !s[total_end..]
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_alphanumeric() || c == '_' || c == '/')
                        .unwrap_or(false);
                if right_ok && is_valid_repo_file_path(path, anchor_len > 0, false) {
                    return Some((i, total_end));
                }
            }
        }
        i = p.max(i + 1);
    }
    None
}

/// Detect whether an inline code span (e.g. `` `src/main.rs:42` `` or
/// `` `crates/parley-core/src/engine.rs:120` ``) represents a repo file reference.
pub fn find_inline_code_file_ref(code: &str) -> Option<(usize, usize, String)> {
    let trimmed_start = code.len() - code.trim_start().len();
    let trimmed = code.trim();
    if is_absolute_path(trimmed) {
        return Some((trimmed_start, trimmed_start + trimmed.len(), trimmed.to_string()));
    }
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let clean = trimmed.strip_prefix('@').unwrap_or(trimmed);
    let prefix_shift = trimmed.len() - clean.len();
    let bytes = clean.as_bytes();
    let mut path_end = 0usize;
    while path_end < bytes.len() && is_path_char(bytes[path_end]) {
        path_end += 1;
    }
    let path = &clean[..path_end];
    let anchor_len = parse_line_anchor_suffix(&clean[path_end..]);
    if path_end + anchor_len != clean.len() {
        return None;
    }
    if !is_valid_repo_file_path(path, anchor_len > 0, true) {
        return None;
    }
    let start = trimmed_start + prefix_shift;
    let end = start + clean.len();
    Some((start, end, clean.to_string()))
}

fn classify_link_dest(dest: &str) -> Option<LinkTarget> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:") {
        Some(LinkTarget::Url(trimmed.to_string()))
    } else if lower.starts_with("file://") {
        Some(LinkTarget::File(trimmed.to_string()))
    } else if lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("data:")
        || lower.starts_with("blob:")
        || lower.starts_with("about:")
    {
        None
    } else if !trimmed.contains("://") && !trimmed.starts_with('#') {
        Some(LinkTarget::File(trimmed.to_string()))
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Para(Inline),
    Heading(u8, Inline),
    List { ordered: bool, start: u64, items: Vec<Vec<Block>> },
    Quote(Vec<Block>),
    Code { lang: String, text: String },
    Rule,
    Table { head: Vec<Inline>, rows: Vec<Vec<Inline>> },
}

enum Frame {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    List { ordered: bool, start: u64, items: Vec<Vec<Block>> },
    Item(Vec<Block>),
}

enum InlineKind {
    Para,
    Heading(u8),
    Cell,
}

#[derive(Default)]
struct TableBuild {
    head: Vec<Inline>,
    rows: Vec<Vec<Inline>>,
    row: Vec<Inline>,
}

struct Builder {
    stack: Vec<Frame>,
    inline: Option<(InlineKind, Inline)>,
    pending_text: String,
    code: Option<(String, String)>,
    table: Option<TableBuild>,
    bold: u32,
    italic: u32,
    strike: u32,
    link_stack: Vec<Option<LinkTarget>>,
    /// Inline length where a picture's alt text starts, and the picture's address.
    image_alt: Option<(usize, String)>,
}

impl Builder {
    fn style(&self, code: bool) -> Style {
        Style {
            bold: self.bold > 0,
            italic: self.italic > 0,
            strike: self.strike > 0,
            link: self.active_link().is_some(),
            code,
            mention: false,
        }
    }

    fn active_link(&self) -> Option<&LinkTarget> {
        self.link_stack.iter().rev().find_map(|entry| entry.as_ref())
    }

    /// Flush coalesced non-code text so tokens spanning pulldown-cmark's punctuation chunks
    /// (such as `_` in `room_modal.rs:42` or `(` / `)` in Wikipedia URLs) are scanned intact.
    fn flush_pending_text(&mut self) {
        if self.pending_text.is_empty() {
            return;
        }
        self.ensure_inline();
        let text = std::mem::take(&mut self.pending_text);
        let style = self.style(false);
        let active_link = self.active_link().cloned();
        if let Some((_, inline)) = self.inline.as_mut() {
            inline.push(&text, style, active_link.as_ref());
        }
    }

    fn push_block(&mut self, block: Block) {
        match self.stack.last_mut() {
            Some(Frame::Root(v)) | Some(Frame::Quote(v)) | Some(Frame::Item(v)) => v.push(block),
            Some(Frame::List { items, .. }) => match items.last_mut() {
                Some(item) => item.push(block),
                None => items.push(vec![block]),
            },
            None => self.stack.push(Frame::Root(vec![block])),
        }
    }

    /// Text outside any paragraph (tight list items) opens an implicit one.
    fn ensure_inline(&mut self) {
        if self.inline.is_none() {
            self.inline = Some((InlineKind::Para, Inline::default()));
        }
    }

    fn flush_inline(&mut self) {
        self.flush_pending_text();
        let Some((kind, mut inline)) = self.inline.take() else { return };
        inline.trim_end();
        match kind {
            InlineKind::Para => {
                if !inline.is_empty() {
                    self.push_block(Block::Para(inline));
                }
            }
            InlineKind::Heading(level) => self.push_block(Block::Heading(level, inline)),
            InlineKind::Cell => {
                if let Some(t) = self.table.as_mut() {
                    t.row.push(inline);
                }
            }
        }
    }

    fn text(&mut self, text: &str, code: bool) {
        if let Some((_, buf)) = self.code.as_mut() {
            buf.push_str(text);
            return;
        }
        if !code {
            self.pending_text.push_str(text);
            return;
        }
        self.flush_pending_text();
        self.ensure_inline();
        let style = self.style(true);
        let active_link = self.active_link().cloned();
        if let Some((_, inline)) = self.inline.as_mut() {
            inline.push(text, style, active_link.as_ref());
        }
    }

    fn start(&mut self, tag: Tag) {
        self.flush_pending_text();
        match tag {
            Tag::Paragraph => {
                self.flush_inline();
                self.inline = Some((InlineKind::Para, Inline::default()));
            }
            Tag::Heading { level, .. } => {
                self.flush_inline();
                let n = match level {
                    HeadingLevel::H1 => 1,
                    HeadingLevel::H2 => 2,
                    HeadingLevel::H3 => 3,
                    HeadingLevel::H4 => 4,
                    HeadingLevel::H5 => 5,
                    HeadingLevel::H6 => 6,
                };
                self.inline = Some((InlineKind::Heading(n), Inline::default()));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                self.stack.push(Frame::Quote(Vec::new()));
            }
            Tag::List(start) => {
                self.flush_inline();
                self.stack.push(Frame::List { ordered: start.is_some(), start: start.unwrap_or(1), items: Vec::new() });
            }
            Tag::Item => {
                self.flush_inline();
                self.stack.push(Frame::Item(Vec::new()));
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::Table(_) => {
                self.flush_inline();
                self.table = Some(TableBuild::default());
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    t.row.clear();
                }
            }
            Tag::TableCell => self.inline = Some((InlineKind::Cell, Inline::default())),
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                self.link_stack.push(classify_link_dest(&dest_url));
            }
            // Shown as a link that opens the picture.
            Tag::Image { dest_url, .. } => {
                self.link_stack.push(classify_link_dest(&dest_url));
                self.image_alt = Some((self.inline_len(), dest_url.to_string()));
            }
            _ => {}
        }
    }

    fn inline_len(&self) -> usize {
        self.inline.as_ref().map_or(0, |(_, i)| i.text.len())
    }

    fn end(&mut self, tag: TagEnd) {
        self.flush_pending_text();
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => self.flush_inline(),
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                if let Some(Frame::Quote(blocks)) = self.stack.pop() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::List(_) => {
                self.flush_inline();
                if let Some(Frame::List { ordered, start, items }) = self.stack.pop() {
                    self.push_block(Block::List { ordered, start, items });
                }
            }
            TagEnd::Item => {
                self.flush_inline();
                if let Some(Frame::Item(blocks)) = self.stack.pop() {
                    match self.stack.last_mut() {
                        Some(Frame::List { items, .. }) => items.push(blocks),
                        _ => {
                            for b in blocks {
                                self.push_block(b);
                            }
                        }
                    }
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, mut text)) = self.code.take() {
                    while text.ends_with('\n') {
                        text.pop();
                    }
                    self.push_block(Block::Code { lang, text });
                }
            }
            TagEnd::TableCell => self.flush_inline(),
            TagEnd::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.head = std::mem::take(&mut t.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    let row = std::mem::take(&mut t.row);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.push_block(Block::Table { head: t.head, rows: t.rows });
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => {
                self.link_stack.pop();
            }
            TagEnd::Image => {
                if let Some((before, dest)) = self.image_alt.take() {
                    if self.inline_len() == before {
                        let name = dest.rsplit(['/', '\\']).next().unwrap_or(&dest).to_string();
                        self.pending_text = name;
                        self.flush_pending_text();
                    }
                }
                self.link_stack.pop();
            }
            _ => {}
        }
    }
}

pub fn parse(md: &str) -> Vec<Block> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    let mut b = Builder {
        stack: vec![Frame::Root(Vec::new())],
        inline: None,
        pending_text: String::new(),
        code: None,
        table: None,
        bold: 0,
        italic: 0,
        strike: 0,
        link_stack: Vec::new(),
        image_alt: None,
    };
    for ev in Parser::new_ext(md, opts) {
        match ev {
            Event::Start(tag) => b.start(tag),
            Event::End(tag) => b.end(tag),
            Event::Text(t) => b.text(&t, false),
            Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => b.text(&t, true),
            Event::Html(t) | Event::InlineHtml(t) => b.text(&t, false),
            // Chat text: a single newline is a line break (as in GitHub comments).
            Event::SoftBreak | Event::HardBreak => {
                if b.code.is_none() {
                    b.text("\n", false);
                }
            }
            Event::Rule => {
                b.flush_inline();
                b.push_block(Block::Rule);
            }
            Event::TaskListMarker(done) => b.text(if done { "☑ " } else { "☐ " }, false),
            Event::FootnoteReference(t) => b.text(&format!("[{t}]"), false),
        }
    }
    b.flush_inline();
    if let Some((lang, text)) = b.code.take() {
        b.push_block(Block::Code { lang, text: text.trim_end_matches('\n').to_string() });
    }
    if let Some(mut t) = b.table.take() {
        if !t.row.is_empty() {
            if t.head.is_empty() {
                t.head = std::mem::take(&mut t.row);
            } else {
                t.rows.push(std::mem::take(&mut t.row));
            }
        }
        if !t.head.is_empty() || !t.rows.is_empty() {
            b.push_block(Block::Table { head: t.head, rows: t.rows });
        }
    }
    // Close anything a truncated (still streaming) document left open.
    while b.stack.len() > 1 {
        b.flush_inline();
        match b.stack.pop() {
            Some(Frame::Quote(blocks)) => b.push_block(Block::Quote(blocks)),
            Some(Frame::List { ordered, start, items }) => b.push_block(Block::List { ordered, start, items }),
            Some(Frame::Item(blocks)) => match b.stack.last_mut() {
                Some(Frame::List { items, .. }) => items.push(blocks),
                _ => {
                    for blk in blocks {
                        b.push_block(blk);
                    }
                }
            },
            _ => {}
        }
    }
    match b.stack.pop() {
        Some(Frame::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

/// Plain text of a document, for one-line previews and copying.
pub fn plain_text(md: &str) -> String {
    fn walk(blocks: &[Block], out: &mut String) {
        for b in blocks {
            match b {
                Block::Para(i) | Block::Heading(_, i) => {
                    out.push_str(&i.text);
                    out.push('\n');
                }
                Block::List { items, .. } => items.iter().for_each(|it| walk(it, out)),
                Block::Quote(inner) => walk(inner, out),
                Block::Code { text, .. } => {
                    out.push_str(text);
                    out.push('\n');
                }
                Block::Rule => {}
                Block::Table { head, rows } => {
                    for cell in head.iter().chain(rows.iter().flatten()) {
                        out.push_str(&cell.text);
                        out.push(' ');
                    }
                    out.push('\n');
                }
            }
        }
    }
    let mut out = String::new();
    walk(&parse(md), &mut out);
    out.trim().to_string()
}

// --- copy feedback state (UI thread only) ---

struct CopyFlashState {
    active_hash: Option<u64>,
    seq: u64,
}

thread_local! {
    static CODE_COPY_FLASH: RefCell<CopyFlashState> = const {
        RefCell::new(CopyFlashState { active_hash: None, seq: 0 })
    };
}

/// Scroll position key of a block. Without its text, so it stays put while a reply streams in.
fn scroll_key(msg_id: Option<i64>, block_id: usize) -> i64 {
    let mut h = DefaultHasher::new();
    (msg_id, block_id).hash(&mut h);
    h.finish() as i64
}

/// Prose in a `text` block wraps, so a long sentence is read without scrolling sideways. Code keeps
/// its lines, and so do drawings and aligned columns, which wrapping would tear apart.
fn wraps_in_block(lang: &str, text: &str) -> bool {
    let prose = matches!(
        lang.to_ascii_lowercase().as_str(),
        "" | "text" | "txt" | "plain" | "plaintext" | "md" | "markdown"
    );
    prose
        && !text.lines().any(|line| {
            line.contains(|ch| ('\u{2500}'..='\u{257F}').contains(&ch))
                || line.contains("+--")
                || line.trim_start().starts_with('|')
                || line.trim().contains("   ")
                || line.contains('\t')
        })
}

fn code_block_hash(msg_id: Option<i64>, lang: &str, text: &str, counter: usize) -> u64 {
    let mut h = DefaultHasher::new();
    msg_id.hash(&mut h);
    lang.hash(&mut h);
    text.hash(&mut h);
    counter.hash(&mut h);
    h.finish()
}

// --- rendering ---

fn highlight(style: Style, ground: Ground) -> HighlightStyle {
    let mut h = HighlightStyle::default();
    if style.bold {
        h.font_weight = Some(FontWeight::SEMIBOLD);
    }
    if style.italic {
        h.font_style = Some(FontStyle::Italic);
    }
    if style.code {
        h.background_color = Some(Hsla::from(c(ground.code_bg())));
        h.color = Some(Hsla::from(c(ground.code_ink())));
    }
    if style.strike {
        h.strikethrough = Some(StrikethroughStyle { thickness: px(1.), color: None });
    }
    if style.link {
        h.color = Some(Hsla::from(c(ground.link())));
        h.underline = Some(UnderlineStyle { thickness: px(1.), color: None, wavy: false });
    }
    if style.mention {
        h.color = Some(Hsla::from(c(ground.link())));
        h.font_weight = Some(FontWeight::MEDIUM);
    }
    h
}

pub fn render_inline(inline: &Inline, ground: Ground, wet: Option<&motion::Wet>) -> StyledText {
    let text: SharedString = inline.text.clone().into();
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = inline.spans.iter().map(|(r, s)| (r.clone(), highlight(*s, ground))).collect();
    if let Some(wet) = wet {
        let ink = Hsla::from(c(theme::p().TEXT));
        let fresh = wet.colours(&inline.text, |at| {
            highlights.iter().find(|(r, _)| r.contains(&at)).and_then(|(_, h)| h.color).unwrap_or(ink)
        });
        highlights = gpui::combine_highlights(highlights, fresh).collect();
    }
    let mono: Vec<(Range<usize>, SharedString)> = inline
        .spans
        .iter()
        .filter(|(_, s)| s.code)
        .map(|(r, _)| (r.clone(), SharedString::from(theme::p().FONT_MONO)))
        .collect();
    let mut st = StyledText::new(text);
    if !highlights.is_empty() {
        st = st.with_highlights(highlights);
    }
    if !mono.is_empty() {
        st = st.with_font_family_overrides(mono);
    }
    st
}

fn render_inline_with_callbacks(
    inline: &Inline,
    counter: &mut usize,
    l: Lang,
    callbacks: &MarkdownCallbacks,
    separator_before: &'static str,
) -> AnyElement {
    let styled = render_inline(inline, callbacks.ground, callbacks.wet.as_ref());
    let mut handled_links: Vec<(Range<usize>, LinkTarget)> = Vec::new();
    for (r, t) in &inline.links {
        let handled = match t {
            LinkTarget::Url(_) => callbacks.on_open_url.is_some(),
            LinkTarget::File(_) => callbacks.on_open_file.is_some(),
        };
        if handled {
            handled_links.push((r.clone(), t.clone()));
        }
    }

    if let (Some(selection), Some(msg_id)) = (&callbacks.selection, callbacks.msg_id) {
        *counter += 1;
        let key = BlockKey { msg_id, block_ix: *counter };
        let plain: SharedString = inline.text.clone().into();
        let mut el = SelectableText::new(key, styled, plain, selection.clone())
            .with_separator_before(separator_before);
        if !handled_links.is_empty() {
            el = el.with_links(handled_links, callbacks, l);
        }
        return el.into_any_element();
    }

    if handled_links.is_empty() {
        return styled.into_any_element();
    }

    let ranges: Vec<Range<usize>> = handled_links.iter().map(|(r, _)| r.clone()).collect();
    let targets: Vec<LinkTarget> = handled_links.into_iter().map(|(_, t)| t).collect();

    *counter += 1;
    let id = ("md-text", *counter);
    let click_targets = targets.clone();
    let on_open_url = callbacks.on_open_url.clone();
    let on_open_file = callbacks.on_open_file.clone();

    let tip_ranges = ranges.clone();
    let tip_targets = targets;

    InteractiveText::new(id, styled)
        .on_click(ranges, move |ix, window, cx| {
            let Some(target) = click_targets.get(ix) else { return };
            match target {
                LinkTarget::Url(url) => {
                    if let Some(cb) = &on_open_url {
                        cb(url.clone(), window, cx);
                    }
                }
                LinkTarget::File(spec) => {
                    if let Some(cb) = &on_open_file {
                        cb(spec.clone(), window, cx);
                    }
                }
            }
        })
        .tooltip(move |char_ix, window, cx| {
            for (r, target) in tip_ranges.iter().zip(tip_targets.iter()) {
                if r.contains(&char_ix) {
                    let label = match target {
                        LinkTarget::Url(u) => u.clone(),
                        LinkTarget::File(f) => match l {
                            Lang::Zh => format!("预览文件：{f}"),
                            Lang::En => format!("Preview file: {f}"),
                        },
                    };
                    return Some(tip(label)(window, cx));
                }
            }
            None
        })
        .into_any_element()
}

/// Draw a parsed document without interactive link/file callbacks.
#[allow(dead_code)]
pub fn render(blocks: &[Block], l: Lang) -> AnyElement {
    render_markdown_with_callbacks(blocks, l, MarkdownCallbacks::default())
}

/// Draw a parsed document with interactive URL and `file:line` callbacks.
pub fn render_markdown_with_callbacks(
    blocks: &[Block],
    l: Lang,
    callbacks: MarkdownCallbacks,
) -> AnyElement {
    let mut counter = callbacks.block_ix_offset;
    render_blocks(blocks, l, &callbacks, &mut counter, 0, false).into_any_element()
}

/// Characters a block shows, to find the end of a document that is being written.
fn block_chars(b: &Block) -> usize {
    match b {
        Block::Para(i) | Block::Heading(_, i) => i.text.chars().count(),
        Block::List { items, .. } => items.iter().flatten().map(block_chars).sum(),
        Block::Quote(inner) => inner.iter().map(block_chars).sum(),
        Block::Code { text, .. } => text.chars().count(),
        Block::Rule => 0,
        Block::Table { head, rows } => head.iter().chain(rows.iter().flatten()).map(|i| i.text.chars().count()).sum(),
    }
}

/// How many code blocks follow each other from `ix` on, with nothing in between.
fn code_run(blocks: &[Block], ix: usize) -> usize {
    blocks[ix..].iter().take_while(|b| matches!(b, Block::Code { .. })).count()
}

/// Copies `text`; shows a check for a moment. `hash` tells the buttons apart.
fn copy_code_btn(id: (&'static str, usize), hash: u64, text: String, label: bool, l: Lang) -> gpui::Stateful<gpui::Div> {
    let copied = CODE_COPY_FLASH.with(|s| s.borrow().active_hash == Some(hash));
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(4.))
        .h(px(22.))
        .px(px(6.))
        .rounded(px(4.))
        .cursor_pointer()
        .when(copied, |d| d.text_color(c(theme::p().GREEN_INK)))
        .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(if copied { theme::p().GREEN_INK } else { theme::p().TEXT })))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            let seq = CODE_COPY_FLASH.with(|s| {
                let mut st = s.borrow_mut();
                st.seq = st.seq.wrapping_add(1);
                st.active_hash = Some(hash);
                st.seq
            });
            cx.refresh_windows();
            cx.spawn(async move |cx| {
                cx.background_executor().timer(Duration::from_millis(1500)).await;
                let _ = cx.update(|cx| {
                    let cleared = CODE_COPY_FLASH.with(|s| {
                        let mut st = s.borrow_mut();
                        let ours = st.seq == seq;
                        if ours {
                            st.active_hash = None;
                        }
                        ours
                    });
                    if cleared {
                        cx.refresh_windows();
                    }
                });
            })
            .detach();
        })
        .child(icon(
            if copied { "check" } else { "copy" },
            12.,
            if copied { theme::p().GREEN_INK } else { theme::p().ICON },
        ))
        .when(label, |d| d.child(if copied { l.t("已复制", "Copied") } else { l.t("复制", "Copy") }))
}

/// One card for code blocks that follow each other: one head, a hairline between the parts. With
/// several parts the head copies all of them, and each part has its own button on hover.
fn render_code_card(parts: &[(&String, &String, MarkdownCallbacks)], l: Lang, counter: &mut usize) -> AnyElement {
    let several = parts.len() > 1;
    let on_page = parts[0].2.ground == Ground::Page;
    let ground = if on_page { theme::p().SUBTLE } else { theme::p().CARD_BG };
    let mut langs: Vec<&str> = Vec::new();
    for (lang, ..) in parts {
        let name = if lang.is_empty() { "code" } else { lang.as_str() };
        if !langs.contains(&name) {
            langs.push(name);
        }
    }
    let line_count: usize = parts.iter().map(|(_, text, _)| text.lines().count()).sum();
    let line_badge: Option<SharedString> = (line_count >= 5).then(|| match l {
        Lang::Zh => format!("· {line_count} 行").into(),
        Lang::En => format!("· {line_count} lines").into(),
    });
    let all = parts.iter().map(|(_, text, _)| text.trim_end()).collect::<Vec<_>>().join("\n\n");
    let copy_text = if several { all } else { parts[0].1.clone() };
    let first_id = *counter + 1;
    let hash = code_block_hash(parts[0].2.msg_id, if several { "all" } else { parts[0].0.as_str() }, &copy_text, first_id);

    let mut card = div()
        .flex()
        .flex_col()
        .rounded(px(theme::p().R_CARD))
        .border_1()
        .border_color(c(theme::p().BORDER))
        .bg(c(ground))
        .overflow_hidden()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(28.))
                .pl(px(12.))
                .pr(px(4.))
                .border_b_1()
                .border_color(c(theme::p().BORDER_SOFT))
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().FAINT))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .child(div().font_family(theme::p().FONT_MONO).child(langs.join(" · ")))
                        .when_some(line_badge, |d, b| d.child(div().text_color(c(theme::p().DISABLED)).child(b))),
                )
                .child(copy_code_btn(("md-copy", first_id), hash, copy_text, true, l)),
        );
    for (ix, (lang, text, callbacks)) in parts.iter().enumerate() {
        *counter += 1;
        let block_id = *counter;
        let mut part = div().relative().child(render_code_body(lang, text, callbacks, block_id));
        if several {
            let group: SharedString = format!("md-part-{:?}-{block_id}", callbacks.msg_id).into();
            let hash = code_block_hash(callbacks.msg_id, lang, text, block_id);
            let copied = CODE_COPY_FLASH.with(|s| s.borrow().active_hash == Some(hash));
            part = part.group(group.clone()).child(
                div()
                    .absolute()
                    .top(px(8.))
                    .right(px(4.))
                    .rounded(px(4.))
                    .bg(c(ground))
                    .when(!copied, |d| d.opacity(0.).group_hover(group, |s| s.opacity(1.)))
                    .child(copy_code_btn(("md-copy-part", block_id), hash, (*text).clone(), false, l)),
            );
        }
        if ix > 0 {
            card = card.child(div().h(px(1.)).mx(px(14.)).bg(c(theme::p().BORDER_SOFT)));
        }
        card = card.child(part);
    }
    card.into_any_element()
}

/// The code itself, with its own bar when a line does not fit.
fn render_code_body(lang: &str, text: &str, callbacks: &MarkdownCallbacks, block_id: usize) -> gpui::Div {
    let code_el: AnyElement = if let (Some(selection), Some(msg_id)) = (&callbacks.selection, callbacks.msg_id) {
        let key = BlockKey { msg_id, block_ix: block_id };
        let plain = SharedString::from(text.to_string());
        let mut styled = StyledText::new(plain.clone());
        if let Some(wet) = &callbacks.wet {
            let ink = Hsla::from(c(theme::p().TEXT));
            styled = styled.with_highlights(wet.colours(&plain, |_| ink));
        }
        SelectableText::new(key, styled, plain, selection.clone())
            .with_separator_before("\n\n")
            .into_any_element()
    } else {
        SharedString::from(text.to_string()).into_any_element()
    };
    let wraps = wraps_in_block(lang, text);
    let scroll_id = scroll_key(callbacks.msg_id, block_id);
    let scroll = own_scroll("md-code", scroll_id);
    div()
        .relative()
        .child(
            div()
                .id(("md-code", block_id))
                .when(!wraps, |d| {
                    d.overflow_x_scroll()
                        // A plain wheel belongs to the chat; Shift + wheel moves this sideways.
                        .restrict_scroll_to_axis()
                        .track_scroll(&scroll)
                        .whitespace_nowrap()
                        .flex()
                })
                .px(px(14.))
                .py(px(10.))
                // Keeps the bar off the last line.
                .when(!wraps && scroll.max_offset().x > px(0.5), |d| d.pb(px(18.)))
                .font_family(theme::p().FONT_MONO)
                .text_size(px(12.5))
                .line_height(px(20.))
                .text_color(c(theme::p().TEXT))
                // At its full width, or there is nothing to scroll.
                .child(div().when(!wraps, |d| d.flex_none()).child(code_el)),
        )
        .when(!wraps, |d| d.children(scrollbars_for("md-code", scroll_id, &scroll)))
}

/// Space on top of the usual gap: boxes stand clear of the text and even more of each other.
fn extra_gap(prev: &Block, next: &Block) -> f32 {
    let boxed = |b: &Block| matches!(b, Block::Code { .. } | Block::Table { .. });
    match (boxed(prev), boxed(next)) {
        (true, true) => 14.,
        (false, false) => 0.,
        _ => 6.,
    }
}

fn render_blocks(
    blocks: &[Block],
    l: Lang,
    callbacks: &MarkdownCallbacks,
    counter: &mut usize,
    depth: usize,
    in_list: bool,
) -> gpui::Div {
    let mut col = div().flex().flex_col().flex_shrink_0().gap(px(8.)).min_w(px(0.));
    let mut rest = if callbacks.wet.is_some() { blocks.iter().map(block_chars).sum::<usize>() } else { 0 };
    let mut prev: Option<&Block> = None;
    let mut ix = 0;
    while ix < blocks.len() {
        let b = &blocks[ix];
        let run = code_run(blocks, ix).max(1);
        let el = if run > 1 {
            let parts: Vec<_> = blocks[ix..ix + run]
                .iter()
                .filter_map(|b| {
                    let Block::Code { lang, text } = b else { return None };
                    let own = if callbacks.wet.is_some() {
                        rest -= block_chars(b);
                        callbacks.before(rest)
                    } else {
                        callbacks.clone()
                    };
                    Some((lang, text, own))
                })
                .collect();
            render_code_card(&parts, l, counter)
        } else if callbacks.wet.is_some() {
            rest -= block_chars(b);
            render_block(b, l, &callbacks.before(rest), counter, depth, in_list)
        } else {
            render_block(b, l, callbacks, counter, depth, in_list)
        };
        ix += run;
        let extra = prev.map_or(0., |p| extra_gap(p, b));
        col = if extra > 0. { col.child(div().min_w(px(0.)).pt(px(extra)).child(el)) } else { col.child(el) };
        prev = Some(b);
    }
    col
}

fn render_block(
    block: &Block,
    l: Lang,
    callbacks: &MarkdownCallbacks,
    counter: &mut usize,
    depth: usize,
    in_list: bool,
) -> AnyElement {
    match block {
        Block::Para(inline) => div()
            .min_w(px(0.))
            .child(render_inline_with_callbacks(
                inline,
                counter,
                l,
                callbacks,
                if in_list { "\n" } else { "\n\n" },
            ))
            .into_any_element(),
        Block::Heading(level, inline) => {
            let (size, lh) = match level {
                1 => (18., 26.),
                2 => (16., 24.),
                _ => (14.5, 22.),
            };
            div()
                .min_w(px(0.))
                .pt(px(if *level <= 2 { 4. } else { 2. }))
                .font_family(super::fonts::display())
                .text_size(px(size))
                .line_height(px(lh))
                .font_weight(FontWeight::SEMIBOLD)
                .child(render_inline_with_callbacks(inline, counter, l, callbacks, "\n\n"))
                .into_any_element()
        }
        Block::List { ordered, start, items } => {
            let mut list = div().flex().flex_col().gap(px(4.));
            let mut rest = if callbacks.wet.is_some() { block_chars(block) } else { 0 };
            for (ix, item) in items.iter().enumerate() {
                let own;
                let callbacks = if callbacks.wet.is_some() {
                    rest -= item.iter().map(block_chars).sum::<usize>();
                    own = callbacks.before(rest);
                    &own
                } else {
                    callbacks
                };
                let marker: SharedString = if *ordered {
                    format!("{}.", start + ix as u64).into()
                } else if depth % 2 == 0 {
                    "•".into()
                } else {
                    "◦".into()
                };
                list = list.child(
                    div()
                        .flex()
                        .items_start()
                        .child(div().w(px(22.)).flex_none().text_color(c(callbacks.ground.quiet())).child(marker))
                        .child(
                            render_blocks(item, l, callbacks, counter, depth + 1, true)
                                .flex_1()
                                .min_w(px(0.))
                                .gap(px(4.)),
                        ),
                );
            }
            list.into_any_element()
        }
        Block::Quote(inner) => div()
            .min_w(px(0.))
            .pl(px(12.))
            .border_l_2()
            .border_color(c(callbacks.ground.line()))
            .text_color(c(callbacks.ground.quiet()))
            .child(render_blocks(inner, l, callbacks, counter, depth, false))
            .into_any_element(),
        Block::Code { lang, text } => render_code_card(&[(lang, text, callbacks.clone())], l, counter),
        Block::Rule => div().h(px(1.)).my(px(4.)).bg(c(callbacks.ground.line())).into_any_element(),
        Block::Table { head, rows } => {
            *counter += 1;
            let table_id = *counter;
            // A table is its own white card, whatever it sits on.
            let on_card = MarkdownCallbacks { wet: None, ..callbacks.clone().on(Ground::Page) };
            let callbacks = &on_card;
            let col_widths = estimate_table_col_widths(head, rows);
            // Columns give way and wrap before the table has to scroll sideways.
            let floor = |w: f32| w.min(TABLE_COL_MIN);
            let total_w: f32 = col_widths.iter().map(|w| floor(*w)).sum();
            let mut table = div()
                .flex()
                .flex_col()
                .w_full()
                .min_w(px(total_w))
                .text_size(px(13.));
            if !head.is_empty() {
                let mut row = div().w_full().flex().bg(c(theme::p().SUBTLE));
                for (col_ix, &col_w) in col_widths.iter().enumerate() {
                    let sep = if col_ix == 0 { "\n\n" } else { "\t" };
                    let mut cell = div()
                        .flex_grow(1.)
                        .flex_shrink(1.)
                        .flex_basis(px(col_w))
                        .min_w(px(floor(col_w)))
                        .overflow_hidden()
                        .px(px(10.))
                        .py(px(6.))
                        .font_weight(FontWeight::SEMIBOLD);
                    if let Some(h) = head.get(col_ix) {
                        cell = cell.child(render_inline_with_callbacks(h, counter, l, callbacks, sep));
                    }
                    row = row.child(cell);
                }
                table = table.child(row);
            }
            for (row_ix, r) in rows.iter().enumerate() {
                let mut row = div().w_full().flex().border_t_1().border_color(c(theme::p().BORDER_SOFT));
                for (col_ix, &col_w) in col_widths.iter().enumerate() {
                    let sep = if col_ix > 0 {
                        "\t"
                    } else if head.is_empty() && row_ix == 0 {
                        "\n\n"
                    } else {
                        "\n"
                    };
                    let mut cell = div()
                        .flex_grow(1.)
                        .flex_shrink(1.)
                        .flex_basis(px(col_w))
                        .min_w(px(floor(col_w)))
                        .overflow_hidden()
                        .px(px(10.))
                        .py(px(6.));
                    if let Some(x) = r.get(col_ix) {
                        cell = cell.child(render_inline_with_callbacks(x, counter, l, callbacks, sep));
                    }
                    row = row.child(cell);
                }
                table = table.child(row);
            }
            let scroll_id = scroll_key(callbacks.msg_id, table_id);
            let scroll = own_scroll("md-table", scroll_id);
            let table = div()
                .id(("md-table", table_id))
                .w_full()
                .min_w(px(0.))
                .overflow_x_scroll()
                .restrict_scroll_to_axis()
                .track_scroll(&scroll)
                // Keeps the bar off the last row.
                .when(scroll.max_offset().x > px(0.5), |d| d.pb(px(12.)))
                .rounded(px(theme::p().R_CARD))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .bg(c(theme::p().CARD_BG))
                .text_color(c(theme::p().TEXT))
                .child(table);
            div()
                .relative()
                .w_full()
                .min_w(px(0.))
                .child(table)
                .children(scrollbars_for("md-table", scroll_id, &scroll))
                .into_any_element()
        }
    }
}

/// Narrowest a table column gets before the table scrolls sideways.
const TABLE_COL_MIN: f32 = 112.;

fn estimate_table_col_widths(head: &[Inline], rows: &[Vec<Inline>]) -> Vec<f32> {
    let col_count = head
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let mut widths = Vec::with_capacity(col_count);
    for col_ix in 0..col_count {
        let mut max_units = 0.0f32;
        if let Some(cell) = head.get(col_ix) {
            max_units = max_units.max(estimate_inline_width_units(&cell.text));
        }
        for row in rows {
            if let Some(cell) = row.get(col_ix) {
                max_units = max_units.max(estimate_inline_width_units(&cell.text));
            }
        }
        widths.push((max_units * 8.0 + 24.0).clamp(96.0, 260.0));
    }
    widths
}

fn estimate_inline_width_units(text: &str) -> f32 {
    text.chars()
        .map(|ch| if ch.is_ascii() { 1.0 } else { 1.8 })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn para_text(b: &Block) -> &str {
        match b {
            Block::Para(i) => &i.text,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }

    #[test]
    fn tight_list_items_become_paragraphs() {
        let blocks = parse("我复查了一遍：\n\n1. 第一点 `cols`\n2. 第二点\n");
        assert_eq!(blocks.len(), 2);
        assert_eq!(para_text(&blocks[0]), "我复查了一遍：");
        match &blocks[1] {
            Block::List { ordered, start, items } => {
                assert!(*ordered);
                assert_eq!(*start, 1);
                assert_eq!(items.len(), 2);
                let Block::Para(first) = &items[0][0] else { panic!() };
                assert_eq!(first.text, "第一点 cols");
                assert!(first.spans.iter().any(|(r, s)| s.code && &first.text[r.clone()] == "cols"));
                assert!(first.links.is_empty());
            }
            other => panic!("expected list, got {other:?}"),
        }
    }

    #[test]
    fn fenced_code_keeps_language_and_text() {
        let blocks = parse("看这个：\n\n```rust\nfn main() {}\n```\n");
        assert_eq!(blocks[1], Block::Code { lang: "rust".into(), text: "fn main() {}".into() });
    }

    #[test]
    fn unterminated_code_block_while_streaming() {
        let blocks = parse("```py\nprint(1)\n");
        assert_eq!(blocks, vec![Block::Code { lang: "py".into(), text: "print(1)".into() }]);
    }

    #[test]
    fn mentions_are_tinted_outside_code_only() {
        let blocks = parse("@Codex 看看 `@claude` 和 a@agy.com，再问 @agy");
        let Block::Para(i) = &blocks[0] else { panic!() };
        let mentions: Vec<&str> = i.spans.iter().filter(|(_, s)| s.mention).map(|(r, _)| &i.text[r.clone()]).collect();
        assert_eq!(mentions, vec!["@Codex", "@agy"]);
    }

    #[test]
    fn soft_breaks_are_line_breaks_and_styles_nest() {
        let blocks = parse("第一行\n**粗 *斜* 体**");
        let Block::Para(i) = &blocks[0] else { panic!() };
        assert_eq!(i.text, "第一行\n粗 斜 体");
        let italic_bold = i.spans.iter().find(|(r, _)| &i.text[r.clone()] == "斜").map(|(_, s)| *s).unwrap();
        assert!(italic_bold.bold && italic_bold.italic);
    }

    #[test]
    fn tables_and_quotes() {
        let blocks = parse("> 引用\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        assert!(matches!(&blocks[0], Block::Quote(inner) if para_text(&inner[0]) == "引用"));
        match &blocks[1] {
            Block::Table { head, rows } => {
                assert_eq!(head.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
                assert_eq!(rows[0].iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vec!["1", "2"]);
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn plain_text_flattens() {
        assert_eq!(plain_text("**你好**\n\n- a\n- b"), "你好\na\nb");
    }

    #[test]
    fn streaming_unterminated_table_renders_live() {
        let blocks = parse("| 文件 | 改动 |\n|---|---|\n| engine.rs | +12");
        match &blocks[0] {
            Block::Table { head, rows } => {
                assert_eq!(head.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vec!["文件", "改动"]);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0][0].text, "engine.rs");
            }
            other => panic!("expected live table, got {other:?}"),
        }
    }

    #[test]
    fn mentions_ignore_bare_domains_and_match_fullwidth_and_claude_code() {
        let blocks = parse("访问 @claude.ai 没事，叫 ＠Claude 和 @claude-code 干活");
        let Block::Para(i) = &blocks[0] else { panic!() };
        let mentions: Vec<&str> = i.spans.iter().filter(|(_, s)| s.mention).map(|(r, _)| &i.text[r.clone()]).collect();
        assert_eq!(mentions, vec!["＠Claude", "@claude-code"]);
    }

    #[test]
    fn preserves_markdown_link_dest_urls_and_file_links() {
        let blocks = parse("看 [**Parley** 仓库](https://github.com/aileboeth/Parley) 和 [主入口](crates/parley-app/src/main.rs#L42-L60)");
        let Block::Para(i) = &blocks[0] else { panic!() };
        assert_eq!(i.links.len(), 2);
        assert_eq!(&i.text[i.links[0].0.clone()], "Parley 仓库");
        assert_eq!(i.links[0].1, LinkTarget::Url("https://github.com/aileboeth/Parley".into()));
        assert_eq!(&i.text[i.links[1].0.clone()], "主入口");
        assert_eq!(i.links[1].1, LinkTarget::File("crates/parley-app/src/main.rs#L42-L60".into()));
    }

    #[test]
    fn detects_bare_urls_with_punctuation_and_cjk_boundaries() {
        let blocks = parse("参考 (https://en.wikipedia.org/wiki/Rust_(language))，以及 https://example.com/foo_bar/a.rs。");
        let Block::Para(i) = &blocks[0] else { panic!() };
        let urls: Vec<(&str, &LinkTarget)> = i
            .links
            .iter()
            .map(|(r, t)| (&i.text[r.clone()], t))
            .collect();
        assert_eq!(
            urls,
            vec![
                (
                    "https://en.wikipedia.org/wiki/Rust_(language)",
                    &LinkTarget::Url("https://en.wikipedia.org/wiki/Rust_(language)".into())
                ),
                (
                    "https://example.com/foo_bar/a.rs",
                    &LinkTarget::Url("https://example.com/foo_bar/a.rs".into())
                ),
            ]
        );
    }

    #[test]
    fn detects_bare_and_inline_code_file_refs_without_false_positives() {
        let blocks = parse(
            "检查 src/main.rs:42:5 和 crates/parley-app/src/ui/room_modal.rs#L10-L20，还有 `crates/parley-app/src/desktop.rs:88` 和 diff_view.rs:12，忽略 `v0.1.1`、`rect.h`、12:30。",
        );
        let Block::Para(i) = &blocks[0] else { panic!() };
        let files: Vec<(&str, &LinkTarget)> = i
            .links
            .iter()
            .map(|(r, t)| (&i.text[r.clone()], t))
            .collect();
        assert_eq!(
            files,
            vec![
                ("src/main.rs:42:5", &LinkTarget::File("src/main.rs:42:5".into())),
                (
                    "crates/parley-app/src/ui/room_modal.rs#L10-L20",
                    &LinkTarget::File("crates/parley-app/src/ui/room_modal.rs#L10-L20".into())
                ),
                (
                    "crates/parley-app/src/desktop.rs:88",
                    &LinkTarget::File("crates/parley-app/src/desktop.rs:88".into())
                ),
                ("diff_view.rs:12", &LinkTarget::File("diff_view.rs:12".into())),
            ]
        );
    }

    #[test]
    fn absolute_paths_and_pictures_are_links() {
        let file_of = |md: &str| -> Option<(String, String)> {
            let blocks = parse(md);
            let Block::Para(i) = &blocks[0] else { panic!("{blocks:?}") };
            i.links.iter().find_map(|(range, target)| match target {
                LinkTarget::File(f) => Some((i.text[range.clone()].to_string(), f.clone())),
                _ => None,
            })
        };
        let same = |s: &str| Some((s.to_string(), s.to_string()));
        // Inline code may hold spaces and Chinese.
        assert_eq!(file_of(r"Generated `C:\Users\me\My Files\图 1.jpg` ok"), same(r"C:\Users\me\My Files\图 1.jpg"));
        assert_eq!(file_of(r"见 `D:\a\b.rs:12`"), same(r"D:\a\b.rs:12"));
        assert_eq!(file_of(r"在 `D:\work\out`"), same(r"D:\work\out"));
        // Prose: ends at a space, at Chinese punctuation, or right after the extension.
        assert_eq!(file_of(r"保存到 D:\图\img09_open.jpg，请看"), same(r"D:\图\img09_open.jpg"));
        assert_eq!(file_of(r"保存在D:\a\report.final.pdf里了"), same(r"D:\a\report.final.pdf"));
        assert_eq!(file_of("see C:/x/y.md#L3-L5 now"), same("C:/x/y.md#L3-L5"));
        assert_eq!(file_of("![预览](out/shot.png)"), Some(("预览".into(), "out/shot.png".into())));
        assert_eq!(file_of("![](out/shot.png)"), Some(("shot.png".into(), "out/shot.png".into())));
        for no in ["时间 10:30/天", "https://a.b/c.png", r"`key: C:\x`", r"C:\..\secret.txt"] {
            assert_eq!(file_of(no), None, "{no}");
        }
    }

    #[test]
    fn fenced_code_does_not_extract_links_or_file_refs() {
        let blocks = parse("```\nhttps://example.com\nsrc/main.rs:42\n```\n");
        assert!(matches!(&blocks[0], Block::Code { .. }));
    }

    #[test]
    fn bare_dotted_identifiers_and_generic_props_do_not_false_link_while_lockfiles_and_compounds_do() {
        let blocks = parse(
            "不要把 `tooltip.modao.controls.lock`、`foo.lock`、`app.cfg`、`server.conf`、`node.env`、`a.b.c.ts` 当成文件；但 `Cargo.lock`、`package-lock.json`、`yarn.lock`、`.env`、`global.d.ts`、`app.test.ts`、`vite.config.ts`、`styles.module.css`、`src/app.cfg` 和 `foo.lock:12` 应当可点击。",
        );
        let Block::Para(i) = &blocks[0] else { panic!() };
        let files: Vec<&str> = i
            .links
            .iter()
            .filter_map(|(_, t)| match t {
                LinkTarget::File(f) => Some(f.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            files,
            vec![
                "Cargo.lock",
                "package-lock.json",
                "yarn.lock",
                ".env",
                "global.d.ts",
                "app.test.ts",
                "vite.config.ts",
                "styles.module.css",
                "src/app.cfg",
                "foo.lock:12",
            ]
        );
    }

    #[test]
    fn rejected_unclickable_links_are_not_styled_as_links() {
        let blocks = parse("看 [锚点](#sec)、[脚本](javascript:alert(1))、[空]() 和 [有效](https://example.com)");
        let Block::Para(i) = &blocks[0] else { panic!() };
        assert_eq!(i.links.len(), 1);
        assert_eq!(&i.text[i.links[0].0.clone()], "有效");
        let styled_links: Vec<&str> = i
            .spans
            .iter()
            .filter(|(_, s)| s.link)
            .map(|(r, _)| &i.text[r.clone()])
            .collect();
        assert_eq!(styled_links, vec!["有效"]);
    }

    #[test]
    fn code_blocks_in_a_row_share_a_card_and_boxes_stand_clear() {
        let blocks = parse("正文\n\n```text\na\n```\n\n```rust\nb\n```\n\n| a |\n|---|\n| b |\n\n结尾\n\n```\nc\n```");
        assert_eq!((0..blocks.len()).map(|ix| code_run(&blocks, ix)).collect::<Vec<_>>(), vec![0, 2, 1, 0, 0, 1]);
        let gaps: Vec<f32> = blocks.windows(2).map(|w| extra_gap(&w[0], &w[1])).collect();
        assert_eq!(gaps, vec![6., 14., 14., 6., 6.]);
    }

    #[test]
    fn prose_blocks_wrap_but_code_and_drawings_keep_their_lines() {
        assert!(wraps_in_block("text", "经历：上课坐靠窗后排，同组或顺路回公寓时话多几句；旧笔记本按日期收着摘抄"));
        assert!(wraps_in_block("", "一行是一条消息\n\n只显示纯文本"));
        assert!(!wraps_in_block("rust", "let x = 1;"));
        assert!(!wraps_in_block("text", "你发消息\n ├─ 纯聊天\n └─ 纯决策"));
        assert!(!wraps_in_block("text", "+----+----+\n| a  | b  |"));
        assert!(!wraps_in_block("", "name      size\nfoo.rs    12"));
        assert_ne!(scroll_key(Some(1), 2), scroll_key(Some(2), 2));
    }

    #[test]
    fn code_block_hash_scopes_by_msg_id_and_table_widths_align_ragged_rows() {
        let h1 = code_block_hash(Some(10), "rs", "fn a() {}", 1);
        let h2 = code_block_hash(Some(11), "rs", "fn a() {}", 1);
        assert_ne!(h1, h2);

        let blocks = parse("| A | B |\n|---|---|\n| short | much longer description text |");
        let Block::Table { head, rows } = &blocks[0] else { panic!() };
        let widths = estimate_table_col_widths(head, rows);
        assert_eq!(widths.len(), 2);
        assert!(widths[1] > widths[0]);
        assert!(widths[0] >= 96.0);
    }
}
