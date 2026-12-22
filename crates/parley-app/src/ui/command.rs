//! Command palette (Ctrl+K): jump to a room, find a message, or run an action, all from the
//! keyboard. Also the keyboard shortcut sheet (Ctrl+/).

use gpui::{
    div, prelude::*, px, relative, AnyElement, Context, Div, Focusable, FontWeight, ScrollHandle,
    Window,
};
use parley_core::RoomSender;

use super::components::{icon, kbd};
use super::composer::bare;
use super::format;
use super::motion::{self, Morph, Source};
use super::settings::SettingsTab;
use super::theme::{self, c};
use super::{RenameTarget, Workbench};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    NewChat,
    FullForm,
    LatestChange,
    RoomInfo,
    RenameRoom,
    OpenFolder,
    StopRoom,
    Terminal,
    Sidebar,
    SwitchTheme,
    Quota,
    Settings,
    Shortcuts,
}

impl PaletteAction {
    const ALL: [PaletteAction; 13] = [
        PaletteAction::NewChat,
        PaletteAction::LatestChange,
        PaletteAction::Terminal,
        PaletteAction::Quota,
        PaletteAction::Settings,
        PaletteAction::FullForm,
        PaletteAction::RoomInfo,
        PaletteAction::RenameRoom,
        PaletteAction::OpenFolder,
        PaletteAction::StopRoom,
        PaletteAction::Sidebar,
        PaletteAction::SwitchTheme,
        PaletteAction::Shortcuts,
    ];

    fn needs_room(self) -> bool {
        matches!(
            self,
            PaletteAction::LatestChange
                | PaletteAction::RoomInfo
                | PaletteAction::RenameRoom
                | PaletteAction::OpenFolder
                | PaletteAction::StopRoom
        )
    }

    /// (icon, Chinese, English, keys)
    fn spec(self) -> (&'static str, &'static str, &'static str, &'static str) {
        match self {
            PaletteAction::NewChat => ("square-pen", "新群聊", "New chat", "Ctrl N"),
            PaletteAction::FullForm => ("sliders", "新群聊（完整设置）", "New chat with full setup", "Ctrl Shift N"),
            PaletteAction::LatestChange => ("diff", "查看最新改动", "Show latest change", "Ctrl D"),
            PaletteAction::RoomInfo => ("panel-right", "群信息", "Room info", ""),
            PaletteAction::RenameRoom => ("pencil", "重命名当前群", "Rename this chat", ""),
            PaletteAction::OpenFolder => ("folder", "打开工作文件夹", "Open workspace folder", ""),
            PaletteAction::StopRoom => ("square", "停止当前回复", "Stop replies", "Ctrl ."),
            PaletteAction::Terminal => ("term", "切换终端", "Toggle terminal", "Ctrl `"),
            PaletteAction::Sidebar => ("panel-left", "切换侧边栏", "Toggle sidebar", "Ctrl B"),
            PaletteAction::SwitchTheme => ("eye", "切换界面风格", "Switch look", ""),
            PaletteAction::Quota => ("gauge", "剩余额度", "Quota left", ""),
            PaletteAction::Settings => ("settings", "设置", "Settings", "Ctrl ,"),
            PaletteAction::Shortcuts => ("keyboard", "快捷键", "Keyboard shortcuts", "Ctrl /"),
        }
    }

