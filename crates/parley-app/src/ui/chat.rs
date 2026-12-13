//! Chat stage: room header, the bottom-anchored timeline (virtualised `list`), the composer
//! with @ completion and the one-shot "allow code edits" toggle, and the diff / terminal
//! drawers. Layout "A": every message left-aligned in one centred 780px column.

use gpui::{
    div, list, point, prelude::*, px, relative, AnimationExt, AnyElement, BoxShadow,
    ClipboardItem, Context, Div, ElementId, Focusable, FollowMode, FontWeight, MouseButton, SharedString,
    SpringAnimation, SpringConfig, Stateful, Window,
};
use parley_core::{
    BrokenSlotInfo, PausedGitOp, RoomMessageStatus, RoomSender, RoomStepRecord, RoomTurnMode,
    RoomWorkspaceHealth, SlotRecoveryResult, UpdateRoomMemberRequest, UpdateRoomRequest, Vendor,
};

use super::components::{
    avatar, brand, button_icon, callout, glyph, icon, icon_button, kbd, live_dot, parley_mark,
    switch, tip, user_avatar, BtnKind, Tone,
};
use super::format;
use super::i18n::Lang;
use super::markdown;
use super::theme::{self, c};
use super::{ChatMsg, Completion, Load, RoomView, Workbench};

/// Width of the message column.
pub(crate) const COL: f32 = 780.;

/// Small action button under a message or inside a card (24px).
pub(crate) fn small_btn(id: impl Into<ElementId>, ghost: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(8.))
        .rounded(px(theme::p().R_CONTROL))
        .text_size(px(theme::p().TEXT_SM))
        .text_color(c(theme::p().TEXT_2))
        .whitespace_nowrap()
        .cursor_pointer()
        .when(!ghost, |d| {
            d.bg(c(theme::p().BG))
                .border_1()
                .border_color(c(theme::p().BORDER_CONTROL))
                .shadow_xs()
        })
        .hover(|s| s.bg(c(theme::p().HOVER)))
}

/// Small inert button matching `small_btn` height (24px) for in-flight busy states.
fn small_btn_disabled(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(8.))
        .rounded(px(theme::p().R_CONTROL))
        .bg(c(theme::p().SUBTLE))
        .border_1()
        .border_color(c(theme::p().BORDER))
        .text_size(px(theme::p().TEXT_SM))
        .text_color(c(theme::p().DISABLED))
        .whitespace_nowrap()
        .child(label.into())
}

/// Small solid button: ink for the primary action, red for a confirming destructive click.
pub(crate) fn small_solid(id: impl Into<ElementId>, red: bool) -> Stateful<Div> {
    let t = theme::p();
    let (bg, hover) = if red { (t.RED, t.RED_HOVER) } else { (t.INK, t.INK_HOVER) };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(9.))
        .rounded(px(theme::p().R_CONTROL))
        .bg(c(bg))
        .text_size(px(theme::p().TEXT_SM))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(t.ON_INK))
        .whitespace_nowrap()
        .cursor_pointer()
        .shadow_xs()
        .hover(move |s| s.bg(c(hover)))
}

/// Little label inside a message header ("可改代码", "自动 · 第 1 轮").
fn tag(icon_name: Option<&'static str>, text: impl Into<SharedString>, bg: u32, fg: u32) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .h(px(18.))
        .px(px(6.))
        .rounded(px(4.))
        .bg(c(bg))
        .text_color(c(fg))
        .text_size(px(theme::p().TEXT_XS))
        .when_some(icon_name, |d, n| d.child(icon(n, 11., fg)))
        .child(text.into())
}

fn step_icon(kind: &str) -> &'static str {
    match kind {
        "thinking" => "brain",
        "tool" => "wrench",
        "command" => "term",
        _ => "list",
    }
}

