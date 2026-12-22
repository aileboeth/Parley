# Parley Native GPUI Frontend Handoff (for Claude Code)

> **Ownership Split (Confirmed by User 2026-12-12)**:
> - **Antigravity** owns the native Rust backend engine (`crates/parley-core`), Windows Named Pipe IPC (`crates/parley-ipc`), native CLI (`crates/parley-cli`), and the host/desktop bridge in `crates/parley-app/src/{main,host,desktop}.rs`.
> - **Claude Code** owns the entire **GPUI native desktop frontend** inside `crates/parley-app` (replacing `crates/parley-app/src/shell_placeholder.rs` with modular UI views, theming, physics motion, SVG brand marks, structured diff renderer, consult comparison pane, and interactive ConPTY terminal view).

---

## 1. User Design Rules & Aesthetic Guardrails (READ FIRST)

1. **Follow `discuss-design-first`**: Before coding the visual UI, align the exact visual direction, color palette, layout density, and motion feel with the user.
2. **NO TableZero ivory editorial theme**: The user explicitly noted aesthetic fatigue with the `#FAF9F5` ivory editorial style.
3. **Avoid "AI-made" & gloomy tells**:
   - No dark gloomy pitch-black slabs, no bright purple-indigo gradients, no rainbow/neon glows, no decorative glassmorphism blur, no emoji used as UI icons, no pills everywhere.
   - Use **real brand SVGs** (lobe-icons, MIT — Claude, OpenAI/Codex, Antigravity) rendered via GPUI's built-in `svg()` (`resvg`/`usvg` is already compiled into `gpui 0.3.0`). Never use letter placeholders like `C / X / A`.
   - Use crisp physics-based transitions where appropriate (`gpui 0.3.0` includes `gpui::spring`).
4. **Core product invariants**:
   - **Consult Verbatim Rule**: Never summarize or paraphrase `consult` responses — display each vendor's `structured` (or `raw_text`) verbatim side-by-side alongside `user_verbatim`.
   - **Global Hotkey Unbound by Default**: `settings.global_hotkey` defaults to `""`; let the user bind/clear it from Settings via `host.set_global_hotkey(...)` + `engine.update_settings(...)`.
   - **Privacy**: Tray/toast notifications must NOT leak prompt or code content.
   - **Git Tags**: Commit cleanly and tag UI milestones (`v0.3.0-ui-mvp`, etc.) so future models can compare or rebuild UI layers against clean baselines.

---

## 2. How `parley-app` Wires GPUI to the In-Process Backend

`parley-app` uses official **`gpui = "0.3.0"`** + **`gpui_platform = "0.3.0"`** (DirectX 11 renderer on Windows 11, `windows = "0.62"` shared with `parley-core`).

> Note: If you want to add third-party GPUI UI helper crates later, check compatibility against `gpui 0.3.0` first (`gpui-component 0.13.x` currently depends on `gpui-pre =0.3.16`, which would conflict with official `gpui 0.3.0` unless switched intentionally). Building clean custom GPUI 0.3.0 primitives keeps zero version conflict and full design control.

### Accessing Everything via `cx.global::<ParleyHost>()`

In `crates/parley-app/src/host.rs`, `ParleyHost` implements `gpui::Global` and is installed in `main.rs` before the main window opens:

```rust
let host = cx.global::<ParleyHost>();
let engine = host.engine.clone();        // Cloneable handle (Arc<EngineInner>)
let runtime = host.runtime.clone();      // Arc<tokio::runtime::Runtime>
let terminals = host.terminals().clone();// Arc<TerminalManager>
```

### Calling Async Engine Methods from GPUI Without Blocking Frames

`ParleyEngine` async methods (`submit_delegate`, `submit_consult`, `submit_review`, `wait_for_jobs`, `preview_merge`, `merge_job`, `cleanup_job_session`, `cancel_job`, `unblock_job`) run on `host.runtime` (Tokio). Blocking/I/O methods (`doctor`, `usage`, `list_repos`, `get_job_structured_diff`) should also be dispatched onto `host.runtime.spawn_blocking(...)` so the GPUI UI thread stays locked at 120fps.

