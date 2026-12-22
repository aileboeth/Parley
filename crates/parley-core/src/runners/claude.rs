//! Claude Code headless runner (`claude.exe -p`) with isolated `CLAUDE_CONFIG_DIR`,
//! host-env scrubbing, prompt-cache-stable read-only `PreToolUse` hook enforcement,
//! atomic worktree pre-trust, typed error classification, and surgical UUID cleanup.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::claude_sync::{
    atomic_write_file, ensure_claude_folder_trusted_for_mode, ensure_claude_statusline_script,
    has_claude_env_auth, inspect_claude_user_settings, is_claude_dir_authenticated,
    resolve_active_claude_dir, resolve_source_claude_dir, sync_claude_env_block,
    write_claude_runtime_settings_full, ClaudeManagedSettingsExtras,
};
use crate::config::{
    normalize_path, strip_verbatim_prefix, to_posix_string, ClaudeExecutionMode, ParleyConfig,
};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{ClaudeWritePermission, CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::claude_pty::{
    cleanup_pty_session_artifacts, encode_claude_project_slug, ClaudePtyPool, ClaudePtyPoolOptions,
};
pub use crate::runners::claude_pty::ClaudePtySnapshot;
use crate::runners::{
    extract_json_fallback, extract_rate_limit_reset_hint, format_turn_timeout_error,
    resolve_turn_timeouts, CompactContext, CompactResult, QuotaObservation, SessionErrorKind,
    TurnRequest, TurnResult, VendorRunner,
};
use crate::usage::{
    claude_quota_cache_path_for_mode, quota_observation_from_claude_cache_for_mode,
    remove_claude_quota_cache_session_cost,
};
use crate::win_job::{
    run_process_in_job, run_process_in_job_watched, run_process_in_job_with_idle, ProcessCommand,
    ProcessResult,
    RunProcessOptions,
};

/// All host Claude Code session markers plus `CLAUDE_CODE_ENTRYPOINT` and `ELECTRON_RUN_AS_NODE`.
/// Must be stripped case-insensitively before spawning headless `claude.exe`,
/// otherwise launching Parley from inside a Claude Code terminal causes child runs
/// to inherit `CLAUDE_CODE_CHILD_SESSION` and disable transcript persistence or
/// interfere with the host session.
pub const CLAUDE_HOST_ENV_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_HOST_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_DESKTOP_APP_VERSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
    "CLAUDE_AGENT_SDK_VERSION",
    "ELECTRON_RUN_AS_NODE",
];

fn readonly_hook_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

#[cfg(windows)]
pub(crate) const DEFAULT_MANAGED_MCP_CONFIG: &str = r"C:\Program Files\ClaudeCode\managed-mcp.json";
#[cfg(not(windows))]
pub(crate) const DEFAULT_MANAGED_MCP_CONFIG: &str = "/etc/claude-code/managed-mcp.json";

/// Maximum total byte budget for `<parley-project-instructions>` (`CLAUDE.md` + `.claude/rules/*.md`).
pub const MAX_CLAUDE_PROJECT_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// Hard cap for a headless `/compact` run (native compactions took 52-87 s in the user's logs).
pub const CLAUDE_COMPACT_TIMEOUT_SEC: f64 = 600.0;
/// A `/compact` run that prints nothing for this long is treated as stuck.
pub const CLAUDE_COMPACT_IDLE_TIMEOUT_SEC: f64 = 240.0;

/// Maximum inline `--append-system-prompt` size before staging into `--append-system-prompt-file`.
pub const MAX_INLINE_SYSTEM_PROMPT_BYTES: usize = 4_096;

/// Which Parley-managed `PreToolUse` hook to attach inside `--settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeHookMode {
    Off,
    ReadOnly,
    WriteSafeAllow,
    /// EditsOnly write turns: deny every shell command (file edits pass to acceptEdits). A hook,
    /// not `--disallowedTools`, so the tool list (and the prompt cache) stays the same, and the
    /// user's own `permissions.allow` (loaded by `--setting-sources user`) cannot re-allow shells.
    NoShell,
}

const READONLY_GUARD_JS: &str = r#"// Managed by Parley: enforces read-only Claude turns without mutating the tool schema.
'use strict';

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
    deny('Parley read-only guard: failed to parse hook payload.');
    return;
  }
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    deny('Parley read-only guard: hook payload must be a JSON object.');
    return;
  }
  if (payload.tool_name !== undefined && payload.tool_name !== null && typeof payload.tool_name !== 'string') {
    deny('Parley read-only guard: invalid tool_name.');
    return;
  }

  const tool = String(payload.tool_name || '');
  const writeTools = new Set(['Edit', 'Write', 'MultiEdit', 'NotebookEdit']);
  if (writeTools.has(tool)) {
    deny(`Parley read-only turn: tool "${tool}" is disabled. Ask the user to enable write mode if file edits are needed.`);
    return;
  }

  if (tool.startsWith('mcp__')) {
    // MCP tools reach outside the repo (memory stores, mail, issue trackers...). In a read-only
    // turn only clearly read-only ones pass; anything that may change state, or can't be told
    // apart, is denied.
    // Classify only the tool part of mcp__<server>__<tool> (the tool part may contain "__").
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
    // Strong write verbs anywhere deny; otherwise the verb is the first word (get_commit) or,
    // for noun_verb names, the last word (memory_search) unless the first word is a verb itself.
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
    const extraRaw = process.env.PARLEY_READONLY_EXTRA_ALLOWED_CMDS || '';
    const extras = extraRaw.split('\x1f').map((s) => s.trim()).filter(Boolean);
    const allowed = defaultPrefixes.concat(extras);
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

const READONLY_GUARD_PY: &str = r#"# Managed by Parley: enforces read-only Claude turns without mutating the tool schema.
import json, os, re, sys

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
    deny("Parley read-only guard: failed to parse hook payload.")
if not isinstance(payload, dict):
    deny("Parley read-only guard: hook payload must be a JSON object.")

raw_tool = payload.get("tool_name")
if raw_tool is not None and not isinstance(raw_tool, str):
    deny("Parley read-only guard: invalid tool_name.")
tool = raw_tool or ""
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
    extra = [s.strip() for s in os.environ.get("PARLEY_READONLY_EXTRA_ALLOWED_CMDS", "").split("\x1f") if s.strip()]
    if not any(lower == p.lower() or lower.startswith(p.lower() if p.endswith(" ") else p.lower() + " ") for p in prefixes + extra):
        deny(f'Parley read-only turn: command "{cmd[:80]}" is not in the read-only allowlist.')
    allow("Parley read-only turn: command is in the read-only allowlist.")
"#;

const READONLY_GUARD_PS1: &str = r#"# Managed by Parley: enforces read-only Claude turns without mutating the tool schema.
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
  Deny "Parley read-only guard: failed to parse hook payload."
}
if (-not (IsJsonObject $payload)) {
  Deny "Parley read-only guard: hook payload must be a JSON object."
}
if ($null -ne $payload.tool_name -and -not ($payload.tool_name -is [string])) {
  Deny "Parley read-only guard: invalid tool_name."
}
$tool = [string]$payload.tool_name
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
    if ($allSafe) {
      Allow "Parley read-only turn: read-only git branch inspection allowed."
    } else {
      Deny "Parley read-only turn: mutating git branch command blocked."
    }
  }
  $prefixes = @("git diff", "git log", "git show", "git status", "git rev-parse", "git ls-files", "git grep", "rg ", "grep ", "findstr ", "ls", "dir", "pwd", "cat ", "head ", "tail ", "wc ", "type ")
  $extraRaw = [string]$env:PARLEY_READONLY_EXTRA_ALLOWED_CMDS
  if (-not [string]::IsNullOrEmpty($extraRaw)) {
    $prefixes += ($extraRaw.Split([char]0x1F) | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" })
  }
  $ok = $false
  foreach ($p in $prefixes) {
    $pl = $p.ToLowerInvariant()
    $withSpace = if ($pl.EndsWith(" ")) { $pl } else { "$pl " }
    if ($lower -eq $pl -or $lower.StartsWith($withSpace)) { $ok = $true; break }
  }
  if (-not $ok) {
    Deny "Parley read-only turn: command is not in the read-only allowlist."
  }
  Allow "Parley read-only turn: command is in the read-only allowlist."
}
exit 0
"#;

/// Words that make an MCP tool state-changing wherever they appear in its name.
pub const MCP_STRONG_WORDS: &[&str] = &[
    "create", "update", "delete", "remove", "send", "store", "write", "edit", "add", "set", "put",
    "insert", "upload", "move", "rename", "trash", "untrash", "archive", "unarchive", "apply",
    "mark", "unmark", "publish", "push", "merge", "reply", "forward", "cleanup", "consolidate",
    "resolve", "exec", "execute", "deploy", "install", "uninstall", "kill", "stop", "start",
    "restart", "reset", "drop", "clear", "purge", "approve", "reject", "assign", "close", "save",
    "sync", "import", "restore", "quarantine", "unquarantine", "unpin", "unshare", "invite",
    "cancel", "transfer", "pay", "submit", "modify", "replace", "append", "revert", "distill",
    "maintain", "toggle", "enable", "disable", "grant", "revoke", "register", "unregister",
    "subscribe", "unsubscribe", "unblock", "mute", "unmute", "unwatch", "declare", "copy",
    "rewind", "compact", "fork", "init", "unlink", "attach", "detach", "generate", "trigger",
    "dispatch", "notify", "react", "vote", "unfollow", "login", "logout", "authorize", "refresh",
    "rotate", "migrate", "truncate", "unlock", "spawn", "launch", "mutate", "upsert", "increment",
    "decrement", "download", "destroy", "wipe", "erase", "prune", "overwrite",
];

/// Words that are verbs when they lead a tool name (comment_on_issue, run_workflow) but nouns
/// elsewhere (get_issue_comment, get_workflow_run): they deny only in verb position.
pub const MCP_AMBIGUOUS_WORDS: &[&str] = &[
    "commit", "comment", "label", "run", "open", "block", "schedule", "post", "patch", "link",
    "share", "lock", "watch", "follow", "log", "note", "tag", "flag", "star", "like", "pin",
    "record", "track", "report", "test", "build", "plan", "draft", "message", "batch",
];

/// Leading words skipped before picking the verb (batch_get_items, bulk_list_users).
pub const MCP_MODIFIER_WORDS: &[&str] = &["batch", "bulk", "multi", "async", "try"];

/// Read verbs / read-only nouns: the tool passes a read-only turn when its verb is one of these.
pub const MCP_READ_WORDS: &[&str] = &[
    "get", "list", "search", "read", "query", "fetch", "find", "describe", "retrieve", "lookup",
    "view", "show", "stats", "health", "explore", "detail", "details", "count", "inspect", "graph",
    "browse", "preview", "status", "info", "check", "whoami", "usage", "profiles", "recall",
    "guide", "diff", "logs", "history", "summary", "conflicts",
];

fn guard_word_list(words: &[&str], quote: char) -> String {
    words
        .iter()
        .map(|w| format!("{quote}{w}{quote}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Fill the MCP word-list placeholders of a guard script (`[..]` lists for JS / Python, bare
/// comma lists inside `@(..)` for PowerShell).
pub(crate) fn render_guard(src: &str, quote: char, bracketed: bool) -> String {
    let list = |words: &[&str]| {
        let inner = guard_word_list(words, quote);
        if bracketed {
            format!("[{inner}]")
        } else {
            inner
        }
    };
    src.replace("MCP_STRONG_WORDS", &list(MCP_STRONG_WORDS))
        .replace("MCP_AMBIGUOUS_WORDS", &list(MCP_AMBIGUOUS_WORDS))
        .replace("MCP_MODIFIER_WORDS", &list(MCP_MODIFIER_WORDS))
        .replace("MCP_READ_WORDS", &list(MCP_READ_WORDS))
}

/// The read-only `PreToolUse` guard for Node, with the MCP word lists filled in.
pub fn readonly_guard_js() -> String {
    render_guard(READONLY_GUARD_JS, '\'', true)
}

/// The read-only `PreToolUse` guard for Python, with the MCP word lists filled in.
pub fn readonly_guard_py() -> String {
    render_guard(READONLY_GUARD_PY, '"', true)
}

/// The read-only `PreToolUse` guard for PowerShell, with the MCP word lists filled in.
pub fn readonly_guard_ps1() -> String {
    render_guard(READONLY_GUARD_PS1, '"', false)
}
/// `PreToolUse` matcher of the read-only guard: file edits, shells, and every MCP tool.
pub const READONLY_GUARD_MATCHER: &str = "Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell|mcp__.*";

const NO_SHELL_GUARD_JS: &str = r#"// Managed by Parley: EditsOnly write turns allow file edits but no shell commands.
'use strict';
let raw = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', (chunk) => { raw += chunk; });
process.stdin.on('end', () => {
  process.stdout.write(JSON.stringify({
    hookSpecificOutput: {
      hookEventName: 'PreToolUse',
      permissionDecision: 'deny',
      permissionDecisionReason: 'Parley edits-only mode: shell commands are disabled in write turns.',
    },
  }) + '\n');
  process.exit(0);
});
"#;

const NO_SHELL_GUARD_PY: &str = r#"# Managed by Parley: EditsOnly write turns allow file edits but no shell commands.
import json, sys
sys.stdin.buffer.read()
sys.stdout.write(json.dumps({
    "hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": "Parley edits-only mode: shell commands are disabled in write turns.",
    }
}) + "\n")
sys.exit(0)
"#;

const NO_SHELL_GUARD_PS1: &str = r#"# Managed by Parley: EditsOnly write turns allow file edits but no shell commands.
try { [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding($false) } catch {}
$null = [System.IO.StreamReader]::new([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8).ReadToEnd()
$obj = @{
  hookSpecificOutput = @{
    hookEventName = "PreToolUse"
    permissionDecision = "deny"
    permissionDecisionReason = "Parley edits-only mode: shell commands are disabled in write turns."
  }
}
$json = ($obj | ConvertTo-Json -Compress -Depth 4)
$sw = [System.IO.StreamWriter]::new([Console]::OpenStandardOutput(), (New-Object System.Text.UTF8Encoding($false)))
$sw.WriteLine($json)
$sw.Flush()
exit 0
"#;

const WRITE_SAFE_GUARD_JS: &str = r#"// Managed by Parley: auto-allows safe build/test/inspect shell commands in SafeWrite mode
// while denying destructive commands / metacharacters and letting Edit/Write pass through to acceptEdits.
'use strict';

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
    deny('Parley safe-write guard: failed to parse hook payload.');
    return;
  }
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
    deny('Parley safe-write guard: hook payload must be a JSON object.');
    return;
  }
  if (payload.tool_name !== undefined && payload.tool_name !== null && typeof payload.tool_name !== 'string') {
    deny('Parley safe-write guard: invalid tool_name.');
    return;
  }

  const tool = String(payload.tool_name || '');
  if (tool !== 'Bash' && tool !== 'PowerShell') {
    // Let Edit/Write/MultiEdit/NotebookEdit/Read/Glob/Grep pass through to --permission-mode acceptEdits.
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
  const extraRaw = process.env.PARLEY_WRITE_EXTRA_ALLOWED_CMDS || '';
  const extras = extraRaw.split('\x1f').map((s) => s.trim()).filter(Boolean);
  const allowed = defaultPrefixes.concat(extras);
  const ok = allowed.some((prefix) => {
    const p = prefix.replace(/[ \t]+/g, ' ').toLowerCase();
    return normLower === p || normLower.startsWith(p.endsWith(' ') ? p : p + ' ');
  });
  if (!ok) {
    deny(`Parley safe-write turn: command "${cmd.slice(0, 80)}" is not in the safe-write allowlist.`);
    return;
  }
  allow('Parley safe-write turn: command is in the safe-write allowlist.');
});
"#;

const WRITE_SAFE_GUARD_PY: &str = r#"# Managed by Parley: auto-allows safe build/test/inspect shell commands in SafeWrite mode
# while denying destructive commands / metacharacters and letting Edit/Write pass through to acceptEdits.
import json, os, re, sys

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
    deny("Parley safe-write guard: failed to parse hook payload.")
if not isinstance(payload, dict):
    deny("Parley safe-write guard: hook payload must be a JSON object.")

raw_tool = payload.get("tool_name")
if raw_tool is not None and not isinstance(raw_tool, str):
    deny("Parley safe-write guard: invalid tool_name.")
tool = raw_tool or ""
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
extra = [s.strip() for s in os.environ.get("PARLEY_WRITE_EXTRA_ALLOWED_CMDS", "").split("\x1f") if s.strip()]
def match_prefix(p):
    pl = re.sub(r"[ \t]+", " ", p).lower()
    return norm_lower == pl or norm_lower.startswith(pl if pl.endswith(" ") else pl + " ")
if not any(match_prefix(p) for p in prefixes + extra):
    deny(f'Parley safe-write turn: command "{cmd[:80]}" is not in the safe-write allowlist.')
allow("Parley safe-write turn: command is in the safe-write allowlist.")
"#;

const WRITE_SAFE_GUARD_PS1: &str = r#"# Managed by Parley: auto-allows safe build/test/inspect shell commands in SafeWrite mode
# while denying destructive commands / metacharacters and letting Edit/Write pass through to acceptEdits.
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
  Deny "Parley safe-write guard: failed to parse hook payload."
}
if (-not (IsJsonObject $payload)) {
  Deny "Parley safe-write guard: hook payload must be a JSON object."
}
if ($null -ne $payload.tool_name -and -not ($payload.tool_name -is [string])) {
  Deny "Parley safe-write guard: invalid tool_name."
}
$tool = [string]$payload.tool_name
if ($tool -notin @("Bash", "PowerShell")) {
  exit 0
}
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
  if ($allSafe) {
    Allow "Parley safe-write turn: read-only git branch inspection allowed."
  } else {
    Deny "Parley safe-write turn: mutating git branch command blocked."
  }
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
)
$extraRaw = [string]$env:PARLEY_WRITE_EXTRA_ALLOWED_CMDS
if (-not [string]::IsNullOrEmpty($extraRaw)) {
  $prefixes += ($extraRaw.Split([char]0x1F) | ForEach-Object { $_.Trim() } | Where-Object { $_ -ne "" })
}
$ok = $false
foreach ($p in $prefixes) {
  $pl = ($p -replace '[ \t]+', ' ').ToLowerInvariant()
  $withSpace = if ($pl.EndsWith(" ")) { $pl } else { "$pl " }
  if ($normLower -eq $pl -or $normLower.StartsWith($withSpace)) { $ok = $true; break }
}
if (-not $ok) {
  Deny "Parley safe-write turn: command is not in the safe-write allowlist."
}
Allow "Parley safe-write turn: command is in the safe-write allowlist."
"#;

