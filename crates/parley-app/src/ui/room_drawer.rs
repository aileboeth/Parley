//! WeChat / Feishu-style non-blocking right-side Room Info drawer:
//! shows members (toggle & model), workspace folder actions (open / switch / init Git / edit mode),
//! auto-chat switch, custom system prompt preview, and room management actions without covering the
//! active conversation timeline.

use std::path::PathBuf;

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString, Window};
use parley_core::{RoomEditMode, UpdateRoomRequest};

use crate::host::ParleyHost;

use super::chat::{small_btn, small_solid};
use super::components::{icon, icon_button, segment, segmented, tip, Tone};
use super::format;
use super::i18n::Lang;
use super::theme::{self, c};
use super::Workbench;

fn drawer_section_title(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(px(theme::p().TEXT_SM))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(theme::p().MUTED))
        .child(text.into())
}

fn drawer_card() -> gpui::Div {
    div()
        .flex_shrink_0()
        .w_full()
        .min_w(px(0.))
        .px(px(6.))
        .pb(px(16.))
        .border_b_1()
        .border_color(c(theme::p().BORDER_SOFT))
        .flex()
        .flex_col()
        .gap(px(10.))
}

impl Workbench {
    /// Open the active room's workspace folder (bound folder or default room workspace) in Explorer.
    pub(crate) fn open_room_folder(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.room.as_ref() else { return };
        let path = if rv.room.repo_path.is_empty() {
            let p = self
                .parley_home
                .join("rooms")
                .join(&rv.room.room_id)
                .join("workspace");
            let _ = std::fs::create_dir_all(&p);
            p
        } else {
            PathBuf::from(&rv.room.repo_path)
        };
        if let Err(e) = crate::desktop::open_folder_in_explorer(&path) {
            self.notify_user(Tone::Danger, e);
            cx.notify();
        }
    }

