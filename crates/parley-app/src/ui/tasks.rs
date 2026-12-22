//! Background-task cards and the result of the user's acceptance rules.

use std::io::{Read, Seek, SeekFrom};

use gpui::{div, prelude::*, px, AnyElement, Context, Div, FontWeight, SharedString, StyledText};
use parley_core::acceptance::{format_number, AcceptanceReport};
use parley_core::rooms::tasks::{RoomTaskInfo, TASK_FENCE};
use parley_core::Vendor;

use super::chat::{small_btn, small_solid};
use super::components::{brand, glyph, icon, own_scroll, tip, OwnWheel, Tone};
use super::format;
use super::i18n::Lang;
use super::selectable_text::{BlockKey, SelectableText, REPLY_BLOCKS};
use super::theme::{self, c};
use super::Workbench;

const LOG_TAIL_BYTES: u64 = 16 * 1024;
const MAX_RULES: usize = 12;

/// The reply without its `parley-task` request: the task has its own card. While the reply is
/// still being written, a request that has not been closed yet is hidden too.
pub(crate) fn strip_task_requests(md: &str, writing: bool) -> String {
    if !md.contains(TASK_FENCE) {
        return md.to_string();
    }
    let mut out: Vec<&str> = Vec::new();
    let mut lines = md.lines();
    while let Some(line) = lines.next() {
        let fence = line.trim();
        let ticks = fence.chars().take_while(|ch| *ch == '`').count();
        if ticks < 3 || !fence[ticks..].trim().eq_ignore_ascii_case(TASK_FENCE) {
            out.push(line);
            continue;
        }
        let rest = lines.clone();
        let closed = lines.by_ref().any(|l| {
            let l = l.trim();
            l.len() >= ticks && l.chars().all(|ch| ch == '`')
        });
        if !closed {
            if !writing {
                out.push(line);
                out.extend(rest);
            }
            break;
        }
    }
    out.join("\n").trim_end().to_string()
}

fn status_text(t: &RoomTaskInfo, l: Lang) -> (&'static str, u32, String) {
    let p = theme::p();
    let took = format::took(t.duration_sec, l);
    match t.status.as_str() {
        "queued" if !t.waiting_for.is_empty() => (
            "queued",
            p.AMBER_INK,
            match l {
                Lang::Zh => format!("排队等 {}", t.waiting_for),
                Lang::En => format!("Waiting for {}", t.waiting_for),
            },
        ),
        "queued" => ("queued", p.MUTED, l.t("准备中", "Starting").to_string()),
        "running" => ("running", p.BLUE_INK, format!("{} {}", l.t("正在跑", "Running"), format::elapsed_since(&t.started_at))),
        "done" => ("ok", p.GREEN_INK, format!("{} · {took}", l.t("跑完了", "Finished"))),
        "timeout" => (
            "failed",
            p.RED_INK,
            match l {
                Lang::Zh => format!("超过 {} 分钟，已停止", t.timeout_min),
                Lang::En => format!("Stopped after {} minutes", t.timeout_min),
            },
        ),
        "cancelled" => ("cancelled", p.MUTED, l.t("已停止", "Stopped").to_string()),
        "interrupted" => (
            "cancelled",
            p.AMBER_INK,
            l.t("Parley 关闭时停止了", "Stopped when Parley closed").to_string(),
        ),
        _ => (
            "failed",
            p.RED_INK,
            match (l, t.exit_code) {
                (Lang::Zh, Some(code)) => format!("出错了 · 退出码 {code}"),
                (Lang::En, Some(code)) => format!("Failed · exit {code}"),
                (_, None) => l.t("没能运行", "Could not run").to_string(),
            },
        ),
    }
}

/// The end of a log that may still be growing.
fn log_tail(path: &str) -> String {
    let read = || -> std::io::Result<String> {
        let mut f = std::fs::File::open(path)?;
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL_BYTES)))?;
        let mut bytes = Vec::new();
        f.take(LOG_TAIL_BYTES).read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        // The first line is probably cut.
        Ok(match text.split_once('\n') {
            Some((_, rest)) if len > LOG_TAIL_BYTES => rest.to_string(),
            _ => text,
        })
    };
    read().unwrap_or_default().trim_end().to_string()
}