pub(crate) fn session_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .unwrap()
    })
}

/// Returns `true` if the user's Claude `settings.json` explicitly sets `"disableAllHooks": true`.
/// When true and Parley attaches managed hooks (which force `"disableAllHooks": false` in
/// `--settings`), callers drop `"user"` from `--setting-sources` so user-disabled hooks stay off.
pub(crate) fn user_settings_disables_all_hooks(user_claude_dir: Option<&Path>) -> bool {
    let settings_path = user_claude_dir.map(|d| d.join("settings.json"));
    inspect_claude_user_settings(settings_path.as_deref()).disable_all_hooks
}

/// Decide whether a `HeadlessPrint` turn with no inline `rate_limit_event` should backfill
/// `TurnResult.quota` from `claude-quota-cache.json`.
///
/// Only backfills when `statusLine` actually wrote a newer reading during this turn (never
/// resurrects a stale pre-turn disk cache on API-key/relay turns, so switching away from a
/// 90%-braked subscription clears the brake cleanly).
pub fn select_headless_cache_quota_backfill(
    pre_mtime: Option<std::time::SystemTime>,
    pre_obs: Option<QuotaObservation>,
    post_mtime: Option<std::time::SystemTime>,
    post_obs: Option<QuotaObservation>,
) -> Option<QuotaObservation> {
    let post = post_obs?;
    match pre_obs {
        None => Some(post),
        Some(pre) => {
            let newer_obs = post.observed_at > pre.observed_at;
            let newer_mtime = match (pre_mtime, post_mtime) {
                (None, Some(_)) => true,
                (Some(a), Some(b)) => b > a,
                _ => false,
            };
            let changed_reading = post.resets_at != pre.resets_at
                || (post.five_hour_end - pre.five_hour_end).abs() > 1e-9;
            if newer_obs || (newer_mtime && changed_reading) {
                Some(post)
            } else {
                None
            }
        }
    }
}

/// Scrub `PARLEY_READONLY_EXTRA_ALLOWED_CMDS` and `PARLEY_WRITE_EXTRA_ALLOWED_CMDS`
/// case-insensitively and conditionally populate only the env var matching the active turn mode.
pub fn apply_claude_extra_allowed_cmds_env(
    env: &mut HashMap<String, String>,
    req: &TurnRequest,
    write_perm: ClaudeWritePermission,
) {
    env.retain(|k, _| {
        !k.eq_ignore_ascii_case("PARLEY_READONLY_EXTRA_ALLOWED_CMDS")
            && !k.eq_ignore_ascii_case("PARLEY_WRITE_EXTRA_ALLOWED_CMDS")
    });
    if req.extra_allowed_cmds.is_empty() {
        return;
    }
    let joined = req
        .extra_allowed_cmds
        .iter()
        .map(|s| s.trim_matches(|c| c == ' ' || c == '\t'))
        .filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control()))
        .collect::<Vec<_>>()
        .join("\x1f");
    if joined.is_empty() {
        return;
    }
    if req.readonly && !req.disable_all_tools {
        env.insert("PARLEY_READONLY_EXTRA_ALLOWED_CMDS".to_string(), joined);
    } else if !req.readonly
        && !req.disable_all_tools
        && write_perm == ClaudeWritePermission::SafeWrite
    {
        env.insert("PARLEY_WRITE_EXTRA_ALLOWED_CMDS".to_string(), joined);
    }
}

/// Set for everything Parley starts. A running `claude.exe` otherwise updates itself in the
/// background with `npm install --global`, and Parley may end it half way: on 2026-12-22 that left
/// a 1 KB placeholder where `claude.exe` had been, so Claude Code no longer started anywhere.
/// `claude update` typed by the user still works.
pub const CLAUDE_NO_SELF_UPDATE: (&str, &str) = ("DISABLE_AUTOUPDATER", "1");

/// Remove all 12 inherited Claude Code host-session env vars + `ELECTRON_RUN_AS_NODE`
/// (case-insensitively on Windows), and normalize `CLAUDE_CONFIG_DIR` casing.
/// Also turns off Claude Code's own updater, see [`CLAUDE_NO_SELF_UPDATE`].
pub fn sanitize_claude_env(env: &mut HashMap<String, String>) {
    env.retain(|k, _| {
        !CLAUDE_HOST_ENV_VARS
            .iter()
            .any(|blocked| k.eq_ignore_ascii_case(blocked))
            && !k.eq_ignore_ascii_case(CLAUDE_NO_SELF_UPDATE.0)
    });
    env.insert(
        CLAUDE_NO_SELF_UPDATE.0.to_string(),
        CLAUDE_NO_SELF_UPDATE.1.to_string(),
    );
}

/// Append loopback hosts (`127.0.0.1`, `localhost`, `::1`) to `NO_PROXY` without overwriting
/// any user-configured entries and without inserting duplicate case-variant keys on Windows.
pub(crate) fn ensure_loopback_no_proxy(env: &mut HashMap<String, String>) {
    let mut entries: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut existing_vals: Vec<String> = env
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("NO_PROXY"))
        .map(|(_, v)| v.clone())
        .collect();
    existing_vals.sort();
    for raw in existing_vals {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_ascii_lowercase()) {
                entries.push(trimmed.to_string());
            }
        }
    }
    for host in ["127.0.0.1", "localhost", "::1"] {
        if seen.insert(host.to_string()) {
            entries.push(host.to_string());
        }
    }
    let merged = entries.join(",");
    env.retain(|k, _| !k.eq_ignore_ascii_case("NO_PROXY"));
    env.insert("NO_PROXY".to_string(), merged.clone());
    #[cfg(not(windows))]
    {
        env.insert("no_proxy".to_string(), merged);
    }
}

/// Returns `true` when `--strict-mcp-config` is safe to pass (i.e. enterprise managed
/// `managed-mcp.json` does NOT exist on disk).
pub fn should_use_strict_mcp_config(managed_mcp_path: &Path) -> bool {
    !managed_mcp_path.is_file()
}

fn is_exe(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("exe"))
        .unwrap_or(false)
}

pub(crate) fn is_cmd_shim(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
        .unwrap_or(false)
}

/// Inspect a Windows npm/pnpm `.cmd` shim for a companion native `claude.exe`.
pub fn resolve_claude_cmd_shim(shim_path: &Path) -> Option<PathBuf> {
    let parent = shim_path.parent()?;
    // 1. Direct sibling `.exe` or standard npm/pnpm package path relative to shim dir.
    let sibling_candidates = [
        parent.join("claude.exe"),
        parent
            .join("node_modules")
            .join("@anthropic-ai")
            .join("claude-code")
            .join("bin")
            .join("claude.exe"),
        parent
            .join("global")
            .join("5")
            .join("node_modules")
            .join("@anthropic-ai")
            .join("claude-code")
            .join("bin")
            .join("claude.exe"),
    ];
    for c in sibling_candidates {
        if c.is_file() {
            return Some(c);
        }
    }

    // 2. Parse `.cmd` shim text for a direct `%dp0%\...\claude.exe` or `"...\claude.exe"` target.
    if let Ok(raw) = std::fs::read_to_string(shim_path) {
        for token in raw.split(|c: char| c.is_whitespace() || c == '"') {
            if !token.to_ascii_lowercase().ends_with("claude.exe") {
                continue;
            }
            let expanded = token
                .replace("%~dp0%", &format!("{}\\", parent.display()))
                .replace("%~dp0", &format!("{}\\", parent.display()))
                .replace("%dp0%", &format!("{}\\", parent.display()));
            let p = PathBuf::from(&expanded);
            if p.is_file() {
                return Some(p);
            }
            let rel = parent.join(expanded.trim_start_matches(['\\', '/']));
            if rel.is_file() {
                return Some(rel);
            }
        }
    }

    None
}

fn find_winget_claude_exe(packages_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(packages_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_lower = name.to_string_lossy().to_ascii_lowercase();
        if !name_lower.starts_with("anthropic.claudecode") {
            continue;
        }
        let pkg_root = entry.path();
        if !pkg_root.is_dir() {
            continue;
        }
        let direct = pkg_root.join("claude.exe");
        if direct.is_file() {
            return Some(direct);
        }
        // Bounded 2-level scan inside the WinGet package folder.
        if let Ok(subs) = std::fs::read_dir(&pkg_root) {
            for sub in subs.flatten() {
                let sp = sub.path();
                if sp.is_dir() {
                    let cand = sp.join("claude.exe");
                    if cand.is_file() {
                        return Some(cand);
                    }
                    let bin_cand = sp.join("bin").join("claude.exe");
                    if bin_cand.is_file() {
                        return Some(bin_cand);
                    }
                }
            }
        }
    }
    None
}

/// Testable universal binary discovery helper (PATH + npm/pnpm roots + WinGet packages).
/// Always prefers a native `.exe` over `.cmd`/`.ps1` shims; falls back to `.cmd` shim if present.
pub fn discover_claude_binary_in(
    which_claude: Option<PathBuf>,
    search_roots: &[PathBuf],
    winget_packages_dir: Option<&Path>,
) -> Option<String> {
    let mut exe_candidates: Vec<PathBuf> = Vec::new();
    let mut shim_candidates: Vec<PathBuf> = Vec::new();

    if let Some(p) = &which_claude {
        if is_exe(p) && p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
        if is_cmd_shim(p) && p.is_file() {
            if let Some(resolved_exe) = resolve_claude_cmd_shim(p) {
                return Some(resolved_exe.to_string_lossy().to_string());
            }
            shim_candidates.push(p.clone());
        }
        if let Some(parent) = p.parent() {
            exe_candidates.push(parent.join("claude.exe"));
            exe_candidates.push(
                parent
                    .join("node_modules")
                    .join("@anthropic-ai")
                    .join("claude-code")
                    .join("bin")
                    .join("claude.exe"),
            );
        }
    }

    for root in search_roots {
        exe_candidates.push(root.join("claude.exe"));
        exe_candidates.push(root.join("bin").join("claude.exe"));
        exe_candidates.push(
            root.join("node_modules")
                .join("@anthropic-ai")
                .join("claude-code")
                .join("bin")
                .join("claude.exe"),
        );
        exe_candidates.push(
            root.join("global")
                .join("5")
                .join("node_modules")
                .join("@anthropic-ai")
                .join("claude-code")
                .join("bin")
                .join("claude.exe"),
        );
        shim_candidates.push(root.join("claude.cmd"));
    }

    for c in exe_candidates {
        if c.is_file() {
            return Some(c.to_string_lossy().to_string());
        }
    }

    if let Some(wg_pkgs) = winget_packages_dir {
        if let Some(found) = find_winget_claude_exe(wg_pkgs) {
            return Some(found.to_string_lossy().to_string());
        }
    }

    for shim in shim_candidates {
        if shim.is_file() {
            if let Some(resolved_exe) = resolve_claude_cmd_shim(&shim) {
                return Some(resolved_exe.to_string_lossy().to_string());
            }
            return Some(shim.to_string_lossy().to_string());
        }
    }

    which_claude.map(|p| p.to_string_lossy().to_string())
}

fn read_npmrc_prefix(home: &Path) -> Option<PathBuf> {
    let raw = std::fs::read_to_string(home.join(".npmrc")).ok()?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("prefix") {
                let val = v.trim().trim_matches('"').trim_matches('\'').trim();
                if !val.is_empty() {
                    return Some(PathBuf::from(val));
                }
            }
        }
    }
    None
}

/// Universally discover `claude.exe` (or pnpm/npm `.cmd` shim) from PATH, npm, pnpm,
/// nvm/volta/bun/scoop, native installer, and WinGet without any hardcoded personal paths.
pub fn find_claude_binary() -> Option<String> {
    let which_claude = which::which("claude.exe")
        .ok()
        .or_else(|| which::which("claude").ok());

    let mut roots: Vec<PathBuf> = Vec::new();
    for (k, v) in std::env::vars() {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if k.eq_ignore_ascii_case("NPM_CONFIG_PREFIX")
            || k.eq_ignore_ascii_case("PNPM_HOME")
            || k.eq_ignore_ascii_case("NVM_SYMLINK")
        {
            roots.push(PathBuf::from(trimmed));
        } else if k.eq_ignore_ascii_case("VOLTA_HOME") || k.eq_ignore_ascii_case("BUN_INSTALL") {
            roots.push(PathBuf::from(trimmed).join("bin"));
        } else if k.eq_ignore_ascii_case("SCOOP") {
            roots.push(PathBuf::from(trimmed).join("shims"));
        }
    }

    if let Some(home) = dirs::home_dir() {
        if let Some(npm_prefix) = read_npmrc_prefix(&home) {
            roots.push(npm_prefix);
        }
        roots.push(home.join(".local").join("bin"));
        roots.push(home.join(".claude").join("local"));
        roots.push(home.join(".volta").join("bin"));
        roots.push(home.join(".bun").join("bin"));
        roots.push(home.join("scoop").join("shims"));
        roots.push(home.join("AppData").join("Roaming").join("npm"));
        roots.push(home.join("AppData").join("Local").join("pnpm"));
        roots.push(
            home.join("AppData")
                .join("Local")
                .join("Programs")
                .join("claude-code"),
        );
        roots.push(
            home.join("AppData")
                .join("Local")
                .join("Microsoft")
                .join("WinGet")
                .join("Links"),
        );
    }
    if let Some(cfg_dir) = dirs::config_dir() {
        roots.push(cfg_dir.join("npm"));
    }
    let mut winget_pkgs: Option<PathBuf> = None;
    if let Some(local_dir) = dirs::data_local_dir() {
        roots.push(local_dir.join("pnpm"));
        roots.push(local_dir.join("Programs").join("claude-code"));
        roots.push(local_dir.join("Microsoft").join("WinGet").join("Links"));
        winget_pkgs = Some(local_dir.join("Microsoft").join("WinGet").join("Packages"));
    }

    discover_claude_binary_in(which_claude, &roots, winget_pkgs.as_deref())
}

