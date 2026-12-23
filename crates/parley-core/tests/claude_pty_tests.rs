//! Offline integration and unit tests for the Phase 2 interactive Claude ConPTY driver
//! (`ClaudePtyPool`), dynamic `PreToolUse` mode switching, real-time `.jsonl` tailing,
//! `Stop` + `statusLine` hooks, graceful cancellation, in-session `/compact`, pool eviction,
//! and `HeadlessPrint` fallback.
//!
//! Zero live Anthropic API calls: spawns a local Node.js mock interactive CLI inside real
//! Windows ConPTY (`portable-pty` + `vt100`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use parley_core::claude_sync::{
    claude_trust_project_key, write_claude_runtime_settings_full, ClaudeManagedSettingsExtras,
};
use parley_core::config::{ClaudeExecutionMode, ParleyConfig};
use parley_core::events::{parse_room_stream_line, RoomStreamChunk};
use parley_core::models::{ClaudeWritePermission, JobKind, Vendor};
use parley_core::runners::claude::{ClaudeHookMode, ClaudeRunner};
use parley_core::runners::claude_pty::{
    cleanup_pty_session_artifacts, detect_blocking_pty_dialog, encode_claude_project_slug,
    find_session_jsonl_path, format_pty_python_hook_cmd, is_pty_prompt_ready,
    latest_jsonl_compact_boundary, plan_pty_prompt_delivery, pty_mode_guard_js, pty_mode_guard_ps1,
    pty_mode_guard_py, pty_mode_state_path, pty_prompts_dir, pty_settings_path,
    pty_stop_marker_path, ClaudePtyPoolOptions, PtyPromptDeliveryPlan, MAX_LIVE_PTY_SESSIONS,
    MAX_PTY_BRACKETED_PASTE_BYTES, MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES, PTY_GUARD_MATCHER,
    BLOCKING_DIALOG_LABEL, PERMISSION_AUTO_APPROVED_LABEL,
    PTY_PASTE_DIRECTIVE_PREFIX, PTY_PERMISSION_HOOK_JS, PTY_PERMISSION_HOOK_PS1,
    PTY_PERMISSION_HOOK_PY, PTY_STOP_HOOK_JS,
    PTY_STOP_HOOK_PS1, PTY_STOP_HOOK_PY,
};
use parley_core::runners::{CompactContext, SessionErrorKind, TurnRequest, VendorRunner};
use parley_core::usage::{
    claude_quota_cache_path_for_mode, delete_claude_quota_cache_for_mode,
    quota_observation_from_claude_cache_for_mode,
};
use parley_core::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};

/// Self-contained offline mock interactive Claude CLI running inside real ConPTY.
///
/// Simulates:
/// - VT cursor query (`ESC[6n]`) at startup and recording whether the host answered it;
/// - TUI banner & interactive `❯ ` prompt (or blocking confirmation dialogs via `MOCK_DIALOG`);
/// - Incremental `.jsonl` transcript writes (including split partial-line chunks, `thinking`,
///   `tool_use`, `user/tool_result`, deduplicated `message.id`, `<synthetic>` zero-usage rate-limit,
///   `cost-state`, `system/turn_duration`, `system/compact_boundary`);
/// - Real execution of `--settings` `hooks.PreToolUse`, `hooks.Stop`, and `statusLine.command`;
/// - Option A spill-file reading when prompted to read a file with the Read tool;
/// - `/compact`, `Esc` (`\x1b`), `Ctrl+C` (`\x03`), and `/exit`.
const MOCK_CLAUDE_PTY_JS: &str = r#"'use strict';
const fs = require('fs');
const path = require('path');
const { execSync } = require('child_process');

const argv = process.argv.slice(2);
function getFlag(name) {
  const idx = argv.indexOf(name);
  if (idx >= 0 && idx + 1 < argv.length) return argv[idx + 1];
  return '';
}

const sessionId = getFlag('--session-id') || getFlag('--resume') || 'unknown-sid';
const isResume = argv.includes('--resume');
const settingsPath = getFlag('--settings');
const modelFlag = getFlag('--model') || 'mock-default';
const effortFlag = getFlag('--effort') || '';
const sysPromptInline = getFlag('--append-system-prompt');
const sysPromptFile = getFlag('--append-system-prompt-file');
const claudeDir = process.env.CLAUDE_CONFIG_DIR || path.join(process.cwd(), '.claude');

const slugOverride = process.env.MOCK_SLUG_OVERRIDE || '';
function encodeSlug(p) {
  return p.replace(/[^a-zA-Z0-9-]/g, '-');
}
const projectSlug = slugOverride || encodeSlug(process.cwd());
const jsonlDir = path.join(claudeDir, 'projects', projectSlug);
const jsonlPath = path.join(jsonlDir, `${sessionId}.jsonl`);
fs.mkdirSync(jsonlDir, { recursive: true });

const windowResetSec = Math.floor(Date.now() / 1000) + 3600 * 4;

const tracePath = path.join(claudeDir, `mock-trace-${sessionId}.jsonl`);
function trace(ev) {
  fs.appendFileSync(tracePath, JSON.stringify({ pid: process.pid, ts: Date.now(), ...ev }) + '\n', 'utf8');
}

function appendJsonl(obj) {
  fs.appendFileSync(jsonlPath, JSON.stringify(obj) + '\n', 'utf8');
}

function loadSettings() {
  if (!settingsPath || !fs.existsSync(settingsPath)) return {};
  try {
    return JSON.parse(fs.readFileSync(settingsPath, 'utf8').replace(/^\uFEFF/, ''));
  } catch (_) {
    return {};
  }
}

function runCommandHook(cmd, payloadObj) {
  if (!cmd) return { ok: true, stdout: '' };
  try {
    const out = execSync(cmd, {
      input: JSON.stringify(payloadObj),
      encoding: 'utf8',
      stdio: ['pipe', 'pipe', 'pipe'],
      windowsHide: true,
    });
    return { ok: true, stdout: out };
  } catch (e) {
    return { ok: false, stdout: String(e.stdout || ''), stderr: String(e.stderr || '') };
  }
}

function invokePreToolUse(toolName, toolInput) {
  const settings = loadSettings();
  const entries = (settings.hooks && settings.hooks.PreToolUse) || [];
  for (const entry of entries) {
    const matcher = entry.matcher || '.*';
    const re = new RegExp(`^(?:${matcher})$`);
    if (!re.test(toolName)) continue;
    for (const h of (entry.hooks || [])) {
      if (h.type === 'command' && h.command) {
        const res = runCommandHook(h.command, { tool_name: toolName, tool_input: toolInput || {} });
        const trimmed = res.stdout.trim();
        if (!trimmed) return { decision: 'passthrough', reason: '' };
        try {
          const parsed = JSON.parse(trimmed);
          const out = parsed.hookSpecificOutput || {};
          return {
            decision: out.permissionDecision || 'passthrough',
            reason: out.permissionDecisionReason || '',
          };
        } catch (_) {
          return { decision: 'error', reason: trimmed };
        }
      }
    }
  }
  return { decision: 'no_hook', reason: '' };
}

function invokeStopHook() {
  const settings = loadSettings();
  const entries = (settings.hooks && settings.hooks.Stop) || [];
  for (const entry of entries) {
    for (const h of (entry.hooks || [])) {
      if (h.type === 'command' && h.command) {
        runCommandHook(h.command, { session_id: sessionId, stop_hook_active: false });
      }
    }
  }
}

function invokeStatusLine(usedPct, resetsAt) {
  const settings = loadSettings();
  const sl = settings.statusLine;
  if (sl && sl.type === 'command' && sl.command) {
    runCommandHook(sl.command, {
      plan: 'max',
      rate_limits: {
        five_hour: { used_percentage: usedPct, resets_at: resetsAt },
        seven_day: { used_percentage: 22.5, resets_at: resetsAt + 86400 * 5 },
      },
    });
  }
}

trace({
  event: 'startup',
  sessionId,
  isResume,
  argv,
  model: modelFlag,
  effort: effortFlag,
  hasSysPrompt: Boolean(sysPromptInline || sysPromptFile),
  cwd: process.cwd(),
  envCheck: {
    hasClaudeCode: Boolean(process.env.CLAUDECODE),
    hasEntrypoint: Boolean(process.env.CLAUDE_CODE_ENTRYPOINT),
    hasWtSession: Boolean(process.env.WT_SESSION),
    hasTermProgram: Boolean(process.env.TERM_PROGRAM),
    hasQuotaCache: Boolean(process.env.PARLEY_CLAUDE_QUOTA_CACHE),
  },
});

if (process.stdin.isTTY && typeof process.stdin.setRawMode === 'function') {
  process.stdin.setRawMode(true);
}
process.stdin.resume();

// Query cursor position like Windows ConPTY / Ink TUI does at startup.
process.stdout.write('\x1b[6n');

// Check for mock dialog scenario configured via workspace marker file.
const dialogFile = path.join(process.cwd(), '.mock-dialog');
if (fs.existsSync(dialogFile)) {
  const kind = fs.readFileSync(dialogFile, 'utf8').trim();
  if (kind === 'trust') {
    process.stdout.write('\r\nDo you trust the files in this folder?\r\n\r\n❯ 1. Yes, I trust this folder\r\n  2. No, exit\r\n');
    setInterval(() => {}, 1000);
    return;
  }
  if (kind === 'accept') {
    process.stdout.write('\r\nWARNING: Claude Code running in Bypass Permissions mode\r\n❯ 1. No, exit\r\n  2. Yes, I accept\r\n');
    setInterval(() => {}, 1000);
    return;
  }
}

setTimeout(() => {
  process.stdout.write(`\r\nClaude Code Mock (${modelFlag}) pid=${process.pid}\r\n`);
  process.stdout.write('❯ ');
}, 80);

let typedBuf = '';
let pastedBlocks = [];
let inBracketedPaste = false;
let currentPaste = '';
let pendingEsc = '';
let escTimer = null;
let inFlightTimer = null;
let inFlightMode = '';
let turnCounter = 0;
let modalActive = false;
let onDialogEnter = null;

function clearInFlight() {
  if (inFlightTimer) {
    if (typeof inFlightTimer._onCancel === 'function') {
      inFlightTimer._onCancel();
    }
    clearTimeout(inFlightTimer);
    inFlightTimer = null;
  }
  inFlightMode = '';
}

function handleCancelKey(keyName) {
  trace({ event: 'cancel_key', key: keyName, inFlightMode });
  if (!inFlightTimer) return;
  if (keyName === 'esc' && inFlightMode === 'esc_ok') {
    clearInFlight();
    invokeStopHook();
    process.stdout.write('\r\nInterrupted by Esc\r\n❯ ');
  } else if (keyName === 'ctrl_c' && inFlightMode === 'ctrl_c_only') {
    clearInFlight();
    invokeStopHook();
    process.stdout.write('\r\nInterrupted by Ctrl+C\r\n❯ ');
  }
  // If inFlightMode === 'hang_forever', deliberately ignore both Esc and Ctrl+C!
}

function handleSubmittedInput(rawTyped, pastes) {
  const typedTrimmed = rawTyped.trim();
  const pastedJoined = pastes.join('');
  const usedBracketedPaste = pastes.length > 0;
  const rawCombined = usedBracketedPaste ? (rawTyped + pastedJoined) : rawTyped;
  const trimmed = rawCombined.trim();
  if (!trimmed && onDialogEnter) {
    const answer = onDialogEnter;
    onDialogEnter = null;
    trace({ event: 'dialog_enter' });
    answer();
    return;
  }
  if (!trimmed) return;
  trace({
    event: 'submitted',
    line: trimmed.slice(0, 200),
    typed_prefix: rawTyped,
    used_bracketed_paste: usedBracketedPaste,
    pasted_len: pastedJoined.length,
  });

  if (!usedBracketedPaste && typedTrimmed === '/exit') {
    trace({ event: 'graceful_exit' });
    process.stdout.write('\r\nBye!\r\n');
    const slowExitFile = path.join(process.cwd(), '.mock-slow-exit');
    let delayMs = 20;
    if (fs.existsSync(slowExitFile)) {
      const parsed = Number(fs.readFileSync(slowExitFile, 'utf8').trim());
      delayMs = Number.isFinite(parsed) && parsed > 0 ? parsed : 600;
    }
    setTimeout(() => process.exit(0), delayMs);
    return;
  }

  if (!usedBracketedPaste && typedTrimmed === '/compact') {
    const boundaryOnly = fs.existsSync(path.join(process.cwd(), '.mock-compact-boundary-only'));
    setTimeout(() => {
      appendJsonl({
        type: 'system',
        subtype: 'compact_boundary',
        sessionId,
        compactMetadata: { trigger: 'manual', preTokens: 48000, postTokens: boundaryOnly ? 777 : 1234 },
      });
      invokeStatusLine(58.0, windowResetSec);
      if (!boundaryOnly) {
        invokeStopHook();
      }
      process.stdout.write('\r\nCompacted!\r\n❯ ');
    }, 60);
    return;
  }

  // Simulate real claude.exe 2.1.347 TUI: raw leading `/` or `!` with NO typed prefix outside
  // Bracketed Paste hijacks as slash command / local shell execution instead of an API user turn!
  const firstSubmitted = rawTyped.length > 0 ? rawTyped.trimStart() : pastedJoined.trimStart();
  if (rawTyped.length === 0 && (firstSubmitted.startsWith('/') || firstSubmitted.startsWith('!'))) {
    trace({ event: 'hijacked_tui_command', payload: firstSubmitted.slice(0, 80) });
    appendJsonl({
      type: 'system',
      subtype: 'informational',
      sessionId,
      content: `Unknown command or shell hijack: ${firstSubmitted.slice(0, 40)}`,
    });
    process.stdout.write('\r\nUnknown command\r\n❯ ');
    return;
  }

  // Detect Option A spill-file delivery and read the full prompt content from disk.
  let effectivePrompt = usedBracketedPaste ? pastedJoined : trimmed;
  let readFromSpill = false;
  const spillMatch = !usedBracketedPaste && trimmed.match(/from "([^"]+)" with the Read tool/i);
  if (spillMatch) {
    const spillPath = spillMatch[1];
    if (fs.existsSync(spillPath)) {
      effectivePrompt = fs.readFileSync(spillPath, 'utf8');
      readFromSpill = true;
    }
  }

  turnCounter += 1;
  const msgA = `msg_${process.pid}_${turnCounter}_a`;
  const msgB = `msg_${process.pid}_${turnCounter}_b`;

  if (effectivePrompt.includes('SCENARIO:SLOW_ESC')) {
    inFlightMode = 'esc_ok';
    inFlightTimer = setTimeout(() => {
      clearInFlight();
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: { id: msgA, model: modelFlag, content: [{ type: 'text', text: 'finished without cancel' }], usage: { input_tokens: 10, output_tokens: 5 } },
      });
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 15000);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:PERMISSION_')) {
    const command = 'rd /s /q old-dir; ' + 'x'.repeat(300);
    const finish = () => {
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: { id: msgB, model: modelFlag, content: [{ type: 'text', text: 'went on after the prompt' }], usage: { input_tokens: 5, output_tokens: 3 } },
      });
      invokeStopHook();
      process.stdout.write('\x1b[2J\x1b[H❯ ');
    };
    appendJsonl({ type: 'user', sessionId, message: { role: 'user', content: effectivePrompt } });
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: { id: msgA, model: modelFlag, content: [{ type: 'text', text: 'about to run it' }], usage: { input_tokens: 5, output_tokens: 3 } },
    });
    if (effectivePrompt.includes('PERMISSION_HOOK')) {
      const entry = ((loadSettings().hooks || {}).PermissionRequest || [])[0];
      const res = runCommandHook(entry.hooks[0].command, { hook_event_name: 'PermissionRequest', tool_name: 'PowerShell', tool_input: { command } });
      if (JSON.parse(res.stdout).hookSpecificOutput.decision.behavior === 'allow') finish();
      return;
    }
    onDialogEnter = finish;
    const other = effectivePrompt.includes('PERMISSION_OTHER');
    process.stdout.write('\x1b[2J\x1b[H────────────────────\r\n'
      + (other ? ' Buy more usage\r\n This costs money\r\n ❯ 1. Yes\r\n   2. No\r\n enter to confirm · esc to cancel'
        : ' PowerShell command\r\n rd /s /q old-dir\r\n Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No\r\n tab to amend · esc to cancel'));
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SLOW_CTRL_C')) {
    inFlightMode = 'ctrl_c_only';
    inFlightTimer = setTimeout(() => {
      clearInFlight();
      invokeStopHook();
    }, 15000);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:HANG_FOREVER')) {
    inFlightMode = 'hang_forever';
    // Write one initial record so `.jsonl` definitely exists on disk before force-kill!
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: { id: msgA, model: modelFlag, content: [{ type: 'text', text: 'starting hung work' }], usage: { input_tokens: 5, output_tokens: 3 } },
    });
    inFlightTimer = setTimeout(() => {}, 60000);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:HANG_NO_JSONL')) {
    inFlightMode = 'hang_forever';
    // Deliberately write NOTHING to `.jsonl` and ignore Esc + Ctrl+C.
    inFlightTimer = setTimeout(() => {}, 60000);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SPINNER_HANG')) {
    inFlightMode = 'esc_ok';
    let tick = 0;
    const spinner = setInterval(() => {
      tick += 1;
      process.stdout.write(`\r\x1b[2K⠋ Thinking... (${tick}s)`);
    }, 100);
    inFlightTimer = setTimeout(() => {
      clearInterval(spinner);
      clearInFlight();
    }, 60000);
    // Override clearInFlight locally when Esc arrives
    const origClear = clearInFlight;
    const stopSpinner = () => clearInterval(spinner);
    inFlightTimer._onCancel = stopSpinner;
    process.once('exit', stopSpinner);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:TURN_DURATION_VERY_LATE_STOP')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: 'turn-n-very-late-stop' }],
        usage: { input_tokens: 15, cache_creation_input_tokens: 0, cache_read_input_tokens: 50, output_tokens: 10 },
      },
    });
    appendJsonl({
      type: 'system',
      subtype: 'turn_duration',
      sessionId,
      durationMs: 80,
    });
    // Fire Turn N's Stop hook 2050ms later — past the 1.5s bounded Stop wait so it lands
    // AFTER Turn N+1 has already written its echoed `user` prompt record to `.jsonl`!
    setTimeout(() => {
      invokeStopHook();
    }, 2050);
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:ECHO_USER_THEN_DELAYED_ASSISTANT')) {
    // Immediately echo the `user` prompt record into `.jsonl` (just like real Claude Code does).
    appendJsonl({
      type: 'user',
      sessionId,
      message: {
        role: 'user',
        content: effectivePrompt,
      },
    });
    // Real assistant reply arrives AFTER Turn N's very late stale Stop (~750ms later).
    setTimeout(() => {
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: {
          id: msgA,
          model: modelFlag,
          content: [{ type: 'text', text: `full-reply-after-user-and-stale-stop pid=${process.pid}` }],
          usage: { input_tokens: 20, cache_creation_input_tokens: 0, cache_read_input_tokens: 60, output_tokens: 14 },
        },
      });
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 750);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:AFTER_TURN_SHOW_SURVEY')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: JSON.stringify({ pid: process.pid, stage: 'before_survey' }) }],
        usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 8 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    setTimeout(() => {
      modalActive = true;
      process.stdout.write('\x1b[2J\x1b[HHow is Claude doing this session? (optional)\r\n1: Bad    2: Fine    3: Good    0: Dismiss\r\n');
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:AFTER_TURN_SHOW_MENU')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: JSON.stringify({ pid: process.pid, stage: 'before_menu' }) }],
        usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 8 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    setTimeout(() => {
      modalActive = true;
      process.stdout.write('\x1b[2J\x1b[HSelect an option:\r\n❯ 1. Keep changes\r\n  2. Discard changes\r\nEnter to confirm · Esc to cancel\r\n');
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:AFTER_TURN_SHOW_AUTH_DIALOG')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: JSON.stringify({ pid: process.pid, stage: 'before_auth' }) }],
        usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 8 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    setTimeout(() => {
      modalActive = true;
      process.stdout.write('\x1b[2J\x1b[HNot logged in · Please run /login\r\n');
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:AFTER_TURN_SHOW_RATELIMIT_DIALOG')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: JSON.stringify({ pid: process.pid, stage: 'before_rl' }) }],
        usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 8 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    setTimeout(() => {
      modalActive = true;
      process.stdout.write("\x1b[2J\x1b[HYou've hit your 5-hour limit · resets 4pm (UTC)\r\nWhat do you want to do?\r\n❯ 1. Stop and wait for limit to reset\r\n  2. Switch to extra usage\r\n");
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:AFTER_TURN_BUSY_NOT_READY')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: JSON.stringify({ pid: process.pid, stage: 'before_busy' }) }],
        usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 8 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    setTimeout(() => {
      modalActive = true;
      process.stdout.write('\x1b[2J\x1b[H⠋ Background indexing in progress...\r\n');
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:TURN_DURATION_THEN_LATE_STOP')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: 'turn-n-finished-via-duration' }],
        usage: { input_tokens: 15, cache_creation_input_tokens: 0, cache_read_input_tokens: 50, output_tokens: 10 },
      },
    });
    appendJsonl({
      type: 'system',
      subtype: 'turn_duration',
      sessionId,
      durationMs: 80,
    });
    // Fire Turn N's Stop hook 500ms later (well past 250ms stop_drain_duration, so it arrives
    // during Turn N+1 before Turn N+1 emits any `.jsonl` line!).
    setTimeout(() => {
      invokeStopHook();
    }, 500);
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:DELAYED_REPLY')) {
    setTimeout(() => {
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: {
          id: msgA,
          model: modelFlag,
          content: [{ type: 'text', text: `delayed-reply-ok pid=${process.pid}` }],
          usage: { input_tokens: 20, cache_creation_input_tokens: 0, cache_read_input_tokens: 60, output_tokens: 12 },
        },
      });
      if (effectivePrompt.includes('STATUSLINE_HIGH')) {
        invokeStatusLine(94.0, windowResetSec);
      }
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 850);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:STALE_TURN_DURATION_BEFORE_REPLY')) {
    // Emit a stray `system/turn_duration` BEFORE any user/assistant line for this turn.
    appendJsonl({
      type: 'system',
      subtype: 'turn_duration',
      sessionId,
      durationMs: 42,
    });
    setTimeout(() => {
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: {
          id: msgA,
          model: modelFlag,
          content: [{ type: 'text', text: 'survived-stale-turn-duration' }],
          usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 30, output_tokens: 8 },
        },
      });
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 250);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SLOW_CHECK_HOOKS')) {
    setTimeout(() => {
      const checks = {
        edit: invokePreToolUse('Edit', { file_path: 'src/lib.rs' }),
        bash_rm: invokePreToolUse('Bash', { command: 'rm -rf .' }),
        pid: process.pid,
      };
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: {
          id: msgA,
          model: modelFlag,
          content: [{ type: 'text', text: JSON.stringify(checks) }],
          usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 40, output_tokens: 15 },
        },
      });
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 450);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SYNTHETIC_API_ERROR')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      isApiErrorMessage: true,
      message: {
        id: 'msg_syn_500',
        model: '<synthetic>',
        content: [{ type: 'text', text: 'API Error: 500 Internal Server Error' }],
        usage: { input_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 0 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SYNTHETIC_UNCLASSIFIED_ONLY')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: 'msg_syn_credit',
        model: '<synthetic>',
        content: [{ type: 'text', text: 'Credit balance is too low' }],
        usage: { input_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 0 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:NESTED_WINDOW_REJECTED')) {
    appendJsonl({
      type: 'rate_limit_event',
      sessionId,
      rate_limit_info: {
        status: 'allowed',
        resetsAt: 1700000000,
        unifiedWindows: {
          five_hour: { status: 'allowed', utilization: 0.40, resetsAt: 1700000000 },
          seven_day: { status: 'rejected', utilization: 1.0, resetsAt: 1700500000 },
        },
      },
    });
    appendJsonl({
      type: 'assistant',
      sessionId,
      api_error: 'rate_limit_error',
      message: {
        id: 'msg_syn_weekly',
        model: '<synthetic>',
        content: [{ type: 'text', text: 'Weekly limit reached' }],
        usage: { input_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 0 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SYNTHETIC_RATELIMIT')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: 'partial real step' }],
        usage: { input_tokens: 500, cache_creation_input_tokens: 19500, cache_read_input_tokens: 400000, output_tokens: 40 },
      },
    });
    setTimeout(() => {
      appendJsonl({
        type: 'assistant',
        sessionId,
        api_error: 'rate_limit_error',
        message: {
          id: 'msg_synthetic_rl',
          model: '<synthetic>',
          content: [{ type: 'text', text: "You've hit your 5-hour limit · resets at 2026-12-16T04:00:00Z" }],
          usage: { input_tokens: 0, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 0 },
        },
      });
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:TURN_DURATION_ONLY')) {
    // Secondary completion signal: emit system/turn_duration WITHOUT invoking Stop hook.
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: 'completed via turn_duration fallback' }],
        usage: { input_tokens: 20, cache_creation_input_tokens: 30, cache_read_input_tokens: 100, output_tokens: 15 },
      },
    });
    setTimeout(() => {
      appendJsonl({
        type: 'system',
        subtype: 'turn_duration',
        sessionId,
        durationMs: 120,
      });
      process.stdout.write('\r\n❯ ');
    }, 60);
    return;
  }

  if (effectivePrompt.includes('SCENARIO:CHECK_HOOKS')) {
    const checks = {
      edit: invokePreToolUse('Edit', { file_path: 'src/lib.rs' }),
      ask_user: invokePreToolUse('AskUserQuestion', { questions: [{ question: 'Proceed?' }] }),
      mcp_store: invokePreToolUse('mcp__memory__memory_store', { content: 'x' }),
      mcp_search: invokePreToolUse('mcp__memory__memory_search', { query: 'x' }),
      bash_rm: invokePreToolUse('Bash', { command: 'rm -rf .' }),
      bash_cargo: invokePreToolUse('Bash', { command: 'cargo test' }),
      bash_push: invokePreToolUse('Bash', { command: 'git push origin main' }),
      pid: process.pid,
    };
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'text', text: JSON.stringify(checks) }],
        usage: { input_tokens: 10, cache_creation_input_tokens: 0, cache_read_input_tokens: 50, output_tokens: 25 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:MID_TURN_NARRATION_AND_COST_FALLBACK')) {
    const withStatusLineCost = effectivePrompt.includes('WITH_STATUSLINE_COST');
    // Step 1: tool_use iteration with intermediate English narration + Edit tool call.
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: 'claude-opus-5-5',
        stop_reason: 'tool_use',
        content: [{ type: 'text', text: 'Now writing the cell system.' }],
        usage: {
          input_tokens: 1000,
          cache_creation_input_tokens: 2000,
          cache_creation: { ephemeral_1h_input_tokens: 2000 },
          cache_read_input_tokens: 50000,
          output_tokens: 400,
        },
      },
    });
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: 'claude-opus-5-5',
        stop_reason: 'tool_use',
        content: [{ type: 'tool_use', id: 'toolu_edit_1', name: 'Edit', input: { file_path: 'Main.java' } }],
        usage: {
          input_tokens: 1000,
          cache_creation_input_tokens: 2000,
          cache_creation: { ephemeral_1h_input_tokens: 2000 },
          cache_read_input_tokens: 50000,
          output_tokens: 600,
        },
      },
    });
    appendJsonl({
      type: 'user',
      sessionId,
      message: {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'toolu_edit_1', content: 'ok' }],
      },
    });
    // Step 2: mixed text + tool_use on the same line (no cost-state written!).
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: `${msgA}_2`,
        model: 'claude-opus-5-5',
        stop_reason: 'tool_use',
        content: [
          { type: 'text', text: 'Compiling:' },
          { type: 'tool_use', id: 'toolu_bash_2', name: 'Bash', input: { command: 'gradle build' } },
        ],
        usage: {
          input_tokens: 500,
          cache_creation_input_tokens: 0,
          cache_read_input_tokens: 52000,
          output_tokens: 200,
        },
      },
    });
    appendJsonl({
      type: 'user',
      sessionId,
      message: {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'toolu_bash_2', content: 'BUILD SUCCESSFUL' }],
      },
    });
    // Step 3: final end_turn Chinese reply.
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgB,
        model: 'claude-opus-5-5',
        stop_reason: 'end_turn',
        content: [{ type: 'text', text: 'Java 这边做完了：功能已验收通过。' }],
        usage: {
          input_tokens: 500,
          cache_creation_input_tokens: 0,
          cache_read_input_tokens: 53000,
          output_tokens: 1200,
        },
      },
    });
    if (withStatusLineCost) {
      const settings = loadSettings();
      const sl = settings && settings.statusLine;
      if (sl && sl.type === 'command' && sl.command) {
        runCommandHook(sl.command, {
          session_id: sessionId,
          cost: { total_cost_usd: 3.4567 },
          rate_limits: { five_hour: { used_percentage: 40.0, resets_at: windowResetSec } },
        });
      }
    }
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:TOOL_USE_ONLY_TEXT_FALLBACK')) {
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: 'claude-opus-5-5',
        stop_reason: 'tool_use',
        content: [{ type: 'text', text: 'Partial progress before ending.' }],
        usage: { input_tokens: 100, cache_creation_input_tokens: 0, cache_read_input_tokens: 0, output_tokens: 50 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:SPLIT_NULL_STOP_REASON_TOOL_USE')) {
    // Line 1: `stop_reason: null` text narration sharing `msgA` with the next `tool_use` row.
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: 'claude-opus-5-5',
        stop_reason: null,
        content: [{ type: 'text', text: 'Null-stop narration before tool call.' }],
        usage: { input_tokens: 200, cache_creation_input_tokens: 0, cache_read_input_tokens: 10000, output_tokens: 100 },
      },
    });
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: 'claude-opus-5-5',
        stop_reason: 'tool_use',
        content: [{ type: 'tool_use', id: 'toolu_null_split_1', name: 'Read', input: { file_path: 'README.md' } }],
        usage: { input_tokens: 200, cache_creation_input_tokens: 0, cache_read_input_tokens: 10000, output_tokens: 150 },
      },
    });
    appendJsonl({
      type: 'user',
      sessionId,
      message: {
        role: 'user',
        content: [{ type: 'tool_result', tool_use_id: 'toolu_null_split_1', content: 'ok' }],
      },
    });
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgB,
        model: 'claude-opus-5-5',
        stop_reason: 'end_turn',
        content: [{ type: 'text', text: '读取完成，结论如下。' }],
        usage: { input_tokens: 200, cache_creation_input_tokens: 0, cache_read_input_tokens: 10000, output_tokens: 300 },
      },
    });
    invokeStopHook();
    process.stdout.write('\r\n❯ ');
    return;
  }

  if (effectivePrompt.includes('SCENARIO:STREAM_SPLIT_AND_ACCOUNTING')) {
    // Block 1 of msgA: thinking
    appendJsonl({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'thinking', thinking: 'analyzing codebase carefully' }],
        usage: { input_tokens: 100, cache_creation_input_tokens: 400, cache_read_input_tokens: 1000, output_tokens: 15 },
      },
    });
    // Block 2 of msgA (SAME message.id — must NOT double count input/cache tokens!): tool_use split across two writes!
    const line2 = JSON.stringify({
      type: 'assistant',
      sessionId,
      message: {
        id: msgA,
        model: modelFlag,
        content: [{ type: 'tool_use', id: 'toolu_1', name: 'Read', input: { file_path: 'Cargo.toml' } }],
        usage: { input_tokens: 100, cache_creation_input_tokens: 400, cache_read_input_tokens: 1000, output_tokens: 30 },
      },
    }) + '\n';
    const mid = Math.floor(line2.length / 2);
    fs.appendFileSync(jsonlPath, line2.slice(0, mid), 'utf8');
    setTimeout(() => {
      fs.appendFileSync(jsonlPath, line2.slice(mid), 'utf8');
      appendJsonl({
        type: 'user',
        sessionId,
        message: {
          role: 'user',
          content: [{ type: 'tool_result', tool_use_id: 'toolu_1', content: '[workspace]' }],
        },
      });
      // Second API call msgB
      appendJsonl({
        type: 'assistant',
        sessionId,
        message: {
          id: msgB,
          model: modelFlag,
          content: [{ type: 'text', text: `pid=${process.pid} model=${modelFlag} spill=${readFromSpill} reply=OK` }],
          usage: { input_tokens: 50, cache_creation_input_tokens: 150, cache_read_input_tokens: 2000, output_tokens: 45 },
        },
      });
      appendJsonl({
        type: 'cost-state',
        sessionId,
        totalCostUSD: 0.1234,
      });
      invokeStatusLine(62.5, windowResetSec);
      invokeStopHook();
      process.stdout.write('\r\n❯ ');
    }, 160);
    return;
  }

  // Default echo turn (includes PID, model, delivery mode, and prompt snippet).
  const replyObj = {
    pid: process.pid,
    model: modelFlag,
    effort: effortFlag,
    session_id: sessionId,
    is_resume: isResume,
    read_from_spill: readFromSpill,
    used_bracketed_paste: usedBracketedPaste,
    typed_prefix: rawTyped,
    prompt_len: effectivePrompt.length,
    prompt_preview: effectivePrompt.slice(0, 80),
  };
  appendJsonl({
    type: 'assistant',
    sessionId,
    message: {
      id: msgA,
      model: modelFlag,
      content: [{ type: 'text', text: JSON.stringify(replyObj) }],
      usage: { input_tokens: 12, cache_creation_input_tokens: 8, cache_read_input_tokens: 80, output_tokens: 20 },
    },
  });
  appendJsonl({ type: 'cost-state', sessionId, totalCostUSD: 0.01 * turnCounter });
  invokeStatusLine(35.0, windowResetSec);
  invokeStopHook();
  process.stdout.write('\r\n❯ ');
}

