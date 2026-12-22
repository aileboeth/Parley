# Parley (Native Rust + GPUI)

Minimal, local-first native Windows 11 multi-AI group chat coding workbench for **Claude Code**, **Codex CLI**, and **Antigravity (`agy.exe`)** — built with official **GPUI 0.3** on DirectX 11 (zero WebView2).

---

## Download & Install (Windows x64)

Download directly from [GitHub Releases](https://github.com/aileboeth/Parley/releases):

- **`Parley-<ver>-x64-setup.exe`** — Standard Windows installer (choose your install folder, desktop/Start Menu shortcuts, optional `parley-cli.exe` on `PATH`, clean uninstall).
- **`Parley-<ver>-x64-portable.exe`** — Standalone single-file desktop app (double-click to run, no installation needed).

Built-in auto-update checks official GitHub Releases on launch (configurable in Settings → Storage & updates), matches your installed or portable build, and enforces `SHA256SUMS.txt` SHA-256 verification before installing.

A short tour on first launch covers the terms, the basics and whether the three CLIs are ready. Settings → Accounts & network can send everything Parley starts through one fixed HTTP proxy port.

---

## Product Red Lines

1. **Zero reverse proxy, zero OAuth token extraction, zero custom model wrapper.**
2. Every official CLI stays inside its own native client harness, preserving subscriptions and prompt caches.
3. All runtime data lives cleanly under `PARLEY_HOME` (default `%LOCALAPPDATA%\Parley` on Windows; override via `PARLEY_HOME` env var or a `parley-home.txt` file placed next to `Parley.exe`).
4. Global hotkeys default to **unbound** (user-configurable in Settings).
5. Notifications never contain prompt, message, or code content.

---

## Workspace Layout

```text
crates/
├── parley-core/   # Zero-UI in-process engine (SQLite WAL + FTS5, multi-AI group rooms, incremental
│                  # cache-preserving sync, deterministic context budgeting, Git worktrees & safety guard,
│                  # Win32 Job Objects, Claude/Codex/agy runners, ConPTY terminal)
├── parley-ipc/    # Windows Named Pipe NDJSON IPC server & client (immune to HTTP_PROXY)
├── parley-cli/    # Native `parley-cli.exe` CLI (rooms + gc + delegate/consult/review via Pipe or --standalone)
└── parley-app/    # GPUI 0.3 desktop workbench (`Parley.exe`) + tray/hotkey/folder picker
tools/
├── installer/parley.nsi  # NSIS Windows installer script (custom path, shortcuts, optional PATH, uninstall)
├── pack-fonts.ps1        # Packs the UI fonts for embedding (crates/parley-app/assets/fonts)
└── build-release.ps1     # Builds release binaries, NSIS setup installer, portable exe, and SHA256SUMS
docs/
├── CLAUDE_CHAT_HANDOFF.md   # Multi-AI Group Chat frontend contract & API handoff
└── CLAUDE_GPUI_HANDOFF.md   # Archived classic workbench handoff (baseline tag v0.3.0-workbench-gpui)
```

---

## Build & Test (Windows)

```powershell
# Build desktop app (Parley.exe) + CLI (parley-cli.exe)
cargo build --workspace

# Run full automated test suite (isolated in TempDir, never touches your live PARLEY_HOME)
cargo test --workspace

# Build release installer + portable exe (requires NSIS makensis.exe)
powershell -ExecutionPolicy Bypass -File tools\build-release.ps1
```

If direct `crates.io` TLS is blocked behind a local proxy, pass the `rsproxy` mirror flags inline (do not commit `.cargo/config.toml`):

```powershell
cargo test --workspace `
  --config "source.crates-io.replace-with='rsproxy'" `
  --config "source.rsproxy.registry='sparse+https://rsproxy.cn/index/'"
```

### Fonts

The app embeds Inter, Noto Sans SC, Noto Serif SC, LXGW WenKai (SIL OFL 1.1), LXGW Neo XiHei (IPA) and, in the released binaries, MiSans by Xiaomi. MiSans may be shipped inside an app but not passed on by itself, so it is not in this repository: builds from source use Noto Sans SC instead, or MiSans once you download it from [Xiaomi](https://hyperos.mi.com/font/) and run `tools\pack-fonts.ps1`. Licence texts: `crates/parley-app/assets/fonts/LICENSES.txt`.

---

## Quick Start

### 1. Launch desktop workbench (binds Named Pipe IPC automatically)
Double-click `Parley.exe` (or run `.\target\release\Parley.exe`).

### 2. Inspect environment, official CLIs & isolated Claude login
```powershell
parley-cli health
parley-cli doctor
parley-cli usage
parley-cli gc --dry-run
parley-cli update
```
For Claude Code's isolated Parley seat, click **"在内置终端登录 / Sign in"** in Parley Settings to run `claude /login` in the embedded ConPTY terminal.

### 3. Project settings (`.parley.toml`, optional)
Tests to run after each change, read-only paths, programs to wait for, backup limits: see [docs/PARLEY_TOML.md](docs/PARLEY_TOML.md) (Chinese).

### 4. Group Chat Rooms CLI (`parley-cli room`)
```powershell
# Create a topic room (bound to a git repo, or omit --repo for pure discussion)
parley-cli room create --title "Auth Refactor" --repo C:\path\to\repo --auto-chat

# Send a message (no @ => all enabled members in parallel; @Claude => targeted)
"@Claude @Codex compare locking options" | parley-cli room send rm_1234abcd -

# Opt-in one-shot code edit turn, inspect diff card, preview/merge or direct revert
"@Claude implement the chosen lock design" | parley-cli room send rm_1234abcd --write -
parley-cli room diff rm_1234abcd 4
parley-cli room merge rm_1234abcd 4 --preview
parley-cli room search "lock"
parley-cli room fork rm_1234abcd --title "Follow-up"
parley-cli room clear rm_1234abcd
```

---

## License

[MIT](LICENSE). Embedded fonts keep their own licences, see [Fonts](#fonts).