/// Sanitized, non-secret result of running official `claude auth status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeAuthProbe {
    pub logged_in: bool,
    pub auth_method: String,
    pub plan_tier: String,
    pub api_provider: String,
    pub config_dir: String,
}

/// Parse JSON output emitted by `claude auth status`.
pub fn parse_claude_auth_status_json(raw: &str) -> Option<ClaudeAuthProbe> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    let val: Value = serde_json::from_str(&trimmed[start..=end]).ok()?;
    let obj = val.as_object()?;
    let logged_in = obj.get("loggedIn").and_then(Value::as_bool)?;
    let str_field = |k: &str| {
        obj.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    let plan_tier = {
        let p = str_field("planTier");
        if !p.is_empty() {
            p
        } else {
            str_field("subscriptionType")
        }
    };
    Some(ClaudeAuthProbe {
        logged_in,
        auth_method: str_field("authMethod"),
        plan_tier,
        api_provider: str_field("apiProvider"),
        config_dir: str_field("configDirectory"),
    })
}

/// Query official `claude auth status` without ever reading or copying OAuth tokens.
/// When `isolated_home` is `None`, inherits the user's real Claude environment (System Default).
pub fn probe_claude_auth_status(exe: &str, isolated_home: Option<&Path>) -> Option<ClaudeAuthProbe> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    sanitize_claude_env(&mut env);
    ensure_loopback_no_proxy(&mut env);
    if let Some(dir) = isolated_home {
        env.retain(|k, _| !k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
        env.insert(
            "CLAUDE_CONFIG_DIR".to_string(),
            dir.to_string_lossy().to_string(),
        );
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let res = run_process_in_job(RunProcessOptions {
        cmd: ProcessCommand::Argv(vec![
            exe.to_string(),
            "auth".to_string(),
            "status".to_string(),
        ]),
        cwd: &cwd,
        env: &env,
        stdin_text: None,
        timeout_sec: 5.0,
        log_path: None,
        cancel: None,
        on_stdout_line: None,
    })
    .ok()?;
    if res.timed_out {
        return None;
    }
    let joined = res.stdout_lines.join("\n");
    parse_claude_auth_status_json(&joined)
}

/// Classify a failed Claude turn into a typed `SessionErrorKind`.
pub fn classify_claude_error(
    error_msg: &str,
    stderr_text: &str,
    rate_limit_hint: Option<String>,
) -> SessionErrorKind {
    let combined = format!("{error_msg}\n{stderr_text}");
    let lower = combined.to_ascii_lowercase();

    if lower.contains("not logged in")
        || lower.contains("please run /login")
        || lower.contains("no_credential")
        || lower.contains("authentication_failed")
        || lower.contains("authentication_error")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("oauth token has expired")
        || lower.contains("login required")
    {
        return SessionErrorKind::AuthRequired;
    }
    if lower.contains("no conversation found with session id")
        || lower.contains("session not found")
        || lower.contains("could not find conversation")
    {
        return SessionErrorKind::SessionMissing;
    }
    if lower.contains("running in the background")
        || lower.contains("session is already in use")
        || lower.contains("already active")
    {
        return SessionErrorKind::SessionInUse;
    }
    if lower.contains("prompt is too long")
        || lower.contains("context_length")
        || lower.contains("context length")
        || lower.contains("maximum context")
        || lower.contains("input is too long")
    {
        return SessionErrorKind::ContextFull;
    }
    if lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("you've hit your")
        || lower.contains("hit your 5-hour limit")
        || lower.contains("hit your weekly limit")
        || lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("usage limit")
        || lower.contains("overloaded_error")
        || rate_limit_hint.is_some()
    {
        // An empty hint (rejected without a reset time) must not hide one in the error text.
        let hint = rate_limit_hint
            .filter(|h| !h.trim().is_empty())
            .or_else(|| extract_rate_limit_reset_hint(&combined));
        return SessionErrorKind::RateLimited { reset_hint: hint };
    }

    SessionErrorKind::Other
}

pub(crate) fn write_if_changed(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let needs_write = match std::fs::read_to_string(path) {
        Ok(existing) => existing != content,
        Err(_) => true,
    };
    if needs_write {
        atomic_write_file(path, content.as_bytes())?;
    }
    Ok(())
}

fn is_windows_store_python_stub(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path.components().any(|c| {
            c.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case("WindowsApps")
        })
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

pub(crate) fn find_non_stub_python() -> Option<PathBuf> {
    for bin in ["python3", "python"] {
        if let Ok(iter) = which::which_all(bin) {
            for cand in iter {
                if !is_windows_store_python_stub(&cand) {
                    return Some(cand);
                }
            }
        }
    }
    None
}

pub(crate) fn is_symlink_or_reparse(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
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

fn remove_dir_no_symlinks(dir: &Path) -> std::io::Result<()> {
    if is_symlink_or_reparse(dir) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to follow symlink or reparse point",
        ));
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if is_symlink_or_reparse(&p) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to traverse symlink inside {}", p.display()),
            ));
        }
        if p.is_dir() {
            remove_dir_no_symlinks(&p)?;
        } else {
            std::fs::remove_file(&p)?;
        }
    }
    std::fs::remove_dir(dir)
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Safely read a regular, non-symlink UTF-8 instruction file strictly contained within `root`,
/// rejecting symlinks/reparse points on every path segment, path escapes, and binary/NUL files.
fn read_safe_instruction_file(root: &Path, rel_parts: &[&str]) -> Option<(PathBuf, String)> {
    if !root.is_dir() || is_symlink_or_reparse(root) {
        return None;
    }
    let canon_root = strip_verbatim_prefix(std::fs::canonicalize(root).ok()?);
    let mut cur = root.to_path_buf();
    for (idx, part) in rel_parts.iter().enumerate() {
        if part.is_empty()
            || *part == "."
            || *part == ".."
            || part.contains(['/', '\\', '\0'])
        {
            return None;
        }
        cur = cur.join(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if is_symlink_or_reparse(&cur) {
            return None;
        }
        let is_last = idx + 1 == rel_parts.len();
        if is_last {
            if !meta.file_type().is_file() {
                return None;
            }
        } else if !meta.file_type().is_dir() {
            return None;
        }
    }
    let canon_file = strip_verbatim_prefix(std::fs::canonicalize(&cur).ok()?);
    if !canon_file.starts_with(&canon_root) {
        return None;
    }

    let file = std::fs::File::open(&canon_file).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_CLAUDE_PROJECT_INSTRUCTIONS_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.contains(&0u8) {
        return None;
    }
    let text = match std::str::from_utf8(&buf) {
        Ok(s) => s.to_string(),
        Err(e)
            if buf.len() > MAX_CLAUDE_PROJECT_INSTRUCTIONS_BYTES && e.error_len().is_none() =>
        {
            std::str::from_utf8(&buf[..e.valid_up_to()])
                .ok()?
                .to_string()
        }
        Err(_) => return None,
    };
    let cleaned = text.strip_prefix('\u{feff}').unwrap_or(&text).trim();
    if cleaned.is_empty() {
        None
    } else {
        Some((canon_file, cleaned.to_string()))
    }
}

/// Discover and safely read user-global (`~/.claude/CLAUDE.md`) and repo-level
/// (`CLAUDE.md`, `CLAUDE.local.md`, `.claude/CLAUDE.md`, sorted 1-level `.claude/rules/*.md`)
/// instruction files, returning a bounded (`<= 32 KiB`) `<parley-project-instructions>` section.
///
/// Rejects symlinks/reparse points, path escapes outside root, and binary/NUL-containing files.
pub fn load_claude_project_instructions(
    cwd: &Path,
    user_claude_dir: Option<&Path>,
) -> Option<String> {
    load_claude_project_instructions_excluding(cwd, user_claude_dir, None)
}

/// [`load_claude_project_instructions`] that also skips one file Claude Code already loads by
/// itself (`~/.claude/CLAUDE.md` under `--setting-sources user`), e.g. when the room folder is
/// the home directory and `<cwd>/.claude/CLAUDE.md` is that same file.
pub fn load_claude_project_instructions_excluding(
    cwd: &Path,
    user_claude_dir: Option<&Path>,
    already_loaded: Option<&Path>,
) -> Option<String> {
    const HEADER: &str = "<parley-project-instructions>\n";
    const FOOTER: &str = "\n</parley-project-instructions>";
    const TRUNC_NOTICE: &str =
        "\n\n[Truncated by Parley: project instructions exceeded 32 KiB limit]";

    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(canon) = already_loaded
        .and_then(|p| std::fs::canonicalize(p).ok())
        .map(strip_verbatim_prefix)
    {
        seen.insert(canon);
    }
    let mut sections: Vec<String> = Vec::new();

    let mut push_file = |root: &Path, parts: &[&str], label: &str| {
        if let Some((canon, content)) = read_safe_instruction_file(root, parts) {
            if seen.insert(canon) {
                sections.push(format!("## {label}\n{content}"));
            }
        }
    };

    if let Some(u_dir) = user_claude_dir {
        push_file(u_dir, &["CLAUDE.md"], "~/.claude/CLAUDE.md");
    }

    if cwd.is_dir() && !is_symlink_or_reparse(cwd) {
        push_file(cwd, &["CLAUDE.md"], "CLAUDE.md");
        push_file(cwd, &["CLAUDE.local.md"], "CLAUDE.local.md");
        push_file(cwd, &[".claude", "CLAUDE.md"], ".claude/CLAUDE.md");

        let dot_claude = cwd.join(".claude");
        let rules_dir = dot_claude.join("rules");
        if dot_claude.is_dir()
            && !is_symlink_or_reparse(&dot_claude)
            && rules_dir.is_dir()
            && !is_symlink_or_reparse(&rules_dir)
        {
            if let (Ok(canon_cwd), Ok(canon_rules)) = (
                std::fs::canonicalize(cwd).map(strip_verbatim_prefix),
                std::fs::canonicalize(&rules_dir).map(strip_verbatim_prefix),
            ) {
                if canon_rules.starts_with(&canon_cwd) {
                    if let Ok(entries) = std::fs::read_dir(&rules_dir) {
                        let mut rule_names: Vec<String> = Vec::new();
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if is_symlink_or_reparse(&path) {
                                continue;
                            }
                            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                                continue;
                            };
                            if !meta.file_type().is_file() {
                                continue;
                            }
                            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                                continue;
                            };
                            if name.to_ascii_lowercase().ends_with(".md") {
                                rule_names.push(name);
                            }
                        }
                        rule_names.sort();
                        for name in rule_names {
                            let label = format!(".claude/rules/{name}");
                            push_file(cwd, &[".claude", "rules", &name], &label);
                        }
                    }
                }
            }
        }
    }

    if sections.is_empty() {
        return None;
    }

    let joined = sections.join("\n\n");
    let max_body = MAX_CLAUDE_PROJECT_INSTRUCTIONS_BYTES - HEADER.len() - FOOTER.len();
    if joined.len() <= max_body {
        Some(format!("{HEADER}{joined}{FOOTER}"))
    } else {
        let max_trunc_body = max_body.saturating_sub(TRUNC_NOTICE.len());
        let prefix = truncate_utf8_bytes(&joined, max_trunc_body).trim_end();
        Some(format!("{HEADER}{prefix}{TRUNC_NOTICE}{FOOTER}"))
    }
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub(crate) fn build_combined_system_prompt(
    cfg: &ParleyConfig,
    req: &TurnRequest,
    inherit_native_mcp_skills: bool,
    user_claude_dir: Option<&Path>,
) -> Option<String> {
    let base_sp = req
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let project_instructions = if cfg.claude_load_project_instructions && !req.disable_all_tools {
        // With `--setting-sources user` Claude Code loads `~/.claude/CLAUDE.md` itself; injecting
        // it again would send it twice. Repo-level files are not loaded by that source, so
        // Parley keeps injecting those.
        let effective_user_dir = if !cfg.isolate_claude_home && !inherit_native_mcp_skills {
            user_claude_dir
        } else {
            None
        };
        // Under the user source Claude Code loads ~/.claude/CLAUDE.md itself; never inject it
        // again, even when the room folder resolves to that same file.
        let natively_loaded = if inherit_native_mcp_skills {
            user_claude_dir.map(|d| d.join("CLAUDE.md"))
        } else {
            None
        };
        load_claude_project_instructions_excluding(
            &req.cwd,
            effective_user_dir,
            natively_loaded.as_deref(),
        )
    } else {
        None
    };
    // Only inject ambient `<parley-project-skills>` on fresh Turn 1 (`req.session_id.is_empty()`)
    // when the caller did not already freeze it into `base_sp`. Resumed turns must never mutate
    // `--append-system-prompt` mid-session (protects Anthropic prompt cache & warm PTY reuse).
    let project_skills_catalog = if !req.disable_all_tools
        && req.session_id.is_empty()
        && !base_sp.is_some_and(|s| s.contains("<parley-project-skills>"))
    {
        crate::skills::SkillRegistry::new().build_project_skills_catalog_for_repo(&req.cwd)
    } else {
        None
    };

    let mut parts: Vec<String> = Vec::with_capacity(3);
    if let Some(sp) = base_sp {
        parts.push(sp.to_string());
    }
    if let Some(pi) = project_instructions {
        parts.push(pi);
    }
    if let Some(ps) = project_skills_catalog {
        parts.push(ps);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

pub struct ClaudeRunner {
    config: Arc<RwLock<ParleyConfig>>,
    pty_pool: ClaudePtyPool,
}

impl ClaudeRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            pty_pool: ClaudePtyPool::new(),
        }
    }

    pub fn with_shared_config(config: Arc<RwLock<ParleyConfig>>) -> Self {
        Self {
            config,
            pty_pool: ClaudePtyPool::new(),
        }
    }

    /// Construct a `ClaudeRunner` with custom interactive PTY pool options (e.g. offline mock
    /// binary or shortened timeouts in tests).
    pub fn with_pty_options(config: ParleyConfig, pty_options: ClaudePtyPoolOptions) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            pty_pool: ClaudePtyPool::with_options(pty_options),
        }
    }

    /// Construct a `ClaudeRunner` sharing a live config lock with custom interactive PTY options.
    pub fn with_shared_config_and_pty_options(
        config: Arc<RwLock<ParleyConfig>>,
        pty_options: ClaudePtyPoolOptions,
    ) -> Self {
        Self {
            config,
            pty_pool: ClaudePtyPool::with_options(pty_options),
        }
    }

    /// Read-only snapshots of all live interactive Claude PTY sessions for Parley's terminal drawer.
    pub fn active_pty_snapshots(&self) -> Vec<ClaudePtySnapshot> {
        self.pty_pool.active_snapshots()
    }

    /// Read-only snapshot for one live interactive Claude PTY session, if active.
    pub fn pty_snapshot_for_session(&self, session_id: &str) -> Option<ClaudePtySnapshot> {
        self.pty_pool.snapshot_for_session(session_id)
    }

    /// Gracefully close one live interactive Claude PTY session (if present in the pool).
    pub fn close_pty_session(&self, session_id: &str) {
        self.pty_pool.close_session(session_id);
    }

    /// Gracefully shut down all live interactive Claude PTY sessions in the pool.
    pub fn shutdown_all_pty(&self) {
        self.pty_pool.shutdown_all();
    }

    /// Synchronously bump PTY pool generation and retire/detach older sessions without blocking,
    /// spawning a detached thread only to close returned idle sessions.
    pub fn shutdown_all_pty_nonblocking(&self) {
        let to_close = self.pty_pool.begin_shutdown_all();
        if to_close.is_empty() {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("parley-claude-pty-shutdown".to_string())
            .spawn(move || {
                for sess in to_close {
                    sess.close_gracefully(std::time::Duration::from_millis(
                        crate::runners::claude_pty::GRACEFUL_EXIT_WAIT_MS,
                    ));
                }
            });
    }

    fn cfg(&self) -> ParleyConfig {
        self.config.read().expect("claude config lock").clone()
    }

    pub(crate) fn ensure_empty_mcp(&self) -> Result<PathBuf> {
        let p = self.cfg().schemas_dir().join("empty_mcp.json");
        write_if_changed(&p, "{\"mcpServers\":{}}\n")?;
        Ok(p)
    }

    fn ensure_guard_cmd(&self, base_name: &str, js: &str, py: &str, ps1: &str) -> Result<String> {
        let hooks_dir = self.cfg().hooks_dir();
        std::fs::create_dir_all(&hooks_dir)?;

        let guard_cmd = if which::which("node").is_ok() {
            let script = hooks_dir.join(format!("{base_name}.js"));
            write_if_changed(&script, js)?;
            format!("node \"{}\"", to_posix_string(&normalize_path(&script)))
        } else if let Some(py_bin) = find_non_stub_python() {
            let script = hooks_dir.join(format!("{base_name}.py"));
            write_if_changed(&script, py)?;
            format!(
                "\"{}\" \"{}\"",
                to_posix_string(&normalize_path(&py_bin)),
                to_posix_string(&normalize_path(&script))
            )
        } else {
            let script = hooks_dir.join(format!("{base_name}.ps1"));
            write_if_changed(&script, ps1)?;
            format!(
                "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"",
                to_posix_string(&normalize_path(&script))
            )
        };
        Ok(guard_cmd)
    }

    fn ensure_readonly_guard_cmd(&self) -> Result<String> {
        self.ensure_guard_cmd(
            "claude-readonly-guard",
            &readonly_guard_js(),
            &readonly_guard_py(),
            &readonly_guard_ps1(),
        )
    }

    fn ensure_write_safe_guard_cmd(&self) -> Result<String> {
        self.ensure_guard_cmd(
            "claude-write-safe-guard",
            WRITE_SAFE_GUARD_JS,
            WRITE_SAFE_GUARD_PY,
            WRITE_SAFE_GUARD_PS1,
        )
    }

    /// Materialize Parley's read-only `PreToolUse` hook script and `--settings` JSON file
    /// under `<PARLEY_HOME>/hooks/`. Because read-only enforcement happens in `PreToolUse`
    /// rather than by toggling `--tools` / `--disallowedTools`, Claude's tool schema stays
    /// identical across Read <-> Write turns and preserves Anthropic prompt-cache warmth.
    pub fn ensure_readonly_hook_settings(&self) -> Result<PathBuf> {
        let _guard = readonly_hook_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hooks_dir = self.cfg().hooks_dir();
        let guard_cmd = self.ensure_readonly_guard_cmd()?;

        let settings = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": READONLY_GUARD_MATCHER,
                        "hooks": [
                            {
                                "type": "command",
                                "command": guard_cmd,
                                "timeout": 10
                            }
                        ]
                    }
                ]
            }
        });
        let settings_path = hooks_dir.join("claude-readonly-settings.json");
        let serialized = format!("{}\n", serde_json::to_string_pretty(&settings)?);
        write_if_changed(&settings_path, &serialized)?;
        Ok(settings_path)
    }

    fn resolve_hook_spec(&self, mode: ClaudeHookMode) -> Result<Option<(&'static str, String)>> {
        match mode {
            ClaudeHookMode::Off => Ok(None),
            ClaudeHookMode::ReadOnly => Ok(Some((
                READONLY_GUARD_MATCHER,
                self.ensure_readonly_guard_cmd()?,
            ))),
            ClaudeHookMode::WriteSafeAllow => Ok(Some((
                "Bash|PowerShell",
                self.ensure_write_safe_guard_cmd()?,
            ))),
            ClaudeHookMode::NoShell => Ok(Some((
                "Bash|PowerShell",
                self.ensure_guard_cmd(
                    "claude-no-shell-guard",
                    NO_SHELL_GUARD_JS,
                    NO_SHELL_GUARD_PY,
                    NO_SHELL_GUARD_PS1,
                )?,
            ))),
        }
    }

    /// Materialize Parley's managed runtime `--settings` file for System Default turns
    /// (used together with `--setting-sources ""`), carrying safe user `env`/provider keys
    /// while stripping user hooks/plugins and optionally attaching Parley's `PreToolUse` guard.
    pub fn ensure_runtime_settings(&self, mode: ClaudeHookMode) -> Result<PathBuf> {
        let _guard = readonly_hook_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cfg = self.cfg();
        let hooks_dir = cfg.hooks_dir();
        let hook_spec = self.resolve_hook_spec(mode)?;
        let filename = match mode {
            ClaudeHookMode::Off => "claude-runtime-settings.json",
            ClaudeHookMode::ReadOnly => "claude-runtime-settings-ro.json",
            ClaudeHookMode::WriteSafeAllow => "claude-runtime-settings-ws.json",
            ClaudeHookMode::NoShell => "claude-runtime-settings-ns.json",
        };
        let dest = hooks_dir.join(filename);
        let statusline_cmd = ensure_claude_statusline_script(&cfg.parley_home).ok();
        let _ = write_claude_runtime_settings_full(
            &dest,
            &cfg.claude_home(),
            None,
            hook_spec.as_ref().map(|(m, c)| (*m, c.as_str())),
            cfg.claude_inherit_user_mcp_and_skills,
            ClaudeManagedSettingsExtras {
                status_line_command: statusline_cmd.as_deref(),
                stop_hook_command: None,
                ..Default::default()
            },
        )?;
        Ok(dest)
    }

    /// Materialize Parley's managed runtime `--settings` file for isolated Claude home turns
    /// (paired with `--setting-sources ""`), carrying the synced `env`/provider settings from
    /// `<claude_home>/settings.json` while preventing untrusted repository `.claude/settings.json`
    /// hooks from executing, and optionally attaching Parley's `PreToolUse` guard.
    pub fn ensure_isolated_runtime_settings(&self, mode: ClaudeHookMode) -> Result<PathBuf> {
        let _guard = readonly_hook_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cfg = self.cfg();
        let hooks_dir = cfg.hooks_dir();
        let hook_spec = self.resolve_hook_spec(mode)?;
        let filename = match mode {
            ClaudeHookMode::Off => "claude-isolated-settings.json",
            ClaudeHookMode::ReadOnly => "claude-isolated-settings-ro.json",
            ClaudeHookMode::WriteSafeAllow => "claude-isolated-settings-ws.json",
            ClaudeHookMode::NoShell => "claude-isolated-settings-ns.json",
        };
        let dest = hooks_dir.join(filename);
        let isolated_src = cfg.claude_home().join("settings.json");
        let statusline_cmd = ensure_claude_statusline_script(&cfg.parley_home).ok();
        let _ = write_claude_runtime_settings_full(
            &dest,
            &cfg.claude_home(),
            Some(&isolated_src),
            hook_spec.as_ref().map(|(m, c)| (*m, c.as_str())),
            false,
            ClaudeManagedSettingsExtras {
                status_line_command: statusline_cmd.as_deref(),
                stop_hook_command: None,
                ..Default::default()
            },
        )?;
        Ok(dest)
    }

    pub fn build_argv(&self, req: &TurnRequest, assigned_session_id: &str) -> Result<Vec<String>> {
        self.build_argv_with_managed_mcp_path(
            req,
            assigned_session_id,
            Path::new(DEFAULT_MANAGED_MCP_CONFIG),
        )
    }

    /// Build Claude CLI argv with an injectable `managed_mcp_path` (for deterministic testing
    /// of `--strict-mcp-config` gating).
    pub fn build_argv_with_managed_mcp_path(
        &self,
        req: &TurnRequest,
        assigned_session_id: &str,
        managed_mcp_path: &Path,
    ) -> Result<Vec<String>> {
        let exe = find_claude_binary().ok_or_else(|| {
            ParleyError::Runner("Claude Code CLI (`claude.exe`) not found on PATH.".to_string())
        })?;
        self.build_argv_for_binary(exe, req, assigned_session_id, managed_mcp_path)
    }

    /// Build Claude CLI argv for a specific binary path (also used in unit tests when
    /// `claude.exe` is absent or mocked).
    pub fn build_argv_for_binary(
        &self,
        exe: String,
        req: &TurnRequest,
        assigned_session_id: &str,
        managed_mcp_path: &Path,
    ) -> Result<Vec<String>> {
        let cfg = self.cfg();
        let user_claude_dir = if !cfg.isolate_claude_home {
            resolve_source_claude_dir(&cfg.claude_home())
        } else {
            None
        };
        self.build_argv_for_binary_with_user_claude_dir(
            exe,
            req,
            assigned_session_id,
            managed_mcp_path,
            user_claude_dir.as_deref(),
        )
    }

    /// Testable variant of [`Self::build_argv_for_binary`] with an injectable `user_claude_dir`
    /// so tests can deterministically exercise `~/.claude/CLAUDE.md` loading without depending on
    /// the host machine's real home directory.
    pub fn build_argv_for_binary_with_user_claude_dir(
        &self,
        exe: String,
        req: &TurnRequest,
        assigned_session_id: &str,
        managed_mcp_path: &Path,
        user_claude_dir: Option<&Path>,
    ) -> Result<Vec<String>> {
        let cfg = self.cfg();
        let inherit_native_mcp_skills = cfg.claude_inherit_user_mcp_and_skills
            && !req.disable_all_tools
            && !cfg.isolate_claude_home;
        let hook_mode = if req.disable_all_tools {
            ClaudeHookMode::Off
        } else if req.readonly {
            ClaudeHookMode::ReadOnly
        } else {
            match cfg.claude_write_permission {
                ClaudeWritePermission::SafeWrite => ClaudeHookMode::WriteSafeAllow,
                ClaudeWritePermission::EditsOnly => ClaudeHookMode::NoShell,
                ClaudeWritePermission::FullAccess => ClaudeHookMode::Off,
            }
        };
        let has_managed_hooks = hook_mode != ClaudeHookMode::Off;
        let user_hooks_disabled = user_settings_disables_all_hooks(user_claude_dir);
        // When user settings explicitly set `disableAllHooks: true` and Parley attaches managed
        // hooks (which force `disableAllHooks: false`), drop `"user"` from `--setting-sources`
        // so Parley never silently re-enables user-disabled hooks.
        let use_user_setting_source =
            inherit_native_mcp_skills && !(has_managed_hooks && user_hooks_disabled);

        let mut argv = vec![
            exe,
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ];

        if !inherit_native_mcp_skills {
            let empty_mcp = self.ensure_empty_mcp()?;
            argv.push("--mcp-config".to_string());
            argv.push(empty_mcp.to_string_lossy().to_string());
            if should_use_strict_mcp_config(managed_mcp_path) {
                argv.push("--strict-mcp-config".to_string());
            }
            argv.push("--disable-slash-commands".to_string());
        }

        argv.push("--exclude-dynamic-system-prompt-sections".to_string());

        if req.stream_partial_text {
            argv.push("--include-partial-messages".to_string());
        }

        let combined_sp =
            build_combined_system_prompt(&cfg, req, use_user_setting_source, user_claude_dir);

        let mut staged_guard = TempFileGuard(None);
        if let Some(sp) = combined_sp {
            let needs_file = (is_cmd_shim(Path::new(&argv[0])) && sp.contains(['\n', '\r']))
                || sp.len() > MAX_INLINE_SYSTEM_PROMPT_BYTES;
            if needs_file {
                // Stage multiline prompts on `.cmd`/`.bat` shims (CVE-2024-24576) and long
                // prompts (> 4 KiB) in a spill file via `--append-system-prompt-file`.
                let spills_dir = cfg.spills_dir();
                std::fs::create_dir_all(&spills_dir)?;
                let sp_file = spills_dir
                    .join(format!("claude_sysprompt_{}.txt", Uuid::new_v4().simple()));
                atomic_write_file(&sp_file, sp.as_bytes())?;
                staged_guard.0 = Some(sp_file.clone());
                argv.push("--append-system-prompt-file".to_string());
                argv.push(sp_file.to_string_lossy().to_string());
            } else {
                argv.push("--append-system-prompt".to_string());
                argv.push(sp);
            }
        }

        if req.is_ephemeral() {
            argv.push("--no-session-persistence".to_string());
        } else if !req.session_id.is_empty() {
            argv.push("-r".to_string());
            argv.push(req.session_id.clone());
        } else {
            argv.push("--session-id".to_string());
            argv.push(assigned_session_id.to_string());
        }

        if !req.disable_all_tools {
            let extra_headless = if cfg.claude_write_permission != ClaudeWritePermission::FullAccess
            {
                req.extra_headless_read_dirs.as_slice()
            } else {
                &[]
            };
            for dir in crate::runners::dedup_normalized_dirs(
                req.add_dirs.iter().chain(extra_headless.iter()),
            ) {
                argv.push("--add-dir".to_string());
                argv.push(dir.to_string_lossy().to_string());
            }
        }

        let isolate = cfg.isolate_claude_home;

        // Never load the `project` / `local` sources, so untrusted repositories can never execute
        // `.claude/settings.json` / `.claude/settings.local.json` hooks. When the user chose to
        // inherit their own Claude Code setup (and hasn't disabled all hooks while Parley attaches
        // managed hooks), load the `user` source: that brings their MCP servers, skills, plugins
        // and `~/.claude/CLAUDE.md`, exactly as a native launch does. Isolated homes, tool-less
        // turns, and `disableAllHooks: true` + managed-hook turns keep `""`. Parley's runtime
        // settings and guards still arrive via `--settings`.
        argv.push("--setting-sources".to_string());
        argv.push(if use_user_setting_source {
            "user".to_string()
        } else {
            String::new()
        });
        let runtime_settings = if isolate {
            self.ensure_isolated_runtime_settings(hook_mode)?
        } else {
            self.ensure_runtime_settings(hook_mode)?
        };
        argv.push("--settings".to_string());
        argv.push(runtime_settings.to_string_lossy().to_string());

        if req.disable_all_tools {
            // Pure-chat room: permanently zero tools; never toggles to write mode.
            argv.extend([
                "--tools".to_string(),
                String::new(),
                "--permission-prompts".to_string(),
                "none".to_string(),
            ]);
        } else if req.readonly {
            // Repo-bound read-only turn: keep tool definitions IDENTICAL across read-only and
            // write turns to preserve Anthropic prompt cache! Enforce read-only via PreToolUse hook.
            match cfg.claude_write_permission {
                ClaudeWritePermission::FullAccess => {
                    // Under FullAccess, bypass permission prompts so Claude can read external
                    // reference folders and run WebSearch during parallel discussion while
                    // `ClaudeHookMode::ReadOnly` strictly blocks edits and mutating shell commands.
                    argv.push("--dangerously-skip-permissions".to_string());
                }
                ClaudeWritePermission::SafeWrite | ClaudeWritePermission::EditsOnly => {
                    argv.extend([
                        "--permission-mode".to_string(),
                        "acceptEdits".to_string(),
                        "--allowedTools".to_string(),
                        "Read,Glob,Grep,WebSearch,WebFetch".to_string(),
                        "--disallowedTools".to_string(),
                        "Bash(git push:*)".to_string(),
                        "--permission-prompts".to_string(),
                        "none".to_string(),
                    ]);
                }
            }
        } else {
            match cfg.claude_write_permission {
                ClaudeWritePermission::SafeWrite | ClaudeWritePermission::EditsOnly => {
                    argv.extend([
                        "--permission-mode".to_string(),
                        "acceptEdits".to_string(),
                        "--allowedTools".to_string(),
                        "Read,Glob,Grep,WebSearch,WebFetch".to_string(),
                        "--disallowedTools".to_string(),
                        "Bash(git push:*)".to_string(),
                        "--permission-prompts".to_string(),
                        "none".to_string(),
                    ]);
                }
                ClaudeWritePermission::FullAccess => {
                    argv.push("--dangerously-skip-permissions".to_string());
                }
            }
        }

        if cfg.claude_autocompact_tokens >= 100_000 {
            argv.push("--autocompact".to_string());
            argv.push(cfg.claude_autocompact_tokens.clamp(100_000, 1_000_000).to_string());
        }

        if !req.model.is_empty() {
            argv.push("--model".to_string());
            argv.push(req.model.clone());
        }
        if !req.effort.is_empty() {
            argv.push("--effort".to_string());
            argv.push(req.effort.clone());
        }
        if let Some(schema) = &req.schema {
            argv.push("--json-schema".to_string());
            argv.push(serde_json::to_string(schema)?);
        }

        staged_guard.disarm();
        Ok(argv)
    }

    pub fn parse_stream_json(proc_res: &ProcessResult, fallback_session_id: &str) -> TurnResult {
        let mut observed_session_id: Option<String> = None;
        let mut result_text = String::new();
        let mut assistant_texts: Vec<String> = Vec::new();
        let mut structured: Option<Value> = None;
        let mut input_tokens: i64 = 0;
        let mut cache_read_tokens: i64 = 0;
        let mut output_tokens: i64 = 0;
        let mut cache_creation_tokens: Option<u64> = None;
        let mut last_assistant_context_tokens: Option<u64> = None;
        let mut last_assistant_cache_creation: Option<u64> = None;
        let mut subagent_usage: HashMap<String, (u64, u64, u64, u64)> = HashMap::new();
        let mut subagent_anon_seq: usize = 0;
        let mut rate_limit_hint: Option<String> = None;
        let mut quota: Option<QuotaObservation> = None;
        let mut message_ids: HashSet<String> = HashSet::new();
        let mut session_cost_usd: Option<f64> = None;
        let mut api_error_code = String::new();
        let mut error_msg = String::new();
        let mut is_error_event = false;

        for line in &proc_res.stdout_lines {
            let s = line.trim();
            if !s.starts_with('{') {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(s) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };

            if let Some(sid) = obj.get("session_id").and_then(Value::as_str) {
                if !sid.is_empty() {
                    observed_session_id = Some(sid.to_string());
                }
            }

            let is_sidechain = obj.get("isSidechain").and_then(Value::as_bool) == Some(true)
                || obj
                    .get("parent_tool_use_id")
                    .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()));

            match obj.get("type").and_then(Value::as_str) {
                Some("assistant") => {
                    if !is_sidechain {
                        if let Some(ae) = obj
                            .get("api_error")
                            .or_else(|| obj.get("error"))
                            .and_then(Value::as_str)
                        {
                            if !ae.is_empty() && api_error_code.is_empty() {
                                api_error_code = ae.to_string();
                            }
                        }
                    }
                    if let Some(msg) = obj.get("message").and_then(Value::as_object) {
                        let synthetic =
                            msg.get("model").and_then(Value::as_str) == Some("<synthetic>");
                        let msg_id = msg.get("id").and_then(Value::as_str).unwrap_or("");
                        if !msg_id.is_empty() && !synthetic {
                            message_ids.insert(msg_id.to_string());
                        }
                        if is_sidechain {
                            // Accumulate subagent usage separately without polluting parent
                            // `assistant_texts` or `last_assistant_context_tokens`.
                            if let Some(usage) = msg
                                .get("usage")
                                .and_then(Value::as_object)
                                .filter(|_| !synthetic)
                            {
                                let inp = usage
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
                                let out = usage
                                    .get("output_tokens")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(0);
                                if inp + cc + cr + out > 0 {
                                    let parent_tu = obj
                                        .get("parent_tool_use_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("sidechain");
                                    let key = if !msg_id.is_empty() {
                                        format!("{parent_tu}:{msg_id}")
                                    } else {
                                        subagent_anon_seq += 1;
                                        format!("{parent_tu}:anon:{subagent_anon_seq}")
                                    };
                                    let entry = subagent_usage.entry(key).or_insert((0, 0, 0, 0));
                                    entry.0 = entry.0.max(inp);
                                    entry.1 = entry.1.max(cc);
                                    entry.2 = entry.2.max(cr);
                                    entry.3 = entry.3.max(out);
                                }
                            }
                            continue;
                        }
                        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                            for b in blocks {
                                if b.get("type").and_then(Value::as_str) == Some("text") {
                                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            assistant_texts.push(t.to_string());
                                        }
                                    }
                                }
                            }
                        }
                        // `<synthetic>` messages (e.g. the rate-limit notice) carry all-zero usage;
                        // they must not overwrite the real context of the last model request.
                        if let Some(usage) = msg
                            .get("usage")
                            .and_then(Value::as_object)
                            .filter(|_| !synthetic)
                        {
                            let inp = usage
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
                            if inp + cc + cr > 0 {
                                last_assistant_context_tokens = Some(inp + cc + cr);
                                last_assistant_cache_creation = Some(cc);
                            }
                        }
                    }
                }
                Some("stream_event") => {
                    if let Some(ev) = obj.get("event").and_then(Value::as_object) {
                        if ev.get("type").and_then(Value::as_str) == Some("message_start") {
                            // Counts requests that were cut off before any full assistant event.
                            if let Some(id) =
                                ev.get("message").and_then(|m| m.get("id")).and_then(Value::as_str)
                            {
                                message_ids.insert(id.to_string());
                            }
                            if !is_sidechain {
                                if let Some(usage) = ev
                                    .get("message")
                                    .and_then(|m| m.get("usage"))
                                    .and_then(Value::as_object)
                                {
                                    let inp = usage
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
                                    if inp + cc + cr > 0 {
                                        last_assistant_context_tokens = Some(inp + cc + cr);
                                        last_assistant_cache_creation = Some(cc);
                                    }
                                }
                            }
                        }
                    }
                }
                Some("rate_limit_event") => {
                    if let Some(info) = obj
                        .get("rate_limit_info")
                        .or_else(|| obj.get("info"))
                        .and_then(Value::as_object)
                    {
                        let hint = info
                            .get("resetsAt")
                            .or_else(|| info.get("resets_at"))
                            .or_else(|| info.get("reset_after"))
                            .and_then(|v| {
                                v.as_str()
                                    .map(str::to_string)
                                    .or_else(|| v.as_u64().map(|n| n.to_string()))
                            });
                        // Subscription accounts get a rate_limit_event (with `resetsAt`) on normal
                        // turns too ("allowed" / "allowed_warning"). Only a rejected request is a
                        // rate limit; treating every event as one mislabelled later timeouts and
                        // network errors as "rate limit reached".
                        let is_rejected = |o: Option<&Value>| {
                            o.and_then(|o| o.get("status")).and_then(Value::as_str)
                                == Some("rejected")
                        };
                        let windows = info.get("unifiedWindows").and_then(Value::as_object);
                        let top_rejected =
                            info.get("status").and_then(Value::as_str) == Some("rejected");
                        let rejected = top_rejected
                            || windows.is_some_and(|w| w.values().any(|v| is_rejected(Some(v))));
                        if rejected {
                            // The reset time may sit only inside the rejected window.
                            let window_reset = windows.and_then(|w| {
                                w.values()
                                    .filter(|v| is_rejected(Some(v)))
                                    .find_map(|v| v.get("resetsAt"))
                                    .and_then(|v| {
                                        v.as_str()
                                            .map(str::to_string)
                                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                                    })
                            });
                            // When only a nested window is rejected, the top-level reset time is
                            // the allowed window's: take the rejected window's instead.
                            let best = if top_rejected {
                                hint.or(window_reset)
                            } else {
                                window_reset.or(hint)
                            };
                            rate_limit_hint = Some(best.unwrap_or_default());
                        }
                        if let Some((util, resets_at)) = five_hour_utilization(info) {
                            let q = quota.get_or_insert(QuotaObservation {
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
                }
                Some("result") => {
                    if obj.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                        is_error_event = true;
                    }
                    if let Some(c) = obj.get("total_cost_usd").and_then(Value::as_f64) {
                        session_cost_usd = Some(c);
                    }
                    if let Some(ae) = obj.get("api_error").and_then(Value::as_str) {
                        if !ae.is_empty() {
                            api_error_code = ae.to_string();
                        }
                    }
                    if let Some(so) = obj.get("structured_output") {
                        if so.is_object() {
                            structured = Some(so.clone());
                        }
                    }
                    if let Some(res_val) = obj.get("result") {
                        if let Some(s) = res_val.as_str() {
                            if !s.is_empty() {
                                result_text = s.to_string();
                            }
                        } else if res_val.is_object() {
                            if structured.is_none() {
                                structured = Some(res_val.clone());
                            }
                            result_text = serde_json::to_string(res_val).unwrap_or_default();
                        }
                    }
                    if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                        let raw_input = usage
                            .get("input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0);
                        let cc_raw = usage
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64);
                        // Cache-creation tokens are uncached prompt misses billed separately from
                        // `input_tokens`; include them in uncached `input_tokens` so total input
                        // and prompt-cache hit ratio reflect reality instead of reporting ~100%.
                        input_tokens = raw_input + cc_raw.unwrap_or(0) as i64;
                        cache_read_tokens = usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0);
                        output_tokens = usage
                            .get("output_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0)
                            .max(0);
                        if let Some(cc) = cc_raw {
                            cache_creation_tokens = Some(cc);
                        }
                    }
                    if let Some(err) = obj.get("error").and_then(Value::as_str) {
                        if !err.is_empty() {
                            error_msg = err.to_string();
                        }
                    } else if let Some(errs) = obj.get("errors").and_then(Value::as_array) {
                        let joined: Vec<&str> = errs.iter().filter_map(Value::as_str).collect();
                        if !joined.is_empty() {
                            error_msg = joined.join("; ");
                        }
                    } else if is_error_event && !result_text.is_empty() {
                        error_msg = result_text.clone();
                    }
                }
                _ => {}
            }
        }

        let mut raw_text = if !result_text.is_empty() {
            result_text
        } else {
            assistant_texts.join("\n").trim().to_string()
        };

        if structured.is_none() && !raw_text.is_empty() && !is_error_event {
            structured = extract_json_fallback(&raw_text);
        }

        if proc_res.cancelled && error_msg.is_empty() {
            error_msg = "Cancelled".to_string();
        } else if proc_res.timed_out && error_msg.is_empty() {
            error_msg = format_turn_timeout_error(
                "Claude",
                proc_res.duration_sec,
                proc_res.timed_out_idle,
                None,
            );
        } else if proc_res.exit_code != 0 && error_msg.is_empty() {
            let trimmed: String = proc_res.stderr_text.trim().chars().take(500).collect();
            error_msg = if !trimmed.is_empty() {
                trimmed
            } else {
                format!("Claude exited with code {}", proc_res.exit_code)
            };
        }

        let ok = proc_res.exit_code == 0
            && !proc_res.timed_out
            && !proc_res.cancelled
            && !is_error_event;

        if !ok && is_error_event && !error_msg.is_empty() && raw_text.trim() == error_msg.trim() {
            // Avoid rendering synthetic CLI errors (e.g. "Not logged in · Please run /login")
            // twice in chat UI (once as reply text and again in the error callout).
            raw_text.clear();
        }

        let classify_input = if api_error_code.is_empty() {
            error_msg.clone()
        } else {
            format!("{error_msg}\n{api_error_code}")
        };
        let session_error_kind = if ok {
            None
        } else {
            Some(classify_claude_error(
                &classify_input,
                &proc_res.stderr_text,
                rate_limit_hint,
            ))
        };

        // CRITICAL: Never return a dead fallback_session_id when resume fails with SessionMissing
        // or AuthRequired, or when a Turn-1 startup error occurs before any real reply succeeded.
        let session_id = if matches!(
            session_error_kind,
            Some(SessionErrorKind::SessionMissing | SessionErrorKind::AuthRequired)
        ) {
            String::new()
        } else if !ok && fallback_session_id.is_empty() {
            String::new()
        } else if let Some(obs) = observed_session_id {
            obs
        } else if ok {
            fallback_session_id.to_string()
        } else {
            String::new()
        };

        // Compute parent context fallback BEFORE folding in subagent usage; `input_tokens`
        // already includes `cache_creation_tokens`, so NEVER add `cache_creation_tokens` again.
        let last_turn_context_tokens = last_assistant_context_tokens.or_else(|| {
            let sum = input_tokens.max(0) as u64 + cache_read_tokens.max(0) as u64;
            if sum > 0 {
                Some(sum)
            } else {
                None
            }
        });

        let mut cache_creation_tokens = cache_creation_tokens.or(last_assistant_cache_creation);
        if !subagent_usage.is_empty() {
            let mut sub_raw_in: u64 = 0;
            let mut sub_cc: u64 = 0;
            let mut sub_cr: u64 = 0;
            let mut sub_out: u64 = 0;
            for (inp, cc, cr, out) in subagent_usage.values() {
                sub_raw_in = sub_raw_in.saturating_add(*inp);
                sub_cc = sub_cc.saturating_add(*cc);
                sub_cr = sub_cr.saturating_add(*cr);
                sub_out = sub_out.saturating_add(*out);
            }
            input_tokens = input_tokens.saturating_add(
                sub_raw_in.saturating_add(sub_cc).min(i64::MAX as u64) as i64,
            );
            cache_read_tokens =
                cache_read_tokens.saturating_add(sub_cr.min(i64::MAX as u64) as i64);
            output_tokens = output_tokens.saturating_add(sub_out.min(i64::MAX as u64) as i64);
            if sub_cc > 0 {
                cache_creation_tokens =
                    Some(cache_creation_tokens.unwrap_or(0).saturating_add(sub_cc));
            }
        }

        TurnResult {
            ok,
            exit_code: proc_res.exit_code,
            timed_out: proc_res.timed_out,
            timed_out_idle: proc_res.timed_out_idle,
            session_id,
            raw_text,
            structured,
            input_tokens,
            cache_read_tokens,
            output_tokens,
            duration_sec: proc_res.duration_sec,
            error: error_msg,
            session_error_kind,
            last_turn_context_tokens,
            cache_creation_tokens,
            quota,
            api_calls: (!message_ids.is_empty()).then(|| message_ids.len() as u32),
            session_cost_usd,
        }
    }

    /// Point `--settings` at a copy of the chosen runtime settings with `disableAllHooks: true`
    /// (verified on 2.1.346 to stop hooks; flag settings outrank the user source).
    fn use_hookless_settings(&self, argv: &mut [String]) -> Result<()> {
        let Some(pos) = argv.iter().position(|a| a == "--settings") else {
            return Ok(());
        };
        let Some(src) = argv.get(pos + 1).cloned() else {
            return Ok(());
        };
        // Same lock as the runtime-settings writers: concurrent compactions must neither read a
        // half-written source nor interleave writes of the compact copy.
        let _guard = readonly_hook_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A source that can't be read must fail the compaction, not silently drop the user's
        // env / provider settings (ANTHROPIC_BASE_URL, apiKeyHelper...).
        let raw = std::fs::read_to_string(&src)?;
        let mut obj = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}'))?
            .as_object()
            .cloned()
            .ok_or_else(|| ParleyError::Runner(format!("{src} is not a JSON object")))?;
        obj.insert("disableAllHooks".to_string(), Value::Bool(true));
        obj.remove("hooks");
        obj.remove("statusLine");
        let dest = self.cfg().hooks_dir().join(if self.cfg().isolate_claude_home {
            "claude-compact-settings-isolated.json"
        } else {
            "claude-compact-settings.json"
        });
        write_if_changed(
            &dest,
            &format!("{}\n", serde_json::to_string_pretty(&Value::Object(obj))?),
        )?;
        argv[pos + 1] = dest.to_string_lossy().to_string();
        Ok(())
    }

    /// Environment for a Claude child process (seat env, host-session scrubbing, isolated home).
    fn child_env(&self, cfg: &ParleyConfig, req: &TurnRequest) -> Result<HashMap<String, String>> {
        let mut env = build_seat_env(&cfg.hooks_dir(), self.vendor().as_str(), req.port, None)?;
        sanitize_claude_env(&mut env);
        apply_claude_extra_allowed_cmds_env(&mut env, req, cfg.claude_write_permission);
        env.insert(
            "PARLEY_CLAUDE_QUOTA_CACHE".to_string(),
            claude_quota_cache_path_for_mode(&cfg.parley_home, cfg.isolate_claude_home)
                .to_string_lossy()
                .to_string(),
        );
        if cfg.isolate_claude_home {
            // Normalize CLAUDE_CONFIG_DIR case-insensitively on Windows.
            env.retain(|k, _| !k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
            env.insert(
                "CLAUDE_CONFIG_DIR".to_string(),
                cfg.claude_home().to_string_lossy().to_string(),
            );
        }
        Ok(env)
    }
}