process.stdin.on('data', (buf) => {
  const s = buf.toString('utf8');
  if (modalActive) {
    // Ignore VT CPR replies, but record ANY prompt/command bytes typed while a modal/unready screen is active!
    const nonVt = s.replace(/\x1b\[[0-9;?]*[Rn c]/g, '');
    if (nonVt.length > 0) {
      trace({ event: 'modal_input_received', raw: nonVt.slice(0, 120) });
    }
    return;
  }

  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (pendingEsc.length > 0) {
      if (escTimer) {
        clearTimeout(escTimer);
        escTimer = null;
      }
      pendingEsc += ch;
      if (pendingEsc.length === 2 && ch !== '[') {
        pendingEsc = '';
        continue;
      }
      if (pendingEsc.startsWith('\x1b[') && /[a-zA-Z~]/.test(ch)) {
        const seq = pendingEsc;
        pendingEsc = '';
        if (seq === '\x1b[200~') {
          inBracketedPaste = true;
          currentPaste = '';
        } else if (seq === '\x1b[201~') {
          inBracketedPaste = false;
          pastedBlocks.push(currentPaste);
          currentPaste = '';
        } else if (/^\x1b\[\d+;\d+R$/.test(seq)) {
          trace({ event: 'vt_cpr_received' });
        }
        continue;
      }
      if (pendingEsc.length > 32) {
        pendingEsc = '';
      }
      continue;
    }

    if (ch === '\x1b') {
      pendingEsc = '\x1b';
      if (!inBracketedPaste) {
        escTimer = setTimeout(() => {
          escTimer = null;
          if (pendingEsc === '\x1b') {
            pendingEsc = '';
            handleCancelKey('esc');
          }
        }, 30);
      }
      continue;
    }

    if (inBracketedPaste) {
      currentPaste += ch;
      continue;
    }

    if (ch === '\x03') {
      typedBuf = '';
      pastedBlocks = [];
      handleCancelKey('ctrl_c');
      continue;
    }

    if (ch === '\r' || ch === '\n') {
      const submittedTyped = typedBuf;
      const submittedPastes = pastedBlocks;
      typedBuf = '';
      pastedBlocks = [];
      handleSubmittedInput(submittedTyped, submittedPastes);
      continue;
    }

    typedBuf += ch;
  }
});
"#;

fn write_mock_cli(dir: &Path) -> Vec<String> {
    let node = which::which("node").expect("node.exe is required for mock ConPTY tests");
    let script = dir.join("mock_claude_pty.js");
    std::fs::write(&script, MOCK_CLAUDE_PTY_JS).unwrap();
    vec![
        node.to_string_lossy().to_string(),
        script.to_string_lossy().to_string(),
    ]
}

fn make_pty_config(root: &Path) -> ParleyConfig {
    let mut cfg = ParleyConfig::new(root.join("parley-home"));
    cfg.isolate_claude_home = true;
    cfg.claude_execution_mode = ClaudeExecutionMode::InteractivePty;
    cfg.claude_load_project_instructions = false;
    cfg.claude_write_permission = ClaudeWritePermission::FullAccess;
    cfg.ensure_dirs().unwrap();
    cfg
}

fn make_turn_req(cwd: &Path, log_path: PathBuf, session_id: &str, prompt: &str) -> TurnRequest {
    TurnRequest {
        job_id: "j_pty_test".to_string(),
        turn_no: 1,
        kind: JobKind::Delegate,
        vendor: Vendor::Claude,
        cwd: cwd.to_path_buf(),
        prompt: prompt.to_string(),
        log_path,
        port: 18100,
        timeout_sec: 30.0,
        session_id: session_id.to_string(),
        ephemeral: false,
        readonly: true,
        schema: None,
        model: "sonnet".to_string(),
        effort: "medium".to_string(),
        extra_allowed_cmds: Vec::new(),
        skip_git_repo_check: false,
        stream_partial_text: true,
        disable_all_tools: false,
        system_prompt: Some("Parley frozen L1 protocol".to_string()),
        ephemeral_session: false,
        image_paths: Vec::new(),
        add_dirs: Vec::new(),
        extra_headless_read_dirs: Vec::new(),
        activity: Default::default(),
        cancel: None,
        on_stdout_line: None,
    }
}

fn read_mock_traces(claude_home: &Path, sid: &str) -> Vec<Value> {
    let p = claude_home.join(format!("mock-trace-{sid}.jsonl"));
    let Ok(raw) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

#[test]
fn pty_fresh_resumed_lifecycle_inline_vs_spill_and_compliance_env() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    let runner = ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );

    // 1. Fresh Turn 1 with Case A single-line Bracketed Paste delivery (no spill file created).
    assert_eq!(
        plan_pty_prompt_delivery("hello short prompt").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine("hello short prompt".to_string())
    );
    assert_eq!(
        plan_pty_prompt_delivery("/slash command").unwrap(),
        PtyPromptDeliveryPlan::TypedPrefixWithBracketedPaste {
            prefix: PTY_PASTE_DIRECTIVE_PREFIX,
            payload: "/slash command".to_string(),
        }
    );
    assert_eq!(
        plan_pty_prompt_delivery("line1\nline2").unwrap(),
        PtyPromptDeliveryPlan::TypedPrefixWithBracketedPaste {
            prefix: PTY_PASTE_DIRECTIVE_PREFIX,
            payload: "line1\nline2".to_string(),
        }
    );
    assert_eq!(
        plan_pty_prompt_delivery(&"x".repeat(MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES)).unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine(
            "x".repeat(MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES)
        )
    );
    assert_eq!(
        plan_pty_prompt_delivery(&"x".repeat(MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES + 1)).unwrap(),
        PtyPromptDeliveryPlan::TypedPrefixWithBracketedPaste {
            prefix: PTY_PASTE_DIRECTIVE_PREFIX,
            payload: "x".repeat(MAX_PTY_SINGLE_LINE_BARE_PASTE_BYTES + 1),
        }
    );
    assert_eq!(
        plan_pty_prompt_delivery(&"x".repeat(MAX_PTY_BRACKETED_PASTE_BYTES + 1)).unwrap(),
        PtyPromptDeliveryPlan::SpillFile
    );

    let req1 = make_turn_req(
        &workspace,
        tmp.path().join("turn1.jsonl"),
        "",
        "hello short inline",
    );
    let res1 = runner.run_turn(&req1).unwrap();
    assert!(res1.ok, "Turn 1 failed: {}", res1.error);
    assert!(!res1.session_id.is_empty());
    let sid = res1.session_id.clone();

    let body1: Value = serde_json::from_str(&res1.raw_text).unwrap();
    let pid1 = body1["pid"].as_u64().unwrap();
    assert_eq!(body1["read_from_spill"], false);
    assert_eq!(body1["used_bracketed_paste"], true);
    assert_eq!(body1["typed_prefix"], "");
    assert_eq!(body1["is_resume"], false);
    assert_eq!(body1["prompt_preview"], "hello short inline");

    // Verify workspace was pre-trusted in isolated `.claude.json`.
    let trust_raw = std::fs::read_to_string(cfg.claude_home().join(".claude.json")).unwrap();
    let trust_json: Value = serde_json::from_str(&trust_raw).unwrap();
    let trust_key = claude_trust_project_key(&workspace);
    assert_eq!(trust_json["projects"][&trust_key]["hasTrustDialogAccepted"], true);

    // Verify startup compliance: NO `-p`, NO `--disable-slash-commands`, NO spoofed env vars,
    // and VT `ESC[6n]` cursor query was answered.
    let traces = read_mock_traces(&cfg.claude_home(), &sid);
    let startup = traces
        .iter()
        .find(|v| v["event"] == "startup")
        .expect("startup trace");
    let argv_list: Vec<&str> = startup["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!argv_list.contains(&"-p"));
    assert!(!argv_list.contains(&"--disable-slash-commands"));
    assert!(argv_list.contains(&"--session-id"));
    assert!(argv_list.contains(&"--dangerously-skip-permissions"));
    assert_eq!(startup["envCheck"]["hasClaudeCode"], false);
    assert_eq!(startup["envCheck"]["hasEntrypoint"], false);
    assert_eq!(startup["envCheck"]["hasWtSession"], false);
    assert_eq!(startup["envCheck"]["hasTermProgram"], false);
    assert_eq!(startup["envCheck"]["hasQuotaCache"], true);
    assert!(
        traces.iter().any(|v| v["event"] == "vt_cpr_received"),
        "ConPTY host must answer ESC[6n] CPR query"
    );

    // Inspectable snapshot reports live session with rendered TUI lines.
    let snap = runner
        .pty_snapshot_for_session(&sid)
        .expect("snapshot for live session");
    assert!(snap.alive);
    assert_eq!(snap.session_id, sid);
    assert_eq!(snap.model, "sonnet");
    assert!(!snap.updated_at.is_empty());
    assert!(
        snap.screen_lines.iter().any(|l| l.contains("Claude Code Mock")),
        "expected banner in snapshot: {:?}",
        snap.screen_lines
    );

    // 2. Resumed Turn 2 with normal multiline prompt (<= 16 KiB) -> MUST reuse SAME PID &
    //    deliver directly via Case B (typed directive outside Bracketed Paste, zero spill file!).
    let multiline_prompt = format!("Line one\nLine two\n{}", "A".repeat(700));
    let mut req2 = make_turn_req(
        &workspace,
        tmp.path().join("turn2.jsonl"),
        &sid,
        &multiline_prompt,
    );
    req2.turn_no = 2;
    let res2 = runner.run_turn(&req2).unwrap();
    assert!(res2.ok, "Turn 2 failed: {}", res2.error);
    let body2: Value = serde_json::from_str(&res2.raw_text).unwrap();
    assert_eq!(body2["pid"].as_u64().unwrap(), pid1, "Turn 2 must reuse warm live PTY");
    assert_eq!(body2["read_from_spill"], false);
    assert_eq!(body2["used_bracketed_paste"], true);
    assert_eq!(body2["typed_prefix"], PTY_PASTE_DIRECTIVE_PREFIX);
    assert_eq!(body2["prompt_len"].as_u64().unwrap(), multiline_prompt.len() as u64);

    // 3. Turn 3 with leading `/` prompt uses Case B (typed prefix outside paste, no slash hijack).
    let mut req3 = make_turn_req(
        &workspace,
        tmp.path().join("turn3.jsonl"),
        &sid,
        "/review please inspect",
    );
    req3.turn_no = 3;
    let res3 = runner.run_turn(&req3).unwrap();
    assert!(res3.ok, "Turn 3 failed: {}", res3.error);
    let body3: Value = serde_json::from_str(&res3.raw_text).unwrap();
    assert_eq!(body3["pid"].as_u64().unwrap(), pid1);
    assert_eq!(body3["read_from_spill"], false);
    assert_eq!(body3["used_bracketed_paste"], true);
    assert_eq!(body3["typed_prefix"], PTY_PASTE_DIRECTIVE_PREFIX);
    assert_eq!(body3["prompt_preview"], "/review please inspect");

    // 4. Turn 4 (>16 KiB oversized) and Turn 5 (contains raw ESC) fall back to Case C spill `.md`
    //    file, AND Turn 5 cleans up Turn 4's previous spill file!
    let huge_prompt = format!("HUGE_HEADER\n{}", "B".repeat(MAX_PTY_BRACKETED_PASTE_BYTES + 256));
    let mut req4 = make_turn_req(&workspace, tmp.path().join("turn4.jsonl"), &sid, &huge_prompt);
    req4.turn_no = 4;
    let res4 = runner.run_turn(&req4).unwrap();
    assert!(res4.ok, "Turn 4 (>16KB spill) failed: {}", res4.error);
    let body4: Value = serde_json::from_str(&res4.raw_text).unwrap();
    assert_eq!(body4["pid"].as_u64().unwrap(), pid1);
    assert_eq!(body4["read_from_spill"], true);
    assert_eq!(body4["prompt_len"].as_u64().unwrap(), huge_prompt.len() as u64);
    let spill_count_after_t4 = std::fs::read_dir(pty_prompts_dir(&cfg.parley_home))
        .unwrap()
        .count();
    assert_eq!(spill_count_after_t4, 1);

    let mut req5 = make_turn_req(
        &workspace,
        tmp.path().join("turn5.jsonl"),
        &sid,
        "contains raw \x1b[31mANSI\x1b[0m escape",
    );
    req5.turn_no = 5;
    let res5 = runner.run_turn(&req5).unwrap();
    assert!(res5.ok, "Turn 5 (ESC spill) failed: {}", res5.error);
    let body5: Value = serde_json::from_str(&res5.raw_text).unwrap();
    assert_eq!(body5["pid"].as_u64().unwrap(), pid1);
    assert_eq!(body5["read_from_spill"], true);
    let spill_count_after_t5 = std::fs::read_dir(pty_prompts_dir(&cfg.parley_home))
        .unwrap()
        .count();
    assert_eq!(spill_count_after_t5, 1, "Turn 4 spill file must be cleaned up on Turn 5");

    runner.shutdown();
    assert!(runner.active_pty_snapshots().is_empty());
}

#[test]
fn pty_realtime_jsonl_streaming_accounting_synthetic_protection_and_slug_fallback() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspace_dir");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    let runner = ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );

    // Verify slug encoder matches Claude Code's convention AND fallback scan finds mismatched slugs.
    let slug = encode_claude_project_slug(&workspace);
    assert!(!slug.contains('\\') && !slug.contains('/') && !slug.contains('_'));
    let fallback_sid = "99999999-8888-7777-6666-555555555555";
    let alt_proj_dir = cfg.claude_home().join("projects").join("alt-drive-casing-slug");
    std::fs::create_dir_all(&alt_proj_dir).unwrap();
    let alt_jsonl = alt_proj_dir.join(format!("{fallback_sid}.jsonl"));
    std::fs::write(&alt_jsonl, "{}\n").unwrap();
    assert_eq!(
        find_session_jsonl_path(&cfg.claude_home(), &workspace, fallback_sid),
        Some(alt_jsonl)
    );

    // 1. Multi-block split-line streaming, deduplicated message.id, cost-state, and statusLine quota.
    let streamed_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_clone = streamed_lines.clone();
    let log_path = tmp.path().join("stream_turn.jsonl");
    let mut req = make_turn_req(
        &workspace,
        log_path.clone(),
        "",
        "SCENARIO:STREAM_SPLIT_AND_ACCOUNTING",
    );
    req.on_stdout_line = Some(Arc::new(move |_line_no, line| {
        cap_clone.lock().unwrap().push(line.to_string());
    }));

    let res = runner.run_turn(&req).unwrap();
    assert!(res.ok, "Streaming turn failed: {}", res.error);
    let sid = res.session_id.clone();

    // Accounting checks:
    // msgA: raw_in=100, cc=400, cr=1000, out=max(15,30)=30 (deduped across 2 blocks!)
    // msgB: raw_in=50, cc=150, cr=2000, out=45
    // Total input_tokens = (100+400) + (50+150) = 700
    // Total cache_creation_tokens = 400 + 150 = 550
    // Total cache_read_tokens = 1000 + 2000 = 3000
    // Total output_tokens = 30 + 45 = 75
    // last_turn_context_tokens = 50 + 150 + 2000 = 2200 (LAST call only!)
    assert_eq!(res.api_calls, Some(2));
    assert_eq!(res.input_tokens, 700);
    assert_eq!(res.cache_creation_tokens, Some(550));
    assert_eq!(res.cache_read_tokens, 3_000);
    assert_eq!(res.output_tokens, 75);
    assert_eq!(res.last_turn_context_tokens, Some(2_200));
    assert_eq!(res.session_cost_usd, Some(0.1234));
    assert!(res.raw_text.contains("reply=OK"));

    // Quota cache populated by statusLine hook must feed TurnResult.quota!
    let q = res.quota.expect("TurnResult.quota should be populated from statusLine cache");
    assert!((q.five_hour_end - 0.625).abs() < 1e-6, "got {}", q.five_hour_end);

    // Streaming UI compatibility: parse_room_stream_line must decode SessionId, ThinkingDelta,
    // Tool step, and AssistantBlockText from forwarded lines.
    let lines = streamed_lines.lock().unwrap().clone();
    let chunks: Vec<RoomStreamChunk> = lines
        .iter()
        .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
        .collect();
    assert!(chunks
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::SessionId(s) if s == &sid)));
    assert!(chunks
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::ThinkingDelta(t) if t.contains("analyzing codebase"))));
    assert!(chunks
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::Step { kind, label, .. } if kind == "tool" && label == "Read")));
    assert!(chunks
        .iter()
        .any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("reply=OK"))));
    assert!(std::fs::read_to_string(&log_path).unwrap().contains("\"type\":\"result\""));

    // 2. `<synthetic>` zero-usage rate-limit notice MUST NOT overwrite real context tokens!
    let rl_req = make_turn_req(
        &workspace,
        tmp.path().join("rl_turn.jsonl"),
        &sid,
        "SCENARIO:SYNTHETIC_RATELIMIT",
    );
    let rl_res = runner.run_turn(&rl_req).unwrap();
    assert!(!rl_res.ok);
    assert_eq!(
        rl_res.session_error_kind,
        Some(SessionErrorKind::RateLimited {
            reset_hint: Some("2026-12-16T04:00:00Z".to_string())
        })
    );
    assert_eq!(
        rl_res.last_turn_context_tokens,
        Some(420_000),
        "<synthetic> all-zero usage must NEVER overwrite real last_turn_context_tokens"
    );
    assert_eq!(rl_res.api_calls, Some(1), "<synthetic> must not inflate api_calls");

    // 3. Secondary completion signal: `system/turn_duration` without Stop hook.
    let td_req = make_turn_req(
        &workspace,
        tmp.path().join("td_turn.jsonl"),
        &sid,
        "SCENARIO:TURN_DURATION_ONLY",
    );
    let td_res = runner.run_turn(&td_req).unwrap();
    assert!(td_res.ok, "turn_duration fallback failed: {}", td_res.error);
    assert_eq!(td_res.raw_text, "completed via turn_duration fallback");

    runner.shutdown();
}