    /// Case-insensitive match against both languages, so either works whatever the UI language.
    pub(crate) fn matches(self, q: &str) -> bool {
        let (_, zh, en, _) = self.spec();
        zh.to_lowercase().contains(q) || en.to_lowercase().contains(q)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaletteItem {
    Action(PaletteAction),
    Room { id: String, title: String, project: String, archived: bool },
    /// Index into `search_hits`.
    Hit(usize),
}

/// Rooms listed before anything is typed.
const RECENT_ROOMS: usize = 7;

impl Workbench {
    /// Everything the palette shows, in order. Rendering and the arrow keys both use this list.
    pub(crate) fn palette_items(&self, cx: &gpui::App) -> Vec<PaletteItem> {
        let q = self.search.read(cx).text().trim().to_lowercase();
        let has_room = self.room.is_some();
        let actions = PaletteAction::ALL.into_iter().filter(|a| has_room || !a.needs_room());
        let to_item = |r: &parley_core::RoomRecord| PaletteItem::Room {
            id: r.room_id.clone(),
            title: r.title.clone(),
            project: if r.repo_path.is_empty() { String::new() } else { format::repo_name(&r.repo_path) },
            archived: r.archived,
        };
        if q.is_empty() {
            let mut out: Vec<PaletteItem> = self
                .rooms
                .iter()
                .filter(|r| !r.archived && self.current_room_id() != Some(r.room_id.as_str()))
                .take(RECENT_ROOMS)
                .map(to_item)
                .collect();
            out.extend(actions.map(PaletteItem::Action));
            return out;
        }
        let hit = |r: &&parley_core::RoomRecord| {
            r.title.to_lowercase().contains(&q) || r.repo_path.to_lowercase().contains(&q)
        };
        let mut out: Vec<PaletteItem> =
            self.rooms.iter().filter(|r| !r.archived).filter(hit).take(20).map(to_item).collect();
        out.extend(actions.filter(|a| a.matches(&q)).map(PaletteItem::Action));
        out.extend((0..self.search_hits.len()).map(PaletteItem::Hit));
        out.extend(self.rooms.iter().filter(|r| r.archived).filter(hit).take(10).map(to_item));
        out
    }

    pub(crate) fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_some() || self.image_preview.is_some() {
            return;
        }
        self.clear_transient_popovers();
        self.room_menu = None;
        self.shortcuts_open = false;
        self.chat_selection.clear();
        self.palette_open = true;
        self.search_sel = 0;
        self.search_hits.clear();
        self.palette_scroll = ScrollHandle::new();
        self.search.update(cx, |t, cx| {
            t.set_text("", cx);
            t.set_capture_nav(true);
        });
        let fh = self.search.focus_handle(cx);
        window.focus(&fh, cx);
        cx.notify();
    }

    pub(crate) fn close_palette(&mut self, cx: &mut Context<Self>) {
        self.palette_open = false;
        self.search_seq = self.search_seq.wrapping_add(1);
        self.search_task = None;
        self.search_hits.clear();
        self.search_sel = 0;
        self.pending_focus = true;
        cx.notify();
    }

    pub(crate) fn palette_move(&mut self, delta: isize, cx: &mut Context<Self>) {
        let items = self.palette_items(cx);
        if items.is_empty() {
            return;
        }
        let n = items.len() as isize;
        self.search_sel = (self.search_sel as isize + delta).rem_euclid(n) as usize;
        self.palette_scroll.scroll_to_item(palette_child_index(&items, self.search_sel));
        cx.notify();
    }

    pub(crate) fn palette_run_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.palette_items(cx);
        if let Some(item) = items.get(self.search_sel.min(items.len().saturating_sub(1))).cloned() {
            self.palette_run(item, window, cx);
        }
    }

    pub(crate) fn palette_run(&mut self, item: PaletteItem, window: &mut Window, cx: &mut Context<Self>) {
        let hit = match &item {
            PaletteItem::Hit(ix) => self.search_hits.get(*ix).map(|h| (h.room_id.clone(), h.msg_id)),
            _ => None,
        };
        self.close_palette(cx);
        match item {
            PaletteItem::Room { id, .. } => self.open_room(id, cx),
            PaletteItem::Hit(_) => {
                if let Some((room_id, msg_id)) = hit {
                    self.jump_to_message_deferred(room_id, msg_id, cx);
                }
            }
            PaletteItem::Action(a) => self.run_palette_action(a, window, cx),
        }
    }

    fn run_palette_action(&mut self, a: PaletteAction, window: &mut Window, cx: &mut Context<Self>) {
        match a {
            PaletteAction::NewChat => self.open_home(None, cx),
            PaletteAction::FullForm => self.open_new_room(window, cx),
            PaletteAction::LatestChange => self.toggle_latest_change(cx),
            PaletteAction::RoomInfo => self.toggle_room_info(cx),
            PaletteAction::RenameRoom => {
                if let Some(id) = self.current_room_id().map(str::to_string) {
                    self.pending_focus = false;
                    self.start_rename_room(RenameTarget::Header(id), window, cx);
                }
            }
            PaletteAction::OpenFolder => self.open_room_folder(cx),
            PaletteAction::StopRoom => self.stop_room(cx),
            PaletteAction::Terminal => {
                self.pending_focus = false;
                self.toggle_terminal(window, cx);
            }
            PaletteAction::Sidebar => self.toggle_sidebar(cx),
            PaletteAction::SwitchTheme => {
                let next = theme::kind().next();
                self.set_theme(next, cx);
            }
            PaletteAction::Quota => self.toggle_quota_card(cx),
            PaletteAction::Settings => self.open_settings_tab(SettingsTab::General, window, cx),
            PaletteAction::Shortcuts => self.shortcuts_open = true,
        }
        cx.notify();
    }

