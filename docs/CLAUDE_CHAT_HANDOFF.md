# Parley Multi-AI Group Chat Frontend Handoff (for Claude Code)

> **Ownership Split & Baseline Tags (2026-12-12)**
> - **Archived classic workbench UI baseline**: Git tag `v0.3.0-workbench-gpui` (`1c58056`) — preserved permanently in Git history.
> - **Group chat backend engine baseline (this handoff)**: Git tag `v0.4.0-chat-engine` — owned by Antigravity (`parley-core::rooms`, `parley-ipc`, `parley-cli`).
> - **Next milestone (`v0.5.0-chat-ui-mvp`)**: Owned by **Claude Code** — rebuild `crates/parley-app/src/ui/` into the minimal multi-AI group chat coding workbench using official **GPUI 0.3.0** (DirectX 11, zero WebView2).

---

## 1. User-Confirmed Product & Interaction Spec (All 7 Decisions Locked 2026-12-12)

Do **not** re-ask or deviate from these locked user decisions:

1. **Product Form**: A **minimal, calm multi-AI group chat coding workbench** (inspired by clean chat simplicity, rejecting Orca's heavy Run/Task/Worktree multi-panel chrome and agent-frontdesk's UIA focus-stealing single-chat).
2. **Aesthetic Direction**: Keep the user-approved **"A · 清爽工具"** register (Linear / Raycast family: white `#FFFFFF` main canvas, cool grey `#F8F8F9` sidebar, hairline borders `#EDEDF0` / `#E3E3E7`, 6/8 px radii, ink primary actions, color only for state, real **lobe-icons** brand SVGs for Claude / Codex / Antigravity).
   - **Never** return to TableZero ivory editorial (`#FAF9F5` / serif / clay), heavy black slabs, dark gloomy themes, neon/purple gradients, decorative glassmorphism, or emoji icons.
3. **Room & Repository Mapping**: Rooms are created freely by topic — either **bound to a local git repository** or **unbound (pure discussion / brainstorming room)**. Multiple rooms can share the same repository.
4. **Speaking Rhythm & Default Reply Rule**:
   - **No `@` in message** → **ALL enabled members in the room reply in parallel** (zero extra clicks needed to ask the whole group).
   - **Explicit `@Claude` / `@Codex` / `@Antigravity` (or `@agy`)** → only the mentioned member(s) reply.
   - **Optional Auto-Chat**: Per-room toggle (default **OFF**, default max rounds **3**, user-adjustable **1–6**). Auto-chat turns are **strictly read-only** and run serially when an AI naturally `@`s a peer. A prominent **Stop / Pause** control in the header cancels in-flight turns & clears queued auto-chat immediately while preserving streamed partial text.