/// Current Unix time in seconds.
pub fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Normalise a reset timestamp to Unix seconds: accepts seconds or milliseconds, as a number or a
/// numeric string (anything else is `0` = unknown).
fn reset_secs(v: Option<&Value>) -> u64 {
    let raw = v
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()).map(|f| f as u64))
                .or_else(|| {
                    v.as_str()
                        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
                        .map(|d| d.timestamp().max(0) as u64)
                })
        })
        .unwrap_or(0);
    if raw > 100_000_000_000 {
        raw / 1000
    } else {
        raw
    }
}

/// Read the five-hour window from a `rate_limit_event` payload: `(utilization, resets_at_unix)`.
/// Prefers `unifiedWindows.five_hour`; falls back to the top-level fields when the event itself
/// is about the five-hour window. A rejected five-hour window without a number counts as full.
pub fn five_hour_utilization(info: &serde_json::Map<String, Value>) -> Option<(f64, u64)> {
    let is_rejected = |o: &serde_json::Map<String, Value>| {
        o.get("status").and_then(Value::as_str) == Some("rejected")
    };
    if let Some(w) = info
        .get("unifiedWindows")
        .and_then(|u| u.get("five_hour"))
        .and_then(Value::as_object)
    {
        if let Some(util) = w.get("utilization").and_then(Value::as_f64) {
            return Some((util, reset_secs(w.get("resetsAt"))));
        }
        if is_rejected(w) {
            return Some((1.0, reset_secs(w.get("resetsAt"))));
        }
    }
    if info.get("rateLimitType").and_then(Value::as_str) == Some("five_hour") {
        if let Some(util) = info.get("utilization").and_then(Value::as_f64) {
            return Some((util, reset_secs(info.get("resetsAt"))));
        }
        if is_rejected(info) {
            return Some((1.0, reset_secs(info.get("resetsAt"))));
        }
    }
    None
}