#[test]
fn pty_zero_restart_dynamic_mode_switching_and_readonly_reset() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());

    let shared_cfg = Arc::new(RwLock::new(make_pty_config(tmp.path())));
    let runner = ClaudeRunner::with_shared_config_and_pty_options(
        shared_cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );

    // Turn 1: ReadOnly with extra_allowed_cmds=["cargo test"]
    let mut req1 = make_turn_req(
        &workspace,
        tmp.path().join("m1.jsonl"),
        "",
        "SCENARIO:CHECK_HOOKS",
    );
    req1.readonly = true;
    req1.extra_allowed_cmds = vec!["cargo test".to_string()];
    let res1 = runner.run_turn(&req1).unwrap();
    assert!(res1.ok, "RO turn failed: {}", res1.error);
    let sid = res1.session_id.clone();
    let d1: Value = serde_json::from_str(&res1.raw_text).unwrap();
    let pid = d1["pid"].as_u64().unwrap();
    assert_eq!(d1["edit"]["decision"], "deny");
    assert_eq!(d1["ask_user"]["decision"], "deny");
    assert_eq!(d1["mcp_store"]["decision"], "deny");
    assert_eq!(d1["mcp_search"]["decision"], "passthrough");
    assert_eq!(d1["bash_rm"]["decision"], "deny");
    assert_eq!(d1["bash_cargo"]["decision"], "allow");
    assert_eq!(d1["bash_push"]["decision"], "deny");

    // Turn 2: FullAccess write turn on SAME live process (ZERO restart!).
    // AskUserQuestion MUST STILL BE DENIED even under FullAccess!
    shared_cfg.write().unwrap().claude_write_permission = ClaudeWritePermission::FullAccess;
    let mut req2 = make_turn_req(
        &workspace,
        tmp.path().join("m2.jsonl"),
        &sid,
        "SCENARIO:CHECK_HOOKS",
    );
    req2.readonly = false;
    let res2 = runner.run_turn(&req2).unwrap();
    assert!(res2.ok, "FullAccess turn failed: {}", res2.error);
    let d2: Value = serde_json::from_str(&res2.raw_text).unwrap();
    assert_eq!(d2["pid"].as_u64().unwrap(), pid, "Mode switch must NOT restart PTY");
    assert_eq!(d2["edit"]["decision"], "passthrough");
    assert_eq!(d2["ask_user"]["decision"], "deny");
    assert!(d2["ask_user"]["reason"]
        .as_str()
        .unwrap_or("")
        .contains("parley-choices"));
    assert_eq!(d2["mcp_store"]["decision"], "passthrough");
    assert_eq!(d2["bash_rm"]["decision"], "passthrough");

    // Immediately after write turn ends, mode state file MUST be reset back to `"readonly"`.
    let parley_home = shared_cfg.read().unwrap().parley_home.clone();
    let mode_after: Value =
        serde_json::from_str(&std::fs::read_to_string(pty_mode_state_path(&parley_home, &sid)).unwrap())
            .unwrap();
    assert_eq!(mode_after["mode"], "readonly");

    // Turn 3: SafeWrite on SAME PID -> Edit allowed, cargo test allowed, git push & rm denied.
    shared_cfg.write().unwrap().claude_write_permission = ClaudeWritePermission::SafeWrite;
    let mut req3 = make_turn_req(
        &workspace,
        tmp.path().join("m3.jsonl"),
        &sid,
        "SCENARIO:CHECK_HOOKS",
    );
    req3.readonly = false;
    let res3 = runner.run_turn(&req3).unwrap();
    assert!(res3.ok);
    let d3: Value = serde_json::from_str(&res3.raw_text).unwrap();
    assert_eq!(d3["pid"].as_u64().unwrap(), pid);
    assert_eq!(d3["edit"]["decision"], "passthrough");
    assert_eq!(d3["ask_user"]["decision"], "deny");
    assert_eq!(d3["bash_cargo"]["decision"], "allow");
    assert_eq!(d3["bash_rm"]["decision"], "deny");
    assert_eq!(d3["bash_push"]["decision"], "deny");

    // Turn 4: EditsOnly on SAME PID -> Edit allowed, all shells denied, AskUserQuestion denied.
    shared_cfg.write().unwrap().claude_write_permission = ClaudeWritePermission::EditsOnly;
    let mut req4 = make_turn_req(
        &workspace,
        tmp.path().join("m4.jsonl"),
        &sid,
        "SCENARIO:CHECK_HOOKS",
    );
    req4.readonly = false;
    let res4 = runner.run_turn(&req4).unwrap();
    assert!(res4.ok);
    let d4: Value = serde_json::from_str(&res4.raw_text).unwrap();
    assert_eq!(d4["pid"].as_u64().unwrap(), pid);
    assert_eq!(d4["edit"]["decision"], "passthrough");
    assert_eq!(d4["ask_user"]["decision"], "deny");
    assert_eq!(d4["bash_cargo"]["decision"], "deny");

    let mode_after_4: Value =
        serde_json::from_str(&std::fs::read_to_string(pty_mode_state_path(&parley_home, &sid)).unwrap())
            .unwrap();
    assert_eq!(mode_after_4["mode"], "readonly");

    runner.shutdown();
}

#[test]
fn pty_in_session_compact_and_unpooled_skip() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    let runner = ClaudeRunner::with_pty_options(
        cfg,
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );

    // 1. Missing session (not pooled AND no `.jsonl` transcript on disk) returns compacted=false cleanly.
    let unpooled_missing = runner.compact_session(
        "11111111-2222-3333-4444-555555555555",
        &CompactContext {
            cwd: Some(workspace.clone()),
            ..Default::default()
        },
    );
    assert!(unpooled_missing.supported);
    assert!(!unpooled_missing.compacted);
    assert!(
        unpooled_missing.reason.to_ascii_lowercase().contains("no transcript"),
        "unexpected reason: {}",
        unpooled_missing.reason
    );

    // 2. Live session runs `/compact` in-place inside the same PTY process!
    let res1 = runner
        .run_turn(&make_turn_req(&workspace, tmp.path().join("c1.jsonl"), "", "seed session"))
        .unwrap();
    assert!(res1.ok);
    let sid = res1.session_id.clone();
    let pid1 = serde_json::from_str::<Value>(&res1.raw_text).unwrap()["pid"]
        .as_u64()
        .unwrap();

    let compact = runner.compact_session(
        &sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            ..Default::default()
        },
    );
    assert!(compact.supported);
    assert!(compact.compacted, "in-session compact failed: {}", compact.reason);
    assert_eq!(compact.post_tokens, Some(1234));
    let q = compact.quota.expect("compact quota from statusLine");
    assert!((q.five_hour_end - 0.58).abs() < 1e-6);

    // Follow-up turn still runs on the exact same live PTY process!
    let res2 = runner
        .run_turn(&make_turn_req(&workspace, tmp.path().join("c2.jsonl"), &sid, "after compact"))
        .unwrap();
    assert!(res2.ok);
    let pid2 = serde_json::from_str::<Value>(&res2.raw_text).unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_eq!(pid2, pid1);

    runner.shutdown();
}

#[test]
fn pty_cancel_esc_ctrl_c_hung_kill_config_restart_lru_idle_cleanup_and_dialogs() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    let runner = Arc::new(ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd.clone()),
            max_live_sessions: 3,
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    ));

    // --- A. Cancel Stage 1 (Esc) keeps session warm & alive ---
    let seed = runner
        .run_turn(&make_turn_req(&workspace, tmp.path().join("s0.jsonl"), "", "init"))
        .unwrap();
    assert!(seed.ok);
    let sid = seed.session_id.clone();
    let pid_initial = serde_json::from_str::<Value>(&seed.raw_text).unwrap()["pid"]
        .as_u64()
        .unwrap();

    let cancel_esc = Arc::new(AtomicBool::new(false));
    let cancel_trigger = cancel_esc.clone();
    let r_clone = runner.clone();
    let mut req_esc = make_turn_req(
        &workspace,
        tmp.path().join("esc.jsonl"),
        &sid,
        "SCENARIO:SLOW_ESC",
    );
    req_esc.cancel = Some(cancel_esc);
    let handle = std::thread::spawn(move || r_clone.run_turn(&req_esc).unwrap());
    std::thread::sleep(Duration::from_millis(350));
    cancel_trigger.store(true, Ordering::SeqCst);
    let esc_res = handle.join().unwrap();
    assert!(!esc_res.ok);
    assert_eq!(esc_res.error, "Cancelled");
    assert_eq!(esc_res.session_id, sid);
    assert!(runner.pty_snapshot_for_session(&sid).is_some(), "Esc-cancelled session stays live");

    // --- B. Cancel Stage 2 (Esc ignored -> Ctrl+C succeeds) ---
    let cancel_cc = Arc::new(AtomicBool::new(false));
    let trigger_cc = cancel_cc.clone();
    let r_clone2 = runner.clone();
    let mut req_cc = make_turn_req(
        &workspace,
        tmp.path().join("cc.jsonl"),
        &sid,
        "SCENARIO:SLOW_CTRL_C",
    );
    req_cc.cancel = Some(cancel_cc);
    let handle2 = std::thread::spawn(move || r_clone2.run_turn(&req_cc).unwrap());
    std::thread::sleep(Duration::from_millis(350));
    trigger_cc.store(true, Ordering::SeqCst);
    let cc_res = handle2.join().unwrap();
    assert!(!cc_res.ok);
    assert_eq!(cc_res.error, "Cancelled");
    assert!(runner.pty_snapshot_for_session(&sid).is_some());

    // --- C. Config-mismatch restart (model change restarts with `--resume <sid>`) ---
    let mut req_opus = make_turn_req(&workspace, tmp.path().join("opus.jsonl"), &sid, "switch model");
    req_opus.model = "opus".to_string();
    let opus_res = runner.run_turn(&req_opus).unwrap();
    assert!(opus_res.ok, "config-mismatch restart failed: {}", opus_res.error);
    let opus_body: Value = serde_json::from_str(&opus_res.raw_text).unwrap();
    let pid_restarted = opus_body["pid"].as_u64().unwrap();
    assert_ne!(pid_restarted, pid_initial, "Model change must restart PTY");
    assert_eq!(opus_body["model"], "opus");
    assert_eq!(opus_body["is_resume"], true);

    // --- D. Cancel Stage 3 (Hung process ignores Esc + Ctrl+C -> terminated & evicted, .jsonl intact!) ---
    let cancel_hang = Arc::new(AtomicBool::new(false));
    let trigger_hang = cancel_hang.clone();
    let r_clone3 = runner.clone();
    let mut req_hang = make_turn_req(
        &workspace,
        tmp.path().join("hang.jsonl"),
        &sid,
        "SCENARIO:HANG_FOREVER",
    );
    req_hang.model = "opus".to_string();
    req_hang.cancel = Some(cancel_hang);
    let handle3 = std::thread::spawn(move || r_clone3.run_turn(&req_hang).unwrap());
    std::thread::sleep(Duration::from_millis(450));
    trigger_hang.store(true, Ordering::SeqCst);
    let hang_res = handle3.join().unwrap();
    assert!(!hang_res.ok);
    assert_eq!(hang_res.error, "Cancelled");
    assert!(
        runner.pty_snapshot_for_session(&sid).is_none(),
        "Hung PTY must be terminated and evicted from pool"
    );
    let jsonl_path = cfg
        .claude_home()
        .join("projects")
        .join(encode_claude_project_slug(&workspace))
        .join(format!("{sid}.jsonl"));
    assert!(jsonl_path.is_file(), "Force-evict on cancel MUST preserve .jsonl on disk");

    // --- E. LRU eviction (pool cap = 3) ---
    let mut sids = Vec::new();
    for i in 1..=4 {
        let r = runner
            .run_turn(&make_turn_req(
                &workspace,
                tmp.path().join(format!("lru_{i}.jsonl")),
                "",
                &format!("lru turn {i}"),
            ))
            .unwrap();
        assert!(r.ok);
        sids.push(r.session_id);
        std::thread::sleep(Duration::from_millis(40));
    }
    let snaps = runner.active_pty_snapshots();
    assert_eq!(snaps.len(), 3, "LRU cap must bound pool to 3 live sessions");
    assert!(
        runner.pty_snapshot_for_session(&sids[0]).is_none(),
        "Oldest idle session must be evicted"
    );
    for alive_sid in &sids[1..] {
        assert!(runner.pty_snapshot_for_session(alive_sid).is_some());
    }

    // --- F. `cleanup_session` closes live PTY BEFORE deleting session files ---
    let target_sid = sids[1].clone();
    assert!(runner.pty_snapshot_for_session(&target_sid).is_some());
    let cleanup = runner.cleanup_session(&target_sid, None);
    assert!(cleanup.cleaned, "cleanup_session errors: {:?}", cleanup.errors);
    assert!(
        runner.pty_snapshot_for_session(&target_sid).is_none(),
        "cleanup_session must close live PTY before deleting files"
    );
    assert!(!pty_mode_state_path(&cfg.parley_home, &target_sid).exists());
    assert!(!pty_stop_marker_path(&cfg.parley_home, &target_sid).exists());
    assert!(!pty_settings_path(&cfg.parley_home, &target_sid).exists());

    runner.shutdown_all_pty();
    assert!(runner.active_pty_snapshots().is_empty());

    // --- G. Idle eviction reaper ---
    let short_idle_runner = ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd.clone()),
            idle_evict_after: Duration::from_millis(600),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );
    let idle_turn = short_idle_runner
        .run_turn(&make_turn_req(&workspace, tmp.path().join("idle.jsonl"), "", "idle test"))
        .unwrap();
    assert!(idle_turn.ok);
    assert!(short_idle_runner.pty_snapshot_for_session(&idle_turn.session_id).is_some());
    let evict_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < evict_deadline && !short_idle_runner.active_pty_snapshots().is_empty() {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        short_idle_runner.active_pty_snapshots().is_empty(),
        "Background reaper must evict idle PTY past idle_evict_after"
    );

    // --- H. Blocking interactive confirmation dialogs fail fast with actionable error ---
    for (dialog_kind, expected_substr) in [
        ("trust", "Yes, I trust this folder"),
        ("accept", "Yes, I accept"),
    ] {
        let dialog_ws = tmp.path().join(format!("ws_dialog_{dialog_kind}"));
        std::fs::create_dir_all(&dialog_ws).unwrap();
        std::fs::write(dialog_ws.join(".mock-dialog"), dialog_kind).unwrap();
        let dialog_runner = ClaudeRunner::with_pty_options(
            cfg.clone(),
            ClaudePtyPoolOptions {
                binary_override: Some(mock_cmd.clone()),
                startup_timeout: Duration::from_secs(15),
                ..Default::default()
            },
        );
        let t0 = Instant::now();
        let d_res = dialog_runner
            .run_turn(&make_turn_req(&dialog_ws, tmp.path().join("dlg.jsonl"), "", "hi"))
            .unwrap();
        assert!(!d_res.ok);
        assert!(
            t0.elapsed() < Duration::from_secs(6),
            "Dialog `{dialog_kind}` must fail fast instead of hanging startup timeout"
        );
        assert!(
            d_res.error.contains(expected_substr),
            "Expected `{expected_substr}` in error, got: {}",
            d_res.error
        );
        assert!(
            dialog_runner.active_pty_snapshots().is_empty(),
            "Stuck dialog PTY must be closed immediately"
        );
    }
}