    pub(crate) fn render_palette(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.palette_open {
            return None;
        }
        let l = self.lang;
        let items = self.palette_items(cx);
        let sel = self.search_sel.min(items.len().saturating_sub(1));
        let mut list = div()
            .id("palette-list")
            .track_scroll(&self.palette_scroll)
            .max_h(px(400.))
            .overflow_y_scroll()
            .p(px(6.))
            .flex()
            .flex_col();
        let mut prev: Option<u8> = None;
        for (ix, item) in items.iter().enumerate() {
            let sec = section(item);
            if prev != Some(sec) {
                prev = Some(sec);
                let first = ix == 0;
                list = list.child(
                    div()
                        .flex_shrink_0()
                        .px(px(10.))
                        .pt(px(if first { 4. } else { 10. }))
                        .pb(px(4.))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().FAINT))
                        .child(match sec {
                            0 => l.t("群聊", "Chats"),
                            1 => l.t("操作", "Actions"),
                            2 => l.t("消息", "Messages"),
                            _ => l.t("已归档", "Archived"),
                        }),
                );
            }
            let on = ix == sel;
            let run = item.clone();
            let row = div()
                .id(("palette", ix))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(10.))
                .min_h(px(36.))
                .px(px(10.))
                .rounded(px(theme::p().R_CONTROL + 2.))
                .cursor_pointer()
                .when(on, |d| d.bg(c(theme::p().SELECTED)))
                .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                .on_click(cx.listener(move |wb, _, window, cx| wb.palette_run(run.clone(), window, cx)));
            let row = match item {
                PaletteItem::Action(a) => {
                    let (ic, zh, en, keys) = a.spec();
                    row.child(icon(ic, 15., theme::p().ICON))
                        .child(div().flex_1().child(l.t(zh, en)))
                        .when(!keys.is_empty(), |d| d.child(kbd(keys)))
                }
                PaletteItem::Room { title, project, archived, .. } => row
                    .child(icon(if *archived { "archive" } else { "message" }, 15., theme::p().ICON))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(title.clone()))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(180.))
                            .truncate()
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().FAINT))
                            .child(project.clone()),
                    ),
                PaletteItem::Hit(hix) => {
                    let Some(h) = self.search_hits.get(*hix) else { continue };
                    let who = match h.sender {
                        RoomSender::User => l.t("你", "You"),
                        RoomSender::System => l.t("系统", "System"),
                        RoomSender::Vendor(v) => format::member_name(v),
                    };
                    row.py(px(6.)).child(icon("search", 15., theme::p().ICON)).child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .child(div().truncate().child(h.snippet.clone()))
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().FAINT))
                                    .child(format!("{} · {who}", h.room_title)),
                            ),
                    )
                }
            };
            // The first screenful cascades in when the palette opens; filtering later keeps still.
            list = list.child(motion::enter(row, ("palette-in", ix), ix.min(9), 12.));
        }
        if items.is_empty() {
            list = list.child(
                div()
                    .px(px(10.))
                    .py(px(16.))
                    .text_color(c(theme::p().MUTED))
                    .child(l.t("没有找到。换个词试试。", "Nothing found. Try another word.")),
            );
        }
        let card = div()
            .id("palette-card")
            .occlude()
            .w(px(600.).min(window.viewport_size().width * 0.92))
            .flex()
            .flex_col()
            .rounded(px(theme::p().R_COMPOSER))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_xl()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .h(px(48.))
                    .px(px(16.))
                    .border_b_1()
                    .border_color(c(theme::p().BORDER))
                    .child(icon("search", 16., theme::p().ICON))
                    .child(div().flex_1().min_w(px(0.)).child(self.search.clone())),
            )
            .child(list);
        Some(
            overlay("palette-overlay")
                .on_click(cx.listener(|wb, _, _, cx| wb.close_palette(cx)))
                .items_start()
                .pt(relative(0.12))
                .child(Morph::new("palette-morph", Source::Centre, bare(card)).radius(theme::p().R_COMPOSER))
                .into_any_element(),
        )
    }

    pub(crate) fn render_shortcuts(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.shortcuts_open {
            return None;
        }
        let l = self.lang;
        let group = |title: &'static str, rows: &[(&'static str, &'static str)]| {
            let mut col = div().flex_1().min_w(px(230.)).flex().flex_col().gap(px(2.)).child(
                div().pb(px(4.)).font_weight(FontWeight::SEMIBOLD).child(title),
            );
            for (keys, what) in rows {
                col = col.child(
                    div()
                        .flex()
                        .items_center()
                        .h(px(28.))
                        .text_color(c(theme::p().TEXT_2))
                        .child(div().flex_1().child(*what))
                        .child(kbd(keys)),
                );
            }
            col
        };
        let card = div()
            .id("shortcuts-card")
            .occlude()
            .w(px(600.))
            .max_w(relative(0.92))
            .p(px(22.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .rounded(px(theme::p().R_COMPOSER))
            .bg(c(theme::p().CARD_BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_xl()
            .child(
                div()
                    .font_family(super::fonts::display())
                    .text_size(px(16.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(l.t("快捷键", "Keyboard shortcuts")),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(32.))
                    .child(group(
                        l.t("导航", "Navigate"),
                        &[
                            ("Ctrl N", l.t("新群聊", "New chat")),
                            ("Ctrl Shift N", l.t("新群聊（完整设置）", "New chat, full setup")),
                            ("Ctrl K", l.t("搜索与命令", "Search & commands")),
                            ("Ctrl B", l.t("侧边栏", "Sidebar")),
                            ("Ctrl D", l.t("最新改动", "Latest change")),
                            ("Ctrl `", l.t("终端", "Terminal")),
                            ("Ctrl ,", l.t("设置", "Settings")),
                            ("Ctrl /", l.t("这张表", "This sheet")),
                        ],
                    ))
                    .child(group(
                        l.t("对话", "Chat"),
                        &[
                            ("Enter", l.t("发送", "Send")),
                            ("Shift Enter", l.t("换行", "New line")),
                            ("@", l.t("提及成员或文件", "Mention member or file")),
                            ("/", l.t("技能与命令", "Skills & commands")),
                            ("↑ / ↓", l.t("翻看发过的话", "Earlier prompts")),
                            ("Ctrl .", l.t("停止全部回复", "Stop all replies")),
                            ("Esc Esc", l.t("停止回复", "Stop replies")),
                            ("PgUp / PgDn", l.t("翻页", "Scroll a page")),
                        ],
                    )),
            );
        Some(
            overlay("shortcuts-overlay")
                .on_click(cx.listener(|wb, _, _, cx| {
                    wb.shortcuts_open = false;
                    wb.pending_focus = true;
                    cx.notify();
                }))
                .items_center()
                .child(motion::enter(card, "shortcuts-in", 0, 20.))
                .into_any_element(),
        )
    }
}

fn overlay(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .bg(theme::shade(0.14))
        .flex()
        .justify_center()
}

fn section(item: &PaletteItem) -> u8 {
    match item {
        PaletteItem::Room { archived: false, .. } => 0,
        PaletteItem::Action(_) => 1,
        PaletteItem::Hit(_) => 2,
        PaletteItem::Room { archived: true, .. } => 3,
    }
}

/// Child index of item `sel` inside the list, counting the section headings before it.
fn palette_child_index(items: &[PaletteItem], sel: usize) -> usize {
    let mut headings = 0;
    let mut prev = None;
    for item in items.iter().take(sel + 1) {
        let sec = section(item);
        if prev != Some(sec) {
            prev = Some(sec);
            headings += 1;
        }
    }
    sel + headings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(archived: bool) -> PaletteItem {
        PaletteItem::Room { id: "r".into(), title: "t".into(), project: String::new(), archived }
    }

    #[test]
    fn child_index_counts_section_headings() {
        let items = vec![
            room(false),
            room(false),
            PaletteItem::Action(PaletteAction::NewChat),
            PaletteItem::Hit(0),
            room(true),
        ];
        let got: Vec<usize> = (0..items.len()).map(|i| palette_child_index(&items, i)).collect();
        assert_eq!(got, vec![1, 2, 4, 6, 8]);
    }

    #[test]
    fn actions_match_in_either_language() {
        assert!(PaletteAction::Terminal.matches("终端"));
        assert!(PaletteAction::Terminal.matches("term"));
        assert!(!PaletteAction::Terminal.matches("设置"));
    }
}
