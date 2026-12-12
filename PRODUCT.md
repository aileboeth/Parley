# Product

<!-- impeccable:product-schema 1 -->

## Platform

desktop

Windows 11 native desktop app (`parley-desktop.exe`), rendered by official GPUI 0.3 on DirectX 11. Not a web view.

## Users

One user: the owner, a developer who runs several AI coding agents (Claude Code, Codex CLI, Antigravity `agy`) on their own Windows machine. Reads Chinese natively and English comfortably. Keeps Parley open in a large window as the main workbench for long sessions.

## Product Purpose

Dispatch coding work to the official agent CLIs in isolated git worktrees, watch them work live, review their diffs, merge into the main repository, ask several vendors the same question side by side, and open a shell in any worktree, all in one app. Success: the user stops juggling three terminals and trusts what lands on their branch.

## Positioning

Every agent stays inside its own official client, keeping its subscription and prompt cache: no reverse proxy, no OAuth token extraction, no unified model wrapper. Parley orchestrates processes, worktrees, safety scans, tests and merges around those clients. Consult answers are shown verbatim, never summarized.

## Operating Context

- Large window, long sessions, at a desk in daylight and at night.
- Jobs run from minutes to tens of minutes; the user switches away and comes back. Tray icon (minimize-to-tray on by default) and an optional global hotkey bring the window back.
- `parley.exe` (also invoked by other agents) submits jobs over a named pipe; they appear in the desktop app live.
- Repositories are the user's local git repos; per-vendor worktree slots live under `PARLEY_HOME` (default `D:\agent\parley`).

## Capabilities and Constraints

- All four workflows are used often: delegate a coding task and follow its live log; review the diff, run the merge preview, merge, clean up the vendor session; consult several vendors on one question and compare the answers; use the embedded ConPTY terminal (shell in the main repo or a vendor worktree, isolated Claude login).
- Job kinds: delegate, consult (grouped), review (linked to a delegate job). Job states: queued, running, awaiting_review, completed, blocked, failed, merged, cancelled. Safety blocks carry a `blocked.patch`; jobs carry warnings, test command output and exit code, token usage, multi-turn history with native session resume.
- Live per-line log events plus durable milestone events with replay.
- UI language: Chinese by default, switchable to English. Product and vendor names, git branch names and job ids stay in their original form.
- Global hotkey unbound by default; the user binds it in Settings.
- Notifications (tray, toast) never contain prompt or code content.
- UI is built from custom GPUI 0.3 primitives (no third-party GPUI component kit, to avoid version conflicts); vector icons via GPUI's built-in `svg()`.

## Brand Commitments

- Name: Parley.
- Vendor identities use the real brand marks (lobe-icons, MIT) for Claude, OpenAI/Codex and Antigravity; never letter stand-ins.
- Not the ivory editorial look the user used on TableZero (`#FAF9F5` cream, serif, clay accent): the user is tired of it.
- No dark gloomy slabs, no purple-indigo gradients, no rainbow or neon glows, no decorative glassmorphism, no emoji as icons, no pill shapes everywhere.
- Physics-based (spring) motion is welcome where it carries state.
- Visual direction, chosen by the user on 2026-12-12 from rendered comparisons of the real screen: the refined light tool look of the Linear / Raycast family (cool neutral greys, hairline borders, small radii, circular status glyphs, ink primary buttons). Arc / Notion is the secondary reference for warmth and air. A bold "express waybill" direction (black rail, 2px black rules, courier yellow, condensed codes) was built first and rejected as ugly; do not return to heavy rules or black slabs.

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
