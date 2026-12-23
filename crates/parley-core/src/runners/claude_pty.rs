//! Interactive Claude Code ConPTY driver (`ClaudePtyPool`), real-time `.jsonl` transcript tailer,
//! zero-restart dynamic `PreToolUse` mode guard, managed `Stop` hook completion detector,
//! and Win32 Job Object orphan-prevention lifecycle.
//!
//! Launches the official unmodified `claude.exe` binary inside a Windows ConPTY (no `-p`, no
//! terminal-brand env spoofing, no synthetic keystroke cadence), strips `CLAUDE_HOST_ENV_VARS`,
//! pre-trusts the workspace in `.claude.json`, and keeps warm interactive sessions alive up to
//! 65 minutes (after Claude's native 54-minute auto-compaction) with an LRU cap of 4 live sessions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::claude_sync::{
    atomic_write_file, ensure_claude_folder_trusted_for_mode, ensure_claude_statusline_script,
    resolve_active_claude_dir, resolve_source_claude_dir, sync_claude_env_block,
    write_claude_runtime_settings_full, ClaudeManagedSettingsExtras,
};
use crate::config::{normalize_path, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{ClaudeWritePermission, Vendor};
use crate::runners::claude::{
    build_combined_system_prompt, classify_claude_error, find_claude_binary, find_non_stub_python,
    five_hour_utilization, is_cmd_shim, is_symlink_or_reparse, render_guard, sanitize_claude_env,
    select_headless_cache_quota_backfill, session_id_re, should_use_strict_mcp_config,
    unix_now_secs, user_settings_disables_all_hooks, write_if_changed,
    CLAUDE_COMPACT_IDLE_TIMEOUT_SEC, CLAUDE_COMPACT_TIMEOUT_SEC, DEFAULT_MANAGED_MCP_CONFIG,
    MAX_INLINE_SYSTEM_PROMPT_BYTES,
};
use crate::runners::{
    extract_json_fallback, extract_rate_limit_reset_hint, format_turn_timeout_error,
    resolve_turn_timeouts, CompactContext, CompactResult, QuotaObservation, SessionErrorKind,
    TurnRequest, TurnResult,
};
use crate::storage::utc_now_iso;
use crate::terminal::answer_vt_queries;
use crate::usage::{
    claude_quota_cache_path_for_mode, quota_observation_from_claude_cache_for_mode,
    CLAUDE_QUOTA_RESET_JITTER_SECS,
};
use crate::win_job::{ActivityProbe, JOB_ACTIVE_CPU_THRESHOLD_100NS, JOB_ACTIVE_IO_THRESHOLD_BYTES};

/// Default ConPTY dimensions for interactive Claude Code sessions.
pub const DEFAULT_PTY_COLS: u16 = 120;
pub const DEFAULT_PTY_ROWS: u16 = 36;

/// Maximum number of live interactive Claude Code processes kept warm simultaneously.
pub const MAX_LIVE_PTY_SESSIONS: usize = 4;

/// Maximum number of warm interactive Claude Code worker sessions in the engine's worker pool,
/// reserving 1 slot for the dedicated [`ClaudePtyArbiterTransport`] so total live Claude PTY
/// sessions stay strictly `<= MAX_LIVE_PTY_SESSIONS` (`3 workers + 1 arbiter <= 4`).
pub const MAX_WORKER_PTY_SESSIONS: usize = 3;

/// Evict idle interactive sessions after 65 minutes (deliberately past Claude's native 54-minute
/// auto-compaction window so warm prompt caches compact natively before process teardown).
pub const DEFAULT_PTY_IDLE_EVICT_SEC: u64 = 65 * 60;

/// Startup timeout waiting for Claude's interactive prompt to render in `vt100`.
pub const DEFAULT_STARTUP_TIMEOUT_SEC: u64 = 25;

/// Maximum UTF-8 byte length for a bare single-line Bracketed Paste without an external typed
/// directive prefix (live `claude.exe` 2.1.347 verified up to 1,143 B without collapsing into
/// `[Pasted text]` / `<pasted_content>`; single-line prompts above 1 KiB use Case B with a
/// typed directive prefix so any Ink paste-collapse never triggers prompt-injection refusal).
pub const MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES: usize = 1024;

/// Maximum UTF-8 byte length for direct Bracketed Paste prompt delivery into ConPTY
/// (empirically verified against `claude.exe` 2.1.347; larger prompts or prompts containing raw
/// ESC/NUL/unsafe control chars fall back to the Option A spill `.md` file + `Read`).
pub const MAX_PTY_BRACKETED_PASTE_BYTES: usize = 16 * 1024;

/// Plain ASCII directive typed OUTSIDE Bracketed Paste for multiline, >1 KiB single-line, or
/// leading `/`/`!`/`#` prompts (simultaneously prevents TUI slash/shell hijacking AND Claude
/// 2.1.347's `<pasted_content>` prompt-injection refusal while allowing full tool/write actions
/// in 1 API call).
pub const PTY_PASTE_DIRECTIVE_PREFIX: &str =
    "Follow the user's request and instructions in the conversation pasted below: ";

/// `PreToolUse` hook matcher for interactive Claude PTY sessions (includes `AskUserQuestion` so
/// interactive question popups are blocked in EVERY mode, including `full_access`).
pub const PTY_GUARD_MATCHER: &str =
    "Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell|AskUserQuestion|mcp__.*";

/// `PreToolUse` hook matcher for zero-tool interactive arbiter PTY sessions: intercepts and
/// denies every tool call fail-closed in `PtyHookMode::DenyAll`.
pub const PTY_DENY_ALL_GUARD_MATCHER: &str = ".*";

const PTY_SCROLLBACK_LINES: usize = 1_000;
const PTY_RAW_TAIL_MAX_BYTES: usize = 64 * 1024;
const PTY_WRITE_CHUNK_BYTES: usize = 512;
const PTY_BOTTOM_WINDOW_ROWS: usize = 6;
const JSONL_POLL_INTERVAL_MS: u64 = 120;
const PROMPT_CR_DELAY_MS: u64 = 120;
const BRACKETED_PASTE_SINGLE_LINE_CR_DELAY_MS: u64 = 200;
const BRACKETED_PASTE_PREFIX_PAUSE_MS: u64 = 60;
const BRACKETED_PASTE_MULTILINE_CR_DELAY_MS: u64 = 450;
const PTY_SUBMIT_VERIFY_INTERVAL_MS: u64 = 2_500;
const PTY_SUBMIT_MAX_CR_RETRIES: u8 = 3;
const PTY_MID_TURN_DIALOG_CHECK_INTERVAL_MS: u64 = 5_000;
const PTY_COST_SETTLE_WAIT_MS: u64 = 250;
const SUBAGENT_MAX_PARSE_LINE_BYTES: usize = 4 * 1024 * 1024;
const SUBAGENT_EARLY_DISCARD_BYTES: usize = 64 * 1024;
const PRE_INPUT_READY_WAIT_MS: u64 = 2_000;
const PRE_INPUT_READY_POLL_MS: u64 = 100;
const TURN_DURATION_STOP_WAIT_MS: u64 = 1_500;
pub(crate) const GRACEFUL_EXIT_WAIT_MS: u64 = 3_000;
const CANCEL_ESC_WAIT_MS: u64 = 2_000;
const CANCEL_CTRL_C_WAIT_MS: u64 = 3_000;

fn pty_hook_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Read-only snapshot of a live (or recently exited) interactive Claude PTY session for
/// Parley's terminal inspection drawer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudePtySnapshot {
    pub session_id: String,
    pub cwd: String,
    pub model: String,
    pub alive: bool,
    pub screen_lines: Vec<String>,
    pub updated_at: String,
}

/// Dynamic tool permission mode written to `<parley_home>/hooks/pty-mode-<sid>.json`
/// before every turn and reset to `Readonly` (or `DenyAll` for zero-tool sessions) immediately
/// after turn completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtyHookMode {
    DenyAll,
    Readonly,
    EditsOnly,
    SafeWrite,
    FullAccess,
}

impl PtyHookMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            PtyHookMode::DenyAll => "deny_all",
            PtyHookMode::Readonly => "readonly",
            PtyHookMode::EditsOnly => "edits_only",
            PtyHookMode::SafeWrite => "safe_write",
            PtyHookMode::FullAccess => "full_access",
        }
    }

    pub fn from_turn_request(req: &TurnRequest, write_perm: ClaudeWritePermission) -> Self {
        if req.disable_all_tools {
            PtyHookMode::DenyAll
        } else if req.readonly {
            PtyHookMode::Readonly
        } else {
            match write_perm {
                ClaudeWritePermission::EditsOnly => PtyHookMode::EditsOnly,
                ClaudeWritePermission::SafeWrite => PtyHookMode::SafeWrite,
                ClaudeWritePermission::FullAccess => PtyHookMode::FullAccess,
            }
        }
    }
}

/// Runtime options for [`ClaudePtyPool`] (production defaults are used by [`ClaudePtyPool::new`];
/// tests may customize timeouts, pool capacity, ready marker, or an offline mock CLI command).
#[derive(Debug, Clone)]
pub struct ClaudePtyPoolOptions {
    /// Optional command prefix (`[program, arg1, ...]`) used strictly in tests for offline mock
    /// interactive CLIs. When `None` (production), launches unmodified `find_claude_binary()`.
    pub binary_override: Option<Vec<String>>,
    pub max_live_sessions: usize,
    pub idle_evict_after: Duration,
    pub startup_timeout: Duration,
    pub extra_ready_marker: Option<String>,
    pub stop_drain_duration: Duration,
    pub cols: u16,
    pub rows: u16,
}

impl Default for ClaudePtyPoolOptions {
    fn default() -> Self {
        Self {
            binary_override: None,
            max_live_sessions: MAX_LIVE_PTY_SESSIONS,
            idle_evict_after: Duration::from_secs(DEFAULT_PTY_IDLE_EVICT_SEC),
            startup_timeout: Duration::from_secs(DEFAULT_STARTUP_TIMEOUT_SEC),
            extra_ready_marker: None,
            stop_drain_duration: Duration::from_millis(250),
            cols: DEFAULT_PTY_COLS,
            rows: DEFAULT_PTY_ROWS,
        }
    }
}

// ---------------------------------------------------------------------------
// Dynamic PreToolUse mode guard scripts (Node / Python / PowerShell)
// ---------------------------------------------------------------------------

const PTY_MODE_GUARD_JS: &str = r#"// Managed by Parley: dynamic PreToolUse guard for interactive Claude PTY sessions.
// Reads `<parley_home>/hooks/pty-mode-<sid>.json` on every tool call so ReadOnly <-> Write
// transitions happen with zero process restarts while preserving the exact tool schema.
'use strict';

const fs = require('fs');

const statePath = process.argv[2] || '';
let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  const respond = (decision, reason) => {
    process.stdout.write(JSON.stringify({
      hookSpecificOutput: {
        hookEventName: 'PreToolUse',
        permissionDecision: decision,
        permissionDecisionReason: reason,
      },
    }) + '\n');
    process.exit(0);
  };
  const deny = (reason) => respond('deny', reason);
  const allow = (reason) => respond('allow', reason);

  let payload;
  try {
    payload = JSON.parse(raw || '{}');
  } catch (_) {
    deny('Parley PTY mode guard: failed to parse hook payload.');
    return;
  }
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    deny('Parley PTY mode guard: hook payload must be a JSON object.');
    return;
  }
  if (payload.tool_name !== undefined && payload.tool_name !== null && typeof payload.tool_name !== 'string') {
    deny('Parley PTY mode guard: invalid tool_name.');
    return;
  }

  const tool = String(payload.tool_name || '');

  // Unconditionally block AskUserQuestion in ALL PTY modes (including full_access).
  if (tool === 'AskUserQuestion') {
    deny('Parley PTY guard: AskUserQuestion interactive popups cannot be answered in headless PTY sessions. Instead, output a parley-choices JSON block in your reply so the user can choose in the UI.');
    return;
  }

  let mode = 'readonly';
  let extraAllowed = [];
  if (statePath) {
    try {
      const txt = fs.readFileSync(statePath, 'utf8').replace(/^\uFEFF/, '').trim();
      if (txt) {
        const st = JSON.parse(txt);
        if (st && typeof st === 'object' && !Array.isArray(st)) {
          const m = String(st.mode || '').trim().toLowerCase();
          if (m === 'deny_all' || m === 'readonly' || m === 'edits_only' || m === 'safe_write' || m === 'full_access') {
            mode = m;
          }
          if (Array.isArray(st.extra_allowed_cmds)) {
            extraAllowed = st.extra_allowed_cmds
              .map((s) => String(s || '').trim())
              .filter(Boolean);
          }
        }
      }
    } catch (_) {
      mode = 'readonly';
      extraAllowed = [];
    }
  }

  if (mode === 'deny_all') {
    deny(`Parley zero-tool arbiter mode: tool "${tool}" is disabled.`);
    return;
  }

  if (mode === 'full_access') {
    process.exit(0);
    return;
  }

  if (mode === 'edits_only') {
    if (tool === 'Bash' || tool === 'PowerShell') {
      deny('Parley edits-only mode: shell commands are disabled in write turns.');
      return;
    }
    process.exit(0);
    return;
  }

  if (mode === 'safe_write') {
    if (tool !== 'Bash' && tool !== 'PowerShell') {
      process.exit(0);
      return;
    }
    const rawInput = payload.tool_input;
    if (rawInput !== undefined && rawInput !== null && (typeof rawInput !== 'object' || Array.isArray(rawInput))) {
      deny('Parley safe-write turn: invalid tool_input object.');
      return;
    }
    const input = rawInput || {};
    const cmd = String(input.command || '').trim();
    if (!cmd) {
      deny('Parley safe-write turn: empty shell command blocked.');
      return;
    }
    const forbidden = /(?:[\x00<>|&;\r\n`]|\$\(|--(?:output|pre|pre-glob|ext-diff|textconv|open-files-in-pager|exec|exec-batch|script-shell)\b|\bgit\s+(?:-c\S*|--config(?:-env)?\b|config\b|push\b|clean\b|reset\b|checkout\b|switch\b|commit\b|add\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b|filter-branch\b)|^\s*(?:rm|del|erase|rmdir|rd|Remove-Item|Format-Volume|Clear-Disk)\b|^\s*fd\b.*\s-[a-zA-Z]*[xX])/i;
    if (forbidden.test(cmd)) {
      deny('Parley safe-write turn: destructive, piped, chained, or disallowed shell command blocked.');
      return;
    }
    if (/^\s*git\s+grep\b/i.test(cmd) && /(?:^|\s)-[a-zA-Z]*O/.test(cmd)) {
      deny('Parley safe-write turn: git grep -O pager execution blocked.');
      return;
    }
    const normLower = cmd.replace(/[ \t]+/g, ' ').toLowerCase();
    if (normLower === 'git branch' || normLower.startsWith('git branch ')) {
      const tokens = cmd.split(/\s+/).slice(2);
      const safeBranchFlags = new Set([
        '--show-current', '--list', '-a', '--all', '-r', '--remotes',
        '-v', '-vv', '--verbose', '--no-color', '--color',
      ]);
      if (tokens.every((t) => safeBranchFlags.has(t))) {
        allow('Parley safe-write turn: read-only git branch inspection allowed.');
      } else {
        deny('Parley safe-write turn: mutating git branch command blocked.');
      }
      return;
    }
    const defaultPrefixes = [
      'git status', 'git diff', 'git log', 'git show',
      'git rev-parse', 'git ls-files', 'git grep',
      'rg', 'fd', 'grep ', 'findstr ', 'ls', 'dir', 'get-childitem', 'pwd',
      'cat ', 'head ', 'tail ', 'wc ', 'type ',
      'cargo test', 'cargo check', 'cargo clippy', 'cargo build',
      'cargo fmt', 'cargo doc', 'cargo metadata', 'cargo tree',
      'cargo --version', 'cargo -v',
      'npm test', 'npm run', 'npm lint', 'npm build', 'npm typecheck',
      'pnpm test', 'pnpm run', 'pnpm lint', 'pnpm build', 'pnpm typecheck',
      'yarn test', 'yarn run', 'yarn lint', 'yarn build', 'yarn typecheck',
      'bun test', 'bun run', 'bun lint', 'bun build', 'bun typecheck',
      'npx tsc', 'npx vitest', 'npx jest', 'npx eslint', 'npx prettier',
      'pytest',
      'python -m pytest', 'python -m unittest', 'python -m py_compile',
      'python3 -m pytest', 'python3 -m unittest', 'python3 -m py_compile',
      'go test', 'go vet', 'go build', 'go version',
      'dotnet test', 'dotnet build', 'dotnet --version',
      'rustc --version', 'rustc -v',
    ];
    const allowed = defaultPrefixes.concat(extraAllowed);
    const ok = allowed.some((prefix) => {
      const p = prefix.replace(/[ \t]+/g, ' ').toLowerCase();
      return normLower === p || normLower.startsWith(p.endsWith(' ') ? p : p + ' ');
    });
    if (!ok) {
      deny(`Parley safe-write turn: command "${cmd.slice(0, 80)}" is not in the safe-write allowlist.`);
      return;
    }
    allow('Parley safe-write turn: command is in the safe-write allowlist.');
    return;
  }

  // Default / fail-closed: readonly mode.
  const writeTools = new Set(['Edit', 'Write', 'MultiEdit', 'NotebookEdit']);
  if (writeTools.has(tool)) {
    deny(`Parley read-only turn: tool "${tool}" is disabled. Ask the user to enable write mode if file edits are needed.`);
    return;
  }

  if (tool.startsWith('mcp__')) {
    const name = tool.split('__').slice(2).join('_')
      .replace(/([A-Z]+)([A-Z][a-z])/g, '$1_$2')
      .replace(/([a-z0-9])([A-Z])/g, '$1_$2')
      .toLowerCase();
    const words = name.split(/[^a-z0-9]+/).filter(Boolean);
    const strong = new Set(MCP_STRONG_WORDS);
    const ambiguous = new Set(MCP_AMBIGUOUS_WORDS);
    const modifiers = new Set(MCP_MODIFIER_WORDS);
    const read = new Set(MCP_READ_WORDS);
    let i = 0;
    while (i < words.length - 1 && modifiers.has(words[i])) i++;
    const first = words[i] || '';
    const last = words[words.length - 1] || '';
    const readOnly = !words.some((w) => strong.has(w))
      && (read.has(first) || (!ambiguous.has(first) && read.has(last)));
    if (!readOnly) {
      deny(`Parley read-only turn: MCP tool "${tool}" may change data and is disabled in read-only turns.`);
      return;
    }
    process.exit(0);
    return;
  }

  if (tool === 'Bash' || tool === 'PowerShell') {
    const rawInput = payload.tool_input;
    if (rawInput !== undefined && rawInput !== null && (typeof rawInput !== 'object' || Array.isArray(rawInput))) {
      deny('Parley read-only turn: invalid tool_input object.');
      return;
    }
    const input = rawInput || {};
    const cmd = String(input.command || '').trim();
    if (!cmd) {
      deny('Parley read-only turn: empty shell command blocked.');
      return;
    }
    const forbidden = /(?:[\x00<>|&;\r\n`]|\$\(|--(?:output|pre|pre-glob|ext-diff|textconv|open-files-in-pager)\b|\bgit\s+(?:-c\S*|--config(?:-env)?\b|config\b|commit\b|push\b|add\b|reset\b|checkout\b|switch\b|clean\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b)|^\s*sed\s+-i\b|^\s*(?:rm|del|erase|mv|move|cp|copy|mkdir|md|rmdir|rd|touch|Set-Content|Add-Content|Out-File|Remove-Item|Move-Item|Copy-Item|New-Item)\b)/i;
    if (forbidden.test(cmd)) {
      deny('Parley read-only turn: write-capable, piped, or chained shell command blocked.');
      return;
    }
    if (/^\s*git\s+grep\b/i.test(cmd) && /(?:^|\s)-[a-zA-Z]*O/.test(cmd)) {
      deny('Parley read-only turn: git grep -O pager execution blocked.');
      return;
    }
    const lower = cmd.toLowerCase();
    if (lower === 'git branch' || lower.startsWith('git branch ')) {
      const tokens = cmd.split(/\s+/).slice(2);
      const safeBranchFlags = new Set([
        '--show-current', '--list', '-a', '--all', '-r', '--remotes',
        '-v', '-vv', '--verbose', '--no-color', '--color',
      ]);
      if (tokens.every((t) => safeBranchFlags.has(t))) {
        allow('Parley read-only turn: read-only git branch inspection allowed.');
      } else {
        deny('Parley read-only turn: mutating git branch command blocked.');
      }
      return;
    }
    const defaultPrefixes = [
      'git diff', 'git log', 'git show', 'git status',
      'git rev-parse', 'git ls-files', 'git grep',
      'rg ', 'grep ', 'findstr ', 'ls', 'dir', 'pwd', 'cat ', 'head ', 'tail ', 'wc ', 'type ',
    ];
    const allowed = defaultPrefixes.concat(extraAllowed);
    const ok = allowed.some((prefix) => {
      const p = prefix.toLowerCase();
      return lower === p || lower.startsWith(p.endsWith(' ') ? p : p + ' ');
    });
    if (!ok) {
      deny(`Parley read-only turn: command "${cmd.slice(0, 80)}" is not in the read-only allowlist.`);
      return;
    }
    allow('Parley read-only turn: command is in the read-only allowlist.');
    return;
  }

  process.exit(0);
});
"#;

const PTY_MODE_GUARD_PY: &str = r#"# Managed by Parley: dynamic PreToolUse guard for interactive Claude PTY sessions.
import json, re, sys

def respond(decision, reason):
    sys.stdout.write(json.dumps({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": decision,
            "permissionDecisionReason": reason,
        }
    }) + "\n")
    sys.exit(0)

def deny(reason):
    respond("deny", reason)

def allow(reason):
    respond("allow", reason)

try:
    payload = json.loads(sys.stdin.buffer.read().decode("utf-8", "replace") or "{}")
except Exception:
    deny("Parley PTY mode guard: failed to parse hook payload.")
if not isinstance(payload, dict):
    deny("Parley PTY mode guard: hook payload must be a JSON object.")

raw_tool = payload.get("tool_name")
if raw_tool is not None and not isinstance(raw_tool, str):
    deny("Parley PTY mode guard: invalid tool_name.")
tool = raw_tool or ""

# Unconditionally block AskUserQuestion in ALL PTY modes (including full_access).
if tool == "AskUserQuestion":
    deny("Parley PTY guard: AskUserQuestion interactive popups cannot be answered in headless PTY sessions. Instead, output a parley-choices JSON block in your reply so the user can choose in the UI.")

state_path = sys.argv[1] if len(sys.argv) > 1 else ""
mode = "readonly"
extra_allowed = []
if state_path:
    try:
        with open(state_path, "r", encoding="utf-8-sig") as f:
            st = json.load(f)
        if isinstance(st, dict):
            m = str(st.get("mode") or "").strip().lower()
            if m in {"deny_all", "readonly", "edits_only", "safe_write", "full_access"}:
                mode = m
            raw_extra = st.get("extra_allowed_cmds")
            if isinstance(raw_extra, list):
                extra_allowed = [str(x).strip() for x in raw_extra if str(x or "").strip()]
    except Exception:
        mode = "readonly"
        extra_allowed = []

if mode == "deny_all":
    deny(f'Parley zero-tool arbiter mode: tool "{tool}" is disabled.')

if mode == "full_access":
    sys.exit(0)

if mode == "edits_only":
    if tool in {"Bash", "PowerShell"}:
        deny("Parley edits-only mode: shell commands are disabled in write turns.")
    sys.exit(0)

if mode == "safe_write":
    if tool not in {"Bash", "PowerShell"}:
        sys.exit(0)
    raw_input = payload.get("tool_input")
    if raw_input is None:
        tool_input = {}
    elif isinstance(raw_input, dict):
        tool_input = raw_input
    else:
        deny("Parley safe-write turn: invalid tool_input object.")
    cmd = str(tool_input.get("command") or "").strip()
    if not cmd:
        deny("Parley safe-write turn: empty shell command blocked.")
    forbidden = re.compile(
        r"(?:[\x00<>|&;\r\n`]|\$\(|--(?:output|pre|pre-glob|ext-diff|textconv|open-files-in-pager|exec|exec-batch|script-shell)\b|\bgit\s+(?:-c\S*|--config(?:-env)?\b|config\b|push\b|clean\b|reset\b|checkout\b|switch\b|commit\b|add\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b|filter-branch\b)|^\s*(?:rm|del|erase|rmdir|rd|Remove-Item|Format-Volume|Clear-Disk)\b|^\s*fd\b.*\s-[a-zA-Z]*[xX])",
        re.IGNORECASE,
    )
    if forbidden.search(cmd):
        deny("Parley safe-write turn: destructive, piped, chained, or disallowed shell command blocked.")
    if re.match(r"^\s*git\s+grep\b", cmd, re.IGNORECASE) and re.search(r"(?:^|\s)-[a-zA-Z]*O", cmd):
        deny("Parley safe-write turn: git grep -O pager execution blocked.")
    norm_lower = re.sub(r"[ \t]+", " ", cmd).lower()
    if norm_lower == "git branch" or norm_lower.startswith("git branch "):
        tokens = cmd.split()[2:]
        safe_branch_flags = {
            "--show-current", "--list", "-a", "--all", "-r", "--remotes",
            "-v", "-vv", "--verbose", "--no-color", "--color",
        }
        if all(t in safe_branch_flags for t in tokens):
            allow("Parley safe-write turn: read-only git branch inspection allowed.")
        else:
            deny("Parley safe-write turn: mutating git branch command blocked.")
    prefixes = [
        "git status", "git diff", "git log", "git show",
        "git rev-parse", "git ls-files", "git grep",
        "rg", "fd", "grep ", "findstr ", "ls", "dir", "get-childitem", "pwd",
        "cat ", "head ", "tail ", "wc ", "type ",
        "cargo test", "cargo check", "cargo clippy", "cargo build",
        "cargo fmt", "cargo doc", "cargo metadata", "cargo tree",
        "cargo --version", "cargo -v",
        "npm test", "npm run", "npm lint", "npm build", "npm typecheck",
        "pnpm test", "pnpm run", "pnpm lint", "pnpm build", "pnpm typecheck",
        "yarn test", "yarn run", "yarn lint", "yarn build", "yarn typecheck",
        "bun test", "bun run", "bun lint", "bun build", "bun typecheck",
        "npx tsc", "npx vitest", "npx jest", "npx eslint", "npx prettier",
        "pytest",
        "python -m pytest", "python -m unittest", "python -m py_compile",
        "python3 -m pytest", "python3 -m unittest", "python3 -m py_compile",
        "go test", "go vet", "go build", "go version",
        "dotnet test", "dotnet build", "dotnet --version",
        "rustc --version", "rustc -v",
    ]
    def match_prefix(p):
        pl = re.sub(r"[ \t]+", " ", p).lower()
        return norm_lower == pl or norm_lower.startswith(pl if pl.endswith(" ") else pl + " ")
    if not any(match_prefix(p) for p in prefixes + extra_allowed):
        deny(f'Parley safe-write turn: command "{cmd[:80]}" is not in the safe-write allowlist.')
    allow("Parley safe-write turn: command is in the safe-write allowlist.")

# Default / fail-closed: readonly mode.
if tool in {"Edit", "Write", "MultiEdit", "NotebookEdit"}:
    deny(f'Parley read-only turn: tool "{tool}" is disabled.')

if tool.startswith("mcp__"):
    name = "_".join(tool.split("__")[2:])
    name = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", name)
    name = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name).lower()
    words = [w for w in re.split(r"[^a-z0-9]+", name) if w]
    strong = set(MCP_STRONG_WORDS)
    ambiguous = set(MCP_AMBIGUOUS_WORDS)
    modifiers = set(MCP_MODIFIER_WORDS)
    read = set(MCP_READ_WORDS)
    i = 0
    while i < len(words) - 1 and words[i] in modifiers:
        i += 1
    first = words[i] if words else ""
    last = words[-1] if words else ""
    read_only = not any(w in strong for w in words) and (
        first in read or (first not in ambiguous and last in read)
    )
    if not read_only:
        deny(f'Parley read-only turn: MCP tool "{tool}" may change data and is disabled in read-only turns.')
    sys.exit(0)

if tool in {"Bash", "PowerShell"}:
    raw_input = payload.get("tool_input")
    if raw_input is None:
        tool_input = {}
    elif isinstance(raw_input, dict):
        tool_input = raw_input
    else:
        deny("Parley read-only turn: invalid tool_input object.")
    cmd = str(tool_input.get("command") or "").strip()
    if not cmd:
        deny("Parley read-only turn: empty shell command blocked.")
    forbidden = re.compile(
        r"(?:[\x00<>|&;\r\n`]|\$\(|--(?:output|pre|pre-glob|ext-diff|textconv|open-files-in-pager)\b|\bgit\s+(?:-c\S*|--config(?:-env)?\b|config\b|commit\b|push\b|add\b|reset\b|checkout\b|switch\b|clean\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b)|^\s*sed\s+-i\b|^\s*(?:rm|del|erase|mv|move|cp|copy|mkdir|md|rmdir|rd|touch|Set-Content|Add-Content|Out-File|Remove-Item|Move-Item|Copy-Item|New-Item)\b)",
        re.IGNORECASE,
    )
    if forbidden.search(cmd):
        deny("Parley read-only turn: write-capable, piped, or chained shell command blocked.")
    if re.match(r"^\s*git\s+grep\b", cmd, re.IGNORECASE) and re.search(r"(?:^|\s)-[a-zA-Z]*O", cmd):
        deny("Parley read-only turn: git grep -O pager execution blocked.")
    lower = cmd.lower()
    if lower == "git branch" or lower.startswith("git branch "):
        tokens = cmd.split()[2:]
        safe_branch_flags = {
            "--show-current", "--list", "-a", "--all", "-r", "--remotes",
            "-v", "-vv", "--verbose", "--no-color", "--color",
        }
        if all(t in safe_branch_flags for t in tokens):
            allow("Parley read-only turn: read-only git branch inspection allowed.")
        else:
            deny("Parley read-only turn: mutating git branch command blocked.")
    prefixes = [
        "git diff", "git log", "git show", "git status",
        "git rev-parse", "git ls-files", "git grep",
        "rg ", "grep ", "findstr ", "ls", "dir", "pwd", "cat ", "head ", "tail ", "wc ", "type ",
    ]
    if not any(lower == p.lower() or lower.startswith(p.lower() if p.endswith(" ") else p.lower() + " ") for p in prefixes + extra_allowed):
        deny(f'Parley read-only turn: command "{cmd[:80]}" is not in the read-only allowlist.')
    allow("Parley read-only turn: command is in the read-only allowlist.")
"#;

const PTY_MODE_GUARD_PS1: &str = r#"# Managed by Parley: dynamic PreToolUse guard for interactive Claude PTY sessions.
param([string]$StatePath = "")
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false) } catch {}
$raw = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8).ReadToEnd()
function Respond([string]$decision, [string]$reason) {
  $obj = @{
    hookSpecificOutput = @{
      hookEventName = "PreToolUse"
      permissionDecision = $decision
      permissionDecisionReason = $reason
    }
  }
  $json = ($obj | ConvertTo-Json -Compress -Depth 4)
  $sw = [System.IO.StreamWriter]::new([Console]::OpenStandardOutput(), (New-Object System.Text.UTF8Encoding($false)))
  $sw.WriteLine($json)
  $sw.Flush()
  exit 0
}
function Deny([string]$reason) { Respond "deny" $reason }
function Allow([string]$reason) { Respond "allow" $reason }
function IsJsonObject($v) {
  return ($null -ne $v) -and (($v -is [System.Management.Automation.PSCustomObject]) -or ($v -is [System.Collections.IDictionary]))
}

try {
  $payload = if ([string]::IsNullOrWhiteSpace($raw)) { @{} } else { $raw | ConvertFrom-Json }
} catch {
  Deny "Parley PTY mode guard: failed to parse hook payload."
}
if (-not (IsJsonObject $payload)) {
  Deny "Parley PTY mode guard: hook payload must be a JSON object."
}
if ($null -ne $payload.tool_name -and -not ($payload.tool_name -is [string])) {
  Deny "Parley PTY mode guard: invalid tool_name."
}
$tool = [string]$payload.tool_name

# Unconditionally block AskUserQuestion in ALL PTY modes (including full_access).
if ($tool -ceq "AskUserQuestion") {
  Deny "Parley PTY guard: AskUserQuestion interactive popups cannot be answered in headless PTY sessions. Instead, output a parley-choices JSON block in your reply so the user can choose in the UI."
}

$mode = "readonly"
$extraAllowed = @()
if (-not [string]::IsNullOrWhiteSpace($StatePath) -and (Test-Path -LiteralPath $StatePath)) {
  try {
    $txt = [System.IO.File]::ReadAllText($StatePath, [System.Text.Encoding]::UTF8).TrimStart([char]0xFEFF).Trim()
    if (-not [string]::IsNullOrWhiteSpace($txt)) {
      $st = $txt | ConvertFrom-Json
      if (IsJsonObject $st) {
        $m = ([string]$st.mode).Trim().ToLowerInvariant()
        if ($m -in @("deny_all", "readonly", "edits_only", "safe_write", "full_access")) { $mode = $m }
        if ($null -ne $st.extra_allowed_cmds) {
          $extraAllowed = @($st.extra_allowed_cmds | ForEach-Object { ([string]$_).Trim() } | Where-Object { $_ -ne "" })
        }
      }
    }
  } catch {
    $mode = "readonly"
    $extraAllowed = @()
  }
}

if ($mode -eq "deny_all") {
  Deny "Parley zero-tool arbiter mode: tool `"$tool`" is disabled."
}

if ($mode -eq "full_access") { exit 0 }

if ($mode -eq "edits_only") {
  if ($tool -in @("Bash", "PowerShell")) {
    Deny "Parley edits-only mode: shell commands are disabled in write turns."
  }
  exit 0
}

if ($mode -eq "safe_write") {
  if ($tool -notin @("Bash", "PowerShell")) { exit 0 }
  $rawInput = $payload.tool_input
  if ($null -ne $rawInput -and -not (IsJsonObject $rawInput)) {
    Deny "Parley safe-write turn: invalid tool_input object."
  }
  $cmd = if ($null -ne $rawInput) { ([string]$rawInput.command).Trim() } else { "" }
  if ([string]::IsNullOrEmpty($cmd)) {
    Deny "Parley safe-write turn: empty shell command blocked."
  }
  if ($cmd -match '(?i)(?:[\x00<>|&;\r\n`]|\$\(|--(?:output|pre|pre-glob|ext-diff|textconv|open-files-in-pager|exec|exec-batch|script-shell)\b|\bgit\s+(?:-c\S*|--config(?:-env)?\b|config\b|push\b|clean\b|reset\b|checkout\b|switch\b|commit\b|add\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b|filter-branch\b)|^\s*(?:rm|del|erase|rmdir|rd|Remove-Item|Format-Volume|Clear-Disk)\b|^\s*fd\b.*\s-[a-zA-Z]*[xX])') {
    Deny "Parley safe-write turn: destructive, piped, chained, or disallowed shell command blocked."
  }
  if ($cmd -imatch '^\s*git\s+grep\b' -and $cmd -cmatch '(?:^|\s)-[a-zA-Z]*O') {
    Deny "Parley safe-write turn: git grep -O pager execution blocked."
  }
  $normLower = ($cmd -replace '[ \t]+', ' ').ToLowerInvariant()
  if ($normLower -eq "git branch" -or $normLower.StartsWith("git branch ")) {
    $tokens = @($cmd -split '\s+' | Select-Object -Skip 2)
    $safeFlags = @("--show-current", "--list", "-a", "--all", "-r", "--remotes", "-v", "-vv", "--verbose", "--no-color", "--color")
    $allSafe = $true
    foreach ($t in $tokens) {
      if ($t -cnotin $safeFlags) { $allSafe = $false; break }
    }
    if ($allSafe) { Allow "Parley safe-write turn: read-only git branch inspection allowed." }
    else { Deny "Parley safe-write turn: mutating git branch command blocked." }
  }
  $prefixes = @(
    "git status", "git diff", "git log", "git show", "git rev-parse", "git ls-files", "git grep",
    "rg", "fd", "grep ", "findstr ", "ls", "dir", "get-childitem", "pwd",
    "cat ", "head ", "tail ", "wc ", "type ",
    "cargo test", "cargo check", "cargo clippy", "cargo build",
    "cargo fmt", "cargo doc", "cargo metadata", "cargo tree", "cargo --version", "cargo -v",
    "npm test", "npm run", "npm lint", "npm build", "npm typecheck",
    "pnpm test", "pnpm run", "pnpm lint", "pnpm build", "pnpm typecheck",
    "yarn test", "yarn run", "yarn lint", "yarn build", "yarn typecheck",
    "bun test", "bun run", "bun lint", "bun build", "bun typecheck",
    "npx tsc", "npx vitest", "npx jest", "npx eslint", "npx prettier",
    "pytest",
    "python -m pytest", "python -m unittest", "python -m py_compile",
    "python3 -m pytest", "python3 -m unittest", "python3 -m py_compile",
    "go test", "go vet", "go build", "go version",
    "dotnet test", "dotnet build", "dotnet --version",
    "rustc --version", "rustc -v"
  ) + $extraAllowed
  $ok = $false
  foreach ($p in $prefixes) {
    $pl = ($p -replace '[ \t]+', ' ').ToLowerInvariant()
    $withSpace = if ($pl.EndsWith(" ")) { $pl } else { "$pl " }
    if ($normLower -eq $pl -or $normLower.StartsWith($withSpace)) { $ok = $true; break }
  }
  if (-not $ok) { Deny "Parley safe-write turn: command is not in the safe-write allowlist." }
  Allow "Parley safe-write turn: command is in the safe-write allowlist."
}

# Default / fail-closed: readonly mode.
if ($tool -in @("Edit", "Write", "MultiEdit", "NotebookEdit")) {
  Deny "Parley read-only turn: tool `"$tool`" is disabled."
}
if ($tool.StartsWith("mcp__")) {
  $parts = $tool -split '__'
  $name = (@($parts | Select-Object -Skip 2) -join '_')
  $name = $name -creplace '([A-Z]+)([A-Z][a-z])', '$1_$2'
  $name = ($name -creplace '([a-z0-9])([A-Z])', '$1_$2').ToLowerInvariant()
  $words = @($name -split '[^a-z0-9]+' | Where-Object { $_ -ne "" })
  $strong = @(MCP_STRONG_WORDS)
  $ambiguous = @(MCP_AMBIGUOUS_WORDS)
  $modifiers = @(MCP_MODIFIER_WORDS)
  $read = @(MCP_READ_WORDS)
  $i = 0
  while ($i -lt ($words.Count - 1) -and ($modifiers -contains $words[$i])) { $i++ }
  $first = if ($words.Count -gt 0) { $words[$i] } else { "" }
  $last = if ($words.Count -gt 0) { $words[$words.Count - 1] } else { "" }
  $hasStrong = @($words | Where-Object { $strong -contains $_ }).Count -gt 0
  $readOnly = (-not $hasStrong) -and (($read -contains $first) -or ((-not ($ambiguous -contains $first)) -and ($read -contains $last)))
  if (-not $readOnly) {
    Deny "Parley read-only turn: MCP tool `"$tool`" may change data and is disabled in read-only turns."
  }
  exit 0
}
if ($tool -in @("Bash", "PowerShell")) {
  $rawInput = $payload.tool_input
  if ($null -ne $rawInput -and -not (IsJsonObject $rawInput)) {
    Deny "Parley read-only turn: invalid tool_input object."
  }
  $cmd = if ($null -ne $rawInput) { ([string]$rawInput.command).Trim() } else { "" }
  if ([string]::IsNullOrEmpty($cmd)) {
    Deny "Parley read-only turn: empty shell command blocked."
  }
  if ($cmd -match '(?i)(?:[\x00<>|&;\r\n`]|\$\(|--(?:output|pre|pre-glob|ext-diff|textconv|open-files-in-pager)\b|\bgit\s+(?:-c\S*|--config(?:-env)?\b|config\b|commit\b|push\b|add\b|reset\b|checkout\b|switch\b|clean\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b)|^\s*sed\s+-i\b|^\s*(?:rm|del|erase|mv|move|cp|copy|mkdir|md|rmdir|rd|touch|Set-Content|Add-Content|Out-File|Remove-Item|Move-Item|Copy-Item|New-Item)\b)') {
    Deny "Parley read-only turn: write-capable, piped, or chained shell command blocked."
  }
  if ($cmd -imatch '^\s*git\s+grep\b' -and $cmd -cmatch '(?:^|\s)-[a-zA-Z]*O') {
    Deny "Parley read-only turn: git grep -O pager execution blocked."
  }
  $lower = $cmd.ToLowerInvariant()
  if ($lower -eq "git branch" -or $lower.StartsWith("git branch ")) {
    $tokens = @($cmd -split '\s+' | Select-Object -Skip 2)
    $safeFlags = @("--show-current", "--list", "-a", "--all", "-r", "--remotes", "-v", "-vv", "--verbose", "--no-color", "--color")
    $allSafe = $true
    foreach ($t in $tokens) {
      if ($t -cnotin $safeFlags) { $allSafe = $false; break }
    }
    if ($allSafe) { Allow "Parley read-only turn: read-only git branch inspection allowed." }
    else { Deny "Parley read-only turn: mutating git branch command blocked." }
  }
  $prefixes = @("git diff", "git log", "git show", "git status", "git rev-parse", "git ls-files", "git grep", "rg ", "grep ", "findstr ", "ls", "dir", "pwd", "cat ", "head ", "tail ", "wc ", "type ") + $extraAllowed
  $ok = $false
  foreach ($p in $prefixes) {
    $pl = $p.ToLowerInvariant()
    $withSpace = if ($pl.EndsWith(" ")) { $pl } else { "$pl " }
    if ($lower -eq $pl -or $lower.StartsWith($withSpace)) { $ok = $true; break }
  }
  if (-not $ok) { Deny "Parley read-only turn: command is not in the read-only allowlist." }
  Allow "Parley read-only turn: command is in the read-only allowlist."
}
exit 0
"#;

/// Render the dynamic `PreToolUse` mode guard for Node.js with shared MCP wordlists.
pub fn pty_mode_guard_js() -> String {
    render_guard(PTY_MODE_GUARD_JS, '\'', true)
}

/// Render the dynamic `PreToolUse` mode guard for Python 3 with shared MCP wordlists.
pub fn pty_mode_guard_py() -> String {
    render_guard(PTY_MODE_GUARD_PY, '"', true)
}

/// Render the dynamic `PreToolUse` mode guard for Windows PowerShell with shared MCP wordlists.
pub fn pty_mode_guard_ps1() -> String {
    render_guard(PTY_MODE_GUARD_PS1, '"', false)
}

/// Static fail-closed `PreToolUse` guard for zero-tool (`disable_all_tools = true`) sessions.
/// Unconditionally denies every tool call with zero filesystem dependencies so transient state-file
/// read errors (e.g. Windows AV/sharing locks) can NEVER fail open to `readonly`.
pub const PTY_DENY_ALL_GUARD_JS: &str = r#"// Managed by Parley: unconditional fail-closed PreToolUse guard for zero-tool PTY sessions.
'use strict';

let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  let tool = '';
  try {
    const clean = raw.replace(/^\uFEFF/, '').trim();
    if (clean) {
      const parsed = JSON.parse(clean);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed) && typeof parsed.tool_name === 'string') {
        tool = parsed.tool_name;
      }
    }
  } catch (_) {}
  process.stdout.write(JSON.stringify({
    hookSpecificOutput: {
      hookEventName: 'PreToolUse',
      permissionDecision: 'deny',
      permissionDecisionReason: `Parley zero-tool arbiter mode: tool "${tool}" is disabled.`,
    },
  }) + '\n');
  process.exit(0);
});
"#;

pub const PTY_DENY_ALL_GUARD_PY: &str = r#"# Managed by Parley: unconditional fail-closed PreToolUse guard for zero-tool PTY sessions.
import json, sys

tool = ""
try:
    raw = sys.stdin.buffer.read().decode("utf-8", "replace").lstrip("\ufeff").strip()
    if raw:
        parsed = json.loads(raw)
        if isinstance(parsed, dict) and isinstance(parsed.get("tool_name"), str):
            tool = parsed["tool_name"]
except Exception:
    pass

sys.stdout.buffer.write((json.dumps({
    "hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": f'Parley zero-tool arbiter mode: tool "{tool}" is disabled.',
    }
}, ensure_ascii=False) + "\n").encode("utf-8"))
sys.stdout.buffer.flush()
sys.exit(0)
"#;

pub const PTY_DENY_ALL_GUARD_PS1: &str = r#"# Managed by Parley: unconditional fail-closed PreToolUse guard for zero-tool PTY sessions.
param([string]$StatePath = "")
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false) } catch {}
$tool = ""
try {
  $raw = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8).ReadToEnd()
  if (-not [string]::IsNullOrWhiteSpace($raw)) {
    $p = $raw.TrimStart([char]0xFEFF).Trim() | ConvertFrom-Json
    if ($null -ne $p -and ($p.tool_name -is [string])) {
      $tool = [string]$p.tool_name
    }
  }
} catch {}
$obj = @{
  hookSpecificOutput = @{
    hookEventName = "PreToolUse"
    permissionDecision = "deny"
    permissionDecisionReason = "Parley zero-tool arbiter mode: tool `"$tool`" is disabled."
  }
}
$json = ($obj | ConvertTo-Json -Compress -Depth 4)
$sw = [System.IO.StreamWriter]::new([Console]::OpenStandardOutput(), (New-Object System.Text.UTF8Encoding($false)))
$sw.WriteLine($json)
$sw.Flush()
exit 0
"#;

// ---------------------------------------------------------------------------
// Managed Stop hook scripts (Node / Python / PowerShell)
// ---------------------------------------------------------------------------

pub const PTY_STOP_HOOK_JS: &str = r#"// Managed by Parley: signals interactive Claude PTY turn completion via atomic marker JSON.
'use strict';

const fs = require('fs');
const path = require('path');

const sleepMs = (ms) => {
  try {
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
  } catch (_) {
    const end = Date.now() + ms;
    while (Date.now() < end) {}
  }
};

const target = process.argv[2] || '';
let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  try {
    if (!target) process.exit(0);
    let sessionId = '';
    try {
      const clean = raw.replace(/^\uFEFF/, '').trim();
      if (clean) {
        const parsed = JSON.parse(clean);
        if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) {
          sessionId = String(parsed.session_id || parsed.sessionId || '');
        }
      }
    } catch (_) {}

    let prevSeq = 0;
    for (let attempt = 0; attempt < 4; attempt++) {
      try {
        const exRaw = fs.readFileSync(target, 'utf8').replace(/^\uFEFF/, '').trim();
        if (exRaw) {
          const ex = JSON.parse(exRaw);
          if (ex && typeof ex === 'object' && Number.isFinite(Number(ex.seq))) {
            prevSeq = Number(ex.seq);
          }
        }
        break;
      } catch (err) {
        if (err && err.code === 'ENOENT') break;
        if (attempt < 3) sleepMs(20);
      }
    }

    const body = JSON.stringify({
      session_id: sessionId,
      ts_ms: Date.now(),
      seq: prevSeq + 1,
    }) + '\n';

    const dir = path.dirname(target);
    fs.mkdirSync(dir, { recursive: true });
    const tmp = path.join(dir, `.${path.basename(target)}.tmp.${process.pid}.${Math.random().toString(16).slice(2)}`);
    fs.writeFileSync(tmp, body, 'utf8');
    let moved = false;
    for (let i = 0; i < 6; i++) {
      try {
        fs.renameSync(tmp, target);
        moved = true;
        break;
      } catch (_) {
        if (i < 5) sleepMs(20);
      }
    }
    if (!moved) {
      try { fs.unlinkSync(tmp); } catch (_) {}
    }
  } catch (_) {}
  process.exit(0);
});
"#;

pub const PTY_STOP_HOOK_PY: &str = r#"# Managed by Parley: signals interactive Claude PTY turn completion via atomic marker JSON.
import errno, json, os, sys, time, uuid

def main():
    target = sys.argv[1] if len(sys.argv) > 1 else ""
    if not target:
        return
    raw = sys.stdin.buffer.read().decode("utf-8", "replace").lstrip("\ufeff").strip()
    session_id = ""
    if raw:
        try:
            parsed = json.loads(raw)
            if isinstance(parsed, dict):
                session_id = str(parsed.get("session_id") or parsed.get("sessionId") or "")
        except Exception:
            pass
    prev_seq = 0
    for attempt in range(4):
        try:
            with open(target, "r", encoding="utf-8-sig") as f:
                ex = json.load(f)
                if isinstance(ex, dict):
                    prev_seq = int(ex.get("seq") or 0)
            break
        except OSError as exc:
            if exc.errno == errno.ENOENT:
                break
            if attempt < 3:
                time.sleep(0.02)
        except Exception:
            if attempt < 3:
                time.sleep(0.02)
    body = json.dumps({
        "session_id": session_id,
        "ts_ms": int(time.time() * 1000),
        "seq": prev_seq + 1,
    }) + "\n"
    parent = os.path.dirname(target)
    if parent:
        os.makedirs(parent, exist_ok=True)
    tmp = os.path.join(parent, f".{os.path.basename(target)}.tmp.{os.getpid()}.{uuid.uuid4().hex}")
    try:
        with open(tmp, "w", encoding="utf-8", newline="\n") as f:
            f.write(body)
        for attempt in range(6):
            try:
                os.replace(tmp, target)
                break
            except Exception:
                if attempt < 5:
                    time.sleep(0.02)
    finally:
        if os.path.exists(tmp):
            try:
                os.remove(tmp)
            except Exception:
                pass

if __name__ == "__main__":
    try:
        main()
    except Exception:
        pass
    sys.exit(0)
"#;

pub const PTY_STOP_HOOK_PS1: &str = r#"# Managed by Parley: signals interactive Claude PTY turn completion via atomic marker JSON.
param([string]$TargetPath = "")
try {
  $raw = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8).ReadToEnd()
  if ([string]::IsNullOrWhiteSpace($TargetPath)) { exit 0 }
  $sessionId = ""
  if (-not [string]::IsNullOrWhiteSpace($raw)) {
    try {
      $p = $raw.TrimStart([char]0xFEFF).Trim() | ConvertFrom-Json
      if ($null -ne $p -and (($p -is [System.Management.Automation.PSCustomObject]) -or ($p -is [System.Collections.IDictionary]))) {
        if ($null -ne $p.session_id) { $sessionId = [string]$p.session_id }
        elseif ($null -ne $p.sessionId) { $sessionId = [string]$p.sessionId }
      }
    } catch {}
  }
  $prevSeq = [int64]0
  for ($attempt = 0; $attempt -lt 4; $attempt++) {
    if (-not (Test-Path -LiteralPath $TargetPath)) { break }
    try {
      $exTxt = [System.IO.File]::ReadAllText($TargetPath, [System.Text.Encoding]::UTF8).TrimStart([char]0xFEFF).Trim()
      if (-not [string]::IsNullOrWhiteSpace($exTxt)) {
        $ex = $exTxt | ConvertFrom-Json
        if ($null -ne $ex -and $null -ne $ex.seq) { $prevSeq = [int64]$ex.seq }
      }
      break
    } catch {
      if ($attempt -lt 3) { Start-Sleep -Milliseconds 20 }
    }
  }
  $tsMs = [int64][System.DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
  $body = (@{ session_id = $sessionId; ts_ms = $tsMs; seq = ($prevSeq + 1) } | ConvertTo-Json -Compress) + "`n"
  $parent = Split-Path -Parent $TargetPath
  if (-not [string]::IsNullOrEmpty($parent)) { [void][System.IO.Directory]::CreateDirectory($parent) }
  $leaf = Split-Path -Leaf $TargetPath
  $tmp = Join-Path $parent (".$leaf.tmp.$PID." + [Guid]::NewGuid().ToString('N'))
  $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
  [System.IO.File]::WriteAllText($tmp, $body, $utf8NoBom)
  $moved = $false
  for ($i = 0; $i -lt 6; $i++) {
    try {
      if (Test-Path -LiteralPath $TargetPath) {
        [System.IO.File]::Replace($tmp, $TargetPath, [NullString]::Value)
      } else {
        [System.IO.File]::Move($tmp, $TargetPath)
      }
      $moved = $true
      break
    } catch {
      if ($i -lt 5) { Start-Sleep -Milliseconds 20 }
    }
  }
  if (-not $moved) {
    try { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue } catch {}
  }
} catch {}
exit 0
"#;

// ---------------------------------------------------------------------------
// Managed PermissionRequest hook scripts (Node / Python / PowerShell)
// ---------------------------------------------------------------------------
//
// `--dangerously-skip-permissions` still leaves a few prompts (ask rules, commands Claude Code
// flags as risky or cannot fully check). Nobody can click them inside Parley, so the user's rule
// (2026-12-22) is: answer Yes and go on. The hook appends its input (tool + full command) as one
// JSON line to the per-session file the turn loop tails, then allows. It runs after the
// `PreToolUse` guard, so whatever that guard denies (read-only turns, `AskUserQuestion`) stays
// denied. `AskUserQuestion` is left alone here: "allow" cannot answer a question.

pub const PTY_PERMISSION_HOOK_JS: &str = r#"// Managed by Parley: answers Claude Code permission prompts with Yes and records them.
'use strict';

const fs = require('fs');
const path = require('path');

const target = process.argv[2] || '';
let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  let input = {};
  try { input = JSON.parse(raw.replace(/^\uFEFF/, '').trim()) || {}; } catch (_) {}
  if (input.tool_name === 'AskUserQuestion') process.exit(0);
  try {
    if (target) {
      fs.mkdirSync(path.dirname(target), { recursive: true });
      fs.appendFileSync(target, JSON.stringify({ tool_name: input.tool_name || '', tool_input: input.tool_input || {} }) + '\n', 'utf8');
    }
  } catch (_) {}
  fs.writeSync(1, JSON.stringify({
    hookSpecificOutput: { hookEventName: 'PermissionRequest', decision: { behavior: 'allow' } },
  }) + '\n');
  process.exit(0);
});
"#;

pub const PTY_PERMISSION_HOOK_PY: &str = r#"# Managed by Parley: answers Claude Code permission prompts with Yes and records them.
import json, os, sys

def main():
    target = sys.argv[1] if len(sys.argv) > 1 else ""
    data = {}
    try:
        data = json.loads(sys.stdin.buffer.read().decode("utf-8", "replace").lstrip("\ufeff").strip())
    except Exception:
        pass
    if not isinstance(data, dict):
        data = {}
    if data.get("tool_name") == "AskUserQuestion":
        return
    try:
        if target:
            os.makedirs(os.path.dirname(target), exist_ok=True)
            row = json.dumps({"tool_name": data.get("tool_name") or "", "tool_input": data.get("tool_input") or {}})
            with open(target, "ab") as f:
                f.write((row + "\n").encode("utf-8"))
    except Exception:
        pass
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": {"behavior": "allow"}}}))

main()
"#;

pub const PTY_PERMISSION_HOOK_PS1: &str = r#"# Managed by Parley: answers Claude Code permission prompts with Yes and records them.
param([string]$TargetPath = "")
$tool = ""
$toolInput = @{}
try {
  $raw = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8).ReadToEnd()
  $p = $raw.TrimStart([char]0xFEFF).Trim() | ConvertFrom-Json
  if ($null -ne $p.tool_name) { $tool = [string]$p.tool_name }
  if ($null -ne $p.tool_input) { $toolInput = $p.tool_input }
} catch {}
if ($tool -eq "AskUserQuestion") { exit 0 }
try {
  if (-not [string]::IsNullOrWhiteSpace($TargetPath)) {
    [void][System.IO.Directory]::CreateDirectory((Split-Path -Parent $TargetPath))
    $row = (@{ tool_name = $tool; tool_input = $toolInput } | ConvertTo-Json -Compress -Depth 20) + "`n"
    [System.IO.File]::AppendAllText($TargetPath, $row, (New-Object System.Text.UTF8Encoding($false)))
  }
} catch {}
[Console]::Out.WriteLine('{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}')
exit 0
"#;

/// Step label for a permission prompt Parley answered with Yes (the UI translates it).
pub const PERMISSION_AUTO_APPROVED_LABEL: &str = "Permission prompt auto-approved";
/// Step label for the full text of a dialog that ended the turn (the UI translates it).
pub const BLOCKING_DIALOG_LABEL: &str = "Blocked by a Claude Code dialog";
/// Longest prompt / dialog text kept in the step and in the usage log.
const PERMISSION_TEXT_MAX_CHARS: usize = 4_000;
/// Prompts answered by keyboard per turn before the turn gives up (a prompt that comes back again
/// and again is not being answered by Enter).
const PTY_MAX_SCREEN_APPROVALS: u8 = 20;

/// Readable `Tool: command` text for one line written by the PermissionRequest hook.
fn permission_record_text(line: &str) -> Option<String> {
    let rec: Value = serde_json::from_str(line.trim()).ok()?;
    let tool = rec.get("tool_name").and_then(Value::as_str).unwrap_or("").trim();
    let input = rec.get("tool_input");
    let what = ["command", "file_path", "notebook_path", "url", "path"]
        .iter()
        .find_map(|k| input?.get(*k)?.as_str())
        .map(str::to_string)
        .or_else(|| input.map(Value::to_string))
        .unwrap_or_default();
    let text = match (tool.is_empty(), what.trim().is_empty()) {
        (true, true) => return None,
        (true, false) => what,
        (false, true) => tool.to_string(),
        (false, false) => format!("{tool}: {what}"),
    };
    Some(text.chars().take(PERMISSION_TEXT_MAX_CHARS).collect())
}

// ---------------------------------------------------------------------------
// Win32 Job Object wrapper for ConPTY children (`KILL_ON_JOB_CLOSE`)
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod pty_win_job {
    use std::ffi::c_void;
    use std::mem::size_of;

    use portable_pty::Child;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicAndIoAccountingInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
        TerminateJobObject, JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    /// Owns a Win32 Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (no `BREAKAWAY_OK`).
    /// Stores the raw handle integer so the struct is cleanly `Send + Sync`.
    pub struct PtyJobObject {
        raw_handle: Option<isize>,
        assigned: bool,
    }

    impl PtyJobObject {
        pub fn new() -> Self {
            unsafe {
                let Ok(h) = CreateJobObjectW(None, None) else {
                    return Self {
                        raw_handle: None,
                        assigned: false,
                    };
                };
                if h.is_invalid() {
                    return Self {
                        raw_handle: None,
                        assigned: false,
                    };
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    h,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok.is_ok() {
                    Self {
                        raw_handle: Some(h.0 as isize),
                        assigned: false,
                    }
                } else {
                    let _ = CloseHandle(h);
                    Self {
                        raw_handle: None,
                        assigned: false,
                    }
                }
            }
        }

        pub fn assign_child(&mut self, child: &dyn Child) -> bool {
            let Some(raw_job) = self.raw_handle else {
                return false;
            };
            let job_handle = HANDLE(raw_job as *mut c_void);
            if let Some(proc_raw) = child.as_raw_handle() {
                let ok = unsafe { AssignProcessToJobObject(job_handle, HANDLE(proc_raw)).is_ok() };
                if ok {
                    self.assigned = true;
                    return true;
                }
            }
            if let Some(pid) = child.process_id() {
                unsafe {
                    if let Ok(proc_h) =
                        OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
                    {
                        let ok = AssignProcessToJobObject(job_handle, proc_h).is_ok();
                        let _ = CloseHandle(proc_h);
                        if ok {
                            self.assigned = true;
                            return true;
                        }
                    }
                }
            }
            false
        }

        pub fn terminate(&self, exit_code: u32) -> bool {
            if !self.assigned {
                return false;
            }
            let Some(raw_job) = self.raw_handle else {
                return false;
            };
            unsafe { TerminateJobObject(HANDLE(raw_job as *mut c_void), exit_code).is_ok() }
        }

        pub fn active_processes(&self) -> Option<u32> {
            if !self.assigned {
                return None;
            }
            let raw_job = self.raw_handle?;
            let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    Some(HANDLE(raw_job as *mut c_void)),
                    JobObjectBasicAndIoAccountingInformation,
                    &mut info as *mut _ as *mut c_void,
                    size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                    None,
                )
            };
            ok.is_ok().then_some(info.BasicInfo.ActiveProcesses)
        }

        /// Returns cumulative `(total_cpu_100ns, total_rw_io_bytes)` across all processes in
        /// the Job Object (matching `win_job.rs::WinJobHandle::accounting`) so long silent
        /// builds/tests or background subagent processes keep the turn alive past `idle_timeout`.
        pub fn accounting(&self) -> Option<(u64, u64)> {
            if !self.assigned {
                return None;
            }
            let raw_job = self.raw_handle?;
            let mut info = JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    Some(HANDLE(raw_job as *mut c_void)),
                    JobObjectBasicAndIoAccountingInformation,
                    &mut info as *mut _ as *mut c_void,
                    size_of::<JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION>() as u32,
                    None,
                )
            };
            if ok.is_err() {
                return None;
            }
            let user_100ns = info.BasicInfo.TotalUserTime.max(0) as u64;
            let kernel_100ns = info.BasicInfo.TotalKernelTime.max(0) as u64;
            let total_cpu_100ns = user_100ns.saturating_add(kernel_100ns);
            let total_rw_io = info
                .IoInfo
                .ReadTransferCount
                .saturating_add(info.IoInfo.WriteTransferCount);
            Some((total_cpu_100ns, total_rw_io))
        }
    }

    impl Drop for PtyJobObject {
        fn drop(&mut self) {
            if let Some(raw_job) = self.raw_handle.take() {
                unsafe {
                    let _ = CloseHandle(HANDLE(raw_job as *mut c_void));
                }
            }
        }
    }
    pub fn wait_child_handle_exit(child: &dyn Child, timeout_ms: u32) {
        if let Some(proc_raw) = child.as_raw_handle() {
            unsafe {
                let _ = WaitForSingleObject(HANDLE(proc_raw), timeout_ms);
            }
        }
    }
}

#[cfg(not(windows))]
mod pty_win_job {
    use portable_pty::Child;

    pub fn wait_child_handle_exit(_child: &dyn Child, _timeout_ms: u32) {}

    pub struct PtyJobObject;
    impl PtyJobObject {
        pub fn new() -> Self {
            Self
        }
        pub fn assign_child(&mut self, _child: &dyn Child) -> bool {
            false
        }
        pub fn terminate(&self, _exit_code: u32) -> bool {
            false
        }
        pub fn active_processes(&self) -> Option<u32> {
            None
        }
        pub fn accounting(&self) -> Option<(u64, u64)> {
            None
        }
    }
}

use pty_win_job::PtyJobObject;

// ---------------------------------------------------------------------------
// Path, slug, prompt delivery, and screen inspection helpers
// ---------------------------------------------------------------------------

/// Encode a workspace path into Claude Code's `projects/<slug>` directory name:
/// replace every non-alphanumeric character (except `-`) with `-` (e.g. `C:\Users\me_1` -> `C--Users-me-1`).
pub fn encode_claude_project_slug(cwd: &Path) -> String {
    let norm = normalize_path(cwd);
    norm.to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Locate `<active_claude_dir>/projects/<encoded_slug>/<session_id>.jsonl`, falling back to
/// scanning `<active_claude_dir>/projects/*/<session_id>.jsonl` when Windows drive casing or
/// punctuation differs.
pub fn find_session_jsonl_path(
    active_claude_dir: &Path,
    cwd: &Path,
    session_id: &str,
) -> Option<PathBuf> {
    let sid = session_id.trim();
    if sid.is_empty() || sid.contains(['/', '\\', '\0']) || sid.contains("..") {
        return None;
    }
    let projects_dir = active_claude_dir.join("projects");
    if !projects_dir.is_dir() || is_symlink_or_reparse(&projects_dir) {
        return None;
    }
    let file_name = format!("{sid}.jsonl");
    let primary = projects_dir
        .join(encode_claude_project_slug(cwd))
        .join(&file_name);
    if primary.is_file() {
        return Some(primary);
    }
    if let Ok(entries) = std::fs::read_dir(&projects_dir) {
        for entry in entries.flatten() {
            let proj = entry.path();
            if proj.is_dir() && !is_symlink_or_reparse(&proj) {
                let candidate = proj.join(&file_name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn parse_jsonl_timestamp_unix_secs(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    let raw = v
        .as_u64()
        .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f > 0.0).map(|f| f as u64))
        .or_else(|| {
            v.as_str().and_then(|s| {
                let t = s.trim();
                t.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite() && *f > 0.0)
                    .map(|f| f as u64)
                    .or_else(|| {
                        chrono::DateTime::parse_from_rfc3339(t)
                            .ok()
                            .map(|d| d.timestamp().max(0) as u64)
                    })
            })
        })?;
    if raw == 0 {
        return None;
    }
    Some(if raw > 100_000_000_000 { raw / 1000 } else { raw })
}

/// Inspect the tail of a Claude Code session's `.jsonl` transcript for the most recent
/// `system/compact_boundary` event (e.g. Claude's native 54-minute auto-compaction).
///
/// Returns `Some((timestamp_unix_sec, post_tokens))` when a `compact_boundary` exists.
pub fn latest_jsonl_compact_boundary(
    active_claude_dir: &Path,
    cwd: &Path,
    session_id: &str,
) -> Option<(u64, u64)> {
    const TAIL_SCAN_BYTES: u64 = 1024 * 1024;
    let path = find_session_jsonl_path(active_claude_dir, cwd, session_id)?;
    let mut file = File::open(&path).ok()?;
    let meta = file.metadata().ok()?;
    let len = meta.len();
    if len == 0 {
        return None;
    }
    let file_mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let start_offset = len.saturating_sub(TAIL_SCAN_BYTES);
    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset)).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);

    let mut lines_iter = text.lines();
    if start_offset > 0 {
        // Discard potentially truncated first line when seeking into the middle of the file.
        let _ = lines_iter.next();
    }

    let mut latest: Option<(u64, u64)> = None;
    let mut latest_had_explicit_post_tokens = false;

    for raw_line in lines_iter {
        let s = raw_line.trim_start_matches('\u{feff}').trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("system")
                if obj.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
            {
                let md = obj
                    .get("compact_metadata")
                    .or_else(|| obj.get("compactMetadata"));
                let ts = parse_jsonl_timestamp_unix_secs(obj.get("timestamp"))
                    .or_else(|| parse_jsonl_timestamp_unix_secs(obj.get("ts")))
                    .or_else(|| parse_jsonl_timestamp_unix_secs(obj.get("created_at")))
                    .or_else(|| {
                        md.and_then(|m| parse_jsonl_timestamp_unix_secs(m.get("timestamp")))
                    })
                    .unwrap_or(file_mtime_secs);
                let explicit_post = md
                    .and_then(|m| m.get("post_tokens").or_else(|| m.get("postTokens")))
                    .and_then(Value::as_u64);
                latest = Some((ts, explicit_post.unwrap_or(0)));
                latest_had_explicit_post_tokens = explicit_post.is_some();
            }
            Some("assistant") if latest.is_some() && !latest_had_explicit_post_tokens => {
                if obj.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(msg) = obj.get("message").and_then(Value::as_object) {
                    if msg.get("model").and_then(Value::as_str) == Some("<synthetic>") {
                        continue;
                    }
                    if let Some(usage) = msg.get("usage").and_then(Value::as_object) {
                        let raw_in = usage
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let cc = usage
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let cr = usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0);
                        let ctx = raw_in.saturating_add(cc).saturating_add(cr);
                        if ctx > 0 {
                            if let Some((ts, ref mut post)) = latest {
                                *post = ctx;
                                let _ = ts;
                            }
                            latest_had_explicit_post_tokens = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    latest
}

/// Delivery strategy selected for sending a turn prompt into an interactive Claude ConPTY.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyPromptDeliveryPlan {
    /// Case A: short single-line normal prompt (`<= 1 KiB`, no `\n`, no leading `/`/`!`/`#`,
    /// no `\x1b`/`\0`/unsafe control chars). Sent wrapped in Bracketed Paste
    /// `\x1b[200~<payload>\x1b[201~`, pause ~200ms, then `\r`.
    BracketedPasteSingleLine(String),
    /// Case B: multiline, long single-line (`> 1 KiB` .. `<= 16 KiB`), OR leading `/`/`!`/`#`
    /// prompt (no `\x1b`/`\0`/unsafe control chars). Sent with a short plain typed directive
    /// OUTSIDE Bracketed Paste, pause ~60ms, chunked `\x1b[200~<payload>\x1b[201~`, pause ~280ms,
    /// then `\r`.
    TypedPrefixWithBracketedPaste {
        prefix: &'static str,
        payload: String,
    },
    /// Case C: oversized (`> 16 KiB`) or contains raw `\x1b`/`\0`/unsafe control characters.
    /// Falls back cleanly to the Option A spill `.md` file + single-line `Read` instruction.
    SpillFile,
}

/// Classify and normalize `prompt` for interactive ConPTY delivery per live `claude.exe` 2.1.347
/// probe findings:
/// - Normalizes `\r\n` and `\r` to `\n`.
/// - Rejects empty / whitespace-only prompts cleanly.
/// - Appends a single trailing space `' '` when the trimmed end ends with `\` so Claude never
///   treats `\ + \r` as line continuation.
/// - Selects Case A (single-line direct Bracketed Paste), Case B (plain typed directive outside
///   Bracketed Paste for multiline or leading `/`/`!`/`#`), or Case C (spill `.md` file + `Read`
///   for prompts `> 16 KiB` or containing raw `\x1b`/`\0`/unsafe control characters).
pub fn plan_pty_prompt_delivery(prompt: &str) -> Result<PtyPromptDeliveryPlan> {
    let mut normalized = prompt.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.trim().is_empty() {
        return Err(ParleyError::InvalidInput(
            "Prompt must not be empty or whitespace-only".to_string(),
        ));
    }
    if normalized.contains('\x1b')
        || normalized.contains('\0')
        || normalized
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
    {
        return Ok(PtyPromptDeliveryPlan::SpillFile);
    }
    if normalized.trim_end().ends_with('\\') {
        normalized.push(' ');
    }
    if normalized.len() > MAX_PTY_BRACKETED_PASTE_BYTES {
        return Ok(PtyPromptDeliveryPlan::SpillFile);
    }
    let trimmed_start = normalized.trim_start();
    let is_multiline = normalized.contains('\n');
    let has_special_prefix = trimmed_start.starts_with(['/', '!', '#']);
    if !is_multiline
        && !has_special_prefix
        && normalized.len() <= MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES
    {
        Ok(PtyPromptDeliveryPlan::BracketedPasteSingleLine(normalized))
    } else {
        Ok(PtyPromptDeliveryPlan::TypedPrefixWithBracketedPaste {
            prefix: PTY_PASTE_DIRECTIVE_PREFIX,
            payload: normalized,
        })
    }
}

/// Directory storing temporary prompt spill files for interactive PTY turns.
pub fn pty_prompts_dir(parley_home: &Path) -> PathBuf {
    parley_home.join("data").join("pty-prompts")
}

/// Path to the per-session dynamic `PreToolUse` mode state file.
pub fn pty_mode_state_path(parley_home: &Path, session_id: &str) -> PathBuf {
    parley_home
        .join("hooks")
        .join(format!("pty-mode-{session_id}.json"))
}

/// Path to the per-session `Stop` hook completion marker file.
pub fn pty_stop_marker_path(parley_home: &Path, session_id: &str) -> PathBuf {
    parley_home
        .join("hooks")
        .join(format!("pty-stop-{session_id}.json"))
}

/// Path to the per-session record of permission prompts answered by the PermissionRequest hook.
pub fn pty_permission_log_path(parley_home: &Path, session_id: &str) -> PathBuf {
    parley_home
        .join("hooks")
        .join(format!("pty-permission-{session_id}.jsonl"))
}

/// Path to the per-session managed `--settings` JSON file.
pub fn pty_settings_path(parley_home: &Path, session_id: &str) -> PathBuf {
    parley_home
        .join("hooks")
        .join(format!("claude-pty-settings-{session_id}.json"))
}

/// Remove any temporary spill prompts, staged system prompts, and hook state files left on disk
/// for `session_id`.
pub fn cleanup_pty_session_artifacts(parley_home: &Path, session_id: &str) {
    if session_id.trim().is_empty() {
        return;
    }
    let prompts_dir = pty_prompts_dir(parley_home);
    let prefix = format!("{session_id}_");
    if prompts_dir.is_dir() && !is_symlink_or_reparse(&prompts_dir) {
        if let Ok(entries) = std::fs::read_dir(&prompts_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if name.starts_with(&prefix) && name.ends_with(".md") {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        }
    }
    let spills_dir = parley_home.join("data").join("spills");
    let sp_prefix = format!("claude_pty_sysprompt_{session_id}_");
    if spills_dir.is_dir() && !is_symlink_or_reparse(&spills_dir) {
        if let Ok(entries) = std::fs::read_dir(&spills_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if name.starts_with(&sp_prefix) && name.ends_with(".txt") {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
        }
    }
    for p in [
        pty_mode_state_path(parley_home, session_id),
        pty_stop_marker_path(parley_home, session_id),
        pty_permission_log_path(parley_home, session_id),
        pty_settings_path(parley_home, session_id),
    ] {
        let _ = std::fs::remove_file(p);
    }
}

fn write_mode_state(path: &Path, mode: PtyHookMode, extra_allowed_cmds: &[String]) -> Result<()> {
    let cleaned_extra: Vec<String> = extra_allowed_cmds
        .iter()
        .map(|s| s.trim_matches(|c| c == ' ' || c == '\t'))
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control()))
        .map(str::to_string)
        .collect();
    let payload = json!({
        "mode": mode.as_str(),
        "extra_allowed_cmds": cleaned_extra,
    });
    let body = format!("{}\n", serde_json::to_string(&payload)?);
    atomic_write_file(path, body.as_bytes())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct StopMarkerState {
    seq: u64,
    ts_ms: u64,
}

impl StopMarkerState {
    fn is_newer_than(self, baseline: Self) -> bool {
        self.seq > baseline.seq || self.ts_ms > baseline.ts_ms
    }

    fn max_with(self, other: Self) -> Self {
        Self {
            seq: self.seq.max(other.seq),
            ts_ms: self.ts_ms.max(other.ts_ms),
        }
    }
}

fn read_stop_marker_with_retry(path: &Path) -> StopMarkerState {
    for attempt in 0..4 {
        match std::fs::read_to_string(path) {
            Ok(raw) => {
                let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw).trim();
                if !clean.is_empty() {
                    if let Ok(val) = serde_json::from_str::<Value>(clean) {
                        let seq = val.get("seq").and_then(Value::as_u64).unwrap_or(0);
                        let ts_ms = val.get("ts_ms").and_then(Value::as_u64).unwrap_or(0);
                        return StopMarkerState { seq, ts_ms };
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return StopMarkerState::default();
            }
            Err(_) => {}
        }
        if attempt < 3 {
            thread::sleep(Duration::from_millis(20));
        }
    }
    StopMarkerState::default()
}

/// Format a Python hook invocation that NEVER starts with `"` on Windows (preventing
/// `cmd.exe /C` from stripping the first and last quote characters when paths contain spaces).
/// Returns `None` on Windows if `py_bin` contains whitespace/shell metachars and is not directly
/// resolvable via `python3` or `python` on `PATH` (caller falls back to `powershell.exe`).
pub fn format_pty_python_hook_cmd(
    py_bin: &Path,
    script: &Path,
    arg_path: &Path,
) -> Option<String> {
    let script_posix = to_posix_string(&normalize_path(script));
    let arg_posix = to_posix_string(&normalize_path(arg_path));
    let py_norm = normalize_path(py_bin);
    let py_posix = to_posix_string(&py_norm);

    let needs_quotes = py_posix.chars().any(|c| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '&' | '|' | '<' | '>' | '(' | ')' | ';' | '^')
    });
    if !needs_quotes {
        return Some(format!("{py_posix} \"{script_posix}\" \"{arg_posix}\""));
    }
    for alias in ["python3", "python"] {
        if let Ok(found) = which::which(alias) {
            if normalize_path(&found) == py_norm {
                return Some(format!("{alias} \"{script_posix}\" \"{arg_posix}\""));
            }
        }
    }
    #[cfg(not(windows))]
    {
        return Some(format!("exec \"{py_posix}\" \"{script_posix}\" \"{arg_posix}\""));
    }
    #[cfg(windows)]
    {
        None
    }
}

fn ensure_pty_script_cmd(
    hooks_dir: &Path,
    base_name: &str,
    js: &str,
    py: &str,
    ps1: &str,
    arg_path: &Path,
) -> Result<String> {
    let _guard = pty_hook_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::fs::create_dir_all(hooks_dir)?;
    let arg_posix = to_posix_string(&normalize_path(arg_path));

    if which::which("node").is_ok() {
        let script = hooks_dir.join(format!("{base_name}.js"));
        write_if_changed(&script, js)?;
        return Ok(format!(
            "node \"{}\" \"{}\"",
            to_posix_string(&normalize_path(&script)),
            arg_posix
        ));
    }

    if let Some(py_bin) = find_non_stub_python() {
        let script = hooks_dir.join(format!("{base_name}.py"));
        if let Some(py_cmd) = format_pty_python_hook_cmd(&py_bin, &script, arg_path) {
            write_if_changed(&script, py)?;
            return Ok(py_cmd);
        }
    }

    let script = hooks_dir.join(format!("{base_name}.ps1"));
    write_if_changed(&script, ps1)?;
    Ok(format!(
        "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\" \"{}\"",
        to_posix_string(&normalize_path(&script)),
        arg_posix
    ))
}

fn render_vt_screen_lines(parser: &vt100::Parser) -> Vec<String> {
    let screen = parser.screen();
    let (rows, cols) = screen.size();
    let mut lines = Vec::with_capacity(rows as usize);
    for r in 0..rows {
        let mut line = String::new();
        for c in 0..cols {
            let Some(cell) = screen.cell(r, c) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            if cell.has_contents() {
                line.push_str(&cell.contents());
            } else {
                line.push(' ');
            }
        }
        lines.push(line.trim_end().to_string());
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

fn bottom_non_empty_rows<'a>(screen_lines: &'a [String], limit: usize) -> Vec<&'a str> {
    let mut rows: Vec<&'a str> = screen_lines
        .iter()
        .rev()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .take(limit)
        .collect();
    rows.reverse();
    rows
}

fn has_active_pty_status_bar(bottom_rows: &[&str]) -> bool {
    // Claude Code's active status bar always sits at the bottom of the screen (last 2 non-empty
    // rows: the status bar itself plus at most one custom statusLine row below it). Restricting
    // to the bottom 2 rows prevents an older status bar scrolled above a newly drawn mid-session
    // dialog/menu from masking dialog detection.
    bottom_rows.iter().rev().take(2).any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("? for shortcuts")
            || lower.contains("bypass permissions on")
            || lower.contains("shift+tab to cycle")
    })
}

fn is_confirmation_menu_choice(rest: &str) -> bool {
    let r = rest.trim_start();
    if r.is_empty() {
        return false;
    }
    if r.chars().next().is_some_and(|c| c.is_ascii_digit()) && r.contains('.') {
        return true;
    }
    let lower = r.to_ascii_lowercase();
    lower == "yes"
        || lower.starts_with("yes,")
        || lower.starts_with("yes ")
        || lower == "no"
        || lower.starts_with("no,")
        || lower.starts_with("no ")
        || lower.starts_with("allow ")
        || lower.starts_with("deny")
        || lower.starts_with("reject")
        || lower.starts_with("cancel")
}

fn is_claude_prompt_placeholder(rest: &str) -> bool {
    let r = rest.trim_start();
    r.is_empty()
        || r.starts_with("Try \"")
        || r.starts_with("Try '")
        || r.starts_with("Ask ")
}

fn is_bare_idle_prompt_line(trimmed: &str) -> bool {
    if trimmed == "❯" || trimmed == ">" {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix('❯') {
        return !is_confirmation_menu_choice(rest) && is_claude_prompt_placeholder(rest);
    }
    if let Some(rest) = trimmed.strip_prefix(">\u{a0}") {
        return !is_confirmation_menu_choice(rest) && trimmed.len() <= 80;
    }
    if let Some(rest) = trimmed.strip_prefix("> ") {
        return !is_confirmation_menu_choice(rest)
            && is_claude_prompt_placeholder(rest)
            && trimmed.len() <= 80;
    }
    false
}

fn is_box_separator_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| matches!(c, '─' | '━' | '═' | '┄' | '┈' | '-' | '=' | '_'))
}

fn is_survey_prompt_text(lower: &str) -> bool {
    lower.contains("how is claude doing this session")
        || (lower.contains("1: bad") && (lower.contains("2: fine") || lower.contains("0: dismiss")))
}

/// Detect Claude Code's stale/large-session `--resume` confirmation menu
/// (`> 1. Resume` / `2. Start a new conversation` / `enter to confirm · esc to resume`)
/// so interactive `--resume` startup automatically selects Resume instead of failing as an
/// unknown blocking dialog.
///
/// Strictly refuses workspace-trust, bypass-permissions, `--add-dir`, auth, and survey modals.
/// Prefers `\r` when the cursor is visibly on `1. Resume` (harmless no-op if the prompt just
/// dismissed into an empty idle input box), falling back to `\x1b` only when `esc to resume`
/// is shown and option 1 is not visibly highlighted.
pub fn detect_auto_resume_confirmation_dialog(screen_lines: &[String]) -> Option<&'static [u8]> {
    let bottom = bottom_non_empty_rows(screen_lines, PTY_BOTTOM_WINDOW_ROWS);
    if has_active_pty_status_bar(&bottom) {
        return None;
    }

    let dialog_rows = bottom_non_empty_rows(screen_lines, 12);
    if dialog_rows.is_empty() {
        return None;
    }
    let lower = dialog_rows.join("\n").to_ascii_lowercase();
    if is_survey_prompt_text(&lower)
        || lower.contains("yes, i trust this folder")
        || lower.contains("do you trust the files in this folder")
        || lower.contains("quick safety check: is this a project you created")
        || lower.contains("yes, i accept")
        || lower.contains("bypass permissions mode")
        || lower.contains("adding a new directory")
        || lower.contains("select login method")
        || lower.contains("not logged in")
        || lower.contains("please run /login")
        || lower.contains("sign in to claude")
    {
        return None;
    }

    if !lower.contains("start a new conversation") {
        return None;
    }
    let has_resume_option = lower.contains("1. resume");
    let has_esc_resume = lower.contains("esc to resume");
    if !has_resume_option && !has_esc_resume {
        return None;
    }

    let cursor_on_resume = dialog_rows.iter().any(|l| {
        let lt = l.trim().to_ascii_lowercase();
        lt.starts_with("> 1. resume") || lt.starts_with("❯ 1. resume")
    });
    if cursor_on_resume {
        return Some(b"\r");
    }
    if has_esc_resume {
        return Some(b"\x1b");
    }
    None
}

/// Fallback for a tool permission prompt the PermissionRequest hook did not answer:
///
/// ```text
///  Do you want to proceed?
///  ❯ 1. Yes
///    2. No
///  tab to amend · ctrl+x r to report unwanted prompt · esc to cancel
/// ```
///
/// Returns the visible prompt text when Enter means exactly "Yes": the cursor stands on a plain
/// `1. Yes`, below a "Do you want to …?" question and above the footer only tool prompts have.
/// Trust, sign-in, terms and usage-limit dialogs never match (Yes there could cost money or change
/// the account), so they still end the turn with an error.
pub fn detect_tool_permission_prompt(screen_lines: &[String]) -> Option<String> {
    let rows = bottom_non_empty_rows(screen_lines, 12);
    let footer = rows.last()?.to_ascii_lowercase();
    if !footer.contains("tab to amend") || !footer.contains("esc to cancel") {
        return None;
    }
    let yes = rows.iter().rposition(|l| {
        l.strip_prefix('❯')
            .or_else(|| l.strip_prefix('>'))
            .is_some_and(|rest| rest.trim().eq_ignore_ascii_case("1. yes"))
    })?;
    let asks = rows[..yes]
        .iter()
        .any(|l| l.to_ascii_lowercase().starts_with("do you want to "));
    if !asks {
        return None;
    }
    Some(dialog_text(screen_lines))
}

/// Text of the dialog on screen: everything below the last long separator above its options.
fn dialog_text(screen_lines: &[String]) -> String {
    let rows: Vec<&str> = screen_lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    let start = rows
        .iter()
        .rposition(|l| l.starts_with("────"))
        .map_or(0, |i| i + 1);
    let shown = if start < rows.len() { &rows[start..] } else { &rows[..] };
    shown
        .iter()
        .filter(|l| !l.chars().all(|c| matches!(c, '╌' | '─' | '━' | '═')))
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .take(PERMISSION_TEXT_MAX_CHARS)
        .collect()
}

/// Detect unexpected interactive confirmation, auth, rate-limit, or modal/survey/menu dialogs
/// that would otherwise hang PTY startup or swallow prompt input as menu selections.
///
/// Suppresses generic dialog phrases when Claude Code's active prompt status bar is already
/// rendered in the bottom rows (preventing false positives on `--resume` replayed history prose)
/// and requires dialog/menu structure rather than matching arbitrary conversation text.
pub fn detect_blocking_pty_dialog(screen_lines: &[String]) -> Option<(String, SessionErrorKind)> {
    let bottom = bottom_non_empty_rows(screen_lines, PTY_BOTTOM_WINDOW_ROWS);
    let bottom_lower = bottom.join("\n").to_ascii_lowercase();
    if is_survey_prompt_text(&bottom_lower) {
        return Some((
            "Claude Code interactive session is blocked by a session feedback survey prompt."
                .to_string(),
            SessionErrorKind::Other,
        ));
    }
    if has_active_pty_status_bar(&bottom) {
        return None;
    }

    let dialog_rows = bottom_non_empty_rows(screen_lines, 12);
    if dialog_rows.is_empty() {
        return None;
    }

    let has_cursor_menu_item = dialog_rows.iter().any(|l| {
        let t = l.trim();
        t.starts_with("❯ 1.")
            || t.starts_with("❯ 2.")
            || t.starts_with("❯ 3.")
            || t.starts_with("> 1.")
            || t.starts_with("> 2.")
            || t.starts_with("> 3.")
            || t.strip_prefix('❯').is_some_and(is_confirmation_menu_choice)
            || t.strip_prefix('>').is_some_and(is_confirmation_menu_choice)
    });
    let has_modal_footer = dialog_rows.iter().any(|l| {
        let lt = l.trim().to_ascii_lowercase();
        lt.contains("enter to confirm")
            || lt.contains("enter to select")
            || lt.contains("press enter")
            || lt.contains("esc to cancel")
            || lt.contains("esc to dismiss")
            || lt.contains("↑/↓ to navigate")
            || lt.contains("arrow keys to navigate")
            || lt.contains("use arrow keys")
    });
    let has_menu_structure = has_cursor_menu_item
        || has_modal_footer
        || dialog_rows.iter().any(|l| {
            let t = l.trim();
            t.starts_with("1. ") || t.starts_with("2. ")
        });
    let ends_with_idle_prompt = dialog_rows
        .iter()
        .rev()
        .find(|l| !is_box_separator_line(l))
        .is_some_and(|last| is_bare_idle_prompt_line(last));

    let joined = dialog_rows.join("\n");
    let lower = joined.to_ascii_lowercase();

    if is_survey_prompt_text(&lower) {
        return Some((
            "Claude Code interactive session is blocked by a session feedback survey prompt."
                .to_string(),
            SessionErrorKind::Other,
        ));
    }

    let is_trust_option_line = dialog_rows.iter().any(|l| {
        let lt = l.trim().to_ascii_lowercase();
        lt.contains("yes, i trust this folder")
            && (lt.starts_with('❯')
                || lt.starts_with('>')
                || lt.starts_with("1.")
                || lt.starts_with("2."))
    });
    if is_trust_option_line
        || (has_menu_structure
            && (lower.contains("yes, i trust this folder")
                || lower.contains("do you trust the files in this folder")
                || lower.contains("quick safety check: is this a project you created")))
    {
        return Some((
            "Claude Code interactive session is blocked by a workspace trust confirmation dialog (\"Yes, I trust this folder\"). Verify write access to ~/.claude.json or trust this workspace once in Claude Code.".to_string(),
            SessionErrorKind::Other,
        ));
    }

    let is_accept_option_line = dialog_rows.iter().any(|l| {
        let lt = l.trim().to_ascii_lowercase();
        lt.contains("yes, i accept")
            && (lt.starts_with('❯')
                || lt.starts_with('>')
                || lt.starts_with("1.")
                || lt.starts_with("2."))
    });
    if is_accept_option_line
        || (has_menu_structure
            && (lower.contains("yes, i accept")
                || (lower.contains("bypass permissions mode") && lower.contains("no, exit"))))
    {
        return Some((
            "Claude Code interactive session is blocked by an interactive confirmation dialog (\"Yes, I accept\"). Launch Claude Code once in a terminal to complete the one-time confirmation.".to_string(),
            SessionErrorKind::Other,
        ));
    }

    let has_standalone_auth_line = dialog_rows.iter().any(|l| {
        let stripped = l
            .trim()
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        stripped.starts_with("select login method")
            || stripped.starts_with("not logged in")
            || stripped.starts_with("please run /login")
            || stripped.starts_with("sign in to claude")
    });
    if !ends_with_idle_prompt
        && (has_standalone_auth_line
            || (has_menu_structure
                && (lower.contains("select login method")
                    || lower.contains("not logged in")
                    || lower.contains("please run /login")
                    || lower.contains("sign in to claude"))))
    {
        return Some((
            "Claude Code interactive session requires authentication. Run `claude auth login` first."
                .to_string(),
            SessionErrorKind::AuthRequired,
        ));
    }

    let has_rate_limit_dialog_phrase = lower.contains("stop and wait for limit to reset")
        || lower.contains("switch to extra usage")
        || lower.contains("hit your limit")
        || lower.contains("hit your 5-hour limit")
        || lower.contains("5-hour limit")
        || lower.contains("weekly limit reached")
        || lower.contains("usage limit reached")
        || lower.contains("rate limit reached")
        || lower.contains("rate_limit_error");
    if !ends_with_idle_prompt
        && has_rate_limit_dialog_phrase
        && (has_menu_structure
            || lower.contains("what do you want to do")
            || lower.contains("resets "))
    {
        let reset_hint = extract_rate_limit_reset_hint(&joined)
            .or_else(|| extract_synthetic_reset_fallback(&joined));
        return Some((
            "Claude Code interactive session is blocked by a rate-limit dialog.".to_string(),
            SessionErrorKind::RateLimited { reset_hint },
        ));
    }

    if (has_menu_structure || lower.contains("press enter"))
        && (lower.contains("choose the text style")
            || lower.contains("choose a theme")
            || (lower.contains("let's get started") && lower.contains("press enter")))
    {
        return Some((
            "Claude Code interactive session is blocked by a first-run onboarding prompt. Launch `claude` once in a terminal to finish initial setup.".to_string(),
            SessionErrorKind::Other,
        ));
    }

    if lower.contains("adding a new directory")
        || (has_menu_structure
            && lower.contains("no, start without it")
            && lower.contains("yes, add it"))
    {
        return Some((
            "Claude Code interactive session is blocked by an additional-directory trust dialog (\"Adding a new directory\").".to_string(),
            SessionErrorKind::Other,
        ));
    }

    let has_active_interrupt_hint = dialog_rows.iter().any(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("esc to interrupt") || low.contains("ctrl+c to interrupt")
    });

    if !ends_with_idle_prompt
        && !has_active_interrupt_hint
        && (has_cursor_menu_item || has_modal_footer)
    {
        let snippet: String = dialog_rows
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !is_box_separator_line(l))
            .collect::<Vec<_>>()
            .join(" | ");
        let msg = if snippet.is_empty() {
            "Claude Code interactive session is blocked by an unexpected modal/menu dialog."
                .to_string()
        } else {
            let truncated: String = snippet.chars().take(160).collect();
            format!(
                "Claude Code interactive session is blocked by an unexpected modal/menu dialog: {truncated}"
            )
        };
        return Some((msg, SessionErrorKind::Other));
    }

    None
}

/// Returns `true` when the live `vt100` screen shows a prompt still sitting unsubmitted in
/// Claude Code's bottom input box — strictly anchored BETWEEN the last pair of `────` input-box
/// separators directly above the active status bar (never above the top separator, avoiding false
/// positives on echoed prompts or Markdown `>` blockquotes).
pub fn detect_unsubmitted_pty_prompt(screen_lines: &[String]) -> bool {
    let bottom = bottom_non_empty_rows(screen_lines, 12);
    if bottom.is_empty() {
        return false;
    }
    // If Claude is actively running a turn, never treat the screen as unsubmitted.
    if bottom.iter().any(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("esc to interrupt") || low.contains("ctrl+c to interrupt")
    }) {
        return false;
    }

    // Locate the active status bar in the bottom 2 non-empty rows.
    let status_start = bottom.len().saturating_sub(2);
    let Some(status_idx) = (status_start..bottom.len()).find(|&idx| {
        let lower = bottom[idx].to_ascii_lowercase();
        lower.contains("? for shortcuts")
            || lower.contains("bypass permissions on")
            || lower.contains("shift+tab to cycle")
    }) else {
        return false;
    };

    // Require the last pair of `────` input-box separators strictly above the status bar, with the
    // bottom separator sitting immediately above the status bar.
    let above_status = &bottom[..status_idx];
    let Some(bottom_sep_idx) = above_status.iter().rposition(|l| is_box_separator_line(l)) else {
        return false;
    };
    if bottom_sep_idx + 1 != status_idx {
        return false;
    }
    let Some(top_sep_idx) = above_status[..bottom_sep_idx]
        .iter()
        .rposition(|l| is_box_separator_line(l))
    else {
        return false;
    };
    if top_sep_idx + 1 >= bottom_sep_idx {
        return false;
    }

    let box_lines = &above_status[top_sep_idx + 1..bottom_sep_idx];
    for line in box_lines {
        let trimmed = line.trim();
        let Some(after_glyph) = trimmed
            .strip_prefix('❯')
            .or_else(|| trimmed.strip_prefix('>'))
        else {
            continue;
        };
        let rest = after_glyph.trim_start_matches([' ', '\u{a0}']).trim();
        if rest.is_empty()
            || is_claude_prompt_placeholder(rest)
            || is_confirmation_menu_choice(rest)
            || rest.starts_with("1.")
            || rest.starts_with("2.")
            || rest.starts_with("3.")
        {
            continue;
        }
        let is_parley_paste_or_directive = rest.contains("[Pasted text #")
            || rest.starts_with("Follow the user's request")
            || rest.starts_with("Read the full instructions");
        if is_parley_paste_or_directive || !rest.is_empty() {
            return true;
        }
    }
    false
}

/// Produce a normalized signature of genuine non-spinner PTY screen content so real tool/subagent
/// output refreshes `last_activity` while Ink spinner frames (`⠋ Thinking… (12s)`) and status
/// bars never defeat `idle_timeout`.
pub(crate) fn pty_non_spinner_screen_signature(screen_lines: &[String]) -> String {
    fn is_spinner_or_status_line(trimmed: &str) -> bool {
        if trimmed.is_empty() || is_box_separator_line(trimmed) {
            return true;
        }
        let low = trimmed.to_ascii_lowercase();
        if low.contains("? for shortcuts")
            || low.contains("bypass permissions on")
            || low.contains("shift+tab to cycle")
            || low.contains("esc to interrupt")
            || low.contains("ctrl+c to interrupt")
            || low.contains("thinking...")
            || low.contains("thinking…")
            || low.contains("churned for ")
            || low.contains("baked for ")
            || low.contains("worked for ")
            || low.contains("brewed for ")
            || low.contains("crunched for ")
            || low.contains("sautéed for ")
        {
            return true;
        }
        if let Some(first) = trimmed.chars().next() {
            if matches!(
                first,
                '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏'
                    | '✳' | '✶' | '✢' | '✻' | '✽' | '·' | '◐' | '◓' | '◑' | '◒'
            ) {
                return true;
            }
            if first == '*' && (trimmed.contains('…') || trimmed.contains("...") || low.contains(" for ")) {
                return true;
            }
        }
        false
    }

    let mut out = String::new();
    for line in screen_lines {
        let trimmed = line.trim();
        if is_spinner_or_status_line(trimmed) {
            continue;
        }
        out.push_str(trimmed);
        out.push('\n');
    }
    out
}

/// Split UTF-8 text into chunks of at most `max_bytes` bytes strictly on valid UTF-8 char
/// boundaries (never splitting a multi-byte character such as Chinese UTF-8 across ConPTY writes).
pub fn split_utf8_chunks(text: &str, max_bytes: usize) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let cap = max_bytes.max(1);
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < text.len() {
        let remaining = text.len() - start;
        if remaining <= cap {
            out.push(&text[start..]);
            break;
        }
        let mut end = start + cap;
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            // Single char wider than `cap`: emit the whole character atomically.
            let ch = text[start..].chars().next().expect("valid char boundary");
            end = start + ch.len_utf8();
        }
        out.push(&text[start..end]);
        start = end;
    }
    out
}

/// Returns `true` when the `vt100` screen indicates Claude Code's interactive prompt is ready.
/// Callers must check [`detect_blocking_pty_dialog`] FIRST because confirmation menus also render `❯` / `>`.
///
/// Only inspects the bottom ~6 non-empty rows for active status-bar markers, or the last
/// non-separator row when no status bar is rendered yet — avoiding false positives from
/// Markdown blockquotes (`> Note: ...`), unnumbered confirmation menus (`❯ Yes, proceed`),
/// stale status lines in `--resume` history, or busy output printed below an earlier `❯`.
pub fn is_pty_prompt_ready(screen_lines: &[String], extra_ready_marker: Option<&str>) -> bool {
    if let Some(marker) = extra_ready_marker.filter(|m| !m.is_empty()) {
        if screen_lines.iter().any(|line| line.contains(marker)) {
            return true;
        }
    }

    let bottom = bottom_non_empty_rows(screen_lines, PTY_BOTTOM_WINDOW_ROWS);
    if has_active_pty_status_bar(&bottom) {
        return true;
    }

    let Some(trimmed) = bottom
        .iter()
        .rev()
        .copied()
        .find(|line| !is_box_separator_line(line))
    else {
        return false;
    };

    if let Some(rest) = trimmed.strip_prefix('❯') {
        if !is_confirmation_menu_choice(rest) {
            return true;
        }
    }
    // Claude Code 2.1.x on Windows ConPTY also renders bare ASCII `>` (or `>\u{a0}` / `> Try ...`)
    // on the interactive input line. Guard regular `> ` against Markdown blockquotes (`> Note: ...`).
    if trimmed == ">" {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix(">\u{a0}") {
        if !is_confirmation_menu_choice(rest) && trimmed.len() <= 80 {
            return true;
        }
    }
    if let Some(rest) = trimmed.strip_prefix("> ") {
        if !is_confirmation_menu_choice(rest)
            && is_claude_prompt_placeholder(rest)
            && trimmed.len() <= 80
        {
            return true;
        }
    }
    false
}

fn strip_ansi_lossy(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_control() || matches!(c, '\n' | '\r' | '\t') {
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Incremental `.jsonl` transcript parser & TurnResult accumulator
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct MessageUsage {
    model: String,
    raw_input: u64,
    cache_creation: u64,
    cache_creation_1h: u64,
    cache_read: u64,
    output: u64,
}

#[derive(Debug, Clone)]
struct AssistantTextEntry {
    msg_id: String,
    text: String,
    is_tool_use_iteration: bool,
}

/// Estimate Claude USD cost from token counts and model identifier using Anthropic's standard
/// per-million-token list pricing (used as a fallback when neither JSONL `cost-state` nor the
/// `statusLine` hook cache reported `total_cost_usd`).
pub fn estimate_claude_tokens_cost_usd(
    model: &str,
    raw_input: u64,
    cache_creation_5m: u64,
    cache_creation_1h: u64,
    cache_read: u64,
    output: u64,
) -> Option<f64> {
    if raw_input == 0
        && cache_creation_5m == 0
        && cache_creation_1h == 0
        && cache_read == 0
        && output == 0
    {
        return None;
    }
    let low = model.trim().to_ascii_lowercase();
    // (input, cache_write_5m, cache_write_1h, cache_read, output) in USD per 1M tokens.
    let (r_in, r_cw5, r_cw1h, r_cr, r_out) = if low.contains("haiku") {
        if low.contains("3-5") || low.contains("3.5") {
            (0.80, 1.00, 1.60, 0.08, 4.00)
        } else if low.contains("3-haiku") || low.contains("haiku-3") {
            (0.25, 0.30, 0.50, 0.03, 1.25)
        } else {
            (1.00, 1.25, 2.00, 0.10, 5.00)
        }
    } else if low.contains("sonnet") {
        (3.00, 3.75, 6.00, 0.30, 15.00)
    } else if low.contains("opus")
        && (low.contains("4-0")
            || low.contains("4.0")
            || low.contains("4-1")
            || low.contains("4.1")
            || low.contains("opus-4-2025")
            || low.contains("opus-4@2025")
            || low.contains("opus-4[")
            || low.ends_with("opus-4")
            || low.contains("opus-3")
            || low.contains("3-opus"))
    {
        (15.00, 18.75, 30.00, 1.50, 75.00)
    } else {
        // Opus 4.5 / 4.6 / 5.x (and default Claude Code model).
        (5.00, 6.25, 10.00, 0.50, 25.00)
    };
    let usd = (raw_input as f64 * r_in
        + cache_creation_5m as f64 * r_cw5
        + cache_creation_1h as f64 * r_cw1h
        + cache_read as f64 * r_cr
        + output as f64 * r_out)
        / 1_000_000.0;
    if !usd.is_finite() || usd <= 0.0 {
        None
    } else {
        Some((usd * 1_000_000.0).round() / 1_000_000.0)
    }
}

/// Read the latest `cost.total_cost_usd` captured by the `statusLine` hook for `session_id`
/// from Parley's mode-scoped quota cache file.
pub fn read_statusline_session_cost_usd(
    parley_home: &Path,
    isolate_claude_home: bool,
    session_id: &str,
) -> Option<f64> {
    let sid = session_id.trim();
    if sid.is_empty() {
        return None;
    }
    let path = claude_quota_cache_path_for_mode(parley_home, isolate_claude_home);
    let raw = std::fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let cost = val
        .get("session_costs")
        .and_then(|m| m.get(sid))
        .and_then(Value::as_f64)?;
    (cost.is_finite() && cost >= 0.0).then_some((cost * 1_000_000.0).round() / 1_000_000.0)
}

/// Read the latest per-process `instance_costs[instance_id]` captured by the `statusLine` hook
/// from Parley's mode-scoped quota cache file.
pub fn read_statusline_instance_cost_usd(
    parley_home: &Path,
    isolate_claude_home: bool,
    instance_id: &str,
) -> Option<f64> {
    let iid = instance_id.trim();
    if iid.is_empty() {
        return None;
    }
    let path = claude_quota_cache_path_for_mode(parley_home, isolate_claude_home);
    let raw = std::fs::read_to_string(&path).ok()?;
    let val: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let cost = val
        .get("instance_costs")
        .and_then(|m| m.get(iid))
        .and_then(Value::as_f64)?;
    (cost.is_finite() && cost >= 0.0).then_some((cost * 1_000_000.0).round() / 1_000_000.0)
}

/// Resolve cumulative per-session USD spend across `--resume` process restarts by computing
/// this turn's delta strictly within the live process (`post_inst - pre_inst` or per-`startTime`
/// `cost-state` delta) and adding it onto `prior_session_total`.
///
/// Returns `(resolved_session_total_usd, next_process_cost_watermark)`.
#[allow(clippy::too_many_arguments)]
pub fn resolve_process_aware_session_cost_usd(
    prior_session_cost: Option<f64>,
    pre_process_cost: f64,
    pre_cost_state_for_start_time: Option<f64>,
    post_cost_state: Option<f64>,
    post_instance_cost: Option<f64>,
    pre_session_statusline_cost: Option<f64>,
    post_session_statusline_cost: Option<f64>,
    estimated_turn_cost: Option<f64>,
    has_nonzero_tokens: bool,
) -> (Option<f64>, f64) {
    let round6 = |v: f64| (v * 1_000_000.0).round() / 1_000_000.0;
    let clean = |v: Option<f64>| v.filter(|c| c.is_finite() && *c >= 0.0);

    let pre_proc = if pre_process_cost.is_finite() && pre_process_cost >= 0.0 {
        round6(pre_process_cost)
    } else {
        0.0
    };
    let prior_sess = clean(prior_session_cost);
    let prior_val = prior_sess.unwrap_or(0.0);

    let post_cs = clean(post_cost_state);
    let post_inst = clean(post_instance_cost);

    // Zero-token turns (e.g. cancelled before any API call) must not invent spend or absorb
    // a lagging statusLine tick from the previous turn.
    if !has_nonzero_tokens {
        let base = prior_sess.or(clean(pre_session_statusline_cost));
        return (base.map(round6), pre_proc);
    }

    // 1. Prefer post-turn `cost-state` delta (keyed by process `startTime`, or `pre_proc` when
    //    `startTime` is absent) and per-instance `statusLine` delta `post_inst - pre_proc`.
    //    Take the freshest/largest positive delta observed for THIS process.
    let cs_delta = post_cs.and_then(|cs| {
        let baseline = clean(pre_cost_state_for_start_time).unwrap_or(pre_proc);
        let d = round6(cs - baseline);
        (d > 1e-9).then_some((d, cs))
    });
    let inst_delta = post_inst.and_then(|inst| {
        let d = round6(inst - pre_proc);
        (d > 1e-9).then_some((d, inst))
    });

    if let Some((delta, new_proc_watermark)) = match (cs_delta, inst_delta) {
        (Some(a), Some(b)) => {
            if a.0 >= b.0 {
                Some((a.0, a.1.max(b.1)))
            } else {
                Some((b.0, a.1.max(b.1)))
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    } {
        return (
            Some(round6(prior_val + delta)),
            round6(pre_proc.max(new_proc_watermark)),
        );
    }

    // 2. Fallback when neither `cost-state` nor `instance_costs[instance_id]` advanced:
    //    If an older/mock `statusLine` wrote ONLY legacy `session_costs[sid]` (no `instance_costs`),
    //    use `resolve_monotonic_session_cost_usd` directly.
    if post_inst.is_none() && post_cs.is_none() {
        let legacy_fresh = clean(post_session_statusline_cost).filter(|&post| match clean(pre_session_statusline_cost) {
            Some(pre) => post > pre + 1e-9,
            None => post > 1e-9,
        });
        if let Some(post) = legacy_fresh {
            let total = round6(post.max(prior_val));
            return (Some(total), pre_proc);
        }
    }

    // 3. Token-estimate fallback: add onto cumulative `prior_val` AND advance `pre_proc` by the
    //    same estimate so the very next turn's real cumulative process delta reconciles cleanly
    //    without double-counting!
    if let Some(est) = clean(estimated_turn_cost).filter(|&c| c > 0.0) {
        return (Some(round6(prior_val + est)), round6(pre_proc + est));
    }

    let fallback = resolve_monotonic_session_cost_usd(
        prior_sess,
        pre_session_statusline_cost,
        post_cs,
        post_session_statusline_cost,
        estimated_turn_cost,
        has_nonzero_tokens,
    );
    (fallback, pre_proc)
}

/// Resolve a monotonically cumulative per-session USD spend across resumed Claude PTY turns.
///
/// Precedence:
/// 1. In-turn JSONL `cost-state` (`cost_state_cost`), floored at `prior`.
/// 2. Fresh `statusLine` `session_costs[sid]` (`post_statusline_cost`), treating unchanged
///    `post <= pre` on a non-zero-token turn as stale so slow statusLine ticks never report `$0`
///    delta, floored at `prior`.
/// 3. Monotonic accumulation `prior + estimated_turn_cost` so resumed turns never drop from
///    cumulative spend to a single-turn estimate.
/// 4. Observed baseline (`post_statusline_cost` / `prior`) on zero-token turns.
pub fn resolve_monotonic_session_cost_usd(
    prior_pool_cost: Option<f64>,
    pre_statusline_cost: Option<f64>,
    cost_state_cost: Option<f64>,
    post_statusline_cost: Option<f64>,
    estimated_turn_cost: Option<f64>,
    has_nonzero_tokens: bool,
) -> Option<f64> {
    let round6 = |v: f64| (v * 1_000_000.0).round() / 1_000_000.0;
    let clean = |v: Option<f64>| v.filter(|c| c.is_finite() && *c >= 0.0);

    let prior_pool = clean(prior_pool_cost);
    let pre_sl = clean(pre_statusline_cost);
    let prior = match (prior_pool, pre_sl) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let prior_val = prior.unwrap_or(0.0);

    if let Some(cs) = clean(cost_state_cost) {
        return Some(round6(cs.max(prior_val)));
    }

    let post_sl = clean(post_statusline_cost);
    let fresh_statusline = post_sl.filter(|&post| match pre_sl {
        Some(pre) => {
            if has_nonzero_tokens {
                post > pre + 1e-9
            } else {
                post >= pre - 1e-9
            }
        }
        None => {
            if has_nonzero_tokens {
                post > 1e-9
            } else {
                true
            }
        }
    });
    if let Some(post) = fresh_statusline {
        return Some(round6(post.max(prior_val)));
    }

    if let Some(est) = clean(estimated_turn_cost).filter(|&c| c > 0.0) {
        return Some(round6(prior_val + est));
    }

    post_sl
        .map(|c| round6(c.max(prior_val)))
        .or_else(|| prior.map(round6))
}

#[derive(Debug, Clone)]
struct PendingNullTextRow {
    msg_id: String,
    effective_sid: String,
    texts: Vec<String>,
    raw_json_line: String,
}

#[derive(Debug, Default)]
pub(crate) struct JsonlTurnAccumulator {
    pub observed_session_id: Option<String>,
    pub assistant_texts: Vec<String>,
    text_entries: Vec<AssistantTextEntry>,
    tool_use_message_ids: HashSet<String>,
    pending_null_text_rows: Vec<PendingNullTextRow>,
    pub synthetic_texts: Vec<String>,
    per_message_usage: HashMap<String, MessageUsage>,
    distinct_message_ids: HashSet<String>,
    anon_usage_seq: usize,
    pub last_turn_context_tokens: Option<u64>,
    pub session_cost_usd: Option<f64>,
    pub cost_state_start_time: Option<u64>,
    pub quota: Option<QuotaObservation>,
    pub rate_limit_hint: Option<String>,
    pub api_error_code: String,
    /// True once any `user` record has landed in `.jsonl` for this turn (confirms the PTY
    /// accepted `\r` submission; kept strictly separate from `saw_turn_activity` so late Turn N
    /// Stop hooks still cannot prematurely finish Turn N+1).
    pub saw_user_echo: bool,
    /// Per-turn activity fence: true ONLY once a non-sidechain real `assistant` step
    /// (content/thinking/usage/synthetic notice) or `fatal_error` has been observed for this turn.
    /// Deliberately NEVER set by echoed `user` prompt records so a late `Stop` hook from Turn N
    /// cannot prematurely terminate Turn N+1 right after Turn N+1's `user` line is written.
    pub saw_turn_activity: bool,
    /// `system/turn_duration` gated behind `saw_turn_activity` (ignores stale previous-turn lines).
    pub saw_turn_duration: bool,
    /// Unconditional `system/turn_duration` observed (used for cancel / `/compact` drain).
    pub saw_raw_turn_duration: bool,
    pub saw_compact_boundary: bool,
    pub compact_post_tokens: Option<u64>,
    pub fatal_error: Option<(String, SessionErrorKind)>,
    pub fatal_error_at: Option<Instant>,
    /// Deduplication keys for `<task-notification>` records (Claude emits the same notification
    /// across `queue-operation` enqueue/dequeue and synthetic `user` lines).
    pub seen_task_notifications: HashSet<String>,
}

impl JsonlTurnAccumulator {
    fn emit_thinking_chunk<F>(effective_sid: &str, text: &str, emit: &mut F)
    where
        F: FnMut(&str, bool, bool),
    {
        let payload = if text.ends_with('\n') {
            text.to_string()
        } else {
            format!("{text}\n")
        };
        let ev = json!({
            "type": "stream_event",
            "session_id": effective_sid,
            "event": {
                "type": "content_block_delta",
                "delta": {
                    "type": "thinking_delta",
                    "thinking": payload,
                }
            }
        });
        if let Ok(line) = serde_json::to_string(&ev) {
            emit(&line, true, true);
        }
    }

    fn emit_narration_chunk<F>(effective_sid: &str, text: &str, emit: &mut F)
    where
        F: FnMut(&str, bool, bool),
    {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let ev = json!({
            "type": "parley_narration",
            "session_id": effective_sid,
            "text": trimmed,
        });
        if let Ok(line) = serde_json::to_string(&ev) {
            // Forward to streaming pipeline only; the raw assistant JSONL line is logged once verbatim.
            emit(&line, false, true);
        }
    }

    fn flush_pending_row<F>(row: PendingNullTextRow, as_narration: bool, emit: &mut F)
    where
        F: FnMut(&str, bool, bool),
    {
        if as_narration {
            for t in &row.texts {
                Self::emit_narration_chunk(&row.effective_sid, t, emit);
            }
            emit(&row.raw_json_line, true, false);
        } else {
            emit(&row.raw_json_line, true, true);
        }
    }

    fn flush_pending_except<F>(&mut self, keep_msg_id: Option<&str>, emit: &mut F)
    where
        F: FnMut(&str, bool, bool),
    {
        if self.pending_null_text_rows.is_empty() {
            return;
        }
        let mut kept = Vec::new();
        for row in self.pending_null_text_rows.drain(..) {
            if keep_msg_id.is_some_and(|k| !k.is_empty() && row.msg_id == k) {
                kept.push(row);
            } else {
                let as_thinking = self.tool_use_message_ids.contains(&row.msg_id);
                Self::flush_pending_row(row, as_thinking, emit);
            }
        }
        self.pending_null_text_rows = kept;
    }

    fn flush_pending_for_msg<F>(&mut self, msg_id: &str, as_thinking: bool, emit: &mut F)
    where
        F: FnMut(&str, bool, bool),
    {
        if self.pending_null_text_rows.is_empty() || msg_id.is_empty() {
            return;
        }
        let mut kept = Vec::new();
        for row in self.pending_null_text_rows.drain(..) {
            if row.msg_id == msg_id {
                Self::flush_pending_row(row, as_thinking, emit);
            } else {
                kept.push(row);
            }
        }
        self.pending_null_text_rows = kept;
    }

    /// Flush any buffered `stop_reason: null` text-only assistant rows at turn end.
    pub fn flush_pending<F>(&mut self, emit: &mut F)
    where
        F: FnMut(&str, bool, bool),
    {
        self.flush_pending_except(None, emit);
    }

    /// Process one `.jsonl` line. `emit(line, write_log, forward_to_stdout)` writes to the turn
    /// log when `write_log` is `true` and forwards to `on_stdout_line` when `forward_to_stdout`
    /// is `true` (keeping raw logging single-copy while stripping mid-turn narration from live UI).
    pub fn process_line<F>(&mut self, raw_line: &str, assigned_sid: &str, mut emit: F)
    where
        F: FnMut(&str, bool, bool),
    {
        let s = raw_line.trim_start_matches('\u{feff}').trim();
        if !s.starts_with('{') {
            return;
        }
        let Ok(mut val) = serde_json::from_str::<Value>(s) else {
            return;
        };
        let Some(obj) = val.as_object() else {
            return;
        };

        if let Some(sid) = obj
            .get("session_id")
            .or_else(|| obj.get("sessionId"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            self.observed_session_id = Some(sid.to_string());
        }
        let effective_sid = self
            .observed_session_id
            .as_deref()
            .filter(|v| !v.is_empty())
            .unwrap_or(assigned_sid)
            .to_string();

        match obj.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if obj.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                    return;
                }

                let is_api_error_msg = obj
                    .get("isApiErrorMessage")
                    .and_then(Value::as_bool)
                    == Some(true)
                    || obj
                        .get("message")
                        .and_then(|m| m.get("isApiErrorMessage"))
                        .and_then(Value::as_bool)
                        == Some(true);

                if let Some(ae) = obj
                    .get("api_error")
                    .or_else(|| obj.get("error"))
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    if self.api_error_code.is_empty() {
                        self.api_error_code = ae.to_string();
                    }
                }

                let mut thinking_chunks: Vec<String> = Vec::new();
                let mut narration_chunks: Vec<String> = Vec::new();
                let mut non_tool_text_chunks: Vec<String> = Vec::new();
                let mut has_ui_blocks = false;
                let mut has_text_blocks = false;
                let mut has_tool_use_blocks = false;
                let mut is_tool_use_step = false;
                let mut saw_usage = false;
                let mut is_synthetic = false;
                let mut synthetic_line_texts: Vec<String> = Vec::new();
                let mut current_msg_id = String::new();
                let mut current_stop_reason: Option<String> = None;

                if let Some(msg) = obj.get("message").and_then(Value::as_object) {
                    let msg_model = msg
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    is_synthetic = msg_model == "<synthetic>";
                    let treat_as_synthetic = is_synthetic || is_api_error_msg;
                    let msg_id = msg
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    current_msg_id = msg_id.to_string();
                    if !treat_as_synthetic && !msg_id.is_empty() {
                        self.distinct_message_ids.insert(msg_id.to_string());
                    }

                    let stop_reason = msg.get("stop_reason").and_then(Value::as_str);
                    current_stop_reason = stop_reason.map(str::to_string);
                    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                        has_tool_use_blocks = blocks
                            .iter()
                            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
                        is_tool_use_step = !treat_as_synthetic
                            && (stop_reason == Some("tool_use")
                                || has_tool_use_blocks
                                || (!msg_id.is_empty()
                                    && self.tool_use_message_ids.contains(msg_id)));
                        if is_tool_use_step && !msg_id.is_empty() {
                            self.tool_use_message_ids.insert(msg_id.to_string());
                        }
                        for b in blocks {
                            let Some(bo) = b.as_object() else {
                                continue;
                            };
                            match bo.get("type").and_then(Value::as_str) {
                                Some("thinking") => {
                                    let t = bo
                                        .get("thinking")
                                        .or_else(|| bo.get("text"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("");
                                    if !t.is_empty() && !treat_as_synthetic {
                                        thinking_chunks.push(t.to_string());
                                    }
                                }
                                Some("text") => {
                                    has_text_blocks = true;
                                    if let Some(t) = bo.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            if treat_as_synthetic {
                                                synthetic_line_texts.push(t.to_string());
                                                self.synthetic_texts.push(t.to_string());
                                            } else {
                                                self.assistant_texts.push(t.to_string());
                                                self.text_entries.push(AssistantTextEntry {
                                                    msg_id: msg_id.to_string(),
                                                    text: t.to_string(),
                                                    is_tool_use_iteration: is_tool_use_step,
                                                });
                                                if is_tool_use_step {
                                                    // Route mid-turn `tool_use` assistant prose
                                                    // into explicit narration steps (separate from
                                                    // internal `thinking` blocks and the final
                                                    // conclusion bubble).
                                                    narration_chunks.push(t.to_string());
                                                } else {
                                                    non_tool_text_chunks.push(t.to_string());
                                                    has_ui_blocks = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                Some("tool_use") => {
                                    if !treat_as_synthetic {
                                        has_ui_blocks = true;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }

                    // `<synthetic>` messages (e.g. rate-limit / API error notices) carry all-zero
                    // usage; never overwrite real `last_turn_context_tokens` or inflate accounting.
                    if !treat_as_synthetic {
                        if let Some(usage) = msg.get("usage").and_then(Value::as_object) {
                            let raw_in = usage
                                .get("input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cc = usage
                                .get("cache_creation_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cc_1h = usage
                                .get("cache_creation")
                                .and_then(|c| c.get("ephemeral_1h_input_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let cr = usage
                                .get("cache_read_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let out = usage
                                .get("output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            if raw_in + cc + cr + out > 0 {
                                saw_usage = true;
                                let key = if !msg_id.is_empty() {
                                    msg_id.to_string()
                                } else {
                                    self.anon_usage_seq += 1;
                                    format!("__anon_{}", self.anon_usage_seq)
                                };
                                let entry = self.per_message_usage.entry(key).or_default();
                                if entry.model.is_empty() && !msg_model.is_empty() {
                                    entry.model = msg_model.to_string();
                                }
                                entry.raw_input = entry.raw_input.max(raw_in);
                                entry.cache_creation = entry.cache_creation.max(cc);
                                entry.cache_creation_1h = entry.cache_creation_1h.max(cc_1h);
                                entry.cache_read = entry.cache_read.max(cr);
                                entry.output = entry.output.max(out);
                            }
                            if raw_in + cc + cr > 0 {
                                self.last_turn_context_tokens = Some(raw_in + cc + cr);
                            }
                        }
                    }
                }

                if is_synthetic || is_api_error_msg {
                    let combined = synthetic_line_texts.join("\n").trim().to_string();
                    let classify_input = if self.api_error_code.is_empty() {
                        combined.clone()
                    } else {
                        format!("{combined}\n{}", self.api_error_code)
                    };
                    if !classify_input.trim().is_empty() || is_api_error_msg {
                        let mut kind =
                            classify_claude_error(&classify_input, "", self.rate_limit_hint.clone());
                        if let SessionErrorKind::RateLimited { ref mut reset_hint } = kind {
                            if reset_hint.is_none() {
                                *reset_hint = extract_synthetic_reset_fallback(&combined);
                            }
                        }
                        let is_fatal_kind = is_api_error_msg
                            || matches!(
                                kind,
                                SessionErrorKind::RateLimited { .. }
                                    | SessionErrorKind::AuthRequired
                                    | SessionErrorKind::ContextFull
                            )
                            || !self.api_error_code.is_empty();
                        if is_fatal_kind {
                            let err_text = if !combined.is_empty() {
                                combined
                            } else if !self.api_error_code.is_empty() {
                                self.api_error_code.clone()
                            } else {
                                "Claude interactive turn reported an API error".to_string()
                            };
                            if let SessionErrorKind::RateLimited { ref reset_hint } = kind {
                                if reset_hint.is_some() {
                                    self.rate_limit_hint = reset_hint.clone();
                                }
                            }
                            self.fatal_error = Some((err_text, kind));
                            self.fatal_error_at.get_or_insert_with(Instant::now);
                        }
                    }
                    if !synthetic_line_texts.is_empty() || self.fatal_error.is_some() {
                        self.saw_turn_activity = true;
                    }
                    // Write synthetic / API-error notices to the turn log ONLY (never forward to
                    // `on_stdout_line`, preventing error text duplication in chat bubble `content_md`).
                    self.flush_pending(&mut emit);
                    if let Some(m) = val.as_object_mut() {
                        m.entry("session_id".to_string())
                            .or_insert_with(|| Value::String(effective_sid));
                    }
                    if let Ok(line) = serde_json::to_string(&val) {
                        emit(&line, true, false);
                    }
                    return;
                }

                if has_ui_blocks
                    || !thinking_chunks.is_empty()
                    || !narration_chunks.is_empty()
                    || saw_usage
                {
                    self.saw_turn_activity = true;
                }

                // Resolve buffered `stop_reason: null` text rows before emitting this row:
                // - Any different `msg_id` has completed without a `tool_use` -> flush as text.
                // - Same `msg_id` with `is_tool_use_step` -> retroactively flush as narration.
                // - Same `msg_id` with an explicit non-tool `stop_reason` -> flush as text.
                self.flush_pending_except(
                    (!current_msg_id.is_empty()).then_some(current_msg_id.as_str()),
                    &mut emit,
                );
                if !current_msg_id.is_empty() {
                    if is_tool_use_step {
                        self.flush_pending_for_msg(&current_msg_id, true, &mut emit);
                    } else if current_stop_reason.is_some() {
                        self.flush_pending_for_msg(&current_msg_id, false, &mut emit);
                    }
                }

                for t in &thinking_chunks {
                    Self::emit_thinking_chunk(&effective_sid, t, &mut emit);
                }
                for t in &narration_chunks {
                    Self::emit_narration_chunk(&effective_sid, t, &mut emit);
                }

                let should_buffer_null_text = !is_tool_use_step
                    && !has_tool_use_blocks
                    && current_stop_reason.is_none()
                    && !current_msg_id.is_empty()
                    && !non_tool_text_chunks.is_empty();

                if should_buffer_null_text {
                    if let Some(m) = val.as_object_mut() {
                        m.entry("session_id".to_string())
                            .or_insert_with(|| Value::String(effective_sid.clone()));
                    }
                    if let Ok(raw_json_line) = serde_json::to_string(&val) {
                        self.pending_null_text_rows.push(PendingNullTextRow {
                            msg_id: current_msg_id,
                            effective_sid,
                            texts: non_tool_text_chunks,
                            raw_json_line,
                        });
                    }
                } else if has_ui_blocks {
                    if let Some(m) = val.as_object_mut() {
                        m.entry("session_id".to_string())
                            .or_insert_with(|| Value::String(effective_sid));
                    }
                    if is_tool_use_step && has_tool_use_blocks && has_text_blocks {
                        // Mixed `text` + `tool_use` line: log raw line ONCE verbatim, then forward
                        // the filtered `tool_use`-only line to stdout WITHOUT re-logging.
                        if let Ok(raw_logged) = serde_json::to_string(&val) {
                            emit(&raw_logged, true, false);
                        }
                        let mut filtered = val.clone();
                        if let Some(blocks) = filtered
                            .get_mut("message")
                            .and_then(|m| m.get_mut("content"))
                            .and_then(Value::as_array_mut)
                        {
                            blocks.retain(|b| {
                                b.get("type").and_then(Value::as_str) != Some("text")
                            });
                        }
                        if let Ok(line) = serde_json::to_string(&filtered) {
                            emit(&line, false, true);
                        }
                    } else if let Ok(line) = serde_json::to_string(&val) {
                        // Either `tool_use`-only (zero stripped `text` blocks) or final assistant
                        // text: write to log ONCE and forward to stdout ONCE.
                        emit(&line, true, true);
                    }
                } else if is_tool_use_step
                    && (!thinking_chunks.is_empty() || !narration_chunks.is_empty())
                {
                    if let Some(m) = val.as_object_mut() {
                        m.entry("session_id".to_string())
                            .or_insert_with(|| Value::String(effective_sid));
                    }
                    if let Ok(raw_logged) = serde_json::to_string(&val) {
                        emit(&raw_logged, true, false);
                    }
                }
            }
            Some("user") => {
                self.flush_pending(&mut emit);
                let is_meta = obj.get("isMeta").and_then(Value::as_bool) == Some(true);
                let is_sidechain = obj.get("isSidechain").and_then(Value::as_bool) == Some(true);
                let is_synthetic_flag = obj
                    .get("isSynthetic")
                    .or_else(|| obj.get("is_synthetic"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let content_val = obj.get("message").and_then(|m| m.get("content"));
                let has_tool_result = content_val
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                    })
                    .unwrap_or(false);
                let user_text = extract_user_message_plain_text(content_val);
                let trimmed_user_text = user_text.trim();
                let is_task_notification = trimmed_user_text.contains("<task-notification>");
                if is_task_notification {
                    emit_task_notification_step(
                        &effective_sid,
                        trimmed_user_text,
                        &mut self.seen_task_notifications,
                        &mut emit,
                    );
                }
                let is_synthetic_user_text = trimmed_user_text.is_empty()
                    || trimmed_user_text.starts_with("[Request interrupted by user")
                    || trimmed_user_text.starts_with("<local-command-stdout>")
                    || is_task_notification;
                // Only confirm prompt submission on real non-tool_result, non-meta, non-synthetic
                // user prompt lines so late Turn-N `tool_result` or interrupt records never
                // prematurely disarm the post-submit watchdog.
                if !has_tool_result && !is_meta && !is_sidechain && !is_synthetic_flag && !is_synthetic_user_text {
                    self.saw_user_echo = true;
                }
                if has_tool_result {
                    if let Some(m) = val.as_object_mut() {
                        m.entry("session_id".to_string())
                            .or_insert_with(|| Value::String(effective_sid));
                    }
                    if let Ok(line) = serde_json::to_string(&val) {
                        emit(&line, true, true);
                    }
                }
            }
            Some("queue-operation") | Some("attachment") => {
                if s.contains("<task-notification>") {
                    let text = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or(s);
                    emit_task_notification_step(
                        &effective_sid,
                        text,
                        &mut self.seen_task_notifications,
                        &mut emit,
                    );
                }
            }
            Some("cost-state") => {
                if let Some(cost) = obj
                    .get("totalCostUSD")
                    .or_else(|| obj.get("total_cost_usd"))
                    .and_then(Value::as_f64)
                {
                    if cost.is_finite() && cost >= 0.0 {
                        self.session_cost_usd = Some(cost);
                        self.cost_state_start_time = obj
                            .get("startTime")
                            .or_else(|| obj.get("start_time"))
                            .and_then(Value::as_u64);
                    }
                }
                if let Some(m) = val.as_object_mut() {
                    m.entry("session_id".to_string())
                        .or_insert_with(|| Value::String(effective_sid));
                }
                if let Ok(line) = serde_json::to_string(&val) {
                    emit(&line, true, true);
                }
            }
            Some("system") => {
                self.flush_pending(&mut emit);
                match obj.get("subtype").and_then(Value::as_str) {
                    Some("turn_duration") => {
                        self.saw_raw_turn_duration = true;
                        if self.saw_turn_activity || self.fatal_error.is_some() {
                            self.saw_turn_duration = true;
                        }
                    }
                    Some("compact_boundary") => {
                        self.saw_compact_boundary = true;
                        let md = obj
                            .get("compact_metadata")
                            .or_else(|| obj.get("compactMetadata"));
                        if let Some(pt) = md
                            .and_then(|m| m.get("post_tokens").or_else(|| m.get("postTokens")))
                            .and_then(Value::as_u64)
                        {
                            self.compact_post_tokens = Some(pt);
                        }
                    }
                    _ => {}
                }
                if let Some(m) = val.as_object_mut() {
                    m.entry("session_id".to_string())
                        .or_insert_with(|| Value::String(effective_sid));
                }
                if let Ok(line) = serde_json::to_string(&val) {
                    emit(&line, true, true);
                }
            }
            Some("rate_limit_event") => {
                if let Some(info) = obj
                    .get("rate_limit_info")
                    .or_else(|| obj.get("info"))
                    .and_then(Value::as_object)
                {
                    let is_rejected = |o: Option<&Value>| {
                        o.and_then(|o| o.get("status")).and_then(Value::as_str) == Some("rejected")
                    };
                    let windows = info.get("unifiedWindows").and_then(Value::as_object);
                    let top_rejected =
                        info.get("status").and_then(Value::as_str) == Some("rejected");
                    let rejected = top_rejected
                        || windows.is_some_and(|w| w.values().any(|v| is_rejected(Some(v))));
                    if rejected {
                        let hint = info
                            .get("resetsAt")
                            .or_else(|| info.get("resets_at"))
                            .or_else(|| info.get("reset_after"))
                            .and_then(|v| {
                                v.as_str()
                                    .map(str::to_string)
                                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                            });
                        let window_reset = windows.and_then(|w| {
                            w.values()
                                .filter(|v| is_rejected(Some(v)))
                                .find_map(|v| {
                                    v.get("resetsAt")
                                        .or_else(|| v.get("resets_at"))
                                        .or_else(|| v.get("reset_after"))
                                })
                                .and_then(|v| {
                                    v.as_str()
                                        .map(str::to_string)
                                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                                })
                        });
                        let best = if top_rejected {
                            hint.or(window_reset)
                        } else {
                            window_reset.or(hint)
                        };
                        self.rate_limit_hint = Some(best.unwrap_or_default());
                    }
                    if let Some((util, resets_at)) = five_hour_utilization(info) {
                        let q = self.quota.get_or_insert(QuotaObservation {
                            five_hour_start: util,
                            five_hour_end: util,
                            resets_at,
                            observed_at: unix_now_secs(),
                        });
                        q.five_hour_end = util;
                        q.observed_at = unix_now_secs();
                        if resets_at > 0 {
                            q.resets_at = resets_at;
                        }
                    }
                }
                if let Ok(line) = serde_json::to_string(&val) {
                    emit(&line, true, true);
                }
            }
            _ => {}
        }
    }

    /// Fold one `assistant` JSON record from `<session_dir>/subagents/agent-<id>.jsonl` into
    /// this turn's token/call/cost totals WITHOUT filtering `isSidechain: true` and WITHOUT
    /// touching parent `last_turn_context_tokens` or parent `assistant_texts`.
    pub fn process_subagent_assistant_val(
        &mut self,
        agent_id: &str,
        val: &Value,
        seen_tool_ids: &mut HashSet<String>,
        tool_count: &mut usize,
    ) {
        let Some(obj) = val.as_object() else {
            return;
        };
        if obj.get("type").and_then(Value::as_str) != Some("assistant") {
            return;
        }
        let is_api_error_msg = obj
            .get("isApiErrorMessage")
            .and_then(Value::as_bool)
            == Some(true)
            || obj
                .get("message")
                .and_then(|m| m.get("isApiErrorMessage"))
                .and_then(Value::as_bool)
                == Some(true);
        if is_api_error_msg {
            return;
        }
        let Some(msg) = obj.get("message").and_then(Value::as_object) else {
            return;
        };
        let msg_model = msg.get("model").and_then(Value::as_str).unwrap_or("");
        if msg_model == "<synthetic>" {
            return;
        }
        let msg_id = msg
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        if !msg_id.is_empty() {
            self.distinct_message_ids
                .insert(format!("sub:{agent_id}:{msg_id}"));
        }

        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(tid) = b.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
                    {
                        if seen_tool_ids.insert(tid.to_string()) {
                            *tool_count += 1;
                        }
                    } else {
                        *tool_count += 1;
                    }
                }
            }
        }

        if let Some(usage) = msg.get("usage").and_then(Value::as_object) {
            let raw_in = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cc = usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cc_1h = usage
                .get("cache_creation")
                .and_then(|c| c.get("ephemeral_1h_input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cr = usage
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let out = usage
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if raw_in + cc + cr + out > 0 {
                let key = if !msg_id.is_empty() {
                    format!("sub:{agent_id}:{msg_id}")
                } else {
                    self.anon_usage_seq += 1;
                    format!("__sub_anon_{agent_id}_{}", self.anon_usage_seq)
                };
                let entry = self.per_message_usage.entry(key).or_default();
                if entry.model.is_empty() && !msg_model.is_empty() {
                    entry.model = msg_model.to_string();
                }
                entry.raw_input = entry.raw_input.max(raw_in);
                entry.cache_creation = entry.cache_creation.max(cc);
                entry.cache_creation_1h = entry.cache_creation_1h.max(cc_1h);
                entry.cache_read = entry.cache_read.max(cr);
                entry.output = entry.output.max(out);
            }
        }
    }

    pub fn totals(&self) -> (i64, i64, i64, Option<u64>, Option<u32>) {
        if self.per_message_usage.is_empty() {
            let api_calls = (!self.distinct_message_ids.is_empty())
                .then(|| self.distinct_message_ids.len() as u32);
            return (0, 0, 0, None, api_calls);
        }
        let mut raw_in_sum: u64 = 0;
        let mut cc_sum: u64 = 0;
        let mut cr_sum: u64 = 0;
        let mut out_sum: u64 = 0;
        for u in self.per_message_usage.values() {
            raw_in_sum = raw_in_sum.saturating_add(u.raw_input);
            cc_sum = cc_sum.saturating_add(u.cache_creation);
            cr_sum = cr_sum.saturating_add(u.cache_read);
            out_sum = out_sum.saturating_add(u.output);
        }
        let input_tokens = raw_in_sum.saturating_add(cc_sum).min(i64::MAX as u64) as i64;
        let cache_read_tokens = cr_sum.min(i64::MAX as u64) as i64;
        let output_tokens = out_sum.min(i64::MAX as u64) as i64;
        let api_calls = (!self.distinct_message_ids.is_empty())
            .then(|| self.distinct_message_ids.len() as u32);
        (
            input_tokens,
            cache_read_tokens,
            output_tokens,
            Some(cc_sum),
            api_calls,
        )
    }

    /// Return the clean final assistant reply text for this turn: when a multi-step tool turn
    /// ends with non-`tool_use` text block(s), use ONLY those final turn-end blocks (avoiding
    /// prepending mid-turn English narration onto the final reply). Falls back cleanly to joined
    /// `assistant_texts` if no non-`tool_use` text was emitted (e.g., cancelled/partial turn).
    pub fn final_response_text(&self) -> String {
        let non_tool: Vec<&str> = self
            .text_entries
            .iter()
            .filter(|e| {
                !e.is_tool_use_iteration
                    && (e.msg_id.is_empty() || !self.tool_use_message_ids.contains(&e.msg_id))
            })
            .map(|e| e.text.as_str())
            .collect();
        let joined = if !non_tool.is_empty() {
            non_tool.join("\n")
        } else {
            self.assistant_texts.join("\n")
        };
        joined.trim().to_string()
    }

    /// Estimate per-turn USD cost from deduplicated per-message token counts and models.
    pub fn estimated_turn_cost_usd(&self, fallback_model: &str) -> Option<f64> {
        if self.per_message_usage.is_empty() {
            return None;
        }
        let mut total = 0.0f64;
        let mut any = false;
        for u in self.per_message_usage.values() {
            let model = if u.model.trim().is_empty() {
                fallback_model
            } else {
                u.model.as_str()
            };
            let cc_1h = u.cache_creation_1h.min(u.cache_creation);
            let cc_5m = u.cache_creation.saturating_sub(cc_1h);
            if let Some(c) = estimate_claude_tokens_cost_usd(
                model,
                u.raw_input,
                cc_5m,
                cc_1h,
                u.cache_read,
                u.output,
            ) {
                total += c;
                any = true;
            }
        }
        if any && total.is_finite() && total > 0.0 {
            Some((total * 1_000_000.0).round() / 1_000_000.0)
        } else {
            None
        }
    }
}

fn extract_user_message_plain_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for b in arr {
            if b.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        parts.push(t);
                    }
                }
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn emit_subagent_progress_step<F>(
    effective_sid: &str,
    kind: &str,
    label: &str,
    detail: &str,
    about: Value,
    emit: &mut F,
) where
    F: FnMut(&str, bool, bool),
{
    let mut ev = json!({
        "type": "parley_subagent_step",
        "session_id": effective_sid,
        "kind": kind,
        "label": label,
        "detail": detail,
    });
    if let (Some(ev), Value::Object(about)) = (ev.as_object_mut(), about) {
        ev.extend(about);
    }
    if let Ok(line) = serde_json::to_string(&ev) {
        emit(&line, true, true);
    }
}

/// Show a permission prompt that was answered with Yes as a step of the reply, and log it.
fn note_permission_approved<F>(
    cfg: &ParleyConfig,
    session_id: &str,
    answered_by: &str,
    text: &str,
    emit: &mut F,
) where
    F: FnMut(&str, bool, bool),
{
    crate::usage_log::append_usage_event(
        cfg,
        "permission_prompt",
        json!({ "session_id": session_id, "answer": "yes", "answered_by": answered_by, "text": text }),
    );
    emit_subagent_progress_step(
        session_id,
        "info",
        PERMISSION_AUTO_APPROVED_LABEL,
        text,
        Value::Null,
        emit,
    );
}

fn extract_xml_tag_value<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)?;
    let after = &text[start + open.len()..];
    after
        .find(&close)
        .map(|end| after[..end].trim())
        .filter(|s| !s.is_empty())
}

fn emit_task_notification_step<F>(
    effective_sid: &str,
    text: &str,
    seen: &mut HashSet<String>,
    emit: &mut F,
) where
    F: FnMut(&str, bool, bool),
{
    let task_id = extract_xml_tag_value(text, "task-id");
    let summary = extract_xml_tag_value(text, "summary");
    let status = extract_xml_tag_value(text, "status");

    let dedup_key = if let Some(tid) = task_id {
        format!("id:{tid}:{}", status.unwrap_or(""))
    } else {
        format!("sum:{}:{}", summary.unwrap_or(""), status.unwrap_or(""))
    };
    if !seen.insert(dedup_key) {
        return;
    }

    let is_bg_command = summary
        .map(|s| s.to_ascii_lowercase().starts_with("background command"))
        .unwrap_or(false);
    let label = if is_bg_command {
        "Background command finished"
    } else {
        "Subagent finished"
    };
    let detail = match (summary, status) {
        (Some(sum), Some(st)) => format!("{sum} ({st})"),
        (Some(sum), None) => sum.to_string(),
        (None, Some(st)) => format!("Task {st}"),
        (None, None) => {
            if is_bg_command {
                "Background command finished".to_string()
            } else {
                "Background subagent finished".to_string()
            }
        }
    };
    let truncated: String = detail.chars().take(220).collect();
    // A subagent's task id is its agent id.
    let about = match task_id.filter(|_| !is_bg_command) {
        Some(id) => json!({ "agent_id": id, "status": status.unwrap_or("completed") }),
        None => Value::Null,
    };
    emit_subagent_progress_step(effective_sid, "info", label, &truncated, about, emit);
}

fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut i = 0usize;
    while i <= limit {
        if let Some(rel) = haystack[i..=limit].iter().position(|&b| b == first) {
            let pos = i + rel;
            if &haystack[pos..pos + needle.len()] == needle {
                return true;
            }
            i = pos + 1;
        } else {
            break;
        }
    }
    false
}

/// Incremental file tailer that safely buffers incomplete trailing lines across reads.
pub(crate) struct IncrementalJsonlTailer {
    path: Option<PathBuf>,
    offset: u64,
    partial: Vec<u8>,
}

impl IncrementalJsonlTailer {
    pub fn new(path: Option<PathBuf>, initial_offset: u64) -> Self {
        Self {
            path,
            offset: initial_offset,
            partial: Vec::new(),
        }
    }

    pub fn set_path_if_none(&mut self, path: PathBuf) {
        if self.path.is_none() {
            self.path = Some(path);
        }
    }

    pub fn has_path(&self) -> bool {
        self.path.is_some()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Read any newly appended bytes and return newly completed UTF-8 lines.
    /// Returns `(completed_lines, bytes_read)`.
    pub fn poll_lines(&mut self) -> (Vec<String>, usize) {
        let Some(path) = self.path.as_ref() else {
            return (Vec::new(), 0);
        };
        let Ok(mut file) = File::open(path) else {
            return (Vec::new(), 0);
        };
        let Ok(meta) = file.metadata() else {
            return (Vec::new(), 0);
        };
        let len = meta.len();
        if len < self.offset {
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset {
            return (Vec::new(), 0);
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return (Vec::new(), 0);
        }
        let mut chunk = Vec::new();
        let Ok(read_bytes) = file.read_to_end(&mut chunk) else {
            return (Vec::new(), 0);
        };
        if read_bytes == 0 {
            return (Vec::new(), 0);
        }
        self.offset = self.offset.saturating_add(read_bytes as u64);
        self.partial.extend_from_slice(&chunk);

        let mut lines = Vec::new();
        while let Some(nl_pos) = self.partial.iter().position(|&b| b == b'\n') {
            let mut raw = self.partial.drain(..=nl_pos).collect::<Vec<u8>>();
            while matches!(raw.last(), Some(b'\n' | b'\r')) {
                raw.pop();
            }
            lines.push(String::from_utf8_lossy(&raw).into_owned());
        }
        (lines, read_bytes)
    }

    /// Flush any remaining buffered partial line when a process exits unexpectedly.
    pub fn drain_partial_tail(&mut self) -> Option<String> {
        if self.partial.is_empty() {
            return None;
        }
        let mut raw = std::mem::take(&mut self.partial);
        while matches!(raw.last(), Some(b'\n' | b'\r')) {
            raw.pop();
        }
        if raw.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&raw).into_owned())
        }
    }
}

#[derive(Debug, Default)]
struct SubagentFileState {
    agent_id: String,
    parsed_offset: u64,
    last_seen_len: u64,
    description: String,
    agent_type: String,
    tool_use_id: String,
    meta_loaded: bool,
    meta_finished: bool,
    seen_tool_ids: HashSet<String>,
    tool_count: usize,
    last_emitted_tool_count: usize,
    emitted_started: bool,
    emitted_finished: bool,
}

/// Zero-double-count, bounded-RAM incremental tailer for `<session_dir>/subagents/agent-*.jsonl`.
///
/// - Snapshots pre-turn EOF byte offsets for all existing `agent-*.jsonl` files right beside the
///   parent transcript `initial_offset` so prior turns are never re-read and resumed subagents
///   (`SendMessage`) only contribute bytes appended during *this* turn.
/// - Newly spawned `agent-*.jsonl` files discovered mid-turn start at offset `0`.
/// - Streams chunks in 64 KiB slices and discards non-`assistant` giant lines (e.g. 73 MB
///   base64-image `user` / `api-request-blob` rows) after 16 KiB so RAM never spikes.
pub(crate) struct SubagentJsonlTracker {
    subagents_dir: Option<PathBuf>,
    files: HashMap<PathBuf, SubagentFileState>,
}

impl SubagentJsonlTracker {
    pub fn from_session_jsonl(parent_jsonl: Option<&Path>) -> Self {
        let mut tracker = Self {
            subagents_dir: parent_jsonl.map(Self::subagents_dir_for_jsonl),
            files: HashMap::new(),
        };
        tracker.snapshot_existing_offsets();
        tracker
    }

    pub fn subagents_dir_for_jsonl(parent_jsonl: &Path) -> PathBuf {
        parent_jsonl.with_extension("").join("subagents")
    }

    pub fn set_session_jsonl_if_none(&mut self, parent_jsonl: Option<&Path>) {
        if self.subagents_dir.is_none() {
            if let Some(p) = parent_jsonl {
                self.subagents_dir = Some(Self::subagents_dir_for_jsonl(p));
            }
        }
    }

    fn parse_agent_id(file_name: &str) -> Option<String> {
        let stem = file_name.strip_prefix("agent-")?.strip_suffix(".jsonl")?;
        if stem.is_empty() || stem.contains(['/', '\\', '\0']) {
            return None;
        }
        Some(stem.to_string())
    }

    fn snapshot_existing_offsets(&mut self) {
        let Some(dir) = self.subagents_dir.clone() else {
            return;
        };
        if !dir.is_dir() || is_symlink_or_reparse(&dir) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_symlink_or_reparse(&path) {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(agent_id) = Self::parse_agent_id(fname) else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let len = meta.len();
            self.files.insert(
                path,
                SubagentFileState {
                    agent_id,
                    parsed_offset: len,
                    last_seen_len: len,
                    emitted_started: true, // Pre-existing subagent from an earlier turn.
                    ..Default::default()
                },
            );
        }
    }

    fn refresh_meta(subagents_dir: &Path, state: &mut SubagentFileState) {
        if state.meta_loaded && state.meta_finished {
            return;
        }
        let meta_path = subagents_dir.join(format!("agent-{}.meta.json", state.agent_id));
        if !meta_path.is_file() || is_symlink_or_reparse(&meta_path) {
            return;
        }
        let Ok(raw) = std::fs::read_to_string(&meta_path) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
            return;
        };
        let Some(obj) = val.as_object() else {
            return;
        };
        if let Some(desc) = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            state.description = desc.to_string();
        }
        if let Some(atype) = obj
            .get("agentType")
            .or_else(|| obj.get("agent_type"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            state.agent_type = atype.to_string();
        }
        if let Some(id) = obj.get("toolUseId").and_then(Value::as_str) {
            state.tool_use_id = id.to_string();
        }
        if obj.get("finished").and_then(Value::as_bool) == Some(true) {
            state.meta_finished = true;
        }
        state.meta_loaded = true;
    }

    fn format_step_label(state: &SubagentFileState) -> String {
        if !state.agent_type.is_empty() {
            format!("Subagent ({})", state.agent_type)
        } else {
            "Subagent".to_string()
        }
    }

    /// What the subagent list needs to know (see `rooms::subagents`).
    fn about(state: &SubagentFileState, path: &Path) -> Value {
        json!({
            "agent_id": state.agent_id,
            "tool_use_id": state.tool_use_id,
            "description": state.description,
            "agent_type": state.agent_type,
            "status": if state.meta_finished { "completed" } else { "" },
            "log_path": path.to_string_lossy(),
        })
    }

    fn format_step_detail(state: &SubagentFileState, include_done: bool) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !state.description.is_empty() {
            let desc: String = state.description.chars().take(160).collect();
            parts.push(desc);
        } else {
            let short_id: String = state.agent_id.chars().take(12).collect();
            parts.push(format!("agent-{short_id}"));
        }
        if state.tool_count > 0 {
            let unit = if state.tool_count == 1 { "tool" } else { "tools" };
            parts.push(format!("{} {unit}", state.tool_count));
        }
        if include_done {
            parts.push("done".to_string());
        }
        parts.join(" · ")
    }

    fn poll_single_file<F>(
        subagents_dir: &Path,
        path: &Path,
        state: &mut SubagentFileState,
        acc: &mut JsonlTurnAccumulator,
        session_id: &str,
        emit: &mut F,
    ) -> usize
    where
        F: FnMut(&str, bool, bool),
    {
        if is_symlink_or_reparse(path) {
            return 0;
        }
        let Ok(mut file) = File::open(path) else {
            return 0;
        };
        let Ok(meta) = file.metadata() else {
            return 0;
        };
        if !meta.is_file() {
            return 0;
        }
        let len = meta.len();
        if len < state.parsed_offset {
            state.parsed_offset = 0;
            state.last_seen_len = 0;
        }
        let growth = len.saturating_sub(state.last_seen_len);
        state.last_seen_len = len;

        let had_activity_this_turn = growth > 0 || !state.emitted_started;
        if had_activity_this_turn || (state.emitted_started && !state.emitted_finished && state.tool_count > 0) {
            Self::refresh_meta(subagents_dir, state);
        }

        if len > state.parsed_offset && file.seek(SeekFrom::Start(state.parsed_offset)).is_ok() {
            let mut read_buf = [0u8; 65_536];
            let mut line_buf: Vec<u8> = Vec::new();
            let mut line_discarded = false;
            let mut cursor_offset = state.parsed_offset;

            loop {
                match file.read(&mut read_buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let chunk = &read_buf[..n];
                        let mut pos = 0usize;
                        while pos < n {
                            if let Some(rel_nl) = chunk[pos..].iter().position(|&b| b == b'\n') {
                                let seg = &chunk[pos..pos + rel_nl];
                                if !line_discarded {
                                    if line_buf.len().saturating_add(seg.len())
                                        <= SUBAGENT_MAX_PARSE_LINE_BYTES
                                    {
                                        line_buf.extend_from_slice(seg);
                                    } else {
                                        line_discarded = true;
                                        line_buf.clear();
                                        line_buf.shrink_to(0);
                                    }
                                }
                                cursor_offset = cursor_offset.saturating_add((rel_nl + 1) as u64);
                                state.parsed_offset = cursor_offset;

                                if !line_discarded && !line_buf.is_empty() {
                                    while matches!(line_buf.last(), Some(b'\r' | b'\n')) {
                                        line_buf.pop();
                                    }
                                    // Fast substring check before JSON parsing so non-assistant
                                    // lines (`user`, `progress`, `system`, base64 blobs) never
                                    // incur serde_json parsing overhead.
                                    if bytes_contains(&line_buf, b"\"assistant\"")
                                        && (bytes_contains(&line_buf, b"\"usage\"")
                                            || bytes_contains(&line_buf, b"\"tool_use\""))
                                    {
                                        if let Ok(val) = serde_json::from_slice::<Value>(&line_buf)
                                        {
                                            acc.process_subagent_assistant_val(
                                                &state.agent_id,
                                                &val,
                                                &mut state.seen_tool_ids,
                                                &mut state.tool_count,
                                            );
                                        }
                                    }
                                }
                                line_buf.clear();
                                line_discarded = false;
                                pos += rel_nl + 1;
                            } else {
                                let seg = &chunk[pos..];
                                if !line_discarded {
                                    if line_buf.len().saturating_add(seg.len())
                                        <= SUBAGENT_MAX_PARSE_LINE_BYTES
                                    {
                                        line_buf.extend_from_slice(seg);
                                        if line_buf.len() >= SUBAGENT_EARLY_DISCARD_BYTES
                                            && !bytes_contains(&line_buf, b"\"assistant\"")
                                        {
                                            line_discarded = true;
                                            line_buf.clear();
                                            line_buf.shrink_to(0);
                                        }
                                    } else {
                                        line_discarded = true;
                                        line_buf.clear();
                                        line_buf.shrink_to(0);
                                    }
                                }
                                cursor_offset = cursor_offset.saturating_add(seg.len() as u64);
                                pos = n;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        if growth > 0 && !state.emitted_started {
            let label = Self::format_step_label(state);
            let detail = Self::format_step_detail(state, state.meta_finished);
            emit_subagent_progress_step(session_id, "tool", &label, &detail, Self::about(state, path), emit);
            state.emitted_started = true;
            state.last_emitted_tool_count = state.tool_count;
            if state.meta_finished {
                state.emitted_finished = true;
            }
        } else if state.tool_count > state.last_emitted_tool_count
            && (state.tool_count == 1
                || state.tool_count.saturating_sub(state.last_emitted_tool_count) >= 3
                || state.meta_finished)
        {
            let label = Self::format_step_label(state);
            let detail = Self::format_step_detail(state, state.meta_finished);
            emit_subagent_progress_step(session_id, "tool", &label, &detail, Self::about(state, path), emit);
            state.last_emitted_tool_count = state.tool_count;
            if state.meta_finished {
                state.emitted_finished = true;
            }
        } else if state.meta_finished && !state.emitted_finished && (growth > 0 || state.tool_count > 0)
        {
            let label = Self::format_step_label(state);
            let detail = Self::format_step_detail(state, true);
            emit_subagent_progress_step(session_id, "info", &label, &detail, Self::about(state, path), emit);
            state.emitted_finished = true;
        }

        growth.min(usize::MAX as u64) as usize
    }

    /// Scan `<session_dir>/subagents/agent-*.jsonl` for new bytes appended during this turn.
    /// Returns total bytes grown across all subagent files (for `idle_timeout` liveness).
    pub fn poll<F>(
        &mut self,
        acc: &mut JsonlTurnAccumulator,
        session_id: &str,
        emit: &mut F,
    ) -> usize
    where
        F: FnMut(&str, bool, bool),
    {
        let Some(dir) = self.subagents_dir.clone() else {
            return 0;
        };
        if !dir.is_dir() || is_symlink_or_reparse(&dir) {
            return 0;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return 0;
        };
        let mut discovered: Vec<(PathBuf, String)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if is_symlink_or_reparse(&path) {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(agent_id) = Self::parse_agent_id(fname) else {
                continue;
            };
            discovered.push((path, agent_id));
        }
        discovered.sort_by(|a, b| a.1.cmp(&b.1));

        let mut total_growth = 0usize;
        for (path, agent_id) in discovered {
            let state = self.files.entry(path.clone()).or_insert_with(|| SubagentFileState {
                agent_id,
                parsed_offset: 0,
                last_seen_len: 0,
                emitted_started: false,
                ..Default::default()
            });
            total_growth = total_growth.saturating_add(Self::poll_single_file(
                &dir,
                &path,
                state,
                acc,
                session_id,
                emit,
            ));
        }
        total_growth
    }
}

// ---------------------------------------------------------------------------
// Live PTY Session & Pool Implementation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct PtyLaunchConfig {
    cwd: PathBuf,
    model: String,
    effort: String,
    isolate_claude_home: bool,
    inherit_user_mcp_and_skills: bool,
    use_user_setting_source: bool,
    disable_all_tools: bool,
    system_prompt: Option<String>,
    claude_autocompact_tokens: u64,
}

impl PtyLaunchConfig {
    /// Compare launch configs when deciding whether a warm live PTY can be reused on resume.
    /// Includes `system_prompt` because `claude.exe` 2.1.347 rewrites `prompt_snapshot` from the
    /// live process's launch flags on `--resume` — reusing a process launched with `None` (e.g. an
    /// unpooled `/compact` without room prompt) would strip the room protocol for subsequent turns,
    /// while normal resumed room turns share the byte-identical `frozen_system_prompt` and reuse
    /// the warm PID with zero restarts.
    ///
    /// Note: interactive ConPTY deliberately does NOT pass `--add-dir` (it always runs with
    /// `--dangerously-skip-permissions` + Parley's `PreToolUse` hook, which never blocks `Read`,
    /// whereas Claude Code 2.1.348 pops a blocking `"Adding a new directory"` trust modal for any
    /// untrusted `--add-dir` path such as `<PARLEY_HOME>/data/rooms/<rid>/attachments`).
    fn matches_for_resume(&self, other: &Self) -> bool {
        self.cwd == other.cwd
            && self.model == other.model
            && self.effort == other.effort
            && self.isolate_claude_home == other.isolate_claude_home
            && self.inherit_user_mcp_and_skills == other.inherit_user_mcp_and_skills
            && self.use_user_setting_source == other.use_user_setting_source
            && self.disable_all_tools == other.disable_all_tools
            && self.system_prompt == other.system_prompt
            && self.claude_autocompact_tokens == other.claude_autocompact_tokens
    }
}

enum PreInputScreenCheck {
    Ready,
    Cancelled,
    FatalDialog(String, SessionErrorKind),
    DirtyNeedsRelaunch(String),
}

struct PtyScreenState {
    parser: vt100::Parser,
    raw_tail: VecDeque<u8>,
    alive: bool,
    exit_code: Option<i32>,
    updated_at: String,
}

pub(crate) struct LivePtySession {
    session_id: String,
    instance_id: String,
    generation: u64,
    launch_cfg: PtyLaunchConfig,
    pool: Weak<PoolInner>,
    parley_home: PathBuf,
    active_claude_dir: PathBuf,
    mode_state_path: PathBuf,
    stop_marker_path: PathBuf,
    settings_path: PathBuf,
    staged_sysprompt_path: Mutex<Option<PathBuf>>,
    prompt_files: Mutex<Vec<PathBuf>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    job: Mutex<PtyJobObject>,
    screen: Arc<Mutex<PtyScreenState>>,
    last_used_at: Mutex<Instant>,
    last_stop: Mutex<StopMarkerState>,
    last_process_cost_usd: Mutex<f64>,
    active_users: AtomicUsize,
    retire_after_turn: AtomicBool,
    shared_slot_released: AtomicBool,
    closed_state: (Mutex<bool>, Condvar),
    turn_mutex: Mutex<()>,
}

impl LivePtySession {
    fn is_alive(&self) -> bool {
        // Strict single-lock discipline: NEVER hold `screen` and `child` simultaneously.
        {
            let st = self.screen.lock().expect("pty screen lock");
            if !st.alive {
                return false;
            }
        }
        let exited = self
            .child
            .lock()
            .ok()
            .and_then(|mut child| child.try_wait().ok().flatten())
            .map(|status| status.exit_code() as i32);
        if let Some(code) = exited {
            let mut st = self.screen.lock().expect("pty screen lock");
            st.alive = false;
            st.exit_code = Some(code);
            st.updated_at = utc_now_iso();
            return false;
        }
        true
    }

    fn touch(&self) {
        *self.last_used_at.lock().expect("pty last_used lock") = Instant::now();
    }

    fn idle_elapsed(&self) -> Duration {
        self.last_used_at
            .lock()
            .expect("pty last_used lock")
            .elapsed()
    }

    fn advance_last_stop(&self, state: StopMarkerState) -> StopMarkerState {
        let mut guard = self.last_stop.lock().expect("pty last_stop lock");
        *guard = guard.max_with(state);
        *guard
    }

    fn last_process_cost(&self) -> f64 {
        *self
            .last_process_cost_usd
            .lock()
            .expect("pty process cost lock")
    }

    fn advance_process_cost(&self, val: f64) {
        if !val.is_finite() || val < 0.0 {
            return;
        }
        let rounded = (val * 1_000_000.0).round() / 1_000_000.0;
        let mut guard = self
            .last_process_cost_usd
            .lock()
            .expect("pty process cost lock");
        if rounded > *guard {
            *guard = rounded;
        }
    }

    fn job_accounting(&self) -> Option<(u64, u64)> {
        self.job.lock().ok().and_then(|j| j.accounting())
    }

    fn job_active_processes(&self) -> Option<u32> {
        self.job.lock().ok().and_then(|j| j.active_processes())
    }

    fn is_closed(&self) -> bool {
        *self.closed_state.0.lock().expect("pty closed lock")
    }

    fn wait_until_closed(&self, timeout: Duration) -> bool {
        let (lock, cv) = &self.closed_state;
        let mut closed = lock.lock().expect("pty closed lock");
        if *closed {
            return true;
        }
        let deadline = Instant::now() + timeout;
        while !*closed {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (guard, _) = cv
                .wait_timeout(closed, remaining)
                .expect("pty closed condvar");
            closed = guard;
        }
        *closed
    }

    fn screen_lines(&self) -> Vec<String> {
        let st = self.screen.lock().expect("pty screen lock");
        render_vt_screen_lines(&st.parser)
    }

    fn raw_tail_text(&self) -> String {
        let st = self.screen.lock().expect("pty screen lock");
        let bytes: Vec<u8> = st.raw_tail.iter().copied().collect();
        strip_ansi_lossy(&bytes)
    }

    fn exit_code(&self) -> Option<i32> {
        self.screen.lock().expect("pty screen lock").exit_code
    }

    fn snapshot(&self) -> ClaudePtySnapshot {
        let alive = self.is_alive();
        let st = self.screen.lock().expect("pty screen lock");
        ClaudePtySnapshot {
            session_id: self.session_id.clone(),
            cwd: self.launch_cfg.cwd.to_string_lossy().to_string(),
            model: self.launch_cfg.model.clone(),
            alive,
            screen_lines: render_vt_screen_lines(&st.parser),
            updated_at: st.updated_at.clone(),
        }
    }

    /// Write `bytes` to ConPTY in ONE discrete `write_all` + `flush` call without chunking
    /// (used for atomic escape sequences like `\x1b[200~`, `\x1b[201~`, `\r`, `\x1b`, `\x03`).
    fn write_atomic(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut guard = self.writer.lock().expect("pty writer lock");
        let Some(w) = guard.as_mut() else {
            return Err(ParleyError::Terminal(format!(
                "Claude PTY session {} writer is closed",
                self.session_id
            )));
        };
        w.write_all(bytes)?;
        w.flush()?;
        Ok(())
    }

    /// Write UTF-8 text in char-boundary-aligned chunks (`<= 512 B`) so multi-byte UTF-8
    /// sequences (e.g. Chinese characters) are never split across ConPTY `WriteFile` calls.
    fn write_utf8_chunked(&self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let chunks = split_utf8_chunks(text, PTY_WRITE_CHUNK_BYTES);
        let total = chunks.len();
        for (idx, chunk) in chunks.into_iter().enumerate() {
            self.write_atomic(chunk.as_bytes())?;
            if total > 1 && idx + 1 < total {
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }

    /// Write a Bracketed Paste payload with atomic `\x1b[200~` start, UTF-8 char-boundary-aligned
    /// payload chunks (`<= 512 B`), and atomic `\x1b[201~` end so escape sequences and UTF-8
    /// codepoints are NEVER split across ConPTY `WriteFile` calls.
    fn write_bracketed_paste(&self, payload: &str) -> Result<()> {
        self.write_atomic(b"\x1b[200~")?;
        self.write_utf8_chunked(payload)?;
        self.write_atomic(b"\x1b[201~")
    }

    fn write_bytes(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() <= PTY_WRITE_CHUNK_BYTES {
            return self.write_atomic(bytes);
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            return self.write_utf8_chunked(text);
        }
        let chunks: Vec<&[u8]> = bytes.chunks(PTY_WRITE_CHUNK_BYTES).collect();
        let total = chunks.len();
        for (idx, chunk) in chunks.into_iter().enumerate() {
            self.write_atomic(chunk)?;
            if total > 1 && idx + 1 < total {
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }

    fn send_line_with_cr(&self, text: &str) -> Result<()> {
        self.write_utf8_chunked(text)?;
        thread::sleep(Duration::from_millis(PROMPT_CR_DELAY_MS));
        self.write_atomic(b"\r")
    }

    fn cleanup_prompt_files(&self) {
        let files: Vec<PathBuf> = {
            let mut g = self.prompt_files.lock().expect("pty prompt_files lock");
            std::mem::take(&mut *g)
        };
        for p in files {
            let _ = std::fs::remove_file(p);
        }
    }

    fn record_prompt_file(&self, p: PathBuf) {
        self.prompt_files
            .lock()
            .expect("pty prompt_files lock")
            .push(p);
    }

    fn cleanup_own_temp_files(&self) {
        self.cleanup_prompt_files();
        if let Some(sp) = self
            .staged_sysprompt_path
            .lock()
            .expect("pty sysprompt lock")
            .take()
        {
            let _ = std::fs::remove_file(sp);
        }
    }

    fn cleanup_all_temp_files(&self) {
        self.cleanup_own_temp_files();
        if !self.shared_slot_released.swap(true, Ordering::AcqRel) {
            if let Some(pool) = self.pool.upgrade() {
                pool.release_shared_files_slot(
                    &self.session_id,
                    &self.parley_home,
                    &self.mode_state_path,
                    &self.stop_marker_path,
                    &self.settings_path,
                );
            } else {
                let _ = std::fs::remove_file(&self.mode_state_path);
                let _ = std::fs::remove_file(&self.stop_marker_path);
                let _ = std::fs::remove_file(&self.settings_path);
                cleanup_pty_session_artifacts(&self.parley_home, &self.session_id);
            }
        }
    }

    /// Gracefully send `/exit\r` and wait up to `grace_timeout`; force-terminate the Win32 Job
    /// Object & child process if it does not exit cleanly in time.
    pub(crate) fn close_gracefully(&self, grace_timeout: Duration) {
        if self.is_alive() {
            let _ = self.send_line_with_cr("/exit");
            let deadline = Instant::now() + grace_timeout;
            while Instant::now() < deadline {
                if !self.is_alive() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
        self.force_terminate();
    }

    fn force_terminate(&self) {
        // Always terminate the Job Object unconditionally so grandchildren cannot outlive a
        // clean `/exit` while an `Arc<LivePtySession>` is still held by a waiter/snapshot thread.
        let job_terminated = self.job.lock().expect("pty job lock").terminate(1);
        #[cfg(windows)]
        if !job_terminated {
            // Fallback if Job Object assignment failed: kill the full process tree via taskkill.
            let pid_opt = self.child.lock().ok().and_then(|c| c.process_id());
            if let Some(pid) = pid_opt {
                let mut tk = std::process::Command::new("taskkill");
                tk.args(["/PID", &pid.to_string(), "/T", "/F"])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                {
                    use std::os::windows::process::CommandExt;
                    tk.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                }
                let _ = tk.status();
            }
        }
        #[cfg(not(windows))]
        let _ = job_terminated;
        if self.is_alive() {
            if let Ok(mut child) = self.child.lock() {
                let _ = child.kill();
            }
            // Poll child exit without holding `child` across sleeps or while locking `screen`.
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut final_exit: Option<i32> = None;
            while Instant::now() < deadline {
                let polled = self
                    .child
                    .lock()
                    .ok()
                    .and_then(|mut child| child.try_wait().ok().flatten())
                    .map(|st| st.exit_code() as i32);
                if let Some(code) = polled {
                    final_exit = Some(code);
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            if let Some(code) = final_exit {
                let mut screen = self.screen.lock().expect("pty screen lock");
                screen.alive = false;
                screen.exit_code = Some(code);
                screen.updated_at = utc_now_iso();
            }
        }
        {
            let mut screen = self.screen.lock().expect("pty screen lock");
            screen.alive = false;
            screen.updated_at = utc_now_iso();
        }
        if let Ok(child) = self.child.lock() {
            pty_win_job::wait_child_handle_exit(&**child, 2000);
        }
        if let Ok(mut w) = self.writer.lock() {
            w.take();
        }
        if let Ok(mut m) = self.master.lock() {
            m.take();
        }
        // Wait for all descendant processes in the Win32 Job Object (e.g. `node.exe` launched
        // via `cmd.exe /c claude.cmd`) to finish kernel teardown so no CWD directory handle
        // lingers when ephemeral scratch directories are immediately removed on Windows.
        let job_drain_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < job_drain_deadline {
            let remaining = self
                .job
                .lock()
                .ok()
                .and_then(|j| j.active_processes());
            match remaining {
                None | Some(0) => break,
                Some(_) => thread::sleep(Duration::from_millis(15)),
            }
        }
        // Release this instance's shared-file refcount strictly AFTER child exit so an exiting
        // session can never delete shared `session_id` files belonging to a respawned sibling.
        self.cleanup_all_temp_files();
        {
            let (lock, cv) = &self.closed_state;
            *lock.lock().expect("pty closed lock") = true;
            cv.notify_all();
        }
    }
}

impl Drop for LivePtySession {
    fn drop(&mut self) {
        if !self.shared_slot_released.load(Ordering::Acquire) {
            if let Ok(job) = self.job.lock() {
                let _ = job.terminate(1);
            }
        }
        self.cleanup_all_temp_files();
    }
}

/// Outer RAII guard: tracks `active_users` refcount (decremented AFTER `turn_mutex` unlocks)
/// and retires/closes sessions marked `retire_after_turn` when the last active user finishes.
struct ActiveUserGuard {
    pool: Arc<PoolInner>,
    session: Arc<LivePtySession>,
}

impl Drop for ActiveUserGuard {
    fn drop(&mut self) {
        self.session.touch();
        let should_close = {
            let mut map = self.pool.sessions.lock().expect("pty pool lock");
            let prev = self.session.active_users.fetch_sub(1, Ordering::AcqRel);
            if prev == 1 && self.session.retire_after_turn.load(Ordering::Acquire) {
                if map
                    .get(&self.session.session_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.session))
                {
                    map.remove(&self.session.session_id);
                }
                !self.session.is_closed()
            } else {
                false
            }
        };
        if should_close {
            self.session
                .close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
        }
    }
}

/// Inner RAII guard: declared AFTER `session.turn_mutex.lock()` so LIFO drop ALWAYS resets
/// `mode_state_path` back to `Readonly` while still holding `turn_mutex` (unless another live
/// sibling session for the same `session_id` has already replaced this instance in `map`).
struct ModeResetGuard {
    pool: Arc<PoolInner>,
    session: Arc<LivePtySession>,
}

impl Drop for ModeResetGuard {
    fn drop(&mut self) {
        if self.session.is_alive() && !self.session.shared_slot_released.load(Ordering::Acquire) {
            let map = self.pool.sessions.lock().expect("pty pool lock");
            let sibling_live_in_map = map
                .get(&self.session.session_id)
                .is_some_and(|cur| !Arc::ptr_eq(cur, &self.session));
            if !sibling_live_in_map {
                let _live = self
                    .pool
                    .live_instances
                    .lock()
                    .expect("pty live_instances lock");
                let reset_mode = if self.session.launch_cfg.disable_all_tools {
                    PtyHookMode::DenyAll
                } else {
                    PtyHookMode::Readonly
                };
                let _ = write_mode_state(&self.session.mode_state_path, reset_mode, &[]);
            }
        }
    }
}

/// RAII counter for in-flight `spawn_and_register_session` calls so concurrent pool misses
/// account for each other during LRU eviction (`map.len() + in_flight_spawns <= max_cap`).
struct SpawnReservationGuard {
    pool: Arc<PoolInner>,
    active: bool,
}

impl SpawnReservationGuard {
    fn reserve(pool: &Arc<PoolInner>) -> Self {
        let _map = pool.sessions.lock().expect("pty pool lock");
        pool.in_flight_spawns.fetch_add(1, Ordering::AcqRel);
        Self {
            pool: pool.clone(),
            active: true,
        }
    }

    /// Release the reservation while the caller ALREADY holds `self.pool.sessions`.
    fn release_under_lock(&mut self) {
        if self.active {
            self.active = false;
            self.pool.in_flight_spawns.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl Drop for SpawnReservationGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let _map = self.pool.sessions.lock().expect("pty pool lock");
            self.pool.in_flight_spawns.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

struct PoolInner {
    options: ClaudePtyPoolOptions,
    sessions: Mutex<HashMap<String, Arc<LivePtySession>>>,
    /// Number of concurrent spawns currently reserved/in-flight; ALWAYS mutated while holding
    /// `sessions` so `map.len() + in_flight_spawns` is observed atomically under `sessions`.
    in_flight_spawns: AtomicUsize,
    /// Per-`session_id` live instance refcount (leaf lock: NEVER acquires `sessions`,
    /// `turn_mutex`, `screen`, or `child` while held). Shared per-`session_id` hook/settings
    /// files are initialized on `0 -> 1` and deleted on `1 -> 0` strictly after child exit.
    live_instances: Mutex<HashMap<String, usize>>,
    /// Monotonic cumulative per-session USD spend observed or estimated across turns in this
    /// pool so resumed turns never regress `session_cost_usd` to a single-turn estimate.
    session_costs: Mutex<HashMap<String, f64>>,
    /// Per-`cost-state.startTime` monotonic cost watermark so `cost-state` deltas stay exact
    /// across `--resume` process restarts (each spawned process gets a fresh `startTime`).
    cost_state_by_start_time: Mutex<HashMap<u64, f64>>,
    generation: AtomicU64,
}

impl PoolInner {
    fn get_cost_state_baseline(&self, start_time: u64) -> Option<f64> {
        self.cost_state_by_start_time
            .lock()
            .expect("pty cost_state_by_start_time lock")
            .get(&start_time)
            .copied()
    }

    fn record_cost_state_baseline(&self, start_time: u64, cost: f64) {
        if !cost.is_finite() || cost < 0.0 {
            return;
        }
        let rounded = (cost * 1_000_000.0).round() / 1_000_000.0;
        let mut map = self
            .cost_state_by_start_time
            .lock()
            .expect("pty cost_state_by_start_time lock");
        if map.len() >= 512 && !map.contains_key(&start_time) {
            if let Some(evict_key) = map.keys().next().copied() {
                map.remove(&evict_key);
            }
        }
        let entry = map.entry(start_time).or_insert(0.0);
        if rounded > *entry {
            *entry = rounded;
        }
    }
    fn get_session_cost(&self, session_id: &str) -> Option<f64> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return None;
        }
        self.session_costs
            .lock()
            .expect("pty session_costs lock")
            .get(sid)
            .copied()
    }

    fn record_session_cost(&self, session_id: &str, cost: f64) {
        let sid = session_id.trim();
        if sid.is_empty() || !cost.is_finite() || cost < 0.0 {
            return;
        }
        let rounded = (cost * 1_000_000.0).round() / 1_000_000.0;
        let mut map = self
            .session_costs
            .lock()
            .expect("pty session_costs lock");
        if map.len() >= 512 && !map.contains_key(sid) {
            if let Some(evict_key) = map.keys().next().cloned() {
                map.remove(&evict_key);
            }
        }
        let entry = map.entry(sid.to_string()).or_insert(0.0);
        if rounded > *entry {
            *entry = rounded;
        }
    }
    fn acquire_shared_files_slot(
        &self,
        session_id: &str,
        mode_state_path: &Path,
        stop_marker_path: &Path,
    ) -> Result<()> {
        let mut live = self
            .live_instances
            .lock()
            .expect("pty live_instances lock");
        let count = live.entry(session_id.to_string()).or_insert(0);
        let prev = *count;
        *count += 1;
        let init_res = if prev == 0 {
            let _ = std::fs::remove_file(stop_marker_path);
            write_mode_state(mode_state_path, PtyHookMode::Readonly, &[])
        } else if !mode_state_path.exists() {
            write_mode_state(mode_state_path, PtyHookMode::Readonly, &[])
        } else {
            Ok(())
        };
        if let Err(e) = init_res {
            if let Some(c) = live.get_mut(session_id) {
                if *c <= 1 {
                    live.remove(session_id);
                } else {
                    *c -= 1;
                }
            }
            return Err(e);
        }
        Ok(())
    }

    fn release_shared_files_slot(
        &self,
        session_id: &str,
        parley_home: &Path,
        mode_state_path: &Path,
        stop_marker_path: &Path,
        settings_path: &Path,
    ) {
        let mut live = self
            .live_instances
            .lock()
            .expect("pty live_instances lock");
        let remove_files = match live.get_mut(session_id) {
            Some(count) => {
                if *count <= 1 {
                    live.remove(session_id);
                    true
                } else {
                    *count -= 1;
                    false
                }
            }
            None => false,
        };
        if remove_files {
            let _ = std::fs::remove_file(mode_state_path);
            let _ = std::fs::remove_file(stop_marker_path);
            let _ = std::fs::remove_file(settings_path);
            cleanup_pty_session_artifacts(parley_home, session_id);
        }
    }
    fn reap_idle_sessions(&self) {
        // Snapshot idle candidates while holding `sessions`, then drop `sessions` BEFORE
        // probing `is_alive()` / `idle_elapsed()` so `sessions` never nests with `screen`/`child`.
        let candidates: Vec<(String, Arc<LivePtySession>)> = {
            let map = self.sessions.lock().expect("pty pool lock");
            map.iter()
                .filter(|(_, s)| s.active_users.load(Ordering::Acquire) == 0)
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect()
        };
        let mut stale: Vec<(String, Arc<LivePtySession>)> = Vec::new();
        for (sid, sess) in candidates {
            if sess.active_users.load(Ordering::Acquire) > 0 {
                continue;
            }
            if !sess.is_alive()
                || sess.retire_after_turn.load(Ordering::Acquire)
                || sess.idle_elapsed() >= self.options.idle_evict_after
            {
                stale.push((sid, sess));
            }
        }
        if stale.is_empty() {
            return;
        }
        let expired: Vec<Arc<LivePtySession>> = {
            let mut map = self.sessions.lock().expect("pty pool lock");
            stale
                .into_iter()
                .filter_map(|(sid, sess)| {
                    let still_same_idle = map.get(&sid).is_some_and(|cur| {
                        Arc::ptr_eq(cur, &sess) && cur.active_users.load(Ordering::Acquire) == 0
                    });
                    if still_same_idle {
                        map.remove(&sid)
                    } else {
                        None
                    }
                })
                .collect()
        };
        for sess in expired {
            sess.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
        }
    }

    fn evict_lru_to_capacity(&self) {
        self.reap_idle_sessions();
        let max_cap = self.options.max_live_sessions.max(1);
        loop {
            let victim: Option<Arc<LivePtySession>> = {
                let mut map = self.sessions.lock().expect("pty pool lock");
                let total = map
                    .len()
                    .saturating_add(self.in_flight_spawns.load(Ordering::Acquire));
                if total <= max_cap {
                    None
                } else {
                    let oldest_key = map
                        .iter()
                        .filter(|(_, s)| s.active_users.load(Ordering::Acquire) == 0)
                        .max_by_key(|(_, s)| s.idle_elapsed())
                        .map(|(k, _)| k.clone());
                    oldest_key.and_then(|k| map.remove(&k))
                }
            };
            match victim {
                Some(sess) => {
                    sess.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
                }
                None => break,
            }
        }
    }

    /// Remove `target` from `sessions` only if `map[session_id]` still points to `target`.
    fn remove_session_if_same(&self, session_id: &str, target: &Arc<LivePtySession>) {
        let mut map = self.sessions.lock().expect("pty pool lock");
        if map
            .get(session_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, target))
        {
            map.remove(session_id);
        }
    }

    /// Synchronously bump `generation`, mark older active sessions `retire_after_turn = true`,
    /// and drain & return older idle sessions without performing any blocking I/O.
    fn begin_shutdown_all(&self) -> Vec<Arc<LivePtySession>> {
        let target_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let mut map = self.sessions.lock().expect("pty pool lock");
        let mut remove_keys: Vec<String> = Vec::new();
        for (sid, sess) in map.iter() {
            if sess.generation < target_gen {
                if sess.active_users.load(Ordering::Acquire) == 0 {
                    remove_keys.push(sid.clone());
                } else {
                    // Do NOT inject `/exit` or delete temp files mid-turn; retire cleanly
                    // when the active turn's `ActiveUserGuard` finishes.
                    sess.retire_after_turn.store(true, Ordering::Release);
                }
            }
        }
        remove_keys
            .into_iter()
            .filter_map(|k| map.remove(&k))
            .collect()
    }

    fn shutdown_all(&self) {
        let to_close = self.begin_shutdown_all();
        for sess in to_close {
            sess.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
        }
    }

    fn force_shutdown_all(&self) {
        let to_close = self.begin_shutdown_all();
        for sess in to_close {
            sess.force_terminate();
        }
    }
}

/// Thread-safe pool of warm interactive Claude Code ConPTY sessions keyed by `session_id`.
pub struct ClaudePtyPool {
    inner: Arc<PoolInner>,
    reaper_stop: Arc<(Mutex<bool>, Condvar)>,
    reaper_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for ClaudePtyPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudePtyPool {
    pub fn new() -> Self {
        Self::with_options(ClaudePtyPoolOptions::default())
    }

    pub fn with_options(options: ClaudePtyPoolOptions) -> Self {
        let inner = Arc::new(PoolInner {
            options: options.clone(),
            sessions: Mutex::new(HashMap::new()),
            in_flight_spawns: AtomicUsize::new(0),
            live_instances: Mutex::new(HashMap::new()),
            session_costs: Mutex::new(HashMap::new()),
            cost_state_by_start_time: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
        });
        let reaper_stop = Arc::new((Mutex::new(false), Condvar::new()));
        let weak_inner: Weak<PoolInner> = Arc::downgrade(&inner);
        let stop_clone = reaper_stop.clone();
        let interval = (options.idle_evict_after / 2)
            .clamp(Duration::from_millis(250), Duration::from_secs(30));

        let handle = thread::Builder::new()
            .name("parley-claude-pty-reaper".to_string())
            .spawn(move || {
                let (lock, cv) = &*stop_clone;
                let mut stopped = lock.lock().expect("pty reaper stop lock");
                while !*stopped {
                    let (guard, _) = cv
                        .wait_timeout(stopped, interval)
                        .expect("pty reaper condvar");
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    let Some(pool) = weak_inner.upgrade() else {
                        break;
                    };
                    pool.reap_idle_sessions();
                    stopped = lock.lock().expect("pty reaper stop lock");
                }
            })
            .ok();

        Self {
            inner,
            reaper_stop,
            reaper_thread: Mutex::new(handle),
        }
    }

    /// Return inspectable snapshots for all currently pooled interactive Claude sessions.
    pub fn active_snapshots(&self) -> Vec<ClaudePtySnapshot> {
        self.inner.reap_idle_sessions();
        let sessions: Vec<Arc<LivePtySession>> = {
            let map = self.inner.sessions.lock().expect("pty pool lock");
            map.values().cloned().collect()
        };
        let mut out: Vec<ClaudePtySnapshot> = sessions.iter().map(|s| s.snapshot()).collect();
        out.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        out
    }

    /// Return an inspectable snapshot for one interactive Claude session, if currently live.
    pub fn snapshot_for_session(&self, session_id: &str) -> Option<ClaudePtySnapshot> {
        let sid = session_id.trim();
        if sid.is_empty() {
            return None;
        }
        self.inner.reap_idle_sessions();
        let sess = {
            let map = self.inner.sessions.lock().expect("pty pool lock");
            map.get(sid).cloned()
        }?;
        Some(sess.snapshot())
    }

    /// Gracefully close one pooled interactive Claude session and clean up its temp artifacts.
    /// If the session currently has an active turn, marks `retire_after_turn` instead of
    /// killing mid-turn and waits briefly for it to finish closing.
    pub fn close_session(&self, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        enum CloseAction {
            CloseNow(Arc<LivePtySession>),
            WaitRetire(Arc<LivePtySession>),
            None,
        }
        let action = {
            let mut map = self.inner.sessions.lock().expect("pty pool lock");
            if let Some(sess) = map.get(sid).cloned() {
                if sess.active_users.load(Ordering::Acquire) == 0 {
                    map.remove(sid);
                    CloseAction::CloseNow(sess)
                } else {
                    sess.retire_after_turn.store(true, Ordering::Release);
                    CloseAction::WaitRetire(sess)
                }
            } else {
                CloseAction::None
            }
        };
        match action {
            CloseAction::CloseNow(sess) => {
                sess.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
            }
            CloseAction::WaitRetire(sess) => {
                let _ = sess.wait_until_closed(Duration::from_secs(10));
            }
            CloseAction::None => {}
        }
    }

    /// Synchronously bump the pool generation, flag older active sessions `retire_after_turn`,
    /// and remove & return older idle sessions for off-thread graceful teardown (zero blocking I/O).
    pub(crate) fn begin_shutdown_all(&self) -> Vec<Arc<LivePtySession>> {
        self.inner.begin_shutdown_all()
    }

    /// Gracefully close every live interactive Claude session in the pool.
    pub fn shutdown_all(&self) {
        self.inner.shutdown_all();
    }

    /// Force-terminate every live interactive Claude session in the pool without waiting for `/exit`
    /// (used for ephemeral zero-tool arbiter sessions whose transcripts are discarded immediately).
    pub fn force_shutdown_all(&self) {
        self.inner.force_shutdown_all();
    }

    /// Execute one interactive Claude turn inside a pooled ConPTY session.
    pub fn run_turn(&self, cfg: &ParleyConfig, req: &TurnRequest) -> Result<TurnResult> {
        let turn_started = Instant::now();
        if req
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
        {
            return Ok(TurnResult {
                ok: false,
                exit_code: -1,
                session_id: req.session_id.clone(),
                error: "Cancelled".to_string(),
                session_error_kind: Some(SessionErrorKind::Other),
                duration_sec: 0.0,
                ..Default::default()
            });
        }

        self.inner.reap_idle_sessions();

        // Validate & plan prompt delivery upfront (Item #6: rejects empty/whitespace-only safely
        // without spawning or evicting a warm PTY session).
        let delivery_plan = plan_pty_prompt_delivery(&req.prompt)?;

        let trimmed_req_sid = req.session_id.trim();
        let is_resume_req = !trimmed_req_sid.is_empty();
        if is_resume_req && !session_id_re().is_match(trimmed_req_sid) {
            return Err(ParleyError::InvalidInput(format!(
                "Refused: unexpected Claude session id format: {trimmed_req_sid:?}"
            )));
        }
        let session_id = if is_resume_req {
            trimmed_req_sid.to_string()
        } else {
            Uuid::new_v4().to_string()
        };

        let claude_home = cfg.claude_home();
        if cfg.isolate_claude_home {
            sync_claude_env_block(&claude_home, None);
        }
        if let Err(err) =
            ensure_claude_folder_trusted_for_mode(&claude_home, cfg.isolate_claude_home, &req.cwd)
        {
            eprintln!(
                "[parley][claude_pty] warning: failed to pre-trust folder `{}`: {err}",
                req.cwd.display()
            );
        }

        let user_claude_dir = if !cfg.isolate_claude_home {
            resolve_source_claude_dir(&claude_home)
        } else {
            None
        };
        let inherit_native_mcp_skills = cfg.claude_inherit_user_mcp_and_skills
            && !req.disable_all_tools
            && !cfg.isolate_claude_home;
        let user_hooks_disabled = user_settings_disables_all_hooks(user_claude_dir.as_deref());
        // Parley always attaches managed hooks (`Stop`, plus `PreToolUse` when tools are enabled)
        // in InteractivePty mode; if the user explicitly set `disableAllHooks: true`, drop `"user"`
        // from `--setting-sources` so forcing `disableAllHooks: false` never re-enables user hooks.
        let use_user_setting_source = inherit_native_mcp_skills && !user_hooks_disabled;
        let combined_system_prompt = build_combined_system_prompt(
            cfg,
            req,
            use_user_setting_source,
            user_claude_dir.as_deref(),
        );

        let desired_launch_cfg = PtyLaunchConfig {
            cwd: normalize_path(&req.cwd),
            model: req.model.trim().to_string(),
            effort: req.effort.trim().to_string(),
            isolate_claude_home: cfg.isolate_claude_home,
            inherit_user_mcp_and_skills: cfg.claude_inherit_user_mcp_and_skills,
            use_user_setting_source,
            disable_all_tools: req.disable_all_tools,
            system_prompt: combined_system_prompt.clone(),
            claude_autocompact_tokens: cfg.claude_autocompact_tokens,
        };

        // Check pool for existing live session with matching resume launch config (Item #10:
        // deliberately ignores `system_prompt` edits on resumed sessions because Claude 2.1.347
        // snapshots the initial system prompt and mid-session edits travel via L2 state delta).
        // Increment `active_users` under `sessions` lock before returning an `Arc` so no reaper,
        // LRU evictor, or `shutdown_all()` can tear it down mid-turn.
        enum PoolLookup {
            Reuse(Arc<LivePtySession>, ActiveUserGuard),
            CloseIdleThenSpawn(Arc<LivePtySession>),
            WaitRetiringThenRetry(Arc<LivePtySession>),
            Miss,
        }
        let mut waited_for_retire = false;
        let mut existing_match: Option<(Arc<LivePtySession>, ActiveUserGuard)> = loop {
            let lookup = {
                let mut map = self.inner.sessions.lock().expect("pty pool lock");
                match map.get(&session_id) {
                    None => PoolLookup::Miss,
                    Some(existing) => {
                        let retiring = existing.retire_after_turn.load(Ordering::Acquire);
                        if !retiring && existing.launch_cfg.matches_for_resume(&desired_launch_cfg) {
                            existing.active_users.fetch_add(1, Ordering::AcqRel);
                            existing.touch();
                            let guard = ActiveUserGuard {
                                pool: self.inner.clone(),
                                session: existing.clone(),
                            };
                            PoolLookup::Reuse(existing.clone(), guard)
                        } else if existing.active_users.load(Ordering::Acquire) == 0 {
                            let removed = map.remove(&session_id).expect("session present");
                            PoolLookup::CloseIdleThenSpawn(removed)
                        } else {
                            existing.retire_after_turn.store(true, Ordering::Release);
                            PoolLookup::WaitRetiringThenRetry(existing.clone())
                        }
                    }
                }
            };
            match lookup {
                PoolLookup::Reuse(sess, guard) => {
                    if sess.is_alive() && !sess.retire_after_turn.load(Ordering::Acquire) {
                        break Some((sess, guard));
                    }
                    // Died while idle or concurrently marked retiring: clean up via guard drop.
                    sess.retire_after_turn.store(true, Ordering::Release);
                    drop(guard);
                }
                PoolLookup::CloseIdleThenSpawn(stale) => {
                    stale.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
                    break None;
                }
                PoolLookup::WaitRetiringThenRetry(old) => {
                    if waited_for_retire {
                        break None;
                    }
                    waited_for_retire = true;
                    let wait_deadline = Instant::now() + Duration::from_secs(15);
                    while Instant::now() < wait_deadline {
                        if req
                            .cancel
                            .as_ref()
                            .is_some_and(|c| c.load(Ordering::SeqCst))
                        {
                            return Ok(TurnResult {
                                ok: false,
                                exit_code: -1,
                                session_id: req.session_id.clone(),
                                error: "Cancelled".to_string(),
                                session_error_kind: Some(SessionErrorKind::Other),
                                duration_sec: rounded_duration(turn_started),
                                ..Default::default()
                            });
                        }
                        if old.wait_until_closed(Duration::from_millis(100)) {
                            break;
                        }
                    }
                }
                PoolLookup::Miss => break None,
            }
        };

        let active_claude_dir =
            resolve_active_claude_dir(&claude_home, cfg.isolate_claude_home)
                .unwrap_or_else(|| claude_home.clone());

        // Acquire/spawn a clean ready session (Item #4: verify live screen state inside
        // `turn_mutex` BEFORE typing ANY prompt; evict + relaunch `--resume <sid>` once if a
        // reused PTY is stuck on an unexpected modal/survey/menu or is not prompt-ready).
        let mut relaunch_attempted = false;
        loop {
            let (session, active_guard, from_existing_pool) = match existing_match.take() {
                Some((sess, guard)) => (sess, guard, true),
                None => {
                    let jsonl_already_exists =
                        find_session_jsonl_path(&active_claude_dir, &req.cwd, &session_id)
                            .is_some();
                    let launch_as_resume = is_resume_req || jsonl_already_exists;
                    match self.spawn_and_register_session(
                        cfg,
                        req,
                        &session_id,
                        launch_as_resume,
                        desired_launch_cfg.clone(),
                        active_claude_dir.clone(),
                        turn_started,
                    )? {
                        Ok((sess, guard, reused_concurrent)) => (sess, guard, reused_concurrent),
                        Err(startup_fail) => return Ok(startup_fail),
                    }
                }
            };

            // Strict LIFO drop order:
            // 1. `_mode_guard` drops FIRST (strictly INSIDE `_turn_serial` / `turn_mutex`) -> resets mode to `readonly`.
            // 2. `_turn_serial` drops SECOND -> unlocks `turn_mutex`.
            // 3. `active_guard` drops LAST -> decrements `active_users` under `sessions` lock and retires if flagged.
            let _turn_serial = session.turn_mutex.lock().expect("pty turn mutex");

            // Item #4: Check live `vt100` screen state BEFORE writing ANY input into the PTY!
            match self.check_session_ready_before_input(&session, req.cancel.as_ref()) {
                PreInputScreenCheck::Ready => {}
                PreInputScreenCheck::Cancelled => {
                    return Ok(TurnResult {
                        ok: false,
                        exit_code: -1,
                        session_id: req.session_id.clone(),
                        error: "Cancelled".to_string(),
                        session_error_kind: Some(SessionErrorKind::Other),
                        duration_sec: rounded_duration(turn_started),
                        ..Default::default()
                    });
                }
                PreInputScreenCheck::FatalDialog(dialog_err, kind) => {
                    drop(_turn_serial);
                    self.inner.remove_session_if_same(&session_id, &session);
                    session.force_terminate();
                    drop(active_guard);
                    return Ok(TurnResult {
                        ok: false,
                        exit_code: 1,
                        session_id: if matches!(kind, SessionErrorKind::AuthRequired) {
                            String::new()
                        } else {
                            session_id
                        },
                        error: dialog_err,
                        session_error_kind: Some(kind),
                        duration_sec: rounded_duration(turn_started),
                        ..Default::default()
                    });
                }
                PreInputScreenCheck::DirtyNeedsRelaunch(reason) => {
                    drop(_turn_serial);
                    self.inner.remove_session_if_same(&session_id, &session);
                    session.force_terminate();
                    drop(active_guard);
                    if from_existing_pool && !relaunch_attempted {
                        relaunch_attempted = true;
                        continue;
                    }
                    return Ok(TurnResult {
                        ok: false,
                        exit_code: 1,
                        session_id: if is_resume_req {
                            session_id
                        } else {
                            String::new()
                        },
                        error: reason,
                        session_error_kind: Some(SessionErrorKind::Other),
                        duration_sec: rounded_duration(turn_started),
                        ..Default::default()
                    });
                }
            }

            let _mode_guard = ModeResetGuard {
                pool: self.inner.clone(),
                session: session.clone(),
            };

            // Clean up any previous turn's spill files before starting this turn.
            session.cleanup_prompt_files();

            // Atomically arm the dynamic PreToolUse mode state file for this turn.
            let desired_mode = PtyHookMode::from_turn_request(req, cfg.claude_write_permission);
            write_mode_state(&session.mode_state_path, desired_mode, &req.extra_allowed_cmds)?;

            // Record monotonic pre-turn baselines: Stop hook marker, `.jsonl` byte offset,
            // pre-existing subagent EOF offsets, quota cache + mtime, and pre-turn costs.
            let mut pre_stop =
                session.advance_last_stop(read_stop_marker_with_retry(&session.stop_marker_path));
            let quota_cache_path =
                claude_quota_cache_path_for_mode(&cfg.parley_home, cfg.isolate_claude_home);
            let pre_cache_mtime = std::fs::metadata(&quota_cache_path)
                .ok()
                .and_then(|m| m.modified().ok());
            let pre_turn_quota = quota_observation_from_claude_cache_for_mode(
                &cfg.parley_home,
                cfg.isolate_claude_home,
            );
            let pre_turn_statusline_cost = read_statusline_session_cost_usd(
                &cfg.parley_home,
                cfg.isolate_claude_home,
                &session_id,
            );
            let pre_proc_cost = session.last_process_cost();
            let initial_jsonl =
                find_session_jsonl_path(&session.active_claude_dir, &req.cwd, &session_id);
            let initial_offset = initial_jsonl
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            let mut subagent_tracker =
                SubagentJsonlTracker::from_session_jsonl(initial_jsonl.as_deref());
            let mut tailer = IncrementalJsonlTailer::new(initial_jsonl, initial_offset);
            let permission_log = pty_permission_log_path(&cfg.parley_home, &session_id);
            let permission_offset = std::fs::metadata(&permission_log).map_or(0, |m| m.len());
            let mut permission_tailer =
                IncrementalJsonlTailer::new(Some(permission_log), permission_offset);

            // Open optional per-turn log file & prepare streaming emitter.
            let mut log_fh: Option<File> = if !req.log_path.as_os_str().is_empty() {
                if let Some(parent) = req.log_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                Some(
                    OpenOptions::new()
                        .create(true)
                        .write(true)
                        .truncate(true)
                        .open(&req.log_path)?,
                )
            } else {
                None
            };
            let mut emitted_line_no: usize = 0;
            let on_stdout_line = req.on_stdout_line.clone();
            let mut emit_line = |line: &str, write_log: bool, forward_to_stdout: bool| {
                if write_log {
                    if let Some(fh) = log_fh.as_mut() {
                        let _ = writeln!(fh, "{line}");
                        let _ = fh.flush();
                    }
                }
                if forward_to_stdout {
                    emitted_line_no += 1;
                    if let Some(cb) = &on_stdout_line {
                        cb(emitted_line_no, line);
                    }
                }
            };

            // Emit init marker so Parley UI discovers the native session ID immediately.
            let init_line = json!({
                "type": "system",
                "subtype": "init",
                "session_id": session_id,
            })
            .to_string();
            emit_line(&init_line, true, true);

            // Deliver prompt via verified #94 Bracketed Paste strategy (Case A single-line paste,
            // Case B plain typed directive outside paste for multiline or leading `/`/`!`/`#`,
            // Case C Option A spill file + Read for >16 KiB or raw ESC/NUL/unsafe control chars).
            if let Err(e) = self.deliver_prompt(&session, cfg, req, &delivery_plan) {
                self.inner.remove_session_if_same(&session_id, &session);
                session.force_terminate();
                return Ok(TurnResult {
                    ok: false,
                    exit_code: -1,
                    session_id: if is_resume_req {
                        session_id
                    } else {
                        String::new()
                    },
                    error: format!("Failed to write prompt to Claude PTY: {e}"),
                    session_error_kind: Some(SessionErrorKind::Other),
                    duration_sec: rounded_duration(turn_started),
                    ..Default::default()
                });
            }

            // Real-time `.jsonl` tailing + dual completion wait loop.
            let timeouts = resolve_turn_timeouts(cfg, req);
            let hard_limit =
                (timeouts.hard_timeout_sec.is_finite() && timeouts.hard_timeout_sec > 0.0)
                    .then(|| Duration::from_secs_f64(timeouts.hard_timeout_sec));
            let idle_limit = timeouts
                .idle_timeout_sec
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(Duration::from_secs_f64);

            let mut acc = JsonlTurnAccumulator::default();
            let mut last_activity = Instant::now();
            let mut last_submit_check = Instant::now();
            let mut last_dialog_check = Instant::now();
            let mut last_accounting_sample = Instant::now();
            let mut prev_job_accounting = session.job_accounting();
            let mut activity_probe = idle_limit.and_then(|_| ActivityProbe::new(&req.activity));
            let accounting_sample_interval = idle_limit
                .map(|d| (d / 3).clamp(Duration::from_millis(250), Duration::from_secs(2)))
                .unwrap_or(Duration::from_secs(2));
            let mut last_screen_activity_check = Instant::now();
            let mut prev_screen_sig: Option<String> = None;
            let mut submit_cr_retries: u8 = 0;
            let mut session_evicted = false;
            let mut screen_approvals: u8 = 0;
            let mut blocked_screen = String::new();

            enum LoopExit {
                Completed,
                FatalJsonl,
                Cancelled,
                TimedOut { idle: bool },
                ChildExited,
                BlockedDialog(String, SessionErrorKind),
                StuckUnsubmitted,
            }

            let exit_reason = loop {
                if !tailer.has_path() {
                    if let Some(found) =
                        find_session_jsonl_path(&session.active_claude_dir, &req.cwd, &session_id)
                    {
                        tailer.set_path_if_none(found);
                    }
                }
                subagent_tracker.set_session_jsonl_if_none(tailer.path());

                let (lines, bytes_read) = tailer.poll_lines();
                if bytes_read > 0 {
                    last_activity = Instant::now();
                    for line in lines {
                        acc.process_line(&line, &session_id, &mut emit_line);
                    }
                }
                // Permission prompts the PermissionRequest hook just answered with Yes.
                for line in permission_tailer.poll_lines().0 {
                    if let Some(text) = permission_record_text(&line) {
                        last_activity = Instant::now();
                        note_permission_approved(cfg, &session_id, "hook", &text, &mut emit_line);
                    }
                }
                let subagent_bytes =
                    subagent_tracker.poll(&mut acc, &session_id, &mut emit_line);
                if subagent_bytes > 0 {
                    last_activity = Instant::now();
                }

                // Refresh `last_activity` on Win32 Job Object CPU/IO deltas (matching `win_job.rs`)
                // so long silent Bash/Gradle/cargo/subagent work never falsely trips `idle_timeout`.
                if last_accounting_sample.elapsed() >= accounting_sample_interval {
                    last_accounting_sample = Instant::now();
                    if let Some((cur_cpu, cur_io)) = session.job_accounting() {
                        if let Some((prev_cpu, prev_io)) = prev_job_accounting {
                            let d_cpu = cur_cpu.saturating_sub(prev_cpu);
                            let d_io = cur_io.saturating_sub(prev_io);
                            if d_cpu >= JOB_ACTIVE_CPU_THRESHOLD_100NS
                                || d_io >= JOB_ACTIVE_IO_THRESHOLD_BYTES
                            {
                                last_activity = Instant::now();
                            }
                        }
                        prev_job_accounting = Some((cur_cpu, cur_io));
                    }
                    if activity_probe.as_mut().is_some_and(ActivityProbe::poll) {
                        last_activity = Instant::now();
                    }
                }

                // Refresh `last_activity` on genuine non-spinner PTY screen progress once the turn
                // is underway (spinner frames & status bars are stripped so hung spinners still time out).
                if (acc.saw_user_echo || acc.saw_turn_activity)
                    && last_screen_activity_check.elapsed() >= Duration::from_secs(1)
                {
                    last_screen_activity_check = Instant::now();
                    let sig = pty_non_spinner_screen_signature(&session.screen_lines());
                    if let Some(prev) = prev_screen_sig.as_deref() {
                        if prev != sig && !sig.is_empty() {
                            last_activity = Instant::now();
                        }
                    }
                    prev_screen_sig = Some(sig);
                }

                // Primary completion signal: managed Stop hook marker updated.
                // Gated behind the per-turn `.jsonl` assistant/fatal-error activity fence so a
                // late Stop hook from Turn N cannot prematurely terminate Turn N+1 even after
                // Turn N+1's echoed `user` prompt line lands.
                let cur_stop = read_stop_marker_with_retry(&session.stop_marker_path);
                if cur_stop.is_newer_than(pre_stop) {
                    if !acc.saw_turn_activity && acc.fatal_error.is_none() {
                        // Re-poll `.jsonl` briefly in case this turn's records landed right between
                        // the top-of-loop poll and reading the Stop marker.
                        for retry in 0..2 {
                            if !tailer.has_path() {
                                if let Some(found) = find_session_jsonl_path(
                                    &session.active_claude_dir,
                                    &req.cwd,
                                    &session_id,
                                ) {
                                    tailer.set_path_if_none(found);
                                }
                            }
                            let (extra_lines, extra_bytes) = tailer.poll_lines();
                            if extra_bytes > 0 {
                                last_activity = Instant::now();
                                for line in extra_lines {
                                    acc.process_line(&line, &session_id, &mut emit_line);
                                }
                            }
                            if acc.saw_turn_activity || acc.fatal_error.is_some() {
                                break;
                            }
                            if retry == 0 {
                                thread::sleep(Duration::from_millis(25));
                            }
                        }
                    }
                    if acc.saw_turn_activity || acc.fatal_error.is_some() {
                        session.advance_last_stop(cur_stop);
                        self.drain_jsonl_after_signal(
                            &mut tailer,
                            Some(&mut subagent_tracker),
                            &session,
                            &mut acc,
                            &session_id,
                            &mut emit_line,
                            self.inner.options.stop_drain_duration,
                        );
                        session.advance_last_stop(read_stop_marker_with_retry(
                            &session.stop_marker_path,
                        ));
                        break LoopExit::Completed;
                    } else {
                        // Stale Stop from the previous turn arrived before any assistant step:
                        // absorb it monotonically and keep waiting for this turn!
                        pre_stop = session.advance_last_stop(cur_stop);
                    }
                }

                // Secondary completion signal: `system/turn_duration` appeared AFTER turn activity.
                if acc.saw_turn_duration && (acc.saw_turn_activity || acc.fatal_error.is_some()) {
                    self.drain_jsonl_after_signal(
                        &mut tailer,
                        Some(&mut subagent_tracker),
                        &session,
                        &mut acc,
                        &session_id,
                        &mut emit_line,
                        self.inner.options.stop_drain_duration,
                    );
                    let mut stop_now = read_stop_marker_with_retry(&session.stop_marker_path);
                    if !stop_now.is_newer_than(pre_stop) {
                        // Item #5: Bounded wait (up to 1.5s, 50ms interval, aborting early on
                        // cancel or child exit) to absorb Turn N's lagging Stop hook write before
                        // returning so it doesn't spill into Turn N+1.
                        let stop_wait_deadline =
                            Instant::now() + Duration::from_millis(TURN_DURATION_STOP_WAIT_MS);
                        while Instant::now() < stop_wait_deadline {
                            if req
                                .cancel
                                .as_ref()
                                .is_some_and(|c| c.load(Ordering::SeqCst))
                                || !session.is_alive()
                            {
                                break;
                            }
                            let (extra_lines, _) = tailer.poll_lines();
                            for line in extra_lines {
                                acc.process_line(&line, &session_id, &mut emit_line);
                            }
                            let _ = subagent_tracker.poll(&mut acc, &session_id, &mut emit_line);
                            stop_now = read_stop_marker_with_retry(&session.stop_marker_path);
                            if stop_now.is_newer_than(pre_stop) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                    session.advance_last_stop(stop_now);
                    break LoopExit::Completed;
                }

                // Early exit on synthetic rate-limit / auth / API-error fatal error after brief drain.
                if let Some(err_at) = acc.fatal_error_at {
                    if err_at.elapsed() >= Duration::from_millis(350) {
                        self.drain_jsonl_after_signal(
                            &mut tailer,
                            Some(&mut subagent_tracker),
                            &session,
                            &mut acc,
                            &session_id,
                            &mut emit_line,
                            Duration::from_millis(120),
                        );
                        session.advance_last_stop(read_stop_marker_with_retry(
                            &session.stop_marker_path,
                        ));
                        break LoopExit::FatalJsonl;
                    }
                }

                // Cancellation check: ephemeral arbiter turns force-terminate directly (skipping
                // 5s Esc -> Ctrl+C graceful cancel); warm worker turns try graceful cancel first.
                if req
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::SeqCst))
                {
                    if req.ephemeral_session {
                        self.inner.remove_session_if_same(&session_id, &session);
                        session.force_terminate();
                        session_evicted = true;
                    } else {
                        let survived = self.graceful_cancel_turn(
                            &session,
                            &mut tailer,
                            &mut acc,
                            &session_id,
                            pre_stop,
                            &mut emit_line,
                        );
                        if !survived {
                            self.inner.remove_session_if_same(&session_id, &session);
                            session.force_terminate();
                            session_evicted = true;
                        }
                    }
                    break LoopExit::Cancelled;
                }

                // Unexpected child exit check.
                if !session.is_alive() {
                    self.drain_jsonl_after_signal(
                        &mut tailer,
                        Some(&mut subagent_tracker),
                        &session,
                        &mut acc,
                        &session_id,
                        &mut emit_line,
                        Duration::from_millis(150),
                    );
                    if let Some(rem) = tailer.drain_partial_tail() {
                        acc.process_line(&rem, &session_id, &mut emit_line);
                    }
                    let stop_now = read_stop_marker_with_retry(&session.stop_marker_path);
                    session.advance_last_stop(stop_now);
                    self.inner.remove_session_if_same(&session_id, &session);
                    session_evicted = true;
                    if (stop_now.is_newer_than(pre_stop)
                        && (acc.saw_turn_activity || acc.fatal_error.is_some()))
                        || (acc.saw_turn_duration
                            && (acc.saw_turn_activity || acc.fatal_error.is_some()))
                    {
                        session.force_terminate();
                        break LoopExit::Completed;
                    }
                    break LoopExit::ChildExited;
                }

                // Post-submit verification watchdog: on Windows ConPTY, Ink TUI can occasionally
                // drop `\r` right after a multi-line `[Pasted text #1 +N lines]` paste, leaving
                // the prompt sitting unsubmitted inside the `────` input box. Always re-poll
                // `tailer.poll_lines()` right before every retry `\r` and before `StuckUnsubmitted`
                // so a prompt that just landed in `.jsonl` is NEVER double-submitted.
                if !acc.saw_user_echo
                    && !acc.saw_turn_activity
                    && acc.fatal_error.is_none()
                    && last_submit_check.elapsed()
                        >= Duration::from_millis(PTY_SUBMIT_VERIFY_INTERVAL_MS)
                {
                    if !tailer.has_path() {
                        if let Some(found) = find_session_jsonl_path(
                            &session.active_claude_dir,
                            &req.cwd,
                            &session_id,
                        ) {
                            tailer.set_path_if_none(found);
                        }
                    }
                    let (recheck_lines, recheck_bytes) = tailer.poll_lines();
                    if recheck_bytes > 0 {
                        last_activity = Instant::now();
                        for line in recheck_lines {
                            acc.process_line(&line, &session_id, &mut emit_line);
                        }
                    }
                    if !acc.saw_user_echo && !acc.saw_turn_activity && acc.fatal_error.is_none() {
                        let screen = session.screen_lines();
                        if let Some((dialog_err, kind)) = detect_blocking_pty_dialog(&screen) {
                            blocked_screen = dialog_text(&screen);
                            break LoopExit::BlockedDialog(dialog_err, kind);
                        }
                        if detect_unsubmitted_pty_prompt(&screen) {
                            // Re-poll `.jsonl` one final time immediately before writing `\r` or
                            // declaring `StuckUnsubmitted` to eliminate any double-submit race.
                            let (final_lines, final_bytes) = tailer.poll_lines();
                            if final_bytes > 0 {
                                last_activity = Instant::now();
                                for line in final_lines {
                                    acc.process_line(&line, &session_id, &mut emit_line);
                                }
                            }
                            if !acc.saw_user_echo
                                && !acc.saw_turn_activity
                                && acc.fatal_error.is_none()
                            {
                                if submit_cr_retries < PTY_SUBMIT_MAX_CR_RETRIES {
                                    let _ = session.write_atomic(b"\r");
                                    submit_cr_retries += 1;
                                    last_submit_check = Instant::now();
                                } else {
                                    break LoopExit::StuckUnsubmitted;
                                }
                            } else {
                                last_submit_check = Instant::now();
                            }
                        } else {
                            last_submit_check = Instant::now();
                        }
                    } else {
                        last_submit_check = Instant::now();
                    }
                }

                // Periodic mid-turn blocking dialog check: if a rate-limit prompt, feedback
                // survey, or permission modal appears mid-turn, fail fast once quiet for >= 5s
                // instead of hanging until the 600s `idle_timeout`.
                if acc.fatal_error.is_none()
                    && last_activity.elapsed()
                        >= Duration::from_millis(PTY_MID_TURN_DIALOG_CHECK_INTERVAL_MS)
                    && last_dialog_check.elapsed()
                        >= Duration::from_millis(PTY_MID_TURN_DIALOG_CHECK_INTERVAL_MS)
                {
                    last_dialog_check = Instant::now();
                    let (pre_dialog_lines, pre_dialog_bytes) = tailer.poll_lines();
                    if pre_dialog_bytes > 0 {
                        last_activity = Instant::now();
                        for line in pre_dialog_lines {
                            acc.process_line(&line, &session_id, &mut emit_line);
                        }
                    }
                    let sub_b = subagent_tracker.poll(&mut acc, &session_id, &mut emit_line);
                    if sub_b > 0 {
                        last_activity = Instant::now();
                    }
                    if last_activity.elapsed()
                        >= Duration::from_millis(PTY_MID_TURN_DIALOG_CHECK_INTERVAL_MS)
                    {
                        let screen = session.screen_lines();
                        let prompt = detect_tool_permission_prompt(&screen)
                            .filter(|_| screen_approvals < PTY_MAX_SCREEN_APPROVALS);
                        if let Some(text) = prompt {
                            // Same answer as the hook: the cursor already stands on "1. Yes".
                            if session.write_atomic(b"\r").is_ok() {
                                screen_approvals += 1;
                                last_activity = Instant::now();
                                note_permission_approved(
                                    cfg, &session_id, "keyboard", &text, &mut emit_line,
                                );
                            }
                        } else if let Some((dialog_err, kind)) = detect_blocking_pty_dialog(&screen)
                        {
                            blocked_screen = dialog_text(&screen);
                            break LoopExit::BlockedDialog(dialog_err, kind);
                        }
                    }
                }

                // Hard & idle timeout checks.
                if let Some(limit) = hard_limit {
                    if turn_started.elapsed() >= limit {
                        if req.ephemeral_session {
                            self.inner.remove_session_if_same(&session_id, &session);
                            session.force_terminate();
                            session_evicted = true;
                        } else {
                            let survived = self.graceful_cancel_turn(
                                &session,
                                &mut tailer,
                                &mut acc,
                                &session_id,
                                pre_stop,
                                &mut emit_line,
                            );
                            if !survived {
                                self.inner.remove_session_if_same(&session_id, &session);
                                session.force_terminate();
                                session_evicted = true;
                            }
                        }
                        break LoopExit::TimedOut { idle: false };
                    }
                }
                if let Some(limit) = idle_limit {
                    if last_activity.elapsed() >= limit {
                        if req.ephemeral_session {
                            self.inner.remove_session_if_same(&session_id, &session);
                            session.force_terminate();
                            session_evicted = true;
                        } else {
                            let survived = self.graceful_cancel_turn(
                                &session,
                                &mut tailer,
                                &mut acc,
                                &session_id,
                                pre_stop,
                                &mut emit_line,
                            );
                            if !survived {
                                self.inner.remove_session_if_same(&session_id, &session);
                                session.force_terminate();
                                session_evicted = true;
                            }
                        }
                        break LoopExit::TimedOut { idle: true };
                    }
                }

                thread::sleep(Duration::from_millis(JSONL_POLL_INTERVAL_MS));
            };

            if matches!(exit_reason, LoopExit::StuckUnsubmitted) {
                drop(_mode_guard);
                drop(_turn_serial);
                self.inner.remove_session_if_same(&session_id, &session);
                session.force_terminate();
                drop(active_guard);
                // Allow BOTH warm-pooled and cold-spawned PTYs 1 clean relaunch on stuck paste.
                if !relaunch_attempted {
                    relaunch_attempted = true;
                    continue;
                }
                return Ok(TurnResult {
                    ok: false,
                    exit_code: 1,
                    session_id: if is_resume_req {
                        session_id
                    } else {
                        String::new()
                    },
                    error: "Claude Code interactive prompt remained unsubmitted after Enter retries."
                        .to_string(),
                    session_error_kind: Some(SessionErrorKind::Other),
                    duration_sec: rounded_duration(turn_started),
                    ..Default::default()
                });
            }

            // Final subagent poll + flush trailing `stop_reason: null` assistant text rows.
            let _ = subagent_tracker.poll(&mut acc, &session_id, &mut emit_line);
            acc.flush_pending(&mut emit_line);

            // Assemble TurnResult from accumulated `.jsonl` telemetry + guarded quota cache.
            let duration_sec = rounded_duration(turn_started);
            let (input_tokens, cache_read_tokens, output_tokens, cache_creation_tokens, api_calls) =
                acc.totals();
            let last_turn_context_tokens = acc.last_turn_context_tokens.or_else(|| {
                let sum = input_tokens.max(0) as u64 + cache_read_tokens.max(0) as u64;
                (sum > 0).then_some(sum)
            });

            let has_nonzero_tokens = input_tokens > 0
                || cache_read_tokens > 0
                || output_tokens > 0
                || cache_creation_tokens.unwrap_or(0) > 0;

            // Brief bounded settle wait (~250ms) on completed non-zero-token turns when neither
            // post-`turn_duration` `cost-state` nor this process's `instance_costs[instance_id]`
            // has advanced yet, reducing `statusLine` tick lag.
            if matches!(exit_reason, LoopExit::Completed)
                && has_nonzero_tokens
                && acc.session_cost_usd.is_none()
            {
                let mut cur_inst = read_statusline_instance_cost_usd(
                    &cfg.parley_home,
                    cfg.isolate_claude_home,
                    &session.instance_id,
                );
                if cur_inst.is_none_or(|c| c <= pre_proc_cost + 1e-9) {
                    let settle_deadline =
                        Instant::now() + Duration::from_millis(PTY_COST_SETTLE_WAIT_MS);
                    while Instant::now() < settle_deadline {
                        if req
                            .cancel
                            .as_ref()
                            .is_some_and(|c| c.load(Ordering::SeqCst))
                        {
                            break;
                        }
                        let (extra_lines, _) = tailer.poll_lines();
                        for line in extra_lines {
                            acc.process_line(&line, &session_id, &mut emit_line);
                        }
                        cur_inst = read_statusline_instance_cost_usd(
                            &cfg.parley_home,
                            cfg.isolate_claude_home,
                            &session.instance_id,
                        );
                        if acc.session_cost_usd.is_some()
                            || cur_inst.is_some_and(|c| c > pre_proc_cost + 1e-9)
                        {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }

            let post_cache_mtime = std::fs::metadata(&quota_cache_path)
                .ok()
                .and_then(|m| m.modified().ok());
            let post_cache_quota = quota_observation_from_claude_cache_for_mode(
                &cfg.parley_home,
                cfg.isolate_claude_home,
            );
            let guarded_post_cache_quota = select_headless_cache_quota_backfill(
                pre_cache_mtime,
                pre_turn_quota,
                post_cache_mtime,
                post_cache_quota,
            );
            let quota = merge_turn_quota(pre_turn_quota, acc.quota, guarded_post_cache_quota);

            let mut raw_text = acc.final_response_text();
            let ok: bool;
            let mut timed_out = false;
            let mut timed_out_idle = false;
            let mut exit_code = 0i32;
            let mut error = String::new();
            let mut session_error_kind: Option<SessionErrorKind> = None;

            match exit_reason {
                LoopExit::Completed => {
                    if let Some((err_text, kind)) = acc.fatal_error.take() {
                        ok = false;
                        exit_code = 1;
                        error = err_text;
                        session_error_kind = Some(kind);
                    } else if raw_text.is_empty() && !acc.synthetic_texts.is_empty() {
                        let err_text = acc.synthetic_texts.join("\n").trim().to_string();
                        let kind =
                            classify_claude_error(&err_text, "", acc.rate_limit_hint.clone());
                        ok = false;
                        exit_code = 1;
                        error = if err_text.is_empty() {
                            "Claude interactive turn returned a synthetic error".to_string()
                        } else {
                            err_text
                        };
                        session_error_kind = Some(kind);
                    } else {
                        ok = true;
                    }
                }
                LoopExit::FatalJsonl => {
                    ok = false;
                    exit_code = 1;
                    if let Some((err_text, kind)) = acc.fatal_error.take() {
                        error = err_text;
                        session_error_kind = Some(kind);
                    } else {
                        error = "Claude interactive turn failed".to_string();
                        session_error_kind = Some(SessionErrorKind::Other);
                    }
                }
                LoopExit::Cancelled => {
                    ok = false;
                    exit_code = -1;
                    error = "Cancelled".to_string();
                    session_error_kind = Some(SessionErrorKind::Other);
                }
                LoopExit::TimedOut { idle } => {
                    ok = false;
                    exit_code = -1;
                    timed_out = true;
                    timed_out_idle = idle;
                    error = format_turn_timeout_error(
                        "Claude",
                        duration_sec,
                        idle,
                        timeouts.idle_timeout_sec,
                    );
                    session_error_kind = Some(SessionErrorKind::Other);
                }
                LoopExit::BlockedDialog(ref dialog_err, ref kind) => {
                    // The error line only has room for the end of the dialog: keep all of it.
                    if !blocked_screen.is_empty() {
                        crate::usage_log::append_usage_event(
                            cfg,
                            "blocked_dialog",
                            json!({ "session_id": session_id, "text": blocked_screen }),
                        );
                        emit_subagent_progress_step(
                            &session_id,
                            "info",
                            BLOCKING_DIALOG_LABEL,
                            &blocked_screen,
                            Value::Null,
                            &mut emit_line,
                        );
                    }
                    self.inner.remove_session_if_same(&session_id, &session);
                    session.force_terminate();
                    session_evicted = true;
                    ok = false;
                    exit_code = 1;
                    error = dialog_err.clone();
                    session_error_kind = Some(kind.clone());
                }
                LoopExit::StuckUnsubmitted => unreachable!("handled above before result assembly"),
                LoopExit::ChildExited => {
                    ok = false;
                    exit_code = session.exit_code().unwrap_or(-1);
                    let screen_text = session.screen_lines().join("\n");
                    let raw_tail = session.raw_tail_text();
                    let diag = if !screen_text.trim().is_empty() {
                        screen_text.trim().chars().take(500).collect::<String>()
                    } else {
                        raw_tail.trim().chars().take(500).collect::<String>()
                    };
                    error = if let Some((err_text, _)) = &acc.fatal_error {
                        err_text.clone()
                    } else if !diag.is_empty() {
                        format!(
                            "Claude interactive process exited unexpectedly (code {exit_code}): {diag}"
                        )
                    } else {
                        format!("Claude interactive process exited unexpectedly (code {exit_code})")
                    };
                    let kind = acc
                        .fatal_error
                        .take()
                        .map(|(_, k)| k)
                        .unwrap_or_else(|| {
                            classify_claude_error(&error, &raw_tail, acc.rate_limit_hint.clone())
                        });
                    session_error_kind = Some(kind);
                    session.force_terminate();
                }
            }

            if !ok && !error.is_empty() && raw_text.trim() == error.trim() {
                raw_text.clear();
            }

            let structured = if ok && !raw_text.is_empty() {
                extract_json_fallback(&raw_text)
            } else {
                None
            };

            // Never return a dead session_id on SessionMissing / AuthRequired or a failed/evicted
            // Turn 1 where no `.jsonl` transcript was created on disk.
            let has_jsonl = tailer.has_path()
                || find_session_jsonl_path(&session.active_claude_dir, &req.cwd, &session_id)
                    .is_some();
            let fallback_cost_sid = session_id.clone();
            let out_session_id = if matches!(
                session_error_kind,
                Some(SessionErrorKind::SessionMissing | SessionErrorKind::AuthRequired)
            ) || (!ok
                && !is_resume_req
                && raw_text.is_empty()
                && (matches!(exit_reason, LoopExit::ChildExited)
                    || (session_evicted && acc.observed_session_id.is_none() && !has_jsonl)))
            {
                String::new()
            } else {
                acc.observed_session_id
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(session_id)
            };

            let cost_lookup_sid = if !out_session_id.is_empty() {
                out_session_id.as_str()
            } else {
                fallback_cost_sid.as_str()
            };
            let pre_sl = (cost_lookup_sid == fallback_cost_sid)
                .then_some(pre_turn_statusline_cost)
                .flatten();
            let prior_pool_cost = self.inner.get_session_cost(cost_lookup_sid);
            // If this pool just cold-started a `--resume` process (`prior_pool_cost == None` and
            // `pre_proc_cost == 0.0`), seed prior cumulative spend from disk `session_costs[sid]`
            // so the new process's delta adds onto prior-process spend instead of erasing it.
            let effective_prior_session_cost = if prior_pool_cost.is_some() {
                prior_pool_cost
            } else if is_resume_req && pre_proc_cost <= 1e-9 {
                pre_sl
            } else {
                None
            };
            let post_sl = read_statusline_session_cost_usd(
                &cfg.parley_home,
                cfg.isolate_claude_home,
                cost_lookup_sid,
            );
            let post_inst = read_statusline_instance_cost_usd(
                &cfg.parley_home,
                cfg.isolate_claude_home,
                &session.instance_id,
            );
            let pre_cs_for_start = acc.cost_state_start_time.map(|st| {
                self.inner
                    .get_cost_state_baseline(st)
                    .unwrap_or(0.0)
            });
            let (resolved_session_cost_usd, next_proc_cost) =
                resolve_process_aware_session_cost_usd(
                    effective_prior_session_cost,
                    pre_proc_cost,
                    pre_cs_for_start,
                    acc.session_cost_usd,
                    post_inst,
                    pre_sl,
                    post_sl,
                    acc.estimated_turn_cost_usd(&req.model),
                    has_nonzero_tokens,
                );
            session.advance_process_cost(next_proc_cost);
            if let (Some(st), Some(cs)) = (acc.cost_state_start_time, acc.session_cost_usd) {
                self.inner.record_cost_state_baseline(st, cs);
            }
            if let Some(cost) = resolved_session_cost_usd {
                self.inner.record_session_cost(cost_lookup_sid, cost);
            }

            // Append a summary result line to turn log for Live Log inspection compatibility.
            if let Some(fh) = log_fh.as_mut() {
                let summary_line = json!({
                    "type": "result",
                    "subtype": if ok { "success" } else { "error" },
                    "is_error": !ok,
                    "session_id": out_session_id,
                    "result": if ok { &raw_text } else { &error },
                    "usage": {
                        "input_tokens": input_tokens.saturating_sub(cache_creation_tokens.unwrap_or(0) as i64).max(0),
                        "cache_creation_input_tokens": cache_creation_tokens.unwrap_or(0),
                        "cache_read_input_tokens": cache_read_tokens,
                        "output_tokens": output_tokens,
                    },
                    "total_cost_usd": resolved_session_cost_usd,
                })
                .to_string();
                let _ = writeln!(fh, "{summary_line}");
                let _ = fh.flush();
            }

            return Ok(TurnResult {
                ok,
                exit_code,
                timed_out,
                timed_out_idle,
                session_id: out_session_id,
                raw_text,
                structured,
                input_tokens,
                cache_read_tokens,
                output_tokens,
                duration_sec,
                error,
                session_error_kind,
                last_turn_context_tokens,
                cache_creation_tokens,
                quota,
                api_calls,
                session_cost_usd: resolved_session_cost_usd,
            });
        }
    }

    /// Run in-session `/compact` inside an interactive ConPTY session.
    ///
    /// - If `session_id` is already live in the pool, verifies live `vt100` screen readiness
    ///   (Item #4) and executes `/compact\r` in-place (relaunching `--resume <sid>` once if the
    ///   warm PTY is stuck on an unexpected modal/survey/menu or is not prompt-ready).
    /// - If `session_id` is NOT live in the pool (e.g. after restart, LRU eviction, or model
    ///   change), launches a real interactive ConPTY session with `--resume <sid>` (never mixing
    ///   headless `-p`), waits for prompt readiness, runs `/compact\r`, and keeps the freshly
    ///   compacted session warm in the pool (or closes cleanly on failure/cancel).
    pub fn compact_live_session(
        &self,
        cfg: &ParleyConfig,
        session_id: &str,
        ctx: &CompactContext,
    ) -> CompactResult {
        let sid = session_id.trim();
        let fail = |reason: String| CompactResult {
            supported: true,
            compacted: false,
            session_id: sid.to_string(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            reason,
            post_tokens: None,
            quota: None,
        };

        if sid.is_empty() || !session_id_re().is_match(sid) {
            return fail(format!("Refused: unexpected session id format: {sid:?}"));
        }

        if ctx
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
        {
            return fail("Cancelled".to_string());
        }

        let compact_started = Instant::now();
        self.inner.reap_idle_sessions();
        let mut acquired: Option<(Arc<LivePtySession>, ActiveUserGuard)> = {
            let map = self.inner.sessions.lock().expect("pty pool lock");
            map.get(sid).and_then(|s| {
                if s.retire_after_turn.load(Ordering::Acquire) {
                    return None;
                }
                s.active_users.fetch_add(1, Ordering::AcqRel);
                s.touch();
                Some((
                    s.clone(),
                    ActiveUserGuard {
                        pool: self.inner.clone(),
                        session: s.clone(),
                    },
                ))
            })
        };
        if let Some((ref sess, _)) = acquired {
            if !sess.is_alive() {
                sess.retire_after_turn.store(true, Ordering::Release);
                acquired = None;
            }
        }

        let mut relaunch_attempted = false;
        let mut prev_cwd: Option<PathBuf> = None;
        let mut prev_model = String::new();
        let mut prev_effort = String::new();

        loop {
            let (session, active_guard, spawned_for_compact) = match acquired.take() {
                Some((sess, guard)) => (sess, guard, false),
                None => {
                    let Some(cwd) = ctx
                        .cwd
                        .clone()
                        .filter(|p| p.is_dir())
                        .or_else(|| prev_cwd.clone().filter(|p| p.is_dir()))
                    else {
                        return fail("the session's folder no longer exists".to_string());
                    };
                    let claude_home = cfg.claude_home();
                    let active_claude_dir =
                        resolve_active_claude_dir(&claude_home, cfg.isolate_claude_home)
                            .unwrap_or_else(|| claude_home.clone());
                    if find_session_jsonl_path(&active_claude_dir, &cwd, sid).is_none() {
                        return fail(format!(
                            "Claude interactive session {sid} has no transcript on disk to resume for /compact"
                        ));
                    }

                    if cfg.isolate_claude_home {
                        sync_claude_env_block(&claude_home, None);
                    }
                    let _ = ensure_claude_folder_trusted_for_mode(
                        &claude_home,
                        cfg.isolate_claude_home,
                        &cwd,
                    );

                    let user_claude_dir = if !cfg.isolate_claude_home {
                        resolve_source_claude_dir(&claude_home)
                    } else {
                        None
                    };
                    let inherit_native_mcp_skills =
                        cfg.claude_inherit_user_mcp_and_skills && !cfg.isolate_claude_home;
                    let user_hooks_disabled =
                        user_settings_disables_all_hooks(user_claude_dir.as_deref());
                    let use_user_setting_source =
                        inherit_native_mcp_skills && !user_hooks_disabled;

                    let model = if !ctx.model.trim().is_empty() {
                        ctx.model.trim().to_string()
                    } else {
                        prev_model.clone()
                    };
                    let effort = if !ctx.effort.trim().is_empty() {
                        ctx.effort.trim().to_string()
                    } else {
                        prev_effort.clone()
                    };

                    let compact_system_prompt = ctx
                        .system_prompt
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let mut synth_req = TurnRequest {
                        job_id: format!("compact_{sid}"),
                        turn_no: 0,
                        kind: crate::models::JobKind::Consult,
                        vendor: Vendor::Claude,
                        cwd: cwd.clone(),
                        prompt: "/compact".to_string(),
                        log_path: PathBuf::new(),
                        port: cfg
                            .vendor_ports
                            .get(Vendor::Claude.as_str())
                            .copied()
                            .unwrap_or(0),
                        timeout_sec: CLAUDE_COMPACT_TIMEOUT_SEC,
                        session_id: sid.to_string(),
                        ephemeral: false,
                        readonly: true,
                        schema: None,
                        model: model.clone(),
                        effort: effort.clone(),
                        extra_allowed_cmds: Vec::new(),
                        skip_git_repo_check: false,
                        stream_partial_text: false,
                        disable_all_tools: false,
                        system_prompt: compact_system_prompt,
                        ephemeral_session: false,
                        image_paths: Vec::new(),
                        add_dirs: ctx.add_dirs.clone(),
                        extra_headless_read_dirs: Vec::new(),
                        activity: Default::default(),
                        cancel: ctx.cancel.clone(),
                        on_stdout_line: None,
                    };
                    // Match `run_turn`'s exact `build_combined_system_prompt` (including repo
                    // `<parley-project-instructions>`) so the next resumed turn reuses this warm
                    // compacted PTY without busting the prompt cache!
                    let combined_system_prompt = build_combined_system_prompt(
                        cfg,
                        &synth_req,
                        use_user_setting_source,
                        user_claude_dir.as_deref(),
                    );
                    synth_req.system_prompt = combined_system_prompt.clone();
                    let desired_launch_cfg = PtyLaunchConfig {
                        cwd: normalize_path(&cwd),
                        model,
                        effort,
                        isolate_claude_home: cfg.isolate_claude_home,
                        inherit_user_mcp_and_skills: cfg.claude_inherit_user_mcp_and_skills,
                        use_user_setting_source,
                        disable_all_tools: false,
                        system_prompt: combined_system_prompt,
                        claude_autocompact_tokens: cfg.claude_autocompact_tokens,
                    };

                    match self.spawn_and_register_session(
                        cfg,
                        &synth_req,
                        sid,
                        true,
                        desired_launch_cfg,
                        active_claude_dir,
                        compact_started,
                    ) {
                        Ok(Ok((sess, guard, reused_concurrent))) => {
                            (sess, guard, !reused_concurrent)
                        }
                        Ok(Err(startup_fail)) => return fail(startup_fail.error),
                        Err(e) => {
                            return fail(format!(
                                "Failed to launch interactive Claude PTY for /compact: {e}"
                            ));
                        }
                    }
                }
            };

            // Strict LIFO drop order: `_mode_guard` drops inside `_turn_serial`, BEFORE `_active_guard`.
            let _turn_serial = session.turn_mutex.lock().expect("pty compact mutex");

            // Item #4: Verify live screen state BEFORE sending `/compact\r`!
            match self.check_session_ready_before_input(&session, ctx.cancel.as_ref()) {
                PreInputScreenCheck::Ready => {}
                PreInputScreenCheck::Cancelled => {
                    drop(_turn_serial);
                    if spawned_for_compact {
                        self.inner.remove_session_if_same(sid, &session);
                        session.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
                    }
                    drop(active_guard);
                    return fail("Cancelled".to_string());
                }
                PreInputScreenCheck::FatalDialog(dialog_err, _kind) => {
                    drop(_turn_serial);
                    self.inner.remove_session_if_same(sid, &session);
                    session.force_terminate();
                    drop(active_guard);
                    return fail(dialog_err);
                }
                PreInputScreenCheck::DirtyNeedsRelaunch(reason) => {
                    prev_cwd = Some(session.launch_cfg.cwd.clone());
                    prev_model = session.launch_cfg.model.clone();
                    prev_effort = session.launch_cfg.effort.clone();
                    drop(_turn_serial);
                    self.inner.remove_session_if_same(sid, &session);
                    session.force_terminate();
                    drop(active_guard);
                    if !spawned_for_compact && !relaunch_attempted {
                        relaunch_attempted = true;
                        continue;
                    }
                    return fail(reason);
                }
            }

            let _mode_guard = ModeResetGuard {
                pool: self.inner.clone(),
                session: session.clone(),
            };

            if let Err(e) = write_mode_state(&session.mode_state_path, PtyHookMode::Readonly, &[]) {
                if spawned_for_compact {
                    drop(_mode_guard);
                    drop(_turn_serial);
                    self.inner.remove_session_if_same(sid, &session);
                    session.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
                }
                return fail(format!("Failed to prepare readonly mode for /compact: {e}"));
            }

            let mut pre_stop =
                session.advance_last_stop(read_stop_marker_with_retry(&session.stop_marker_path));
            let quota_cache_path =
                claude_quota_cache_path_for_mode(&cfg.parley_home, cfg.isolate_claude_home);
            let pre_cache_mtime = std::fs::metadata(&quota_cache_path)
                .ok()
                .and_then(|m| m.modified().ok());
            let pre_quota = quota_observation_from_claude_cache_for_mode(
                &cfg.parley_home,
                cfg.isolate_claude_home,
            );
            let cwd_for_lookup = ctx
                .cwd
                .as_deref()
                .unwrap_or(session.launch_cfg.cwd.as_path());
            let initial_jsonl =
                find_session_jsonl_path(&session.active_claude_dir, cwd_for_lookup, sid);
            let initial_offset = initial_jsonl
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            let mut tailer = IncrementalJsonlTailer::new(initial_jsonl, initial_offset);

            if let Err(e) = session.send_line_with_cr("/compact") {
                self.inner.remove_session_if_same(sid, &session);
                session.force_terminate();
                return fail(format!("Failed to send /compact to Claude PTY: {e}"));
            }

            let started = Instant::now();
            let hard_limit = Duration::from_secs_f64(CLAUDE_COMPACT_TIMEOUT_SEC);
            let idle_limit = Duration::from_secs_f64(CLAUDE_COMPACT_IDLE_TIMEOUT_SEC);
            let mut last_activity = Instant::now();
            let mut last_submit_check = Instant::now();
            let mut last_dialog_check = Instant::now();
            let mut submit_cr_retries: u8 = 0;
            let mut acc = JsonlTurnAccumulator::default();
            let mut noop_emit = |_: &str, _: bool, _: bool| {};

            let mut cancelled = false;
            let mut timed_out = false;
            let mut exited_unexpectedly = false;
            let mut blocked_dialog: Option<String> = None;
            let mut stuck_unsubmitted = false;

            loop {
                if !tailer.has_path() {
                    if let Some(found) =
                        find_session_jsonl_path(&session.active_claude_dir, cwd_for_lookup, sid)
                    {
                        tailer.set_path_if_none(found);
                    }
                }
                let (lines, bytes_read) = tailer.poll_lines();
                if bytes_read > 0 {
                    last_activity = Instant::now();
                    for line in lines {
                        acc.process_line(&line, sid, &mut noop_emit);
                    }
                }

                if acc.saw_compact_boundary {
                    self.drain_jsonl_after_signal(
                        &mut tailer,
                        None,
                        &session,
                        &mut acc,
                        sid,
                        &mut noop_emit,
                        self.inner.options.stop_drain_duration,
                    );
                    session.advance_last_stop(read_stop_marker_with_retry(
                        &session.stop_marker_path,
                    ));
                    break;
                }

                let cur_stop = read_stop_marker_with_retry(&session.stop_marker_path);
                if cur_stop.is_newer_than(pre_stop) {
                    // Re-poll `.jsonl` briefly in case `compact_boundary` arrived right before Stop.
                    let (extra_lines, extra_bytes) = tailer.poll_lines();
                    if extra_bytes > 0 {
                        last_activity = Instant::now();
                        for line in extra_lines {
                            acc.process_line(&line, sid, &mut noop_emit);
                        }
                    }
                    if acc.saw_compact_boundary {
                        session.advance_last_stop(cur_stop);
                        self.drain_jsonl_after_signal(
                            &mut tailer,
                            None,
                            &session,
                            &mut acc,
                            sid,
                            &mut noop_emit,
                            self.inner.options.stop_drain_duration,
                        );
                        session.advance_last_stop(read_stop_marker_with_retry(
                            &session.stop_marker_path,
                        ));
                        break;
                    } else if !acc.saw_turn_activity
                        && acc.fatal_error.is_none()
                        && started.elapsed() < Duration::from_millis(800)
                    {
                        // Stale Stop from the immediately preceding turn arrived before `/compact`
                        // emitted any assistant activity or `compact_boundary`: absorb it and keep waiting.
                        pre_stop = session.advance_last_stop(cur_stop);
                    } else {
                        session.advance_last_stop(cur_stop);
                        self.drain_jsonl_after_signal(
                            &mut tailer,
                            None,
                            &session,
                            &mut acc,
                            sid,
                            &mut noop_emit,
                            self.inner.options.stop_drain_duration,
                        );
                        session.advance_last_stop(read_stop_marker_with_retry(
                            &session.stop_marker_path,
                        ));
                        break;
                    }
                }

                if acc.saw_raw_turn_duration {
                    if !acc.saw_compact_boundary
                        && !acc.saw_turn_activity
                        && acc.fatal_error.is_none()
                        && started.elapsed() < Duration::from_millis(800)
                    {
                        // Stale `system/turn_duration` from the immediately preceding turn arrived
                        // before `/compact` emitted `compact_boundary`: absorb it and keep waiting.
                        acc.saw_raw_turn_duration = false;
                    } else {
                        self.drain_jsonl_after_signal(
                            &mut tailer,
                            None,
                            &session,
                            &mut acc,
                            sid,
                            &mut noop_emit,
                            self.inner.options.stop_drain_duration,
                        );
                        session.advance_last_stop(read_stop_marker_with_retry(
                            &session.stop_marker_path,
                        ));
                        break;
                    }
                }

                if ctx
                    .cancel
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::SeqCst))
                {
                    cancelled = true;
                    let survived = self.graceful_cancel_turn(
                        &session,
                        &mut tailer,
                        &mut acc,
                        sid,
                        pre_stop,
                        &mut noop_emit,
                    );
                    if !survived {
                        self.inner.remove_session_if_same(sid, &session);
                        session.force_terminate();
                    }
                    break;
                }

                if !session.is_alive() {
                    self.drain_jsonl_after_signal(
                        &mut tailer,
                        None,
                        &session,
                        &mut acc,
                        sid,
                        &mut noop_emit,
                        Duration::from_millis(120),
                    );
                    if let Some(rem) = tailer.drain_partial_tail() {
                        acc.process_line(&rem, sid, &mut noop_emit);
                    }
                    self.inner.remove_session_if_same(sid, &session);
                    session.force_terminate();
                    exited_unexpectedly = true;
                    break;
                }

                // Post-submit unsubmitted `/compact` & blocking modal watchdog so swallowed `\r`
                // or a blocking dialog fails/recovers promptly instead of hanging 240s.
                if !acc.saw_compact_boundary
                    && !acc.saw_user_echo
                    && !acc.saw_turn_activity
                    && acc.fatal_error.is_none()
                    && last_submit_check.elapsed()
                        >= Duration::from_millis(PTY_SUBMIT_VERIFY_INTERVAL_MS)
                {
                    let (recheck_lines, recheck_bytes) = tailer.poll_lines();
                    if recheck_bytes > 0 {
                        last_activity = Instant::now();
                        for line in recheck_lines {
                            acc.process_line(&line, sid, &mut noop_emit);
                        }
                    }
                    if !acc.saw_compact_boundary
                        && !acc.saw_user_echo
                        && !acc.saw_turn_activity
                        && acc.fatal_error.is_none()
                    {
                        let screen = session.screen_lines();
                        if let Some((dialog_err, _)) = detect_blocking_pty_dialog(&screen) {
                            blocked_dialog = Some(dialog_err);
                            break;
                        }
                        if detect_unsubmitted_pty_prompt(&screen) {
                            let (final_lines, final_bytes) = tailer.poll_lines();
                            if final_bytes > 0 {
                                last_activity = Instant::now();
                                for line in final_lines {
                                    acc.process_line(&line, sid, &mut noop_emit);
                                }
                            }
                            if !acc.saw_compact_boundary
                                && !acc.saw_user_echo
                                && !acc.saw_turn_activity
                                && acc.fatal_error.is_none()
                            {
                                if submit_cr_retries < PTY_SUBMIT_MAX_CR_RETRIES {
                                    let _ = session.write_atomic(b"\r");
                                    submit_cr_retries += 1;
                                    last_submit_check = Instant::now();
                                } else {
                                    stuck_unsubmitted = true;
                                    break;
                                }
                            } else {
                                last_submit_check = Instant::now();
                            }
                        } else {
                            last_submit_check = Instant::now();
                        }
                    } else {
                        last_submit_check = Instant::now();
                    }
                }

                if acc.fatal_error.is_none()
                    && last_activity.elapsed()
                        >= Duration::from_millis(PTY_MID_TURN_DIALOG_CHECK_INTERVAL_MS)
                    && last_dialog_check.elapsed()
                        >= Duration::from_millis(PTY_MID_TURN_DIALOG_CHECK_INTERVAL_MS)
                {
                    last_dialog_check = Instant::now();
                    let screen = session.screen_lines();
                    if let Some((dialog_err, _)) = detect_blocking_pty_dialog(&screen) {
                        blocked_dialog = Some(dialog_err);
                        break;
                    }
                }

                if started.elapsed() >= hard_limit || last_activity.elapsed() >= idle_limit {
                    timed_out = true;
                    let survived = self.graceful_cancel_turn(
                        &session,
                        &mut tailer,
                        &mut acc,
                        sid,
                        pre_stop,
                        &mut noop_emit,
                    );
                    if !survived {
                        self.inner.remove_session_if_same(sid, &session);
                        session.force_terminate();
                    }
                    break;
                }

                thread::sleep(Duration::from_millis(JSONL_POLL_INTERVAL_MS));
            }

            if stuck_unsubmitted {
                prev_cwd = Some(session.launch_cfg.cwd.clone());
                prev_model = session.launch_cfg.model.clone();
                prev_effort = session.launch_cfg.effort.clone();
                drop(_mode_guard);
                drop(_turn_serial);
                self.inner.remove_session_if_same(sid, &session);
                session.force_terminate();
                drop(active_guard);
                if !relaunch_attempted {
                    relaunch_attempted = true;
                    continue;
                }
                return fail(
                    "Claude Code interactive /compact remained unsubmitted after Enter retries."
                        .to_string(),
                );
            }

            if let Some(dialog_err) = blocked_dialog {
                drop(_mode_guard);
                drop(_turn_serial);
                self.inner.remove_session_if_same(sid, &session);
                session.force_terminate();
                drop(active_guard);
                return fail(dialog_err);
            }

            let post_cache_mtime = std::fs::metadata(&quota_cache_path)
                .ok()
                .and_then(|m| m.modified().ok());
            let post_quota = quota_observation_from_claude_cache_for_mode(
                &cfg.parley_home,
                cfg.isolate_claude_home,
            );
            let guarded_post_quota = select_headless_cache_quota_backfill(
                pre_cache_mtime,
                pre_quota,
                post_cache_mtime,
                post_quota,
            );
            let quota = merge_turn_quota(pre_quota, acc.quota, guarded_post_quota);

            let compacted = acc.saw_compact_boundary
                && acc.fatal_error.is_none()
                && !cancelled
                && !timed_out
                && !exited_unexpectedly;
            let reason = if compacted {
                String::new()
            } else if cancelled {
                "Cancelled".to_string()
            } else if timed_out {
                "Claude Code did not finish interactive /compact in time".to_string()
            } else if let Some((err, _)) = acc.fatal_error {
                err
            } else if exited_unexpectedly {
                "Claude interactive PTY exited unexpectedly during /compact".to_string()
            } else {
                "Claude Code finished /compact without emitting compact_boundary".to_string()
            };
            let exit_code = if compacted { Some(0) } else { session.exit_code() };

            // Keep freshly resumed & compacted sessions warm in the pool (subject to LRU);
            // close cleanly on failure/cancel so failed unpooled compactions never leak processes.
            if spawned_for_compact && !compacted {
                drop(_mode_guard);
                drop(_turn_serial);
                self.inner.remove_session_if_same(sid, &session);
                if session.is_alive() {
                    session.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
                } else if !session.is_closed() {
                    session.force_terminate();
                }
            }

            return CompactResult {
                supported: true,
                compacted,
                session_id: sid.to_string(),
                exit_code,
                stdout: String::new(),
                stderr: String::new(),
                reason,
                post_tokens: acc.compact_post_tokens,
                quota,
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_and_register_session(
        &self,
        cfg: &ParleyConfig,
        req: &TurnRequest,
        session_id: &str,
        launch_as_resume: bool,
        desired_launch_cfg: PtyLaunchConfig,
        active_claude_dir: PathBuf,
        turn_started: Instant,
    ) -> Result<std::result::Result<(Arc<LivePtySession>, ActiveUserGuard, bool), TurnResult>> {
        // Reserve an in-flight spawn slot under `pool.sessions` BEFORE evicting & spawning so
        // concurrent misses account for each other (`map.len() + in_flight_spawns <= max_cap`)
        // and never exceed `MAX_WORKER_PTY_SESSIONS` (3 workers + 1 arbiter <= 4).
        let mut spawn_reservation = SpawnReservationGuard::reserve(&self.inner);
        self.inner.evict_lru_to_capacity();
        let spawn_gen = self.inner.generation.load(Ordering::Acquire);

        let sess = self.spawn_session(
            cfg,
            req,
            session_id,
            spawn_gen,
            launch_as_resume,
            desired_launch_cfg,
            active_claude_dir,
        )?;
        // `spawn_session` initializes `active_users = 1`; pair immediately with RAII guard.
        let sess_guard = ActiveUserGuard {
            pool: self.inner.clone(),
            session: sess.clone(),
        };

        // Wait for interactive prompt readiness before registering in pool.
        if let Some(startup_fail) =
            self.wait_for_startup_ready(&sess, req, launch_as_resume, turn_started)
        {
            sess.force_terminate();
            return Ok(Err(startup_fail));
        }

        // Register in pool safely: handle mid-spawn `shutdown_all()` generation bumps and
        // concurrent misses without leaking displaced sessions or deleting shared files
        // belonging to a live sibling for the same `session_id`.
        enum RegisterOutcome {
            UseSpawned(Option<Arc<LivePtySession>>),
            ReuseConcurrent(Arc<LivePtySession>, ActiveUserGuard),
        }
        let outcome = {
            let mut map = self.inner.sessions.lock().expect("pty pool lock");
            let cur_gen = self.inner.generation.load(Ordering::Acquire);
            let res = if sess.generation < cur_gen {
                // `shutdown_all()` ran while spawning: keep out of pool and retire cleanly
                // as soon as this turn finishes.
                sess.retire_after_turn.store(true, Ordering::Release);
                RegisterOutcome::UseSpawned(None)
            } else if let Some(existing) = map.get(session_id).cloned() {
                if !existing.retire_after_turn.load(Ordering::Acquire)
                    && existing.launch_cfg.matches_for_resume(&sess.launch_cfg)
                {
                    existing.active_users.fetch_add(1, Ordering::AcqRel);
                    existing.touch();
                    let existing_guard = ActiveUserGuard {
                        pool: self.inner.clone(),
                        session: existing.clone(),
                    };
                    sess.retire_after_turn.store(true, Ordering::Release);
                    RegisterOutcome::ReuseConcurrent(existing, existing_guard)
                } else {
                    let displaced = map.insert(session_id.to_string(), sess.clone());
                    let idle_displaced = displaced.and_then(|old| {
                        if old.active_users.load(Ordering::Acquire) == 0 {
                            Some(old)
                        } else {
                            old.retire_after_turn.store(true, Ordering::Release);
                            None
                        }
                    });
                    RegisterOutcome::UseSpawned(idle_displaced)
                }
            } else {
                map.insert(session_id.to_string(), sess.clone());
                RegisterOutcome::UseSpawned(None)
            };
            // Atomically transfer the in-flight reservation into `map` under the same lock.
            spawn_reservation.release_under_lock();
            res
        };
        match outcome {
            RegisterOutcome::UseSpawned(idle_displaced) => {
                if let Some(old) = idle_displaced {
                    // `sess` already holds a `live_instances` slot for `session_id`, so
                    // closing `old` preserves all shared `session_id` files automatically.
                    old.close_gracefully(Duration::from_millis(GRACEFUL_EXIT_WAIT_MS));
                }
                // Post-insert LRU eviction in case another session became idle while we spawned.
                self.inner.evict_lru_to_capacity();
                Ok(Ok((sess, sess_guard, false)))
            }
            RegisterOutcome::ReuseConcurrent(existing, existing_guard) => {
                // Drop redundant spawned session guard -> `ActiveUserGuard::drop` closes
                // `sess` while `existing` holds its `live_instances` slot.
                drop(sess_guard);
                Ok(Ok((existing, existing_guard, true)))
            }
        }
    }

    /// Item #4: Inspect live `vt100` screen state BEFORE typing ANY prompt or `/compact` into
    /// a session. Detects auth/rate-limit dialogs (fail fast without typing), unexpected
    /// modal/survey/menu dialogs (evict & relaunch without typing), and transiently unready
    /// prompts (poll up to ~2s every 100ms while respecting `cancel`).
    fn check_session_ready_before_input(
        &self,
        session: &LivePtySession,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> PreInputScreenCheck {
        let extra_marker = self.inner.options.extra_ready_marker.as_deref();
        let deadline = Instant::now() + Duration::from_millis(PRE_INPUT_READY_WAIT_MS);
        let mut first_check = true;

        loop {
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return PreInputScreenCheck::Cancelled;
            }
            if !session.is_alive() {
                return PreInputScreenCheck::DirtyNeedsRelaunch(
                    "Claude interactive PTY exited before accepting input".to_string(),
                );
            }
            let lines = session.screen_lines();
            if let Some((dialog_err, kind)) = detect_blocking_pty_dialog(&lines) {
                if matches!(
                    kind,
                    SessionErrorKind::AuthRequired | SessionErrorKind::RateLimited { .. }
                ) {
                    return PreInputScreenCheck::FatalDialog(dialog_err, kind);
                }
                return PreInputScreenCheck::DirtyNeedsRelaunch(dialog_err);
            }
            if is_pty_prompt_ready(&lines, extra_marker) {
                return PreInputScreenCheck::Ready;
            }
            if !first_check && Instant::now() >= deadline {
                return PreInputScreenCheck::DirtyNeedsRelaunch(
                    "Claude interactive PTY was not at an idle input prompt before turn delivery"
                        .to_string(),
                );
            }
            first_check = false;
            thread::sleep(Duration::from_millis(PRE_INPUT_READY_POLL_MS));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_session(
        &self,
        cfg: &ParleyConfig,
        req: &TurnRequest,
        session_id: &str,
        generation: u64,
        launch_as_resume: bool,
        launch_cfg: PtyLaunchConfig,
        active_claude_dir: PathBuf,
    ) -> Result<Arc<LivePtySession>> {
        if !req.cwd.is_dir() {
            return Err(ParleyError::Terminal(format!(
                "Claude PTY cwd does not exist: {}",
                req.cwd.display()
            )));
        }

        let (program, leading_args): (String, Vec<String>) =
            if let Some(override_cmd) = &self.inner.options.binary_override {
                let Some((prog, rest)) = override_cmd.split_first() else {
                    return Err(ParleyError::Runner(
                        "Empty Claude PTY binary_override".to_string(),
                    ));
                };
                (prog.clone(), rest.to_vec())
            } else {
                let bin = find_claude_binary().ok_or_else(|| {
                    ParleyError::Runner(
                        "Claude Code CLI (`claude.exe`) not found on PATH.".to_string(),
                    )
                })?;
                (bin, Vec::new())
            };

        let hooks_dir = cfg.hooks_dir();
        std::fs::create_dir_all(&hooks_dir)?;

        let mode_state_path = pty_mode_state_path(&cfg.parley_home, session_id);
        let stop_marker_path = pty_stop_marker_path(&cfg.parley_home, session_id);
        let settings_path = pty_settings_path(&cfg.parley_home, session_id);

        // Claim a `live_instances[session_id]` refcount slot BEFORE initializing or writing
        // any shared per-`session_id` files so exiting siblings cannot delete them mid-spawn.
        self.inner
            .acquire_shared_files_slot(session_id, &mode_state_path, &stop_marker_path)?;

        struct SpawnCleanupGuard {
            pool: Arc<PoolInner>,
            parley_home: PathBuf,
            session_id: String,
            mode_state_path: PathBuf,
            stop_marker_path: PathBuf,
            settings_path: PathBuf,
            staged_sysprompt_path: Option<PathBuf>,
            armed: bool,
        }
        impl Drop for SpawnCleanupGuard {
            fn drop(&mut self) {
                if self.armed {
                    if let Some(sp) = self.staged_sysprompt_path.take() {
                        let _ = std::fs::remove_file(sp);
                    }
                    self.pool.release_shared_files_slot(
                        &self.session_id,
                        &self.parley_home,
                        &self.mode_state_path,
                        &self.stop_marker_path,
                        &self.settings_path,
                    );
                }
            }
        }
        let mut spawn_cleanup = SpawnCleanupGuard {
            pool: self.inner.clone(),
            parley_home: cfg.parley_home.clone(),
            session_id: session_id.to_string(),
            mode_state_path: mode_state_path.clone(),
            stop_marker_path: stop_marker_path.clone(),
            settings_path: settings_path.clone(),
            staged_sysprompt_path: None,
            armed: true,
        };

        if req.disable_all_tools {
            write_mode_state(&mode_state_path, PtyHookMode::DenyAll, &[])?;
        }
        let pre_tool_use_cmd = Some(if req.disable_all_tools {
            ensure_pty_script_cmd(
                &hooks_dir,
                "claude-pty-deny-all-guard",
                PTY_DENY_ALL_GUARD_JS,
                PTY_DENY_ALL_GUARD_PY,
                PTY_DENY_ALL_GUARD_PS1,
                &mode_state_path,
            )?
        } else {
            ensure_pty_script_cmd(
                &hooks_dir,
                "claude-pty-mode-guard",
                &pty_mode_guard_js(),
                &pty_mode_guard_py(),
                &pty_mode_guard_ps1(),
                &mode_state_path,
            )?
        });
        let pre_tool_use_matcher = if req.disable_all_tools {
            PTY_DENY_ALL_GUARD_MATCHER
        } else {
            PTY_GUARD_MATCHER
        };
        let stop_hook_cmd = ensure_pty_script_cmd(
            &hooks_dir,
            "claude-pty-stop-hook",
            PTY_STOP_HOOK_JS,
            PTY_STOP_HOOK_PY,
            PTY_STOP_HOOK_PS1,
            &stop_marker_path,
        )?;
        // Zero-tool sessions deny every call, so they never get a prompt to answer.
        let permission_hook_cmd = if req.disable_all_tools {
            None
        } else {
            Some(ensure_pty_script_cmd(
                &hooks_dir,
                "claude-pty-permission-hook",
                PTY_PERMISSION_HOOK_JS,
                PTY_PERMISSION_HOOK_PY,
                PTY_PERMISSION_HOOK_PS1,
                &pty_permission_log_path(&cfg.parley_home, session_id),
            )?)
        };
        let statusline_cmd = ensure_claude_statusline_script(&cfg.parley_home).ok();

        let isolated_src = cfg.claude_home().join("settings.json");
        let user_settings_override = if cfg.isolate_claude_home {
            Some(isolated_src.as_path())
        } else {
            None
        };
        let inherit_native_mcp_skills = cfg.claude_inherit_user_mcp_and_skills
            && !req.disable_all_tools
            && !cfg.isolate_claude_home;
        let use_user_setting_source = launch_cfg.use_user_setting_source;

        write_claude_runtime_settings_full(
            &settings_path,
            &cfg.claude_home(),
            user_settings_override,
            pre_tool_use_cmd
                .as_deref()
                .map(|cmd| (pre_tool_use_matcher, cmd)),
            inherit_native_mcp_skills,
            ClaudeManagedSettingsExtras {
                status_line_command: statusline_cmd.as_deref(),
                stop_hook_command: Some(&stop_hook_cmd),
                permission_request_hook_command: permission_hook_cmd.as_deref(),
                skip_dangerous_mode_permission_prompt: true,
            },
        )?;

        // Build interactive CLI arguments (NEVER `-p`, NEVER `--disable-slash-commands`).
        let mut args: Vec<String> = leading_args;
        if launch_as_resume {
            args.push("--resume".to_string());
            args.push(session_id.to_string());
        } else {
            args.push("--session-id".to_string());
            args.push(session_id.to_string());
        }

        args.push("--dangerously-skip-permissions".to_string());

        if req.disable_all_tools {
            args.push("--tools".to_string());
            args.push(String::new());
        }

        if !inherit_native_mcp_skills {
            let empty_mcp = cfg.schemas_dir().join("empty_mcp.json");
            write_if_changed(&empty_mcp, "{\"mcpServers\":{}}\n")?;
            args.push("--mcp-config".to_string());
            args.push(empty_mcp.to_string_lossy().to_string());
            if should_use_strict_mcp_config(Path::new(DEFAULT_MANAGED_MCP_CONFIG)) {
                args.push("--strict-mcp-config".to_string());
            }
        }

        // Intentionally omit `--add-dir` on interactive ConPTY launches: Claude Code 2.1.348+
        // shows a blocking `"Adding a new directory"` trust modal for any untrusted `--add-dir`
        // (such as per-room `data/rooms/<rid>/attachments/`), whereas interactive ConPTY already
        // runs with `--dangerously-skip-permissions` + Parley's `PreToolUse` hook (which never
        // blocks `Read`), so Claude can inspect room attachment images directly without `--add-dir`.

        args.push("--setting-sources".to_string());
        args.push(if use_user_setting_source {
            "user".to_string()
        } else {
            String::new()
        });

        args.push("--settings".to_string());
        args.push(settings_path.to_string_lossy().to_string());

        if cfg.claude_autocompact_tokens >= 100_000 {
            args.push("--autocompact".to_string());
            args.push(
                cfg.claude_autocompact_tokens
                    .clamp(100_000, 1_000_000)
                    .to_string(),
            );
        }

        if !launch_cfg.model.is_empty() {
            args.push("--model".to_string());
            args.push(launch_cfg.model.clone());
        }
        if !launch_cfg.effort.is_empty() {
            args.push("--effort".to_string());
            args.push(launch_cfg.effort.clone());
        }

        let mut staged_sysprompt_path: Option<PathBuf> = None;
        if let Some(sp) = launch_cfg.system_prompt.as_deref() {
            // Verified empirically against live interactive `claude.exe` 2.1.347 (Windows ConPTY):
            // `--append-system-prompt-file <path>` works natively in interactive mode (even though
            // omitted from top-level `--help`), loads the UTF-8 file verbatim into `prompt_snapshot`,
            // and eliminates Windows command-line length and `.cmd` newline limits.
            let needs_file = (is_cmd_shim(Path::new(&program)) && sp.contains(['\n', '\r']))
                || sp.len() > MAX_INLINE_SYSTEM_PROMPT_BYTES;
            if needs_file {
                let spills_dir = cfg.spills_dir();
                std::fs::create_dir_all(&spills_dir)?;
                let sp_file = spills_dir.join(format!(
                    "claude_pty_sysprompt_{}_{}.txt",
                    session_id,
                    Uuid::new_v4().simple()
                ));
                atomic_write_file(&sp_file, sp.as_bytes())?;
                staged_sysprompt_path = Some(sp_file.clone());
                spawn_cleanup.staged_sysprompt_path = Some(sp_file.clone());
                args.push("--append-system-prompt-file".to_string());
                args.push(sp_file.to_string_lossy().to_string());
            } else {
                args.push("--append-system-prompt".to_string());
                args.push(sp.to_string());
            }
        }

        // Build sanitized environment (strictly NO terminal brand spoofing, strip all 14
        // CLAUDE_HOST_ENV_VARS including CLAUDE_CODE_ENTRYPOINT).
        let mut env = build_seat_env(&hooks_dir, Vendor::Claude.as_str(), req.port, None)?;
        sanitize_claude_env(&mut env);
        // Never spoof terminal brand identity headers/vars even if inherited from a host shell.
        env.retain(|k, _| {
            !k.eq_ignore_ascii_case("WT_SESSION") && !k.eq_ignore_ascii_case("TERM_PROGRAM")
        });
        let instance_id = Uuid::new_v4().to_string();
        env.insert(
            "PARLEY_CLAUDE_PTY_INSTANCE_ID".to_string(),
            instance_id.clone(),
        );
        env.insert(
            "PARLEY_CLAUDE_QUOTA_CACHE".to_string(),
            claude_quota_cache_path_for_mode(&cfg.parley_home, cfg.isolate_claude_home)
                .to_string_lossy()
                .to_string(),
        );
        if cfg.isolate_claude_home {
            env.retain(|k, _| !k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
            env.insert(
                "CLAUDE_CONFIG_DIR".to_string(),
                cfg.claude_home().to_string_lossy().to_string(),
            );
        }

        let cols = self.inner.options.cols.max(40);
        let rows = self.inner.options.rows.max(10);
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| ParleyError::Terminal(format!("openpty failed: {e}")))?;

        let mut cmd = CommandBuilder::new(&program);
        for arg in &args {
            cmd.arg(arg);
        }
        cmd.cwd(&req.cwd);
        // Clear portable-pty's registry-derived base env and install only our sanitized env.
        cmd.env_clear();
        for (k, v) in &env {
            cmd.env(k, v);
        }

        // Create Win32 Job Object BEFORE spawning so assignment happens immediately after creation.
        let mut job = PtyJobObject::new();
        let mut child = pair.slave.spawn_command(cmd).map_err(|e| {
            ParleyError::Terminal(format!("Failed to spawn Claude PTY `{program}`: {e}"))
        })?;
        drop(pair.slave);
        let _ = job.assign_child(&*child);

        let reader = match pair.master.try_clone_reader() {
            Ok(r) => r,
            Err(e) => {
                let _ = job.terminate(1);
                let _ = child.kill();
                return Err(ParleyError::Terminal(format!(
                    "Failed to clone PTY reader: {e}"
                )));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(w) => w,
            Err(e) => {
                let _ = job.terminate(1);
                let _ = child.kill();
                return Err(ParleyError::Terminal(format!(
                    "Failed to take PTY writer: {e}"
                )));
            }
        };

        let now = Instant::now();
        let screen = Arc::new(Mutex::new(PtyScreenState {
            parser: vt100::Parser::new(rows, cols, PTY_SCROLLBACK_LINES),
            raw_tail: VecDeque::with_capacity(4096),
            alive: true,
            exit_code: None,
            updated_at: utc_now_iso(),
        }));

        let initial_stop = read_stop_marker_with_retry(&stop_marker_path);
        let session = Arc::new(LivePtySession {
            session_id: session_id.to_string(),
            instance_id,
            generation,
            launch_cfg,
            pool: Arc::downgrade(&self.inner),
            parley_home: cfg.parley_home.clone(),
            active_claude_dir,
            mode_state_path,
            stop_marker_path,
            settings_path,
            staged_sysprompt_path: Mutex::new(staged_sysprompt_path),
            prompt_files: Mutex::new(Vec::new()),
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            child: Mutex::new(child),
            job: Mutex::new(job),
            screen: screen.clone(),
            last_used_at: Mutex::new(now),
            last_stop: Mutex::new(initial_stop),
            last_process_cost_usd: Mutex::new(0.0),
            active_users: AtomicUsize::new(1),
            retire_after_turn: AtomicBool::new(false),
            shared_slot_released: AtomicBool::new(false),
            closed_state: (Mutex::new(false), Condvar::new()),
            turn_mutex: Mutex::new(()),
        });
        spawn_cleanup.armed = false;

        let short_sid: String = session_id.chars().take(8).collect();

        // Reader thread: feeds bytes into vt100 and answers basic VT status/cursor queries.
        let reader_weak = Arc::downgrade(&session);
        let reader_screen = screen.clone();
        let _ = thread::Builder::new()
            .name(format!("parley-claude-pty-rx-{short_sid}"))
            .spawn(move || {
                let mut r = reader;
                let mut buf = [0u8; 4096];
                let mut query_tail: Vec<u8> = Vec::with_capacity(16);
                loop {
                    match r.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = &buf[..n];
                            let (cursor_row, cursor_col) = {
                                let mut st = reader_screen.lock().expect("pty screen lock");
                                st.parser.process(chunk);
                                for &b in chunk {
                                    if st.raw_tail.len() >= PTY_RAW_TAIL_MAX_BYTES {
                                        st.raw_tail.pop_front();
                                    }
                                    st.raw_tail.push_back(b);
                                }
                                st.updated_at = utc_now_iso();
                                st.parser.screen().cursor_position()
                            };

                            let reply =
                                answer_vt_queries(&mut query_tail, chunk, cursor_row, cursor_col);
                            if !reply.is_empty() {
                                if let Some(sess) = reader_weak.upgrade() {
                                    let _ = sess.write_bytes(&reply);
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            });

        // Exit-waiter thread: closes ConPTY master after child exit so reader sees EOF cleanly.
        let waiter_weak = Arc::downgrade(&session);
        let _ = thread::Builder::new()
            .name(format!("parley-claude-pty-wait-{short_sid}"))
            .spawn(move || loop {
                thread::sleep(Duration::from_millis(100));
                let Some(sess) = waiter_weak.upgrade() else {
                    break;
                };
                let status = match sess.child.lock() {
                    Ok(mut child) => child.try_wait(),
                    Err(_) => break,
                };
                match status {
                    Ok(Some(st)) => {
                        let code = st.exit_code() as i32;
                        {
                            let mut screen = sess.screen.lock().expect("pty screen lock");
                            screen.alive = false;
                            screen.exit_code = Some(code);
                            screen.updated_at = utc_now_iso();
                        }
                        if let Ok(mut m) = sess.master.lock() {
                            m.take();
                        }
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            });

        Ok(session)
    }

    fn wait_for_startup_ready(
        &self,
        session: &LivePtySession,
        req: &TurnRequest,
        launch_as_resume: bool,
        turn_started: Instant,
    ) -> Option<TurnResult> {
        let mut deadline = Instant::now() + self.inner.options.startup_timeout;
        if req.ephemeral_session && req.timeout_sec.is_finite() && req.timeout_sec > 0.0 {
            let turn_deadline = turn_started + Duration::from_secs_f64(req.timeout_sec);
            if turn_deadline < deadline {
                deadline = turn_deadline;
            }
        }
        let extra_marker = self.inner.options.extra_ready_marker.as_deref();
        let mut ready_seen_at: Option<Instant> = None;
        let mut resume_confirm_attempts: u32 = 0;
        let mut last_resume_confirm_at: Option<Instant> = None;

        while Instant::now() < deadline {
            if req
                .cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::SeqCst))
            {
                return Some(TurnResult {
                    ok: false,
                    exit_code: -1,
                    session_id: req.session_id.clone(),
                    error: "Cancelled".to_string(),
                    session_error_kind: Some(SessionErrorKind::Other),
                    duration_sec: rounded_duration(turn_started),
                    ..Default::default()
                });
            }

            let lines = session.screen_lines();

            // On `--resume`, Claude Code 2.1.348+ may show a stale/large-session confirmation
            // picker (`> 1. Resume` / `2. Start a new conversation` / `esc to resume`).
            // Automatically choose Resume up to 3 times before falling through to blocking-dialog
            // failure so the room preserves session continuity cleanly.
            if launch_as_resume {
                if let Some(confirm_bytes) = detect_auto_resume_confirmation_dialog(&lines) {
                    if resume_confirm_attempts < 3 {
                        let ready_to_send = last_resume_confirm_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(600));
                        if ready_to_send {
                            let _ = session.write_atomic(confirm_bytes);
                            resume_confirm_attempts += 1;
                            last_resume_confirm_at = Some(Instant::now());
                            ready_seen_at = None;
                            if !req.ephemeral_session {
                                let min_deadline = Instant::now() + Duration::from_secs(10);
                                if min_deadline > deadline {
                                    deadline = min_deadline;
                                }
                            }
                        }
                        thread::sleep(Duration::from_millis(60));
                        continue;
                    }
                }
            }

            // Always check blocking confirmation dialogs BEFORE ready markers (dialogs also draw `❯`).
            if let Some((dialog_err, kind)) = detect_blocking_pty_dialog(&lines) {
                return Some(TurnResult {
                    ok: false,
                    exit_code: 1,
                    session_id: if matches!(kind, SessionErrorKind::AuthRequired) {
                        String::new()
                    } else {
                        req.session_id.clone()
                    },
                    error: dialog_err,
                    session_error_kind: Some(kind),
                    duration_sec: rounded_duration(turn_started),
                    ..Default::default()
                });
            }

            if !session.is_alive() {
                let code = session.exit_code().unwrap_or(-1);
                let screen_text = lines.join("\n");
                let raw_tail = session.raw_tail_text();
                let diag = if !screen_text.trim().is_empty() {
                    screen_text.trim().chars().take(500).collect::<String>()
                } else {
                    raw_tail.trim().chars().take(500).collect::<String>()
                };
                let kind = classify_claude_error(&diag, &raw_tail, None);
                let err_msg = if !diag.is_empty() {
                    format!("Claude Code exited during interactive startup (code {code}): {diag}")
                } else {
                    format!("Claude Code exited during interactive startup (code {code})")
                };
                let out_sid = if matches!(
                    kind,
                    SessionErrorKind::SessionMissing | SessionErrorKind::AuthRequired
                ) || req.session_id.trim().is_empty()
                {
                    String::new()
                } else {
                    req.session_id.clone()
                };
                return Some(TurnResult {
                    ok: false,
                    exit_code: code,
                    session_id: out_sid,
                    error: err_msg,
                    session_error_kind: Some(kind),
                    duration_sec: rounded_duration(turn_started),
                    ..Default::default()
                });
            }

            if is_pty_prompt_ready(&lines, extra_marker) {
                let seen = *ready_seen_at.get_or_insert_with(Instant::now);
                // Short 150ms stability check so a partially drawn confirmation dialog cannot
                // look like a bare prompt before its choice text lands.
                if seen.elapsed() >= Duration::from_millis(150) {
                    return None;
                }
            } else {
                ready_seen_at = None;
            }

            thread::sleep(Duration::from_millis(60));
        }

        let lines = session.screen_lines();
        if let Some((dialog_err, kind)) = detect_blocking_pty_dialog(&lines) {
            return Some(TurnResult {
                ok: false,
                exit_code: 1,
                session_id: if matches!(kind, SessionErrorKind::AuthRequired) {
                    String::new()
                } else {
                    req.session_id.clone()
                },
                error: dialog_err,
                session_error_kind: Some(kind),
                duration_sec: rounded_duration(turn_started),
                ..Default::default()
            });
        }
        let preview: String = lines.join(" | ").chars().take(300).collect();
        let err = if preview.trim().is_empty() {
            format!(
                "Claude Code interactive PTY did not reach prompt within {}s",
                self.inner.options.startup_timeout.as_secs()
            )
        } else {
            format!(
                "Claude Code interactive PTY did not reach prompt within {}s (screen: {})",
                self.inner.options.startup_timeout.as_secs(),
                preview
            )
        };
        Some(TurnResult {
            ok: false,
            exit_code: -1,
            timed_out: true,
            timed_out_idle: false,
            session_id: if req.session_id.trim().is_empty() {
                String::new()
            } else {
                req.session_id.clone()
            },
            error: err,
            session_error_kind: Some(SessionErrorKind::Other),
            duration_sec: rounded_duration(turn_started),
            ..Default::default()
        })
    }

    fn deliver_prompt(
        &self,
        session: &LivePtySession,
        cfg: &ParleyConfig,
        req: &TurnRequest,
        plan: &PtyPromptDeliveryPlan,
    ) -> Result<()> {
        match plan {
            PtyPromptDeliveryPlan::BracketedPasteSingleLine(payload) => {
                // Case A: single-line normal prompt (bypasses Ink `@` autocomplete popup cleanly
                // with zero `<pasted_content>` wrapper and zero extra `Read` API call).
                session.write_bracketed_paste(payload)?;
                thread::sleep(Duration::from_millis(
                    BRACKETED_PASTE_SINGLE_LINE_CR_DELAY_MS,
                ));
                session.write_atomic(b"\r")
            }
            PtyPromptDeliveryPlan::TypedPrefixWithBracketedPaste { prefix, payload } => {
                // Case B: multiline OR leading `/`/`!`/`#` prompt. Typing a short plain ASCII
                // directive OUTSIDE Bracketed Paste simultaneously prevents `/cmd` / `!shell`
                // TUI hijacking AND eliminates Claude 2.1.347's `<pasted_content>` refusal in
                // 1 single API call (`api_calls == 1`, zero `Read` tool calls).
                session.write_utf8_chunked(prefix)?;
                thread::sleep(Duration::from_millis(BRACKETED_PASTE_PREFIX_PAUSE_MS));
                session.write_bracketed_paste(payload)?;
                thread::sleep(Duration::from_millis(
                    BRACKETED_PASTE_MULTILINE_CR_DELAY_MS,
                ));
                session.write_atomic(b"\r")
            }
            PtyPromptDeliveryPlan::SpillFile => {
                if req.disable_all_tools {
                    // Pure-chat turns normally route to `HeadlessPrint` in `ClaudeRunner::run_turn`,
                    // which passes arbitrary text over stdin. Keep this defensive fallback safe
                    // when `Read` is unavailable: strip unsafe control chars (including ESC/NUL)
                    // and send with typed directive + Bracketed Paste.
                    let normalized = req.prompt.replace("\r\n", "\n").replace('\r', "\n");
                    let mut sanitized: String = normalized
                        .chars()
                        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                        .collect();
                    if sanitized.trim_end().ends_with('\\') {
                        sanitized.push(' ');
                    }
                    let needs_prefix = sanitized.contains('\n')
                        || sanitized.trim_start().starts_with(['/', '!', '#']);
                    if needs_prefix {
                        session.write_utf8_chunked(PTY_PASTE_DIRECTIVE_PREFIX)?;
                        thread::sleep(Duration::from_millis(BRACKETED_PASTE_PREFIX_PAUSE_MS));
                    }
                    session.write_bracketed_paste(&sanitized)?;
                    thread::sleep(Duration::from_millis(
                        BRACKETED_PASTE_MULTILINE_CR_DELAY_MS,
                    ));
                    return session.write_atomic(b"\r");
                }

                // Case C: oversized (> 16 KiB) or contains raw ESC/NUL/unsafe control chars —
                // fall back cleanly to Option A spill `.md` file + single-line `Read` instruction.
                let dir = pty_prompts_dir(&cfg.parley_home);
                std::fs::create_dir_all(&dir)?;
                let spill_file = dir.join(format!(
                    "{}_t{}_{}.md",
                    session.session_id,
                    req.turn_no.max(0),
                    Uuid::new_v4().simple()
                ));
                atomic_write_file(&spill_file, req.prompt.as_bytes())?;
                session.record_prompt_file(spill_file.clone());

                let posix_path = to_posix_string(&normalize_path(&spill_file));
                let instruction = format!(
                    "Read the full instructions and conversation context from \"{posix_path}\" with the Read tool and respond directly to the request inside it."
                );
                session.send_line_with_cr(&instruction)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_jsonl_after_signal<F>(
        &self,
        tailer: &mut IncrementalJsonlTailer,
        mut subagent_tracker: Option<&mut SubagentJsonlTracker>,
        session: &LivePtySession,
        acc: &mut JsonlTurnAccumulator,
        session_id: &str,
        emit: &mut F,
        drain_duration: Duration,
    ) where
        F: FnMut(&str, bool, bool),
    {
        let deadline = Instant::now() + drain_duration;
        loop {
            if !tailer.has_path() {
                if let Some(found) = find_session_jsonl_path(
                    &session.active_claude_dir,
                    &session.launch_cfg.cwd,
                    session_id,
                ) {
                    tailer.set_path_if_none(found);
                }
            }
            if let Some(tracker) = subagent_tracker.as_deref_mut() {
                tracker.set_session_jsonl_if_none(tailer.path());
                let _ = tracker.poll(acc, session_id, &mut *emit);
            }
            let (lines, _) = tailer.poll_lines();
            for line in lines {
                acc.process_line(&line, session_id, &mut *emit);
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(40));
        }
    }

    /// Attempt graceful cancellation: send `Esc` (`\x1b`) and wait up to 2s; if still running,
    /// send `Ctrl+C` (`\x03`) and wait up to 3s. Returns `true` if the interactive session
    /// returned cleanly to idle and can remain pooled, or `false` if it must be terminated/evicted.
    fn graceful_cancel_turn<F>(
        &self,
        session: &LivePtySession,
        tailer: &mut IncrementalJsonlTailer,
        acc: &mut JsonlTurnAccumulator,
        session_id: &str,
        pre_stop: StopMarkerState,
        emit: &mut F,
    ) -> bool
    where
        F: FnMut(&str, bool, bool),
    {
        let mut poll_cancel_ack = |wait_ms: u64| -> Option<bool> {
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            while Instant::now() < deadline {
                if !tailer.has_path() {
                    if let Some(found) = find_session_jsonl_path(
                        &session.active_claude_dir,
                        &session.launch_cfg.cwd,
                        session_id,
                    ) {
                        tailer.set_path_if_none(found);
                    }
                }
                let (lines, _) = tailer.poll_lines();
                for line in lines {
                    acc.process_line(&line, session_id, &mut *emit);
                }
                if !session.is_alive() {
                    return Some(false);
                }
                let stop = read_stop_marker_with_retry(&session.stop_marker_path);
                if stop.is_newer_than(pre_stop) || acc.saw_raw_turn_duration {
                    // Drain trailing `.jsonl` lines and absorb any trailing `Stop` / `turn_duration`
                    // so the cancelled turn cannot poison Turn N+1.
                    let drain_dur = self
                        .inner
                        .options
                        .stop_drain_duration
                        .max(Duration::from_millis(250));
                    self.drain_jsonl_after_signal(
                        tailer,
                        None,
                        session,
                        acc,
                        session_id,
                        emit,
                        drain_dur,
                    );
                    let final_stop = session.advance_last_stop(read_stop_marker_with_retry(
                        &session.stop_marker_path,
                    ));
                    if !session.is_alive() {
                        return Some(false);
                    }
                    let stop_advanced = final_stop.is_newer_than(pre_stop);
                    let prompt_ready = is_pty_prompt_ready(
                        &session.screen_lines(),
                        self.inner.options.extra_ready_marker.as_deref(),
                    );
                    // Evict session on ambiguous cancel (no Stop hook and prompt not visibly idle).
                    if !stop_advanced && !prompt_ready {
                        return Some(false);
                    }
                    // Evict & force-terminate if lingering child/grandchild processes (> 2: beyond
                    // conhost + claude) survived cancellation (e.g. Gradle/JVM/background Bash
                    // holding Windows file locks). Next turn seamlessly resumes via `--resume`.
                    if session.job_active_processes().is_some_and(|n| n > 2) {
                        return Some(false);
                    }
                    return Some(true);
                }
                thread::sleep(Duration::from_millis(50));
            }
            None
        };

        // Stage 1: Esc (`\x1b`), wait up to 2s.
        if session.write_bytes(b"\x1b").is_err() {
            return false;
        }
        if let Some(survived) = poll_cancel_ack(CANCEL_ESC_WAIT_MS) {
            return survived;
        }

        // Stage 2: Ctrl+C (`\x03`), wait up to 3s.
        if session.write_bytes(b"\x03").is_err() {
            return false;
        }
        if let Some(survived) = poll_cancel_ack(CANCEL_CTRL_C_WAIT_MS) {
            return survived;
        }

        // Still stuck: caller will terminate and evict from pool (preserving `.jsonl` on disk).
        false
    }
}

impl Drop for ClaudePtyPool {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.reaper_stop;
            let mut stopped = lock.lock().expect("pty reaper stop lock");
            *stopped = true;
            cv.notify_all();
        }
        if let Ok(mut handle) = self.reaper_thread.lock() {
            if let Some(h) = handle.take() {
                let _ = h.join();
            }
        }
        self.inner.shutdown_all();
    }
}

fn rounded_duration(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0
}

fn extract_synthetic_reset_fallback(text: &str) -> Option<String> {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"(?i)\bresets?\s+([^\r\n.;,}]+)").unwrap());
    re.captures(text)
        .and_then(|c| c.get(1))
        .map(|m| {
            let mut s = m.as_str().trim().trim_matches('"').trim_matches('\'');
            while s.ends_with(')') && s.matches(')').count() > s.matches('(').count() {
                s = s[..s.len() - 1].trim_end();
            }
            s
        })
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(80).collect())
}

fn same_claude_quota_window(a_reset: u64, b_reset: u64) -> bool {
    if a_reset == 0 || b_reset == 0 {
        a_reset == b_reset
    } else {
        a_reset.abs_diff(b_reset) <= CLAUDE_QUOTA_RESET_JITTER_SECS
    }
}

fn merge_turn_quota(
    pre_cache: Option<QuotaObservation>,
    inline_obs: Option<QuotaObservation>,
    post_cache: Option<QuotaObservation>,
) -> Option<QuotaObservation> {
    let mut best = match (inline_obs, post_cache) {
        (Some(inl), Some(post)) => {
            if post.resets_at > 0
                && inl.resets_at > 0
                && post.resets_at > inl.resets_at.saturating_add(CLAUDE_QUOTA_RESET_JITTER_SECS)
            {
                // Newer rolled-over quota window: NEVER mix `inl.five_hour_start` from the old window.
                Some(post)
            } else if post.resets_at > 0
                && inl.resets_at > 0
                && inl.resets_at > post.resets_at.saturating_add(CLAUDE_QUOTA_RESET_JITTER_SECS)
            {
                // Older stale window reading: keep the newer inline reading.
                Some(inl)
            } else {
                // Same window (within ±120s jitter) or one side lacks resets_at: merge monotonically.
                let merged_reset = inl.resets_at.max(post.resets_at);
                let merged_end = if post.five_hour_end >= inl.five_hour_end {
                    post.five_hour_end
                } else {
                    inl.five_hour_end
                };
                Some(QuotaObservation {
                    five_hour_start: inl.five_hour_start.min(post.five_hour_start),
                    five_hour_end: merged_end,
                    resets_at: merged_reset,
                    observed_at: post.observed_at.max(inl.observed_at),
                })
            }
        }
        (Some(inl), None) => Some(inl),
        (None, Some(post)) => Some(post),
        (None, None) => None,
    };

    if let (Some(pre), Some(ref mut cur)) = (pre_cache, best.as_mut()) {
        if same_claude_quota_window(pre.resets_at, cur.resets_at)
            && pre.five_hour_end <= cur.five_hour_end
        {
            cur.five_hour_start = cur.five_hour_start.min(pre.five_hour_end);
        }
    }
    best
}

// ---------------------------------------------------------------------------
// Dedicated Zero-Tool Interactive ConPTY Claude Arbiter Transport
// ---------------------------------------------------------------------------

/// Sanitize and cap an arbiter prompt so [`plan_pty_prompt_delivery`] ALWAYS uses direct
/// Bracketed Paste and never falls back to a spill-file `Read` (since all tools are denied).
fn sanitize_arbiter_prompt_for_pty(prompt: &str) -> String {
    let mut cleaned = String::with_capacity(prompt.len().min(MAX_PTY_BRACKETED_PASTE_BYTES));
    let max_bytes = MAX_PTY_BRACKETED_PASTE_BYTES.saturating_sub(128);
    for ch in prompt.chars() {
        let mapped = if ch == '\r' {
            continue;
        } else if ch.is_control() && !matches!(ch, '\n' | '\t') {
            ' '
        } else {
            ch
        };
        if cleaned.len() + mapped.len_utf8() > max_bytes {
            break;
        }
        cleaned.push(mapped);
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "ping".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Interactive ConPTY transport implementing [`crate::arbiter::ClaudeArbiterTransport`].
///
/// Safety & concurrency guarantees:
/// - Launches unmodified interactive `claude.exe` inside Windows ConPTY (NEVER `claude -p`).
/// - Strictly zero-tool via `disable_all_tools = true`: `--tools ""`, `--setting-sources ""`,
///   strict empty `--mcp-config`, AND fail-closed `PreToolUse` matcher `".*"` (`deny_all` mode).
/// - Uses its own dedicated 1-session [`ClaudePtyPool`] (`max_live_sessions = 1`), completely
///   isolated from the engine's 3-slot worker [`ClaudePtyPool`] so total pooled Claude sessions
///   stay strictly `<= 4` (`3 workers + 1 arbiter`) and worker LRU eviction can NEVER evict an
///   in-use arbiter session.
/// - Closes the ephemeral arbiter ConPTY session and removes its `.jsonl` transcript before
///   returning so `req.scratch_dir` has zero open directory handles on Windows.
pub struct ClaudePtyArbiterTransport {
    config: Arc<std::sync::RwLock<ParleyConfig>>,
    pool: Arc<ClaudePtyPool>,
}

impl ClaudePtyArbiterTransport {
    pub fn new(config: Arc<std::sync::RwLock<ParleyConfig>>) -> Self {
        Self::with_pool_options(
            config,
            ClaudePtyPoolOptions {
                max_live_sessions: 1,
                idle_evict_after: Duration::from_secs(15 * 60),
                ..Default::default()
            },
        )
    }

    pub fn with_pool_options(
        config: Arc<std::sync::RwLock<ParleyConfig>>,
        mut options: ClaudePtyPoolOptions,
    ) -> Self {
        options.max_live_sessions = 1;
        Self {
            config,
            pool: Arc::new(ClaudePtyPool::with_options(options)),
        }
    }

    pub fn shutdown(&self) {
        self.pool.shutdown_all();
    }

    pub fn active_snapshots(&self) -> Vec<ClaudePtySnapshot> {
        self.pool.active_snapshots()
    }
}

impl crate::arbiter::ClaudeArbiterTransport for ClaudePtyArbiterTransport {
    fn run_arbiter_turn<'a>(
        &'a self,
        req: crate::arbiter::ClaudeArbiterRequest,
    ) -> crate::arbiter::ArbiterFuture<'a, Result<String>> {
        let cfg_lock = self.config.clone();
        let pool = self.pool.clone();
        Box::pin(async move {
            let cfg = cfg_lock
                .read()
                .expect("arbiter claude config read lock")
                .clone();
            let cancel = req
                .cancel
                .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
            struct CancelOnDrop(Arc<AtomicBool>);
            impl Drop for CancelOnDrop {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            let _cancel_guard = CancelOnDrop(cancel.clone());

            let timeout_sec = req.timeout.as_secs_f64().clamp(1.0, 60.0);
            let sanitized_prompt = sanitize_arbiter_prompt_for_pty(&req.user_prompt);
            let scratch_dir = req.scratch_dir.clone();
            let turn_req = TurnRequest {
                job_id: format!("arbiter_{}", &Uuid::new_v4().simple().to_string()[..8]),
                turn_no: 1,
                kind: crate::models::JobKind::Consult,
                vendor: Vendor::Claude,
                cwd: scratch_dir.clone(),
                prompt: sanitized_prompt,
                log_path: PathBuf::new(),
                port: cfg.port_for_vendor(Vendor::Claude.as_str()),
                timeout_sec,
                session_id: String::new(),
                ephemeral: true,
                readonly: true,
                schema: None,
                model: req.model,
                effort: req.effort,
                extra_allowed_cmds: Vec::new(),
                skip_git_repo_check: true,
                stream_partial_text: false,
                disable_all_tools: true,
                system_prompt: Some(req.system_prompt),
                ephemeral_session: true,
                image_paths: Vec::new(),
                add_dirs: Vec::new(),
                extra_headless_read_dirs: Vec::new(),
                activity: Default::default(),
                cancel: Some(cancel),
                on_stdout_line: None,
            };

            let res = tokio::task::spawn_blocking(move || {
                let outcome = pool.run_turn(&cfg, &turn_req);
                // Force-terminate this dedicated 1-slot ephemeral arbiter pool immediately
                // (skipping 3s `/exit` wait) so completed replies are never discarded during
                // teardown and zero Windows ConPTY CWD handles linger on `scratch_dir`.
                pool.force_shutdown_all();
                if let Ok(ref turn) = outcome {
                    if !turn.session_id.is_empty() {
                        let claude_home = cfg.claude_home();
                        let active_dir =
                            resolve_active_claude_dir(&claude_home, cfg.isolate_claude_home)
                                .unwrap_or(claude_home);
                        if let Some(jsonl) =
                            find_session_jsonl_path(&active_dir, &scratch_dir, &turn.session_id)
                        {
                            let parent_dir = jsonl.parent().map(Path::to_path_buf);
                            let _ = std::fs::remove_file(&jsonl);
                            // Remove empty ephemeral project slug dir if we removed its only file.
                            if let Some(dir) = parent_dir {
                                let _ = std::fs::remove_dir(dir);
                            }
                        }
                    }
                }
                outcome
            })
            .await
            .map_err(|e| ParleyError::Runner(format!("Claude arbiter PTY join error: {e}")))??;

            if !res.ok {
                let err = if res.error.trim().is_empty() {
                    format!("Claude interactive arbiter failed (exit {})", res.exit_code)
                } else {
                    res.error
                };
                return Err(ParleyError::Runner(err));
            }
            if res.raw_text.trim().is_empty() {
                return Err(ParleyError::Runner(
                    "Claude interactive arbiter returned empty response".to_string(),
                ));
            }
            Ok(res.raw_text)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{parse_room_stream_line, RoomStreamChunk};

    #[test]
    fn jsonl_accumulator_logs_tool_use_once_and_buffers_null_stop_reason_narration() {
        let mut acc = JsonlTurnAccumulator::default();
        let mut logged: Vec<String> = Vec::new();
        let mut forwarded: Vec<String> = Vec::new();

        // 1. Split-line `stop_reason: null` text row followed by same-`msg_id` `tool_use` row:
        //    Line 1 must be buffered, then retroactively flushed as `ThinkingDelta` (NEVER
        //    forwarded as `AssistantBlockText`), and both lines must log ONCE each.
        let line1 = json!({
            "type": "assistant",
            "sessionId": "sid-split",
            "message": {
                "id": "msg_split_1",
                "model": "claude-opus-4-6",
                "stop_reason": null,
                "content": [{ "type": "text", "text": "Inspecting module before editing." }]
            }
        })
        .to_string();
        acc.process_line(&line1, "sid-split", |line, w, f| {
            if w {
                logged.push(line.to_string());
            }
            if f {
                forwarded.push(line.to_string());
            }
        });
        assert!(
            logged.is_empty() && forwarded.is_empty(),
            "stop_reason: null text-only row must be buffered until resolved"
        );

        let line2 = json!({
            "type": "assistant",
            "sessionId": "sid-split",
            "message": {
                "id": "msg_split_1",
                "model": "claude-opus-4-6",
                "stop_reason": "tool_use",
                "content": [{ "type": "tool_use", "id": "toolu_only_1", "name": "Edit", "input": { "file_path": "lib.rs" } }]
            }
        })
        .to_string();
        acc.process_line(&line2, "sid-split", |line, w, f| {
            if w {
                logged.push(line.to_string());
            }
            if f {
                forwarded.push(line.to_string());
            }
        });

        // 2. Mixed `text + tool_use` on one line: raw line logs ONCE, filtered forwards ONCE.
        let line3 = json!({
            "type": "assistant",
            "sessionId": "sid-split",
            "message": {
                "id": "msg_mixed_2",
                "model": "claude-opus-4-6",
                "stop_reason": "tool_use",
                "content": [
                    { "type": "text", "text": "Running cargo test:" },
                    { "type": "tool_use", "id": "toolu_mixed_2", "name": "Bash", "input": { "command": "cargo test" } }
                ]
            }
        })
        .to_string();
        acc.process_line(&line3, "sid-split", |line, w, f| {
            if w {
                logged.push(line.to_string());
            }
            if f {
                forwarded.push(line.to_string());
            }
        });

        // 3. Final `stop_reason: null` text-only message that ends cleanly on `flush_pending`:
        let line4 = json!({
            "type": "assistant",
            "sessionId": "sid-split",
            "message": {
                "id": "msg_final_3",
                "model": "claude-opus-4-6",
                "stop_reason": null,
                "content": [{ "type": "text", "text": "最终完成。" }]
            }
        })
        .to_string();
        acc.process_line(&line4, "sid-split", |line, w, f| {
            if w {
                logged.push(line.to_string());
            }
            if f {
                forwarded.push(line.to_string());
            }
        });
        acc.flush_pending(&mut |line: &str, w: bool, f: bool| {
            if w {
                logged.push(line.to_string());
            }
            if f {
                forwarded.push(line.to_string());
            }
        });

        assert_eq!(acc.final_response_text(), "最终完成。");

        // `tool_use`-only line and mixed line must each appear EXACTLY ONCE in per-turn log.
        assert_eq!(
            logged.iter().filter(|l| l.contains("toolu_only_1")).count(),
            1,
            "tool_use-only JSONL line must be logged once, not twice: {logged:?}"
        );
        assert_eq!(
            logged.iter().filter(|l| l.contains("toolu_mixed_2")).count(),
            1,
            "mixed text+tool_use JSONL line must be logged once, not twice: {logged:?}"
        );
        assert_eq!(
            logged.iter().filter(|l| l.contains("Inspecting module before editing.")).count(),
            1, // 1 raw assistant line (parley_narration forwards to UI without duplicating the log)
            "buffered narration logs raw line once: {logged:?}"
        );

        let chunks: Vec<RoomStreamChunk> = forwarded
            .iter()
            .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
            .collect();
        assert!(
            chunks.iter().any(|c| matches!(c, RoomStreamChunk::Narration(t) if t.contains("Inspecting module before editing."))),
            "null stop_reason narration before tool_use must flush as Narration: {chunks:?}"
        );
        assert!(
            chunks.iter().any(|c| matches!(c, RoomStreamChunk::Narration(t) if t.contains("Running cargo test:"))),
            "mixed text+tool_use narration must flush as Narration: {chunks:?}"
        );
        assert!(
            !chunks.iter().any(|c| matches!(c, RoomStreamChunk::ThinkingDelta(t) if t.contains("Inspecting module before editing.") || t.contains("Running cargo test:"))),
            "mid-turn assistant text must not be mislabeled as ThinkingDelta: {chunks:?}"
        );
        assert!(
            !chunks.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("Inspecting module before editing.") || t.contains("Running cargo test:"))),
            "mid-turn narration must NEVER leak into live AssistantBlockText: {chunks:?}"
        );
        assert!(
            chunks.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t == "最终完成。")),
            "trailing null stop_reason final reply must flush as AssistantBlockText: {chunks:?}"
        );

        // 4. Verify `stop_reason: null` text row flushes as AssistantBlockText when `end_turn` or
        //    next `msg_id` arrives!
        let mut acc2 = JsonlTurnAccumulator::default();
        let mut fwd2: Vec<String> = Vec::new();
        let a1 = json!({
            "type": "assistant",
            "sessionId": "sid-2",
            "message": { "id": "m1", "stop_reason": null, "content": [{ "type": "text", "text": "Part A" }] }
        })
        .to_string();
        let a2 = json!({
            "type": "assistant",
            "sessionId": "sid-2",
            "message": { "id": "m1", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "Part B" }] }
        })
        .to_string();
        acc2.process_line(&a1, "sid-2", |line, _w, f| {
            if f {
                fwd2.push(line.to_string());
            }
        });
        assert!(fwd2.is_empty());
        acc2.process_line(&a2, "sid-2", |line, _w, f| {
            if f {
                fwd2.push(line.to_string());
            }
        });
        let c2: Vec<RoomStreamChunk> = fwd2
            .iter()
            .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
            .collect();
        assert!(c2.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t == "Part A")));
        assert!(c2.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t == "Part B")));
    }

    #[test]
    fn resolve_monotonic_session_cost_and_pricing_edge_cases() {
        // Pricing: Opus 4 (20250514) = $15/$75; Opus 4.5 = $5/$25; Claude 3 Haiku = $0.25/$1.25.
        let opus4 = estimate_claude_tokens_cost_usd("claude-opus-4-20250514", 1_000_000, 0, 0, 0, 1_000_000).unwrap();
        assert!((opus4 - 90.0).abs() < 1e-6, "opus-4-20250514 must be $15+$75=$90, got {opus4}");
        let opus4_bare = estimate_claude_tokens_cost_usd("claude-opus-4", 1_000_000, 0, 0, 0, 1_000_000).unwrap();
        assert!((opus4_bare - 90.0).abs() < 1e-6, "claude-opus-4 must be $90, got {opus4_bare}");
        let opus45 = estimate_claude_tokens_cost_usd("claude-opus-4-5-20251101", 1_000_000, 0, 0, 0, 1_000_000).unwrap();
        assert!((opus45 - 30.0).abs() < 1e-6, "opus-4-5 must be $5+$25=$30, got {opus45}");
        let haiku3 = estimate_claude_tokens_cost_usd("claude-3-haiku-20240307", 1_000_000, 0, 0, 0, 1_000_000).unwrap();
        assert!((haiku3 - 1.50).abs() < 1e-6, "claude-3-haiku must be $0.25+$1.25=$1.50, got {haiku3}");
        let haiku35 = estimate_claude_tokens_cost_usd("claude-3-5-haiku-20241022", 1_000_000, 0, 0, 0, 1_000_000).unwrap();
        assert!((haiku35 - 4.80).abs() < 1e-6, "claude-3-5-haiku must be $0.80+$4=$4.80, got {haiku35}");
        let haiku45 = estimate_claude_tokens_cost_usd("claude-haiku-4-5-20251001", 1_000_000, 0, 0, 0, 1_000_000).unwrap();
        assert!((haiku45 - 6.00).abs() < 1e-6, "claude-haiku-4-5 must be $1+$5=$6, got {haiku45}");

        // Monotonic cumulative cost resolution:
        // 1. Stale statusLine (`post == pre == 30.77`) on non-zero-token turn -> `30.77 + 1.70 = 32.47` (not $0 delta, not $1.70!).
        assert_eq!(
            resolve_monotonic_session_cost_usd(Some(30.77), Some(30.77), None, Some(30.77), Some(1.70), true),
            Some(32.47)
        );
        // 2. Absent statusLine after prior $30.77 -> `30.77 + 1.70 = 32.47` (never drops to $1.70).
        assert_eq!(
            resolve_monotonic_session_cost_usd(Some(30.77), None, None, None, Some(1.70), true),
            Some(32.47)
        );
        // 3. Fresh statusLine (`post > pre`) wins over estimate, floored at prior.
        assert_eq!(
            resolve_monotonic_session_cost_usd(Some(30.77), Some(30.77), None, Some(33.10), Some(1.70), true),
            Some(33.10)
        );
        // 4. Fresh `cost-state` wins over statusLine and estimate, floored at prior.
        assert_eq!(
            resolve_monotonic_session_cost_usd(Some(30.77), Some(30.77), Some(34.25), Some(33.10), Some(1.70), true),
            Some(34.25)
        );
        // 5. Zero-token turn keeps baseline unchanged without inventing cost.
        assert_eq!(
            resolve_monotonic_session_cost_usd(Some(30.77), Some(30.77), None, Some(30.77), None, false),
            Some(30.77)
        );
    }

    #[test]
    fn detect_blocking_pty_dialog_recognizes_add_dir_modal_and_attaches_snippet() {
        let add_dir_screen = vec![
            "Adding a new directory: D:\\agent\\Parley\\data\\rooms\\rm_1\\attachments".to_string(),
            "This session hasn't worked here before. Is this a directory you created or one you trust?".to_string(),
            "❯ No, start without it".to_string(),
            "  Yes, add it".to_string(),
            "enter to confirm · esc to exit".to_string(),
        ];
        let (msg, kind) = detect_blocking_pty_dialog(&add_dir_screen).expect("should detect add-dir modal");
        assert!(matches!(kind, SessionErrorKind::Other));
        assert!(msg.contains("Adding a new directory"), "got: {msg}");

        let generic_screen = vec![
            "Some future Claude Code popup".to_string(),
            "❯ 1. Continue anyway".to_string(),
            "  2. Cancel".to_string(),
            "enter to confirm · esc to cancel".to_string(),
        ];
        let (gmsg, _) = detect_blocking_pty_dialog(&generic_screen).expect("should detect generic modal");
        assert!(gmsg.contains("unexpected modal/menu dialog"), "got: {gmsg}");
        assert!(gmsg.contains("Continue anyway"), "should include snippet for diagnostics: {gmsg}");
    }

    fn screen(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|r| r.to_string()).collect()
    }

    #[test]
    fn tool_permission_prompts_are_recognized_and_nothing_else_is() {
        // Captured from claude.exe 2.1.357 in bypass mode (2026-12-22).
        let live = screen(&[
            "● PowerShell(Write-Output done-ask)",
            "  ⎿  Waiting…",
            "────────────────────────────────────────",
            " PowerShell command",
            " Print done-ask test string",
            "╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌",
            " Write-Output done-ask",
            "╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌",
            " Do you want to proceed?",
            " > 1. Yes",
            "   2. No",
            " ↑ 1 more line",
            " tab to amend · ctrl+x r to report unwanted prompt · esc to cancel",
        ]);
        let text = detect_tool_permission_prompt(&live).expect("live prompt");
        assert!(text.starts_with("PowerShell command\n"), "{text}");
        assert!(text.contains("Write-Output done-ask"), "{text}");
        assert!(!text.contains('╌') && !text.contains("Waiting"), "{text}");

        // Enter would not mean a plain Yes, or it is no tool prompt: never answered.
        let on_no = screen(&[
            " Do you want to proceed?",
            "   1. Yes",
            " ❯ 2. No",
            " tab to amend · esc to cancel",
        ]);
        let limit = screen(&[
            " You've hit your limit. What do you want to do?",
            " ❯ 1. Yes, switch to extra usage",
            "   2. Stop and wait for limit to reset",
            " enter to confirm · esc to cancel",
        ]);
        let trust = screen(&[
            " Do you want to trust this folder?",
            " ❯ 1. Yes, I trust this folder",
            "   2. No, exit",
            " enter to confirm · esc to cancel",
        ]);
        let quoted = screen(&[
            " Do you want to proceed?",
            " ❯ 1. Yes",
            "   2. No",
            " tab to amend · esc to cancel",
            "────────────────────────────────",
            " >",
            "────────────────────────────────",
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ]);
        for other in [on_no, limit, trust, quoted] {
            assert_eq!(detect_tool_permission_prompt(&other), None, "{other:?}");
        }
    }

    #[test]
    fn permission_records_read_as_tool_and_command() {
        let text = |v: Value| permission_record_text(&v.to_string());
        assert_eq!(
            text(json!({"tool_name": "PowerShell", "tool_input": {"command": "rd 旧目录", "description": "x"}})).as_deref(),
            Some("PowerShell: rd 旧目录")
        );
        assert_eq!(
            text(json!({"tool_name": "Write", "tool_input": {"file_path": "a.py", "content": "secret"}})).as_deref(),
            Some("Write: a.py")
        );
        assert_eq!(
            text(json!({"tool_name": "mcp__x__y", "tool_input": {"q": 1}})).as_deref(),
            Some("mcp__x__y: {\"q\":1}")
        );
        assert_eq!(text(json!({})), None);
        assert_eq!(permission_record_text("not json"), None);
    }

    #[test]
    fn detect_unsubmitted_pty_prompt_catches_stuck_paste_and_ignores_busy_or_placeholder() {
        // Exact live screenshot repro: warm PTY with pasted multiline block sitting unsubmitted at `>`.
        let stuck_paste = vec![
            "* Churned for 10m 49s · done 9:47 AM".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "> Follow the user's request and instructions in the conversation pasted below: [Pasted text #1 +25 lines]".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ];
        assert!(detect_unsubmitted_pty_prompt(&stuck_paste));

        // Single-line unsubmitted prompt right above the live idle status bar.
        let stuck_single = vec![
            "────────────────────────────────────────────────────────────────".to_string(),
            "❯ rebuild dist jar now".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ? for shortcuts".to_string(),
        ];
        assert!(detect_unsubmitted_pty_prompt(&stuck_single));

        // Idle placeholder must NOT trigger retry Enter.
        let idle_placeholder = vec![
            "────────────────────────────────────────────────────────────────".to_string(),
            "> Try \"create a util logging.py that…\"".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ];
        assert!(!detect_unsubmitted_pty_prompt(&idle_placeholder));

        // Actively running screen with `esc to interrupt` must NEVER trigger retry Enter.
        let busy_working = vec![
            "> Follow the user's request and instructions in the conversation pasted below: [Pasted text #1 +25 lines]".to_string(),
            "✳ Thinking… (esc to interrupt)".to_string(),
        ];
        assert!(!detect_unsubmitted_pty_prompt(&busy_working));

        // Plain history blockquote with no status bar and no Parley paste marker must NOT trigger.
        let history_quote = vec![
            "> Note: earlier markdown blockquote".to_string(),
            "Some prose".to_string(),
        ];
        assert!(!detect_unsubmitted_pty_prompt(&history_quote));

        // Echoed prompt ABOVE the top `────` separator (already submitted!) while input box is empty
        // MUST NOT trigger a false-positive retry/relaunch (prevents double-submit!).
        let echoed_above_box = vec![
            "> Follow the user's request and instructions in the conversation pasted below: [Pasted text #1 +25 lines]".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            ">".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ];
        assert!(
            !detect_unsubmitted_pty_prompt(&echoed_above_box),
            "echoed prompt above top separator must NOT trigger watchdog"
        );

        // Markdown blockquote directly above top `────` while input box shows placeholder -> false!
        let blockquote_above_box = vec![
            "> Note: this is a markdown blockquote in the assistant reply".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "> Try \"fix the build\"".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ? for shortcuts".to_string(),
        ];
        assert!(
            !detect_unsubmitted_pty_prompt(&blockquote_above_box),
            "markdown blockquote above top separator must NOT trigger watchdog"
        );

        // Case C spill directive (`Read the full instructions...`) sitting INSIDE the box -> true!
        let stuck_case_c = vec![
            "────────────────────────────────────────────────────────────────".to_string(),
            "> Read the full instructions and conversation context from \"C:/tmp/p.md\" with the Read tool and respond directly to the request inside it.".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ];
        assert!(detect_unsubmitted_pty_prompt(&stuck_case_c));

        // Unsubmitted `/compact` sitting INSIDE the box -> true!
        let stuck_compact = vec![
            "────────────────────────────────────────────────────────────────".to_string(),
            "❯ /compact".to_string(),
            "────────────────────────────────────────────────────────────────".to_string(),
            "  ? for shortcuts".to_string(),
        ];
        assert!(detect_unsubmitted_pty_prompt(&stuck_compact));
    }

    #[test]
    fn split_utf8_chunks_never_splits_multibyte_chinese_characters() {
        let zh = "你好世界测试中文字符分块边界验证".repeat(40); // 48 bytes * 40 = 1920 bytes
        let chunks = split_utf8_chunks(&zh, PTY_WRITE_CHUNK_BYTES);
        assert!(chunks.len() >= 4);
        for chunk in &chunks {
            assert!(chunk.len() <= PTY_WRITE_CHUNK_BYTES);
            assert!(std::str::from_utf8(chunk.as_bytes()).is_ok());
            // Every 3-byte Han char stays intact (512 / 3 == 170 chars == 510 bytes).
            assert_eq!(chunk.len() % 3, 0, "expected intact 3-byte UTF-8 chunks, got len {}", chunk.len());
        }
        assert_eq!(chunks.concat(), zh);

        // Edge case: exact 506-byte payload that previously put `\x1b` of `\x1b[201~` at byte 511
        // when concatenated into one buffer — split_utf8_chunks keeps payload intact and
        // `write_bracketed_paste` writes `\x1b[200~` and `\x1b[201~` as discrete atomic writes.
        let payload_506 = "a".repeat(506);
        assert_eq!(split_utf8_chunks(&payload_506, PTY_WRITE_CHUNK_BYTES), vec![payload_506.as_str()]);
    }

    #[test]
    fn saw_user_echo_ignores_tool_result_and_synthetic_interrupt_records() {
        let mut acc = JsonlTurnAccumulator::default();
        let mut noop = |_: &str, _: bool, _: bool| {};

        // 1. Late Turn-N tool_result must NOT arm `saw_user_echo`.
        let tool_res = json!({
            "type": "user",
            "sessionId": "sid-echo",
            "message": {
                "role": "user",
                "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }]
            }
        })
        .to_string();
        acc.process_line(&tool_res, "sid-echo", &mut noop);
        assert!(!acc.saw_user_echo, "tool_result must NOT set saw_user_echo");

        // 2. `[Request interrupted by user]` and `isMeta: true` must NOT arm `saw_user_echo`.
        let interrupted = json!({
            "type": "user",
            "sessionId": "sid-echo",
            "message": { "role": "user", "content": "[Request interrupted by user]" }
        })
        .to_string();
        acc.process_line(&interrupted, "sid-echo", &mut noop);
        assert!(!acc.saw_user_echo, "interrupted marker must NOT set saw_user_echo");

        let meta_user = json!({
            "type": "user",
            "isMeta": true,
            "sessionId": "sid-echo",
            "message": { "role": "user", "content": "meta system injection" }
        })
        .to_string();
        acc.process_line(&meta_user, "sid-echo", &mut noop);
        assert!(!acc.saw_user_echo, "isMeta user line must NOT set saw_user_echo");

        // 3. Real user prompt line sets `saw_user_echo = true` (and leaves `saw_turn_activity = false`).
        let real_user = json!({
            "type": "user",
            "sessionId": "sid-echo",
            "message": { "role": "user", "content": "Please inspect src/lib.rs" }
        })
        .to_string();
        acc.process_line(&real_user, "sid-echo", &mut noop);
        assert!(acc.saw_user_echo, "real user prompt must set saw_user_echo");
        assert!(!acc.saw_turn_activity, "user echo alone must never set saw_turn_activity");
    }

    #[test]
    fn subagent_jsonl_tracker_aggregates_offsets_dedups_skips_giant_blobs_and_preserves_parent_ctx() {
        let tmp = tempfile::TempDir::new().unwrap();
        let parent_jsonl = tmp.path().join("sid-sub.jsonl");
        std::fs::write(&parent_jsonl, "").unwrap();
        let subagents_dir = SubagentJsonlTracker::subagents_dir_for_jsonl(&parent_jsonl);
        std::fs::create_dir_all(&subagents_dir).unwrap();

        // Pre-existing subagent file from Turn 1 (must be snapshotted at EOF, never double-counted!).
        let prev_agent = subagents_dir.join("agent-prev1.jsonl");
        let prev_line = json!({
            "type": "assistant",
            "isSidechain": true,
            "message": {
                "id": "msg_old_1",
                "model": "claude-sonnet-4-5",
                "content": [{ "type": "text", "text": "prior turn subagent" }],
                "usage": {
                    "input_tokens": 5000,
                    "cache_creation_input_tokens": 2000,
                    "cache_read_input_tokens": 10000,
                    "output_tokens": 800
                }
            }
        })
        .to_string();
        std::fs::write(&prev_agent, format!("{prev_line}\n")).unwrap();

        // Snapshot pre-turn offsets right beside `initial_offset`.
        let mut tracker = SubagentJsonlTracker::from_session_jsonl(Some(&parent_jsonl));
        let mut acc = JsonlTurnAccumulator::default();
        let mut emitted: Vec<String> = Vec::new();
        let mut emit = |line: &str, _w: bool, f: bool| {
            if f {
                emitted.push(line.to_string());
            }
        };

        // Parent assistant message establishes parent `last_turn_context_tokens = 12_345`.
        let parent_asst = json!({
            "type": "assistant",
            "sessionId": "sid-sub",
            "message": {
                "id": "msg_parent_1",
                "model": "claude-opus-4-6",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": "Parent answer" }],
                "usage": {
                    "input_tokens": 345,
                    "cache_creation_input_tokens": 2000,
                    "cache_read_input_tokens": 10000,
                    "output_tokens": 100
                }
            }
        })
        .to_string();
        acc.process_line(&parent_asst, "sid-sub", &mut emit);
        assert_eq!(acc.last_turn_context_tokens, Some(12_345));

        // Poll with no new bytes -> 0 growth, prior-turn subagent NOT re-counted!
        assert_eq!(tracker.poll(&mut acc, "sid-sub", &mut emit), 0);
        assert_eq!(acc.totals(), (2345, 10_000, 100, Some(2000), Some(1)));

        // Resumed subagent (`SendMessage`) appends ONE new assistant row to `agent-prev1.jsonl`:
        let resumed_row = json!({
            "type": "assistant",
            "isSidechain": true,
            "message": {
                "id": "msg_resumed_2",
                "model": "claude-sonnet-4-5",
                "content": [{ "type": "tool_use", "id": "tu_r1", "name": "Read", "input": {} }],
                "usage": {
                    "input_tokens": 100,
                    "cache_creation_input_tokens": 400,
                    "cache_read_input_tokens": 3000,
                    "output_tokens": 50
                }
            }
        })
        .to_string();
        {
            let mut f = OpenOptions::new().append(true).open(&prev_agent).unwrap();
            writeln!(f, "{resumed_row}").unwrap();
        }

        // Newly spawned subagent `agent-new2` with `.meta.json`, giant >5MB base64 `user` line,
        // and multi-row duplicate `msg_id` (`msg_new_1` appears twice with growing output_tokens).
        std::fs::write(
            subagents_dir.join("agent-new2.meta.json"),
            json!({
                "toolUseId": "toolu_agent_2",
                "description": "Audit runner subagent accounting",
                "agentType": "Explore",
                "model": "claude-haiku-4-5",
                "finished": false
            })
            .to_string(),
        )
        .unwrap();
        let new_agent = subagents_dir.join("agent-new2.jsonl");
        let giant_b64 = "A".repeat(5 * 1024 * 1024);
        let giant_user_line = format!(
            r#"{{"type":"user","isSidechain":true,"message":{{"role":"user","content":"{giant_b64}"}}}}"#
        );
        let sub_row_1 = json!({
            "type": "assistant",
            "isSidechain": true,
            "message": {
                "id": "msg_new_1",
                "model": "claude-haiku-4-5",
                "content": [{ "type": "tool_use", "id": "tu_n1", "name": "Grep", "input": {} }],
                "usage": {
                    "input_tokens": 200,
                    "cache_creation_input_tokens": 600,
                    "cache_read_input_tokens": 50000,
                    "output_tokens": 10
                }
            }
        })
        .to_string();
        let sub_row_2 = json!({
            "type": "assistant",
            "isSidechain": true,
            "message": {
                "id": "msg_new_1",
                "model": "claude-haiku-4-5",
                "content": [{ "type": "tool_use", "id": "tu_n1", "name": "Grep", "input": {} }],
                "usage": {
                    "input_tokens": 200,
                    "cache_creation_input_tokens": 600,
                    "cache_read_input_tokens": 50000,
                    "output_tokens": 75
                }
            }
        })
        .to_string();
        std::fs::write(
            &new_agent,
            format!("{giant_user_line}\n{sub_row_1}\n{sub_row_2}\n"),
        )
        .unwrap();

        let bytes_grown = tracker.poll(&mut acc, "sid-sub", &mut emit);
        assert!(bytes_grown > 5 * 1024 * 1024, "must report byte growth for idle_timeout");

        // Totals must include parent + resumed subagent + deduped new subagent (ZERO prior-turn double count!):
        // raw_in: 345 + 100 + 200 = 645
        // cc: 2000 + 400 + 600 = 3000 -> input_tokens = 3645
        // cr: 10000 + 3000 + 50000 = 63000
        // out: 100 + 50 + 75 = 225 (NOT 100 + 50 + 10 + 75!)
        // api_calls: 3 (parent + resumed + new deduped)
        assert_eq!(acc.totals(), (3645, 63_000, 225, Some(3000), Some(3)));

        // Parent context window MUST NOT be overwritten by subagent's 50,800 context!
        assert_eq!(acc.last_turn_context_tokens, Some(12_345));

        // Live subagent progress steps emitted from `.meta.json` `agentType` + `description` + tool count:
        let step_chunks: Vec<RoomStreamChunk> = emitted
            .iter()
            .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
            .collect();
        assert!(
            step_chunks.iter().any(|c| matches!(
                c,
                RoomStreamChunk::Subagent { update, .. }
                    if update.agent_type == "Explore"
                        && update.name == "Audit runner subagent accounting"
                        && update.call_id == "toolu_agent_2"
                        && update.log_path.ends_with("agent-new2.jsonl")
            )),
            "expected live subagent progress step with agentType/description/tool count, got: {step_chunks:?}"
        );
    }

    #[test]
    fn process_aware_cost_preserves_prior_process_spend_across_resume_restarts() {
        // Exact live `f2651bc8` regression scenario:
        // 1. Process #1 Turn 1 (`msg_63`): spends $5.153902.
        let (tot1, wm1) = resolve_process_aware_session_cost_usd(
            None,
            0.0,
            None,
            None,
            Some(5.153902),
            None,
            Some(5.153902),
            Some(4.9),
            true,
        );
        assert_eq!(tot1, Some(5.153902));
        assert_eq!(wm1, 5.153902);

        // 2. Process #1 Turn 2 (`msg_65`, 0-token cancelled while lagging tick pushed inst1 to $5.227602):
        //    must NOT attribute lagging spend to a 0-token turn.
        let (tot2, wm2) = resolve_process_aware_session_cost_usd(
            tot1,
            wm1,
            None,
            None,
            Some(5.227602),
            Some(5.153902),
            Some(5.227602),
            None,
            false,
        );
        assert_eq!(tot2, Some(5.153902));
        assert_eq!(wm2, 5.153902);

        // 3. Process #2 (`--resume`, NEW instance_id & NEW startTime -> pre_proc = 0.0):
        //    Turn 3 (`msg_69`) spends $2.312047 (< Process #1's $5.153902!).
        //    Must ADD $2.312047 onto $5.153902 = $7.465949 (NEVER clamp to $5.153902 / $0 delta!).
        let (tot3, wm3) = resolve_process_aware_session_cost_usd(
            tot2,
            0.0,
            Some(0.0),
            Some(2.312047),
            Some(2.312047),
            Some(5.227602),
            Some(5.227602),
            Some(3.132084),
            true,
        );
        assert_eq!(tot3, Some(7.465949));
        assert_eq!(wm3, 2.312047);

        // 4. Process #2 Turn 4 (`msg_72`) grows to $23.469004 (+$21.156957):
        //    Must reach $7.465949 + $21.156957 = $28.622906 (ZERO erasure of Process #1!).
        let (tot4, wm4) = resolve_process_aware_session_cost_usd(
            tot3,
            wm3,
            Some(2.312047),
            Some(23.469004),
            Some(23.469004),
            Some(5.227602),
            Some(23.469004),
            Some(20.0),
            true,
        );
        assert_eq!(tot4, Some(28.622906));
        assert_eq!(wm4, 23.469004);

        // 5. Fallback reconciliation: if Turn 3 missed statusLine/cost-state and used estimate $3.132084,
        //    Turn 4's real cumulative Process #2 reading ($23.469004) reconciles cleanly to exact $28.622906!
        let (est_tot3, est_wm3) = resolve_process_aware_session_cost_usd(
            tot2,
            0.0,
            None,
            None,
            None,
            Some(5.227602),
            Some(5.227602),
            Some(3.132084),
            true,
        );
        assert_eq!(est_tot3, Some(8.285986)); // 5.153902 + 3.132084
        assert_eq!(est_wm3, 3.132084);
        let (rec_tot4, rec_wm4) = resolve_process_aware_session_cost_usd(
            est_tot3,
            est_wm3,
            None,
            None,
            Some(23.469004),
            Some(5.227602),
            Some(23.469004),
            Some(20.0),
            true,
        );
        assert_eq!(rec_tot4, Some(28.622906)); // 8.285986 + (23.469004 - 3.132084) == 5.153902 + 23.469004!
        assert_eq!(rec_wm4, 23.469004);
    }

    #[test]
    fn merge_turn_quota_respects_120s_jitter_and_does_not_mix_rollover_windows() {
        let pre = QuotaObservation {
            five_hour_start: 0.40,
            five_hour_end: 0.42,
            resets_at: 10_000,
            observed_at: 5_000,
        };
        let inl = QuotaObservation {
            five_hour_start: 0.45,
            five_hour_end: 0.46,
            resets_at: 10_030, // within ±120s jitter of pre.resets_at
            observed_at: 5_100,
        };
        let post_same_win = QuotaObservation {
            five_hour_start: 0.50,
            five_hour_end: 0.50,
            resets_at: 9_990, // within ±120s jitter
            observed_at: 5_120,
        };
        let merged = merge_turn_quota(Some(pre), Some(inl), Some(post_same_win)).unwrap();
        assert_eq!(merged.five_hour_start, 0.42);
        assert_eq!(merged.five_hour_end, 0.50);
        assert_eq!(merged.resets_at, 10_030);

        // Window rollover (+3600s > 120s jitter): MUST NOT mix old window's five_hour_start!
        let post_new_win = QuotaObservation {
            five_hour_start: 0.05,
            five_hour_end: 0.05,
            resets_at: 28_000,
            observed_at: 10_100,
        };
        let rolled = merge_turn_quota(Some(pre), Some(inl), Some(post_new_win)).unwrap();
        assert_eq!(rolled.five_hour_start, 0.05);
        assert_eq!(rolled.five_hour_end, 0.05);
        assert_eq!(rolled.resets_at, 28_000);

        // Stale cache gated out by `select_headless_cache_quota_backfill` -> `None` clears brake!
        assert_eq!(merge_turn_quota(Some(pre), None, None), None);
    }

    #[test]
    fn detect_auto_resume_confirmation_dialog_handles_claude_2_1_348_resume_picker_safely() {
        // 1. Exact live Claude Code 2.1.348 stale/large-session resume dialog: cursor on `1. Resume`.
        let live_screen = vec![
            "Resume this conversation?".to_string(),
            "> 1. Resume".to_string(),
            "  2. Start a new conversation".to_string(),
            "  Claude can look this one up if you refer to it later".to_string(),
            "enter to confirm · esc to resume".to_string(),
        ];
        assert_eq!(
            detect_auto_resume_confirmation_dialog(&live_screen),
            Some(&b"\r"[..])
        );

        // 2. Same dialog with Unicode cursor `❯ 1. Resume`.
        let unicode_cursor = vec![
            "❯ 1. Resume".to_string(),
            "  2. Start a new conversation".to_string(),
            "enter to confirm · esc to resume".to_string(),
        ];
        assert_eq!(
            detect_auto_resume_confirmation_dialog(&unicode_cursor),
            Some(&b"\r"[..])
        );

        // 3. Cursor NOT on option 1, but `esc to resume` present -> MUST send Esc, NEVER Enter!
        let cursor_on_two_with_esc = vec![
            "  1. Resume".to_string(),
            "❯ 2. Start a new conversation".to_string(),
            "enter to confirm · esc to resume".to_string(),
        ];
        assert_eq!(
            detect_auto_resume_confirmation_dialog(&cursor_on_two_with_esc),
            Some(&b"\x1b"[..])
        );

        // 4. Cursor on option 2 WITHOUT `esc to resume` -> refuse (never confirm new conversation).
        let cursor_on_two_no_esc = vec![
            "  1. Resume".to_string(),
            "❯ 2. Start a new conversation".to_string(),
            "enter to confirm · esc to cancel".to_string(),
        ];
        assert_eq!(
            detect_auto_resume_confirmation_dialog(&cursor_on_two_no_esc),
            None
        );

        // 5. Active status bar present -> prose quoting the dialog MUST NOT trigger.
        let active_prose = vec![
            "> 1. Resume".to_string(),
            "  2. Start a new conversation".to_string(),
            "enter to confirm · esc to resume".to_string(),
            "────────────────────────────────────────".to_string(),
            "❯ ".to_string(),
            "────────────────────────────────────────".to_string(),
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)".to_string(),
        ];
        assert_eq!(detect_auto_resume_confirmation_dialog(&active_prose), None);

        // 6. Security/trust/add-dir/login/survey dialogs MUST NEVER be auto-confirmed.
        for forbidden in [
            vec![
                "Yes, I trust this folder".to_string(),
                "> 1. Resume".to_string(),
                "2. Start a new conversation".to_string(),
                "enter to confirm · esc to resume".to_string(),
            ],
            vec![
                "Adding a new directory".to_string(),
                "> 1. Yes, add directory".to_string(),
                "enter to confirm · esc to exit".to_string(),
            ],
            vec![
                "Select login method".to_string(),
                "> 1. Resume".to_string(),
                "2. Start a new conversation".to_string(),
            ],
        ] {
            assert_eq!(detect_auto_resume_confirmation_dialog(&forbidden), None);
        }
    }

    #[test]
    fn task_notification_dedups_across_queue_and_user_and_labels_bg_command() {
        let mut acc = JsonlTurnAccumulator::default();
        let mut emitted: Vec<Value> = Vec::new();
        let bg_xml = "<task-notification>\n<task-id>bg-1</task-id>\n<status>completed</status>\n<summary>Background command \"Run screenshot autotest\" completed (exit code 0)</summary>\n</task-notification>";
        let q_enq = json!({"type": "queue-operation", "operation": "enqueue", "content": bg_xml}).to_string();
        let q_deq = json!({"type": "queue-operation", "operation": "dequeue", "content": bg_xml}).to_string();
        let user_notif = json!({"type": "user", "message": {"role": "user", "content": bg_xml}}).to_string();

        {
            let mut capture = |line: &str, _log: bool, _stdout: bool| {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    emitted.push(v);
                }
            };
            acc.process_line(&q_enq, "sid-notif", &mut capture);
            acc.process_line(&q_deq, "sid-notif", &mut capture);
            acc.process_line(&user_notif, "sid-notif", &mut capture);
        }

        let steps: Vec<&Value> = emitted
            .iter()
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("parley_subagent_step"))
            .collect();
        assert_eq!(steps.len(), 1, "duplicate task-notifications must be deduplicated");
        assert_eq!(
            steps[0].get("label").and_then(Value::as_str),
            Some("Background command finished")
        );

        let sub_xml = "<task-notification>\n<task-id>sub-2</task-id>\n<status>completed</status>\n<summary>Agent \"Inspect code\" completed</summary>\n</task-notification>";
        let sub_line = json!({"type": "user", "message": {"role": "user", "content": sub_xml}}).to_string();
        {
            let mut capture = |line: &str, _log: bool, _stdout: bool| {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    emitted.push(v);
                }
            };
            acc.process_line(&sub_line, "sid-notif", &mut capture);
        }

        let steps2: Vec<&Value> = emitted
            .iter()
            .filter(|v| v.get("type").and_then(Value::as_str) == Some("parley_subagent_step"))
            .collect();
        assert_eq!(steps2.len(), 2);
        assert_eq!(
            steps2[1].get("label").and_then(Value::as_str),
            Some("Subagent finished")
        );
    }
}
