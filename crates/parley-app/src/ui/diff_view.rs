//! Structured diff inside the diff drawer: file list on the left, hunks with old/new line
//! numbers on the right. The same view shows a held `blocked.patch`.

use std::cell::RefCell;
use std::time::Duration;

use gpui::{div, point, prelude::*, px, ClipboardItem, Context, FontWeight};
use parley_core::{DiffFile, DiffLineKind, StructuredDiff};

use super::components::{grow, icon, tip};
use super::i18n::Lang;
use super::theme::{self, c};
use super::{Load, Workbench};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffCopyKind {
    Path,
    Diff,
}

struct DiffCopyFlash {
    active: Option<(DiffCopyKind, usize)>,
    seq: u64,
}

thread_local! {
    static DIFF_COPY_FLASH: RefCell<DiffCopyFlash> = const {
        RefCell::new(DiffCopyFlash { active: None, seq: 0 })
    };
}

fn file_state(status: &str, l: Lang) -> (&'static str, u32) {
    match status.to_ascii_lowercase().as_str() {
        "a" | "added" | "new" => (l.t("新增", "added"), theme::p().GREEN_INK),
        "d" | "deleted" => (l.t("删除", "deleted"), theme::p().RED_INK),
        s if s.starts_with('r') => (l.t("重命名", "renamed"), theme::p().BLUE_INK),
        _ => (l.t("修改", "modified"), theme::p().MUTED),
    }
}

fn normalize_diff_path(raw: &str) -> String {
    let trimmed = raw.trim().replace('\\', "/");
    trimmed.trim_start_matches("./").to_string()
}

fn find_file_index(files: &[DiffFile], target: &str) -> Option<usize> {
    let needle = normalize_diff_path(target);
    if needle.is_empty() {
        return None;
    }
    if let Some(ix) = files.iter().position(|f| {
        normalize_diff_path(&f.path) == needle
            || (!f.old_path.is_empty() && normalize_diff_path(&f.old_path) == needle)
    }) {
        return Some(ix);
    }
    // Fallback: case-insensitive match on Windows paths.
    let lower = needle.to_ascii_lowercase();
    if let Some(ix) = files.iter().position(|f| {
        normalize_diff_path(&f.path).to_ascii_lowercase() == lower
            || (!f.old_path.is_empty()
                && normalize_diff_path(&f.old_path).to_ascii_lowercase() == lower)
    }) {
        return Some(ix);
    }
    // Last fallback: unique suffix match (e.g. `main.rs` matching `src/main.rs`).
    let suffix = format!("/{lower}");
    files
        .iter()
        .position(|f| normalize_diff_path(&f.path).to_ascii_lowercase().ends_with(&suffix))
}

fn format_file_diff(file: &DiffFile) -> String {
    let mut out = String::new();
    let old = if file.old_path.is_empty() {
        &file.path
    } else {
        &file.old_path
    };
    out.push_str(&format!("--- a/{old}\n+++ b/{}\n", file.path));
    for hunk in &file.hunks {
        out.push_str(&hunk.header);
        out.push('\n');
        for line in &hunk.lines {
            let prefix = match line.kind {
                DiffLineKind::Add => "+",
                DiffLineKind::Del => "-",
                DiffLineKind::Ctx => " ",
                DiffLineKind::Meta => "",
            };
            out.push_str(prefix);
            out.push_str(&line.text);
            out.push('\n');
        }
    }
    out
}

fn flash_diff_copy(kind: DiffCopyKind, file_ix: usize, cx: &mut Context<Workbench>) {
    let seq = DIFF_COPY_FLASH.with(|s| {
        let mut st = s.borrow_mut();
        st.seq = st.seq.wrapping_add(1);
        st.active = Some((kind, file_ix));
        st.seq
    });
    cx.notify();
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(Duration::from_millis(1500)).await;
        let _ = this.update(cx, |_, cx| {
            let cleared = DIFF_COPY_FLASH.with(|s| {
                let mut st = s.borrow_mut();
                if st.seq == seq {
                    st.active = None;
                    true
                } else {
                    false
                }
            });
            if cleared {
                cx.notify();
            }
        });
    })
    .detach();
}

impl Workbench {
    /// Select a file in the open diff drawer by path (or queue it while the diff is still loading)
    /// and reset the diff body scroll position to the top.
    pub fn select_file_by_path(&mut self, path: &str) {
        let Some(d) = self.drawer.as_mut() else {
            return;
        };
        match &d.diff {
            Load::Ready(diff) => {
                if let Some(ix) = find_file_index(&diff.files, path) {
                    d.file = ix;
                    d.pending_file_path = None;
                    d.scroll.set_offset(point(px(0.), px(0.)));
                }
            }
            Load::Loading => {
                d.pending_file_path = Some(path.to_string());
                d.scroll.set_offset(point(px(0.), px(0.)));
            }
            Load::Failed(_) => {}
        }
    }