impl Workbench {
    pub(crate) fn render_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut stage = div().flex_1().min_w(px(0.)).h_full().relative().flex().flex_col();
        if self.room.is_some() {
            stage = stage
                .child(self.render_header(cx))
                .when_some(self.render_workspace_health_banner(cx), |d, banner| d.child(banner))
                .child(self.render_timeline(cx))
                .child(self.render_composer(window, cx));
        } else {
            stage = stage.child(self.render_welcome(cx));
        }
        if self.terminal_open {
            stage = stage.child(self.render_terminal_drawer(cx));
        }
        if self.drawer.is_some() {
            stage = stage
                .child(
                    div()
                        .id("diff-scrim")
                        .absolute()
                        .top(px(52.))
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .bg(theme::shade(0.07))
                        .occlude()
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.drawer = None;
                            cx.notify();
                        })),
                )
                .child(self.render_diff_drawer(cx));
        }
        stage
    }

    pub(crate) fn render_notice(&self, top_offset: gpui::Pixels, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        Some(
            div()
                .absolute()
                .top(top_offset)
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .px(px(24.))
                .child(
                    div()
                        .id("notice-card")
                        .occlude()
                        .w_full()
                        .max_w(px(COL))
                        .rounded(px(theme::p().R_CARD))
                        .shadow_md()
                        .child(callout(
                            notice.tone,
                            div()
                                .flex()
                                .items_start()
                                .gap(px(8.))
                                .child(div().id("notice-text").flex_1().min_w(px(0.)).max_h(px(132.)).overflow_y_scroll().child(notice.text.clone()))
                                .child(
                                    div()
                                        .id("notice-close")
                                        .cursor_pointer()
                                        .on_click(cx.listener(|wb, _, _, cx| {
                                            wb.notice = None;
                                            cx.notify();
                                        }))
                                        .child(icon("x", 14., theme::p().MUTED)),
                                ),
                        )),
                )
                .into_any_element(),
        )
    }

    fn render_welcome(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        div()
            .flex_1()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(10.))
                    .child(parley_mark(32.))
                    .child(div().pt(px(6.)).font_family(theme::p().FONT_DISPLAY).text_size(px(20.)).font_weight(FontWeight::SEMIBOLD).child(l.t("开一个群，和三家一起聊", "Start a room and talk with all three")))
                    .child(div().max_w(px(460.)).text_center().text_color(c(theme::p().MUTED)).child(l.t(
                        "群可以绑定一个 git 仓库，也可以只是讨论。直接说话 Claude、Codex、Antigravity 都会回复；用 @ 只叫某一位。",
                        "A room can be bound to a git repository or be discussion only. Say something and Claude, Codex and Antigravity all reply; use @ to ask just one.",
                    )))
                    .child(
                        div().pt(px(10.)).flex().gap(px(8.)).child(
                            button_icon("welcome-new", "plus", l.t("新建群", "New room"), BtnKind::Primary)
                                .on_click(cx.listener(|wb, _, window, cx| wb.open_new_room(window, cx))),
                        ),
                    )
                    .child(div().pt(px(4.)).flex().items_center().gap(px(6.)).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(kbd("Ctrl N")).child(l.t("新建群", "new room"))),
            )
    }

    // --- header ---

    fn render_header(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
        let room = &rv.room;
        let replying = self.replying_in(&room.room_id);
        let auto = self.auto.get(&room.room_id).cloned();
        let running = !replying.is_empty() || auto.is_some();

        let mut bar = div()
            .h(px(52.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(20.))
            .pr(px(12.))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .child(
                div()
                    .id("room-title")
                    .min_w(px(0.))
                    .max_w(px(320.))
                    .truncate()
                    .font_family(theme::p().FONT_DISPLAY)
                    .text_size(px(theme::p().TITLE_SIZE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .on_click(cx.listener(|wb, _, window, cx| wb.open_edit_room(window, cx)))
                    .tooltip(tip(l.t("群设置", "Room settings")))
                    .child(room.title.clone()),
            )
            .when(room.archived, |d| d.child(tag(Some("archive"), l.t("已归档", "Archived"), theme::p().SEGMENT_BG, theme::p().MUTED)));

        if rv.is_bound() {
            let path = room.repo_path.clone();
            let name = format::repo_name(&room.repo_path);
            bar = bar
                .child(
                    super::components::chip()
                        .id("repo-chip")
                        .flex_shrink(1.)
                        .min_w(px(0.))
                        .tooltip(tip(path))
                        .child(div().size(px(7.)).flex_none().rounded(px(2.)).bg(c(theme::swatch(&name))))
                        .child(div().min_w(px(0.)).max_w(px(140.)).truncate().child(name))
                        .when(!room.base_branch.is_empty(), |d| {
                            d.child(div().flex_none().text_color(c(theme::p().FAINT)).child("·"))
                                .child(div().min_w(px(0.)).max_w(px(90.)).truncate().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_XS)).child(room.base_branch.clone()))
                        }),
                )
                .child({
                    let direct = room.edit_mode == parley_core::RoomEditMode::Direct;
                    super::components::chip()
                        .id("mode-chip")
                        .cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .on_click(cx.listener(|wb, _, window, cx| wb.open_edit_room(window, cx)))
                        .tooltip(tip(if direct {
                            l.t("改动直接写进仓库的工作区，每一轮都能撤回。点这里切换。", "Edits land in the working tree; each turn can be reverted. Click to change.")
                        } else {
                            l.t("改动先放在每家自己的独立分支，看过 Diff 再合并。点这里切换。", "Edits go to each member's own branch; review the diff, then merge. Click to change.")
                        }))
                        .child(icon(if direct { "pencil" } else { "git-branch" }, 12., theme::p().ICON))
                        .child(if direct { l.t("直接改", "Direct edit") } else { l.t("隔离分支", "Isolated branch") })
                });
        } else {
            bar = bar.child(super::components::chip().child(icon("message", 12., theme::p().ICON)).child(l.t("纯讨论", "Discussion only")));
        }

        bar = bar.child(div().flex_1().min_w(px(4.)));

        if let Some(a) = &auto {
            let next = a.next_vendor.map(format::member_name).unwrap_or("");
            let auto_label = match l {
                super::i18n::Lang::Zh if !next.is_empty() => format!("自动 {}/{} · {next} 回复中", a.round, a.max_rounds.max(a.round)),
                super::i18n::Lang::Zh => format!("自动互聊 第 {}/{} 轮", a.round, a.max_rounds.max(a.round)),
                super::i18n::Lang::En if !next.is_empty() => format!("Auto {}/{} · {next}", a.round, a.max_rounds.max(a.round)),
                super::i18n::Lang::En => format!("Auto-chat {}/{}", a.round, a.max_rounds.max(a.round)),
            };
            bar = bar.child(
                div()
                    .id("auto-status-pill")
                    .flex()
                    .flex_shrink(1.)
                    .min_w(px(0.))
                    .max_w(px(220.))
                    .items_center()
                    .gap(px(6.))
                    .h(px(26.))
                    .px(px(9.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(theme::p().BLUE_TINT))
                    .text_color(c(theme::p().BLUE_INK))
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .tooltip(tip(auto_label.clone()))
                    .child(icon("repeat", 14., theme::p().BLUE_INK))
                    .child(div().min_w(px(0.)).truncate().child(auto_label)),
            );
        } else if !replying.is_empty() {
            bar = bar.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .mr(px(2.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().BLUE_INK))
                    .child(live_dot())
                    .child(match l {
                        super::i18n::Lang::Zh => format!("{} 位回复中", replying.len()),
                        super::i18n::Lang::En => format!("{} replying", replying.len()),
                    }),
            );
        }

        // Members: click toggles them in this room; tooltip shows model/effort + context occupancy.
        let cfg_snap = Self::engine(cx).config_snapshot();
        let agy_warn_at = ((cfg_snap.agy_context_window_tokens as f64)
            * ((cfg_snap.agy_auto_rollover_ratio as f64) * 0.85).clamp(0.40, 0.90)) as u64;
        let mut members = div().flex().flex_none().items_center().gap(px(4.));
        for v in Vendor::ALL {
            let Some(m) = rv.member(v) else { continue };
            let enabled = m.enabled;
            let busy = replying.contains(&v);
            let ctx_high = enabled
                && m.last_turn_context_tokens > 0
                && ((v == Vendor::Agy && agy_warn_at > 0 && m.last_turn_context_tokens >= agy_warn_at)
                    || m.last_turn_context_tokens >= 120_000);
            let mut details = Vec::new();
            if !m.model.trim().is_empty() {
                details.push(m.model.trim().to_string());
            }
            if !m.effort.trim().is_empty() {
                details.push(m.effort.trim().to_string());
            }
            if m.last_turn_context_tokens > 0 {
                details.push(match l {
                    super::i18n::Lang::Zh => format!("上下文 {} · {} 轮", format::tokens(m.last_turn_context_tokens as i64), m.turn_count),
                    super::i18n::Lang::En => format!("ctx {} · {} turns", format::tokens(m.last_turn_context_tokens as i64), m.turn_count),
                });
            }
            let base_tip = match (l, enabled) {
                (super::i18n::Lang::Zh, true) => format!("{} · 点击在本群停用", format::member_name(v)),
                (super::i18n::Lang::Zh, false) => format!("{} · 已停用，点击启用", format::member_name(v)),
                (super::i18n::Lang::En, true) => format!("{} · click to mute in this room", format::member_name(v)),
                (super::i18n::Lang::En, false) => format!("{} · muted, click to enable", format::member_name(v)),
            };
            let tooltip = if details.is_empty() {
                base_tip
            } else {
                format!("{base_tip}\n{}", details.join(" · "))
            };
            members = members.child(
                div()
                    .id(("member", v as usize))
                    .relative()
                    .cursor_pointer()
                    .tooltip(tip(tooltip))
                    .on_click(cx.listener(move |wb, _, _, cx| wb.toggle_member(v, cx)))
                    .child(avatar(v, 26.).when(!enabled, |d| d.opacity(0.38)).hover(|s| s.border_color(c(theme::p().BORDER_CONTROL))))
                    .when(ctx_high && !busy, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right(px(-2.))
                                .top(px(-2.))
                                .size(px(8.))
                                .rounded_full()
                                .bg(c(theme::p().AMBER_INK))
                                .border_2()
                                .border_color(c(theme::p().BG)),
                        )
                    })
                    .when(busy, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right(px(-3.))
                                .bottom(px(-3.))
                                .size(px(9.))
                                .rounded_full()
                                .bg(c(theme::p().BLUE))
                                .border_2()
                                .border_color(c(theme::p().BG)),
                        )
                    }),
            );
        }
        bar = bar.child(members).child(vr());

        // Auto-chat switch and its round limit.
        let auto_on = room.auto_chat_enabled;
        let rounds = room.auto_chat_max_rounds.clamp(1, 6);
        bar = bar.child(
            div()
                .id("auto-toggle")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(7.))
                .h(px(28.))
                .px(px(4.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .text_size(px(12.5))
                .text_color(c(theme::p().TEXT_2))
                .tooltip(tip(l.t(
                    "开启后，AI 在回复里 @ 另一位时，对方会接着回答（只读，最多 N 轮，随时可停）。",
                    "When on, an AI that @mentions another hands over to it (read-only, at most N rounds, stoppable).",
                )))
                .on_click(cx.listener(move |wb, _, _, cx| wb.patch_room(UpdateRoomRequest { auto_chat_enabled: Some(!auto_on), ..Default::default() }, cx)))
                .child(switch(auto_on, true))
                .child(l.t("自动互聊", "Auto-chat")),
        );
        if auto_on && auto.is_none() {
            bar = bar.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(24.))
                    .rounded(px(theme::p().R_CONTROL))
                    .border_1()
                    .border_color(c(theme::p().BORDER_CHIP))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().TEXT_2))
                    .child(
                        div()
                            .id("rounds-minus")
                            .px(px(5.))
                            .h_full()
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if rounds > 1 {
                                    wb.patch_room(UpdateRoomRequest { auto_chat_max_rounds: Some(rounds - 1), ..Default::default() }, cx);
                                }
                            }))
                            .child(icon("minus", 12., if rounds > 1 { theme::p().ICON } else { theme::p().DISABLED })),
                    )
                    .child(div().px(px(4.)).child(match l {
                        super::i18n::Lang::Zh => format!("最多 {rounds} 轮"),
                        super::i18n::Lang::En => format!("max {rounds}"),
                    }))
                    .child(
                        div()
                            .id("rounds-plus")
                            .px(px(5.))
                            .h_full()
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if rounds < 6 {
                                    wb.patch_room(UpdateRoomRequest { auto_chat_max_rounds: Some(rounds + 1), ..Default::default() }, cx);
                                }
                            }))
                            .child(icon("plus", 12., if rounds < 6 { theme::p().ICON } else { theme::p().DISABLED })),
                    ),
            );
        }

        if running {
            let stopping = self.stopping_rooms.contains(&room.room_id);
            bar = bar.child(vr()).child(
                super::components::button_base("stop-room", BtnKind::Secondary)
                    .pl(px(8.))
                    .text_color(c(theme::p().RED_TEXT))
                    .tooltip(tip(l.t("停止本群所有正在进行的回复和自动互聊（Ctrl+.）", "Stop every reply and auto-chat in this room (Ctrl+.)")))
                    .on_click(cx.listener(|wb, _, _, cx| wb.stop_room(cx)))
                    .child(glyph("stop", 14.))
                    .child(if stopping { l.t("正在停止…", "Stopping…") } else { l.t("停止", "Stop") }),
            );
        }

        bar.child(vr())
            .child(
                icon_button("toggle-terminal", "term", self.terminal_open)
                    .tooltip(tip(l.t("终端（Ctrl+`）", "Terminal (Ctrl+`)")))
                    .on_click(cx.listener(|wb, _, window, cx| wb.toggle_terminal(window, cx))),
            )
            .child(
                icon_button("room-more", "more", false)
                    .tooltip(tip(l.t("群设置", "Room settings")))
                    .on_click(cx.listener(|wb, _, window, cx| wb.open_edit_room(window, cx))),
            )
    }

    /// Calm amber hairline banner directly below the room header, shown ONLY when the main
    /// repository has a paused git operation or one or more isolated slots need recovery.
    fn render_workspace_health_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rv = self.room.as_ref()?;
        let health = self
            .workspace_health
            .as_ref()
            .filter(|h| h.room_id == rv.room.room_id)?;
        if !workspace_health_needs_banner(health) {
            return None;
        }
        let l = self.lang;
        let room_id = rv.room.room_id.clone();

        let mut rows = div()
            .w_full()
            .max_w(px(COL))
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(6.));

        if let Some(op) = &health.paused_git_op {
            let op_busy = self.health_busy.contains(&abort_op_busy_key(&room_id));
            let confirming = self.abort_op_confirm && !op_busy;
            let mut msg = div()
                .id("workspace-paused-op-msg")
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(theme::p().AMBER_INK))
                .child(paused_git_op_banner_text(op, l));
            if !op.detail.trim().is_empty() {
                msg = msg.tooltip(tip(op.detail.clone()));
            }
            let actions = if op_busy {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .child(small_btn_disabled("abort-git-op", l.t("正在中止…", "Aborting…")))
            } else if confirming {
                div()
                    .flex()
                    .flex_wrap()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        small_btn("abort-git-op-cancel", true)
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.abort_op_confirm = false;
                                cx.notify();
                            }))
                            .child(l.t("取消", "Cancel")),
                    )
                    .child(
                        small_solid("abort-git-op-confirm", true)
                            .on_click(cx.listener(|wb, _, _, cx| wb.abort_paused_git_op(cx)))
                            .child(l.t("确认中止", "Confirm abort")),
                    )
            } else {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .child(
                        small_btn("abort-git-op", false)
                            .text_color(c(theme::p().RED_TEXT))
                            .tooltip(tip(l.t(
                                "中止主仓库中未完成的 Git 操作（按 Esc 可取消确认）",
                                "Abort the unfinished git operation in the main repository",
                            )))
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.abort_op_confirm = true;
                                cx.notify();
                            }))
                            .child(abort_op_button_label(&op.kind, l)),
                    )
            };

            rows = rows.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .w_full()
                    .min_w(px(0.))
                    .child(icon("alert", 14., theme::p().AMBER_INK))
                    .child(msg)
                    .child(actions),
            );
        }

        for (ix, slot) in health.broken_slots.iter().enumerate() {
            let vendor = slot.vendor;
            let busy = self.health_busy.contains(&slot_busy_key(&room_id, vendor));
            let mut text_el = div()
                .id(("broken-slot-msg", vendor as usize))
                .flex_1()
                .min_w(px(0.))
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(theme::p().AMBER_INK))
                .child(broken_slot_summary(slot, l));
            if let Some(tip_text) = broken_slot_tooltip(slot, l) {
                text_el = text_el.tooltip(tip(tip_text));
            }
            let action = if busy {
                small_btn_disabled(("recover-slot", vendor as usize), l.t("正在清理…", "Resetting…"))
            } else {
                small_btn(("recover-slot", vendor as usize), false)
                    .tooltip(tip(l.t(
                        "先导出未提交改动为备份补丁保存到 Parley 数据目录，再重置工作槽位并解除隔离。",
                        "Export uncommitted changes as a backup patch in Parley's data dir, then reset and clear quarantine.",
                    )))
                    .on_click(cx.listener(move |wb, _, _, cx| wb.recover_slot(vendor, cx)))
                    .child(icon("rotate-ccw", 12., theme::p().ICON))
                    .child(l.t("保存补丁并清理", "Save patch & reset"))
            };
            rows = rows.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .w_full()
                    .min_w(px(0.))
                    .when(ix == 0 && health.paused_git_op.is_some(), |d| {
                        d.pt(px(6.)).border_t_1().border_color(c(theme::p().AMBER_LINE))
                    })
                    .child(brand(vendor, 15.))
                    .child(text_el)
                    .child(action),
            );
        }

        Some(
            div()
                .id("workspace-health-banner")
                .flex_none()
                .w_full()
                .min_w(px(0.))
                .flex()
                .justify_center()
                .px(px(24.))
                .py(px(8.))
                .bg(c(theme::p().AMBER_TINT))
                .border_b_1()
                .border_color(c(theme::p().AMBER_LINE))
                .child(rows)
                .into_any_element(),
        )
    }

    pub(crate) fn patch_room(&mut self, req: UpdateRoomRequest, cx: &mut Context<Self>) {
        let Some(id) = self.current_room_id().map(str::to_string) else { return };
        self.run_blocking(cx, move |eng| eng.update_room(&id, req), |wb, res, cx| match res {
            Ok(room) => {
                if wb.current_room_id() == Some(room.room_id.as_str()) {
                    if let Some(rv) = wb.room.as_mut() {
                        rv.room = room;
                    }
                    wb.update_placeholder(cx);
                }
                wb.reload_rooms(cx);
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    fn toggle_member(&mut self, v: Vendor, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(rv) = self.room.as_mut() else { return };
        let enabled = rv.member(v).map(|m| m.enabled).unwrap_or(false);
        if enabled && rv.enabled_members().len() <= 1 {
            self.notify_user(Tone::Warn, l.t("群里至少要留一位成员。", "A room needs at least one member."));
            cx.notify();
            return;
        }
        if let Some(m) = rv.members.iter_mut().find(|m| m.vendor == v) {
            m.enabled = !enabled;
        }
        let id = rv.room.room_id.clone();
        let id_check = id.clone();
        self.run_blocking(
            cx,
            move |eng| eng.update_room_member(&id, v, UpdateRoomMemberRequest { enabled: Some(!enabled), ..Default::default() }),
            move |wb, res, _| {
                if let Err(e) = res {
                    if let Some(m) = wb
                        .room
                        .as_mut()
                        .filter(|rv| rv.room.room_id == id_check)
                        .and_then(|rv| rv.members.iter_mut().find(|m| m.vendor == v))
                    {
                        m.enabled = enabled;
                    }
                    wb.notify_user(Tone::Danger, e);
                }
            },
        );
        cx.notify();
    }

    // --- timeline ---

    fn render_timeline(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let state = self.room.as_ref().expect("room open").list.clone();
        let away = !state.is_following_tail() && state.is_scrolled_to_end() == Some(false);
        let inline_notice = self
            .notice_in_timeline()
            .then(|| self.render_notice(px(8.), cx))
            .flatten();
        div()
            .flex_1()
            .min_h(px(0.))
            .relative()
            .child(list(state.clone(), cx.processor(|wb, ix: usize, window, cx| wb.render_item(ix, window, cx))).size_full())
            .when(away, |d| {
                d.child(
                    div().absolute().bottom(px(10.)).left_0().right_0().flex().justify_center().child(
                        div()
                            .id("jump-latest")
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(28.))
                            .px(px(12.))
                            .rounded(px(14.))
                            .bg(c(theme::p().BG))
                            .border_1()
                            .border_color(c(theme::p().BORDER_CONTROL))
                            .shadow_md()
                            .text_size(px(theme::p().TEXT_SM))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if let Some(rv) = wb.room.as_ref() {
                                    rv.list.set_follow_mode(FollowMode::Tail);
                                }
                                cx.notify();
                            }))
                            .child(icon("arrow-down", 13., theme::p().ICON))
                            .child(l.t("回到最新", "Jump to latest")),
                    ),
                )
            })
            .when_some(inline_notice, |d, n| d.child(n))
    }

    fn render_item(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(rv) = self.room.as_ref() else { return div().into_any_element() };
        let last = ix == rv.msgs.len();
        let inner = if ix == 0 {
            self.render_intro(cx)
        } else if ix <= rv.msgs.len() {
            self.render_message(ix - 1, cx)
        } else {
            div().into_any_element()
        };
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(24.))
            .when(ix == 0, |d| d.pt(px(10.)))
            .when(last, |d| d.pb(px(14.)))
            .child(div().w_full().max_w(px(COL)).min_w(px(0.)).child(inner))
            .into_any_element()
    }

    fn render_intro(&self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
        if rv.has_more {
            return div()
                .flex()
                .justify_center()
                .py(px(8.))
                .child(
                    small_btn("load-earlier", false)
                        .on_click(cx.listener(|wb, _, _, cx| wb.load_earlier(cx)))
                        .child(if rv.loading_more { l.t("正在读取…", "Loading…") } else { l.t("加载更早的消息", "Load earlier messages") }),
                )
                .into_any_element();
        }
        let room = &rv.room;
        let made = format::when(&room.created_at);
        let what = if rv.is_bound() {
            let mode = if room.edit_mode == parley_core::RoomEditMode::Direct { l.t("直接改", "direct edit") } else { l.t("隔离分支", "isolated branches") };
            match l {
                super::i18n::Lang::Zh => format!("{made} 创建 · 绑定 {}（{}）· {mode}", format::repo_name(&room.repo_path), room.base_branch),
                super::i18n::Lang::En => format!("Created {made} · bound to {} ({}) · {mode}", format::repo_name(&room.repo_path), room.base_branch),
            }
        } else {
            match l {
                super::i18n::Lang::Zh => format!("{made} 创建 · 纯讨论，不绑定仓库"),
                super::i18n::Lang::En => format!("Created {made} · discussion only, no repository"),
            }
        };
        let line = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .py(px(10.))
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().FAINT))
            .child(div().flex_1().h(px(1.)).bg(c(theme::p().BORDER)))
            .child(what)
            .child(div().flex_1().h(px(1.)).bg(c(theme::p().BORDER)));
        let mut col = div().flex().flex_col().child(line);
        if rv.msgs.is_empty() {
            let n = rv.enabled_members().len();
            col = col.child(
                div()
                    .mt(px(6.))
                    .px(px(16.))
                    .py(px(14.))
                    .rounded(px(theme::p().R_CARD))
                    .bg(c(theme::p().SUBTLE))
                    .border_1()
                    .border_color(c(theme::p().BORDER_CHIP))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .text_color(c(theme::p().TEXT_2))
                    .child(div().flex().items_center().gap(px(8.)).children(rv.enabled_members().into_iter().map(|v| brand(v, 16.))).child(match l {
                        super::i18n::Lang::Zh => format!("直接说话，群里的 {n} 位都会回复；用 @ 只叫某一位。"),
                        super::i18n::Lang::En => format!("Just talk: all {n} members reply. Use @ to ask only one."),
                    }))
                    .when(rv.is_bound(), |d| {
                        d.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(l.t(
                            "默认只读讨论。需要改代码时打开输入框下面的「允许改代码」，改动会以卡片出现，合并前可以先看 Diff。",
                            "Read-only by default. Turn on \"Allow code edits\" below the composer when you want changes; they arrive as cards you can diff before merging.",
                        )))
                    }),
            );
        }
        col.into_any_element()
    }

    fn render_message(&self, i: usize, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
        let m = &rv.msgs[i];
        let rec = &m.rec;
        let id = rec.msg_id;
        let group: SharedString = format!("msg-{id}").into();
        let vendor = m.vendor();
        let active = rec.status.is_active();

        // Compact visual dividers for `/clear` and discarded changes, and collapsible system
        // cards for `fork_summary`.
        if rec.sender == RoomSender::System {
            if let Some(att) = rec.attachment.as_ref() {
                if att.kind == "context_clear" || att.kind == "change_discarded" {
                    let label = if !att.summary.is_empty() {
                        att.summary.clone()
                    } else {
                        rec.content_md.clone()
                    };
                    return div()
                        .id(("msg", id as usize))
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .py(px(14.))
                        .child(div().flex_1().h(px(1.)).bg(c(theme::p().BORDER)))
                        .child(
                            div()
                                .id("divider-label")
                                .min_w(px(0.))
                                .max_w(px(620.))
                                .truncate()
                                .tooltip(tip(label.clone()))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().FAINT))
                                .child(label),
                        )
                        .child(div().flex_1().h(px(1.)).bg(c(theme::p().BORDER)))
                        .into_any_element();
                }
                if att.kind == "fork_summary" {
                    let open = self.expanded_forks.contains(&id);
                    let summary = if !att.summary.is_empty() {
                        att.summary.clone()
                    } else {
                        l.t("从其他群分叉带入的上下文摘要", "Context summary carried from forked room").to_string()
                    };
                    return div()
                        .id(("msg", id as usize))
                        .my(px(8.))
                        .rounded(px(theme::p().R_CARD))
                        .border_1()
                        .border_color(c(theme::p().BORDER))
                        .bg(c(theme::p().SUBTLE))
                        .child(
                            div()
                                .id("fork-toggle")
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .px(px(12.))
                                .py(px(8.))
                                .cursor_pointer()
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().TEXT_2))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    if !wb.expanded_forks.remove(&id) {
                                        wb.expanded_forks.insert(id);
                                    }
                                    wb.remeasure_msg(id);
                                    cx.notify();
                                }))
                                .child(icon("git-branch", 13., theme::p().ICON))
                                .child(div().flex_1().child(summary))
                                .child(icon(if open { "chevron-down" } else { "chevron-right" }, 12., theme::p().FAINT)),
                        )
                        .when(open, |d| {
                            d.child(
                                div()
                                    .px(px(12.))
                                    .pb(px(10.))
                                    .pt(px(4.))
                                    .border_t_1()
                                    .border_color(c(theme::p().BORDER))
                                    .text_size(px(theme::p().TEXT_SM))
                                    .line_height(px(20.))
                                    .text_color(c(theme::p().TEXT_2))
                                    .child(markdown::render(&m.blocks(), l)),
                            )
                        })
                        .into_any_element();
                }
            }
        }

        let face = match rec.sender {
            RoomSender::Vendor(v) => avatar(v, 28.),
            RoomSender::User => user_avatar(28.),
            RoomSender::System => user_avatar(28.),
        };
        let name: SharedString = match rec.sender {
            RoomSender::User => l.t("你", "You").into(),
            RoomSender::Vendor(v) => format::member_name(v).into(),
            RoomSender::System => l.t("系统", "System").into(),
        };

        // Header line: name, time, state and tags.
        let mut meta = format::when(&rec.created_at);
        match rec.sender {
            RoomSender::User => {
                let to = if rec.mentions.is_empty() {
                    l.t("发给全部成员", "to everyone").to_string()
                } else {
                    let names: Vec<&str> = rec.mentions.iter().map(|v| format::member_name(*v)).collect();
                    match l {
                        super::i18n::Lang::Zh => format!("发给 {}", names.join("、")),
                        super::i18n::Lang::En => format!("to {}", names.join(", ")),
                    }
                };
                meta = format!("{meta} · {to}");
            }
            _ => {}
        }
        let mut who = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(20.))
            .mt(px(4.))
            .child(div().flex_none().text_size(px(theme::p().TEXT_MD)).font_weight(FontWeight::SEMIBOLD).child(name))
            .child(div().flex_none().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(meta));
        if rec.mode == RoomTurnMode::Write {
            who = who.child(tag(Some("pencil"), l.t("可改代码", "Can edit code"), theme::p().AMBER_TINT, theme::p().AMBER_INK));
        }
        if rec.auto_round > 0 {
            who = who.child(tag(
                Some("repeat"),
                match l {
                    super::i18n::Lang::Zh => format!("自动 · 第 {} 轮", rec.auto_round),
                    super::i18n::Lang::En => format!("auto · round {}", rec.auto_round),
                },
                theme::p().BLUE_TINT,
                theme::p().BLUE_INK,
            ));
        }
        match rec.status {
            RoomMessageStatus::Streaming => {
                who = who.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().BLUE_INK))
                        .child(live_dot())
                        .child(format!("{} {}", l.t("回复中", "replying"), format::elapsed_since(&rec.created_at))),
                )
            }
            RoomMessageStatus::Cancelled => who = who.child(tag(None, l.t("已停止", "Stopped"), theme::p().SEGMENT_BG, theme::p().MUTED)),
            RoomMessageStatus::Error => who = who.child(tag(None, l.t("出错", "Error"), theme::p().RED_TINT, theme::p().RED_INK)),
            _ => {}
        }
        if vendor.is_none() {
            // Your own messages: copy sits at the end of the name row, shown on hover.
            let copy_text = m.text().to_string();
            who = who.child(div().flex_1()).child(
                div()
                    .id("copy-own")
                    .size(px(22.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .opacity(0.)
                    .group_hover(group.clone(), |s| s.opacity(1.))
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .tooltip(tip(l.t("复制", "Copy")))
                    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone())))
                    .child(icon("copy", 13., theme::p().ICON)),
            );
        }

        let mut body = div().flex_1().min_w(px(0.)).flex().flex_col().child(who);

        // Activity: a live rolling line while replying, a collapsed step list afterwards.
        if vendor.is_some() {
            if active {
                body = body.child(activity_pill(m, l));
            } else if !rec.steps.is_empty() {
                let open = self.expanded_steps.contains(&id);
                body = body.child(
                    div()
                        .id("steps-toggle")
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .h(px(24.))
                        .px(px(6.))
                        .ml(px(-6.))
                        .rounded(px(theme::p().R_CONTROL))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().MUTED))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            if !wb.expanded_steps.remove(&id) {
                                wb.expanded_steps.insert(id);
                            }
                            wb.remeasure_msg(id);
                            cx.notify();
                        }))
                        .child(icon(if open { "chevron-down" } else { "chevron-right" }, 12., theme::p().FAINT))
                        .child(match l {
                            super::i18n::Lang::Zh => format!("查看过程 · {} 步", rec.steps.len()),
                            super::i18n::Lang::En => format!("Show steps · {}", rec.steps.len()),
                        }),
                );
                if open {
                    body = body.child(step_list(&rec.steps, l));
                }
            }
        }

        let text = m.text();
        let duplicate_error = rec.status == RoomMessageStatus::Error
            && !rec.error.trim().is_empty()
            && text.trim() == rec.error.trim();
        if !text.trim().is_empty() && !duplicate_error {
            // AI replies may use the serif reading face (Ivory); your own words stay in the UI face.
            let (face, size, lh) = if vendor.is_some() { theme::ai_body() } else { (theme::p().FONT_UI, 14., 23.) };
            body = body.child(
                div()
                    .mt(px(3.))
                    .font_family(face)
                    .text_size(px(size))
                    .line_height(px(lh))
                    .text_color(c(theme::p().TEXT))
                    .child(markdown::render(&m.blocks(), l)),
            );
        } else if !active && rec.status == RoomMessageStatus::Done && vendor.is_some() && rec.attachment.is_none() {
            body = body.child(div().mt(px(3.)).text_color(c(theme::p().FAINT)).child(l.t("（没有文字回复）", "(no text reply)")));
        }
        if rec.status == RoomMessageStatus::Error && !rec.error.trim().is_empty() {
            body = body.child(div().mt(px(6.)).child(callout(Tone::Danger, div().text_size(px(theme::p().TEXT_SM)).child(rec.error.clone()))));
        }
        if rec.attachment.is_some() {
            body = body.child(self.render_card(m, rv, cx));
        }
        if !active && vendor.is_some() {
            body = body.child(self.message_footer(m, rv, group.clone(), cx));
        }

        div()
            .id(("msg", id as usize))
            .group(group)
            .flex()
            .gap(px(12.))
            .py(px(10.))
            .child(face)
            .child(body)
            .into_any_element()
    }

    pub(crate) fn remeasure_msg(&self, msg_id: i64) {
        if let Some(rv) = self.room.as_ref() {
            if let Some(ix) = rv.index_of(msg_id) {
                rv.list.remeasure_items(ix + 1..ix + 2);
            }
        }
    }

    fn message_footer(&self, m: &ChatMsg, rv: &RoomView, group: SharedString, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let rec = &m.rec;
        let id = rec.msg_id;
        let mut row = div().flex().items_center().gap(px(6.)).mt(px(6.)).min_h(px(24.)).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT));
        let mut parts: Vec<String> = Vec::new();
        if rec.duration_sec > 0. {
            parts.push(format::took(rec.duration_sec, l));
        }
        if rec.output_tokens > 0 || rec.input_tokens > 0 || rec.cache_read_tokens > 0 {
            parts.push(format!("{} {}", l.t("输入", "in"), format::tokens(rec.input_tokens + rec.cache_read_tokens)));
            if let Some(r) = format::cache_ratio(rec.input_tokens, rec.cache_read_tokens) {
                parts.push(format!("{} {r}%", l.t("缓存", "cache")));
            }
            parts.push(format!("{} {}", l.t("输出", "out"), format::tokens(rec.output_tokens)));
        }
        if !parts.is_empty() {
            row = row.child(div().flex_none().child(parts.join(" · ")));
        }

        let can_retry = matches!(rec.status, RoomMessageStatus::Error | RoomMessageStatus::Cancelled)
            && !rv.room.archived
            && m.vendor().is_some();
        if can_retry {
            let retrying = self.busy.contains(&(id, "retry"));
            row = row.child(
                small_btn("retry-msg", false)
                    .tooltip(tip(l.t("原地重试这条回复（不会重复发出你的提问）", "Retry this reply in place (no duplicate user message)")))
                    .on_click(cx.listener(move |wb, _, _, cx| wb.retry_message(id, cx)))
                    .child(icon("refresh", 12., theme::p().ICON))
                    .child(if retrying { l.t("重试中…", "Retrying…") } else { l.t("重试", "Retry") }),
            );
            let err_lower = rec.error.to_ascii_lowercase();
            let claude_auth_err = m.vendor() == Some(Vendor::Claude)
                && (err_lower.contains("not logged in")
                    || err_lower.contains("not signed in")
                    || err_lower.contains("no_credential")
                    || err_lower.contains("authentication_failed")
                    || err_lower.contains("claude auth login")
                    || err_lower.contains("please run /login"));
            if claude_auth_err {
                row = row.child(
                    small_btn("signin-claude-msg", false)
                        .tooltip(tip(l.t("在内置终端运行 `claude auth login` 登录 Claude Code", "Run `claude auth login` in the built-in terminal")))
                        .on_click(cx.listener(|wb, _, window, cx| wb.open_claude_login(window, cx)))
                        .child(brand(Vendor::Claude, 13.))
                        .child(l.t("登录 Claude", "Sign in")),
                );
            }
        }

        let copy_text = m.text().to_string();
        let mut acts = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .opacity(0.)
            .group_hover(group, |s| s.opacity(1.))
            .child(
                small_btn("copy", true)
                    .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone())))
                    .child(icon("copy", 12., theme::p().ICON))
                    .child(l.t("复制", "Copy")),
            );
        // An isolated change card carries its own "ask X to review" button.
        let card_reviews = rec.attachment.as_ref().map(|a| a.kind == "code_change" && a.edit_mode == parley_core::RoomEditMode::Isolated).unwrap_or(false);
        if let (Some(author), false) = (m.vendor(), rv.room.archived) {
            for other in rv.enabled_members().into_iter().filter(|v| *v != author && !card_reviews) {
                let label = match l {
                    super::i18n::Lang::Zh => format!("让 {} 评一下", format::member_name(other)),
                    super::i18n::Lang::En => format!("Ask {} to review", format::member_name(other)),
                };
                acts = acts.child(
                    small_btn(("ask", other as usize), false)
                        .tooltip(tip(label))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.ask_member(id, other, false, cx)))
                        .child(brand(other, 13.))
                        .child(l.t("评一下", "Review")),
                );
            }
            let proposal = rec.attachment.is_none() && rec.status == RoomMessageStatus::Done && !m.text().trim().is_empty();
            if rv.is_bound() && proposal && rv.enabled_members().contains(&author) {
                let label = match l {
                    super::i18n::Lang::Zh => format!("让 {} 按这条方案改代码", format::member_name(author)),
                    super::i18n::Lang::En => format!("Ask {} to implement this (code edits allowed)", format::member_name(author)),
                };
                acts = acts.child(
                    small_btn("implement", false)
                        .tooltip(tip(label))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.ask_member(id, author, true, cx)))
                        .child(brand(author, 13.))
                        .child(l.t("按此实现", "Implement")),
                );
            }
        }
        row.child(acts)
    }

    // --- composer ---

    fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
        let bound = rv.is_bound();
        let archived = rv.room.archived;
        let sticky = rv.room.write_lock_sticky;
        let direct = rv.room.edit_mode == parley_core::RoomEditMode::Direct;
        let focused = self.composer.read(cx).is_focused(window);
        let text = self.composer.read(cx).text().to_string();
        let empty = text.trim().is_empty();
        let (targets, explicit) = self.composer_targets(cx);

        let to_label: SharedString = if targets.is_empty() {
            l.t("没有能回复的成员", "No member can reply").into()
        } else if !explicit {
            l.t("全部", "everyone").into()
        } else {
            let names: Vec<&str> = targets.iter().map(|v| format::member_name(*v)).collect();
            names.join(if l == super::i18n::Lang::Zh { "、" } else { ", " }).into()
        };
        let mut toolbar = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .pl(px(10.))
            .pr(px(8.))
            .pb(px(8.))
            .pt(px(2.))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .h(px(26.))
                    .pl(px(6.))
                    .pr(px(8.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(theme::p().HOVER))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(if targets.is_empty() { theme::p().RED_INK } else { theme::p().TEXT_2 }))
                    .child(l.t("发给", "To"))
                    .child(div().flex().gap(px(2.)).children(targets.iter().map(|v| brand(*v, 14.))))
                    .child(to_label),
            )
            .child(
                small_btn("composer-at", true)
                    .text_size(px(12.5))
                    .tooltip(tip(if bound { l.t("@ 成员或仓库里的文件", "@ a member or a repository file") } else { l.t("@ 某一位成员", "@ a member") }))
                    .on_click(cx.listener(|wb, _, window, cx| {
                        wb.composer.update(cx, |t, cx| {
                            let at = t.cursor();
                            t.replace_range(at..at, "@", cx);
                        });
                        let fh = wb.composer.focus_handle(cx);
                        window.focus(&fh, cx);
                    }))
                    .child(icon("at-sign", 14., theme::p().ICON))
                    .child(l.t("提及", "Mention")),
            );
        for (ix, f) in self.attach_files.iter().filter(|f| text.contains(f.as_str())).enumerate() {
            let name = f.rsplit('/').next().unwrap_or(f).to_string();
            toolbar = toolbar.child(
                super::components::chip()
                    .id(("attached", ix))
                    .tooltip(tip(f.clone()))
                    .child(icon("file", 12., theme::p().ICON))
                    .child(div().max_w(px(160.)).truncate().child(name)),
            );
        }
        toolbar = toolbar.child(vr());

        // One-shot write permission (sticky when the room's lock is on).
        let can_write = bound && !archived;
        let on = self.allow_write && can_write;
        let write_tip = if !bound {
            l.t("纯讨论群没有绑定仓库，不能改代码", "Discussion-only rooms have no repository to edit")
        } else if on && sticky {
            l.t("已锁定：每条消息都允许改代码，直到你关掉", "Locked: every message may edit code until you turn it off")
        } else if on {
            l.t("这一条消息允许改代码；发出后自动关掉", "This message may edit code; it switches off after sending")
        } else if direct {
            l.t("打开后，这一条消息可以直接改工作区（每轮都能撤回）", "When on, this message may edit the working tree (each turn can be reverted)")
        } else {
            l.t("打开后，这一条消息可以改代码（改动先放在独立分支）", "When on, this message may edit code (on a separate branch first)")
        };
        toolbar = toolbar.child(
            div()
                .id("allow-write")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(7.))
                .h(px(26.))
                .px(px(4.))
                .rounded(px(theme::p().R_CONTROL))
                .text_size(px(12.5))
                .text_color(c(if !can_write {
                    theme::p().DISABLED
                } else if on {
                    theme::p().AMBER_INK
                } else {
                    theme::p().TEXT_2
                }))
                .tooltip(tip(write_tip))
                .when(can_write, |d| {
                    d.cursor_pointer().on_click(cx.listener(move |wb, _, _, cx| {
                        let next = !wb.allow_write;
                        wb.allow_write = next;
                        if !next && sticky {
                            wb.patch_room(UpdateRoomRequest { write_lock_sticky: Some(false), ..Default::default() }, cx);
                        }
                        wb.refresh_repo_dirty(cx);
                        cx.notify();
                    }))
                })
                .child(switch(on, can_write))
                .child(l.t("允许改代码", "Allow code edits"))
                .when(on && !sticky, |d| d.child(div().text_color(c(theme::p().FAINT)).child(l.t("· 仅本条", "· this message"))))
                .when(on && sticky, |d| d.child(div().text_color(c(theme::p().FAINT)).child(l.t("· 已锁定", "· locked")))),
        );
        if can_write {
            toolbar = toolbar.child(
                div()
                    .id("write-lock")
                    .size(px(24.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .when(sticky, |d| d.bg(c(theme::p().AMBER_TINT)))
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .tooltip(tip(if sticky {
                        l.t("解除锁定：发出一条后自动回到只读", "Unlock: back to read-only after each message")
                    } else {
                        l.t("锁定：一直允许改代码，不自动关掉", "Lock: keep code edits on, don't switch off")
                    }))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.allow_write = !sticky;
                        wb.refresh_repo_dirty(cx);
                        wb.patch_room(UpdateRoomRequest { write_lock_sticky: Some(!sticky), ..Default::default() }, cx);
                    }))
                    .child(icon(if sticky { "lock" } else { "unlock" }, 13., if sticky { theme::p().AMBER_INK } else { theme::p().ICON })),
            );
        }
        // Dedicated slim status strip above the toolbar so warnings never get crushed by
        // target/file chips or the English "Allow code edits · this message" label.
        let trimmed = text.trim();
        let is_clear_cmd = trimmed.eq_ignore_ascii_case("/clear") || trimmed.to_ascii_lowercase().starts_with("/clear ");
        let dirty = self.repo_dirty.get(&rv.room.repo_path).copied().unwrap_or(0);
        let direct_multi = on && direct && targets.len() > 1 && !is_clear_cmd;
        let status_strip = if direct_multi {
            Some(
                div()
                    .id("direct-one-hint")
                    .mx(px(10.))
                    .mb(px(6.))
                    .px(px(9.))
                    .py(px(5.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(theme::p().RED_TINT))
                    .border_1()
                    .border_color(c(theme::p().RED_LINE))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().RED_INK))
                    .tooltip(tip(l.t(
                        "直接改模式共用一个工作区，几位成员会在彼此的改动上依次再实现一遍。想让几家各写一版，把群切到「隔离分支」。",
                        "Direct edit shares one working tree; several members would re-implement on top of each other. Switch the room to isolated branches to let several try.",
                    )))
                    .child(icon("alert", 12., theme::p().RED_INK))
                    .child(div().flex_1().min_w(px(0.)).child(l.t("直接改时只能 @ 一位成员", "Direct edit: @ one member"))),
            )
        } else if on && !direct && dirty > 0 {
            Some(
                div()
                    .id("dirty-hint")
                    .mx(px(10.))
                    .mb(px(6.))
                    .px(px(9.))
                    .py(px(5.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(theme::p().AMBER_TINT))
                    .border_1()
                    .border_color(c(theme::p().AMBER_LINE))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().AMBER_INK))
                    .tooltip(tip(l.t(
                        "改代码的这一轮在独立分支上进行，分支是从已提交的代码切出来的，看不到你还没提交的改动。需要的话先提交，或者换成「直接改」。",
                        "Edits run on a separate branch cut from committed code, so they cannot see your uncommitted changes. Commit first if they matter, or switch the room to direct edit.",
                    )))
                    .child(icon("alert", 12., theme::p().AMBER_INK))
                    .child(div().flex_1().min_w(px(0.)).child(match l {
                        super::i18n::Lang::Zh => format!("有 {dirty} 个未提交改动，这一轮看不到"),
                        super::i18n::Lang::En if dirty == 1 => "1 uncommitted change won't be visible".to_string(),
                        super::i18n::Lang::En => format!("{dirty} uncommitted changes won't be visible"),
                    })),
            )
        } else {
            None
        };
        let can_send = !empty && !archived && (is_clear_cmd || (!targets.is_empty() && !direct_multi));
        toolbar = toolbar
            .child(div().flex_1())
            .child(div().flex().flex_none().items_center().gap(px(4.)).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(kbd("Ctrl")).child(kbd("Enter")).child(l.t("发送", "send")))
            .child(
                div()
                    .id("send")
                    .ml(px(4.))
                    .size(px(30.))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(if can_send { theme::p().SEND } else { theme::p().SWITCH_OFF }))
                    .when(can_send, |d| d.cursor_pointer().hover(|s| s.bg(c(theme::p().SEND_HOVER))).on_click(cx.listener(|wb, _, _, cx| wb.send(cx))))
                    .child(icon("send", 15., theme::p().ON_INK)),
            );

        let shadow = if focused {
            theme::focus_ring()
        } else {
            vec![BoxShadow {
                color: theme::shade(0.05),
                offset: point(px(0.), px(2.)),
                blur_radius: px(8.),
                spread_radius: px(0.),
                inset: false,
            }]
        };
        let input_box = div()
            .relative()
            .w_full()
            .max_w(px(COL))
            .rounded(px(theme::p().R_COMPOSER))
            .border_1()
            .border_color(c(if focused { theme::p().FOCUS_BORDER } else { theme::p().BORDER_CONTROL }))
            .bg(c(theme::p().CARD_BG))
            .shadow(shadow)
            .child(
                div()
                    .id("composer-text")
                    .px(px(14.))
                    .pt(px(11.))
                    .pb(px(4.))
                    .cursor_text()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|wb, _, window, cx| {
                            let fh = wb.composer.focus_handle(cx);
                            window.focus(&fh, cx);
                        }),
                    )
                    .child(self.composer.clone()),
            )
            .when_some(status_strip, |d, strip| d.child(strip))
            .child(toolbar)
            .when_some(self.render_mention_popover(cx), |d, p| d.child(p));

        div().flex_none().w_full().flex().justify_center().px(px(24.)).pt(px(4.)).pb(px(16.)).child(input_box)
    }

    fn render_mention_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let m = self.mention.as_ref()?;
        let has_member = m.items.iter().any(|i| matches!(i, Completion::Member(_)));
        let mut card = div()
            .w(px(340.))
            .p(px(5.))
            .rounded(px(theme::p().R_CARD + 2.))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(1.));
        if has_member {
            card = card.child(div().px(px(8.)).py(px(4.)).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(l.t("提到成员 · 只让被 @ 的人回复", "Mention · only those you @ reply")));
        }
        let mut files_header = false;
        for (ix, item) in m.items.iter().enumerate() {
            if matches!(item, Completion::File(_)) && !files_header {
                files_header = true;
                card = card.child(
                    div()
                        .px(px(8.))
                        .pt(px(if has_member { 6. } else { 4. }))
                        .pb(px(4.))
                        .when(has_member, |d| d.mt(px(3.)).border_t_1().border_color(c(theme::p().BORDER)))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().FAINT))
                        .child(l.t("引用仓库里的文件", "Reference a repository file")),
                );
            }
            let on = ix == m.sel;
            let row = div()
                .id(("mention", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(32.))
                .px(px(8.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .when(on, |d| d.bg(c(theme::p().SELECTED)))
                .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                .on_click(cx.listener(move |wb, _, window, cx| {
                    wb.accept_mention(ix, cx);
                    let fh = wb.composer.focus_handle(cx);
                    window.focus(&fh, cx);
                }));
            let row = match item {
                Completion::Member(v) => row
                    .child(div().w(px(20.)).flex().justify_center().child(brand(*v, 17.)))
                    .child(div().flex_1().child(format::member_name(*v)))
                    .child(div().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(match v {
                        Vendor::Claude => "@claude",
                        Vendor::Codex => "@codex",
                        Vendor::Agy => "@agy",
                    })),
                Completion::File(path) => {
                    let name = path.rsplit('/').next().unwrap_or(path).to_string();
                    let dir = path.strip_suffix(&name).unwrap_or("").trim_end_matches('/').to_string();
                    row.child(div().w(px(20.)).flex().justify_center().child(icon("file", 14., theme::p().ICON)))
                        .child(div().flex_none().max_w(px(150.)).truncate().child(name))
                        .child(div().flex_1().min_w(px(0.)).truncate().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(dir))
                }
            };
            card = card.child(row);
        }
        card = card.child(
            div()
                .mt(px(3.))
                .px(px(8.))
                .pt(px(6.))
                .pb(px(2.))
                .border_t_1()
                .border_color(c(theme::p().BORDER))
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().FAINT))
                .child(l.t("↑↓ 选择 · Enter 或 Tab 确认 · 不写 @ 就是全部成员一起回复", "↑↓ choose · Enter or Tab to pick · no @ means everyone replies")),
        );
        Some(
            div()
                .id("mention-pop")
                .absolute()
                .left(px(10.))
                .bottom(relative(1.))
                .pb(px(6.))
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }

    // --- drawers ---

    fn render_diff_drawer(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let Some((msg_id, file, ready)) = self.drawer.as_ref().map(|d| (d.msg_id, d.file, d.diff.ready().cloned())) else {
            return div().into_any_element();
        };
        if self.room.is_none() {
            return div().into_any_element();
        }
        let body = match &ready {
            Some(diff) => self.render_diff_body(diff, file, cx).into_any_element(),
            None => match self.drawer.as_ref().map(|d| &d.diff) {
                Some(Load::Failed(e)) => div().p(px(20.)).text_color(c(theme::p().RED_INK)).child(e.clone()).into_any_element(),
                _ => div().p(px(20.)).text_color(c(theme::p().MUTED)).child(l.t("正在读取改动…", "Reading the change…")).into_any_element(),
            },
        };
        let Some(rv) = self.room.as_ref() else {
            return div().into_any_element();
        };
        let m = rv.index_of(msg_id).map(|i| &rv.msgs[i]);
        let vendor = m.and_then(|m| m.vendor());
        let att = m.and_then(|m| m.rec.attachment.clone()).unwrap_or_default();

        let title: SharedString = if att.kind == "safety_blocked" {
            l.t("被安全扫描拦下的补丁", "Patch held by the safety scan").into()
        } else {
            match (l, vendor) {
                (super::i18n::Lang::Zh, Some(v)) => format!("{} 的改动", format::member_name(v)).into(),
                (super::i18n::Lang::En, Some(v)) => format!("{}'s change", format::member_name(v)).into(),
                _ => l.t("改动", "Change").into(),
            }
        };
        let mut head = div()
            .h(px(52.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.))
            .pl(px(20.))
            .pr(px(10.))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .when_some(vendor, |d, v| d.child(brand(v, 18.)))
            .child(div().flex_none().font_family(theme::p().FONT_DISPLAY).text_size(px(theme::p().TITLE_SIZE.max(15.))).font_weight(FontWeight::SEMIBOLD).child(title));
        if !att.branch_name.is_empty() {
            head = head
                .child(super::components::code(att.branch_name.clone()))
                .when(!att.base_branch.is_empty(), |d| d.child(div().flex_none().text_color(c(theme::p().FAINT)).child(format!("→ {}", att.base_branch))));
        }
        head = head.child(div().flex_1());
        if let Some(diff) = &ready {
            head = head
                .child(div().flex_none().text_color(c(theme::p().MUTED)).text_size(px(theme::p().TEXT_SM)).child(match l {
                    super::i18n::Lang::Zh => format!("{} 个文件", diff.total_files),
                    super::i18n::Lang::En if diff.total_files == 1 => "1 file".to_string(),
                    super::i18n::Lang::En => format!("{} files", diff.total_files),
                }))
                .child(div().flex_none().text_color(c(theme::p().DIFF_ADD_FG)).child(format!("+{}", diff.total_additions)))
                .child(div().flex_none().text_color(c(theme::p().DIFF_DEL_FG)).child(format!("−{}", diff.total_deletions)));
        }
        head = head.child(
            icon_button("diff-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
                wb.drawer = None;
                cx.notify();
            })),
        );

        let foot = m.and_then(|m| self.card_actions(m, rv, true, cx));

        div()
            .id("diff-drawer")
            .occlude()
            .absolute()
            .top(px(52.))
            .right_0()
            .bottom_0()
            .w(px(760.))
            .max_w(relative(0.94))
            .flex()
            .flex_col()
            .bg(c(theme::p().BG))
            .border_l_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow(vec![BoxShadow {
                color: theme::shade(0.10),
                offset: point(px(-16.), px(0.)),
                blur_radius: px(40.),
                spread_radius: px(0.),
                inset: false,
            }])
            .child(head)
            .child(div().flex_1().min_h(px(0.)).flex().child(body))
            .when_some(foot, |d, f| d.child(div().flex_none().border_t_1().border_color(c(theme::p().BORDER)).px(px(16.)).py(px(10.)).child(f)))
            .with_spring(
                SharedString::from(format!("diff-drawer-{msg_id}")),
                SpringAnimation::new(SpringConfig::new(420.0, 38.0, 1.0)).to(0.0f32).from(48.0f32),
                |el, v: f32| el.mr(px(-v)),
            )
            .into_any_element()
    }

    fn render_terminal_drawer(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let repo = self.room.as_ref().filter(|r| r.is_bound()).map(|r| (r.room.repo_path.clone(), format::repo_name(&r.room.repo_path)));
        let mut bar = div()
            .h(px(40.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(16.))
            .pr(px(8.))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .child(icon("term", 14., theme::p().ICON))
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(l.t("终端", "Terminal")))
            .child(div().w(px(6.)));
        if let Some((path, name)) = repo {
            let label = format!("{} · {name}", l.t("仓库", "repo"));
            bar = bar.child(
                small_btn("term-repo", false)
                    .tooltip(tip(path.clone()))
                    .on_click(cx.listener(move |wb, _, window, cx| {
                        let (p, lb) = (path.clone(), label.clone());
                        wb.terminals.update(cx, |t, cx| t.open_shell(p.into(), lb, window, cx));
                    }))
                    .child(icon("plus", 12., theme::p().ICON))
                    .child(format!("{} {name}", l.t("在仓库里开", "Open in"))),
            );
        }
        bar = bar
            .child(
                small_btn("term-login", false)
                    .tooltip(tip(l.t("在内置终端运行 `claude auth login` 登录 Claude Code", "Run `claude auth login` in the built-in terminal")))
                    .on_click(cx.listener(|wb, _, window, cx| wb.open_claude_login(window, cx)))
                    .child(brand(Vendor::Claude, 13.))
                    .child(l.t("Claude 登录", "Claude sign-in")),
            )
            .child(div().flex_1())
            .child(
                icon_button("term-close", "x", false)
                    .tooltip(tip(l.t("收起终端（Ctrl+`）", "Hide terminal (Ctrl+`)")))
                    .on_click(cx.listener(|wb, _, _, cx| {
                        wb.terminal_open = false;
                        cx.notify();
                    })),
            );
        div()
            .h(px(320.))
            .flex_none()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .bg(c(theme::p().BG))
            .child(bar)
            .child(div().flex_1().min_h(px(0.)).px(px(14.)).pt(px(8.)).pb(px(10.)).flex().flex_col().child(self.terminals.clone()))
    }
}

