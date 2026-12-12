//! Jobs view: list, detail (chips, stepper, review note, tabs, log), actions, merge preview
//! and the inline new-job / follow-up / review forms.

use gpui::{
    div, point, prelude::*, px, relative, AnimationExt, AnyElement, App, BoxShadow, Context, Div,
    Focusable, FontWeight, Hsla, ScrollEvent, SharedString, SpringAnimation, SpringConfig, Window,
};
use parley_core::{
    DelegateRequest, JobKind, JobRecord, JobStatus, MergeRequest, ReviewRequest, UnblockAction,
    Vendor,
};
use serde_json::Value;

use super::components::{
    brand, button, button_disabled, button_icon, callout, check_box, chip, code, field_label,
    glyph, grow, icon, segment, segmented, BtnKind, Tone,
};
use super::format;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c};
use super::{Composer, DetailTab, ListFilter, Load, MainView, MergePanel, Workbench};

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepState {
    Done,
    Now,
    Todo,
    Failed,
    Skipped,
}

/// 52px header bar shared by the list and the detail column.
pub(crate) fn header_bar() -> Div {
    div()
        .h(px(52.))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(8.))
        .px(px(16.))
        .border_b_1()
        .border_color(c(theme::BORDER))
}

fn matches_query(job: &JobRecord, q: &str) -> bool {
    job.prompt.to_lowercase().contains(q)
        || job.job_id.to_lowercase().contains(q)
        || job.branch_name.to_lowercase().contains(q)
        || format::sort_code(job).to_lowercase().contains(q)
}