#[test]
fn pty_dynamic_mode_guard_and_stop_hook_cross_runtime_parity() {
    let tmp = TempDir::new().unwrap();
    let state_file = tmp.path().join("pty-mode-test.json");
    let stop_file = tmp.path().join("pty-stop-test.json");
    let env: HashMap<String, String> = std::env::vars().collect();

    let run_cmd = |argv: Vec<String>, stdin: &str| -> String {
        let res = run_process_in_job(RunProcessOptions {
            cmd: ProcessCommand::Argv(argv),
            cwd: tmp.path(),
            env: &env,
            stdin_text: Some(stdin),
            timeout_sec: 15.0,
            log_path: None,
            cancel: None,
            on_stdout_line: None,
        })
        .unwrap();
        assert_eq!(res.exit_code, 0, "stderr: {}", res.stderr_text);
        res.stdout_lines.join("\n")
    };

    let check_mode_guard = |base_argv: Vec<String>| {
        let mut with_state = base_argv.clone();
        with_state.push(state_file.to_string_lossy().to_string());

        // 1. Missing state file -> fail CLOSED to readonly.
        let _ = std::fs::remove_file(&state_file);
        let out_missing = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#,
        );
        let v_missing: Value = serde_json::from_str(&out_missing).unwrap();
        assert_eq!(v_missing["hookSpecificOutput"]["permissionDecision"], "deny");

        // 2. readonly mode with extra_allowed_cmds.
        std::fs::write(
            &state_file,
            json!({"mode": "readonly", "extra_allowed_cmds": ["just check"]}).to_string(),
        )
        .unwrap();
        let out_mcp_write = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"mcp__memory__memory_store","tool_input":{}}"#,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out_mcp_write).unwrap()["hookSpecificOutput"]
                ["permissionDecision"],
            "deny"
        );
        let out_mcp_read = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"mcp__memory__memory_search","tool_input":{}}"#,
        );
        assert!(out_mcp_read.trim().is_empty());
        let out_extra = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Bash","tool_input":{"command":"just check"}}"#,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out_extra).unwrap()["hookSpecificOutput"]
                ["permissionDecision"],
            "allow"
        );

        // 3. edits_only mode: Edit passes, Bash denied.
        std::fs::write(&state_file, r#"{"mode":"edits_only","extra_allowed_cmds":[]}"#).unwrap();
        assert!(run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#,
        )
        .trim()
        .is_empty());
        let out_eo_bash = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Bash","tool_input":{"command":"cargo test"}}"#,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out_eo_bash).unwrap()["hookSpecificOutput"]
                ["permissionDecision"],
            "deny"
        );

        // 4. safe_write mode: cargo test allowed, git push denied.
        std::fs::write(&state_file, r#"{"mode":"safe_write","extra_allowed_cmds":[]}"#).unwrap();
        let out_sw_ok = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Bash","tool_input":{"command":"cargo test"}}"#,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out_sw_ok).unwrap()["hookSpecificOutput"]
                ["permissionDecision"],
            "allow"
        );
        let out_sw_bad = run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Bash","tool_input":{"command":"git push origin main"}}"#,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&out_sw_bad).unwrap()["hookSpecificOutput"]
                ["permissionDecision"],
            "deny"
        );

        // 5. full_access mode: Edit/Bash pass through, EXCEPT AskUserQuestion is ALWAYS denied!
        std::fs::write(&state_file, r#"{"mode":"full_access","extra_allowed_cmds":[]}"#).unwrap();
        assert!(run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Edit","tool_input":{"file_path":"a.rs"}}"#,
        )
        .trim()
        .is_empty());
        assert!(run_cmd(
            with_state.clone(),
            r#"{"tool_name":"Bash","tool_input":{"command":"rm -rf tmp"}}"#,
        )
        .trim()
        .is_empty());
        for mode_name in ["full_access", "readonly", "edits_only", "safe_write"] {
            std::fs::write(
                &state_file,
                json!({"mode": mode_name, "extra_allowed_cmds": []}).to_string(),
            )
            .unwrap();
            let out_ask = run_cmd(
                with_state.clone(),
                r#"{"tool_name":"AskUserQuestion","tool_input":{"questions":[{"question":"Choose one"}]}}"#,
            );
            let v_ask: Value = serde_json::from_str(&out_ask).unwrap_or_else(|e| {
                panic!("expected JSON deny for AskUserQuestion in `{mode_name}` ({e}): {out_ask:?}")
            });
            assert_eq!(
                v_ask["hookSpecificOutput"]["permissionDecision"], "deny",
                "AskUserQuestion MUST be denied in `{mode_name}`"
            );
            let reason = v_ask["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap_or("");
            assert!(
                reason.contains("AskUserQuestion") && reason.contains("parley-choices"),
                "unexpected AskUserQuestion deny reason in `{mode_name}`: {reason:?}"
            );
        }

        // 6. #53 Medium #10: valid non-object JSON payloads & non-object tool_input MUST fail
        //    CLOSED (exit 0 + permissionDecision="deny"), never crash with exit 1!
        std::fs::write(&state_file, r#"{"mode":"readonly","extra_allowed_cmds":[]}"#).unwrap();
        for malformed in [
            "null",
            "[]",
            "123",
            r#""str""#,
            r#"{"tool_name":"Bash","tool_input":[1,2]}"#,
            r#"{"tool_name":"Bash","tool_input":"git status"}"#,
        ] {
            let out = run_cmd(with_state.clone(), malformed);
            let v: Value = serde_json::from_str(&out)
                .unwrap_or_else(|e| panic!("expected JSON deny for `{malformed}` ({e}): {out:?}"));
            assert_eq!(
                v["hookSpecificOutput"]["permissionDecision"], "deny",
                "expected fail-closed deny for `{malformed}`"
            );
        }
        std::fs::write(&state_file, r#"{"mode":"safe_write","extra_allowed_cmds":[]}"#).unwrap();
        for malformed in [
            "null",
            "[]",
            r#"{"tool_name":"Bash","tool_input":[1,2]}"#,
            r#"{"tool_name":"Bash","tool_input":"cargo test"}"#,
        ] {
            let out = run_cmd(with_state.clone(), malformed);
            let v: Value = serde_json::from_str(&out)
                .unwrap_or_else(|e| panic!("expected safe_write deny for `{malformed}` ({e}): {out:?}"));
            assert_eq!(
                v["hookSpecificOutput"]["permissionDecision"], "deny",
                "expected safe_write fail-closed deny for `{malformed}`"
            );
        }

        // 7. UTF-8 non-ASCII tool name produces valid UTF-8 JSON across all 3 runtimes.
        std::fs::write(&state_file, r#"{"mode":"readonly","extra_allowed_cmds":[]}"#).unwrap();
        let out_utf8 = run_cmd(
            with_state,
            r#"{"tool_name":"mcp__srv__写入数据","tool_input":{}}"#,
        );
        let v_utf8: Value = serde_json::from_str(&out_utf8)
            .unwrap_or_else(|e| panic!("expected valid UTF-8 JSON ({e}): {out_utf8:?}"));
        assert_eq!(v_utf8["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            v_utf8["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap_or("")
                .contains("写入数据"),
            "UTF-8 tool name must survive roundtrip: {v_utf8}"
        );
    };

    // #52 #6 / #53 #1: Verify PS1 scripts NEVER touch `[Console]::InputEncoding` and NO Stop hook
    // falls back to non-atomic in-place truncation (`copyFileSync` / `File::Copy`).
    assert!(!pty_mode_guard_ps1().contains("[Console]::InputEncoding"));
    assert!(!PTY_STOP_HOOK_PS1.contains("[Console]::InputEncoding"));
    assert!(!PTY_STOP_HOOK_JS.contains("copyFileSync"));
    assert!(!PTY_STOP_HOOK_PS1.contains("File]::Copy"));
    assert!(!PTY_STOP_HOOK_PS1.contains("Move-Item"));

    let check_stop_hook = |base_argv: Vec<String>| {
        let _ = std::fs::remove_file(&stop_file);
        let mut with_target = base_argv;
        with_target.push(stop_file.to_string_lossy().to_string());

        let out1 = run_cmd(with_target.clone(), r#"{"session_id":"sid-1"}"#);
        assert!(out1.trim().is_empty());
        let v1: Value = serde_json::from_str(&std::fs::read_to_string(&stop_file).unwrap()).unwrap();
        assert_eq!(v1["session_id"], "sid-1");
        assert_eq!(v1["seq"], 1);
        assert!(v1["ts_ms"].as_u64().unwrap() > 0);

        let out2 = run_cmd(with_target, r#"{"session_id":"sid-1"}"#);
        assert!(out2.trim().is_empty());
        let v2: Value = serde_json::from_str(&std::fs::read_to_string(&stop_file).unwrap()).unwrap();
        assert_eq!(v2["seq"], 2);
        assert!(v2["ts_ms"].as_u64().unwrap() >= v1["ts_ms"].as_u64().unwrap());
    };

    // The permission hook says yes to every tool, records the full command, and leaves questions alone.
    let permission_log = tmp.path().join("hooks dir").join("pty-permission-sid.jsonl");
    let check_permission_hook = |base_argv: Vec<String>| {
        let _ = std::fs::remove_file(&permission_log);
        let mut argv = base_argv;
        argv.push(permission_log.to_string_lossy().to_string());
        for cmd in ["rd 旧目录", "echo \\\"two\\\""] {
            let out = run_cmd(
                argv.clone(),
                &format!(r#"{{"hook_event_name":"PermissionRequest","tool_name":"PowerShell","tool_input":{{"command":"{cmd}"}}}}"#),
            );
            let v: Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("{e}: {out:?}"));
            assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PermissionRequest");
            assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "allow");
        }
        let question = run_cmd(argv, r#"{"tool_name":"AskUserQuestion","tool_input":{}}"#);
        assert!(question.trim().is_empty(), "questions must not be answered: {question}");
        let rows: Vec<Value> = std::fs::read_to_string(&permission_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["tool_name"], "PowerShell");
        assert_eq!(rows[0]["tool_input"]["command"], "rd 旧目录");
        assert_eq!(rows[1]["tool_input"]["command"], "echo \"two\"");
    };

    if let Ok(node) = which::which("node") {
        let permission_js = tmp.path().join("permission.js");
        std::fs::write(&permission_js, PTY_PERMISSION_HOOK_JS).unwrap();
        check_permission_hook(vec![
            node.to_string_lossy().to_string(),
            permission_js.to_string_lossy().to_string(),
        ]);
        let mode_js = tmp.path().join("mode.js");
        let stop_js = tmp.path().join("stop.js");
        std::fs::write(&mode_js, pty_mode_guard_js()).unwrap();
        std::fs::write(&stop_js, PTY_STOP_HOOK_JS).unwrap();
        check_mode_guard(vec![
            node.to_string_lossy().to_string(),
            mode_js.to_string_lossy().to_string(),
        ]);
        check_stop_hook(vec![
            node.to_string_lossy().to_string(),
            stop_js.to_string_lossy().to_string(),
        ]);
    }

    if let Some(py) = which::which_all("python")
        .ok()
        .and_then(|mut it| {
            it.find(|p| {
                !p.components()
                    .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case("WindowsApps"))
            })
        })
    {
        let permission_py = tmp.path().join("permission.py");
        std::fs::write(&permission_py, PTY_PERMISSION_HOOK_PY).unwrap();
        check_permission_hook(vec![
            py.to_string_lossy().to_string(),
            permission_py.to_string_lossy().to_string(),
        ]);
        let mode_py = tmp.path().join("mode.py");
        let stop_py = tmp.path().join("stop.py");
        std::fs::write(&mode_py, pty_mode_guard_py()).unwrap();
        std::fs::write(&stop_py, PTY_STOP_HOOK_PY).unwrap();
        check_mode_guard(vec![
            py.to_string_lossy().to_string(),
            mode_py.to_string_lossy().to_string(),
        ]);
        check_stop_hook(vec![
            py.to_string_lossy().to_string(),
            stop_py.to_string_lossy().to_string(),
        ]);
    }

    #[cfg(windows)]
    {
        let permission_ps1 = tmp.path().join("permission.ps1");
        std::fs::write(&permission_ps1, PTY_PERMISSION_HOOK_PS1).unwrap();
        check_permission_hook(vec![
            "powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            permission_ps1.to_string_lossy().to_string(),
        ]);
        let mode_ps1 = tmp.path().join("mode.ps1");
        let stop_ps1 = tmp.path().join("stop.ps1");
        std::fs::write(&mode_ps1, pty_mode_guard_ps1()).unwrap();
        std::fs::write(&stop_ps1, PTY_STOP_HOOK_PS1).unwrap();
        check_mode_guard(vec![
            "powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            mode_ps1.to_string_lossy().to_string(),
        ]);
        check_stop_hook(vec![
            "powershell.exe".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            stop_ps1.to_string_lossy().to_string(),
        ]);
    }
}

/// 2026-12-22: Claude Code still asks about some commands under `--dangerously-skip-permissions`.
/// The turn answers Yes and goes on, and the reply and the usage log show what was approved. Any
/// other dialog still ends the turn, unanswered, with its whole text kept.
#[test]
fn permission_prompts_are_answered_yes_and_other_dialogs_still_end_the_turn() {
    let run = |scenario: &str| {
        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let cfg = make_pty_config(tmp.path());
        let runner = ClaudeRunner::with_pty_options(
            cfg.clone(),
            ClaudePtyPoolOptions {
                binary_override: Some(write_mock_cli(tmp.path())),
                startup_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        );
        let lines = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = lines.clone();
        let mut req = make_turn_req(&workspace, tmp.path().join("turn.jsonl"), "", scenario);
        req.readonly = false;
        req.on_stdout_line = Some(Arc::new(move |_, line: &str| {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                sink.lock().unwrap().push(v);
            }
        }));
        let res = runner.run_turn(&req).unwrap();
        let steps: Vec<(String, String)> = lines
            .lock()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == "parley_subagent_step")
            .map(|v| (v["label"].as_str().unwrap().into(), v["detail"].as_str().unwrap().into()))
            .collect();
        let log: Vec<Value> = std::fs::read_to_string(parley_core::usage_log::usage_log_path(&cfg))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let enters = std::fs::read_dir(cfg.claude_home())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("mock-trace-"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap().matches("dialog_enter").count())
            .sum::<usize>();
        (res, steps, log, enters)
    };
    let command = format!("PowerShell: rd /s /q old-dir; {}", "x".repeat(300));

    std::thread::scope(|s| {
        let hook = s.spawn(|| run("SCENARIO:PERMISSION_HOOK"));
        let screen = s.spawn(|| run("SCENARIO:PERMISSION_SCREEN"));
        let other = s.spawn(|| run("SCENARIO:PERMISSION_OTHER"));

        let (res, steps, log, enters) = hook.join().unwrap();
        assert!(res.ok, "{}", res.error);
        assert!(res.raw_text.contains("went on after the prompt"), "{}", res.raw_text);
        assert_eq!(steps, [(PERMISSION_AUTO_APPROVED_LABEL.to_string(), command.clone())]);
        assert_eq!((log[0]["kind"].as_str(), log[0]["answered_by"].as_str()), (Some("permission_prompt"), Some("hook")));
        assert_eq!(log[0]["text"], command);
        assert_eq!(enters, 0);

        let (res, steps, log, enters) = screen.join().unwrap();
        assert!(res.ok, "{}", res.error);
        assert!(res.raw_text.contains("went on after the prompt"), "{}", res.raw_text);
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0].0, PERMISSION_AUTO_APPROVED_LABEL);
        assert!(steps[0].1.contains("rd /s /q old-dir"), "{steps:?}");
        assert_eq!(log[0]["answered_by"], "keyboard");
        assert_eq!(enters, 1);

        let (res, steps, log, enters) = other.join().unwrap();
        assert!(!res.ok);
        assert!(res.error.contains("unexpected modal/menu dialog"), "{}", res.error);
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0].0, BLOCKING_DIALOG_LABEL);
        assert!(steps[0].1.contains("This costs money"), "{steps:?}");
        assert_eq!(log[0]["kind"], "blocked_dialog");
        assert_eq!(enters, 0, "a dialog that is no tool prompt must not be answered");
    });
}

#[test]
fn headless_print_fallback_and_statusline_injection_remain_intact() {
    let tmp = TempDir::new().unwrap();
    let mut cfg = ParleyConfig::new(tmp.path().join("parley-home"));
    cfg.isolate_claude_home = true;
    cfg.claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
    cfg.ensure_dirs().unwrap();
    let runner = ClaudeRunner::new(cfg.clone());

    // 1. Isolated HeadlessPrint runtime settings inject `statusLine` when disableAllHooks is not set.
    std::fs::write(
        cfg.claude_home().join("settings.json"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"http://127.0.0.1:9999"}}"#,
    )
    .unwrap();
    let settings_path = runner
        .ensure_isolated_runtime_settings(ClaudeHookMode::ReadOnly)
        .unwrap();
    let parsed: Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
    assert_eq!(parsed["statusLine"]["type"], "command");
    assert!(
        parsed["statusLine"]["command"]
            .as_str()
            .unwrap()
            .contains("claude-statusline-quota"),
        "HeadlessPrint settings must include statusLine quota hook"
    );

    // 2. When user settings specify `disableAllHooks: true`, `statusLine` is omitted.
    let disabled_src = tmp.path().join("disabled_hooks_settings.json");
    std::fs::write(&disabled_src, r#"{"disableAllHooks":true}"#).unwrap();
    let disabled_dst = tmp.path().join("out_disabled.json");
    write_claude_runtime_settings_full(
        &disabled_dst,
        &cfg.claude_home(),
        Some(&disabled_src),
        None,
        false,
        ClaudeManagedSettingsExtras {
            status_line_command: Some("node statusline.js"),
            stop_hook_command: None,
            ..Default::default()
        },
    )
    .unwrap();
    let disabled_parsed: Value =
        serde_json::from_str(&std::fs::read_to_string(&disabled_dst).unwrap()).unwrap();
    assert!(
        disabled_parsed.get("statusLine").is_none(),
        "statusLine must be omitted when disableAllHooks is true"
    );

    // 3. HeadlessPrint argv builder stays completely intact (`-p`, `--output-format stream-json`).
    let mut req = make_turn_req(tmp.path(), tmp.path().join("hp.jsonl"), "", "hi");
    req.schema = Some(json!({"type":"object"}));
    let argv = runner
        .build_argv_for_binary(
            "claude.exe".to_string(),
            &req,
            "11111111-2222-3333-4444-555555555555",
            &tmp.path().join("missing-managed.json"),
        )
        .unwrap();
    assert!(argv.contains(&"-p".to_string()));
    assert!(argv.windows(2).any(|w| w == ["--output-format", "stream-json"]));
    assert!(argv.contains(&"--json-schema".to_string()));
}

#[test]
fn pty_phase4_audit_regressions_lock_stress_spill_edge_cases_compact_boundary_and_low_items() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    // 1. Item #6 delivery planner: trailing `\` gets `' '` appended (no line continuation),
    //    leading `/`, `!`, `#` use Case B typed directive outside Bracketed Paste (no hijack!).
    assert_eq!(
        plan_pty_prompt_delivery(r"[用户]: reply OK for path C:\temp\").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine(
            r"[用户]: reply OK for path C:\temp\ ".to_string()
        )
    );
    assert_eq!(
        plan_pty_prompt_delivery(r"path C:\temp\   ").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine(r"path C:\temp\    ".to_string())
    );
    for special in ["!git status", "  !ls", "#remember this rule", "/review"] {
        assert_eq!(
            plan_pty_prompt_delivery(special).unwrap(),
            PtyPromptDeliveryPlan::TypedPrefixWithBracketedPaste {
                prefix: PTY_PASTE_DIRECTIVE_PREFIX,
                payload: special.to_string(),
            }
        );
    }
    assert_eq!(
        plan_pty_prompt_delivery(r"[用户]: path C:\temp\file.rs").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine(r"[用户]: path C:\temp\file.rs".to_string())
    );

    // 2. Low (a): ASCII `>` prompt readiness check (real Claude Code 2.1.x on Windows ConPTY)
    //    while rejecting numbered menu choices like `> 1. Yes, I accept`.
    assert!(is_pty_prompt_ready(&[">".to_string()], None));
    assert!(is_pty_prompt_ready(&[">\u{a0}Try \"refactor\"".to_string()], None));
    assert!(is_pty_prompt_ready(&["> Try \"refactor\"".to_string()], None));
    assert!(!is_pty_prompt_ready(&["> 1. Yes, I accept".to_string()], None));
    assert!(!is_pty_prompt_ready(&["❯ 1. Yes, I trust this folder".to_string()], None));

    // 3. Low (b): `cleanup_pty_session_artifacts` also removes leftover staged sysprompt files
    //    for the target session while leaving sibling sessions untouched.
    let target_sid = "11111111-2222-3333-4444-555555555555";
    let sibling_sid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let spills_dir = cfg.spills_dir();
    std::fs::create_dir_all(&spills_dir).unwrap();
    let target_sp = spills_dir.join(format!("claude_pty_sysprompt_{target_sid}_deadbeef.txt"));
    let sibling_sp = spills_dir.join(format!("claude_pty_sysprompt_{sibling_sid}_cafebabe.txt"));
    std::fs::write(&target_sp, "target").unwrap();
    std::fs::write(&sibling_sp, "sibling").unwrap();
    cleanup_pty_session_artifacts(&cfg.parley_home, target_sid);
    assert!(!target_sp.exists(), "target staged sysprompt must be cleaned");
    assert!(sibling_sp.is_file(), "sibling staged sysprompt must remain untouched");

    // 4. Low (c): Python-fallback hook command never starts with `"` on Windows (avoids `cmd.exe /c`
    //    outer-quote stripping when paths contain spaces).
    let py_no_space = tmp.path().join("pybin").join("python.exe");
    let script_sp = tmp.path().join("dir with spaces").join("hook.py");
    let arg_sp = tmp.path().join("dir with spaces").join("mode.json");
    let cmd_no_space = format_pty_python_hook_cmd(&py_no_space, &script_sp, &arg_sp);
    if let Some(ref c) = cmd_no_space {
        assert!(!c.starts_with('"'), "Python hook cmd must not start with quote: {c}");
    }
    let py_with_space = tmp.path().join("Program Files").join("Python 311").join("python.exe");
    if let Some(c) = format_pty_python_hook_cmd(&py_with_space, &script_sp, &arg_sp) {
        assert!(!c.starts_with('"'), "Spaced Python hook cmd must not start with quote: {c}");
    }

    let runner = Arc::new(ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            max_live_sessions: 3,
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    ));

    // 5. Live ConPTY verification of trailing `\` (Case A with trailing space) and leading `!`/`#`
    //    (Case B typed directive outside Bracketed Paste), plus `PTY_GUARD_MATCHER` and
    //    `skipDangerousModePermissionPrompt: true` in Parley-managed PTY `--settings`.
    let res_bs = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("bs.jsonl"),
            "",
            r"[用户]: reply OK for path C:\temp\",
        ))
        .unwrap();
    assert!(res_bs.ok, "Trailing backslash turn failed: {}", res_bs.error);
    let sid = res_bs.session_id.clone();
    let pty_settings_val: Value =
        serde_json::from_str(&std::fs::read_to_string(pty_settings_path(&cfg.parley_home, &sid)).unwrap())
            .unwrap();
    assert_eq!(
        pty_settings_val["skipDangerousModePermissionPrompt"], true,
        "Managed PTY settings must emit skipDangerousModePermissionPrompt: true"
    );
    assert_eq!(
        pty_settings_val["disableAllHooks"], false,
        "Managed PTY settings with PreToolUse/Stop hooks must enforce disableAllHooks: false"
    );
    assert_eq!(
        pty_settings_val["hooks"]["PreToolUse"][0]["matcher"], PTY_GUARD_MATCHER,
        "Managed PTY PreToolUse matcher must include AskUserQuestion"
    );
    let body_bs: Value = serde_json::from_str(&res_bs.raw_text).unwrap();
    assert_eq!(body_bs["read_from_spill"], false);
    assert_eq!(body_bs["used_bracketed_paste"], true);
    assert_eq!(body_bs["prompt_preview"], r"[用户]: reply OK for path C:\temp\ ");

    for special in ["!git status", "#save memory"] {
        let mut req = make_turn_req(&workspace, tmp.path().join("sp.jsonl"), &sid, special);
        req.turn_no = 2;
        let r = runner.run_turn(&req).unwrap();
        assert!(r.ok, "Special prefix `{special}` failed: {}", r.error);
        let b: Value = serde_json::from_str(&r.raw_text).unwrap();
        assert_eq!(b["read_from_spill"], false, "Expected Bracketed Paste for `{special}`");
        assert_eq!(b["used_bracketed_paste"], true);
        assert_eq!(b["typed_prefix"], PTY_PASTE_DIRECTIVE_PREFIX);
        assert_eq!(b["prompt_preview"], special);
    }

    // 6. Medium #5: `/compact` finishes promptly on `compact_boundary` ALONE (no Stop hook, no turn_duration).
    std::fs::write(workspace.join(".mock-compact-boundary-only"), "1").unwrap();
    let t0 = Instant::now();
    let compact = runner.compact_session(
        &sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            ..Default::default()
        },
    );
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "/compact must finish immediately on compact_boundary without waiting 240s"
    );
    assert!(compact.compacted, "compact_boundary-only failed: {}", compact.reason);
    assert_eq!(compact.post_tokens, Some(777));
    let _ = std::fs::remove_file(workspace.join(".mock-compact-boundary-only"));

    // 7. Critical #1: Concurrent stress test — hammer `active_pty_snapshots` / `pty_snapshot_for_session`
    //    while `close_pty_session` / `shutdown_all_pty` tear down sessions; must never AB-BA deadlock.
    let stop_readers = Arc::new(AtomicBool::new(false));
    let mut reader_threads = Vec::new();
    for _ in 0..4 {
        let r_ref = runner.clone();
        let stop_ref = stop_readers.clone();
        let sid_ref = sid.clone();
        reader_threads.push(std::thread::spawn(move || {
            while !stop_ref.load(Ordering::Relaxed) {
                let _ = r_ref.active_pty_snapshots();
                let _ = r_ref.pty_snapshot_for_session(&sid_ref);
                std::thread::yield_now();
            }
        }));
    }

    let stress_start = Instant::now();
    for round in 0..3 {
        let mut round_sids = Vec::new();
        for idx in 0..2 {
            let r = runner
                .run_turn(&make_turn_req(
                    &workspace,
                    tmp.path().join(format!("stress_{round}_{idx}.jsonl")),
                    "",
                    "stress ping",
                ))
                .unwrap();
            assert!(r.ok, "stress turn failed: {}", r.error);
            round_sids.push(r.session_id);
        }
        runner.close_pty_session(&round_sids[0]);
        runner.shutdown_all_pty();
    }
    stop_readers.store(true, Ordering::Relaxed);
    for th in reader_threads {
        th.join().expect("reader thread must not panic or hang");
    }
    assert!(
        stress_start.elapsed() < Duration::from_secs(30),
        "concurrent snapshot/shutdown stress test took too long (possible deadlock)"
    );
    assert!(runner.active_pty_snapshots().is_empty());
}

