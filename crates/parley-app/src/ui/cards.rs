//! Structured cards attached under an agent's message: code changes (isolated branch or
//! direct edit), safety blocks, read-only violations and test results, with their actions
//! (diff, merge preview + merge, revert this turn, discard / apply a held patch).

use gpui::{div, prelude::*, px, AnyElement, ClipboardItem, Context, FontWeight, SharedString, StyledText};
use parley_core::{RoomAttachment, RoomEditMode, RoomMergeRequest, UnblockAction};

use super::components::OwnWheel;
use super::chat::{small_btn, small_solid};
use super::components::{glyph, icon, tip, Tone};
use super::i18n::Lang;
use super::motion;
use super::selectable_text::{BlockKey, SelectableText, REPLY_BLOCKS};
use super::theme::{self, c};
use super::{ChatMsg, Load, RoomView, Workbench};

const MAX_FILES: usize = 6;

impl Workbench {
    pub(crate) fn render_card(&self, m: &ChatMsg, rv: &RoomView, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let Some(att) = m.rec.attachment.as_ref() else { return div().into_any_element() };
        let id = m.rec.msg_id;

        let direct_branch_only = direct_branch_only_card(att);
        let (head_bg, head_ink, head_icon, head_text): (Option<u32>, u32, AnyElement, SharedString) = match att.kind.as_str() {
            "safety_blocked" => (
                Some(theme::p().RED_TINT),
                theme::p().RED_INK,
                glyph("blocked", 15.).into_any_element(),
                l.t("安全扫描拦下了这次改动", "The safety scan held this change").into(),
            ),
            "readonly_violation" => (
                Some(theme::p().AMBER_TINT),
                theme::p().AMBER_INK,
                icon("alert", 14., theme::p().AMBER_INK).into_any_element(),
                if att.edit_mode == RoomEditMode::Direct && !att.reverted {
                    l.t("只读讨论期间工作区有文件变了（没有自动撤回）", "Files changed during a read-only turn (not reverted)").into()
                } else {
                    l.t("不该改的文件被改动，已经恢复", "Files that must not change were changed, and put back").into()
                },
            ),
            _ if direct_branch_only => (
                Some(theme::p().AMBER_TINT),
                theme::p().AMBER_INK,
                icon("git-branch", 14., theme::p().AMBER_INK).into_any_element(),
                l.t("仓库分支有变化", "Branch or history changed").into(),
            ),
            _ if att.edit_mode == RoomEditMode::Direct => (
                None,
                theme::p().TEXT,
                icon("pencil", 14., theme::p().ICON).into_any_element(),
                l.t("直接改了工作区", "Edited the working tree").into(),
            ),
            _ => (None, theme::p().TEXT, icon("git-branch", 14., theme::p().ICON).into_any_element(), l.t("代码改动", "Code change").into()),
        };

        let mut branch_tip: Option<String> = None;
        // An ordinary change is two short rows; files and tests are one click away in the diff.
        // Anything that needs a decision keeps its details in view.
        let compact = att.kind == "code_change" && !direct_branch_only && att.hard_blocks.is_empty() && att.warnings.is_empty();
        let mut head = div()
            .id("card-head")
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .when(compact, |d| d.pt(px(10.)))
            .when(!compact, |d| d.py(px(9.)).border_b_1().border_color(c(theme::p().BORDER)))
            .text_size(px(12.5))
            .when_some(head_bg, |d, bg| d.bg(c(bg)).rounded_t(px(theme::p().R_CARD)))
            .child(head_icon)
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).text_size(px(theme::p().TEXT_MD)).text_color(c(head_ink)).child(head_text));
        if att.kind == "code_change" && att.edit_mode == RoomEditMode::Isolated && !att.branch_name.is_empty() {
            branch_tip = Some(format!("{} → {}", att.branch_name, att.base_branch));
        }
        head = head.child(div().flex_1());
        let files = att.changed_files.len().max(att.total_files);
        if files > 0 {
            head = head.child(div().flex_none().text_color(c(theme::p().MUTED)).child(match l {
                Lang::Zh => format!("{files} 个文件"),
                Lang::En if files == 1 => "1 file".to_string(),
                Lang::En => format!("{files} files"),
            }));
        }
        if att.total_additions + att.total_deletions > 0 {
            head = head
                .child(div().flex_none().text_color(c(theme::p().DIFF_ADD_FG)).child(format!("+{}", att.total_additions)))
                .child(div().flex_none().text_color(c(theme::p().DIFF_DEL_FG)).child(format!("−{}", att.total_deletions)));
        }
        if let Some(code) = att.test_exit_code {
            head = head.child(div().w(px(1.)).h(px(14.)).bg(c(theme::p().BORDER))).child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(5.))
                    .text_color(c(if code == 0 { theme::p().GREEN_INK } else { theme::p().RED_INK }))
                    .child(glyph(if code == 0 { "ok" } else { "failed" }, 14.))
                    .child(if code == 0 { l.t("测试通过", "Tests passed").to_string() } else {
                        match l {
                            Lang::Zh if code == 124 => "测试超时".to_string(),
                            Lang::En if code == 124 => "Tests timed out".to_string(),
                            Lang::Zh => format!("测试失败 · 退出码 {code}"),
                            Lang::En => format!("Tests failed · exit {code}"),
                        }
                    }),
            );
        }

        if let Some(r) = &att.acceptance {
            let (text, met) = super::tasks::acceptance_label(r, l);
            head = head.child(div().w(px(1.)).h(px(14.)).bg(c(theme::p().BORDER))).child(
                div()
                    .flex_none()
                    .text_color(c(if met { theme::p().GREEN_INK } else { theme::p().RED_INK }))
                    .child(text),
            );
        }

        let head = head.when_some(branch_tip, |d, t| d.tooltip(tip(t)));

        let mut card = div()
            .id(("card", id as usize))
            .mt(px(10.))
            .mb(px(2.))
            .flex()
            .flex_col()
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(match att.kind.as_str() {
                "safety_blocked" => theme::p().RED_LINE,
                "readonly_violation" => theme::p().AMBER_LINE,
                _ if direct_branch_only => theme::p().AMBER_LINE,
                _ => theme::p().BORDER_CONTROL,
            }))
            .bg(c(theme::p().CARD_BG))
            .child(head);

        if let Some(r) = &att.acceptance {
            card = card.child(div().px(px(12.)).py(px(6.)).child(super::tasks::acceptance_rows(r, l)));
        }

        // Files (click any file to jump directly to it inside the Diff drawer).
        if !compact && !att.changed_files.is_empty() {
            let clickable = card_has_diff(att);
            let mut list = div().flex().flex_col().py(px(5.));
            for (fix, f) in att.changed_files.iter().take(MAX_FILES).enumerate() {
                let path = f.clone();
                list = list.child(
                    div()
                        .id(("card-file", fix))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(12.))
                        .py(px(3.))
                        .font_family(theme::p().FONT_MONO)
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().TEXT_2))
                        .when(clickable, |d| {
                            d.cursor_pointer()
                                .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                                .tooltip(tip(l.t("点击查看该文件的 Diff", "Click to view this file in Diff")))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.open_diff_at_file(id, path.clone(), cx);
                                }))
                        })
                        .child(icon("file", 12., theme::p().FAINT))
                        .child(div().flex_1().min_w(px(0.)).truncate().child(f.clone()))
                        .when(clickable, |d| d.child(icon("chevron-right", 11., theme::p().FAINT))),
                );
            }
            if att.changed_files.len() > MAX_FILES {
                list = list.child(
                    div()
                        .id("card-files-more")
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .px(px(12.))
                        .py(px(3.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(if clickable { theme::p().BLUE_INK } else { theme::p().FAINT }))
                        .when(clickable, |d| {
                            d.cursor_pointer()
                                .hover(|s| s.bg(c(theme::p().HOVER)))
                                .on_click(cx.listener(move |wb, _, _, cx| wb.open_diff(id, cx)))
                        })
                        .when(clickable, |d| d.child(icon("eye", 11., theme::p().BLUE_INK)))
                        .child(match l {
                            Lang::Zh => format!("还有 {} 个文件，查看完整 Diff", att.changed_files.len() - MAX_FILES),
                            Lang::En => format!("{} more files · view full diff", att.changed_files.len() - MAX_FILES),
                        }),
                );
            }
            card = card.child(list);
        }

        // Safety findings and warnings, verbatim.
        if !att.hard_blocks.is_empty() || !att.warnings.is_empty() {
            let mut notes = div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .px(px(12.))
                .py(px(8.))
                .when(!att.changed_files.is_empty(), |d| d.border_t_1().border_color(c(theme::p().BORDER_SOFT)))
                .text_size(px(theme::p().TEXT_SM));
            for b in &att.hard_blocks {
                notes = notes.child(div().flex().items_start().gap(px(6.)).text_color(c(theme::p().RED_INK)).child(div().pt(px(2.)).child(icon("shield", 12., theme::p().RED_INK))).child(div().flex_1().min_w(px(0.)).child(b.clone())));
            }
            for w in &att.warnings {
                notes = notes.child(div().flex().items_start().gap(px(6.)).text_color(c(theme::p().AMBER_INK)).child(div().pt(px(2.)).child(icon("alert", 12., theme::p().AMBER_INK))).child(div().flex_1().min_w(px(0.)).child(w.clone())));
            }
            card = card.child(notes);
        }

        // Test output on demand.
        if (!compact || att.test_exit_code != Some(0)) && att.test_exit_code.is_some() && !att.test_output.trim().is_empty() {
            let open = self.expanded_tests.contains(&id);
            let copy_key = format!("test-{id}");
            let copied = self.is_copied(&copy_key);
            let full_output = att.test_output.clone();
            card = card.child(
                div()
                    .mt(px(6.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .pr(px(8.))
                            .child(
                                div()
                                    .id("tests-toggle")
                                    .flex_1()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .px(px(12.))
                                    .h(px(30.))
                                    .cursor_pointer()
                                    .text_size(px(theme::p().TEXT_SM))
                                    .text_color(c(theme::p().MUTED))
                                    .hover(|s| s.text_color(c(theme::p().TEXT)))
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        if !wb.expanded_tests.remove(&id) {
                                            wb.expanded_tests.insert(id);
                                        }
                                        wb.remeasure_msg(id);
                                        cx.notify();
                                    }))
                                    .child(icon(if open { "chevron-down" } else { "chevron-right" }, 12., theme::p().FAINT))
                                    .child(icon("flask", 13., theme::p().ICON))
                                    .child(l.t("测试输出", "Test output")),
                            )
                            .when(open, |d| {
                                d.child(
                                    small_btn("copy-test-output", true)
                                        .when(copied, |d| d.text_color(c(theme::p().GREEN_INK)))
                                        .on_click(cx.listener(move |wb, _, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(full_output.clone()));
                                            wb.mark_copied(copy_key.clone(), cx);
                                        }))
                                        .child(icon(if copied { "check" } else { "copy" }, 12., if copied { theme::p().GREEN_INK } else { theme::p().ICON }))
                                        .child(if copied { l.t("已复制", "Copied") } else { l.t("复制输出", "Copy output") }),
                                )
                            }),
                    )
                    .when(open, |d| {
                        let tail: Vec<&str> = att.test_output.lines().collect();
                        let start = tail.len().saturating_sub(60);
                        let shown = SharedString::from(tail[start..].join("\n"));
                        let selectable_out = SelectableText::new(
                            BlockKey { msg_id: id, block_ix: REPLY_BLOCKS + 1_500_000 },
                            StyledText::new(shown.clone()),
                            shown,
                            self.chat_selection.clone(),
                        );
                        d.child(
                            div()
                                .mx(px(12.))
                                .mb(px(10.))
                                .rounded(px(theme::p().R_CONTROL))
                                .bg(c(theme::p().SUBTLE))
                                .border_1()
                                .border_color(c(theme::p().BORDER))
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .when(start > 0, |box_d| {
                                    box_d.child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(10.))
                                            .py(px(4.))
                                            .border_b_1()
                                            .border_color(c(theme::p().BORDER_SOFT))
                                            .text_size(px(theme::p().TEXT_XS))
                                            .text_color(c(theme::p().FAINT))
                                            .child(match l {
                                                Lang::Zh => format!("已省略前面 {start} 行 · 点击「复制输出」获取完整日志"),
                                                Lang::En => format!("{start} earlier lines omitted · click Copy output for full log"),
                                            }),
                                    )
                                })
                                .child(div().relative().child(
                                    div()
                                        .id("test-output")
                                        .max_h(px(320.))
                                        .overflow_scroll()
                                        .own_wheel("test-output", id)
                                        .px(px(10.))
                                        .py(px(8.))
                                        .font_family(theme::p().FONT_MONO)
                                        .text_size(px(theme::p().TEXT_SM))
                                        .line_height(px(18.))
                                        .text_color(c(theme::p().TEXT_2))
                                        .whitespace_nowrap()
                                        // Not stretched to the box, or its height would not scroll.
                                        .flex()
                                        .items_start()
                                        .child(div().flex_none().child(selectable_out)),
                                ).children(super::scrollbar::scrollbars_for("test-output", id, &super::components::own_scroll("test-output", id)))),
                        )
                    }),
            );
        }

        let card = card.when_some(self.card_actions(m, rv, false, cx), |card, actions| {
            card.child(
                div()
                    .when(!compact, |d| d.border_t_1().border_color(c(theme::p().BORDER)))
                    .px(px(10.))
                    .py(px(8.))
                    .child(actions),
            )
        });
        let light = m.vendor().map(motion::vendor_light).unwrap_or(theme::p().BLUE);
        motion::tilt(id, light, theme::p().R_CARD, card).into_any_element()
    }

    /// Actions and state line for a message's card; shared by the card and the diff drawer.
    pub(crate) fn card_actions(&self, m: &ChatMsg, rv: &RoomView, in_drawer: bool, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let att = m.rec.attachment.as_ref()?;
        let id = m.rec.msg_id;
        let archived = rv.room.archived;
        let mut row = div().flex().flex_wrap().items_center().gap(px(6.)).w_full().min_w(px(0.)).text_size(px(theme::p().TEXT_SM));
        let mut confirm_bar: Option<(u32, String)> = None;
        let mut has_content = false;

        if !in_drawer && card_has_diff(att) {
            let label = if att.kind == "safety_blocked" { l.t("查看补丁", "View patch") } else { l.t("看改动", "View changes") };
            row = row.child(
                small_btn("view-diff", false)
                    .on_click(cx.listener(move |wb, _, _, cx| wb.open_diff(id, cx)))
                    .child(icon("eye", 12., theme::p().ICON))
                    .child(label),
            );
            has_content = true;
        }

        let state = card_state(att, l);
        let busy = |what: &'static str| self.busy.contains(&(id, what));
        let cancel_confirm_btn = |cx: &mut Context<Self>| {
            small_btn("confirm-cancel", true)
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.conflict_revert_files.remove(&id);
                    wb.set_confirm(None);
                    cx.notify();
                }))
                .child(l.t("取消", "Cancel"))
        };

        match att.kind.as_str() {
            "code_change" if att.edit_mode == RoomEditMode::Isolated => {
                let discarded = att.unblocked_action == "discard";
                let settled = att.merged || discarded;
                let confirming = !archived && !settled && self.confirm == Some((id, "discard_change"));
                row = row.child(div().flex_1().min_w(px(6.)));
                // A held patch you applied ("apply_patch") is still waiting to be merged.
                if let (true, Some(s)) = (settled, state) {
                    row = row.child(s);
                    has_content = true;
                } else if !archived && !settled {
                    let discarding = busy("discard");
                    if confirming {
                        confirm_bar = Some((
                            theme::p().MUTED,
                            l.t(
                                "丢弃这一轮的改动？之后叠在它上面的轮次也会一起丢弃。",
                                "Discard this turn's change? Later turns stacked on it go too.",
                            )
                            .to_string(),
                        ));
                    }
                    row = row
                        .when(confirming && !discarding, |d| d.child(cancel_confirm_btn(cx)))
                        .child(
                            (if confirming { small_solid("discard-change", true) } else { small_btn("discard-change", true).text_color(c(theme::p().RED_TEXT)) })
                                .tooltip(tip(l.t("不要这次改动：把这家的分支退回到这一轮之前", "Reject this change: move the member's branch back to before this turn")))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    if wb.busy.contains(&(id, "discard")) {
                                        return;
                                    }
                                    if wb.confirm == Some((id, "discard_change")) {
                                        wb.set_confirm(None);
                                        wb.discard_change(id, cx);
                                    } else {
                                        wb.set_confirm(Some((id, "discard_change")));
                                    }
                                    cx.notify();
                                }))
                                .child(if discarding {
                                    l.t("正在丢弃…", "Discarding…")
                                } else if confirming {
                                    l.t("确认丢弃", "Confirm discard")
                                } else {
                                    l.t("丢弃", "Discard")
                                }),
                        )
                        .when(!confirming, |d| d.child(self.merge_controls(id, att, cx)));
                    has_content = true;
                }
            }
            // Direct-edit turns, and direct read-only turns that left changes behind (never
            // reverted automatically: they may be the user's own edits), revert on demand
            // only when a revert snapshot exists and there is something to revert.
            "code_change" | "readonly_violation" if direct_revertable(att) => {
                let violation = att.kind == "readonly_violation";
                row = row.child(div().flex_1().min_w(px(6.)));
                if let Some(s) = state {
                    row = row.child(s);
                    has_content = true;
                } else if !archived {
                    let reverting = busy("revert");
                    let confirming = self.confirm == Some((id, "revert"));
                    let forcing = self.confirm == Some((id, "force_revert"));
                    if confirming {
                        confirm_bar = Some((theme::p().MUTED, revert_confirm_text(att, violation, l)));
                    } else if forcing {
                        let conflicts = self.conflict_revert_files.get(&id).cloned().unwrap_or_default();
                        confirm_bar = Some((theme::p().AMBER_INK, force_revert_confirm_text(att, &conflicts, l)));
                    }
                    row = row
                        .when((confirming || forcing) && !reverting, |d| d.child(cancel_confirm_btn(cx)))
                        .child(
                            (if confirming || forcing { small_solid("revert", true) } else { small_btn("revert", true).text_color(c(theme::p().RED_TEXT)) })
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    if wb.busy.contains(&(id, "revert")) {
                                        return;
                                    }
                                    if wb.confirm == Some((id, "force_revert")) {
                                        wb.set_confirm(None);
                                        wb.conflict_revert_files.remove(&id);
                                        wb.revert_turn(id, true, cx);
                                    } else if wb.confirm == Some((id, "revert")) {
                                        wb.set_confirm(None);
                                        wb.revert_turn(id, false, cx);
                                    } else {
                                        wb.set_confirm(Some((id, "revert")));
                                    }
                                    cx.notify();
                                }))
                                .child(icon("rotate-ccw", 12., if confirming || forcing { theme::p().ON_INK } else { theme::p().RED_TEXT }))
                                .child(if reverting {
                                    l.t("正在撤回…", "Reverting…")
                                } else if forcing {
                                    l.t("仍然强制撤回", "Force revert")
                                } else if confirming {
                                    l.t("确认撤回", "Confirm revert")
                                } else if violation {
                                    l.t("撤回这些改动", "Revert these changes")
                                } else {
                                    l.t("撤回本轮", "Revert this turn")
                                }),
                        );
                    has_content = true;
                }
            }
            "safety_blocked" => {
                row = row.child(div().flex_1().min_w(px(6.)));
                if let Some(s) = state {
                    row = row.child(s);
                    has_content = true;
                } else if !archived {
                    let discarding = busy("unblock_discard");
                    let applying = busy("unblock_apply");
                    let any_unblock = discarding || applying;
                    let can_apply = !att.blocked_patch_path.is_empty();
                    let confirming_apply = can_apply && self.confirm == Some((id, "apply"));
                    let confirming_discard = self.confirm == Some((id, "unblock_discard"));
                    if confirming_apply {
                        confirm_bar = Some((
                            theme::p().RED_INK,
                            l.t(
                                "确认你看过补丁，且被拦下的内容可以提交？",
                                "Reviewed the patch and the flagged content is safe to keep?",
                            )
                            .to_string(),
                        ));
                    } else if confirming_discard {
                        confirm_bar = Some((
                            theme::p().MUTED,
                            l.t(
                                "确认丢弃这份被拦下的补丁？丢弃后无法恢复。",
                                "Discard this held patch permanently?",
                            )
                            .to_string(),
                        ));
                    }
                    row = row
                        .when((confirming_apply || confirming_discard) && !any_unblock, |d| d.child(cancel_confirm_btn(cx)))
                        .when(!confirming_apply, |d| {
                            d.child(
                                (if confirming_discard {
                                    small_solid("discard", true)
                                } else {
                                    small_btn("discard", true).text_color(c(theme::p().RED_TEXT))
                                })
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    if wb.busy.contains(&(id, "unblock_discard")) || wb.busy.contains(&(id, "unblock_apply")) {
                                        return;
                                    }
                                    if wb.confirm == Some((id, "unblock_discard")) {
                                        wb.set_confirm(None);
                                        wb.unblock(id, UnblockAction::Discard, cx);
                                    } else {
                                        wb.set_confirm(Some((id, "unblock_discard")));
                                    }
                                    cx.notify();
                                }))
                                .child(if discarding {
                                    l.t("处理中…", "Working…")
                                } else if confirming_discard {
                                    l.t("确认丢弃", "Confirm discard")
                                } else {
                                    l.t("丢弃", "Discard")
                                }),
                            )
                        })
                        .when(can_apply && !confirming_discard, |d| {
                            d.child(
                                (if confirming_apply { small_solid("apply", true) } else { small_btn("apply", false) })
                                    .tooltip(tip(l.t("人工放行：把被拦下的补丁照原样应用", "Apply the held patch as it is")))
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        if wb.busy.contains(&(id, "unblock_discard")) || wb.busy.contains(&(id, "unblock_apply")) {
                                            return;
                                        }
                                        if wb.confirm == Some((id, "apply")) {
                                            wb.set_confirm(None);
                                            wb.unblock(id, UnblockAction::ApplyPatch, cx);
                                        } else {
                                            wb.set_confirm(Some((id, "apply")));
                                        }
                                        cx.notify();
                                    }))
                                    .child(if applying {
                                        l.t("放行中…", "Applying…")
                                    } else if confirming_apply {
                                        l.t("确认放行", "Confirm apply")
                                    } else {
                                        l.t("人工放行", "Apply anyway")
                                    }),
                            )
                        });
                    has_content = true;
                }
            }
            _ => {
                if let Some(s) = state {
                    row = row.child(div().flex_1().min_w(px(6.))).child(s);
                    has_content = true;
                }
            }
        }
        if !has_content && confirm_bar.is_none() {
            return None;
        }
        if let Some((ink, msg)) = confirm_bar {
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .w_full()
                    .min_w(px(0.))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(6.))
                            .w_full()
                            .min_w(px(0.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(ink))
                            .child(div().pt(px(2.)).child(icon("alert", 12., ink)))
                            .child(div().flex_1().min_w(px(0.)).child(msg)),
                    )
                    .child(row)
                    .into_any_element(),
            )
        } else {
            Some(row.into_any_element())
        }
    }

    fn merge_controls(&self, id: i64, att: &RoomAttachment, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let base = if att.base_branch.is_empty() { "main".to_string() } else { att.base_branch.clone() };
        let merging = self.busy.contains(&(id, "merge"));
        match self.previews.get(&id) {
            None => small_solid("preview-merge", false)
                .on_click(cx.listener(move |wb, _, _, cx| wb.preview_merge(id, cx)))
                .child(icon("git-merge", 12., theme::p().ON_INK))
                .child(l.t("预览并合并", "Preview & merge"))
                .into_any_element(),
            Some(Load::Loading) => div().text_color(c(theme::p().MUTED)).child(l.t("正在检查能否干净合并…", "Checking for a clean merge…")).into_any_element(),
            Some(Load::Failed(e)) => div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .flex_1()
                .min_w(px(180.))
                .max_w_full()
                .child(div().id("preview-err").flex_1().min_w(px(140.)).text_color(c(theme::p().RED_INK)).child(e.clone()))
                .child(small_btn("preview-retry", false).on_click(cx.listener(move |wb, _, _, cx| wb.preview_merge(id, cx))).child(l.t("重试", "Retry")))
                .into_any_element(),
            Some(Load::Ready(p)) => {
                if p.can_merge {
                    let target = if p.target_branch.is_empty() { base } else { p.target_branch.clone() };
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .min_w(px(0.))
                        .max_w_full()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_color(c(theme::p().GREEN_INK))
                                .child(glyph("ok", 13.))
                                .child(match l {
                                    Lang::Zh => format!("可以干净合并到 {target}"),
                                    Lang::En => format!("Merges cleanly into {target}"),
                                }),
                        )
                        .child(
                            small_solid("merge", false)
                                .on_click(cx.listener(move |wb, _, _, cx| wb.merge(id, cx)))
                                .child(icon("git-merge", 12., theme::p().ON_INK))
                                .child(if merging {
                                    l.t("正在合并…", "Merging…").to_string()
                                } else {
                                    match l {
                                        Lang::Zh => format!("合并到 {target}"),
                                        Lang::En => format!("Merge into {target}"),
                                    }
                                }),
                        )
                        .into_any_element()
                } else {
                    let dirty_n = p.dirty_files.len();
                    let why = if p.has_conflicts {
                        match l {
                            Lang::Zh => format!("和 {} 有冲突：{}", p.target_branch, p.conflict_files.join("、")),
                            Lang::En => format!("Conflicts with {}: {}", p.target_branch, p.conflict_files.join(", ")),
                        }
                    } else if !p.main_is_clean {
                        match l {
                            Lang::Zh => format!("主仓库有 {dirty_n} 个未提交的改动，先处理再合并"),
                            Lang::En if dirty_n == 1 => "The main repository has 1 uncommitted change; handle it first".to_string(),
                            Lang::En => format!("The main repository has {dirty_n} uncommitted changes; handle them first"),
                        }
                    } else if !p.on_base_branch {
                        match l {
                            Lang::Zh => format!("主仓库现在在 {}，不是 {}", p.target_branch, p.base_branch),
                            Lang::En => format!("The main repository is on {}, not {}", p.target_branch, p.base_branch),
                        }
                    } else {
                        l.t("现在不能合并", "Cannot merge right now").to_string()
                    };
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .flex_1()
                        .min_w(px(180.))
                        .max_w_full()
                        .child(glyph("review", 13.))
                        .child(div().id("preview-why").flex_1().min_w(px(140.)).text_color(c(theme::p().AMBER_INK)).child(why))
                        .child(small_btn("preview-again", false).on_click(cx.listener(move |wb, _, _, cx| wb.preview_merge(id, cx))).child(l.t("再检查", "Check again")))
                        .into_any_element()
                }
            }
        }
    }

    // --- actions ---

    fn room_and_engine(&self, cx: &mut Context<Self>) -> Option<(String, parley_core::ParleyEngine)> {
        Some((self.current_room_id()?.to_string(), Self::engine(cx)))
    }

    pub(crate) fn preview_merge(&mut self, id: i64, cx: &mut Context<Self>) {
        let Some((room, engine)) = self.room_and_engine(cx) else { return };
        let room_check = room.clone();
        self.previews.insert(id, Load::Loading);
        self.remeasure_msg(id);
        self.run_async(cx, async move { engine.preview_room_merge(&room, id).await }, move |wb, res, _| {
            if wb.current_room_id() != Some(room_check.as_str()) {
                return;
            }
            wb.previews.insert(id, match res {
                Ok(p) => Load::Ready(p),
                Err(e) => Load::Failed(e),
            });
            wb.remeasure_msg(id);
        });
        cx.notify();
    }

    fn merge(&mut self, id: i64, cx: &mut Context<Self>) {
        let l = self.lang;
        if self.busy.contains(&(id, "merge")) {
            return;
        }
        let Some((room, engine)) = self.room_and_engine(cx) else { return };
        let room_check = room.clone();
        self.busy.insert((id, "merge"));
        let req = RoomMergeRequest { no_ff: true, delete_branch: true };
        self.run_async(cx, async move { engine.merge_room_message(&room, id, req).await }, move |wb, res, cx| {
            wb.busy.remove(&(id, "merge"));
            let ok = res.is_ok();
            match res {
                Ok(r) => {
                    let mut text = match l {
                        Lang::Zh => format!("已合并 {}（{}）。", r.branch, short(&r.merge_commit)),
                        Lang::En => format!("Merged {} ({}).", r.branch, short(&r.merge_commit)),
                    };
                    if !r.warnings.is_empty() {
                        text.push(' ');
                        text.push_str(&r.warnings.join(" "));
                    }
                    wb.notify_user(if r.warnings.is_empty() { Tone::Success } else { Tone::Warn }, text);
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
            if wb.current_room_id() == Some(room_check.as_str()) {
                wb.previews.remove(&id);
                wb.remeasure_msg(id);
                if ok {
                    wb.refresh_repo_dirty(cx);
                }
            }
        });
        cx.notify();
    }

    fn revert_turn(&mut self, id: i64, force: bool, cx: &mut Context<Self>) {
        let l = self.lang;
        if self.busy.contains(&(id, "revert")) {
            return;
        }
        let Some((room, engine)) = self.room_and_engine(cx) else { return };
        let room_check = room.clone();
        self.busy.insert((id, "revert"));
        self.run_async(
            cx,
            async move { engine.revert_room_message_with_options(&room, id, force).await },
            move |wb, res, cx| {
                wb.busy.remove(&(id, "revert"));
                let mut reverted_ok = false;
                match res {
                    Ok(r) if !r.reverted && !r.conflict_files.is_empty() => {
                        wb.conflict_revert_files.insert(id, r.conflict_files.clone());
                        wb.set_confirm(Some((id, "force_revert")));
                        wb.notify_user(
                            Tone::Warn,
                            match l {
                                Lang::Zh => format!("检测到后续改动冲突（{}），未覆盖；再次点击「仍然强制撤回」可强制恢复。", r.conflict_files.join("、")),
                                Lang::En => format!("Newer edits detected ({}); click \"Force revert\" to overwrite anyway.", r.conflict_files.join(", ")),
                            },
                        );
                    }
                    Ok(r) if r.warnings.is_empty() => {
                        reverted_ok = r.reverted;
                        wb.conflict_revert_files.remove(&id);
                        wb.notify_user(Tone::Success, match l {
                            Lang::Zh => format!("已撤回：恢复 {} 个文件，删除 {} 个新文件。", r.restored_files.len(), r.deleted_files.len()),
                            Lang::En => format!(
                                "Reverted: {} {} restored, {} new {} removed.",
                                r.restored_files.len(),
                                if r.restored_files.len() == 1 { "file" } else { "files" },
                                r.deleted_files.len(),
                                if r.deleted_files.len() == 1 { "file" } else { "files" },
                            ),
                        });
                    }
                    Ok(r) => {
                        reverted_ok = r.reverted;
                        wb.conflict_revert_files.remove(&id);
                        wb.notify_user(Tone::Warn, r.warnings.join(" "));
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
                if wb.current_room_id() == Some(room_check.as_str()) {
                    wb.remeasure_msg(id);
                    if reverted_ok {
                        wb.refresh_repo_dirty(cx);
                    }
                }
            },
        );
        cx.notify();
    }

    fn discard_change(&mut self, id: i64, cx: &mut Context<Self>) {
        let l = self.lang;
        if self.busy.contains(&(id, "discard")) {
            return;
        }
        let Some((room, engine)) = self.room_and_engine(cx) else { return };
        let room_check = room.clone();
        self.busy.insert((id, "discard"));
        self.run_async(cx, async move { engine.discard_room_message(&room, id).await }, move |wb, res, cx| {
            wb.busy.remove(&(id, "discard"));
            let ok = res.is_ok();
            match res {
                Ok(r) => {
                    let count = r.discarded_msg_ids.len().max(1);
                    let mut text = match l {
                        Lang::Zh => format!("已丢弃 {count} 条改动。"),
                        Lang::En if count == 1 => "Discarded 1 change.".to_string(),
                        Lang::En => format!("Discarded {count} changes."),
                    };
                    if !r.warnings.is_empty() {
                        text.push(' ');
                        text.push_str(&r.warnings.join(" "));
                    }
                    wb.notify_user(if r.warnings.is_empty() { Tone::Success } else { Tone::Warn }, text);
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
            if wb.current_room_id() == Some(room_check.as_str()) {
                wb.previews.remove(&id);
                wb.remeasure_msg(id);
                if ok {
                    wb.refresh_repo_dirty(cx);
                }
            }
        });
        cx.notify();
    }

    fn unblock(&mut self, id: i64, action: UnblockAction, cx: &mut Context<Self>) {
        if self.busy.contains(&(id, "unblock_discard")) || self.busy.contains(&(id, "unblock_apply")) {
            return;
        }
        let busy_key = match action {
            UnblockAction::Discard => "unblock_discard",
            UnblockAction::ApplyPatch => "unblock_apply",
        };
        let Some((room, engine)) = self.room_and_engine(cx) else { return };
        self.busy.insert((id, busy_key));
        self.run_async(cx, async move { engine.unblock_room_message(&room, id, action).await }, move |wb, res, _| {
            wb.busy.remove(&(id, busy_key));
            match res {
                Ok(rec) => {
                    if let Some(rv) = wb.room.as_mut().filter(|rv| rv.room.room_id == rec.room_id) {
                        if !rv.has_newer || rv.contains_msg(rec.msg_id) {
                            rv.upsert(rec);
                        }
                    }
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
        cx.notify();
    }
}

fn direct_branch_only_card(att: &RoomAttachment) -> bool {
    att.kind == "code_change"
        && att.edit_mode == RoomEditMode::Direct
        && att.total_files == 0
        && att.changed_files.is_empty()
        && att.direct_commit_range.is_empty()
        && !att.warnings.is_empty()
}

fn card_has_diff(att: &RoomAttachment) -> bool {
    if att.kind == "safety_blocked" {
        !att.blocked_patch_path.is_empty()
    } else {
        att.total_files > 0 || !att.changed_files.is_empty() || !att.diff_path.is_empty()
    }
}

fn direct_revertable(att: &RoomAttachment) -> bool {
    att.edit_mode == RoomEditMode::Direct
        && !att.direct_snapshot_path.is_empty()
        && (att.total_files > 0 || !att.changed_files.is_empty() || !att.direct_commit_range.is_empty())
}

fn revert_confirm_text(att: &RoomAttachment, violation: bool, l: Lang) -> String {
    if violation {
        l.t(
            "把这些文件恢复到本轮开始前的样子？本轮期间你自己在编辑器里的改动也会一起撤掉。",
            "Restore these files to how they were before the turn? Edits you made yourself during the turn are undone too.",
        )
        .to_string()
    } else if !att.direct_commit_range.is_empty() {
        match l {
            Lang::Zh => format!(
                "把这一轮改过的文件恢复到本轮开始前的样子，并撤销这一轮期间多出来的提交（{}）？本轮开始前你没提交的改动会保留。",
                att.direct_commit_range
            ),
            Lang::En => format!(
                "Restore the files this turn touched to how they were before it, and undo the commit(s) made during it ({})? Uncommitted edits you had before the turn stay.",
                att.direct_commit_range
            ),
        }
    } else {
        l.t(
            "把这一轮改过的文件恢复到本轮开始前的样子？本轮开始前你没提交的改动会保留。",
            "Restore the files this turn touched to how they were before it? Uncommitted edits you had before the turn stay.",
        )
        .to_string()
    }
}

fn force_revert_confirm_text(att: &RoomAttachment, conflicts: &[String], l: Lang) -> String {
    if !att.direct_commit_range.is_empty() {
        match l {
            Lang::Zh => format!(
                "{} 在本轮后又有新改动；确认强制覆盖撤回，并撤销这一轮期间多出来的提交（{}）？",
                conflicts.join("、"),
                att.direct_commit_range
            ),
            Lang::En => format!(
                "{} changed after this turn; force overwrite revert and undo the commit(s) made during it ({})?",
                conflicts.join(", "),
                att.direct_commit_range
            ),
        }
    } else {
        match l {
            Lang::Zh => format!("{} 在本轮后又有新改动；确认强制覆盖撤回？", conflicts.join("、")),
            Lang::En => format!("{} changed after this turn; force overwrite revert?", conflicts.join(", ")),
        }
    }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

/// The settled state of a card (merged, reverted, discarded, applied), if any.
fn card_state(att: &RoomAttachment, l: Lang) -> Option<AnyElement> {
    let line = |g: &'static str, text: String, ink: u32| {
        div().flex().items_center().gap(px(6.)).text_color(c(ink)).child(glyph(g, 13.)).child(text).into_any_element()
    };
    if att.merged {
        let base = if att.base_branch.is_empty() { "main" } else { att.base_branch.as_str() };
        let commit = if att.merge_commit.is_empty() { String::new() } else { format!(" · {}", short(&att.merge_commit)) };
        return Some(line("merged", match l {
            Lang::Zh => format!("已合并到 {base}{commit}"),
            Lang::En => format!("Merged into {base}{commit}"),
        }, theme::p().TEXT_2));
    }
    if att.reverted {
        let text = if att.kind == "readonly_violation" {
            l.t("这些改动已撤回", "These changes were reverted")
        } else {
            l.t("这一轮已撤回", "This turn was reverted")
        };
        return Some(line("cancelled", text.to_string(), theme::p().MUTED));
    }
    match att.unblocked_action.as_str() {
        "discard" => Some(line("cancelled", l.t("已丢弃", "Discarded").to_string(), theme::p().MUTED)),
        "apply_patch" => Some(line("ok", l.t("已人工放行", "Applied by you").to_string(), theme::p().GREEN_INK)),
        "" => None,
        other => Some(line("ok", other.to_string(), theme::p().MUTED)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_branch_switch_card_hides_diff_and_revert_and_uses_branch_header() {
        let bare = RoomAttachment {
            kind: "code_change".into(),
            edit_mode: RoomEditMode::Direct,
            warnings: vec!["这一轮期间仓库换了分支。".into()],
            ..Default::default()
        };
        assert!(direct_branch_only_card(&bare));
        assert!(!card_has_diff(&bare));
        assert!(!direct_revertable(&bare));

        // Legacy bare branch-switch card with empty manifest path set still hides Revert.
        let legacy_bare = RoomAttachment {
            direct_snapshot_path: "/tmp/msg_3_revert.json".into(),
            ..bare.clone()
        };
        assert!(!direct_revertable(&legacy_bare));

        // Same-branch empty commit (`--allow-empty` or add+delete net empty) has a revertable
        // commit range and must NOT show the amber "Branch or history changed" header.
        let empty_commit = RoomAttachment {
            direct_snapshot_path: "/tmp/msg_5_revert.json".into(),
            direct_commit_range: "a1b2c3d4e5..f6a7b8c9d0".into(),
            ..bare
        };
        assert!(!direct_branch_only_card(&empty_commit));
        assert!(direct_revertable(&empty_commit));
    }

    #[test]
    fn direct_commit_card_is_revertable_only_with_snapshot_and_includes_range_in_both_confirms() {
        let att = RoomAttachment {
            kind: "code_change".into(),
            edit_mode: RoomEditMode::Direct,
            diff_path: "/tmp/msg_2.diff".into(),
            direct_snapshot_path: "/tmp/msg_2_revert.json".into(),
            direct_commit_range: "a1b2c3d4e5..f6a7b8c9d0".into(),
            total_files: 2,
            changed_files: vec!["hello.txt".into(), "notes.txt".into()],
            ..Default::default()
        };
        assert!(!direct_branch_only_card(&att));
        assert!(card_has_diff(&att));
        assert!(direct_revertable(&att));

        let no_snap = RoomAttachment { direct_snapshot_path: String::new(), ..att.clone() };
        assert!(!direct_revertable(&no_snap));

        let zh = revert_confirm_text(&att, false, Lang::Zh);
        let en = revert_confirm_text(&att, false, Lang::En);
        assert!(zh.contains("a1b2c3d4e5..f6a7b8c9d0"));
        assert!(en.contains("commit(s) made during it (a1b2c3d4e5..f6a7b8c9d0)"));

        let f_zh = force_revert_confirm_text(&att, &["hello.txt".into()], Lang::Zh);
        let f_en = force_revert_confirm_text(&att, &["hello.txt".into()], Lang::En);
        assert!(f_zh.contains("hello.txt") && f_zh.contains("a1b2c3d4e5..f6a7b8c9d0"));
        assert!(f_en.contains("hello.txt") && f_en.contains("commit(s) made during it (a1b2c3d4e5..f6a7b8c9d0)"));
    }

    #[test]
    fn commit_only_safety_blocked_card_hides_patch_button() {
        let commit_only_blocked = RoomAttachment {
            kind: "safety_blocked".into(),
            edit_mode: RoomEditMode::Direct,
            changed_files: vec![".env".into()],
            hard_blocks: vec!["Sensitive file".into()],
            blocked_patch_path: String::new(),
            ..Default::default()
        };
        assert!(!card_has_diff(&commit_only_blocked));
        assert!(!direct_branch_only_card(&commit_only_blocked));

        let with_patch = RoomAttachment {
            blocked_patch_path: "/tmp/msg_4_blocked.patch".into(),
            ..commit_only_blocked
        };
        assert!(card_has_diff(&with_patch));
    }
}
