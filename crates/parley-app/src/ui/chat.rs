//! Chat stage: room header (inline rename + quick member model/effort popover),
//! the bottom-anchored timeline (virtualised `list` with per-message stop/delete/edit/fork,
//! clickable Markdown links & `file:line`), the composer with @ and / completion and
//! removable file chips, and the diff / file preview / terminal drawers.

use gpui::{
    div, img, list, point, prelude::*, px, relative, AnimationExt, AnyElement, BoxShadow,
    ClipboardItem, Context, Div, ElementId, ExternalPaths, Focusable, FollowMode, FontWeight,
    MouseButton, ObjectFit, SharedString, SpringAnimation, SpringConfig, Stateful, StyledText,
    Window,
};
use parley_core::{
    BrokenSlotInfo, DeleteMessageScope, PausedGitOp, RoomCollabMode, RoomImageAttachment,
    RoomMessageStatus, RoomSender, RoomStepRecord, RoomWorkspaceHealth, SendRoomMessageRequest,
    SlotRecoveryResult, UpdateRoomRequest, Vendor, VendorModelCatalog, VendorModelOption,
    MAX_IMAGES_PER_MESSAGE,
};

use super::components::{
    avatar, brand, button_icon, callout, glyph, icon, icon_button, kbd, live_dot, parley_mark,
    segment, switch, tip, user_avatar, BtnKind, Tone,
};
use super::format;
use super::i18n::Lang;
use super::markdown;
use super::room_modal::{
    default_effort_hint, default_model_hint, effort_button_label, find_model_option,
    model_button_label, resolve_member_model_effort, sanitize_effort_for_model,
    supported_efforts_for_model,
};
use super::selectable_text::{BlockKey, ChatSelectionHost, SelectableText};
use super::settings::{default_login_cmd, SettingsTab};
use super::terminal;
use super::theme::{self, c};
use super::{
    AutoState, ChatMsg, Completion, ImagePreviewItem, Load, RenameTarget, RoomView, Workbench,
};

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
        "skill" => "package",
        _ => "list",
    }
}

/// Detect vendor authentication failures across Claude, Codex, and Antigravity error text.
pub(crate) fn is_vendor_auth_error(v: Vendor, error: &str) -> bool {
    let err = error.to_ascii_lowercase();
    if err.trim().is_empty() {
        return false;
    }
    let common = err.contains("not logged in")
        || err.contains("not signed in")
        || err.contains("no_credential")
        || err.contains("authentication_failed")
        || err.contains("unauthenticated")
        || err.contains("unauthorized")
        || err.contains("auth required")
        || err.contains("login required");
    match v {
        Vendor::Claude => {
            common || err.contains("claude auth login") || err.contains("please run /login")
        }
        Vendor::Codex => {
            common
                || err.contains("codex login")
                || err.contains("openai_api_key")
                || err.contains("invalid api key")
        }
        Vendor::Agy => {
            common || err.contains("agy login") || err.contains("google oauth")
        }
    }
}

