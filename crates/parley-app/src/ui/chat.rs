//! Chat stage: the bottom-anchored timeline (virtualised `list`; in-flight replies stream in its
//! last item) as a group chat: the user's dark bubbles on the right, members' light
//! ones on the left beside their mark. Also message actions, member and collaboration popups, @ and / completion, the docked
//! diff / file panel and the terminal. The header, composer and home screen have their own files.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use gpui::{
    div, img, list, prelude::*, px, relative, AnyElement, ClipboardItem, Context, Div,
    AnimationExt, DragMoveEvent, SpringAnimation, SpringPlayback, ElementId, ExternalPaths,
    Focusable, FontWeight, MouseButton, ObjectFit, SharedString, Stateful, StyledText, Window,
};
use parley_core::{
    BrokenSlotInfo, DeleteMessageScope, PausedGitOp, RoomCollabMode, RoomImageAttachment,
    RoomMessageStatus, RoomSender, RoomStepRecord, RoomWorkspaceHealth, SendRoomMessageRequest,
    SlotRecoveryResult, UpdateRoomRequest, Vendor, VendorModelCatalog, VendorModelOption,
};

use parley_core::rooms::files::{KIND_FOLDER, KIND_IMAGE, KIND_MARKDOWN, KIND_OTHER};
use parley_core::rooms::subagents::{SubagentInfo, SUBAGENT_STEP};

use super::components::{button, BtnKind, OwnWheel};
use super::components::{
    brand, callout, glyph, icon, icon_button, live_dot, segment, switch, tip,
    Tone,
};
use super::format;
use super::i18n::Lang;
use super::markdown;
use super::motion::{self, Morph, Source};
use super::room_modal::{
    default_effort_hint, default_model_hint, effort_button_label, find_model_option,
    model_button_label, resolve_member_model_effort, sanitize_effort_for_model,
    supported_efforts_for_model,
};
use super::selectable_text::{step_blocks, BlockKey, ChatSelectionHost, SelectableText, REPLY_BLOCKS};
use super::settings::{default_login_cmd, SettingsTab};
use super::terminal;
use super::theme::{self, c};
use super::{
    AutoState, ChatMsg, Completion, ImagePreviewItem, Load, RoomView, Workbench,
};

/// Width of the message column.
pub(crate) const COL: f32 = 780.;
/// Widest a chat bubble gets, and the avatar beside it.
const BUBBLE_W: f32 = 690.;
const AVATAR: f32 = 28.;

/// Small action button under a message or inside a card (24px).
pub(crate) fn small_btn(id: impl Into<ElementId>, ghost: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(10.))
        .relative()
        .text_size(px(theme::p().TEXT_SM))
        .text_color(c(theme::p().TEXT_2))
        .whitespace_nowrap()
        .cursor_pointer()
        .child(if ghost {
            motion::face(12.)
        } else {
            motion::face(12.).outlined()
        })
}

/// Small inert button matching `small_btn` height (24px) for in-flight busy states.
pub(crate) fn small_btn_disabled(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(10.))
        .rounded_full()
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
        .px(px(11.))
        .relative()
        .text_size(px(theme::p().TEXT_SM))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(t.ON_INK))
        .whitespace_nowrap()
        .cursor_pointer()
        .child(motion::face(12.).solid(bg, hover))
}

/// Icon-only message action (26px); the label is the tooltip.
fn act_btn(id: impl Into<ElementId>, name: &'static str, color: u32, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(26.))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .relative()
        .cursor_pointer()
        .tooltip(tip(label))
        .child(motion::face(theme::p().R_CONTROL))
        .child(icon(name, 14., color))
}

/// Dragging the left edge of the diff / file panel.
struct PanelResize;

