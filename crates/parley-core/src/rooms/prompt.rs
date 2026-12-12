//! `@mention` parsing and cache-friendly prompt / incremental delta builders for group rooms.

use crate::models::Vendor;
use crate::rooms::models::{RoomEditMode, RoomMessageRecord, RoomRecord, RoomSender, RoomTurnMode};

/// Strip fenced code blocks and inline code spans so `@mention` references inside code/logs
/// never falsely wake up another agent.
fn strip_code_regions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push('\n');
            continue;
        }
        if in_fence {
            out.push('\n');
            continue;
        }
        let mut in_inline = false;
        for ch in line.chars() {
            if ch == '`' {
                in_inline = !in_inline;
                out.push(' ');
            } else if in_inline {
                out.push(' ');
            } else {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    out
}

fn is_ascii_ident(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedMentions {
    pub vendors: Vec<Vendor>,
    pub mentions_all: bool,
}

/// Extract `@claude` / `@codex` / `@agy` / `@antigravity` (and optionally `@all` / `@所有人` / `@全员`)
/// while ignoring email addresses (e.g. `dev@claude.ai`) and code blocks.
pub fn parse_mentions(text: &str, allow_all_keyword: bool) -> ParsedMentions {
    let cleaned = strip_code_regions(text);
    let chars: Vec<char> = cleaned.chars().collect();
    let mut result = ParsedMentions::default();

    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '@' && chars[i] != '＠' {
            i += 1;
            continue;
        }
        // Ignore emails / identifiers like foo@claude.com
        if i > 0 && (is_ascii_ident(chars[i - 1]) || chars[i - 1] == '.') {
            i += 1;
            continue;
        }

        let start = i + 1;
        if start >= chars.len() {
            break;
        }

        // Check Chinese broadcast keywords (`@所有人`, `@全员`, `@大家`) when permitted.
        if allow_all_keyword {
            let rest: String = chars[start..].iter().take(4).collect();
            if rest.starts_with("所有人") || rest.starts_with("全员") || rest.starts_with("大家") {
                result.mentions_all = true;
                i = start + 2;
                continue;
            }
        }

        let mut end = start;
        while end < chars.len() && is_ascii_ident(chars[end]) {
            end += 1;
        }
        if end > start {
            let token: String = chars[start..end].iter().collect::<String>().to_ascii_lowercase();
            // Reject domain-like emails such as `@claude.ai` where immediately followed by `.tld`
            let followed_by_domain = end + 1 < chars.len()
                && chars[end] == '.'
                && chars[end + 1].is_ascii_alphabetic();
            if !followed_by_domain {
                match token.as_str() {
                    "claude" | "claude-code" => {
                        if !result.vendors.contains(&Vendor::Claude) {
                            result.vendors.push(Vendor::Claude);
                        }
                    }
                    "codex" => {
                        if !result.vendors.contains(&Vendor::Codex) {
                            result.vendors.push(Vendor::Codex);
                        }
                    }
                    "agy" | "antigravity" => {
                        if !result.vendors.contains(&Vendor::Agy) {
                            result.vendors.push(Vendor::Agy);
                        }
                    }
                    "all" | "everyone" if allow_all_keyword => {
                        result.mentions_all = true;
                    }
                    _ => {}
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }

    result
}

/// Resolve which enabled vendors should answer a user message.
/// - Explicit `explicit_targets` (e.g. UI action button) takes precedence.
/// - Otherwise if `@mentions` are present (and not `@all`), target only those enabled vendors.
/// - Otherwise (no `@` or `@all`), target ALL enabled members in the room in parallel.
pub fn resolve_user_targets(
    text: &str,
    explicit_targets: &[Vendor],
    enabled_members: &[Vendor],
) -> (Vec<Vendor>, Vec<Vendor>) {
    let parsed = parse_mentions(text, true);
    let mut targets = Vec::new();
    if !explicit_targets.is_empty() {
        for v in explicit_targets {
            if enabled_members.contains(v) && !targets.contains(v) {
                targets.push(*v);
            }
        }
    } else if !parsed.mentions_all && !parsed.vendors.is_empty() {
        for v in &parsed.vendors {
            if enabled_members.contains(v) && !targets.contains(v) {
                targets.push(*v);
            }
        }
    } else {
        for v in enabled_members {
            if !targets.contains(v) {
                targets.push(*v);
            }
        }
    }
    (targets, parsed.vendors)
}

/// Extract valid auto-chat handoff targets from an AI message (excludes self and disabled members;
/// never expands `@all`).
pub fn resolve_auto_chat_targets(
    ai_reply_md: &str,
    speaker: Vendor,
    enabled_members: &[Vendor],
) -> Vec<Vendor> {
    let parsed = parse_mentions(ai_reply_md, false);
    parsed
        .vendors
        .into_iter()
        .filter(|v| *v != speaker && enabled_members.contains(v))
        .collect()
}

fn format_message_for_transcript(msg: &RoomMessageRecord, self_vendor: Vendor) -> String {
    let speaker = match msg.sender {
        RoomSender::Vendor(v) if v == self_vendor => format!("{} (你)", msg.sender.display_label()),
        _ => msg.sender.display_label().to_string(),
    };
    let mut text = format!("[{speaker}]: {}", msg.content_md.trim());
    if let Some(att) = &msg.attachment {
        if att.kind == "code_change" && att.total_files > 0 {
            let files_preview = att
                .changed_files
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "\n  (附变更卡片: {} 个文件, +{} -{}, 分支/模式: {}{}{})",
                att.total_files,
                att.total_additions,
                att.total_deletions,
                if att.branch_name.is_empty() {
                    att.edit_mode.as_str()
                } else {
                    &att.branch_name
                },
                if files_preview.is_empty() {
                    String::new()
                } else {
                    format!(", 文件: {files_preview}")
                },
                match att.test_exit_code {
                    Some(0) => ", 测试通过",
                    Some(_) => ", 测试失败",
                    None => "",
                }
            ));
        } else if att.kind == "safety_blocked" && !att.hard_blocks.is_empty() {
            text.push_str(&format!(
                "\n  (安全拦截: {})",
                att.hard_blocks.join("; ")
            ));
        }
    }
    text
}

/// Build the static, timestamp-free first-turn preamble for a vendor entering a room.
/// Keeping this header deterministic ensures maximum Prompt Cache hit rates across turns.
fn build_stable_room_preamble(
    room: &RoomRecord,
    vendor: Vendor,
    enabled_members: &[Vendor],
    branch_name: &str,
) -> String {
    let peers: Vec<&str> = enabled_members
        .iter()
        .filter(|v| **v != vendor)
        .map(|v| RoomSender::Vendor(*v).display_label())
        .collect();
    let peer_line = if peers.is_empty() {
        "仅你与用户".to_string()
    } else {
        format!("用户、{}", peers.join("、"))
    };

    let workspace_line = if room.repo_path.is_empty() {
        "本房间为纯讨论群（未绑定本地代码仓库），不要创建或修改文件。".to_string()
    } else {
        match room.edit_mode {
            RoomEditMode::Isolated => format!(
                "本房间绑定本地仓库（基准分支 `{}`），你在独立工作树与分支 `{}` 中工作；禁止执行 `git push`。",
                if room.base_branch.is_empty() {
                    "main"
                } else {
                    &room.base_branch
                },
                branch_name
            ),
            RoomEditMode::Direct => format!(
                "本房间绑定本地仓库（直改模式，基准分支 `{}`）；禁止执行 `git push`。",
                if room.base_branch.is_empty() {
                    "main"
                } else {
                    &room.base_branch
                }
            ),
        }
    };

    let mut lines = vec![
        format!(
            "[Parley 多 AI 群聊房间「{}」]",
            if room.title.trim().is_empty() {
                room.room_id.as_str()
            } else {
                room.title.trim()
            }
        ),
        format!(
            "你的身份：{}。同群成员：{}。",
            RoomSender::Vendor(vendor).display_label(),
            peer_line
        ),
        workspace_line,
        "回复风格：使用自然、简洁、直击重点的 Markdown 群聊风格回复（不要包裹多余 JSON 外壳）。".to_string(),
        "协作礼仪：如确实需要某位同事评审、补充或反驳，可在回复末尾自然 `@Claude`、`@Codex` 或 `@Antigravity`；若已达成共识、已回答清楚或需等用户拍板，请不要 `@` 任何 AI 成员。".to_string(),
    ];
    if room.auto_chat_enabled {
        lines.push(format!(
            "自动互聊已开启（每轮用户发言最多自动接力 {} 轮，自动互聊轮次严格只读）。",
            room.auto_chat_max_rounds
        ));
    }
    lines.join("\n")
}

/// Build the exact prompt for a vendor's room turn:
/// - First turn (`is_resume == false`): stable room preamble + full prior room messages.
/// - Resumed turn (`is_resume == true`): incremental delta messages strictly after `last_seen_msg_id`.
/// - Cold reset (`cold_reset_diff` non-empty): preamble + recent transcript + branch diff so cache rebuilds cleanly after a `cwd` change.
#[allow(clippy::too_many_arguments)]
pub fn build_room_turn_prompt(
    room: &RoomRecord,
    vendor: Vendor,
    enabled_members: &[Vendor],
    branch_name: &str,
    mode: RoomTurnMode,
    auto_round: u8,
    is_resume: bool,
    cold_reset_reason: &str,
    cold_reset_diff: &str,
    delta_messages: &[RoomMessageRecord],
    focus_files: &[String],
) -> String {
    let mut sections: Vec<String> = Vec::new();

    if !is_resume {
        sections.push(build_stable_room_preamble(
            room,
            vendor,
            enabled_members,
            branch_name,
        ));
        if !cold_reset_reason.is_empty() {
            sections.push(format!(
                "[会话接续提示] {}\n以下附上最近群聊记录以无缝衔接上下文。",
                cold_reset_reason
            ));
        }
    }

    // Per-turn permission & role directive (compact so delta remains clean).
    let turn_banner = match mode {
        RoomTurnMode::Readonly => {
            if auto_round > 0 {
                format!(
                    "[本轮权限：严格只读 · 自动互聊第 {}/{} 轮] 禁止修改、创建或删除任何文件；直接针对上一条发言给出精炼意见。",
                    auto_round, room.auto_chat_max_rounds
                )
            } else if room.repo_path.is_empty() {
                "[本轮权限：纯讨论只读]".to_string()
            } else {
                "[本轮权限：严格只读讨论] 可读代码与执行只读 git 查询，禁止修改、创建或删除任何文件。".to_string()
            }
        }
        RoomTurnMode::Write => {
            if room.edit_mode == RoomEditMode::Isolated {
                format!(
                    "[本轮权限：允许改代码 · 隔离分支 `{branch_name}`] 直接在当前工作树修改文件，不要执行 `git push`；Parley 会在回合结束后自动安全扫描、提交并展示 Diff 卡片。"
                )
            } else {
                "[本轮权限：允许改代码 · 直改主工作区] 直接在当前仓库修改文件，不要执行 `git push` 或 `git commit`；Parley 会在回合结束后自动安全扫描并展示 Diff 卡片。".to_string()
            }
        }
    };
    sections.push(turn_banner);

    if !focus_files.is_empty() {
        let list = focus_files
            .iter()
            .map(|f| format!("- {f}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("=== 重点文件 ===\n{list}"));
    }

    if !cold_reset_diff.is_empty() {
        sections.push(format!(
            "=== 当前分支 Diff ===\n```diff\n{cold_reset_diff}\n```"
        ));
    }

    let header = if is_resume {
        "=== 房间新增消息 ==="
    } else {
        "=== 群聊记录 ==="
    };
    if delta_messages.is_empty() {
        sections.push(format!("{header}\n(无新增消息，请直接回应当前讨论。)"));
    } else {
        let body = delta_messages
            .iter()
            .map(|m| format_message_for_transcript(m, vendor))
            .collect::<Vec<_>>()
            .join("\n\n");
        sections.push(format!("{header}\n{body}"));
    }

    sections.join("\n\n")
}