/// What a headless `/compact` run printed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaudeCompactOutput {
    /// A `compact_boundary` was printed and the result was not an error.
    pub compacted: bool,
    pub post_tokens: Option<u64>,
    pub error: String,
    /// Five-hour quota reported by the compaction request itself.
    pub quota: Option<QuotaObservation>,
}

/// Read `/compact` output (stream-json lines).
pub fn parse_claude_compact_output(lines: &[String]) -> ClaudeCompactOutput {
    let mut out = ClaudeCompactOutput::default();
    let mut boundary = false;
    for line in lines {
        let s = line.trim();
        if !s.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(s) else {
            continue;
        };
        match (
            val.get("type").and_then(Value::as_str),
            val.get("subtype").and_then(Value::as_str),
        ) {
            (Some("system"), Some("compact_boundary")) => {
                boundary = true;
                let md = val
                    .get("compact_metadata")
                    .or_else(|| val.get("compactMetadata"));
                out.post_tokens = md
                    .and_then(|m| m.get("post_tokens").or_else(|| m.get("postTokens")))
                    .and_then(Value::as_u64);
            }
            (Some("rate_limit_event"), _) => {
                if let Some((util, resets_at)) = val
                    .get("rate_limit_info")
                    .and_then(Value::as_object)
                    .and_then(five_hour_utilization)
                {
                    let q = out.quota.get_or_insert(QuotaObservation {
                        five_hour_start: util,
                        five_hour_end: util,
                        resets_at,
                        observed_at: unix_now_secs(),
                    });
                    q.five_hour_end = util;
                    if resets_at > 0 {
                        q.resets_at = resets_at;
                    }
                }
            }
            (Some("result"), _) => {
                if val.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                    let listed: Vec<&str> = val
                        .get("errors")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    out.error = val
                        .get("result")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or_else(|| (!listed.is_empty()).then(|| listed.join("; ")))
                        .unwrap_or_else(|| "Claude reported an error while compacting".to_string());
                }
            }
            _ => {}
        }
    }
    out.compacted = boundary && out.error.is_empty();
    out
}