/// Little label inside a message header ("已停止", "出错").
pub(crate) fn tag(icon_name: Option<&'static str>, text: impl Into<SharedString>, bg: u32, fg: u32) -> Div {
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
        "narration" => "message",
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
    /// Width right of the sidebar.
    pub(crate) fn stage_width(&self, window: &Window) -> f32 {
        let rail = if self.prefs.sidebar_collapsed { 0. } else { super::rail::RAIL_W };
        window.viewport_size().width / px(1.) - rail
    }

    /// Side margin of the page.
    pub(crate) fn page_pad(&self) -> f32 {
        if self.chat_w < 720. {
            24.
        } else {
            44.
        }
    }

    pub(crate) fn render_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut stage = div().flex_1().min_w(px(0.)).h_full().bg(c(theme::p().BG)).flex().flex_col();
        self.panel_full = false;
        if self.room.is_some() {
            let avail = self.stage_width(window);
            let panel_open = self.side_panel_open();
            // Too narrow for chat and code side by side: the panel takes the whole body.
            self.panel_full = panel_open && avail < 860.;
            let panel_w = self.panel_w.unwrap_or(avail * 0.5).clamp(400., (avail - 420.).max(400.));
            self.chat_w = avail
                - match (panel_open, self.room_drawer_open) {
                    (true, _) => panel_w,
                    (false, true) => 288.,
                    _ => 0.,
                };

            let mut body_row = div()
                .relative()
                .flex_1()
                .min_w(px(0.))
                .min_h(px(0.))
                .flex()
                .border_t_1()
                .border_color(c(theme::p().BORDER_SOFT));
            let gliding = self.moves.gliding();
            if !self.panel_full {
                // The column takes its new place at once and glides there from where it was, so
                // text wraps only once.
                let centre = self.chat_w / 2.;
                body_row = body_row.child(self.render_chat_column(window, cx).with_spring(
                    "chat-glide",
                    SpringAnimation::new(motion::glide())
                        .to(centre)
                        .with_epsilon(0.3)
                        .playback(if gliding { SpringPlayback::Running } else { SpringPlayback::Completed }),
                    move |el, v| el.relative().left(px(v - centre)),
                ));
            }
            if panel_open {
                // A diff grows out of the card it was opened from.
                let source = self
                    .drawer
                    .as_ref()
                    .and_then(|d| motion::card_bounds(d.msg_id))
                    .map(Source::Rect)
                    .unwrap_or(Source::Right);
                let panel = if self.drawer.is_some() {
                    self.render_diff_panel(cx)
                } else if self.file_drawer.is_some() {
                    self.render_file_panel(cx)
                } else {
                    self.render_agent_panel(cx)
                };
                let panel = Morph::new(("panel", self.moves.panel_seq), source, panel).docked(self.moves.panel_at.clone());
                if self.panel_full {
                    body_row = body_row.child(div().flex_1().min_w(px(0.)).child(panel));
                } else {
                    body_row = body_row
                        .on_drag_move::<PanelResize>(cx.listener(|wb, ev: &DragMoveEvent<PanelResize>, _, cx| {
                            wb.panel_w = Some((ev.bounds.right() - ev.event.position.x) / px(1.));
                            cx.notify();
                        }))
                        .child(
                            div()
                                .relative()
                                .w(px(panel_w))
                                .flex_none()
                                .h_full()
                                .border_l_1()
                                .border_color(c(theme::p().BORDER))
                                .child(panel)
                                .child(
                                    div()
                                        .id("panel-resize")
                                        .absolute()
                                        .left(px(-4.))
                                        .top_0()
                                        .w(px(8.))
                                        .h_full()
                                        .occlude()
                                        .cursor_col_resize()
                                        .on_drag(PanelResize, |_, _, _, cx| cx.new(|_| gpui::Empty)),
                                ),
                        );
                }
            } else if self.room_drawer_open {
                if let Some(drawer) = self.render_room_info_drawer(window, cx) {
                    body_row = body_row.child(motion::enter_xy(
                        div().flex_none().h_full().child(drawer),
                        ("info", self.moves.info_seq),
                        0,
                        48.,
                        0.,
                    ));
                }
            }

            stage = stage.child(self.render_header(window, cx)).child(body_row);
        } else {
            stage = stage.child(self.render_home(window, cx));
        }
        if self.terminal_open || self.moves.gliding() {
            let open = self.terminal_open;
            let max = self.sheet_max(window);
            let rest = self.moves.sheet_h.min(max);
            let held = self.moves.sheet_drag.as_ref().map(|d| d.h);
            let target = if open { held.unwrap_or(rest) } else { 0. };
            // The terminal keeps its resting size while the sheet moves over it; resizing the
            // shell on every frame would make it redraw constantly.
            let inner = div().h(px(rest)).flex().flex_col().child(self.render_terminal_drawer(cx));
            stage = stage.child(
                div().flex_none().overflow_hidden().bg(c(theme::p().BG)).child(inner).with_spring(
                    "terminal-sheet",
                    SpringAnimation::new(motion::snappy())
                        .to(target)
                        .from(if self.moves.gliding() && open { 0. } else { target })
                        .with_epsilon(0.4)
                        .playback(if held.is_some() { SpringPlayback::Completed } else { SpringPlayback::Running }),
                    |el, v| el.h(px(v.max(0.))),
                ),
            );
        }
        // Everything right of the sidebar moves as one sheet when the sidebar comes or goes.
        let edge = window.viewport_size().width / px(1.) - self.stage_width(window);
        stage.with_spring(
            "stage-slide",
            SpringAnimation::new(motion::glide()).to(edge).with_epsilon(0.3).playback(if self.moves.gliding() {
                SpringPlayback::Running
            } else {
                SpringPlayback::Completed
            }),
            move |el, v| el.relative().left(px(v - edge)),
        )
    }

    /// Banners, timeline and composer of the open room.
    fn render_chat_column(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let archived = self.room.as_ref().is_some_and(|rv| rv.room.archived);
        let mut col = div()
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
                        style.bg(c(theme::p().BLUE_TINT))
                    } else {
                        style
                    }
                })
                .on_drop(cx.listener(|wb, paths: &ExternalPaths, _, cx| {
                    wb.stage_local_image_paths(paths.paths().to_vec(), cx);
                }))
            });
        if let Some(banner) = self.render_workspace_health_banner(cx) {
            col = col.child(banner);
        }
        if let Some(banner) = self.render_quota_pause_banner(cx) {
            col = col.child(banner);
        } else if let Some(banner) = self.render_auto_relay_cap_banner(cx) {
            col = col.child(banner);
        }
        let timeline = div()
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
            .flex()
            .flex_col()
            .child(self.render_timeline(cx));
        let weak_wb = cx.weak_entity();
        let copied_sel_msg: SharedString = self.lang.t("已复制所选内容", "Copied selection").into();
        col.child(
            ChatSelectionHost::new(self.chat_selection.clone(), timeline)
                .with_on_right_click_copy(move |_, _, cx| {
                    let msg = copied_sel_msg.clone();
                    let _ = weak_wb.update(cx, |wb, cx| wb.show_copy_toast(msg, cx));
                }),
        )
        .child(self.render_composer(window, cx))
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

    // --- member & collaboration popups ---

    /// One member's model, reasoning effort, context and session actions; opens from the composer.
    /// On the home screen it sets the next room's member, so there is no session part.
    pub(crate) fn render_member_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pop = self.member_popover.as_ref()?;
        let l = self.lang;
        let v = pop.vendor;
        let home = self.room.is_none();
        #[derive(Default)]
        struct Shown {
            room_id: String,
            enabled: bool,
            model: String,
            effort: String,
            native_session_id: String,
            last_turn_context_tokens: u64,
            turn_count: u64,
        }
        let m = match self.room.as_ref() {
            Some(rv) => {
                let m = rv.member(v)?;
                Shown {
                    room_id: rv.room.room_id.clone(),
                    enabled: m.enabled,
                    model: m.model.clone(),
                    effort: m.effort.clone(),
                    native_session_id: m.native_session_id.clone(),
                    last_turn_context_tokens: m.last_turn_context_tokens,
                    turn_count: m.turn_count,
                }
            }
            None => {
                let (model, effort) = self.home_model(v);
                let enabled = self.home_member_list().contains(&v);
                Shown { enabled, model, effort, ..Default::default() }
            }
        };
        let room_id = m.room_id.clone();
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
            .max_h(px(540.))
            .overflow_y_scroll()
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
                .when(home, |d| {
                    d.child(
                        small_btn("mpop-back", true)
                            .px(px(4.))
                            .tooltip(tip(l.t("返回成员列表", "Back to members")))
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.member_popover = None;
                                wb.menu = Some(super::composer::ComposerMenu::Members);
                                cx.notify();
                            }))
                            .child(icon("chevron-left", 14., theme::p().ICON)),
                    )
                })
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
                        .child(match (home, enabled) {
                            (true, true) => l.t("参加", "Joins"),
                            (true, false) => l.t("不参加", "Stays out"),
                            (false, true) => l.t("已启用", "Active"),
                            (false, false) => l.t("已停用", "Muted"),
                        })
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
                .own_wheel("mpop-model-list", 0)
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
                        .flex_shrink_0()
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
                    .flex_shrink_0()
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
                        .flex_shrink_0()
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
                    .flex_shrink_0()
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

        Some(self.pop_place("member-in", card))
    }

    /// Floating four-mode collaboration selector anchored above the composer toolbar.
    pub(crate) fn render_collab_mode_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.collab_popover_open {
            return None;
        }
        let l = self.lang;
        let room = self.room.as_ref().map(|rv| &rv.room);
        let current = room.map(|r| r.collab_mode).unwrap_or_else(|| self.home_collab_mode(cx));
        let auto_chat = room.map(|r| r.auto_chat_enabled);
        let arbiter_on = Self::engine(cx).config_snapshot().arbiter.is_enabled();
        let supports_iso = room.is_some_and(|r| {
            r.supports_isolated_git() && r.edit_mode == parley_core::RoomEditMode::Isolated
        });

        let options: [(RoomCollabMode, &'static str, &str, &str, u32); 4] = [
            (
                RoomCollabMode::Auto,
                "brain",
                l.t("自动安排", "Auto"),
                if arbiter_on {
                    l.t(
                        "由裁判看每轮内容，决定讨论还是动手、谁来做，够了就及时停。",
                        "Arbiter picks discuss, parallel dev, sequential relay, or single target each turn, with direct stop-loss and anti-rework.",
                    )
                } else {
                    l.t(
                        "裁判还没开，现在会按「一起讨论」进行。可在「设置 → 代理与登录」里开启。",
                        "Arbiter is currently off (falls back to parallel discuss); enable CLI or API arbiter in Settings → Agents & login.",
                    )
                },
                if arbiter_on { theme::p().BLUE_INK } else { theme::p().MUTED },
            ),
            (
                RoomCollabMode::Discuss,
                "messages",
                l.t("一起讨论", "Discuss"),
                l.t(
                    "各自独立出主意，这一轮互相看不到对方的回答，不改文件。",
                    "All members think in parallel without seeing each other's reply (zero anchor bias, read-only).",
                ),
                theme::p().BLUE_INK,
            ),
            (
                RoomCollabMode::ParallelDev,
                "wrench",
                l.t("同时开发", "Build in parallel"),
                if supports_iso {
                    l.t(
                        "每位在自己的分支上同时写代码，互不影响，看过再合并。",
                        "Members code simultaneously on isolated Git worktrees with zero build or diff conflicts.",
                    )
                } else {
                    l.t(
                        "大家在同一个文件夹里同时写，会提醒各自只改分到的文件。",
                        "Members code simultaneously for speed; shared folder enforces file-boundary hints (avoid concurrent builds).",
                    )
                },
                theme::p().GREEN_INK,
            ),
            (
                RoomCollabMode::SequentialDev,
                "repeat",
                l.t("轮流接力", "Take turns"),
                l.t(
                    "一位接一位改，后一位能看到前一位的代码和回复，适合改同一批文件。",
                    "Runs one by one so later peers see earlier edits and replies (best for shared-file integration).",
                ),
                theme::p().AMBER_INK,
            ),
        ];

        let mut card = div()
            .id("collab-mode-popover")
            .occlude()
            .w(px(376.))
            .p(px(6.))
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
                    .child(l.t("协作模式", "Collaboration mode")),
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
                    .when(active, |d| d.bg(c(theme::p().SELECTED)))
                    .cursor_pointer()
                    .when(!active, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.collab_popover_open = false;
                        if wb.room.is_some() {
                            wb.set_room_collab_mode(mode, cx);
                        } else {
                            wb.home_mode = Some(mode);
                        }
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

        if let Some(on) = auto_chat {
            card = card.child(div().h(px(1.)).my(px(2.)).bg(c(theme::p().BORDER_SOFT))).child(
                div()
                    .id("collab-auto-chat")
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .px(px(9.))
                    .py(px(8.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(rv) = wb.room.as_mut() {
                            rv.room.auto_chat_enabled = !on;
                        }
                        wb.patch_room(
                            UpdateRoomRequest { auto_chat_enabled: Some(!on), ..Default::default() },
                            cx,
                        );
                        cx.notify();
                    }))
                    .child(icon("messages", 14., theme::p().ICON))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(theme::p().TEXT_SM))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(l.t("自动互聊", "Auto-chat")),
                            )
                            .child(
                                div()
                                    .text_size(px(theme::p().TEXT_XS))
                                    .line_height(px(16.))
                                    .text_color(c(theme::p().MUTED))
                                    .child(l.t(
                                        "成员回复后互相接话，直到聊完或你停止",
                                        "Members keep replying to each other until done or stopped",
                                    )),
                            ),
                    )
                    .child(switch(on, true)),
            );
        }
        Some(self.pop_place("mode-in", card))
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
                                rv.follow_tail();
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
                                rv.follow_tail();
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
        let Some(rv) = self.room.as_mut() else {
            self.toggle_home_member(v, cx);
            return;
        };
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
        let unread_below = rv.unread_below;
        let busy_here = rv.has_active_runs() || self.is_room_arbiter_routing(&rv.room.room_id);
        let away = rv.is_scrolled_away_from_tail();
        let inline_notice = self
            .notice_in_timeline()
            .then(|| self.render_notice(px(8.), cx))
            .flatten();
        let (jump_label, accent_jump): (SharedString, bool) = if has_newer {
            (l.t("回到最新消息", "Back to latest").into(), true)
        } else if unread_below > 0 && busy_here {
            (
                match l {
                    Lang::Zh => format!("{unread_below} 条新回复 · 回复中").into(),
                    Lang::En => format!("{unread_below} new · replying").into(),
                },
                true,
            )
        } else if unread_below > 0 {
            (
                match l {
                    Lang::Zh => format!("{unread_below} 条新回复").into(),
                    Lang::En if unread_below == 1 => "1 new reply".into(),
                    Lang::En => format!("{unread_below} new replies").into(),
                },
                true,
            )
        } else {
            (l.t("回到最新", "Jump to bottom").into(), false)
        };
        let room_in = ("room-in", self.moves.room_seq);
        let timeline = div()
            .flex_1()
            .min_h(px(0.))
            .relative()
            .child(list(state.clone(), cx.processor(|wb, ix: usize, window, cx| wb.render_item(ix, window, cx))).size_full())
            .when(away, |d| {
                d.child(
                    div().absolute().bottom(px(12.)).left_0().right_0().flex().justify_center().child(
                        div()
                            .id("jump-latest")
                            .occlude()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .h(px(30.))
                            .px(px(13.))
                            .rounded_full()
                            .bg(c(if accent_jump { theme::p().BLUE_TINT } else { theme::p().CARD_BG }))
                            .border_1()
                            .border_color(c(if accent_jump {
                                theme::p().FOCUS_BORDER
                            } else {
                                theme::p().BORDER_CONTROL
                            }))
                            .shadow_lg()
                            .text_size(px(theme::p().TEXT_SM))
                            .font_weight(if accent_jump { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                            .text_color(c(if accent_jump { theme::p().BLUE_INK } else { theme::p().TEXT }))
                            .cursor_pointer()
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .tooltip(tip(l.t("回到底部（End）", "Jump to bottom (End)")))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.jump_to_latest(cx)))
                            .when(busy_here, |d| d.child(live_dot()))
                            .child(icon(
                                "arrow-down",
                                13.,
                                if accent_jump { theme::p().BLUE_INK } else { theme::p().ICON },
                            ))
                            .child(jump_label),
                    ),
                )
            })
            .when_some(inline_notice, |d, n| d.child(n));
        motion::enter(timeline, room_in, 0, 14.)
    }

    fn render_item(&mut self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(rv) = self.room.as_ref() else { return div().into_any_element() };
        let n = rv.msgs.len();
        let inner = if ix == 0 {
            self.render_intro(cx)
        } else if ix > n {
            self.render_live_tail(cx)
        } else if rv.msgs[ix - 1].vendor().is_some() {
            // The first reply of a row draws the whole row; the others keep an empty slot so list
            // indices stay one per message.
            let row = reply_row(&rv.msgs, ix - 1);
            if row.start != ix - 1 {
                return div().into_any_element();
            }
            let mut replies: Vec<&ChatMsg> = rv.msgs[row.clone()].iter().collect();
            if row.end == n {
                replies.extend(joined_active(rv, &rv.msgs[row]));
            }
            self.render_replies(replies, cx)
        } else {
            self.render_message(&rv.msgs[ix - 1], cx)
        };
        self.page(inner)
    }

    /// Centre `inner` on the page with its side margins.
    fn page(&self, inner: impl IntoElement) -> AnyElement {
        div()
            .w_full()
            .flex()
            .justify_center()
            .px(px(self.page_pad()))
            .child(div().w_full().max_w(px(COL)).min_w(px(0.)).child(inner))
            .into_any_element()
    }

    /// Replies that ran at the same time, in a fixed member order so nothing jumps when one
    /// finishes before another.
    fn render_replies(&self, mut replies: Vec<&ChatMsg>, cx: &mut Context<Self>) -> AnyElement {
        replies.sort_by_key(|m| Vendor::ALL.iter().position(|v| Some(*v) == m.vendor()));
        let mut col = div().w_full().min_w(px(0.)).flex().flex_col();
        for m in replies {
            col = col.child(self.render_message(m, cx));
        }
        col.into_any_element()
    }

    /// Last list item: replies in flight that did not join the committed row above. Finished ones
    /// leave it for their place in the timeline.
    fn render_live_tail(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(rv) = self.room.as_ref() else { return div().into_any_element() };
        let mut col = div().w_full().min_w(px(0.)).flex().flex_col().pb(px(28.));
        // In an older slice (search jump) the live replies would sit under unrelated messages.
        if rv.has_newer {
            return col.into_any_element();
        }
        let joined: Vec<i64> = match rv.msgs.last() {
            Some(last) if last.vendor().is_some() => {
                let row = reply_row(&rv.msgs, rv.msgs.len() - 1);
                joined_active(rv, &rv.msgs[row]).map(|m| m.rec.msg_id).collect()
            }
            _ => Vec::new(),
        };
        // Everyone already at work first; whoever still waits for a turn comes below.
        let (waiting, running): (Vec<&ChatMsg>, Vec<&ChatMsg>) = rv
            .active_runs
            .iter()
            .filter(|m| !joined.contains(&m.rec.msg_id))
            .partition(|m| m.rec.status == RoomMessageStatus::Queued);
        if !running.is_empty() {
            col = col.child(self.render_replies(running, cx));
        }
        if !waiting.is_empty() {
            col = col.child(self.render_replies(waiting, cx));
        }
        if rv.active_runs.is_empty() {
            if let Some(phase) = self.room_arbiter_active_phase(&rv.room.room_id) {
                col = col.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .pl(px(AVATAR + 12.))
                        .py(px(14.))
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().MUTED))
                        .child(live_dot())
                        .child(arbiter_checking_status_line(phase, self.lang)),
                );
            }
        }
        col.into_any_element()
    }

    fn render_intro(&self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
        if rv.has_more {
            return div()
                .flex()
                .py(px(12.))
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
            .justify_center()
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().FAINT))
            .child(what);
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

    /// One message, committed or still streaming.
    fn render_message(&self, m: &ChatMsg, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let rv = self.room.as_ref().expect("room open");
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
                if let Some(task) = &att.task {
                    return self.render_task_card(id, task, cx);
                }
                if att.kind == "context_clear"
                    || att.kind == parley_core::rooms::tasks::NOTICE_CARD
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
                        (theme::p().BG, theme::p().BG, theme::p().MUTED)
                    };
                    let capsule = div()
                        .id(("arbiter-capsule", id as usize))
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .max_w(px(660.))
                        .when(is_stop_loss || is_write_upgrade, |d| d.px(px(10.)))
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
                            .items_start()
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
                        .pt(px(16.))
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

        // The user's own bubble, right-aligned and dark; time, recipients and actions on hover.
        if rec.sender == RoomSender::User {
            let everyone = rv.enabled_members();
            let all = everyone.len() > 1 && everyone.iter().all(|v| rec.mentions.contains(v));
            let to = if rec.mentions.is_empty() || all {
                l.t("发给全部成员", "to everyone").to_string()
            } else {
                let names: Vec<&str> = rec.mentions.iter().map(|v| format::member_name(*v)).collect();
                match l {
                    Lang::Zh => format!("发给 {}", names.join("、")),
                    Lang::En => format!("to {}", names.join(", ")),
                }
            };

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
                rv.has_newer || later_user_turns > 0 || unsettled_code_cards > 0 || tail_msgs > 1;

            let mut user_acts = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_end()
                .gap(px(2.))
                .min_h(px(28.))
                .when(
                    !confirming_del && !confirming_rewind && !copied && !rewinding && !deleting,
                    |d| d.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.)),
                );

            if confirming_rewind {
                let impact_note = if rv.has_newer && unsettled_code_cards > 0 {
                    match l {
                        Lang::Zh => format!("将同步撤回窗口外更新消息及至少 {unsettled_code_cards} 处代码改动"),
                        Lang::En => format!("Will revert unseen newer messages & {unsettled_code_cards}+ edits"),
                    }
                } else if rv.has_newer {
                    l.t(
                        "将同步撤回窗口外更新的消息与代码改动",
                        "Will also revert unseen newer messages & edits",
                    )
                    .to_string()
                } else if unsettled_code_cards > 0 {
                    match l {
                        Lang::Zh => format!("将撤回共 {tail_msgs} 条消息并还原 {unsettled_code_cards} 处代码改动"),
                        Lang::En => format!("Will withdraw {tail_msgs} messages & revert {unsettled_code_cards} code edits"),
                    }
                } else {
                    match l {
                        Lang::Zh => format!("将撤回本条及后续共 {tail_msgs} 条消息，原话放回输入框"),
                        Lang::En => format!("Will withdraw this & {tail_msgs} messages total, restoring prompt"),
                    }
                };
                user_acts = user_acts
                    .child(
                        div()
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().AMBER_INK))
                            .mr(px(4.))
                            .child(impact_note),
                    )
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
                                if wb.busy.contains(&(id, "rewind")) {
                                    return;
                                }
                                wb.set_confirm(None);
                                wb.rewind_message(id, cx);
                            }))
                            .child(if rewinding {
                                l.t("撤回中…", "Rewinding…")
                            } else {
                                l.t("确认撤回", "Confirm rewind")
                            }),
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
                    .child(
                        div()
                            .mr(px(6.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().FAINT))
                            .child(format!("{} · {to}", format::when(&rec.created_at))),
                    )
                    .when(has_copy_text, |d| {
                        d.child(
                            act_btn(
                                "copy-own",
                                if copied { "check" } else { "copy" },
                                if copied { theme::p().GREEN_INK } else { theme::p().ICON },
                                if copied { l.t("已复制", "Copied") } else { l.t("复制", "Copy") },
                            )
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                wb.mark_copied(copy_key.clone(), cx);
                            })),
                        )
                    })
                    .when(!archived && !turn_active, |d| {
                        d.child(
                            act_btn("edit-resend", "pencil", theme::p().ICON, l.t(
                                "编辑重发：发送时替换这一轮，并重置受影响的会话",
                                "Edit & resend: replaces this turn on send and resets affected sessions",
                            ))
                            .on_click(cx.listener(move |wb, _, window, cx| wb.edit_and_resend(id, window, cx))),
                        )
                    })
                    .when(!archived, |d| {
                        d.child(
                            act_btn("fork-here", "git-branch", theme::p().ICON, l.t("从这里分叉一个新群", "Fork a new chat from here"))
                                .on_click(cx.listener(move |wb, _, _, cx| wb.fork_from_message(id, cx))),
                        )
                    })
                    .when(!archived && !room_busy, |d| {
                        d.child(
                            act_btn(("rewind-here", id as usize), "rotate-ccw", theme::p().ICON, if rewinding {
                                l.t("撤回中…", "Rewinding…")
                            } else {
                                l.t(
                                    "撤回到这里：本条及之后的回复、代码改动和会话一起撤回，原话放回输入框",
                                    "Rewind to here: withdraws this and every later reply, edit and session; your text returns to the composer",
                                )
                            })
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if wb.busy.contains(&(id, "rewind")) {
                                    return;
                                }
                                if needs_rewind_confirm {
                                    wb.set_confirm(Some((id, "rewind_here")));
                                    cx.notify();
                                } else {
                                    wb.rewind_message(id, cx);
                                }
                            })),
                        )
                    })
                    .when(!archived && !turn_active && !room_busy, |d| {
                        d.child(
                            act_btn("del-turn", "trash", theme::p().ICON, l.t(
                                "删除这条提问和本轮回复",
                                "Delete this prompt and its replies",
                            ))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                wb.set_confirm(Some((id, "delete_turn")));
                                cx.notify();
                            })),
                        )
                    });
            }

            let has_images = !rec.images.is_empty();
            let raw_text = m.text();
            let has_text = !raw_text.trim().is_empty();
            let (needs_collapse, line_count) = user_msg_needs_collapse(raw_text);
            let is_expanded = self.expanded_user_msgs.contains(&id);
            let ground = markdown::Ground::Dark;
            let md_callbacks = md_callbacks.on(ground);
            let mut bubble = div()
                .flex()
                .flex_col()
                .min_w(px(0.))
                .max_w(px(620.))
                .px(px(17.))
                .py(px(10.))
                .rounded(px(18.))
                .rounded_br(px(5.))
                .bg(c(theme::p().INK))
                .text_color(c(theme::p().ON_INK))
                .font_family(super::fonts::ui())
                .text_size(px(14.5))
                .line_height(px(24.));
            if has_images {
                let imgs_el = self.render_message_images(id, &rv.room.room_id, &rec.images, cx);
                bubble = bubble.child(if has_text { imgs_el.mb(px(6.)) } else { imgs_el });
            }
            if has_text || !has_images {
                let body_md = markdown::render_markdown_with_callbacks(&m.blocks(), l, md_callbacks);
                if needs_collapse && !is_expanded {
                    bubble = bubble
                        .child(div().max_h(px(220.)).overflow_hidden().child(body_md))
                        .child(
                            div()
                                .id(("user-expand", id as usize))
                                .mt(px(6.))
                                .pt(px(4.))
                                .border_t_1()
                                .border_color(c(ground.line()))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(theme::p().TEXT_XS))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(ground.link()))
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.8))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.expanded_user_msgs.insert(id);
                                    wb.remeasure_msg(id);
                                    cx.notify();
                                }))
                                .child(icon("chevron-down", 11., ground.link()))
                                .child(match l {
                                    Lang::Zh => format!("展开全部（共 {line_count} 行）"),
                                    Lang::En => format!("Show all ({line_count} lines)"),
                                }),
                        );
                } else {
                    bubble = bubble.child(body_md);
                    if needs_collapse {
                        bubble = bubble.child(
                            div()
                                .id(("user-collapse", id as usize))
                                .mt(px(6.))
                                .pt(px(4.))
                                .border_t_1()
                                .border_color(c(ground.line()))
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .text_size(px(theme::p().TEXT_XS))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c(ground.quiet()))
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.8))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.expanded_user_msgs.remove(&id);
                                    wb.remeasure_msg(id);
                                    cx.notify();
                                }))
                                .child(icon("chevron-right", 11., ground.quiet()))
                                .child(l.t("收起", "Show less")),
                        );
                    }
                }
            }

            let row = div()
                .id(("msg", id as usize))
                .group(group)
                .w_full()
                .min_w(px(0.))
                .pt(px(14.))
                .flex()
                .flex_col()
                .when(highlighted, |d| d.rounded(px(theme::p().R_CARD)).bg(c(theme::p().BLUE_TINT)))
                // A full-width row with a capped bubble: Taffy then knows the width text wraps at.
                .child(div().w_full().min_w(px(0.)).flex().items_start().justify_end().child(bubble))
                .child(user_acts);
            // Flies up from the composer it was typed in.
            return if m.is_arriving() {
                motion::enter_xy(row, ("arrive", id as usize), 0, 24., 84.).into_any_element()
            } else {
                row.into_any_element()
            };
        }

        let name: SharedString = match rec.sender {
            RoomSender::User => l.t("你", "You").into(),
            RoomSender::Vendor(v) => format::member_name(v).into(),
            RoomSender::System => l.t("系统", "System").into(),
        };

        let mut who = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(8.))
            .min_h(px(22.))
            .pl(px(4.))
            .text_size(px(theme::p().TEXT_SM))
            .child(div().flex_none().text_color(c(theme::p().MUTED)).child(name));
        if rec.auto_round > 0 {
            who = who.child(
                div()
                    .flex_none()
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().FAINT))
                    .child(match l {
                        Lang::Zh => format!("接力 {}", rec.auto_round),
                        Lang::En => format!("relay {}", rec.auto_round),
                    }),
            );
        }
        let mut note: Option<AnyElement> = None;
        match rec.status {
            RoomMessageStatus::Queued | RoomMessageStatus::Streaming => {
                let stopping_this = self.stopping_msgs.contains(&id);
                note = Some(
                    // The ring around the avatar says it is working; here is only for how long.
                    div().flex().items_center().gap(px(4.)).child(
                        div()
                            .flex_none()
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().FAINT))
                            .child(if rec.status == RoomMessageStatus::Queued {
                                div().child(l.t("排队中", "queued"))
                            } else {
                                let elapsed = m
                                    .started_at
                                    .or_else(|| self.streaming_started_at.get(&id).copied())
                                    .map(|t| format::duration(t.elapsed().as_secs() as i64))
                                    .unwrap_or_else(|| {
                                        format::elapsed_since(super::active_run_effective_start_ts(rec))
                                    });
                                motion::ticker("clock", &elapsed, 18.)
                            }),
                    )
                    .child(
                        div()
                            .id(("stop-msg", id as usize))
                            .size(px(22.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(theme::p().R_CONTROL))
                            .cursor_pointer()
                            .when(stopping_this, |d| d.opacity(0.4))
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .tooltip(tip(if stopping_this {
                                l.t("停止中…", "Stopping…")
                            } else {
                                l.t("只停这一位", "Stop only this member")
                            }))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.stop_message(id, cx)))
                            .child(icon("square", 11., theme::p().MUTED)),
                    )
                    .into_any_element(),
                );
            }
            RoomMessageStatus::Cancelled => who = who.child(tag(None, l.t("已停止", "Stopped"), theme::p().SEGMENT_BG, theme::p().MUTED)),
            RoomMessageStatus::Error => who = who.child(tag(None, l.t("出错", "Error"), theme::p().RED_TINT, theme::p().RED_INK)),
            _ => {}
        }
        if !active {
            note = Some(self.reply_facts(rec, vendor, cx));
        }

        let ground = markdown::Ground::Bubble;
        // Inner lines that must not wrap (the step in progress) are cut at this width, not the bubble.
        let bubble_max = ((self.chat_w - self.page_pad() * 2.).min(COL) - AVATAR - 12.).min(BUBBLE_W);
        let page_md_callbacks = md_callbacks.clone().on(markdown::Ground::Page);
        let mut md_callbacks = md_callbacks.on(ground).with_block_offset(REPLY_BLOCKS);
        if m.is_flowing() {
            md_callbacks.wet = vendor.map(|v| motion::Wet {
                ages: std::rc::Rc::new(m.wet_ages()),
                skip: 0,
                light: motion::vendor_light(v),
                ground: theme::p().BUBBLE,
            });
        }
        // Interleaved process stream (`process_above`) sits directly on the page background above the rounded bubble;
        // `body` holds ONLY the final conclusion (plus choice cards & attachments); `after` under it.
        let mut process_above: Option<AnyElement> = None;
        let mut body = div().flex().flex_col();
        let mut after = div().w_full().min_w(px(0.)).max_w(px(BUBBLE_W)).flex().flex_col();
        let mut has_body = false;

        let text = m.text();
        let choice_extract = m.choices();
        let blocks = m.blocks();
        let duplicate_error = rec.status == RoomMessageStatus::Error
            && !rec.error.trim().is_empty()
            && text.trim() == rec.error.trim();
        let has_final_text = !text.trim().is_empty() && !duplicate_error;

        if vendor.is_some() {
            let visible_step_count = rec.steps.iter().filter(|s| s.kind != SUBAGENT_STEP).count();
            let proc_key = motion::fold_key("proc", id, 0);
            if active {
                if visible_step_count == 0 {
                    // Nothing has happened yet (queued or initial thinking before first tool/narration).
                    process_above = Some(
                        div()
                            .w_full()
                            .max_w(px(bubble_max))
                            .pl(px(4.))
                            .pb(px(4.))
                            .child(activity_pill(m, false, vendor, l).max_w(px(bubble_max - 8.)))
                            .into_any_element(),
                    );
                } else {
                    // It folds away when the reply is done.
                    motion::fold_hand_over(proc_key);
                    process_above = Some(self.render_process_stream(
                        m,
                        vendor,
                        true,
                        !has_final_text,
                        bubble_max,
                        &page_md_callbacks,
                        cx,
                    ));
                }
            } else if visible_step_count > 0 {
                // Completed messages collapse the process stream by default; spring open/closed on click.
                let open = self.expanded_steps.contains(&id);
                let proc_child = motion::fold_active(proc_key, open).then(|| {
                    self.render_process_stream(
                        m,
                        vendor,
                        false,
                        false,
                        bubble_max,
                        &page_md_callbacks,
                        cx,
                    )
                });
                process_above = Some(
                    motion::fold(
                        proc_key,
                        ("proc-fold", id as usize),
                        open,
                        false,
                        bubble_max,
                        proc_child,
                    )
                    .into_any_element(),
                );
            }
        }

        if let Some(list) = vendor.and_then(|_| self.render_agent_list(m, cx)) {
            has_body = true;
            body = body.child(list);
        }

        if has_final_text {
            has_body = true;
            let (face, size, lh) = if vendor.is_some() { super::fonts::ai_body() } else { (super::fonts::ui(), 14., 23.) };
            if !blocks.is_empty() {
                body = body.child(
                    div()
                        .font_family(face)
                        .text_size(px(size))
                        .line_height(px(lh))
                        .text_color(c(theme::p().TEXT))
                        .child(markdown::render_markdown_with_callbacks(&blocks, l, md_callbacks)),
                );
            }
            if let (Some(v), Some(ext)) = (vendor, choice_extract.as_ref()) {
                // Options stay locked until the reply is complete.
                let streaming = super::choices::ChoiceExtract::Streaming;
                body = body.child(self.render_choice_card(
                    id,
                    super::choices::ChoiceCardOwner::Vendor(v),
                    if m.is_flowing() { &streaming } else { ext },
                    cx,
                ));
            }
        } else if !active && rec.status == RoomMessageStatus::Done && vendor.is_some() && rec.attachment.is_none() {
            has_body = true;
            body = body.child(div().text_color(c(theme::p().MUTED)).child(l.t("（没有文字回复）", "(no text reply)")));
        }
        if rec.status == RoomMessageStatus::Error && !rec.error.trim().is_empty() {
            let err_text = rec.error.clone();
            let err_copy = err_text.clone();
            let err_copy_key = format!("err-{id}");
            let err_copied = self.is_copied(&err_copy_key);
            after = after.child(div().mt(px(if has_body { 6. } else { 0. })).child(callout(
                Tone::Danger,
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .text_size(px(theme::p().TEXT_SM))
                            .child(SelectableText::new(
                                BlockKey {
                                    msg_id: id,
                                    block_ix: REPLY_BLOCKS + 1_000_000,
                                },
                                StyledText::new(err_text.clone()),
                                err_text.into(),
                                self.chat_selection.clone(),
                            )),
                    )
                    .child(
                        small_btn("copy-err", true)
                            .h(px(22.))
                            .px(px(6.))
                            .when(err_copied, |d| d.text_color(c(theme::p().GREEN_INK)))
                            .tooltip(tip(l.t("复制错误信息", "Copy error")))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(err_copy.clone()));
                                wb.mark_copied(err_copy_key.clone(), cx);
                            }))
                            .child(icon(
                                if err_copied { "check" } else { "copy" },
                                12.,
                                if err_copied { theme::p().GREEN_INK } else { theme::p().RED_INK },
                            ))
                            .child(if err_copied { l.t("已复制", "Copied") } else { l.t("复制", "Copy") }),
                    ),
            )));
        }
        if rec.attachment.is_some() {
            let gap = if has_body { 10. } else { 0. };
            has_body = true;
            body = body.child(div().min_w(px(0.)).pt(px(gap)).child(self.render_card(m, rv, cx)));
        }
        if vendor.is_some() {
            after = after.child(if active {
                // Holds the place of the actions, so nothing jumps when the reply is done.
                div().h(px(28.)).into_any_element()
            } else {
                self.message_footer(m, rv, group.clone(), cx).into_any_element()
            });
        }

        // Plain talk gets a bubble that hugs the text; cards, code and tables need a set width.
        let wide = rec.attachment.is_some()
            || super::agents::has_agents(&rec.steps)
            || choice_extract.is_some()
            || blocks.iter().any(|b| matches!(b, markdown::Block::Code { .. } | markdown::Block::Table { .. }));
        let bubble = body
            .min_w(px(0.))
            .max_w(px(bubble_max))
            .when(wide, |d| d.w_full())
            .px(px(17.))
            .py(px(11.))
            .rounded(px(18.))
            .rounded_tl(px(5.));
        let bubble = if active || m.is_flowing() {
            motion::grow(id, bubble_max, theme::p().BUBBLE, bubble).into_any_element()
        } else {
            bubble.bg(c(theme::p().BUBBLE)).into_any_element()
        };
        let working = vendor.filter(|_| rec.status == RoomMessageStatus::Streaming);
        let face = div()
            .relative()
            .size(px(AVATAR))
            // Level with the first line in the bubble.
            .mt(px(30.))
            .flex_none()
            .child(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(c(theme::p().BUBBLE))
                    .when_some(vendor, |d, v| d.child(brand(v, 16.))),
            )
            .when_some(working, |d, v| d.child(motion::work_ring(v, AVATAR)));
        let row = div()
            .id(("msg", id as usize))
            .group(group)
            .w_full()
            .flex()
            .items_start()
            .gap(px(12.))
            .pt(px(4.))
            .when(highlighted, |d| d.rounded(px(theme::p().R_CARD)).bg(c(theme::p().BLUE_TINT)))
            .child(face)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .child(who.children(note))
                    .when_some(process_above, |d, proc_el| d.child(proc_el))
                    .when(has_body, |d| d.child(div().w_full().min_w(px(0.)).flex().items_start().child(bubble)))
                    .child(after),
            );
        // Pops out from beside the avatar.
        if m.is_arriving() {
            motion::enter_xy(row, ("arrive", id as usize), 0, -14., 18.).into_any_element()
        } else {
            row.into_any_element()
        }
    }

    /// Interleaved process stream rendered directly on the page background above the
    /// final conclusion bubble: timestamped mid-turn narrations, collapsible internal thinking
    /// rows, and deterministic collapsible tool groups.
    fn render_process_stream(
        &self,
        m: &ChatMsg,
        vendor: Option<Vendor>,
        active: bool,
        allow_live_group: bool,
        max_w: f32,
        page_md_callbacks: &markdown::MarkdownCallbacks,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        let rec = &m.rec;
        let msg_id = rec.msg_id;
        let segments = group_process_steps(&rec.steps, &rec.created_at);
        let seg_total = segments.len();
        let (body_face, _, _) = super::fonts::ai_body();

        let mut col = div()
            .id(("process-stream", msg_id as usize))
            .w_full()
            .max_w(px(max_w))
            .pl(px(4.))
            .pr(px(4.))
            // The first line is level with the avatar, like the first line in a bubble.
            .pt(px(8.))
            .pb(px(8.))
            .flex()
            .flex_col()
            .gap(px(8.));

        for (seg_ix, seg) in segments.into_iter().enumerate() {
            match seg {
                ProcessSegment::Narration(s) => {
                    let blocks = narration_blocks(s);
                    let hhmm = format::hhmm(&s.ts);
                    let full_ts = format::when(&s.ts);
                    let narr_cb = page_md_callbacks
                        .clone()
                        .with_block_offset(step_blocks(s.step_no));
                    let text_col = div()
                        .flex_1()
                        .min_w(px(0.))
                        .font_family(body_face)
                        .text_size(px(13.5))
                        .line_height(px(22.))
                        .text_color(c(theme::p().TEXT_2))
                        .child(markdown::render_markdown_with_callbacks(&blocks, l, narr_cb));
                    let row = div()
                        .id(("narration-row", s.id as usize))
                        .w_full()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(px(12.))
                        .child(text_col)
                        .when(!hhmm.is_empty(), |d| {
                            d.child(
                                div()
                                    .id(("narration-ts", s.id as usize))
                                    .flex_none()
                                    .pt(px(2.))
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().FAINT))
                                    .when(!full_ts.is_empty(), |t| t.tooltip(tip(full_ts)))
                                    .child(hhmm),
                            )
                        });
                    if active {
                        col = col.child(motion::enter(row, ("narr-in", s.id as usize), 0, 8.));
                    } else {
                        col = col.child(row);
                    }
                }
                ProcessSegment::Thinking(s) => {
                    let step_id = s.id;
                    let is_live_thinking = active && allow_live_group && seg_ix + 1 == seg_total;
                    let preview = format::one_line(&s.detail, 120);
                    let full = step_full_text(s);
                    let openable = !full.trim().is_empty();
                    let open = openable && self.open_step_texts.contains(&step_id);
                    let label = l.t("内部思考", "Internal thinking");
                    let head = div()
                        .id(("thinking-row", step_id as usize))
                        .relative()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .px(px(6.))
                        .ml(px(-6.))
                        .py(px(3.))
                        .min_w(px(0.))
                        .rounded(px(theme::p().R_CONTROL))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().MUTED))
                        .when(openable, |d| {
                            d.cursor_pointer()
                                .hover(|st| st.text_color(c(theme::p().TEXT)))
                                .child(motion::face(theme::p().R_CONTROL))
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    if !wb.open_step_texts.remove(&step_id) {
                                        wb.open_step_texts.insert(step_id);
                                    }
                                    wb.remeasure_msg(msg_id);
                                    cx.notify();
                                }))
                        })
                        .child(motion::chevron(("think-chev", step_id as usize), open, 11., theme::p().FAINT))
                        .child(icon("brain", 12., theme::p().ICON))
                        .child(if is_live_thinking {
                            let light = vendor.map(motion::vendor_light).unwrap_or(theme::p().BLUE);
                            motion::shimmer("think-shimmer", label.into(), theme::p().MUTED, light)
                                .into_any_element()
                        } else {
                            div().flex_none().child(label).into_any_element()
                        })
                        .when(!preview.is_empty() && !open, |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_color(c(theme::p().FAINT))
                                    .child(format!("· {preview}")),
                            )
                        });
                    let mut wrap = div().flex().flex_col().child(head);
                    if openable {
                        let think_key = motion::fold_key("think", step_id, 0);
                        let think_child = motion::fold_active(think_key, open).then(|| {
                            let full_ss = SharedString::from(full);
                            div()
                                .id(("thinking-full", step_id as usize))
                                .ml(px(10.))
                                .pl(px(12.))
                                .mt(px(3.))
                                .mb(px(4.))
                                .border_l_1()
                                .border_color(c(theme::p().BORDER))
                                .text_size(px(theme::p().TEXT_SM))
                                .line_height(px(20.))
                                .text_color(c(theme::p().MUTED))
                                .child(SelectableText::new(
                                    BlockKey {
                                        msg_id,
                                        block_ix: step_blocks(s.step_no),
                                    },
                                    StyledText::new(full_ss.clone()),
                                    full_ss,
                                    self.chat_selection.clone(),
                                ))
                                .into_any_element()
                        });
                        wrap = wrap.child(motion::fold(
                            think_key,
                            ("think-fold", step_id as usize),
                            open,
                            false,
                            (max_w - 8.).max(1.),
                            think_child,
                        ));
                    }
                    if active {
                        col = col.child(motion::enter(wrap, ("think-in", step_id as usize), 0, 8.));
                    } else {
                        col = col.child(wrap);
                    }
                }
                ProcessSegment::ToolGroup {
                    group_ix,
                    steps,
                    duration_sec,
                } => {
                    let is_live_group = active && allow_live_group && seg_ix + 1 == seg_total;
                    let last_is_waiting = is_live_group
                        && steps.last().is_some_and(|s| is_waiting_queue_step(s));
                    if last_is_waiting {
                        col = col.child(activity_pill(m, false, vendor, l).max_w(px(max_w - 8.)));
                        continue;
                    }
                    let key = (msg_id, group_ix);
                    let grp_fold_key = motion::fold_key("group", msg_id, group_ix);
                    let is_open = if is_live_group {
                        !self.folded_live.contains(&grp_fold_key)
                    } else {
                        self.open_tool_groups.contains(&key)
                    };
                    let (count_label, tools_summary) = summarize_tool_group(&steps, l);
                    let dur_label = duration_sec
                        .filter(|&d| d >= 1.0)
                        .map(|d| match l {
                            Lang::Zh => format!("耗时 {}", format::took(d, l)),
                            Lang::En => format::took(d, l),
                        });
                    let all_info = steps.iter().all(|s| s.kind == "info");

                    let summary_row = if is_live_group {
                        let active_step = steps.last().copied();
                        let active_name = active_step
                            .map(|s| short_tool_name(s, l))
                            .unwrap_or_else(|| l.t("工具", "tool").to_string());
                        let active_detail = active_step.and_then(|s| {
                            let d = match s.kind.as_str() {
                                "command" => format::one_line(&s.label, 96),
                                "info" => {
                                    format_info_step_labels(s, l).1.unwrap_or_default()
                                }
                                _ => format::tool_detail(&s.detail, 96),
                            };
                            // Open, the row below says it in full.
                            (!is_open && !d.trim().is_empty()).then_some(d)
                        });
                        let runs = active_step.is_none_or(|s| !matches!(s.kind.as_str(), "info" | "error"));
                        let running_text = match l {
                            _ if !runs => active_name,
                            Lang::Zh => format!("正在运行 {active_name}"),
                            Lang::En => format!("Running {active_name}"),
                        };
                        let light = vendor.map(motion::vendor_light).unwrap_or(theme::p().BLUE);
                        div()
                            .id(("tool-group-head", group_ix))
                            .relative()
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .px(px(6.))
                            .mx(px(-6.))
                            .py(px(3.))
                            .min_w(px(0.))
                            .rounded(px(theme::p().R_CONTROL))
                            .cursor_pointer()
                            .child(motion::face(theme::p().R_CONTROL))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if !wb.folded_live.remove(&grp_fold_key) {
                                    wb.folded_live.insert(grp_fold_key);
                                }
                                cx.notify();
                            }))
                            .child(motion::chevron(("tool-grp-chev", group_ix), is_open, 11., theme::p().FAINT))
                            .child(live_dot())
                            .child(
                                div().flex_none().text_size(px(12.5)).child(motion::shimmer(
                                    ("tool-live-shimmer", group_ix),
                                    running_text.into(),
                                    theme::p().MUTED,
                                    light,
                                )),
                            )
                            .when_some(active_detail, |d, det| {
                                d.child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.))
                                        .truncate()
                                        .font_family(theme::p().FONT_MONO)
                                        .text_size(px(theme::p().TEXT_XS))
                                        .text_color(c(theme::p().MUTED))
                                        .child(det),
                                )
                            })
                    } else {
                        let glyph_icon = if all_info { "list" } else { "wrench" };
                        div()
                            .id(("tool-group-head", group_ix))
                            .relative()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .px(px(6.))
                            .mx(px(-6.))
                            .py(px(3.))
                            .min_w(px(0.))
                            .rounded(px(theme::p().R_CONTROL))
                            .cursor_pointer()
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().MUTED))
                            .hover(|s| s.text_color(c(theme::p().TEXT)))
                            .child(motion::face(theme::p().R_CONTROL))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if !wb.open_tool_groups.remove(&key) {
                                    wb.open_tool_groups.insert(key);
                                }
                                wb.remeasure_msg(msg_id);
                                cx.notify();
                            }))
                            .child(motion::chevron(("tool-grp-chev", group_ix), is_open, 11., theme::p().FAINT))
                            .child(icon(glyph_icon, 12., theme::p().ICON))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(c(theme::p().TEXT_2))
                                    .child(count_label),
                            )
                            .when_some(failed_label(&steps, l), |d, failed| {
                                d.child(div().flex_none().text_color(c(theme::p().RED_TEXT)).child(failed))
                            })
                            .when(!tools_summary.is_empty(), |d| {
                                d.child(div().flex_none().text_color(c(theme::p().FAINT)).child("·"))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .truncate()
                                            .when(!all_info, |el| el.font_family(theme::p().FONT_MONO))
                                            .text_color(c(theme::p().FAINT))
                                            .child(tools_summary),
                                    )
                            })
                            .when_some(dur_label, |d, dur| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .ml_auto()
                                        .text_color(c(theme::p().FAINT))
                                        .child(dur),
                                )
                            })
                    };

                    let grp_max_w = (max_w - 8.).max(1.);
                    let grp_child = motion::fold_active(grp_fold_key, is_open).then(|| {
                        self.step_rows_list(key, &steps, is_live_group, grp_max_w, cx)
                            .into_any_element()
                    });
                    let group_wrap = div().flex().flex_col().child(summary_row).child(
                        motion::fold(
                            grp_fold_key,
                            ("tool-grp-fold", group_ix),
                            is_open,
                            is_live_group,
                            grp_max_w,
                            grp_child,
                        ),
                    );
                    if active {
                        col = col.child(motion::enter(group_wrap, ("grp-in", group_ix), 0, 8.));
                    } else {
                        col = col.child(group_wrap);
                    }
                }
            }
        }

        if !active && !motion::fold_handed_over(motion::fold_key("proc", msg_id, 0)) {
            col = col.child(
                div()
                    .id(("process-collapse-bottom", msg_id as usize))
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .h(px(22.))
                    .px(px(6.))
                    .ml(px(-6.))
                    .self_start()
                    .rounded(px(theme::p().R_CONTROL))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().FAINT))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(theme::p().TEXT_2)))
                    .child(motion::face(theme::p().R_CONTROL))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.expanded_steps.remove(&msg_id);
                        wb.remeasure_msg(msg_id);
                        cx.notify();
                    }))
                    .child(icon("arrow-up", 11., theme::p().FAINT))
                    .child(l.t("收起过程", "Collapse process")),
            );
        }

        col.into_any_element()
    }

    /// Render a contiguous slice of non-narration step rows under a left rail (used inside an
    /// expanded tool group in the interleaved process stream).
    fn step_rows_list(
        &self,
        group: (i64, usize),
        steps: &[&RoomStepRecord],
        auto_open_last: bool,
        max_w: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let l = self.lang;
        let msg_id = group.0;
        let mut col = div()
            .flex_shrink_0()
            .mt(px(2.))
            .mb(px(4.))
            .ml(px(5.))
            .border_l_1()
            .border_color(c(theme::p().BORDER))
            .flex()
            .flex_col()
            .text_size(px(theme::p().TEXT_SM));

        // A running group shows its last steps only, so a long one does not push the chat away.
        let short = auto_open_last && !self.open_tool_groups.contains(&group);
        let skip = steps.len().saturating_sub(if short { LIVE_STEPS } else { 80 });
        if skip > 0 {
            col = col.child(
                div()
                    .id("earlier-steps")
                    .flex_shrink_0()
                    .px(px(12.))
                    .py(px(3.))
                    .text_color(c(theme::p().FAINT))
                    .when(short, |d| {
                        d.cursor_pointer()
                            .hover(|st| st.text_color(c(theme::p().TEXT)))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                wb.open_tool_groups.insert(group);
                                cx.notify();
                            }))
                    })
                    .child(match l {
                        Lang::Zh => format!("前面还有 {skip} 步"),
                        Lang::En => format!("{skip} earlier steps"),
                    }),
            );
        }
        let shown_len = steps.len().saturating_sub(skip);
        for (row_ix, s) in steps.iter().skip(skip).enumerate() {
            let (label, detail_opt) = match s.kind.as_str() {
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
                    (!s.detail.trim().is_empty()).then(|| format::tool_detail(&s.detail, 160)),
                ),
            };
            let full = step_full_text(s);
            let openable = full.lines().count() > 1 || full.chars().count() > 30;
            let is_last_live = auto_open_last && row_ix + 1 == shown_len;
            let step_id = s.id;
            let step_fold_key = motion::fold_key("step", step_id, 0);
            let open = openable
                && if is_last_live {
                    !self.folded_live.contains(&step_fold_key)
                } else {
                    self.open_step_texts.contains(&step_id)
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
                    .id(("step-row", step_id as usize))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(3.))
                    .min_w(px(0.))
                    .when(openable, |d| {
                        d.cursor_pointer()
                            .rounded(px(theme::p().R_CONTROL))
                            .hover(|st| st.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if is_last_live {
                                    if !wb.folded_live.remove(&step_fold_key) {
                                        wb.folded_live.insert(step_fold_key);
                                    }
                                } else if !wb.open_step_texts.remove(&step_id) {
                                    wb.open_step_texts.insert(step_id);
                                }
                                wb.remeasure_msg(msg_id);
                                cx.notify();
                            }))
                    })
                    .child(icon(step_icon(&s.kind), 13., icon_color))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(260.))
                            .truncate()
                            .text_color(c(theme::p().TEXT_2))
                            .when(mono && s.kind == "command", |d| {
                                d.font_family(theme::p().FONT_MONO)
                            })
                            .child(label),
                    )
                    .when_some(detail_opt.filter(|_| !open), |d, det| {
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
                    })
                    .when(openable, |d| {
                        d.child(div().flex_none().ml_auto().child(motion::chevron(
                            ("step-row-chev", step_id as usize),
                            open,
                            11.,
                            theme::p().FAINT,
                        )))
                    }),
            );
            if openable {
                let step_child = motion::fold_active(step_fold_key, open).then(|| {
                    let text = SharedString::from(full);
                    let scroll = super::components::own_scroll("step-full", step_id);
                    div()
                        .relative()
                        .flex_shrink_0()
                        .ml(px(33.))
                        .mr(px(12.))
                        .mb(px(6.))
                        .min_w(px(0.))
                        .child(
                            div()
                                .id(("step-full", step_id as usize))
                                .min_w(px(0.))
                                .line_height(px(20.))
                                .text_color(c(theme::p().TEXT_2))
                                .max_h(px(280.))
                                .overflow_y_scroll()
                                .own_wheel("step-full", step_id)
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(theme::p().R_CONTROL))
                                .bg(c(theme::p().SUBTLE))
                                .when(mono, |d| d.font_family(theme::p().FONT_MONO))
                                .child(SelectableText::new(
                                    BlockKey {
                                        msg_id,
                                        block_ix: step_blocks(s.step_no),
                                    },
                                    StyledText::new(text.clone()),
                                    text,
                                    self.chat_selection.clone(),
                                )),
                        )
                        .children(super::scrollbar::scrollbars_for("step-full", step_id, &scroll))
                        .into_any_element()
                });
                col = col.child(motion::fold(
                    step_fold_key,
                    ("step-full-fold", step_id as usize),
                    open,
                    is_last_live,
                    (max_w - 6.).max(1.),
                    step_child,
                ));
            }
        }
        col
    }

    /// What a subagent did, one line per step. A step opens to its full text on click.
    pub(crate) fn step_list(&self, msg_id: i64, steps: &[RoomStepRecord], cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        // Subagents have a list of their own.
        let steps: Vec<&RoomStepRecord> = steps.iter().filter(|s| s.kind != SUBAGENT_STEP).collect();
        let mut col = div()
            .flex_shrink_0()
            .mt(px(2.))
            .mb(px(6.))
            .ml(px(5.))
            .border_l_1()
            .border_color(c(theme::p().BORDER))
            .flex()
            .flex_col()
            .text_size(px(theme::p().TEXT_SM));
        let thoughts: Vec<i64> = steps
            .iter()
            .filter(|s| s.kind == "thinking" && !s.detail.trim().is_empty())
            .map(|s| s.id)
            .collect();
        if thoughts.len() > 1 {
            let all_open = thoughts.iter().all(|id| self.open_step_texts.contains(id));
            col = col.child(
                div()
                    .id("open-all-thinking")
                    .flex_shrink_0()
                    .self_start()
                    .px(px(12.))
                    .py(px(3.))
                    .cursor_pointer()
                    .text_color(c(theme::p().BLUE_INK))
                    .hover(|s| s.text_color(c(theme::p().TEXT)))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        for id in &thoughts {
                            if all_open {
                                wb.open_step_texts.remove(id);
                            } else {
                                wb.open_step_texts.insert(*id);
                            }
                        }
                        wb.remeasure_msg(msg_id);
                        cx.notify();
                    }))
                    .child(if all_open {
                        l.t("收起全部思考", "Collapse all thinking")
                    } else {
                        l.t("展开全部思考", "Expand all thinking")
                    }),
            );
        }
        let skip = steps.len().saturating_sub(80);
        if skip > 0 {
            col = col.child(
                div()
                    .flex_shrink_0()
                    .px(px(12.))
                    .py(px(3.))
                    .text_color(c(theme::p().FAINT))
                    .child(match l {
                        Lang::Zh => format!("前面还有 {skip} 步"),
                        Lang::En => format!("{skip} earlier steps"),
                    }),
            );
        }
        for (row_ix, s) in steps.iter().skip(skip).enumerate() {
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
                    (!s.detail.trim().is_empty()).then(|| format::tool_detail(&s.detail, 160)),
                ),
            };
            let full = step_full_text(s);
            // Rows are cut at the bubble's edge, so anything longer than a phrase can be opened.
            let openable = full.lines().count() > 1 || full.chars().count() > 30;
            let open = openable && self.open_step_texts.contains(&s.id);
            let step_id = s.id;
            let mono = matches!(s.kind.as_str(), "command" | "tool");
            let is_tool_err = is_tool_error_detail(Some(s), detail_opt.as_deref());
            let icon_color = if s.kind == "skill" {
                theme::p().BLUE_INK
            } else {
                theme::p().ICON
            };
            col = col.child(
                div()
                    .id(("step-row", row_ix))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(12.))
                    .py(px(3.))
                    .min_w(px(0.))
                    .when(openable, |d| {
                        d.cursor_pointer()
                            .rounded(px(theme::p().R_CONTROL))
                            .hover(|s| s.bg(c(theme::p().HOVER)))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if !wb.open_step_texts.remove(&step_id) {
                                    wb.open_step_texts.insert(step_id);
                                }
                                wb.remeasure_msg(msg_id);
                                cx.notify();
                            }))
                    })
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
                    .when_some(detail_opt.filter(|_| !open), |d, det| {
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
                    })
                    .when(openable, |d| {
                        d.child(div().flex_none().ml_auto().child(icon(
                            if open { "chevron-down" } else { "chevron-right" },
                            11.,
                            theme::p().FAINT,
                        )))
                    }),
            );
            if open {
                let text = SharedString::from(full);
                let thinking = s.kind == "thinking";
                col = col.child(div().relative().flex_shrink_0().ml(px(33.)).mr(px(12.)).mb(px(6.)).min_w(px(0.)).child(
                    div()
                        .id(("step-full", s.id as usize))
                        .min_w(px(0.))
                        .line_height(px(20.))
                        .text_color(c(theme::p().TEXT_2))
                        // Thinking reads like prose; long commands and output scroll in place.
                        .when(!thinking, |d| {
                            d.max_h(px(280.))
                                .overflow_y_scroll()
                                .own_wheel("step-full", s.id)
                                .px(px(10.))
                                .py(px(6.))
                                .rounded(px(theme::p().R_CONTROL))
                                .bg(c(theme::p().SUBTLE))
                        })
                        .when(mono, |d| d.font_family(theme::p().FONT_MONO))
                        .child(SelectableText::new(
                            BlockKey { msg_id, block_ix: 2_000_000 + s.step_no.max(0) as usize },
                            StyledText::new(text.clone()),
                            text,
                            self.chat_selection.clone(),
                        )),
                ).when(!thinking, |d| {
                    let scroll = super::components::own_scroll("step-full", s.id);
                    d.children(super::scrollbar::scrollbars_for("step-full", s.id, &scroll))
                }));
            }
        }
        col
    }

    /// Right end of a reply's head: how long it took and its steps (click to unfold); time and
    /// token use in the tooltip.
    fn reply_facts(&self, rec: &parley_core::RoomMessageRecord, vendor: Option<Vendor>, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let id = rec.msg_id;
        let mut facts: Vec<String> = Vec::new();
        if rec.duration_sec > 0. {
            facts.push(format::took(rec.duration_sec, l));
        }
        let steps = if vendor.is_some() {
            rec.steps.iter().filter(|s| s.kind != SUBAGENT_STEP).count()
        } else {
            0
        };
        if let Some(step_fact) = (vendor.is_some()).then(|| format_reply_facts_step_part(&rec.steps, l)).flatten() {
            facts.push(step_fact);
        }
        let when = format::when(display_message_timestamp(rec));
        if facts.is_empty() {
            facts.push(when.clone());
        }
        let mut hint = vec![when];
        if steps > 0 {
            hint.push(format_steps_summary(&rec.steps, l));
        }
        if rec.output_tokens > 0 || rec.input_tokens > 0 || rec.cache_read_tokens > 0 {
            let mut parts = vec![format!("{} {}", l.t("输入", "in"), format::tokens(rec.input_tokens + rec.cache_read_tokens))];
            if let Some(r) = format::cache_ratio(rec.input_tokens, rec.cache_read_tokens) {
                parts.push(format!("{} {r}%", l.t("缓存", "cache")));
            }
            parts.push(format!("{} {}", l.t("输出", "out"), format::tokens(rec.output_tokens)));
            hint.push(parts.join(" · "));
        }
        let open = self.expanded_steps.contains(&id);
        div()
            .id("reply-facts")
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(5.))
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().FAINT))
            .tooltip(tip(hint.join("\n")))
            .when(steps > 0, |d| {
                d.px(px(6.))
                    .py(px(2.))
                    .ml(px(-6.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .hover(|s| s.text_color(c(theme::p().TEXT)))
                    .child(motion::face(theme::p().R_CONTROL))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if !wb.expanded_steps.remove(&id) {
                            wb.expanded_steps.insert(id);
                        }
                        wb.remeasure_msg(id);
                        cx.notify();
                    }))
            })
            .child(facts.join(" · "))
            .when(steps > 0, |d| {
                d.child(motion::chevron(("reply-facts-chev", id as usize), open, 11., theme::p().FAINT))
            })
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
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .mt(px(2.))
            .min_h(px(26.))
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().FAINT));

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
            .gap(px(2.))
            .ml(px(-6.))
            .when(
                !confirming_del && !copied && !retrying && !deleting && !is_err_or_cancelled,
                |d| d.opacity(0.).group_hover(group, |s| s.opacity(1.)),
            );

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
                    act_btn(
                        "copy",
                        if copied { "check" } else { "copy" },
                        if copied { theme::p().GREEN_INK } else { theme::p().ICON },
                        if copied { l.t("已复制", "Copied") } else { l.t("复制", "Copy") },
                    )
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        wb.mark_copied(copy_key.clone(), cx);
                    })),
                )
            });

            // Allow regenerating/retrying a finished reply cleanly too!
            if !is_err_or_cancelled && !rv.room.archived {
                if let Some(author) = m.vendor() {
                    if rv.enabled_members().contains(&author) {
                        acts = acts.child(
                            act_btn("retry-done", "refresh", theme::p().ICON, if retrying {
                                l.t("重试中…", "Retrying…")
                            } else {
                                l.t("重新生成", "Regenerate")
                            })
                            .on_click(cx.listener(move |wb, _, _, cx| wb.retry_message(id, cx))),
                        );
                    }
                }
            }

            if let (Some(author), false) = (m.vendor(), rv.room.archived) {
                let proposal = rec.attachment.is_none() && rec.status == RoomMessageStatus::Done && !m.text().trim().is_empty();
                if rv.is_bound() && proposal && rv.enabled_members().contains(&author) {
                    let label = match l {
                        Lang::Zh => format!("让 {} 按这条方案改代码", format::member_name(author)),
                        Lang::En => format!("Ask {} to implement this (code edits allowed)", format::member_name(author)),
                    };
                    acts = acts.child(
                        small_btn("implement", true)
                            .tooltip(tip(label))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.implement_proposal(id, author, cx)))
                            .child(brand(author, 13.))
                            .child(l.t("按此实现", "Implement")),
                    );
                }
            }

            if !rv.room.archived && !room_busy {
                acts = acts.child(
                    act_btn("del-msg", "trash", theme::p().ICON, l.t("删除这条消息", "Delete this message"))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            wb.set_confirm(Some((id, "delete_msg")));
                            cx.notify();
                        })),
                );
            }
        }

        row.child(acts)
    }

    // --- @ and / completion ---

    pub(crate) fn render_mention_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let m = self.mention.as_ref()?;
        let has_member = m.items.iter().any(|i| matches!(i, Completion::Everyone | Completion::Member(_)));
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
                Completion::Everyone => row
                    .child(div().w(px(20.)).flex().justify_center().child(icon("users", 16., theme::p().ICON)))
                    .child(div().flex_1().child(l.t("所有人", "Everyone")))
                    .child(div().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child("@all")),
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
        Some(self.pop_place("mention-in", card.id("mention-pop").occlude()))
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

    pub(crate) fn render_draft_image_strip(&self, room_id: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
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

    // --- docked panel (diff or file), terminal ---

    fn render_file_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
            Load::Ready(p) if p.kind == KIND_IMAGE => {
                let fallback = l.t("这张图片打不开", "This image cannot be shown").to_string();
                let name = format::repo_name(&p.abs_path);
                (
                    name.clone(),
                    Some(p.abs_path.clone()),
                    Some(format::file_size(p.size_bytes)),
                    None,
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .p(px(16.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(c(theme::p().SUBTLE))
                        .child(
                            img(std::path::PathBuf::from(&p.abs_path))
                                .image_cache(&self.image_cache)
                                .max_w_full()
                                .max_h_full()
                                .object_fit(ObjectFit::ScaleDown)
                                .with_fallback(move || missing_image_fallback(&name, &fallback)),
                        )
                        .into_any_element(),
                )
            }
            Load::Ready(p) if p.kind == KIND_FOLDER || p.kind == KIND_OTHER => {
                let folder = p.kind == KIND_FOLDER;
                let name = format::repo_name(&p.abs_path);
                (
                    name.clone(),
                    Some(p.abs_path.clone()),
                    None,
                    None,
                    self.render_plain_file(name, folder, p.size_bytes, p.abs_path.clone(), cx),
                )
            }
            Load::Ready(p) if p.kind == KIND_MARKDOWN && !fd.source && p.focus_line.is_none() => (
                short_title(p),
                Some(p.abs_path.clone()),
                None,
                Some(p.content.clone()),
                div()
                    .relative()
                    .flex_1()
                    .min_w(px(0.))
                    .h_full()
                    .child(
                        div().id("file-preview-md").track_scroll(&scroll).size_full().overflow_y_scroll().child(
                            div()
                                .max_w(px(820.))
                                .px(px(22.))
                                .py(px(18.))
                                .line_height(px(24.))
                                .child(markdown::render_markdown_with_callbacks(
                                    &fd.blocks,
                                    l,
                                    self.markdown_callbacks(cx).with_selection(self.chat_selection.clone(), -1),
                                )),
                        ),
                    )
                    .children(super::scrollbar::scrollbars("file-preview", &scroll))
                    .into_any_element(),
            ),
            Load::Ready(p) => {
                let focus = p.focus_line;
                let mut code_col = div()
                    .flex()
                    .flex_col()
                    .flex_none()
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
                            .font_family(super::fonts::ui())
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().MUTED))
                            .child(l.t("文件较长，已截取附近片段。", "Long file; showing excerpt around target lines.")),
                    );
                }
                let range_str = if p.truncated {
                    format!("L{}–{} / {}", p.start_line, p.end_line, p.total_lines)
                } else {
                    match l {
                        Lang::Zh => format!("{} 行", p.total_lines),
                        Lang::En => format!("{} lines", p.total_lines),
                    }
                };
                (
                    short_title(p),
                    Some(p.abs_path.clone()),
                    Some(range_str),
                    Some(p.content.clone()),
                    div()
                        .relative()
                        .flex_1()
                        .min_w(px(0.))
                        .h_full()
                        .child(
                            div()
                                .id("file-preview-body")
                                .track_scroll(&scroll)
                                .size_full()
                                .flex()
                                .items_start()
                                .overflow_scroll()
                                .child(code_col),
                        )
                        .children(super::scrollbar::scrollbars("file-preview", &scroll))
                        .into_any_element(),
                )
            }
        };

        let path_for_copy = abs_path.clone().unwrap_or_else(|| title_path.clone());
        let on_disk = abs_path.clone();
        let markdown_file = matches!(&fd.preview, Load::Ready(p) if p.kind == KIND_MARKDOWN);
        let source = fd.source;
        let from_agent = self.agent_panel.is_some();
        let mut head = div()
            .h(px(44.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(16.))
            .pr(px(10.))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .when(from_agent, |d| {
                // Opened from a subagent: closing the file leads back to it.
                d.child(
                    icon_button("fp-back", "chevron-left", false)
                        .tooltip(tip(l.t("回到子代理", "Back to the subagent")))
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.file_drawer = None;
                            cx.notify();
                        })),
                )
            })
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
                act_btn(
                    "fp-copy-path",
                    if copied_path { "check" } else { "at-sign" },
                    if copied_path { theme::p().GREEN_INK } else { theme::p().ICON },
                    if copied_path { l.t("已复制", "Copied") } else { l.t("复制路径", "Copy path") },
                )
                .on_click(cx.listener(move |wb, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path_for_copy.clone()));
                    wb.mark_copied(copy_path_key.clone(), cx);
                })),
            );

        if let Some(content) = copy_body_text {
            head = head.child(
                act_btn(
                    "fp-copy-body",
                    if copied_body { "check" } else { "copy" },
                    if copied_body { theme::p().GREEN_INK } else { theme::p().ICON },
                    if copied_body { l.t("已复制", "Copied") } else { l.t("复制内容", "Copy content") },
                )
                .on_click(cx.listener(move |wb, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(content.clone()));
                    wb.mark_copied(copy_body_key.clone(), cx);
                })),
            );
        }

        if markdown_file {
            head = head.child(
                act_btn(
                    "fp-source",
                    if source { "eye" } else { "list" },
                    theme::p().ICON,
                    if source { l.t("看排版", "Show formatted") } else { l.t("看源码", "Show source") },
                )
                .on_click(cx.listener(|wb, _, _, cx| {
                    if let Some(fd) = wb.file_drawer.as_mut() {
                        fd.source = !fd.source;
                    }
                    cx.notify();
                })),
            );
        }
        if let Some(path) = on_disk {
            let folder = path.clone();
            head = head
                .child(
                    act_btn("fp-reveal", "folder", theme::p().ICON, l.t("在文件夹中显示", "Show in folder"))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.reveal_file(&folder, cx))),
                )
                .child(
                    act_btn("fp-external", "external", theme::p().ICON, l.t("用默认程序打开", "Open in its program"))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.open_file_externally(&path, cx))),
                );
        }
        head = head.child(
            icon_button("fp-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
                wb.file_drawer = None;
                wb.agent_panel = None;
                cx.notify();
            })),
        );

        panel_shell("file-preview-drawer")
            .child(head)
            .child(div().flex_1().min_h(px(0.)).flex().child(body_el))
            .into_any_element()
    }

    /// A folder, or a file with nothing to show here: what it is and where to open it.
    fn render_plain_file(
        &self,
        name: String,
        folder: bool,
        size: u64,
        path: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        let p = theme::p();
        let (open_path, reveal_path) = (path.clone(), path);
        div()
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .p(px(24.))
            .child(icon(if folder { "folder" } else { "file" }, 38., p.FAINT))
            .child(div().mt(px(6.)).max_w(px(420.)).truncate().font_weight(FontWeight::SEMIBOLD).child(name))
            .child(div().text_size(px(p.TEXT_SM)).text_color(c(p.MUTED)).child(if folder {
                l.t("文件夹", "Folder").to_string()
            } else {
                format!("{} · {}", format::file_size(size), l.t("这里看不了，用它自己的程序打开", "open it in its own program"))
            }))
            .child(
                div()
                    .mt(px(10.))
                    .flex()
                    .gap(px(8.))
                    .when(!folder, |d| {
                        d.child(
                            button("plain-open", l.t("用默认程序打开", "Open in its program"), BtnKind::Primary)
                                .on_click(cx.listener(move |wb, _, _, cx| wb.open_file_externally(&open_path, cx))),
                        )
                    })
                    .child(
                        button(
                            "plain-reveal",
                            if folder { l.t("打开文件夹", "Open folder") } else { l.t("在文件夹中显示", "Show in folder") },
                            if folder { BtnKind::Primary } else { BtnKind::Secondary },
                        )
                        .on_click(cx.listener(move |wb, _, _, cx| wb.reveal_file(&reveal_path, cx))),
                    ),
            )
            .into_any_element()
    }

    fn render_diff_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
            .h(px(44.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(10.))
            .pl(px(16.))
            .pr(px(10.))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .when_some(vendor, |d, v| d.child(brand(v, 18.)))
            .child(div().flex_none().font_family(super::fonts::display()).text_size(px(super::fonts::title_size().max(15.))).font_weight(FontWeight::SEMIBOLD).child(title));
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
                .child(div().flex_none().text_color(c(theme::p().DIFF_ADD_FG)).child(motion::odometer("added", &format!("+{}", diff.total_additions), 20.)))
                .child(div().flex_none().text_color(c(theme::p().DIFF_DEL_FG)).child(motion::odometer("removed", &format!("−{}", diff.total_deletions), 20.)));
        }
        head = head.child(
            icon_button("diff-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
                wb.drawer = None;
                cx.notify();
            })),
        );

        let foot = m.and_then(|m| self.card_actions(m, rv, true, cx));

        panel_shell("diff-drawer")
            .child(head)
            .child(div().flex_1().min_h(px(0.)).flex().child(body))
            .when_some(foot, |d, f| d.child(div().flex_none().border_t_1().border_color(c(theme::p().BORDER)).px(px(16.)).py(px(10.)).child(f)))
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
            .relative()
            .cursor_row_resize()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|wb, ev: &gpui::MouseDownEvent, _, _| wb.grab_sheet(ev.position.y)),
            )
            // Grip.
            .child(
                div().absolute().top(px(5.)).left_0().right_0().flex().justify_center().child(
                    div().w(px(34.)).h(px(3.)).rounded_full().bg(c(theme::p().SWITCH_OFF)),
                ),
            )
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
            .flex_1()
            .min_h(px(0.))
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(c(theme::p().BORDER_CONTROL))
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

