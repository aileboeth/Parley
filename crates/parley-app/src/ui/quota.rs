//! What is left of each vendor's subscription: three small rings at the foot of the sidebar and
//! the card they open. This is the one place that shows quota; Settings keeps sign-in and models.

use std::f32::consts::TAU;
use std::time::Duration;

use gpui::{canvas, div, point, prelude::*, px, Animation, AnimationExt, AnyElement, Context, Div, FontWeight, PathBuilder, Stateful};
use parley_core::usage::{agy_pool_for_model, agy_pool_remaining_pct, agy_pool_rows, AgyQuotaPool};
use parley_core::{UsageSnapshot, Vendor, VendorQuotaSnapshot};

use super::chat::small_btn;
use super::components::{brand, icon_button, tip};
use super::composer::{bare, ComposerMenu};
use super::format;
use super::i18n::Lang;
use super::motion::{self, Morph, Source};
use super::theme::{self, c};
use super::Workbench;

/// At or below this much left, a ring turns red.
const LOW: f64 = 15.;

/// One quota window.
#[derive(Clone, Debug, PartialEq)]
struct Gauge {
    label: String,
    /// Percent left.
    left: f64,
    resets_at: String,
}

/// Windows that share a heading; only Antigravity has more than one group.
struct Group {
    title: Option<&'static str>,
    gauges: Vec<Gauge>,
}

/// Is the vendor usable at all? Decides what the card says next to its name.
#[derive(Clone, Copy, PartialEq)]
enum Access {
    Ready,
    SignedOut,
    Missing,
}

fn window_label(raw: &str, l: Lang) -> String {
    let low = raw.to_ascii_lowercase();
    if low == "5h" || low.contains("five") || low.contains("5 h") || low.contains("5h") {
        l.t("5 小时", "5 hours").to_string()
    } else if low.contains("week") || low == "7d" || low == "seven_day" {
        // "weekly (Opus)" keeps its model.
        let model = raw.find('(').map(|i| format!(" {}", &raw[i..])).unwrap_or_default();
        format!("{}{model}", l.t("每周", "Weekly"))
    } else {
        raw.to_string()
    }
}

fn groups(u: &UsageSnapshot, v: Vendor, l: Lang) -> Vec<Group> {
    let of = |q: &VendorQuotaSnapshot| {
        let gauges: Vec<Gauge> = q
            .windows
            .iter()
            .map(|w| Gauge { label: window_label(&w.label, l), left: w.remaining_pct, resets_at: w.resets_at.clone() })
            .collect();
        if q.available && !gauges.is_empty() { vec![Group { title: None, gauges }] } else { Vec::new() }
    };
    match v {
        Vendor::Claude => of(&u.claude),
        Vendor::Codex => of(&u.codex),
        Vendor::Agy if u.agy.available => [(AgyQuotaPool::Gemini, "Gemini"), (AgyQuotaPool::ClaudeAndGpt, "Claude / GPT")]
            .into_iter()
            .filter_map(|(pool, title)| {
                let gauges: Vec<Gauge> = agy_pool_rows(&u.agy.quotas, pool)
                    .into_iter()
                    .filter_map(|r| {
                        Some(Gauge { label: window_label(&r.metric, l), left: r.remaining_pct?, resets_at: r.resets_at.clone() })
                    })
                    .collect();
                (!gauges.is_empty()).then_some(Group { title: Some(title), gauges })
            })
            .collect(),
        Vendor::Agy => Vec::new(),
    }
}

/// Why there is nothing to show.
fn no_quota_note(v: Vendor, q: Option<&VendorQuotaSnapshot>, l: Lang) -> String {
    match q.map(|q| (q.status.as_str(), q.plan.as_str())) {
        Some(("custom_provider", plan)) => {
            let via = if plan.is_empty() { "API" } else { plan };
            match l {
                Lang::Zh => format!("走的是自定义 API（{via}），没有订阅额度"),
                Lang::En => format!("Runs on a custom API ({via}); no subscription quota"),
            }
        }
        Some(("pending", _)) => match l {
            Lang::Zh => format!("和 {} 聊过一轮后显示", format::member_name(v)),
            Lang::En => format!("Shows after the first turn with {}", format::member_name(v)),
        },
        _ => l.t("暂时读不到额度", "Quota not available right now").to_string(),
    }
}