impl Workbench {
    pub(crate) fn render_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .child(self.render_job_list(cx))
            .child(self.render_detail_pane(window, cx))
    }

    pub(crate) fn visible_jobs(&self, cx: &App) -> Vec<JobRecord> {
        let q = self.search.read(cx).text().trim().to_lowercase();
        self.jobs
            .iter()
            .filter(|j| self.filter.matches(j.status))
            .filter(|j| q.is_empty() || matches_query(j, &q))
            .cloned()
            .collect()
    }

    pub(crate) fn render_notice(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        Some(
            div()
                .px(px(16.))
                .pt(px(12.))
                .child(callout(
                    notice.tone,
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.))
                        .child(grow().child(notice.text.clone()))
                        .child(
                            div()
                                .id("notice-close")
                                .cursor_pointer()
                                .on_click(cx.listener(|wb, _, _, cx| {
                                    wb.notice = None;
                                    cx.notify();
                                }))
                                .child(icon("x", 14., theme::MUTED)),
                        ),
                ))
                .into_any_element(),
        )
    }

    // --- list ---

    fn render_job_list(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let repo = self.repo_detail().cloned();
        let meta = repo
            .as_ref()
            .map(|r| {
                let live = r.live.as_ref();
                let mut s = format!("{} · {}", r.name, live.map(|x| x.current_branch.clone()).unwrap_or_default());
                let dirty = live.map(|x| x.dirty_count).unwrap_or(0);
                if dirty > 0 {
                    s.push_str(&format!(" · {dirty} {}", l.t("个未提交", "uncommitted")));
                }
                s
            })
            .unwrap_or_default();

        let header = header_bar()
            .child(div().flex_none().text_size(px(theme::TEXT_LG)).font_weight(FontWeight::SEMIBOLD).child(l.t("任务", "Jobs")))
            .child(grow().truncate().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(meta))
            .child(if repo.is_some() {
                button_icon("list-new", "plus", l.t("派活", "New job"), BtnKind::Primary)
                    .on_click(cx.listener(|wb, _, window, cx| wb.open_new_job(window, cx)))
                    .into_any_element()
            } else {
                button_icon("list-add", "folder-plus", l.t("添加仓库", "Add repository"), BtnKind::Primary)
                    .on_click(cx.listener(|wb, _, _, cx| wb.add_repo(cx)))
                    .into_any_element()
            });

        let count = |f: ListFilter| self.jobs.iter().filter(|j| f.matches(j.status)).count();
        let mut tabs = div().flex().flex_none().gap(px(2.)).px(px(12.)).pt(px(8.)).pb(px(6.));
        for (ix, (f, label)) in [
            (ListFilter::All, l.t("全部", "All")),
            (ListFilter::Active, l.t("进行中", "Active")),
            (ListFilter::Review, l.t("待审查", "Review")),
            (ListFilter::Attention, l.t("异常", "Problems")),
            (ListFilter::Merged, l.t("已合并", "Merged")),
        ]
        .into_iter()
        .enumerate()
        {
            let on = self.filter == f;
            tabs = tabs.child(
                div()
                    .id(("filter", ix))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .h(px(24.))
                    .px(px(9.))
                    .rounded(px(theme::R_CONTROL))
                    .cursor_pointer()
                    .text_size(px(12.5))
                    .when(on, |d| d.bg(c(theme::SEGMENT_BG)).text_color(c(theme::TEXT)).font_weight(FontWeight::MEDIUM))
                    .when(!on, |d| d.text_color(c(theme::MUTED)).hover(|s| s.text_color(c(theme::TEXT))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.filter = f;
                        cx.notify();
                    }))
                    .child(label)
                    .child(div().text_color(c(theme::FAINT)).font_weight(FontWeight::NORMAL).child(count(f).to_string())),
            );
        }

        let selected = self.selected.clone();
        let visible = self.visible_jobs(cx);
        let searching = !self.search.read(cx).text().trim().is_empty();
        let rows: Vec<AnyElement> = visible
            .iter()
            .enumerate()
            .map(|(ix, job)| self.job_row(ix, job, selected.as_deref() == Some(job.job_id.as_str()), cx))
            .collect();
        let empty = rows.is_empty();

        div()
            .w(px(384.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(c(theme::BORDER))
            .child(header)
            .child(tabs)
            .child(
                div()
                    .id("job-list")
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .px(px(8.))
                    .pb(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .children(rows)
                    .when(empty, |d| {
                        d.child(
                            div()
                                .px(px(10.))
                                .py(px(16.))
                                .text_color(c(theme::MUTED))
                                .child(if self.repo.is_none() {
                                    l.t("先在左侧添加一个 git 仓库。", "Add a git repository on the left first.")
                                } else if searching {
                                    l.t("没有匹配的任务。按 Esc 清空搜索。", "No matching jobs. Press Esc to clear the search.")
                                } else if self.filter == ListFilter::All {
                                    l.t("这个仓库还没有任务。按 Ctrl+N 派出第一个。", "No jobs in this repository yet. Press Ctrl+N to dispatch one.")
                                } else {
                                    l.t("这个分类下没有任务。", "No jobs in this view.")
                                }),
                        )
                    }),
            )
    }

    fn job_row(&self, ix: usize, job: &JobRecord, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let title = match job.kind {
            JobKind::Review => format!(
                "{} {}",
                l.t("审查", "Review of"),
                self.jobs
                    .iter()
                    .find(|j| j.job_id == job.target_job_id)
                    .map(format::sort_code)
                    .unwrap_or_else(|| job.target_job_id.clone())
            ),
            _ => format::one_line(&job.prompt, 90),
        };
        let time = if job.status == JobStatus::Running {
            format::elapsed_since(&job.updated_at)
        } else {
            format::when(&job.updated_at)
        };
        let id = job.job_id.clone();
        div()
            .id(("job", ix))
            .flex()
            .gap(px(10.))
            .px(px(10.))
            .py(px(9.))
            .rounded(px(theme::R_CARD))
            .cursor_pointer()
            .when(selected, |d| d.bg(c(theme::SELECTED)))
            .when(!selected, |d| d.hover(|s| s.bg(c(theme::HOVER))))
            .on_click(cx.listener(move |wb, _, _, cx| wb.select_job(id.clone(), cx)))
            .child(div().pt(px(2.)).child(glyph(format::glyph_name(job), 16.)))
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
                            .child(grow().truncate().font_weight(FontWeight::MEDIUM).child(title))
                            .child(div().flex_none().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(time)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme::TEXT_SM))
                            .text_color(c(theme::MUTED))
                            .child(brand(job.vendor, 13.))
                            .child(div().flex_none().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_XS)).text_color(c(theme::FAINT)).child(format::sort_code(job)))
                            .child(grow().truncate().child(self.row_meta(job))),
                    ),
            )
            .into_any_element()
    }

    fn row_meta(&self, job: &JobRecord) -> String {
        let l = self.lang;
        let words = format::status_words(job, l);
        match job.status {
            JobStatus::Running => format!("{words} · {}", format::turn(job.turn_count.max(1), l)),
            JobStatus::Blocked if !job.blocked_patch_path.is_empty() => {
                let reason = job.blocked_reason.trim_start_matches("Safety hard block: ");
                format!("{words} · {}", format::one_line(reason, 60))
            }
            JobStatus::Failed => match job.test_exit_code {
                Some(code) if code != 0 => format!("{} · {} {code}", l.t("测试失败", "Tests failed"), l.t("退出码", "exit")),
                _ => format!("{words} · {}", format::one_line(&job.error, 60)),
            },
            _ => {
                let mut parts = vec![words.to_string()];
                if let Some((a, d)) = diff_totals(&job.diff_stat) {
                    parts.push(format!("+{a} −{d}"));
                }
                if job.kind == JobKind::Delegate {
                    if let Some(code) = job.test_exit_code {
                        parts.push(if code == 0 { l.t("测试通过", "tests pass").into() } else { format!("{} {code}", l.t("测试", "tests")) });
                    }
                }
                parts.join(" · ")
            }
        }
    }

    // --- detail ---

    fn render_detail_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = if let Some(form) = self.render_composer(window, cx) {
            form
        } else if let Some(job) = self.detail.as_ref().map(|d| d.job.clone()) {
            self.render_detail(&job, cx).into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .size_full()
                .child(header_bar())
                .when_some(self.render_notice(cx), |d, n| d.child(n))
                .child(
                    div()
                        .p(px(36.))
                        .text_color(c(theme::MUTED))
                        .child(self.lang.t("在左边选一个任务，或者按 Ctrl+N 派活。", "Pick a job on the left, or press Ctrl+N to dispatch one.")),
                )
                .into_any_element()
        };
        div().flex_1().min_w(px(0.)).h_full().flex().flex_col().child(body)
    }

    fn render_detail(&mut self, job: &JobRecord, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let repo_name = self.repo_detail().map(|r| r.name.clone()).unwrap_or_default();
        let breadcrumb = header_bar()
            .px(px(24.))
            .child(div().text_color(c(theme::MUTED)).child(repo_name))
            .child(icon("chevron-right", 13., theme::DISABLED))
            .child(div().text_color(c(theme::MUTED)).child(if job.kind == JobKind::Review { l.t("审查", "Reviews") } else { l.t("任务", "Jobs") }))
            .child(icon("chevron-right", 13., theme::DISABLED))
            .child(div().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::TEXT_2)).child(format::sort_code(job)))
            .child(grow())
            .child(div().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_XS)).text_color(c(theme::FAINT)).child(job.job_id.clone()));

        let mut tabs: Vec<(DetailTab, String, String)> = vec![(DetailTab::Log, l.t("日志", "Log").into(), String::new())];
        if job.kind == JobKind::Review {
            tabs.push((DetailTab::Findings, l.t("审查意见", "Findings").into(), String::new()));
        }
        if job.kind == JobKind::Delegate {
            let blocked_patch = job.status == JobStatus::Blocked && !job.blocked_patch_path.is_empty();
            let stat = diff_totals(&job.diff_stat).map(|(a, d)| format!("+{a} −{d}")).unwrap_or_default();
            tabs.push((
                DetailTab::Diff,
                if blocked_patch { l.t("被拦下的改动", "Blocked changes").into() } else { l.t("改动", "Changes").into() },
                stat,
            ));
            let tests = match job.test_exit_code {
                Some(0) => l.t("通过", "pass").to_string(),
                Some(code) => format!("{} {code}", l.t("退出码", "exit")),
                None => String::new(),
            };
            tabs.push((DetailTab::Tests, l.t("测试", "Tests").into(), tests));
        }
        let turns = self.detail.as_ref().map(|d| d.turns.len()).unwrap_or(0);
        tabs.push((DetailTab::Turns, l.t("回合", "Turns").into(), turns.to_string()));

        let mut tab_bar = div().flex().flex_none().items_end().gap(px(20.)).border_b_1().border_color(c(theme::BORDER));
        for (ix, (tab, label, extra)) in tabs.into_iter().enumerate() {
            let on = self.tab == tab;
            tab_bar = tab_bar.child(
                div()
                    .id(("tab", ix))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .pb(px(8.))
                    .cursor_pointer()
                    .when(on, |d| d.border_b_2().border_color(c(theme::INK)).text_color(c(theme::TEXT)).font_weight(FontWeight::MEDIUM))
                    .when(!on, |d| d.text_color(c(theme::MUTED)).hover(|s| s.text_color(c(theme::TEXT))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.tab = tab;
                        if tab == DetailTab::Diff {
                            wb.ensure_diff(cx);
                        }
                        cx.notify();
                    }))
                    .child(label)
                    .when(!extra.is_empty(), |d| d.child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).font_weight(FontWeight::NORMAL).child(extra))),
            );
        }
        if self.tab == DetailTab::Log {
            let raw = self.raw_log;
            tab_bar = tab_bar.child(grow()).child(
                div().pb(px(6.)).child(
                    segmented()
                        .child(segment("log-parsed", l.t("解析", "Parsed"), !raw).on_click(cx.listener(|wb, _, _, cx| {
                            wb.raw_log = false;
                            cx.notify();
                        })))
                        .child(segment("log-raw", l.t("原始", "Raw"), raw).on_click(cx.listener(|wb, _, _, cx| {
                            wb.raw_log = true;
                            cx.notify();
                        }))),
                ),
            );
        }

        let tab_body: AnyElement = match self.tab {
            DetailTab::Log => self.render_log(job, cx).into_any_element(),
            DetailTab::Diff => self.render_diff(cx).into_any_element(),
            DetailTab::Tests => self.render_tests(job).into_any_element(),
            DetailTab::Turns => self.render_turns().into_any_element(),
            DetailTab::Findings => self.render_findings(job).into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(breadcrumb)
            .when_some(self.render_notice(cx), |d, n| d.child(n))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(18.))
                    .px(px(36.))
                    .pt(px(22.))
                    .pb(px(16.))
                    .child(self.title_block(job))
                    .child(self.stepper(job))
                    .when_some(self.review_note(job, cx), |d, n| d.child(n))
                    .when_some(self.state_callout(job), |d, n| d.child(n))
                    .when_some(self.render_merge_panel(cx), |d, m| d.child(m))
                    .child(tab_bar)
                    .child(div().flex_1().min_h(px(0.)).flex().flex_col().child(tab_body)),
            )
            .child(self.render_actions(job, cx))
    }

    fn title_block(&self, job: &JobRecord) -> impl IntoElement {
        let l = self.lang;
        let first_line = job.prompt.lines().find(|s| !s.trim().is_empty()).unwrap_or("").trim().to_string();
        let title = match job.kind {
            JobKind::Review => format!(
                "{} {}",
                l.t("审查", "Review of"),
                self.jobs.iter().find(|j| j.job_id == job.target_job_id).map(|j| format::one_line(&j.prompt, 60)).unwrap_or_else(|| job.target_job_id.clone())
            ),
            _ => first_line.clone(),
        };
        let rest = if job.kind == JobKind::Review {
            job.prompt.trim().to_string()
        } else {
            job.prompt.trim().strip_prefix(first_line.as_str()).unwrap_or("").trim().to_string()
        };

        let mut chips = div().flex().flex_wrap().gap(px(6.));
        chips = chips
            .child(chip().child(glyph(format::glyph_name(job), 13.)).child(format::status_words(job, l)))
            .child(chip().child(brand(job.vendor, 13.)).child(format::vendor_name(job.vendor)));
        if !job.branch_name.is_empty() {
            chips = chips.child(
                chip()
                    .child(icon("git-branch", 13., theme::MUTED))
                    .child(div().font_family(theme::FONT_MONO).child(job.branch_name.clone()))
                    .child(div().text_color(c(theme::FAINT)).child(format!("← {}", job.base_branch))),
            );
        }
        let last_turn = self.detail.as_ref().and_then(|d| d.turns.last());
        let took = match job.status {
            JobStatus::Running => format!("{} {}", l.t("已运行", "running"), format::elapsed_since(&job.updated_at)),
            _ => last_turn
                .filter(|t| t.duration_sec > 0.0)
                .map(|t| format!("{} {}", l.t("用时", "took"), format::duration(t.duration_sec as i64)))
                .unwrap_or_default(),
        };
        let turn = format::turn(job.turn_count.max(1), l);
        chips = chips.child(chip().child(if took.is_empty() { turn } else { format!("{turn} · {took}") }));
        let total_in = job.total_input_tokens + job.total_cache_read_tokens;
        if total_in > 0 || job.total_output_tokens > 0 {
            let cache = format::cache_ratio(job.total_input_tokens, job.total_cache_read_tokens)
                .map(|p| format!(" · {} {p}%", l.t("缓存", "cache")))
                .unwrap_or_default();
            chips = chips.child(chip().child(format!(
                "{} {}{cache} · {} {}",
                l.t("输入", "in"),
                format::tokens(total_in),
                l.t("输出", "out"),
                format::tokens(job.total_output_tokens)
            )));
        }

        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .child(div().text_size(px(theme::TEXT_TITLE)).line_height(px(28.)).font_weight(FontWeight::SEMIBOLD).line_clamp(2).child(title))
            .when(!rest.is_empty(), |d| d.child(div().text_color(c(theme::MUTED)).line_clamp(3).child(rest)))
            .child(chips)
    }

    fn stepper(&self, job: &JobRecord) -> impl IntoElement {
        let l = self.lang;
        let tests_ran = job.test_exit_code.is_some();
        let safety_block = job.status == JobStatus::Blocked && !job.blocked_patch_path.is_empty();
        let reviews = self.detail.as_ref().map(|d| d.reviews.len()).unwrap_or(0);
        let mut steps: Vec<(&'static str, String, StepState)> = Vec::new();

        if job.kind == JobKind::Delegate {
            let cur: usize = match job.status {
                JobStatus::Queued => 0,
                JobStatus::Running | JobStatus::Cancelled => 2,
                JobStatus::Blocked if safety_block => 3,
                JobStatus::Blocked => 5,
                JobStatus::Failed if tests_ran && job.test_exit_code != Some(0) => 4,
                JobStatus::Failed => 2,
                JobStatus::AwaitingReview | JobStatus::Completed => 5,
                JobStatus::Merged => 7,
            };
            let failed = matches!(job.status, JobStatus::Failed) || safety_block;
            let state = |i: usize| -> StepState {
                if i == 4 && !tests_ran && i < cur {
                    return StepState::Skipped;
                }
                if i < cur {
                    StepState::Done
                } else if i == cur {
                    if failed { StepState::Failed } else { StepState::Now }
                } else {
                    StepState::Todo
                }
            };
            let last_turn = self.detail.as_ref().and_then(|d| d.turns.last());
            let agent_sub = match job.status {
                JobStatus::Running => format::elapsed_since(&job.updated_at),
                JobStatus::Cancelled => l.t("已取消", "cancelled").into(),
                _ => last_turn.filter(|t| t.duration_sec > 0.0).map(|t| format::duration(t.duration_sec as i64)).unwrap_or_default(),
            };
            steps.push((l.t("排队", "Queued"), format::when(&job.created_at), state(0)));
            steps.push((l.t("工作区", "Slot"), if cur >= 1 { format!("{} {}", job.vendor.as_str(), l.t("槽位", "slot")) } else { String::new() }, state(1)));
            steps.push((l.t("代理执行", "Agent"), agent_sub, state(2)));
            steps.push((l.t("安全扫描", "Safety"), if safety_block { l.t("拦下", "blocked").into() } else if cur > 3 { l.t("通过", "passed").into() } else { String::new() }, state(3)));
            steps.push((
                l.t("测试", "Tests"),
                match job.test_exit_code {
                    Some(0) => l.t("通过", "passed").into(),
                    Some(code) => format!("{} {code}", l.t("退出码", "exit")),
                    None if cur > 4 => l.t("未配置", "none").into(),
                    None => String::new(),
                },
                state(4),
            ));
            steps.push((
                if job.status == JobStatus::Blocked && !safety_block { l.t("等你回答", "Your answer") } else { l.t("待你审查", "Your review") },
                if reviews > 0 { format!("{} {reviews}", l.t("已有审查", "reviews")) } else { String::new() },
                state(5),
            ));
            steps.push((
                l.t("合并", "Merge"),
                if job.status == JobStatus::Merged { format::when(&job.updated_at) } else { format!("{} {}", l.t("到", "into"), job.base_branch) },
                state(6),
            ));
        } else {
            let cur = match job.status {
                JobStatus::Queued => 0,
                JobStatus::Running => 1,
                _ => 3,
            };
            let failed = matches!(job.status, JobStatus::Failed | JobStatus::Cancelled);
            let read = if job.kind == JobKind::Review { l.t("审查代码", "Reviewing") } else { l.t("阅读代码", "Reading") };
            for (i, title) in [l.t("排队", "Queued"), read, l.t("回复", "Reply")].into_iter().enumerate() {
                let st = if failed && i == 2 {
                    StepState::Failed
                } else if i < cur {
                    StepState::Done
                } else if i == cur {
                    StepState::Now
                } else {
                    StepState::Todo
                };
                let sub = match i {
                    0 => format::when(&job.created_at),
                    1 if job.status == JobStatus::Running => format::elapsed_since(&job.updated_at),
                    2 if job.status.is_terminal() => format::when(&job.updated_at),
                    _ => String::new(),
                };
                steps.push((title, sub, st));
            }
        }

        let n = steps.len();
        let progress = steps.iter().position(|s| matches!(s.2, StepState::Now | StepState::Failed)).unwrap_or(n - 1);
        let accent = match job.status {
            JobStatus::Queued | JobStatus::Running => theme::BLUE,
            JobStatus::AwaitingReview => theme::AMBER,
            JobStatus::Blocked if !safety_block => theme::AMBER,
            JobStatus::Blocked | JobStatus::Failed => theme::RED,
            JobStatus::Cancelled => theme::DISABLED,
            JobStatus::Completed | JobStatus::Merged => theme::INK,
        };

        let mut row = div().flex().w_full();
        for (title, sub, st) in steps {
            let dot = match st {
                StepState::Done => div().size(px(18.)).rounded_full().bg(c(theme::INK)).flex().items_center().justify_center().child(icon("check", 11., 0xFFFFFF)),
                StepState::Now | StepState::Failed => {
                    let color = if st == StepState::Failed { theme::RED } else { accent };
                    div()
                        .size(px(18.))
                        .rounded_full()
                        .bg(c(theme::BG))
                        .border_2()
                        .border_color(c(color))
                        .shadow(vec![BoxShadow {
                            color: Hsla::from(c(color)).opacity(0.14),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(0.),
                            spread_radius: px(4.),
                            inset: false,
                        }])
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(6.)).rounded_full().bg(c(color)))
                }
                StepState::Skipped => div().size(px(18.)).rounded_full().bg(c(theme::SUBTLE)).border_1().border_color(c(theme::BORDER_CONTROL)),
                StepState::Todo => div().size(px(18.)).rounded_full().bg(c(theme::BG)).border_1().border_color(c(0xD5D6DB)),
            };
            let quiet = matches!(st, StepState::Todo | StepState::Skipped);
            row = row.child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(dot)
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.5))
                            .font_weight(if quiet { FontWeight::NORMAL } else { FontWeight::MEDIUM })
                            .text_color(c(if quiet { theme::FAINT } else { theme::TEXT }))
                            .child(title),
                    )
                    .child(div().truncate().text_size(px(theme::TEXT_XS)).text_color(c(theme::FAINT)).child(if sub.is_empty() { "\u{00a0}".to_string() } else { sub })),
            );
        }

        // The signature move: the progress line springs forward as the job advances. The id is
        // per job, so switching between jobs never animates.
        let track = div()
            .absolute()
            .top(px(8.25))
            .left(px(9.))
            .h(px(1.5))
            .w(relative((n - 1) as f32 / n as f32))
            .bg(c(theme::BORDER_CONTROL));
        let fill = div()
            .absolute()
            .top(px(8.25))
            .left(px(9.))
            .h(px(1.5))
            .bg(c(theme::INK))
            .with_spring(
                SharedString::from(format!("progress-{}", job.job_id)),
                SpringAnimation::new(SpringConfig::new(260.0, 28.0, 1.0)).to(progress as f32),
                move |el, v: f32| el.w(relative(v.max(0.0) / n as f32)),
            );
        div().relative().flex_none().w_full().child(track).child(fill).child(row)
    }

    fn review_note(&self, job: &JobRecord, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        if job.kind != JobKind::Delegate {
            return None;
        }
        let review = self.detail.as_ref()?.reviews.last()?.clone();
        let (headline, detail) = match review.status {
            JobStatus::Queued | JobStatus::Running => (format!("{} {}", format::vendor_name(review.vendor), l.t("正在审查…", "is reviewing…")), String::new()),
            JobStatus::Completed => {
                let findings = review
                    .structured
                    .as_ref()
                    .and_then(|s| s.get("findings"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let blockers = findings.iter().filter(|f| f.get("severity").and_then(Value::as_str) == Some("blocker")).count();
                let others = findings.len() - blockers;
                (
                    format!(
                        "{} {}",
                        format::vendor_name(review.vendor),
                        match format::review_verdict(&review) {
                            Some(true) => l.t("审查：通过", "review: approve"),
                            Some(false) => l.t("审查：要求修改", "review: changes requested"),
                            None => l.t("审查已完成", "review finished"),
                        }
                    ),
                    format!("{blockers} {} · {others} {}", l.t("个阻塞", "blocking"), l.t("条建议", "suggestions")),
                )
            }
            _ => (format!("{} {}", format::vendor_name(review.vendor), l.t("审查没有完成", "review did not finish")), review.error.clone()),
        };
        let rid = review.job_id.clone();
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(10.))
                .px(px(12.))
                .py(px(9.))
                .rounded(px(theme::R_CARD))
                .border_1()
                .border_color(c(theme::BORDER_CHIP))
                .bg(c(theme::SUBTLE))
                .child(brand(review.vendor, 16.))
                .child(div().flex_none().font_weight(FontWeight::MEDIUM).child(headline))
                .child(grow().truncate().text_color(c(theme::MUTED)).child(detail))
                .child(
                    div()
                        .id("open-review")
                        .flex_none()
                        .cursor_pointer()
                        .text_color(c(theme::BLUE))
                        .font_weight(FontWeight::MEDIUM)
                        .hover(|s| s.text_color(c(theme::BLUE_INK)))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            wb.tab = DetailTab::Findings;
                            wb.select_job(rid.clone(), cx);
                        }))
                        .child(l.t("查看意见", "Open review")),
                )
                .into_any_element(),
        )
    }

    fn state_callout(&self, job: &JobRecord) -> Option<AnyElement> {
        let l = self.lang;
        // Title in the tone's colour; the details in calm body text.
        let body = |title: String, lines: Vec<String>| {
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .children(lines.into_iter().filter(|s| !s.trim().is_empty()).map(|s| div().text_color(c(theme::TEXT_2)).child(s)))
        };
        match job.status {
            JobStatus::Blocked if !job.blocked_patch_path.is_empty() => Some(
                callout(
                    Tone::Danger,
                    body(
                        l.t("安全扫描拦下了这次改动", "The safety scan blocked these changes").into(),
                        vec![
                            job.blocked_reason.trim_start_matches("Safety hard block: ").to_string(),
                            l.t(
                                "改动没有提交，原样保存在 blocked.patch，可以在「被拦下的改动」里查看。确认无害后可以应用，否则放弃。",
                                "Nothing was committed; the changes are kept in blocked.patch (see “Blocked changes”). Apply them once you are sure they are safe, or discard them.",
                            )
                            .into(),
                        ],
                    ),
                )
                .into_any_element(),
            ),
            JobStatus::Blocked => Some(callout(Tone::Warn, body(l.t("代理在等你回答", "The agent is waiting for your answer").into(), vec![job.blocked_reason.clone()])).into_any_element()),
            JobStatus::Failed => {
                let mut lines = vec![job.error.clone()];
                if let Some(code) = job.test_exit_code.filter(|c| *c != 0) {
                    lines.push(format!("{} {code}{}", l.t("测试命令退出码", "The test command exited with"), l.t("，输出见「测试」。", "; see “Tests”.")));
                }
                Some(callout(Tone::Danger, body(l.t("这个任务失败了", "This job failed").into(), lines)).into_any_element())
            }
            _ if !job.warnings.is_empty() => Some(callout(Tone::Warn, body(l.t("提醒", "Heads-up").into(), job.warnings.clone())).into_any_element()),
            _ => None,
        }
    }

    fn render_log(&mut self, job: &JobRecord, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let raw = self.raw_log;
        let mut list = div().flex().flex_col();
        if self.log.is_empty() {
            list = list.child(div().py(px(14.)).text_color(c(theme::MUTED)).child(match job.status {
                JobStatus::Queued => l.t("排队中：这家代理正在做别的任务，轮到后日志会实时出现在这里。", "Queued: this vendor is busy; the log appears here live once it starts."),
                _ => l.t("还没有输出。", "No output yet."),
            }));
        }
        // Lines read back from the stored log have no time; live lines do.
        let has_time = self.log.iter().any(|line| !line.ts.is_empty());
        for line in &self.log {
            if raw {
                list = list.child(div().py(px(3.)).font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::TEXT_2)).child(line.raw.clone()));
                continue;
            }
            let is_code = matches!(line.kind.as_ref(), "command_execution" | "file_change" | "tool_use" | "init" | "raw" | "json");
            let text = line.text.clone();
            let content: AnyElement = if is_code {
                // An inline chip that hugs its text and still wraps when long.
                div()
                    .flex()
                    .child(
                        div()
                            .min_w(px(0.))
                            .px(px(6.))
                            .rounded(px(4.))
                            .bg(c(theme::CODE_BG))
                            .font_family(theme::FONT_MONO)
                            .text_size(px(theme::TEXT_SM))
                            .text_color(c(theme::TEXT_2))
                            .child(text),
                    )
                    .into_any_element()
            } else {
                div().text_color(c(if line.kind == "error" { theme::RED_INK } else { theme::TEXT })).child(text).into_any_element()
            };
            list = list.child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(14.))
                    .py(px(7.))
                    .border_b_1()
                    .border_color(c(theme::BORDER_SOFT))
                    .when(has_time, |d| {
                        d.child(div().w(px(60.)).flex_none().pt(px(1.)).font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(line.ts.clone()))
                    })
                    .child(div().w(px(40.)).flex_none().pt(px(1.)).text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(kind_label(&line.kind, l)))
                    .child(grow().child(content)),
            );
        }
        if job.status == JobStatus::Running && !raw {
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .py(px(9.))
                    .text_color(c(theme::MUTED))
                    .child(div().size(px(6.)).rounded_full().bg(c(theme::BLUE)))
                    .child(format!("{} {}", format::vendor_name(job.vendor), l.t("正在工作", "is working"))),
            );
        }
        let follow = self.follow_log;
        div()
            .relative()
            .flex_1()
            .min_h(px(0.))
            .child(
                div()
                    .id("log")
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .on_scroll(cx.listener(|wb, ev: &ScrollEvent, window, cx| {
                        let dy = ev.delta.pixel_delta(window.line_height()).y;
                        if dy > px(0.) {
                            wb.follow_log = false;
                        } else {
                            let off = wb.log_scroll.offset().y;
                            let max = wb.log_scroll.max_offset().y;
                            if (off + max).abs() < px(24.) {
                                wb.follow_log = true;
                            }
                        }
                        cx.notify();
                    }))
                    .child(list),
            )
            .when(!follow, |d| {
                d.child(
                    div().absolute().bottom(px(10.)).right(px(0.)).child(
                        button("follow", l.t("回到最新", "Jump to latest"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                            wb.follow_log = true;
                            wb.log_scroll.scroll_to_bottom();
                            cx.notify();
                        })),
                    ),
                )
            })
    }

    fn render_tests(&self, job: &JobRecord) -> impl IntoElement {
        let l = self.lang;
        let (title, tone) = match job.test_exit_code {
            Some(0) => (l.t("测试通过", "Tests passed").to_string(), Tone::Success),
            Some(code) => (format!("{} · {} {code}", l.t("测试失败", "Tests failed"), l.t("退出码", "exit")), Tone::Danger),
            None => (
                l.t("这一回合没有跑测试：仓库的 .parley.toml 没配置 test_cmd，或回合被取消、被拦下。", "No tests ran this turn: .parley.toml has no test_cmd, or the turn was cancelled or blocked.").to_string(),
                Tone::Neutral,
            ),
        };
        div()
            .id("tests")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .pt(px(12.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(callout(tone, div().child(title)))
            .when(!job.test_output.is_empty(), |d| {
                d.child(
                    div()
                        .p(px(12.))
                        .rounded(px(theme::R_CARD))
                        .bg(c(theme::SUBTLE))
                        .border_1()
                        .border_color(c(theme::BORDER))
                        .font_family(theme::FONT_MONO)
                        .text_size(px(theme::TEXT_SM))
                        .text_color(c(theme::TEXT_2))
                        .child(job.test_output.clone()),
                )
            })
    }

    fn render_turns(&self) -> impl IntoElement {
        let l = self.lang;
        let turns = self.detail.as_ref().map(|d| d.turns.clone()).unwrap_or_default();
        let mut list = div().flex().flex_col().gap(px(10.)).pt(px(12.));
        for t in turns.iter().rev() {
            let reply = t
                .structured
                .as_ref()
                .and_then(|s| s.get("summary").or_else(|| s.get("stance")))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| t.raw_text.clone());
            list = list.child(
                div()
                    .rounded(px(theme::R_CARD))
                    .border_1()
                    .border_color(c(theme::BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(12.))
                            .py(px(8.))
                            .border_b_1()
                            .border_color(c(theme::BORDER))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(format::turn(t.turn_no, l)))
                            .child(grow().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(format!(
                                "{} · {} · {} {} · {} {}",
                                format::when(&t.started_at),
                                format::duration(t.duration_sec as i64),
                                l.t("输入", "in"),
                                format::tokens(t.input_tokens + t.cache_read_tokens),
                                l.t("输出", "out"),
                                format::tokens(t.output_tokens)
                            )))
                            .when(!t.commit_sha.is_empty(), |d| d.child(code(t.commit_sha.chars().take(8).collect::<String>()))),
                    )
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(10.))
                            .flex()
                            .flex_col()
                            .gap(px(4.))
                            .child(field_label(l.t("发给代理的完整指令（原文）", "Full prompt sent to the agent (verbatim)")))
                            .child(div().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::TEXT_2)).child(t.prompt.clone())),
                    )
                    .when(!reply.is_empty(), |d| {
                        d.child(
                            div()
                                .px(px(12.))
                                .py(px(10.))
                                .border_t_1()
                                .border_color(c(theme::BORDER_SOFT))
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(field_label(l.t("代理的回复（原文）", "Agent reply (verbatim)")))
                                .child(div().child(reply)),
                        )
                    }),
            );
        }
        if turns.is_empty() {
            list = list.child(div().text_color(c(theme::MUTED)).child(l.t("还没有回合。", "No turns yet.")));
        }
        div().id("turns").flex_1().min_h(px(0.)).overflow_y_scroll().child(list)
    }

    fn render_findings(&self, job: &JobRecord) -> impl IntoElement {
        let l = self.lang;
        let s = job.structured.clone().unwrap_or(Value::Null);
        let summary = s.get("summary").and_then(Value::as_str).unwrap_or(job.raw_text.as_str()).to_string();
        let findings = s.get("findings").and_then(Value::as_array).cloned().unwrap_or_default();
        let (tone, verdict) = match format::review_verdict(job) {
            Some(true) => (Tone::Success, l.t("通过", "Approve")),
            Some(false) => (Tone::Danger, l.t("要求修改", "Request changes")),
            None => (Tone::Neutral, l.t("没有给出结论", "No verdict")),
        };
        let mut list = div().flex().flex_col().gap(px(8.)).pt(px(12.));
        list = list.child(callout(tone, div().flex().flex_col().gap(px(2.)).child(div().font_weight(FontWeight::SEMIBOLD).child(verdict)).child(div().child(summary))));
        for f in findings {
            let sev = f.get("severity").and_then(Value::as_str).unwrap_or("").to_string();
            let (glyph_name, sev_label) = match sev.as_str() {
                "blocker" => ("failed", l.t("阻塞", "Blocker")),
                "warning" => ("review", l.t("建议修改", "Warning")),
                _ => ("queued", l.t("小问题", "Nit")),
            };
            let loc = format!("{}:{}", f.get("file").and_then(Value::as_str).unwrap_or(""), f.get("line").and_then(Value::as_i64).unwrap_or(0));
            list = list.child(
                div()
                    .p(px(12.))
                    .rounded(px(theme::R_CARD))
                    .border_1()
                    .border_color(c(theme::BORDER))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().flex().items_center().gap(px(8.)).child(glyph(glyph_name, 14.)).child(div().font_weight(FontWeight::MEDIUM).child(sev_label)).child(code(loc)))
                    .child(div().child(f.get("issue").and_then(Value::as_str).unwrap_or("").to_string()))
                    .child(div().text_color(c(theme::MUTED)).child(format!("{}{}", l.t("建议：", "Suggestion: "), f.get("suggestion").and_then(Value::as_str).unwrap_or("")))),
            );
        }
        div().id("findings").flex_1().min_h(px(0.)).overflow_y_scroll().child(list)
    }

    // --- actions ---

    fn render_actions(&mut self, job: &JobRecord, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let busy = self.busy.is_some();
        let mut left = div().flex().items_center().gap(px(8.));
        let mut right = div().flex().items_center().gap(px(8.));
        let id = job.job_id.clone();
        if !job.worktree_path.is_empty() && job.kind == JobKind::Delegate {
            let path = job.worktree_path.clone();
            let label = format!("{} {}", format::vendor_name(job.vendor), l.t("工作区", "slot"));
            right = right.child(
                button_icon("act-term", "terminal", l.t("工作区终端", "Slot terminal"), BtnKind::Secondary)
                    .on_click(cx.listener(move |wb, _, window, cx| {
                        let (p, lb) = (path.clone(), label.clone());
                        wb.terminals.update(cx, |t, cx| t.open_shell(p.into(), lb, window, cx));
                        wb.view = MainView::Terminal;
                        cx.notify();
                    })),
            );
        }
        match job.status {
            JobStatus::Queued | JobStatus::Running => {
                left = left.child(self.two_step("cancel", l.t("取消任务", "Cancel job"), l.t("确认取消", "Confirm cancel"), &id, cx, |wb, id, cx| {
                    let engine = Workbench::engine(cx);
                    wb.run_async(cx, async move { engine.cancel_job(&id).await }, |wb, res, _| {
                        if let Err(e) = res {
                            wb.notify_user(Tone::Danger, e);
                        }
                    });
                }));
            }
            JobStatus::AwaitingReview | JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled if job.kind == JobKind::Delegate => {
                left = left.child(self.two_step("delete", l.t("删除记录", "Delete record"), l.t("确认删除", "Confirm delete"), &id, cx, |wb, id, cx| wb.delete_job(id, cx)));
                let v = job.vendor;
                // A failed or cancelled job is usually followed up, not merged: the follow-up
                // becomes the primary action and merging stays available as a secondary one.
                let went_wrong = matches!(job.status, JobStatus::Failed | JobStatus::Cancelled);
                let (resume_kind, merge_kind) = if went_wrong { (BtnKind::Primary, BtnKind::Secondary) } else { (BtnKind::Secondary, BtnKind::Primary) };
                let resume = button("act-resume", if went_wrong { l.t("让代理修复", "Ask the agent to fix it") } else { l.t("继续追问", "Follow up") }, resume_kind).on_click({
                    let id = id.clone();
                    cx.listener(move |wb, _, window, cx| wb.open_resume(id.clone(), window, cx))
                });
                let review = button("act-review", l.t("请别家审查", "Ask for review"), BtnKind::Secondary).on_click({
                    let id = id.clone();
                    cx.listener(move |wb, _, window, cx| wb.open_review(id.clone(), v, window, cx))
                });
                let merge = button_icon("act-merge", "git-merge", format!("{} {}", l.t("合并到", "Merge into"), job.base_branch), merge_kind).on_click({
                    let id = id.clone();
                    cx.listener(move |wb, _, _, cx| wb.open_merge(id.clone(), cx))
                });
                // While the merge preview card is open, its own button is the one primary action.
                let merge_open = self.merge.as_ref().is_some_and(|m| m.job_id == job.job_id);
                right = if went_wrong { right.child(review).when(!merge_open, |r| r.child(merge)).child(resume) } else { right.child(resume).child(review).when(!merge_open, |r| r.child(merge)) };
            }
            JobStatus::Blocked => {
                left = left.child(self.two_step("discard", l.t("放弃这次改动", "Discard changes"), l.t("确认放弃（补丁会保留）", "Confirm discard (patch kept)"), &id, cx, |wb, id, cx| {
                    wb.unblock(id, UnblockAction::Discard, cx)
                }));
                right = right.child(
                    button(
                        "act-resume",
                        if job.blocked_patch_path.is_empty() { l.t("回答并继续", "Answer and continue") } else { l.t("让代理改正", "Ask the agent to fix it") },
                        BtnKind::Secondary,
                    )
                    .on_click({
                        let id = id.clone();
                        cx.listener(move |wb, _, window, cx| wb.open_resume(id.clone(), window, cx))
                    }),
                );
                if !job.blocked_patch_path.is_empty() {
                    right = right.child(self.two_step("apply", l.t("我已检查，应用补丁", "Reviewed — apply patch"), l.t("确认应用补丁", "Confirm apply"), &id, cx, |wb, id, cx| {
                        wb.unblock(id, UnblockAction::ApplyPatch, cx)
                    }));
                }
            }
            JobStatus::Merged => {
                left = left.child(self.two_step("delete", l.t("删除记录", "Delete record"), l.t("确认删除", "Confirm delete"), &id, cx, |wb, id, cx| wb.delete_job(id, cx)));
                if !job.session_cleaned {
                    right = right.child(button("act-clean", l.t("清理代理会话", "Clean up agent session"), BtnKind::Secondary).on_click({
                        let id = id.clone();
                        cx.listener(move |wb, _, _, cx| {
                            let engine = Workbench::engine(cx);
                            let id = id.clone();
                            wb.run_async(cx, async move { engine.cleanup_job_session(&id).await }, |wb, res, _| match res {
                                Ok(r) if r.cleaned => wb.notify_user(Tone::Success, wb.lang.t("代理会话已清理。", "Agent session cleaned up.")),
                                Ok(r) => wb.notify_user(Tone::Danger, format!("{} {}", r.reason, r.stderr)),
                                Err(e) => wb.notify_user(Tone::Danger, e),
                            });
                        })
                    }));
                }
            }
            _ => {
                left = left.child(self.two_step("delete", l.t("删除记录", "Delete record"), l.t("确认删除", "Confirm delete"), &id, cx, |wb, id, cx| wb.delete_job(id, cx)));
            }
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(36.))
            .py(px(12.))
            .border_t_1()
            .border_color(c(theme::BORDER))
            .child(left)
            .child(grow().when(busy, |d| d.text_color(c(theme::MUTED)).child(l.t("处理中…", "Working…"))))
            .child(right)
    }

    /// Destructive actions take two clicks: the second, on a solid red button, confirms.
    fn two_step(
        &self,
        key: &'static str,
        label: &'static str,
        confirm_label: &'static str,
        job_id: &str,
        cx: &mut Context<Self>,
        run: impl Fn(&mut Workbench, String, &mut Context<Workbench>) + 'static,
    ) -> AnyElement {
        let confirm_key = format!("{key}:{job_id}");
        let armed = self.confirm.as_deref() == Some(confirm_key.as_str());
        let id = job_id.to_string();
        let destructive = matches!(key, "cancel" | "discard" | "delete");
        if armed {
            button(SharedString::from(format!("act-{key}")), confirm_label, if destructive { BtnKind::Confirm } else { BtnKind::Primary })
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.confirm = None;
                    run(wb, id.clone(), cx);
                    cx.notify();
                }))
                .into_any_element()
        } else {
            button(SharedString::from(format!("act-{key}")), label, if destructive { BtnKind::Danger } else { BtnKind::Secondary })
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.confirm = Some(confirm_key.clone());
                    cx.notify();
                }))
                .into_any_element()
        }
    }

    fn delete_job(&mut self, id: String, cx: &mut Context<Self>) {
        match Self::engine(cx).delete_job(&id) {
            Ok(_) => {
                if self.selected.as_deref() == Some(id.as_str()) {
                    self.selected = None;
                    self.detail = None;
                }
                self.reload_jobs(cx);
            }
            Err(e) => self.notify_user(Tone::Danger, e.to_string()),
        }
    }

    fn unblock(&mut self, id: String, action: UnblockAction, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        self.busy = Some("unblock".into());
        self.run_async(cx, async move { engine.unblock_job(&id, action).await }, |wb, res, cx| {
            wb.busy = None;
            match res {
                Ok(_) => {
                    wb.diff_key = None;
                    wb.reload_jobs(cx);
                    wb.reload_detail(false, cx);
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
    }

    // --- merge ---

    fn open_merge(&mut self, id: String, cx: &mut Context<Self>) {
        self.merge = Some(MergePanel { job_id: id.clone(), preview: Load::Loading, delete_branch: true, cleanup: true });
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.preview_merge(&id).await }, |wb, res, _| {
            if let Some(m) = wb.merge.as_mut() {
                m.preview = match res {
                    Ok(p) => Load::Ready(p),
                    Err(e) => Load::Failed(e),
                };
            }
        });
    }

    fn render_merge_panel(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let m = self.merge.as_ref()?;
        if self.selected.as_deref() != Some(m.job_id.as_str()) {
            return None;
        }
        let mut panel = div()
            .flex()
            .flex_none()
            .flex_col()
            .gap(px(8.))
            .p(px(14.))
            .rounded(px(theme::R_CARD))
            .border_1()
            .border_color(c(theme::BORDER_CONTROL))
            .bg(c(theme::BG))
            .shadow_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(icon("git-merge", 15., theme::TEXT))
                    .child(grow().font_weight(FontWeight::SEMIBOLD).child(l.t("合并预检 · 只做试合并，不改你的仓库", "Merge preview · a trial merge; your repository is not touched")))
                    .child(div().id("merge-close").cursor_pointer().on_click(cx.listener(|wb, _, _, cx| {
                        wb.merge = None;
                        cx.notify();
                    })).child(icon("x", 14., theme::MUTED))),
            );
        match &m.preview {
            Load::Loading | Load::Idle => panel = panel.child(div().text_color(c(theme::MUTED)).child(l.t("正在用 git merge-tree 试合并…", "Running a trial merge with git merge-tree…"))),
            Load::Failed(e) => panel = panel.child(div().text_color(c(theme::RED_INK)).child(e.clone())),
            Load::Ready(p) => {
                let check = |ok: bool, text: String| {
                    div().flex().items_start().gap(px(8.)).child(div().pt(px(2.)).child(glyph(if ok { "ok" } else { "failed" }, 14.))).child(grow().child(text))
                };
                panel = panel
                    .child(check(p.on_base_branch, if p.on_base_branch {
                        format!("{} {}", l.t("合并到", "Target:"), p.target_branch)
                    } else {
                        format!("{} {}{} {}", l.t("主仓库现在在", "The main repository is on"), p.target_branch, l.t("，但任务基于", ", but the job is based on"), p.base_branch)
                    }))
                    .child(check(p.main_is_clean, if p.main_is_clean {
                        l.t("主仓库没有未提交的改动", "No uncommitted changes in the main repository").into()
                    } else {
                        format!("{} {}", l.t("主仓库有未提交的改动：", "Uncommitted changes in the main repository:"), p.dirty_files.join(", "))
                    }))
                    .child(check(!p.has_conflicts, if p.has_conflicts {
                        format!("{} {}", l.t("会冲突：", "Conflicts:"), p.conflict_files.join(", "))
                    } else {
                        l.t("没有冲突", "No conflicts").into()
                    }));
                let (del, clean, can) = (m.delete_branch, m.cleanup, p.can_merge);
                let id = m.job_id.clone();
                let target = p.target_branch.clone();
                panel = panel.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(16.))
                        .pt(px(4.))
                        .child(check_box("merge-del", del, l.t("合并后删除任务分支", "Delete the job branch")).on_click(cx.listener(|wb, _, _, cx| {
                            if let Some(m) = wb.merge.as_mut() {
                                m.delete_branch = !m.delete_branch;
                            }
                            cx.notify();
                        })))
                        .child(check_box("merge-clean", clean, l.t("清理代理会话", "Clean up the agent session")).on_click(cx.listener(|wb, _, _, cx| {
                            if let Some(m) = wb.merge.as_mut() {
                                m.cleanup = !m.cleanup;
                            }
                            cx.notify();
                        })))
                        .child(grow())
                        .child(if can && self.busy.is_none() {
                            button_icon("merge-go", "git-merge", format!("{} {target}", l.t("合并到", "Merge into")), BtnKind::Primary)
                                .on_click(cx.listener(move |wb, _, _, cx| wb.do_merge(id.clone(), del, clean, cx)))
                                .into_any_element()
                        } else {
                            button_disabled("merge-go", l.t("现在不能合并", "Cannot merge now")).into_any_element()
                        }),
                );
            }
        }
        Some(panel.into_any_element())
    }

    fn do_merge(&mut self, id: String, delete_branch: bool, cleanup: bool, cx: &mut Context<Self>) {
        let engine = Self::engine(cx);
        self.busy = Some("merge".into());
        let req = MergeRequest { no_ff: true, cleanup_session: cleanup, delete_branch };
        self.run_async(cx, async move { engine.merge_job(&id, req).await }, |wb, res, cx| {
            wb.busy = None;
            match res {
                Ok(r) => {
                    let l = wb.lang;
                    let mut msg = format!("{} {} · {}", l.t("已合并", "Merged"), r.branch, r.merge_commit.chars().take(8).collect::<String>());
                    for w in &r.warnings {
                        msg.push_str(&format!(" · {w}"));
                    }
                    wb.notify_user(if r.warnings.is_empty() { Tone::Success } else { Tone::Warn }, msg);
                    wb.merge = None;
                    wb.reload_jobs(cx);
                    wb.reload_detail(false, cx);
                    wb.load_repos(cx);
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
    }

    // --- forms ---

    pub(crate) fn open_new_job(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.repo.is_none() {
            return;
        }
        let l = self.lang;
        let task = cx.new(|cx| TextInput::multi(cx, l.t("要做什么？像给同事写工单一样写清楚：目标、范围、验收标准。", "What should be done? Write it like a ticket for a colleague: goal, scope, acceptance."), 9));
        let branch = self.repo_detail().and_then(|r| r.live.as_ref()).map(|s| s.current_branch.clone()).unwrap_or_default();
        let base = cx.new(|cx| TextInput::single(cx, format!("{} {branch}", l.t("默认：当前分支", "Default: current branch"))).mono());
        let scope = cx.new(|cx| TextInput::single(cx, l.t("可选，逗号分隔，例如 src/ui/**, tests/", "Optional, comma separated, e.g. src/ui/**, tests/")).mono());
        self.watch_inputs(&[task.clone(), base.clone(), scope.clone()], cx);
        let vendor = match &self.composer {
            Some(Composer::NewJob { vendor, .. }) => *vendor,
            _ => Vendor::Claude,
        };
        window.focus(&task.focus_handle(cx), cx);
        self.composer = Some(Composer::NewJob { vendor, task, base, scope });
        self.merge = None;
        cx.notify();
    }

    fn open_resume(&mut self, job_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.lang;
        let task = cx.new(|cx| TextInput::multi(cx, l.t("补充要求，或者回答代理的问题。代理会在同一个会话里接着做。", "Add instructions or answer the agent's questions. It continues in the same session."), 7));
        self.watch_inputs(&[task.clone()], cx);
        window.focus(&task.focus_handle(cx), cx);
        self.composer = Some(Composer::Resume { job_id, task });
        cx.notify();
    }

    fn open_review(&mut self, target: String, author: Vendor, window: &mut Window, cx: &mut Context<Self>) {
        let l = self.lang;
        let notes = cx.new(|cx| TextInput::multi(cx, l.t("可选：希望审查重点看什么。", "Optional: what the reviewer should focus on."), 5));
        self.watch_inputs(&[notes.clone()], cx);
        window.focus(&notes.focus_handle(cx), cx);
        let reviewer = Vendor::ALL.into_iter().find(|v| *v != author).unwrap_or(Vendor::Codex);
        self.composer = Some(Composer::Review { target, reviewer, notes });
        cx.notify();
    }

    fn watch_inputs(&mut self, inputs: &[gpui::Entity<TextInput>], cx: &mut Context<Self>) {
        self.composer_subs.clear();
        for input in inputs {
            let sub = cx.subscribe(input, |wb, _, ev: &InputEvent, cx| match ev {
                InputEvent::Submit => wb.submit_composer(cx),
                InputEvent::Cancel => {
                    wb.composer = None;
                    wb.composer_subs.clear();
                    cx.notify();
                }
                InputEvent::Changed => {}
            });
            self.composer_subs.push(sub);
        }
    }

    fn submit_composer(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(repo) = self.repo.clone() else { return };
        let engine = Self::engine(cx);
        let l = self.lang;
        match &self.composer {
            Some(Composer::NewJob { vendor, task, base, scope }) => {
                let task_text = task.read(cx).text().trim().to_string();
                if task_text.is_empty() {
                    self.notify_user(Tone::Warn, l.t("先写清楚要做什么。", "Describe the task first."));
                    cx.notify();
                    return;
                }
                let base_text = base.read(cx).text().trim().to_string();
                let scope: Vec<String> = scope.read(cx).text().split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
                let req = DelegateRequest {
                    vendor: *vendor,
                    repo_path: repo,
                    task: task_text,
                    user_verbatim: String::new(),
                    job_id: None,
                    base_branch: if base_text.is_empty() { None } else { Some(base_text) },
                    allowed_paths: scope,
                    model: None,
                    effort: None,
                    timeout_sec: None,
                };
                self.busy = Some("submit".into());
                self.run_async(cx, async move { engine.submit_delegate(req).await }, |wb, res, cx| {
                    wb.busy = None;
                    match res {
                        Ok(job) => {
                            wb.composer = None;
                            wb.composer_subs.clear();
                            wb.filter = ListFilter::All;
                            wb.tab = DetailTab::Log;
                            wb.reload_jobs(cx);
                            wb.select_job(job.job_id, cx);
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    }
                });
            }
            Some(Composer::Resume { job_id, task }) => {
                let text = task.read(cx).text().trim().to_string();
                if text.is_empty() {
                    self.notify_user(Tone::Warn, l.t("写点要补充的内容再继续。", "Write something to continue with."));
                    cx.notify();
                    return;
                }
                let Some(job) = self.detail.as_ref().map(|d| d.job.clone()).filter(|j| &j.job_id == job_id) else { return };
                let req = DelegateRequest {
                    vendor: job.vendor,
                    repo_path: job.repo_path.clone(),
                    task: text,
                    user_verbatim: String::new(),
                    job_id: Some(job.job_id.clone()),
                    base_branch: None,
                    allowed_paths: job.allowed_paths.clone(),
                    model: None,
                    effort: None,
                    timeout_sec: None,
                };
                self.busy = Some("submit".into());
                self.run_async(cx, async move { engine.submit_delegate(req).await }, |wb, res, cx| {
                    wb.busy = None;
                    match res {
                        Ok(job) => {
                            wb.composer = None;
                            wb.composer_subs.clear();
                            wb.tab = DetailTab::Log;
                            wb.reload_jobs(cx);
                            wb.selected = Some(job.job_id);
                            wb.reload_detail(true, cx);
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    }
                });
            }
            Some(Composer::Review { target, reviewer, notes }) => {
                let req = ReviewRequest {
                    target_job_id: target.clone(),
                    reviewer: *reviewer,
                    instructions: notes.read(cx).text().trim().to_string(),
                    model: None,
                    timeout_sec: None,
                };
                self.busy = Some("submit".into());
                self.run_async(cx, async move { engine.submit_review(req).await }, |wb, res, cx| {
                    wb.busy = None;
                    match res {
                        Ok(job) => {
                            wb.composer = None;
                            wb.composer_subs.clear();
                            wb.tab = DetailTab::Log;
                            wb.reload_jobs(cx);
                            wb.select_job(job.job_id, cx);
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    }
                });
            }
            None => {}
        }
        cx.notify();
    }

    /// Selectable option card (vendor pickers).
    fn option_card(&self, id: (&'static str, usize), vendor: Vendor, on: bool, note: Option<&'static str>) -> gpui::Stateful<Div> {
        div()
            .id(id)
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
            .when(note.is_some(), |d| d.text_color(c(theme::DISABLED)))
            .cursor_pointer()
            .child(brand(vendor, 16.))
            .child(format::vendor_name(vendor))
            .when_some(note, |d, n| d.child(div().text_size(px(theme::TEXT_XS)).child(n)))
    }

    fn render_composer(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        let composer = self.composer.as_ref()?;
        let available = |v: Vendor| -> bool { self.doctor.ready().and_then(|d| d.vendors.get(v.as_str())).map(|d| d.available).unwrap_or(true) };
        let busy = self.busy.is_some();
        let (crumb, title, body, submit_label): (&'static str, &'static str, Div, &'static str) = match composer {
            Composer::NewJob { vendor, task, base, scope } => {
                let mut picks = div().flex().gap(px(8.));
                for v in Vendor::ALL {
                    let card = self
                        .option_card(("pick-vendor", v as usize), v, *vendor == v, (!available(v)).then_some(l.t("未安装", "missing")))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            if let Some(Composer::NewJob { vendor, .. }) = wb.composer.as_mut() {
                                *vendor = v;
                            }
                            cx.notify();
                        }));
                    picks = picks.child(card);
                }
                (
                    l.t("新任务", "New job"),
                    l.t("派一个新任务", "Dispatch a new job"),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .child(labeled(l.t("交给谁做", "Who does it"), picks))
                        .child(labeled(l.t("任务（原样发给代理）", "Task (sent verbatim)"), div().child(task.clone())))
                        .child(
                            div()
                                .flex()
                                .gap(px(12.))
                                .child(div().w(relative(0.4)).child(labeled(l.t("起点分支", "Base branch"), div().child(base.clone()))))
                                .child(grow().child(labeled(l.t("预期范围（越界只提醒，不拦截）", "Expected scope (outside it warns, never blocks)"), div().child(scope.clone())))),
                        )
                        .child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(l.t(
                            "代理在独立的 parley/<任务号> 分支和自己的工作区里做；做完后 Parley 安全扫描、提交、跑测试，要不要合并由你决定。",
                            "The agent works on its own parley/<job> branch in its own slot; Parley then scans, commits and runs tests. You decide what gets merged.",
                        ))),
                    l.t("派活", "Dispatch"),
                )
            }
            Composer::Resume { job_id, task } => {
                let asks = self
                    .detail
                    .as_ref()
                    .filter(|d| &d.job.job_id == job_id && d.job.status == JobStatus::Blocked && d.job.blocked_patch_path.is_empty())
                    .map(|d| d.job.blocked_reason.clone());
                (
                    l.t("继续", "Follow up"),
                    l.t("继续这个任务", "Continue this job"),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .when_some(asks, |d, q| d.child(labeled(l.t("代理的问题（原文）", "The agent's questions (verbatim)"), callout(Tone::Warn, div().child(q)))))
                        .child(labeled(l.t("你的补充（原样发给代理）", "Your follow-up (sent verbatim)"), div().child(task.clone()))),
                    l.t("继续", "Continue"),
                )
            }
            Composer::Review { target, reviewer, notes } => {
                let author = self.jobs.iter().find(|j| &j.job_id == target).map(|j| j.vendor);
                let mut picks = div().flex().gap(px(8.));
                for v in Vendor::ALL.into_iter().filter(|v| Some(*v) != author) {
                    picks = picks.child(self.option_card(("pick-reviewer", v as usize), v, *reviewer == v, None).on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(Composer::Review { reviewer, .. }) = wb.composer.as_mut() {
                            *reviewer = v;
                        }
                        cx.notify();
                    })));
                }
                (
                    l.t("审查", "Review"),
                    l.t("请另一家审查", "Ask another vendor to review"),
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        .child(labeled(l.t("审查人（只读，看不到作者的对话）", "Reviewer (read-only, never sees the author's chat)"), picks))
                        .child(labeled(l.t("审查重点", "Focus"), div().child(notes.clone()))),
                    l.t("发起审查", "Request review"),
                )
            }
        };
        Some(
            div()
                .flex()
                .flex_col()
                .size_full()
                .child(
                    header_bar()
                        .px(px(24.))
                        .child(div().text_color(c(theme::MUTED)).child(self.repo_detail().map(|r| r.name.clone()).unwrap_or_default()))
                        .child(icon("chevron-right", 13., theme::DISABLED))
                        .child(div().text_color(c(theme::TEXT_2)).child(crumb)),
                )
                .when_some(self.render_notice(cx), |d, n| d.child(n))
                .child(
                    div()
                        .id("composer")
                        .flex_1()
                        .min_h(px(0.))
                        .overflow_y_scroll()
                        .px(px(36.))
                        .pt(px(22.))
                        .flex()
                        .flex_col()
                        .gap(px(18.))
                        .child(div().text_size(px(theme::TEXT_TITLE)).font_weight(FontWeight::SEMIBOLD).child(title))
                        .child(body),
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
                        .child(button("composer-cancel", l.t("取消", "Cancel"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                            wb.composer = None;
                            wb.composer_subs.clear();
                            cx.notify();
                        })))
                        .child(if busy {
                            button_disabled("composer-submit", l.t("提交中…", "Submitting…")).into_any_element()
                        } else {
                            button("composer-submit", submit_label, BtnKind::Primary).on_click(cx.listener(|wb, _, _, cx| wb.submit_composer(cx))).into_any_element()
                        }),
                )
                .into_any_element(),
        )
    }
}

