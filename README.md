# Parley (Native Rust + GPUI)

Local-first native Windows desktop workbench for multi-native-agent coding collaboration (**Claude Code**, **Codex CLI**, **Antigravity `agy.exe`**).

> **Architecture Pivot (`v0.2.0`)**: Replaced the early Python FastAPI + Tauri/WebView2 prototype (archived on branch `archive/python-v0.1` / tag `v0.1.1-python-prototype`) with a **single-executable, zero-WebView2, in-process native Rust + GPUI workbench**.

---

## Product Red Lines

1. **Zero reverse proxy, zero OAuth token extraction, zero custom model wrapper.**
2. Every official CLI stays in its own native client harness, preserving subscriptions and prompt caches.
3. All runtime data lives cleanly under `PARLEY_HOME` (default `D:\agent\parley`).
4. Global hotkeys default to **unbound** (user-configurable in settings).

---

## Workspace Layout

```text
crates/
├── parley-core/   # Zero-UI in-process engine (SQLite WAL, multi-AI group rooms, incremental sync,
│                  # Git worktrees, safety guard, Win32 Job Objects, Claude/Codex/agy runners, ConPTY)
├── parley-ipc/    # Windows Named Pipe NDJSON IPC server & client (immune to HTTP_PROXY)
├── parley-cli/    # Native `parley.exe` CLI (rooms + delegate/consult/review via Pipe or --standalone)
└── parley-app/    # GPUI 0.3 desktop workbench (`parley-desktop.exe`) + tray/hotkey/folder picker
docs/
├── CLAUDE_CHAT_HANDOFF.md   # Multi-AI Group Chat frontend contract & API handoff (Phase 2)
└── CLAUDE_GPUI_HANDOFF.md   # Archived classic workbench handoff (baseline tag v0.3.0-workbench-gpui)
```

---

## Build & Test (Windows)

If direct `crates.io` TLS fails behind local proxy, pass the `rsproxy` mirror flags inline (do not commit `.cargo/config.toml`):

```powershell
# Build desktop app + CLI
cargo build --workspace `
  --config "source.crates-io.replace-with='rsproxy'" `
  --config "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'"

# Run full automated test suite (isolated in TempDir, never touches D:\agent\parley)
cargo test --workspace `
  --config "source.crates-io.replace-with='rsproxy'" `
  --config "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'"
```

---

## Quick Start

### 1. Launch desktop workbench (binds Named Pipe IPC automatically)
```powershell
.\target\debug\parley-desktop.exe
```

### 2. Inspect environment, official CLIs & isolated Claude login
```powershell
.\target\debug\parley.exe health
.\target\debug\parley.exe doctor
.\target\debug\parley.exe usage

# One-time isolated Claude seat login (or trigger inside Parley's embedded ConPTY terminal):
$env:CLAUDE_CONFIG_DIR = "D:\agent\parley\claude-home"
claude /login
```

### 3. Group Chat Rooms CLI (`parley room`)
```powershell
# Create a topic room (bound to a git repo, or omit --repo for pure discussion)
.\target\debug\parley.exe room create --title "Auth Refactor" --repo D:\path\to\repo --auto-chat

# Send a message (no @ => all enabled members in parallel; @Claude => targeted)
"@Claude @Codex compare locking options" | .\target\debug\parley.exe room send rm_1234abcd -

# Opt-in one-shot code edit turn, inspect diff card, preview/merge or direct revert
"@Claude implement the chosen lock design" | .\target\debug\parley.exe room send rm_1234abcd --write -
.\target\debug\parley.exe room diff rm_1234abcd 4
.\target\debug\parley.exe room merge rm_1234abcd 4 --preview
```

### 4. Legacy Task CLI commands (via Named Pipe to desktop, or `--standalone` without desktop)
```powershell
# Register a git repository
.\target\debug\parley.exe repos --add D:\path\to\repo

# Parallel blind read-only consultation BEFORE big changes
"Should we split this crate or keep it in-process?" | .\target\debug\parley.exe consult codex,agy --repo D:\path\to\repo -

# Delegate coding task (or follow up on same native session with --job)
"Implement parser edge-case unit tests." | .\target\debug\parley.exe delegate codex --repo D:\path\to\repo -

# Blocking wait (run in background inside an agent for auto-wakeup)
.\target\debug\parley.exe wait --all j_1234abcd

# Cross-vendor read-only review
.\target\debug\parley.exe review j_1234abcd claude

# Dry-run conflict preview (zero pollution) and merge with session cleanup
.\target\debug\parley.exe merge j_1234abcd --preview
.\target\debug\parley.exe merge j_1234abcd --cleanup
```
