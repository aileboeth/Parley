//! Subagents: the list inside a reply, and the side panel with one subagent's task, work and
//! answer.

use std::rc::Rc;

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, ScrollHandle, SharedString, Stateful, Div};
use parley_core::rooms::subagents::{SubagentDetail, SubagentInfo, SubagentStatus, SUBAGENT_STEP};
use parley_core::{RoomStepRecord, Vendor};

use super::components::{brand, callout, glyph, icon, icon_button, tip, Tone};
use super::i18n::Lang;
use super::markdown::{self, Block};
use super::theme::{self, c};
use super::{format, motion, ChatMsg, Load, Workbench};

/// Rows shown before "N more".
const SHORT_LIST: usize = 5;
const PROMPT_LINES: usize = 6;

pub(crate) struct LoadedAgent {
    detail: SubagentDetail,
    prompt: Rc<Vec<Block>>,
    result: Rc<Vec<Block>>,
}

/// The subagent open in the side panel.
pub(crate) struct AgentPanel {
    pub msg_id: i64,
    pub step_id: i64,
    seq: u64,
    view: Load<LoadedAgent>,
    scroll: ScrollHandle,
    whole_prompt: bool,
    /// `None`: open while it works, folded once it has answered.
    show_work: Option<bool>,
}

struct AgentRow {
    step_id: i64,
    name: String,
    info: SubagentInfo,
}

/// `live`: the reply is still being worked on. An app that was closed in the middle leaves
/// subagents marked as running.
fn agent_rows(steps: &[RoomStepRecord], live: bool) -> Vec<AgentRow> {
    steps
        .iter()
        .filter_map(|s| {
            let mut info = SubagentInfo::of_step(s)?;
            if !live && info.status == SubagentStatus::Running {
                info.status = SubagentStatus::Ended;
            }
            Some(AgentRow {
                step_id: s.id,
                name: s.label.clone(),
                info,
            })
        })
        .collect()
}

pub(crate) fn has_agents(steps: &[RoomStepRecord]) -> bool {
    steps.iter().any(|s| s.kind == SUBAGENT_STEP)
}

fn seconds(info: &SubagentInfo) -> Option<f64> {
    let (from, to) = (format::parse_ts(&info.started_at)?, format::parse_ts(&info.finished_at)?);
    Some((to - from).num_milliseconds().max(0) as f64 / 1000.)
}

fn status_mark(status: SubagentStatus) -> &'static str {
    match status {
        SubagentStatus::Running => "running",
        SubagentStatus::Done => "ok",
        SubagentStatus::Failed => "failed",
        SubagentStatus::Ended => "cancelled",
    }
}

fn status_word(status: SubagentStatus, l: Lang) -> (&'static str, u32) {
    let p = theme::p();
    match status {
        SubagentStatus::Running => (l.t("在干活", "Working"), p.BLUE_INK),
        SubagentStatus::Done => (l.t("完成", "Done"), p.GREEN_INK),
        SubagentStatus::Failed => (l.t("出错了", "Failed"), p.RED_INK),
        SubagentStatus::Ended => (l.t("已结束", "Ended"), p.MUTED),
    }
}

fn steps_word(n: usize, l: Lang) -> String {
    match l {
        Lang::Zh => format!("{n} 步"),
        Lang::En if n == 1 => "1 step".to_string(),
        Lang::En => format!("{n} steps"),
    }
}

/// Right end of a row: what it is doing, or what it took.
fn row_note(info: &SubagentInfo, l: Lang) -> String {
    if info.status == SubagentStatus::Running {
        return if info.latest.is_empty() { format::elapsed_since(&info.started_at) } else { info.latest.clone() };
    }
    let mut parts = Vec::new();
    if info.status != SubagentStatus::Done {
        parts.push(status_word(info.status, l).0.to_string());
    }
    if info.tools > 0 {
        parts.push(steps_word(info.tools, l));
    }
    if let Some(s) = seconds(info).filter(|s| *s >= 1.) {
        parts.push(format::took(s, l));
    }
    parts.join(" · ")
}

/// A folded list keeps the order but makes room for those that are working or went wrong.
fn shown_rows(rows: &[AgentRow], whole: bool) -> Vec<&AgentRow> {
    if whole {
        return rows.iter().collect();
    }
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|i| !matches!(rows[*i].info.status, SubagentStatus::Running | SubagentStatus::Failed));
    order.truncate(SHORT_LIST);
    order.sort_unstable();
    order.into_iter().map(|i| &rows[i]).collect()
}