/// When a window starts over, in local time: "23:41 重置", "明天 03:10 重置", "周四 09:00 重置".
fn resets(iso: &str, now: chrono::DateTime<chrono::Utc>, l: Lang) -> String {
    use chrono::{Datelike, Local};
    let Some(at) = format::parse_ts(iso) else {
        // `agy usage` may hand over its own wording.
        let raw = iso.trim();
        return if raw.chars().count() <= 24 { raw.to_string() } else { String::new() };
    };
    if at < now {
        return String::new();
    }
    let at = at.with_timezone(&Local);
    let time = at.format("%H:%M");
    let day = match (at.date_naive() - now.with_timezone(&Local).date_naive()).num_days() {
        0 => "",
        1 => l.t("明天 ", "tomorrow "),
        2..=6 => {
            let ix = at.weekday().num_days_from_monday() as usize;
            [("周一 ", "Mon "), ("周二 ", "Tue "), ("周三 ", "Wed "), ("周四 ", "Thu "), ("周五 ", "Fri "), ("周六 ", "Sat "), ("周日 ", "Sun ")]
                .map(|(zh, en)| l.t(zh, en))[ix]
        }
        _ => return at.format(l.t("%m-%d 重置", "resets %m-%d")).to_string(),
    };
    match l {
        Lang::Zh => format!("{day}{time} 重置"),
        Lang::En => format!("resets {day}{time}"),
    }
}

/// A ring filled clockwise from the top; `left` is 0..=1, `None` draws no ring: an empty one would
/// read as used up. Put the content on top as children.
fn ring(size: f32, width: f32, left: Option<f32>, color: u32) -> Div {
    let known = left.is_some();
    let left = left.unwrap_or(0.).clamp(0., 1.);
    div()
        .relative()
        .flex_none()
        .size(px(size))
        .flex()
        .items_center()
        .justify_center()
        .when(known, |d| d.child(div().absolute().inset_0().rounded_full().border(px(width)).border_color(c(theme::p().BORDER))))
        .when(left > 0., |d| {
            d.child(
                canvas(
                    |_, _, _| (),
                    move |b, _, window, _| {
                        let r = (size - width) / 2.;
                        let mid = b.center();
                        let at = |turn: f32| {
                            let a = turn * TAU;
                            point(mid.x + px(r * a.sin()), mid.y - px(r * a.cos()))
                        };
                        let radii = point(px(r), px(r));
                        let mut path = PathBuilder::stroke(px(width));
                        path.move_to(at(0.));
                        // Two arcs: a single one cannot close the full circle.
                        path.arc_to(radii, px(0.), false, true, at(left / 2.));
                        path.arc_to(radii, px(0.), false, true, at(left));
                        if let Ok(path) = path.build() {
                            window.paint_path(path, c(color));
                        }
                    },
                )
                .absolute()
                .inset_0()
                .size_full(),
            )
        })
}

fn ring_color(v: Vendor, left: f64) -> u32 {
    if left <= LOW { theme::p().RED_INK } else { motion::vendor_light(v) }
}

impl Workbench {
    fn access(&self, v: Vendor) -> Access {
        match self.doctor.ready().and_then(|d| d.vendors.get(v.as_str())) {
            Some(d) if !d.available => Access::Missing,
            Some(d) if d.auth_initialized == Some(false) => Access::SignedOut,
            _ => Access::Ready,
        }
    }

    /// The window that runs out first; for Antigravity, of the pool this chat's model draws on.
    fn tightest(&self, v: Vendor) -> Option<f64> {
        let u = self.usage.ready()?;
        if v == Vendor::Agy {
            let model = self.room.as_ref().and_then(|rv| rv.member(v)).map(|m| m.model.as_str()).unwrap_or("");
            return u.agy.available.then(|| agy_pool_remaining_pct(&u.agy.quotas, agy_pool_for_model(model))).flatten();
        }
        groups(u, v, self.lang).iter().flat_map(|g| &g.gauges).map(|g| g.left).min_by(f64::total_cmp)
    }