Pattern for GPUI views:

```rust
let host = cx.global::<ParleyHost>();
let engine = host.engine.clone();
let handle = host.runtime.spawn(async move {
    engine.submit_delegate(req).await
});

cx.spawn(async move |this, cx| {
    if let Ok(Ok(job)) = handle.await {
        let _ = this.update(cx, |view, cx| {
            view.on_job_created(job);
            cx.notify();
        });
    }
}).detach();
```

*(Tokio `JoinHandle` and `tokio::sync::broadcast::Receiver::recv()` both implement standard `Future` and work cleanly inside GPUI's `cx.spawn`!)*

---

## 3. Complete `ParleyEngine` API Reference (`parley-core`)

### System, Diagnostics, Quota & Settings
| Method | Sync / Async | Returns / Purpose |
| :--- | :--- | :--- |
| `engine.health()` | sync | `HealthSnapshot { ok, version, pid, parley_home, head_seq, active_jobs, total_jobs }` |
| `engine.doctor()` | blocking | `DoctorReport { parley_home, hooks_pre_push, claude_env_sync, proxy_env, vendors, slots, routing_table }` — checks `claude.exe` + isolated login state + `login_command`, Codex AppX `codex.exe` + sanitized `~/.codex/config.toml`, `agy.exe` |
| `engine.usage(force_refresh, repo_path)` | blocking | `UsageSnapshot { agy: AgyUsageSnapshot (60s cached TSV), local_stats: StatsSnapshot, note }` |
| `engine.stats(repo_path)` | sync | `StatsSnapshot { total_jobs, vendors: BTreeMap<String, VendorStats> }` (includes `cache_hit_ratio`) |
| `engine.settings()` | sync | `SettingsSnapshot { parley_home, vendor_ports, vendor_models, routing_table, global_hotkey, minimize_to_tray }` |
| `engine.update_settings(GlobalSettingsUpdate)` | sync | Persists `D:\agent\parley\config.toml` and emits `settings.updated` |

### Repositories & `.parley.toml`
| Method | Sync / Async | Purpose |
| :--- | :--- | :--- |
| `host.pick_repo_folder("Select Git Repository")` | Tokio `JoinHandle<Option<PathBuf>>` | Native Win32 folder picker (`rfd`) on blocking pool |
| `engine.register_repo(path, name)` | blocking | Validates git root, inserts into SQLite, returns `RepoDetail` with live git status + `.parley.toml` |
| `engine.list_repos()` / `engine.get_repo(repo_id)` | blocking | Live branch, HEAD sha, dirty files, `parley/*` branches, per-vendor slots, `RepoConfig` |
| `engine.update_repo_config(repo_id, RepoConfig)` | sync | Writes validated `<repo>/.parley.toml` |
| `engine.list_repo_files(repo_id, query, limit)` | blocking | `git ls-files` for `@files` autocomplete picker |
| `engine.delete_repo(repo_id)` | sync | Unregisters repo from DB (never deletes files on disk) |

### Multi-Agent Dispatch & Lifecycle
| Method | Sync / Async | Purpose |
| :--- | :--- | :--- |
| `engine.submit_delegate(DelegateRequest)` | async | Starts new `parley/<job_id>` coding job or resumes same native session (`job_id: Some(...)`) |
| `engine.submit_consult(ConsultRequest)` | async | Parallel read-only blind consultation across multiple vendors (`group_id` + `jobs`) |
| `engine.submit_review(ReviewRequest)` | async | Cross-vendor read-only review linked via `target_job_id` |
| `engine.wait_for_jobs(WaitRequest)` | async | Zero-polling `Notify` wait (`WaitMode::All` / `WaitMode::Any`) |
| `engine.list_jobs(&JobFilter)` | sync | Filter by `ids`, `group_id`, `repo_path`, `kind`, `status`, `target_job_id`, `limit` |
| `engine.get_job_detail(job_id, log_tail)` | sync | `JobDetail { job, turns, reviews, log_tail: Vec<ParsedLogEntry> }` |
| `engine.delete_job(job_id)` | sync | Deletes non-active job from DB |
| `engine.get_job_log(job_id, tail, turn_no)` | sync | Tail raw + parsed lines of latest or specific turn |
| `engine.list_consults(repo_path, limit)` / `get_consult(group_id)` | sync | Side-by-side consult groups |
| `engine.get_job_structured_diff(job_id)` | blocking | `StructuredDiff { base_branch, target_ref, truncated, total_files, total_additions, total_deletions, files: Vec<DiffFile> }` |
| `engine.get_job_raw_diff(job_id)` | blocking | Raw unified diff text |
| `engine.get_job_blocked_patch(job_id)` | sync | Raw text of `blocked.patch` when safety-blocked |
| `engine.preview_merge(job_id)` | async | Zero-pollution `git merge-tree --write-tree` conflict & clean-main preflight |
| `engine.merge_job(job_id, MergeRequest)` | async | Merges `parley/<job>` into clean main repo (`no_ff`, `cleanup_session`, `delete_branch`) |
| `engine.cleanup_job_session(job_id)` | async | Surgical single-session cleanup (Claude UUID-only / Codex `delete --force` / Agy `conversations clean -y`) |
| `engine.cancel_job(job_id)` | async | Cancels queued/running job & terminates Win32 Job Object tree (skips `test_cmd`) |
| `engine.unblock_job(job_id, UnblockAction)` | async | `Discard` or `ApplyPatch` (resets worktree cleanly under vendor lock for both) |
| `engine.list_slots(repo_path)` / `clear_slot_quarantine(repo_path, vendor)` | sync | Inspect/reset fixed per-vendor worktree slots |

---

## 4. Real-Time Event Subscription (`EventBus`)

Subscribe once in your root UI state:

```rust
let mut rx = host.subscribe_events();
```

Each `ParleyEvent` has `{ seq: Option<i64>, stream_seq: Option<u64>, ts, event_type, job_id, payload }`:
- **Durable milestones (`seq: Some(n)`)**:
  - `job.created`, `job.turn_started`, `job.safety_warning`, `job.safety_blocked`, `job.test_started`, `job.test_finished`, `job.status_changed`, `job.merged`, `job.cleaned`
  - `repo.updated`, `slot.updated`, `settings.updated`
- **High-frequency live log stream (`seq: None`, `stream_seq: Some(n)`)**:
  - `job.log_line`: `payload = { job_id, turn_no, vendor, line_no, parsed: { kind, text, tools?, usage?, ... }, raw }`
- Replay missed durable events on reconnect/view mount via `engine.events().replay_since(last_seq, None)`.

---

## 5. Embedded ConPTY Terminal Engine (`TerminalManager`)

Built on `portable-pty` (native Windows ConPTY) + `vt100` screen buffer, with automatic Windows 11 26H2 DSR (`ESC[6n` / `ESC[5n` / `ESC[c`) replies already handled inside `parley-core`.

```rust
let terminals = host.terminals();

// 1. Open interactive PowerShell in main repo OR any vendor worktree:
let info = terminals.spawn(TerminalSpawnRequest::shell(&repo_path, "main"))?;

// 2. One-click isolated Claude login directly inside the app:
let cfg = host.engine.config_snapshot();
let claude_bin = parley_core::runners::claude::find_claude_binary();
let login_term = terminals.spawn(TerminalSpawnRequest::claude_isolated_login(
    &cfg.claude_home(),
    claude_bin.as_deref(),
))?;

// 3. Keystrokes & Resize:
terminals.write(&info.session_id, b"git status\r\n")?;
terminals.resize(&info.session_id, cols, rows)?;

// 4. Listen to updates & render merged styled spans:
let mut term_rx = host.subscribe_terminal_events(); // Output | ScreenUpdated | Exited
let snap: TerminalScreenSnapshot = terminals.screen_snapshot(&info.session_id, scrollback_offset)?;
// snap.lines -> Vec<TerminalRow { spans: Vec<TerminalSpan { text, fg, bg, bold, italic, underline, inverse }> }>
```

---

## 6. Native Desktop Integration (`desktop.rs` / `host.rs`)

- **System Tray**: Initialized automatically on the UI thread in `main.rs` (`Show Parley` / `Quit Parley` + left-click toggle). When `settings.minimize_to_tray` is `true`, closing the window keeps the app resident in tray with Named Pipe IPC alive.
- **Global Hotkey**: Unbound by default. When user edits it in Settings, call both:
  1. `host.set_global_hotkey(&spec)` (updates OS registration immediately on UI thread; pass `""` to unbind)
  2. `engine.update_settings(GlobalSettingsUpdate { global_hotkey: Some(spec), ..Default::default() })`
- **External CLI Interop**: `parley.exe` talks to the running `parley-desktop.exe` over `\\.\pipe\parley-v2-<hash12>`. Any job submitted from `parley.exe` automatically emits `ParleyEvent`s into the desktop UI in real time!

---

## 7. Safe Dev Sandbox & Build Commands

**Never pollute the user's real `D:\agent\parley` while iterating on UI.** Launch with an isolated `PARLEY_HOME`:

```powershell
$env:PARLEY_HOME = "$env:TEMP\parley-ui-dev"
cargo run -p parley-app --bin parley-desktop `
  --config "source.crates-io.replace-with='rsproxy'" `
  --config "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'"
```

Run backend & IPC regression tests at any time:
```powershell
cargo test --workspace --offline `
  --config "source.crates-io.replace-with='rsproxy'" `
  --config "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'"
```

**Important Cargo hygiene**: Always pass `--config source.crates-io.replace-with='rsproxy'` on the CLI (or keep `.cargo/config.toml` untracked/gitignored). Never commit mirror config into git so `Cargo.lock` stays clean.

---

## 8. Backend Review Fixes (Claude Code, 2026-12-12, commits `822d431..d213f17`)

User-approved fixes after Claude's review of `v0.2.0-native-core`. Each is its own commit with a regression test (`cargo test --workspace`: 24 tests, was 15).

| Area | Change | API impact |
| :--- | :--- | :--- |
| Single instance | Engine takes an exclusive lock on `data/engine.lock` before startup recovery; a second engine gets `ParleyError::AlreadyRunning`. A second `parley-desktop` sends `app.show` over the pipe and exits. | New error variant; `start_named_pipe_server_with_hook` + `AppCommandHook`; IPC method `app.show` |
| CLI `--standalone` | `delegate` / `consult` / `review` block until the jobs settle (Ctrl+C cancels) instead of exiting and killing them. | — |
| Read-only turns | Consult/review run in `worktrees/<repo>/<vendor>-readonly` snapshot worktrees, never in the user's repo (agy `--sandbox` and `--mode plan` both still write files, verified). Consult snapshot = HEAD + uncommitted changes + untracked files; review snapshot = the job branch. Agent writes become job warnings and are discarded. | `JobRecord.warnings` on consult/review jobs; `job.safety_warning` events |
| Merge | Refuses when the main repo has a different branch checked out than `base_branch`; `delete_branch` now detaches the vendor slot first and reports the result. | `MergePreview.base_branch` / `on_base_branch`; `MergeResult.branch_deleted` / `warnings` |
| Worktree | Resumed jobs create a missing branch; fresh slots install dependencies; failed installs retry next turn. | — |
| Processes | `test_cmd` / `install_cmds` keep inner quotes (`cmd /D /S /C` raw arg); a cancel is no longer reported as a timeout (`[wip]` commit tag, error "Cancelled"). | `ProcessResult.timed_out` = timeout only |
| Shutdown | Waits up to 8 s for cancelled turns to record `cancelled` before aborting. | — |
| Terminal | `TerminalEvent::Exited` now fires on Windows (ConPTY never EOFs by itself); VT query replies are not duplicated. | `resize` on an exited session returns an error |
| Hotkey | `desktop::apply_global_hotkey(cx, spec) -> Result<(), String>` registers synchronously; persist with `update_settings` only on `Ok`. `host.set_global_hotkey` stays fire-and-forget. | New helper; `DesktopIntegration` is a GPUI global |

Not changed (design questions left for the user): merging `failed` / `cancelled` jobs is allowed; vendor locks are global across repos (a long Claude delegate in repo A queues a Claude consult in repo B).

---

## 9. GPUI Frontend (Claude Code, 2026-12-12)

**Look**: "A · 清爽工具" — the Linear / Raycast register (white surfaces, cool grey hairlines, 6/8 px radii, circular status glyphs, ink primary buttons, colour only for state). The user picked it from rendered comparisons after rejecting a first "express waybill" build (black rail, 2 px black rules, courier yellow) as ugly. Direction contract: `.impeccable/surfaces/crates-parley-app-src-ui.md`; product context: `PRODUCT.md`. Do not return to heavy rules, black slabs or cream paper.

**Module map** (`crates/parley-app/src/ui/`):

| File | What it holds |
| :--- | :--- |
| `mod.rs` | `Workbench` root view: state, event loop on `subscribe_events()` (live log coalescing, durable events reload lists/detail), async helpers `run_async` / `run_blocking`, key bindings |
| `rail.rs` | 232 px text-only sidebar (Ctrl+B folds it): chats grouped by project (pinned first, foldable, archived last), state dot in the gutter, one line per vendor with activity / sign-in / quota |
| `titlebar.rs` | Integrated title bar: caption buttons and drag regions (`main.rs` opens the window with `appears_transparent: true`) |
| `header.rs` | Room header: title / rename, project chip, relay or arbiter status, diff / terminal / room-info buttons |
| `composer.rs` | One composer for rooms and home: `+` menu, collaboration mode, members, send / stop; `pop_place` puts popups above it in a room, below it on home |
| `motion.rs` | Motion kit, all on springs: `enter` (staggered entrance), `Morph` (panel grows out of its trigger or card), `ghost` (its way back), `Tilt` (card leans to the pointer with a light), `Face` (button ground that gives way), `odometer` / `ticker`, `Grow` (bubble that swells with its text), `Wet` (new text dries from the brand colour to ink), `shimmer`, working ring. `ChatMsg::pace` lets text out, `write_on_from` continues after a reply is done. `Workbench::track_moves` in `mod.rs` starts layout transitions. Loops must be timed SVG transforms (no re-render); respect `cx.reduce_motion()` |
| `ui/fonts.rs` | Settings → 字体: MiSans (default), Noto Sans SC, LXGW WenKai, Noto Serif SC, LXGW Neo XiHei, embedded as `assets/fonts/*.lz` (56 MB; made by `tools/pack-fonts.ps1`, never modify the fonts: licences). Only the chosen one is loaded. GPUI fallback families must be installed fonts, so an embedded CJK face has to be the primary family. `components::OwnWheel` = nested scroll box; x-only boxes need `restrict_scroll_to_axis()`. |
| `ui/quota.rs` | Quota rings at the sidebar's foot and the card they open; the only place that shows quota. One home per thing: title = room menu (rename, pin, archive, delete), top-right icon = room info (folder, instructions, clear, fork), composer = members and models, Settings = sign-in and app options. |
| `ui/welcome.rs` | First-launch tour: hello, terms, basics, CLI check + proxy. `prefs.terms_seen` vs `TERMS_VERSION`; raise the version when the terms change. Settings → 存储与更新 reopens it. |
| `ui/proxy.rs` + `parley-core/src/network.rs` | Settings → 账号与网络 → 固定端口 (`[network] proxy` in config.toml, HTTP only, no credentials). Applied to the process environment, so every child and the HTTP clients follow it; `portable-pty` children need `network::child_env()`. A change retires warm Claude PTY sessions. |
| Settings rules | Rare options sit under 协作与权限 → 高级. Removed from the UI and shown only while not at their default: Claude auto-compact cap, Claude / Codex home isolation. The dialog keeps one height so the tabs stay put. |
| `home.rs` | Screen without an open room: a sentence with pickers (project, members, mode) + composer; the first message creates the room. Composer state is keyed by `HOME_KEY` |
| `command.rs` | Ctrl+K palette (chats, message hits, actions) and the Ctrl+/ shortcut sheet |
| `chat.rs` | Group chat in bubbles; `markdown::Ground` picks text colours for page / light bubble / dark bubble (list item 0 = intro, `1..=n` = committed messages, `n + 1` = live tail). The first of several overlapping replies draws them all in member order (`reply_row`, `runs_beside`), the later ones render an empty slot, so indices stay one per message; member / mode popups, docked diff / file panel, terminal |
| `jobs.rs` | Job list (filters, search) and detail: breadcrumb, chips, 7-step stepper (progress line springs per job id), review note, state callouts, merge preview card, tabs (log / changes / tests / turns / findings), footer actions, new-job / follow-up / review forms |
| `diff_view.rs` | Structured diff (file list + hunks); a safety-blocked job shows `blocked.patch` parsed with `diff_parser::parse_unified_diff` |
| `consult.rs` | Consult list, form and the verbatim side-by-side answer columns (fields or full text; never summarised) |
| `terminal.rs` | ConPTY view (cell grid, CJK double width, selection/copy/paste, IME via `EntityInputHandler`) and the tabbed panel |
| `settings.rs` | Language, global hotkey (registered first, saved only on success), tray, vendor diagnostics, isolated Claude login |
| `text_input.rs` | Own single/multi-line input with soft wrap, IME, selection, clipboard (`Ctrl+Enter` submits, `Esc` cancels) |
| `components.rs` / `theme.rs` / `format.rs` | Buttons, chips, segmented controls, callouts; colour and type tokens; status words, sort codes, times |
| `i18n.rs` / `prefs.rs` | 中文 / English (`l.t(zh, en)`), persisted with the last repo in `<PARLEY_HOME>/ui-prefs.json` |

Assets (`crates/parley-app/assets/`, embedded): lobe-icons brand marks (MIT), Lucide icons (ISC), status glyphs and the Parley mark. Fonts are the Windows system faces (Segoe UI, Cascadia Mono; CJK falls back to Microsoft YaHei UI).

**Keys** (`mod.rs::init`, listed in the app under Ctrl+/): Ctrl+N new chat · Ctrl+Shift+N full form · Ctrl+K / Ctrl+F palette · Ctrl+B sidebar · Ctrl+D latest change · Ctrl+` terminal · Ctrl+, settings · Ctrl+. stop.

**Live runs (2026-12-21)**: the bottom Live Activity Dock is gone. `active_runs` stay separate from `msgs` (same finish ordering) but render as the last timeline item; `RoomView::list_len` is `committed + 2`. No remeasure call is needed while streaming: GPUI re-measures visible list items every frame.

**Testing the UI on the user's machine**: run against a sandbox `PARLEY_HOME` with synthetic jobs. Never send keystrokes (SendKeys and the like type into whatever window has focus: once that was the user's own Claude Code terminal). Capture with `PrintWindow(hwnd, PW_RENDERFULLCONTENT)`, which reads only the app's window; when a click is needed, post `WM_MOUSEMOVE` / `WM_LBUTTONDOWN` / `WM_LBUTTONUP` to the app's own HWND (verified by process id), never global input.

**Not built yet**: `.parley.toml` editor, `@files` picker, model / effort choice in the forms, usage and stats page (only the agy quota line), slot quarantine reset, removing a repository, tray notifications.