fn list_summary(rows: &[AgentRow], l: Lang) -> (String, u32) {
    let p = theme::p();
    let count = |s: SubagentStatus| rows.iter().filter(|r| r.info.status == s).count();
    let (running, failed, done) =
        (count(SubagentStatus::Running), count(SubagentStatus::Failed), count(SubagentStatus::Done));
    match l {
        _ if running > 0 => (
            match l {
                Lang::Zh => format!("{running} 个在干活，{done} 个完成"),
                Lang::En => format!("{running} working, {done} done"),
            },
            p.BLUE_INK,
        ),
        _ if failed > 0 => (
            match l {
                Lang::Zh => format!("{failed} 个出错"),
                Lang::En => format!("{failed} failed"),
            },
            p.RED_INK,
        ),
        _ if done == rows.len() => (l.t("全部完成", "All done").to_string(), p.MUTED),
        Lang::Zh => (format!("{done} 个完成"), p.MUTED),
        Lang::En => (format!("{done} done"), p.MUTED),
    }
}

impl Workbench {
    /// The subagents of a reply, or nothing.
    pub(crate) fn render_agent_list(&self, m: &ChatMsg, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let p = theme::p();
        let id = m.rec.msg_id;
        let rows = agent_rows(&m.rec.steps, m.rec.status.is_active());
        if rows.is_empty() {
            return None;
        }
        let vendor = m.vendor().unwrap_or(Vendor::Claude);
        let (summary, ink) = list_summary(&rows, l);
        let whole = self.whole_agent_lists.contains(&id) || rows.len() <= SHORT_LIST + 1;
        let open_step = self.agent_panel.as_ref().filter(|a| a.msg_id == id).map(|a| a.step_id);

        let head = div()
            .flex()
            .items_center()
            .gap(px(7.))
            .h(px(34.))
            .px(px(12.))
            .border_b_1()
            .border_color(c(p.BORDER_SOFT))
            .child(icon("bot", 14., p.ICON))
            .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(l.t("子代理", "Subagents")))
            .child(div().flex_none().text_color(c(p.MUTED)).child(rows.len().to_string()))
            .child(div().flex_1())
            .child(div().min_w(px(0.)).truncate().text_color(c(ink)).child(summary));