    /// Foot of the sidebar: one ring per vendor, together one button.
    pub(crate) fn quota_rings(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let l = self.lang;
        let mut lines = vec![l.t("剩余额度", "Quota left").to_string()];
        let open = self.menu == Some(ComposerMenu::Quota);
        let rings = Vendor::ALL.map(|v| {
            let (access, left, busy) = (self.access(v), self.tightest(v), self.vendor_busy(v) > 0);
            let state = match access {
                Access::Missing => l.t("未安装", "not installed").to_string(),
                Access::SignedOut => l.t("未登录", "signed out").to_string(),
                Access::Ready => left.map(|p| format!("{p:.0}%")).unwrap_or_else(|| "—".to_string()),
            };
            lines.push(format!("{}  {state}", format::member_name(v)));
            let usable = access == Access::Ready;
            ring(26., 2., left.filter(|_| usable && !busy).map(|p| p as f32 / 100.), ring_color(v, left.unwrap_or(100.)))
                .child(brand(v, 13.).when(!usable, |d| d.opacity(0.4)))
                .when(busy, |d| d.child(motion::work_ring(v, 21.).left(px(0.)).top(px(0.))))
                .when(access == Access::SignedOut, |d| {
                    d.child(
                        div()
                            .absolute()
                            .right(px(-1.))
                            .bottom(px(-1.))
                            .size(px(8.))
                            .rounded_full()
                            .border_2()
                            .border_color(c(theme::p().SIDEBAR))
                            .bg(c(theme::p().AMBER_INK)),
                    )
                })
        });
        div()
            .id("quota-rings")
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(36.))
            .px(px(6.))
            .rounded(px(theme::p().R_CONTROL + 1.))
            .cursor_pointer()
            .when(open, |d| d.bg(c(theme::p().SELECTED)))
            .hover(|s| s.bg(c(theme::p().HOVER)))
            .when(!open, |d| d.tooltip(tip(lines.join("\n"))))
            .on_click(cx.listener(|wb, _, _, cx| wb.toggle_quota_card(cx)))
            .children(rings)
    }

    pub(crate) fn toggle_quota_card(&mut self, cx: &mut Context<Self>) {
        self.toggle_menu(ComposerMenu::Quota, cx);
        if self.menu == Some(ComposerMenu::Quota) {
            self.load_usage_local(false, cx);
        }
    }

    pub(crate) fn render_quota_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.menu != Some(ComposerMenu::Quota) {
            return None;
        }
        let l = self.lang;
        let usage = self.usage.ready();
        let updated = usage.map(|u| format::when(&u.agy.fetched_at)).filter(|t| !t.is_empty());
        let hint = if self.quota_refreshing {
            l.t("更新中…", "Updating…").to_string()
        } else {
            match (updated, l) {
                (Some(t), Lang::Zh) => format!("{t} 更新"),
                (Some(t), Lang::En) => format!("Updated {t}"),
                (None, _) => String::new(),
            }
        };
        let mut card = self.menu_card("quota-card", 316., cx).p(px(16.)).gap(px(18.)).child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(l.t("剩余额度", "Quota left")))
                .child(div().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(hint))
                .child(
                    icon_button("quota-refresh", "refresh", false)
                        .my(px(-6.))
                        .mr(px(-6.))
                        .tooltip(tip(l.t("重新读取", "Refresh")))
                        .on_click(cx.listener(|wb, _, _, cx| {
                            wb.quota_refreshing = true;
                            wb.load_usage(true, cx);
                            cx.notify();
                        })),
                ),
        );
        let now = chrono::Utc::now();
        for v in Vendor::ALL {
            let access = self.access(v);
            let snapshot = usage.and_then(|u| match v {
                Vendor::Claude => Some(&u.claude),
                Vendor::Codex => Some(&u.codex),
                Vendor::Agy => None,
            });
            let plan = snapshot.filter(|q| q.available).map(|q| q.plan.clone()).unwrap_or_default();
            let groups = match (access, usage) {
                (Access::Ready, Some(u)) => groups(u, v, l),
                _ => Vec::new(),
            };
            let note = match access {
                Access::Missing => Some(l.t("没找到它的命令行程序", "Its CLI was not found").to_string()),
                Access::SignedOut => Some(l.t("还没登录", "Not signed in").to_string()),
                Access::Ready if usage.is_none() => Some(l.t("读取中…", "Loading…").to_string()),
                Access::Ready if groups.is_empty() => Some(no_quota_note(v, snapshot, l)),
                Access::Ready => None,
            };
            let mut section = div().flex().flex_col().gap(px(10.)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(brand(v, 15.))
                    .child(div().font_weight(FontWeight::MEDIUM).child(format::member_name(v)))
                    .child(div().flex_1().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(plan))
                    .when(access == Access::SignedOut, |d| {
                        d.child(
                            small_btn(("quota-login", v as usize), false)
                                .on_click(cx.listener(move |wb, _, window, cx| wb.open_vendor_login(v, window, cx)))
                                .child(l.t("登录", "Sign in")),
                        )
                    }),
            );
            if let Some(note) = note {
                section = section.child(
                    div().pl(px(23.)).mt(px(-6.)).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(note),
                );
            }
            for (gix, group) in groups.into_iter().enumerate() {
                section = section
                    .when_some(group.title, |d, t| {
                        d.child(div().mb(px(-4.)).text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().FAINT)).child(t))
                    })
                    .child(div().flex().flex_wrap().gap_y(px(10.)).children(
                        group.gauges.into_iter().enumerate().map(|(ix, g)| gauge_cell(v, gix * 8 + ix, g, now, l)),
                    ));
            }
            card = card.child(section);
        }
        Some(
            div()
                .absolute()
                .left(px(12.))
                .bottom(px(58.))
                .child(Morph::new("quota-in", Source::BottomLeft, bare(card)))
                .into_any_element(),
        )
    }
}