/// Seconds since the epoch at which a reply started working / finished (`None` while it runs).
fn reply_span(rec: &parley_core::RoomMessageRecord) -> Option<(f64, Option<f64>)> {
    let secs = |iso: &str| format::parse_ts(iso).map(|d| d.timestamp_millis() as f64 / 1000.);
    if rec.status.is_active() {
        return Some((secs(super::active_run_effective_start_ts(rec))?, None));
    }
    let end = secs(&rec.finished_at)?;
    let start = if rec.duration_sec > 0. { end - rec.duration_sec } else { secs(&rec.created_at)?.min(end) };
    Some((start, Some(end)))
}

/// Whether `next` belongs with the replies in `row`: another member, same relay round, and
/// already working when the first of them finished. Relays start after that, so they go below.
fn runs_beside(row: &[&parley_core::RoomMessageRecord], next: &parley_core::RoomMessageRecord) -> bool {
    let Some((start, _)) = reply_span(next) else { return false };
    let called = |r: &parley_core::RoomMessageRecord| format::parse_ts(&r.created_at).map(|d| d.timestamp_millis());
    let mut first_end = f64::INFINITY;
    for r in row {
        if r.sender == next.sender || r.auto_round != next.auto_round {
            return false;
        }
        let Some((r_start, end)) = reply_span(r) else { return false };
        let end = end.unwrap_or(f64::INFINITY);
        // One that failed at once still belongs with the others called at the same moment.
        let together = matches!((called(r), called(next)), (Some(a), Some(b)) if (a - b).abs() < 2000);
        let instant = end - r_start < 2. && together;
        first_end = first_end.min(if instant { f64::INFINITY } else { end });
    }
    start < first_end
}

