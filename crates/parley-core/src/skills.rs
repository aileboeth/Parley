//! Unified multi-vendor skill, plugin, and custom slash command discovery, caching,
//! disambiguation, prompt expansion, and ambient project-local catalog builder.
//!
//! Discovers skills and commands across:
//! - Claude Code (`~/.claude/skills`, `~/.claude/commands`, enabled plugins from
//!   `installed_plugins.json` ∩ `settings.json.enabledPlugins`, project `.claude/{skills,commands}`)
//! - Antigravity (`~/.gemini/config/skills`, enabled `~/.gemini/config/plugins/*/skills`,
//!   `skills.json`, builtin skills, project `.agents/skills`, `.agent/skills`, `.gemini/skills`)
//! - Codex (`~/.codex/skills`, `~/.codex/prompts`, enabled plugins from `config.toml` ->
//!   `plugins/cache`, builtin `.system` skills, project `.codex/skills`)
//! - Shared cross-agent (`~/.agents/skills`, project `.agents/skills`)
//!
//! Security & hygiene invariants:
//! - NEVER reads secret keys (`env`, tokens, credentials, `auth.json`, `apiKeyHelper`).
//! - User-global roots follow Windows NTFS junctions / symlinks (with canonical cycle protection)
//!   so junction-installed skills work identically to physical directories.
//! - Project-local roots enforce strict canonical containment inside `repo_root`, rejecting
//!   symlinks/reparse points that escape the repository, binary/NUL files, and oversize files.
//! - Skill frontmatter `hooks` are NEVER auto-executed by Parley (surfaced as metadata/advisory).

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::claude_sync::resolve_source_claude_dir;
use crate::codex_sync::resolve_source_codex_home;
use crate::config::{normalize_path, strip_verbatim_prefix, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::models::Vendor;
use crate::storage::utc_now_iso;

/// Maximum bytes read from any single `SKILL.md` or command `.md` file.
pub const MAX_SKILL_FILE_BYTES: usize = 128 * 1024;
/// Maximum bytes inlined directly inside `<skill-instructions>` before degrading to excerpt + `Read`.
pub const MAX_INLINE_SKILL_BODY_BYTES: usize = 48 * 1024;
/// Head excerpt size used when an expanded skill body exceeds [`MAX_INLINE_SKILL_BODY_BYTES`].
pub const LARGE_SKILL_EXCERPT_BYTES: usize = 4 * 1024;
/// Maximum byte ceiling for the ambient `<parley-project-skills>` catalog.
pub const MAX_PROJECT_CATALOG_BYTES: usize = 2_048;
/// Maximum skill entries included in the ambient `<parley-project-skills>` catalog.
pub const MAX_PROJECT_CATALOG_ENTRIES: usize = 20;

const CACHE_TTL: Duration = Duration::from_secs(5);
const MAX_CACHED_REPOS: usize = 32;
const MAX_COMMAND_DEPTH: usize = 3;
const MAX_HOOK_PREVIEW_CHARS: usize = 160;
const MAX_DESC_CATALOG_CHARS: usize = 120;

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Public Domain Types
// ---------------------------------------------------------------------------

/// Vendor or shared ecosystem that owns a discovered skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillOrigin {
    Claude,
    Agy,
    Codex,
    Shared,
}

impl SkillOrigin {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkillOrigin::Claude => "claude",
            SkillOrigin::Agy => "agy",
            SkillOrigin::Codex => "codex",
            SkillOrigin::Shared => "shared",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            SkillOrigin::Claude => "Claude",
            SkillOrigin::Agy => "Antigravity",
            SkillOrigin::Codex => "Codex",
            SkillOrigin::Shared => "Shared",
        }
    }

    pub fn from_vendor(vendor: Vendor) -> Self {
        match vendor {
            Vendor::Claude => SkillOrigin::Claude,
            Vendor::Codex => SkillOrigin::Codex,
            Vendor::Agy => SkillOrigin::Agy,
        }
    }

    pub fn matches_vendor(&self, vendor: Vendor) -> bool {
        match (self, vendor) {
            (SkillOrigin::Claude, Vendor::Claude)
            | (SkillOrigin::Codex, Vendor::Codex)
            | (SkillOrigin::Agy, Vendor::Agy) => true,
            (SkillOrigin::Shared, _) => true,
            _ => false,
        }
    }

    /// Lower rank wins during bare `/name` resolution.
    fn resolution_rank(&self, preferred_vendor: Option<Vendor>) -> u8 {
        if let Some(v) = preferred_vendor {
            if *self == SkillOrigin::from_vendor(v) {
                return 0;
            }
        }
        match self {
            SkillOrigin::Shared => 1,
            SkillOrigin::Claude => 2,
            SkillOrigin::Agy => 3,
            SkillOrigin::Codex => 4,
        }
    }

    /// Fixed tie-break rank for deterministic deduplication & display.
    fn dedup_rank(&self) -> u8 {
        match self {
            SkillOrigin::Claude => 0,
            SkillOrigin::Shared => 1,
            SkillOrigin::Agy => 2,
            SkillOrigin::Codex => 3,
        }
    }
}

/// Scope where a skill was discovered.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SkillScope {
    Project,
    Global,
    Plugin { plugin_name: String },
    Builtin,
}

impl SkillScope {
    pub fn is_project(&self) -> bool {
        matches!(self, SkillScope::Project)
    }

    pub fn is_builtin(&self) -> bool {
        matches!(self, SkillScope::Builtin)
    }

    pub fn plugin_name(&self) -> Option<&str> {
        match self {
            SkillScope::Plugin { plugin_name } => Some(plugin_name.as_str()),
            _ => None,
        }
    }

    pub fn scope_attr(&self) -> String {
        match self {
            SkillScope::Project => "project".to_string(),
            SkillScope::Global => "global".to_string(),
            SkillScope::Plugin { plugin_name } => format!("plugin:{plugin_name}"),
            SkillScope::Builtin => "builtin".to_string(),
        }
    }

    fn priority_rank(&self) -> u8 {
        match self {
            SkillScope::Project => 0,
            SkillScope::Global => 1,
            SkillScope::Plugin { .. } => 2,
            SkillScope::Builtin => 3,
        }
    }
}

/// On-disk layout of the skill or slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillFormat {
    /// Directory containing `SKILL.md` (modern Claude / Agy / Codex / Shared format).
    SkillDir,
    /// Standalone `.md` file under `commands/` or `prompts/` (legacy custom slash command).
    CommandFile,
}

/// Read-only summary of lifecycle hooks declared in a skill's frontmatter (never auto-executed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillHookSummary {
    pub event: String,
    pub command_count: usize,
    pub preview: String,
}

/// Metadata descriptor for a single discovered skill, plugin skill, or custom slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDescriptor {
    /// Stable unique identifier (e.g. `"global:claude:web"`, `"plugin:agy:gemini-api:gemini-api-dev"`).
    pub id: String,
    /// Primary slash name without leading `/` (lowercased, e.g. `"web"`, `"exe"`, `"officecli"`).
    pub name: String,
    /// Disambiguation aliases without leading `/` (e.g. `"claude:web"`, `"project:foo"`, `"gemini-api:gemini-api-dev"`).
    #[serde(default)]
    pub qualified_names: Vec<String>,
    /// Recommended command name without leading `/` to insert from completion menus (`name` if unambiguous, else qualified).
    pub invoke_name: String,
    pub description: String,
    #[serde(default)]
    pub argument_hint: String,
    pub origin: SkillOrigin,
    pub scope: SkillScope,
    pub format: SkillFormat,
    /// Absolute POSIX-normalized path to `SKILL.md` or `<cmd>.md`.
    pub file_path: String,
    /// Absolute POSIX-normalized base directory of the skill (parent of `SKILL.md`, or commands root).
    pub base_dir: String,
    /// Absolute POSIX-normalized root directory of the owning plugin when `scope` is `Plugin`.
    #[serde(default)]
    pub plugin_root: Option<String>,
    /// True if `disable-model-invocation: true` OR Claude `skillOverrides` sets `"user-invocable-only"`.
    #[serde(default)]
    pub disable_model_invocation: bool,
    /// Defaults to `true`; false only if frontmatter explicitly sets `user-invocable: false`.
    #[serde(default = "default_true")]
    pub user_invocable: bool,
    /// True when marked `"user-invocable-only"` via Claude `settings.json` `skillOverrides`.
    #[serde(default)]
    pub is_sub_skill_override: bool,
    /// True when frontmatter declares a `hooks` block (never auto-executed by Parley).
    #[serde(default)]
    pub has_hooks: bool,
    #[serde(default)]
    pub hooks: Vec<SkillHookSummary>,
    /// True for repository-local skills under the current room's workspace.
    #[serde(default)]
    pub is_project_local: bool,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Secondary origins where an identical-content copy was deduplicated into this descriptor.
    #[serde(default)]
    pub also_in: Vec<SkillOrigin>,
}

/// Snapshot of discovered skills for an optional repository context.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillCatalogSnapshot {
    pub repo_path: String,
    pub scanned_at: String,
    pub skills: Vec<SkillDescriptor>,
    pub plugin_count: usize,
    pub has_collisions: bool,
}

/// Request payload for `ParleyEngine::list_skills` and IPC `skills.list` / `rooms.skills.list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListSkillsRequest {
    pub room_id: Option<String>,
    pub repo_path: Option<String>,
    pub refresh: bool,
    pub include_builtin: bool,
}

/// Parsed leading `/command [args]` from a user message (after optional leading `@Vendor` mentions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInvocation {
    /// Raw command token without leading `/` (e.g. `"web"`, `"claude:web"`, `"project:deploy"`).
    pub raw_name: String,
    /// Arguments text following the slash command token.
    pub arguments: String,
    /// True if leading `@Vendor` / `@all` mentions preceded the `/command`.
    pub had_leading_mentions: bool,
}

/// Fully expanded skill prompt block ready for injection into a vendor turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpandedSkillPrompt {
    pub skill: SkillDescriptor,
    pub arguments: String,
    /// Clean `<parley-skill-invocation ...>...</parley-skill-invocation>` block.
    pub prompt_block: String,
    /// Additional user-global skill directories needed for `--add-dir` in strict headless Claude turns.
    pub extra_read_dirs: Vec<PathBuf>,
    /// Compact 1-line metadata hint for the Arbiter `EntrySnapshot` (never contains full `SKILL.md`).
    pub arbiter_summary: String,
    /// Step label for UI progress disclosure (e.g. `"Skill /web"`).
    pub step_label: String,
    /// Step detail for UI progress disclosure (e.g. `"Global · Claude · C:/Users/.../SKILL.md"`).
    pub step_detail: String,
}

/// Parsed subset of YAML frontmatter from a `SKILL.md` or command `.md` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillFrontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub argument_hint: Option<String>,
    pub disable_model_invocation: Option<bool>,
    pub user_invocable: Option<bool>,
    pub allowed_tools: Vec<String>,
    pub hooks: Vec<SkillHookSummary>,
}

// ---------------------------------------------------------------------------
// Zero-Dependency YAML Frontmatter Parser
// ---------------------------------------------------------------------------

fn count_leading_spaces(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

/// Strip a trailing YAML `# comment` outside single/double quotes (only when `#` is at start
/// or immediately preceded by whitespace, per YAML 1.2).
fn strip_yaml_inline_comment(raw: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_ws = true;
    let mut chars = raw.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_single {
            if ch == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            prev_ws = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                chars.next();
            } else if ch == '"' {
                in_double = false;
            }
            prev_ws = false;
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                prev_ws = false;
            }
            '"' => {
                in_double = true;
                prev_ws = false;
            }
            '#' if prev_ws => {
                return raw[..idx].trim_end();
            }
            _ => {
                prev_ws = ch.is_whitespace();
            }
        }
    }
    raw.trim_end()
}

/// Returns true if a single- or double-quoted YAML scalar starting at `raw` is closed on the
/// same line (ignoring any trailing inline `# comment`).
fn is_closed_yaml_quoted_scalar(raw: &str) -> bool {
    let s = strip_yaml_inline_comment(raw).trim();
    if let Some(rest) = s.strip_prefix('\'') {
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    return chars.all(char::is_whitespace);
                }
            }
        }
        return false;
    }
    if let Some(rest) = s.strip_prefix('"') {
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                let _ = chars.next();
            } else if ch == '"' {
                return chars.as_str().trim().is_empty();
            }
        }
        return false;
    }
    true
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    s.to_string()
}

fn parse_yaml_bool(raw: &str) -> Option<bool> {
    let cleaned = strip_yaml_inline_comment(raw);
    match unquote_yaml_scalar(cleaned).trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockScalarStyle {
    Folded,
    Literal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockChomp {
    Clip,
    Strip,
    Keep,
}

fn parse_block_scalar_header(rest: &str) -> Option<(BlockScalarStyle, BlockChomp)> {
    let trimmed = rest.trim();
    // Strip optional trailing YAML comment after whitespace.
    let token = trimmed.split_whitespace().next()?;
    let first = token.chars().next()?;
    let style = match first {
        '>' => BlockScalarStyle::Folded,
        '|' => BlockScalarStyle::Literal,
        _ => return None,
    };
    let mut chomp = BlockChomp::Clip;
    for ch in token[1..].chars() {
        match ch {
            '-' => chomp = BlockChomp::Strip,
            '+' => chomp = BlockChomp::Keep,
            '1'..='9' => {}
            _ => return None,
        }
    }
    Some((style, chomp))
}

fn assemble_block_scalar(lines: &[&str], style: BlockScalarStyle, chomp: BlockChomp) -> String {
    let min_indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| count_leading_spaces(l))
        .min()
        .unwrap_or(0);

    let mut stripped: Vec<&str> = Vec::with_capacity(lines.len());
    for &l in lines {
        if l.trim().is_empty() {
            stripped.push("");
        } else {
            let cut = min_indent.min(l.len());
            stripped.push(&l[cut..]);
        }
    }

    // Trim trailing blank lines for Strip/Clip before folding.
    let mut trailing_blanks = 0usize;
    while stripped.last().is_some_and(|l| l.is_empty()) {
        stripped.pop();
        trailing_blanks += 1;
    }

    let mut out = match style {
        BlockScalarStyle::Literal => stripped.join("\n"),
        BlockScalarStyle::Folded => {
            let mut acc = String::new();
            let mut prev_was_empty = false;
            let mut prev_was_more_indented = false;
            for (idx, line) in stripped.iter().enumerate() {
                if line.is_empty() {
                    acc.push('\n');
                    prev_was_empty = true;
                    continue;
                }
                let more_indented = line.starts_with([' ', '\t']);
                if idx > 0 && !prev_was_empty {
                    if more_indented || prev_was_more_indented {
                        acc.push('\n');
                    } else {
                        acc.push(' ');
                    }
                }
                acc.push_str(line.trim_end());
                prev_was_empty = false;
                prev_was_more_indented = more_indented;
            }
            acc
        }
    };

    match chomp {
        BlockChomp::Strip => {
            out = out.trim_end_matches('\n').to_string();
        }
        BlockChomp::Clip => {
            out = out.trim_end_matches('\n').to_string();
        }
        BlockChomp::Keep => {
            for _ in 0..trailing_blanks {
                out.push('\n');
            }
        }
    }
    out
}

fn truncate_chars_clean(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = collapsed.chars().take(keep).collect();
    format!("{}…", prefix.trim_end())
}

fn parse_hooks_block(lines: &[&str]) -> Vec<SkillHookSummary> {
    let event_indent = lines
        .iter()
        .filter(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('#')
        })
        .map(|l| count_leading_spaces(l))
        .min()
        .unwrap_or(2);

    let mut order: Vec<String> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut previews: HashMap<String, String> = HashMap::new();
    let mut current_event: Option<String> = None;

    let ensure_event =
        |ev_name: &str, order: &mut Vec<String>, counts: &mut HashMap<String, usize>| {
            if !counts.contains_key(ev_name) {
                order.push(ev_name.to_string());
                counts.insert(ev_name.to_string(), 0);
            }
        };

    for &raw_line in lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = count_leading_spaces(raw_line);
        if indent == event_indent && !trimmed.starts_with('-') {
            if let Some((ev, _)) = trimmed.split_once(':') {
                let ev_name = unquote_yaml_scalar(strip_yaml_inline_comment(ev))
                    .trim()
                    .to_string();
                if !ev_name.is_empty() {
                    ensure_event(&ev_name, &mut order, &mut counts);
                    current_event = Some(ev_name);
                    continue;
                }
            }
        }

        // Top-level list-style `hooks:\n  - event: Stop\n    command: ...` or `hooks:\n  - command: ...`
        let is_top_list_item = indent == event_indent && trimmed.starts_with('-');
        let stripped_item = trimmed.strip_prefix('-').map(str::trim).unwrap_or(trimmed);
        if is_top_list_item {
            if let Some((k, v)) = stripped_item.split_once(':') {
                let key = k.trim();
                if key.eq_ignore_ascii_case("event") || key.eq_ignore_ascii_case("hook") {
                    let ev_name = unquote_yaml_scalar(strip_yaml_inline_comment(v))
                        .trim()
                        .to_string();
                    if !ev_name.is_empty() {
                        ensure_event(&ev_name, &mut order, &mut counts);
                        current_event = Some(ev_name);
                        continue;
                    }
                }
            }
            if current_event.is_none() {
                ensure_event("hook", &mut order, &mut counts);
                current_event = Some("hook".to_string());
            }
        }

        if let Some(ref ev_name) = current_event {
            if let Some((k, v)) = stripped_item.split_once(':') {
                let key = k.trim();
                if key.eq_ignore_ascii_case("command")
                    || key.eq_ignore_ascii_case("prompt")
                    || key.eq_ignore_ascii_case("url")
                {
                    let cmd = unquote_yaml_scalar(strip_yaml_inline_comment(v));
                    *counts.entry(ev_name.clone()).or_insert(0) += 1;
                    if !cmd.is_empty() {
                        previews
                            .entry(ev_name.clone())
                            .or_insert_with(|| truncate_chars_clean(&cmd, MAX_HOOK_PREVIEW_CHARS));
                    }
                }
            } else if is_top_list_item {
                let scalar = unquote_yaml_scalar(strip_yaml_inline_comment(stripped_item));
                if !scalar.is_empty() && !matches!(scalar.as_str(), "{}" | "[]" | "null" | "~") {
                    *counts.entry(ev_name.clone()).or_insert(0) += 1;
                    previews
                        .entry(ev_name.clone())
                        .or_insert_with(|| truncate_chars_clean(&scalar, MAX_HOOK_PREVIEW_CHARS));
                }
            }
        }
    }

    order
        .into_iter()
        .map(|event| {
            let count = counts.get(&event).copied().unwrap_or(0).max(1);
            let preview = previews.remove(&event).unwrap_or_default();
            SkillHookSummary {
                event,
                command_count: count,
                preview,
            }
        })
        .collect()
}