fn vr() -> Div {
    div().w(px(1.)).h(px(18.)).flex_none().mx(px(2.)).bg(c(theme::p().BORDER))
}

fn activity_pill(m: &ChatMsg, l: super::i18n::Lang) -> impl IntoElement {
    let rec = &m.rec;
    let n = rec.steps.len();
    let (glyph_name, label, detail): (&'static str, SharedString, Option<String>) = match rec.steps.last() {
        None if rec.status == RoomMessageStatus::Queued => ("queued", l.t("排队中", "Queued").into(), None),
        None => ("running", l.t("思考中…", "Thinking…").into(), None),
        Some(s) => match s.kind.as_str() {
            "thinking" => ("running", l.t("思考中", "Thinking").into(), Some(format::one_line(&s.detail, 80)).filter(|d| !d.is_empty())),
            "command" => ("running", l.t("运行", "Run").into(), Some(format::one_line(&s.label, 80))),
            "tool" => ("running", s.label.clone().into(), Some(format::one_line(&s.detail, 80)).filter(|d| !d.is_empty())),
            _ => ("running", format::one_line(&s.label, 60).into(), None),
        },
    };
    let mono = matches!(rec.steps.last().map(|s| s.kind.as_str()), Some("command") | Some("tool"));
    div()
        .flex()
        .items_center()
        .gap(px(8.))
        .h(px(28.))
        .mt(px(6.))
        .mb(px(2.))
        .px(px(10.))
        .max_w_full()
        .self_start()
        .rounded(px(theme::p().R_CONTROL))
        .border_1()
        .border_color(c(theme::p().BORDER_CHIP))
        .bg(c(theme::p().SUBTLE))
        .text_size(px(12.5))
        .text_color(c(theme::p().TEXT_2))
        .child(glyph(glyph_name, 14.))
        .child(div().flex_none().child(label))
        .when_some(detail, |d, text| {
            d.child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(c(theme::p().MUTED))
                    .when(mono, |d| d.font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)))
                    .child(text),
            )
        })
        .when(n > 0, |d| {
            d.child(div().flex_none().text_color(c(theme::p().FAINT)).child(match l {
                super::i18n::Lang::Zh => format!("· 第 {n} 步"),
                super::i18n::Lang::En => format!("· step {n}"),
            }))
        })
}