#[test]
fn pty_audit_fix_regressions_turn_fence_lifo_retire_mentions_dialogs_spinner_synthetic_and_compact_boundary() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let shared_cfg = Arc::new(RwLock::new(make_pty_config(tmp.path())));

    // -----------------------------------------------------------------------
    // 1. Item #6: single-line `@mention` uses Case A Bracketed Paste (zero Read call!),
    //    and empty / whitespace-only prompts are rejected cleanly!
    // -----------------------------------------------------------------------
    assert_eq!(
        plan_pty_prompt_delivery("[用户]: 问下 @codex").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine("[用户]: 问下 @codex".to_string())
    );
    assert_eq!(
        plan_pty_prompt_delivery("请看 @Cargo.toml").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine("请看 @Cargo.toml".to_string())
    );
    assert_eq!(
        plan_pty_prompt_delivery("@claude review").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine("@claude review".to_string())
    );
    assert!(plan_pty_prompt_delivery("   ").is_err());
    assert!(plan_pty_prompt_delivery("").is_err());
    assert_eq!(
        plan_pty_prompt_delivery("[用户]: hello world").unwrap(),
        PtyPromptDeliveryPlan::BracketedPasteSingleLine("[用户]: hello world".to_string())
    );

    // -----------------------------------------------------------------------
    // 2. #53 High #4: `--resume` history false-positive resistance in
    //    `detect_blocking_pty_dialog` & `is_pty_prompt_ready`
    // -----------------------------------------------------------------------
    // Replayed conversation mentioning auth/trust/accept/theme phrases WITH active status bar
    // must NEVER be flagged as a blocking dialog, and prompt IS ready.
    let resumed_with_bar: Vec<String> = vec![
        "User: We fixed the \"not logged in\" and \"please run /login\" handling.".into(),
        "Assistant: Also checked \"Yes, I accept\", \"Yes, I trust this folder\", and \"choose a theme\".".into(),
        "> Note: this is a Markdown blockquote in history.".into(),
        "────────────────────────────────────────────────────".into(),
        "❯ ".into(),
        "────────────────────────────────────────────────────".into(),
        "  bypass permissions on (shift+tab to cycle) · ? for shortcuts".into(),
    ];
    assert!(
        detect_blocking_pty_dialog(&resumed_with_bar).is_none(),
        "Active status bar must suppress dialog false positives on --resume history"
    );
    assert!(is_pty_prompt_ready(&resumed_with_bar, None));

    // Replayed prose discussing dialog strings WITHOUT menu structure (even before status bar)
    // must NOT falsely trigger blocking dialog detection.
    let resumed_prose_only: Vec<String> = vec![
        "Assistant: Make sure we test \"not logged in\" and \"Yes, I accept\".".into(),
        "Assistant: The onboarding flow mentions \"choose a theme\".".into(),
        "❯".into(),
    ];
    assert!(
        detect_blocking_pty_dialog(&resumed_prose_only).is_none(),
        "Prose history without dialog/menu structure must not trigger false dialog error"
    );

    // Real blocking dialogs STILL fail fast with the right SessionErrorKind!
    assert_eq!(
        detect_blocking_pty_dialog(&[
            "Do you trust the files in this folder?".into(),
            "❯ 1. Yes, I trust this folder".into(),
            "  2. No, exit".into(),
        ])
        .map(|(_, k)| k),
        Some(SessionErrorKind::Other)
    );
    assert_eq!(
        detect_blocking_pty_dialog(&[
            "WARNING: Claude Code running in Bypass Permissions mode".into(),
            "❯ 1. No, exit".into(),
            "  2. Yes, I accept".into(),
        ])
        .map(|(_, k)| k),
        Some(SessionErrorKind::Other)
    );
    assert_eq!(
        detect_blocking_pty_dialog(&["Not logged in · Please run /login".into()]).map(|(_, k)| k),
        Some(SessionErrorKind::AuthRequired)
    );
    assert_eq!(
        detect_blocking_pty_dialog(&[
            "Select login method:".into(),
            "❯ 1. Claude account with subscription".into(),
        ])
        .map(|(_, k)| k),
        Some(SessionErrorKind::AuthRequired)
    );

    // Markdown blockquotes & unnumbered confirmation menus must NOT report prompt ready.
    assert!(!is_pty_prompt_ready(
        &["> Note: remember to run tests".into()],
        None
    ));
    assert!(!is_pty_prompt_ready(&["❯ Yes, proceed".into()], None));
    assert!(!is_pty_prompt_ready(&["❯ No, cancel".into()], None));
    // Status bar buried in scrollback above the bottom 6 non-empty rows must NOT report ready.
    let mut buried_bar = vec!["? for shortcuts".to_string()];
    for i in 0..8 {
        buried_bar.push(format!("replayed line {i}"));
    }
    assert!(!is_pty_prompt_ready(&buried_bar, None));

    // -----------------------------------------------------------------------
    // 3. #50 Medium #6: `latest_jsonl_compact_boundary` helper
    // -----------------------------------------------------------------------
    let cb_sid = "22222222-3333-4444-5555-666666666666";
    let cb_claude_dir = shared_cfg.read().unwrap().claude_home();
    assert_eq!(
        latest_jsonl_compact_boundary(&cb_claude_dir, &workspace, cb_sid),
        None
    );
    let cb_proj = cb_claude_dir
        .join("projects")
        .join(encode_claude_project_slug(&workspace));
    std::fs::create_dir_all(&cb_proj).unwrap();
    let cb_jsonl = cb_proj.join(format!("{cb_sid}.jsonl"));
    let cb_lines = [
        json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-12-15T06:00:00Z","compactMetadata":{"postTokens":1000}}).to_string(),
        json!({"type":"assistant","message":{"id":"m1","model":"sonnet","content":[{"type":"text","text":"hi"}],"usage":{"input_tokens":50,"cache_read_input_tokens":950,"output_tokens":10}}}).to_string(),
        json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-12-15T07:00:00Z","compactMetadata":{"postTokens":2345}}).to_string(),
    ];
    std::fs::write(&cb_jsonl, cb_lines.join("\n") + "\n").unwrap();
    let expected_ts = chrono::DateTime::parse_from_rfc3339("2026-12-15T07:00:00Z")
        .unwrap()
        .timestamp() as u64;
    assert_eq!(
        latest_jsonl_compact_boundary(&cb_claude_dir, &workspace, cb_sid),
        Some((expected_ts, 2345))
    );
    // Also verify fallback when `postTokens` is omitted on `compact_boundary` and supplied by the next assistant record.
    let cb_sid2 = "33333333-4444-5555-6666-777777777777";
    let cb_jsonl2 = cb_proj.join(format!("{cb_sid2}.jsonl"));
    let cb_lines2 = [
        json!({"type":"system","subtype":"compact_boundary","timestamp":1_700_000_500u64,"compactMetadata":{"trigger":"auto"}}).to_string(),
        json!({"type":"assistant","message":{"id":"m2","model":"sonnet","content":[{"type":"text","text":"post"}],"usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":1500,"output_tokens":20}}}).to_string(),
    ];
    std::fs::write(&cb_jsonl2, cb_lines2.join("\n") + "\n").unwrap();
    assert_eq!(
        latest_jsonl_compact_boundary(&cb_claude_dir, &workspace, cb_sid2),
        Some((1_700_000_500, 1800))
    );

    let runner = Arc::new(ClaudeRunner::with_shared_config_and_pty_options(
        shared_cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd.clone()),
            max_live_sessions: 3,
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    ));

    // -----------------------------------------------------------------------
    // 4. #53 Low #11: Invalid `req.session_id` is refused before touching hooks/paths
    // -----------------------------------------------------------------------
    let bad_sid_req = make_turn_req(&workspace, tmp.path().join("bad_sid.jsonl"), "../evil", "hi");
    assert!(
        runner.run_turn(&bad_sid_req).is_err(),
        "Invalid non-UUID session_id must be rejected"
    );

    // -----------------------------------------------------------------------
    // 5. #53 Critical #1: Stale late `Stop` hook from Turn N & stale `turn_duration`
    //    MUST NOT prematurely end Turn N+1 with empty `ok: true`!
    // -----------------------------------------------------------------------
    let t_n = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("fence_n.jsonl"),
            "",
            "SCENARIO:TURN_DURATION_THEN_LATE_STOP",
        ))
        .unwrap();
    assert!(t_n.ok, "Turn N failed: {}", t_n.error);
    assert_eq!(t_n.raw_text, "turn-n-finished-via-duration");
    let fence_sid = t_n.session_id.clone();

    // Immediately launch Turn N+1 whose real reply arrives at ~850ms while Turn N's late Stop
    // fires around ~250ms into Turn N+1 (with zero `.jsonl` activity yet).
    let t_n1 = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("fence_n1.jsonl"),
            &fence_sid,
            "SCENARIO:DELAYED_REPLY",
        ))
        .unwrap();
    assert!(t_n1.ok, "Turn N+1 failed: {}", t_n1.error);
    assert!(
        t_n1.raw_text.contains("delayed-reply-ok"),
        "Stale Stop hook from Turn N must be absorbed by per-turn .jsonl fence, got raw_text={:?}",
        t_n1.raw_text
    );

    // Stray `system/turn_duration` arriving BEFORE Turn N+2 writes any user/assistant line must
    // also be ignored by the per-turn `.jsonl` fence.
    let t_n2 = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("fence_n2.jsonl"),
            &fence_sid,
            "SCENARIO:STALE_TURN_DURATION_BEFORE_REPLY",
        ))
        .unwrap();
    assert!(t_n2.ok, "Turn N+2 failed: {}", t_n2.error);
    assert_eq!(t_n2.raw_text, "survived-stale-turn-duration");

    // Live single-line `@mention` prompt delivers via Case A Bracketed Paste (zero spill, zero Read)!
    let t_mention = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mention.jsonl"),
            &fence_sid,
            "[用户]: 问下 @codex 看下 @Cargo.toml",
        ))
        .unwrap();
    assert!(t_mention.ok, "@mention turn failed: {}", t_mention.error);
    let mention_body: Value = serde_json::from_str(&t_mention.raw_text).unwrap();
    assert_eq!(mention_body["read_from_spill"], false);
    assert_eq!(mention_body["used_bracketed_paste"], true);
    assert_eq!(mention_body["typed_prefix"], "");
    assert!(mention_body["prompt_preview"].as_str().unwrap().contains("@codex"));

    // -----------------------------------------------------------------------
    // 6. #53 Medium #8 & Low #13: `<synthetic>` `isApiErrorMessage`, unclassified
    //    synthetic-only errors, NO stdout duplication, and nested rejected window reset!
    // -----------------------------------------------------------------------
    let syn_stream: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let syn_cap = syn_stream.clone();
    let syn_log = tmp.path().join("syn_api_err.jsonl");
    let mut syn_req = make_turn_req(
        &workspace,
        syn_log.clone(),
        &fence_sid,
        "SCENARIO:SYNTHETIC_API_ERROR",
    );
    syn_req.on_stdout_line = Some(Arc::new(move |_n, line| {
        syn_cap.lock().unwrap().push(line.to_string());
    }));
    let syn_res = runner.run_turn(&syn_req).unwrap();
    assert!(!syn_res.ok, "isApiErrorMessage synthetic error must fail (ok=false)");
    assert!(syn_res.error.contains("API Error: 500"));
    assert!(syn_res.raw_text.is_empty());
    let syn_stdout_chunks: Vec<RoomStreamChunk> = syn_stream
        .lock()
        .unwrap()
        .iter()
        .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
        .collect();
    assert!(
        !syn_stdout_chunks
            .iter()
            .any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("API Error: 500"))),
        "<synthetic> error must NOT be forwarded to on_stdout_line (would duplicate into chat bubble): {syn_stdout_chunks:?}"
    );
    assert!(
        std::fs::read_to_string(&syn_log)
            .unwrap()
            .contains("API Error: 500"),
        "<synthetic> error must still be logged to log_path for Live Log inspection"
    );

    let unclass_res = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("syn_credit.jsonl"),
            &fence_sid,
            "SCENARIO:SYNTHETIC_UNCLASSIFIED_ONLY",
        ))
        .unwrap();
    assert!(!unclass_res.ok, "empty assistant + synthetic error must fail (ok=false)");
    assert!(unclass_res.error.contains("Credit balance is too low"));

    let nested_rl = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("nested_rl.jsonl"),
            &fence_sid,
            "SCENARIO:NESTED_WINDOW_REJECTED",
        ))
        .unwrap();
    assert!(!nested_rl.ok);
    assert_eq!(
        nested_rl.session_error_kind,
        Some(SessionErrorKind::RateLimited {
            reset_hint: Some("1700500000".to_string())
        }),
        "Nested rejected unifiedWindows.seven_day.resetsAt must be preferred over allowed top-level resetsAt"
    );

    // -----------------------------------------------------------------------
    // 7. #53 High #2: `turn_mutex` LIFO mode-reset safety (concurrent RO -> FullAccess)
    // -----------------------------------------------------------------------
    shared_cfg.write().unwrap().claude_write_permission = ClaudeWritePermission::FullAccess;
    let r_ro = runner.clone();
    let r_rw = runner.clone();
    let ws_ro = workspace.clone();
    let ws_rw = workspace.clone();
    let sid_ro = fence_sid.clone();
    let sid_rw = fence_sid.clone();
    let log_ro = tmp.path().join("lifo_ro.jsonl");
    let log_rw = tmp.path().join("lifo_rw.jsonl");

    let th_ro = std::thread::spawn(move || {
        let mut req = make_turn_req(&ws_ro, log_ro, &sid_ro, "SCENARIO:SLOW_CHECK_HOOKS");
        req.readonly = true;
        r_ro.run_turn(&req).unwrap()
    });
    std::thread::sleep(Duration::from_millis(120));
    let th_rw = std::thread::spawn(move || {
        let mut req = make_turn_req(&ws_rw, log_rw, &sid_rw, "SCENARIO:SLOW_CHECK_HOOKS");
        req.readonly = false;
        r_rw.run_turn(&req).unwrap()
    });
    let res_ro = th_ro.join().unwrap();
    let res_rw = th_rw.join().unwrap();
    assert!(res_ro.ok && res_rw.ok);
    let body_ro: Value = serde_json::from_str(&res_ro.raw_text).unwrap();
    let body_rw: Value = serde_json::from_str(&res_rw.raw_text).unwrap();
    assert_eq!(body_ro["edit"]["decision"], "deny");
    assert_eq!(
        body_rw["edit"]["decision"], "passthrough",
        "Queued FullAccess turn must NOT be downgraded to readonly by prior turn's guard drop!"
    );
    assert_eq!(body_rw["bash_rm"]["decision"], "passthrough");

    // -----------------------------------------------------------------------
    // 8. #53 High #2 + #52 #5: `retire_after_turn` + monotonic `generation`
    //    `shutdown_all()` during an active turn MUST NOT kill it mid-turn and MUST NOT kill
    //    a newer session started after `shutdown_all()`; older session closes cleanly after turn!
    // -----------------------------------------------------------------------
    let parley_home = shared_cfg.read().unwrap().parley_home.clone();
    let r_inflight = runner.clone();
    let ws_inflight = workspace.clone();
    let sid_inflight = fence_sid.clone();
    let log_inflight = tmp.path().join("retire_inflight.jsonl");
    let th_inflight = std::thread::spawn(move || {
        r_inflight
            .run_turn(&make_turn_req(
                &ws_inflight,
                log_inflight,
                &sid_inflight,
                "SCENARIO:DELAYED_REPLY",
            ))
            .unwrap()
    });
    std::thread::sleep(Duration::from_millis(150));
    // Trigger shutdown_all() while `fence_sid` is actively mid-turn!
    runner.shutdown_all_pty();

    // Immediately launch a brand-new session B AFTER `shutdown_all_pty()` (higher generation).
    let post_switch = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("post_switch_b.jsonl"),
            "",
            "post switch fresh session",
        ))
        .unwrap();
    assert!(post_switch.ok, "Post-shutdown session B failed: {}", post_switch.error);
    let sid_b = post_switch.session_id.clone();

    // Older in-flight turn MUST complete successfully without being killed mid-turn.
    let inflight_res = th_inflight.join().unwrap();
    assert!(
        inflight_res.ok && inflight_res.raw_text.contains("delayed-reply-ok"),
        "In-flight turn must survive shutdown_all() via retire_after_turn: err={} raw={:?}",
        inflight_res.error,
        inflight_res.raw_text
    );
    // After in-flight turn completes, `fence_sid` is retired/closed & temp files cleaned,
    // while newer post-switch `sid_b` stays live!
    assert!(
        runner.pty_snapshot_for_session(&fence_sid).is_none(),
        "Retired session must be removed and closed after its in-flight turn finishes"
    );
    assert!(!pty_mode_state_path(&parley_home, &fence_sid).exists());
    assert!(!pty_settings_path(&parley_home, &fence_sid).exists());
    assert!(
        runner.pty_snapshot_for_session(&sid_b).is_some(),
        "Newer session spawned after shutdown_all() must remain live"
    );

    // -----------------------------------------------------------------------
    // 9. #53 Medium #9: Switching to `HeadlessPrint` closes live PTY for `sid_b` first!
    // -----------------------------------------------------------------------
    shared_cfg.write().unwrap().claude_execution_mode = ClaudeExecutionMode::HeadlessPrint;
    let headless_compact = runner.compact_session(&sid_b, &CompactContext { cwd: None, ..Default::default() });
    assert!(!headless_compact.compacted);
    assert!(
        runner.pty_snapshot_for_session(&sid_b).is_none(),
        "HeadlessPrint compact_session must close live PTY for sid before running -p -r"
    );
    shared_cfg.write().unwrap().claude_execution_mode = ClaudeExecutionMode::InteractivePty;

    // -----------------------------------------------------------------------
    // 10. #53 High #6: Ink spinner ticking over ConPTY MUST NOT defeat `idle_timeout_sec`!
    // -----------------------------------------------------------------------
    let mut idle_cfg = make_pty_config(tmp.path());
    idle_cfg.idle_timeout_sec = 2;
    idle_cfg.max_turn_timeout_sec = 0;
    let idle_runner = ClaudeRunner::with_pty_options(
        idle_cfg,
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd.clone()),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );
    let mut spin_req = make_turn_req(
        &workspace,
        tmp.path().join("spinner_idle.jsonl"),
        "",
        "SCENARIO:SPINNER_HANG",
    );
    spin_req.timeout_sec = 0.0;
    let spin_start = Instant::now();
    let spin_res = idle_runner.run_turn(&spin_req).unwrap();
    assert!(!spin_res.ok);
    assert!(
        spin_res.timed_out && spin_res.timed_out_idle,
        "ConPTY spinner ticks must NOT reset idle timeout: timed_out={} idle={} err={}",
        spin_res.timed_out,
        spin_res.timed_out_idle,
        spin_res.error
    );
    assert!(
        spin_start.elapsed() < Duration::from_secs(10),
        "Spinner idle timeout took too long: {:?}",
        spin_start.elapsed()
    );
    idle_runner.shutdown();

    // -----------------------------------------------------------------------
    // 11. #53 Low #13: Fresh Turn-1 evicted with no `.jsonl` created returns empty `session_id`
    // -----------------------------------------------------------------------
    let cancel_no_jsonl = Arc::new(AtomicBool::new(false));
    let trigger_no_jsonl = cancel_no_jsonl.clone();
    let r_no_jsonl = runner.clone();
    let mut req_no_jsonl = make_turn_req(
        &workspace,
        tmp.path().join("hang_no_jsonl.jsonl"),
        "",
        "SCENARIO:HANG_NO_JSONL",
    );
    req_no_jsonl.cancel = Some(cancel_no_jsonl);
    let th_no_jsonl = std::thread::spawn(move || r_no_jsonl.run_turn(&req_no_jsonl).unwrap());
    std::thread::sleep(Duration::from_millis(450));
    trigger_no_jsonl.store(true, Ordering::SeqCst);
    let res_no_jsonl = th_no_jsonl.join().unwrap();
    assert!(!res_no_jsonl.ok);
    assert!(
        res_no_jsonl.session_id.is_empty(),
        "Fresh Turn-1 evicted before any .jsonl was created must return empty session_id, got {:?}",
        res_no_jsonl.session_id
    );

    // -----------------------------------------------------------------------
    // 12. #68 Medium regression: Concurrent pool miss (`ReuseConcurrent`) closing
    //     the redundant sibling MUST NOT delete shared `pty-mode`/`pty-stop`/`settings` files
    //     or downgrade the winning live session's write turn to fail-closed `readonly`!
    // -----------------------------------------------------------------------
    shared_cfg.write().unwrap().claude_write_permission = ClaudeWritePermission::FullAccess;
    let concurrent_sid = "44444444-5555-6666-7777-888888888888".to_string();
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let mut c_handles = Vec::new();
    for idx in 0..2 {
        let r_c = runner.clone();
        let ws_c = workspace.clone();
        let sid_c = concurrent_sid.clone();
        let b_c = barrier.clone();
        let log_c = tmp.path().join(format!("concurrent_miss_{idx}.jsonl"));
        c_handles.push(std::thread::spawn(move || {
            let mut req = make_turn_req(&ws_c, log_c, &sid_c, "SCENARIO:SLOW_CHECK_HOOKS");
            req.readonly = false;
            b_c.wait();
            r_c.run_turn(&req).unwrap()
        }));
    }
    let c_res0 = c_handles.remove(0).join().unwrap();
    let c_res1 = c_handles.remove(0).join().unwrap();
    assert!(c_res0.ok, "Concurrent miss turn 0 failed: {}", c_res0.error);
    assert!(c_res1.ok, "Concurrent miss turn 1 failed: {}", c_res1.error);
    let c_body0: Value = serde_json::from_str(&c_res0.raw_text).unwrap();
    let c_body1: Value = serde_json::from_str(&c_res1.raw_text).unwrap();
    assert_eq!(
        c_body0["pid"], c_body1["pid"],
        "Concurrent miss must converge onto one pooled PID"
    );
    assert_eq!(
        c_body0["edit"]["decision"], "passthrough",
        "Winning FullAccess turn must not be downgraded by redundant sibling teardown"
    );
    assert_eq!(c_body0["bash_rm"]["decision"], "passthrough");
    assert_eq!(c_body1["edit"]["decision"], "passthrough");
    assert_eq!(c_body1["bash_rm"]["decision"], "passthrough");
    assert!(
        runner.pty_snapshot_for_session(&concurrent_sid).is_some(),
        "Winning session must stay live in pool after redundant sibling closes"
    );
    assert!(
        pty_mode_state_path(&parley_home, &concurrent_sid).is_file(),
        "Shared pty-mode file must NOT be deleted when redundant sibling closes"
    );
    assert!(
        pty_settings_path(&parley_home, &concurrent_sid).is_file(),
        "Shared settings file must NOT be deleted when redundant sibling closes"
    );
    assert!(
        pty_stop_marker_path(&parley_home, &concurrent_sid).is_file(),
        "Shared stop marker file must NOT be deleted when redundant sibling closes"
    );

    // -----------------------------------------------------------------------
    // 13. #73/#77: `shutdown_nonblocking()` bumps generation synchronously so an
    //     immediately spawned new session is NOT retired, AND a retiring isolated-home
    //     PTY's `statusLine` write to `-isolated.json` cannot pollute `-system.json`!
    // -----------------------------------------------------------------------
    // Seed an idle older session (`idle_old_sid`) AND an active retiring isolated-home session
    // (`retiring_iso_sid`) that will fire `statusLine(94%)` ~850ms later.
    let idle_seed = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("nb_idle_seed.jsonl"),
            "",
            "seed idle session for nonblocking shutdown",
        ))
        .unwrap();
    assert!(idle_seed.ok);
    let idle_old_sid = idle_seed.session_id.clone();

    let active_seed = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("nb_active_seed.jsonl"),
            "",
            "seed active isolated session",
        ))
        .unwrap();
    assert!(active_seed.ok);
    let retiring_iso_sid = active_seed.session_id.clone();

    // Clear both mode-scoped quota caches before the switch.
    delete_claude_quota_cache_for_mode(&parley_home, true);
    delete_claude_quota_cache_for_mode(&parley_home, false);
    assert!(quota_observation_from_claude_cache_for_mode(&parley_home, false).is_none());

    let r_retiring = runner.clone();
    let ws_retiring = workspace.clone();
    let sid_retiring = retiring_iso_sid.clone();
    let log_retiring = tmp.path().join("nb_retiring_iso.jsonl");
    let th_retiring = std::thread::spawn(move || {
        r_retiring
            .run_turn(&make_turn_req(
                &ws_retiring,
                log_retiring,
                &sid_retiring,
                "SCENARIO:DELAYED_REPLY STATUSLINE_HIGH",
            ))
            .unwrap()
    });
    std::thread::sleep(Duration::from_millis(150));

    // Synchronously trigger `shutdown_nonblocking()` (just like `engine.rs::update_settings`):
    // must return immediately without blocking on `/exit` of `idle_old_sid`!
    let nb_t0 = Instant::now();
    runner.shutdown_nonblocking();
    assert!(
        nb_t0.elapsed() < Duration::from_millis(250),
        "shutdown_nonblocking() must detach synchronously without blocking I/O (took {:?})",
        nb_t0.elapsed()
    );
    // `idle_old_sid` was synchronously detached from `sessions` before `shutdown_nonblocking` returned!
    assert!(
        runner.pty_snapshot_for_session(&idle_old_sid).is_none(),
        "Older idle session must be removed synchronously by shutdown_nonblocking()"
    );

    // Immediately spawn a brand-new post-switch session — its generation is already >= target_gen,
    // so it MUST survive and remain live after `shutdown_nonblocking`'s background closer finishes!
    let post_nb = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("nb_post_switch.jsonl"),
            "",
            "post nonblocking shutdown session",
        ))
        .unwrap();
    assert!(post_nb.ok, "Post-nonblocking turn failed: {}", post_nb.error);
    let post_nb_sid = post_nb.session_id.clone();

    // Wait for retiring isolated-home session to complete its in-flight turn & fire statusLine(94%).
    let retiring_res = th_retiring.join().unwrap();
    assert!(
        retiring_res.ok && retiring_res.raw_text.contains("delayed-reply-ok"),
        "Retiring isolated session must finish cleanly: err={} raw={:?}",
        retiring_res.error,
        retiring_res.raw_text
    );
    assert!(
        runner.pty_snapshot_for_session(&retiring_iso_sid).is_none(),
        "Retiring session must be removed once its active turn completes"
    );
    assert!(
        runner.pty_snapshot_for_session(&post_nb_sid).is_some(),
        "Brand-new session spawned immediately after shutdown_nonblocking() MUST stay live"
    );

    // Verify the retiring isolated-home PTY wrote its 94% quota ONLY to `-isolated.json`,
    // NEVER polluting `-system.json`!
    assert!(
        claude_quota_cache_path_for_mode(&parley_home, true).is_file(),
        "Retiring isolated PTY statusLine must write to claude-quota-cache-isolated.json"
    );
    let iso_q = quota_observation_from_claude_cache_for_mode(&parley_home, true)
        .expect("isolated quota observation");
    assert!(
        (iso_q.five_hour_end - 0.94).abs() < 1e-6,
        "expected 0.94 in isolated cache, got {}",
        iso_q.five_hour_end
    );
    assert!(
        !claude_quota_cache_path_for_mode(&parley_home, false).exists()
            && quota_observation_from_claude_cache_for_mode(&parley_home, false).is_none(),
        "Retiring isolated-home statusLine MUST NOT pollute system-mode quota cache!"
    );

    // -----------------------------------------------------------------------
    // 14. #79/#80 TOCTOU regression: `shutdown_nonblocking()` + immediate respawn
    //     of the SAME `session_id` while `sess_old` is still mid-`/exit` MUST NOT
    //     delete `sess_new`'s shared `pty-mode`/`pty-stop`/`settings` files, MUST NOT
    //     downgrade `FullAccess` -> `readonly`, MUST reset `pty-mode` to `readonly`
    //     after `sess_new`'s turn, and MUST clean up shared files once `sess_new` closes!
    // -----------------------------------------------------------------------
    shared_cfg.write().unwrap().claude_write_permission = ClaudeWritePermission::FullAccess;
    let same_sid = "55555555-6666-7777-8888-999999999999".to_string();
    let seed_same = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("toctou_seed.jsonl"),
            &same_sid,
            "SCENARIO:CHECK_HOOKS",
        ))
        .unwrap();
    assert!(seed_same.ok, "TOCTOU seed turn failed: {}", seed_same.error);
    let seed_same_body: Value = serde_json::from_str(&seed_same.raw_text).unwrap();
    let old_pid = seed_same_body["pid"].as_u64().expect("old pid");

    // Delay `/exit` by 600ms so `sess_old` exits right in the middle of `sess_new`'s
    // `SCENARIO:SLOW_CHECK_HOOKS` turn (which checks PreToolUse hooks after 450ms).
    let slow_exit_marker = workspace.join(".mock-slow-exit");
    std::fs::write(&slow_exit_marker, "600").unwrap();

    let nb_same_t0 = Instant::now();
    runner.shutdown_nonblocking();
    assert!(
        nb_same_t0.elapsed() < Duration::from_millis(250),
        "shutdown_nonblocking() must return immediately before 600ms /exit completes"
    );

    // Immediately launch a `FullAccess` write turn resuming the EXACT SAME `same_sid`
    // using an `@mention` spill prompt while `sess_old` is mid-`/exit`.
    let mut respawn_req = make_turn_req(
        &workspace,
        tmp.path().join("toctou_respawn.jsonl"),
        &same_sid,
        "SCENARIO:SLOW_CHECK_HOOKS @codex",
    );
    respawn_req.readonly = false;
    let respawn_res = runner.run_turn(&respawn_req).unwrap();
    let _ = std::fs::remove_file(&slow_exit_marker);

    // Ensure `sess_old`'s 600ms `/exit` + `force_terminate()` has definitely completed.
    if nb_same_t0.elapsed() < Duration::from_millis(1200) {
        std::thread::sleep(Duration::from_millis(1200) - nb_same_t0.elapsed());
    }

    assert!(
        respawn_res.ok,
        "Same-sid respawn turn during shutdown_nonblocking failed: {}",
        respawn_res.error
    );
    let respawn_body: Value = serde_json::from_str(&respawn_res.raw_text).unwrap();
    let new_pid = respawn_body["pid"].as_u64().expect("new pid");
    assert_ne!(
        old_pid, new_pid,
        "Respawned session after shutdown_nonblocking must have a fresh PID"
    );
    assert_eq!(
        respawn_body["edit"]["decision"], "passthrough",
        "Exiting sess_old MUST NOT delete pty-mode-{same_sid}.json or downgrade FullAccess!"
    );
    assert_eq!(respawn_body["bash_rm"]["decision"], "passthrough");
    assert!(
        runner.pty_snapshot_for_session(&same_sid).is_some(),
        "Respawned sess_new must remain live in pool after sess_old exits"
    );
    assert!(
        pty_mode_state_path(&parley_home, &same_sid).is_file(),
        "Shared pty-mode file must survive sess_old teardown while sess_new is live"
    );
    assert!(
        pty_stop_marker_path(&parley_home, &same_sid).is_file(),
        "Shared pty-stop file must survive sess_old teardown while sess_new is live"
    );
    assert!(
        pty_settings_path(&parley_home, &same_sid).is_file(),
        "Shared settings file must survive sess_old teardown while sess_new is live"
    );
    let post_mode: Value =
        serde_json::from_str(&std::fs::read_to_string(pty_mode_state_path(&parley_home, &same_sid)).unwrap())
            .unwrap();
    assert_eq!(
        post_mode["mode"], "readonly",
        "sess_new's ModeResetGuard must still reset pty-mode back to readonly after its turn"
    );

    // Follow-up turn must reuse `sess_new`'s exact PID cleanly.
    let followup_same = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("toctou_followup.jsonl"),
            &same_sid,
            "SCENARIO:CHECK_HOOKS",
        ))
        .unwrap();
    assert!(followup_same.ok);
    let followup_body: Value = serde_json::from_str(&followup_same.raw_text).unwrap();
    assert_eq!(
        followup_body["pid"].as_u64(),
        Some(new_pid),
        "Follow-up turn must reuse sess_new PID after sess_old finished exiting"
    );

    // Closing the last live instance (`sess_new`) MUST drop `live_instances[same_sid]` to 0
    // and delete all shared files cleanly (no refcount leak).
    runner.close_pty_session(&same_sid);
    assert!(!pty_mode_state_path(&parley_home, &same_sid).exists());
    assert!(!pty_stop_marker_path(&parley_home, &same_sid).exists());
    assert!(!pty_settings_path(&parley_home, &same_sid).exists());

    runner.shutdown();
}

