//! First launch: what Parley is, the terms, how it is used, and whether the three CLIs are ready.
//! Settings opens the same pages again for reading.

use gpui::{div, prelude::*, px, AnyElement, Context, Div, FontWeight, Window};
use parley_core::Vendor;

use super::chat::small_btn;
use super::components::{brand, button, glyph, icon, icon_button, kbd, segment, segmented, BtnKind};
use super::format;
use super::i18n::Lang;
use super::motion;
use super::theme::{self, c};
use super::titlebar::{drag_region, BAR_H, CONTROLS_W};
use super::{
    CloseOverlay, FocusSearch, NewRoom, NewRoomForm, ShowSettings, ShowShortcuts, ToggleLatestChange, ToggleSidebar,
    ToggleTerminal, Workbench,
};

/// Raise it when the terms change, and everyone sees the tour's terms page again.
pub(crate) const TERMS_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Page {
    Hello,
    Terms,
    Basics,
    Ready,
}

impl Page {
    const ALL: [Page; 4] = [Page::Hello, Page::Terms, Page::Basics, Page::Ready];

    fn step(self, by: isize) -> Option<Page> {
        let at = Self::ALL.iter().position(|p| *p == self)? as isize + by;
        usize::try_from(at).ok().and_then(|at| Self::ALL.get(at).copied())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Welcome {
    pub page: Page,
    /// Opened from Settings: can be closed anywhere.
    pub reread: bool,
}

/// (icon, heading, text)
type Term = (&'static str, &'static str, &'static str);

fn terms(l: Lang) -> [Term; 6] {
    let t = |ic, zh: (&'static str, &'static str), en: (&'static str, &'static str)| (ic, l.t(zh.0, en.0), l.t(zh.1, en.1));
    [
        t(
            "message",
            ("独立的开源软件", "Parley 和 Anthropic、OpenAI、Google 没有隶属或合作关系，名称和标志归各家所有。"),
            ("Independent and open source", "Parley is not affiliated with Anthropic, OpenAI or Google. Names and logos belong to them."),
        ),
        t(
            "user",
            ("用的是你自己的账号", "Parley 调用你电脑上的官方命令行。额度、费用和各家的使用条款由你自己负责；几家一起聊会用得更快。"),
            ("It runs on your accounts", "Parley drives the official CLIs on your computer. Quota, cost and each vendor's terms are yours to mind; several of them talking use quota faster."),
        ),
        t(
            "shield",
            ("AI 会改文件、跑命令", "默认不逐条询问。重要的项目请先提交或备份，也可以在设置里收紧权限。"),
            ("The AIs edit files and run commands", "By default they do not ask each time. Commit or back up what matters first; Settings has stricter modes."),
        ),
        t(
            "alert",
            ("回答可能是错的", "合并代码、照着操作之前，请自己看一遍。"),
            ("Answers can be wrong", "Check them yourself before you merge code or act on them."),
        ),
        t(
            "lock",
            ("聊天记录存在你的电脑上", "发给某一家的内容（包括它读到的文件）会送到那家的服务器，怎么处理由那家的隐私条款决定。"),
            ("Your chats stay on this computer", "What you send to an AI, including files it reads, goes to that vendor's servers under its privacy terms."),
        ),
        t(
            "file",
            ("按现状提供，不作担保", "Parley 用 MIT 许可证发布。使用中造成的数据丢失、费用或其他损失，由使用者自己承担。"),
            ("Provided as is, without warranty", "Parley is released under the MIT licence. You bear any loss of data, cost or other damage from using it."),
        ),
    ]
}

/// One row of a page: comes in after the ones above it.
fn come_in(el: Div, page: Page, ix: usize) -> impl IntoElement {
    motion::enter(el, ("welcome-in", page as usize * 32 + ix), ix, 16.)
}

fn title(text: &'static str) -> Div {
    div().font_family(super::fonts::display()).text_size(px(28.)).line_height(px(40.)).font_weight(FontWeight::SEMIBOLD).child(text)
}

fn lead(text: &'static str) -> Div {
    div().text_size(px(15.)).line_height(px(26.)).text_color(c(theme::p().MUTED)).child(text)
}

impl Workbench {
    pub(crate) fn open_welcome(&mut self, page: Page, cx: &mut Context<Self>) {
        self.clear_transient_popovers();
        self.welcome = Some(Welcome { page, reread: true });
        cx.notify();
    }

    fn close_welcome(&mut self, cx: &mut Context<Self>) {
        self.welcome = None;
        self.pending_focus = true;
        if self.prefs.terms_seen != TERMS_VERSION {
            self.prefs.terms_seen = TERMS_VERSION;
            self.save_prefs_async(cx);
        }
        cx.notify();
    }

    fn turn_welcome(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(w) = self.welcome.as_mut() else { return };
        match w.page.step(by) {
            Some(page) => w.page = page,
            None if by > 0 => return self.close_welcome(cx),
            None => {}
        }
        cx.notify();
    }

    pub(crate) fn render_welcome(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let Welcome { page, reread } = self.welcome?;
        // Typing must not land in the chat behind.
        if !self.welcome_focus.contains_focused(window, cx) {
            window.focus(&self.welcome_focus, cx);
        }
        let l = self.lang;
        let body = match page {
            Page::Hello => self.welcome_hello(cx),
            Page::Terms => self.welcome_terms(),
            Page::Basics => self.welcome_basics(),
            Page::Ready => self.welcome_ready(cx),
        };
        let next = match page {
            Page::Hello => l.t("开始", "Start"),
            Page::Terms if !reread => l.t("我知道了，继续", "I understand, continue"),
            Page::Ready if reread => l.t("完成", "Done"),
            Page::Ready => l.t("开始用 Parley", "Start using Parley"),
            _ => l.t("下一步", "Next"),
        };
        let dots = Page::ALL.map(|p| {
            let on = p == page;
            div()
                .h(px(6.))
                .w(px(if on { 20. } else { 6. }))
                .rounded_full()
                .bg(c(if on { theme::p().INK } else { theme::p().BORDER_CONTROL }))
        });
        let nav = div()
            .w_full()
            .max_w(px(640.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(24.))
            .child(div().flex().flex_1().gap(px(6.)).children(dots))
            .when(page != Page::Hello, |d| {
                d.child(
                    button("welcome-back", l.t("上一步", "Back"), BtnKind::Secondary)
                        .on_click(cx.listener(|wb, _, _, cx| wb.turn_welcome(-1, cx))),
                )
            })
            .child(button("welcome-next", next, BtnKind::Primary).on_click(cx.listener(|wb, _, _, cx| wb.turn_welcome(1, cx))));
        Some(
            div()
                .id("welcome")
                .track_focus(&self.welcome_focus)
                .occlude()
                .absolute()
                .inset_0()
                .bg(c(theme::p().BG))
                .flex()
                .flex_col()
                .items_center()
                // The chat's shortcuts rest while the tour covers it.
                .on_action(|_: &NewRoom, _, _| {})
                .on_action(|_: &NewRoomForm, _, _| {})
                .on_action(|_: &FocusSearch, _, _| {})
                .on_action(|_: &ShowSettings, _, _| {})
                .on_action(|_: &ShowShortcuts, _, _| {})
                .on_action(|_: &ToggleSidebar, _, _| {})
                .on_action(|_: &ToggleTerminal, _, _| {})
                .on_action(|_: &ToggleLatestChange, _, _| {})
                .on_action(cx.listener(move |wb, _: &CloseOverlay, _, cx| {
                    if reread {
                        wb.close_welcome(cx);
                    }
                }))
                .child(
                    div().w_full().h(px(BAR_H)).flex_none().flex().items_center().pl(px(14.)).pr(px(CONTROLS_W + 8.)).when(reread, |d| {
                        d.child(icon_button("welcome-close", "x", false).on_click(cx.listener(|wb, _, _, cx| wb.close_welcome(cx))))
                    })
                    .child(drag_region()),
                )
                .child(
                    div()
                        .id(("welcome-page", page as usize))
                        .w_full()
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .px(px(32.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(div().w_full().max_w(px(640.)).my_auto().py(px(12.)).flex().flex_col().child(body)),
                )
                .child(div().w_full().flex_none().px(px(32.)).flex().justify_center().child(nav))
                .into_any_element(),
        )
    }

    fn welcome_hello(&self, cx: &mut Context<Self>) -> Div {
        let l = self.lang;
        let page = Page::Hello;
        let marks = Vendor::ALL.map(|v| {
            div().size(px(56.)).rounded_full().bg(c(theme::p().BUBBLE)).flex().items_center().justify_center().child(brand(v, 28.))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(20.))
            .child(
                div()
                    .flex()
                    .gap(px(12.))
                    .children(marks.into_iter().enumerate().map(|(ix, m)| come_in(m, page, ix))),
            )
            .child(come_in(title(l.t("让三家 AI 在一个群里帮你干活", "Three AIs, one group chat, your work")), page, 3))
            .child(come_in(
                lead(l.t(
                    "Claude、Codex、Antigravity 一起讨论，分头写代码，互相检查。你来提要求，最后由你拍板。",
                    "Claude, Codex and Antigravity discuss, split up the coding and check each other. You set the task and have the last word.",
                )),
                page,
                4,
            ))
            .child(come_in(
                div().flex().pt(px(8.)).child(
                    segmented()
                        .child(segment("welcome-zh", "中文", l == Lang::Zh).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::Zh, cx))))
                        .child(segment("welcome-en", "English", l == Lang::En).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::En, cx)))),
                ),
                page,
                5,
            ))
    }

    fn welcome_terms(&self) -> Div {
        let l = self.lang;
        let page = Page::Terms;
        let rows = terms(l).into_iter().enumerate().map(|(ix, (ic, head, text))| {
            come_in(
                div()
                    .flex()
                    .gap(px(14.))
                    .child(div().pt(px(3.)).child(icon(ic, 17., theme::p().ICON)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(div().text_size(px(14.5)).font_weight(FontWeight::MEDIUM).child(head))
                            .child(div().line_height(px(22.)).text_color(c(theme::p().MUTED)).child(text)),
                    ),
                page,
                ix + 1,
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .child(come_in(title(l.t("免责声明", "Before you start")).mb(px(4.)), page, 0))
            .children(rows)
    }

    fn welcome_basics(&self) -> Div {
        let l = self.lang;
        let page = Page::Basics;
        let bubble = |text: &'static str| div().px(px(12.)).py(px(6.)).rounded(px(14.)).text_size(px(13.)).child(text);
        let reply = |v: Vendor, text: &'static str| {
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(brand(v, 14.))
                .child(bubble(text).bg(c(theme::p().BUBBLE)).rounded_tl(px(4.)))
        };
        let ask = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(div().flex().justify_end().child(
                bubble(l.t("@Claude @Codex 看看这个报错", "@Claude @Codex look at this error")).bg(c(theme::p().INK)).text_color(c(0xFFFFFF)).rounded_br(px(4.)),
            ))
            .child(reply(Vendor::Claude, l.t("是超时没有重试", "The timeout is never retried")))
            .child(reply(Vendor::Codex, l.t("我补个测试", "I'll add a test")));
        let merge = div()
            .p(px(12.))
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(theme::p().BORDER))
            .flex()
            .items_center()
            .gap(px(8.))
            .text_size(px(13.))
            .child(icon("git-branch", 14., theme::p().ICON))
            .child(div().font_weight(FontWeight::MEDIUM).child(l.t("代码改动", "Changes")))
            .child(div().text_color(c(theme::p().GREEN_INK)).child("+74"))
            .child(div().flex_1().text_color(c(theme::p().RED_INK)).child("−6"))
            .child(
                div().px(px(11.)).py(px(4.)).rounded_full().bg(c(theme::p().INK)).text_color(c(0xFFFFFF)).text_size(px(12.)).child(l.t("预览并合并", "Preview & merge")),
            );
        let find = div().flex().items_center().gap(px(10.)).text_color(c(theme::p().MUTED)).child(kbd("Ctrl K")).child(l.t("搜索、额度、设置", "Search, quota, settings"));
        let row = |ix: usize, head: &'static str, text: &'static str, demo: Div| {
            come_in(
                div()
                    .flex()
                    .items_center()
                    .gap(px(32.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(head))
                            .child(div().line_height(px(22.)).text_color(c(theme::p().MUTED)).child(text)),
                    )
                    .child(demo.w(px(300.)).flex_none()),
                page,
                ix,
            )
        };
        div()
            .flex()
            .flex_col()
            .gap(px(36.))
            .child(come_in(title(l.t("三件事就会用了", "Three things to know")), page, 0))
            .child(row(
                1,
                l.t("@ 谁，谁就回", "@ the ones you want"),
                l.t("不 @ 就由群里的成员一起回。谁参加、用什么模型，在输入框下面改。", "Without @, the members of the chat all answer. Members and models are set below the input."),
                ask,
            ))
            .child(row(
                2,
                l.t("改动先看，再合并", "Look first, then merge"),
                l.t("绑定 Git 项目后，它们默认在自己的分支上改，你点合并才进你的代码。", "In a Git project they work on branches of their own by default; nothing reaches your code until you merge."),
                merge,
            ))
            .child(row(
                3,
                l.t("找不到就按 Ctrl+K", "Lost? Press Ctrl+K"),
                l.t("左下角的小圈是三家剩余的额度，点开看细节。", "The rings at the bottom left show the quota left; click them for details."),
                find,
            ))
    }

    fn welcome_ready(&self, cx: &mut Context<Self>) -> Div {
        let l = self.lang;
        let page = Page::Ready;
        let report = self.doctor.ready();
        let rows = Vendor::ALL.into_iter().enumerate().map(|(ix, v)| {
            let d = report.and_then(|r| r.vendors.get(v.as_str()));
            let (mark, state) = match d {
                None => (None, l.t("检测中…", "Checking…")),
                Some(d) if !d.available => (Some("failed"), l.t("没找到，需要先安装它的命令行", "Not found; install its CLI first")),
                Some(d) if d.auth_initialized == Some(false) => (Some("review"), l.t("还没登录", "Not signed in")),
                Some(_) => (Some("ok"), l.t("可以用了", "Ready")),
            };
            come_in(
                div()
                    .h(px(40.))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(brand(v, 20.))
                    .child(div().w(px(120.)).font_weight(FontWeight::MEDIUM).child(format::vendor_name(v)))
                    .when_some(mark, |d, m| d.child(glyph(m, 14.)))
                    .child(div().flex_1().text_color(c(theme::p().MUTED)).child(state))
                    .when(mark == Some("review"), |d| {
                        d.child(
                            small_btn(("welcome-login", v as usize), false)
                                .on_click(cx.listener(move |wb, _, window, cx| {
                                    wb.close_welcome(cx);
                                    wb.open_vendor_login(v, window, cx);
                                }))
                                .child(l.t("登录", "Sign in")),
                        )
                    }),
                page,
                ix + 2,
            )
        });
        div()
            .flex()
            .flex_col()
            .child(come_in(title(l.t("看看三家准备好没有", "Are the three ready?")), page, 0))
            .child(come_in(
                lead(l.t("有一家能用就可以开始，其余的以后再装。", "One is enough to begin; add the others later.")).mb(px(14.)),
                page,
                1,
            ))
            .children(rows)
            .child(come_in(
                div().flex().child(
                    small_btn("welcome-recheck", true)
                        .ml(px(-8.))
                        .on_click(cx.listener(|wb, _, _, cx| wb.load_doctor(cx)))
                        .child(icon("refresh", 12., theme::p().ICON))
                        .child(l.t("重新检测", "Check again")),
                ),
                page,
                5,
            ))
            .child(come_in(
                div()
                    .mt(px(26.))
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(l.t("网络代理", "Network proxy")))
                    .child(self.render_proxy_block(cx)),
                page,
                6,
            ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tour_runs_from_hello_to_ready() {
        assert_eq!(Page::Hello.step(-1), None);
        assert_eq!(Page::Hello.step(1), Some(Page::Terms));
        assert_eq!(Page::Ready.step(1), None);
        assert_eq!(Page::Ready.step(-1), Some(Page::Basics));
    }

    #[test]
    fn terms_are_worded_in_both_languages() {
        for (zh, en) in terms(Lang::Zh).iter().zip(terms(Lang::En)) {
            assert_eq!(zh.0, en.0);
            assert!(zh.1 != en.1 && zh.2 != en.2);
        }
    }
}
