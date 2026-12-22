//! The composer, shared by an open room and the home screen: one box with the text and stop / send,
//! and a line of plain words under it for collaboration mode, members & models, and attachments.
//! On the home screen mode and members are part of the sentence above the box instead.

use gpui::{
    deferred, div, prelude::*, px, relative, AnyElement, Context, Div, Focusable,
    FontWeight, MouseButton, SharedString, Stateful, Window,
};
use parley_core::{RoomCollabMode, Vendor, MAX_IMAGES_PER_MESSAGE};

use super::chat::{
    composer_action_mode, composer_hint_tooltip, composer_short_model_label, member_context_warn_at,
    small_btn, ComposerActionMode, COL,
};
use super::components::{brand, icon, switch, tip};
use super::format;
use super::motion::{self, Morph, Source};
use super::i18n::Lang;
use super::room_modal::default_effort_hint;
use super::theme::{self, c};
use super::Workbench;

/// Popups that open from the composer (or the home project row); one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComposerMenu {
    Plus,
    Members,
    Project,
    /// The quota card over the sidebar's foot.
    Quota,
}

/// One row of a small popup menu.
pub(crate) fn menu_row(id: &'static str, icon_name: &'static str, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(9.))
        .h(px(32.))
        .px(px(8.))
        .rounded(px(theme::p().R_CONTROL))
        .cursor_pointer()
        .hover(|s| s.bg(c(theme::p().HOVER)))
        .child(icon(icon_name, 14., theme::p().ICON))
        .child(div().flex_1().min_w(px(0.)).truncate().child(label.into()))
}

/// A popup card without ground, border and shadow: `Morph` draws those.
pub(crate) fn bare(card: Stateful<Div>) -> Stateful<Div> {
    card.bg(gpui::transparent_black()).border_color(gpui::transparent_black()).shadow(Vec::new())
}

/// Plain-text control of the line under the box.
fn row_btn(id: &'static str, open: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(26.))
        .text_size(px(theme::p().TEXT_SM))
        .text_color(c(if open { theme::p().TEXT } else { theme::p().MUTED }))
        .cursor_pointer()
        .hover(|s| s.text_color(c(theme::p().TEXT)))
}

impl Workbench {
    /// Open or close one of the composer popups. A click on the trigger that just dismissed the
    /// popup (mouse-down outside) must not open it again.
    pub(crate) fn toggle_menu(&mut self, kind: ComposerMenu, cx: &mut Context<Self>) {
        if let Some((prev, at)) = self.menu_dismissed.take() {
            if prev == kind && at.elapsed() < std::time::Duration::from_millis(300) {
                return;
            }
        }
        let open = self.menu != Some(kind);
        self.clear_transient_popovers();
        self.room_menu = None;
        self.menu = open.then_some(kind);
        cx.notify();
    }

