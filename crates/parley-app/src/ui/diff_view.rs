//! Structured diff: file list on the left, hunks with old/new line numbers on the right.
//! For a job stopped by the safety scan the same view shows `blocked.patch`.

use gpui::{div, prelude::*, px, Context, FontWeight};
use parley_core::{DiffLineKind, StructuredDiff};

use super::components::grow;
use super::i18n::Lang;
use super::theme::{self, c};
use super::{Load, Workbench};

fn file_state(status: &str, l: Lang) -> (&'static str, u32) {
    match status.to_ascii_lowercase().as_str() {
        "a" | "added" | "new" => (l.t("新增", "added"), theme::GREEN_INK),
        "d" | "deleted" => (l.t("删除", "deleted"), theme::RED_INK),
        s if s.starts_with('r') => (l.t("重命名", "renamed"), theme::BLUE_INK),
        _ => (l.t("修改", "modified"), theme::MUTED),
    }
}

impl Workbench {
    pub(crate) fn render_diff(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let frame = div().flex_1().min_h(px(0.)).flex().mt(px(12.)).rounded(px(theme::R_CARD)).border_1().border_color(c(theme::BORDER)).overflow_hidden();
        let diff: StructuredDiff = match &self.diff {
            Load::Ready(d) => d.clone(),
            Load::Failed(e) => return frame.child(div().p(px(14.)).text_color(c(theme::RED_INK)).child(e.clone())).into_any_element(),
            _ => return frame.child(div().p(px(14.)).text_color(c(theme::MUTED)).child(l.t("正在读取改动…", "Reading changes…"))).into_any_element(),
        };
        if diff.files.is_empty() {
            return frame
                .child(div().p(px(14.)).text_color(c(theme::MUTED)).child(l.t("这个分支相对起点分支还没有改动。", "No changes on this branch relative to its base yet.")))
                .into_any_element();
        }
        let sel = self.diff_file.min(diff.files.len() - 1);

        let mut files = div()
            .id("diff-files")
            .w(px(232.))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .bg(c(theme::SUBTLE))
            .border_r_1()
            .border_color(c(theme::BORDER))
            .p(px(6.))
            .flex()
            .flex_col()
            .gap(px(1.))
            .child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(theme::TEXT_SM))
                    .text_color(c(theme::MUTED))
                    .child(format!(
                        "{} {} · +{} −{}{}",
                        diff.total_files,
                        l.t("个文件", "files"),
                        diff.total_additions,
                        diff.total_deletions,
                        if diff.truncated { l.t(" · 太长已截断", " · truncated") } else { "" }
                    )),
            );
        for (ix, f) in diff.files.iter().enumerate() {
            let on = ix == sel;
            let name = f.path.rsplit(['/', '\\']).next().unwrap_or(&f.path).to_string();
            let dir = f.path.strip_suffix(&name).unwrap_or("").trim_end_matches('/').to_string();
            let (state, state_color) = file_state(&f.status, l);
            files = files.child(
                div()
                    .id(("diff-file", ix))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(theme::R_CONTROL))
                    .cursor_pointer()
                    .when(on, |d| d.bg(c(theme::NAV_SELECTED)))
                    .when(!on, |d| d.hover(|s| s.bg(c(theme::HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.diff_file = ix;
                        cx.notify();
                    }))
                    .child(div().flex().items_center().gap(px(6.)).child(grow().truncate().when(on, |d| d.font_weight(FontWeight::MEDIUM)).child(name)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme::TEXT_XS))
                            .child(div().text_color(c(state_color)).child(state))
                            .child(grow().truncate().text_color(c(theme::FAINT)).child(dir))
                            .child(div().text_color(c(theme::DIFF_ADD_FG)).child(format!("+{}", f.additions)))
                            .child(div().text_color(c(theme::DIFF_DEL_FG)).child(format!("−{}", f.deletions))),
                    ),
            );
        }

        let file = &diff.files[sel];
        let mut body = div().flex().flex_col().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM));
        body = body.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(14.))
                .py(px(9.))
                .border_b_1()
                .border_color(c(theme::BORDER))
                .font_family(theme::FONT_UI)
                .text_size(px(theme::TEXT_MD))
                .child(grow().truncate().font_weight(FontWeight::MEDIUM).child(if file.old_path.is_empty() || file.old_path == file.path {
                    file.path.clone()
                } else {
                    format!("{} → {}", file.old_path, file.path)
                }))
                .child(div().text_color(c(theme::DIFF_ADD_FG)).child(format!("+{}", file.additions)))
                .child(div().text_color(c(theme::DIFF_DEL_FG)).child(format!("−{}", file.deletions))),
        );
        if file.is_binary {
            body = body.child(div().p(px(14.)).font_family(theme::FONT_UI).text_color(c(theme::MUTED)).child(l.t("二进制文件，不显示内容。", "Binary file; contents not shown.")));
        }
        for hunk in &file.hunks {
            body = body.child(div().px(px(14.)).py(px(4.)).bg(c(theme::DIFF_HUNK_BG)).text_color(c(theme::FAINT)).child(hunk.header.clone()));
            for line in &hunk.lines {
                let (bg, fg, sign) = match line.kind {
                    DiffLineKind::Add => (Some(theme::DIFF_ADD_BG), theme::DIFF_ADD_FG, "+"),
                    DiffLineKind::Del => (Some(theme::DIFF_DEL_BG), theme::DIFF_DEL_FG, "−"),
                    DiffLineKind::Meta => (None, theme::FAINT, " "),
                    DiffLineKind::Ctx => (None, theme::TEXT_2, " "),
                };
                let num = |n: Option<usize>| {
                    div()
                        .w(px(48.))
                        .flex_none()
                        .pr(px(10.))
                        .flex()
                        .justify_end()
                        .text_color(c(theme::DISABLED))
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
                        .child(grow().pr(px(14.)).child(line.text.clone())),
                );
            }
        }
        if file.truncated {
            body = body.child(div().p(px(14.)).font_family(theme::FONT_UI).text_color(c(theme::MUTED)).child(l.t("这个文件的改动太长，后面已截断。", "This file's diff is long and was truncated.")));
        }

        frame
            .child(files)
            .child(div().id("diff-body").flex_1().min_w(px(0.)).h_full().overflow_y_scroll().child(body))
            .into_any_element()
    }
}