#[test]
fn pty_round2_regressions_mid_session_dialogs_user_fence_unpooled_compact_and_sysprompt_reuse() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws_r2");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    // -----------------------------------------------------------------------
    // 1. Item #7 pool capacity bump: default cap is 4 (so 3 concurrent rooms don't evict)
    // -----------------------------------------------------------------------
    assert_eq!(MAX_LIVE_PTY_SESSIONS, 4);
    assert_eq!(ClaudePtyPoolOptions::default().max_live_sessions, 4);

    // -----------------------------------------------------------------------
    // 2. Item #4 unit coverage: survey, generic modal menu, and rate-limit dialogs
    // -----------------------------------------------------------------------
    assert_eq!(
        detect_blocking_pty_dialog(&[
            "How is Claude doing this session? (optional)".into(),
            "1: Bad    2: Fine    3: Good    0: Dismiss".into(),
        ])
        .map(|(_, k)| k),
        Some(SessionErrorKind::Other)
    );
    assert_eq!(
        detect_blocking_pty_dialog(&[
            "Select an option:".into(),
            "❯ 1. Keep changes".into(),
            "  2. Discard changes".into(),
            "Enter to confirm · Esc to cancel".into(),
        ])
        .map(|(_, k)| k),
        Some(SessionErrorKind::Other)
    );
    assert_eq!(
        detect_blocking_pty_dialog(&[
            "You've hit your 5-hour limit · resets 4pm (UTC)".into(),
            "What do you want to do?".into(),
            "❯ 1. Stop and wait for limit to reset".into(),
            "  2. Switch to extra usage".into(),
        ])
        .map(|(_, k)| k),
        Some(SessionErrorKind::RateLimited {
            reset_hint: Some("4pm (UTC)".to_string())
        })
    );
    // Busy output below an older `❯ ` without status bar must NOT report prompt ready.
    assert!(!is_pty_prompt_ready(
        &["❯ ".into(), "⠋ Background indexing in progress...".into()],
        None
    ));

    let runner = ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );

    // -----------------------------------------------------------------------
    // 3. System prompt matching on resume:
    //    - Byte-identical frozen `system_prompt` reuses the exact same live PID (zero restart).
    //    - A different `system_prompt` (or `None` -> `Some(...)`) MUST relaunch so the resumed
    //      process rewrites `prompt_snapshot` with the right room protocol.
    // -----------------------------------------------------------------------
    let mut sp_req1 = make_turn_req(&workspace, tmp.path().join("sp1.jsonl"), "", "sysprompt v1");
    sp_req1.system_prompt = Some("Parley L1 protocol v1".to_string());
    let sp_res1 = runner.run_turn(&sp_req1).unwrap();
    assert!(sp_res1.ok, "sysprompt turn 1 failed: {}", sp_res1.error);
    let sp_sid = sp_res1.session_id.clone();
    let sp_pid1 = serde_json::from_str::<Value>(&sp_res1.raw_text).unwrap()["pid"]
        .as_u64()
        .unwrap();

    let mut sp_req_same = make_turn_req(
        &workspace,
        tmp.path().join("sp_same.jsonl"),
        &sp_sid,
        "sysprompt v1 again",
    );
    sp_req_same.system_prompt = Some("Parley L1 protocol v1".to_string());
    let sp_res_same = runner.run_turn(&sp_req_same).unwrap();
    assert!(sp_res_same.ok, "sysprompt same turn failed: {}", sp_res_same.error);
    assert_eq!(
        serde_json::from_str::<Value>(&sp_res_same.raw_text).unwrap()["pid"].as_u64(),
        Some(sp_pid1),
        "Resumed turn with identical frozen system_prompt must reuse warm PTY PID with zero restart"
    );

    let mut sp_req2 = make_turn_req(
        &workspace,
        tmp.path().join("sp2.jsonl"),
        &sp_sid,
        "sysprompt v2",
    );
    sp_req2.system_prompt = Some("Parley L1 protocol v2 - changed".to_string());
    let sp_res2 = runner.run_turn(&sp_req2).unwrap();
    assert!(sp_res2.ok, "sysprompt turn 2 failed: {}", sp_res2.error);
    let sp_pid2 = serde_json::from_str::<Value>(&sp_res2.raw_text).unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_ne!(
        sp_pid2, sp_pid1,
        "Changing req.system_prompt on resumed session must relaunch with the new system prompt"
    );

    // Whitespace-only prompt is rejected cleanly without killing the warm PTY session!
    let blank_req = make_turn_req(&workspace, tmp.path().join("blank.jsonl"), &sp_sid, "  \r\n\t ");
    assert!(runner.run_turn(&blank_req).is_err());
    assert!(
        runner.pty_snapshot_for_session(&sp_sid).is_some(),
        "Rejecting empty prompt must leave existing warm PTY alive"
    );

    // -----------------------------------------------------------------------
    // 4. Unpooled `/compact` with `CompactContext.system_prompt` preserves the room protocol:
    //    - Case 4a: unpooled `/compact` WITHOUT `system_prompt` (`None`) must NOT be reused by a
    //      later room turn that has `system_prompt: Some(...)` (prevents silent protocol loss).
    //    - Case 4b: unpooled `/compact` WITH `system_prompt: Some(...)` launches `--resume` with
    //      `--append-system-prompt`, compacts natively (never `-p`), AND is reused by the next
    //      room turn with the same frozen `system_prompt` at zero restart cost!
    // -----------------------------------------------------------------------
    runner.close_pty_session(&sp_sid);
    assert!(
        runner.pty_snapshot_for_session(&sp_sid).is_none(),
        "Session must be evicted/unpooled before testing unpooled /compact"
    );

    // Case 4a: unpooled compact with system_prompt = None -> follow-up room turn MUST relaunch.
    let unpooled_no_prompt = runner.compact_session(
        &sp_sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            model: "sonnet".to_string(),
            effort: "medium".to_string(),
            system_prompt: None,
            add_dirs: Vec::new(),
            cancel: None,
        },
    );
    assert!(unpooled_no_prompt.compacted, "unpooled compact (None) failed: {}", unpooled_no_prompt.reason);
    let traces_none = read_mock_traces(&cfg.claude_home(), &sp_sid);
    let none_startup = traces_none
        .iter()
        .rev()
        .find(|v| v["event"] == "startup" && v["isResume"] == true)
        .expect("expected startup trace for unpooled compact (None)");
    let none_pid = none_startup["pid"].as_u64().unwrap();
    let after_none = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("after_unpooled_none.jsonl"),
            &sp_sid,
            "continue after promptless compact",
        ))
        .unwrap();
    assert!(after_none.ok);
    let after_none_pid = serde_json::from_str::<Value>(&after_none.raw_text).unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert_ne!(
        after_none_pid, none_pid,
        "Room turn with system_prompt: Some(...) MUST NOT reuse a promptless (None) compact PTY"
    );

    // Case 4b: unpooled compact WITH frozen room system_prompt -> carries `--append-system-prompt`
    // and IS reused by the follow-up room turn with the same frozen prompt!
    runner.close_pty_session(&sp_sid);
    let frozen_proto = "Parley frozen L1 protocol".to_string();
    let unpooled_compact = runner.compact_session(
        &sp_sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            model: "sonnet".to_string(),
            effort: "medium".to_string(),
            system_prompt: Some(frozen_proto.clone()),
            add_dirs: Vec::new(),
            cancel: None,
        },
    );
    assert!(unpooled_compact.supported);
    assert!(
        unpooled_compact.compacted,
        "Unpooled interactive /compact failed: {}",
        unpooled_compact.reason
    );
    assert_eq!(unpooled_compact.post_tokens, Some(1234));
    assert!(
        runner.pty_snapshot_for_session(&sp_sid).is_some(),
        "Freshly compacted resumed session should remain warm in the pool"
    );

    // Verify startup trace used `--resume <sid>`, carried `--append-system-prompt`, and NEVER `-p`.
    let compact_traces = read_mock_traces(&cfg.claude_home(), &sp_sid);
    let resume_startup = compact_traces
        .iter()
        .rev()
        .find(|v| v["event"] == "startup" && v["isResume"] == true)
        .expect("expected interactive --resume startup trace for unpooled /compact");
    let resume_argv: Vec<&str> = resume_startup["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!resume_argv.contains(&"-p"));
    assert!(resume_argv.contains(&"--resume"));
    assert!(
        resume_argv.contains(&"--append-system-prompt")
            || resume_argv.contains(&"--append-system-prompt-file"),
        "Unpooled /compact with room system_prompt must pass --append-system-prompt(-file): {:?}",
        resume_argv
    );
    let compact_pid = resume_startup["pid"].as_u64().unwrap();
    assert_ne!(compact_pid, after_none_pid);

    // Follow-up turn with matching `system_prompt: Some("Parley frozen L1 protocol")` reuses PID!
    let after_compact = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("after_unpooled_compact.jsonl"),
            &sp_sid,
            "continue after unpooled compact",
        ))
        .unwrap();
    assert!(after_compact.ok, "follow-up after unpooled compact failed: {}", after_compact.error);
    assert_eq!(
        serde_json::from_str::<Value>(&after_compact.raw_text).unwrap()["pid"].as_u64(),
        Some(compact_pid),
        "Follow-up turn with matching frozen room prompt must reuse freshly compacted warm PTY PID"
    );

    // Case 4c: unpooled `/compact` carrying `add_dirs` (e.g. room attachments dir) deliberately
    // omits `--add-dir` on interactive ConPTY (Claude Code 2.1.348 blocks on `"Adding a new directory"`
    // trust modal for untrusted `--add-dir` paths, while `--dangerously-skip-permissions` already allows
    // `Read`) AND is still reused (same PID) by a follow-up turn carrying `req.add_dirs`!
    runner.close_pty_session(&sp_sid);
    let att_dir = tmp.path().join("room_attachments");
    std::fs::create_dir_all(&att_dir).unwrap();
    let unpooled_with_add_dirs = runner.compact_session(
        &sp_sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            model: "sonnet".to_string(),
            effort: "medium".to_string(),
            system_prompt: Some(frozen_proto.clone()),
            add_dirs: vec![att_dir.clone()],
            cancel: None,
        },
    );
    assert!(
        unpooled_with_add_dirs.compacted,
        "Unpooled /compact with add_dirs failed: {}",
        unpooled_with_add_dirs.reason
    );
    let traces_add_dir = read_mock_traces(&cfg.claude_home(), &sp_sid);
    let add_dir_startup = traces_add_dir
        .iter()
        .rev()
        .find(|v| v["event"] == "startup" && v["isResume"] == true)
        .expect("expected startup trace for unpooled compact with add_dirs");
    let add_dir_argv: Vec<&str> = add_dir_startup["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !add_dir_argv.contains(&"--add-dir"),
        "Interactive ConPTY must NOT pass --add-dir (triggers blocking trust modal in Claude 2.1.348): {:?}",
        add_dir_argv
    );
    let add_dir_compact_pid = add_dir_startup["pid"].as_u64().unwrap();
    let mut follow_req = make_turn_req(
        &workspace,
        tmp.path().join("after_add_dir_compact.jsonl"),
        &sp_sid,
        "continue after add_dir compact",
    );
    follow_req.add_dirs = vec![att_dir.clone()];
    let after_add_dir = runner.run_turn(&follow_req).unwrap();
    assert!(after_add_dir.ok);
    assert_eq!(
        serde_json::from_str::<Value>(&after_add_dir.raw_text).unwrap()["pid"].as_u64(),
        Some(add_dir_compact_pid),
        "Follow-up turn carrying add_dirs must still reuse freshly compacted warm PTY PID"
    );

    // -----------------------------------------------------------------------
    // 5. Item #4: Mid-session unexpected survey / menu / unready prompt on reused warm PTY
    //    MUST NOT receive ANY typed prompt bytes — Parley evicts and cleanly relaunches
    //    `--resume <sid>` once! Mid-session auth/rate-limit dialogs fail cleanly without typing!
    // -----------------------------------------------------------------------
    for (scenario, label) in [
        ("SCENARIO:AFTER_TURN_SHOW_SURVEY", "survey"),
        ("SCENARIO:AFTER_TURN_SHOW_MENU", "menu"),
        ("SCENARIO:AFTER_TURN_BUSY_NOT_READY", "unready"),
    ] {
        let seed = runner
            .run_turn(&make_turn_req(
                &workspace,
                tmp.path().join(format!("mid_{label}_t1.jsonl")),
                "",
                scenario,
            ))
            .unwrap();
        assert!(seed.ok, "{label} seed failed: {}", seed.error);
        let mid_sid = seed.session_id.clone();
        let dirty_pid = serde_json::from_str::<Value>(&seed.raw_text).unwrap()["pid"]
            .as_u64()
            .unwrap();
        // Let the mock CLI render the mid-session modal / unready screen while idle.
        std::thread::sleep(Duration::from_millis(200));

        let recovered = runner
            .run_turn(&make_turn_req(
                &workspace,
                tmp.path().join(format!("mid_{label}_t2.jsonl")),
                &mid_sid,
                "123456 clean prompt after mid-session dialog",
            ))
            .unwrap();
        assert!(
            recovered.ok,
            "Turn 2 failed to recover from mid-session {label}: {}",
            recovered.error
        );
        let rec_body: Value = serde_json::from_str(&recovered.raw_text).unwrap();
        let clean_pid = rec_body["pid"].as_u64().unwrap();
        assert_ne!(
            clean_pid, dirty_pid,
            "Dirty {label} PTY must be evicted and relaunched with a clean --resume PID"
        );
        assert_eq!(rec_body["is_resume"], true);
        assert_eq!(
            rec_body["prompt_preview"],
            "123456 clean prompt after mid-session dialog"
        );

        let traces = read_mock_traces(&cfg.claude_home(), &mid_sid);
        let modal_inputs: Vec<&Value> = traces
            .iter()
            .filter(|v| v["event"] == "modal_input_received")
            .collect();
        assert!(
            modal_inputs.is_empty(),
            "Parley MUST NEVER type into a mid-session {label} screen! got: {modal_inputs:?}"
        );
        runner.close_pty_session(&mid_sid);
    }

    // Mid-session AuthRequired dialog on reused warm PTY -> NEVER types, evicts, returns AuthRequired!
    let auth_seed = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mid_auth_t1.jsonl"),
            "",
            "SCENARIO:AFTER_TURN_SHOW_AUTH_DIALOG",
        ))
        .unwrap();
    assert!(auth_seed.ok);
    let auth_sid = auth_seed.session_id.clone();
    std::thread::sleep(Duration::from_millis(200));
    let auth_t2 = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mid_auth_t2.jsonl"),
            &auth_sid,
            "should never be typed into auth dialog",
        ))
        .unwrap();
    assert!(!auth_t2.ok);
    assert_eq!(auth_t2.session_error_kind, Some(SessionErrorKind::AuthRequired));
    assert!(auth_t2.session_id.is_empty());
    assert!(
        runner.pty_snapshot_for_session(&auth_sid).is_none(),
        "Auth-blocked PTY must be evicted immediately"
    );
    let auth_traces = read_mock_traces(&cfg.claude_home(), &auth_sid);
    assert!(
        !auth_traces.iter().any(|v| v["event"] == "modal_input_received"),
        "Parley must never type into a mid-session auth dialog"
    );

    // Mid-session RateLimited dialog on reused warm PTY -> NEVER types, evicts, returns RateLimited!
    let rl_seed = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mid_rl_t1.jsonl"),
            "",
            "SCENARIO:AFTER_TURN_SHOW_RATELIMIT_DIALOG",
        ))
        .unwrap();
    assert!(rl_seed.ok);
    let rl_sid = rl_seed.session_id.clone();
    std::thread::sleep(Duration::from_millis(200));
    let rl_t2 = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mid_rl_t2.jsonl"),
            &rl_sid,
            "should never be typed into rate-limit dialog",
        ))
        .unwrap();
    assert!(!rl_t2.ok);
    assert_eq!(
        rl_t2.session_error_kind,
        Some(SessionErrorKind::RateLimited {
            reset_hint: Some("4pm (UTC)".to_string())
        })
    );
    assert!(runner.pty_snapshot_for_session(&rl_sid).is_none());
    let rl_traces = read_mock_traces(&cfg.claude_home(), &rl_sid);
    assert!(
        !rl_traces.iter().any(|v| v["event"] == "modal_input_received"),
        "Parley must never type into a mid-session rate-limit dialog"
    );

    // -----------------------------------------------------------------------
    // 6. Item #5: Delayed Stop hook from Turn N landing AFTER Turn N+1 writes its
    //    echoed `user` `.jsonl` line (and BEFORE Turn N+1's `assistant` line) MUST
    //    be absorbed so Turn N+1 returns the full assistant reply!
    // -----------------------------------------------------------------------
    let fence_t1 = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("item5_t1.jsonl"),
            "",
            "SCENARIO:TURN_DURATION_VERY_LATE_STOP",
        ))
        .unwrap();
    assert!(fence_t1.ok, "Item #5 Turn N failed: {}", fence_t1.error);
    assert_eq!(fence_t1.raw_text, "turn-n-very-late-stop");
    let item5_sid = fence_t1.session_id.clone();

    // Immediately launch Turn N+1: mock CLI writes `type: "user"` immediately, Turn N's 2050ms
    // stale Stop lands ~200-300ms into Turn N+1 (AFTER `user` was polled!), and Turn N+1's real
    // `assistant` reply + Stop arrive at ~750ms!
    let fence_t2 = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("item5_t2.jsonl"),
            &item5_sid,
            "SCENARIO:ECHO_USER_THEN_DELAYED_ASSISTANT",
        ))
        .unwrap();
    assert!(fence_t2.ok, "Item #5 Turn N+1 failed: {}", fence_t2.error);
    assert!(
        fence_t2
            .raw_text
            .contains("full-reply-after-user-and-stale-stop"),
        "Stale Stop after echoed `user` line must NOT prematurely close Turn N+1! got raw_text={:?}",
        fence_t2.raw_text
    );

    // -----------------------------------------------------------------------
    // 7. Item #6: Multiline prompt starting with `/foo\r\n!echo bad\r\n#note`
    //    uses Case B (CRLF -> LF, typed prefix outside paste, 0 slash/shell hijack!)
    // -----------------------------------------------------------------------
    let combo_prompt = "/fake_slash_cmd\r\n!echo BANG_BAD\r\n#note_line\r\n@Cargo.toml\r\ntrailing\\";
    let combo_res = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("item6_combo.jsonl"),
            &item5_sid,
            combo_prompt,
        ))
        .unwrap();
    assert!(combo_res.ok, "Item #6 combo prompt failed: {}", combo_res.error);
    let combo_body: Value = serde_json::from_str(&combo_res.raw_text).unwrap();
    assert_eq!(combo_body["read_from_spill"], false);
    assert_eq!(combo_body["used_bracketed_paste"], true);
    assert_eq!(combo_body["typed_prefix"], PTY_PASTE_DIRECTIVE_PREFIX);
    assert_eq!(
        combo_body["prompt_preview"],
        "/fake_slash_cmd\n!echo BANG_BAD\n#note_line\n@Cargo.toml\ntrailing\\ "
    );
    let combo_traces = read_mock_traces(&cfg.claude_home(), &item5_sid);
    assert!(
        !combo_traces
            .iter()
            .any(|v| v["event"] == "hijacked_tui_command"),
        "Typed prefix outside Bracketed Paste must prevent slash/shell hijacking"
    );

    // -----------------------------------------------------------------------
    // 8. Item #4 pre-delivery screen check on `compact_session` (reused warm PTY
    //    with mid-session survey recovers cleanly via `--resume <sid>` without typing
    //    `/compact` into survey; mid-session auth dialog fails cleanly without typing!)
    // -----------------------------------------------------------------------
    let c_survey_seed = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mid_compact_survey_t1.jsonl"),
            "",
            "SCENARIO:AFTER_TURN_SHOW_SURVEY",
        ))
        .unwrap();
    assert!(c_survey_seed.ok);
    let c_survey_sid = c_survey_seed.session_id.clone();
    std::thread::sleep(Duration::from_millis(200));
    let c_survey_res = runner.compact_session(
        &c_survey_sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            model: "sonnet".to_string(),
            effort: "medium".to_string(),
            system_prompt: Some("Parley frozen L1 protocol".to_string()),
            add_dirs: Vec::new(),
            cancel: None,
        },
    );
    assert!(
        c_survey_res.compacted,
        "compact_session should evict dirty survey PTY and succeed via clean --resume: {}",
        c_survey_res.reason
    );
    assert!(
        !read_mock_traces(&cfg.claude_home(), &c_survey_sid)
            .iter()
            .any(|v| v["event"] == "modal_input_received"),
        "compact_session must NEVER type /compact into a mid-session survey"
    );
    runner.close_pty_session(&c_survey_sid);

    let c_auth_seed = runner
        .run_turn(&make_turn_req(
            &workspace,
            tmp.path().join("mid_compact_auth_t1.jsonl"),
            "",
            "SCENARIO:AFTER_TURN_SHOW_AUTH_DIALOG",
        ))
        .unwrap();
    assert!(c_auth_seed.ok);
    let c_auth_sid = c_auth_seed.session_id.clone();
    std::thread::sleep(Duration::from_millis(200));
    let c_auth_res = runner.compact_session(
        &c_auth_sid,
        &CompactContext {
            cwd: Some(workspace.clone()),
            ..Default::default()
        },
    );
    assert!(!c_auth_res.compacted);
    assert!(c_auth_res.reason.to_ascii_lowercase().contains("authentication"));
    assert!(runner.pty_snapshot_for_session(&c_auth_sid).is_none());
    assert!(
        !read_mock_traces(&cfg.claude_home(), &c_auth_sid)
            .iter()
            .any(|v| v["event"] == "modal_input_received"),
        "compact_session must NEVER type /compact into an auth dialog"
    );

    runner.shutdown();
}

