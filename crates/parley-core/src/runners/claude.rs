//! Claude Code headless runner (`claude.exe -p`) with isolated `CLAUDE_CONFIG_DIR`,
//! host-env scrubbing, prompt-cache-stable read-only `PreToolUse` hook enforcement,
//! atomic worktree pre-trust, typed error classification, and surgical UUID cleanup.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::claude_sync::{
    atomic_write_file, ensure_claude_folder_trusted, is_claude_home_initialized,
    sync_claude_env_block,
};
use crate::config::{normalize_path, to_posix_string, ParleyConfig};
use crate::error::{ParleyError, Result};
use crate::git_ops::build_seat_env;
use crate::models::{CleanupResult, Vendor, VendorDiagnostic};
use crate::runners::{
    extract_json_fallback, extract_rate_limit_reset_hint, SessionErrorKind, TurnRequest,
    TurnResult, VendorRunner,
};
use crate::win_job::{run_process_in_job, ProcessCommand, ProcessResult, RunProcessOptions};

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
const DEFAULT_MANAGED_MCP_CONFIG: &str = r"C:\Program Files\ClaudeCode\managed-mcp.json";
#[cfg(not(windows))]
const DEFAULT_MANAGED_MCP_CONFIG: &str = "/etc/claude-code/managed-mcp.json";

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

  const tool = String(payload.tool_name || '');
  const writeTools = new Set(['Edit', 'Write', 'MultiEdit', 'NotebookEdit']);
  if (writeTools.has(tool)) {
    deny(`Parley read-only turn: tool "${tool}" is disabled. Ask the user to enable write mode if file edits are needed.`);
    return;
  }

  if (tool === 'Bash' || tool === 'PowerShell') {
    const input = payload.tool_input || {};
    const cmd = String(input.command || '').trim();
    if (!cmd) {
      deny('Parley read-only turn: empty shell command blocked.');
      return;
    }
    const forbidden = /(?:[<>|&;\r\n`]|\$\(|--output\b|\bgit\s+(?:-c\b|--config\b|commit\b|push\b|add\b|reset\b|checkout\b|switch\b|clean\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b)|\bsed\s+-i\b|\b(?:rm|del|erase|mv|move|cp|copy|mkdir|md|rmdir|rd|touch|Set-Content|Add-Content|Out-File|Remove-Item|Move-Item|Copy-Item|New-Item)\b)/i;
    if (forbidden.test(cmd)) {
      deny('Parley read-only turn: write-capable, piped, or chained shell command blocked.');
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
    payload = json.loads(sys.stdin.read() or "{}")
except Exception:
    deny("Parley read-only guard: failed to parse hook payload.")

tool = str(payload.get("tool_name") or "")
if tool in {"Edit", "Write", "MultiEdit", "NotebookEdit"}:
    deny(f'Parley read-only turn: tool "{tool}" is disabled.')

if tool in {"Bash", "PowerShell"}:
    cmd = str((payload.get("tool_input") or {}).get("command") or "").strip()
    if not cmd:
        deny("Parley read-only turn: empty shell command blocked.")
    forbidden = re.compile(
        r"(?:[<>|&;\r\n`]|\$\(|--output\b|\bgit\s+(?:-c\b|--config\b|commit\b|push\b|add\b|reset\b|checkout\b|switch\b|clean\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b)|\bsed\s+-i\b|\b(?:rm|del|erase|mv|move|cp|copy|mkdir|md|rmdir|rd|touch|Set-Content|Add-Content|Out-File|Remove-Item|Move-Item|Copy-Item|New-Item)\b)",
        re.IGNORECASE,
    )
    if forbidden.search(cmd):
        deny("Parley read-only turn: write-capable, piped, or chained shell command blocked.")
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
$raw = [Console]::In.ReadToEnd()
function Respond([string]$decision, [string]$reason) {
  $obj = @{
    hookSpecificOutput = @{
      hookEventName = "PreToolUse"
      permissionDecision = $decision
      permissionDecisionReason = $reason
    }
  }
  [Console]::Out.WriteLine(($obj | ConvertTo-Json -Compress -Depth 4))
  exit 0
}
function Deny([string]$reason) { Respond "deny" $reason }
function Allow([string]$reason) { Respond "allow" $reason }
try {
  $payload = if ([string]::IsNullOrWhiteSpace($raw)) { @{} } else { $raw | ConvertFrom-Json }
} catch {
  Deny "Parley read-only guard: failed to parse hook payload."
}
$tool = [string]$payload.tool_name
if ($tool -in @("Edit", "Write", "MultiEdit", "NotebookEdit")) {
  Deny "Parley read-only turn: tool `"$tool`" is disabled."
}
if ($tool -in @("Bash", "PowerShell")) {
  $cmd = ([string]$payload.tool_input.command).Trim()
  if ([string]::IsNullOrEmpty($cmd)) {
    Deny "Parley read-only turn: empty shell command blocked."
  }
  if ($cmd -match '(?i)(?:[<>|&;\r\n`]|\$\(|--output\b|\bgit\s+(?:-c\b|--config\b|commit\b|push\b|add\b|reset\b|checkout\b|switch\b|clean\b|merge\b|rebase\b|apply\b|rm\b|mv\b|stash\b|cherry-pick\b)|\bsed\s+-i\b|\b(?:rm|del|erase|mv|move|cp|copy|mkdir|md|rmdir|rd|touch|Set-Content|Add-Content|Out-File|Remove-Item|Move-Item|Copy-Item|New-Item)\b)') {
    Deny "Parley read-only turn: write-capable, piped, or chained shell command blocked."
  }
  $lower = $cmd.ToLowerInvariant()
  if ($lower -eq "git branch" -or $lower.StartsWith("git branch ")) {
    $tokens = @($cmd -split '\s+' | Select-Object -Skip 2)
    $safeFlags = @("--show-current", "--list", "-a", "--all", "-r", "--remotes", "-v", "-vv", "--verbose", "--no-color", "--color")
    $allSafe = $true
    foreach ($t in $tokens) {
      if ($t -notin $safeFlags) { $allSafe = $false; break }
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

fn session_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
            .unwrap()
    })
}