impl Workbench {
    pub(crate) fn render_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut stage = div().flex_1().min_w(px(0.)).h_full().relative().flex().flex_col();
        if self.room.is_some() {
            let archived = self.room.as_ref().is_some_and(|rv| rv.room.archived);
            let mut chat_col = div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .when(!archived, |d| {
                    d.drag_over::<ExternalPaths>(|style, paths, _, _| {
                        if paths
                            .paths()
                            .iter()
                            .any(|p| parley_core::is_supported_image_extension(p))
                        {
                            style
                                .border_2()
                                .border_color(c(theme::p().FOCUS_BORDER))
                                .bg(c(theme::p().BLUE_TINT))
                        } else {
                            style
                        }
                    })
                    .on_drop(cx.listener(|wb, paths: &ExternalPaths, _, cx| {
                        wb.stage_local_image_paths(paths.paths().to_vec(), cx);
                    }))
                });
            if let Some(banner) = self.render_workspace_health_banner(cx) {
                chat_col = chat_col.child(banner);
            }
            if let Some(banner) = self.render_quota_pause_banner(cx) {
                chat_col = chat_col.child(banner);
            } else if let Some(banner) = self.render_auto_relay_cap_banner(cx) {
                chat_col = chat_col.child(banner);
            }
            let mut timeline_and_dock = div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .flex_col()
                .child(self.render_timeline(cx));
            if let Some(dock) = self.render_live_activity_dock(cx) {
                timeline_and_dock = timeline_and_dock.child(dock);
            }
            chat_col = chat_col
                .child(ChatSelectionHost::new(
                    self.chat_selection.clone(),
                    timeline_and_dock,
                ))
                .child(self.render_composer(window, cx));

            let mut body_row = div()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .child(chat_col);
            if self.room_drawer_open {
                if let Some(drawer) = self.render_room_info_drawer(window, cx) {
                    body_row = body_row.child(drawer);
                }
            }

            stage = stage
                .child(self.render_header(window, cx))
                .child(body_row);
        } else {
            stage = stage.child(self.render_welcome(cx));
        }
        if self.terminal_open {
            stage = stage.child(self.render_terminal_drawer(cx));
        }
        if self.member_popover.as_ref().is_some_and(|p| !p.anchor_bottom) {
            if let Some(popover) = self.render_member_popover(cx) {
                stage = stage.child(popover);
            }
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
        } else if self.file_drawer.is_some() {
            stage = stage
                .child(
                    div()
                        .id("file-scrim")
                        .absolute()
                        .top(px(52.))
                        .left_0()
                        .right_0()
                        .bottom_0()
                        .bg(theme::shade(0.07))
                        .occlude()
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.file_drawer = None;
                            cx.notify();
                        })),
                )
                .child(self.render_file_preview_drawer(cx));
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
        let vendor_strip = self.doctor.ready().and_then(|rep| {
            let needs_attention: Vec<(Vendor, bool, bool)> = Vendor::ALL
                .into_iter()
                .filter_map(|v| {
                    let d = rep.vendors.get(v.as_str())?;
                    let missing = !d.available;
                    let signed_out = d.available && d.auth_initialized == Some(false);
                    (missing || signed_out).then_some((v, missing, signed_out))
                })
                .collect();
            if needs_attention.is_empty() {
                return None;
            }
            let mut box_el = div()
                .mt(px(16.))
                .w(px(460.))
                .max_w(relative(0.9))
                .p(px(12.))
                .rounded(px(theme::p().R_CARD))
                .bg(c(theme::p().SUBTLE))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .flex()
                .flex_col()
                .gap(px(8.));
            box_el = box_el.child(
                div()
                    .text_size(px(theme::p().TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(theme::p().MUTED))
                    .child(l.t("客户端就绪状态", "CLI readiness")),
            );
            for (v, missing, signed_out) in needs_attention {
                let status = if missing {
                    (l.t("未安装", "Not installed"), theme::p().RED_INK)
                } else {
                    (l.t("未登录", "Signed out"), theme::p().AMBER_INK)
                };
                box_el = box_el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(theme::p().TEXT_SM))
                        .child(brand(v, 15.))
                        .child(div().font_weight(FontWeight::MEDIUM).child(format::vendor_name(v)))
                        .child(div().text_color(c(status.1)).child(status.0))
                        .child(div().flex_1())
                        .when(signed_out, |d| {
                            d.child(
                                small_btn(("welcome-login", v as usize), false)
                                    .on_click(cx.listener(move |wb, _, window, cx| wb.open_vendor_login(v, window, cx)))
                                    .child(l.t("登录", "Sign in")),
                            )
                        })
                        .when(missing, |d| {
                            d.child(
                                small_btn(("welcome-diag", v as usize), true)
                                    .on_click(cx.listener(|wb, _, window, cx| wb.open_settings_tab(SettingsTab::Agents, window, cx)))
                                    .child(l.t("查看诊断", "Diagnostics")),
                            )
                        }),
                );
            }
            Some(box_el)
        });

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
                    .px(px(24.))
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
                    .child(div().pt(px(4.)).flex().items_center().gap(px(6.)).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(kbd("Ctrl N")).child(l.t("新建群", "new room")))
                    .when_some(vendor_strip, |d, strip| d.child(strip)),
            )
    }

    // --- header ---

    fn render_header(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let narrow = window.viewport_size().width < px(1020.);
        let rv = self.room.as_ref().expect("room open");
        let room = &rv.room;
        let room_id = room.room_id.clone();
        let replying = self.replying_in(&room_id);
        let auto = self.auto.get(&room_id).cloned();
        let arbiter_phase = self.room_arbiter_active_phase(&room_id);

        let renaming_header = self
            .renaming_room
            .as_ref()
            .filter(|rn| matches!(&rn.target, RenameTarget::Header(rid) if rid == &room_id));

        let title_el: AnyElement = if let Some(rn) = renaming_header {
            div()
                .w(px(if narrow { 160. } else { 220. }))
                .min_w(px(100.))
                .child(rn.input.clone())
                .into_any_element()
        } else {
            let rid_rename = room_id.clone();
            div()
                .id("room-title")
                .flex_shrink(1.)
                .min_w(px(64.))
                .max_w(px(if narrow { 160. } else { 240. }))
                .truncate()
                .font_family(theme::p().FONT_DISPLAY)
                .text_size(px(theme::p().TITLE_SIZE))
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .rounded(px(4.))
                .px(px(4.))
                .ml(px(-4.))
                .hover(|s| s.bg(c(theme::p().HOVER)))
                .on_click(cx.listener(move |wb, ev: &gpui::ClickEvent, window, cx| {
                    if ev.click_count() >= 2 {
                        wb.start_rename_room(RenameTarget::Header(rid_rename.clone()), window, cx);
                    }
                }))
                .tooltip(tip(format!("{}\n{}", room.title, l.t("双击重命名", "Double-click to rename"))))
                .child(room.title.clone())
                .into_any_element()
        };

        let mut bar = div()
            .h(px(52.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(if narrow { 5. } else { 8. }))
            .pl(px(if narrow { 12. } else { 18. }))
            .pr(px(if narrow { 8. } else { 12. }))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .child(title_el)
            .when(room.archived, |d| d.child(tag(Some("archive"), l.t("已归档", "Archived"), theme::p().SEGMENT_BG, theme::p().MUTED)));

        if rv.is_bound() {
            let repo_tip = if !room.is_git_repo {
                match l {
                    Lang::Zh => format!("{}  ·  普通文件夹（点击在资源管理器中打开）", room.repo_path),
                    Lang::En => format!("{}  ·  Local folder (click to open in Explorer)", room.repo_path),
                }
            } else if room.base_branch.is_empty() {
                match l {
                    Lang::Zh => format!("{}  ·  点击在资源管理器中打开", room.repo_path),
                    Lang::En => format!("{}  ·  Click to open in Explorer", room.repo_path),
                }
            } else {
                match l {
                    Lang::Zh => format!("{}  ·  {}（点击在资源管理器中打开）", room.repo_path, room.base_branch),
                    Lang::En => format!("{}  ·  {} (click to open in Explorer)", room.repo_path, room.base_branch),
                }
            };
            let name = format::repo_name(&room.repo_path);
            let supports_iso = room.supports_isolated_git();
            let direct = !supports_iso || room.edit_mode == parley_core::RoomEditMode::Direct;
            let mode_label = if !room.is_git_repo {
                if narrow { l.t("目录", "Folder") } else { l.t("普通文件夹", "Folder") }
            } else if !room.has_git_head {
                if narrow { l.t("直接改", "Direct") } else { l.t("直接改 · 空仓", "Direct · empty") }
            } else {
                match (direct, narrow) {
                    (true, _) => l.t("直接改", "Direct"),
                    (false, true) => l.t("隔离", "Isolated"),
                    (false, false) => l.t("隔离分支", "Isolated"),
                }
            };
            let mode_tip = if !room.is_git_repo {
                l.t(
                    "普通文件夹模式：改动直接写入此目录，每轮都能看 Diff 并一键撤回。",
                    "Local folder mode: edits write directly here with per-turn diff and one-click revert.",
                )
            } else if !room.has_git_head {
                l.t(
                    "Git 仓库暂无提交，改动暂直接写入工作区；有了首个提交后可启用隔离分支。",
                    "Git repo has no commits yet; edits write directly until an initial commit exists.",
                )
            } else if direct {
                l.t("改动直接写进仓库的工作区，每一轮都能撤回。", "Edits land in the working tree; each turn can be reverted.")
            } else {
                l.t("改动先放在每家自己的独立分支，看过 Diff 再合并。", "Edits go to each member's own branch; review the diff, then merge.")
            };
            bar = bar
                .child(
                    super::components::chip()
                        .id("repo-chip")
                        .flex_shrink(1.)
                        .min_w(px(if narrow { 68. } else { 76. }))
                        .when(narrow, |d| d.px(px(6.)).gap(px(5.)))
                        .cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().HOVER)))
                        .on_click(cx.listener(|wb, _, _, cx| wb.open_room_folder(cx)))
                        .tooltip(tip(repo_tip))
                        .child(div().size(px(7.)).flex_none().rounded(px(2.)).bg(c(theme::swatch(&name))))
                        .child(div().min_w(px(44.)).max_w(px(110.)).truncate().child(name))
                        .when(!narrow && !room.base_branch.is_empty(), |d| {
                            d.child(div().flex_none().text_color(c(theme::p().FAINT)).child("·"))
                                .child(
                                    div()
                                        .min_w(px(28.))
                                        .max_w(px(72.))
                                        .truncate()
                                        .font_family(theme::p().FONT_MONO)
                                        .text_size(px(theme::p().TEXT_XS))
                                        .child(room.base_branch.clone()),
                                )
                        }),
                )
                .child(
                    super::components::chip()
                        .id("mode-chip")
                        .when(narrow, |d| d.px(px(6.)).gap(px(4.)))
                        .bg(c(theme::p().SUBTLE))
                        .tooltip(tip(mode_tip))
                        .child(icon(if direct { "pencil" } else { "git-branch" }, 12., theme::p().ICON))
                        .child(mode_label),
                );
        } else {
            bar = bar.child(
                super::components::chip()
                    .id("default-ws-chip")
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .on_click(cx.listener(|wb, _, _, cx| wb.open_room_folder(cx)))
                    .tooltip(tip(l.t(
                        "群默认工作区：AI 随时可在此读写文件。点击在资源管理器中打开；可在右侧群信息中更换文件夹。",
                        "Room default workspace: AIs can read and write files here anytime. Click to open in Explorer, or change folder in Room info.",
                    )))
                    .child(icon("folder-plus", 12., theme::p().ICON))
                    .child(l.t("默认工作区", "Default folder")),
            );
        }

        bar = bar.child(div().flex_1().min_w(px(4.)));

        match select_header_status_indicator(
            auto.as_ref(),
            replying.len(),
            arbiter_phase,
            narrow,
            l,
        ) {
            Some(HeaderStatusIndicator::Arbiter { label, tooltip }) => {
                bar = bar.child(
                    div()
                        .id("arbiter-routing-indicator")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .mr(px(2.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().BLUE_INK))
                        .tooltip(tip(tooltip))
                        .child(live_dot())
                        .child(label),
                );
            }
            Some(HeaderStatusIndicator::Auto { label }) => {
                bar = bar.child(
                    div()
                        .id("auto-status-pill")
                        .flex()
                        .flex_shrink(1.)
                        .min_w(px(0.))
                        .max_w(px(if narrow { 132. } else { 200. }))
                        .items_center()
                        .gap(px(6.))
                        .h(px(26.))
                        .px(px(8.))
                        .rounded(px(theme::p().R_CONTROL))
                        .bg(c(theme::p().BLUE_TINT))
                        .text_color(c(theme::p().BLUE_INK))
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .tooltip(tip(label.clone()))
                        .child(icon("repeat", 13., theme::p().BLUE_INK))
                        .child(div().min_w(px(0.)).truncate().child(label)),
                );
            }
            Some(HeaderStatusIndicator::Replying { label, tooltip }) => {
                bar = bar.child(
                    div()
                        .id("replying-indicator")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .mr(px(2.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().BLUE_INK))
                        .tooltip(tip(tooltip))
                        .child(live_dot())
                        .child(label),
                );
            }
            None => {}
        }

        // Members: click opens Quick Member Popover (toggle enable, pick model/effort, compact/reset).
        let cfg_snap = Self::engine(cx).config_snapshot();
        let open_popover_vendor = self.member_popover.as_ref().map(|p| p.vendor);
        let mut members = div().flex().flex_none().items_center().gap(px(4.));
        for v in Vendor::ALL {
            let Some(m) = rv.member(v) else { continue };
            let enabled = m.enabled;
            let busy = replying.contains(&v);
            let pop_on = open_popover_vendor == Some(v);
            let cat = self.model_catalog_for(v);
            let (ui_model, _) = match cat {
                Some(c) => parley_core::split_saved_model_effort(c, &m.model, &m.effort),
                None => (m.model.trim().to_string(), m.effort.trim().to_string()),
            };
            let warn_at = member_context_warn_at(v, &ui_model, cat, &cfg_snap);
            let ctx_high = enabled && warn_at > 0 && m.last_turn_context_tokens >= warn_at;
            let mut details = Vec::new();
            let model_disp = if !m.model.trim().is_empty() {
                m.model.trim().to_string()
            } else if let Some(def) = default_model_hint(cat) {
                match l {
                    Lang::Zh => format!("默认 · {def}"),
                    Lang::En => format!("default · {def}"),
                }
            } else {
                String::new()
            };
            if !model_disp.is_empty() {
                details.push(model_disp);
            }
            if !m.effort.trim().is_empty() {
                details.push(m.effort.trim().to_string());
            }
            if m.last_turn_context_tokens > 0 {
                details.push(match l {
                    Lang::Zh => format!("上下文 {} · {} 轮", format::tokens(m.last_turn_context_tokens as i64), m.turn_count),
                    Lang::En => format!("ctx {} · {} turns", format::tokens(m.last_turn_context_tokens as i64), m.turn_count),
                });
            }
            let base_tip = match (l, enabled) {
                (Lang::Zh, true) => format!("{} · 点击切换模型、强度或停用", format::member_name(v)),
                (Lang::Zh, false) => format!("{} · 已停用，点击启用或选模型", format::member_name(v)),
                (Lang::En, true) => format!("{} · click for model, effort & session", format::member_name(v)),
                (Lang::En, false) => format!("{} · muted, click to configure", format::member_name(v)),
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
                    .when(open_popover_vendor.is_none(), |d| d.tooltip(tip(tooltip)))
                    .on_click(cx.listener(move |wb, _, window, cx| wb.toggle_member_popover(v, window, cx)))
                    .child(
                        avatar(v, 26.)
                            .when(!enabled, |d| d.opacity(0.38))
                            .when(pop_on, |d| d.border_color(c(theme::p().BLUE)).shadow(theme::focus_ring()))
                            .hover(|s| s.border_color(c(theme::p().BORDER_CONTROL))),
                    )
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

        // Auto-chat switch (unlimited rounds; user can stop anytime).
        let auto_on = room.auto_chat_enabled;
        bar = bar.child(
            div()
                .id("auto-toggle")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(if narrow { 4. } else { 6. }))
                .h(px(28.))
                .px(px(if narrow { 2. } else { 4. }))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .text_size(px(12.5))
                .text_color(c(theme::p().TEXT_2))
                .tooltip(tip(l.t(
                    "开启后，AI 在回复里 @ 另一位时，对方会接着回答（受 Claude 护栏保护，随时可点停止）。",
                    "When on, an AI that @mentions another hands over to it (protected by Claude relay guardrails, stoppable anytime).",
                )))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.patch_room(
                        UpdateRoomRequest {
                            auto_chat_enabled: Some(!auto_on),
                            auto_chat_max_rounds: (!auto_on).then_some(0),
                            ..Default::default()
                        },
                        cx,
                    )
                }))
                .child(switch(auto_on, true))
                .child(if narrow { l.t("互聊", "Auto") } else { l.t("自动互聊", "Auto-chat") }),
        );

        bar.child(vr())
            .child(
                icon_button("toggle-terminal", "term", self.terminal_open)
                    .tooltip(tip(l.t("终端（Ctrl+`）", "Terminal (Ctrl+`)")))
                    .on_click(cx.listener(|wb, _, window, cx| wb.toggle_terminal(window, cx))),
            )
            .child(
                icon_button("room-drawer-toggle", "more", self.room_drawer_open)
                    .tooltip(tip(l.t("群信息", "Room info")))
                    .on_click(cx.listener(|wb, _, _, cx| {
                        wb.room_drawer_open = !wb.room_drawer_open;
                        wb.room_drawer_confirm_delete = false;
                        wb.clear_transient_popovers();
                        cx.notify();
                    })),
            )
    }

    /// Quick floating member configuration popover anchored below the room header.
    fn render_member_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pop = self.member_popover.as_ref()?;
        let rv = self.room.as_ref()?;
        let m = rv.member(pop.vendor)?;
        let l = self.lang;
        let v = pop.vendor;
        let room_id = rv.room.room_id.clone();
        let enabled = m.enabled;
        let cat = self.model_catalog_for(v).cloned();
        let (ui_model, ui_effort) = match cat.as_ref() {
            Some(c) => parley_core::split_saved_model_effort(c, &m.model, &m.effort),
            None => (m.model.trim().to_string(), m.effort.trim().to_string()),
        };
        let custom_mode = pop.custom_model_mode;
        let supported_efforts = supported_efforts_for_model(cat.as_ref(), &ui_model, custom_mode);
        let model_label = model_button_label(cat.as_ref(), &ui_model, l);
        let effort_label = effort_button_label(cat.as_ref(), &ui_model, &ui_effort, l);
        let diag = self.doctor.ready().and_then(|d| d.vendors.get(v.as_str()));
        let missing = diag.map(|d| !d.available).unwrap_or(false);
        let signed_out = diag.map(|d| d.available && d.auth_initialized == Some(false)).unwrap_or(false);
        let has_session = !m.native_session_id.is_empty();

        // Context bar ratio: compare against active auto-compact / rollover threshold when enabled,
        // otherwise against the model's full native context window.
        let cfg_snap = Self::engine(cx).config_snapshot();
        let active_limit = match v {
            Vendor::Claude if cfg_snap.claude_autocompact_tokens >= 100_000 => {
                Some(cfg_snap.claude_autocompact_tokens)
            }
            Vendor::Agy if cfg_snap.agy_auto_rollover_ratio > 0.0 => {
                let t = ((cfg_snap.agy_context_window_tokens as f64)
                    * (cfg_snap.agy_auto_rollover_ratio as f64)) as u64;
                (t > 0).then_some(t)
            }
            _ => None,
        };
        let model_window = member_native_window(v, &ui_model, cat.as_ref(), &cfg_snap);
        // A cap above the model's own window (500k on a 200k model) can't be reached.
        let ctx_window = active_limit.map_or(model_window, |limit| limit.min(model_window.max(1)));
        let ctx_ratio = if ctx_window > 0 && m.last_turn_context_tokens > 0 {
            Some((m.last_turn_context_tokens as f32 / ctx_window as f32).clamp(0.02, 1.0))
        } else {
            None
        };
        let warn_at = member_context_warn_at(v, &ui_model, cat.as_ref(), &cfg_snap);
        let ctx_warn = warn_at > 0 && m.last_turn_context_tokens >= warn_at;

        let mut card = div()
            .id("member-popover")
            .occlude()
            .w(px(340.))
            .max_w(relative(0.92))
            .p(px(12.))
            .rounded(px(theme::p().R_CARD + 2.))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(10.))
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                if let Some(p) = wb.member_popover.take() {
                    wb.member_popover_dismissed = Some((p.vendor, std::time::Instant::now()));
                    cx.notify();
                }
            }));

        // Header: brand + name + enable switch
        card = card.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(brand(v, 18.))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(format::vendor_name(v)))
                .child(div().flex_1())
                .child(
                    div()
                        .id("mpop-toggle-enable")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .cursor_pointer()
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().TEXT_2))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.toggle_member(v, cx)))
                        .child(if enabled { l.t("已启用", "Active") } else { l.t("已停用", "Muted") })
                        .child(switch(enabled, true)),
                ),
        );

        // Status warning if missing or signed out
        if missing || signed_out {
            card = card.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(9.))
                    .py(px(6.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(if missing { theme::p().RED_TINT } else { theme::p().AMBER_TINT }))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(if missing { theme::p().RED_INK } else { theme::p().AMBER_INK }))
                    .child(div().flex_1().child(if missing {
                        l.t("未检测到该 CLI", "CLI not found")
                    } else {
                        l.t("当前未登录", "Not signed in")
                    }))
                    .when(signed_out, |d| {
                        d.child(
                            small_btn("mpop-login", false)
                                .on_click(cx.listener(move |wb, _, window, cx| {
                                    wb.member_popover = None;
                                    wb.open_vendor_login(v, window, cx);
                                }))
                                .child(l.t("登录", "Sign in")),
                        )
                    })
                    .when(missing, |d| {
                        d.child(
                            small_btn("mpop-diag", false)
                                .on_click(cx.listener(|wb, _, window, cx| {
                                    wb.member_popover = None;
                                    wb.open_settings_tab(SettingsTab::Agents, window, cx);
                                }))
                                .child(l.t("查看诊断", "Diagnostics")),
                        )
                    }),
            );
        }

        // Model selector row
        let model_open = pop.model_picker_open;
        let refreshing = self.is_refreshing_models();
        let model_row = div()
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(div().text_size(px(theme::p().TEXT_XS)).font_weight(FontWeight::MEDIUM).text_color(c(theme::p().MUTED)).child(l.t("模型", "Model")))
                    .child(div().flex_1())
                    .child(
                        small_btn("mpop-refresh-models", true)
                            .h(px(20.))
                            .px(px(5.))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.refresh_models(Some(v), true, cx)))
                            .child(icon("refresh", 11., theme::p().ICON))
                            .child(if refreshing { l.t("刷新中…", "Refreshing…") } else { l.t("刷新", "Refresh") }),
                    ),
            )
            .child(if custom_mode {
                let ui_eff_save = ui_effort.clone();
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(div().flex_1().min_w(px(0.)).child(pop.custom_model_input.clone()))
                    .child(
                        small_btn("mpop-custom-apply", false)
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                let custom_txt = wb
                                    .member_popover
                                    .as_ref()
                                    .map(|p| p.custom_model_input.read(cx).text().trim().to_string())
                                    .unwrap_or_default();
                                wb.apply_member_model_effort(v, custom_txt, ui_eff_save.clone(), cx);
                            }))
                            .child(l.t("应用", "Apply")),
                    )
                    .child(
                        small_btn("mpop-custom-back", true)
                            .tooltip(tip(l.t("返回自动检测列表", "Back to model list")))
                            .on_click(cx.listener(|wb, _, _, cx| {
                                if let Some(p) = wb.member_popover.as_mut() {
                                    p.custom_model_mode = false;
                                    p.model_picker_open = true;
                                }
                                cx.notify();
                            }))
                            .child(icon("list", 12., theme::p().ICON)),
                    )
                    .into_any_element()
            } else {
                small_btn("mpop-model-btn", false)
                    .w_full()
                    .justify_between()
                    .when(model_open, |d| d.border_color(c(theme::p().BLUE)))
                    .on_click(cx.listener(|wb, _, _, cx| {
                        if let Some(p) = wb.member_popover.as_mut() {
                            p.model_picker_open = !p.model_picker_open;
                        }
                        cx.notify();
                    }))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(model_label))
                    .child(icon(if model_open { "chevron-down" } else { "chev-updown" }, 12., theme::p().FAINT))
                    .into_any_element()
            });

        card = card.child(model_row);

        // Inline model list inside popover when expanded
        if model_open && !custom_mode {
            let def_label = match default_model_hint(cat.as_ref()) {
                Some(h) => match l {
                    Lang::Zh => format!("默认（{h}）"),
                    Lang::En => format!("Default ({h})"),
                },
                None => l.t("默认（跟随客户端）", "Default (CLI config)").to_string(),
            };
            let is_def = ui_model.is_empty();
            let eff_cur = ui_effort.clone();
            let cat_def = cat.clone();
            let mut mlist = div()
                .id("mpop-model-list")
                .p(px(4.))
                .max_h(px(210.))
                .overflow_y_scroll()
                .rounded(px(theme::p().R_CONTROL))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .bg(c(theme::p().SUBTLE))
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .id("mpop-mopt-def")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(6.))
                        .py(px(5.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .when(is_def, |d| d.bg(c(theme::p().SELECTED)))
                        .when(!is_def, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            let eff = sanitize_effort_for_model(cat_def.as_ref(), "", &eff_cur, false);
                            let (m_out, e_out) = resolve_member_model_effort(cat_def.as_ref(), "", &eff, false, "");
                            if let Some(p) = wb.member_popover.as_mut() {
                                p.model_picker_open = false;
                            }
                            wb.apply_member_model_effort(v, m_out, e_out, cx);
                        }))
                        .child(div().w(px(12.)).when(is_def, |d| d.child(icon("check", 11., theme::p().INK))))
                        .child(div().flex_1().min_w(px(0.)).truncate().text_size(px(theme::p().TEXT_SM)).child(def_label)),
                );

            let (primary, overflow): (Vec<&VendorModelOption>, Vec<&VendorModelOption>) = match cat.as_ref() {
                Some(c) => (
                    c.models.iter().filter(|m| !m.overflow).collect(),
                    c.models.iter().filter(|m| m.overflow).collect(),
                ),
                None => (Vec::new(), Vec::new()),
            };
            let render_pop_opt = |opt: &VendorModelOption, oix: usize, prefix: &'static str, cx: &mut Context<Self>| {
                let on = !ui_model.is_empty() && opt.id.eq_ignore_ascii_case(&ui_model);
                let opt_id = opt.id.clone();
                let eff_now = ui_effort.clone();
                let cat_c = cat.clone();
                let quota = (v == Vendor::Agy)
                    .then(|| self.agy_model_quota_pct(opt))
                    .flatten()
                    .map(|p| format!("{p:.0}%"));
                div()
                    .id((prefix, oix))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(6.))
                    .py(px(5.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(c(theme::p().SELECTED)))
                    .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        let eff = sanitize_effort_for_model(cat_c.as_ref(), &opt_id, &eff_now, false);
                        let (m_out, e_out) = resolve_member_model_effort(cat_c.as_ref(), &opt_id, &eff, false, "");
                        if let Some(p) = wb.member_popover.as_mut() {
                            p.model_picker_open = false;
                        }
                        wb.apply_member_model_effort(v, m_out, e_out, cx);
                    }))
                    .child(div().w(px(12.)).when(on, |d| d.child(icon("check", 11., theme::p().INK))))
                    .child(div().flex_1().min_w(px(0.)).truncate().text_size(px(theme::p().TEXT_SM)).child(opt.label.clone()))
                    .when_some(quota, |d, q| {
                        d.child(div().flex_none().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().MUTED)).child(q))
                    })
            };

            for (oix, opt) in primary.iter().enumerate() {
                mlist = mlist.child(render_pop_opt(opt, oix, "mpop-mopt-p", cx));
            }
            if !overflow.is_empty() {
                let show_ov = pop.show_overflow;
                let n = overflow.len();
                mlist = mlist.child(
                    div()
                        .id("mpop-more-models")
                        .flex()
                        .items_center()
                        .gap(px(5.))
                        .px(px(6.))
                        .py(px(4.))
                        .mt(px(2.))
                        .border_t_1()
                        .border_color(c(theme::p().BORDER_SOFT))
                        .cursor_pointer()
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().MUTED))
                        .on_click(cx.listener(|wb, _, _, cx| {
                            if let Some(p) = wb.member_popover.as_mut() {
                                p.show_overflow = !p.show_overflow;
                            }
                            cx.notify();
                        }))
                        .child(icon(if show_ov { "chevron-down" } else { "chevron-right" }, 11., theme::p().FAINT))
                        .child(match l {
                            Lang::Zh => format!("更多模型（{n}）"),
                            Lang::En => format!("More models ({n})"),
                        }),
                );
                if show_ov {
                    for (oix, opt) in overflow.iter().enumerate() {
                        mlist = mlist.child(render_pop_opt(opt, oix, "mpop-mopt-o", cx));
                    }
                }
            }
            let cur_model_for_custom = ui_model.clone();
            mlist = mlist.child(
                div()
                    .id("mpop-custom-btn")
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .mt(px(2.))
                    .pt(px(5.))
                    .px(px(6.))
                    .py(px(5.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().MUTED))
                    .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                    .on_click(cx.listener(move |wb, _, window, cx| {
                        let fh = if let Some(p) = wb.member_popover.as_mut() {
                            p.custom_model_mode = true;
                            p.model_picker_open = false;
                            let inp = p.custom_model_input.clone();
                            inp.update(cx, |t, cx| t.set_text(cur_model_for_custom.clone(), cx));
                            Some(inp.focus_handle(cx))
                        } else {
                            None
                        };
                        if let Some(fh) = fh {
                            window.focus(&fh, cx);
                        }
                        cx.notify();
                    }))
                    .child(icon("pencil", 11., theme::p().ICON))
                    .child(l.t("自定义模型 ID…", "Custom model ID…")),
            );
            card = card.child(mlist);
        }

        // Effort selector pills
        if !supported_efforts.is_empty() {
            let def_hint = default_effort_hint(cat.as_ref(), &ui_model);
            let def_lbl = match def_hint {
                Some(h) => match l {
                    Lang::Zh => format!("默认({h})"),
                    Lang::En => format!("def({h})"),
                },
                None => l.t("默认", "default").to_string(),
            };
            let is_def_eff = ui_effort.is_empty();
            let ui_m_def = ui_model.clone();
            let cat_def_e = cat.clone();
            let mut pills = div().flex().flex_wrap().items_center().gap(px(4.)).child(
                segment("mpop-eff-def", def_lbl, is_def_eff).on_click(cx.listener(move |wb, _, _, cx| {
                    let custom_txt = wb
                        .member_popover
                        .as_ref()
                        .map(|p| p.custom_model_input.read(cx).text().to_string())
                        .unwrap_or_default();
                    let (m_out, e_out) = resolve_member_model_effort(cat_def_e.as_ref(), &ui_m_def, "", custom_mode, &custom_txt);
                    wb.apply_member_model_effort(v, m_out, e_out, cx);
                })),
            );
            for (eix, eff) in supported_efforts.iter().enumerate() {
                let on = eff.eq_ignore_ascii_case(&ui_effort);
                let val = eff.clone();
                let ui_m = ui_model.clone();
                let cat_e = cat.clone();
                pills = pills.child(
                    segment(("mpop-eff", eix), eff.clone(), on).on_click(cx.listener(move |wb, _, _, cx| {
                        let custom_txt = wb
                            .member_popover
                            .as_ref()
                            .map(|p| p.custom_model_input.read(cx).text().to_string())
                            .unwrap_or_default();
                        let (m_out, e_out) = resolve_member_model_effort(cat_e.as_ref(), &ui_m, &val, custom_mode, &custom_txt);
                        wb.apply_member_model_effort(v, m_out, e_out, cx);
                    })),
                );
            }
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(div().text_size(px(theme::p().TEXT_XS)).font_weight(FontWeight::MEDIUM).text_color(c(theme::p().MUTED)).child(l.t("推理强度", "Reasoning effort")))
                            .child(div().flex_1())
                            .child(div().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(effort_label)),
                    )
                    .child(pills),
            );
        }

        // Context bar + Compact / Reset session buttons
        if m.last_turn_context_tokens > 0 || m.turn_count > 0 || has_session {
            let rid_c = room_id.clone();
            let rid_r = room_id.clone();
            let claude_pty_sid = (v == Vendor::Claude
                && has_session
                && cfg_snap.claude_execution_mode
                    == parley_core::config::ClaudeExecutionMode::InteractivePty
                && self
                    .terminals
                    .read(cx)
                    .has_readonly_preview(&terminal::claude_pty_preview_key(&m.native_session_id)))
                .then(|| m.native_session_id.clone());
            card = card.child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .when(m.last_turn_context_tokens > 0 || m.turn_count > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().MUTED))
                                .child(l.t("上下文", "Context"))
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .font_family(theme::p().FONT_MONO)
                                        .child(match (active_limit, l) {
                                            (Some(lim), Lang::Zh) => format!(
                                                "{} / {} · {} 轮",
                                                format::tokens(m.last_turn_context_tokens as i64),
                                                format::tokens(lim as i64),
                                                m.turn_count
                                            ),
                                            (Some(lim), Lang::En) => format!(
                                                "{} / {} · {} turns",
                                                format::tokens(m.last_turn_context_tokens as i64),
                                                format::tokens(lim as i64),
                                                m.turn_count
                                            ),
                                            (None, Lang::Zh) => format!(
                                                "{} · {} 轮",
                                                format::tokens(m.last_turn_context_tokens as i64),
                                                m.turn_count
                                            ),
                                            (None, Lang::En) => format!(
                                                "{} · {} turns",
                                                format::tokens(m.last_turn_context_tokens as i64),
                                                m.turn_count
                                            ),
                                        }),
                                ),
                        )
                        .when_some(ctx_ratio, |d, ratio| {
                            d.child(
                                div()
                                    .w_full()
                                    .h(px(4.))
                                    .rounded(px(2.))
                                    .bg(c(theme::p().SEGMENT_BG))
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(ratio))
                                            .rounded(px(2.))
                                            .bg(c(if ratio >= 0.75 || ctx_warn { theme::p().AMBER_INK } else { theme::p().BLUE })),
                                    ),
                            )
                        })
                    })
                    .when(has_session, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.))
                                .child(
                                    small_btn("mpop-compact", false)
                                        .on_click(cx.listener(move |wb, _, _, cx| {
                                            wb.member_popover = None;
                                            wb.compact_context_for_room(rid_c.clone(), Some(v), cx);
                                        }))
                                        .child(icon("repeat", 12., theme::p().ICON))
                                        .child(l.t("压缩会话", "Compact")),
                                )
                                .child(
                                    small_btn("mpop-reset", false)
                                        .on_click(cx.listener(move |wb, _, _, cx| {
                                            wb.member_popover = None;
                                            wb.reset_sessions_for_room(rid_r.clone(), Some(v), false, cx);
                                        }))
                                        .child(icon("refresh", 12., theme::p().ICON))
                                        .child(l.t("重置会话", "Reset session")),
                                )
                                .when_some(claude_pty_sid, |row, sid| {
                                    row.child(
                                        small_btn("mpop-pty-preview", false)
                                            .tooltip(tip(l.t(
                                                "在底部终端抽屉以只读方式查看当前 Claude ConPTY 实时屏幕",
                                                "Inspect this Claude ConPTY screen read-only in the terminal drawer",
                                            )))
                                            .on_click(cx.listener(move |wb, _, window, cx| {
                                                wb.open_claude_pty_preview(Some(sid.clone()), window, cx);
                                            }))
                                            .child(icon("eye", 12., theme::p().ICON))
                                            .child(l.t("实时终端", "Live PTY")),
                                    )
                                }),
                        )
                    }),
            );
        }

        if pop.anchor_bottom {
            Some(
                div()
                    .id("composer-member-pop-wrap")
                    .absolute()
                    .left(px(10.))
                    .bottom(relative(1.))
                    .pb(px(6.))
                    .child(card)
                    .into_any_element(),
            )
        } else {
            Some(
                div()
                    .absolute()
                    .top(px(56.))
                    .right(px(16.))
                    .child(card)
                    .into_any_element(),
            )
        }
    }

    /// Floating four-mode collaboration selector anchored above the composer toolbar.
    fn render_collab_mode_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.collab_popover_open {
            return None;
        }
        let rv = self.room.as_ref()?;
        let l = self.lang;
        let current = rv.room.collab_mode;
        let arbiter_on = Self::engine(cx).config_snapshot().arbiter.is_enabled();
        let supports_iso =
            rv.room.supports_isolated_git() && rv.room.edit_mode == parley_core::RoomEditMode::Isolated;

        let options: [(RoomCollabMode, &'static str, &str, &str, u32); 4] = [
            (
                RoomCollabMode::Auto,
                "brain",
                l.t("自动（裁判）", "Auto (Arbiter)"),
                if arbiter_on {
                    l.t(
                        "由裁判自动判别每轮用讨论、并行开发、顺序接力或单点回复，支持直接止损与防重复返工。",
                        "Arbiter picks discuss, parallel dev, sequential relay, or single target each turn, with direct stop-loss and anti-rework.",
                    )
                } else {
                    l.t(
                        "当前裁判未开启（将按默认并行讨论运行）；可在「设置 → 代理与登录」开启本机 CLI 或外部 API 裁判。",
                        "Arbiter is currently off (falls back to parallel discuss); enable CLI or API arbiter in Settings → Agents & login.",
                    )
                },
                if arbiter_on { theme::p().BLUE_INK } else { theme::p().MUTED },
            ),
            (
                RoomCollabMode::Discuss,
                "messages",
                l.t("并行讨论（盲评出主意）", "Parallel discuss (blind brainstorm)"),
                l.t(
                    "全员同时独立思考，互不偷看本轮对方回复（0 锚定污染），只读不改文件。",
                    "All members think in parallel without seeing each other's reply (zero anchor bias, read-only).",
                ),
                theme::p().BLUE_INK,
            ),
            (
                RoomCollabMode::ParallelDev,
                "wrench",
                l.t("并行开发（分工并发写）", "Parallel dev (concurrent coding)"),
                if supports_iso {
                    l.t(
                        "全员在各自 Git 隔离分支同时写代码，构建/Diff/撤回完全零冲突。",
                        "Members code simultaneously on isolated Git worktrees with zero build or diff conflicts.",
                    )
                } else {
                    l.t(
                        "全员同时写代码提速；共享目录自动约束各自按分工文件边界修改、避免并发构建。",
                        "Members code simultaneously for speed; shared folder enforces file-boundary hints (avoid concurrent builds).",
                    )
                },
                theme::p().GREEN_INK,
            ),
            (
                RoomCollabMode::SequentialDev,
                "repeat",
                l.t("顺序接力（交替排队写）", "Sequential relay (turn-by-turn)"),
                l.t(
                    "逐个排队修改，后一位看到前一位最新代码与回复（适合联调修 Bug 或改同一批文件）。",
                    "Runs one by one so later peers see earlier edits and replies (best for shared-file integration).",
                ),
                theme::p().AMBER_INK,
            ),
        ];

        let mut card = div()
            .id("collab-mode-popover")
            .occlude()
            .w(px(376.))
            .max_w(relative(0.94))
            .p(px(8.))
            .rounded(px(theme::p().R_CARD + 2.))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(4.))
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                if wb.collab_popover_open {
                    wb.collab_popover_open = false;
                    wb.collab_popover_dismissed = Some(std::time::Instant::now());
                    cx.notify();
                }
            }))
            .child(
                div()
                    .px(px(6.))
                    .py(px(3.))
                    .text_size(px(theme::p().TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(theme::p().MUTED))
                    .child(l.t("协作模式（随时可切，立即生效）", "Collaboration mode (switch anytime)")),
            );

        for (ix, (mode, ic, title, desc, accent)) in options.into_iter().enumerate() {
            let active = mode == current;
            card = card.child(
                div()
                    .id(("collab-opt", ix))
                    .flex()
                    .items_start()
                    .gap(px(9.))
                    .px(px(9.))
                    .py(px(8.))
                    .rounded(px(theme::p().R_CONTROL))
                    .border_1()
                    .border_color(c(if active {
                        theme::p().FOCUS_BORDER
                    } else {
                        theme::p().BORDER_SOFT
                    }))
                    .bg(c(if active {
                        theme::p().SELECTED
                    } else {
                        theme::p().BG
                    }))
                    .cursor_pointer()
                    .when(!active, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.collab_popover_open = false;
                        wb.set_room_collab_mode(mode, cx);
                        cx.notify();
                    }))
                    .child(div().pt(px(2.)).flex_none().child(icon(ic, 14., accent)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(theme::p().TEXT_SM))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c(theme::p().TEXT))
                                            .child(title.to_string()),
                                    )
                                    .when(active, |d| {
                                        d.child(icon("check", 13., theme::p().BLUE_INK))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::p().TEXT_XS))
                                    .line_height(px(16.))
                                    .text_color(c(theme::p().MUTED))
                                    .child(desc.to_string()),
                            ),
                    ),
            );
        }

        Some(
            div()
                .id("collab-mode-pop-wrap")
                .absolute()
                .left(px(10.))
                .bottom(relative(1.))
                .pb(px(6.))
                .child(card)
                .into_any_element(),
        )
    }

    /// Shown when auto-relay stopped handing turns to Claude because its five-hour quota passed
    /// the brake (90%). "继续" sends `@Claude 继续`, which runs Claude with everything it missed.
    fn render_quota_pause_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rv = self.room.as_ref()?;
        let room_id = rv.room.room_id.clone();
        let pause = *self.quota_paused.get(&room_id)?;
        // Nothing to continue in an archived room or without an enabled Claude; and once the
        // five-hour window has reset the pause no longer applies.
        let claude_enabled = rv.member(Vendor::Claude).is_some_and(|m| m.enabled);
        let window_reset = !pause.still_current(chrono::Utc::now().timestamp().max(0) as u64);
        if rv.room.archived || !claude_enabled || window_reset {
            return None;
        }
        let (util, resets_at) = (pause.util, pause.resets_at);
        let l = self.lang;
        let pct = (util * 100.0).round() as i64;
        let reset_txt = quota_reset_clock(resets_at);
        let text = match (l, reset_txt) {
            (Lang::Zh, Some(t)) => format!(
                "Claude 的 5 小时额度已用 {pct}%，自动接力先停在这里（{t} 重置）。要继续就点「继续」，或者自己发消息。"
            ),
            (Lang::Zh, None) => format!(
                "Claude 的 5 小时额度已用 {pct}%，自动接力先停在这里。要继续就点「继续」，或者自己发消息。"
            ),
            (Lang::En, Some(t)) => format!(
                "Claude has used {pct}% of its five-hour quota, so auto-relay paused here (resets {t}). Click Continue or send a message to go on."
            ),
            (Lang::En, None) => format!(
                "Claude has used {pct}% of its five-hour quota, so auto-relay paused here. Click Continue or send a message to go on."
            ),
        };
        let rid_go = room_id.clone();
        let rid_close = room_id;
        let row = div()
            .w_full()
            .max_w(px(COL))
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(brand(Vendor::Claude, 15.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().AMBER_INK))
                    .child(text),
            )
            .child(
                small_btn("quota-pause-dismiss", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.quota_paused.remove(&rid_close);
                        wb.auto_relay_cap_paused.remove(&rid_close);
                        // Also in the engine, or a window rebuilt from the tray brings it back.
                        Self::engine(cx).dismiss_quota_pause(&rid_close);
                        cx.notify();
                    }))
                    .child(l.t("知道了", "Dismiss")),
            )
            .child(
                small_solid("quota-pause-continue", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        // Taking the entry out first also swallows a second click in the same frame.
                        let Some(pause) = wb.quota_paused.remove(&rid_go) else {
                            return;
                        };
                        wb.auto_relay_cap_paused.remove(&rid_go);
                        Self::engine(cx).dismiss_quota_pause(&rid_go);
                        // Viewing an older slice (search jump): `dispatch` reloads latest in its
                        // `Ok` callback once `send_room_message` has committed to SQLite.
                        if let Some(rv) = wb.room.as_mut() {
                            if rv.room.room_id == rid_go && !rv.has_newer {
                                rv.list.set_follow_mode(FollowMode::Tail);
                            }
                        }
                        // Continue in the mode of the relay that was skipped (a write relay started
                        // from a Discuss room stays a write turn), not the room's default mode.
                        let req = SendRoomMessageRequest {
                            room_id: rid_go.clone(),
                            text: wb.lang.t("@Claude 继续", "@Claude continue").to_string(),
                            targets: vec![Vendor::Claude],
                            allow_write: pause.write,
                            reply_to_msg_id: None,
                            files: Vec::new(),
                            images: Vec::new(),
                            timeout_sec: None,
                            collab_mode: Some(if pause.write {
                                RoomCollabMode::SequentialDev
                            } else {
                                RoomCollabMode::Discuss
                            }),
                        };
                        wb.dispatch(req, None, cx);
                        cx.notify();
                    }))
                    .child(l.t("继续", "Continue")),
            );
        Some(
            div()
                .id("quota-pause-banner")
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
                .child(row)
                .into_any_element(),
        )
    }

    /// Shown when auto-relay stopped handing turns to Claude because its unattended per-chain
    /// auto-relay guardrail (`claude_auto_relay_max_rounds`) was reached. "继续" sends
    /// `@Claude 继续` preserving the skipped turn's readonly/write mode.
    fn render_auto_relay_cap_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rv = self.room.as_ref()?;
        let room_id = rv.room.room_id.clone();
        let pause = self.auto_relay_cap_paused.get(&room_id)?.clone();
        let claude_enabled = rv.member(Vendor::Claude).is_some_and(|m| m.enabled);
        if rv.room.archived || !claude_enabled {
            return None;
        }
        let l = self.lang;
        let text = format_auto_relay_cap_banner_text(pause.rounds, pause.cap, l);
        let rid_go = room_id.clone();
        let rid_close = room_id;
        let row = div()
            .w_full()
            .max_w(px(COL))
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(brand(Vendor::Claude, 15.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().AMBER_INK))
                    .child(text),
            )
            .child(
                small_btn("auto-relay-cap-dismiss", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.auto_relay_cap_paused.remove(&rid_close);
                        Self::engine(cx).dismiss_auto_relay_cap_pause(&rid_close);
                        cx.notify();
                    }))
                    .child(l.t("知道了", "Dismiss")),
            )
            .child(
                small_solid("auto-relay-cap-continue", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        // Taking the entry out first also swallows a second click in the same frame.
                        let Some(pause) = wb.auto_relay_cap_paused.remove(&rid_go) else {
                            return;
                        };
                        Self::engine(cx).dismiss_auto_relay_cap_pause(&rid_go);
                        // Viewing an older slice (search jump): `dispatch` reloads latest in its
                        // `Ok` callback once `send_room_message` has committed to SQLite.
                        if let Some(rv) = wb.room.as_mut() {
                            if rv.room.room_id == rid_go && !rv.has_newer {
                                rv.list.set_follow_mode(FollowMode::Tail);
                            }
                        }
                        let req = SendRoomMessageRequest {
                            room_id: rid_go.clone(),
                            text: wb.lang.t("@Claude 继续", "@Claude continue").to_string(),
                            targets: vec![Vendor::Claude],
                            allow_write: pause.write,
                            reply_to_msg_id: None,
                            files: Vec::new(),
                            images: Vec::new(),
                            timeout_sec: None,
                            collab_mode: Some(if pause.write {
                                RoomCollabMode::SequentialDev
                            } else {
                                RoomCollabMode::Discuss
                            }),
                        };
                        wb.dispatch(req, None, cx);
                        cx.notify();
                    }))
                    .child(l.t("继续", "Continue")),
            );
        Some(
            div()
                .id("auto-relay-cap-banner")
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
                .child(row)
                .into_any_element(),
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

    pub(crate) fn set_room_collab_mode(&mut self, mode: RoomCollabMode, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_mut() else { return };
        if rv.room.collab_mode == mode {
            return;
        }
        let prev_mode = rv.room.collab_mode;
        let id = rv.room.room_id.clone();
        let id_check = id.clone();
        rv.room.collab_mode = mode;
        cx.notify();
        self.run_blocking(
            cx,
            move |eng| {
                eng.update_room(
                    &id,
                    UpdateRoomRequest {
                        collab_mode: Some(mode),
                        ..Default::default()
                    },
                )
            },
            move |wb, res, cx| match res {
                Ok(room) => {
                    if wb.current_room_id() == Some(room.room_id.as_str()) {
                        if let Some(rv) = wb.room.as_mut() {
                            rv.room = room;
                        }
                        wb.update_placeholder(cx);
                    }
                    wb.reload_rooms(cx);
                }
                Err(e) => {
                    if let Some(rv) = wb.room.as_mut().filter(|rv| rv.room.room_id == id_check) {
                        if rv.room.collab_mode == mode {
                            rv.room.collab_mode = prev_mode;
                        }
                    }
                    wb.notify_user(Tone::Danger, e);
                }
            },
        );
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

    pub(crate) fn toggle_member(&mut self, v: Vendor, cx: &mut Context<Self>) {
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
        if v == Vendor::Claude && enabled {
            self.auto_relay_cap_paused.remove(&id);
        }
        let id_check = id.clone();
        self.run_blocking(
            cx,
            move |eng| {
                eng.update_room_member(
                    &id,
                    v,
                    parley_core::UpdateRoomMemberRequest {
                        enabled: Some(!enabled),
                        ..Default::default()
                    },
                )
            },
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
        let rv = self.room.as_ref().expect("room open");
        let state = rv.list.clone();
        let has_newer = rv.has_newer;
        let replying_here = !self.replying_in(&rv.room.room_id).is_empty();
        let away = has_newer || (!state.is_following_tail() && state.is_scrolled_to_end() == Some(false));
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
                            .occlude()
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
                            .on_click(cx.listener(move |wb, _, _, cx| wb.jump_to_latest(cx)))
                            .when(replying_here, |d| d.child(live_dot()))
                            .child(icon("arrow-down", 13., theme::p().ICON))
                            .child(if has_newer {
                                l.t("回到最新消息", "Back to latest")
                            } else {
                                l.t("回到最新", "Jump to latest")
                            }),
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
            let folder_name = format::repo_name(&room.repo_path);
            if !room.is_git_repo {
                match l {
                    Lang::Zh => format!("{made} 创建 · 工作文件夹 {folder_name}"),
                    Lang::En => format!("Created {made} · folder {folder_name}"),
                }
            } else {
                let mode = if !room.has_git_head || room.edit_mode == parley_core::RoomEditMode::Direct {
                    l.t("直接改", "direct edit")
                } else {
                    l.t("隔离分支", "isolated branches")
                };
                if room.base_branch.is_empty() {
                    match l {
                        Lang::Zh => format!("{made} 创建 · 绑定 {folder_name} · {mode}"),
                        Lang::En => format!("Created {made} · bound to {folder_name} · {mode}"),
                    }
                } else {
                    match l {
                        Lang::Zh => format!("{made} 创建 · 绑定 {folder_name}（{}）· {mode}", room.base_branch),
                        Lang::En => format!("Created {made} · bound to {folder_name} ({}) · {mode}", room.base_branch),
                    }
                }
            }
        } else {
            match l {
                Lang::Zh => format!("{made} 创建 · 默认工作区（可随时绑定本地文件夹）"),
                Lang::En => format!("Created {made} · default room workspace (optional folder)"),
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
        if rv.msgs.is_empty() && rv.active_runs.is_empty() {
            let enabled = rv.enabled_members();
            let n = enabled.len();
            let unready: Vec<(Vendor, bool)> = self
                .doctor
                .ready()
                .map(|rep| {
                    enabled
                        .iter()
                        .filter_map(|&v| {
                            let d = rep.vendors.get(v.as_str())?;
                            if !d.available {
                                Some((v, false))
                            } else if d.auth_initialized == Some(false) {
                                Some((v, true))
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();

            let mut intro_card = div()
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
                .child(div().flex().items_center().gap(px(8.)).children(enabled.iter().map(|v| brand(*v, 16.))).child(match l {
                    Lang::Zh => format!("直接说话，群里的 {n} 位都会回复；用 @ 只叫某一位。"),
                    Lang::En => format!("Just talk: all {n} members reply. Use @ to ask only one."),
                }))
                .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(if rv.room.supports_isolated_git() && rv.room.edit_mode == parley_core::RoomEditMode::Isolated {
                    l.t(
                        "随时可以直接讨论或改代码；隔离分支模式下每家改动都会出卡片，合并前可看 Diff。点右上角打开群信息。",
                        "Discuss or edit code anytime; in isolated branch mode each member's edits arrive as reviewable diff cards. Open Room info from the top right.",
                    )
                } else {
                    l.t(
                        "随时可以直接讨论或改代码，无需手动切开关或强制 @；每轮改动自动生成 Diff 卡片并支持一键撤回。",
                        "Discuss or edit code anytime with no toggle or mandatory @mention; every change produces a diff card with one-click revert.",
                    )
                }));

            if !unready.is_empty() {
                let mut warn_row = div()
                    .mt(px(4.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().AMBER_INK))
                    .child(icon("alert", 13., theme::p().AMBER_INK))
                    .child(l.t("部分已启用成员尚未就绪：", "Some enabled members need setup:"));
                for (v, can_login) in unready {
                    if can_login {
                        warn_row = warn_row.child(
                            small_btn(("intro-login", v as usize), false)
                                .on_click(cx.listener(move |wb, _, window, cx| wb.open_vendor_login(v, window, cx)))
                                .child(brand(v, 13.))
                                .child(match l {
                                    Lang::Zh => format!("登录 {}", format::member_name(v)),
                                    Lang::En => format!("Sign in {}", format::member_name(v)),
                                }),
                        );
                    } else {
                        warn_row = warn_row.child(
                            small_btn(("intro-missing", v as usize), true)
                                .on_click(cx.listener(|wb, _, window, cx| wb.open_settings_tab(SettingsTab::Agents, window, cx)))
                                .child(brand(v, 13.))
                                .child(match l {
                                    Lang::Zh => format!("{} 未安装", format::member_name(v)),
                                    Lang::En => format!("{} missing", format::member_name(v)),
                                }),
                        );
                    }
                }
                intro_card = intro_card.child(warn_row);
            }
            col = col.child(intro_card);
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
        let highlighted = self.highlighted_msg.map(|(mid, _)| mid) == Some(id);
        let md_callbacks = self
            .markdown_callbacks(cx)
            .with_selection(self.chat_selection.clone(), id);

        // Compact visual dividers for `/clear` and discarded changes, and collapsible system
        // cards for `fork_summary`.
        if rec.sender == RoomSender::System {
            if let Some(att) = rec.attachment.as_ref() {
                if att.kind == "context_clear"
                    || att.kind == "context_compact"
                    || att.kind == "change_discarded"
                {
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
                if att.kind == "arbiter_decision" {
                    let arbiter_choices = m.choices();
                    let capsule_md = if arbiter_choices.is_some() {
                        super::choices::extract_choices_from_markdown(&rec.content_md, false).0
                    } else {
                        rec.content_md.clone()
                    };
                    let (capsule_text, full_tip, is_stop_loss) =
                        format_arbiter_capsule(&att.summary, &capsule_md, l);
                    let is_write_upgrade =
                        !is_stop_loss && is_write_upgrade_capsule(&att.summary, &capsule_md);
                    let (bg, line, fg) = if is_stop_loss {
                        (theme::p().AMBER_TINT, theme::p().AMBER_LINE, theme::p().AMBER_INK)
                    } else if is_write_upgrade {
                        (theme::p().GREEN_TINT, theme::p().GREEN_LINE, theme::p().GREEN_INK)
                    } else {
                        (theme::p().SUBTLE, theme::p().BORDER_SOFT, theme::p().MUTED)
                    };
                    let capsule = div()
                        .id(("arbiter-capsule", id as usize))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .max_w(px(660.))
                        .px(px(10.))
                        .py(px(4.))
                        .rounded(px(theme::p().R_CONTROL + 4.))
                        .bg(c(bg))
                        .border_1()
                        .border_color(c(line))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(fg))
                        .tooltip(tip(full_tip))
                        .child(icon("brain", 12., fg))
                        .child(div().min_w(px(0.)).truncate().child(capsule_text));
                    if let Some(ext) = arbiter_choices.as_ref() {
                        return div()
                            .id(("msg", id as usize))
                            .flex()
                            .flex_col()
                            .items_center()
                            .py(px(6.))
                            .child(capsule)
                            .child(
                                div()
                                    .w_full()
                                    .max_w(px(660.))
                                    .child(self.render_choice_card(
                                        id,
                                        super::choices::ChoiceCardOwner::Arbiter,
                                        ext,
                                        cx,
                                    )),
                            )
                            .into_any_element();
                    }
                    return div()
                        .id(("msg", id as usize))
                        .flex()
                        .items_center()
                        .justify_center()
                        .py(px(6.))
                        .child(capsule)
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
                                    .child(markdown::render_markdown_with_callbacks(&m.blocks(), l, md_callbacks)),
                            )
                        })
                        .into_any_element();
                }
            }
        }

        // User messages render right-aligned in a distinctive WeChat-style accent bubble.
        if rec.sender == RoomSender::User {
            let mut meta = format::when(&rec.created_at);
            let to = if rec.mentions.is_empty() {
                l.t("发给全部成员", "to everyone").to_string()
            } else {
                let names: Vec<&str> = rec.mentions.iter().map(|v| format::member_name(*v)).collect();
                match l {
                    Lang::Zh => format!("发给 {}", names.join("、")),
                    Lang::En => format!("to {}", names.join(", ")),
                }
            };
            meta = format!("{meta} · {to}");

            let copy_text = m.text().to_string();
            let copy_key = format!("msg-{id}");
            let copied = self.is_copied(&copy_key);
            let confirming_del = self.confirm == Some((id, "delete_turn"));
            let confirming_rewind = self.confirm == Some((id, "rewind_here"));
            let deleting = self.busy.contains(&(id, "delete"));
            let rewinding = self.busy.contains(&(id, "rewind"));
            let room_busy = self.is_room_busy(&rv.room.room_id);
            let turn_active = rv.has_active_descendant(id);
            let archived = rv.room.archived;

            // Count later user turns & unsettled code cards from `id` onward (in committed display order)
            // for smart rewind confirmation. Always require confirmation in historical windows (`has_newer`)
            // because unseen newer messages & edits after the loaded window will also be reverted.
            let my_key = super::committed_order_key(rec);
            let mut later_user_turns = 0usize;
            let mut unsettled_code_cards = 0usize;
            let mut tail_msgs = 0usize;
            for other in rv
                .msgs
                .iter()
                .filter(|m| super::committed_order_key(&m.rec) >= my_key)
            {
                tail_msgs += 1;
                if other.rec.msg_id != id && other.rec.sender == RoomSender::User {
                    later_user_turns += 1;
                }
                if let Some(att) = other.rec.attachment.as_ref() {
                    let unsettled = match att.kind.as_str() {
                        "code_change" => match att.edit_mode {
                            parley_core::RoomEditMode::Isolated => !att.merged && att.unblocked_action != "discard",
                            parley_core::RoomEditMode::Direct => !att.reverted && !att.direct_snapshot_path.is_empty(),
                        },
                        "safety_blocked" | "readonly_violation" => !att.reverted && !att.direct_snapshot_path.is_empty(),
                        _ => false,
                    };
                    if unsettled {
                        unsettled_code_cards += 1;
                    }
                }
            }
            let needs_rewind_confirm =
                rv.has_newer || later_user_turns > 0 || unsettled_code_cards > 0;

            let mut user_acts = div()
                .flex()
                .items_center()
                .gap(px(4.))
                .when(!confirming_del && !confirming_rewind && !copied, |d| {
                    d.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.))
                });

            if confirming_rewind {
                let confirm_lbl = if rewinding {
                    l.t("撤回中…", "Rewinding…").to_string()
                } else if rv.has_newer && unsettled_code_cards > 0 {
                    match l {
                        Lang::Zh => format!("确认撤回（含窗口外更新消息及至少 {unsettled_code_cards} 处代码改动）"),
                        Lang::En => format!("Confirm rewind (includes unseen newer messages & {unsettled_code_cards}+ edits)"),
                    }
                } else if rv.has_newer {
                    l.t(
                        "确认撤回（将同步撤销窗口外更新的消息与代码改动）",
                        "Confirm rewind (will also revert unseen newer messages & edits)",
                    )
                    .to_string()
                } else if unsettled_code_cards > 0 {
                    match l {
                        Lang::Zh => format!("确认撤回（还原 {unsettled_code_cards} 处代码）"),
                        Lang::En => format!("Confirm rewind (revert {unsettled_code_cards} edits)"),
                    }
                } else {
                    match l {
                        Lang::Zh => format!("确认撤回此条及后续共 {tail_msgs} 条"),
                        Lang::En => format!("Confirm rewind ({tail_msgs} messages)"),
                    }
                };
                user_acts = user_acts
                    .when(!rewinding, |d| {
                        d.child(
                            small_btn("rewind-cancel", true)
                                .h(px(22.))
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    wb.set_confirm(None);
                                    cx.notify();
                                }))
                                .child(l.t("取消", "Cancel")),
                        )
                    })
                    .child(
                        small_solid("rewind-confirm", true)
                            .h(px(22.))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                wb.set_confirm(None);
                                wb.rewind_message(id, cx);
                            }))
                            .child(confirm_lbl),
                    );
            } else if confirming_del {
                user_acts = user_acts
                    .when(!deleting, |d| {
                        d.child(
                            small_btn("del-turn-cancel", true)
                                .h(px(22.))
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    wb.set_confirm(None);
                                    cx.notify();
                                }))
                                .child(l.t("取消", "Cancel")),
                        )
                    })
                    .child(
                        small_solid("del-turn-confirm", true)
                            .h(px(22.))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                wb.set_confirm(None);
                                wb.delete_message(id, DeleteMessageScope::Turn, false, cx);
                            }))
                            .child(if deleting { l.t("删除中…", "Deleting…") } else { l.t("确认删除本轮", "Delete turn") }),
                    );
            } else {
                let has_copy_text = !copy_text.trim().is_empty();
                user_acts = user_acts
                    .when(has_copy_text, |d| {
                        d.child(
                            small_btn("copy-own", true)
                                .h(px(22.))
                                .px(px(6.))
                                .tooltip(tip(l.t("复制", "Copy")))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                    wb.mark_copied(copy_key.clone(), cx);
                                }))
                                .child(icon(if copied { "check" } else { "copy" }, 12., if copied { theme::p().GREEN_INK } else { theme::p().ICON }))
                                .when(copied, |d| d.child(l.t("已复制", "Copied"))),
                        )
                    })
                    .when(!archived && !turn_active, |d| {
                        d.child(
                            small_btn("edit-resend", true)
                                .h(px(22.))
                                .px(px(6.))
                                .tooltip(tip(l.t("编辑并重发：先在输入框修改，发送时才替换本轮并重置受影响会话", "Edit & resend: edit in composer; replaces this turn and resets affected sessions on send")))
                                .on_click(cx.listener(move |wb, _, window, cx| wb.edit_and_resend(id, window, cx)))
                                .child(icon("pencil", 12., theme::p().ICON))
                                .child(l.t("编辑重发", "Edit")),
                        )
                    })
                    .when(!archived, |d| {
                        d.child(
                            small_btn("fork-here", true)
                                .h(px(22.))
                                .px(px(6.))
                                .tooltip(tip(l.t("从此条消息分叉一个新群", "Fork a new room up to this message")))
                                .on_click(cx.listener(move |wb, _, _, cx| wb.fork_from_message(id, cx)))
                                .child(icon("git-branch", 12., theme::p().ICON))
                                .child(l.t("从此分叉", "Fork")),
                        )
                    })
                    .when(!archived && !turn_active && !room_busy, |d| {
                        d.child(
                            small_btn("del-turn", true)
                                .h(px(22.))
                                .px(px(6.))
                                .text_color(c(theme::p().RED_TEXT))
                                .tooltip(tip(l.t("删除这条提问及本轮回复（同步清理底层会话）", "Delete this prompt and its replies (cleans vendor sessions)")))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.set_confirm(Some((id, "delete_turn")));
                                    cx.notify();
                                }))
                                .child(icon("trash", 12., theme::p().RED_TEXT)),
                        )
                    });
            }

            let meta_row = div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .min_h(px(22.))
                .mt(px(3.))
                .mb(px(4.))
                .child(user_acts)
                .child(div().flex_none().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(meta))
                .child(div().flex_none().text_size(px(theme::p().TEXT_MD)).font_weight(FontWeight::SEMIBOLD).child(l.t("你", "You")));

            let has_images = !rec.images.is_empty();
            let has_text = !m.text().trim().is_empty();
            let mut bubble = div()
                .flex()
                .flex_col()
                .min_w(px(0.))
                .max_w(relative(0.82))
                .px(px(14.))
                .py(px(9.))
                .rounded(px(12.))
                .rounded_tr(px(4.))
                .bg(c(theme::p().USER_BUBBLE_BG))
                .border_1()
                .border_color(c(theme::p().USER_BUBBLE_BORDER))
                .font_family(theme::p().FONT_UI)
                .text_size(px(14.))
                .line_height(px(22.))
                .text_color(c(theme::p().USER_BUBBLE_TEXT));
            if has_images {
                let imgs_el = self.render_message_images(id, &rv.room.room_id, &rec.images, cx);
                bubble = bubble.child(if has_text { imgs_el.mb(px(6.)) } else { imgs_el });
            }
            if has_text || !has_images {
                bubble = bubble.child(markdown::render_markdown_with_callbacks(&m.blocks(), l, md_callbacks));
            }

            // Always-accessible Gemini-style rewind hook (`↩`) sitting right beside the user bubble.
            let rewind_hook = (!archived && !room_busy && !confirming_rewind).then(|| {
                div()
                    .id(("rewind-hook", id as usize))
                    .size(px(26.))
                    .mt(px(6.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .opacity(0.55)
                    .hover(|s| s.opacity(1.).bg(c(theme::p().HOVER)))
                    .tooltip(tip(l.t(
                        "撤回并回退到此处：同步撤回本条及之后所有回复、代码改动与底层会话，原话放回输入框",
                        "Rewind to here: withdraws this message & later turns, reverts code edits, cleans vendor sessions, and restores prompt",
                    )))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if needs_rewind_confirm {
                            wb.set_confirm(Some((id, "rewind_here")));
                            cx.notify();
                        } else {
                            wb.rewind_message(id, cx);
                        }
                    }))
                    .child(icon("rotate-ccw", 13., theme::p().ICON))
            });

            // Use a definite-width `flex_1()` column (`user_col`) + stretched `w_full()` row (`bubble_row`)
            // with `items_start()` so Taffy 0.16 always knows `bubble`'s constrained width before measuring
            // its wrapped multi-line height (preventing vertical overflow over `meta_row` or the next message).
            let bubble_row = div()
                .w_full()
                .min_w(px(0.))
                .flex()
                .items_start()
                .justify_end()
                .gap(px(6.))
                .when_some(rewind_hook, |d, h| d.child(h))
                .child(bubble);

            let user_col = div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(meta_row)
                .child(bubble_row);

            return div()
                .id(("msg", id as usize))
                .group(group)
                .w_full()
                .flex()
                .items_start()
                .gap(px(10.))
                .py(px(10.))
                .when(highlighted, |d| {
                    d.px(px(10.))
                        .mx(px(-10.))
                        .rounded(px(theme::p().R_CARD))
                        .bg(c(theme::p().BLUE_TINT))
                })
                .child(user_col)
                .child(user_avatar(28.))
                .into_any_element();
        }

        let face = match rec.sender {
            RoomSender::Vendor(v) => avatar(v, 28.),
            RoomSender::User | RoomSender::System => user_avatar(28.),
        };
        let name: SharedString = match rec.sender {
            RoomSender::User => l.t("你", "You").into(),
            RoomSender::Vendor(v) => format::member_name(v).into(),
            RoomSender::System => l.t("系统", "System").into(),
        };

        let meta = format::when(display_message_timestamp(rec));
        let mut who = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .min_h(px(22.))
            .mt(px(3.))
            .child(div().flex_none().text_size(px(theme::p().TEXT_MD)).font_weight(FontWeight::SEMIBOLD).child(name))
            .child(div().flex_none().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(meta));
        if rec.auto_round > 0 {
            who = who.child(tag(
                Some("repeat"),
                match l {
                    Lang::Zh => format!("自动 · 第 {} 轮", rec.auto_round),
                    Lang::En => format!("auto · round {}", rec.auto_round),
                },
                theme::p().BLUE_TINT,
                theme::p().BLUE_INK,
            ));
        }
        match rec.status {
            RoomMessageStatus::Queued | RoomMessageStatus::Streaming => {
                let stopping_this = self.stopping_msgs.contains(&id);
                who = who
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().BLUE_INK))
                            .child(live_dot())
                            .child(if rec.status == RoomMessageStatus::Queued {
                                l.t("排队中", "queued").to_string()
                            } else {
                                let elapsed = m
                                    .started_at
                                    .or_else(|| self.streaming_started_at.get(&id).copied())
                                    .map(|t| format::duration(t.elapsed().as_secs() as i64))
                                    .unwrap_or_else(|| {
                                        format::elapsed_since(super::active_run_effective_start_ts(rec))
                                    });
                                format!("{} {elapsed}", l.t("回复中", "replying"))
                            }),
                    )
                    .child(
                        small_btn(("stop-msg", id as usize), true)
                            .h(px(20.))
                            .px(px(6.))
                            .text_color(c(theme::p().RED_TEXT))
                            .tooltip(tip(l.t("仅停止这一位，不影响其他正在回复的成员", "Stop only this member without interrupting others")))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.stop_message(id, cx)))
                            .child(icon("square", 10., theme::p().RED_TEXT))
                            .child(if stopping_this { l.t("停止中…", "Stopping…") } else { l.t("停止", "Stop") }),
                    );
            }
            RoomMessageStatus::Cancelled => who = who.child(tag(None, l.t("已停止", "Stopped"), theme::p().SEGMENT_BG, theme::p().MUTED)),
            RoomMessageStatus::Error => who = who.child(tag(None, l.t("出错", "Error"), theme::p().RED_TINT, theme::p().RED_INK)),
            _ => {}
        }

        let mut body = div().flex_1().min_w(px(0.)).flex().flex_col().child(who);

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
                            Lang::Zh => format!("查看过程 · {} 步", rec.steps.len()),
                            Lang::En => format!("Show steps · {}", rec.steps.len()),
                        }),
                );
                if open {
                    body = body.child(step_list(&rec.steps, l));
                }
            }
        }

        let text = m.text();
        let choice_extract = m.choices();
        let blocks = m.blocks();
        let duplicate_error = rec.status == RoomMessageStatus::Error
            && !rec.error.trim().is_empty()
            && text.trim() == rec.error.trim();
        if !text.trim().is_empty() && !duplicate_error {
            let (face, size, lh) = if vendor.is_some() { theme::ai_body() } else { (theme::p().FONT_UI, 14., 23.) };
            if !blocks.is_empty() {
                body = body.child(
                    div()
                        .mt(px(3.))
                        .font_family(face)
                        .text_size(px(size))
                        .line_height(px(lh))
                        .text_color(c(theme::p().TEXT))
                        .child(markdown::render_markdown_with_callbacks(&blocks, l, md_callbacks)),
                );
            }
            if let (Some(v), Some(ext)) = (vendor, choice_extract.as_ref()) {
                body = body.child(self.render_choice_card(
                    id,
                    super::choices::ChoiceCardOwner::Vendor(v),
                    ext,
                    cx,
                ));
            }
        } else if !active && rec.status == RoomMessageStatus::Done && vendor.is_some() && rec.attachment.is_none() {
            body = body.child(div().mt(px(3.)).text_color(c(theme::p().FAINT)).child(l.t("（没有文字回复）", "(no text reply)")));
        }
        if rec.status == RoomMessageStatus::Error && !rec.error.trim().is_empty() {
            let err_text = rec.error.clone();
            body = body.child(div().mt(px(6.)).child(callout(
                Tone::Danger,
                div()
                    .text_size(px(theme::p().TEXT_SM))
                    .child(SelectableText::new(
                        BlockKey {
                            msg_id: id,
                            block_ix: 1_000_000,
                        },
                        StyledText::new(err_text.clone()),
                        err_text.into(),
                        self.chat_selection.clone(),
                    )),
            )));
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
            .when(highlighted, |d| {
                d.px(px(10.))
                    .mx(px(-10.))
                    .rounded(px(theme::p().R_CARD))
                    .bg(c(theme::p().BLUE_TINT))
            })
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
        let mut row = div().flex().flex_wrap().items_center().gap(px(6.)).mt(px(6.)).min_h(px(24.)).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT));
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

        let retrying = self.busy.contains(&(id, "retry"));
        let is_err_or_cancelled = matches!(rec.status, RoomMessageStatus::Error | RoomMessageStatus::Cancelled);
        if is_err_or_cancelled && !rv.room.archived && m.vendor().is_some() {
            let member_ctx = m
                .vendor()
                .and_then(|v| rv.member(v))
                .map(|mem| mem.last_turn_context_tokens)
                .unwrap_or(0);
            let show_compact_retry = rec.status == RoomMessageStatus::Error
                && is_rate_limit_error(&rec.error)
                && member_ctx >= 100_000;
            if show_compact_retry {
                row = row.child(
                    small_solid("compact-retry-msg", false)
                        .tooltip(tip(match l {
                            Lang::Zh => format!(
                                "先压缩当前 {} 上下文并换新会话再重试（切换账号时可省去冷建大缓存的巨额额度）",
                                format::tokens(member_ctx as i64)
                            ),
                            Lang::En => format!(
                                "Roll over the {} context into a fresh session before retrying (avoids cold cache-creation cost after switching accounts)",
                                format::tokens(member_ctx as i64)
                            ),
                        }))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.retry_message_with_compact(id, cx)))
                        .child(icon("repeat", 12., theme::p().ON_INK))
                        .child(if retrying {
                            l.t("重试中…", "Retrying…")
                        } else {
                            l.t("压缩后重试", "Compact & retry")
                        }),
                );
            }
            row = row.child(
                small_btn("retry-msg", false)
                    .tooltip(tip(l.t("原地重试这条回复（不会重复发出你的提问）", "Retry this reply in place (no duplicate user message)")))
                    .on_click(cx.listener(move |wb, _, _, cx| wb.retry_message(id, cx)))
                    .child(icon("refresh", 12., theme::p().ICON))
                    .child(if retrying { l.t("重试中…", "Retrying…") } else { l.t("重试", "Retry") }),
            );
            if let Some(v) = m.vendor().filter(|v| is_vendor_auth_error(*v, &rec.error)) {
                let cmd = default_login_cmd(v);
                row = row.child(
                    small_btn(("signin-vendor-msg", v as usize), false)
                        .tooltip(tip(match l {
                            Lang::Zh => format!("在内置终端运行 `{cmd}` 登录 {}", format::vendor_name(v)),
                            Lang::En => format!("Run `{cmd}` in the built-in terminal"),
                        }))
                        .on_click(cx.listener(move |wb, _, window, cx| wb.open_vendor_login(v, window, cx)))
                        .child(brand(v, 13.))
                        .child(match l {
                            Lang::Zh => format!("登录 {}", format::member_name(v)),
                            Lang::En => format!("Sign in {}", format::member_name(v)),
                        }),
                );
            }
        }

        let copy_text = m.text().to_string();
        let copy_key = format!("msg-{id}");
        let copied = self.is_copied(&copy_key);
        let confirming_del = self.confirm == Some((id, "delete_msg"));
        let deleting = self.busy.contains(&(id, "delete"));
        let room_busy = self.is_room_busy(&rv.room.room_id);

        let mut acts = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.))
            .when(!confirming_del && !copied, |d| {
                d.opacity(0.).group_hover(group, |s| s.opacity(1.))
            });

        if confirming_del {
            acts = acts
                .when(!deleting, |d| {
                    d.child(
                        small_btn("del-msg-cancel", true)
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.set_confirm(None);
                                cx.notify();
                            }))
                            .child(l.t("取消", "Cancel")),
                    )
                })
                .child(
                    small_solid("del-msg-confirm", true)
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            wb.set_confirm(None);
                            wb.delete_message(id, DeleteMessageScope::Single, false, cx);
                        }))
                        .child(if deleting { l.t("删除中…", "Deleting…") } else { l.t("确认删除", "Confirm delete") }),
                );
        } else {
            let has_copy_text = !copy_text.trim().is_empty();
            acts = acts.when(has_copy_text, |d| {
                d.child(
                    small_btn("copy", true)
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                            wb.mark_copied(copy_key.clone(), cx);
                        }))
                        .child(icon(if copied { "check" } else { "copy" }, 12., if copied { theme::p().GREEN_INK } else { theme::p().ICON }))
                        .child(if copied { l.t("已复制", "Copied") } else { l.t("复制", "Copy") }),
                )
            });

            // Allow regenerating/retrying a finished reply cleanly too!
            if !is_err_or_cancelled && !rv.room.archived {
                if let Some(author) = m.vendor() {
                    if rv.enabled_members().contains(&author) {
                        acts = acts.child(
                            small_btn("retry-done", true)
                                .tooltip(tip(l.t("重新生成这条回复", "Regenerate this reply")))
                                .on_click(cx.listener(move |wb, _, _, cx| wb.retry_message(id, cx)))
                                .child(icon("refresh", 12., theme::p().ICON))
                                .child(if retrying { l.t("重试中…", "Retrying…") } else { l.t("重试", "Retry") }),
                        );
                    }
                }
            }

            let card_reviews = rec.attachment.as_ref().map(|a| a.kind == "code_change" && a.edit_mode == parley_core::RoomEditMode::Isolated).unwrap_or(false);
            if let (Some(author), false) = (m.vendor(), rv.room.archived) {
                for other in rv.enabled_members().into_iter().filter(|v| *v != author && !card_reviews) {
                    let label = match l {
                        Lang::Zh => format!("让 {} 评一下", format::member_name(other)),
                        Lang::En => format!("Ask {} to review", format::member_name(other)),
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
                        Lang::Zh => format!("让 {} 按这条方案改代码", format::member_name(author)),
                        Lang::En => format!("Ask {} to implement this (code edits allowed)", format::member_name(author)),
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

            if !rv.room.archived && !room_busy {
                acts = acts.child(
                    small_btn("del-msg", true)
                        .text_color(c(theme::p().RED_TEXT))
                        .tooltip(tip(l.t("删除这条消息", "Delete this message")))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            wb.set_confirm(Some((id, "delete_msg")));
                            cx.notify();
                        }))
                        .child(icon("trash", 12., theme::p().RED_TEXT)),
                );
            }
        }
        row.child(acts)
    }

    // --- live activity dock (Option A: in-flight runs pinned above composer) ---

    fn render_live_activity_dock(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let rv = self.room.as_ref()?;
        if rv.active_runs.is_empty() {
            return None;
        }
        let l = self.lang;
        let run_count = rv.active_runs.len();
        let streaming_count = rv
            .active_runs
            .iter()
            .filter(|m| m.rec.status == RoomMessageStatus::Streaming)
            .count();
        let queued_count = run_count.saturating_sub(streaming_count);

        let mut dock_card = div()
            .id("live-activity-dock")
            .w_full()
            .max_w(px(COL))
            .min_w(px(0.))
            .rounded(px(theme::p().R_CARD + 2.))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .bg(c(theme::p().SUBTLE))
            .overflow_hidden()
            .flex()
            .flex_col();

        if run_count > 1 {
            let summary = match (streaming_count > 0, queued_count > 0, l) {
                (true, true, Lang::Zh) => format!("进行中 · {streaming_count} 回复中 · {queued_count} 排队中"),
                (true, false, Lang::Zh) => format!("进行中 · {streaming_count} 位成员回复中"),
                (false, true, Lang::Zh) => format!("排队中 · {queued_count} 位成员等待执行"),
                (true, true, Lang::En) => format!("In progress · {streaming_count} replying · {queued_count} queued"),
                (true, false, Lang::En) => format!("In progress · {streaming_count} replying"),
                (false, true, Lang::En) => format!("Queued · {queued_count} waiting"),
                (false, false, _) => String::new(),
            };
            dock_card = dock_card.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(6.))
                    .h(px(26.))
                    .px(px(12.))
                    .border_b_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .text_size(px(theme::p().TEXT_XS))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(theme::p().MUTED))
                    .child(live_dot())
                    .child(summary),
            );
        }

        let multi = run_count > 1;
        let mut runs_list = div()
            .id("live-activity-dock-list")
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .max_h(px(300.))
            .overflow_y_scroll();

        for (ix, m) in rv.active_runs.iter().enumerate() {
            runs_list = runs_list.child(self.render_active_run_item(m, ix > 0, multi, cx));
        }

        dock_card = dock_card.child(runs_list);

        Some(
            div()
                .id("live-activity-dock-wrap")
                .flex_none()
                .w_full()
                .flex()
                .justify_center()
                .px(px(24.))
                .pt(px(6.))
                .pb(px(2.))
                .child(dock_card)
                .into_any_element(),
        )
    }

    fn render_active_run_item(
        &self,
        m: &ChatMsg,
        top_border: bool,
        multi: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        let rec = &m.rec;
        let id = rec.msg_id;
        let vendor = m.vendor();
        let is_streaming = rec.status == RoomMessageStatus::Streaming;
        let stopping_this = self.stopping_msgs.contains(&id);
        let steps_open = self.expanded_steps.contains(&id);
        let step_count = rec.steps.len();

        let face = match rec.sender {
            RoomSender::Vendor(v) => avatar(v, 22.),
            RoomSender::User | RoomSender::System => user_avatar(22.),
        };
        let name: SharedString = match rec.sender {
            RoomSender::Vendor(v) => format::member_name(v).into(),
            RoomSender::User => l.t("你", "You").into(),
            RoomSender::System => l.t("系统", "System").into(),
        };

        let status_el = if is_streaming {
            let elapsed = m
                .started_at
                .or_else(|| self.streaming_started_at.get(&id).copied())
                .map(|t| format::duration(t.elapsed().as_secs() as i64))
                .unwrap_or_else(|| {
                    format::elapsed_since(super::active_run_effective_start_ts(rec))
                });
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.))
                .px(px(6.))
                .h(px(20.))
                .rounded(px(4.))
                .bg(c(theme::p().BLUE_TINT))
                .text_size(px(theme::p().TEXT_XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c(theme::p().BLUE_INK))
                .child(live_dot())
                .child(format!("{} {elapsed}", l.t("回复中", "replying")))
        } else {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(5.))
                .px(px(6.))
                .h(px(20.))
                .rounded(px(4.))
                .bg(c(theme::p().SEGMENT_BG))
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().MUTED))
                .child(l.t("排队中", "queued"))
        };

        let mut header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .min_h(px(22.))
            .child(face)
            .child(
                div()
                    .flex_none()
                    .text_size(px(theme::p().TEXT_SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(theme::p().TEXT))
                    .child(name),
            )
            .child(status_el);

        if rec.auto_round > 0 {
            header = header.child(tag(
                Some("repeat"),
                match l {
                    Lang::Zh => format!("自动 · 第 {} 轮", rec.auto_round),
                    Lang::En => format!("auto · round {}", rec.auto_round),
                },
                theme::p().BLUE_TINT,
                theme::p().BLUE_INK,
            ));
        }

        header = header.child(div().flex_1());

        if step_count > 0 {
            header = header.child(
                small_btn(("dock-steps-toggle", id as usize), true)
                    .h(px(20.))
                    .px(px(6.))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().MUTED))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if !wb.expanded_steps.remove(&id) {
                            wb.expanded_steps.insert(id);
                        }
                        cx.notify();
                    }))
                    .child(icon(
                        if steps_open { "chevron-down" } else { "chevron-right" },
                        11.,
                        theme::p().FAINT,
                    ))
                    .child(match l {
                        Lang::Zh => format!("{step_count} 步"),
                        Lang::En => format!("{step_count} steps"),
                    }),
            );
        }

        header = header.child(
            small_btn(("dock-stop-msg", id as usize), true)
                .h(px(20.))
                .px(px(6.))
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().RED_TEXT))
                .tooltip(tip(l.t(
                    "仅停止这一位，不影响其他正在回复的成员",
                    "Stop only this member without interrupting others",
                )))
                .on_click(cx.listener(move |wb, _, _, cx| wb.stop_message(id, cx)))
                .child(icon("square", 10., theme::p().RED_TEXT))
                .child(if stopping_this {
                    l.t("停止中…", "Stopping…")
                } else {
                    l.t("停止", "Stop")
                }),
        );

        let mut col = div()
            .id(("dock-run", id as usize))
            .flex_shrink_0()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .px(px(12.))
            .py(px(8.))
            .bg(c(theme::p().CARD_BG))
            .when(top_border, |d| {
                d.border_t_1().border_color(c(theme::p().BORDER_SOFT))
            })
            .child(header)
            .child(activity_pill(m, l));

        if steps_open && step_count > 0 {
            col = col.child(
                div()
                    .id(("dock-step-list", id as usize))
                    .flex_shrink_0()
                    .w_full()
                    .min_w(px(0.))
                    .max_h(px(140.))
                    .overflow_y_scroll()
                    .child(step_list(&rec.steps, l)),
            );
        }

        let text = m.text();
        if !text.trim().is_empty() {
            let blocks = m.blocks();
            let choice_extract = m.choices();
            let md_callbacks = self
                .markdown_callbacks(cx)
                .with_selection(self.chat_selection.clone(), id);
            let (face_font, size, lh) = if vendor.is_some() {
                theme::ai_body()
            } else {
                (theme::p().FONT_UI, 13.5, 21.)
            };
            if !blocks.is_empty() {
                col = col.child(
                    div()
                        .id(("dock-preview", id as usize))
                        .flex_shrink_0()
                        .w_full()
                        .min_w(px(0.))
                        .max_h(px(if multi { 104. } else { 156. }))
                        .overflow_y_scroll()
                        .pt(px(2.))
                        .font_family(face_font)
                        .text_size(px((size - 0.5).max(12.5)))
                        .line_height(px((lh - 2.).max(19.)))
                        .text_color(c(theme::p().TEXT))
                        .child(markdown::render_markdown_with_callbacks(&blocks, l, md_callbacks)),
                );
            }
            if let (Some(v), Some(_)) = (vendor, choice_extract.as_ref()) {
                col = col.child(self.render_choice_card(
                    id,
                    super::choices::ChoiceCardOwner::Vendor(v),
                    &super::choices::ChoiceExtract::Streaming,
                    cx,
                ));
            }
        }

        col.into_any_element()
    }

    // --- composer ---

    fn render_composer(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
        let bound = rv.is_bound();
        let archived = rv.room.archived;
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
            names.join(if l == Lang::Zh { "、" } else { ", " }).into()
        };
        let mut toolbar = div()
            .flex()
            .flex_wrap()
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
        let draft_img_count = self.current_draft_images().len();
        let can_add_img = !archived && draft_img_count < MAX_IMAGES_PER_MESSAGE;
        toolbar = toolbar.child(
            small_btn("composer-attach-image", true)
                .text_size(px(12.5))
                .when(!can_add_img, |d| d.opacity(0.45).cursor_default())
                .tooltip(tip(if draft_img_count >= MAX_IMAGES_PER_MESSAGE {
                    match l {
                        Lang::Zh => format!("最多附带 {MAX_IMAGES_PER_MESSAGE} 张图片"),
                        Lang::En => format!("Up to {MAX_IMAGES_PER_MESSAGE} images per message"),
                    }
                } else {
                    l.t(
                        "添加图片（支持 Ctrl+V 粘贴或拖入窗口）",
                        "Attach images (also supports Ctrl+V paste or drag & drop)",
                    )
                    .to_string()
                }))
                .when(can_add_img, |d| {
                    d.on_click(cx.listener(|wb, _, _, cx| wb.pick_draft_images(cx)))
                })
                .child(icon("image", 14., theme::p().ICON))
                .child(if draft_img_count > 0 {
                    match l {
                        Lang::Zh => format!("图片 {draft_img_count}/{MAX_IMAGES_PER_MESSAGE}"),
                        Lang::En => format!("Image {draft_img_count}/{MAX_IMAGES_PER_MESSAGE}"),
                    }
                } else {
                    l.t("图片", "Image").to_string()
                }),
        );

        // Collaboration mode selector pill (`自动（裁判）` / `并行讨论` / `并行开发` / `顺序接力`).
        let cfg_snap = Self::engine(cx).config_snapshot();
        let arbiter_on = cfg_snap.arbiter.is_enabled();
        let collab_mode = rv.room.collab_mode;
        let (cm_icon, cm_label, cm_bg, cm_fg, cm_tip) = match collab_mode {
            RoomCollabMode::Auto => (
                "brain",
                if arbiter_on {
                    l.t("自动（裁判）", "Auto")
                } else {
                    l.t("自动（裁判未开）", "Auto (off)")
                },
                if arbiter_on { theme::p().BLUE_TINT } else { theme::p().SEGMENT_BG },
                if arbiter_on { theme::p().BLUE_INK } else { theme::p().MUTED },
                if arbiter_on {
                    l.t(
                        "自动（裁判）：由裁判按轮次自动选择调度模式与目标成员，随时可手动切换覆盖。",
                        "Auto (Arbiter): arbiter routes each turn automatically. Click to override manually.",
                    )
                } else {
                    l.t(
                        "自动（裁判未开启）：当前按并行讨论运行；可在设置里启用裁判，或点击手动切换模式。",
                        "Auto (Arbiter off): falls back to parallel discuss until enabled in Settings. Click to switch.",
                    )
                },
            ),
            RoomCollabMode::Discuss => (
                "messages",
                l.t("并行讨论", "Discuss"),
                theme::p().BLUE_TINT,
                theme::p().BLUE_INK,
                l.t("并行讨论：盲评只读出主意，互不污染。点击切换协作模式。", "Parallel discuss: blind read-only brainstorm. Click to switch."),
            ),
            RoomCollabMode::ParallelDev => (
                "wrench",
                l.t("并行开发", "Parallel dev"),
                theme::p().GREEN_TINT,
                theme::p().GREEN_INK,
                l.t("并行开发：全员同时写代码提速。点击切换协作模式。", "Parallel dev: concurrent coding. Click to switch."),
            ),
            RoomCollabMode::SequentialDev => (
                "repeat",
                l.t("顺序接力", "Sequential"),
                theme::p().AMBER_TINT,
                theme::p().AMBER_INK,
                l.t("顺序接力：逐个排队修改，后者可见前者产出。点击切换协作模式。", "Sequential relay: turn-by-turn coding. Click to switch."),
            ),
        };
        let collab_pop_on = self.collab_popover_open;
        toolbar = toolbar.child(
            div()
                .id("composer-collab-mode")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(4.))
                .h(px(26.))
                .px(px(8.))
                .rounded(px(theme::p().R_CONTROL))
                .bg(c(cm_bg))
                .border_1()
                .border_color(c(if collab_pop_on { theme::p().FOCUS_BORDER } else { theme::p().BORDER_SOFT }))
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c(cm_fg))
                .when(!archived, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.opacity(0.9))
                        .on_click(cx.listener(|wb, _, _, cx| wb.toggle_collab_popover(cx)))
                })
                .when(!collab_pop_on, |d| d.tooltip(tip(cm_tip)))
                .child(icon(cm_icon, 12.5, cm_fg))
                .child(cm_label)
                .child(icon("chevron-down", 11., cm_fg)),
        );

        // Per-enabled-member interactive Model · Effort · Context quick switcher pills.
        let open_bottom_vendor = self
            .member_popover
            .as_ref()
            .filter(|p| p.anchor_bottom)
            .map(|p| p.vendor);
        for v in rv.enabled_members() {
            let Some(m) = rv.member(v) else { continue };
            let cat = self.model_catalog_for(v);
            let (ui_model, ui_effort) = match cat {
                Some(c) => parley_core::split_saved_model_effort(c, &m.model, &m.effort),
                None => (m.model.trim().to_string(), m.effort.trim().to_string()),
            };
            let short_model = composer_short_model_label(cat, &ui_model, l);
            let eff_display = if !ui_effort.is_empty() {
                Some(ui_effort.clone())
            } else {
                default_effort_hint(cat, &ui_model)
            };
            let pill_text = match eff_display {
                Some(e) if !e.is_empty() => format!("{short_model} · {e}"),
                _ => short_model,
            };
            let warn_at = member_context_warn_at(v, &ui_model, cat, &cfg_snap);
            let ctx_toks = m.last_turn_context_tokens;
            let ctx_high = warn_at > 0 && ctx_toks >= warn_at;
            let active_pop = open_bottom_vendor == Some(v);
            let tip_text = match l {
                Lang::Zh => {
                    if ctx_toks > 0 {
                        format!(
                            "{} · {pill_text} · 当前上下文 {}（点击切换模型、强度或一键压缩）",
                            format::member_name(v),
                            format::tokens(ctx_toks as i64)
                        )
                    } else {
                        format!(
                            "{} · {pill_text}（点击切换模型或推理强度）",
                            format::member_name(v)
                        )
                    }
                }
                Lang::En => {
                    if ctx_toks > 0 {
                        format!(
                            "{} · {pill_text} · context {} (click to switch model/effort or compact)",
                            format::member_name(v),
                            format::tokens(ctx_toks as i64)
                        )
                    } else {
                        format!(
                            "{} · {pill_text} (click to switch model or reasoning effort)",
                            format::member_name(v)
                        )
                    }
                }
            };
            toolbar = toolbar.child(
                div()
                    .id(("composer-member-pill", v as usize))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.))
                    .h(px(26.))
                    .px(px(7.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(if active_pop {
                        theme::p().SELECTED
                    } else if ctx_high {
                        theme::p().AMBER_TINT
                    } else {
                        theme::p().BG
                    }))
                    .border_1()
                    .border_color(c(if active_pop {
                        theme::p().FOCUS_BORDER
                    } else if ctx_high {
                        theme::p().AMBER_LINE
                    } else {
                        theme::p().BORDER_SOFT
                    }))
                    .text_size(px(12.))
                    .text_color(c(if ctx_high { theme::p().AMBER_INK } else { theme::p().TEXT_2 }))
                    .when(!archived, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |wb, _, window, cx| {
                                wb.toggle_member_popover_at(v, true, window, cx);
                            }))
                    })
                    .when(!active_pop, |d| d.tooltip(tip(tip_text)))
                    .child(brand(v, 13.))
                    .child(div().max_w(px(148.)).truncate().child(pill_text))
                    .when(ctx_toks >= 10_000, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .px(px(4.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(c(if ctx_high { theme::p().AMBER_LINE } else { theme::p().SEGMENT_BG }))
                                .font_family(theme::p().FONT_MONO)
                                .text_size(px(10.5))
                                .text_color(c(if ctx_high { theme::p().AMBER_INK } else { theme::p().MUTED }))
                                .child(format::tokens(ctx_toks as i64)),
                        )
                    })
                    .child(icon("chevron-down", 10.5, theme::p().FAINT)),
            );
        }
        for (ix, f) in self.attach_files.iter().filter(|f| text.contains(f.as_str())).enumerate() {
            let name = f.rsplit('/').next().unwrap_or(f).to_string();
            let path_rm = f.clone();
            toolbar = toolbar.child(
                super::components::chip()
                    .id(("attached", ix))
                    .pr(px(4.))
                    .tooltip(tip(f.clone()))
                    .child(icon("file", 12., theme::p().ICON))
                    .child(div().max_w(px(150.)).truncate().child(name))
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
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                wb.remove_attached_file(&path_rm, cx);
                            }))
                            .child(icon("x", 10., theme::p().FAINT)),
                    ),
            );
        }
        let uses_isolated = rv.room.supports_isolated_git() && !direct;
        let trimmed = text.trim();
        let trimmed_low = trimmed.to_ascii_lowercase();
        let is_slash_cmd = trimmed_low == "/clear"
            || trimmed_low.starts_with("/clear ")
            || trimmed_low == "/compact"
            || trimmed_low.starts_with("/compact ");
        let dirty = self.repo_dirty.get(&rv.room.repo_path).copied().unwrap_or(0);
        let room_active =
            self.active.values().any(|(r, _)| r == &rv.room.room_id) || rv.has_active_runs();
        let room_arbiter_phase = self.room_arbiter_active_phase(&rv.room.room_id);
        let status_strip = if let Some(phase) = room_arbiter_phase {
            let note = self
                .last_arbiter_note
                .get(&rv.room.room_id)
                .filter(|n| n.phase == phase);
            let line = arbiter_checking_status_line(phase, l);
            let mut full_tip = line.to_string();
            if let Some(n) = note {
                if !n.backend_label.trim().is_empty() {
                    full_tip.push('\n');
                    full_tip.push_str(n.backend_label.trim());
                }
            }
            Some(
                div()
                    .id("arbiter-routing-hint")
                    .mx(px(10.))
                    .mb(px(6.))
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(theme::p().BLUE_TINT))
                    .border_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().BLUE_INK))
                    .tooltip(tip(full_tip))
                    .child(live_dot())
                    .child(icon("brain", 12., theme::p().BLUE_INK))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(line)),
            )
        } else if uses_isolated && dirty > 0 {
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
                        "隔离分支是从已提交的代码切出来的，看不到你还没提交的改动。需要的话先提交，或者换成「直接改」。",
                        "Isolated branches are cut from committed code, so they cannot see your uncommitted changes. Commit first if they matter, or switch the room to direct edit.",
                    )))
                    .child(icon("alert", 12., theme::p().AMBER_INK))
                    .child(div().flex_1().min_w(px(0.)).child(match l {
                        Lang::Zh => format!("有 {dirty} 个未提交改动，隔离分支里看不到"),
                        Lang::En if dirty == 1 => "1 uncommitted change won't be visible on isolated branches".to_string(),
                        Lang::En => format!("{dirty} uncommitted changes won't be visible on isolated branches"),
                    })),
            )
        } else if room_active {
            self.last_arbiter_note
                .get(&rv.room.room_id)
                .filter(|note| {
                    !(note.phase == "stop_loss" && note.decision.eq_ignore_ascii_case("keep"))
                })
                .map(|note| {
                let text_src = if !note.summary.trim().is_empty() {
                    note.summary.as_str()
                } else {
                    note.reason.as_str()
                };
                let (line, mut full_tip, is_sl) =
                    format_arbiter_capsule(&note.phase, text_src, l);
                let is_write_upgrade = !is_sl
                    && (matches!(
                        note.decision.as_str(),
                        "start_parallel_dev" | "start_sequential_dev"
                    ) || is_write_upgrade_capsule(&note.phase, text_src));
                if !note.reason.trim().is_empty() && note.reason.trim() != full_tip.trim() {
                    full_tip.push('\n');
                    full_tip.push_str(note.reason.trim());
                }
                if !note.backend_label.trim().is_empty() {
                    full_tip.push_str(&format!(
                        "\n{} · {} ms{}",
                        note.backend_label,
                        note.latency_ms,
                        if note.used_fallback {
                            l.t("（已安全回退）", " (fallback)")
                        } else {
                            ""
                        }
                    ));
                }
                let (bg, border, fg) = if is_sl {
                    (theme::p().AMBER_TINT, theme::p().AMBER_LINE, theme::p().AMBER_INK)
                } else if is_write_upgrade {
                    (theme::p().GREEN_TINT, theme::p().GREEN_LINE, theme::p().GREEN_INK)
                } else {
                    (theme::p().SUBTLE, theme::p().BORDER_SOFT, theme::p().MUTED)
                };
                div()
                    .id("arbiter-live-hint")
                    .mx(px(10.))
                    .mb(px(6.))
                    .px(px(9.))
                    .py(px(4.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(bg))
                    .border_1()
                    .border_color(c(border))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(fg))
                    .tooltip(tip(full_tip))
                    .child(icon("brain", 12., fg))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(line))
            })
        } else {
            None
        };
        let wide_hint = window.viewport_size().width >= px(1020.);
        let can_send = (!empty || draft_img_count > 0) && !archived && (is_slash_cmd || !targets.is_empty());
        let room_running =
            room_active || self.auto.contains_key(&rv.room.room_id) || room_arbiter_phase.is_some();
        let room_stopping = self.stopping_rooms.contains(&rv.room.room_id);
        let action_mode = composer_action_mode(room_running, can_send);
        let stop_btn = || {
            div()
                .id("composer-stop")
                .ml(px(4.))
                .size(px(30.))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(c(if room_stopping { theme::p().SUBTLE } else { theme::p().RED_TINT }))
                .border_1()
                .border_color(c(if room_stopping { theme::p().BORDER } else { theme::p().RED_LINE }))
                .tooltip(tip(if room_stopping {
                    l.t("正在停止本群回复…", "Stopping active reply…")
                } else {
                    l.t(
                        "停止本群所有正在进行的回复和自动互聊（Ctrl+.）",
                        "Stop every reply and auto-chat in this room (Ctrl+.)",
                    )
                }))
                .when(!room_stopping, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().RED_LINE)))
                        .on_click(cx.listener(|wb, _, _, cx| wb.stop_room(cx)))
                })
                .child(
                    div()
                        .size(px(10.))
                        .rounded(px(2.5))
                        .bg(c(if room_stopping { theme::p().MUTED } else { theme::p().RED_INK })),
                )
        };
        let send_btn = || {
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
                .tooltip(tip(l.t("发送（Enter）", "Send (Enter)")))
                .when(can_send, |d| {
                    d.cursor_pointer()
                        .hover(|s| s.bg(c(theme::p().SEND_HOVER)))
                        .on_click(cx.listener(|wb, _, _, cx| wb.send(cx)))
                })
                .child(icon("send", 15., theme::p().ON_INK))
        };
        toolbar = toolbar.child(div().flex_1());
        toolbar = match action_mode {
            ComposerActionMode::StopOnly => toolbar
                .child(
                    div()
                        .id("composer-stop-hint")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().FAINT))
                        .child(kbd("Ctrl+."))
                        .child(if room_stopping {
                            l.t("停止中…", "stopping…")
                        } else {
                            l.t("停止", "stop")
                        }),
                )
                .child(stop_btn()),
            ComposerActionMode::StopAndSend => toolbar
                .child(
                    div()
                        .id("composer-send-hint")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().FAINT))
                        .tooltip(tip(composer_hint_tooltip(l)))
                        .child(kbd("Enter"))
                        .child(l.t("发送", "send")),
                )
                .child(stop_btn())
                .child(send_btn()),
            ComposerActionMode::Send => toolbar
                .child(
                    div()
                        .id("composer-send-hint")
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().FAINT))
                        .tooltip(tip(composer_hint_tooltip(l)))
                        .child(kbd("Enter"))
                        .child(l.t("发送", "send"))
                        .when(wide_hint, |d| {
                            d.child("·")
                                .child(kbd("Shift+Enter"))
                                .child(l.t("换行", "newline"))
                        }),
                )
                .child(send_btn()),
        };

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
        let pending_edit_banner = self
            .pending_edit
            .as_ref()
            .filter(|pe| pe.room_id == rv.room.room_id)
            .map(|_| {
                div()
                    .id("pending-edit-banner")
                    .px(px(14.))
                    .py(px(7.))
                    .border_b_1()
                    .border_color(c(theme::p().BORDER))
                    .bg(c(theme::p().BLUE_TINT))
                    .rounded_t(px(theme::p().R_COMPOSER - 1.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().BLUE_INK))
                    .child(icon("pencil", 12., theme::p().BLUE_INK))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .child(l.t(
                                "正在编辑重发消息 · 发送后替换原轮次并重置受影响会话",
                                "Editing message · replaces original turn and resets affected sessions on send",
                            )),
                    )
                    .child(
                        small_btn("pending-edit-cancel", false)
                            .h(px(22.))
                            .px(px(8.))
                            .on_click(cx.listener(|wb, _, window, cx| {
                                wb.cancel_pending_edit(cx);
                                let fh = wb.composer.focus_handle(cx);
                                window.focus(&fh, cx);
                            }))
                            .child(l.t("取消", "Cancel")),
                    )
            });

        let draft_image_strip = self.render_draft_image_strip(&rv.room.room_id, cx);
        let input_box = div()
            .relative()
            .w_full()
            .max_w(px(COL))
            .rounded(px(theme::p().R_COMPOSER))
            .border_1()
            .border_color(c(if focused { theme::p().FOCUS_BORDER } else { theme::p().BORDER_CONTROL }))
            .bg(c(theme::p().CARD_BG))
            .shadow(shadow)
            .when_some(pending_edit_banner, |d, b| d.child(b))
            .when_some(draft_image_strip, |d, strip| d.child(strip))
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
            .when_some(self.render_mention_popover(cx), |d, p| d.child(p))
            .when_some(self.render_collab_mode_popover(cx), |d, p| d.child(p))
            .when(
                self.member_popover.as_ref().is_some_and(|p| p.anchor_bottom),
                |d| d.when_some(self.render_member_popover(cx), |d, p| d.child(p)),
            );

        let multi_choice_bar = self.render_multi_choice_bar(cx);
        let composer_col = div()
            .w_full()
            .max_w(px(COL))
            .flex()
            .flex_col()
            .when_some(multi_choice_bar, |d, bar| d.child(bar))
            .child(input_box);

        div().flex_none().w_full().flex().justify_center().px(px(24.)).pt(px(4.)).pb(px(16.)).child(composer_col)
    }

    fn render_mention_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let m = self.mention.as_ref()?;
        let has_member = m.items.iter().any(|i| matches!(i, Completion::Member(_)));
        let has_slash = m.items.iter().any(|i| matches!(i, Completion::Slash { .. }));
        let mut card = div()
            .w(px(if has_slash { 480. } else { 360. }))
            .p(px(5.))
            .rounded(px(theme::p().R_CARD + 2.))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .gap(px(1.));
        if !has_slash && has_member {
            card = card.child(
                div()
                    .px(px(8.))
                    .py(px(4.))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().FAINT))
                    .child(l.t("提到成员 · 只让被 @ 的人回复", "Mention · only those you @ reply")),
            );
        }
        let mut list_box = div()
            .id("mention-pop-list")
            .max_h(px(340.))
            .overflow_y_scroll()
            .track_scroll(&m.scroll)
            .flex()
            .flex_col()
            .gap(px(1.));
        let mut files_header = false;
        let mut prev_slash_section: Option<u8> = None;
        for (ix, item) in m.items.iter().enumerate() {
            if matches!(item, Completion::File(_)) && !files_header {
                files_header = true;
                list_box = list_box.child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.))
                        .pt(px(if has_member { 6. } else { 4. }))
                        .pb(px(4.))
                        .when(has_member, |d| d.mt(px(3.)).border_t_1().border_color(c(theme::p().BORDER)))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().FAINT))
                        .child(l.t("引用仓库里的文件", "Reference a repository file")),
                );
            }
            if let Completion::Slash { is_builtin, is_project, .. } = item {
                let sec = if *is_builtin {
                    0
                } else if *is_project {
                    1
                } else {
                    2
                };
                if prev_slash_section != Some(sec) {
                    let has_prev = prev_slash_section.is_some();
                    prev_slash_section = Some(sec);
                    let hdr = match sec {
                        0 => l.t("内置命令", "Built-in commands"),
                        1 => l.t("项目技能", "Project skills"),
                        _ => l.t("技能与插件", "Skills & plugins"),
                    };
                    list_box = list_box.child(
                        div()
                            .flex_shrink_0()
                            .px(px(8.))
                            .pt(px(if has_prev { 6. } else { 4. }))
                            .pb(px(3.))
                            .when(has_prev, |d| d.mt(px(3.)).border_t_1().border_color(c(theme::p().BORDER)))
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().FAINT))
                            .child(hdr),
                    );
                }
            }
            let on = ix == m.sel;
            let row = div()
                .id(("mention", ix))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(10.))
                .when(!has_slash, |d| d.h(px(32.)))
                .when(has_slash, |d| d.min_h(px(32.)).py(px(4.)))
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
                Completion::Slash {
                    cmd,
                    desc,
                    arg_hint,
                    origin_badge,
                    scope_badge,
                    has_hooks,
                    is_builtin,
                    is_project,
                    ..
                } => {
                    let top_line = div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .font_family(theme::p().FONT_MONO)
                                .text_size(px(theme::p().TEXT_SM))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(theme::p().TEXT))
                                .child(cmd.clone()),
                        )
                        .when_some(arg_hint.clone(), |d, hint| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .font_family(theme::p().FONT_MONO)
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().FAINT))
                                    .child(hint),
                            )
                        })
                        .when(arg_hint.is_none(), |d| d.child(div().flex_1()))
                        .when(*has_hooks, |d| {
                            d.child(tag(None, "hook", theme::p().AMBER_TINT, theme::p().AMBER_INK))
                        })
                        .when(!*is_builtin, |d| {
                            d.when_some(scope_badge.clone(), |d, scope| {
                                let (bg, fg) = if *is_project {
                                    (theme::p().BLUE_TINT, theme::p().BLUE_INK)
                                } else {
                                    (theme::p().SUBTLE, theme::p().MUTED)
                                };
                                d.child(tag(None, scope, bg, fg))
                            })
                        })
                        .when_some(origin_badge.clone(), |d, origin| {
                            d.child(tag(None, origin, theme::p().SEGMENT_BG, theme::p().TEXT_2))
                        });
                    let mut col = div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(top_line);
                    if !desc.trim().is_empty() {
                        col = col.child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().FAINT))
                                .child(desc.clone()),
                        );
                    }
                    let icon_name = if *is_builtin { "rotate-ccw" } else { "package" };
                    let icon_col = if *is_project {
                        theme::p().BLUE_INK
                    } else {
                        theme::p().ICON
                    };
                    row.items_start()
                        .child(
                            div()
                                .w(px(20.))
                                .pt(px(2.))
                                .flex()
                                .flex_none()
                                .justify_center()
                                .child(icon(icon_name, 13., icon_col)),
                        )
                        .child(col)
                }
            };
            list_box = list_box.child(row);
        }
        card = card.child(list_box).child(
            div()
                .mt(px(3.))
                .px(px(8.))
                .pt(px(6.))
                .pb(px(2.))
                .border_t_1()
                .border_color(c(theme::p().BORDER))
                .text_size(px(theme::p().TEXT_XS))
                .text_color(c(theme::p().FAINT))
                .child(if has_slash {
                    l.t(
                        "↑↓ 选择 · Enter 或 Tab 补全 · 支持 @成员 /技能",
                        "↑↓ choose · Enter or Tab to complete · supports @member /skill",
                    )
                } else {
                    l.t("↑↓ 选择 · Enter 或 Tab 确认 · 不写 @ 就是全部成员一起回复", "↑↓ choose · Enter or Tab to pick · no @ means everyone replies")
                }),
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

    // --- image rendering & lightbox modal ---

    fn render_message_images(
        &self,
        msg_id: i64,
        room_id: &str,
        images: &[RoomImageAttachment],
        cx: &mut Context<Self>,
    ) -> Div {
        let l = self.lang;
        let resolved: Vec<(Option<std::path::PathBuf>, &RoomImageAttachment)> = images
            .iter()
            .map(|att| (self.resolve_message_image_path(room_id, att, cx), att))
            .collect();
        let preview_items: Vec<ImagePreviewItem> = resolved
            .iter()
            .filter_map(|(path_opt, att)| {
                let path = path_opt.clone()?;
                Some(ImagePreviewItem {
                    path,
                    filename: att.filename.clone(),
                    width: att.width,
                    height: att.height,
                    size_bytes: att.size_bytes,
                    msg_id: Some(msg_id),
                })
            })
            .collect();

        let single = images.len() == 1;
        let mut grid = if single {
            div().flex().items_start()
        } else {
            div().flex().flex_wrap().gap(px(6.)).max_w(px(364.))
        };

        let mut valid_ix = 0usize;
        for (ix, (path_opt, att)) in resolved.into_iter().enumerate() {
            let (w, h) = if single {
                single_image_box(att.width, att.height)
            } else {
                (116.0, 116.0)
            };
            let fit = if single { ObjectFit::Contain } else { ObjectFit::Cover };
            let tip_text = format_image_meta(&att.filename, att.width, att.height, att.size_bytes);
            let missing_name = att.filename.clone();
            let missing_label = l.t("图片不可用", "Image unavailable").to_string();
            let el_id = ("msg-img", (msg_id as usize).wrapping_mul(16).wrapping_add(ix));

            if let Some(path) = path_opt {
                let click_items = preview_items.clone();
                let click_ix = valid_ix;
                valid_ix += 1;
                let fb_name = missing_name.clone();
                let fb_lbl = missing_label.clone();
                grid = grid.child(
                    div()
                        .id(el_id)
                        .w(px(w))
                        .h(px(h))
                        .flex_none()
                        .rounded(px(8.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(c(theme::p().BORDER_SOFT))
                        .bg(c(theme::p().SUBTLE))
                        .cursor_pointer()
                        .hover(|s| s.border_color(c(theme::p().FOCUS_BORDER)))
                        .tooltip(tip(tip_text))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            wb.open_image_preview(click_items.clone(), click_ix, cx);
                        }))
                        .child(
                            img(path)
                                .image_cache(&self.image_cache)
                                .size_full()
                                .object_fit(fit)
                                .with_fallback(move || {
                                    missing_image_fallback(&fb_name, &fb_lbl)
                                }),
                        ),
                );
            } else {
                grid = grid.child(
                    div()
                        .id(el_id)
                        .w(px(w))
                        .h(px(h))
                        .flex_none()
                        .rounded(px(8.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(c(theme::p().BORDER_SOFT))
                        .bg(c(theme::p().SUBTLE))
                        .tooltip(tip(tip_text))
                        .child(missing_image_fallback(&missing_name, &missing_label)),
                );
            }
        }
        grid
    }

    fn render_draft_image_strip(&self, room_id: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let staged = self.draft_images.get(room_id)?;
        if staged.is_empty() {
            return None;
        }
        let l = self.lang;
        let preview_items: Vec<ImagePreviewItem> = staged
            .iter()
            .map(|st| ImagePreviewItem {
                path: st.path.clone(),
                filename: st.filename.clone(),
                width: st.width,
                height: st.height,
                size_bytes: st.size_bytes,
                msg_id: None,
            })
            .collect();
        let mut strip = div()
            .px(px(12.))
            .pt(px(10.))
            .pb(px(2.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.));
        for (ix, st) in staged.iter().enumerate() {
            let tip_text = format_image_meta(&st.filename, st.width, st.height, st.size_bytes);
            let click_items = preview_items.clone();
            let rid = room_id.to_string();
            let sid = st.id.clone();
            let fb_name = st.filename.clone();
            let fb_lbl = l.t("图片不可用", "Unavailable").to_string();
            strip = strip.child(
                div()
                    .id(("draft-img", ix))
                    .relative()
                    .size(px(64.))
                    .flex_none()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(c(theme::p().BORDER_CONTROL))
                    .bg(c(theme::p().SUBTLE))
                    .cursor_pointer()
                    .hover(|s| s.border_color(c(theme::p().FOCUS_BORDER)))
                    .tooltip(tip(tip_text))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.open_image_preview(click_items.clone(), ix, cx);
                    }))
                    .child(
                        div()
                            .size_full()
                            .rounded(px(7.))
                            .overflow_hidden()
                            .child(
                                img(st.path.clone())
                                    .image_cache(&self.image_cache)
                                    .size_full()
                                    .object_fit(ObjectFit::Cover)
                                    .with_fallback(move || {
                                        missing_image_fallback(&fb_name, &fb_lbl)
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id(("draft-img-rm", ix))
                            .absolute()
                            .top(px(-6.))
                            .right(px(-6.))
                            .size(px(18.))
                            .rounded_full()
                            .bg(c(theme::p().INK))
                            .text_color(c(theme::p().ON_INK))
                            .shadow_xs()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().RED)))
                            .tooltip(tip(l.t("移除图片", "Remove image")))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                cx.stop_propagation();
                                wb.remove_draft_image(&rid, &sid, cx);
                            }))
                            .child(icon("x", 10., theme::p().ON_INK)),
                    ),
            );
        }
        Some(strip.into_any_element())
    }

    pub(crate) fn render_image_preview_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.image_preview.as_ref()?;
        let count = state.items.len();
        if count == 0 {
            return None;
        }
        let idx = state.index.min(count - 1);
        let item = &state.items[idx];
        let l = self.lang;
        let meta = format_image_meta(&item.filename, item.width, item.height, item.size_bytes);
        let open_path = item.path.clone();
        let fb_name = item.filename.clone();
        let fb_lbl = l.t("无法加载图片文件", "Could not load image file").to_string();

        let mut footer = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .items_center()
            .gap(px(8.))
            .pt(px(8.))
            .border_t_1()
            .border_color(c(theme::p().BORDER))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().TEXT_2))
                    .child(if count > 1 {
                        format!("{meta} · {}/{count}", idx + 1)
                    } else {
                        meta
                    }),
            );
        if count > 1 {
            footer = footer
                .child(
                    small_btn("img-prev", false)
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            if let Some(pv) = wb.image_preview.as_mut() {
                                let n = pv.items.len().max(1);
                                pv.index = (pv.index + n - 1) % n;
                                cx.notify();
                            }
                        }))
                        .child(l.t("上一张", "Prev")),
                )
                .child(
                    small_btn("img-next", false)
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            if let Some(pv) = wb.image_preview.as_mut() {
                                let n = pv.items.len().max(1);
                                pv.index = (pv.index + 1) % n;
                                cx.notify();
                            }
                        }))
                        .child(l.t("下一张", "Next")),
                );
        }
        footer = footer
            .child(
                small_btn("img-open-ext", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.open_image_externally(open_path.clone(), cx);
                    }))
                    .child(icon("eye", 12., theme::p().ICON))
                    .child(l.t("用系统打开", "Open externally")),
            )
            .child(
                small_solid("img-close", false)
                    .on_click(cx.listener(|wb, _, _, cx| {
                        wb.image_preview = None;
                        cx.notify();
                    }))
                    .child(l.t("关闭", "Close")),
            );

        let card = div()
            .id("image-preview-card")
            .max_w(px(1000.))
            .max_h(px(760.))
            .p(px(14.))
            .rounded(px(theme::p().R_CARD + 4.))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.))
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .min_w(px(280.))
                    .min_h(px(180.))
                    .max_w(px(960.))
                    .max_h(px(640.))
                    .rounded(px(6.))
                    .overflow_hidden()
                    .bg(c(theme::p().SUBTLE))
                    .child(
                        img(item.path.clone())
                            .image_cache(&self.image_cache)
                            .max_w(px(960.))
                            .max_h(px(640.))
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(move || {
                                missing_image_fallback(&fb_name, &fb_lbl)
                            }),
                    ),
            )
            .child(footer);

        Some(
            div()
                .id("image-preview-scrim")
                .absolute()
                .inset_0()
                .bg(theme::shade(0.72))
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.))
                .on_click(cx.listener(|wb, _, _, cx| {
                    wb.image_preview = None;
                    cx.notify();
                }))
                .child(card)
                .into_any_element(),
        )
    }

    // --- drawers ---

    fn render_file_preview_drawer(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let Some(fd) = self.file_drawer.as_ref() else {
            return div().into_any_element();
        };
        let spec = fd.spec.clone();
        let scroll = fd.scroll.clone();
        let copy_path_key = format!("fp-path-{spec}");
        let copy_body_key = format!("fp-body-{spec}");
        let copied_path = self.is_copied(&copy_path_key);
        let copied_body = self.is_copied(&copy_body_key);

        let display_spec = spec
            .strip_prefix("file:///")
            .or_else(|| spec.strip_prefix("file://"))
            .unwrap_or(&spec)
            .to_string();
        let (title_path, abs_path, range_label, copy_body_text, body_el): (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            AnyElement,
        ) = match &fd.preview {
            Load::Loading => (
                display_spec.clone(),
                None,
                None,
                None,
                div()
                    .p(px(20.))
                    .text_color(c(theme::p().MUTED))
                    .child(l.t("正在读取文件…", "Reading file…"))
                    .into_any_element(),
            ),
            Load::Failed(e) => (
                display_spec,
                None,
                None,
                None,
                div()
                    .p(px(20.))
                    .child(callout(Tone::Danger, div().text_size(px(theme::p().TEXT_SM)).child(e.clone())))
                    .into_any_element(),
            ),
            Load::Ready(p) => {
                let focus = p.focus_line;
                let mut code_col = div()
                    .flex()
                    .flex_col()
                    .min_w_full()
                    .py(px(8.))
                    .font_family(theme::p().FONT_MONO)
                    .text_size(px(theme::p().TEXT_SM))
                    .line_height(px(20.));
                for (ix, line) in p.content.lines().enumerate() {
                    let line_no = p.start_line + ix;
                    let is_focus = focus == Some(line_no);
                    code_col = code_col.child(
                        div()
                            .flex()
                            .when(is_focus, |d| {
                                d.bg(c(theme::p().BLUE_TINT))
                                    .border_l_2()
                                    .border_color(c(theme::p().BLUE))
                            })
                            .when(!is_focus, |d| d.pl(px(2.)))
                            .child(
                                div()
                                    .w(px(52.))
                                    .flex_none()
                                    .pr(px(12.))
                                    .flex()
                                    .justify_end()
                                    .text_color(c(if is_focus { theme::p().BLUE_INK } else { theme::p().DISABLED }))
                                    .child(line_no.to_string()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .pr(px(16.))
                                    .text_color(c(theme::p().TEXT))
                                    .whitespace_nowrap()
                                    .child(line.to_string()),
                            ),
                    );
                }
                if p.truncated {
                    code_col = code_col.child(
                        div()
                            .px(px(16.))
                            .py(px(8.))
                            .font_family(theme::p().FONT_UI)
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().MUTED))
                            .child(l.t("文件较长，已截取附近片段。", "Long file; showing excerpt around target lines.")),
                    );
                }
                let range_str = format!("L{}–{} / {}", p.start_line, p.end_line, p.total_lines);
                (
                    p.rel_path.clone(),
                    Some(p.abs_path.clone()),
                    Some(range_str),
                    Some(p.content.clone()),
                    div()
                        .id("file-preview-body")
                        .track_scroll(&scroll)
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .overflow_scroll()
                        .child(code_col)
                        .into_any_element(),
                )
            }
        };

        let path_for_copy = abs_path.clone().unwrap_or_else(|| title_path.clone());
        let mut head = div()
            .h(px(52.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(18.))
            .pr(px(10.))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .child(icon("file", 16., theme::p().ICON))
            .child(
                div()
                    .id("fp-title")
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .font_family(theme::p().FONT_MONO)
                    .text_size(px(theme::p().TEXT_MD))
                    .font_weight(FontWeight::MEDIUM)
                    .when_some(abs_path, |d, ap| d.tooltip(tip(ap)))
                    .child(title_path),
            )
            .when_some(range_label, |d, r| {
                d.child(
                    div()
                        .flex_none()
                        .px(px(6.))
                        .h(px(20.))
                        .flex()
                        .items_center()
                        .rounded(px(4.))
                        .bg(c(theme::p().SUBTLE))
                        .font_family(theme::p().FONT_MONO)
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().MUTED))
                        .child(r),
                )
            })
            .child(
                small_btn("fp-copy-path", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(path_for_copy.clone()));
                        wb.mark_copied(copy_path_key.clone(), cx);
                    }))
                    .child(icon(if copied_path { "check" } else { "copy" }, 12., if copied_path { theme::p().GREEN_INK } else { theme::p().ICON }))
                    .child(if copied_path { l.t("已复制", "Copied") } else { l.t("复制路径", "Copy path") }),
            );

        if let Some(content) = copy_body_text {
            head = head.child(
                small_btn("fp-copy-body", false)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(content.clone()));
                        wb.mark_copied(copy_body_key.clone(), cx);
                    }))
                    .child(icon(if copied_body { "check" } else { "copy" }, 12., if copied_body { theme::p().GREEN_INK } else { theme::p().ICON }))
                    .child(if copied_body { l.t("已复制", "Copied") } else { l.t("复制内容", "Copy content") }),
            );
        }

        head = head.child(
            icon_button("fp-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
                wb.file_drawer = None;
                cx.notify();
            })),
        );

        div()
            .id("file-preview-drawer")
            .occlude()
            .absolute()
            .top(px(52.))
            .right_0()
            .bottom_0()
            .w(px(720.))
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
            .child(div().flex_1().min_h(px(0.)).flex().child(body_el))
            .with_spring(
                SharedString::from(format!("file-drawer-{spec}")),
                SpringAnimation::new(SpringConfig::new(420.0, 38.0, 1.0)).to(0.0f32).from(48.0f32),
                |el, v: f32| el.mr(px(-v)),
            )
            .into_any_element()
    }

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
        let m = rv.find_msg(msg_id);
        let vendor = m.and_then(|m| m.vendor());
        let att = m.and_then(|m| m.rec.attachment.clone()).unwrap_or_default();

        let title: SharedString = if att.kind == "safety_blocked" {
            l.t("被安全扫描拦下的补丁", "Patch held by the safety scan").into()
        } else {
            match (l, vendor) {
                (Lang::Zh, Some(v)) => format!("{} 的改动", format::member_name(v)).into(),
                (Lang::En, Some(v)) => format!("{}'s change", format::member_name(v)).into(),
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
                    Lang::Zh => format!("{} 个文件", diff.total_files),
                    Lang::En if diff.total_files == 1 => "1 file".to_string(),
                    Lang::En => format!("{} files", diff.total_files),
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
        let signed_out_vendors: Vec<Vendor> = self
            .doctor
            .ready()
            .map(|rep| {
                Vendor::ALL
                    .into_iter()
                    .filter(|v| {
                        rep.vendors
                            .get(v.as_str())
                            .map(|d| d.available && d.auth_initialized == Some(false))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default();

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
        } else {
            bar = bar.child(
                small_btn("term-default-shell", false)
                    .tooltip(tip(l.t("打开一个新的 PowerShell 终端", "Open a new PowerShell terminal")))
                    .on_click(cx.listener(|wb, _, window, cx| {
                        wb.terminals.update(cx, |t, cx| t.open_default_shell(window, cx));
                    }))
                    .child(icon("plus", 12., theme::p().ICON))
                    .child(l.t("新建终端", "New shell")),
            );
        }

        // Show login quick triggers for any signed-out vendor (or Claude as fallback when none need login).
        let login_targets: Vec<Vendor> = if signed_out_vendors.is_empty() {
            vec![Vendor::Claude]
        } else {
            signed_out_vendors
        };
        for v in login_targets {
            let cmd = default_login_cmd(v);
            bar = bar.child(
                small_btn(("term-login", v as usize), false)
                    .tooltip(tip(match l {
                        Lang::Zh => format!("在内置终端运行 `{cmd}` 登录 {}", format::vendor_name(v)),
                        Lang::En => format!("Run `{cmd}` in the built-in terminal"),
                    }))
                    .on_click(cx.listener(move |wb, _, window, cx| wb.open_vendor_login(v, window, cx)))
                    .child(brand(v, 13.))
                    .child(match l {
                        Lang::Zh => format!("{} 登录", format::member_name(v)),
                        Lang::En => format!("{} sign-in", format::member_name(v)),
                    }),
            );
        }

        let ro_count = self.terminals.read(cx).readonly_preview_count();
        if ro_count > 0 {
            let pty_label = if ro_count > 1 {
                format!("Claude PTY ({ro_count})")
            } else {
                "Claude PTY".to_string()
            };
            bar = bar.child(
                small_btn("term-claude-pty", false)
                    .tooltip(tip(l.t(
                        "查看当前运行中的 Claude 交互式终端屏幕（只读）",
                        "Inspect live Claude interactive ConPTY screen (read-only)",
                    )))
                    .on_click(cx.listener(|wb, _, window, cx| {
                        wb.open_claude_pty_preview(None, window, cx);
                    }))
                    .child(brand(Vendor::Claude, 13.))
                    .child(pty_label),
            );
        }

        bar = bar
            .child(div().flex_1())
            .child(
                icon_button("term-close", "x", false)
                    .tooltip(tip(l.t("收起终端（Ctrl+` 或 Esc）", "Hide terminal (Ctrl+` or Esc)")))
                    .on_click(cx.listener(|wb, _, window, cx| {
                        wb.terminal_open = false;
                        let fh = wb.composer.focus_handle(cx);
                        window.focus(&fh, cx);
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

/// Timestamp displayed in a message header: completed AI replies show `finished_at`
/// (falling back to `created_at` only if empty) instead of shared batch queue `created_at`.
pub(crate) fn display_message_timestamp(rec: &parley_core::RoomMessageRecord) -> &str {
    if rec.sender.as_vendor().is_some()
        && !rec.status.is_active()
        && !rec.finished_at.trim().is_empty()
    {
        &rec.finished_at
    } else {
        &rec.created_at
    }
}

fn vr() -> Div {
    div().w(px(1.)).h(px(18.)).flex_none().mx(px(2.)).bg(c(theme::p().BORDER))
}

fn activity_pill(m: &ChatMsg, l: Lang) -> impl IntoElement {
    let rec = &m.rec;
    let n = rec.steps.len();
    let (glyph_name, label, detail, is_waiting, full_tip) =
        format_activity_pill_content(rec.status, &rec.steps, l);
    let mono = matches!(
        rec.steps.last().map(|s| s.kind.as_str()),
        Some("command") | Some("tool")
    );
    let is_tool_err = is_tool_error_detail(rec.steps.last(), detail.as_deref());
    let show_step_count = n > 0 && !(is_waiting && n == 1);
    let mut pill = div()
        .id(("activity-pill", rec.msg_id as usize))
        .flex()
        .items_center()
        .gap(px(8.))
        .min_h(px(28.))
        .py(px(4.))
        .mt(px(6.))
        .mb(px(2.))
        .px(px(10.))
        .max_w_full()
        .self_start()
        .rounded(px(theme::p().R_CONTROL))
        .border_1()
        .border_color(c(if is_waiting {
            theme::p().AMBER_LINE
        } else {
            theme::p().BORDER_CHIP
        }))
        .bg(c(if is_waiting {
            theme::p().AMBER_TINT
        } else {
            theme::p().SUBTLE
        }))
        .text_size(px(12.5))
        .text_color(c(if is_waiting {
            theme::p().AMBER_INK
        } else {
            theme::p().TEXT_2
        }))
        .child(glyph(glyph_name, 14.))
        .child(
            div()
                .when(is_waiting, |d| d.min_w(px(0.)).truncate())
                .when(!is_waiting, |d| d.flex_none())
                .child(label),
        )
        .when_some(detail, |d, text| {
            d.child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .text_color(c(if is_tool_err {
                        theme::p().RED_TEXT
                    } else {
                        theme::p().MUTED
                    }))
                    .when(mono, |d| d.font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)))
                    .child(text),
            )
        })
        .when(show_step_count, |d| {
            d.child(div().flex_none().text_color(c(theme::p().FAINT)).child(match l {
                Lang::Zh => format!("· 第 {n} 步"),
                Lang::En => format!("· step {n}"),
            }))
        });
    if let Some(tip_text) = full_tip {
        pill = pill.tooltip(tip(tip_text));
    }
    pill
}

fn step_list(steps: &[RoomStepRecord], l: Lang) -> impl IntoElement {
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
            Lang::Zh => format!("前面还有 {skip} 步"),
            Lang::En => format!("{skip} earlier steps"),
        }));
    }
    for s in steps.iter().skip(skip) {
        let (label, detail_opt) = match s.kind.as_str() {
            "thinking" if s.label.eq_ignore_ascii_case("thinking") || s.label.eq_ignore_ascii_case("reasoning") => (
                l.t("思考", "Thinking").to_string(),
                (!s.detail.trim().is_empty()).then(|| format::one_line(&s.detail, 160)),
            ),
            "info" => {
                let (lbl, det) = format_info_step_labels(s, l);
                (
                    format::one_line(&lbl, 80),
                    det.map(|d| format::one_line(&d, 160)).filter(|d| !d.is_empty()),
                )
            }
            "command" => (format::one_line(&s.label, 80), None),
            "skill" => (
                format_skill_step_label(&s.label, l),
                (!s.detail.trim().is_empty()).then(|| format::one_line(&s.detail, 160)),
            ),
            _ => (
                format::one_line(&s.label, 80),
                (!s.detail.trim().is_empty()).then(|| format::one_line(&s.detail, 160)),
            ),
        };
        let mono = matches!(s.kind.as_str(), "command" | "tool");
        let is_tool_err = is_tool_error_detail(Some(s), detail_opt.as_deref());
        let icon_color = if s.kind == "skill" {
            theme::p().BLUE_INK
        } else {
            theme::p().ICON
        };
        col = col.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(12.))
                .py(px(3.))
                .min_w(px(0.))
                .child(icon(step_icon(&s.kind), 13., icon_color))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(260.))
                        .truncate()
                        .text_color(c(theme::p().TEXT_2))
                        .when(mono && s.kind == "command", |d| d.font_family(theme::p().FONT_MONO))
                        .child(label),
                )
                .when_some(detail_opt, |d, det| {
                    d.child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(c(if is_tool_err {
                                theme::p().RED_TEXT
                            } else {
                                theme::p().FAINT
                            }))
                            .when(mono, |d| d.font_family(theme::p().FONT_MONO))
                            .child(det),
                    )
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

fn is_rate_limit_error(error: &str) -> bool {
    let low = error.to_ascii_lowercase();
    low.contains("rate limit")
        || low.contains("rate_limit")
        || low.contains("5-hour limit")
        || low.contains("usage limit")
        || low.contains("too many requests")
        || low.contains("resource_exhausted")
        || low.contains("quota")
        || low.contains("429")
        || error.contains("限额")
}

/// Local wall-clock time (`HH:MM`) of a quota window reset given as unix seconds.
fn quota_reset_clock(resets_at: u64) -> Option<String> {
    if resets_at == 0 {
        return None;
    }
    let dt = chrono::DateTime::from_timestamp(resets_at as i64, 0)?;
    Some(dt.with_timezone(&chrono::Local).format("%H:%M").to_string())
}

fn format_auto_relay_cap_banner_text(rounds: u32, cap: u32, l: Lang) -> String {
    match l {
        Lang::Zh => format!(
            "Claude 自动互聊已达 {rounds}/{cap} 轮护栏，已暂停。点「继续」或自行发消息即可继续。"
        ),
        Lang::En => format!(
            "Claude auto-relay paused at the {rounds}/{cap} round guardrail. Click Continue or send a message to go on."
        ),
    }
}

/// Amber point for Claude's context: 75% of the native model window when `autocompact_tokens == 0`,
/// or 75% of `min(autocompact_tokens, native_window)` when the user explicitly sets a cap (`>= 100k`).
fn claude_context_warn_at(autocompact_tokens: u64, native_window: u64) -> u64 {
    let limit = if autocompact_tokens >= 100_000 {
        autocompact_tokens.min(native_window.max(1))
    } else {
        native_window
    };
    (limit as f64 * 0.75) as u64
}

/// Amber point for Antigravity's context: 75% of the native model window when `auto_rollover_ratio == 0`,
/// or 75% of `min(rollover_tokens, native_window)` when an explicit rollover ratio is configured.
fn agy_context_warn_at(
    auto_rollover_ratio: f32,
    agy_window_tokens: u64,
    native_window: u64,
) -> u64 {
    let limit = if auto_rollover_ratio > 0.0 {
        let rollover = ((agy_window_tokens as f64) * (auto_rollover_ratio as f64)) as u64;
        if rollover > 0 {
            rollover.min(native_window.max(1))
        } else {
            native_window
        }
    } else {
        native_window
    };
    (limit as f64 * 0.75) as u64
}

fn member_native_window(
    v: Vendor,
    ui_model: &str,
    cat: Option<&VendorModelCatalog>,
    cfg_snap: &parley_core::ParleyConfig,
) -> u64 {
    find_model_option(cat, ui_model)
        .and_then(|o| o.context_window)
        .or_else(|| {
            cat.and_then(|c| c.models.iter().find(|o| o.is_default))
                .and_then(|o| o.context_window)
        })
        .unwrap_or(match v {
            Vendor::Claude => 1_000_000,
            Vendor::Agy => cfg_snap.agy_context_window_tokens,
            Vendor::Codex => 272_000,
        })
}

fn member_context_warn_at(
    v: Vendor,
    ui_model: &str,
    cat: Option<&VendorModelCatalog>,
    cfg_snap: &parley_core::ParleyConfig,
) -> u64 {
    let native_window = member_native_window(v, ui_model, cat, cfg_snap);
    match v {
        Vendor::Claude => {
            claude_context_warn_at(cfg_snap.claude_autocompact_tokens, native_window)
        }
        Vendor::Agy => agy_context_warn_at(
            cfg_snap.agy_auto_rollover_ratio,
            cfg_snap.agy_context_window_tokens,
            native_window,
        ),
        Vendor::Codex => (native_window as f64 * 0.75) as u64,
    }
}

/// Returns true when a step represents a queued/waiting state (e.g. waiting on a previous turn
/// or waiting on the Claude/Codex concurrency slot) rather than active execution.
pub(crate) fn is_waiting_queue_step(step: &RoomStepRecord) -> bool {
    if step.kind != "info" {
        return false;
    }
    let label = step.label.trim();
    let label_low = label.to_ascii_lowercase();
    let detail = step.detail.trim();
    let detail_low = detail.to_ascii_lowercase();
    label.starts_with("等待")
        || label.starts_with("排队等待")
        || label.starts_with("排队中")
        || label_low.starts_with("waiting ")
        || label_low.starts_with("queued")
        || detail.starts_with("等待")
        || detail.starts_with("排队等待")
        || detail.starts_with("排队中")
        || detail_low.starts_with("waiting ")
        || detail_low.starts_with("queued")
}

/// Format `(label, optional_detail)` for known `"info"` steps (e.g. Agy native context
/// compaction checkpoint, Claude 5-hour quota) in both Zh and En.
fn format_info_step_labels(s: &RoomStepRecord, l: Lang) -> (String, Option<String>) {
    let label_trim = s.label.trim();
    let detail_trim = s.detail.trim();

    if label_trim.eq_ignore_ascii_case("Native context compaction")
        || label_trim == "上下文自动压缩"
        || detail_trim.eq_ignore_ascii_case("Native context compaction")
    {
        return match l {
            Lang::Zh => {
                let det = if detail_trim.eq_ignore_ascii_case(
                    "Antigravity checkpoint compacted session context.",
                ) {
                    Some("Antigravity 已自动压缩会话上下文".to_string())
                } else if detail_trim.is_empty()
                    || detail_trim.eq_ignore_ascii_case("Native context compaction")
                    || detail_trim == "上下文自动压缩"
                {
                    None
                } else {
                    Some(detail_trim.to_string())
                };
                ("上下文自动压缩".to_string(), det)
            }
            Lang::En => {
                let det = if detail_trim.is_empty()
                    || detail_trim.eq_ignore_ascii_case("Native context compaction")
                    || detail_trim == "上下文自动压缩"
                {
                    None
                } else {
                    Some(detail_trim.to_string())
                };
                ("Native context compaction".to_string(), det)
            }
        };
    }

    if label_trim.eq_ignore_ascii_case("Claude 5-hour quota") {
        return match l {
            Lang::Zh => {
                let det = if let Some(range) =
                    detail_trim.strip_suffix(" of the five-hour window during this turn.")
                {
                    Some(format!("本轮 5 小时窗口 {}", range.trim()))
                } else if !detail_trim.is_empty() {
                    Some(detail_trim.to_string())
                } else {
                    None
                };
                ("Claude 5 小时额度".to_string(), det)
            }
            Lang::En => (
                "Claude 5-hour quota".to_string(),
                (!detail_trim.is_empty()).then(|| detail_trim.to_string()),
            ),
        };
    }

    // Orchestrator info steps commonly put Zh in `label` and En in `detail`.
    if l == Lang::En
        && !detail_trim.is_empty()
        && !label_trim.is_ascii()
        && (detail_trim.is_ascii() || detail_trim.starts_with("Arbiter "))
    {
        return (detail_trim.to_string(), None);
    }

    (
        label_trim.to_string(),
        (!detail_trim.is_empty()).then(|| detail_trim.to_string()),
    )
}

/// Build `(glyph_name, label, detail, is_waiting, tooltip)` for an active message's activity pill.
fn format_activity_pill_content(
    status: RoomMessageStatus,
    steps: &[RoomStepRecord],
    l: Lang,
) -> (&'static str, String, Option<String>, bool, Option<String>) {
    match steps.last() {
        None if status == RoomMessageStatus::Queued => (
            "queued",
            l.t("排队中，等待前序任务完成…", "Queued, waiting for earlier turn…").to_string(),
            None,
            true,
            None,
        ),
        None => ("running", l.t("思考中…", "Thinking…").to_string(), None, false, None),
        Some(s) => match s.kind.as_str() {
            "thinking" => (
                "running",
                l.t("思考中", "Thinking").to_string(),
                Some(format::one_line(&s.detail, 80)).filter(|d| !d.is_empty()),
                false,
                None,
            ),
            "command" => (
                "running",
                l.t("运行", "Run").to_string(),
                Some(format::one_line(&s.label, 80)),
                false,
                (!s.label.trim().is_empty()).then(|| s.label.trim().to_string()),
            ),
            "tool" => {
                let lbl = format::one_line(&s.label, 60);
                let det = Some(format::one_line(&s.detail, 80)).filter(|d| !d.is_empty());
                let full_tip = if !s.detail.trim().is_empty() {
                    Some(format!("{}: {}", s.label.trim(), s.detail.trim()))
                } else {
                    None
                };
                ("running", lbl, det, false, full_tip)
            }
            "skill" => {
                let lbl = format_skill_step_label(&s.label, l);
                let det = Some(format::one_line(&s.detail, 80)).filter(|d| !d.is_empty());
                let full_tip = match (&lbl, &det) {
                    (a, Some(b)) => Some(format!("{a} · {b}")),
                    (a, None) if !a.is_empty() => Some(a.clone()),
                    _ => None,
                };
                ("running", lbl, det, false, full_tip)
            }
            "info" => {
                let waiting = status == RoomMessageStatus::Queued || is_waiting_queue_step(s);
                let label_trim = s.label.trim();
                let detail_trim = s.detail.trim();
                let is_known_localized = label_trim.eq_ignore_ascii_case("Native context compaction")
                    || label_trim == "上下文自动压缩"
                    || detail_trim.eq_ignore_ascii_case("Native context compaction")
                    || label_trim.eq_ignore_ascii_case("Claude 5-hour quota");
                if is_known_localized {
                    let (lbl, det) = format_info_step_labels(s, l);
                    let full_tip = match (&lbl, &det) {
                        (a, Some(b)) if !b.is_empty() => Some(format!("{a} — {b}")),
                        (a, _) if !a.is_empty() => Some(a.clone()),
                        _ => None,
                    };
                    return (
                        "running",
                        format::one_line(&lbl, 80),
                        det.map(|d| format::one_line(&d, 80)).filter(|d| !d.is_empty()),
                        false,
                        full_tip,
                    );
                }
                // Orchestrator commonly puts Zh in `label` and En in `detail` for orchestrator info steps.
                let primary = if l == Lang::En
                    && !detail_trim.is_empty()
                    && !label_trim.is_ascii()
                    && (detail_trim.is_ascii() || detail_trim.starts_with("Arbiter "))
                {
                    detail_trim
                } else if !label_trim.is_empty() {
                    label_trim
                } else {
                    detail_trim
                };
                let full_tip = (!primary.is_empty()).then(|| primary.to_string());
                let glyph_name = if waiting { "queued" } else { "running" };
                let max_len = if waiting { 110 } else { 80 };
                (
                    glyph_name,
                    format::one_line(primary, max_len),
                    None,
                    waiting,
                    full_tip,
                )
            }
            _ => ("running", format::one_line(&s.label, 80), None, false, None),
        },
    }
}

/// Bilingual live status line for active async arbiter checks (`routing`, `stop_loss_checking`,
/// `handoff_checking`).
pub(crate) fn arbiter_checking_status_line(phase: &str, l: Lang) -> &'static str {
    match phase {
        "stop_loss_checking" => l.t(
            "裁判正在评估是否止损…",
            "Arbiter is checking whether to stop-loss…",
        ),
        "handoff_checking" => l.t(
            "裁判正在决定下一步交接…",
            "Arbiter is deciding the next handoff…",
        ),
        _ => l.t("裁判正在规划本轮调度…", "Arbiter is planning this turn…"),
    }
}

fn format_skill_step_label(raw: &str, l: Lang) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return l.t("技能", "Skill").to_string();
    }
    if l == Lang::Zh {
        if let Some(rest) = trimmed
            .strip_prefix("Skill ")
            .or_else(|| trimmed.strip_prefix("skill "))
        {
            return format::one_line(&format!("技能 {}", rest.trim()), 60);
        }
    }
    format::one_line(trimmed, 60)
}

