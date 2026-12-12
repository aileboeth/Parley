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