    pub(crate) fn render_diff_body(
        &mut self,
        diff: &StructuredDiff,
        file_ix: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let l = self.lang;
        if diff.files.is_empty() {
            return div()
                .flex_1()
                .p(px(20.))
                .text_color(c(theme::p().MUTED))
                .child(l.t("这次没有文件改动。", "No file changes."))
                .into_any_element();
        }

        // Resolve any file selection requested while the diff was still loading.
        let mut active_ix = file_ix;
        if let Some(d) = self.drawer.as_mut() {
            if let Some(pending) = d.pending_file_path.take() {
                if let Some(ix) = find_file_index(&diff.files, &pending) {
                    d.file = ix;
                    active_ix = ix;
                    d.scroll.set_offset(point(px(0.), px(0.)));
                }
            }
        }
        let scroll_handle = self.drawer.as_ref().map(|d| d.scroll.clone());
        let sel = active_ix.min(diff.files.len() - 1);

        let mut files = div()
            .id("diff-files")
            .w(px(196.))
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
            files = files.child(
                div()
                    .px(px(8.))
                    .py(px(4.))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().AMBER_INK))
                    .child(l.t("改动太长，已截断", "Long diff, truncated")),
            );
        }
        for (ix, f) in diff.files.iter().enumerate() {
            let on = ix == sel;
            let name = f.path.rsplit(['/', '\\']).next().unwrap_or(&f.path).to_string();
            let dir = f
                .path
                .strip_suffix(&name)
                .unwrap_or("")
                .trim_end_matches(['/', '\\'])
                .to_string();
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
                            if d.file != ix {
                                d.file = ix;
                                d.scroll.set_offset(point(px(0.), px(0.)));
                            }
                            d.pending_file_path = None;
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(12.5))
                            .child(
                                grow()
                                    .truncate()
                                    .when(on, |d| d.font_weight(FontWeight::MEDIUM))
                                    .child(name),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(c(theme::p().DIFF_ADD_FG))
                                    .child(format!("+{}", f.additions)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(c(theme::p().DIFF_DEL_FG))
                                    .child(format!("−{}", f.deletions)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme::p().TEXT_XS))
                            .child(div().flex_none().text_color(c(state_color)).child(state))
                            .child(
                                grow()
                                    .truncate()
                                    .font_family(theme::p().FONT_MONO)
                                    .text_color(c(theme::p().FAINT))
                                    .child(dir),
                            ),
                    ),
            );
        }

        let file = &diff.files[sel];
        let path_copied =
            DIFF_COPY_FLASH.with(|s| s.borrow().active == Some((DiffCopyKind::Path, sel)));
        let diff_copied =
            DIFF_COPY_FLASH.with(|s| s.borrow().active == Some((DiffCopyKind::Diff, sel)));
        let copy_path_val = file.path.clone();
        let copy_diff_val = (!file.is_binary).then(|| format_file_diff(file));

        let mut header = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(14.))
            .py(px(7.))
            .bg(c(theme::p().SUBTLE))
            .border_b_1()
            .border_color(c(theme::p().BORDER))
            .text_color(c(theme::p().TEXT_2))
            .child(grow().truncate().child(
                if file.old_path.is_empty() || file.old_path == file.path {
                    file.path.clone()
                } else {
                    format!("{} → {}", file.old_path, file.path)
                },
            ))
            .child(
                div()
                    .flex_none()
                    .text_color(c(theme::p().DIFF_ADD_FG))
                    .child(format!("+{}", file.additions)),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(c(theme::p().DIFF_DEL_FG))
                    .child(format!("−{}", file.deletions)),
            )
            .child(
                div()
                    .id(("diff-copy-path", sel))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.))
                    .h(px(22.))
                    .px(px(7.))
                    .rounded(px(4.))
                    .font_family(super::fonts::ui())
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(if path_copied {
                        theme::p().GREEN_INK
                    } else {
                        theme::p().MUTED
                    }))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                    .tooltip(tip(l.t("复制文件路径", "Copy file path")))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_path_val.clone()));
                        flash_diff_copy(DiffCopyKind::Path, sel, cx);
                    }))
                    .child(icon(
                        if path_copied { "check" } else { "copy" },
                        12.,
                        if path_copied {
                            theme::p().GREEN_INK
                        } else {
                            theme::p().ICON
                        },
                    ))
                    .child(if path_copied {
                        l.t("已复制 ✓", "Copied ✓")
                    } else {
                        l.t("复制路径", "Copy path")
                    }),
            );

        if let Some(diff_text) = copy_diff_val {
            header = header.child(
                div()
                    .id(("diff-copy-body", sel))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(4.))
                    .h(px(22.))
                    .px(px(7.))
                    .rounded(px(4.))
                    .font_family(super::fonts::ui())
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(if diff_copied {
                        theme::p().GREEN_INK
                    } else {
                        theme::p().MUTED
                    }))
                    .cursor_pointer()
                    .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                    .tooltip(tip(l.t("复制此文件的统一 Diff", "Copy unified diff for this file")))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(diff_text.clone()));
                        flash_diff_copy(DiffCopyKind::Diff, sel, cx);
                    }))
                    .child(icon(
                        if diff_copied { "check" } else { "copy" },
                        12.,
                        if diff_copied {
                            theme::p().GREEN_INK
                        } else {
                            theme::p().ICON
                        },
                    ))
                    .child(if diff_copied {
                        l.t("已复制 ✓", "Copied ✓")
                    } else {
                        l.t("复制 Diff", "Copy diff")
                    }),
            );
        }

        let mut body = div()
            .flex()
            .flex_col()
            // As wide as the longest line, so long lines can be scrolled to.
            .flex_none()
            .min_w_full()
            .font_family(theme::p().FONT_MONO)
            .text_size(px(theme::p().TEXT_SM))
            .line_height(px(20.));

        if file.is_binary {
            body = body.child(
                div()
                    .p(px(14.))
                    .font_family(super::fonts::ui())
                    .text_color(c(theme::p().MUTED))
                    .child(l.t(
                        "二进制文件，不显示内容。",
                        "Binary file; contents not shown.",
                    )),
            );
        }
        for hunk in &file.hunks {
            body = body.child(
                div()
                    .pl(px(100.))
                    .pr(px(14.))
                    .py(px(2.))
                    .bg(c(theme::p().DIFF_HUNK_BG))
                    .text_color(c(theme::p().FAINT))
                    .whitespace_nowrap()
                    .child(hunk.header.clone()),
            );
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
                        .child(
                            div()
                                .flex_none()
                                .pr(px(14.))
                                .whitespace_nowrap()
                                .child(line.text.clone()),
                        ),
                );
            }
        }
        if file.truncated {
            body = body.child(
                div()
                    .p(px(14.))
                    .font_family(super::fonts::ui())
                    .text_color(c(theme::p().MUTED))
                    .child(l.t(
                        "这个文件的改动太长，后面已截断。",
                        "This file's diff is long and was truncated.",
                    )),
            );
        }

        let diff_pane = div()
            .id("diff-body")
            .size_full()
            .flex()
            .items_start()
            .overflow_scroll()
            .when_some(scroll_handle.clone(), |d, h| d.track_scroll(&h))
            .child(body);
        let diff_pane = div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .child(header.flex_none().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(diff_pane)
                    .when_some(scroll_handle, |d, h| d.children(super::scrollbar::scrollbars("diff", &h))),
            );

        div()
            .flex_1()
            .min_w(px(0.))
            .flex()
            .when(diff.files.len() > 1 || diff.truncated, |d| d.child(files))
            .child(diff_pane)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parley_core::{DiffHunk, DiffLine};

    fn sample_file(path: &str, old_path: &str) -> DiffFile {
        DiffFile {
            path: path.into(),
            old_path: old_path.into(),
            status: "M".into(),
            additions: 1,
            deletions: 1,
            is_binary: false,
            truncated: false,
            hunks: vec![DiffHunk {
                header: "@@ -1,2 +1,2 @@".into(),
                old_start: 1,
                old_lines: 2,
                new_start: 1,
                new_lines: 2,
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Del,
                        old_no: Some(1),
                        new_no: None,
                        text: "old".into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        old_no: None,
                        new_no: Some(1),
                        text: "new".into(),
                    },
                ],
            }],
        }
    }

    #[test]
    fn find_file_index_matches_normalized_old_and_suffix_paths() {
        let files = vec![
            sample_file("crates/parley-app/src/main.rs", ""),
            sample_file("crates/parley-app/src/desktop.rs", "crates/parley-app/src/tray.rs"),
        ];
        assert_eq!(find_file_index(&files, r".\crates\parley-app\src\main.rs"), Some(0));
        assert_eq!(find_file_index(&files, "crates/parley-app/src/tray.rs"), Some(1));
        assert_eq!(find_file_index(&files, "desktop.rs"), Some(1));
        assert_eq!(find_file_index(&files, "missing.rs"), None);
    }

    #[test]
    fn format_file_diff_produces_valid_unified_diff() {
        let file = sample_file("src/main.rs", "");
        let txt = format_file_diff(&file);
        assert!(txt.contains("--- a/src/main.rs\n+++ b/src/main.rs\n"));
        assert!(txt.contains("@@ -1,2 +1,2 @@\n-old\n+new\n"));
    }
}