/// Prepare workspace folder pre-trust for a `HeadlessPrint` (`-p`) turn.
///
/// Only pre-trusts inside Parley's isolated `<parley_home>/claude-home/.claude.json` when
/// `isolate_claude_home == true`. In system-default `HeadlessPrint` mode (`isolate == false`),
/// `claude -p` never displays an interactive folder-trust dialog and reports quota via
/// `rate_limit_event`, so Parley must not touch the user's real `~/.claude.json`.
pub fn prepare_headless_print_folder_trust(
    claude_home: &Path,
    isolate_claude_home: bool,
    workspace_dir: &Path,
) -> Result<bool> {
    if !isolate_claude_home {
        return Ok(false);
    }
    ensure_claude_folder_trusted_for_mode(claude_home, true, workspace_dir)
}

impl VendorRunner for ClaudeRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Claude
    }

    fn detect(&self) -> VendorDiagnostic {
        let cfg = self.cfg();
        let isolate = cfg.isolate_claude_home;
        let exe = find_claude_binary();
        let isolated_home = cfg.claude_home();
        if isolate {
            let _ = sync_claude_env_block(&isolated_home, None);
        }

        let active_dir = resolve_active_claude_dir(&isolated_home, isolate);
        let probe = exe
            .as_deref()
            .and_then(|bin| probe_claude_auth_status(bin, isolate.then_some(isolated_home.as_path())));

        let (auth_ready, reported_home, auth_method, plan_tier) = if let Some(p) = probe {
            let dir = if !p.config_dir.is_empty() {
                Some(p.config_dir)
            } else {
                active_dir.as_ref().map(|d| d.to_string_lossy().to_string())
            };
            let method = (!p.auth_method.is_empty() && p.auth_method != "none")
                .then_some(p.auth_method);
            let tier = (!p.plan_tier.is_empty()).then_some(p.plan_tier);
            (p.logged_in, dir, method, tier)
        } else {
            let fallback_auth = has_claude_env_auth()
                || active_dir
                    .as_deref()
                    .map(|d| is_claude_dir_authenticated(d, isolate))
                    .unwrap_or(false);
            let dir = active_dir.as_ref().map(|d| d.to_string_lossy().to_string());
            (fallback_auth, dir, None, None)
        };

        let login_cmd = if isolate {
            format!(
                "$env:CLAUDE_CONFIG_DIR=\"{}\"; claude auth login",
                isolated_home.display()
            )
        } else {
            "claude auth login".to_string()
        };

        let hint = if exe.is_none() {
            "Install Claude Code CLI (`claude.exe`) and sign in with `claude auth login`."
                .to_string()
        } else if auth_ready {
            String::new()
        } else if isolate {
            format!(
                "Isolated Claude seat home is not logged in yet. Run once in PowerShell: {login_cmd}"
            )
        } else {
            format!("Claude Code is not logged in yet. Run once in PowerShell: {login_cmd}")
        };

        let settings_path = reported_home
            .as_deref()
            .map(|h| PathBuf::from(h).join("settings.json"))
            .or_else(|| active_dir.as_deref().map(|d| d.join("settings.json")));
        let settings_meta = inspect_claude_user_settings(settings_path.as_deref());
        let configured_model = (!settings_meta.configured_model.is_empty())
            .then_some(settings_meta.configured_model.clone());
        let effective_effort = settings_meta.effective_effort(None);
        let model_reasoning_effort = (!effective_effort.is_empty()).then_some(effective_effort);

        VendorDiagnostic {
            vendor: Vendor::Claude,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: reported_home,
            auth_initialized: Some(auth_ready),
            login_command: Some(login_cmd),
            uses_user_config_toml: None,
            configured_model,
            model_provider: None,
            model_reasoning_effort,
            isolated_from_ide: Some(isolate),
            auth_method,
            plan_tier,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        let cfg = self.cfg();
        // Zero-tool pure-chat turns (`disable_all_tools == true`) have no tool-schema cache cost
        // and pass arbitrary text safely over stdin via `HeadlessPrint` (avoiding ConPTY slash
        // command injection or large bracketed-paste writes).
        if cfg.claude_execution_mode == ClaudeExecutionMode::InteractivePty
            && !req.is_ephemeral()
            && req.schema.is_none()
            && !req.disable_all_tools
        {
            return self.pty_pool.run_turn(&cfg, req);
        }

        // Before taking the `HeadlessPrint` (`claude -p -r <sid>`) path for a persistent session,
        // close any still-live interactive PTY holding `<sid>` to prevent `SessionInUse` or
        // concurrent `.jsonl` writes.
        if !req.is_ephemeral() && !req.session_id.trim().is_empty() {
            self.close_pty_session(req.session_id.trim());
        }

        let isolate = cfg.isolate_claude_home;
        let claude_home = cfg.claude_home();
        if isolate {
            sync_claude_env_block(&claude_home, None);
        }
        let _ = prepare_headless_print_folder_trust(&claude_home, isolate, &req.cwd);

        let assigned_sid = if !req.session_id.is_empty() && !req.is_ephemeral() {
            req.session_id.clone()
        } else if req.is_ephemeral() {
            String::new()
        } else {
            Uuid::new_v4().to_string()
        };

        let argv = self.build_argv(req, &assigned_sid)?;
        let staged_sysprompt = argv
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt-file")
            .map(|w| PathBuf::from(&w[1]));
        let _sysprompt_guard = TempFileGuard(staged_sysprompt);

        let env = self.child_env(&cfg, req)?;

        // Snapshot pre-turn quota cache state so `HeadlessPrint` only backfills from disk cache
        // if `statusLine` actually wrote a newer reading during this turn (never resurrecting a
        // stale subscription cache on API-key turns).
        let quota_cache_path =
            claude_quota_cache_path_for_mode(&cfg.parley_home, cfg.isolate_claude_home);
        let pre_cache_mtime = std::fs::metadata(&quota_cache_path)
            .ok()
            .and_then(|m| m.modified().ok());
        let pre_cache_obs = quota_observation_from_claude_cache_for_mode(
            &cfg.parley_home,
            cfg.isolate_claude_home,
        );

        let timeouts = resolve_turn_timeouts(&cfg, req);
        let proc_res = run_process_in_job_watched(
            RunProcessOptions {
                cmd: ProcessCommand::Argv(argv),
                cwd: &req.cwd,
                env: &env,
                stdin_text: Some(&req.prompt),
                timeout_sec: timeouts.hard_timeout_sec,
                log_path: Some(&req.log_path),
                cancel: req.cancel.clone(),
                on_stdout_line: req.on_stdout_line.clone(),
            },
            timeouts.idle_timeout_sec,
            &req.activity,
        )?;

        let mut res = Self::parse_stream_json(&proc_res, &assigned_sid);
        if res.quota.is_none() {
            let post_cache_mtime = std::fs::metadata(&quota_cache_path)
                .ok()
                .and_then(|m| m.modified().ok());
            let post_cache_obs = quota_observation_from_claude_cache_for_mode(
                &cfg.parley_home,
                cfg.isolate_claude_home,
            );
            res.quota = select_headless_cache_quota_backfill(
                pre_cache_mtime,
                pre_cache_obs,
                post_cache_mtime,
                post_cache_obs,
            );
        }
        if proc_res.timed_out && proc_res.timed_out_idle {
            res.error = format_turn_timeout_error(
                "Claude",
                proc_res.duration_sec,
                true,
                timeouts.idle_timeout_sec,
            );
        }
        Ok(res)
    }

    /// Compact a native session in place with Claude Code's own `/compact`, run headless against
    /// the session (`claude -p -r <sid>`). Verified 12-14 on Claude Code 2.1.346: the call emits a
    /// `compact_boundary` event, the next resumed turn still knows the earlier conversation, and
    /// while the prompt cache is warm the summary request reads the cache instead of rewriting it.
    fn compact_session(&self, session_id: &str, ctx: &CompactContext) -> CompactResult {
        let sid = session_id.trim();
        let fail = |reason: String| CompactResult {
            supported: true,
            compacted: false,
            session_id: sid.to_string(),
            reason,
            ..Default::default()
        };
        if sid.is_empty() {
            return fail("no session_id to compact".to_string());
        }
        if !session_id_re().is_match(sid) {
            return fail(format!("Refused: unexpected session id format: {sid:?}"));
        }
        let cfg = self.cfg();
        if cfg.claude_execution_mode == ClaudeExecutionMode::InteractivePty {
            return self.pty_pool.compact_live_session(&cfg, sid, ctx);
        }
        // Close any still-live interactive PTY holding `sid` before running `claude -p -r /compact`.
        self.close_pty_session(sid);
        let Some(cwd) = ctx.cwd.clone().filter(|p| p.is_dir()) else {
            return fail("the session's folder no longer exists".to_string());
        };
        if find_claude_binary().is_none() {
            return fail("Claude Code CLI (`claude.exe`) not found on PATH.".to_string());
        }
        if cfg.isolate_claude_home {
            sync_claude_env_block(&cfg.claude_home(), None);
        }
        let req = TurnRequest {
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
            timeout_sec: 0.0,
            session_id: sid.to_string(),
            ephemeral: false,
            // Read-only keeps the same tool definitions as every room turn (prompt-cache prefix).
            readonly: true,
            schema: None,
            model: ctx.model.clone(),
            effort: ctx.effort.clone(),
            extra_allowed_cmds: Vec::new(),
            skip_git_repo_check: false,
            stream_partial_text: false,
            disable_all_tools: false,
            system_prompt: ctx.system_prompt.clone(),
            ephemeral_session: false,
            image_paths: Vec::new(),
            add_dirs: ctx.add_dirs.clone(),
            extra_headless_read_dirs: Vec::new(),
            activity: Default::default(),
            cancel: None,
            on_stdout_line: None,
        };
        let mut argv = match self.build_argv(&req, sid) {
            Ok(a) => a,
            Err(e) => return fail(format!("could not build the compact command: {e}")),
        };
        // `/compact` is a built-in command; this flag would refuse it.
        argv.retain(|a| a != "--disable-slash-commands");
        let staged = argv
            .windows(2)
            .find(|w| w[0] == "--append-system-prompt-file")
            .map(|w| PathBuf::from(&w[1]));
        let _staged_guard = TempFileGuard(staged);
        // No hooks while compacting: with the user source loaded, the user's own
        // UserPromptSubmit / Stop / Notification hooks would otherwise fire for a background
        // compaction nobody asked for (e.g. desktop notifications 50 minutes after a chat).
        if let Err(e) = self.use_hookless_settings(&mut argv) {
            return fail(format!("could not prepare compact settings: {e}"));
        }
        let env = match self.child_env(&cfg, &req) {
            Ok(e) => e,
            Err(e) => return fail(format!("could not prepare the environment: {e}")),
        };
        let proc_res = match run_process_in_job_with_idle(
            RunProcessOptions {
                cmd: ProcessCommand::Argv(argv),
                cwd: &cwd,
                env: &env,
                stdin_text: Some("/compact"),
                timeout_sec: CLAUDE_COMPACT_TIMEOUT_SEC,
                log_path: None,
                cancel: ctx.cancel.clone(),
                on_stdout_line: None,
            },
            Some(CLAUDE_COMPACT_IDLE_TIMEOUT_SEC),
        ) {
            Ok(r) => r,
            Err(e) => return fail(format!("could not start Claude Code: {e}")),
        };
        let parsed = parse_claude_compact_output(&proc_res.stdout_lines);
        // A boundary line alone is not enough: the process must also have exited cleanly.
        let compacted = parsed.compacted
            && proc_res.exit_code == 0
            && !proc_res.timed_out
            && !proc_res.cancelled;
        let reason = if compacted {
            String::new()
        } else if proc_res.cancelled {
            "Cancelled".to_string()
        } else if proc_res.timed_out {
            "Claude Code did not finish compacting in time".to_string()
        } else if !parsed.error.is_empty() {
            parsed.error.clone()
        } else if proc_res.exit_code != 0 {
            let tail: String = proc_res.stderr_text.trim().chars().take(300).collect();
            format!("Claude Code exited with code {}: {tail}", proc_res.exit_code)
        } else {
            "Claude Code finished without compacting the session".to_string()
        };
        CompactResult {
            supported: true,
            compacted,
            session_id: sid.to_string(),
            exit_code: Some(proc_res.exit_code),
            stdout: String::new(),
            stderr: proc_res.stderr_text.chars().take(2000).collect(),
            reason,
            post_tokens: parsed.post_tokens,
            quota: parsed.quota,
        }
    }

    /// Delete ONE session's data from Claude's config directory (strictly UUID-validated and
    /// symlink/reparse-safe).
    ///
    /// Never runs `claude purge <worktree>` because all Claude delegate jobs of a repo
    /// share one fixed worktree; deleting the whole project would break follow-ups on
    /// sibling open jobs. Only removes UUID-named files strictly inside Claude's config dir.
    fn cleanup_session(&self, session_id: &str, _worktree_path: Option<&Path>) -> CleanupResult {
        let sid = session_id.trim();
        if sid.is_empty() {
            return CleanupResult {
                cleaned: true,
                reason: "no session_id to delete".to_string(),
                session_id: String::new(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }
        if !session_id_re().is_match(sid) {
            return CleanupResult {
                cleaned: false,
                reason: format!("Refused: unexpected session id format: {sid:?}"),
                session_id: sid.to_string(),
                removed: Vec::new(),
                errors: Vec::new(),
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
            };
        }

        let cfg = self.cfg();
        // Close any live interactive PTY holding this session BEFORE deleting files on disk
        // (prevents Windows sharing locks on `.jsonl` and session subdirectories).
        self.close_pty_session(sid);
        cleanup_pty_session_artifacts(&cfg.parley_home, sid);

        let mut homes: Vec<PathBuf> = Vec::new();
        if let Some(active) = resolve_active_claude_dir(&cfg.claude_home(), cfg.isolate_claude_home)
        {
            let norm = normalize_path(&active);
            if norm.is_dir() && !is_symlink_or_reparse(&norm) {
                homes.push(norm);
            }
        }
        let isolated = normalize_path(&cfg.claude_home());
        if isolated.is_dir()
            && !is_symlink_or_reparse(&isolated)
            && !homes.iter().any(|h| h == &isolated)
        {
            homes.push(isolated);
        }

        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for home in homes {
            let mut targets: Vec<PathBuf> = Vec::new();
            let mut touched_project_dirs: Vec<PathBuf> = Vec::new();
            let projects = home.join("projects");
            if projects.is_dir() && !is_symlink_or_reparse(&projects) {
                if let Ok(entries) = std::fs::read_dir(&projects) {
                    for entry in entries.flatten() {
                        let proj = entry.path();
                        if proj.is_dir() && !is_symlink_or_reparse(&proj) {
                            let mut hit = false;
                            let jsonl = proj.join(format!("{sid}.jsonl"));
                            if std::fs::symlink_metadata(&jsonl).is_ok() {
                                targets.push(jsonl);
                                hit = true;
                            }
                            let dir = proj.join(sid);
                            if std::fs::symlink_metadata(&dir).is_ok() {
                                targets.push(dir);
                                hit = true;
                            }
                            if hit {
                                touched_project_dirs.push(proj);
                            }
                        }
                    }
                }
            }
            for sub in ["file-history", "session-env", "tasks"] {
                let p = home.join(sub).join(sid);
                if std::fs::symlink_metadata(&p).is_ok() {
                    targets.push(p);
                }
            }
            for debug_name in [format!("{sid}.txt"), sid.to_string()] {
                let p = home.join("debug").join(debug_name);
                if std::fs::symlink_metadata(&p).is_ok() {
                    targets.push(p);
                }
            }
            let todos = home.join("todos");
            if todos.is_dir() && !is_symlink_or_reparse(&todos) {
                if let Ok(entries) = std::fs::read_dir(&todos) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                            if name == sid || name.starts_with(&format!("{sid}-")) || name.starts_with(&format!("{sid}.")) {
                                targets.push(p);
                            }
                        }
                    }
                }
            }

            for p in targets {
                if is_symlink_or_reparse(&p) {
                    errors.push(format!("Refused to follow symlink/reparse: {}", p.display()));
                    continue;
                }
                let norm_p = normalize_path(&p);
                if !norm_p.starts_with(&home) {
                    errors.push(format!("outside claude-home: {}", p.display()));
                    continue;
                }
                let res = if norm_p.is_dir() {
                    remove_dir_no_symlinks(&norm_p)
                } else {
                    std::fs::remove_file(&norm_p)
                };
                match res {
                    Ok(()) => {
                        if let Ok(rel) = norm_p.strip_prefix(&home) {
                            removed.push(to_posix_string(rel));
                        }
                    }
                    Err(e) => {
                        errors.push(format!("{}: {}", norm_p.display(), e));
                    }
                }
            }

            // Prune `sessions-index.json` across project dirs that reference `sid`, and strip
            // matching `sessionId` rows + orphaned `paste-cache/<hash>.txt` from `history.jsonl`.
            if projects.is_dir() && !is_symlink_or_reparse(&projects) {
                if let Ok(entries) = std::fs::read_dir(&projects) {
                    for entry in entries.flatten() {
                        let proj = entry.path();
                        if proj.is_dir() && !is_symlink_or_reparse(&proj) {
                            prune_claude_sessions_index(&proj, &home, sid, &mut removed, &mut errors);
                        }
                    }
                }
            }
            let _ = prune_claude_history_and_paste_cache(
                &home,
                Some(sid),
                None,
                &mut removed,
                &mut errors,
            );

            // Remove now-empty project directory (non-recursive: silently skips non-empty dirs).
            for proj in touched_project_dirs {
                if !is_symlink_or_reparse(&proj) && normalize_path(&proj).starts_with(&home) {
                    let _ = std::fs::remove_dir(&proj);
                }
            }
        }

        // Remove stale per-session USD cost entries from Parley's quota caches.
        let _ = remove_claude_quota_cache_session_cost(&cfg.parley_home, false, sid);
        let _ = remove_claude_quota_cache_session_cost(&cfg.parley_home, true, sid);

        CleanupResult {
            cleaned: errors.is_empty(),
            reason: String::new(),
            session_id: sid.to_string(),
            removed,
            errors,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
        }
    }

    fn active_pty_snapshots(&self) -> Vec<ClaudePtySnapshot> {
        ClaudeRunner::active_pty_snapshots(self)
    }

    fn shutdown(&self) {
        self.shutdown_all_pty();
    }

    fn shutdown_nonblocking(&self) {
        self.shutdown_all_pty_nonblocking();
    }
}