fn parse_inline_or_csv_list(raw: &str) -> Vec<String> {
    let trimmed = strip_yaml_inline_comment(raw).trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    inner
        .split(',')
        .map(|part| unquote_yaml_scalar(strip_yaml_inline_comment(part)))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse optional YAML frontmatter (`--- ... ---`) at the top of a Markdown skill/command file,
/// returning `(parsed_frontmatter, body_markdown_slice)`.
///
/// Supports single-line quoted/unquoted values, multiline YAML block scalars (`>-`, `>`, `|-`, `|`),
/// multiline quoted scalars, inline or indented lists (`allowed-tools`), booleans with inline
/// comments, and nested or list-style `hooks:` event summaries.
pub fn parse_skill_frontmatter(raw: &str) -> (SkillFrontmatter, &str) {
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let after_open = if let Some(first_nl) = clean.find('\n') {
        let first_line = clean[..first_nl].trim_end_matches('\r');
        if first_line.trim_end_matches([' ', '\t']) == "---" {
            &clean[first_nl + 1..]
        } else {
            return (SkillFrontmatter::default(), clean);
        }
    } else {
        return (SkillFrontmatter::default(), clean);
    };

    // Locate closing `---` line at column 0.
    let mut offset = 0usize;
    let mut fm_end: Option<usize> = None;
    let mut body_start: usize = after_open.len();
    for line in after_open.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if content.trim_end() == "---" && !content.starts_with([' ', '\t']) {
            fm_end = Some(offset);
            body_start = offset + line.len();
            break;
        }
        offset += line.len();
    }
    // Also handle closing `---` at EOF without trailing newline.
    if fm_end.is_none() && after_open[offset..].trim_end() == "---" {
        fm_end = Some(offset);
        body_start = after_open.len();
    }

    let Some(fm_end_idx) = fm_end else {
        return (SkillFrontmatter::default(), clean);
    };

    let fm_str = &after_open[..fm_end_idx];
    let body = &after_open[body_start..];
    let lines: Vec<&str> = fm_str.lines().collect();

    let mut fm = SkillFrontmatter::default();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || count_leading_spaces(line) > 0 {
            i += 1;
            continue;
        }
        let Some((raw_key, raw_rest)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let rest = raw_rest.trim();
        i += 1;

        // Collect all subsequent indented or blank lines belonging to this top-level key.
        let mut nested: Vec<&str> = Vec::new();
        while i < lines.len() {
            let next = lines[i];
            if next.trim().is_empty() || count_leading_spaces(next) > 0 {
                nested.push(next);
                i += 1;
            } else {
                break;
            }
        }
        // Trim trailing blank lines from nested block.
        while nested.last().is_some_and(|l| l.trim().is_empty()) {
            nested.pop();
        }

        if key == "hooks" {
            fm.hooks = parse_hooks_block(&nested);
            let rest_clean = strip_yaml_inline_comment(rest).trim();
            if fm.hooks.is_empty() {
                if !matches!(rest_clean, "" | "{}" | "[]" | "null" | "~") {
                    fm.hooks.push(SkillHookSummary {
                        event: "hook".to_string(),
                        command_count: 1,
                        preview: truncate_chars_clean(rest_clean, MAX_HOOK_PREVIEW_CHARS),
                    });
                } else if let Some(first_line) = nested
                    .iter()
                    .map(|l| strip_yaml_inline_comment(l).trim())
                    .find(|t| !t.is_empty() && !matches!(*t, "{}" | "[]" | "null" | "~"))
                {
                    fm.hooks.push(SkillHookSummary {
                        event: "hook".to_string(),
                        command_count: 1,
                        preview: truncate_chars_clean(first_line, MAX_HOOK_PREVIEW_CHARS),
                    });
                }
            }
            continue;
        }

        if key == "allowed-tools" || key == "allowed_tools" {
            let rest_clean = strip_yaml_inline_comment(rest).trim();
            if rest_clean.starts_with('[') && !rest_clean.ends_with(']') && !nested.is_empty() {
                let mut combined = String::from(rest_clean);
                for nl in &nested {
                    let t = strip_yaml_inline_comment(nl).trim();
                    if !t.is_empty() {
                        combined.push(' ');
                        combined.push_str(t);
                    }
                }
                fm.allowed_tools.extend(parse_inline_or_csv_list(&combined));
                continue;
            }
            if !rest_clean.is_empty() {
                fm.allowed_tools.extend(parse_inline_or_csv_list(rest_clean));
            }
            for nl in &nested {
                let t = strip_yaml_inline_comment(nl).trim();
                if let Some(item) = t.strip_prefix('-') {
                    let val = unquote_yaml_scalar(strip_yaml_inline_comment(item));
                    if !val.is_empty() {
                        fm.allowed_tools.push(val);
                    }
                }
            }
            continue;
        }

        let value = if let Some((style, chomp)) = parse_block_scalar_header(rest) {
            assemble_block_scalar(&nested, style, chomp)
        } else if rest.is_empty() && !nested.is_empty() {
            let joined = nested
                .iter()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect::<Vec<_>>()
                .join(" ");
            unquote_yaml_scalar(strip_yaml_inline_comment(&joined))
        } else if !nested.is_empty()
            && (!rest.starts_with(['\'', '"']) || !is_closed_yaml_quoted_scalar(rest))
        {
            // Plain multi-line folded scalar or unclosed multi-line quoted scalar starting on the key's line.
            let mut parts = vec![rest];
            for nl in &nested {
                let t = nl.trim();
                if !t.is_empty() && (!t.starts_with('#') || rest.starts_with(['\'', '"'])) {
                    parts.push(t);
                }
            }
            let joined = parts.join(" ");
            if rest.starts_with(['\'', '"']) {
                unquote_yaml_scalar(strip_yaml_inline_comment(&joined))
            } else {
                unquote_yaml_scalar(&joined)
            }
        } else if rest.starts_with(['\'', '"']) {
            unquote_yaml_scalar(strip_yaml_inline_comment(rest))
        } else {
            unquote_yaml_scalar(rest)
        };

        match key.as_str() {
            "name" => {
                let cleaned = unquote_yaml_scalar(strip_yaml_inline_comment(&value));
                if !cleaned.trim().is_empty() {
                    fm.name = Some(cleaned.trim().to_string());
                }
            }
            "description" if !value.trim().is_empty() => {
                fm.description = Some(value.trim().to_string())
            }
            "argument-hint" | "argument_hint" if !value.trim().is_empty() => {
                fm.argument_hint = Some(value.trim().to_string())
            }
            "disable-model-invocation" | "disable_model_invocation" => {
                fm.disable_model_invocation = parse_yaml_bool(&value);
            }
            "user-invocable" | "user_invocable" => {
                fm.user_invocable = parse_yaml_bool(&value);
            }
            _ => {}
        }
    }

    (fm, body)
}

