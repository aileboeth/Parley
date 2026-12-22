# Product

<!-- impeccable:product-schema 1 -->

## Platform

desktop

Windows 11 native desktop app (`parley-desktop.exe`), rendered by official GPUI 0.3 on DirectX 11. Not a web view.

## Users

One user: the owner, a developer who runs several AI coding agents (Claude Code, Codex CLI, Antigravity `agy`) on their own Windows machine. Reads Chinese natively and English comfortably. Keeps Parley open in a large window as the main workbench for long sessions.

## Product Purpose

A minimal, calm multi-AI group chat coding workbench for **Claude Code**, **Codex CLI**, and **Antigravity (`agy`)** on Windows 11. The user and all three official agents converse naturally in one unified timeline with real brand avatars—`@` mentioning specific agents, letting everyone chime in when no one is mentioned, with auto-relay between agents that @mention each other (interruptible at any time)—while code edits, safety scans, test runs, diffs, and merge previews stay neatly tucked inside lightweight chat cards rather than sprawling task/worktree panels.

## Positioning

Every agent stays inside its own official client, keeping its subscription and prompt cache: no reverse proxy, no OAuth token extraction, no unified model wrapper. Each room keeps a stable per-vendor `native_session_id` and stable `cwd`, syncing only incremental room messages since that agent last spoke so prompt caches stay warm across "discuss -> code -> review". Legacy CLI job commands (`delegate`, `consult`, `review`) remain supported under the hood for automation and inter-agent tooling.

## Operating Context

- Large window, long sessions, at a desk in daylight and at night.
- Rooms are created freely by topic: optionally bound to a local git repository (isolated branch + diff/merge card by default, with a per-room switch to direct working-tree edits) or unbound for pure discussion/brainstorming.
- Turns may edit files unless the collaboration mode is "Discuss" (read-only) or the user asks for read-only in the message. An auto-relay round keeps the mode of the turn it follows. When the arbiter is on (off by default) it may also move a read-only discussion on to a write round, unless the user asked for read-only.
- Replies may run from seconds to minutes; tray icon (minimize-to-tray on by default) and an optional global hotkey bring the window back.
- `parley.exe` talks to the desktop app over a Windows Named Pipe; rooms and jobs appear live.
- Per-vendor worktree slots and room workspaces live under `PARLEY_HOME` (default `D:\agent\parley`).

## Capabilities and Constraints

- Two-pane layout: foldable left sidebar (chats grouped by project, vendor live state & quota, settings) + main timeline (natural Markdown messages, expandable activity steps, inline diff/safety/test/merge cards, replies streaming in place, bottom composer with `@` member / file and `/` skill completion). Diffs and files open in a panel docked beside the chat; a home screen starts a chat from its first message; Ctrl+K reaches every chat, message and action.
- Embedded ConPTY terminal (for isolated Claude login or quick repo shell) and diagnostics/settings stay in collapsible drawers/modals rather than competing with the chat stage.
- Legacy `delegate` / `consult` / `review` APIs and `parley.exe` CLI stay intact and backward-compatible (consult answers remain verbatim, never summarized).
- Live streaming deltas (`room.message.delta`, `room.message.step`) plus durable room & job events with replay.
- UI language: Chinese by default, switchable to English. Product and vendor names, git branch names, room ids and job ids stay in their original form.
- Global hotkey unbound by default; the user binds it in Settings.
- Notifications (tray, toast) never contain prompt or code content.
- UI is built from custom GPUI 0.3 primitives (plus lightweight Markdown parsing via `pulldown-cmark`, no conflicting third-party GPUI kit); vector icons via GPUI's built-in `svg()`.

## Brand Commitments

- Name: Parley.
- Vendor identities use the real brand marks (lobe-icons, MIT) for Claude, OpenAI/Codex and Antigravity; never letter stand-ins.
- Two switchable looks (Settings → 界面风格, applies at once), both picked by the user on 2026-12-12 from rendered comparisons: **清爽工具** (default, see below) and **米白** (anthropic.com register: ivory `#FAF9F5` / oat grounds, ink text and buttons, one clay accent for live state, @mentions and send, serif titles in Noto Serif SC, AI replies optionally in the serif). Mockup: `.impeccable/mocks/chat/ivory.html`.
- No dark gloomy slabs, no purple-indigo gradients, no rainbow or neon glows, no decorative glassmorphism, no emoji as icons, no pill shapes everywhere.
- Physics-based (spring) motion is welcome where it carries state.
- 清爽工具 direction, chosen by the user on 2026-12-12 from rendered comparisons of the real screen: the refined light tool look of the Linear / Raycast family (cool neutral greys, hairline borders, small radii, circular status glyphs, ink primary buttons). Arc / Notion is the secondary reference for warmth and air. A bold "express waybill" direction (black rail, 2px black rules, courier yellow, condensed codes) was built first and rejected as ugly; do not return to heavy rules or black slabs.

## Evidence on Hand

- All content is the user's own jobs, repositories and agent output; no sample data ships in the product.
- Brand SVGs: lobe-icons (MIT); the user's MicaBar project already vendors some under `D:\agent\Claude\MicaBar\ui\brands`.

## Product Principles

1. Verbatim over summary: show what the user and each agent actually said.
2. Git is the ground truth: every change is a branch, a diff and a merge preview before it touches the user's branch.
3. Safety is visible: blocks, warnings and test results are first-class, never buried.
4. Each agent's own client stays in charge; Parley never pretends to be the model.
5. Calm during long runs: state at a glance, detail on demand.

## Accessibility & Inclusion

- Bilingual zh / en; Chinese text must render as well as Latin (CJK font fallback, line height suited to mixed scripts).
- Keyboard-first operation for frequent actions.