    /// Card for a composer popup; closes on a click outside.
    pub(crate) fn menu_card(&self, id: &'static str, width: f32, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(id)
            .occlude()
            .w(px(width))
            .p(px(5.))
            .rounded(px(theme::p().R_CARD + 2.))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(1.))
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                if let Some(kind) = wb.menu.take() {
                    wb.menu_dismissed = Some((kind, std::time::Instant::now()));
                    cx.notify();
                }
            }))
    }

    /// Place a popup on its (relative) trigger: above it in a room, below it on the home screen.
    /// It flows out of the trigger's corner, so the card's own ground is handed to `Morph`.
    /// Deferred so it paints over whatever follows.
    pub(crate) fn pop_place(&self, id: &'static str, card: Stateful<Div>) -> AnyElement {
        let up = self.room.is_some();
        deferred(
            div()
                .absolute()
                .left_0()
                .when(up, |d| d.bottom(relative(1.)).pb(px(6.)))
                .when(!up, |d| d.top(relative(1.)).pt(px(6.)))
                .child(Morph::new(id, if up { Source::BottomLeft } else { Source::TopLeft }, bare(card))),
        )
        .with_priority(1)
        .into_any_element()
    }

    /// Insert `@` at the caret, or `/` at the start of the text (skills only complete there).
    fn insert_trigger(&mut self, trigger: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        self.menu = None;
        self.composer.update(cx, |t, cx| {
            let at = if trigger == "/" { 0 } else { t.cursor() };
            t.replace_range(at..at, trigger, cx);
        });
        let fh = self.composer.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    fn render_plus_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.menu != Some(ComposerMenu::Plus) {
            return None;
        }
        let l = self.lang;
        let n = self.current_draft_images().len();
        let full = n >= MAX_IMAGES_PER_MESSAGE;
        let bound = match self.room.as_ref() {
            Some(rv) => rv.is_bound(),
            None => self.home_repo.is_some(),
        };
        let hint = |text: String| {
            div()
                .flex_none()
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().FAINT))
                .child(text)
        };
        let card = self
            .menu_card("plus-menu", 268., cx)
            .child(
                menu_row("plus-image", "image", l.t("添加图片", "Add images"))
                    .when(full, |d| d.opacity(0.45).cursor_default())
                    .when(!full, |d| {
                        d.on_click(cx.listener(|wb, _, _, cx| {
                            wb.menu = None;
                            wb.pick_draft_images(cx);
                            cx.notify();
                        }))
                    })
                    .child(hint(if n > 0 {
                        format!("{n}/{MAX_IMAGES_PER_MESSAGE}")
                    } else {
                        l.t("可粘贴、拖入", "or paste / drop").to_string()
                    })),
            )
            .child(
                menu_row(
                    "plus-mention",
                    "at-sign",
                    if bound { l.t("成员或项目文件", "Member or project file") } else { l.t("提及成员", "Mention a member") },
                )
                .on_click(cx.listener(|wb, _, window, cx| wb.insert_trigger("@", window, cx)))
                .child(hint("@".into())),
            )
            .child(
                menu_row("plus-skill", "package", l.t("技能与命令", "Skills & commands"))
                    .on_click(cx.listener(|wb, _, window, cx| wb.insert_trigger("/", window, cx)))
                    .child(hint("/".into())),
            );
        Some(self.pop_place("plus-in", card))
    }

    /// Members & models: who is in, which model, how full the context is. In a room a row opens
    /// that member's model / effort / session card; on the home screen rows only pick members.
    pub(crate) fn render_members_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.menu != Some(ComposerMenu::Members) {
            return None;
        }
        let l = self.lang;
        let cfg = Self::engine(cx).config_snapshot();
        let home_members = self.home_member_list();
        let mut card = self.menu_card("members-menu", 344., cx).child(
            div()
                .px(px(8.))
                .py(px(4.))
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().FAINT))
                .child(if self.room.is_some() {
                    l.t("成员与模型 · 点一行改模型、强度或压缩会话", "Members & models · click a row for model, effort, session")
                } else {
                    l.t("谁来参加 · 开始后可再改模型", "Who joins · models can be changed once started")
                }),
        );
        for v in Vendor::ALL {
            let member = self.room.as_ref().and_then(|rv| rv.member(v));
            let in_room = self.room.is_some();
            if in_room && member.is_none() {
                continue;
            }
            let enabled = member.map(|m| m.enabled).unwrap_or_else(|| home_members.contains(&v));
            let cat = self.model_catalog_for(v);
            let (model, effort) = match (cat, member) {
                (Some(cat), Some(m)) => parley_core::split_saved_model_effort(cat, &m.model, &m.effort),
                (None, Some(m)) => (m.model.trim().to_string(), m.effort.trim().to_string()),
                _ => (String::new(), String::new()),
            };
            let short = composer_short_model_label(cat, &model, l);
            let effort = if effort.is_empty() { default_effort_hint(cat, &model).unwrap_or_default() } else { effort };
            let sub = if effort.is_empty() { short } else { format!("{short} · {effort}") };
            let tokens = member.map(|m| m.last_turn_context_tokens).unwrap_or(0);
            let warn_at = member_context_warn_at(v, &model, cat, &cfg);
            let high = warn_at > 0 && tokens >= warn_at;
            card = card.child(
                div()
                    .id(("members-row", v as usize))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .on_click(cx.listener(move |wb, _, window, cx| {
                        if wb.room.is_some() {
                            wb.menu = None;
                            wb.open_member_card(v, window, cx);
                        } else {
                            wb.toggle_home_member(v, cx);
                        }
                    }))
                    .child(brand(v, 18.).when(!enabled, |d| d.opacity(0.4)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(if enabled { theme::p().TEXT } else { theme::p().MUTED }))
                                    .child(format::member_name(v)),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().MUTED))
                                    .child(sub),
                            ),
                    )
                    .when(tokens > 0 && warn_at > 0, |d| {
                        let ratio = (tokens as f32 / warn_at as f32).clamp(0.04, 1.);
                        d.child(
                            div()
                                .id(("members-ctx", v as usize))
                                .flex_none()
                                .w(px(52.))
                                .flex()
                                .flex_col()
                                .items_end()
                                .gap(px(3.))
                                .tooltip(tip(match l {
                                    Lang::Zh => format!("上下文 {}，到 {} 建议压缩", format::tokens(tokens as i64), format::tokens(warn_at as i64)),
                                    Lang::En => format!("Context {}; compact around {}", format::tokens(tokens as i64), format::tokens(warn_at as i64)),
                                }))
                                .child(
                                    div()
                                        .text_size(px(theme::p().TEXT_XS))
                                        .text_color(c(if high { theme::p().AMBER_INK } else { theme::p().FAINT }))
                                        .child(format::tokens(tokens as i64)),
                                )
                                .child(
                                    div().w_full().h(px(3.)).rounded(px(2.)).bg(c(theme::p().SEGMENT_BG)).child(
                                        div()
                                            .h_full()
                                            .w(relative(ratio))
                                            .rounded(px(2.))
                                            .bg(c(if high { theme::p().AMBER_INK } else { theme::p().DISABLED })),
                                    ),
                                ),
                        )
                    })
                    .child(
                        div()
                            .id(("members-switch", v as usize))
                            .flex_none()
                            .p(px(4.))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                cx.stop_propagation();
                                if wb.room.is_some() {
                                    wb.toggle_member(v, cx);
                                } else {
                                    wb.toggle_home_member(v, cx);
                                }
                            }))
                            .child(switch(enabled, true)),
                    ),
            );
        }
        Some(self.pop_place("members-in", card))
    }

    /// Strip above the text: referenced project files, removable.
    fn render_file_chips(&self, text: &str, cx: &mut Context<Self>) -> Option<Div> {
        let l = self.lang;
        let files: Vec<&String> = self.attach_files.iter().filter(|f| text.contains(f.as_str())).collect();
        if files.is_empty() {
            return None;
        }
        let mut strip = div().px(px(12.)).pt(px(10.)).flex().flex_wrap().gap(px(6.));
        for (ix, f) in files.into_iter().enumerate() {
            let name = f.rsplit('/').next().unwrap_or(f).to_string();
            let path = f.clone();
            strip = strip.child(
                super::components::chip()
                    .id(("attached", ix))
                    .pr(px(4.))
                    .tooltip(tip(f.clone()))
                    .child(icon("file", 12., theme::p().ICON))
                    .child(div().max_w(px(180.)).truncate().child(name))
                    .child(
                        div()
                            .id(("attached-rm", ix))
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .tooltip(tip(l.t("移除文件引用", "Remove file reference")))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.remove_attached_file(&path, cx)))
                            .child(icon("x", 10., theme::p().FAINT)),
                    ),
            );
        }
        Some(strip)
    }

    pub(crate) fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let key = self.composer_key();
        let archived = self.room.as_ref().is_some_and(|rv| rv.room.archived);
        let focused = self.composer.read(cx).is_focused(window);
        let text = self.composer.read(cx).text().to_string();
        let trimmed_low = text.trim().to_ascii_lowercase();
        let (targets, explicit) = self.composer_targets(cx);
        let cfg = Self::engine(cx).config_snapshot();

        // --- left: + and collaboration mode ---
        let arbiter_on = cfg.arbiter.is_enabled();
        let (mode, auto_chat) = match self.room.as_ref() {
            Some(rv) => (rv.room.collab_mode, rv.room.auto_chat_enabled),
            None => (self.home_collab_mode(cx), true),
        };
        let (mode_label, mode_tip) = match mode {
            RoomCollabMode::Auto if arbiter_on => (
                l.t("自动安排", "Auto"),
                l.t("自动安排：裁判按每轮内容决定讨论还是开发，以及谁来做。", "Auto: the arbiter picks discuss or dev, and who takes it, each turn."),
            ),
            RoomCollabMode::Auto => (
                l.t("自动安排（裁判未开）", "Auto (arbiter off)"),
                l.t("裁判没有开启，现在按「一起讨论」进行；可在设置里启用。", "Arbiter is off, so this runs as parallel discuss; enable it in Settings."),
            ),
            RoomCollabMode::Discuss => (
                l.t("一起讨论", "Discuss"),
                l.t("一起讨论：各自独立出主意，只读不改文件。", "Parallel discuss: independent ideas, read-only."),
            ),
            RoomCollabMode::ParallelDev => (
                l.t("同时开发", "Build in parallel"),
                l.t("同时开发：大家同时写代码。", "Parallel dev: everyone codes at once."),
            ),
            RoomCollabMode::SequentialDev => (
                l.t("轮流接力", "Take turns"),
                l.t("轮流接力：逐个修改，后一位能看到前一位的结果。", "Relay: one after another, each sees the previous result."),
            ),
        };
        let mode_tip = if auto_chat {
            mode_tip.to_string()
        } else {
            format!("{mode_tip}\n{}", l.t("自动互聊已关闭。", "Auto-chat is off."))
        };
        // The arbiter's last decision explains why this round went the way it did.
        let mode_tip = match self.last_arbiter_note.get(&key).filter(|_| mode == RoomCollabMode::Auto) {
            Some(n) if !n.summary.trim().is_empty() || !n.reason.trim().is_empty() => {
                let mut by = n.backend_label.trim().to_string();
                if n.latency_ms > 0 {
                    by.push_str(&format!(" {:.1}s", n.latency_ms as f64 / 1000.));
                }
                if n.used_fallback {
                    by.push_str(l.t(" · 已降级", " · fallback"));
                }
                let lines = [mode_tip, n.summary.trim().to_string(), n.reason.trim().to_string(), by.trim().to_string()];
                lines.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")
            }
            _ => mode_tip,
        };
        let plus_open = self.menu == Some(ComposerMenu::Plus);
        let mode_open = self.collab_popover_open;
        let members_open = self.menu == Some(ComposerMenu::Members) || self.member_popover.is_some();
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(20.))
            .min_h(px(26.))
            .when(self.room.is_some(), |d| d.child(div().relative().child(
                row_btn("composer-collab-mode", mode_open)
                    .when(archived, |d| d.opacity(0.45).cursor_default())
                    .when(!archived, |d| d.on_click(cx.listener(|wb, _, _, cx| wb.toggle_collab_popover(cx))))
                    .when(!mode_open, |d| d.tooltip(tip(mode_tip)))
                    .child(mode_label)
                    .child(icon("chevron-down", 11., theme::p().FAINT)),
            ).when_some(self.render_collab_mode_popover(cx), |d, p| d.child(p))))
            .when(targets.is_empty(), |d| {
                d.child(
                    div()
                        .pl(px(6.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().RED_INK))
                        .child(l.t("没有能回复的成员", "No member can reply")),
                )
            });

        // --- members & models ---
        let shown: Vec<Vendor> = match self.room.as_ref() {
            Some(rv) => rv.enabled_members(),
            None => self.home_member_list(),
        };
        let mut tips: Vec<String> = Vec::new();
        let mut single_model: Option<String> = None;
        let mut worst_ctx: Option<u64> = None;
        for v in &shown {
            let cat = self.model_catalog_for(*v);
            let member = self.room.as_ref().and_then(|rv| rv.member(*v));
            let (model, effort) = match (cat, member) {
                (Some(cat), Some(m)) => parley_core::split_saved_model_effort(cat, &m.model, &m.effort),
                (None, Some(m)) => (m.model.trim().to_string(), m.effort.trim().to_string()),
                _ => (String::new(), String::new()),
            };
            let short = composer_short_model_label(cat, &model, l);
            let effort = if effort.is_empty() { default_effort_hint(cat, &model).unwrap_or_default() } else { effort };
            let label = if effort.is_empty() { short } else { format!("{short} · {effort}") };
            let tokens = member.map(|m| m.last_turn_context_tokens).unwrap_or(0);
            let warn_at = member_context_warn_at(*v, &model, cat, &cfg);
            if warn_at > 0 && tokens >= warn_at {
                worst_ctx = Some(worst_ctx.unwrap_or(0).max(tokens as u64));
            }
            let mut line = format!("{}  {label}", format::member_name(*v));
            if tokens > 0 {
                line.push_str(&format!("  ({} {})", l.t("上下文", "ctx"), format::tokens(tokens as i64)));
            }
            tips.push(line);
            single_model = Some(label);
        }
        if shown.len() != 1 {
            single_model = None;
        }
        if self.room.is_some() {
            let members = row_btn("composer-members", members_open)
                .when(archived, |d| d.opacity(0.45).cursor_default())
                .when(!archived, |d| d.on_click(cx.listener(|wb, _, _, cx| wb.toggle_members_menu(cx))))
                .when(!members_open, |d| d.tooltip(tip(tips.join("\n"))))
                .children(shown.iter().map(|v| {
                    // With an explicit @, dim everyone the message does not go to.
                    let off = explicit && !targets.contains(v);
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .mr(px(4.))
                        .when(off, |d| d.opacity(0.35))
                        .child(brand(*v, 13.))
                        .child(format::member_name(*v))
                }))
                .when(shown.is_empty(), |d| d.child(l.t("选择成员", "Pick members")))
                .when_some(single_model, |d, m| d.child(div().max_w(px(200.)).truncate().child(m)))
                .when_some(worst_ctx, |d, t| {
                    d.child(div().text_color(c(theme::p().AMBER_INK)).child(format::tokens(t as i64)))
                })
                .child(icon("chevron-down", 11., theme::p().FAINT));
            row = row.child(
                div()
                    .relative()
                    .child(members)
                    .when_some(self.render_members_menu(cx), |d, p| d.child(p))
                    .when_some(self.render_member_popover(cx), |d, p| d.child(p)),
            );
        }
        row = row.child(
            div()
                .relative()
                .child(
                    row_btn("composer-plus", plus_open)
                        .when(archived, |d| d.opacity(0.45).cursor_default())
                        .when(!archived, |d| d.on_click(cx.listener(|wb, _, _, cx| wb.toggle_menu(ComposerMenu::Plus, cx))))
                        .child(icon("plus", 12., theme::p().ICON))
                        .child(l.t("图片、文件、技能", "Images, files, skills")),
                )
                .when_some(self.render_plus_menu(cx), |d, p| d.child(p)),
        );

        let is_slash_cmd = ["/clear", "/compact"]
            .iter()
            .any(|cmd| trimmed_low == *cmd || trimmed_low.starts_with(&format!("{cmd} ")));
        let has_body = !trimmed_low.is_empty() || !self.current_draft_images().is_empty();
        let can_send = has_body && !archived && !self.home_creating && (is_slash_cmd || !targets.is_empty());
        let running = self.room.as_ref().is_some_and(|rv| self.is_room_busy(&rv.room.room_id));
        let stopping = self.stopping_rooms.contains(&key);
        let mode = composer_action_mode(running, can_send);
        let round = |id: &'static str, bg: u32, hover: u32| {
            div()
                .id(id)
                .size(px(30.))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .relative()
                .child(motion::face(15.).solid(bg, hover).give(2.))
        };
        let mut go = div().flex().flex_none().gap(px(6.)).p(px(8.)).pl_0();
        if mode != ComposerActionMode::Send {
            go = go.child(
                round(
                    "composer-stop",
                    if stopping { theme::p().SWITCH_OFF } else { theme::p().INK },
                    if stopping { theme::p().SWITCH_OFF } else { theme::p().INK_HOVER },
                )
                    .tooltip(tip(if stopping {
                        l.t("正在停止…", "Stopping…")
                    } else {
                        l.t("停止全部回复和自动互聊（Ctrl+.）", "Stop all replies and auto-chat (Ctrl+.)")
                    }))
                    .when(!stopping, |d| {
                        d.cursor_pointer()
                            .on_click(cx.listener(|wb, _, _, cx| wb.stop_room(cx)))
                    })
                    .child(div().size(px(10.)).rounded(px(2.)).bg(c(theme::p().ON_INK))),
            );
        }
        if mode != ComposerActionMode::StopOnly {
            go = go.child(
                round(
                    "send",
                    if can_send { theme::p().SEND } else { theme::p().SWITCH_OFF },
                    if can_send { theme::p().SEND_HOVER } else { theme::p().SWITCH_OFF },
                )
                    .tooltip(tip(composer_hint_tooltip(l)))
                    .when(can_send, |d| {
                        d.cursor_pointer()
                            .on_click(cx.listener(|wb, _, _, cx| wb.send(cx)))
                    })
                    .child(icon("arrow-up", 16., theme::p().ON_INK)),
            );
        }

        // --- hints that change what the user should do ---
        let dirty = self
            .room
            .as_ref()
            .filter(|rv| {
                rv.room.supports_isolated_git() && rv.room.edit_mode == parley_core::RoomEditMode::Isolated
            })
            .and_then(|rv| self.repo_dirty.get(&rv.room.repo_path).copied())
            .unwrap_or(0);
        let dirty_hint = (dirty > 0).then(|| {
            div()
                .id("dirty-hint")
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(theme::p().AMBER_INK))
                .tooltip(tip(l.t(
                    "隔离分支是从已提交的代码切出来的，看不到你还没提交的改动。需要的话先提交，或者换成「直接改」。",
                    "Isolated branches are cut from committed code, so they cannot see your uncommitted changes. Commit first if they matter, or switch the room to direct edit.",
                )))
                .child(icon("alert", 12., theme::p().AMBER_INK))
                .child(match l {
                    Lang::Zh => format!("有 {dirty} 个未提交改动，隔离分支里看不到"),
                    Lang::En if dirty == 1 => "1 uncommitted change won't be visible on isolated branches".to_string(),
                    Lang::En => format!("{dirty} uncommitted changes won't be visible on isolated branches"),
                })
        });
        let editing = self.pending_edit.as_ref().is_some_and(|pe| pe.room_id == key).then(|| {
            div()
                .id("pending-edit-banner")
                .pl(px(14.))
                .pr(px(8.))
                .pt(px(8.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(theme::p().BLUE_INK))
                .child(icon("pencil", 12., theme::p().BLUE_INK))
                .child(div().flex_1().min_w(px(0.)).truncate().child(l.t(
                    "正在编辑重发 · 发送后替换原轮次并重置受影响会话",
                    "Editing · sending replaces the original turn and resets affected sessions",
                )))
                .child(
                    small_btn("pending-edit-cancel", true)
                        .on_click(cx.listener(|wb, _, window, cx| {
                            wb.cancel_pending_edit(cx);
                            let fh = wb.composer.focus_handle(cx);
                            window.focus(&fh, cx);
                        }))
                        .child(l.t("取消", "Cancel")),
                )
        });

        let home = self.room.is_none();
        let row = row.when_some(dirty_hint, |d, s| d.child(s));
        let field = div()
            .id("composer-text")
            .flex_1()
            .min_w(px(0.))
            .px(px(16.))
            .py(px(11.))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|wb, _, window, cx| {
                    let fh = wb.composer.focus_handle(cx);
                    window.focus(&fh, cx);
                }),
            )
            .child(self.composer.clone());
        let input_box = div()
            .relative()
            .w_full()
            .rounded(px(theme::p().R_COMPOSER))
            .border_1()
            .border_color(c(if focused { theme::p().FOCUS_BORDER } else { theme::p().BORDER_CONTROL }))
            .bg(c(theme::p().CARD_BG))
            .when_some(editing, |d, b| d.child(b))
            .when_some(self.render_draft_image_strip(&key, cx), |d, s| d.child(s))
            .when_some(self.render_file_chips(&text, cx), |d, s| d.child(s));
        // On the home screen everything sits in one roomy box; in a room the words go under it.
        let (input_box, below) = if home {
            let full_form = row_btn("home-full-form", false)
                .mr(px(10.))
                .tooltip(tip(l.t(
                    "先设好群名、每位的模型和补充提示词再开始（Ctrl+Shift+N）",
                    "Set a title, per-member models and instructions first (Ctrl+Shift+N)",
                )))
                .on_click(cx.listener(|wb, _, window, cx| wb.open_new_room(window, cx)))
                .child(l.t("完整设置", "Full setup"));
            let input_box = input_box
                .shadow(theme::soft_shadow())
                .child(field.min_h(px(88.)).pt(px(15.)))
                .child(div().flex().items_center().pl(px(16.)).child(row).child(div().flex_1()).child(full_form).child(go));
            (input_box, None)
        } else {
            (input_box.child(div().flex().items_end().child(field).child(go)), Some(div().pt(px(6.)).child(row)))
        };
        let input_box = input_box.when_some(self.render_mention_popover(cx), |d, p| d.child(p));
        div()
            .flex_none()
            .w_full()
            .flex()
            .justify_center()
            .when(!home, |d| d.px(px(self.page_pad())).pt(px(6.)).pb(px(10.)))
            .child(
                div()
                    .w_full()
                    .max_w(px(COL))
                    .flex()
                    .flex_col()
                    .when_some(self.render_multi_choice_bar(cx), |d, bar| d.child(bar))
                    .child(input_box)
                    .children(below),
            )
            .into_any_element()
    }

    /// Members button: closes the member card if one is open, else opens the list.
    pub(crate) fn toggle_members_menu(&mut self, cx: &mut Context<Self>) {
        if let Some((_, at)) = self.member_popover_dismissed.take() {
            if at.elapsed() < std::time::Duration::from_millis(300) {
                return;
            }
        }
        self.toggle_menu(ComposerMenu::Members, cx);
    }
}