fn step_list(steps: &[RoomStepRecord], l: super::i18n::Lang) -> impl IntoElement {
    let mut col = div()
        .mt(px(2.))
        .mb(px(6.))
        .py(px(4.))
        .rounded(px(theme::p().R_CARD))
        .border_1()
        .border_color(c(theme::p().BORDER_CHIP))
        .bg(c(theme::p().SUBTLE))
        .flex()
        .flex_col()
        .text_size(px(theme::p().TEXT_SM));
    let skip = steps.len().saturating_sub(80);
    if skip > 0 {
        col = col.child(div().px(px(12.)).py(px(3.)).text_color(c(theme::p().FAINT)).child(match l {
            super::i18n::Lang::Zh => format!("前面还有 {skip} 步"),
            super::i18n::Lang::En => format!("{skip} earlier steps"),
        }));
    }
    for s in steps.iter().skip(skip) {
        let label = match s.kind.as_str() {
            "thinking" if s.label.eq_ignore_ascii_case("thinking") || s.label.eq_ignore_ascii_case("reasoning") => l.t("思考", "Thinking").to_string(),
            _ => format::one_line(&s.label, 80),
        };
        let mono = matches!(s.kind.as_str(), "command" | "tool");
        col = col.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(12.))
                .py(px(3.))
                .min_w(px(0.))
                .child(icon(step_icon(&s.kind), 13., theme::p().ICON))
                .child(div().flex_none().max_w(px(260.)).truncate().text_color(c(theme::p().TEXT_2)).when(mono && s.kind == "command", |d| d.font_family(theme::p().FONT_MONO)).child(label))
                .when(!s.detail.trim().is_empty() && s.kind != "command", |d| {
                    d.child(div().flex_1().min_w(px(0.)).truncate().text_color(c(theme::p().FAINT)).when(mono, |d| d.font_family(theme::p().FONT_MONO)).child(format::one_line(&s.detail, 160)))
                }),
        );
    }
    col
}