/// Remove all 12 inherited Claude Code host-session env vars + `ELECTRON_RUN_AS_NODE`
/// (case-insensitively on Windows), and normalize `CLAUDE_CONFIG_DIR` casing.
pub fn sanitize_claude_env(env: &mut HashMap<String, String>) {
    env.retain(|k, _| {
        !CLAUDE_HOST_ENV_VARS
            .iter()
            .any(|blocked| k.eq_ignore_ascii_case(blocked))
    });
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

fn is_cmd_shim(path: &Path) -> bool {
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

/// Universally discover `claude.exe` (or pnpm/npm `.cmd` shim) from PATH, npm, pnpm,
/// native installer, and WinGet without any hardcoded personal paths.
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
        if k.eq_ignore_ascii_case("NPM_CONFIG_PREFIX") || k.eq_ignore_ascii_case("PNPM_HOME") {
            roots.push(PathBuf::from(trimmed));
        }
    }

    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(".local").join("bin"));
        roots.push(home.join(".claude").join("local"));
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

/// Classify a failed Claude turn into a typed `SessionErrorKind`.
pub fn classify_claude_error(
    error_msg: &str,
    stderr_text: &str,
    rate_limit_hint: Option<String>,
) -> SessionErrorKind {
    let combined = format!("{error_msg}\n{stderr_text}");
    let lower = combined.to_ascii_lowercase();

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
        || lower.contains("429")
        || lower.contains("too many requests")
        || lower.contains("usage limit")
        || lower.contains("overloaded_error")
        || rate_limit_hint.is_some()
    {
        let hint = rate_limit_hint.or_else(|| extract_rate_limit_reset_hint(&combined));
        return SessionErrorKind::RateLimited { reset_hint: hint };
    }

    SessionErrorKind::Other
}

