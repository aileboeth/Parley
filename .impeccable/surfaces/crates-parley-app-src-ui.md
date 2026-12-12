---
version: 1
slug: "crates-parley-app-src-ui"
primary_target: "crates/parley-app/src/ui"
related_targets: []
---

Scope: the Parley desktop group-chat workbench (crates/parley-app/src/ui): rooms sidebar, chat stage (header, timeline, cards, composer with @ completion), diff and terminal drawers, new-room / room-settings / settings dialogs. (Until v0.4: a job list + job detail workbench; replaced by the chat stage on 2026-12-12.)
Mode: Operate. Platform: Windows 11 native GPUI 0.3 (DirectX 11), large window, long sessions, day and night.
Audience and job: the owner talks with Claude Code, Codex and Antigravity in topic rooms, lets them reply in parallel or by @, allows code edits one message at a time, reviews diffs in cards, merges or reverts, opens a shell when needed.
Constraints: PRODUCT.md (zh default + en, real lobe-icons brand marks, verbatim consult, no prompt/code in notifications, hotkey unbound by default). Custom GPUI primitives only.
History: the first build ("express waybill", seed dd239d049d21a98c) was rejected by the user as ugly; this contract replaces it.

## Direction contract

THESIS: A calm, precise multi-agent workbench in the Linear / Raycast register: the interface recedes so job state, diffs and the agents' own words read first. Refuses heavy rules, black slabs, poster type and decorative colour.

OWN-WORLD: White content (#FFFFFF) beside a cool grey sidebar (#F8F8F9); hairline borders #EDEDF0 / control borders #E3E3E7; text #1C1D21, secondary #6B6F76, faint #8A8F98. Status colour only in small circular glyphs and their words: running blue #2D6BE0, needs-you amber #D97706, exception red #D93025, passed green #1F8A4C, merged ink. Radii 6px controls / 8px rows and cards. Segoe UI throughout (CJK via Microsoft YaHei UI), Cascadia Mono for ids, branches, paths and commands in soft grey code chips. White buttons with hairline border and xs shadow; the primary action is solid ink.

STORY: The user scans the list by glyph and title, opens a job, reads the stepper (where it is, what it waits for), the review note and the live log, then previews and merges, follows up, or asks another vendor to review.

FIRST VIEWPORT (chat, 2026-12-12, layout A picked by the user from .impeccable/mocks/chat): 240px grey sidebar (Parley mark, 新建群 Ctrl N, search Ctrl K, two-line room rows with repo swatch or a hollow 'discussion' square, vendor lines, terminal + settings); stage with a 52px header (title, repo chip, edit-mode chip, member tiles that toggle, auto-chat switch + rounds, Stop while replying), a bottom-anchored 780px column of left-aligned messages (28px avatar tile, name + time + tags, Markdown body, cards, footer with duration / tokens / cache and hover actions) and the composer (target chip, @ 提及, one-shot 允许改代码 + lock, Ctrl Enter, ink send). Diff opens as a 760px right drawer under the header; the terminal as a 320px bottom drawer.

FIRST VIEWPORT (workbench, until v0.4): 232px grey sidebar (Parley mark, search with Ctrl K, nav with counts, repos with colour swatches, vendors with live state at the bottom); 384px job list (52px header with title, repo and ink "派活" button; small segmented filters; 16px status glyph + title + time + meta line of brand mark, mono id and status words); detail (52px breadcrumb bar; 20px title; property chips; seven-step stepper; review note card; underline tabs with a parsed/raw segment; log rows; footer with a quiet red delete on the left and actions ending in the ink primary on the right).

FORM: User-pinned canon in the Linear / Raycast family. seed: none (pinned) "A · 清爽工具" / "Linear / Raycast 这类" (user's choice from the rendered comparison in .impeccable/mocks/round2). Signature interaction: the stepper's progress line springs forward when a job advances (per-job id, so switching jobs never animates); everything else changes instantly or with 150-200ms ease-out.

FINISH: "unreviewed and undocumented is unfinished; this build ends with the finish review, the verdict, DESIGN.md, and every shipping raster carrying its provenance"

Open decisions: none.