fn composer_hint_tooltip(l: Lang) -> &'static str {
    l.t(
        "Enter 发送 · Shift+Enter 换行（Ctrl+Enter 也可发送）",
        "Enter to send · Shift+Enter for newline (Ctrl+Enter also sends)",
    )
}

/// Map a completion item index (`m.sel`) to its exact direct child index inside `mention-pop-list`,
/// accounting for interleaved section header `div`s (files header / slash section headers) so
/// `ScrollHandle::scroll_to_item` always scrolls the highlighted row into view.
pub(crate) fn mention_list_child_index(items: &[Completion], sel: usize) -> usize {
    if items.is_empty() || sel == 0 {
        return 0;
    }
    let target = sel.min(items.len() - 1);
    let mut child_ix = 0usize;
    let mut files_header = false;
    let mut prev_slash_section: Option<u8> = None;
    for (ix, item) in items.iter().enumerate() {
        if matches!(item, Completion::File(_)) && !files_header {
            files_header = true;
            child_ix += 1;
        }
        if let Completion::Slash { is_builtin, is_project, .. } = item {
            let sec = if *is_builtin {
                0
            } else if *is_project {
                1
            } else {
                2
            };
            if prev_slash_section != Some(sec) {
                prev_slash_section = Some(sec);
                child_ix += 1;
            }
        }
        if ix == target {
            return child_ix;
        }
        child_ix += 1;
    }
    child_ix
}