/// The committed replies that share a row with `msgs[i]` (itself a reply).
fn reply_row(msgs: &[ChatMsg], i: usize) -> std::ops::Range<usize> {
    let mut start = i;
    while start > 0 && msgs[start - 1].vendor().is_some() {
        start -= 1;
    }
    let mut row = start..start + 1;
    let mut recs = vec![&msgs[start].rec];
    for (j, m) in msgs.iter().enumerate().skip(start + 1) {
        if m.vendor().is_none() {
            break;
        }
        if runs_beside(&recs, &m.rec) {
            row.end = j + 1;
        } else if j > i {
            break;
        } else {
            row = j..j + 1;
            recs.clear();
        }
        recs.push(&m.rec);
    }
    row
}

/// Replies still running that sit beside the last committed row.
fn joined_active<'a>(rv: &'a RoomView, row: &[ChatMsg]) -> impl Iterator<Item = &'a ChatMsg> {
    let mut recs: Vec<&parley_core::RoomMessageRecord> = row.iter().map(|m| &m.rec).collect();
    let mut out = Vec::new();
    if !rv.has_newer {
        for m in rv.active_runs.iter().filter(|m| m.rec.status != RoomMessageStatus::Queued) {
            if runs_beside(&recs, &m.rec) {
                recs.push(&m.rec);
                out.push(m);
            }
        }
    }
    out.into_iter()
}