fn claude_history_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn is_safe_hex_hash(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty() && t.len() <= 128 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

fn normalize_project_compare_key(path_str: &str) -> String {
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let norm = normalize_path(Path::new(trimmed));
    let mut s = to_posix_string(&norm);
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s
    }
}

fn extract_history_paste_hashes(val: &Value, out: &mut HashSet<String>) {
    let Some(map) = val.get("pastedContents").and_then(Value::as_object) else {
        return;
    };
    for entry in map.values() {
        if let Some(h) = entry.get("contentHash").and_then(Value::as_str) {
            if is_safe_hex_hash(h) {
                out.insert(h.trim().to_string());
            }
        }
    }
}

/// Remove entries matching `match_session_id` or `match_project_key` from `<home>/history.jsonl`
/// and delete any `<home>/paste-cache/<hash>.txt` files referenced exclusively by removed rows.
/// Returns all valid Claude session UUIDs observed on the removed lines.
fn prune_claude_history_and_paste_cache(
    home: &Path,
    match_session_id: Option<&str>,
    match_project_key: Option<&str>,
    removed: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> Vec<String> {
    let mut discovered_sids = Vec::new();
    let history_path = home.join("history.jsonl");
    if !history_path.is_file() || is_symlink_or_reparse(&history_path) {
        return discovered_sids;
    }
    let norm_hist = normalize_path(&history_path);
    if !norm_hist.starts_with(home) {
        return discovered_sids;
    }

    let _guard = claude_history_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(raw) = std::fs::read_to_string(&norm_hist) else {
        return discovered_sids;
    };

    let mut kept_lines: Vec<&str> = Vec::new();
    let mut removed_count = 0usize;
    let mut kept_hashes: HashSet<String> = HashSet::new();
    let mut removed_hashes: HashSet<String> = HashSet::new();
    let mut seen_sids: HashSet<String> = HashSet::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            kept_lines.push(line);
            continue;
        };
        let row_sid = val
            .get("sessionId")
            .or_else(|| val.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let row_proj_key = val
            .get("project")
            .and_then(Value::as_str)
            .map(normalize_project_compare_key)
            .unwrap_or_default();

        let matches_sid = match_session_id.is_some_and(|sid| !sid.is_empty() && row_sid == sid);
        let matches_proj = match_project_key
            .is_some_and(|pk| !pk.is_empty() && !row_proj_key.is_empty() && row_proj_key == pk);

        if matches_sid || matches_proj {
            removed_count += 1;
            extract_history_paste_hashes(&val, &mut removed_hashes);
            if !row_sid.is_empty()
                && session_id_re().is_match(row_sid)
                && seen_sids.insert(row_sid.to_string())
            {
                discovered_sids.push(row_sid.to_string());
            }
        } else {
            extract_history_paste_hashes(&val, &mut kept_hashes);
            kept_lines.push(line);
        }
    }

    if removed_count == 0 {
        return discovered_sids;
    }

    let mut rewritten = kept_lines.join("\n");
    if !rewritten.is_empty() {
        rewritten.push('\n');
    }
    match atomic_write_file(&norm_hist, rewritten.as_bytes()) {
        Ok(()) => {
            if let Ok(rel) = norm_hist.strip_prefix(home) {
                removed.push(format!("{} (-{removed_count})", to_posix_string(rel)));
            }
        }
        Err(e) => {
            errors.push(format!("{}: {e}", norm_hist.display()));
            return discovered_sids;
        }
    }

    let paste_cache = home.join("paste-cache");
    if paste_cache.is_dir() && !is_symlink_or_reparse(&paste_cache) {
        for hash in removed_hashes {
            if kept_hashes.contains(&hash) {
                continue;
            }
            let p = paste_cache.join(format!("{hash}.txt"));
            if !p.is_file() || is_symlink_or_reparse(&p) {
                continue;
            }
            let norm_p = normalize_path(&p);
            if !norm_p.starts_with(home) {
                continue;
            }
            match std::fs::remove_file(&norm_p) {
                Ok(()) => {
                    if let Ok(rel) = norm_p.strip_prefix(home) {
                        removed.push(to_posix_string(rel));
                    }
                }
                Err(e) => errors.push(format!("{}: {e}", norm_p.display())),
            }
        }
    }

    discovered_sids
}

/// Remove `sid` from `<proj_dir>/sessions-index.json` (`entries` array) when present.
fn prune_claude_sessions_index(
    proj_dir: &Path,
    home: &Path,
    sid: &str,
    removed: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    let idx_path = proj_dir.join("sessions-index.json");
    if !idx_path.is_file() || is_symlink_or_reparse(&idx_path) {
        return;
    }
    let norm_idx = normalize_path(&idx_path);
    if !norm_idx.starts_with(home) {
        return;
    }
    let _guard = claude_history_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(raw) = std::fs::read_to_string(&norm_idx) else {
        return;
    };
    let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    let Some(entries) = val.get_mut("entries").and_then(Value::as_array_mut) else {
        return;
    };
    let before = entries.len();
    entries.retain(|e| {
        e.get("sessionId")
            .or_else(|| e.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            != Some(sid)
    });
    if entries.len() == before {
        return;
    }
    if let Ok(pretty) = serde_json::to_string_pretty(&val) {
        match atomic_write_file(&norm_idx, format!("{pretty}\n").as_bytes()) {
            Ok(()) => {
                if let Ok(rel) = norm_idx.strip_prefix(home) {
                    removed.push(to_posix_string(rel));
                }
            }
            Err(e) => errors.push(format!("{}: {e}", norm_idx.display())),
        }
    }
}

fn collect_claude_homes(cfg: &ParleyConfig) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = Vec::new();
    if let Some(active) = resolve_active_claude_dir(&cfg.claude_home(), cfg.isolate_claude_home) {
        let norm = normalize_path(&active);
        if norm.is_dir() && !is_symlink_or_reparse(&norm) {
            homes.push(norm);
        }
    }
    let isolated = normalize_path(&cfg.claude_home());
    if isolated.is_dir()
        && !is_symlink_or_reparse(&isolated)
        && !homes.iter().any(|h| h == &isolated)
    {
        homes.push(isolated);
    }
    homes
}