fn single_image_box(width: Option<u32>, height: Option<u32>) -> (f32, f32) {
    const MAX_W: f32 = 260.0;
    const MAX_H: f32 = 200.0;
    const MIN_DIM: f32 = 64.0;
    match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let (wf, hf) = (w as f32, h as f32);
            let scale = (MAX_W / wf).min(MAX_H / hf).min(1.0);
            let dw = (wf * scale).clamp(MIN_DIM, MAX_W);
            let dh = (hf * scale).clamp(MIN_DIM, MAX_H);
            (dw.round(), dh.round())
        }
        _ => (220.0, 150.0),
    }
}

fn format_image_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", (bytes + 512) / 1024)
    } else {
        format!("{bytes} B")
    }
}

fn format_image_meta(
    filename: &str,
    width: Option<u32>,
    height: Option<u32>,
    size_bytes: u64,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let name = filename.trim();
    if !name.is_empty() {
        parts.push(name.to_string());
    }
    if let (Some(w), Some(h)) = (width, height) {
        if w > 0 && h > 0 {
            parts.push(format!("{w}×{h}"));
        }
    }
    if size_bytes > 0 {
        parts.push(format_image_bytes(size_bytes));
    }
    parts.join(" · ")
}

fn missing_image_fallback(filename: &str, label: &str) -> AnyElement {
    div()
        .size_full()
        .p(px(8.))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(4.))
        .bg(c(theme::p().SUBTLE))
        .text_size(px(theme::p().TEXT_XS))
        .text_color(c(theme::p().FAINT))
        .child(icon("image", 18., theme::p().FAINT))
        .child(
            div()
                .max_w_full()
                .truncate()
                .child(if filename.trim().is_empty() {
                    label.to_string()
                } else {
                    filename.to_string()
                }),
        )
        .into_any_element()
}