/// Frame of the docked diff / file panel.
fn panel_shell(id: &'static str) -> Stateful<Div> {
    // No ground of its own: `Morph` draws it.
    div().id(id).size_full().min_w(px(0.)).flex().flex_col()
}

/// What a member is doing right now; click to see every step so far.
fn activity_pill(m: &ChatMsg, open: bool, vendor: Option<Vendor>, l: Lang) -> Stateful<Div> {
    // Once it writes, the text is the news: the steps shrink to a count.
    if !m.text().trim().is_empty() && !m.rec.steps.is_empty() {
        let n = m.rec.steps.len();
        return div()
            .id(("activity-pill", m.rec.msg_id as usize))
            .flex()
            .items_center()
            .gap(px(4.))
            .h(px(24.))
            .self_start()
            .cursor_pointer()
            .text_size(px(theme::p().TEXT_SM))
            .text_color(c(theme::p().FAINT))
            .hover(|s| s.text_color(c(theme::p().TEXT)))
            .child(match l {
                Lang::Zh => format!("{n} 步"),
                Lang::En if n == 1 => "1 step".to_string(),
                Lang::En => format!("{n} steps"),
            })
            .child(icon(if open { "chevron-down" } else { "chevron-right" }, 11., theme::p().FAINT));
    }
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
        .min_h(px(26.))
        .px(px(6.))
        .ml(px(-6.))
        .max_w_full()
        .self_start()
        .rounded(px(theme::p().R_CONTROL))
        .cursor_pointer()
        .hover(|s| s.bg(c(theme::p().HOVER)))
        .when(is_waiting, |d| d.bg(c(theme::p().AMBER_TINT)))
        .text_size(px(12.5))
        .text_color(c(if is_waiting {
            theme::p().AMBER_INK
        } else {
            theme::p().TEXT_2
        }))
        .when(glyph_name != "running", |d| d.child(glyph(glyph_name, 14.)))
        .child(
            div()
                .when(is_waiting, |d| d.min_w(px(0.)).truncate())
                .when(!is_waiting, |d| d.flex_none())
                // Each new step slides in; the one in progress has a light passing over it.
                .child(motion::enter(
                    div().child(if glyph_name == "running" {
                        let light = vendor.map(motion::vendor_light).unwrap_or(theme::p().BLUE);
                        motion::shimmer("shimmer", label.into(), theme::p().MUTED, light).into_any_element()
                    } else {
                        label.into_any_element()
                    }),
                    ("step", n),
                    0,
                    9.,
                )),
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
            .child(icon(if open { "chevron-down" } else { "chevron-right" }, 11., theme::p().FAINT))
        });
    if let Some(tip_text) = full_tip {
        pill = pill.tooltip(tip(tip_text));
    }
    pill
}