        let mut list = div().flex().flex_col().py(px(4.));
        for (ix, r) in shown_rows(&rows, whole).into_iter().enumerate() {
            let step_id = r.step_id;
            let running = r.info.status == SubagentStatus::Running;
            let note = row_note(&r.info, l);
            list = list.child(
                div()
                    .id(("agent-row", step_id as usize))
                    .group("agent-row")
                    .mx(px(4.))
                    .px(px(8.))
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .min_w(px(0.))
                    .rounded(px(p.R_CONTROL))
                    .cursor_pointer()
                    .when(open_step == Some(step_id), |d| d.bg(c(p.SELECTED)))
                    .hover(|s| s.bg(c(p.HOVER)))
                    .on_click(cx.listener(move |wb, _, _, cx| wb.toggle_agent_panel(id, step_id, cx)))
                    .child(glyph(status_mark(r.info.status), 14.))
                    .child(
                        div()
                            .min_w(px(60.))
                            .truncate()
                            .text_color(c(p.TEXT))
                            .child(r.name.clone()),
                    )
                    .child(div().flex_1().min_w(px(8.)))
                    .child(
                        div()
                            // What it took is short and stays whole; the name gives way.
                            .map(|d| if running { d.max_w(px(260.)).min_w(px(0.)).truncate() } else { d.flex_none() })
                            .text_color(c(p.FAINT))
                            .child(if running {
                                motion::shimmer(
                                    ("agent-note", ix),
                                    SharedString::from(note),
                                    p.MUTED,
                                    motion::vendor_light(vendor),
                                )
                                .into_any_element()
                            } else {
                                div().child(note).into_any_element()
                            }),
                    )
                    .child(icon("chevron-right", 11., p.FAINT)),
            );
        }
        if rows.len() > SHORT_LIST + 1 {
            let rest = rows.len() - SHORT_LIST;
            list = list.child(
                div()
                    .id("agent-more")
                    .mx(px(4.))
                    .px(px(8.))
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .rounded(px(p.R_CONTROL))
                    .cursor_pointer()
                    .text_color(c(p.MUTED))
                    .hover(|s| s.bg(c(p.HOVER)).text_color(c(p.TEXT)))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if !wb.whole_agent_lists.remove(&id) {
                            wb.whole_agent_lists.insert(id);
                        }
                        wb.remeasure_msg(id);
                        cx.notify();
                    }))
                    .child(match (whole, l) {
                        (true, _) => l.t("收起", "Show fewer").to_string(),
                        (false, Lang::Zh) => format!("还有 {rest} 个"),
                        (false, Lang::En) => format!("{rest} more"),
                    }),
            );
        }
        Some(
            div()
                .w_full()
                .my(px(6.))
                .rounded(px(p.R_CARD))
                .border_1()
                .border_color(c(p.BORDER))
                .bg(c(p.CARD_BG))
                .overflow_hidden()
                .text_size(px(p.TEXT_SM))
                .child(head)
                .child(list)
                .into_any_element(),
        )
    }

    fn toggle_agent_panel(&mut self, msg_id: i64, step_id: i64, cx: &mut Context<Self>) {
        let same = |a: &AgentPanel| a.msg_id == msg_id && a.step_id == step_id;
        if self.file_drawer.is_none() && self.agent_panel.as_ref().is_some_and(same) {
            self.agent_panel = None;
            cx.notify();
        } else {
            self.open_agent_panel(msg_id, step_id, cx);
        }
    }

    pub(crate) fn open_agent_panel(&mut self, msg_id: i64, step_id: i64, cx: &mut Context<Self>) {
        self.drawer = None;
        self.file_drawer = None;
        self.clear_transient_popovers();
        self.agent_panel = Some(AgentPanel {
            msg_id,
            step_id,
            seq: 0,
            view: Load::Loading,
            scroll: ScrollHandle::new(),
            whole_prompt: false,
            show_work: None,
        });
        self.reload_agent_panel(cx);
        cx.notify();
    }

    /// Read the open subagent again; keeps what is shown until the new state is there.
    pub(crate) fn reload_agent_panel(&mut self, cx: &mut Context<Self>) {
        let Some(room_id) = self.current_room_id().map(str::to_string) else { return };
        let Some(panel) = self.agent_panel.as_mut() else { return };
        panel.seq += 1;
        let (msg_id, step_id, seq) = (panel.msg_id, panel.step_id, panel.seq);
        self.run_blocking(
            cx,
            move |eng| eng.read_subagent(&room_id, msg_id, step_id),
            move |wb, res, _| {
                let current = wb
                    .agent_panel
                    .as_mut()
                    .filter(|a| a.msg_id == msg_id && a.step_id == step_id && a.seq == seq);
                let Some(panel) = current else { return };
                panel.view = match res {
                    Ok(detail) => Load::Ready(LoadedAgent {
                        prompt: Rc::new(markdown::parse(&detail.prompt)),
                        result: Rc::new(markdown::parse(&detail.result)),
                        detail,
                    }),
                    Err(e) => Load::Failed(e),
                };
            },
        );
    }

    pub(crate) fn render_agent_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let p = theme::p();
        let Some(panel) = self.agent_panel.as_ref() else { return div().into_any_element() };
        let (msg_id, step_id) = (panel.msg_id, panel.step_id);
        let msg = self.room.as_ref().and_then(|rv| rv.find_msg(msg_id));
        let vendor = msg.and_then(|m| m.vendor()).unwrap_or(Vendor::Claude);
        let rows = msg.map(|m| agent_rows(&m.rec.steps, m.rec.status.is_active())).unwrap_or_default();
        let at = rows.iter().position(|r| r.step_id == step_id);
        let (name, info) = match at {
            Some(ix) => (rows[ix].name.clone(), rows[ix].info.clone()),
            None => (l.t("子代理", "Subagent").to_string(), SubagentInfo::default()),
        };
        let (word, ink) = status_word(info.status, l);
        let running = info.status == SubagentStatus::Running;

        let step_to = |by: isize| -> Option<i64> {
            let to = at?.checked_add_signed(by)?;
            rows.get(to).map(|r| r.step_id)
        };
        let mut head = div()
            .h(px(44.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(16.))
            .pr(px(10.))
            .border_b_1()
            .border_color(c(p.BORDER))
            .child(brand(vendor, 16.))
            .child(
                div()
                    .id("agent-title")
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(p.TEXT_MD))
                    .font_weight(FontWeight::SEMIBOLD)
                    .tooltip(tip(name.clone()))
                    .child(name),
            )
            .child(glyph(status_mark(info.status), 13.))
            .child(div().flex_none().text_size(px(p.TEXT_SM)).text_color(c(ink)).child(word))
            .child(div().flex_1());
        if let Some(ix) = at.filter(|_| rows.len() > 1) {
            let go = |id: &'static str, face: &'static str, to: Option<i64>, cx: &mut Context<Self>| {
                icon_button(id, face, false)
                    .when(to.is_none(), |d| d.opacity(0.35))
                    .when_some(to, |d, step| {
                        d.on_click(cx.listener(move |wb, _, _, cx| wb.open_agent_panel(msg_id, step, cx)))
                    })
            };
            head = head
                .child(go("agent-prev", "arrow-up", step_to(-1), cx).tooltip(tip(l.t("上一个子代理", "Previous subagent"))))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(p.TEXT_SM))
                        .text_color(c(p.MUTED))
                        .child(format!("{}/{}", ix + 1, rows.len())),
                )
                .child(go("agent-next", "arrow-down", step_to(1), cx).tooltip(tip(l.t("下一个子代理", "Next subagent"))));
        }
        head = head.child(icon_button("agent-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
            wb.agent_panel = None;
            cx.notify();
        })));

        let body = match &panel.view {
            Load::Failed(_) => div()
                .p(px(20.))
                .child(callout(
                    Tone::Neutral,
                    div().child(l.t("这个子代理没有留下记录。", "This subagent left no record.")),
                ))
                .into_any_element(),
            Load::Ready(a) => self.render_agent_body(panel, a, &info, running, vendor, cx),
            _ => div().p(px(20.)).text_color(c(p.MUTED)).child(l.t("正在读取…", "Reading…")).into_any_element(),
        };
        let scroll = panel.scroll.clone();
        div()
            .id("agent-panel")
            .size_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .child(head)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h(px(0.))
                    .child(
                        div().id("agent-scroll").size_full().overflow_y_scroll().track_scroll(&scroll).child(body),
                    )
                    .children(super::scrollbar::scrollbars("agent", &scroll)),
            )
            .into_any_element()
    }

    fn render_agent_body(
        &self,
        panel: &AgentPanel,
        a: &LoadedAgent,
        info: &SubagentInfo,
        running: bool,
        vendor: Vendor,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        let p = theme::p();
        // Selections in here must not mix with those in the chat.
        let callbacks = self.markdown_callbacks(cx);
        let text = |part: i64| {
            callbacks
                .clone()
                .with_selection(self.chat_selection.clone(), -(panel.step_id * 4 + part))
        };
        let (face, size, line) = super::fonts::ai_body();
        let title = |s: &'static str| {
            div().text_size(px(p.TEXT_SM)).font_weight(FontWeight::SEMIBOLD).text_color(c(p.MUTED)).child(s)
        };
        let mut col = div().w_full().max_w(px(820.)).flex().flex_col().gap(px(18.)).px(px(20.)).py(px(18.));

        let mut facts: Vec<String> = Vec::new();
        if !info.agent_type.is_empty() {
            facts.push(info.agent_type.clone());
        }
        if running {
            facts.push(format::elapsed_since(&info.started_at));
        } else if let Some(s) = seconds(info).filter(|s| *s >= 1.) {
            facts.push(format::took(s, l));
        }
        if !facts.is_empty() {
            col = col.child(div().text_size(px(p.TEXT_SM)).text_color(c(p.MUTED)).child(facts.join(" · ")));
        }

        if !a.prompt.is_empty() {
            let prompt = &a.detail.prompt;
            let long = prompt.lines().count() > PROMPT_LINES || prompt.chars().count() > 320;
            let whole = panel.whole_prompt || !long;
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(title(l.t("任务", "Task")))
                    .child(
                        div()
                            .px(px(14.))
                            .py(px(10.))
                            .rounded(px(p.R_CARD))
                            .bg(c(p.SUBTLE))
                            .text_size(px(13.))
                            .line_height(px(21.))
                            .text_color(c(p.TEXT_2))
                            .when(!whole, |d| d.max_h(px(21. * PROMPT_LINES as f32 + 10.)).overflow_hidden())
                            .child(markdown::render_markdown_with_callbacks(&a.prompt, l, text(1))),
                    )
                    .when(long, |d| {
                        d.child(
                            fold_link("agent-prompt", if whole { l.t("收起", "Show less") } else { l.t("展开全部", "Show all") })
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    if let Some(a) = wb.agent_panel.as_mut() {
                                        a.whole_prompt = !a.whole_prompt;
                                    }
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }

        if !a.detail.actions.is_empty() {
            let open = panel.show_work.unwrap_or(running || a.result.is_empty());
            let n = a.detail.actions.len() + a.detail.dropped;
            // Ids of their own: opening a step here must not open one in the chat.
            let steps: Vec<RoomStepRecord> = a
                .detail
                .actions
                .iter()
                .enumerate()
                .map(|(i, act)| RoomStepRecord {
                    id: -(panel.step_id * 100_000 + (a.detail.dropped + i) as i64 + 1),
                    msg_id: -panel.step_id,
                    step_no: i as i64,
                    kind: act.kind.clone(),
                    label: act.label.clone(),
                    detail: act.detail.clone(),
                    ts: String::new(),
                })
                .collect();
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .id("agent-work")
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .self_start()
                            .cursor_pointer()
                            .child(title(l.t("过程", "Work")))
                            .child(
                                div().text_size(px(p.TEXT_SM)).text_color(c(p.FAINT)).child(steps_word(n, l)),
                            )
                            .child(icon(if open { "chevron-down" } else { "chevron-right" }, 11., p.FAINT))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if let Some(a) = wb.agent_panel.as_mut() {
                                    a.show_work = Some(!open);
                                }
                                cx.notify();
                            })),
                    )
                    .when(open, |d| d.child(self.step_list(-panel.step_id, &steps, cx))),
            );
        }

        let answer = div()
            .font_family(face)
            .text_size(px(size))
            .line_height(px(line))
            .text_color(c(p.TEXT));
        col = col.child(div().flex().flex_col().gap(px(6.)).child(title(l.t("结果", "Result"))).child(
            if !a.result.is_empty() && !running {
                answer.child(markdown::render_markdown_with_callbacks(&a.result, l, text(2))).into_any_element()
            } else if running {
                let doing = if info.latest.is_empty() { l.t("正在干活…", "Working…").to_string() } else { info.latest.clone() };
                motion::shimmer("agent-doing", doing.into(), p.MUTED, motion::vendor_light(vendor)).into_any_element()
            } else {
                div()
                    .text_size(px(p.TEXT_SM))
                    .text_color(c(p.MUTED))
                    .child(l.t("没有留下回答。", "It left no answer."))
                    .into_any_element()
            },
        ));
        col.into_any_element()
    }
}