5. **Code Editing & Opt-In Write Permission**:
   - **Default read-only discussion** for safety and speed.
   - Composer has an explicit **"允许改代码" (Allow code edits)** toggle that is **one-shot by default** (after sending a write turn, UI automatically resets the toggle back to read-only unless the user locks it sticky via `room.write_lock_sticky`). Pure-discussion rooms disable the write toggle with a subtle tooltip.
   - **Per-room Git Mode**: Defaults to **background isolated branches** (`RoomEditMode::Isolated`) with compact in-chat **Change Cards** (no exposed worktree jargon/console); users can switch a room to **Direct edit** (`RoomEditMode::Direct`) with in-chat Diff + one-click **Revert this turn** (preserves the user's own pre-existing uncommitted edits!).
6. **Hide Heavy Tools into Drawers/Cards**:
   - **Tool / thinking steps**: Live single-line rolling activity pill at the top of a streaming bubble; collapses automatically to `查看过程 (N 步) ▸` once finished.
   - **Code changes / safety blocks / tests**: Compact structured cards attached directly beneath the agent's message (`[查看 Diff]` opens a slide-over drawer reusing `diff_view.rs`, `[预览并合并]`, `[撤回本轮]`, `[让 XX 评一下]`, `[丢弃 / 人工放行]`).
   - **ConPTY Terminal & Settings/Diagnostics**: Moved into collapsible drawer / modal triggers in the top-right or sidebar footer (keep isolated Claude `/login` 1-click accessible!).
7. **Tech Stack**: Stay on **pure native Rust + official GPUI 0.3.0** (`crates/parley-app`). Add lightweight pure-Rust `pulldown-cmark` for clean block Markdown rendering (paragraphs, headings, lists, blockquotes, inline code, fenced code blocks with copy button) — do **not** pull conflicting third-party GPUI component kits.

---

## 2. Reusing Existing GPUI 0.3.0 Modules

Most hard desktop infrastructure is already built and verified in `crates/parley-app/src/ui/`:

| Existing Module | Action in Phase 2 |
| :--- | :--- |
| `theme.rs`, `assets.rs`, `i18n.rs`, `prefs.rs`, `components.rs`, `format.rs` | **Reuse & extend** (keep lobe-icons brand marks, Lucide icons, bilingual `zh`/`en` default `zh`) |
| `text_input.rs` | **Reuse** as the chat composer (already has soft wrap, Chinese IME, clipboard, `Ctrl+Enter`) — add `@` mention & `@file` autocomplete popover |
| `diff_view.rs` | **Reuse** inside the slide-over Diff drawer triggered from in-chat Change / Safety-Blocked cards |
| `terminal.rs` | **Reuse** inside a collapsible bottom/right ConPTY terminal drawer (repo shell + isolated Claude `/login`) |
| `settings.rs` | **Reuse** inside a Settings modal/drawer (language, global hotkey, tray, vendor diagnostics, isolated Claude login, repo list) |
| `rail.rs` | **Refactor** into the slim 240 px **Rooms Sidebar** (`+ 新建群`, Ctrl+K search, room list with repo color dot or `纯讨论` tag, active typing pulse, bottom vendor status/quota lines, terminal & settings buttons) |
| `jobs.rs`, `consult.rs` | **Replace** with the unified **Group Chat Stage** (`chat.rs` + `markdown.rs` + `cards.rs` + `room_modal.rs`); legacy `parley.exe` job/consult/review CLI stays alive in `parley-core` |

---

## 3. Complete `ParleyEngine` Room API (`parley-core::rooms`)

Access the in-process engine via `cx.global::<ParleyHost>().engine.clone()` and run blocking/async calls on `host.runtime` so the GPUI thread stays at 120 fps.

### Room & Member Lifecycle
| Method | Mode | Purpose |
| :--- | :--- | :--- |
| `engine.create_room(CreateRoomRequest)` | blocking | Creates a topic room (`repo_path == ""` = pure discussion, or git repo path); initializes all 3 members (`Claude`, `Codex`, `Agy`) and emits `room.created` |
| `engine.list_rooms(include_archived, repo_path)` | sync | Ordered by latest activity; includes `message_count`, `last_message_preview`, live `active_run_count`, and live `auto_chat_round` |
| `engine.get_room_detail(room_id, limit, before_msg_id)` | sync | Returns `RoomDetail { room, members, messages }` (each message includes persisted `steps` and optional `attachment`) |
| `engine.update_room(room_id, UpdateRoomRequest)` | blocking | Rename, bind/detach `repo_path`, switch `edit_mode` (`Isolated`/`Direct`), toggle `auto_chat_enabled`, set `auto_chat_max_rounds` (1–6), toggle `write_lock_sticky`, or `archived` |
| `engine.update_room_member(room_id, vendor, UpdateRoomMemberRequest)` | sync | Enable/disable a vendor in this room, or override room-level `model` / `effort` |
| `engine.reset_room_sessions(room_id, Option<Vendor>)` | async | Surgical single-session cleanup for vendor CLIs + resets incremental cursors (preserves chat transcript) |
| `engine.delete_room(room_id)` | async | Stops active turns, cleans up all native vendor sessions, deletes DB rows and room workspace/data dirs |

### Messaging, Streaming & Interruption
| Method | Mode | Purpose |
| :--- | :--- | :--- |
| `engine.send_room_message(SendRoomMessageRequest)` | async | Persists user message + queued AI placeholder messages, returns immediately with `SendRoomMessageResult`, and orchestrates parallel initial turn + bounded read-only auto-chat in background |
| `engine.stop_room(room_id)` | async | Immediately stops all running CLI process trees in the room (preserving streamed partial text as `Cancelled`) and clears any pending auto-chat rounds |
| `engine.wait_for_room(RoomWaitRequest)` | async | Zero-polling `Notify` wait until all active turns & auto-chat rounds settle (primarily for CLI/tests) |

> **Quick-Action Buttons on Messages**:
> - **"让 Codex 评一下"**: Call `send_room_message` with `targets: vec![Vendor::Codex]`, `allow_write: false`, `reply_to_msg_id: Some(msg.msg_id)`.
> - **"让 Claude 按此实现"**: Call `send_room_message` with `targets: vec![Vendor::Claude]`, `allow_write: true`, `reply_to_msg_id: Some(msg.msg_id)`.

### In-Chat Card Actions (Diff, Merge, Unblock, Direct Revert)
| Method | Mode | Purpose |
| :--- | :--- | :--- |
| `engine.get_room_message_diff(room_id, msg_id)` | blocking | Returns `StructuredDiff` — works uniformly for **isolated branches** (even after branch deletion via saved `.diff` snapshot!), **direct edits**, and **`safety_blocked` patches** |
| `engine.get_room_message_raw_diff(room_id, msg_id)` | blocking | Raw unified diff text |
| `engine.preview_room_merge(room_id, msg_id)` | async | Zero-pollution `git merge-tree --write-tree` conflict & clean-main check (isolated cards) |
| `engine.merge_room_message(room_id, msg_id, RoomMergeRequest)` | async | Merges `parley/rm-*-<vendor>` into main repo (`no_ff`, `delete_branch`), marks `attachment.merged = true`, emits `room.message.updated` |
| `engine.unblock_room_message(room_id, msg_id, UnblockAction)` | async | `Discard` or `ApplyPatch` for both isolated and direct safety-blocked cards; emits `room.message.updated` |
| `engine.revert_room_message(room_id, msg_id)` | async | Direct-edit cards only: atomically restores every file touched in that turn back to its exact pre-turn state (preserving the user's own uncommitted edits!) and marks `attachment.reverted = true` |

---

## 4. Real-Time Event Contract (`host.subscribe_events()`)

All room events set `ParleyEvent.job_id = room_id` AND include `"room_id"` in `payload`, so existing replay & filter plumbing works seamlessly.

### High-Frequency Ephemeral Events (`seq: None`, `stream_seq: Some(n)`)
- **`room.message.delta`**: `{ room_id, msg_id, vendor, text_delta }`
  - Append `text_delta` directly to the streaming bubble's live text buffer in UI state (coalesce per frame via `cx.notify()`).
  - Backend already deduplicates token deltas vs final assistant blocks for Claude (`--include-partial-messages`), Agy (`text_delta`), and Codex (`agent_message`).
- **`room.message.step`**: `{ room_id, msg_id, vendor, step: RoomStepRecord }`
  - Append to the message's collapsible activity pill (`kind`: `"thinking" | "tool" | "command" | "info"`, `label`, `detail`).

### Durable Milestone Events (`seq: Some(n)`, replayable)
- **`room.created`**: `{ room, members }`
- **`room.updated`**: `{ room }` (or `{ room_id, sessions_reset: true }`)
- **`room.deleted`**: `{ room_id, deleted }`
- **`room.member.updated`**: `{ room_id, member }` (includes updated `total_input_tokens`, `total_cache_read_tokens`, `total_output_tokens` — great for showing live cache hit ratio!)
- **`room.message.created`**: `{ room_id, message }` (emitted for user messages and `Queued` AI placeholders so bubbles appear immediately)
- **`room.message.finished`**: `{ room_id, message }` (authoritative final `content_md`, `status`, `attachment`, `steps`, tokens, duration — replace the live streaming buffer with `message.content_md`)
- **`room.message.updated`**: `{ room_id, message }` (attachment card state changed: merged, reverted, or unblocked)
- **`room.auto_chat.state`**: `{ room_id, active, round, max_rounds?, next_vendor?, reason? }` (drive the header's "自动互聊 第 2/3 轮" badge & Pause button)

---

## 5. Architecture Guarantees Already Handled by Backend

1. **Prompt Cache Preservation**: Each member in a room keeps a fixed `cwd` across read-only discussions and write turns (pure chat → `rooms/<id>/workspace`; isolated → `worktrees/<repo>/<vendor>`; direct → `<repo>`). Subsequent turns resume the native session and send **only incremental delta messages** (`msg_id > last_seen_msg_id`). Switching `edit_mode` automatically performs a clean cold-reset with recent transcript + diff.
2. **Fine-Grained Locking**: Pure-discussion rooms and different repositories never block each other. Direct mode uses a per-repo `RwLock` (parallel read-only turns, serial write turns).
3. **Byte-Preserving Direct Revert**: Direct-mode reverts use `git -c core.autocrlf=false checkout HEAD -- <rel>` for clean tracked files and pre-turn file backups for previously dirty files, never touching `git stash` or the user's staging area.
4. **Natural Markdown Output**: Room turns pass `schema: None` to all three official CLIs so responses read like natural group chat rather than rigid JSON forms.
5. **CLI Interop**: `parley.exe room list|create|show|send|wait|stop|diff|merge|revert|unblock|reset|delete` works both over Named Pipe (live into desktop UI!) and `--standalone`.

---

## 6. Build, Test & Visual Verification Guardrails

- **Always develop against a sandbox `PARLEY_HOME`** (e.g. `$env:PARLEY_HOME = "$env:TEMP\parley-chat-ui-dev"`) — never pollute `D:\agent\parley`.
- **Cargo rsproxy flags** (do NOT commit `.cargo/config.toml`; keep `Cargo.lock` pointing at `crates.io`):
  ```powershell
  cargo test --workspace --offline `
    --config "source.crates-io.replace-with='rsproxy'" `
    --config "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'"
  ```
- **Visual testing on Windows**: Capture only the app's own HWND with `PrintWindow(hwnd, PW_RENDERFULLCONTENT)` and dispatch targeted `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` / `WM_LBUTTONUP` to that verified PID's HWND — **never** use global `SendKeys` / `mouse_event`.
- **Tagging**: When Phase 2 UI MVP is reviewed and passes visual + build verification, commit cleanly and tag `v0.5.0-chat-ui-mvp`.

---

## 7. Frontend Status (Claude Code, 2026-12-12)

**Layout chosen by the user from rendered mockups**: "A · all messages left-aligned" in one centred 780 px column; parallel replies stack in timeline order; diff = right slide-over drawer (below the header, so Stop stays reachable); terminal = bottom drawer (320 px); sidebar rows have two lines (title + time, then last line or "X、Y 正在回复…"). The legacy jobs / consult views are gone from the UI (`parley.exe` delegate / consult / review still work).

| Module (`crates/parley-app/src/ui/`) | What it does |
| :--- | :--- |
| `mod.rs` | `Workbench` state: rooms, open `RoomView` (messages + `ListState`, bottom-aligned, tail-follow), live event handling (`room.*`), in-flight replies per vendor, composer + `@` completion, send / quick actions / stop, drafts per room, actions & keys |
| `chat.rs` | Header (repo chip, edit-mode chip, member toggles, auto-chat switch + 1–6 rounds, Stop), timeline items (activity pill while replying, `查看过程 · N 步` afterwards, Markdown body, card, footer with duration / tokens / cache and hover actions), composer (target chip, `@ 提及`, one-shot "允许改代码" + sticky lock, Ctrl+Enter), `@` popover, diff drawer (spring slide-in), terminal drawer |
| `cards.rs` | `code_change` (isolated: diff, ask a peer, preview → merge; direct: diff, two-click revert), `safety_blocked` (view patch, discard, two-click apply), `readonly_violation`, test result + expandable output, settled states (merged / reverted / discarded / applied) |
| `markdown.rs` | pulldown-cmark → paragraphs, headings, lists, quotes, inline code, fenced code with copy, tables; `@mentions` tinted outside code; tolerant of unterminated (streaming) blocks |
| `rail.rs` | Rooms sidebar, archived section, vendor status lines (replying / not signed in → one-click Claude login / Antigravity quota), terminal + settings |
| `room_modal.rs` | New room / room settings dialog (name, repository or discussion-only, edit mode, members, auto-chat, reset sessions, archive, two-click delete) and the Settings dialog frame |
| `diff_view.rs`, `settings.rs`, `terminal.rs`, `text_input.rs` | Reused: diff body for the drawer; settings body; ConPTY panel (`focus_active`); input gained auto-grow, `cursor` / `replace_range`, and nav capture for the completion list |

**Looks** (user decision 2026-12-12, supersedes the "never ivory" line in §1.2): two switchable themes in Settings → 界面风格 — 清爽工具 (default) and 米白 (anthropic.com register, serif titles, optional serif AI replies). `theme.rs` holds both palettes (`theme::p()` = active one, `theme::set` + `cx.refresh_windows()` to switch; status glyphs come from `assets/status` or `assets/status-warm`). Saved in `ui-prefs.json` (`theme`, `serif_ai`).

**Keys**: Ctrl+N new room · Ctrl+K search rooms · Ctrl+Enter send · Ctrl+. stop the room · Ctrl+` terminal · Ctrl+, settings · Esc closes popover / dialog / drawer · ↑↓ + Enter/Tab in the `@` list.

**Verified 2026-12-12** (sandbox `PARLEY_HOME=%TEMP%\parley-chat-ui-dev`, seeded rooms, PrintWindow + PostMessage to the app's own HWND only): every room type and card renders; diff drawer on a real branch; merge preview → merge into a sandbox repo; two-click revert prompt; `@co` + Enter completes to `@Codex` and the target chip follows; Settings / New room dialogs; terminal drawer; a live send reaches the engine and the finished (error) reply renders. `cargo test --workspace` 43 passed.

**Not yet exercised live**: token streaming (`room.message.delta` / `.step`) — Codex rejected its configured model in this environment and the sandbox Claude home is not signed in; the code path shares `upsert` / `remeasure` with the verified ones.

**Known gaps / next**: message text cannot be mouse-selected (use Copy); Markdown links are not clickable; no per-member model / effort override UI (`update_room_member` supports it); `@file` lists tracked files only.

**Backend note for Antigravity**: a merge that fails because git has no committer identity is reported as "Merge conflict merging …" (seen in the sandbox repo); the message should say what actually failed.

---

## 8. Phase A Backend Hardening & Phase B Frontend Contract (2026-12-12)

Phase A backend hardening is complete across `parley-core`, `parley-ipc`, and `parley-cli` (workspace version stays `0.1.0`; do not commit `.cargo/config.toml`). The backend note above about false "Merge conflict" errors when git identity is unset is now fixed.

### 8.1 Phase A Backend Milestones Summary
- **Universal Codex Shadow Home Isolation (`codex_sync.rs`, `runners/codex.rs`)**: When `ParleyConfig.isolate_codex_home == true` (default), Parley runs Codex under `CODEX_HOME=<PARLEY_HOME>/codex-home`, symlink-safely syncing `auth.json`, `config.toml`, `instructions.md`, and `skills/` while isolating `sessions/`, `archived_sessions/`, `sqlite/`, `history.jsonl`, and `hooks.json` from the user's personal Codex CLI / IDE (`VendorDiagnostic.isolated_from_ide` reports this).
- **Claude Isolation & Cache-Stable Read-Only Guard (`claude_sync.rs`, `runners/claude.rs`)**:
  - Case-insensitively strips all 12 host session/telemetry vars (`CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, etc.) + `ELECTRON_RUN_AS_NODE`.
  - Universal binary discovery (`PATH`, npm/pnpm `.cmd` shim resolution, WinGet packages — zero hardcoded personal paths).
  - Pre-trusts `req.cwd` in isolated `.claude.json` (`projects["<posix>"].hasTrustDialogAccepted = true`) and gates `--strict-mcp-config` on absence of enterprise `managed-mcp.json`.
  - Repo-bound rooms keep tool definitions **identical** across read-only and write turns (preserving Anthropic prompt cache) and enforce read-only turns via a Parley-managed `--settings <claude-readonly-settings.json>` `PreToolUse` hook blocking `Edit|Write|MultiEdit|NotebookEdit` and write-capable `Bash|PowerShell`.
- **Antigravity Headless `stream-json` + `--mode plan` + Auto-Rollover (`runners/agy.rs`, `rooms/orchestrator.rs`)**:
  - Prompt delivery moved to stdin `--input-format stream-json` (eliminating Windows `-p=` command-line limits and spill temp files), strips & forces `AGY_CLI_DISABLE_AUTO_UPDATE=true`, and passes `--mode plan` on read-only turns.
  - Supports native `agy conversations compact -y <id>` and automatic pre-turn rollover at `agy_context_window_tokens * agy_auto_rollover_ratio` (default `128_000 * 0.70 = 89_600`) touching only Agy's session.
  - Hardened `cleanup_session` symlink-safely removes `.db`/`.db-wal`/`.db-shm`/`.db-journal`/`.meta`, `brain/<id>`, and `annotations/<id>.pbtxt`.
- **Dead-Session Self-Healing & TokenPulse Coexistence (`runners/*`, `rooms/orchestrator.rs`, `engine.rs`)**:
  - Typed `SessionErrorKind` (`SessionMissing`, `SessionArchived`, `SessionInUse`, `ContextFull`, `RateLimited { reset_hint }`, `Other`); runners never persist a dead `fallback_session_id`.
  - On `SessionMissing` / `SessionArchived`, only that member's session is cleared, an `info` step + `room.session.recovered` event are emitted, and the turn retries once seamlessly with a budgeted room handoff.
  - On `ContextFull`, the old session is cleaned up and rolled over with `room.session.rolled_over`.
  - On `SessionInUse` / `RateLimited`, the native session is preserved and a clear explanation (including `reset_hint` when available) is surfaced on the message card.
- **L1/L2/L3 Prompt & Deterministic Context Engine (`rooms/context.rs`, `rooms/prompt.rs`)**:
  - **L1 System Protocol**: Concise English protocol (`<= 1,800 B` core budget; `"Reply in the user's language."`; zero git/worktree bytes for pure-chat rooms; optional `<room-custom-instructions>` capped at 4,000 chars) delivered via native system channel (Claude `--append-system-prompt`, Codex Turn 1 `developer_instructions`, Agy Turn 1 prepend). Note: Parley passes `custom_system_prompt` to Claude via `--append-system-prompt`, but Claude CLI's `--system-prompt-snapshot` defaults to `on` (reusing Turn 1's snapshotted system prompt across `-r` resumes until compacted/reset), and Codex/Agy likewise inject instructions on Turn 1 only — so mid-session edits take full effect after a fresh session (compact/reset).
  - **L2 State Delta**: Compact `RoomStateFingerprint` emits `[Parley state update: ...]` only when room state changes (`None` when unchanged).
  - **L3 Budgeted Deltas & Recovery Handoff**: Per-vendor budgets (`Claude` 24k/6k/16k/16k, `Codex` 20k/5k/14k/14k, `Agy` 5.5k/1.8k/5k/6k + slash-command neutralization), `<parley-history>` anti-injection envelope, 5-level priority retention, fair-budget diff excerpts on `reply_to_msg_id` `code_change` cards, and SHA-256 spill files under `<PARLEY_HOME>/data/spills/<room_id>/`.
  - Markdown-aware `@mention` parser ignores fenced code, inline code, blockquotes, and passive citations (`@Codex's`, `agree with @Codex`, `赞同 @Codex`).
- **Archive/Delete Lifecycle Cleanup & Storage GC (`rooms/orchestrator.rs`, `engine.rs`)**:
  - Archiving a room stops active turns and releases all native CLI sessions in the background while preserving Parley's transcript (unarchive + send rebuilds context via handoff).
  - Deleting a room detaches worktrees, deletes all `parley/<room_id>-*` branches, removes room/spill dirs, and prunes room events.
  - `gc_storage` prunes excess `events` rows (`events_max_rows`), expired spill transcripts (`spill_ttl_days`), orphan `parley/rm_*` branches, and conservatively stale orphan Agy `brain/<uuid>` folders (`dry_run` supported).
- **Windows / Git Hardening & Token Semantics (`git_ops.rs`, `safety.rs`, `win_job.rs`, `runners/codex.rs`)**:
  - Fixed `merge_branch_into_main` false-conflict bug: verifies unmerged paths (`git diff --name-only --diff-filter=U`) before reporting `"Merge conflict"`, aborts only when `MERGE_HEAD` exists, and injects fallback `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars when user git identity is unset (never mutating `.git/config`).
  - Hardened local git env (`GIT_OPTIONAL_LOCKS=0`, `GIT_NO_LAZY_FETCH=1`, `GIT_ALLOW_PROTOCOL=""` on reads, `LC_ALL=C`, `-c core.longpaths=true`, bounded `index.lock` wait), ignores empty `.gemini/skills` & `.agents/skills` dirs, and drains subprocess stdout/stderr up to 1s on clean exit in `win_job.rs`.
  - Fixed OpenAI `cached_input_tokens` double-counting: `runners/codex.rs` now stores **uncached** input in `input_tokens` (matching Claude's semantics), so `rec.input_tokens + rec.cache_read_tokens` and `format::cache_ratio(rec.input_tokens, rec.cache_read_tokens)` are exact for both Claude and Codex. Note: Claude's `cache_creation_input_tokens` is captured in `RoomMemberRecord.last_turn_context_tokens` (accurate context occupancy) rather than stored as a separate column on `RoomMessageRecord`.
  - `vendor_stats` (`stats` RPC) now counts room vendor replies alongside legacy jobs.

### 8.2 New Engine, IPC & CLI APIs

| Engine Method (`ParleyEngine`) | IPC Method (`parley-ipc`) | CLI Command (`parley.exe`) | Request / Response |
| :--- | :--- | :--- | :--- |
| `compact_room_member(&room_id, vendor, force_rollover)` *(async)* | `rooms.compact` | `parley room compact <ROOM_ID> <VENDOR> [--force-rollover] [--json]` | Req: `{ room_id, vendor, force_rollover?: bool }` → Res: `CompactMemberResult { room_id, vendor, mode: "native_compact" \| "rollover" \| "noop", previous_session_id, cleared_context_tokens, message }` |
| `gc_storage(RoomGcRequest)` *(async)* | `system.gc` *(alias `storage.gc`)* | `parley gc [--dry-run] [--no-events] [--no-spills] [--no-branches] [--no-sessions] [--json]` | Req: `RoomGcRequest { dry_run: false, prune_events: true, prune_spills: true, prune_orphan_branches: true, prune_orphan_sessions: true }` → Res: `RoomGcReport { dry_run, pruned_events, pruned_spill_files, deleted_branches, cleaned_orphan_dirs, warnings }` |
| `update_room(&room_id, UpdateRoomRequest)` *(sync/blocking)* | `rooms.update` | `parley room update <ROOM_ID> [--title] [--repo] [--edit-mode] [--auto-chat] [--auto-chat-max-rounds 1..6] [--write-lock-sticky] [--archived] [--system-prompt] [--json]` | Now accepts `custom_system_prompt: Option<String>` (`Some("")` clears); setting `archived: Some(true)` stops active turns and releases native CLI sessions |
| `create_room(CreateRoomRequest)` *(blocking)* | `rooms.create` | `parley room create ... [--system-prompt <TEXT>]` | Accepts `custom_system_prompt: Option<String>` |
| `update_room_member(&room_id, vendor, UpdateRoomMemberRequest)` *(sync)* | `rooms.member.update` | `parley room member <ROOM_ID> <VENDOR> [--enabled] [--model] [--effort] [--json]` | Per-member enable/model/effort override |
| `send_room_message(SendRoomMessageRequest)` *(async)* | `rooms.send` | `parley room send <ROOM_ID> ... [--files <PATH>...] [--reply-to <MSG_ID>]` | Replying to a `code_change` card auto-attaches a fair-budget diff excerpt |

*(Note: `rooms.detail` is also accepted as an IPC alias for `rooms.get`.)*

### 8.3 New Model & Config Fields (all `#[serde(default)]` backward-compatible)

- **`RoomRecord`** (`rooms/models.rs`):
  - `custom_system_prompt: String`
- **`RoomMemberRecord`** (`rooms/models.rs`):
  - `last_turn_context_tokens: u64` — context-window occupancy of the last LLM request of the latest completed turn (includes Claude `cache_creation_input_tokens`)
  - `turn_count: u64` — completed turns in the current native session (resets to `0` on reset/rollover/archive)
  - `last_state_fingerprint: String` — compact JSON `RoomStateFingerprint` last sent to this session
  - `last_active_at: Option<String>` — RFC 3339 UTC timestamp of last turn activity
- **`RoomDeleteResult`** (`rooms/models.rs`):
  - `deleted_branches: Vec<String>`
  - `pruned_events: usize`
- **`ParleyConfig`** (`config.rs`, persisted under `[runtime]` in `config.toml`; read via `engine.config_snapshot()`):
  - `isolate_codex_home: bool` (default `true`)
  - `agy_context_window_tokens: u64` (default `128_000`, clamped `16_000..=2_000_000`)
  - `agy_auto_rollover_ratio: f32` (default `0.70`, clamped `0.30..=0.95`)
  - `events_max_rows: usize` (default `20_000`, clamped `1_000..=500_000`)
  - `spill_ttl_days: u64` (default `14`, clamped `1..=365`)
  - *(Note: `SettingsSnapshot` / `GlobalSettingsUpdate` currently cover desktop & vendor defaults; if Phase B adds a live toggle for `isolate_codex_home` in `settings.rs`, either extend `SettingsSnapshot`/`GlobalSettingsUpdate` or write `config.toml` via a small engine helper.)*

### 8.4 New Durable Event Contracts (`host.subscribe_events()`)

All room events set `ParleyEvent.job_id = room_id`; `storage.gc` uses `job_id = ""`:

- **`room.session.recovered`**:
  ```json
  { "room_id": "rm_...", "vendor": "claude|codex|agy", "previous_session_id": "...", "new_session_id": "..." }
  ```
- **`room.session.rolled_over`**:
  ```json
  { "room_id": "rm_...", "vendor": "claude|codex|agy", "reason": "threshold|context_full", "previous_session_id": "...", "previous_context_tokens": 92000, "new_session_id": "..." }
  ```
- **`room.member.updated`** *(extended)*:
  ```json
  { "room_id": "rm_...", "member": { "...RoomMemberRecord..." }, "compacted": "native|rollover" }
  ```
  (`compacted` is present on `compact_room_member` updates and omitted on regular turn/setting updates.)
- **`room.updated`** *(archive session reset)*:
  ```json
  { "room_id": "rm_...", "sessions_reset": true, "reason": "archived" }
  ```
- **`room.deleted`** *(extended)*:
  ```json
  { "room_id": "rm_...", "deleted": true, "deleted_branches": ["parley/rm_...-claude"] }
  ```
- **`storage.gc`**:
  ```json
  { "report": { "dry_run": false, "pruned_events": 0, "pruned_spill_files": 0, "deleted_branches": [], "cleaned_orphan_dirs": [], "warnings": [] } }
  ```

### 8.5 Prioritized Phase B Frontend Checklist (for Claude Code)

1. **P0 · Per-Member Controls & Context Badge** (`chat.rs` / `room_modal.rs`):
   - Surface per-member `model` / `effort` override UI backed by `engine.update_room_member`.
   - Show each member's context occupancy from `member.last_turn_context_tokens` (and `turn_count` in tooltip; highlight Agy approaching `agy_context_window_tokens * agy_auto_rollover_ratio`).
   - Add single-member **Compact / Rollover** (`engine.compact_room_member(room_id, vendor, false)`) and single-member **Reset** (`engine.reset_room_sessions(room_id, Some(vendor))`) controls without disrupting sibling vendors.
2. **P0 · Room Custom System Prompt** (`room_modal.rs`):
   - Add a multi-line optional "房间系统提示词 / Room instructions" input (`<= 4,000` chars counter) wired to `CreateRoomRequest.custom_system_prompt` and `UpdateRoomRequest.custom_system_prompt` (sending `Some("")` when cleared).
   - Note inline that edits apply to fresh sessions (after compact/reset), because Claude CLI's default `--system-prompt-snapshot=on` reuses Turn 1's snapshotted system prompt across `-r` resumes and Codex/Antigravity inject system instructions on Turn 1 only.
3. **P0 · Session Recovery & Rollover Timeline Notices** (`mod.rs`, `chat.rs`):
   - Subscribe to `room.session.recovered`, `room.session.rolled_over`, and `room.member.updated` (`compacted`) to show calm, non-intrusive inline notices / toasts (e.g., "Antigravity 上下文达上限，已平滑续接到新会话") and refresh `RoomView.members`.
4. **P1 · Peer Review Card `.take(1)` Removal & Message Retry** (`cards.rs`, `chat.rs`):
   - Remove `.take(1)` on `cards.rs:240` so users can ask **any** enabled peer (not just the first vendor) to review an isolated `code_change` card.
   - Add a one-click **Retry** action on `RoomMessageStatus::Error` / `Cancelled` messages (re-sending to the same vendor / write mode / `reply_to_msg_id`).
5. **P1 · Settings Storage GC & Codex Isolation Controls** (`settings.rs`):
   - Add a **"清理存储 / Storage GC"** action calling `engine.gc_storage` (preview with `dry_run: true`, confirm and apply with `dry_run: false`, show `RoomGcReport` counts).
   - Surface `isolate_codex_home` status/toggle (currently shown read-only via `VendorDiagnostic.isolated_from_ide`; wire toggle to `ParleyConfig` `[runtime]` if editable in-app).
6. **P2 · Diff Inline Review Comments & Privacy-Safe Tray Notifications** (`diff_view.rs`, `desktop.rs`):
   - Allow clicking a line/hunk in the Diff drawer to insert a `@file:line` comment directly into the composer with `reply_to_msg_id` pre-set.
   - Add optional desktop tray completion alerts when a background room finishes while unfocused — **privacy-safe by default** (show only room title + vendor name, never leak message body or code content into OS notification banners).

---

## 9. Phase B Backend + Core UI Completion (2026-12-12)

Phase B core capabilities are now implemented across `parley-core`, `parley-ipc`, `parley-cli`, and `parley-app` (workspace version stays `0.1.0`):

### 9.1 New Backend, IPC & CLI Capabilities
- **Extended Runtime Settings Hot-Update** (`models.rs`, `config.rs`, `engine.rs`, `settings.get` / `settings.update`): `SettingsSnapshot` & `GlobalSettingsUpdate` now expose and persist `notify_on_complete`, `isolate_codex_home`, `agy_context_window_tokens`, `agy_auto_rollover_ratio`, `events_max_rows`, and `spill_ttl_days` under `[desktop]` / `[runtime]` in `config.toml`.
- **Direct-Edit Revert Conflict Guard** (`rooms/orchestrator.rs`, `rooms.revert`, `parley room revert --force`): `DirectRevertEntry` captures post-turn SHA-256 (`after_hash`); `revert_room_message_with_options(room_id, msg_id, force)` aborts cleanly (`reverted: false`, populating `RoomRevertResult.conflict_files`) if subsequent user/agent edits touched those files unless `force: true` is passed.
- **In-Place Retry (`retry_room_message` / `rooms.retry` / `parley room retry`)**: Retries a failed, cancelled, or finished vendor reply without inserting a duplicate user bubble, rewinding `last_seen_msg_id` if needed.
- **Soft Context Clear (`clear_room_context` / `rooms.clear` / `parley room clear` & composer `/clear`)**: Resets underlying CLI sessions and persists a `RoomSender::System` divider (`attachment.kind == "context_clear"`). Subsequent turns & handoffs automatically slice history strictly after the latest matching divider while keeping full visible transcript history.
- **Budgeted Room Fork (`fork_room` / `rooms.fork` / `parley room fork`)**: Creates a fresh topic room inheriting repo/mode/members/model overrides/custom prompt, carrying an optional budgeted `fork_summary` system card (`HandoffReason::RoomFork`, sized for Agy's compact budget so all 3 vendors digest it cleanly).
- **SQLite FTS5 Room Message Search (`search_room_messages` / `rooms.search` / `parley room search`)**: Trigram FTS5 virtual table (`room_messages_fts`) with automatic insert/update/delete triggers and backfill on upgrade, plus parameterized `LIKE` fallback for 1–2 char CJK/ASCII queries and UTF-8-safe snippets.
- **Jailed Read-Only File Preview (`read_room_file` / `rooms.file` / `parley room file`)**: Canonicalized workspace jail blocking `..` traversal, symlinks/junctions escaping root, sensitive secrets (`.git/`, `.env` except templates, keys/certs/`auth.json`/`credentials.json`), binary files, and >2 MiB files.

### 9.2 Wired GPUI Frontend (`crates/parley-app/src/`)
- **Session Recovery / Rollover / Compaction UX** (`ui/mod.rs`, `ui/chat.rs`, `ui/room_modal.rs`): Subscribes to `room.session.recovered`, `room.session.rolled_over`, and `room.member.updated` (`compacted`); header avatars display model/effort + `last_turn_context_tokens` / `turn_count` tooltips and a subtle amber dot when approaching context threshold; room settings modal exposes per-member model/effort overrides, single-member compact & reset buttons, optional 4,000-char custom room instructions, `/clear`, and Fork-with-summary.
- **Chat Ergonomics & Cards** (`ui/chat.rs`, `ui/cards.rs`, `ui/rail.rs`): Renders centered `/clear` dividers and collapsible `fork_summary` cards; surfaces a persistent **Retry** button on `Error` / `Cancelled` replies; removes `.take(1)` on isolated peer-review cards so all 3 vendors are reachable; upgrades direct revert to two-step conflict confirmation (`force_revert`); adds FTS5 historical message hits under sidebar `Ctrl+K` search and quiet unread dots for background rooms.
- **Settings & Privacy-Safe Alerts** (`ui/settings.rs`, `desktop.rs`): Adds `notify_on_complete` (updates tray tooltip with room title + vendor status only — zero message/code leakage), `isolate_codex_home` live toggle, and Storage GC Preview / Clean buttons with live `RoomGcReport` counts.

### 9.3 Remaining Optional Polish (Phase C / Claude Code)
- Diff drawer click-line → inline `@file:line` review comment chip into composer;
- Clickable Markdown `[file.rs:42]` links opening a read-only file-preview drawer backed by `engine.read_room_file`;
- Selectable message text, composer `ArrowUp` recall & >32 KiB paste-to-attachment, and `.parley.toml` editor tab in Settings;
- Spring motion polish and live 3-vendor streaming verification.

---

## 10. Review Fixes (Claude Code, 2026-12-13)

Full write-up (Chinese): `docs/REVIEW_2026-12-13.md` — the review against t3code / Orca / agent-frontdesk, the six P0 fixes, behaviour changes, residual risks, a re-check list, and the unfixed backlog.

| Commit | Change | New API / fields |
| :--- | :--- | :--- |
| `6cfc443` | Direct-mode read-only turns no longer auto-revert; they leave a `readonly_violation` card (`reverted: false`) with diff + revert manifest, revertable on demand; parallel siblings report a change once | — |
| `66c0262` | Isolated cards diff and merge their own turn only; merging covers earlier unmerged cards, keeps the branch while later turns remain | `RoomAttachment.turn_base_sha`; `git_ops::{resolve_commit, is_ancestor}`, `WorktreeManager::{preview_merge_ref_into, merge_ref_into_main}`; `Storage::list_room_attachment_messages` (rooms/storage.rs) |
| `f7c4f33` | Discard an isolated change card (branch moved back / deleted, later stacked turns discarded, `change_discarded` system note) | `discard_room_message` → `RoomDiscardResult`; IPC `rooms.discard`; CLI `room discard` |
| `1374d29` | Isolated write turns flag the user's uncommitted work they cannot see (prompt note, card warning, composer hint) | — |
| `8334314` | A direct-edit write must target exactly one member (engine rejects, composer blocks) | — |
| `b43ecf3` | `.parley.toml` is hard-blocked for agents; its commands run only after the user trusts that exact content | `RepoConfig::{load_for_run, has_commands}`, `config::{RepoConfigTrust, repo_config_trust, trust_repo_config}`; engine `repo_config_trust` / `trust_repo_config`; IPC `repos.trust_status` / `repos.trust`; CLI `repos --trust-status/--trust`; store `<PARLEY_HOME>/data/trusted-repo-configs.json` |

Behaviour change for existing users: commands in an existing `.parley.toml` stop running until trusted once (room dialog → 仓库里的命令 → 信任这些命令, or `parley-cli repos --trust <path>`).