fn user_msg_needs_collapse(text: &str) -> (bool, usize) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return (false, 0);
    }
    let lines = trimmed.lines().count();
    let needs = lines > 10 || trimmed.chars().count() > 600;
    (needs, lines)
}

fn format_steps_summary(steps: &[RoomStepRecord], l: Lang) -> String {
    let total = steps.iter().filter(|s| s.kind != SUBAGENT_STEP).count();
    let mut narrations = 0usize;
    let mut thinking = 0usize;
    let mut tools = 0usize;
    let mut cmds = 0usize;
    let mut skills = 0usize;
    for s in steps {
        match s.kind.as_str() {
            "narration" => narrations += 1,
            "thinking" => thinking += 1,
            "tool" => tools += 1,
            "command" => cmds += 1,
            "skill" => skills += 1,
            _ => {}
        }
    }
    let mut breakdown: Vec<String> = Vec::new();
    if narrations > 0 {
        breakdown.push(match l {
            Lang::Zh => format!("{narrations} 段过程"),
            Lang::En if narrations == 1 => "1 update".to_string(),
            Lang::En => format!("{narrations} updates"),
        });
    }
    if thinking > 0 {
        breakdown.push(l.t("思考", "thinking").to_string());
    }
    if tools > 0 {
        breakdown.push(match l {
            Lang::Zh => format!("{tools} 次工具"),
            Lang::En if tools == 1 => "1 tool".to_string(),
            Lang::En => format!("{tools} tools"),
        });
    }
    if cmds > 0 {
        breakdown.push(match l {
            Lang::Zh => format!("{cmds} 条命令"),
            Lang::En if cmds == 1 => "1 cmd".to_string(),
            Lang::En => format!("{cmds} cmds"),
        });
    }
    if skills > 0 {
        breakdown.push(match l {
            Lang::Zh => format!("{skills} 个技能"),
            Lang::En if skills == 1 => "1 skill".to_string(),
            Lang::En => format!("{skills} skills"),
        });
    }
    let base = match l {
        Lang::Zh => format!("查看过程 · {total} 步"),
        Lang::En => format!("Show steps · {total}"),
    };
    if breakdown.is_empty() {
        base
    } else {
        match l {
            Lang::Zh => format!("{base}（{}）", breakdown.join(" · ")),
            Lang::En => format!("{base} ({})", breakdown.join(" · ")),
        }
    }
}