pub(crate) fn slot_busy_key(room_id: &str, vendor: Vendor) -> String {
    format!("{room_id}:slot:{}", vendor.as_str())
}

pub(crate) fn abort_op_busy_key(room_id: &str) -> String {
    format!("{room_id}:main_git_op")
}

pub(crate) fn workspace_health_needs_banner(health: &RoomWorkspaceHealth) -> bool {
    health.paused_git_op.is_some() || !health.broken_slots.is_empty()
}

fn paused_git_op_zh(kind: &str) -> &str {
    match kind {
        "merge" => "合并",
        "rebase" => "变基",
        "cherry-pick" => "拣选",
        "revert" => "还原",
        other if !other.is_empty() => other,
        _ => "Git",
    }
}

fn paused_git_op_banner_text(op: &PausedGitOp, l: Lang) -> String {
    let kind = op.kind.trim();
    match l {
        Lang::Zh => match kind {
            "merge" => "主仓库存在未完成的合并（merge），建议先中止或手动解决冲突。".to_string(),
            "rebase" => "主仓库存在未完成的变基（rebase），建议先中止或手动解决冲突。".to_string(),
            "cherry-pick" => "主仓库存在未完成的拣选（cherry-pick），建议先中止或手动解决冲突。".to_string(),
            "revert" => "主仓库存在未完成的还原（revert），建议先中止或手动解决冲突。".to_string(),
            other if !other.is_empty() => {
                format!("主仓库存在未完成的 Git 操作（{other}），建议先中止或手动解决冲突。")
            }
            _ => "主仓库存在未完成的 Git 操作，建议先中止或手动解决冲突。".to_string(),
        },
        Lang::En => {
            let label = if kind.is_empty() { "git operation" } else { kind };
            format!("Main repository has an unfinished {label}; abort or resolve it before continuing.")
        }
    }
}