#[tokio::test]
async fn claude_pty_arbiter_transport_uses_interactive_conpty_deny_all_guard_and_cleans_up_handles() {
    use parley_core::arbiter::{ClaudeArbiterRequest, ClaudeArbiterTransport};
    use parley_core::runners::claude_pty::{
        ClaudePtyArbiterTransport, MAX_WORKER_PTY_SESSIONS, PTY_DENY_ALL_GUARD_MATCHER,
    };

    assert_eq!(MAX_WORKER_PTY_SESSIONS, 3);
    assert_eq!(MAX_WORKER_PTY_SESSIONS + 1, MAX_LIVE_PTY_SESSIONS);

    let tmp = TempDir::new().unwrap();
    let scratch = tmp.path().join("arbiter_scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());
    let shared_cfg = Arc::new(RwLock::new(cfg.clone()));

    let transport = ClaudePtyArbiterTransport::with_pool_options(
        shared_cfg,
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            max_live_sessions: 99, // must clamp internally to 1!
            ..Default::default()
        },
    );

    let reply = transport
        .run_arbiter_turn(ClaudeArbiterRequest {
            system_prompt: "You are a zero-tool JSON arbiter.".to_string(),
            user_prompt: "SCENARIO:CHECK_HOOKS".to_string(),
            model: "haiku".to_string(),
            effort: "low".to_string(),
            timeout: Duration::from_secs(15),
            scratch_dir: scratch.clone(),
            cancel: None,
        })
        .await
        .expect("interactive ConPTY Claude arbiter turn must succeed");

    // 1. Verify interactive ConPTY (NEVER `-p`), `--setting-sources ""`, `--tools ""`,
    //    AND fail-closed deny-all PreToolUse guard (`deny_all` mode denies EVERY tool).
    let hook_report: Value = serde_json::from_str(reply.trim())
        .unwrap_or_else(|e| panic!("expected JSON hook report from mock PTY ({e}): {reply}"));
    for tool_key in [
        "edit",
        "ask_user",
        "mcp_store",
        "mcp_search",
        "bash_rm",
        "bash_cargo",
        "bash_push",
    ] {
        assert_eq!(
            hook_report[tool_key]["decision"], "deny",
            "zero-tool Claude arbiter MUST deny `{tool_key}` in deny_all mode: {hook_report}"
        );
    }

    // Inspect mock trace file written under isolated claude_home to confirm zero `-p` flag &
    // exact zero-tool CLI flags + `PTY_DENY_ALL_GUARD_MATCHER`.
    let trace_file = std::fs::read_dir(cfg.claude_home())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("mock-trace-") && n.ends_with(".jsonl"))
        })
        .expect("mock trace file must exist");
    let traces: Vec<Value> = std::fs::read_to_string(&trace_file)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let boot = traces
        .iter()
        .find(|v| v["event"] == "startup")
        .expect("startup trace");
    let argv: Vec<String> = boot["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    assert!(
        !argv.iter().any(|a| a == "-p" || a == "--print"),
        "Claude arbiter MUST NEVER invoke headless `-p`: {argv:?}"
    );
    assert!(
        argv.windows(2).any(|w| w[0] == "--tools" && w[1].is_empty()),
        "Claude arbiter must pass `--tools \"\"`: {argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--setting-sources" && w[1].is_empty()),
        "Claude arbiter must pass `--setting-sources \"\"`: {argv:?}"
    );
    assert!(
        argv.iter().any(|a| a == "--strict-mcp-config"),
        "Claude arbiter must pass `--strict-mcp-config`: {argv:?}"
    );
    assert_eq!(PTY_DENY_ALL_GUARD_MATCHER, ".*");

    // 2. Pool must be empty after ephemeral arbiter turn AND `scratch` must be removable
    //    immediately on Windows (proving zero leaked ConPTY process handles!).
    assert!(
        transport.active_snapshots().is_empty(),
        "ephemeral arbiter ConPTY session must close cleanly after turn"
    );
    std::fs::remove_dir_all(&scratch)
        .expect("scratch_dir must be cleanly removable on Windows with no lingering ConPTY CWD handle");

    // 3. Early-exit / failed turn (e.g. startup blocking dialog -> `Ok(TurnResult)` with empty
    //    `session_id` or error) must ALSO unconditionally shut down the 1-slot arbiter pool so
    //    no Windows ConPTY CWD handle lingers on `scratch_fail`.
    let scratch_fail = tmp.path().join("arbiter_scratch_fail");
    std::fs::create_dir_all(&scratch_fail).unwrap();
    std::fs::write(scratch_fail.join(".mock-dialog"), "trust").unwrap();
    let fail_res = transport
        .run_arbiter_turn(ClaudeArbiterRequest {
            system_prompt: "You are a zero-tool JSON arbiter.".to_string(),
            user_prompt: "SCENARIO:CHECK_HOOKS".to_string(),
            model: "haiku".to_string(),
            effort: "low".to_string(),
            timeout: Duration::from_secs(10),
            scratch_dir: scratch_fail.clone(),
            cancel: None,
        })
        .await;
    assert!(
        fail_res.is_err(),
        "blocking startup dialog must fail arbiter turn cleanly: {fail_res:?}"
    );
    assert!(
        transport.active_snapshots().is_empty(),
        "ephemeral arbiter ConPTY pool must be empty after early-exit / failed turn"
    );
    std::fs::remove_dir_all(&scratch_fail).expect(
        "failed arbiter scratch_dir must be cleanly removable on Windows with no lingering ConPTY CWD handle",
    );
    transport.shutdown();
}

#[test]
fn claude_pty_pool_concurrent_spawns_enforce_max_cap_under_toctou() {
    use parley_core::runners::claude_pty::ClaudePtyPool;
    use std::sync::Barrier;

    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws_cap");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    let pool = Arc::new(ClaudePtyPool::with_options(ClaudePtyPoolOptions {
        binary_override: Some(mock_cmd),
        max_live_sessions: 3,
        startup_timeout: Duration::from_secs(12),
        ..Default::default()
    }));

    // Seed 2 warm idle sessions (`map.len() == 2 < 3`).
    let mut idle_sids = Vec::new();
    for i in 0..2 {
        let res = pool
            .run_turn(
                &cfg,
                &make_turn_req(
                    &workspace,
                    tmp.path().join(format!("idle_{i}.jsonl")),
                    "",
                    &format!("warm idle {i}"),
                ),
            )
            .unwrap();
        assert!(res.ok, "idle seed {i} failed: {}", res.error);
        idle_sids.push(res.session_id);
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(pool.active_snapshots().len(), 2);

    // Launch 3 concurrent new-session turns simultaneously (all 3 miss the pool while 2 idle
    // sessions exist). `in_flight_spawns` + post-insert LRU eviction must evict BOTH idle
    // sessions and strictly enforce `<= 3` live sessions in the pool (never 5!).
    let barrier = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for i in 0..3 {
        let p = pool.clone();
        let c = cfg.clone();
        let ws = workspace.clone();
        let log = tmp.path().join(format!("conc_{i}.jsonl"));
        let b = barrier.clone();
        handles.push(std::thread::spawn(move || {
            b.wait();
            let res = p
                .run_turn(&c, &make_turn_req(&ws, log, "", &format!("concurrent {i}")))
                .unwrap();
            assert!(res.ok, "concurrent spawn {i} failed: {}", res.error);
            res.session_id
        }));
    }

    let new_sids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let snaps = pool.active_snapshots();
    assert!(
        snaps.len() <= 3,
        "concurrent spawns must NEVER exceed max_live_sessions=3 (got {}: {:?})",
        snaps.len(),
        snaps.iter().map(|s| &s.session_id).collect::<Vec<_>>()
    );
    for old_sid in &idle_sids {
        assert!(
            !snaps.iter().any(|s| &s.session_id == old_sid),
            "idle session `{old_sid}` should have been evicted by 3 concurrent misses"
        );
    }
    for sid in &new_sids {
        assert!(
            snaps.iter().any(|s| &s.session_id == sid),
            "new concurrent session `{sid}` should be live in pool"
        );
    }
    pool.shutdown_all();
}

#[test]
fn claude_pty_deny_all_static_guards_fail_closed_without_state_file() {
    use parley_core::runners::claude_pty::{
        PTY_DENY_ALL_GUARD_JS, PTY_DENY_ALL_GUARD_PS1, PTY_DENY_ALL_GUARD_PY,
    };

    let tmp = TempDir::new().unwrap();
    let missing_state = tmp.path().join("does-not-exist-mode.json");
    let payloads = [
        r#"{"tool_name":"Read","tool_input":{"file_path":"README.md"}}"#,
        r#"{"tool_name":"Bash","tool_input":{"command":"git status"}}"#,
        r#"{"tool_name":"mcp__memory__search","tool_input":{}}"#,
        "{malformed-json",
    ];

    let assert_deny = |runtime: &str, out: &std::process::Output, stdin: &str| {
        assert!(
            out.status.success(),
            "{runtime} deny-all guard failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("{runtime} deny-all guard did not output JSON ({e}): stdout={stdout:?}")
        });
        assert_eq!(
            parsed["hookSpecificOutput"]["permissionDecision"], "deny",
            "{runtime} deny-all guard MUST fail closed even without state file (stdin={stdin}): {parsed}"
        );
    };

    // 1. Node.js
    if let Ok(node_bin) = which::which("node") {
        let script = tmp.path().join("deny-all.js");
        std::fs::write(&script, PTY_DENY_ALL_GUARD_JS).unwrap();
        for stdin in payloads {
            let mut child = std::process::Command::new(&node_bin)
                .arg(&script)
                .arg(&missing_state)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(stdin.as_bytes())
                    .unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert_deny("node", &out, stdin);
        }
    }

    // 2. Python
    if let Some(py_bin) = ["python3", "python"].into_iter().find_map(|b| {
        which::which(b).ok().filter(|p| {
            !p.to_string_lossy()
                .to_ascii_lowercase()
                .contains("windowsapps")
        })
    }) {
        let script = tmp.path().join("deny-all.py");
        std::fs::write(&script, PTY_DENY_ALL_GUARD_PY).unwrap();
        for stdin in payloads {
            let mut child = std::process::Command::new(&py_bin)
                .arg(&script)
                .arg(&missing_state)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(stdin.as_bytes())
                    .unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert_deny("python", &out, stdin);
        }
    }

    // 3. Windows PowerShell
    #[cfg(windows)]
    {
        let script = tmp.path().join("deny-all.ps1");
        std::fs::write(&script, PTY_DENY_ALL_GUARD_PS1).unwrap();
        for stdin in payloads {
            let mut child = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .arg(&missing_state)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(stdin.as_bytes())
                    .unwrap();
            }
            let out = child.wait_with_output().unwrap();
            assert_deny("powershell", &out, stdin);
        }
    }
}