/// Steps a running tool group shows before "N earlier steps" is clicked.
const LIVE_STEPS: usize = 4;

/// Parsed text of a narration step. Its text never changes, and a running reply is drawn many times
/// a second.
fn narration_blocks(s: &RoomStepRecord) -> Rc<Vec<markdown::Block>> {
    thread_local! {
        static PARSED: RefCell<HashMap<(i64, usize), Rc<Vec<markdown::Block>>>> = RefCell::default();
    }
    PARSED.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 512 {
            cache.clear();
        }
        cache
            .entry((s.id, s.detail.len()))
            .or_insert_with(|| Rc::new(markdown::parse(&s.detail)))
            .clone()
    })
}

/// How many steps of a folded group failed; the reason is in the step itself.
fn failed_label(steps: &[&RoomStepRecord], l: Lang) -> Option<String> {
    let failed = steps
        .iter()
        .filter(|s| s.kind == "error" || is_tool_error_detail(Some(s), Some(&s.detail)))
        .count();
    (failed > 0).then(|| match l {
        Lang::Zh => format!("{failed} 步失败"),
        Lang::En => format!("{failed} failed"),
    })
}

/// Segment inside the above-bubble interleaved process stream.
#[derive(Debug, Clone)]
enum ProcessSegment<'a> {
    Narration(&'a RoomStepRecord),
    Thinking(&'a RoomStepRecord),
    ToolGroup {
        group_ix: usize,
        steps: Vec<&'a RoomStepRecord>,
        duration_sec: Option<f64>,
    },
}

/// Group non-subagent steps chronologically into interleaved narrations, internal thinking blocks,
/// and contiguous tool/command groups with wall-clock phase durations.
fn group_process_steps<'a>(
    steps: &'a [RoomStepRecord],
    msg_created_at: &str,
) -> Vec<ProcessSegment<'a>> {
    let mut out: Vec<ProcessSegment<'a>> = Vec::new();
    let mut pending: Vec<&'a RoomStepRecord> = Vec::new();
    let mut group_ix: usize = 0;
    let mut anchor_ts = format::parse_ts(msg_created_at);

    let flush_group = |pending: &mut Vec<&'a RoomStepRecord>,
                       end_ts: Option<chrono::DateTime<chrono::Utc>>,
                       anchor: Option<chrono::DateTime<chrono::Utc>>,
                       group_ix: &mut usize,
                       out: &mut Vec<ProcessSegment<'a>>| {
        if pending.is_empty() {
            return;
        }
        let batch = std::mem::take(pending);
        let fallback_start = batch.first().and_then(|s| format::parse_ts(&s.ts));
        let fallback_end = batch.last().and_then(|s| format::parse_ts(&s.ts));
        let start = anchor.or(fallback_start);
        let finish = end_ts.or(fallback_end);
        let duration_sec = match (start, finish) {
            (Some(a), Some(b)) => {
                let secs = (b - a).num_milliseconds() as f64 / 1000.0;
                (secs >= 1.0).then_some(secs)
            }
            _ => None,
        };
        out.push(ProcessSegment::ToolGroup {
            group_ix: *group_ix,
            steps: batch,
            duration_sec,
        });
        *group_ix += 1;
    };

    for s in steps {
        if s.kind == SUBAGENT_STEP {
            continue;
        }
        let step_ts = format::parse_ts(&s.ts);
        match s.kind.as_str() {
            "narration" => {
                flush_group(&mut pending, step_ts, anchor_ts, &mut group_ix, &mut out);
                out.push(ProcessSegment::Narration(s));
                if step_ts.is_some() {
                    anchor_ts = step_ts;
                }
            }
            "thinking" => {
                flush_group(&mut pending, step_ts, anchor_ts, &mut group_ix, &mut out);
                out.push(ProcessSegment::Thinking(s));
                if step_ts.is_some() {
                    anchor_ts = step_ts;
                }
            }
            _ => {
                pending.push(s);
            }
        }
    }
    flush_group(&mut pending, None, anchor_ts, &mut group_ix, &mut out);
    out
}

/// Concise human-readable tool label for a single step inside a tool group summary.
fn short_tool_name(s: &RoomStepRecord, l: Lang) -> String {
    match s.kind.as_str() {
        "command" => l.t("命令", "Shell").to_string(),
        "skill" => format_skill_step_label(&s.label, l),
        "info" => format_info_step_labels(s, l).0,
        _ => {
            let raw = s.label.trim();
            // Shorten verbose MCP names like `mcp_agy-fast_fast_quick_outline` -> `quick_outline`.
            if let Some(rest) = raw.strip_prefix("mcp_") {
                if let Some((_, after_server)) = rest.split_once('_') {
                    let clean = after_server
                        .strip_prefix("fast_")
                        .unwrap_or(after_server);
                    if !clean.is_empty() {
                        return clean.to_string();
                    }
                }
            }
            if raw.is_empty() {
                l.t("工具", "tool").to_string()
            } else {
                format::one_line(raw, 36)
            }
        }
    }
}

