//! Sidebar: Parley mark, search, navigation, repositories and the vendor list.

use gpui::{div, prelude::*, px, Context, FontWeight, SharedString, Window};
use parley_core::{JobStatus, Vendor};

use super::components::{brand, glyph, icon, kbd, parley_mark, Tone};
use super::format;
use super::theme::{self, c};
use super::{Load, MainView, Workbench};
use crate::host::ParleyHost;

impl Workbench {
    pub(crate) fn render_rail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let search_focused = self.search.read(cx).is_focused(window);

        let search = div()
            .id("search-box")
            .flex()
            .items_center()
            .gap(px(8.))
            .mx(px(2.))
            .mt(px(6.))
            .mb(px(10.))
            .px(px(8.))
            .h(px(30.))
            .rounded(px(theme::R_CONTROL))
            .bg(c(theme::BG))
            .border_1()
            .border_color(c(if search_focused { theme::BLUE } else { theme::BORDER_CONTROL }))
            .when(search_focused, |d| d.shadow(theme::focus_ring()))
            .child(icon("search", 14., theme::FAINT))
            .child(div().flex_1().min_w(px(0.)).child(self.search.clone()))
            .when(!search_focused, |d| d.child(kbd("Ctrl K")));

        let active_jobs = self.jobs.iter().filter(|j| j.status.is_active()).count();
        let attention = self.jobs.iter().filter(|j| j.status == JobStatus::Blocked).count();
        let terms = self.terminals.read(cx).count();
        let nav = div()
            .flex()
            .flex_col()
            .gap(px(1.))
            .child(self.nav_item("nav-jobs", "jobs", l.t("任务", "Jobs"), MainView::Jobs, active_jobs, attention, cx))
            .child(self.nav_item("nav-consult", "messages", l.t("咨询", "Consult"), MainView::Consult, self.groups.len(), 0, cx))
            .child(self.nav_item("nav-term", "term", l.t("终端", "Terminal"), MainView::Terminal, terms, 0, cx))
            .child(self.nav_item("nav-settings", "settings", l.t("设置", "Settings"), MainView::Settings, 0, 0, cx));