fn abort_op_button_label(kind: &str, l: Lang) -> String {
    match l {
        Lang::Zh => "中止操作".to_string(),
        Lang::En => {
            let kind = kind.trim();
            if kind.is_empty() {
                "Abort operation".to_string()
            } else {
                format!("Abort {kind}")
            }
        }
    }
}

fn broken_slot_summary(slot: &BrokenSlotInfo, l: Lang) -> String {
    let mut parts: Vec<String> = Vec::new();
    if slot.quarantined {
        parts.push(l.t("已隔离", "quarantined").to_string());
    }
    if let Some(op) = slot.paused_op.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(match l {
            Lang::Zh => format!("未完成的{}", paused_git_op_zh(op)),
            Lang::En => format!("paused {op}"),
        });
    }
    if !slot.dirty_files.is_empty() {
        let n = slot.dirty_files.len();
        parts.push(match l {
            Lang::Zh => format!("{n} 个未清理改动"),
            Lang::En if n == 1 => "1 dirty file".to_string(),
            Lang::En => format!("{n} dirty files"),
        });
    }
    if parts.is_empty() {
        if !slot.reason.trim().is_empty() {
            parts.push(format::one_line(&slot.reason, 80));
        } else {
            parts.push(l.t("工作槽位需要清理", "workspace slot needs reset").to_string());
        }
    }
    match l {
        Lang::Zh => format!("{} 工作槽位：{}", format::member_name(slot.vendor), parts.join(" · ")),
        Lang::En => format!("{} slot: {}", format::member_name(slot.vendor), parts.join(" · ")),
    }
}