/// Deterministic summary for a collapsed tool group: `("5 步工具", "quick_outline, read_file ×2, ...")`.
fn summarize_tool_group(steps: &[&RoomStepRecord], l: Lang) -> (String, String) {
    let n = steps.len();
    let all_info = steps.iter().all(|s| s.kind == "info");
    if all_info && n == 1 {
        let (lbl, det) = format_info_step_labels(steps[0], l);
        return (lbl, det.unwrap_or_default());
    }
    let count_label = if all_info {
        match l {
            Lang::Zh => format!("{n} 条记录"),
            Lang::En if n == 1 => "1 note".to_string(),
            Lang::En => format!("{n} notes"),
        }
    } else {
        match l {
            Lang::Zh => format!("{n} 步工具"),
            Lang::En if n == 1 => "1 tool".to_string(),
            Lang::En => format!("{n} tools"),
        }
    };
    let mut ordered: Vec<(String, usize)> = Vec::new();
    for s in steps {
        let name = short_tool_name(s, l);
        if let Some(entry) = ordered.iter_mut().find(|(k, _)| *k == name) {
            entry.1 += 1;
        } else {
            ordered.push((name, 1));
        }
    }
    const MAX_SHOWN: usize = 5;
    let mut parts: Vec<String> = ordered
        .iter()
        .take(MAX_SHOWN)
        .map(|(name, cnt)| {
            if *cnt > 1 {
                format!("{name} ×{cnt}")
            } else {
                name.clone()
            }
        })
        .collect();
    if ordered.len() > MAX_SHOWN {
        parts.push("…".to_string());
    }
    (count_label, parts.join(", "))
}

/// Header toggle summary in `reply_facts` (`4 段过程 · 15 步` when narration steps exist; `8 步` otherwise).
fn format_reply_facts_step_part(steps: &[RoomStepRecord], l: Lang) -> Option<String> {
    let visible: Vec<&RoomStepRecord> = steps.iter().filter(|s| s.kind != SUBAGENT_STEP).collect();
    if visible.is_empty() {
        return None;
    }
    let narrations = visible.iter().filter(|s| s.kind == "narration").count();
    let other_steps = visible.len() - narrations;
    if narrations > 0 && other_steps > 0 {
        Some(match l {
            Lang::Zh => format!("{narrations} 段过程 · {other_steps} 步"),
            Lang::En => {
                let u = if narrations == 1 { "1 update".to_string() } else { format!("{narrations} updates") };
                let st = if other_steps == 1 { "1 step".to_string() } else { format!("{other_steps} steps") };
                format!("{u} · {st}")
            }
        })
    } else if narrations > 0 {
        Some(match l {
            Lang::Zh => format!("{narrations} 段过程"),
            Lang::En if narrations == 1 => "1 update".to_string(),
            Lang::En => format!("{narrations} updates"),
        })
    } else {
        Some(match l {
            Lang::Zh => format!("{other_steps} 步"),
            Lang::En if other_steps == 1 => "1 step".to_string(),
            Lang::En => format!("{other_steps} steps"),
        })
    }
}

/// A file in the project by its place there, any other by its name (the tooltip has it all).
fn short_title(p: &parley_core::RoomFilePreview) -> String {
    if std::path::Path::new(&p.rel_path).is_absolute() {
        format::repo_name(&p.abs_path)
    } else {
        p.rel_path.clone()
    }
}

/// All that was recorded about a step, for its opened row.
fn step_full_text(s: &RoomStepRecord) -> String {
    let (label, detail) = (s.label.trim(), s.detail.trim());
    match s.kind.as_str() {
        "thinking" | "narration" if !detail.is_empty() => detail.to_string(),
        "tool" => format::tool_full(detail),
        "command" if !detail.is_empty() && detail != label => format!("{label}\n\n{detail}"),
        "command" => label.to_string(),
        _ => detail.to_string(),
    }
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

pub(crate) fn member_context_warn_at(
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

/// `(zh, en)` label of the steps core writes for Claude Code's own dialogs.
fn claude_dialog_label(label: &str) -> Option<(&'static str, &'static str)> {
    use parley_core::runners::claude_pty::{BLOCKING_DIALOG_LABEL, PERMISSION_AUTO_APPROVED_LABEL};
    match label {
        PERMISSION_AUTO_APPROVED_LABEL => Some(("权限确认已自动选 Yes", PERMISSION_AUTO_APPROVED_LABEL)),
        BLOCKING_DIALOG_LABEL => Some(("被 Claude Code 的弹窗打断", BLOCKING_DIALOG_LABEL)),
        _ => None,
    }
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

    if let Some((zh, en)) = claude_dialog_label(label_trim) {
        return (l.t(zh, en).to_string(), (!detail_trim.is_empty()).then(|| detail_trim.to_string()));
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
                // The newest line: the step keeps growing while the member thinks.
                Some(format::one_line(s.detail.trim().lines().last().unwrap_or_default(), 80)).filter(|d| !d.is_empty()),
                false,
                None,
            ),
            "narration" => (
                "running",
                l.t("进展", "Update").to_string(),
                Some(format::one_line(&s.detail, 80)).filter(|d| !d.is_empty()),
                false,
                (!s.detail.trim().is_empty()).then(|| s.detail.trim().to_string()),
            ),
            "command" => (
                "running",
                l.t("运行", "Run").to_string(),
                Some(format::one_line(&s.label, 80)),
                false,
                (!s.label.trim().is_empty()).then(|| s.label.trim().to_string()),
            ),
            SUBAGENT_STEP => {
                let latest = SubagentInfo::of_step(s).map(|i| i.latest).filter(|t| !t.is_empty());
                let name = format::one_line(&s.label, 60);
                let detail = latest.map_or(name.clone(), |t| format!("{name} · {t}"));
                ("running", l.t("子代理", "Subagent").to_string(), Some(detail), false, None)
            }
            "tool" => {
                let lbl = format::one_line(&s.label, 60);
                let det = Some(format::tool_detail(&s.detail, 80)).filter(|d| !d.is_empty());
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
                    || label_trim.eq_ignore_ascii_case("Claude 5-hour quota")
                    || claude_dialog_label(label_trim).is_some();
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

pub(crate) fn composer_hint_tooltip(l: Lang) -> &'static str {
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
pub(crate) enum HeaderStatusIndicator {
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

pub(crate) fn select_header_status_indicator(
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

pub(crate) fn composer_short_model_label(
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
        let approved = RoomStepRecord {
            label: parley_core::runners::claude_pty::PERMISSION_AUTO_APPROVED_LABEL.into(),
            detail: "PowerShell: rd old".into(),
            ..quota.clone()
        };
        assert_eq!(
            format_info_step_labels(&approved, Lang::Zh),
            ("权限确认已自动选 Yes".to_string(), Some("PowerShell: rd old".to_string()))
        );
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

    #[test]
    fn user_msg_collapse_threshold_checks_lines_and_char_length() {
        assert_eq!(user_msg_needs_collapse(""), (false, 0));
        assert_eq!(user_msg_needs_collapse("short line\nsecond"), (false, 2));
        let eleven_lines = (1..=11).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        assert_eq!(user_msg_needs_collapse(&eleven_lines), (true, 11));
        let long_single = "a".repeat(601);
        assert_eq!(user_msg_needs_collapse(&long_single), (true, 1));
    }

    #[test]
    fn steps_summary_formats_breakdown_bilingually() {
        let mk = |kind: &str| RoomStepRecord {
            id: 1,
            msg_id: 1,
            step_no: 1,
            kind: kind.into(),
            label: "x".into(),
            detail: String::new(),
            ts: String::new(),
        };
        let steps = vec![mk("thinking"), mk("tool"), mk("tool"), mk("command")];
        let zh = format_steps_summary(&steps, Lang::Zh);
        assert!(zh.contains("4 步"));
        assert!(zh.contains("思考"));
        assert!(zh.contains("2 次工具"));
        assert!(zh.contains("1 条命令"));
        let en = format_steps_summary(&steps, Lang::En);
        assert!(en.contains("Show steps · 4"));
        assert!(en.contains("thinking"));
        assert!(en.contains("2 tools"));
        assert!(en.contains("1 cmd"));
    }

    #[test]
    fn process_grouping_and_summaries() {
        let mk = |id: i64, kind: &str, label: &str, detail: &str, ts: &str| RoomStepRecord {
            id,
            msg_id: 45,
            step_no: id,
            kind: kind.into(),
            label: label.into(),
            detail: detail.into(),
            ts: ts.into(),
        };
        let steps = vec![
            mk(1, "tool", "mcp_agy-fast_fast_quick_outline", "a.py", "2026-12-22T06:11:00Z"),
            mk(2, "tool", "read_file", "a.py", "2026-12-22T06:11:05Z"),
            mk(3, "tool", "read_file", "b.py", "2026-12-22T06:11:10Z"),
            mk(4, "tool", "run_command", "python step0.py", "2026-12-22T06:14:00Z"),
            mk(5, "narration", "Narration", "正在运行步骤 0。", "2026-12-22T06:14:05Z"),
            mk(6, "thinking", "Thinking", "internal thought", "2026-12-22T06:14:10Z"),
            mk(7, "command", "cargo test", "", "2026-12-22T06:16:00Z"),
            mk(8, "narration", "Narration", "已完成测试。", "2026-12-22T06:16:05Z"),
        ];
        let segs = group_process_steps(&steps, "2026-12-22T06:10:30Z");
        assert_eq!(segs.len(), 5);
        match &segs[0] {
            ProcessSegment::ToolGroup { group_ix, steps: g, duration_sec } => {
                assert_eq!(*group_ix, 0);
                assert_eq!(g.len(), 4);
                assert!(duration_sec.unwrap_or(0.0) >= 210.0);
                let (cnt, summary) = summarize_tool_group(g, Lang::Zh);
                assert_eq!(cnt, "4 步工具");
                assert_eq!(summary, "quick_outline, read_file ×2, run_command");
            }
            other => panic!("expected first segment ToolGroup, got {other:?}"),
        }
        assert!(matches!(segs[1], ProcessSegment::Narration(s) if s.detail == "正在运行步骤 0。"));
        assert!(matches!(segs[2], ProcessSegment::Thinking(s) if s.detail == "internal thought"));
        assert!(matches!(segs[3], ProcessSegment::ToolGroup { group_ix: 1, .. }));
        assert!(matches!(segs[4], ProcessSegment::Narration(s) if s.detail == "已完成测试。"));

        assert_eq!(
            format_reply_facts_step_part(&steps, Lang::Zh).as_deref(),
            Some("2 段过程 · 6 步")
        );
        assert_eq!(
            format_reply_facts_step_part(&steps, Lang::En).as_deref(),
            Some("2 updates · 6 steps")
        );
        let tip_zh = format_steps_summary(&steps, Lang::Zh);
        assert!(tip_zh.contains("2 段过程"));

        let broken = mk(9, "tool", "run_command", "[error] exit 1 (python a.py)", "2026-12-22T06:17:00Z");
        assert_eq!(failed_label(&[&steps[0], &steps[1]], Lang::Zh), None);
        assert_eq!(failed_label(&[&steps[0], &broken], Lang::Zh).as_deref(), Some("1 步失败"));
    }

    #[test]
    fn replies_share_a_row_only_while_they_overlap() {
        let rec = |sender: &str, status: &str, round: u8, secs: f64, end: &str| -> parley_core::RoomMessageRecord {
            serde_json::from_value(serde_json::json!({
                "msg_id": 1, "display_seq": 1, "room_id": "rm", "sender": sender, "status": status,
                "mode": "readonly", "content_md": "", "mentions": [], "reply_to_msg_id": null,
                "auto_round": round, "attachment": null, "duration_sec": secs, "input_tokens": 0,
                "cache_read_tokens": 0, "output_tokens": 0, "error": "",
                "created_at": "2026-12-22T00:02:00Z", "finished_at": end
            }))
            .unwrap()
        };
        let claude = rec("claude", "done", 0, 48., "2026-12-22T00:03:00Z");
        // Started at 00:02:30, while Claude was still writing.
        let codex = rec("codex", "done", 0, 60., "2026-12-22T00:03:30Z");
        // Started at 00:03:10, after Claude finished: a relay.
        let relay = rec("agy", "done", 0, 20., "2026-12-22T00:03:30Z");
        assert!(runs_beside(&[&claude], &codex));
        assert!(!runs_beside(&[&claude], &relay));
        // Overlap must hold with everyone in the row, not only the last one.
        assert!(!runs_beside(&[&claude, &codex], &relay));
        // Same member twice, or another auto-chat round, never share a row.
        assert!(!runs_beside(&[&codex], &rec("codex", "done", 0, 60., "2026-12-22T00:03:30Z")));
        assert!(!runs_beside(&[&claude], &rec("codex", "done", 1, 60., "2026-12-22T00:03:30Z")));
        // Failed in the same second the others were called.
        let failed = rec("agy", "error", 0, 0.2, "2026-12-22T00:02:12Z");
        assert!(runs_beside(&[&failed], &claude));
        // Still running since 00:02:00.
        assert!(runs_beside(&[&claude], &rec("agy", "streaming", 0, 0., "")));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerActionMode {
    Send,
    StopOnly,
    StopAndSend,
}

pub(crate) fn composer_action_mode(room_running: bool, can_send: bool) -> ComposerActionMode {
    match (room_running, can_send) {
        (true, false) => ComposerActionMode::StopOnly,
        (true, true) => ComposerActionMode::StopAndSend,
        (false, _) => ComposerActionMode::Send,
    }
}