        let mut repos = div().flex().flex_col().gap(px(1.));
        match &self.repos {
            Load::Ready(list) => {
                for (ix, r) in list.iter().enumerate() {
                    let selected = self.repo.as_deref() == Some(r.path.as_str());
                    let active = self.repo_active_count(&r.path);
                    let path = r.path.clone();
                    repos = repos.child(
                        div()
                            .id(("repo", ix))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .h(px(28.))
                            .px(px(8.))
                            .rounded(px(theme::R_CONTROL))
                            .cursor_pointer()
                            .text_color(c(if selected { theme::TEXT } else { theme::TEXT_2 }))
                            .when(selected, |d| d.bg(c(theme::NAV_SELECTED)).font_weight(FontWeight::MEDIUM))
                            .when(!selected, |d| d.hover(|s| s.bg(c(theme::HOVER))))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                wb.view = MainView::Jobs;
                                wb.select_repo(path.clone(), cx);
                            }))
                            .child(div().mx(px(4.)).size(px(8.)).flex_none().rounded(px(2.5)).bg(c(theme::swatch(&r.name))))
                            .child(div().flex_1().min_w(px(0.)).truncate().child(r.name.clone()))
                            .when(active > 0, |d| d.child(count_text(active))),
                    );
                }
                if list.is_empty() {
                    repos = repos.child(
                        div()
                            .px(px(8.))
                            .py(px(4.))
                            .text_size(px(theme::TEXT_SM))
                            .text_color(c(theme::MUTED))
                            .child(l.t("还没有仓库。添加一个 git 仓库开始派活。", "No repositories yet. Add a git repository to start.")),
                    );
                }
            }
            Load::Failed(e) => {
                repos = repos.child(div().px(px(8.)).text_size(px(theme::TEXT_SM)).text_color(c(theme::RED_INK)).child(e.clone()));
            }
            _ => {
                repos = repos.child(div().px(px(8.)).text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(l.t("正在读取仓库…", "Reading repositories…")));
            }
        }
        repos = repos.child(
            div()
                .id("add-repo")
                .flex()
                .items_center()
                .gap(px(10.))
                .h(px(28.))
                .px(px(8.))
                .rounded(px(theme::R_CONTROL))
                .cursor_pointer()
                .text_color(c(theme::MUTED))
                .hover(|s| s.bg(c(theme::HOVER)).text_color(c(theme::TEXT)))
                .on_click(cx.listener(|wb, _, _, cx| wb.add_repo(cx)))
                .child(div().mx(px(1.)).child(icon("plus", 14., theme::ICON)))
                .child(l.t("添加仓库", "Add repository")),
        );

        div()
            .w(px(232.))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .px(px(8.))
            .py(px(10.))
            .bg(c(theme::SIDEBAR))
            .border_r_1()
            .border_color(c(theme::BORDER))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(9.))
                    .px(px(8.))
                    .py(px(4.))
                    .child(parley_mark(20.))
                    .child(div().text_size(px(theme::TEXT_LG)).font_weight(FontWeight::SEMIBOLD).child("Parley"))
                    .child(div().flex_1())
                    .when(!self.ipc_online, |d| {
                        d.child(div().text_size(px(theme::TEXT_XS)).text_color(c(theme::AMBER_INK)).child(l.t("CLI 未连接", "CLI offline")))
                    }),
            )
            .child(search)
            .child(nav)
            .child(section_title(l.t("仓库", "Repositories")))
            .child(div().id("repo-list").max_h(px(300.)).overflow_y_scroll().child(repos))
            .child(div().flex_1())
            .child(self.render_vendor_list(cx))
    }

    #[allow(clippy::too_many_arguments)]
    fn nav_item(
        &self,
        id: &'static str,
        icon_name: &'static str,
        label: &'static str,
        view: MainView,
        count: usize,
        attention: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let on = self.view == view;
        let l = self.lang;
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(30.))
            .px(px(8.))
            .rounded(px(theme::R_CONTROL))
            .cursor_pointer()
            .text_color(c(if on { theme::TEXT } else { theme::TEXT_2 }))
            .when(on, |d| d.bg(c(theme::NAV_SELECTED)).font_weight(FontWeight::MEDIUM))
            .when(!on, |d| d.hover(|s| s.bg(c(theme::HOVER))))
            .on_click(cx.listener(move |wb, _, _, cx| {
                wb.view = view;
                cx.notify();
            }))
            .child(icon(icon_name, 16., if on { theme::TEXT } else { theme::ICON }))
            .child(div().flex_1().child(label))
            .when(attention > 0, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.))
                        .text_size(px(theme::TEXT_SM))
                        .text_color(c(theme::RED_INK))
                        .child(glyph("blocked", 12.))
                        .child(format!("{attention} {}", l.t("需处理", "to act"))),
                )
            })
            .when(attention == 0 && count > 0, |d| d.child(count_text(count)))
    }

    fn render_vendor_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let activity = self.vendor_activity();
        let doctor = self.doctor.ready();
        let agy_quota = self.usage.ready().and_then(|u| {
            if !u.agy.available {
                return None;
            }
            u.agy
                .quotas
                .iter()
                .filter_map(|q| q.remaining_pct.map(|p| (p, q.resets_at.clone())))
                .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
        });
        let mut list = div().flex().flex_col().pt(px(8.)).border_t_1().border_color(c(theme::BORDER));
        for v in Vendor::ALL {
            let (running, queued) = activity.get(&v).cloned().unwrap_or((None, 0));
            let diag = doctor.and_then(|d| d.vendors.get(v.as_str()));
            let mut line: String = match (&running, diag) {
                (Some(job), _) => format!("{} · {}", format::sort_code(job), format::elapsed_since(&job.updated_at)),
                (None, Some(d)) if !d.available => l.t("未安装", "Not installed").into(),
                (None, Some(d)) if d.auth_initialized == Some(false) => l.t("未登录 · 在设置里登录", "Not signed in · see Settings").into(),
                _ => l.t("空闲", "Idle").into(),
            };
            if queued > 0 {
                line = format!("{line} · {} {queued}", l.t("排队", "queued"));
            }
            if v == Vendor::Agy {
                if let Some((pct, resets)) = &agy_quota {
                    let when = format::when(resets);
                    line = if when.is_empty() {
                        format!("{line} · {} {pct:.0}%", l.t("额度", "quota"))
                    } else {
                        format!("{line} · {} {pct:.0}% · {when} {}", l.t("额度", "quota"), l.t("重置", "resets"))
                    };
                }
            }
            let target = running.as_ref().map(|j| (j.job_id.clone(), j.repo_path.clone()));
            let warn = diag.map(|d| !d.available || d.auth_initialized == Some(false)).unwrap_or(false);
            list = list.child(
                div()
                    .id(("vendor", v as usize))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(theme::R_CONTROL))
                    .when(target.is_some() || warn, |d| d.cursor_pointer().hover(|s| s.bg(c(theme::HOVER))))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some((id, repo)) = target.clone() {
                            wb.view = MainView::Jobs;
                            wb.select_repo(repo, cx);
                            wb.select_job(id, cx);
                        } else if warn {
                            wb.view = MainView::Settings;
                            cx.notify();
                        }
                    }))
                    .child(brand(v, 16.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(div().text_size(px(theme::TEXT_MD)).child(format::vendor_name(v)))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_size(px(theme::TEXT_XS))
                                    .text_color(c(if warn { theme::MUTED } else { theme::FAINT }))
                                    .when(running.is_some(), |d| d.child(div().size(px(6.)).flex_none().rounded_full().bg(c(theme::BLUE))))
                                    .when(warn && running.is_none(), |d| d.child(div().size(px(6.)).flex_none().rounded_full().bg(c(theme::AMBER))))
                                    .child(div().truncate().child(line)),
                            ),
                    ),
            );
        }
        list
    }

    fn repo_active_count(&self, repo_path: &str) -> usize {
        if self.repo.as_deref() == Some(repo_path) {
            return self.jobs.iter().filter(|j| j.status.is_active()).count();
        }
        self.active_all.iter().filter(|j| j.repo_path == repo_path).count()
    }

    pub(crate) fn add_repo(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let pick = cx
            .global::<ParleyHost>()
            .pick_repo_folder(l.t("选择 git 仓库", "Select a git repository"));
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = pick.await else { return };
            let path_str = path.to_string_lossy().to_string();
            let _ = this.update(cx, |wb, cx| {
                wb.run_blocking(
                    cx,
                    move |eng| eng.register_repo(&path_str, ""),
                    |wb, res, cx| match res {
                        Ok(detail) => {
                            wb.select_repo(detail.path.clone(), cx);
                            wb.load_repos(cx);
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    },
                );
            });
        })
        .detach();
    }
}

fn section_title(text: &'static str) -> impl IntoElement {
    div()
        .px(px(8.))
        .pt(px(16.))
        .pb(px(4.))
        .text_size(px(theme::TEXT_XS))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(theme::FAINT))
        .child(text)
}

fn count_text(n: usize) -> impl IntoElement {
    div()
        .flex_none()
        .text_size(px(theme::TEXT_SM))
        .text_color(c(theme::FAINT))
        .child(SharedString::from(n.to_string()))
}