fn broken_slot_tooltip(slot: &BrokenSlotInfo, l: Lang) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    if !slot.reason.trim().is_empty() {
        lines.push(slot.reason.trim().to_string());
    }
    if !slot.dirty_files.is_empty() {
        let shown: Vec<&str> = slot.dirty_files.iter().take(5).map(String::as_str).collect();
        let more = slot.dirty_files.len().saturating_sub(shown.len());
        let list = if more > 0 {
            match l {
                Lang::Zh => format!("{} 等共 {} 个文件", shown.join(", "), slot.dirty_files.len()),
                Lang::En => format!("{} (+{more} more)", shown.join(", ")),
            }
        } else {
            shown.join(", ")
        };
        lines.push(list);
    }
    if !slot.worktree_path.trim().is_empty() {
        lines.push(slot.worktree_path.trim().to_string());
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn extract_patch_filename(path: Option<&str>) -> Option<&str> {
    path.map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|p| p.rsplit(['/', '\\']).next())
        .filter(|s| !s.is_empty())
}

pub(crate) fn format_slot_recovery_toast(result: &SlotRecoveryResult, l: Lang) -> String {
    let name = format::member_name(result.vendor);
    match extract_patch_filename(result.saved_patch_path.as_deref()) {
        Some(file) => match l {
            Lang::Zh => format!("已重置 {name} 工作槽位，改动已备份为 {file}"),
            Lang::En => format!("Reset {name} slot; saved backup patch {file}"),
        },
        None => match l {
            Lang::Zh => format!("已重置并恢复 {name} 工作槽位。"),
            Lang::En => format!("Reset and recovered {name} workspace slot."),
        },
    }
}

