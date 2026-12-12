//! Consult view: one question to several vendors, answers shown verbatim side by side.
//! Never summarised or paraphrased (Consult Verbatim Rule).

use gpui::{div, prelude::*, px, AnyElement, Context, Entity, Focusable, FontWeight, SharedString, Window};
use parley_core::{ConsultGroup, ConsultRequest, JobRecord, JobStatus, Vendor};
use serde_json::Value;

use super::components::{
    brand, button, button_disabled, button_icon, callout, field_label, glyph, grow, icon, segment,
    segmented, BtnKind, Tone,
};
use super::format;
use super::jobs::header_bar;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c};
use super::Workbench;

pub struct ConsultForm {
    pub question: Entity<TextInput>,
    pub files: Entity<TextInput>,
    pub vendors: Vec<Vendor>,
}

impl Workbench {
    pub(crate) fn open_consult_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.repo.is_none() {
            return;
        }
        let l = self.lang;
        let question = cx.new(|cx| TextInput::multi(cx, l.t("要请教的问题。会原样发给每一家，各家看不到彼此的回答。", "Your question. Sent verbatim to each vendor; they never see each other's answers."), 8));
        let files = cx.new(|cx| TextInput::single(cx, l.t("可选：重点文件，逗号分隔", "Optional: focus files, comma separated")).mono());
        self.composer_subs.clear();
        for input in [question.clone(), files.clone()] {
            self.composer_subs.push(cx.subscribe(&input, |wb, _, ev: &InputEvent, cx| match ev {
                InputEvent::Submit => wb.submit_consult(cx),
                InputEvent::Cancel => {
                    wb.consult_form = None;
                    cx.notify();
                }
                InputEvent::Changed => {}
            }));
        }
        let vendors: Vec<Vendor> = Vendor::ALL
            .into_iter()
            .filter(|v| self.doctor.ready().and_then(|d| d.vendors.get(v.as_str())).map(|d| d.available).unwrap_or(true))
            .collect();
        window.focus(&question.focus_handle(cx), cx);
        self.consult_form = Some(ConsultForm { question, files, vendors });
        cx.notify();
    }

    fn submit_consult(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let (Some(form), Some(repo)) = (self.consult_form.as_ref(), self.repo.clone()) else { return };
        if self.busy.is_some() {
            return;
        }
        let question = form.question.read(cx).text().trim().to_string();
        if question.is_empty() || form.vendors.is_empty() {
            self.notify_user(Tone::Warn, l.t("写下问题，并至少选一家。", "Write a question and pick at least one vendor."));
            cx.notify();
            return;
        }
        let files: Vec<String> = form.files.read(cx).text().split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let req = ConsultRequest {
            vendors: form.vendors.clone(),
            repo_path: repo,
            question: question.clone(),
            user_verbatim: question,
            files,
            model_overrides: Default::default(),
            timeout_sec: None,
        };
        let engine = Self::engine(cx);
        self.busy = Some("consult".into());
        self.run_async(cx, async move { engine.submit_consult(req).await }, |wb, res, cx| {
            wb.busy = None;
            match res {
                Ok(r) => {
                    wb.consult_form = None;
                    wb.composer_subs.clear();
                    wb.group = Some(r.group_id);
                    wb.reload_jobs(cx);
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
    }

    pub(crate) fn render_consult(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let has_repo = self.repo.is_some();
        let header = header_bar()
            .child(div().flex_none().text_size(px(theme::TEXT_LG)).font_weight(FontWeight::SEMIBOLD).child(l.t("咨询", "Consult")))
            .child(grow().truncate().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(self.repo_detail().map(|r| r.name.clone()).unwrap_or_default()))
            .child(if has_repo {
                button_icon("consult-new", "plus", l.t("新咨询", "Ask"), BtnKind::Primary)
                    .on_click(cx.listener(|wb, _, window, cx| wb.open_consult_form(window, cx)))
                    .into_any_element()
            } else {
                button_disabled("consult-new", l.t("新咨询", "Ask")).into_any_element()
            });

        let mut rows = div().flex().flex_col().gap(px(1.)).px(px(8.)).py(px(6.));
        for (ix, g) in self.groups.iter().enumerate() {
            let on = self.group.as_deref() == Some(g.group_id.as_str()) && self.consult_form.is_none();
            let id = g.group_id.clone();
            let answered = g.jobs.iter().filter(|j| j.status.is_terminal()).count();
            let done = answered == g.jobs.len();
            rows = rows.child(
                div()
                    .id(("group", ix))
                    .flex()
                    .gap(px(10.))
                    .px(px(10.))
                    .py(px(9.))
                    .rounded(px(theme::R_CARD))
                    .cursor_pointer()
                    .when(on, |d| d.bg(c(theme::SELECTED)))
                    .when(!on, |d| d.hover(|s| s.bg(c(theme::HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.group = Some(id.clone());
                        wb.consult_form = None;
                        cx.notify();
                    }))
                    .child(div().pt(px(2.)).child(glyph(if done { "ok" } else { "consult" }, 16.)))
                    .child(
                        grow()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(grow().truncate().font_weight(FontWeight::MEDIUM).child(format::one_line(&g.user_verbatim, 80)))
                                    .child(div().flex_none().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(format::when(&g.created_at))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.))
                                    .text_size(px(theme::TEXT_SM))
                                    .text_color(c(theme::MUTED))
                                    .children(g.jobs.iter().map(|j| brand(j.vendor, 13.)))
                                    .child(div().pl(px(2.)).child(format!("{answered} / {} {}", g.jobs.len(), l.t("已回答", "answered")))),
                            ),
                    ),
            );
        }
        if self.groups.is_empty() {
            rows = rows.child(div().px(px(10.)).py(px(12.)).text_color(c(theme::MUTED)).child(l.t(
                "还没有咨询。动大手术之前，先问问几家怎么看。",
                "No consultations yet. Before a big change, ask a few vendors what they think.",
            )));
        }

        let right: AnyElement = if let Some(form) = self.render_consult_form(cx) {
            form
        } else if let Some(g) = self.group.as_ref().and_then(|id| self.groups.iter().find(|g| &g.group_id == id)).cloned() {
            self.render_group(&g, cx).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .size_full()
                .child(header_bar())
                .child(div().p(px(36.)).text_color(c(theme::MUTED)).child(l.t("选一个咨询，或者点「新咨询」。", "Pick a consultation, or press “Ask”.")))
                .into_any_element()
        };

        div()
            .flex()
            .size_full()
            .child(
                div()
                    .w(px(384.))
                    .flex_none()
                    .h_full()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(c(theme::BORDER))
                    .child(header)
                    .child(div().id("consult-list").flex_1().min_h(px(0.)).overflow_y_scroll().child(rows)),
            )
            .child(div().flex_1().min_w(px(0.)).h_full().flex().flex_col().when_some(self.render_notice(cx), |d, n| d.child(n)).child(right))
    }

    fn render_consult_form(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let form = self.consult_form.as_ref()?;
        let mut picks = div().flex().gap(px(8.));
        for v in Vendor::ALL {
            let on = form.vendors.contains(&v);
            picks = picks.child(
                div()
                    .id(("consult-vendor", v as usize))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .h(px(36.))
                    .px(px(12.))
                    .rounded(px(theme::R_CARD))
                    .border_1()
                    .border_color(c(if on { theme::INK } else { theme::BORDER_CONTROL }))
                    .bg(c(if on { theme::SUBTLE } else { theme::BG }))
                    .when(on, |d| d.font_weight(FontWeight::MEDIUM))
                    .when(!on, |d| d.shadow_xs().hover(|s| s.bg(c(theme::HOVER))))
                    .cursor_pointer()
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(f) = wb.consult_form.as_mut() {
                            if let Some(pos) = f.vendors.iter().position(|x| *x == v) {
                                f.vendors.remove(pos);
                            } else {
                                f.vendors.push(v);
                                f.vendors.sort();
                            }
                        }
                        cx.notify();
                    }))
                    .child(brand(v, 16.))
                    .child(format::vendor_name(v))
                    .when(on, |d| d.child(icon("check", 13., theme::TEXT))),
            );
        }
        let busy = self.busy.is_some();
        Some(
            div()
                .flex()
                .flex_col()
                .size_full()
                .child(header_bar().px(px(24.)).child(div().text_color(c(theme::MUTED)).child(l.t("咨询", "Consult"))).child(icon("chevron-right", 13., theme::DISABLED)).child(div().text_color(c(theme::TEXT_2)).child(l.t("新咨询", "New"))))
                .child(
                    div()
                        .id("consult-form")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .px(px(36.))
                        .pt(px(22.))
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .child(div().text_size(px(theme::TEXT_TITLE)).font_weight(FontWeight::SEMIBOLD).child(l.t("同时问几家", "Ask several vendors")))
                        .child(div().flex().flex_col().gap(px(6.)).child(field_label(l.t("问谁（各自只读阅读代码，互相看不到）", "Who (each reads the code read-only, blind to the others)"))).child(picks))
                        .child(div().flex().flex_col().gap(px(6.)).child(field_label(l.t("你的问题（原样发出，也原样保存）", "Your question (sent and kept verbatim)"))).child(form.question.clone()))
                        .child(div().flex().flex_col().gap(px(6.)).child(field_label(l.t("重点文件", "Focus files"))).child(form.files.clone())),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .px(px(36.))
                        .py(px(12.))
                        .border_t_1()
                        .border_color(c(theme::BORDER))
                        .child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(l.t("Ctrl+Enter 提交 · Esc 取消", "Ctrl+Enter to submit · Esc to cancel")))
                        .child(grow())
                        .child(button("consult-cancel", l.t("取消", "Cancel"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                            wb.consult_form = None;
                            cx.notify();
                        })))
                        .child(if busy {
                            button_disabled("consult-go", l.t("提交中…", "Submitting…")).into_any_element()
                        } else {
                            button("consult-go", l.t("发出咨询", "Ask"), BtnKind::Primary).on_click(cx.listener(|wb, _, _, cx| wb.submit_consult(cx))).into_any_element()
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_group(&mut self, g: &ConsultGroup, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let raw = self.consult_raw;
        let mut jobs = g.jobs.clone();
        jobs.sort_by_key(|j| j.vendor);
        let mut cols = div().flex().flex_1().min_h(px(0.)).gap(px(12.)).pb(px(16.));
        for job in &jobs {
            cols = cols.child(self.answer_column(job, raw));
        }
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                header_bar()
                    .px(px(24.))
                    .child(div().text_color(c(theme::MUTED)).child(l.t("咨询", "Consult")))
                    .child(icon("chevron-right", 13., theme::DISABLED))
                    .child(div().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::TEXT_2)).child(format::group_code(&g.group_id)))
                    .child(grow())
                    .child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(format::when(&g.created_at))),
            )
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .px(px(36.))
                    .pt(px(20.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(field_label(l.t("你的原话（原样）", "Your words (verbatim)")))
                            .child(
                                div()
                                    .id("verbatim")
                                    .max_h(px(150.))
                                    .overflow_y_scroll()
                                    .px(px(14.))
                                    .py(px(10.))
                                    .rounded(px(theme::R_CARD))
                                    .bg(c(theme::SUBTLE))
                                    .border_1()
                                    .border_color(c(theme::BORDER_CHIP))
                                    .child(div().min_w(px(0.)).child(g.user_verbatim.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .child(grow().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(l.t(
                                "下面是各家回答的原文，Parley 不做总结、不改写。",
                                "Each vendor's answer as written; Parley never summarises or rewrites them.",
                            )))
                            .child(
                                segmented()
                                    .child(segment("consult-fields", l.t("按字段", "Fields"), !raw).on_click(cx.listener(|wb, _, _, cx| {
                                        wb.consult_raw = false;
                                        cx.notify();
                                    })))
                                    .child(segment("consult-raw", l.t("完整原文", "Full text"), raw).on_click(cx.listener(|wb, _, _, cx| {
                                        wb.consult_raw = true;
                                        cx.notify();
                                    }))),
                            ),
                    )
                    .child(cols),
            )
    }

    fn answer_column(&self, job: &JobRecord, raw: bool) -> impl IntoElement {
        let l = self.lang;
        let header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(14.))
            .py(px(10.))
            .border_b_1()
            .border_color(c(theme::BORDER))
            .child(brand(job.vendor, 16.))
            .child(grow().font_weight(FontWeight::SEMIBOLD).child(format::vendor_name(job.vendor)))
            .child(glyph(format::glyph_name(job), 14.))
            .child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(format::status_words(job, l)));

        let mut body = div().flex().flex_col().gap(px(14.)).p(px(14.));
        match job.status {
            JobStatus::Queued => body = body.child(div().text_color(c(theme::MUTED)).child(l.t("排队中：这家正在做别的任务。", "Queued: this vendor is busy with another job."))),
            JobStatus::Running => {
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_color(c(theme::MUTED))
                        .child(div().size(px(6.)).rounded_full().bg(c(theme::BLUE)))
                        .child(format!("{} · {}", l.t("正在阅读代码", "Reading the code"), format::elapsed_since(&job.updated_at))),
                )
            }
            _ => {}
        }
        if !job.error.is_empty() && matches!(job.status, JobStatus::Failed | JobStatus::Cancelled) {
            body = body.child(callout(Tone::Danger, div().child(job.error.clone())));
        }
        for w in &job.warnings {
            body = body.child(callout(Tone::Warn, div().child(w.clone())));
        }
        let structured = job.structured.clone();
        if raw || structured.is_none() {
            if !job.raw_text.is_empty() {
                body = body.child(div().min_w(px(0.)).child(job.raw_text.clone()));
            }
        } else if let Some(s) = structured {
            let text_field = |key: &str| s.get(key).and_then(Value::as_str).unwrap_or("").to_string();
            let list_field = |key: &str| -> Vec<String> {
                s.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
            };
            body = body
                .child(section(l.t("立场", "Stance"), div().min_w(px(0.)).font_weight(FontWeight::SEMIBOLD).child(text_field("stance"))))
                .child(section(l.t("方案", "Proposal"), div().min_w(px(0.)).child(text_field("proposal"))));
            let risks = list_field("risks");
            if !risks.is_empty() {
                body = body.child(section(
                    l.t("风险", "Risks"),
                    div().flex().flex_col().gap(px(4.)).children(risks.into_iter().map(|r| {
                        div().flex().gap(px(8.)).child(div().flex_none().text_color(c(theme::FAINT)).child("·")).child(grow().child(r))
                    })),
                ));
            }
            let files = list_field("files_checked");
            if !files.is_empty() {
                // One path per line; a long path wraps inside its chip instead of being clipped.
                body = body.child(section(
                    l.t("看过的文件", "Files checked"),
                    div().flex().flex_col().gap(px(4.)).children(files.into_iter().map(|f| {
                        div().flex().child(
                            div()
                                .min_w(px(0.))
                                .px(px(6.))
                                .rounded(px(4.))
                                .bg(c(theme::CODE_BG))
                                .font_family(theme::FONT_MONO)
                                .text_size(px(theme::TEXT_SM))
                                .text_color(c(theme::TEXT_2))
                                .child(f),
                        )
                    })),
                ));
            }
        }
        let usage = format!(
            "{} {} · {} {}",
            l.t("输入", "in"),
            format::tokens(job.total_input_tokens + job.total_cache_read_tokens),
            l.t("输出", "out"),
            format::tokens(job.total_output_tokens)
        );
        div()
            .flex_1()
            .min_w(px(0.))
            .h_full()
            .flex()
            .flex_col()
            .rounded(px(theme::R_CARD))
            .border_1()
            .border_color(c(theme::BORDER))
            .overflow_hidden()
            .child(header)
            .child(div().id(SharedString::from(format!("answer-{}", job.job_id))).flex_1().min_h(px(0.)).overflow_y_scroll().child(body))
            .child(
                div()
                    .flex_none()
                    .px(px(14.))
                    .py(px(7.))
                    .border_t_1()
                    .border_color(c(theme::BORDER))
                    .text_size(px(theme::TEXT_XS))
                    .text_color(c(theme::FAINT))
                    .child(format!("{} · {usage}", format::sort_code(job))),
            )
    }
}

fn section(label: &'static str, body: impl IntoElement) -> impl IntoElement {
    div().flex().flex_col().gap(px(4.)).child(field_label(label)).child(body)
}