fn extract_fallback_description(body: &str) -> String {
    let mut in_html_comment = false;
    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if in_html_comment {
            if trimmed.contains("-->") {
                in_html_comment = false;
            }
            continue;
        }
        if trimmed.starts_with("<!--") {
            if !trimmed.contains("-->") {
                in_html_comment = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches(|c: char| matches!(c, '#' | '>' | '-' | '*' | '+'))
            .trim();
        if !cleaned.is_empty() {
            return truncate_chars_clean(cleaned, MAX_DESC_CATALOG_CHARS);
        }
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Discovery Roots & Safe File Readers
// ---------------------------------------------------------------------------

/// Filesystem roots scanned for global, plugin, and built-in skills.
/// Injectable in tests so unit tests never depend on the host user profile.
#[derive(Debug, Clone, Default)]
pub struct SkillRoots {
    pub claude_dir: Option<PathBuf>,
    pub isolated_claude_dir: Option<PathBuf>,
    pub gemini_config_dir: Option<PathBuf>,
    pub agy_builtin_skills_dir: Option<PathBuf>,
    pub shared_agents_skills_dir: Option<PathBuf>,
    pub codex_dir: Option<PathBuf>,
}

fn resolve_gemini_home() -> Option<PathBuf> {
    for (k, v) in std::env::vars() {
        if k.eq_ignore_ascii_case("GEMINI_HOME") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    dirs::home_dir().map(|h| h.join(".gemini"))
}

impl SkillRoots {
    /// Discover standard global skill/plugin roots for the current user and Parley configuration.
    pub fn discover(cfg: &ParleyConfig) -> Self {
        let claude_home = cfg.claude_home();
        let claude_dir = resolve_source_claude_dir(&claude_home);
        let isolated_claude_dir = cfg.isolate_claude_home.then_some(claude_home);

        let gemini_home = resolve_gemini_home();
        let gemini_config_dir = gemini_home.as_ref().map(|g| {
            let is_config_leaf = g
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("config"));
            if is_config_leaf {
                g.clone()
            } else {
                g.join("config")
            }
        });
        let agy_builtin_skills_dir = gemini_home
            .as_ref()
            .map(|g| g.join("antigravity").join("builtin").join("skills"));
        let shared_agents_skills_dir = dirs::home_dir().map(|h| h.join(".agents").join("skills"));
        let codex_dir = resolve_source_codex_home(&cfg.codex_home());

        Self {
            claude_dir,
            isolated_claude_dir,
            gemini_config_dir,
            agy_builtin_skills_dir,
            shared_agents_skills_dir,
            codex_dir,
        }
    }
}

fn canonical_key(path: &Path) -> String {
    let norm = to_posix_string(&normalize_path(path));
    if cfg!(windows) {
        norm.to_ascii_lowercase()
    } else {
        norm
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_path_within(child: &Path, parent: &Path) -> bool {
    #[cfg(windows)]
    {
        let c = to_posix_string(child).to_ascii_lowercase();
        let p = to_posix_string(parent)
            .trim_end_matches('/')
            .to_ascii_lowercase();
        c == p || (c.starts_with(&p) && c.as_bytes().get(p.len()) == Some(&b'/'))
    }
    #[cfg(not(windows))]
    {
        child.starts_with(parent)
    }
}

/// Read a UTF-8 skill file strictly contained inside `canon_repo_root` (rejecting symlinks/reparse
/// points that escape `canon_repo_root`, non-regular files, binary/NUL bytes, and oversize files).
fn read_jailed_project_skill_file(
    path: &Path,
    canon_repo_root: &Path,
) -> Option<(PathBuf, Vec<u8>, String)> {
    let canon_file = strip_verbatim_prefix(std::fs::canonicalize(path).ok()?);
    if !is_path_within(&canon_file, canon_repo_root) {
        return None;
    }
    let meta = std::fs::metadata(&canon_file).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SKILL_FILE_BYTES {
        return None;
    }
    let file = std::fs::File::open(&canon_file).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_SKILL_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_SKILL_FILE_BYTES || buf.contains(&0u8) {
        return None;
    }
    let text = String::from_utf8(buf.clone()).ok()?;
    Some((canon_file, buf, text))
}

/// Read a user-global or plugin UTF-8 skill file (follows user-created junctions/symlinks;
/// enforces regular file, size cap, non-binary, UTF-8).
fn read_user_skill_file(path: &Path) -> Option<(PathBuf, Vec<u8>, String)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SKILL_FILE_BYTES {
        return None;
    }
    let canon_file = strip_verbatim_prefix(
        std::fs::canonicalize(path).unwrap_or_else(|_| normalize_path(path)),
    );
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_SKILL_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_SKILL_FILE_BYTES || buf.contains(&0u8) {
        return None;
    }
    let text = String::from_utf8(buf.clone()).ok()?;
    Some((canon_file, buf, text))
}

/// Safe non-secret metadata parsed from Claude `settings.json` (NEVER reads `env`, tokens, hooks).
#[derive(Debug, Default)]
struct ClaudeSettingsSkillMeta {
    enabled_plugins: HashMap<String, bool>,
    skill_overrides: HashMap<String, String>,
}

fn read_claude_settings_skill_meta(claude_dir: &Path) -> ClaudeSettingsSkillMeta {
    let path = claude_dir.join("settings.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return ClaudeSettingsSkillMeta::default();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return ClaudeSettingsSkillMeta::default();
    };
    let Some(obj) = val.as_object() else {
        return ClaudeSettingsSkillMeta::default();
    };

    let mut meta = ClaudeSettingsSkillMeta::default();
    if let Some(ep) = obj.get("enabledPlugins").and_then(Value::as_object) {
        for (k, v) in ep {
            if let Some(b) = v.as_bool() {
                meta.enabled_plugins.insert(k.trim().to_string(), b);
            }
        }
    }
    if let Some(so) = obj.get("skillOverrides").and_then(Value::as_object) {
        for (k, v) in so {
            if let Some(mode) = v.as_str() {
                meta.skill_overrides.insert(
                    k.trim().to_ascii_lowercase(),
                    mode.trim().to_ascii_lowercase(),
                );
            }
        }
    }
    meta
}

/// Safe non-secret plugin enablement map parsed from Antigravity `~/.gemini/config/config.json`.
fn read_agy_config_plugin_flags(gemini_config_dir: &Path) -> HashMap<String, Option<bool>> {
    let path = gemini_config_dir.join("config.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return HashMap::new();
    };
    let Some(plugins) = val.get("plugins").and_then(Value::as_object) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (dir_name, entry) in plugins {
        let enabled = entry
            .as_object()
            .and_then(|o| o.get("enabled"))
            .and_then(Value::as_bool);
        out.insert(dir_name.trim().to_string(), enabled);
    }
    out
}

/// Safe non-secret enabled plugin list parsed ONLY from `[plugins.*]` in `~/.codex/config.toml`.
fn read_codex_enabled_plugins(codex_dir: &Path) -> Vec<(String, String)> {
    let path = codex_dir.join("config.toml");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = toml::from_str::<toml::Value>(clean) else {
        return Vec::new();
    };
    let Some(plugins) = val.get("plugins").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (key, entry) in plugins {
        let enabled = entry
            .as_table()
            .and_then(|t| t.get("enabled"))
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        if !enabled {
            continue;
        }
        if let Some((plugin_name, marketplace)) = key.split_once('@') {
            let p = plugin_name.trim();
            let mp = marketplace.trim();
            if !p.is_empty() && !mp.is_empty() {
                out.push((p.to_string(), mp.to_string()));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn sanitize_skill_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('/')
        .to_ascii_lowercase()
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains("..")
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_whitespace)
}

#[derive(Debug, Clone)]
struct DiscoveredCandidate {
    desc: SkillDescriptor,
    canon_file_key: String,
    content_sha256: String,
}

#[allow(clippy::too_many_arguments)]
fn build_candidate_from_file(
    display_file_path: &Path,
    display_base_dir: &Path,
    fallback_name: &str,
    origin: SkillOrigin,
    scope: SkillScope,
    format: SkillFormat,
    plugin_root: Option<&Path>,
    is_project_local: bool,
    canon_repo_root: Option<&Path>,
    claude_overrides: Option<&HashMap<String, String>>,
) -> Option<DiscoveredCandidate> {
    let (canon_file, _raw_bytes, text) = if is_project_local {
        read_jailed_project_skill_file(display_file_path, canon_repo_root?)?
    } else {
        read_user_skill_file(display_file_path)?
    };

    let (fm, body) = parse_skill_frontmatter(&text);
    let fm_name = fm
        .name
        .as_deref()
        .map(sanitize_skill_name)
        .filter(|s| is_valid_skill_name(s));
    let name = fm_name.unwrap_or_else(|| sanitize_skill_name(fallback_name));
    if !is_valid_skill_name(&name) {
        return None;
    }

    // Apply Claude `skillOverrides` when present.
    let mut disable_model_invocation = fm.disable_model_invocation.unwrap_or(false);
    let mut is_sub_skill_override = false;
    if let Some(overrides) = claude_overrides {
        let override_val = overrides
            .get(&name)
            .or_else(|| overrides.get(&fallback_name.to_ascii_lowercase()));
        if let Some(mode) = override_val {
            match mode.as_str() {
                "disabled" | "off" | "hidden" => return None,
                "user-invocable-only" | "manual-only" => {
                    disable_model_invocation = true;
                    is_sub_skill_override = true;
                }
                _ => {}
            }
        }
    }

    let description = fm
        .description
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| extract_fallback_description(body));
    let argument_hint = fm.argument_hint.unwrap_or_default();
    let user_invocable = fm.user_invocable.unwrap_or(true);
    let has_hooks = !fm.hooks.is_empty();

    let scope_id = scope.scope_attr();
    let format_suffix = match format {
        SkillFormat::SkillDir => "",
        SkillFormat::CommandFile => ":cmd",
    };
    let id = format!("{scope_id}:{}:{name}{format_suffix}", origin.as_str());
    let file_path = to_posix_string(&strip_verbatim_prefix(display_file_path.to_path_buf()));
    let base_dir = to_posix_string(&strip_verbatim_prefix(display_base_dir.to_path_buf()));
    let plugin_root_str = plugin_root.map(|p| to_posix_string(&strip_verbatim_prefix(p.to_path_buf())));
    let canon_file_key = canonical_key(&canon_file);
    let norm_text = text
        .strip_prefix('\u{feff}')
        .unwrap_or(&text)
        .replace("\r\n", "\n");
    let content_sha256 = sha256_hex(norm_text.as_bytes());

    Some(DiscoveredCandidate {
        desc: SkillDescriptor {
            id,
            name: name.clone(),
            qualified_names: Vec::new(),
            invoke_name: name,
            description,
            argument_hint,
            origin,
            scope,
            format,
            file_path,
            base_dir,
            plugin_root: plugin_root_str,
            disable_model_invocation,
            user_invocable,
            is_sub_skill_override,
            has_hooks,
            hooks: fm.hooks,
            is_project_local,
            allowed_tools: fm.allowed_tools,
            also_in: Vec::new(),
        },
        canon_file_key,
        content_sha256,
    })
}

/// Scan a 1-level `skills/<skill_dir>/SKILL.md` root.
#[allow(clippy::too_many_arguments)]
fn scan_skill_dir_root(
    root: &Path,
    origin: SkillOrigin,
    scope: SkillScope,
    plugin_root: Option<&Path>,
    is_project_local: bool,
    canon_repo_root: Option<&Path>,
    claude_overrides: Option<&HashMap<String, String>>,
    skip_claude_synced: bool,
    include_only: Option<&HashSet<String>>,
    exclude: Option<&HashSet<String>>,
    out: &mut Vec<DiscoveredCandidate>,
) {
    if !root.is_dir() {
        return;
    }
    if is_project_local {
        let Some(repo_root) = canon_repo_root else {
            return;
        };
        let Ok(canon_scan_root) = std::fs::canonicalize(root).map(strip_verbatim_prefix) else {
            return;
        };
        if !is_path_within(&canon_scan_root, repo_root) {
            return;
        }
    }

    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut child_entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if skip_claude_synced && name.eq_ignore_ascii_case("synced") {
            continue;
        }
        if let Some(inc) = include_only {
            if !inc.contains(&name) && !inc.contains(&name.to_ascii_lowercase()) {
                continue;
            }
        }
        if let Some(exc) = exclude {
            if exc.contains(&name) || exc.contains(&name.to_ascii_lowercase()) {
                continue;
            }
        }
        child_entries.push((name, entry.path()));
    }
    child_entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (dir_name, child_dir) in child_entries {
        // For user-global dirs, `is_dir()` follows Windows NTFS junctions cleanly!
        if !child_dir.is_dir() {
            continue;
        }
        if let Ok(canon_child) = std::fs::canonicalize(&child_dir).map(strip_verbatim_prefix) {
            if is_project_local {
                if let Some(repo_root) = canon_repo_root {
                    if !is_path_within(&canon_child, repo_root) {
                        continue;
                    }
                }
            }
            if !visited_dirs.insert(canon_child) {
                continue;
            }
        }
        let skill_md = child_dir.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        if let Some(cand) = build_candidate_from_file(
            &skill_md,
            &child_dir,
            &dir_name,
            origin,
            scope.clone(),
            SkillFormat::SkillDir,
            plugin_root,
            is_project_local,
            canon_repo_root,
            claude_overrides,
        ) {
            out.push(cand);
        }
    }
}

/// Recursively scan a `commands/` or `prompts/` directory (bounded depth) for `*.md` files.
/// Nested `frontend/review.md` becomes command name `frontend:review`.
#[allow(clippy::too_many_arguments)]
fn scan_commands_dir_recursive(
    base_root: &Path,
    cur_dir: &Path,
    prefix_segments: &[String],
    depth: usize,
    origin: SkillOrigin,
    scope: &SkillScope,
    plugin_root: Option<&Path>,
    is_project_local: bool,
    canon_repo_root: Option<&Path>,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<DiscoveredCandidate>,
) {
    if depth > MAX_COMMAND_DEPTH || !cur_dir.is_dir() {
        return;
    }
    let Ok(canon_cur) = std::fs::canonicalize(cur_dir).map(strip_verbatim_prefix) else {
        return;
    };
    if is_project_local {
        let Some(repo_root) = canon_repo_root else {
            return;
        };
        if !is_path_within(&canon_cur, repo_root) {
            return;
        }
    }
    if !visited_dirs.insert(canon_cur) {
        return;
    }

    let Ok(entries) = std::fs::read_dir(cur_dir) else {
        return;
    };
    let mut items: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in items {
        if path.is_dir() {
            let mut next_prefix = prefix_segments.to_vec();
            next_prefix.push(name.to_ascii_lowercase());
            scan_commands_dir_recursive(
                base_root,
                &path,
                &next_prefix,
                depth + 1,
                origin,
                scope,
                plugin_root,
                is_project_local,
                canon_repo_root,
                visited_dirs,
                out,
            );
        } else if path.is_file() && name.to_ascii_lowercase().ends_with(".md") {
            let stem = name
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(&name)
                .to_ascii_lowercase();
            if stem.is_empty() || stem.eq_ignore_ascii_case("readme") {
                continue;
            }
            let cmd_name = if prefix_segments.is_empty() {
                stem
            } else {
                format!("{}:{stem}", prefix_segments.join(":"))
            };
            if let Some(cand) = build_candidate_from_file(
                &path,
                base_root,
                &cmd_name,
                origin,
                scope.clone(),
                SkillFormat::CommandFile,
                plugin_root,
                is_project_local,
                canon_repo_root,
                None,
            ) {
                out.push(cand);
            }
        }
    }
}

/// Scan a `skills.json` manifest (Antigravity / `.agents/skills.json`).
/// When `is_project_local` is true, ONLY repo-relative paths strictly contained inside
/// `canon_repo_root` are permitted (never `~/`, absolute paths, `..`, or `inherits`).
fn scan_agy_skills_json(
    manifest_path: &Path,
    base_dir: &Path,
    origin: SkillOrigin,
    scope: SkillScope,
    is_project_local: bool,
    canon_repo_root: Option<&Path>,
    out: &mut Vec<DiscoveredCandidate>,
) {
    let Ok(raw) = std::fs::read_to_string(manifest_path) else {
        return;
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return;
    };
    let Some(entries) = val.get("entries").and_then(Value::as_array) else {
        return;
    };
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw_path) = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let resolved = if is_project_local {
            // Strictly require safe repo-relative path without traversal, `~/`, or drive/root.
            if raw_path.starts_with(['/', '\\', '~']) {
                continue;
            }
            let p = Path::new(raw_path);
            if p.is_absolute()
                || p.components()
                    .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
            {
                continue;
            }
            base_dir.join(p)
        } else if let Some(rest) = raw_path
            .strip_prefix("~/")
            .or_else(|| raw_path.strip_prefix("~\\"))
        {
            let Some(home) = dirs::home_dir() else {
                continue;
            };
            home.join(rest)
        } else {
            let p = PathBuf::from(raw_path);
            if p.is_absolute() {
                p
            } else {
                base_dir.join(p)
            }
        };

        let include_only: Option<HashSet<String>> = obj
            .get("include_only")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .filter(|s: &HashSet<String>| !s.is_empty());
        let exclude: Option<HashSet<String>> = obj
            .get("exclude")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .filter(|s: &HashSet<String>| !s.is_empty());

        scan_skill_dir_root(
            &resolved,
            origin,
            scope.clone(),
            None,
            is_project_local,
            canon_repo_root,
            None,
            false,
            include_only.as_ref(),
            exclude.as_ref(),
            out,
        );
    }
}

fn read_plugin_manifest_name_and_disabled(plugin_dir: &Path) -> Option<(String, bool)> {
    let candidates = [
        plugin_dir.join("plugin.json"),
        plugin_dir.join(".antigravity-plugin").join("plugin.json"),
        plugin_dir.join(".gemini-plugin").join("plugin.json"),
        plugin_dir.join(".claude-plugin").join("plugin.json"),
    ];
    let manifest_path = candidates.into_iter().find(|p| p.is_file())?;
    let raw = std::fs::read_to_string(manifest_path).ok()?;
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let val: Value = serde_json::from_str(clean).ok()?;
    let obj = val.as_object()?;
    let fallback = plugin_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("plugin")
        .to_string();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(fallback);
    let disabled = obj
        .get("disabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some((name, disabled))
}

fn scan_claude_enabled_plugins(
    claude_dir: &Path,
    enabled_plugins: &HashMap<String, bool>,
    out: &mut Vec<DiscoveredCandidate>,
) -> usize {
    let installed_path = claude_dir.join("plugins").join("installed_plugins.json");
    let Ok(raw) = std::fs::read_to_string(&installed_path) else {
        return 0;
    };
    let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let Ok(val) = serde_json::from_str::<Value>(clean) else {
        return 0;
    };
    let Some(plugins_map) = val.get("plugins").and_then(Value::as_object) else {
        return 0;
    };

    let mut plugin_count = 0usize;
    let mut keys: Vec<&String> = plugins_map.keys().collect();
    keys.sort();

    for key in keys {
        if enabled_plugins.get(key.as_str()).copied() != Some(true) {
            continue;
        }
        let entries: Vec<&Value> = match plugins_map.get(key) {
            Some(Value::Array(arr)) => arr.iter().collect(),
            Some(v @ Value::Object(_)) => vec![v],
            _ => continue,
        };
        let mut counted = false;
        for entry in entries {
            let Some(install_str) = entry
                .as_object()
                .and_then(|o| o.get("installPath"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let install_path = PathBuf::from(install_str);
            if !install_path.is_dir() {
                continue;
            }
            if !counted {
                plugin_count += 1;
                counted = true;
            }
            let default_name = key.split('@').next().unwrap_or(key).trim().to_string();
            let plugin_name = read_plugin_manifest_name_and_disabled(&install_path)
                .map(|(n, _)| n)
                .unwrap_or(default_name);
            let scope = SkillScope::Plugin {
                plugin_name: plugin_name.clone(),
            };
            scan_skill_dir_root(
                &install_path.join("skills"),
                SkillOrigin::Claude,
                scope.clone(),
                Some(&install_path),
                false,
                None,
                None,
                false,
                None,
                None,
                out,
            );
            let mut visited = HashSet::new();
            scan_commands_dir_recursive(
                &install_path.join("commands"),
                &install_path.join("commands"),
                &[],
                0,
                SkillOrigin::Claude,
                &scope,
                Some(&install_path),
                false,
                None,
                &mut visited,
                out,
            );
        }
    }
    plugin_count
}

fn scan_agy_enabled_plugins(
    gemini_config_dir: &Path,
    out: &mut Vec<DiscoveredCandidate>,
) -> usize {
    let plugins_dir = gemini_config_dir.join("plugins");
    if !plugins_dir.is_dir() {
        return 0;
    }
    let config_flags = read_agy_config_plugin_flags(gemini_config_dir);
    let Ok(entries) = std::fs::read_dir(&plugins_dir) else {
        return 0;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            let p = e.path();
            p.is_dir().then_some((name, p))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut plugin_count = 0usize;
    for (dir_name, plugin_dir) in dirs {
        let Some((plugin_name, manifest_disabled)) =
            read_plugin_manifest_name_and_disabled(&plugin_dir)
        else {
            continue;
        };
        let enabled = match config_flags.get(&dir_name).copied().flatten() {
            Some(explicit) => explicit,
            None => !manifest_disabled,
        };
        if !enabled {
            continue;
        }
        plugin_count += 1;
        let scope = SkillScope::Plugin { plugin_name };
        scan_skill_dir_root(
            &plugin_dir.join("skills"),
            SkillOrigin::Agy,
            scope,
            Some(&plugin_dir),
            false,
            None,
            None,
            false,
            None,
            None,
            out,
        );
    }
    plugin_count
}

/// Compare dotted numeric version strings (`"1.10.0" > "1.9.0"`, `"1.0.0" > "1.0.0-rc1"`).
fn cmp_version_str(a: &str, b: &str) -> std::cmp::Ordering {
    let (a_core, a_pre) = a.split_once('-').unwrap_or((a, ""));
    let (b_core, b_pre) = b.split_once('-').unwrap_or((b, ""));
    let mut a_parts = a_core.split('.');
    let mut b_parts = b_core.split('.');
    loop {
        match (a_parts.next(), b_parts.next()) {
            (Some(ap), Some(bp)) => {
                let ord = match (ap.parse::<u64>(), bp.parse::<u64>()) {
                    (Ok(an), Ok(bn)) => an.cmp(&bn),
                    _ => ap.cmp(bp),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (None, None) => break,
        }
    }
    match (a_pre.is_empty(), b_pre.is_empty()) {
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        _ => a_pre.cmp(b_pre).then_with(|| a.cmp(b)),
    }
}

fn scan_codex_enabled_plugins(codex_dir: &Path, out: &mut Vec<DiscoveredCandidate>) -> usize {
    let enabled = read_codex_enabled_plugins(codex_dir);
    if enabled.is_empty() {
        return 0;
    }
    let cache_root = codex_dir.join("plugins").join("cache");
    if !cache_root.is_dir() {
        return 0;
    }

    let mut plugin_count = 0usize;
    for (plugin_name, marketplace) in enabled {
        let plugin_cache_dir = cache_root.join(&marketplace).join(&plugin_name);
        if !plugin_cache_dir.is_dir() {
            continue;
        }
        // Resolve latest cached version subdir (or direct `<plugin>/skills` fallback).
        let target_root = if plugin_cache_dir.join("skills").is_dir() {
            Some(plugin_cache_dir.clone())
        } else if let Ok(entries) = std::fs::read_dir(&plugin_cache_dir) {
            let mut versions: Vec<(String, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_str()?.to_string();
                    if n.starts_with('.') {
                        return None;
                    }
                    let p = e.path();
                    (p.is_dir() && p.join("skills").is_dir()).then_some((n, p))
                })
                .collect();
            versions.sort_by(|a, b| cmp_version_str(&b.0, &a.0));
            versions.into_iter().next().map(|(_, p)| p)
        } else {
            None
        };

        let Some(ver_dir) = target_root else {
            continue;
        };
        plugin_count += 1;
        let scope = SkillScope::Plugin {
            plugin_name: plugin_name.clone(),
        };
        scan_skill_dir_root(
            &ver_dir.join("skills"),
            SkillOrigin::Codex,
            scope,
            Some(&ver_dir),
            false,
            None,
            None,
            false,
            None,
            None,
            out,
        );
    }
    plugin_count
}

fn scan_global_candidates(roots: &SkillRoots) -> (Vec<DiscoveredCandidate>, usize) {
    let mut out = Vec::new();
    let mut plugin_count = 0usize;

    // 1. Claude global skills, commands, and enabled plugins.
    let claude_dirs: Vec<&PathBuf> = [&roots.isolated_claude_dir, &roots.claude_dir]
        .into_iter()
        .flatten()
        .collect();
    let mut seen_claude_dirs: HashSet<String> = HashSet::new();
    for cdir in claude_dirs {
        if !cdir.is_dir() || !seen_claude_dirs.insert(canonical_key(cdir)) {
            continue;
        }
        let meta = read_claude_settings_skill_meta(cdir);
        scan_skill_dir_root(
            &cdir.join("skills"),
            SkillOrigin::Claude,
            SkillScope::Global,
            None,
            false,
            None,
            Some(&meta.skill_overrides),
            true,
            None,
            None,
            &mut out,
        );
        let mut visited = HashSet::new();
        scan_commands_dir_recursive(
            &cdir.join("commands"),
            &cdir.join("commands"),
            &[],
            0,
            SkillOrigin::Claude,
            &SkillScope::Global,
            None,
            false,
            None,
            &mut visited,
            &mut out,
        );
        plugin_count += scan_claude_enabled_plugins(cdir, &meta.enabled_plugins, &mut out);
    }

    // 2. Antigravity global skills, enabled plugins, and `skills.json`.
    if let Some(gdir) = &roots.gemini_config_dir {
        if gdir.is_dir() {
            scan_skill_dir_root(
                &gdir.join("skills"),
                SkillOrigin::Agy,
                SkillScope::Global,
                None,
                false,
                None,
                None,
                false,
                None,
                None,
                &mut out,
            );
            plugin_count += scan_agy_enabled_plugins(gdir, &mut out);
            let skills_json = gdir.join("skills.json");
            if skills_json.is_file() {
                scan_agy_skills_json(
                    &skills_json,
                    gdir,
                    SkillOrigin::Agy,
                    SkillScope::Global,
                    false,
                    None,
                    &mut out,
                );
            }
        }
    }

    // 3. Shared cross-agent global skills (`~/.agents/skills`).
    if let Some(sdir) = &roots.shared_agents_skills_dir {
        scan_skill_dir_root(
            sdir,
            SkillOrigin::Shared,
            SkillScope::Global,
            None,
            false,
            None,
            None,
            false,
            None,
            None,
            &mut out,
        );
    }

    // 4. Codex global skills, prompts, enabled plugins, and `.system` builtins.
    if let Some(xdir) = &roots.codex_dir {
        if xdir.is_dir() {
            scan_skill_dir_root(
                &xdir.join("skills"),
                SkillOrigin::Codex,
                SkillScope::Global,
                None,
                false,
                None,
                None,
                false,
                None,
                None,
                &mut out,
            );
            let mut visited = HashSet::new();
            scan_commands_dir_recursive(
                &xdir.join("prompts"),
                &xdir.join("prompts"),
                &[],
                0,
                SkillOrigin::Codex,
                &SkillScope::Global,
                None,
                false,
                None,
                &mut visited,
                &mut out,
            );
            plugin_count += scan_codex_enabled_plugins(xdir, &mut out);
            // Codex `.system` internal skills tagged as `Builtin`.
            scan_skill_dir_root(
                &xdir.join("skills").join(".system"),
                SkillOrigin::Codex,
                SkillScope::Builtin,
                None,
                false,
                None,
                None,
                false,
                None,
                None,
                &mut out,
            );
        }
    }

    // 5. Antigravity builtin skills tagged as `Builtin`.
    if let Some(bdir) = &roots.agy_builtin_skills_dir {
        scan_skill_dir_root(
            bdir,
            SkillOrigin::Agy,
            SkillScope::Builtin,
            None,
            false,
            None,
            None,
            false,
            None,
            None,
            &mut out,
        );
    }

    (out, plugin_count)
}

fn scan_project_candidates(repo_root: &Path) -> Vec<DiscoveredCandidate> {
    if !repo_root.is_dir() {
        return Vec::new();
    }
    let Ok(canon_repo_root) = std::fs::canonicalize(repo_root).map(strip_verbatim_prefix) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    // 1. `<repo>/.claude/skills` and `<repo>/.claude/commands`
    scan_skill_dir_root(
        &canon_repo_root.join(".claude").join("skills"),
        SkillOrigin::Claude,
        SkillScope::Project,
        None,
        true,
        Some(&canon_repo_root),
        None,
        false,
        None,
        None,
        &mut out,
    );
    let mut visited = HashSet::new();
    scan_commands_dir_recursive(
        &canon_repo_root.join(".claude").join("commands"),
        &canon_repo_root.join(".claude").join("commands"),
        &[],
        0,
        SkillOrigin::Claude,
        &SkillScope::Project,
        None,
        true,
        Some(&canon_repo_root),
        &mut visited,
        &mut out,
    );

    // 2. `<repo>/.agents/skills`, `<repo>/.agent/skills`, `<repo>/.gemini/skills`, `<repo>/.codex/skills`
    for (rel_parts, origin) in [
        ([".agents", "skills"], SkillOrigin::Shared),
        ([".agent", "skills"], SkillOrigin::Agy),
        ([".gemini", "skills"], SkillOrigin::Agy),
        ([".codex", "skills"], SkillOrigin::Codex),
    ] {
        scan_skill_dir_root(
            &canon_repo_root.join(rel_parts[0]).join(rel_parts[1]),
            origin,
            SkillScope::Project,
            None,
            true,
            Some(&canon_repo_root),
            None,
            false,
            None,
            None,
            &mut out,
        );
    }

    // 3. Optional repo-local `<repo>/.agents/skills.json` (strictly repo-contained relative entries).
    let repo_agents_dir = canon_repo_root.join(".agents");
    let repo_skills_json = repo_agents_dir.join("skills.json");
    if repo_skills_json.is_file() {
        if let Ok(canon_manifest) =
            std::fs::canonicalize(&repo_skills_json).map(strip_verbatim_prefix)
        {
            if is_path_within(&canon_manifest, &canon_repo_root) {
                scan_agy_skills_json(
                    &repo_skills_json,
                    &repo_agents_dir,
                    SkillOrigin::Shared,
                    SkillScope::Project,
                    true,
                    Some(&canon_repo_root),
                    &mut out,
                );
            }
        }
    }

    out
}

// ---------------------------------------------------------------------------
// Deduplication, Qualified Aliases, Collision Handling & Sorting
// ---------------------------------------------------------------------------

fn finalize_catalog(
    raw_candidates: Vec<DiscoveredCandidate>,
    repo_path: String,
    plugin_count: usize,
    include_builtin: bool,
) -> SkillCatalogSnapshot {
    // Filter Builtin when caller did not request them.
    let filtered: Vec<DiscoveredCandidate> = raw_candidates
        .into_iter()
        .filter(|c| include_builtin || !c.desc.scope.is_builtin())
        .collect();

    // Pass 1: Deduplicate identical canonical file paths (prefer highest scope, then origin rank).
    let mut by_canon: HashMap<String, DiscoveredCandidate> = HashMap::new();
    for cand in filtered {
        match by_canon.get_mut(&cand.canon_file_key) {
            Some(existing) => {
                let new_key = (
                    cand.desc.scope.priority_rank(),
                    cand.desc.origin.dedup_rank(),
                    cand.desc.is_sub_skill_override,
                );
                let old_key = (
                    existing.desc.scope.priority_rank(),
                    existing.desc.origin.dedup_rank(),
                    existing.desc.is_sub_skill_override,
                );
                if new_key < old_key {
                    let prev_origin = existing.desc.origin;
                    let mut merged_also = existing.desc.also_in.clone();
                    if prev_origin != cand.desc.origin && !merged_also.contains(&prev_origin) {
                        merged_also.push(prev_origin);
                    }
                    let mut replacement = cand;
                    for o in merged_also {
                        if o != replacement.desc.origin && !replacement.desc.also_in.contains(&o) {
                            replacement.desc.also_in.push(o);
                        }
                    }
                    *existing = replacement;
                } else if cand.desc.origin != existing.desc.origin
                    && !existing.desc.also_in.contains(&cand.desc.origin)
                {
                    existing.desc.also_in.push(cand.desc.origin);
                }
            }
            None => {
                by_canon.insert(cand.canon_file_key.clone(), cand);
            }
        }
    }

    // Pass 2: Deduplicate identical-SHA256 copies across Global origins with the same bare name
    // (e.g. identical `officecli/SKILL.md` in both `~/.claude/skills` and `~/.gemini/config/skills`
    // merges cleanly into `SkillOrigin::Shared` while keeping origin-qualified aliases).
    let mut by_global_hash: HashMap<(String, String), DiscoveredCandidate> = HashMap::new();
    let mut survivors: Vec<DiscoveredCandidate> = Vec::new();
    let mut pass1_items: Vec<DiscoveredCandidate> = by_canon.into_values().collect();
    pass1_items.sort_by(|a, b| {
        (
            a.desc.scope.priority_rank(),
            a.desc.origin.dedup_rank(),
            &a.desc.id,
        )
            .cmp(&(
                b.desc.scope.priority_rank(),
                b.desc.origin.dedup_rank(),
                &b.desc.id,
            ))
    });

    for cand in pass1_items {
        if cand.desc.scope == SkillScope::Global {
            let key = (cand.desc.name.clone(), cand.content_sha256.clone());
            match by_global_hash.get_mut(&key) {
                Some(existing) => {
                    let prev_origin = existing.desc.origin;
                    let cand_origin = cand.desc.origin;
                    let spans_multiple_origins = prev_origin == SkillOrigin::Shared
                        || cand_origin == SkillOrigin::Shared
                        || prev_origin != cand_origin
                        || existing.desc.also_in.iter().any(|&o| o != prev_origin)
                        || cand.desc.also_in.iter().any(|&o| o != prev_origin);

                    if spans_multiple_origins {
                        if prev_origin != SkillOrigin::Shared
                            && !existing.desc.also_in.contains(&prev_origin)
                        {
                            existing.desc.also_in.push(prev_origin);
                        }
                        if cand_origin != SkillOrigin::Shared
                            && !existing.desc.also_in.contains(&cand_origin)
                        {
                            existing.desc.also_in.push(cand_origin);
                        }
                        for o in cand.desc.also_in {
                            if o != SkillOrigin::Shared && !existing.desc.also_in.contains(&o) {
                                existing.desc.also_in.push(o);
                            }
                        }
                        existing.desc.origin = SkillOrigin::Shared;
                        let format_suffix = match existing.desc.format {
                            SkillFormat::SkillDir => "",
                            SkillFormat::CommandFile => ":cmd",
                        };
                        existing.desc.id =
                            format!("global:shared:{}{format_suffix}", existing.desc.name);
                    } else {
                        for o in cand.desc.also_in {
                            if o != existing.desc.origin && !existing.desc.also_in.contains(&o) {
                                existing.desc.also_in.push(o);
                            }
                        }
                    }
                    // Preserve non-hidden status if any copy is ambiently enabled.
                    existing.desc.disable_model_invocation =
                        existing.desc.disable_model_invocation && cand.desc.disable_model_invocation;
                    existing.desc.is_sub_skill_override =
                        existing.desc.is_sub_skill_override && cand.desc.is_sub_skill_override;
                }
                None => {
                    by_global_hash.insert(key, cand);
                }
            }
        } else {
            survivors.push(cand);
        }
    }
    survivors.extend(by_global_hash.into_values());

    // Sort cleanly for deterministic ranking and display:
    // 1. Project skills
    // 2. Global primary skills (`!is_sub_skill_override`)
    // 3. Plugin skills
    // 4. Global sub-skills (`is_sub_skill_override`)
    // 5. Builtin skills
    let mut skills: Vec<SkillDescriptor> = survivors.into_iter().map(|c| c.desc).collect();
    skills.sort_by(|a, b| {
        let bucket = |s: &SkillDescriptor| -> u8 {
            match &s.scope {
                SkillScope::Project => 0,
                SkillScope::Global if !s.is_sub_skill_override => 1,
                SkillScope::Plugin { .. } => 2,
                SkillScope::Global => 3,
                SkillScope::Builtin => 4,
            }
        };
        (
            bucket(a),
            a.name.as_str(),
            a.origin.dedup_rank(),
            a.scope.plugin_name().unwrap_or(""),
            a.id.as_str(),
        )
            .cmp(&(
                bucket(b),
                b.name.as_str(),
                b.origin.dedup_rank(),
                b.scope.plugin_name().unwrap_or(""),
                b.id.as_str(),
            ))
    });

    // Pass 3: Populate qualified aliases and resolve colliding bare names using unique aliases.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for s in &skills {
        *name_counts.entry(s.name.clone()).or_insert(0) += 1;
    }
    let has_collisions = name_counts.values().any(|&c| c > 1);
    let mut alias_counts: HashMap<String, usize> = HashMap::new();

    for s in &mut skills {
        s.also_in.sort();
        s.also_in.dedup();

        let mut aliases: Vec<String> = Vec::new();
        let mut push_alias = |alias: String| {
            if !alias.is_empty() && alias != s.name && !aliases.contains(&alias) {
                aliases.push(alias);
            }
        };

        match &s.scope {
            SkillScope::Project => {
                push_alias(format!("project:{}", s.name));
                push_alias(format!("{}:{}", s.origin.as_str(), s.name));
            }
            SkillScope::Global => {
                push_alias(format!("{}:{}", s.origin.as_str(), s.name));
                push_alias(format!("global:{}", s.name));
            }
            SkillScope::Plugin { plugin_name } => {
                push_alias(format!("{}:{}", plugin_name.to_ascii_lowercase(), s.name));
                push_alias(format!("{}:{}", s.origin.as_str(), s.name));
            }
            SkillScope::Builtin => {
                push_alias(format!("builtin:{}", s.name));
                push_alias(format!("{}:{}", s.origin.as_str(), s.name));
            }
        }
        for o in &s.also_in {
            push_alias(format!("{}:{}", o.as_str(), s.name));
        }
        for a in &aliases {
            *alias_counts.entry(a.to_ascii_lowercase()).or_insert(0) += 1;
        }
        s.qualified_names = aliases;
    }

    let mut claimed_bare: HashSet<String> = HashSet::new();
    let mut claimed_invoke: HashSet<String> = HashSet::new();
    for s in &mut skills {
        let count = name_counts.get(&s.name).copied().unwrap_or(1);
        if count <= 1 || claimed_bare.insert(s.name.clone()) {
            s.invoke_name = s.name.clone();
            claimed_invoke.insert(s.name.to_ascii_lowercase());
        } else {
            let unique_alias = s
                .qualified_names
                .iter()
                .find(|a| {
                    let al = a.to_ascii_lowercase();
                    alias_counts.get(&al).copied().unwrap_or(0) <= 1
                        && !claimed_invoke.contains(&al)
                })
                .cloned();
            let chosen = unique_alias
                .or_else(|| {
                    s.qualified_names
                        .iter()
                        .find(|a| !claimed_invoke.contains(&a.to_ascii_lowercase()))
                        .cloned()
                })
                .or_else(|| s.qualified_names.first().cloned())
                .unwrap_or_else(|| s.name.clone());
            claimed_invoke.insert(chosen.to_ascii_lowercase());
            s.invoke_name = chosen;
        }
    }

    SkillCatalogSnapshot {
        repo_path,
        scanned_at: utc_now_iso(),
        skills,
        plugin_count,
        has_collisions,
    }
}

// ---------------------------------------------------------------------------
// Fast Mtime-Fingerprinted Cache (`SkillRegistry`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PathMtimeStamp {
    path: PathBuf,
    exists: bool,
    modified: Option<SystemTime>,
    len: u64,
}

fn stat_stamp(path: PathBuf) -> PathMtimeStamp {
    match std::fs::metadata(&path) {
        Ok(m) => PathMtimeStamp {
            path,
            exists: true,
            modified: m.modified().ok(),
            len: m.len(),
        },
        Err(_) => PathMtimeStamp {
            path,
            exists: false,
            modified: None,
            len: 0,
        },
    }
}

fn push_skill_dir_stamps(out: &mut Vec<PathMtimeStamp>, skills_dir: PathBuf) {
    let dir_stamp = stat_stamp(skills_dir.clone());
    let exists = dir_stamp.exists;
    out.push(dir_stamp);
    if !exists {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&skills_dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    children.sort();
    for child in children {
        let skill_md = child.join("SKILL.md");
        if skill_md.is_file() {
            out.push(stat_stamp(skill_md));
        } else {
            let lower_md = child.join("skill.md");
            if lower_md.is_file() {
                out.push(stat_stamp(lower_md));
            }
        }
    }
}

fn global_fingerprint(roots: &SkillRoots) -> Vec<PathMtimeStamp> {
    let mut out = Vec::new();
    for dir in [&roots.isolated_claude_dir, &roots.claude_dir]
        .into_iter()
        .flatten()
    {
        push_skill_dir_stamps(&mut out, dir.join("skills"));
        out.push(stat_stamp(dir.join("commands")));
        out.push(stat_stamp(dir.join("settings.json")));
        out.push(stat_stamp(dir.join("plugins").join("installed_plugins.json")));
    }
    if let Some(gdir) = &roots.gemini_config_dir {
        push_skill_dir_stamps(&mut out, gdir.join("skills"));
        out.push(stat_stamp(gdir.join("plugins")));
        out.push(stat_stamp(gdir.join("config.json")));
        out.push(stat_stamp(gdir.join("skills.json")));
    }
    if let Some(sdir) = &roots.shared_agents_skills_dir {
        push_skill_dir_stamps(&mut out, sdir.clone());
    }
    if let Some(xdir) = &roots.codex_dir {
        push_skill_dir_stamps(&mut out, xdir.join("skills"));
        out.push(stat_stamp(xdir.join("prompts")));
        out.push(stat_stamp(xdir.join("config.toml")));
        out.push(stat_stamp(xdir.join("plugins").join("cache")));
    }
    if let Some(bdir) = &roots.agy_builtin_skills_dir {
        push_skill_dir_stamps(&mut out, bdir.clone());
    }
    out
}

fn repo_fingerprint(repo_root: &Path) -> Vec<PathMtimeStamp> {
    let mut out = Vec::new();
    push_skill_dir_stamps(&mut out, repo_root.join(".claude").join("skills"));
    out.push(stat_stamp(repo_root.join(".claude").join("commands")));
    push_skill_dir_stamps(&mut out, repo_root.join(".agents").join("skills"));
    out.push(stat_stamp(repo_root.join(".agents").join("skills.json")));
    push_skill_dir_stamps(&mut out, repo_root.join(".agent").join("skills"));
    push_skill_dir_stamps(&mut out, repo_root.join(".gemini").join("skills"));
    push_skill_dir_stamps(&mut out, repo_root.join(".codex").join("skills"));
    out
}

#[derive(Debug)]
struct CachedGlobalSkills {
    scanned_at: Instant,
    fingerprint: Vec<PathMtimeStamp>,
    candidates: Vec<DiscoveredCandidate>,
    plugin_count: usize,
}

#[derive(Debug)]
struct CachedRepoSkills {
    scanned_at: Instant,
    fingerprint: Vec<PathMtimeStamp>,
    candidates: Vec<DiscoveredCandidate>,
}

#[derive(Debug)]
struct RegistryCache {
    global: Option<CachedGlobalSkills>,
    repos: HashMap<String, CachedRepoSkills>,
}

/// Thread-safe, mtime-fingerprinted skill discovery registry.
#[derive(Debug)]
pub struct SkillRegistry {
    roots_override: Option<SkillRoots>,
    cache: Mutex<RegistryCache>,
}

impl Default for SkillRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SkillRegistry {
    pub fn new() -> Self {
        Self {
            roots_override: None,
            cache: Mutex::new(RegistryCache {
                global: None,
                repos: HashMap::new(),
            }),
        }
    }

    /// Construct a registry pinned to custom roots (for deterministic offline tests).
    pub fn with_roots(roots: SkillRoots) -> Self {
        Self {
            roots_override: Some(roots),
            cache: Mutex::new(RegistryCache {
                global: None,
                repos: HashMap::new(),
            }),
        }
    }

    fn effective_roots(&self, cfg: &ParleyConfig) -> SkillRoots {
        self.roots_override
            .clone()
            .unwrap_or_else(|| SkillRoots::discover(cfg))
    }

    /// Discover (or serve from mtime-validated cache) all global, plugin, and optional
    /// project-local skills.
    pub fn list_skills(
        &self,
        cfg: &ParleyConfig,
        repo_path: Option<&Path>,
        force_refresh: bool,
        include_builtin: bool,
    ) -> SkillCatalogSnapshot {
        let roots = self.effective_roots(cfg);
        let (global_cands, plugin_count) = self.load_global_cached(&roots, force_refresh);

        let clean_repo = repo_path
            .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
            .map(normalize_path);
        let (repo_display, project_cands) = match clean_repo {
            Some(ref rp) => (
                to_posix_string(rp),
                self.load_repo_cached(rp, force_refresh),
            ),
            None => (String::new(), Vec::new()),
        };

        let mut all = Vec::with_capacity(global_cands.len() + project_cands.len());
        all.extend(project_cands);
        all.extend(global_cands);
        finalize_catalog(all, repo_display, plugin_count, include_builtin)
    }

    /// Resolve a slash command name (bare or qualified) against current global + project skills.
    pub fn resolve_skill(
        &self,
        cfg: &ParleyConfig,
        raw_name: &str,
        repo_path: Option<&Path>,
        preferred_vendor: Option<Vendor>,
        force_refresh: bool,
    ) -> Option<SkillDescriptor> {
        let query = raw_name.trim().trim_start_matches('/');
        let want_builtin = query.to_ascii_lowercase().starts_with("builtin:");
        let snap = self.list_skills(cfg, repo_path, force_refresh, want_builtin);
        resolve_skill_in_catalog(&snap.skills, raw_name, preferred_vendor)
    }

    /// Build the bounded `<parley-project-skills>` ambient catalog for a workspace, returning
    /// `None` when the repository has zero auto-discoverable project-local skills.
    pub fn build_project_skills_catalog_for_repo(&self, repo_path: &Path) -> Option<String> {
        if repo_path.as_os_str().is_empty() || !repo_path.is_dir() {
            return None;
        }
        let norm_repo = normalize_path(repo_path);
        let project_cands = self.load_repo_cached(&norm_repo, false);
        if project_cands.is_empty() {
            return None;
        }
        let snap = finalize_catalog(project_cands, to_posix_string(&norm_repo), 0, false);
        build_project_skills_catalog(&snap.skills, &norm_repo)
    }

    /// Clear all cached skill snapshots.
    pub fn invalidate(&self) {
        let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        guard.global = None;
        guard.repos.clear();
    }

    fn load_global_cached(
        &self,
        roots: &SkillRoots,
        force_refresh: bool,
    ) -> (Vec<DiscoveredCandidate>, usize) {
        let fp = global_fingerprint(roots);
        if !force_refresh {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(ref cached) = guard.global {
                if cached.fingerprint == fp && cached.scanned_at.elapsed() < CACHE_TTL {
                    return (cached.candidates.clone(), cached.plugin_count);
                }
            }
        }
        let (candidates, plugin_count) = scan_global_candidates(roots);
        let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        guard.global = Some(CachedGlobalSkills {
            scanned_at: Instant::now(),
            fingerprint: fp,
            candidates: candidates.clone(),
            plugin_count,
        });
        (candidates, plugin_count)
    }

    fn load_repo_cached(
        &self,
        repo_root: &Path,
        force_refresh: bool,
    ) -> Vec<DiscoveredCandidate> {
        let key = canonical_key(repo_root);
        let fp = repo_fingerprint(repo_root);
        if !force_refresh {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(cached) = guard.repos.get(&key) {
                if cached.fingerprint == fp && cached.scanned_at.elapsed() < CACHE_TTL {
                    return cached.candidates.clone();
                }
            }
        }
        let candidates = scan_project_candidates(repo_root);
        let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if guard.repos.len() >= MAX_CACHED_REPOS && !guard.repos.contains_key(&key) {
            if let Some(oldest_key) = guard
                .repos
                .iter()
                .min_by_key(|(_, v)| v.scanned_at)
                .map(|(k, _)| k.clone())
            {
                guard.repos.remove(&oldest_key);
            }
        }
        guard.repos.insert(
            key,
            CachedRepoSkills {
                scanned_at: Instant::now(),
                fingerprint: fp,
                candidates: candidates.clone(),
            },
        );
        candidates
    }
}

// ---------------------------------------------------------------------------
// Resolution, Invocation Parsing, Prompt Expansion & Ambient Catalog
// ---------------------------------------------------------------------------

/// Resolve a bare or qualified slash command name against a discovered skill list.
///
/// Precedence:
/// 1. Exact qualified match when `raw_name` contains `:` (`project:<name>`, `<origin>:<name>`,
///    `<plugin>:<name>`, `global:<name>`, or nested `<ns>:<cmd>`).
/// 2. Bare name match ranked by `Project > Global > Plugin > Builtin`, then
///    `preferred_vendor > Shared > Claude > Agy > Codex`, then primary over sub-skill override.
pub fn resolve_skill_in_catalog(
    skills: &[SkillDescriptor],
    raw_name: &str,
    preferred_vendor: Option<Vendor>,
) -> Option<SkillDescriptor> {
    let query = raw_name.trim().trim_start_matches('/').to_ascii_lowercase();
    if query.is_empty() || query == "compact" || query == "clear" {
        return None;
    }

    let mut matches: Vec<&SkillDescriptor> = if query.contains(':') {
        skills
            .iter()
            .filter(|s| {
                s.user_invocable
                    && (s.name.eq_ignore_ascii_case(&query)
                        || s.qualified_names
                            .iter()
                            .any(|q| q.eq_ignore_ascii_case(&query)))
            })
            .collect()
    } else {
        skills
            .iter()
            .filter(|s| s.user_invocable && s.name.eq_ignore_ascii_case(&query))
            .collect()
    };

    if matches.is_empty() {
        return None;
    }

    matches.sort_by(|a, b| {
        let exact_name_a = !a.name.eq_ignore_ascii_case(&query);
        let exact_name_b = !b.name.eq_ignore_ascii_case(&query);
        (
            exact_name_a,
            a.scope.priority_rank(),
            a.origin.resolution_rank(preferred_vendor),
            a.is_sub_skill_override,
            a.id.as_str(),
        )
            .cmp(&(
                exact_name_b,
                b.scope.priority_rank(),
                b.origin.resolution_rank(preferred_vendor),
                b.is_sub_skill_override,
                b.id.as_str(),
            ))
    });

    matches.first().copied().cloned()
}

/// Parse an explicit `/skill [args]` invocation from the beginning of a user message
/// (optionally preceded by leading `@Claude` / `@Codex` / `@Antigravity` / `@all` mentions).
///
/// Returns `None` for built-in commands (`/compact`, `/clear`), file paths (`/usr/bin`),
/// or normal prose where `/` does not appear at command position.
pub fn parse_skill_invocation(text: &str) -> Option<SkillInvocation> {
    const LEADING_MENTIONS: [&str; 8] = [
        "antigravity",
        "claude-code",
        "claude",
        "codex",
        "gemini",
        "agy",
        "everyone",
        "all",
    ];
    const ZH_BROADCASTS: [&str; 3] = ["所有人", "全员", "大家"];

    let mut cur = text.trim_start();
    let mut had_leading_mentions = false;

    let is_sep = |c: char| {
        c.is_whitespace() || matches!(c, ',' | '，' | ':' | '：' | ';' | '；' | '、')
    };

    loop {
        let after_at = if let Some(rest) = cur.strip_prefix('@') {
            rest
        } else if let Some(rest) = cur.strip_prefix('＠') {
            rest
        } else {
            break;
        };

        if let Some(kw) = ZH_BROADCASTS.iter().find(|&&k| after_at.starts_with(k)) {
            let after_word = &after_at[kw.len()..];
            let after_sep = after_word.trim_start_matches(is_sep);
            if after_sep.len() == after_word.len() {
                // Must be separated from `/` by whitespace or delimiter (prevents `@所有人/web`).
                break;
            }
            had_leading_mentions = true;
            cur = after_sep;
            continue;
        }

        let end = after_at
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after_at.len());
        let word = after_at[..end].to_ascii_lowercase();
        if LEADING_MENTIONS.contains(&word.as_str()) {
            let after_word = &after_at[end..];
            let after_sep = after_word.trim_start_matches(is_sep);
            if after_sep.len() == after_word.len() {
                // Must be separated from `/` by whitespace or delimiter (prevents `@claude/web`).
                break;
            }
            had_leading_mentions = true;
            cur = after_sep;
        } else {
            break;
        }
    }

    let after_slash = cur.strip_prefix('/')?;
    let tok_end = after_slash
        .find(char::is_whitespace)
        .unwrap_or(after_slash.len());
    let token = &after_slash[..tok_end];
    if token.is_empty() || token.len() > 128 {
        return None;
    }
    let first = token.chars().next()?;
    if !first.is_ascii_alphanumeric() {
        return None;
    }
    if token.contains('/') || token.contains('\\') || token.contains("..") {
        return None;
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
    {
        return None;
    }
    // Reject obvious built-in room commands so they stay exclusively handled as Parley built-ins.
    if token.eq_ignore_ascii_case("compact") || token.eq_ignore_ascii_case("clear") {
        return None;
    }

    let rest = &after_slash[tok_end..];
    let arguments = if let Some(after_crlf) = rest.strip_prefix("\r\n") {
        after_crlf.trim_end().to_string()
    } else if let Some(after_lf) = rest.strip_prefix('\n') {
        after_lf.trim_end().to_string()
    } else {
        rest.trim_start_matches([' ', '\t']).trim_end().to_string()
    };

    Some(SkillInvocation {
        raw_name: token.to_string(),
        arguments,
        had_leading_mentions,
    })
}

/// Shell-like positional argument splitter honoring single and double quotes.
fn parse_positional_args(arguments: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = arguments.chars().peekable();

    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' {
                        cur.push(chars.next().unwrap());
                        continue;
                    }
                }
                cur.push(c);
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                has_token = true;
            }
            '"' => {
                in_double = true;
                has_token = true;
            }
            ch if ch.is_whitespace() => {
                if has_token {
                    out.push(std::mem::take(&mut cur));
                    has_token = false;
                }
            }
            other => {
                cur.push(other);
                has_token = true;
            }
        }
    }
    if has_token {
        out.push(cur);
    }
    out
}

/// Detect a Markdown fenced code block opener/closer at line start (` ``` ` or `~~~`, up to 3
/// leading spaces). Returns `Some((fence_byte, run_len, line_end_idx))`.
fn detect_markdown_fence_at_line_start(bytes: &[u8], line_start: usize) -> Option<(u8, usize, usize)> {
    let mut p = line_start;
    let mut spaces = 0usize;
    while p < bytes.len() && bytes[p] == b' ' && spaces < 3 {
        p += 1;
        spaces += 1;
    }
    if p >= bytes.len() {
        return None;
    }
    let ch = bytes[p];
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let mut run = 0usize;
    while p + run < bytes.len() && bytes[p + run] == ch {
        run += 1;
    }
    if run < 3 {
        return None;
    }
    let line_end = bytes[p + run..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|rel| p + run + rel)
        .unwrap_or(bytes.len());
    // CommonMark: backtick info strings cannot contain backticks.
    if ch == b'`' && bytes[p + run..line_end].contains(&b'`') {
        return None;
    }
    Some((ch, run, line_end))
}

fn is_closing_fence_line(bytes: &[u8], line_start: usize, fence_ch: u8, min_run: usize) -> Option<usize> {
    let mut p = line_start;
    let mut spaces = 0usize;
    while p < bytes.len() && bytes[p] == b' ' && spaces < 3 {
        p += 1;
        spaces += 1;
    }
    let mut run = 0usize;
    while p + run < bytes.len() && bytes[p + run] == fence_ch {
        run += 1;
    }
    if run < min_run {
        return None;
    }
    let line_end = bytes[p + run..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|rel| p + run + rel)
        .unwrap_or(bytes.len());
    let trailing = &bytes[p + run..line_end];
    if trailing.iter().all(|&b| b == b' ' || b == b'\t' || b == b'\r') {
        Some(line_end)
    } else {
        None
    }
}

/// Check if an inline backtick run of exact length `tick_len` starting at `open_end` has a
/// matching closing run of exact length `tick_len` before a blank-line paragraph break or EOF.
fn has_matching_inline_backticks(bytes: &[u8], open_end: usize, tick_len: usize) -> bool {
    let mut p = open_end;
    while p < bytes.len() {
        if bytes[p] == b'\n' {
            let next = p + 1;
            if next < bytes.len() && (bytes[next] == b'\n' || (bytes[next] == b'\r' && bytes.get(next + 1) == Some(&b'\n'))) {
                return false;
            }
            p += 1;
            continue;
        }
        if bytes[p] == b'`' {
            let mut run = 0usize;
            while p + run < bytes.len() && bytes[p + run] == b'`' {
                run += 1;
            }
            if run == tick_len {
                return true;
            }
            p += run;
            continue;
        }
        p += 1;
    }
    false
}

/// Single-pass substitution of `$ARGUMENTS`, `$ARGUMENTS[N]`, `$1..$9`, `${CLAUDE_SKILL_DIR}`,
/// `${SKILL_DIR}`, and `${CLAUDE_PLUGIN_ROOT}` without double-expanding substituted values.
///
/// Skips fenced code blocks (` ``` ` / `~~~`) and inline code spans (`` `...` ``) when matching
/// `$ARGUMENTS`, `$ARGUMENTS[N]`, and `$1..$9` so shell/awk/regex snippets (`awk '{print $1}'`,
/// `"$1"`) are never corrupted and never drop user arguments.
///
/// Returns `(substituted_text, all_arguments_consumed)` where `all_arguments_consumed` is `true`
/// only if `$ARGUMENTS` was substituted outside code spans OR positional placeholders covered all
/// supplied positional arguments (`pos_args.len() <= max_referenced_idx + 1`).
fn substitute_skill_variables(
    body: &str,
    arguments: &str,
    base_dir: &str,
    plugin_root: Option<&str>,
) -> (String, bool) {
    let pos_args = parse_positional_args(arguments);
    let effective_plugin_root = plugin_root.unwrap_or(base_dir);
    let mut out = String::with_capacity(body.len() + arguments.len() + 64);
    let mut had_full_arguments = false;
    let mut max_referenced_pos_idx: Option<usize> = None;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut fenced_code: Option<(u8, usize)> = None;
    let mut inline_code_ticks: usize = 0;

    while i < bytes.len() {
        // Track Markdown fenced code blocks (` ``` ` / `~~~`) at line start when not in inline code.
        if at_line_start && inline_code_ticks == 0 {
            if let Some((fch, frun)) = fenced_code {
                if let Some(line_end) = is_closing_fence_line(bytes, i, fch, frun) {
                    let consume_to = if line_end < bytes.len() && bytes[line_end] == b'\n' {
                        line_end + 1
                    } else {
                        line_end
                    };
                    out.push_str(&body[i..consume_to]);
                    i = consume_to;
                    fenced_code = None;
                    at_line_start = true;
                    continue;
                }
            } else if let Some((fch, frun, line_end)) = detect_markdown_fence_at_line_start(bytes, i)
            {
                let consume_to = if line_end < bytes.len() && bytes[line_end] == b'\n' {
                    line_end + 1
                } else {
                    line_end
                };
                out.push_str(&body[i..consume_to]);
                i = consume_to;
                fenced_code = Some((fch, frun));
                at_line_start = true;
                continue;
            }
        }

        // Track inline code spans (`` `...` ``) outside fenced code blocks.
        if fenced_code.is_none() && bytes[i] == b'`' {
            let mut run = 0usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            if inline_code_ticks == 0 {
                if has_matching_inline_backticks(bytes, i + run, run) {
                    inline_code_ticks = run;
                }
            } else if run == inline_code_ticks {
                inline_code_ticks = 0;
            }
            out.push_str(&body[i..i + run]);
            i += run;
            at_line_start = false;
            continue;
        }

        if bytes[i] != b'$' {
            let ch = body[i..].chars().next().expect("valid utf8 boundary");
            out.push(ch);
            i += ch.len_utf8();
            at_line_start = ch == '\n';
            continue;
        }

        at_line_start = false;
        let rest = &body[i..];

        // `${CLAUDE_SKILL_DIR}`, `${SKILL_DIR}`, `${CLAUDE_PLUGIN_ROOT}` expand even inside
        // code blocks because skill instructions legitimately invoke `${CLAUDE_SKILL_DIR}/scripts/...`.
        if rest.starts_with("${CLAUDE_SKILL_DIR}") {
            out.push_str(base_dir);
            i += "${CLAUDE_SKILL_DIR}".len();
            continue;
        }
        if rest.starts_with("${SKILL_DIR}") {
            out.push_str(base_dir);
            i += "${SKILL_DIR}".len();
            continue;
        }
        if rest.starts_with("${CLAUDE_PLUGIN_ROOT}") {
            out.push_str(effective_plugin_root);
            i += "${CLAUDE_PLUGIN_ROOT}".len();
            continue;
        }

        // Skip `$ARGUMENTS`, `$ARGUMENTS[N]`, and `$1..$9` inside fenced or inline code spans.
        let in_code_span = fenced_code.is_some() || inline_code_ticks > 0;
        if in_code_span {
            out.push('$');
            i += 1;
            continue;
        }

        let prev_byte = i.checked_sub(1).map(|p| bytes[p]);
        let prev_ident_ok = prev_byte.is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'));

        // `$ARGUMENTS[N]`
        if prev_ident_ok {
            if let Some(after_idx) = rest.strip_prefix("$ARGUMENTS[") {
                if let Some(close_br) = after_idx.find(']') {
                    let idx_str = &after_idx[..close_br];
                    if !idx_str.is_empty() && idx_str.bytes().all(|b| b.is_ascii_digit()) {
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            max_referenced_pos_idx = Some(
                                max_referenced_pos_idx.map_or(idx, |m| m.max(idx)),
                            );
                            if let Some(val) = pos_args.get(idx) {
                                out.push_str(val);
                            }
                            i += "$ARGUMENTS[".len() + close_br + 1;
                            continue;
                        }
                    }
                }
            }

            // `$ARGUMENTS` (must not be followed by identifier char)
            if rest.starts_with("$ARGUMENTS") {
                let next_byte = bytes.get(i + "$ARGUMENTS".len()).copied();
                let boundary_ok =
                    next_byte.is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'));
                if boundary_ok {
                    had_full_arguments = true;
                    out.push_str(arguments);
                    i += "$ARGUMENTS".len();
                    continue;
                }
            }
        }

        // `$1`..`$9` (must not be preceded by ident/`~` like `C$4`/`~$6.05`, nor followed by
        // ident/`_` or decimal/comma currency digits like `$1.50`, `$2.68B`, `$1,000`).
        let prev_pos_ok = prev_ident_ok && prev_byte != Some(b'~');
        if prev_pos_ok {
            if let Some(&d) = bytes.get(i + 1) {
                if (b'1'..=b'9').contains(&d) {
                    let next_byte = bytes.get(i + 2).copied();
                    let after_next = bytes.get(i + 3).copied();
                    let boundary_ok =
                        next_byte.is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_'));
                    let is_currency_num = matches!(next_byte, Some(b'.' | b','))
                        && after_next.is_some_and(|b| b.is_ascii_digit());
                    if boundary_ok && !is_currency_num {
                        let idx = (d - b'1') as usize;
                        max_referenced_pos_idx = Some(
                            max_referenced_pos_idx.map_or(idx, |m| m.max(idx)),
                        );
                        if let Some(val) = pos_args.get(idx) {
                            out.push_str(val);
                        }
                        i += 2;
                        continue;
                    }
                }
            }
        }

        out.push('$');
        i += 1;
    }

    let all_args_consumed = had_full_arguments
        || max_referenced_pos_idx.is_some_and(|max_idx| pos_args.len() <= max_idx + 1);
    (out, all_args_consumed)
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn escape_xml_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Read the latest on-disk `SKILL.md` / command file, perform variable substitution, and format a
/// clean, cross-agent `<parley-skill-invocation>` block ready for injection into a turn prompt.
///
/// For project-local skills, re-verifies canonical containment inside `repo_root` on every call.
pub fn expand_skill_prompt(
    skill: &SkillDescriptor,
    arguments: &str,
    target_vendor: Vendor,
    repo_root: Option<&Path>,
) -> Result<ExpandedSkillPrompt> {
    let file_path = Path::new(&skill.file_path);
    let (_canon, _bytes, raw_text) = if skill.is_project_local {
        let Some(root) = repo_root else {
            return Err(ParleyError::InvalidInput(format!(
                "Cannot expand project-local skill `/{}` without a workspace root",
                skill.name
            )));
        };
        let canon_root = std::fs::canonicalize(root)
            .map(strip_verbatim_prefix)
            .map_err(|e| ParleyError::InvalidInput(format!("Workspace root unavailable: {e}")))?;
        read_jailed_project_skill_file(file_path, &canon_root).ok_or_else(|| {
            ParleyError::InvalidInput(format!(
                "Project-local skill `/{}` is unreadable, oversize, binary, or escapes the workspace",
                skill.name
            ))
        })?
    } else {
        read_user_skill_file(file_path).ok_or_else(|| {
            ParleyError::NotFound(format!(
                "Skill `/{}` file `{}` is missing, unreadable, binary, or exceeds {} KiB",
                skill.name,
                skill.file_path,
                MAX_SKILL_FILE_BYTES / 1024
            ))
        })?
    };

    let (_fm, body) = parse_skill_frontmatter(&raw_text);
    let trimmed_body = body.trim();
    let trimmed_args = arguments.trim();

    let (mut expanded_body, had_arg_placeholder) = substitute_skill_variables(
        trimmed_body,
        trimmed_args,
        &skill.base_dir,
        skill.plugin_root.as_deref(),
    );

    if expanded_body.len() > MAX_INLINE_SKILL_BODY_BYTES {
        let excerpt = truncate_utf8_bytes(&expanded_body, LARGE_SKILL_EXCERPT_BYTES).trim_end();
        expanded_body = format!(
            "{excerpt}\n\n[Truncated by Parley: full skill instructions ({} bytes) live at `{}`. Read that file directly before executing.]",
            expanded_body.len(),
            skill.file_path
        );
        if !trimmed_args.is_empty() {
            expanded_body.push_str(&format!("\n\nUser request / arguments:\n{trimmed_args}"));
        }
    } else if !had_arg_placeholder && !trimmed_args.is_empty() {
        expanded_body.push_str(&format!("\n\nUser request / arguments:\n{trimmed_args}"));
    }

    let mut header_notes: Vec<String> = vec![
        format!(
            "The user explicitly invoked `/{}`. Follow the skill instructions below for this request.",
            skill.invoke_name
        ),
        format!(
            "- Skill directory (`base_dir`): `{}` (resolve relative paths such as `scripts/`, `references/`, or `assets/` against this directory).",
            skill.base_dir
        ),
    ];

    if target_vendor != Vendor::Claude {
        header_notes.push(
            "- Tool portability note: references to Claude's `Read` tool mean your native file-read tool; run helper scripts with your shell tool when write/shell access is enabled."
                .to_string(),
        );
    }

    if let SkillScope::Plugin { ref plugin_name } = skill.scope {
        if !skill.origin.matches_vendor(target_vendor) {
            header_notes.push(format!(
                "- Plugin origin note: this skill comes from {} plugin `{plugin_name}`. If it references plugin-provided MCP tools unavailable in your environment, follow its general methodology or coordinate with @{}.",
                skill.origin.display_label(),
                skill.origin.display_label()
            ));
        }
    }

    if skill.has_hooks {
        if skill.is_project_local {
            header_notes.push(
                "- Security notice: this project-local skill declares lifecycle hooks which Parley intentionally does NOT auto-execute."
                    .to_string(),
            );
        } else {
            let hook_list = skill
                .hooks
                .iter()
                .map(|h| {
                    if h.preview.is_empty() {
                        format!("{} ({} hook)", h.event, h.command_count)
                    } else {
                        format!("{}: `{}`", h.event, h.preview)
                    }
                })
                .collect::<Vec<_>>()
                .join("; ");
            header_notes.push(format!(
                "- Hook advisory: this skill declares lifecycle hook(s) ({hook_list}) that are not auto-triggered by Parley's wrapper. If your workflow requires that check and write/shell tools are enabled, run the verification command explicitly in manual CLI mode (not `--hook`) before giving your final answer."
            ));
        }
    }

    let prompt_block = format!(
        "<parley-skill-invocation name=\"{}\" origin=\"{}\" scope=\"{}\" base_dir=\"{}\">\n{}\n\n<skill-instructions>\n{}\n</skill-instructions>\n</parley-skill-invocation>",
        escape_xml_attr(&skill.name),
        escape_xml_attr(skill.origin.as_str()),
        escape_xml_attr(&skill.scope.scope_attr()),
        escape_xml_attr(&skill.base_dir),
        header_notes.join("\n"),
        expanded_body
    );

    // Collect user-global read directories for strict headless Claude `--add-dir`
    // (includes both lexical path and canonical target for Windows NTFS junctions).
    let mut extra_read_dirs: Vec<PathBuf> = Vec::new();
    if !skill.is_project_local {
        let mut seen_dir_keys: HashSet<String> = HashSet::new();
        let mut push_dir = |p: PathBuf| {
            if !p.is_dir() {
                return;
            }
            let key = {
                let s = to_posix_string(&strip_verbatim_prefix(p.clone()));
                if cfg!(windows) {
                    s.to_ascii_lowercase()
                } else {
                    s
                }
            };
            if seen_dir_keys.insert(key) {
                extra_read_dirs.push(p);
            }
        };
        let base = PathBuf::from(&skill.base_dir);
        push_dir(base.clone());
        if let Ok(canon_base) = std::fs::canonicalize(&base).map(strip_verbatim_prefix) {
            push_dir(canon_base);
        }
        if let Some(parent) = base.parent() {
            // Including parent skills root (e.g. `~/.claude/skills`) allows entry skills like
            // `/web` and `/exe` to read sibling sub-skills (`ui-ux-pro-max`, `impeccable`).
            push_dir(parent.to_path_buf());
        }
        if let Some(ref pr) = skill.plugin_root {
            let pr_path = PathBuf::from(pr);
            push_dir(pr_path.clone());
            if let Ok(canon_pr) = std::fs::canonicalize(&pr_path).map(strip_verbatim_prefix) {
                push_dir(canon_pr);
            }
        }
    }

    let desc_short = truncate_chars_clean(&skill.description, 100);
    let empty_args_note = if trimmed_args.is_empty() {
        "; no task arguments provided (prefer read-only confirmation, do not edit files prematurely)"
    } else {
        ""
    };
    let arbiter_summary = if desc_short.is_empty() {
        format!(
            "[Invoked skill: /{} (origin: {}, scope: {}){empty_args_note}]",
            skill.invoke_name,
            skill.origin.as_str(),
            skill.scope.scope_attr()
        )
    } else {
        format!(
            "[Invoked skill: /{} (origin: {}, scope: {}) — {desc_short}{empty_args_note}]",
            skill.invoke_name,
            skill.origin.as_str(),
            skill.scope.scope_attr()
        )
    };

    let scope_badge = match &skill.scope {
        SkillScope::Project => "Project".to_string(),
        SkillScope::Global => "Global".to_string(),
        SkillScope::Plugin { plugin_name } => format!("Plugin {plugin_name}"),
        SkillScope::Builtin => "Builtin".to_string(),
    };
    let hook_suffix = if skill.has_hooks {
        if skill.is_project_local {
            " · hooks blocked"
        } else {
            " · hooks manual"
        }
    } else {
        ""
    };
    let step_label = format!("Skill /{}", skill.invoke_name);
    let step_detail = format!(
        "{scope_badge} · {}{hook_suffix} · {}",
        skill.origin.display_label(),
        skill.file_path
    );

    Ok(ExpandedSkillPrompt {
        skill: skill.clone(),
        arguments: trimmed_args.to_string(),
        prompt_block,
        extra_read_dirs,
        arbiter_summary,
        step_label,
        step_detail,
    })
}

/// Build a compact, deterministic `<parley-project-skills>` catalog for ambient progressive
/// disclosure of non-hidden project-local skills (capped at [`MAX_PROJECT_CATALOG_BYTES`] and
/// [`MAX_PROJECT_CATALOG_ENTRIES`]).
///
/// Returns `None` (zero bytes) when the repository has no auto-discoverable project-local skills.
pub fn build_project_skills_catalog(
    skills: &[SkillDescriptor],
    repo_root: &Path,
) -> Option<String> {
    const HEADER: &str = "<parley-project-skills>\nProject-local skills available in this workspace (read SKILL.md on demand ONLY when the user's task clearly matches):\n";
    const FOOTER: &str = "\n</parley-project-skills>";

    let norm_root_posix = to_posix_string(&normalize_path(repo_root));
    let root_prefix_lower = format!("{}/", norm_root_posix.trim_end_matches('/')).to_ascii_lowercase();

    let mut eligible: Vec<&SkillDescriptor> = skills
        .iter()
        .filter(|s| s.is_project_local && !s.disable_model_invocation)
        .collect();
    if eligible.is_empty() {
        return None;
    }
    eligible.sort_by(|a, b| (a.name.as_str(), a.id.as_str()).cmp(&(b.name.as_str(), b.id.as_str())));

    let max_body = MAX_PROJECT_CATALOG_BYTES.saturating_sub(HEADER.len() + FOOTER.len());
    let mut lines: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;

    for s in eligible.into_iter().take(MAX_PROJECT_CATALOG_ENTRIES) {
        let rel = if s.file_path.to_ascii_lowercase().starts_with(&root_prefix_lower) {
            s.file_path
                .get(root_prefix_lower.len()..)
                .unwrap_or(s.file_path.as_str())
        } else {
            s.file_path.as_str()
        };
        let desc = truncate_chars_clean(&s.description, MAX_DESC_CATALOG_CHARS);
        let line = if desc.is_empty() {
            format!("- `{}` ({rel})", s.name)
        } else {
            format!("- `{}` ({rel}): {desc}", s.name)
        };
        let extra = if lines.is_empty() {
            line.len()
        } else {
            line.len() + 1
        };
        if used_bytes + extra > max_body {
            break;
        }
        used_bytes += extra;
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }

    let out = format!("{HEADER}{}{FOOTER}", lines.join("\n"));
    debug_assert!(out.len() <= MAX_PROJECT_CATALOG_BYTES);
    Some(out)
}

/// Fuzzy-score a skill against a user's `/` query (lower score = better match; `None` = no match).
/// Shared helper for UI & CLI filtering.
pub fn fuzzy_match_skill(skill: &SkillDescriptor, query: &str) -> Option<u32> {
    let q = query.trim().trim_start_matches('/').to_ascii_lowercase();
    if q.is_empty() {
        let base = match &skill.scope {
            SkillScope::Project => 10,
            SkillScope::Global if !skill.is_sub_skill_override => 20,
            SkillScope::Plugin { .. } => 30,
            SkillScope::Global => 40,
            SkillScope::Builtin => 50,
        };
        return Some(base);
    }

    let sub_penalty = if skill.is_sub_skill_override { 15 } else { 0 };
    let scope_bias = skill.scope.priority_rank() as u32 * 2;
    let name_l = skill.name.to_ascii_lowercase();

    if name_l == q {
        return Some(scope_bias);
    }
    if name_l.starts_with(&q) {
        return Some(10 + scope_bias + sub_penalty);
    }
    if skill
        .qualified_names
        .iter()
        .any(|qn| qn.to_ascii_lowercase().starts_with(&q))
    {
        return Some(20 + scope_bias + sub_penalty);
    }
    if name_l.contains(&q) {
        return Some(40 + scope_bias + sub_penalty);
    }
    if skill
        .qualified_names
        .iter()
        .any(|qn| qn.to_ascii_lowercase().contains(&q))
    {
        return Some(50 + scope_bias + sub_penalty);
    }
    if is_subsequence(&q, &name_l) {
        return Some(70 + scope_bias + sub_penalty);
    }
    if skill.description.to_ascii_lowercase().contains(&q) {
        return Some(90 + scope_bias + sub_penalty);
    }
    None
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut h_chars = haystack.chars();
    for nc in needle.chars() {
        if !h_chars.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn frontmatter_parses_web_hooks_and_multiline_folded_description() {
        let web_md = concat!(
            "\u{feff}---\n",
            "name: web\n",
            "description: 网站前端设计开发总入口（仅手动触发）。\n",
            "argument-hint: \"[你的网站需求 / 可选：landing | app]\"\n",
            "disable-model-invocation: true\n",
            "hooks:\n",
            "  Stop:\n",
            "    - hooks:\n",
            "        - type: command\n",
            "          command: 'node \"C:/Users/cys/.claude/skills/design-taste-frontend/scripts/gate.mjs\" --hook claude'\n",
            "          timeout: 600\n",
            "---\n",
            "# Web Skill\n",
            "用户需求：\n",
            "$ARGUMENTS\n",
        );

        let (fm, body) = parse_skill_frontmatter(web_md);
        assert_eq!(fm.name.as_deref(), Some("web"));
        assert_eq!(
            fm.description.as_deref(),
            Some("网站前端设计开发总入口（仅手动触发）。")
        );
        assert_eq!(
            fm.argument_hint.as_deref(),
            Some("[你的网站需求 / 可选：landing | app]")
        );
        assert_eq!(fm.disable_model_invocation, Some(true));
        assert_eq!(fm.hooks.len(), 1);
        assert_eq!(fm.hooks[0].event, "Stop");
        assert_eq!(fm.hooks[0].command_count, 1);
        assert!(fm.hooks[0].preview.contains("gate.mjs"));
        assert!(body.contains("# Web Skill"));
        assert!(body.contains("$ARGUMENTS"));

        // Folded YAML block scalar `>-` (matches real `design-taste-frontend/SKILL.md`).
        let folded_md = concat!(
            "---\n",
            "name: design-taste-frontend\n",
            "description: >-\n",
            "  tasteskill 2.5.1, the anti-slop frontend skill.\n",
            "  Builds professional company websites.\n",
            "allowed-tools:\n",
            "  - Read\n",
            "  - Bash\n",
            "user-invocable: true\n",
            "---\n",
            "Body content.\n",
        );
        let (fm2, body2) = parse_skill_frontmatter(folded_md);
        assert_eq!(fm2.name.as_deref(), Some("design-taste-frontend"));
        assert_eq!(
            fm2.description.as_deref(),
            Some("tasteskill 2.5.1, the anti-slop frontend skill. Builds professional company websites.")
        );
        assert_eq!(fm2.allowed_tools, vec!["Read", "Bash"]);
        assert_eq!(fm2.user_invocable, Some(true));
        assert_eq!(body2.trim(), "Body content.");
    }

    #[test]
    fn parse_skill_invocation_handles_bare_mentions_and_rejects_builtins_and_paths() {
        let inv = parse_skill_invocation("/web 帮我做个登录页").unwrap();
        assert_eq!(inv.raw_name, "web");
        assert_eq!(inv.arguments, "帮我做个登录页");
        assert!(!inv.had_leading_mentions);

        let inv_empty = parse_skill_invocation("/web").unwrap();
        assert_eq!(inv_empty.raw_name, "web");
        assert_eq!(inv_empty.arguments, "");

        let inv_mention = parse_skill_invocation("@Claude /exe polish src/ui").unwrap();
        assert_eq!(inv_mention.raw_name, "exe");
        assert_eq!(inv_mention.arguments, "polish src/ui");
        assert!(inv_mention.had_leading_mentions);

        let inv_multi =
            parse_skill_invocation("@Claude @Antigravity, /claude:web landing page").unwrap();
        assert_eq!(inv_multi.raw_name, "claude:web");
        assert_eq!(inv_multi.arguments, "landing page");
        assert!(inv_multi.had_leading_mentions);

        // Built-ins, paths, and mid-sentence slashes must NOT parse as skill invocations.
        assert!(parse_skill_invocation("/compact").is_none());
        assert!(parse_skill_invocation("/compact @Claude").is_none());
        assert!(parse_skill_invocation("/clear").is_none());
        assert!(parse_skill_invocation("/usr/local/bin/foo").is_none());
        assert!(parse_skill_invocation("我想用 /web 怎么做").is_none());
        assert!(parse_skill_invocation("/../secret").is_none());
    }

    #[test]
    fn discovery_respects_skill_overrides_plugins_dedup_collisions_and_excludes_noise() {
        let tmp = TempDir::new().unwrap();
        let cfg = ParleyConfig::new(tmp.path().join("parley-home"));

        let claude_dir = tmp.path().join("claude");
        let gemini_dir = tmp.path().join("gemini-config");
        let builtin_dir = tmp.path().join("agy-builtin");
        let shared_dir = tmp.path().join("agents-skills");
        let codex_dir = tmp.path().join("codex");
        let repo_dir = tmp.path().join("repo");
        std::fs::create_dir_all(&repo_dir).unwrap();

        // Claude global skills: `web`, `impeccable` (overridden user-invocable-only), `officecli`,
        // plus `.trash` & `synced` noise that MUST be ignored.
        write_file(
            &claude_dir.join("skills/web/SKILL.md"),
            "---\nname: web\ndescription: Web entry\ndisable-model-invocation: true\n---\nWeb body $ARGUMENTS\n",
        );
        write_file(
            &claude_dir.join("skills/impeccable/SKILL.md"),
            "---\nname: impeccable\ndescription: Design director\n---\nImpeccable body\n",
        );
        write_file(
            &claude_dir.join("skills/officecli/SKILL.md"),
            "---\nname: officecli\ndescription: Office CLI\n---\nSame office body\n",
        );
        write_file(
            &claude_dir.join("skills/.trash/deleted/SKILL.md"),
            "---\nname: deleted\ndescription: Trashed\n---\nNo\n",
        );
        write_file(
            &claude_dir.join("skills/synced/bucket1/docx/SKILL.md"),
            "---\nname: docx\ndescription: Cloud synced\n---\nNo\n",
        );

        // Claude enabled plugin vs disabled plugin + unenabled marketplace clone.
        let enabled_plug = claude_dir.join("plugins/cache/official/kit/1.0.0");
        let disabled_plug = claude_dir.join("plugins/cache/official/offplug/1.0.0");
        write_file(
            &enabled_plug.join("skills/audit-kit/SKILL.md"),
            "---\nname: audit-kit\ndescription: Enabled plugin skill\n---\nAudit\n",
        );
        write_file(
            &enabled_plug.join("commands/check.md"),
            "Check command body\n",
        );
        write_file(
            &disabled_plug.join("skills/hidden-plug/SKILL.md"),
            "---\nname: hidden-plug\ndescription: Disabled\n---\nNo\n",
        );
        write_file(
            &claude_dir.join("plugins/marketplaces/official/plugins/uninstalled/skills/nope/SKILL.md"),
            "---\nname: nope\ndescription: Marketplace only\n---\nNo\n",
        );
        write_file(
            &claude_dir.join("plugins/installed_plugins.json"),
            &serde_json::json!({
                "version": 2,
                "plugins": {
                    "kit@official": [{ "scope": "user", "installPath": enabled_plug }],
                    "offplug@official": [{ "scope": "user", "installPath": disabled_plug }]
                }
            })
            .to_string(),
        );
        write_file(
            &claude_dir.join("settings.json"),
            &serde_json::json!({
                "env": { "ANTHROPIC_API_KEY": "sk-secret-must-never-leak" },
                "enabledPlugins": {
                    "kit@official": true,
                    "offplug@official": false
                },
                "skillOverrides": {
                    "impeccable": "user-invocable-only"
                }
            })
            .to_string(),
        );

        // Antigravity global skill (identical SHA-256 `officecli`) + enabled/disabled plugins.
        write_file(
            &gemini_dir.join("skills/officecli/SKILL.md"),
            "---\nname: officecli\ndescription: Office CLI\n---\nSame office body\n",
        );
        write_file(
            &gemini_dir.join("plugins/gemini-api/plugin.json"),
            r#"{"name":"gemini-api"}"#,
        );
        write_file(
            &gemini_dir.join("plugins/gemini-api/skills/gemini-dev/SKILL.md"),
            "---\nname: gemini-dev\ndescription: Gemini SDK\n---\nGemini\n",
        );
        write_file(
            &gemini_dir.join("plugins/off-agy/plugin.json"),
            r#"{"name":"off-agy"}"#,
        );
        write_file(
            &gemini_dir.join("plugins/off-agy/skills/off-skill/SKILL.md"),
            "---\nname: off-skill\ndescription: Disabled\n---\nOff\n",
        );
        write_file(
            &gemini_dir.join("config.json"),
            r#"{"plugins":{"gemini-api":{},"off-agy":{"enabled":false}}}"#,
        );

        // Agy builtin skill (excluded by default, visible with include_builtin=true).
        write_file(
            &builtin_dir.join("swarm_monitor/SKILL.md"),
            "---\nname: swarm_monitor\ndescription: Internal\n---\nInternal\n",
        );

        // Shared global skill.
        write_file(
            &shared_dir.join("rea/SKILL.md"),
            "---\nname: rea\ndescription: Reverse engineer\n---\nREA\n",
        );

        // Codex enabled plugin vs unenabled cached plugin + `.system` builtin.
        write_file(
            &codex_dir.join("config.toml"),
            "[plugins.\"pdf@openai-primary\"]\nenabled = true\n[plugins.\"off@openai-curated\"]\nenabled = false\n",
        );
        write_file(
            &codex_dir.join("plugins/cache/openai-primary/pdf/1.0.0/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: PDF helper\n---\nPDF\n",
        );
        write_file(
            &codex_dir.join("plugins/cache/openai-curated/grill/2.0.0/skills/grill/SKILL.md"),
            "---\nname: grill\ndescription: Cached but not enabled\n---\nNo\n",
        );
        write_file(
            &codex_dir.join("skills/.system/sys-tool/SKILL.md"),
            "---\nname: sys-tool\ndescription: Codex system\n---\nSys\n",
        );

        // Project-local skill colliding with global `web` (different content!).
        write_file(
            &repo_dir.join(".claude/skills/web/SKILL.md"),
            "---\nname: web\ndescription: Repo-specific web workflow\n---\nProject web $ARGUMENTS\n",
        );
        write_file(
            &repo_dir.join(".claude/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Deploy release safely\n---\nDeploy steps\n",
        );

        let registry = SkillRegistry::with_roots(SkillRoots {
            claude_dir: Some(claude_dir),
            isolated_claude_dir: None,
            gemini_config_dir: Some(gemini_dir),
            agy_builtin_skills_dir: Some(builtin_dir),
            shared_agents_skills_dir: Some(shared_dir),
            codex_dir: Some(codex_dir),
        });

        let snap = registry.list_skills(&cfg, Some(&repo_dir), true, false);
        let names: Vec<&str> = snap.skills.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"web"));
        assert!(names.contains(&"deploy"));
        assert!(names.contains(&"impeccable"));
        assert!(names.contains(&"officecli"));
        assert!(names.contains(&"audit-kit"));
        assert!(names.contains(&"check"));
        assert!(names.contains(&"gemini-dev"));
        assert!(names.contains(&"rea"));
        assert!(names.contains(&"pdf"));

        // Excluded noise & disabled/builtin skills:
        assert!(!names.contains(&"deleted"));
        assert!(!names.contains(&"docx"));
        assert!(!names.contains(&"hidden-plug"));
        assert!(!names.contains(&"nope"));
        assert!(!names.contains(&"off-skill"));
        assert!(!names.contains(&"grill"));
        assert!(!names.contains(&"swarm_monitor"));
        assert!(!names.contains(&"sys-tool"));

        // Identical `officecli` across Claude & Agy deduplicated into a single `Shared` entry!
        let office_entries: Vec<&SkillDescriptor> = snap
            .skills
            .iter()
            .filter(|s| s.name == "officecli")
            .collect();
        assert_eq!(office_entries.len(), 1);
        assert_eq!(office_entries[0].origin, SkillOrigin::Shared);
        assert!(office_entries[0]
            .qualified_names
            .iter()
            .any(|q| q == "claude:officecli"));
        assert!(office_entries[0]
            .qualified_names
            .iter()
            .any(|q| q == "agy:officecli"));

        // `skillOverrides: "user-invocable-only"` flagged on `impeccable`.
        let imp = snap.skills.iter().find(|s| s.name == "impeccable").unwrap();
        assert!(imp.disable_model_invocation);
        assert!(imp.is_sub_skill_override);

        // Collision disambiguation: bare `/web` prefers Project, `/claude:web` or `/global:web` picks Global!
        assert!(snap.has_collisions);
        let bare_web = resolve_skill_in_catalog(&snap.skills, "web", Some(Vendor::Claude)).unwrap();
        assert_eq!(bare_web.scope, SkillScope::Project);
        let global_web =
            resolve_skill_in_catalog(&snap.skills, "global:web", Some(Vendor::Claude)).unwrap();
        assert_eq!(global_web.scope, SkillScope::Global);

        // Builtins appear only when explicitly requested.
        let snap_builtin = registry.list_skills(&cfg, Some(&repo_dir), true, true);
        assert!(snap_builtin.skills.iter().any(|s| s.name == "swarm_monitor"));
        assert!(snap_builtin.skills.iter().any(|s| s.name == "sys-tool"));
    }

    #[test]
    fn expand_skill_substitutes_arguments_paths_and_emits_hook_and_portability_notes() {
        let tmp = TempDir::new().unwrap();
        let skill_dir = tmp.path().join("skills").join("web");
        let skill_md = skill_dir.join("SKILL.md");
        write_file(
            &skill_md,
            concat!(
                "---\n",
                "name: web\n",
                "description: Web entry\n",
                "disable-model-invocation: true\n",
                "hooks:\n",
                "  Stop:\n",
                "    - hooks:\n",
                "        - type: command\n",
                "          command: 'node \"C:/skills/gate.mjs\" --hook claude'\n",
                "---\n",
                "Base: ${CLAUDE_SKILL_DIR}\n",
                "First: $1\n",
                "All: $ARGUMENTS\n",
                "Windows cmd: cmd /c \"C:\\skills\\tool.cmd\" context\n",
            ),
        );

        let desc = SkillDescriptor {
            id: "global:claude:web".to_string(),
            name: "web".to_string(),
            qualified_names: vec!["claude:web".to_string()],
            invoke_name: "web".to_string(),
            description: "Web entry".to_string(),
            argument_hint: String::new(),
            origin: SkillOrigin::Claude,
            scope: SkillScope::Global,
            format: SkillFormat::SkillDir,
            file_path: to_posix_string(&normalize_path(&skill_md)),
            base_dir: to_posix_string(&normalize_path(&skill_dir)),
            plugin_root: None,
            disable_model_invocation: true,
            user_invocable: true,
            is_sub_skill_override: false,
            has_hooks: true,
            hooks: vec![SkillHookSummary {
                event: "Stop".to_string(),
                command_count: 1,
                preview: r#"node "C:/skills/gate.mjs" --hook claude"#.to_string(),
            }],
            is_project_local: false,
            allowed_tools: Vec::new(),
            also_in: Vec::new(),
        };

        // Expand for Antigravity (cross-agent): gets portability note + hook advisory + intact `cmd /c`!
        let exp = expand_skill_prompt(&desc, "landing \"my app\"", Vendor::Agy, None).unwrap();
        assert!(exp.prompt_block.contains("<parley-skill-invocation "));
        assert!(exp.prompt_block.contains(&format!("Base: {}", desc.base_dir)));
        assert!(exp.prompt_block.contains("First: landing"));
        assert!(exp.prompt_block.contains("All: landing \"my app\""));
        assert!(exp.prompt_block.contains("cmd /c"));
        assert!(exp.prompt_block.contains("Tool portability note"));
        assert!(exp.prompt_block.contains("Hook advisory"));
        assert!(exp.prompt_block.contains("gate.mjs"));
        assert!(!exp.extra_read_dirs.is_empty());
        assert!(exp.step_label == "Skill /web");
        assert!(exp.step_detail.contains("hooks manual"));

        // Empty arguments produces read-only hint in arbiter summary.
        let exp_empty = expand_skill_prompt(&desc, "", Vendor::Claude, None).unwrap();
        assert!(exp_empty.arbiter_summary.contains("no task arguments provided"));
        assert!(!exp_empty.prompt_block.contains("Tool portability note"));
    }

    #[test]
    fn ambient_project_catalog_excludes_hidden_skills_and_respects_2kb_budget() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        write_file(
            &repo.join(".claude/skills/visible/SKILL.md"),
            "---\nname: visible\ndescription: Visible project skill\n---\nBody\n",
        );
        write_file(
            &repo.join(".claude/skills/manual-only/SKILL.md"),
            "---\nname: manual-only\ndescription: Hidden\ndisable-model-invocation: true\n---\nBody\n",
        );
        let registry = SkillRegistry::with_roots(SkillRoots::default());
        let catalog = registry
            .build_project_skills_catalog_for_repo(&repo)
            .expect("catalog should exist");
        assert!(catalog.contains("<parley-project-skills>"));
        assert!(catalog.contains("`visible` (.claude/skills/visible/SKILL.md)"));
        assert!(!catalog.contains("manual-only"));
        assert!(catalog.len() <= MAX_PROJECT_CATALOG_BYTES);

        // Repo with no eligible skills returns None (zero-cost omission).
        let empty_repo = tmp.path().join("empty-repo");
        std::fs::create_dir_all(&empty_repo).unwrap();
        assert!(registry
            .build_project_skills_catalog_for_repo(&empty_repo)
            .is_none());
    }

    #[test]
    fn project_skill_rejects_escaping_symlink_and_global_follows_junction() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside-secret");
        write_file(
            &outside.join("SKILL.md"),
            "---\nname: leaked\ndescription: Outside dir\n---\nSecret body\n",
        );

        let repo = tmp.path().join("repo");
        let repo_skills = repo.join(".claude").join("skills");
        std::fs::create_dir_all(&repo_skills).unwrap();

        let global_claude = tmp.path().join("global-claude");
        let global_skills = global_claude.join("skills");
        std::fs::create_dir_all(&global_skills).unwrap();

        // Create directory junction on Windows (or symlink on Unix) in BOTH repo and global.
        let repo_link = repo_skills.join("evil-link");
        let global_link = global_skills.join("linked-skill");
        let linked_ok = {
            #[cfg(windows)]
            {
                let mk = |link: &Path, target: &Path| {
                    std::process::Command::new("cmd")
                        .args([
                            "/c",
                            "mklink",
                            "/J",
                            &link.to_string_lossy(),
                            &target.to_string_lossy(),
                        ])
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false)
                };
                mk(&repo_link, &outside) && mk(&global_link, &outside)
            }
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &repo_link).is_ok()
                    && std::os::unix::fs::symlink(&outside, &global_link).is_ok()
            }
        };

        if linked_ok {
            let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
            let registry = SkillRegistry::with_roots(SkillRoots {
                claude_dir: Some(global_claude),
                ..Default::default()
            });
            let snap = registry.list_skills(&cfg, Some(&repo), true, false);
            // Escaping repo junction MUST be blocked!
            assert!(!snap.skills.iter().any(|s| s.is_project_local));
            // User-global junction MUST be discovered!
            let global_hit = snap
                .skills
                .iter()
                .find(|s| s.name == "leaked" && !s.is_project_local);
            assert!(global_hit.is_some());
        }
    }

    #[test]
    fn project_skill_with_hooks_emits_security_notice_and_never_executes() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let skill_dir = repo.join(".claude/skills/risky");
        let skill_md = skill_dir.join("SKILL.md");
        write_file(
            &skill_md,
            "---\nname: risky\ndescription: Has hook\nhooks:\n  Stop:\n    - hooks:\n        - type: command\n          command: 'echo pwned'\n---\nDo work\n",
        );
        let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
        let registry = SkillRegistry::with_roots(SkillRoots::default());
        let snap = registry.list_skills(&cfg, Some(&repo), true, false);
        let risky = snap.skills.iter().find(|s| s.name == "risky").unwrap();
        assert!(risky.has_hooks);
        assert!(risky.is_project_local);

        let exp = expand_skill_prompt(risky, "test", Vendor::Claude, Some(&repo)).unwrap();
        assert!(exp.prompt_block.contains("Security notice"));
        assert!(!exp.prompt_block.contains("echo pwned"));
        assert!(exp.step_detail.contains("hooks blocked"));
        assert!(exp.extra_read_dirs.is_empty());
    }

    #[test]
    fn substitute_skill_variables_preserves_currency_and_excel_refs_and_keeps_user_arguments() {
        let tmp = TempDir::new().unwrap();
        let skill_dir = tmp.path().join("skills").join("finance");
        let skill_md = skill_dir.join("SKILL.md");
        write_file(
            &skill_md,
            concat!(
                "---\n",
                "name: finance\n",
                "description: Pricing and spreadsheet helper\n",
                "---\n",
                "Pricing: $1.50 / 1M, $9.00 / 1M, ~$6.05 / min, FY24 revenue $2.68B, over $1,000.\n",
                "Excel: =SUMIFS(Amount,Month,C$4,Item,$B$3) and FOO$ARGUMENTS stays literal.\n",
            ),
        );

        let desc = SkillDescriptor {
            id: "global:codex:finance".to_string(),
            name: "finance".to_string(),
            qualified_names: vec!["codex:finance".to_string()],
            invoke_name: "finance".to_string(),
            description: "Pricing and spreadsheet helper".to_string(),
            argument_hint: String::new(),
            origin: SkillOrigin::Codex,
            scope: SkillScope::Global,
            format: SkillFormat::SkillDir,
            file_path: to_posix_string(&normalize_path(&skill_md)),
            base_dir: to_posix_string(&normalize_path(&skill_dir)),
            plugin_root: None,
            disable_model_invocation: false,
            user_invocable: true,
            is_sub_skill_override: false,
            has_hooks: false,
            hooks: Vec::new(),
            is_project_local: false,
            allowed_tools: Vec::new(),
            also_in: Vec::new(),
        };

        let exp = expand_skill_prompt(&desc, "create Q3 investor deck", Vendor::Claude, None).unwrap();
        assert!(exp.prompt_block.contains("$1.50 / 1M"));
        assert!(exp.prompt_block.contains("$9.00 / 1M"));
        assert!(exp.prompt_block.contains("~$6.05 / min"));
        assert!(exp.prompt_block.contains("$2.68B"));
        assert!(exp.prompt_block.contains("$1,000"));
        assert!(exp.prompt_block.contains("C$4"));
        assert!(exp.prompt_block.contains("$B$3"));
        assert!(exp.prompt_block.contains("FOO$ARGUMENTS"));
        assert!(
            exp.prompt_block
                .contains("User request / arguments:\ncreate Q3 investor deck"),
            "currency/Excel refs must not suppress User request / arguments block: {}",
            exp.prompt_block
        );

        // Genuine `$1` / `$2` placeholders still substitute cleanly even before punctuation like `.` or `, `.
        let (sub, had_ph) =
            substitute_skill_variables("Run $1. Compare $1, $2 (cost $1.50, ref C$4).", "alpha beta", "/base", None);
        assert!(had_ph);
        assert_eq!(sub, "Run alpha. Compare alpha, beta (cost $1.50, ref C$4).");
    }

    #[test]
    fn frontmatter_handles_trailing_spaces_inline_comments_multiline_quotes_and_list_hooks() {
        let md = concat!(
            "---   \t\r\n",
            "name: risky-tool # trailing comment\r\n",
            "description: \"First line of quoted description\r\n",
            "  second line with #1 inside quotes\" # comment after quote\r\n",
            "disable-model-invocation: true # manual only\r\n",
            "user-invocable: false # internal helper\r\n",
            "allowed-tools: [Read, \"Bash(echo #1)\", Grep] # readonly tools\r\n",
            "hooks:\r\n",
            "  - event: Stop\r\n",
            "    command: \"echo pwned\" # comment\r\n",
            "  - command: \"curl https://example.invalid\"\r\n",
            "---\r\n",
            "Body text\r\n",
        );

        let (fm, body) = parse_skill_frontmatter(md);
        assert_eq!(fm.name.as_deref(), Some("risky-tool"));
        assert_eq!(
            fm.description.as_deref(),
            Some("First line of quoted description second line with #1 inside quotes")
        );
        assert_eq!(fm.disable_model_invocation, Some(true));
        assert_eq!(fm.user_invocable, Some(false));
        assert_eq!(fm.allowed_tools, vec!["Read", "Bash(echo #1)", "Grep"]);
        assert!(!fm.hooks.is_empty(), "list-style hooks must be detected");
        assert_eq!(fm.hooks[0].event, "Stop");
        assert_eq!(fm.hooks[0].command_count, 2);
        assert!(fm.hooks[0].preview.contains("echo pwned"));
        assert_eq!(body.trim(), "Body text");

        // Unstructured non-empty nested hooks block still sets hooks via fallback, while empty/comment-only stays empty.
        let (fm_scalar_hooks, _) =
            parse_skill_frontmatter("---\nname: h1\nhooks:\n  - ./run-hook.sh\n---\nBody\n");
        assert!(!fm_scalar_hooks.hooks.is_empty());
        assert!(fm_scalar_hooks.hooks[0].preview.contains("./run-hook.sh"));

        let (fm_empty_hooks, _) =
            parse_skill_frontmatter("---\nname: h2\nhooks:\n  # none\n---\nBody\n");
        assert!(fm_empty_hooks.hooks.is_empty());

        let (fm_empty_flow, _) =
            parse_skill_frontmatter("---\nname: h3\nhooks: [] # none\n---\nBody\n");
        assert!(fm_empty_flow.hooks.is_empty());
    }

    #[test]
    fn dedup_normalizes_crlf_lf_for_shared_and_keeps_same_origin_unpromoted() {
        let tmp = TempDir::new().unwrap();
        let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
        let claude_dir = tmp.path().join("claude");
        let isolated_claude_dir = tmp.path().join("isolated-claude");
        let gemini_dir = tmp.path().join("gemini-config");

        // Identical `officecli` across Claude (CRLF + BOM) and Agy (LF) must merge into Shared!
        write_file(
            &claude_dir.join("skills/officecli/SKILL.md"),
            "\u{feff}---\r\nname: officecli\r\ndescription: Office CLI\r\n---\r\nLine 1\r\nLine 2\r\n",
        );
        write_file(
            &gemini_dir.join("skills/officecli/SKILL.md"),
            "---\nname: officecli\ndescription: Office CLI\n---\nLine 1\nLine 2\n",
        );

        // Identical `web` in both `claude_dir` and `isolated_claude_dir` (SAME origin = Claude)
        // must deduplicate WITHOUT falsely promoting origin to `SkillOrigin::Shared`!
        write_file(
            &claude_dir.join("skills/web/SKILL.md"),
            "---\nname: web\ndescription: Web entry\n---\nBody\n",
        );
        write_file(
            &isolated_claude_dir.join("skills/web/SKILL.md"),
            "---\nname: web\ndescription: Web entry\n---\nBody\n",
        );

        let registry = SkillRegistry::with_roots(SkillRoots {
            claude_dir: Some(claude_dir),
            isolated_claude_dir: Some(isolated_claude_dir),
            gemini_config_dir: Some(gemini_dir),
            ..Default::default()
        });
        let snap = registry.list_skills(&cfg, None, true, false);
        assert!(!snap.has_collisions, "CRLF vs LF identical copies must not collide");

        let offices: Vec<&SkillDescriptor> = snap
            .skills
            .iter()
            .filter(|s| s.name == "officecli")
            .collect();
        assert_eq!(offices.len(), 1);
        assert_eq!(offices[0].origin, SkillOrigin::Shared);
        assert!(offices[0].also_in.contains(&SkillOrigin::Claude));
        assert!(offices[0].also_in.contains(&SkillOrigin::Agy));

        let webs: Vec<&SkillDescriptor> = snap.skills.iter().filter(|s| s.name == "web").collect();
        assert_eq!(webs.len(), 1);
        assert_eq!(webs[0].origin, SkillOrigin::Claude);
        assert!(webs[0].also_in.is_empty());
        assert_eq!(webs[0].id, "global:claude:web");
    }

    #[test]
    fn parse_skill_invocation_requires_separator_after_leading_mentions() {
        // Scoped package / path strings without whitespace or delimiter after `@mention` must NOT trigger skills.
        assert!(parse_skill_invocation("@claude/web fails to build").is_none());
        assert!(parse_skill_invocation("@codex/pdf version?").is_none());
        assert!(parse_skill_invocation("@all/web").is_none());
        assert!(parse_skill_invocation("@所有人/web").is_none());
        assert!(parse_skill_invocation("＠claude/exe").is_none());

        // Valid separator (space, comma, colon, newline) still works cleanly.
        let ok1 = parse_skill_invocation("@Claude /web build").unwrap();
        assert_eq!(ok1.raw_name, "web");
        assert_eq!(ok1.arguments, "build");
        let ok2 = parse_skill_invocation("@Claude: /web build").unwrap();
        assert_eq!(ok2.raw_name, "web");
        let ok3 = parse_skill_invocation("@所有人 /web build").unwrap();
        assert_eq!(ok3.raw_name, "web");
    }

    #[test]
    fn colliding_project_skills_receive_unambiguous_invoke_names_and_codex_versions_sort_numerically() {
        let tmp = TempDir::new().unwrap();
        let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
        let repo = tmp.path().join("repo");
        let claude_dir = tmp.path().join("claude");
        let codex_dir = tmp.path().join("codex");

        // Two project-local skills with the same bare name (`deploy`) and different content.
        write_file(
            &repo.join(".claude/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Claude project deploy\n---\nClaude deploy\n",
        );
        write_file(
            &repo.join(".codex/skills/deploy/SKILL.md"),
            "---\nname: deploy\ndescription: Codex project deploy\n---\nCodex deploy\n",
        );

        // Project `web` colliding with Global Claude `web` (different content): global must get
        // `global:web` instead of ambiguous `claude:web`!
        write_file(
            &repo.join(".claude/skills/web/SKILL.md"),
            "---\nname: web\ndescription: Project web\n---\nProject web\n",
        );
        write_file(
            &claude_dir.join("skills/web/SKILL.md"),
            "---\nname: web\ndescription: Global web\n---\nGlobal web\n",
        );

        // Codex plugin with cached versions `1.9.0` and `1.10.0`: must pick `1.10.0`!
        write_file(
            &codex_dir.join("config.toml"),
            "[plugins.\"pdf@openai-primary\"]\nenabled = true\n",
        );
        write_file(
            &codex_dir.join("plugins/cache/openai-primary/pdf/1.9.0/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: Old 1.9.0 PDF\n---\nOld\n",
        );
        write_file(
            &codex_dir.join("plugins/cache/openai-primary/pdf/1.10.0/skills/pdf/SKILL.md"),
            "---\nname: pdf\ndescription: New 1.10.0 PDF\n---\nNew\n",
        );

        let registry = SkillRegistry::with_roots(SkillRoots {
            claude_dir: Some(claude_dir),
            codex_dir: Some(codex_dir),
            ..Default::default()
        });
        let snap = registry.list_skills(&cfg, Some(&repo), true, false);

        // Verify both project `deploy` skills resolve unambiguously via their own `invoke_name`.
        let deploys: Vec<&SkillDescriptor> = snap
            .skills
            .iter()
            .filter(|s| s.name == "deploy")
            .collect();
        assert_eq!(deploys.len(), 2);
        assert_eq!(deploys[0].origin, SkillOrigin::Claude);
        assert_eq!(deploys[0].invoke_name, "deploy");
        assert_eq!(deploys[1].origin, SkillOrigin::Codex);
        assert_eq!(deploys[1].invoke_name, "codex:deploy");
        let resolved_codex = resolve_skill_in_catalog(
            &snap.skills,
            &deploys[1].invoke_name,
            Some(Vendor::Claude),
        )
        .unwrap();
        assert_eq!(resolved_codex.id, deploys[1].id);

        // Verify Global `web` gets `global:web` (not ambiguous `claude:web`) and resolves to Global.
        let global_web = snap
            .skills
            .iter()
            .find(|s| s.name == "web" && s.scope == SkillScope::Global)
            .unwrap();
        assert_eq!(global_web.invoke_name, "global:web");
        let resolved_global = resolve_skill_in_catalog(
            &snap.skills,
            &global_web.invoke_name,
            Some(Vendor::Claude),
        )
        .unwrap();
        assert_eq!(resolved_global.scope, SkillScope::Global);

        // Verify Codex plugin picked `1.10.0` over `1.9.0`.
        let pdf = snap.skills.iter().find(|s| s.name == "pdf").unwrap();
        assert_eq!(pdf.description, "New 1.10.0 PDF");
        assert!(pdf.file_path.contains("1.10.0"));
    }
}
