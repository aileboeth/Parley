# Parley

Local-first multi-native-agent coding collaboration platform (**Claude Code**, **Codex CLI**, **Antigravity `agy.exe`**).

- **Backend & CLI (`server/`, `cli/parley.py`)**: Single-process FastAPI + WebSocket (`127.0.0.1:8766`), SQLite WAL, fixed per-vendor Git Worktrees (`parley/<job>` branches), Win32 Job Object process trees, stage-then-scan safety hard blocks, non-invasive push prevention, `agy usage` quota reader, and zero-dependency stdlib CLI.
- **Desktop Frontend (Tauri 2)**: Built separately on top of the REST + WebSocket contract in [`docs/FRONTEND_HANDOFF.md`](docs/FRONTEND_HANDOFF.md).

---

## Red Lines

1. Zero reverse proxy, zero OAuth token extraction, zero custom model wrapper.
2. Every official CLI runs in its own native harness, keeping its own subscription and prompt cache.
3. All runtime data lives cleanly under `PARLEY_HOME` (default `D:\agent\parley`).

---

## Quick Start (Backend + CLI)

### 1. One-time isolated Claude seat login
Isolates headless Claude seats from global `~/.claude/settings.json` hooks and global `CLAUDE.md`:
```powershell
$env:CLAUDE_CONFIG_DIR = "D:\agent\parley\claude-home"
claude /login
```

### 2. Start the backend daemon
Double-click `scripts\start-backend.bat` (or run `.\scripts\start-backend.ps1` in your own terminal). Stop via `scripts\stop-backend.bat`.

### 3. Verify environment & quota
```powershell
.\scripts\parley.cmd doctor
.\scripts\parley.cmd usage
```

### 4. Core CLI Commands (all prompts safe via stdin `-` or `--file`)
```powershell
# Register a git repository
.\scripts\parley.cmd repos --add D:\path\to\repo

# Parallel blind read-only consultation BEFORE big changes
@"
Should we split this service or keep it in-process?
"@ | .\scripts\parley.cmd consult codex,agy --repo D:\path\to\repo -

# Delegate coding task (or follow up on same native session with --job)
@"
Implement unit tests for parser edge cases.
"@ | .\scripts\parley.cmd delegate codex --repo D:\path\to\repo -

# Blocking wait (run in background inside Claude Code / Antigravity to auto-wake!)
.\scripts\parley.cmd wait --all j_1234abcd

# Cross-vendor read-only review
.\scripts\parley.cmd review j_1234abcd claude

# Preview merge conflicts (dry-run merge-tree), merge, and clean native session
.\scripts\parley.cmd merge j_1234abcd --preview
.\scripts\parley.cmd merge j_1234abcd --cleanup
```

### 5. Running Backend Tests
```powershell
.\.venv\Scripts\python.exe -m pytest -v
```