fn labeled(label: &'static str, body: impl IntoElement) -> Div {
    div().flex().flex_col().gap(px(6.)).child(field_label(label)).child(body)
}

fn kind_label(kind: &str, l: super::i18n::Lang) -> &'static str {
    match kind {
        "init" => l.t("会话", "Session"),
        "assistant" | "agent_message" | "delta" => l.t("说明", "Note"),
        "tool_use" | "mcp_tool_call" => l.t("工具", "Tool"),
        "command_execution" => l.t("命令", "Run"),
        "file_change" => l.t("编辑", "Edit"),
        "reasoning" => l.t("思考", "Think"),
        "result" => l.t("结果", "Result"),
        "error" => l.t("错误", "Error"),
        "step" => l.t("步骤", "Step"),
        "web_search" => l.t("搜索", "Search"),
        "todo_list" => l.t("计划", "Plan"),
        _ => l.t("输出", "Output"),
    }
}

/// `git diff --stat` summary line → (insertions, deletions).
pub(crate) fn diff_totals(stat: &str) -> Option<(usize, usize)> {
    let last = stat.lines().last()?;
    if !last.contains("changed") {
        return None;
    }
    let num_before = |word: &str| -> usize {
        last.split(',')
            .find(|part| part.contains(word))
            .and_then(|part| part.split_whitespace().next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    Some((num_before("insertion"), num_before("deletion")))
}