/// Completely delete Claude Code artifacts owned exclusively by a deleted Parley room's
/// default workspace (`<parley_home>/rooms/<room_id>/workspace`):
/// - The entire `projects/<encoded-room-workspace>` directory (including `memory/`,
///   `sessions-index.json`, and any stranded historical `.jsonl` / subagent folders),
/// - Every matching row in `history.jsonl` and its exclusively-referenced `paste-cache/<hash>.txt`,
/// - Any auxiliary `file-history`/`session-env`/`tasks`/`debug`/`todos`/PTY hook files and
///   `session_costs` entries for stranded session UUIDs discovered in that project dir or history.
///
/// Strictly scoped to Parley's own default room workspace; NEVER touches external user repos.
pub fn cleanup_parley_room_workspace_claude_artifacts(
    cfg: &ParleyConfig,
    room_id: &str,
) -> CleanupResult {
    let rid = room_id.trim();
    if rid.is_empty()
        || rid.contains("..")
        || !rid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return CleanupResult {
            cleaned: false,
            reason: format!("Refused: unsafe room_id {rid:?}"),
            session_id: String::new(),
            removed: Vec::new(),
            errors: Vec::new(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
        };
    }

    let default_ws = normalize_path(&cfg.rooms_dir().join(rid).join("workspace"));
    let expected_slug = encode_claude_project_slug(&default_ws);
    let room_slug_token = rid.replace('_', "-");
    if expected_slug.is_empty()
        || room_slug_token.is_empty()
        || !expected_slug
            .to_ascii_lowercase()
            .contains(&room_slug_token.to_ascii_lowercase())
    {
        return CleanupResult {
            cleaned: true,
            reason: "skipped: workspace slug safety check".to_string(),
            session_id: String::new(),
            removed: Vec::new(),
            errors: Vec::new(),
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
        };
    }
    let ws_key = normalize_project_compare_key(&default_ws.to_string_lossy());
    let homes = collect_claude_homes(cfg);

    let mut removed = Vec::new();
    let mut errors = Vec::new();
    let mut stranded_sids: HashSet<String> = HashSet::new();

    for home in &homes {
        let projects = home.join("projects");
        if projects.is_dir() && !is_symlink_or_reparse(&projects) {
            if let Ok(entries) = std::fs::read_dir(&projects) {
                for entry in entries.flatten() {
                    let proj = entry.path();
                    if !proj.is_dir() || is_symlink_or_reparse(&proj) {
                        continue;
                    }
                    let Some(name) = proj.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let slug_matches = if cfg!(windows) {
                        name.eq_ignore_ascii_case(&expected_slug)
                    } else {
                        name == expected_slug
                    };
                    if !slug_matches {
                        continue;
                    }
                    let norm_proj = normalize_path(&proj);
                    if !norm_proj.starts_with(home) {
                        continue;
                    }
                    // Harvest any stranded UUID session IDs before wiping the project dir.
                    if let Ok(sub_entries) = std::fs::read_dir(&norm_proj) {
                        for se in sub_entries.flatten() {
                            if let Some(fname) = se.file_name().to_str() {
                                let stem = fname.strip_suffix(".jsonl").unwrap_or(fname);
                                if session_id_re().is_match(stem) {
                                    stranded_sids.insert(stem.to_string());
                                }
                            }
                        }
                    }
                    match remove_dir_no_symlinks(&norm_proj) {
                        Ok(()) => {
                            if let Ok(rel) = norm_proj.strip_prefix(home) {
                                removed.push(to_posix_string(rel));
                            }
                        }
                        Err(e) => errors.push(format!("{}: {e}", norm_proj.display())),
                    }
                }
            }
        }

        for sid in prune_claude_history_and_paste_cache(
            home,
            None,
            Some(&ws_key),
            &mut removed,
            &mut errors,
        ) {
            stranded_sids.insert(sid);
        }
    }

    // Clean any auxiliary files, PTY artifacts, and quota cache entries for stranded UUIDs.
    for sid in &stranded_sids {
        cleanup_pty_session_artifacts(&cfg.parley_home, sid);
        let _ = remove_claude_quota_cache_session_cost(&cfg.parley_home, false, sid);
        let _ = remove_claude_quota_cache_session_cost(&cfg.parley_home, true, sid);
        for home in &homes {
            let mut aux_targets: Vec<PathBuf> = Vec::new();
            for sub in ["file-history", "session-env", "tasks"] {
                let p = home.join(sub).join(sid);
                if std::fs::symlink_metadata(&p).is_ok() {
                    aux_targets.push(p);
                }
            }
            for debug_name in [format!("{sid}.txt"), sid.clone()] {
                let p = home.join("debug").join(debug_name);
                if std::fs::symlink_metadata(&p).is_ok() {
                    aux_targets.push(p);
                }
            }
            let todos = home.join("todos");
            if todos.is_dir() && !is_symlink_or_reparse(&todos) {
                if let Ok(entries) = std::fs::read_dir(&todos) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                            if name == sid.as_str()
                                || name.starts_with(&format!("{sid}-"))
                                || name.starts_with(&format!("{sid}."))
                            {
                                aux_targets.push(p);
                            }
                        }
                    }
                }
            }
            for p in aux_targets {
                if is_symlink_or_reparse(&p) {
                    continue;
                }
                let norm_p = normalize_path(&p);
                if !norm_p.starts_with(home) {
                    continue;
                }
                let res = if norm_p.is_dir() {
                    remove_dir_no_symlinks(&norm_p)
                } else {
                    std::fs::remove_file(&norm_p)
                };
                match res {
                    Ok(()) => {
                        if let Ok(rel) = norm_p.strip_prefix(home) {
                            removed.push(to_posix_string(rel));
                        }
                    }
                    Err(e) => errors.push(format!("{}: {e}", norm_p.display())),
                }
            }
        }
    }

    CleanupResult {
        cleaned: errors.is_empty(),
        reason: String::new(),
        session_id: format!("room:{rid}"),
        removed,
        errors,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_write_safe_guard_behavior(cmd: ProcessCommand, cwd: &Path) {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert(
            "PARLEY_WRITE_EXTRA_ALLOWED_CMDS".to_string(),
            "just check".to_string(),
        );
        let run = |payload: &str| -> ProcessResult {
            let res = run_process_in_job(RunProcessOptions {
                cmd: cmd.clone(),
                cwd,
                env: &env,
                stdin_text: Some(payload),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            res
        };

        // Edit passes through cleanly (empty stdout).
        let edit_res = run(r#"{"tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#);
        assert!(
            edit_res.stdout_lines.is_empty(),
            "Edit must pass through, got {:?}",
            edit_res.stdout_lines
        );

        let decision = |c: &str| -> String {
            let payload = json!({
                "tool_name": "Bash",
                "tool_input": { "command": c }
            })
            .to_string();
            let res = run(&payload);
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n"))
                .unwrap_or_else(|e| panic!("invalid JSON for `{c}` ({e}): {:?}", res.stdout_lines));
            val["hookSpecificOutput"]["permissionDecision"]
                .as_str()
                .unwrap()
                .to_string()
        };

        for ok_cmd in [
            "git status",
            "git branch --show-current",
            "git branch -a",
            "git grep -o foo",
            "git grep -io foo",
            "cargo test --workspace",
            "pytest -x",
            "just check",
        ] {
            assert_eq!(decision(ok_cmd), "allow", "expected allow for `{ok_cmd}`");
        }
        for bad_cmd in [
            "git push origin main",
            "rm -rf src",
            "cargo test && whoami",
            "rg --pre sh foo",
            "fd -x rm {}",
            "git diff --ext-diff",
            "git branch -D main",
            "git branch -A",
            "git grep -Ocalc.exe foo",
            "git grep -iO sh foo",
            "git -ccore.pager=evil status",
            "git config core.pager evil",
            "git status\x00evil",
            "curl https://evil.example",
        ] {
            assert_eq!(decision(bad_cmd), "deny", "expected deny for `{bad_cmd}`");
        }

        // Fail-closed on valid non-object JSON payloads and non-object tool_input.
        for malformed in [
            "null",
            "[]",
            "123",
            r#""string""#,
            r#"{"tool_name":"Bash","tool_input":[1,2]}"#,
            r#"{"tool_name":"Bash","tool_input":"git status"}"#,
        ] {
            let res = run(malformed);
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n"))
                .unwrap_or_else(|e| panic!("invalid JSON for `{malformed}` ({e}): {:?}", res.stdout_lines));
            assert_eq!(
                val["hookSpecificOutput"]["permissionDecision"], "deny",
                "expected fail-closed deny for `{malformed}`"
            );
        }
    }

    fn assert_readonly_guard_behavior(cmd: ProcessCommand, cwd: &Path) {
        let env: HashMap<String, String> = std::env::vars().collect();
        let decision = |c: &str| -> String {
            let payload = json!({
                "tool_name": "Bash",
                "tool_input": { "command": c }
            })
            .to_string();
            let res = run_process_in_job(RunProcessOptions {
                cmd: cmd.clone(),
                cwd,
                env: &env,
                stdin_text: Some(&payload),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n"))
                .unwrap_or_else(|e| panic!("invalid JSON for `{c}` ({e}): {:?}", res.stdout_lines));
            val["hookSpecificOutput"]["permissionDecision"]
                .as_str()
                .unwrap()
                .to_string()
        };

        for ok_cmd in [
            "git status",
            "git branch -a",
            "git grep -o foo",
            "cat README.md",
            "git diff DESIGN.md",
            "git show HEAD:CLAUDE.md",
            "rg foo CLAUDE.md",
            r#"rg "copy" src/"#,
        ] {
            assert_eq!(decision(ok_cmd), "allow", "expected RO allow for `{ok_cmd}`");
        }
        for bad_cmd in [
            "git grep -Ocalc.exe foo",
            "git grep -iO sh foo",
            "git branch -A",
            "git -ccore.pager=evil status",
            "git config core.pager evil",
            "git status\x00evil",
            "md foo",
            "mkdir foo",
            "copy a b",
            "rm -rf foo",
            "del README.md",
            "cat README.md; rm foo",
        ] {
            assert_eq!(decision(bad_cmd), "deny", "expected RO deny for `{bad_cmd}`");
        }

        // MCP tools in a read-only turn: clearly read-only ones pass through (empty output),
        // anything that may change state, or can't be told apart, is denied.
        let mcp = |tool: &str| -> Option<String> {
            let payload = json!({ "tool_name": tool, "tool_input": {} }).to_string();
            let res = run_process_in_job(RunProcessOptions {
                cmd: cmd.clone(),
                cwd,
                env: &env,
                stdin_text: Some(&payload),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            let out = res.stdout_lines.join("\n");
            if out.trim().is_empty() {
                return None;
            }
            let val: Value = serde_json::from_str(&out).unwrap();
            val["hookSpecificOutput"]["permissionDecision"]
                .as_str()
                .map(str::to_string)
        };
        for read_tool in [
            "mcp__memory__memory_search",
            "mcp__memory__memory_conflicts",
            "mcp__claude_ai_Gmail__search_threads",
            "mcp__claude_ai_Gmail__get_message",
            "mcp__github__listIssues",
            // Noun-like words after a read verb are nouns (Gemini review #3 false positives).
            "mcp__github__get_commit",
            "mcp__github__get_workflow_run",
            "mcp__github__get_issue_comment",
            "mcp__github__list_open_issues",
            "mcp__notion__retrieve_block",
            "mcp__store__batch_get_items",
            "mcp__cal__get_schedule",
            "mcp__drive__get_share_link",
        ] {
            assert_eq!(mcp(read_tool), None, "expected pass-through for `{read_tool}`");
        }
        for write_tool in [
            "mcp__memory__memory_delete",
            "mcp__memory__memory_store",
            "mcp__claude_ai_Gmail__send_message",
            "mcp__claude_ai_Gmail__create_draft",
            "mcp__github__createIssue",
            "mcp__memory__memory_search_and_delete",
            "mcp__x__frobnicate",
            // Bypasses from Gemini review #3.
            "mcp__foo__delete__summary",
            "mcp__github__getPRMerge",
            "mcp__jira__log_work",
            "mcp__memory__prune_history",
            "mcp__x__search_and_destroy",
            "mcp__github__comment_on_issue",
            "mcp__github__run_workflow",
        ] {
            assert_eq!(mcp(write_tool).as_deref(), Some("deny"), "expected RO deny for `{write_tool}`");
        }

        // Fail-closed on valid non-object JSON payloads and non-object tool_input.
        for malformed in [
            "null",
            "[]",
            "123",
            r#"{"tool_name":"Bash","tool_input":[1,2]}"#,
            r#"{"tool_name":"Bash","tool_input":"git status"}"#,
        ] {
            let res = run_process_in_job(RunProcessOptions {
                cmd: cmd.clone(),
                cwd,
                env: &env,
                stdin_text: Some(malformed),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n"))
                .unwrap_or_else(|e| panic!("invalid JSON for `{malformed}` ({e}): {:?}", res.stdout_lines));
            assert_eq!(
                val["hookSpecificOutput"]["permissionDecision"], "deny",
                "expected RO fail-closed deny for `{malformed}`"
            );
        }
    }

    fn assert_no_shell_guard_denies(cmd: ProcessCommand, cwd: &Path) {
        let env: HashMap<String, String> = std::env::vars().collect();
        for tool in ["Bash", "PowerShell"] {
            let payload = json!({ "tool_name": tool, "tool_input": { "command": "cargo test" } })
                .to_string();
            let res = run_process_in_job(RunProcessOptions {
                cmd: cmd.clone(),
                cwd,
                env: &env,
                stdin_text: Some(&payload),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n")).unwrap();
            assert_eq!(val["hookSpecificOutput"]["permissionDecision"], "deny");
        }
    }

    #[test]
    fn edits_only_no_shell_guard_denies_shells_in_every_language() {
        let tmp = tempfile::TempDir::new().unwrap();
        if let Ok(node) = which::which("node") {
            let js = tmp.path().join("ns.js");
            std::fs::write(&js, NO_SHELL_GUARD_JS).unwrap();
            assert_no_shell_guard_denies(
                ProcessCommand::Argv(vec![
                    node.to_string_lossy().to_string(),
                    js.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
        }
        if let Some(py) = find_non_stub_python() {
            let script = tmp.path().join("ns.py");
            std::fs::write(&script, NO_SHELL_GUARD_PY).unwrap();
            assert_no_shell_guard_denies(
                ProcessCommand::Argv(vec![
                    py.to_string_lossy().to_string(),
                    script.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
        }
        #[cfg(windows)]
        {
            let script = tmp.path().join("ns.ps1");
            std::fs::write(&script, NO_SHELL_GUARD_PS1).unwrap();
            assert_no_shell_guard_denies(
                ProcessCommand::Argv(vec![
                    "powershell.exe".to_string(),
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-ExecutionPolicy".to_string(),
                    "Bypass".to_string(),
                    "-File".to_string(),
                    script.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
        }
    }

    #[test]
    fn guards_js_python_and_powershell_parity_and_git_grep_hardening() {
        assert!(!READONLY_GUARD_PS1.contains("[Console]::InputEncoding"));
        assert!(!WRITE_SAFE_GUARD_PS1.contains("[Console]::InputEncoding"));
        assert!(!NO_SHELL_GUARD_PS1.contains("[Console]::InputEncoding"));
        let tmp = tempfile::TempDir::new().unwrap();

        if let Ok(node) = which::which("node") {
            let ws_js = tmp.path().join("ws_guard.js");
            let ro_js = tmp.path().join("ro_guard.js");
            std::fs::write(&ws_js, WRITE_SAFE_GUARD_JS).unwrap();
            std::fs::write(&ro_js, readonly_guard_js()).unwrap();
            assert_write_safe_guard_behavior(
                ProcessCommand::Argv(vec![
                    node.to_string_lossy().to_string(),
                    ws_js.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
            assert_readonly_guard_behavior(
                ProcessCommand::Argv(vec![
                    node.to_string_lossy().to_string(),
                    ro_js.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
        }

        if let Some(py) = find_non_stub_python() {
            let ws_py = tmp.path().join("ws_guard.py");
            let ro_py = tmp.path().join("ro_guard.py");
            std::fs::write(&ws_py, WRITE_SAFE_GUARD_PY).unwrap();
            std::fs::write(&ro_py, readonly_guard_py()).unwrap();
            assert_write_safe_guard_behavior(
                ProcessCommand::Argv(vec![
                    py.to_string_lossy().to_string(),
                    ws_py.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
            assert_readonly_guard_behavior(
                ProcessCommand::Argv(vec![
                    py.to_string_lossy().to_string(),
                    ro_py.to_string_lossy().to_string(),
                ]),
                tmp.path(),
            );
        }

        #[cfg(windows)]
        {
            let ws_ps1 = tmp.path().join("ws_guard.ps1");
            let ro_ps1 = tmp.path().join("ro_guard.ps1");
            std::fs::write(&ws_ps1, WRITE_SAFE_GUARD_PS1).unwrap();
            std::fs::write(&ro_ps1, readonly_guard_ps1()).unwrap();
            let ps_cmd = |script: &Path| {
                ProcessCommand::Argv(vec![
                    "powershell.exe".to_string(),
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-ExecutionPolicy".to_string(),
                    "Bypass".to_string(),
                    "-File".to_string(),
                    script.to_string_lossy().to_string(),
                ])
            };
            assert_write_safe_guard_behavior(ps_cmd(&ws_ps1), tmp.path());
            assert_readonly_guard_behavior(ps_cmd(&ro_ps1), tmp.path());
        }
    }

    #[test]
    fn build_combined_system_prompt_skips_project_skills_fallback_on_resumed_turns() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let skill_dir = repo.join(".claude").join("skills").join("gamma");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: gamma\ndescription: Added mid-session\n---\nRun gamma.\n",
        )
        .unwrap();

        let cfg = ParleyConfig::new(tmp.path().join("parley-home"));
        let make_req = |sid: &str| TurnRequest {
            job_id: "job_1".to_string(),
            turn_no: 1,
            kind: crate::models::JobKind::Consult,
            vendor: Vendor::Claude,
            cwd: repo.clone(),
            prompt: "hi".to_string(),
            log_path: tmp.path().join("turn.jsonl"),
            port: 0,
            timeout_sec: 30.0,
            session_id: sid.to_string(),
            ephemeral: false,
            readonly: true,
            schema: None,
            model: String::new(),
            effort: String::new(),
            extra_allowed_cmds: Vec::new(),
            skip_git_repo_check: true,
            stream_partial_text: false,
            disable_all_tools: false,
            system_prompt: Some("Base frozen protocol".to_string()),
            ephemeral_session: false,
            image_paths: Vec::new(),
            add_dirs: Vec::new(),
            extra_headless_read_dirs: Vec::new(),
            activity: Default::default(),
            cancel: None,
            on_stdout_line: None,
        };

        let fresh = build_combined_system_prompt(&cfg, &make_req(""), false, None).unwrap();
        assert!(fresh.contains("<parley-project-skills>"), "{fresh}");
        assert!(fresh.contains("gamma"), "{fresh}");

        let resumed =
            build_combined_system_prompt(&cfg, &make_req("sid_existing"), false, None).unwrap();
        assert_eq!(resumed, "Base frozen protocol");
        assert!(
            !resumed.contains("<parley-project-skills>"),
            "resumed session must never inject mid-session project skills: {resumed}"
        );
    }

    #[test]
    fn ensure_loopback_no_proxy_appends_without_overwriting_or_duplicate_case_keys() {
        let mut env = HashMap::new();
        env.insert("no_proxy".to_string(), "corp.internal,10.0.0.0/8".to_string());
        env.insert("NO_PROXY".to_string(), "localhost,corp.internal".to_string());

        ensure_loopback_no_proxy(&mut env);

        let no_proxy_keys: Vec<&String> = env
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("NO_PROXY"))
            .collect();
        #[cfg(windows)]
        assert_eq!(
            no_proxy_keys,
            vec!["NO_PROXY"],
            "Windows env must not contain duplicate case-variant NO_PROXY keys: {no_proxy_keys:?}"
        );
        let val = env.get("NO_PROXY").expect("NO_PROXY must exist");
        let items: Vec<&str> = val.split(',').collect();
        assert!(items.contains(&"corp.internal"), "got {val}");
        assert!(items.contains(&"10.0.0.0/8"), "got {val}");
        assert!(items.contains(&"127.0.0.1"), "got {val}");
        assert!(items.contains(&"localhost"), "got {val}");
        assert!(items.contains(&"::1"), "got {val}");
        assert_eq!(
            items.iter().filter(|&&x| x.eq_ignore_ascii_case("corp.internal")).count(),
            1,
            "must deduplicate existing entries: {val}"
        );
    }
}