fn fold_link(id: &'static str, label: &'static str) -> Stateful<Div> {
    let p = theme::p();
    div()
        .id(id)
        .self_start()
        .cursor_pointer()
        .text_size(px(p.TEXT_SM))
        .text_color(c(p.BLUE_INK))
        .hover(|s| s.text_color(c(p.TEXT)))
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: i64, status: SubagentStatus, tools: usize) -> RoomStepRecord {
        let info = SubagentInfo {
            status,
            tools,
            started_at: "2026-12-22T10:00:00Z".into(),
            finished_at: "2026-12-22T10:01:05Z".into(),
            ..Default::default()
        };
        RoomStepRecord {
            id,
            msg_id: 1,
            step_no: id,
            kind: SUBAGENT_STEP.into(),
            label: format!("agent {id}"),
            detail: serde_json::to_string(&info).unwrap(),
            ts: String::new(),
        }
    }

    #[test]
    fn rows_say_how_each_subagent_is_doing() {
        let steps = [step(1, SubagentStatus::Done, 3), step(2, SubagentStatus::Running, 0)];
        let live = agent_rows(&steps, true);
        assert_eq!(list_summary(&live, Lang::Zh).0, "1 个在干活，1 个完成");
        assert_eq!(row_note(&live[0].info, Lang::Zh), "3 步 · 1 分 5 秒");
        // The reply is over: nothing can still be running.
        let over = agent_rows(&steps, false);
        assert_eq!(over[1].info.status, SubagentStatus::Ended);
        assert!(row_note(&over[1].info, Lang::Zh).starts_with("已结束"));
        assert_eq!(list_summary(&over[..1], Lang::En).0, "All done");

        let mut many: Vec<_> = (1..=9).map(|i| step(i, SubagentStatus::Done, 1)).collect();
        many[7] = step(8, SubagentStatus::Failed, 1);
        let many = agent_rows(&many, false);
        let ids: Vec<i64> = shown_rows(&many, false).iter().map(|r| r.step_id).collect();
        assert_eq!(ids, [1, 2, 3, 4, 8], "the failed one must not be hidden");
    }
}