pub(crate) fn format_abort_git_op_toast(op_kind: &str, l: Lang) -> String {
    let kind = op_kind.trim();
    match l {
        Lang::Zh => format!("已中止主仓库未完成的{}操作。", paused_git_op_zh(kind)),
        Lang::En => {
            let label = if kind.is_empty() { "git operation" } else { kind };
            format!("Aborted paused {label} in the main repository.")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_health_banner_visibility() {
        let clean = RoomWorkspaceHealth {
            room_id: "r1".into(),
            repo_path: "D:/repo".into(),
            paused_git_op: None,
            broken_slots: vec![],
        };
        assert!(!workspace_health_needs_banner(&clean));

        let with_op = RoomWorkspaceHealth {
            paused_git_op: Some(PausedGitOp {
                kind: "merge".into(),
                detail: "MERGE_HEAD".into(),
            }),
            ..clean.clone()
        };
        assert!(workspace_health_needs_banner(&with_op));

        let with_slot = RoomWorkspaceHealth {
            broken_slots: vec![BrokenSlotInfo {
                vendor: Vendor::Claude,
                worktree_path: "D:/wt/claude".into(),
                quarantined: true,
                dirty_files: vec![],
                paused_op: None,
                reason: "leftover".into(),
            }],
            ..clean
        };
        assert!(workspace_health_needs_banner(&with_slot));
    }

    #[test]
    fn paused_op_banner_and_button_labels_bilingual() {
        for (kind, zh_word) in [
            ("merge", "合并"),
            ("rebase", "变基"),
            ("cherry-pick", "拣选"),
            ("revert", "还原"),
        ] {
            let op = PausedGitOp {
                kind: kind.into(),
                detail: String::new(),
            };
            assert!(paused_git_op_banner_text(&op, Lang::Zh).contains(zh_word));
            assert!(paused_git_op_banner_text(&op, Lang::En).contains(kind));
            assert_eq!(abort_op_button_label(kind, Lang::Zh), "中止操作");
            assert_eq!(abort_op_button_label(kind, Lang::En), format!("Abort {kind}"));
            assert!(format_abort_git_op_toast(kind, Lang::Zh).contains(zh_word));
            assert!(format_abort_git_op_toast(kind, Lang::En).contains(kind));
        }
    }

    #[test]
    fn broken_slot_summary_handles_combinations_and_fallbacks() {
        let combo = BrokenSlotInfo {
            vendor: Vendor::Codex,
            worktree_path: "D:/wt/codex".into(),
            quarantined: true,
            dirty_files: vec!["src/a.rs".into(), "src/b.rs".into()],
            paused_op: Some("rebase".into()),
            reason: "rebase conflict".into(),
        };
        let zh = broken_slot_summary(&combo, Lang::Zh);
        assert!(zh.contains("Codex"));
        assert!(zh.contains("已隔离"));
        assert!(zh.contains("未完成的变基"));
        assert!(zh.contains("2 个未清理改动"));

        let en = broken_slot_summary(&combo, Lang::En);
        assert!(en.contains("Codex"));
        assert!(en.contains("quarantined"));
        assert!(en.contains("paused rebase"));
        assert!(en.contains("2 dirty files"));

        let single_dirty = BrokenSlotInfo {
            vendor: Vendor::Agy,
            worktree_path: String::new(),
            quarantined: false,
            dirty_files: vec!["README.md".into()],
            paused_op: None,
            reason: String::new(),
        };
        assert!(broken_slot_summary(&single_dirty, Lang::En).contains("1 dirty file"));

        let reason_only = BrokenSlotInfo {
            vendor: Vendor::Claude,
            worktree_path: String::new(),
            quarantined: false,
            dirty_files: vec![],
            paused_op: None,
            reason: "corrupted HEAD".into(),
        };
        assert!(broken_slot_summary(&reason_only, Lang::En).contains("corrupted HEAD"));
    }

    #[test]
    fn slot_recovery_toast_includes_patch_filename_when_present() {
        let with_patch = SlotRecoveryResult {
            room_id: "r1".into(),
            vendor: Vendor::Claude,
            worktree_path: "D:/wt/claude".into(),
            saved_patch_path: Some(r"C:\Users\u\.parley\data\recovery\repo_claude_12345.patch".into()),
            cleared_quarantine: true,
            aborted_op: None,
            message: "ok".into(),
        };
        assert!(format_slot_recovery_toast(&with_patch, Lang::Zh).contains("repo_claude_12345.patch"));
        assert!(format_slot_recovery_toast(&with_patch, Lang::En).contains("repo_claude_12345.patch"));

        let without_patch = SlotRecoveryResult {
            saved_patch_path: None,
            ..with_patch
        };
        assert!(!format_slot_recovery_toast(&without_patch, Lang::Zh).contains(".patch"));
        assert!(!format_slot_recovery_toast(&without_patch, Lang::En).contains(".patch"));
    }

    #[test]
    fn health_busy_keys_are_room_scoped() {
        assert_ne!(
            slot_busy_key("room-a", Vendor::Claude),
            slot_busy_key("room-b", Vendor::Claude)
        );
        assert_ne!(
            slot_busy_key("room-a", Vendor::Claude),
            slot_busy_key("room-a", Vendor::Codex)
        );
        assert_ne!(abort_op_busy_key("room-a"), abort_op_busy_key("room-b"));
    }
}