fn write_if_changed(path: &Path, content: &str) -> Result<()> {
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

fn find_non_stub_python() -> Option<PathBuf> {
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

pub struct ClaudeRunner {
    config: ParleyConfig,
}

impl ClaudeRunner {
    pub fn new(config: ParleyConfig) -> Self {
        Self { config }
    }

    fn ensure_empty_mcp(&self) -> Result<PathBuf> {
        let p = self.config.schemas_dir().join("empty_mcp.json");
        write_if_changed(&p, "{\"mcpServers\":{}}\n")?;
        Ok(p)
    }

    /// Materialize Parley's read-only `PreToolUse` hook script and `--settings` JSON file
    /// under `<PARLEY_HOME>/hooks/`. Because read-only enforcement happens in `PreToolUse`
    /// rather than by toggling `--tools` / `--disallowedTools`, Claude's tool schema stays
    /// identical across Read <-> Write turns and preserves Anthropic prompt-cache warmth.
    pub fn ensure_readonly_hook_settings(&self) -> Result<PathBuf> {
        let _guard = readonly_hook_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let hooks_dir = self.config.hooks_dir();
        std::fs::create_dir_all(&hooks_dir)?;

        let guard_cmd = if which::which("node").is_ok() {
            let script = hooks_dir.join("claude-readonly-guard.js");
            write_if_changed(&script, READONLY_GUARD_JS)?;
            format!("node \"{}\"", to_posix_string(&normalize_path(&script)))
        } else if let Some(py) = find_non_stub_python() {
            let script = hooks_dir.join("claude-readonly-guard.py");
            write_if_changed(&script, READONLY_GUARD_PY)?;
            format!(
                "\"{}\" \"{}\"",
                to_posix_string(&normalize_path(&py)),
                to_posix_string(&normalize_path(&script))
            )
        } else {
            let script = hooks_dir.join("claude-readonly-guard.ps1");
            write_if_changed(&script, READONLY_GUARD_PS1)?;
            format!(
                "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File \"{}\"",
                to_posix_string(&normalize_path(&script))
            )
        };

        let settings = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Edit|Write|MultiEdit|NotebookEdit|Bash|PowerShell",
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
        let empty_mcp = self.ensure_empty_mcp()?;

        let mut argv = vec![
            exe,
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--mcp-config".to_string(),
            empty_mcp.to_string_lossy().to_string(),
        ];

        if should_use_strict_mcp_config(managed_mcp_path) {
            argv.push("--strict-mcp-config".to_string());
        }

        argv.extend([
            "--disable-slash-commands".to_string(),
            "--exclude-dynamic-system-prompt-sections".to_string(),
        ]);

        if req.stream_partial_text {
            argv.push("--include-partial-messages".to_string());
        }

        if let Some(sp) = req
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            argv.push("--append-system-prompt".to_string());
            argv.push(sp.to_string());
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

        if req.disable_all_tools {
            // Pure-chat room: permanently zero tools; never toggles to write mode.
            argv.extend([
                "--tools".to_string(),
                String::new(),
                "--permission-prompts".to_string(),
                "none".to_string(),
            ]);
        } else {
            // Repo-bound room: keep tool definitions IDENTICAL across read-only and write
            // turns to preserve Anthropic prompt cache! Enforce read-only via PreToolUse hook.
            argv.extend([
                "--permission-mode".to_string(),
                "acceptEdits".to_string(),
                "--disallowedTools".to_string(),
                "Bash(git push:*)".to_string(),
                "--permission-prompts".to_string(),
                "none".to_string(),
            ]);
            if req.readonly {
                let ro_settings = self.ensure_readonly_hook_settings()?;
                argv.push("--settings".to_string());
                argv.push(ro_settings.to_string_lossy().to_string());
            }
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
        let mut rate_limit_hint: Option<String> = None;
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

            match obj.get("type").and_then(Value::as_str) {
                Some("assistant") => {
                    if let Some(msg) = obj.get("message").and_then(Value::as_object) {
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
                        if let Some(usage) = msg.get("usage").and_then(Value::as_object) {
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
                            last_assistant_context_tokens = Some(inp + cc + cr);
                            last_assistant_cache_creation = Some(cc);
                        }
                    }
                }
                Some("stream_event") => {
                    if let Some(ev) = obj.get("event").and_then(Value::as_object) {
                        if ev.get("type").and_then(Value::as_str) == Some("message_start") {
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
                                    if last_assistant_cache_creation.is_none() {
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
                        if hint.is_some() {
                            rate_limit_hint = hint;
                        }
                    }
                }
                Some("result") => {
                    if obj.get("is_error").and_then(Value::as_bool).unwrap_or(false) {
                        is_error_event = true;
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
                        input_tokens = usage.get("input_tokens").and_then(Value::as_i64).unwrap_or(0);
                        cache_read_tokens = usage
                            .get("cache_read_input_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        output_tokens = usage
                            .get("output_tokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        if let Some(cc) = usage
                            .get("cache_creation_input_tokens")
                            .and_then(Value::as_u64)
                        {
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

        let raw_text = if !result_text.is_empty() {
            result_text
        } else {
            assistant_texts.join("\n").trim().to_string()
        };

        if structured.is_none() && !raw_text.is_empty() {
            structured = extract_json_fallback(&raw_text);
        }

        if proc_res.cancelled && error_msg.is_empty() {
            error_msg = "Cancelled".to_string();
        } else if proc_res.timed_out && error_msg.is_empty() {
            error_msg = format!("Claude turn timed out after {}s", proc_res.duration_sec);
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

        let session_error_kind = if ok {
            None
        } else {
            Some(classify_claude_error(
                &error_msg,
                &proc_res.stderr_text,
                rate_limit_hint,
            ))
        };

        // CRITICAL: Never return a dead fallback_session_id when resume fails with SessionMissing
        // or when a startup error occurs before CLI reports a real session_id.
        let session_id = if matches!(session_error_kind, Some(SessionErrorKind::SessionMissing)) {
            String::new()
        } else if let Some(obs) = observed_session_id {
            obs
        } else if ok {
            fallback_session_id.to_string()
        } else {
            String::new()
        };

        let cache_creation_tokens = cache_creation_tokens.or(last_assistant_cache_creation);
        let last_turn_context_tokens = last_assistant_context_tokens.or_else(|| {
            let sum = input_tokens.max(0) as u64
                + cache_read_tokens.max(0) as u64
                + cache_creation_tokens.unwrap_or(0);
            if sum > 0 {
                Some(sum)
            } else {
                None
            }
        });

        TurnResult {
            ok,
            exit_code: proc_res.exit_code,
            timed_out: proc_res.timed_out,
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
        }
    }
}

impl VendorRunner for ClaudeRunner {
    fn vendor(&self) -> Vendor {
        Vendor::Claude
    }

    fn detect(&self) -> VendorDiagnostic {
        let exe = find_claude_binary();
        let claude_home = self.config.claude_home();
        let auth_ready = is_claude_home_initialized(&claude_home);
        let login_cmd = format!(
            "$env:CLAUDE_CONFIG_DIR=\"{}\"; claude /login",
            claude_home.display()
        );
        let hint = if auth_ready {
            String::new()
        } else {
            format!("Isolated Claude seat home is not logged in yet. Run once in PowerShell: {login_cmd}")
        };
        VendorDiagnostic {
            vendor: Vendor::Claude,
            available: exe.is_some(),
            binary: exe.unwrap_or_default(),
            hint,
            claude_home: Some(claude_home.to_string_lossy().to_string()),
            auth_initialized: Some(auth_ready),
            login_command: Some(login_cmd),
            uses_user_config_toml: None,
            configured_model: None,
            model_provider: None,
            model_reasoning_effort: None,
            isolated_from_ide: None,
        }
    }

    fn run_turn(&self, req: &TurnRequest) -> Result<TurnResult> {
        let claude_home = self.config.claude_home();
        sync_claude_env_block(&claude_home, None);
        let _ = ensure_claude_folder_trusted(&claude_home, &req.cwd);

        let assigned_sid = if !req.session_id.is_empty() && !req.is_ephemeral() {
            req.session_id.clone()
        } else if req.is_ephemeral() {
            String::new()
        } else {
            Uuid::new_v4().to_string()
        };

        let argv = self.build_argv(req, &assigned_sid)?;
        let mut extra = vec![(
            "CLAUDE_CONFIG_DIR",
            claude_home.to_string_lossy().to_string(),
        )];
        if req.readonly && !req.extra_allowed_cmds.is_empty() {
            let joined = req
                .extra_allowed_cmds
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\x1f");
            if !joined.is_empty() {
                extra.push(("PARLEY_READONLY_EXTRA_ALLOWED_CMDS", joined));
            }
        }

        let mut env = build_seat_env(
            &self.config.hooks_dir(),
            self.vendor().as_str(),
            req.port,
            Some(&extra),
        )?;
        sanitize_claude_env(&mut env);
        // Normalize CLAUDE_CONFIG_DIR case-insensitively on Windows.
        env.retain(|k, _| !k.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR"));
        env.insert(
            "CLAUDE_CONFIG_DIR".to_string(),
            claude_home.to_string_lossy().to_string(),
        );

        let proc_res = run_process_in_job(RunProcessOptions {
            cmd: ProcessCommand::Argv(argv),
            cwd: &req.cwd,
            env: &env,
            stdin_text: Some(&req.prompt),
            timeout_sec: req.timeout_sec,
            log_path: Some(&req.log_path),
            cancel: req.cancel.clone(),
            on_stdout_line: req.on_stdout_line.clone(),
        })?;

        Ok(Self::parse_stream_json(&proc_res, &assigned_sid))
    }

    /// Delete ONE session's data from the isolated `claude-home`.
    ///
    /// Never runs `claude purge <worktree>` because all Claude delegate jobs of a repo
    /// share one fixed worktree; deleting the whole project would break follow-ups on
    /// sibling open jobs. Only removes UUID-named files strictly inside Parley's `claude-home`.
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

        let home = normalize_path(&self.config.claude_home());
        let mut targets: Vec<PathBuf> = Vec::new();

        let projects = home.join("projects");
        if projects.is_dir() {
            if let Ok(entries) = std::fs::read_dir(&projects) {
                for entry in entries.flatten() {
                    let proj = entry.path();
                    if proj.is_dir() {
                        let jsonl = proj.join(format!("{sid}.jsonl"));
                        if jsonl.exists() {
                            targets.push(jsonl);
                        }
                        let dir = proj.join(sid);
                        if dir.exists() {
                            targets.push(dir);
                        }
                    }
                }
            }
        }
        for sub in ["file-history", "session-env"] {
            let p = home.join(sub).join(sid);
            if p.exists() {
                targets.push(p);
            }
        }

        let mut removed = Vec::new();
        let mut errors = Vec::new();
        for p in targets {
            let norm_p = normalize_path(&p);
            if !norm_p.starts_with(&home) {
                errors.push(format!("outside claude-home: {}", p.display()));
                continue;
            }
            let res = if norm_p.is_dir() {
                std::fs::remove_dir_all(&norm_p)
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
}