    /// Pick a new local workspace folder for the currently open room (replaces current path,
    /// never accumulates into a historical folder list).
    pub(crate) fn pick_folder_for_current_room(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(room_id) = self.current_room_id().map(str::to_string) else {
            return;
        };
        let pick = cx.global::<ParleyHost>().pick_repo_folder(l.t(
            "选择本群工作文件夹（普通文件夹或 Git 仓库均可）",
            "Choose a workspace folder for this room (plain folder or Git repo)",
        ));
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = pick.await else { return };
            let path_str = path.to_string_lossy().to_string();
            let _ = this.update(cx, |wb, cx| {
                wb.run_blocking(
                    cx,
                    move |eng| {
                        let p = std::path::Path::new(&path_str);
                        parley_core::git_ops::validate_workspace_dir(p)?;
                        let norm = parley_core::normalize_path(p).to_string_lossy().to_string();
                        eng.update_room(
                            &room_id,
                            UpdateRoomRequest {
                                repo_path: Some(norm),
                                ..Default::default()
                            },
                        )
                    },
                    move |wb, res, cx| match res {
                        Ok(room) => {
                            let rid = room.room_id.clone();
                            if wb.current_room_id() == Some(rid.as_str()) {
                                wb.load_room(rid, false, cx);
                                wb.refresh_repo_dirty(cx);
                            }
                            wb.reload_rooms(cx);
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    },
                );
            });
        })
        .detach();
    }

    /// Initialize Git (or create initial commit) for the currently open room's bound folder.
    pub(crate) fn init_git_for_current_room(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        if self.room_drawer_init_git_busy {
            return;
        }
        let Some(room_id) = self.current_room_id().map(str::to_string) else {
            return;
        };
        self.room_drawer_init_git_busy = true;
        cx.notify();
        let rid_done = room_id.clone();
        self.run_blocking(
            cx,
            move |eng| eng.init_room_git_repo(&room_id),
            move |wb, res, cx| {
                wb.room_drawer_init_git_busy = false;
                match res {
                    Ok(room) => {
                        let branch = if room.base_branch.is_empty() {
                            "main".to_string()
                        } else {
                            room.base_branch.clone()
                        };
                        wb.reload_rooms(cx);
                        if wb.current_room_id() == Some(rid_done.as_str()) {
                            wb.load_room(rid_done, false, cx);
                            wb.refresh_repo_dirty(cx);
                        }
                        wb.notify_user(
                            Tone::Success,
                            match l {
                                Lang::Zh => format!("已初始化 Git 仓库（分支 {branch}），现在可按需启用隔离分支模式。"),
                                Lang::En => format!("Initialized Git repo (branch {branch}); isolated branches are now available."),
                            },
                        );
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
    }

    pub(crate) fn render_room_info_drawer(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let rv = self.room.as_ref()?;
        let l = self.lang;
        let room = rv.room.clone();
        let room_id = room.room_id.clone();
        let archived = room.archived;
        let bound = rv.is_bound();
        let supports_iso = room.supports_isolated_git();
        let confirm_action = self.room_drawer_confirm_action;
        let init_git_busy = self.room_drawer_init_git_busy;

        // 1. Workspace folder; who is in the chat is set under the composer
        let folder_title = if bound {
            format::repo_name(&room.repo_path)
        } else {
            l.t("默认工作区", "Default workspace").to_string()
        };
        let folder_path = if bound {
            room.repo_path.clone()
        } else {
            self.parley_home
                .join("rooms")
                .join(&room_id)
                .join("workspace")
                .to_string_lossy()
                .to_string()
        };
        let mode_badge = if !bound {
            l.t("内置目录", "Built-in")
        } else if !room.is_git_repo {
            l.t("普通文件夹", "Folder")
        } else if !room.has_git_head {
            l.t("空 Git", "Empty Git")
        } else if room.edit_mode == RoomEditMode::Isolated {
            l.t("隔离分支", "Isolated")
        } else {
            l.t("直接改", "Direct")
        };

        let mut ws_btns = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .child(
                small_btn("drawer-open-folder", false)
                    .on_click(cx.listener(|wb, _, _, cx| wb.open_room_folder(cx)))
                    .child(icon("folder-plus", 12., theme::p().ICON))
                    .child(l.t("打开目录", "Open")),
            );
        if !archived {
            ws_btns = ws_btns.child(
                small_btn("drawer-pick-folder", false)
                    .on_click(cx.listener(|wb, _, _, cx| wb.pick_folder_for_current_room(cx)))
                    .child(icon("pencil", 12., theme::p().ICON))
                    .child(if bound {
                        l.t("更换文件夹…", "Change…")
                    } else {
                        l.t("选择文件夹…", "Pick folder…")
                    }),
            );
            if bound {
                ws_btns = ws_btns.child(
                    small_btn("drawer-detach-folder", true)
                        .tooltip(tip(l.t("改回使用本群内置默认工作区", "Switch back to this room's built-in workspace")))
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.patch_room(
                                UpdateRoomRequest {
                                    repo_path: Some(String::new()),
                                    ..Default::default()
                                },
                                cx,
                            );
                        }))
                        .child(l.t("用默认工作区", "Use default")),
                );
            }
        }

        let mut ws_card = drawer_card()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(drawer_section_title(l.t("工作文件夹", "Workspace")))
                    .child(div().flex_1())
                    // The switch below says the same when there is one.
                    .when(!(bound && supports_iso && !archived), |d| {
                        d.child(
                            div()
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(c(theme::p().SEGMENT_BG))
                                .text_size(px(11.))
                                .text_color(c(theme::p().MUTED))
                                .child(mode_badge),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_size(px(theme::p().TEXT_MD))
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(folder_title),
                    )
                    .child(
                        div()
                            .id("drawer-folder-path")
                            .font_family(theme::p().FONT_MONO)
                            .text_size(px(11.))
                            .text_color(c(theme::p().FAINT))
                            .truncate()
                            .tooltip(tip(folder_path.clone()))
                            .child(folder_path),
                    ),
            )
            .child(ws_btns);

        if bound && supports_iso && !archived {
            ws_card = ws_card.child(
                div()
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().MUTED))
                            .child(l.t("修改方式", "Edit mode")),
                    )
                    .child(
                        segmented()
                            .child(
                                segment(
                                    "drawer-mode-iso",
                                    l.t("隔离分支", "Isolated"),
                                    room.edit_mode == RoomEditMode::Isolated,
                                )
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    wb.patch_room(
                                        UpdateRoomRequest {
                                            edit_mode: Some(RoomEditMode::Isolated),
                                            ..Default::default()
                                        },
                                        cx,
                                    );
                                })),
                            )
                            .child(
                                segment(
                                    "drawer-mode-direct",
                                    l.t("直接改", "Direct"),
                                    room.edit_mode == RoomEditMode::Direct,
                                )
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    wb.patch_room(
                                        UpdateRoomRequest {
                                            edit_mode: Some(RoomEditMode::Direct),
                                            ..Default::default()
                                        },
                                        cx,
                                    );
                                })),
                            ),
                    ),
            );
        } else if bound && !supports_iso && !archived {
            let btn_lbl = if init_git_busy {
                l.t("正在初始化…", "Initializing…")
            } else if !room.is_git_repo {
                l.t("初始化 Git（可选）", "Init Git (optional)")
            } else {
                l.t("创建初始提交（可选）", "Create initial commit")
            };
            ws_card = ws_card.child(
                div()
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().MUTED))
                            .child(l.t(
                                "改动直接写入目录并支持 Diff 与撤回；如需多 AI 隔离分支并行，可初始化 Git。",
                                "Edits write directly with diff & revert. Initialize Git anytime for isolated branches.",
                            )),
                    )
                    .child(
                        small_btn("drawer-init-git", false)
                            .when(!init_git_busy, |d| {
                                d.on_click(cx.listener(|wb, _, _, cx| wb.init_git_for_current_room(cx)))
                            })
                            .child(icon("git-branch", 12., theme::p().ICON))
                            .child(btn_lbl),
                    ),
            );
        }

        // 2. Instructions and the full form
        let prompt_preview = if room.custom_system_prompt.trim().is_empty() {
            l.t("没有设置。可以写上这个群要一直遵守的要求。", "None. Add rules this chat should always follow.").to_string()
        } else {
            let trimmed = room.custom_system_prompt.trim();
            let mut s: String = trimmed.chars().take(72).collect();
            if trimmed.chars().count() > 72 {
                s.push('…');
            }
            s
        };
        let settings_card = drawer_card()
            .child(drawer_section_title(l.t("补充提示词", "Custom instructions")))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(if room.custom_system_prompt.trim().is_empty() {
                                theme::p().FAINT
                            } else {
                                theme::p().TEXT_2
                            }))
                            .child(prompt_preview),
                    )
                    .child(
                        small_btn("drawer-open-full-settings", false)
                            .self_start()
                            .on_click(cx.listener(|wb, _, window, cx| {
                                wb.open_edit_room(window, cx);
                            }))
                            .child(icon("sliders", 12., theme::p().ICON))
                            .child(l.t("编辑提示词与完整设置", "Edit instructions & settings")),
                    ),
            );

        // 3. Session actions (reset is in the full form); rename, pin, archive and delete are in the title's menu
        let action_row = |id: &'static str, icon_name: &'static str, label: &'static str| {
            div()
                .id(id)
                .w_full()
                .flex()
                .items_center()
                .gap(px(9.))
                .px(px(8.))
                .py(px(7.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .text_size(px(theme::p().TEXT_MD))
                .text_color(c(theme::p().TEXT_2))
                .hover(|s| s.bg(c(theme::p().HOVER)))
                .child(icon(icon_name, 14., theme::p().ICON))
                .child(label)
        };

        let rid_clear = room_id.clone();
        let rid_fork = room_id.clone();

        let mut actions_card = div().flex_shrink_0().w_full().flex().flex_col().gap(px(1.));
        if !archived {
            if confirm_action == Some("clear") {
                actions_card = actions_card.child(
                    div()
                        .my(px(2.))
                        .p(px(8.))
                        .rounded(px(theme::p().R_CONTROL))
                        .bg(c(theme::p().AMBER_TINT))
                        .border_1()
                        .border_color(c(theme::p().AMBER_LINE))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .child(
                            div()
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().AMBER_INK))
                                .child(l.t(
                                    "清空上下文会重置各 AI 会话缓存并插入分隔线，聊天记录仍会保留。",
                                    "Clear context resets AI session caches and inserts a divider. Transcript stays.",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(6.))
                                .child(
                                    small_btn("drawer-clear-cancel", false)
                                        .on_click(cx.listener(|wb, _, _, cx| {
                                            wb.room_drawer_confirm_action = None;
                                            cx.notify();
                                        }))
                                        .child(l.t("取消", "Cancel")),
                                )
                                .child(
                                    small_solid("drawer-clear-confirm", false)
                                        .on_click(cx.listener(move |wb, _, _, cx| {
                                            wb.room_drawer_confirm_action = None;
                                            wb.clear_context_for_room(rid_clear.clone(), None, cx);
                                        }))
                                        .child(l.t("确认清空", "Clear context")),
                                ),
                        ),
                );
            } else {
                actions_card = actions_card.child(
                    action_row("drawer-clear", "rotate-ccw", l.t("清空上下文 (/clear)", "Clear context (/clear)"))
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.room_drawer_confirm_action = Some("clear");
                            cx.notify();
                        })),
                );
            }
            actions_card = actions_card.child(
                action_row("drawer-fork", "git-branch", l.t("带摘要开新群", "Fork with summary"))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.room_drawer_confirm_action = None;
                        wb.fork_room_by_id(rid_fork.clone(), None, cx);
                    })),
            );
        }
        Some(
            div()
                .id("room-info-drawer")
                .w(px(288.))
                .flex_none()
                .h_full()
                .min_h(px(0.))
                .flex()
                .flex_col()
                .border_l_1()
                .border_color(c(theme::p().BORDER))
                .child(
                    div()
                        .h(px(44.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .pl(px(16.))
                        .pr(px(8.))
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(theme::p().TEXT_MD))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(l.t("群信息", "Room info")),
                        )
                        .child(
                            icon_button("room-drawer-close", "x", false)
                                .tooltip(tip(l.t("收起群信息", "Close room info")))
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    wb.room_drawer_open = false;
                                    wb.room_drawer_confirm_action = None;
                                    wb.pending_focus = true;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .id("room-info-drawer-body")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .p(px(12.))
                        .flex()
                        .flex_col()
                        .gap(px(12.))
                        .child(ws_card)
                        .child(settings_card)
                        .child(actions_card),
                )
                .into_any_element(),
        )
    }
}