/// One line per rule: met or not, the number, and how it moved since the last check.
pub(crate) fn acceptance_rows(r: &AcceptanceReport, l: Lang) -> Div {
    let p = theme::p();
    let mut col = div().flex().flex_col().gap(px(2.)).text_size(px(p.TEXT_SM));
    if !r.error.is_empty() {
        return col.child(
            div()
                .flex()
                .items_start()
                .gap(px(6.))
                .text_color(c(p.AMBER_INK))
                .child(icon("alert", 12., p.AMBER_INK))
                .child(div().flex_1().min_w(px(0.)).child(r.error.clone())),
        );
    }
    // What is not met comes first.
    let mut items: Vec<_> = r.items.iter().collect();
    items.sort_by_key(|i| i.passed);
    for item in items.iter().take(MAX_RULES) {
        let mut row = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w(px(0.))
            .child(glyph(if item.passed { "ok" } else { "failed" }, 13.))
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .font_family(p.FONT_MONO)
                    .text_color(c(p.TEXT_2))
                    .child(item.rule.clone()),
            );
        if let Some(v) = item.value {
            row = row.child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(c(if item.passed { p.GREEN_INK } else { p.RED_INK }))
                    .child(format_number(v)),
            );
        }
        if let (Some(before), Some(better)) = (item.previous, item.improved) {
            row = row.child(div().flex_none().text_color(c(p.FAINT)).child(match (l, better) {
                (Lang::Zh, true) => format!("上次 {}，变好了", format_number(before)),
                (Lang::Zh, false) => format!("上次 {}，变差了", format_number(before)),
                (Lang::En, true) => format!("was {}, better", format_number(before)),
                (Lang::En, false) => format!("was {}, worse", format_number(before)),
            }));
        }
        if !item.error.is_empty() {
            row = row.child(div().min_w(px(0.)).truncate().text_color(c(p.AMBER_INK)).child(item.error.clone()));
        }
        col = col.child(row);
    }
    if items.len() > MAX_RULES {
        let more = items.len() - MAX_RULES;
        col = col.child(div().text_color(c(p.FAINT)).child(match l {
            Lang::Zh => format!("还有 {more} 条"),
            Lang::En => format!("{more} more"),
        }));
    }
    if r.stale {
        col = col.child(div().text_color(c(p.AMBER_INK)).child(match l {
            Lang::Zh => format!("{} 这次没有更新，上面是以前的数字", r.result_file),
            Lang::En => format!("{} was not updated this time; these are older numbers", r.result_file),
        }));
    }
    col
}

/// "指标 2/3" for a card's head: text and whether everything is met.
pub(crate) fn acceptance_label(r: &AcceptanceReport, l: Lang) -> (String, bool) {
    let text = if !r.error.is_empty() {
        l.t("指标没法检查", "Rules not checked").to_string()
    } else {
        format!("{} {}/{}", l.t("指标达标", "Rules met"), r.passed_count(), r.items.len())
    };
    (text, r.passed)
}