/// Ring with the number in it, then the window's name and when it starts over.
fn gauge_cell(v: Vendor, ix: usize, g: Gauge, now: chrono::DateTime<chrono::Utc>, l: Lang) -> impl IntoElement {
    let color = ring_color(v, g.left);
    let low = g.left <= LOW;
    let share = (g.left / 100.) as f32;
    let when = resets(&g.resets_at, now, l);
    div()
        .w(px(141.))
        .flex()
        .items_center()
        .gap(px(9.))
        .child(
            div()
                .relative()
                .flex_none()
                .size(px(40.))
                .child(div().absolute().inset_0().with_animation(
                    ("quota-ring", v as usize * 64 + ix),
                    Animation::new(Duration::from_millis(700)).with_easing(gpui::ease_out_quint()),
                    move |d, t| d.child(ring(40., 3.5, Some(share * t), color)),
                ))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .when(low, |d| d.text_color(c(theme::p().RED_INK)))
                        .child(format!("{:.0}", g.left)),
                ),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(div().text_size(px(theme::p().TEXT_SM)).child(g.label))
                .when(!when.is_empty(), |d| {
                    d.child(div().text_size(px(11.)).line_height(px(15.)).text_color(c(theme::p().MUTED)).child(when))
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_quota_is_explained_not_alarmed() {
        let q = |status: &str, plan: &str| VendorQuotaSnapshot { status: status.into(), plan: plan.into(), ..Default::default() };
        let note = |v, s: &VendorQuotaSnapshot, l| no_quota_note(v, Some(s), l);
        assert_eq!(note(Vendor::Claude, &q("pending", ""), Lang::Zh), "和 Claude 聊过一轮后显示");
        assert!(note(Vendor::Codex, &q("pending", ""), Lang::En).contains("first turn"));
        assert!(note(Vendor::Codex, &q("custom_provider", "relay"), Lang::Zh).contains("relay"));
        assert!(note(Vendor::Codex, &q("custom_provider", ""), Lang::En).contains("API"));
        assert!(note(Vendor::Claude, &q("error", ""), Lang::Zh).contains("读不到"));
    }

    #[test]
    fn windows_get_readable_names() {
        for (raw, zh) in [("5h", "5 小时"), ("Five Hour Limit", "5 小时"), ("weekly", "每周"), ("Weekly Limit", "每周"), ("weekly (Opus)", "每周 (Opus)")] {
            assert_eq!(window_label(raw, Lang::Zh), zh);
        }
    }

    #[test]
    fn reset_times_name_the_day_only_when_it_is_not_today() {
        use chrono::{Duration, Local, TimeZone, Utc};
        let noon = Local.with_ymd_and_hms(2026, 12, 21, 12, 0, 0).unwrap();
        let after = |h| resets(&(noon + Duration::hours(h)).to_rfc3339(), noon.with_timezone(&Utc), Lang::Zh);
        assert_eq!(after(2), "14:00 重置");
        assert_eq!(after(15), "明天 03:00 重置");
        assert_eq!(after(72), "周四 12:00 重置");
        assert_eq!(after(24 * 9), "12-30 重置");
        assert_eq!(after(-1), "", "a past reset says nothing");
        assert_eq!(resets("in 3h", Utc::now(), Lang::Zh), "in 3h");
        assert_eq!(resets("", Utc::now(), Lang::Zh), "");
    }
}