fn is_tool_error_detail(step: Option<&RoomStepRecord>, detail: Option<&str>) -> bool {
    step.is_some_and(|s| s.kind == "tool")
        && detail.is_some_and(|d| d.starts_with("[error]"))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HeaderStatusIndicator {
    Arbiter {
        label: String,
        tooltip: String,
    },
    Auto {
        label: String,
    },
    Replying {
        label: String,
        tooltip: String,
    },
}

fn select_header_status_indicator(
    auto: Option<&AutoState>,
    replying_count: usize,
    arbiter_phase: Option<&str>,
    narrow: bool,
    l: Lang,
) -> Option<HeaderStatusIndicator> {
    if replying_count == 0 {
        if let Some(phase) = arbiter_phase {
            let (base_label, base_full) = arbiter_header_indicator_labels(phase, narrow, l);
            let (label, tooltip) = match (phase, auto) {
                ("handoff_checking", Some(a)) if a.round > 0 => {
                    let round_tag = if a.max_rounds > 0 {
                        match l {
                            Lang::Zh => format!("第{}/{}轮", a.round, a.max_rounds.max(a.round)),
                            Lang::En => format!("{}/{}", a.round, a.max_rounds.max(a.round)),
                        }
                    } else {
                        match l {
                            Lang::Zh => format!("第{}轮", a.round),
                            Lang::En => format!("#{}", a.round),
                        }
                    };
                    let lbl = if narrow {
                        base_label.to_string()
                    } else {
                        format!("{round_tag} · {base_label}")
                    };
                    (lbl, format!("{round_tag} · {base_full}"))
                }
                _ => (base_label.to_string(), base_full.to_string()),
            };
            return Some(HeaderStatusIndicator::Arbiter { label, tooltip });
        }
    }
    if let Some(a) = auto {
        return Some(HeaderStatusIndicator::Auto {
            label: format_auto_status_label(a, l),
        });
    }
    if replying_count > 0 {
        let reply_full = match l {
            Lang::Zh => format!("{replying_count} 位回复中"),
            Lang::En => format!("{replying_count} replying"),
        };
        let reply_label = if narrow {
            format!("{replying_count}")
        } else {
            reply_full.clone()
        };
        return Some(HeaderStatusIndicator::Replying {
            label: reply_label,
            tooltip: reply_full,
        });
    }
    None
}

fn arbiter_header_indicator_labels(phase: &str, narrow: bool, l: Lang) -> (&'static str, &'static str) {
    let full = arbiter_checking_status_line(phase, l);
    let label = match (phase, narrow) {
        ("stop_loss_checking", true) => l.t("止损评估…", "Stop-loss…"),
        ("stop_loss_checking", false) => l.t("裁判评估止损…", "Checking stop-loss…"),
        ("handoff_checking", true) => l.t("交接决策…", "Handoff…"),
        ("handoff_checking", false) => l.t("裁判决定交接…", "Deciding handoff…"),
        (_, true) => l.t("调度中…", "Routing…"),
        (_, false) => l.t("裁判调度中…", "Arbiter routing…"),
    };
    (label, full)
}

fn format_auto_status_label(a: &AutoState, l: Lang) -> String {
    let next = if !a.next_vendors.is_empty() {
        let sep = match l {
            Lang::Zh => "、",
            Lang::En => ", ",
        };
        a.next_vendors
            .iter()
            .map(|v| format::member_name(*v))
            .collect::<Vec<_>>()
            .join(sep)
    } else {
        a.next_vendor
            .map(format::member_name)
            .unwrap_or("")
            .to_string()
    };
    if a.max_rounds > 0 {
        match l {
            Lang::Zh if !next.is_empty() => format!("自动 {}/{} · {next}", a.round, a.max_rounds.max(a.round)),
            Lang::Zh => format!("自动互聊 {}/{}", a.round, a.max_rounds.max(a.round)),
            Lang::En if !next.is_empty() => format!("Auto {}/{} · {next}", a.round, a.max_rounds.max(a.round)),
            Lang::En => format!("Auto {}/{}", a.round, a.max_rounds.max(a.round)),
        }
    } else {
        match l {
            Lang::Zh if !next.is_empty() => format!("自动 第{}轮 · {next}", a.round),
            Lang::Zh => format!("自动互聊 第{}轮", a.round),
            Lang::En if !next.is_empty() => format!("Auto #{} · {next}", a.round),
            Lang::En => format!("Auto #{}", a.round),
        }
    }
}

/// Returns true when an arbiter capsule represents an autonomous `Discuss -> Write Dev` upgrade
/// (`StartParallelDev`, `StartSequentialDev`, or single-vendor writable handoff).
pub(crate) fn is_write_upgrade_capsule(summary: &str, content: &str) -> bool {
    let sum = summary.trim();
    let body = content.trim();
    let body_low = body.to_ascii_lowercase();
    sum.eq_ignore_ascii_case("start_parallel_dev")
        || sum.eq_ignore_ascii_case("start_sequential_dev")
        || body.starts_with("裁判转入并行开发")
        || body.starts_with("裁判转入顺序接力开发")
        || body.starts_with("裁判转入可写开发")
        || body_low.starts_with("arbiter switched to parallel")
        || body_low.starts_with("arbiter switched to sequential")
        || body_low.starts_with("arbiter switched to writable")
}

/// Format a timeline `arbiter_decision` system message into `(display_line, tooltip, is_stop_loss)`.
pub(crate) fn format_arbiter_capsule(summary: &str, content: &str, l: Lang) -> (String, String, bool) {
    let sum = summary.trim();
    let body = content.trim();
    let body_low = body.to_ascii_lowercase();
    let known_non_stop_loss_phase = sum.eq_ignore_ascii_case("handoff")
        || sum.eq_ignore_ascii_case("entry")
        || sum.eq_ignore_ascii_case("routing")
        || sum.eq_ignore_ascii_case("start_parallel_dev")
        || sum.eq_ignore_ascii_case("start_sequential_dev");
    let is_stop_loss = sum.eq_ignore_ascii_case("stop_loss")
        || sum.contains("止损")
        || body.starts_with("裁判止损")
        || body.starts_with("裁判直接止损")
        || body.starts_with("裁判 · 止损")
        || body_low.starts_with("arbiter · stop-loss")
        || body_low.starts_with("arbiter stop-loss")
        || (!known_non_stop_loss_phase
            && (body.contains("止损")
                || body_low.contains("stop-loss")
                || body_low.contains("stop_loss")));

    let phase_prefix = match (sum, l) {
        ("routing", Lang::Zh) => Some("裁判 · 调度"),
        ("routing", Lang::En) => Some("Arbiter · Routing"),
        ("entry", Lang::Zh) => Some("裁判 · 调度"),
        ("entry", Lang::En) => Some("Arbiter · Route"),
        ("stop_loss", Lang::Zh) => Some("裁判 · 止损"),
        ("stop_loss", Lang::En) => Some("Arbiter · Stop-loss"),
        ("handoff", Lang::Zh) => Some("裁判 · 接力"),
        ("handoff", Lang::En) => Some("Arbiter · Handoff"),
        ("start_parallel_dev" | "start_sequential_dev", Lang::Zh) => Some("裁判 · 开发"),
        ("start_parallel_dev" | "start_sequential_dev", Lang::En) => Some("Arbiter · Dev"),
        _ => None,
    };

    let raw_main = if !body.is_empty() { body } else { sum };
    let already_prefixed = raw_main.starts_with("裁判") || raw_main.starts_with("Arbiter");
    let display = if already_prefixed {
        format::one_line(raw_main, 120)
    } else if let Some(prefix) = phase_prefix {
        format!("{prefix} · {}", format::one_line(raw_main, 100))
    } else {
        format!(
            "{} · {}",
            l.t("裁判", "Arbiter"),
            format::one_line(raw_main, 104)
        )
    };
    let tooltip = if !body.is_empty() {
        body.to_string()
    } else {
        display.clone()
    };
    (display, tooltip, is_stop_loss)
}

fn composer_short_model_label(
    cat: Option<&VendorModelCatalog>,
    model_id: &str,
    l: Lang,
) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return default_model_hint(cat)
            .unwrap_or_else(|| l.t("默认模型", "Default").to_string());
    }
    if let Some(opt) = find_model_option(cat, trimmed) {
        return opt.label.clone();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_auth_error_detects_all_three_vendors() {
        assert!(is_vendor_auth_error(Vendor::Claude, "Please run /login first"));
        assert!(is_vendor_auth_error(Vendor::Codex, "Run `codex login` or set OPENAI_API_KEY"));
        assert!(is_vendor_auth_error(Vendor::Agy, "Not signed in: run `agy login`"));
        assert!(!is_vendor_auth_error(Vendor::Codex, "cargo test failed with exit 1"));
    }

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

    #[test]
    fn auto_relay_cap_banner_text_is_bilingual_and_includes_counts() {
        let zh = format_auto_relay_cap_banner_text(3, 3, Lang::Zh);
        assert!(zh.contains("3/3"));
        assert!(zh.contains("护栏"));
        assert!(zh.contains("暂停"));

        let en = format_auto_relay_cap_banner_text(3, 3, Lang::En);
        assert!(en.contains("3/3"));
        assert!(en.contains("guardrail"));
        assert!(en.contains("Continue"));
    }

    #[test]
    fn claude_context_warn_at_uses_75_pct_of_native_window_or_explicit_cap() {
        // Default native mode (0): 75% of native model window, no hardcoded 200k cap.
        assert_eq!(claude_context_warn_at(0, 1_000_000), 750_000);
        assert_eq!(claude_context_warn_at(0, 200_000), 150_000);
        // Explicit smaller cap (>= 100k): 75% of min(limit, native_window).
        assert_eq!(claude_context_warn_at(300_000, 1_000_000), 225_000);
        assert_eq!(claude_context_warn_at(500_000, 1_000_000), 375_000);
        assert_eq!(claude_context_warn_at(500_000, 200_000), 150_000);
    }

    #[test]
    fn agy_context_warn_at_defaults_to_native_75_pct_when_rollover_disabled() {
        assert_eq!(agy_context_warn_at(0.0, 1_000_000, 1_000_000), 750_000);
        assert_eq!(agy_context_warn_at(0.8, 1_000_000, 1_000_000), 600_000);
        assert_eq!(agy_context_warn_at(0.8, 1_000_000, 200_000), 150_000);
    }

    #[test]
    fn queued_waiting_step_surfaces_text_and_keeps_queued_glyph() {
        let wait_step = RoomStepRecord {
            id: 1,
            msg_id: 30,
            step_no: 1,
            kind: "info".into(),
            label: "等待 Antigravity 完成上一轮 #29...".into(),
            detail: "Waiting for Antigravity to finish previous turn #29...".into(),
            ts: String::new(),
        };
        assert!(is_waiting_queue_step(&wait_step));
        let (glyph_zh, label_zh, _, waiting_zh, _) =
            format_activity_pill_content(RoomMessageStatus::Queued, &[wait_step.clone()], Lang::Zh);
        assert_eq!(glyph_zh, "queued");
        assert!(waiting_zh);
        assert!(label_zh.contains("#29"));

        let (glyph_en, label_en, _, waiting_en, _) =
            format_activity_pill_content(RoomMessageStatus::Queued, &[wait_step], Lang::En);
        assert_eq!(glyph_en, "queued");
        assert!(waiting_en);
        assert!(label_en.contains("Waiting for Antigravity"));

        let done_step = RoomStepRecord {
            id: 1,
            msg_id: 30,
            step_no: 1,
            kind: "info".into(),
            label: "已获得 Claude/Codex 槽位".into(),
            detail: "Acquired Claude/Codex slot; starting turn.".into(),
            ts: String::new(),
        };
        assert!(!is_waiting_queue_step(&done_step));
        let (done_glyph_zh, done_lbl_zh, _, done_wait_zh, _) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[done_step.clone()], Lang::Zh);
        assert_eq!(done_glyph_zh, "running");
        assert!(!done_wait_zh);
        assert!(done_lbl_zh.contains("已获得"));

        let (done_glyph_en, done_lbl_en, _, done_wait_en, _) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[done_step], Lang::En);
        assert_eq!(done_glyph_en, "running");
        assert!(!done_wait_en);
        assert!(done_lbl_en.contains("Acquired Claude/Codex slot"));
    }

    #[test]
    fn arbiter_capsule_formats_entry_stop_loss_and_handoff() {
        let (line, tip, sl) = format_arbiter_capsule("entry", "并行讨论 · Claude + Codex", Lang::Zh);
        assert!(line.starts_with("裁判 · 调度"));
        assert!(line.contains("并行讨论"));
        assert_eq!(tip, "并行讨论 · Claude + Codex");
        assert!(!sl);

        let (line_sl, _, is_sl) =
            format_arbiter_capsule("stop_loss", "已终止 Antigravity（Claude 已给出决策选项）", Lang::Zh);
        assert!(line_sl.starts_with("裁判 · 止损"));
        assert!(is_sl);

        let (line_prefixed, _, _) =
            format_arbiter_capsule("handoff", "裁判 · 已收口，无需重复返工", Lang::Zh);
        assert_eq!(line_prefixed, "裁判 · 已收口，无需重复返工");

        let (line_en, _, _) = format_arbiter_capsule("handoff", "Done, no rework needed", Lang::En);
        assert!(line_en.starts_with("Arbiter · Handoff"));
    }

    #[test]
    fn arbiter_write_upgrade_capsules_and_checking_lines_render_cleanly() {
        assert_eq!(
            arbiter_checking_status_line("stop_loss_checking", Lang::Zh),
            "裁判正在评估是否止损…"
        );
        assert_eq!(
            arbiter_checking_status_line("handoff_checking", Lang::Zh),
            "裁判正在决定下一步交接…"
        );
        assert!(arbiter_checking_status_line("stop_loss_checking", Lang::En).contains("stop-loss"));
        assert!(arbiter_checking_status_line("handoff_checking", Lang::En).contains("handoff"));

        for text in [
            "裁判转入并行开发（Claude Code, Antigravity） — 方案已对齐，无需止损",
            "裁判转入顺序接力开发（Claude Code → Antigravity） — 先改核心再补资源",
            "裁判转入可写开发：交由 Claude Code — 方案确认，直接实现",
        ] {
            let (line, tip, is_sl) = format_arbiter_capsule("handoff", text, Lang::Zh);
            assert!(!is_sl, "handoff write-upgrade should not be tagged stop-loss: {text}");
            assert!(is_write_upgrade_capsule("handoff", text));
            assert!(line.starts_with("裁判转入"));
            assert_eq!(tip, text);
            // English UI also avoids double-prefixing Zh capsule text.
            let (line_en, _, is_sl_en) = format_arbiter_capsule("handoff", text, Lang::En);
            assert!(!is_sl_en);
            assert!(line_en.starts_with("裁判转入"));
        }

        let single = AutoState {
            round: 1,
            max_rounds: 0,
            next_vendor: Some(Vendor::Claude),
            next_vendors: vec![Vendor::Claude],
        };
        assert_eq!(format_auto_status_label(&single, Lang::Zh), "自动 第1轮 · Claude");
        assert_eq!(format_auto_status_label(&single, Lang::En), "Auto #1 · Claude");

        let multi = AutoState {
            round: 2,
            max_rounds: 0,
            next_vendor: Some(Vendor::Claude),
            next_vendors: vec![Vendor::Claude, Vendor::Agy],
        };
        assert_eq!(
            format_auto_status_label(&multi, Lang::Zh),
            "自动 第2轮 · Claude、Antigravity"
        );
        assert_eq!(
            format_auto_status_label(&multi, Lang::En),
            "Auto #2 · Claude, Antigravity"
        );
    }

    #[test]
    fn agy_tool_checkpoint_and_claude_quota_steps_render_bilingually() {
        let tool_read = RoomStepRecord {
            id: 1,
            msg_id: 46,
            step_no: 1,
            kind: "tool".into(),
            label: "read_file".into(),
            detail: "src/main.rs".into(),
            ts: String::new(),
        };
        let (g, lbl, det, wait, tip) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[tool_read], Lang::Zh);
        assert_eq!(g, "running");
        assert_eq!(lbl, "read_file");
        assert_eq!(det.as_deref(), Some("src/main.rs"));
        assert!(!wait);
        assert_eq!(tip.as_deref(), Some("read_file: src/main.rs"));

        let tool_cmd = RoomStepRecord {
            id: 2,
            msg_id: 46,
            step_no: 2,
            kind: "tool".into(),
            label: "run_command".into(),
            detail: "[error] cargo test failed".into(),
            ts: String::new(),
        };
        let (_, lbl_en, det_en, _, _) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[tool_cmd], Lang::En);
        assert_eq!(lbl_en, "run_command");
        assert_eq!(det_en.as_deref(), Some("[error] cargo test failed"));

        let checkpoint = RoomStepRecord {
            id: 3,
            msg_id: 46,
            step_no: 3,
            kind: "info".into(),
            label: "Native context compaction".into(),
            detail: "Antigravity checkpoint compacted session context.".into(),
            ts: String::new(),
        };
        let (cg_zh, cl_zh, cd_zh, cw_zh, ctip_zh) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[checkpoint.clone()], Lang::Zh);
        assert_eq!(cg_zh, "running");
        assert_eq!(cl_zh, "上下文自动压缩");
        assert_eq!(cd_zh.as_deref(), Some("Antigravity 已自动压缩会话上下文"));
        assert!(!cw_zh);
        assert!(ctip_zh.as_deref().unwrap_or("").contains("上下文自动压缩"));

        let (_, cl_en, cd_en, _, _) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[checkpoint], Lang::En);
        assert_eq!(cl_en, "Native context compaction");
        assert_eq!(
            cd_en.as_deref(),
            Some("Antigravity checkpoint compacted session context.")
        );

        let quota = RoomStepRecord {
            id: 4,
            msg_id: 48,
            step_no: 9,
            kind: "info".into(),
            label: "Claude 5-hour quota".into(),
            detail: "47% → 48% of the five-hour window during this turn.".into(),
            ts: String::new(),
        };
        let (ql_zh, qd_zh) = format_info_step_labels(&quota, Lang::Zh);
        assert_eq!(ql_zh, "Claude 5 小时额度");
        assert_eq!(qd_zh.as_deref(), Some("本轮 5 小时窗口 47% → 48%"));
        let (ql_en, qd_en) = format_info_step_labels(&quota, Lang::En);
        assert_eq!(ql_en, "Claude 5-hour quota");
        assert_eq!(
            qd_en.as_deref(),
            Some("47% → 48% of the five-hour window during this turn.")
        );
    }

    #[test]
    fn header_indicator_prefers_arbiter_over_finished_auto_round_when_idle() {
        let auto = AutoState {
            round: 1,
            max_rounds: 0,
            next_vendor: Some(Vendor::Claude),
            next_vendors: vec![Vendor::Claude, Vendor::Agy],
        };

        // Round 1 just finished (`replying_count == 0`) and entered `handoff_checking`:
        // must surface the arbiter indicator instead of shadowing it with the finished round pill.
        let zh_wide = select_header_status_indicator(
            Some(&auto),
            0,
            Some("handoff_checking"),
            false,
            Lang::Zh,
        );
        assert_eq!(
            zh_wide,
            Some(HeaderStatusIndicator::Arbiter {
                label: "第1轮 · 裁判决定交接…".into(),
                tooltip: "第1轮 · 裁判正在决定下一步交接…".into(),
            })
        );

        let zh_narrow = select_header_status_indicator(
            Some(&auto),
            0,
            Some("handoff_checking"),
            true,
            Lang::Zh,
        );
        assert_eq!(
            zh_narrow,
            Some(HeaderStatusIndicator::Arbiter {
                label: "交接决策…".into(),
                tooltip: "第1轮 · 裁判正在决定下一步交接…".into(),
            })
        );

        let bounded_auto = AutoState {
            max_rounds: 3,
            ..auto.clone()
        };
        let en_wide = select_header_status_indicator(
            Some(&bounded_auto),
            0,
            Some("handoff_checking"),
            false,
            Lang::En,
        );
        assert_eq!(
            en_wide,
            Some(HeaderStatusIndicator::Arbiter {
                label: "1/3 · Deciding handoff…".into(),
                tooltip: "1/3 · Arbiter is deciding the next handoff…".into(),
            })
        );

        // While members are actively replying in round 1, keep the auto-status pill.
        assert_eq!(
            select_header_status_indicator(Some(&auto), 2, Some("stop_loss_checking"), false, Lang::Zh),
            Some(HeaderStatusIndicator::Auto {
                label: "自动 第1轮 · Claude、Antigravity".into(),
            })
        );

        // Round 0 routing / handoff without active auto state renders the arbiter indicator.
        assert_eq!(
            select_header_status_indicator(None, 0, Some("routing"), false, Lang::Zh),
            Some(HeaderStatusIndicator::Arbiter {
                label: "裁判调度中…".into(),
                tooltip: "裁判正在规划本轮调度…".into(),
            })
        );

        // Normal non-auto replying renders the replying indicator.
        assert_eq!(
            select_header_status_indicator(None, 2, None, false, Lang::En),
            Some(HeaderStatusIndicator::Replying {
                label: "2 replying".into(),
                tooltip: "2 replying".into(),
            })
        );
    }

    #[test]
    fn activity_pill_tool_error_and_write_upgrade_phase_tags_stay_aligned() {
        let tool_err = RoomStepRecord {
            id: 1,
            msg_id: 46,
            step_no: 2,
            kind: "tool".into(),
            label: "run_command".into(),
            detail: "[error] exit code 1".into(),
            ts: String::new(),
        };
        let (_, _, det, _, _) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[tool_err.clone()], Lang::Zh);
        assert!(is_tool_error_detail(Some(&tool_err), det.as_deref()));

        let tool_ok = RoomStepRecord {
            detail: "src/main.rs".into(),
            ..tool_err.clone()
        };
        assert!(!is_tool_error_detail(Some(&tool_ok), Some("src/main.rs")));

        let info_err = RoomStepRecord {
            kind: "info".into(),
            ..tool_err
        };
        assert!(!is_tool_error_detail(Some(&info_err), Some("[error] info")));

        // `start_parallel_dev` and `start_sequential_dev` summary tags stay non-stop-loss even
        // when the body mentions "止损" / "stop-loss", matching `is_write_upgrade_capsule`.
        for phase in ["start_parallel_dev", "start_sequential_dev"] {
            let zh_body = "裁判转入并行开发（Claude, Antigravity） — 方案已对齐，无需止损";
            let (_, _, is_sl_zh) = format_arbiter_capsule(phase, zh_body, Lang::Zh);
            assert!(!is_sl_zh, "{phase} must not be classified as stop-loss");
            assert!(is_write_upgrade_capsule(phase, zh_body));

            let en_body = "Proceed directly; no stop-loss needed";
            let (line_en, _, is_sl_en) = format_arbiter_capsule(phase, en_body, Lang::En);
            assert!(!is_sl_en, "{phase} English body must not be classified as stop-loss");
            assert!(is_write_upgrade_capsule(phase, en_body));
            assert!(line_en.starts_with("Arbiter · Dev"));
        }
    }

    #[test]
    fn skill_step_icon_and_activity_pill_localization() {
        assert_eq!(step_icon("skill"), "package");
        let step = RoomStepRecord {
            id: 7,
            msg_id: 99,
            step_no: 1,
            kind: "skill".into(),
            label: "Skill /web".into(),
            detail: "Claude · Global".into(),
            ts: String::new(),
        };
        let (glyph_zh, lbl_zh, det_zh, wait_zh, tip_zh) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[step.clone()], Lang::Zh);
        assert_eq!(glyph_zh, "running");
        assert_eq!(lbl_zh, "技能 /web");
        assert_eq!(det_zh.as_deref(), Some("Claude · Global"));
        assert!(!wait_zh);
        assert_eq!(tip_zh.as_deref(), Some("技能 /web · Claude · Global"));

        let (_, lbl_en, _, _, _) =
            format_activity_pill_content(RoomMessageStatus::Streaming, &[step], Lang::En);
        assert_eq!(lbl_en, "Skill /web");
    }

    #[test]
    fn single_image_box_preserves_aspect_ratio_and_clamps() {
        assert_eq!(single_image_box(Some(1920), Some(1080)), (260.0, 146.0));
        assert_eq!(single_image_box(Some(600), Some(1200)), (100.0, 200.0));
        assert_eq!(single_image_box(Some(160), Some(120)), (160.0, 120.0));
        assert_eq!(single_image_box(Some(2000), Some(20)), (260.0, 64.0));
        assert_eq!(single_image_box(None, None), (220.0, 150.0));
    }

    #[test]
    fn composer_hint_and_image_metadata_formatting() {
        assert!(composer_hint_tooltip(Lang::Zh).contains("Enter"));
        assert!(composer_hint_tooltip(Lang::Zh).contains("Shift+Enter"));
        assert!(composer_hint_tooltip(Lang::Zh).contains("Ctrl+Enter"));
        assert!(composer_hint_tooltip(Lang::En).contains("Shift+Enter"));
        assert_eq!(
            format_image_meta("shot.png", Some(1280), Some(720), 256 * 1024),
            "shot.png · 1280×720 · 256 KB"
        );
        assert_eq!(format_image_bytes(2 * 1024 * 1024), "2.0 MB");
    }

    #[test]
    fn mention_list_child_index_accounts_for_section_headers() {
        // Members (2) + [files header] + Files (2):
        // child 0 = Claude, child 1 = Codex, child 2 = files header, child 3 = a.rs, child 4 = b.rs
        let at_items = vec![
            Completion::Member(Vendor::Claude),
            Completion::Member(Vendor::Codex),
            Completion::File("src/a.rs".into()),
            Completion::File("src/b.rs".into()),
        ];
        assert_eq!(mention_list_child_index(&at_items, 0), 0);
        assert_eq!(mention_list_child_index(&at_items, 1), 1);
        assert_eq!(mention_list_child_index(&at_items, 2), 3);
        assert_eq!(mention_list_child_index(&at_items, 3), 4);

        // Slash: [hdr0] + builtin0 + builtin1 + [hdr1] + proj0 + [hdr2] + global0
        let mk_slash = |cmd: &str, is_builtin: bool, is_project: bool| Completion::Slash {
            cmd: cmd.into(),
            desc: String::new(),
            arg_hint: None,
            origin_badge: None,
            scope_badge: None,
            has_hooks: false,
            is_builtin,
            is_project,
            append_space: !is_builtin,
        };
        let slash_items = vec![
            mk_slash("/compact", true, false),
            mk_slash("/clear", true, false),
            mk_slash("/deploy", false, true),
            mk_slash("/web", false, false),
        ];
        // sel 0 returns 0 so wrapping back to top reveals the first section header too.
        assert_eq!(mention_list_child_index(&slash_items, 0), 0);
        // child 0 = hdr0, child 1 = /compact, child 2 = /clear, child 3 = hdr1, child 4 = /deploy, child 5 = hdr2, child 6 = /web
        assert_eq!(mention_list_child_index(&slash_items, 1), 2);
        assert_eq!(mention_list_child_index(&slash_items, 2), 4);
        assert_eq!(mention_list_child_index(&slash_items, 3), 6);
    }

    #[test]
    fn composer_action_mode_switches_between_send_stop_and_both() {
        assert_eq!(composer_action_mode(false, false), ComposerActionMode::Send);
        assert_eq!(composer_action_mode(false, true), ComposerActionMode::Send);
        assert_eq!(composer_action_mode(true, false), ComposerActionMode::StopOnly);
        assert_eq!(composer_action_mode(true, true), ComposerActionMode::StopAndSend);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComposerActionMode {
    Send,
    StopOnly,
    StopAndSend,
}

fn composer_action_mode(room_running: bool, can_send: bool) -> ComposerActionMode {
    match (room_running, can_send) {
        (true, false) => ComposerActionMode::StopOnly,
        (true, true) => ComposerActionMode::StopAndSend,
        (false, _) => ComposerActionMode::Send,
    }
}