impl Workbench {
    pub(crate) fn render_task_card(&self, id: i64, t: &RoomTaskInfo, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let p = theme::p();
        let (mark, ink, status) = status_text(t, l);
        let log_open = self.open_task_logs.contains(&id);
        let stopping = self.stopping_msgs.contains(&id);
        let confirming = self.confirm == Some((id, "stop_task"));
        let head = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_w(px(0.))
            .child(match t.vendor.parse::<Vendor>() {
                Ok(v) => brand(v, 14.).into_any_element(),
                Err(_) => icon("jobs", 14., p.ICON).into_any_element(),
            })
            .child(
                div()
                    .min_w(px(0.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{}{}", l.t("后台任务 · ", "Background task · "), t.title)),
            )
            .child(div().flex_1())
            .child(glyph(mark, 13.))
            .child(
                div()
                    .flex_none()
                    .max_w(px(300.))
                    .truncate()
                    .text_size(px(p.TEXT_SM))
                    .text_color(c(ink))
                    .child(status),
            );
        let mut card = div()
            .w_full()
            .max_w(px(660.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .px(px(14.))
            .py(px(11.))
            .rounded(px(p.R_CARD))
            .border_1()
            .border_color(c(p.BORDER_CONTROL))
            .bg(c(p.CARD_BG))
            .child(head)
            .child(
                div()
                    .id("task-command")
                    .truncate()
                    .font_family(p.FONT_MONO)
                    .text_size(px(p.TEXT_SM))
                    .text_color(c(p.MUTED))
                    .tooltip(tip(t.command.clone()))
                    .child(format::one_line(&t.command, 160)),
            );
        if let Some(r) = &t.acceptance {
            card = card.child(acceptance_rows(r, l));
        }

        let folder = t.cwd.clone();
        let mut row = div().flex().items_center().gap(px(6.)).child(
            small_btn("task-log", true)
                .on_click(cx.listener(move |wb, _, _, cx| {
                    if !wb.open_task_logs.remove(&id) {
                        wb.open_task_logs.insert(id);
                        own_scroll("task-log", id).scroll_to_bottom();
                    }
                    wb.remeasure_msg(id);
                    cx.notify();
                }))
                .child(icon("list", 12., p.ICON))
                .child(if log_open { l.t("收起日志", "Hide log") } else { l.t("看日志", "Show log") }),
        );
        if !folder.is_empty() {
            row = row.child(
                small_btn("task-folder", true)
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Err(e) = crate::desktop::open_folder_in_explorer(std::path::Path::new(&folder)) {
                            wb.notify_user(Tone::Danger, e);
                            cx.notify();
                        }
                    }))
                    .child(icon("folder", 12., p.ICON))
                    .child(l.t("打开文件夹", "Open folder")),
            );
        }
        row = row.child(div().flex_1());
        if t.is_active() {
            let label = match (stopping, confirming) {
                (true, _) => l.t("正在停止…", "Stopping…"),
                (_, true) => l.t("确认停止", "Confirm stop"),
                _ => l.t("停止", "Stop"),
            };
            let button = if confirming {
                small_solid("task-stop", true)
            } else {
                small_btn("task-stop", true).text_color(c(p.RED_TEXT))
            };
            row = row.child(
                button
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if wb.stopping_msgs.contains(&id) {
                            return;
                        }
                        if wb.confirm == Some((id, "stop_task")) {
                            wb.set_confirm(None);
                            wb.stop_message(id, cx);
                        } else {
                            wb.set_confirm(Some((id, "stop_task")));
                        }
                        cx.notify();
                    }))
                    .child(label),
            );
        }
        card = card.child(row);

        if log_open {
            // Follows a growing log unless the user scrolled up.
            let scroll = own_scroll("task-log", id);
            if t.is_active() && scroll.offset().y <= px(30.) - scroll.max_offset().y {
                scroll.scroll_to_bottom();
            }
            let text = log_tail(&t.log_path);
            let shown = SharedString::from(if text.is_empty() {
                l.t("还没有输出", "No output yet").to_string()
            } else {
                text
            });
            card = card.child(div().relative().child(
                div()
                    .id("task-log-body")
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .own_wheel("task-log", id)
                    .px(px(10.))
                    .py(px(8.))
                    .rounded(px(p.R_CONTROL))
                    .bg(c(p.SUBTLE))
                    .font_family(p.FONT_MONO)
                    .text_size(px(p.TEXT_SM))
                    .line_height(px(18.))
                    .text_color(c(p.TEXT_2))
                    .child(SelectableText::new(
                        BlockKey { msg_id: id, block_ix: REPLY_BLOCKS + 1_600_000 },
                        StyledText::new(shown.clone()),
                        shown,
                        self.chat_selection.clone(),
                    )),
            ).children(super::scrollbar::scrollbars_for("task-log", id, &scroll)));
        }
        div().id(("msg", id as usize)).flex().pl(px(54.)).py(px(8.)).child(card).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_requests_do_not_show_in_the_reply() {
        let md = "交给后台跑。\n\n```parley-task\n{\"command\":\"x\"}\n```\n\n跑完告诉你。";
        let clean = strip_task_requests(md, false);
        assert!(clean.starts_with("交给后台跑。") && clean.ends_with("跑完告诉你。"));
        assert!(!clean.contains("command"));
        let open = "好的\n```parley-task\n{\"comm";
        assert_eq!(strip_task_requests(open, true), "好的");
        assert_eq!(strip_task_requests(open, false), open, "never closed: show what is there");
        let other = "```json\n{\"a\":1}\n```\n`parley-task`";
        assert_eq!(strip_task_requests(other, false), other);
    }

    #[test]
    fn log_tail_starts_at_a_whole_line() {
        let path = std::env::temp_dir().join(format!("parley-log-tail-{}.log", std::process::id()));
        std::fs::write(&path, "行行行行\n".repeat(4_000)).unwrap();
        let tail = log_tail(&path.to_string_lossy());
        let _ = std::fs::remove_file(&path);
        assert!(tail.len() < LOG_TAIL_BYTES as usize && tail.starts_with("行行行行\n"));
        assert_eq!(log_tail("Z:/missing.log"), "");
    }
}
