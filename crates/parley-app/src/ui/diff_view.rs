//! Structured diff inside the diff drawer: file list on the left, hunks with old/new line
//! numbers on the right. The same view shows a held `blocked.patch`.

use gpui::{div, prelude::*, px, Context, FontWeight};
use parley_core::{DiffLineKind, StructuredDiff};

use super::components::grow;
use super::i18n::Lang;
use super::theme::{self, c};
use super::Workbench;

fn file_state(status: &str, l: Lang) -> (&'static str, u32) {
    match status.to_ascii_lowercase().as_str() {
        "a" | "added" | "new" => (l.t("新增", "added"), theme::p().GREEN_INK),
        "d" | "deleted" => (l.t("删除", "deleted"), theme::p().RED_INK),
        s if s.starts_with('r') => (l.t("重命名", "renamed"), theme::p().BLUE_INK),
        _ => (l.t("修改", "modified"), theme::p().MUTED),
    }
}

impl Workbench {
    pub(crate) fn render_diff_body(&mut self, diff: &StructuredDiff, file_ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        if diff.files.is_empty() {
            return div()
                .flex_1()
                .p(px(20.))
                .text_color(c(theme::p().MUTED))
                .child(l.t("这次没有文件改动。", "No file changes."))
                .into_any_element();
        }
        let sel = file_ix.min(diff.files.len() - 1);

        let mut files = div()
            .id("diff-files")
            .w(px(220.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(c(theme::p().BORDER))
            .p(px(6.))
            .flex()
            .flex_col()
            .gap(px(1.));
        if diff.truncated {
            files = files.child(div().px(px(8.)).py(px(4.)).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().AMBER_INK)).child(l.t("改动太长，已截断", "Long diff, truncated")));
        }
        for (ix, f) in diff.files.iter().enumerate() {
            let on = ix == sel;
            let name = f.path.rsplit(['/', '\\']).next().unwrap_or(&f.path).to_string();
            let dir = f.path.strip_suffix(&name).unwrap_or("").trim_end_matches(['/', '\\']).to_string();
            let (state, state_color) = file_state(&f.status, l);
            files = files.child(
                div()
                    .id(("diff-file", ix))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(theme::p().R_CONTROL))
                    .cursor_pointer()
                    .when(on, |d| d.bg(c(theme::p().SELECTED)))
                    .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(d) = wb.drawer.as_mut() {
                            d.file = ix;
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .child(grow().truncate().when(on, |d| d.font_weight(FontWeight::MEDIUM)).child(name))
                            .child(div().flex_none().text_color(c(theme::p().DIFF_ADD_FG)).child(format!("+{}", f.additions)))
                            .child(div().flex_none().text_color(c(theme::p().DIFF_DEL_FG)).child(format!("−{}", f.deletions))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme::p().TEXT_XS))
                            .child(div().flex_none().text_color(c(state_color)).child(state))
                            .child(grow().truncate().font_family(theme::p().FONT_MONO).text_color(c(theme::p().FAINT)).child(dir)),
                    ),
            );
        }

        let file = &diff.files[sel];
        let mut body = div().flex().flex_col().min_w_full().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)).line_height(px(20.));
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(14.))
                .py(px(8.))
                .bg(c(theme::p().SUBTLE))
                .border_b_1()
                .border_color(c(theme::p().BORDER))
                .text_color(c(theme::p().TEXT_2))
                .child(grow().truncate().child(if file.old_path.is_empty() || file.old_path == file.path {
                    file.path.clone()
                } else {
                    format!("{} → {}", file.old_path, file.path)
                }))
                .child(div().flex_none().text_color(c(theme::p().DIFF_ADD_FG)).child(format!("+{}", file.additions)))
                .child(div().flex_none().text_color(c(theme::p().DIFF_DEL_FG)).child(format!("−{}", file.deletions))),
        );
        if file.is_binary {
            body = body.child(div().p(px(14.)).font_family(theme::p().FONT_UI).text_color(c(theme::p().MUTED)).child(l.t("二进制文件，不显示内容。", "Binary file; contents not shown.")));
        }
        for hunk in &file.hunks {
            body = body.child(div().pl(px(100.)).pr(px(14.)).py(px(2.)).bg(c(theme::p().DIFF_HUNK_BG)).text_color(c(theme::p().FAINT)).whitespace_nowrap().child(hunk.header.clone()));
            for line in &hunk.lines {
                let (bg, fg, sign) = match line.kind {
                    DiffLineKind::Add => (Some(theme::p().DIFF_ADD_BG), theme::p().DIFF_ADD_FG, "+"),
                    DiffLineKind::Del => (Some(theme::p().DIFF_DEL_BG), theme::p().DIFF_DEL_FG, "−"),
                    DiffLineKind::Meta => (None, theme::p().FAINT, " "),
                    DiffLineKind::Ctx => (None, theme::p().TEXT_2, " "),
                };
                let num = |n: Option<usize>| {
                    div()
                        .w(px(42.))
                        .flex_none()
                        .pr(px(10.))
                        .flex()
                        .justify_end()
                        .text_color(c(theme::p().DISABLED))
                        .child(n.map(|n| n.to_string()).unwrap_or_default())
                };
                body = body.child(
                    div()
                        .flex()
                        .when_some(bg, |d, bg| d.bg(c(bg)))
                        .text_color(c(fg))
                        .child(num(line.old_no))
                        .child(num(line.new_no))
                        .child(div().w(px(16.)).flex_none().child(sign))
                        .child(div().flex_none().pr(px(14.)).whitespace_nowrap().child(line.text.clone())),
                );
            }
        }
        if file.truncated {
            body = body.child(div().p(px(14.)).font_family(theme::p().FONT_UI).text_color(c(theme::p().MUTED)).child(l.t("这个文件的改动太长，后面已截断。", "This file's diff is long and was truncated.")));
        }

        div()
            .flex_1()
            .min_w(px(0.))
            .flex()
            .child(files)
            .child(div().id("diff-body").flex_1().min_w(px(0.)).h_full().overflow_scroll().child(body))
            .into_any_element()
    }
}