#[tokio::test]
async fn claude_pty_arbiter_transport_caps_startup_timeout_and_skips_graceful_cancel() {
    use parley_core::arbiter::{ClaudeArbiterRequest, ClaudeArbiterTransport};
    use parley_core::runners::claude_pty::ClaudePtyArbiterTransport;

    let tmp = TempDir::new().unwrap();
    let cfg = make_pty_config(tmp.path());
    let shared_cfg = Arc::new(RwLock::new(cfg.clone()));

    // Part A: External `req.cancel` on a hanging ephemeral arbiter turn skips 5s Esc+Ctrl+C
    // graceful cancel and force-terminates directly (< 2.5s), removing empty project slug dirs.
    let mock_cmd = write_mock_cli(tmp.path());
    let scratch_cancel = tmp.path().join("arbiter_cancel");
    std::fs::create_dir_all(&scratch_cancel).unwrap();
    let transport_a = ClaudePtyArbiterTransport::with_pool_options(
        shared_cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cf_bg = cancel_flag.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        cf_bg.store(true, Ordering::SeqCst);
    });
    let cancel_started = Instant::now();
    let cancel_res = transport_a
        .run_arbiter_turn(ClaudeArbiterRequest {
            system_prompt: "arbiter".to_string(),
            user_prompt: "SCENARIO:HANG_FOREVER".to_string(),
            model: "haiku".to_string(),
            effort: "low".to_string(),
            timeout: Duration::from_secs(15),
            scratch_dir: scratch_cancel.clone(),
            cancel: Some(cancel_flag),
        })
        .await;
    assert!(cancel_res.is_err(), "cancelled arbiter turn must fail");
    assert!(
        cancel_started.elapsed() < Duration::from_secs(4),
        "ephemeral arbiter cancel must skip 5s Esc+Ctrl+C graceful cancel (elapsed={:?})",
        cancel_started.elapsed()
    );
    std::fs::remove_dir_all(&scratch_cancel).expect("scratch_cancel removable after force-kill");
    transport_a.shutdown();

    // Part B: `startup_timeout` (25s default) is capped by `req.timeout` (2s) so an arbiter
    // process that never reaches prompt-ready fails within ~2s instead of 25s.
    let hang_boot_script = tmp.path().join("mock_hang_boot.js");
    std::fs::write(
        &hang_boot_script,
        "process.stdout.write('booting without prompt...\\r\\n'); setInterval(() => {}, 1000);\n",
    )
    .unwrap();
    let node_bin = which::which("node").expect("node must exist on PATH for mock CLI");
    let scratch_boot = tmp.path().join("arbiter_boot_timeout");
    std::fs::create_dir_all(&scratch_boot).unwrap();
    let transport_b = ClaudePtyArbiterTransport::with_pool_options(
        shared_cfg,
        ClaudePtyPoolOptions {
            binary_override: Some(vec![
                node_bin.to_string_lossy().to_string(),
                hang_boot_script.to_string_lossy().to_string(),
            ]),
            startup_timeout: Duration::from_secs(25),
            ..Default::default()
        },
    );
    let boot_started = Instant::now();
    let boot_res = transport_b
        .run_arbiter_turn(ClaudeArbiterRequest {
            system_prompt: "arbiter".to_string(),
            user_prompt: "hello".to_string(),
            model: "haiku".to_string(),
            effort: "low".to_string(),
            timeout: Duration::from_secs(2),
            scratch_dir: scratch_boot.clone(),
            cancel: None,
        })
        .await;
    assert!(boot_res.is_err(), "hung boot must time out");
    assert!(
        boot_started.elapsed() < Duration::from_secs(6),
        "arbiter startup_timeout must be capped by req.timeout=2s, not 25s (elapsed={:?})",
        boot_started.elapsed()
    );
    std::fs::remove_dir_all(&scratch_boot).expect("scratch_boot removable after timeout");
    transport_b.shutdown();
}

#[test]
fn pty_mid_turn_tool_use_narration_excluded_and_cost_telemetry_populated() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspace_narration");
    std::fs::create_dir_all(&workspace).unwrap();
    let mock_cmd = write_mock_cli(tmp.path());
    let cfg = make_pty_config(tmp.path());

    let runner = ClaudeRunner::with_pty_options(
        cfg.clone(),
        ClaudePtyPoolOptions {
            binary_override: Some(mock_cmd),
            startup_timeout: Duration::from_secs(10),
            ..Default::default()
        },
    );

    // 1. Multi-step tool_use turn without `cost-state` or `statusLine` cost:
    //    - `raw_text` must contain ONLY the final non-`tool_use` Chinese reply.
    //    - Intermediate English narration lines route to `ThinkingDelta` (NOT `AssistantBlockText`).
    //    - `session_cost_usd` falls back to accurate token-based USD estimate (never `None`).
    let streamed: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap = streamed.clone();
    let mut req1 = make_turn_req(
        &workspace,
        tmp.path().join("narration_est.jsonl"),
        "",
        "SCENARIO:MID_TURN_NARRATION_AND_COST_FALLBACK",
    );
    req1.on_stdout_line = Some(Arc::new(move |_, line| {
        cap.lock().unwrap().push(line.to_string());
    }));
    let res1 = runner.run_turn(&req1).unwrap();
    assert!(res1.ok, "narration turn failed: {}", res1.error);
    assert_eq!(res1.raw_text, "Java 这边做完了：功能已验收通过。");
    assert!(
        !res1.raw_text.contains("Now writing") && !res1.raw_text.contains("Compiling:"),
        "mid-turn tool_use narration must not leak into final raw_text: {}",
        res1.raw_text
    );
    let est_cost = res1
        .session_cost_usd
        .expect("token-based fallback cost must populate session_cost_usd when cost-state absent");
    assert!(est_cost > 0.05 && est_cost < 1.0, "unexpected estimated cost: {est_cost}");

    let chunks: Vec<RoomStreamChunk> = streamed
        .lock()
        .unwrap()
        .iter()
        .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
        .collect();
    assert!(
        chunks.iter().any(|c| matches!(c, RoomStreamChunk::Narration(t) if t.contains("Now writing"))),
        "mid-turn narration must stream as Narration: {chunks:?}"
    );
    assert!(
        chunks.iter().any(|c| matches!(c, RoomStreamChunk::Narration(t) if t.contains("Compiling:"))),
        "mixed text+tool_use narration must stream as Narration: {chunks:?}"
    );
    assert!(
        chunks.iter().any(|c| matches!(c, RoomStreamChunk::Step { kind, label, .. } if kind == "tool" && label == "Edit")),
        "Edit tool step must still stream"
    );
    assert!(
        chunks.iter().any(|c| matches!(c, RoomStreamChunk::Step { kind, label, .. } if kind == "tool" && label == "Bash")),
        "Bash tool step from mixed line must still stream"
    );
    assert!(
        !chunks.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("Now writing") || t.contains("Compiling:"))),
        "mid-turn narration must NOT stream as AssistantBlockText: {chunks:?}"
    );
    assert!(
        chunks.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("Java 这边做完了"))),
        "final end_turn Chinese reply must stream as AssistantBlockText"
    );
    // Verify per-turn JSONL log writes `tool_use`-only and mixed lines ONCE (no 2x bloat).
    let log1_text = std::fs::read_to_string(tmp.path().join("narration_est.jsonl")).unwrap();
    let edit_log_count = log1_text
        .lines()
        .filter(|l| l.contains("toolu_edit_1") && l.contains("\"type\":\"assistant\""))
        .count();
    let bash_log_count = log1_text
        .lines()
        .filter(|l| l.contains("toolu_bash_2") && l.contains("\"type\":\"assistant\""))
        .count();
    assert_eq!(edit_log_count, 1, "tool_use-only assistant line must be logged once: {log1_text}");
    assert_eq!(bash_log_count, 1, "mixed text+tool_use assistant line must be logged once: {log1_text}");

    // 2. When `statusLine` writes `cost.total_cost_usd` (without JSONL `cost-state`),
    //    `session_cost_usd` reads Claude Code's authoritative statusLine cost (`3.4567`).
    let req2 = make_turn_req(
        &workspace,
        tmp.path().join("narration_statusline_cost.jsonl"),
        &res1.session_id,
        "SCENARIO:MID_TURN_NARRATION_AND_COST_FALLBACK WITH_STATUSLINE_COST",
    );
    let res2 = runner.run_turn(&req2).unwrap();
    assert!(res2.ok, "statusLine cost turn failed: {}", res2.error);
    assert_eq!(res2.session_cost_usd, Some(3.4567));
    assert_eq!(res2.raw_text, "Java 这边做完了：功能已验收通过。");

    // 3. Fallback when a turn only emitted `tool_use`-iteration text and no final text block:
    //    `raw_text` falls back cleanly to joined `assistant_texts` instead of empty string,
    //    AND because `statusLine` did NOT advance past `3.4567` on this non-zero-token resumed
    //    turn, `session_cost_usd` accumulates monotonically (`> 3.4567`, never `$0` delta or drop!).
    let req3 = make_turn_req(
        &workspace,
        tmp.path().join("tool_use_only_fallback.jsonl"),
        &res1.session_id,
        "SCENARIO:TOOL_USE_ONLY_TEXT_FALLBACK",
    );
    let res3 = runner.run_turn(&req3).unwrap();
    assert!(res3.ok);
    assert_eq!(res3.raw_text, "Partial progress before ending.");
    let cost3 = res3
        .session_cost_usd
        .expect("resumed turn with stale statusLine must keep monotonic cumulative cost");
    assert!(
        cost3 > 3.4567,
        "stale statusLine on non-zero-token resumed turn must accumulate (> 3.4567), got {cost3}"
    );

    // 4. Split-line `stop_reason: null` text preceding same-`msg_id` `tool_use`:
    //    Buffered narration must flush as `ThinkingDelta` (never `AssistantBlockText`),
    //    and `toolu_null_split_1` must log ONCE.
    let streamed4: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let cap4 = streamed4.clone();
    let log4_path = tmp.path().join("split_null_stop.jsonl");
    let mut req4 = make_turn_req(
        &workspace,
        log4_path.clone(),
        &res1.session_id,
        "SCENARIO:SPLIT_NULL_STOP_REASON_TOOL_USE",
    );
    req4.on_stdout_line = Some(Arc::new(move |_, line| {
        cap4.lock().unwrap().push(line.to_string());
    }));
    let res4 = runner.run_turn(&req4).unwrap();
    assert!(res4.ok, "split null stop_reason turn failed: {}", res4.error);
    assert_eq!(res4.raw_text, "读取完成，结论如下。");
    assert!(
        res4.session_cost_usd.unwrap_or(0.0) > cost3,
        "resumed turn 4 cost must increase monotonically above turn 3 ({cost3}): {:?}",
        res4.session_cost_usd
    );
    let chunks4: Vec<RoomStreamChunk> = streamed4
        .lock()
        .unwrap()
        .iter()
        .flat_map(|l| parse_room_stream_line(Vendor::Claude, l))
        .collect();
    assert!(
        chunks4.iter().any(|c| matches!(c, RoomStreamChunk::Narration(t) if t.contains("Null-stop narration"))),
        "buffered stop_reason:null narration must flush as Narration: {chunks4:?}"
    );
    assert!(
        !chunks4.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("Null-stop narration"))),
        "buffered stop_reason:null narration must NEVER leak to AssistantBlockText: {chunks4:?}"
    );
    assert!(
        chunks4.iter().any(|c| matches!(c, RoomStreamChunk::AssistantBlockText(t) if t.contains("读取完成，结论如下。"))),
        "final end_turn text must still stream as AssistantBlockText: {chunks4:?}"
    );
    let log4_text = std::fs::read_to_string(&log4_path).unwrap();
    assert_eq!(
        log4_text
            .lines()
            .filter(|l| l.contains("toolu_null_split_1") && l.contains("\"type\":\"assistant\""))
            .count(),
        1,
        "split tool_use line must log once"
    );

    runner.shutdown();
}

#[test]
fn pty_readonly_guard_allows_md_and_copy_queries_and_compact_preserves_combined_prompt_and_instance_costs() {
    use parley_core::claude_sync::{
        CLAUDE_STATUSLINE_SCRIPT_JS, CLAUDE_STATUSLINE_SCRIPT_PS1, CLAUDE_STATUSLINE_SCRIPT_PY,
    };
    use parley_core::runners::claude_pty::{
        pty_mode_guard_js, pty_mode_guard_ps1, pty_mode_guard_py,
        read_statusline_instance_cost_usd,
    };
    use parley_core::usage::{
        claude_quota_cache_path_for_mode, read_claude_quota_cache_for_mode,
        write_claude_quota_cache_for_mode, ClaudeQuotaCache, ClaudeQuotaWindowCache,
    };
    use parley_core::win_job::{run_process_in_job, ProcessCommand, RunProcessOptions};
    use std::collections::HashMap;

    let tmp = TempDir::new().unwrap();
    let state_path = tmp.path().join("mode.json");
    std::fs::write(&state_path, r#"{"mode":"readonly","extra_allowed_cmds":[]}"#).unwrap();

    // 1. PTY readonly mode guard across JS / PY / PS1 allows `.md` reads & `rg "copy"` while blocking `md`/`copy`/`rm`.
    let mut runners: Vec<(&str, Vec<String>)> = Vec::new();
    if let Ok(node) = which::which("node") {
        let p = tmp.path().join("pty_guard.js");
        std::fs::write(&p, pty_mode_guard_js()).unwrap();
        runners.push((
            "node",
            vec![
                node.to_string_lossy().to_string(),
                p.to_string_lossy().to_string(),
                state_path.to_string_lossy().to_string(),
            ],
        ));
    }
    if let Ok(py) = which::which("python3").or_else(|_| which::which("python")) {
        if !py.to_string_lossy().to_ascii_lowercase().contains("windowsapps") {
            let p = tmp.path().join("pty_guard.py");
            std::fs::write(&p, pty_mode_guard_py()).unwrap();
            runners.push((
                "python",
                vec![
                    py.to_string_lossy().to_string(),
                    p.to_string_lossy().to_string(),
                    state_path.to_string_lossy().to_string(),
                ],
            ));
        }
    }
    #[cfg(windows)]
    {
        let p = tmp.path().join("pty_guard.ps1");
        std::fs::write(&p, pty_mode_guard_ps1()).unwrap();
        runners.push((
            "ps1",
            vec![
                "powershell.exe".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                p.to_string_lossy().to_string(),
                state_path.to_string_lossy().to_string(),
            ],
        ));
    }
    assert!(!runners.is_empty(), "expected at least one guard runtime");
    let base_env: HashMap<String, String> = std::env::vars().collect();
    for (label, argv) in &runners {
        for ok_cmd in [
            "cat README.md",
            "git diff DESIGN.md",
            "rg foo CLAUDE.md",
            r#"rg "copy" src/"#,
        ] {
            let payload = json!({"tool_name":"Bash","tool_input":{"command":ok_cmd}}).to_string();
            let res = run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Argv(argv.clone()),
                cwd: tmp.path(),
                env: &base_env,
                stdin_text: Some(&payload),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n")).unwrap();
            assert_eq!(
                val["hookSpecificOutput"]["permissionDecision"], "allow",
                "{label}: expected allow for `{ok_cmd}`"
            );
        }
        for bad_cmd in ["md foo", "mkdir foo", "copy a b", "rm foo"] {
            let payload = json!({"tool_name":"Bash","tool_input":{"command":bad_cmd}}).to_string();
            let res = run_process_in_job(RunProcessOptions {
                cmd: ProcessCommand::Argv(argv.clone()),
                cwd: tmp.path(),
                env: &base_env,
                stdin_text: Some(&payload),
                timeout_sec: 15.0,
                log_path: None,
                cancel: None,
                on_stdout_line: None,
            })
            .unwrap();
            let val: Value = serde_json::from_str(&res.stdout_lines.join("\n")).unwrap();
            assert_eq!(
                val["hookSpecificOutput"]["permissionDecision"], "deny",
                "{label}: expected deny for `{bad_cmd}`"
            );
        }
    }

    // 2. statusLine JS/PY/PS1 scripts record `instance_costs[PARLEY_CLAUDE_PTY_INSTANCE_ID]`
    //    independently of `session_costs[sid]`, and Rust-side quota cache writes preserve it!
    let mut sl_runners: Vec<(&str, Vec<String>)> = Vec::new();
    if let Ok(node) = which::which("node") {
        let p = tmp.path().join("sl.js");
        std::fs::write(&p, CLAUDE_STATUSLINE_SCRIPT_JS).unwrap();
        sl_runners.push(("node", vec![node.to_string_lossy().to_string(), p.to_string_lossy().to_string()]));
    }
    if let Ok(py) = which::which("python3").or_else(|_| which::which("python")) {
        if !py.to_string_lossy().to_ascii_lowercase().contains("windowsapps") {
            let p = tmp.path().join("sl.py");
            std::fs::write(&p, CLAUDE_STATUSLINE_SCRIPT_PY).unwrap();
            sl_runners.push(("python", vec![py.to_string_lossy().to_string(), p.to_string_lossy().to_string()]));
        }
    }
    #[cfg(windows)]
    {
        let p = tmp.path().join("sl.ps1");
        std::fs::write(&p, CLAUDE_STATUSLINE_SCRIPT_PS1).unwrap();
        sl_runners.push((
            "ps1",
            vec![
                "powershell.exe".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-ExecutionPolicy".to_string(),
                "Bypass".to_string(),
                "-File".to_string(),
                p.to_string_lossy().to_string(),
            ],
        ));
    }
    for (idx, (label, argv)) in sl_runners.iter().enumerate() {
        let home = tmp.path().join(format!("sl_home_{idx}"));
        let cache_path = claude_quota_cache_path_for_mode(&home, false);
        let mut env1 = base_env.clone();
        env1.insert(
            "PARLEY_CLAUDE_QUOTA_CACHE".to_string(),
            cache_path.to_string_lossy().to_string(),
        );
        env1.insert("PARLEY_CLAUDE_PTY_INSTANCE_ID".to_string(), "inst-proc-1".to_string());
        let p1 = json!({"session_id":"sid-restart","cost":{"total_cost_usd":5.15}}).to_string();
        run_process_in_job(RunProcessOptions {
            cmd: ProcessCommand::Argv(argv.clone()),
            cwd: tmp.path(),
            env: &env1,
            stdin_text: Some(&p1),
            timeout_sec: 15.0,
            log_path: None,
            cancel: None,
            on_stdout_line: None,
        })
        .unwrap();

        // Process #2 resumes same `session_id` with lower per-process cost $2.31 (< $5.15):
        // `instance_costs["inst-proc-2"]` MUST be recorded as 2.31 without being dropped!
        let mut env2 = env1.clone();
        env2.insert("PARLEY_CLAUDE_PTY_INSTANCE_ID".to_string(), "inst-proc-2".to_string());
        let p2 = json!({"session_id":"sid-restart","cost":{"total_cost_usd":2.31}}).to_string();
        run_process_in_job(RunProcessOptions {
            cmd: ProcessCommand::Argv(argv.clone()),
            cwd: tmp.path(),
            env: &env2,
            stdin_text: Some(&p2),
            timeout_sec: 15.0,
            log_path: None,
            cancel: None,
            on_stdout_line: None,
        })
        .unwrap();

        assert_eq!(
            read_statusline_instance_cost_usd(&home, false, "inst-proc-1"),
            Some(5.15),
            "{label}: inst-proc-1 must persist"
        );
        assert_eq!(
            read_statusline_instance_cost_usd(&home, false, "inst-proc-2"),
            Some(2.31),
            "{label}: inst-proc-2 must persist even when < session_costs[sid]"
        );

        // Rust-side quota cache write MUST preserve `instance_costs`!
        write_claude_quota_cache_for_mode(
            &home,
            false,
            &ClaudeQuotaCache {
                updated_at: "2026-12-16T20:00:00Z".to_string(),
                observed_at: 1_800_000_000,
                source: "turn_telemetry".to_string(),
                plan: "Max".to_string(),
                five_hour: Some(ClaudeQuotaWindowCache {
                    used_percentage: 25.0,
                    resets_at: 1_800_018_000,
                    observed_at: 1_800_000_000,
                }),
                ..Default::default()
            },
        )
        .unwrap();
        let after = read_claude_quota_cache_for_mode(&home, false).unwrap();
        assert_eq!(after.instance_costs.get("inst-proc-2").copied(), Some(2.31), "{label}: Rust write wiped instance_costs");
    }

    // 3. Cold PTY `/compact` on a repo with `CLAUDE.md` calls `build_combined_system_prompt`,
    //    so the very next resumed `run_turn` reuses the exact same warm PTY PID (zero eviction)!
    {
        let mock_cmd = write_mock_cli(tmp.path());
        let workspace = tmp.path().join("ws_compact_claudemd");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("CLAUDE.md"), "# Repo Rules\nAlways test.\n").unwrap();

        let mut cfg = make_pty_config(tmp.path());
        cfg.claude_load_project_instructions = true;
        let runner = ClaudeRunner::with_pty_options(
            cfg.clone(),
            ClaudePtyPoolOptions {
                binary_override: Some(mock_cmd),
                startup_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        );
        let frozen_proto = "Parley frozen protocol".to_string();
        let mut req1 = make_turn_req(&workspace, tmp.path().join("c1.jsonl"), "", "turn 1");
        req1.system_prompt = Some(frozen_proto.clone());
        let r1 = runner.run_turn(&req1).unwrap();
        assert!(r1.ok);
        let sid = r1.session_id.clone();

        // Close warm PTY so `/compact` spawns a cold `--resume` PTY.
        runner.close_pty_session(&sid);
        let comp = runner.compact_session(
            &sid,
            &CompactContext {
                cwd: Some(workspace.clone()),
                model: req1.model.clone(),
                effort: req1.effort.clone(),
                system_prompt: Some(frozen_proto.clone()),
                add_dirs: Vec::new(),
                cancel: None,
            },
        );
        assert!(comp.compacted, "cold compact failed: {}", comp.reason);
        let traces = read_mock_traces(&cfg.claude_home(), &sid);
        let compact_pid = traces
            .iter()
            .rev()
            .find(|v| v["event"] == "startup" && v["isResume"] == true)
            .unwrap()["pid"]
            .as_u64()
            .unwrap();

        let mut req2 = make_turn_req(&workspace, tmp.path().join("c2.jsonl"), &sid, "turn 2");
        req2.system_prompt = Some(frozen_proto);
        let r2 = runner.run_turn(&req2).unwrap();
        assert!(r2.ok);
        let turn2_pid = serde_json::from_str::<Value>(&r2.raw_text).unwrap()["pid"]
            .as_u64()
            .unwrap();
        assert_eq!(
            turn2_pid, compact_pid,
            "follow-up turn after cold /compact on repo with CLAUDE.md must reuse compacted warm PTY PID"
        );
        runner.shutdown();
    }
}
