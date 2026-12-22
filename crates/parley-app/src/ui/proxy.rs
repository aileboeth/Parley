//! The "网络代理" block: follow the system, or send everything through one fixed port. Shown in
//! Settings and on the last page of the welcome tour.

use std::time::Duration;

use gpui::{div, prelude::*, px, Context, Div};
use parley_core::network::{normalize_proxy, probe, ProxyIssue};
use parley_core::GlobalSettingsUpdate;

use super::components::{button, button_disabled, glyph, segment, segmented, BtnKind};
use super::i18n::Lang;
use super::theme::{self, c};
use super::{Tone, Workbench};

fn issue_text(issue: &ProxyIssue, l: Lang) -> String {
    let fixed = |zh, en| l.t(zh, en).to_string();
    match issue {
        ProxyIssue::NotHttpScheme => fixed(
            "只支持 HTTP 代理。代理软件里请找“混合端口”或“HTTP 端口”。",
            "Only HTTP proxies work here. Look for the mixed or HTTP port in your proxy app.",
        ),
        ProxyIssue::Credentials => fixed("不支持带账号密码的代理。", "Proxies with a user name and password are not supported."),
        ProxyIssue::Malformed => fixed(
            "填端口号就行，例如 7890；也可以填 http://127.0.0.1:7890。",
            "A port is enough, e.g. 7890; http://127.0.0.1:7890 works too.",
        ),
        ProxyIssue::NotListening(addr) => match l {
            Lang::Zh => format!("{addr} 没有回应，代理软件可能没开。"),
            Lang::En => format!("Nothing answers on {addr}; is the proxy app running?"),
        },
        ProxyIssue::NoRoute => fixed("代理有回应，但连不到外网。", "The proxy answers but cannot reach the outside."),
        ProxyIssue::Refused(code) => match l {
            Lang::Zh => format!("代理拒绝了连接（{code}）。"),
            Lang::En => format!("The proxy refused the connection ({code})."),
        },
        ProxyIssue::NotAProxy => fixed("这个端口不是 HTTP 代理。", "This port is not an HTTP proxy."),
    }
}

impl Workbench {
    pub(crate) fn save_proxy(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let typed = self.settings.proxy.read(cx).text().to_string();
        let proxy = match normalize_proxy(&typed) {
            Ok(p) if !p.is_empty() => p,
            Ok(_) => {
                self.settings.proxy_status = Some((false, issue_text(&ProxyIssue::Malformed, l).into()));
                return cx.notify();
            }
            Err(e) => {
                self.settings.proxy_status = Some((false, issue_text(&e, l).into()));
                return cx.notify();
            }
        };
        self.settings.proxy_busy = true;
        self.settings.proxy_status = None;
        self.run_blocking(
            cx,
            move |eng| {
                eng.update_settings(GlobalSettingsUpdate { network_proxy: Some(proxy.clone()), ..Default::default() })?;
                Ok(probe(&proxy))
            },
            move |wb, res: Result<Result<Duration, ProxyIssue>, String>, cx| {
                wb.settings.proxy_busy = false;
                wb.settings.proxy_status = Some(match res {
                    Ok(Ok(took)) => {
                        let ms = took.as_millis();
                        (true, match l {
                            Lang::Zh => format!("已保存，代理能连到外网（{ms} 毫秒）").into(),
                            Lang::En => format!("Saved; the proxy reaches the outside ({ms} ms)").into(),
                        })
                    }
                    // Saved all the same: with the proxy down nothing may slip out directly.
                    Ok(Err(e)) => (false, format!("{}{}", l.t("已保存，但现在用不了：", "Saved, but not usable now: "), issue_text(&e, l)).into()),
                    Err(e) => (false, e.into()),
                });
                wb.load_doctor(cx);
            },
        );
        cx.notify();
    }

    fn follow_system_proxy(&mut self, cx: &mut Context<Self>) {
        self.settings.proxy_fixed = Some(false);
        self.settings.proxy_status = None;
        if !Self::engine(cx).settings().network_proxy.is_empty() {
            self.run_blocking(
                cx,
                |eng| eng.update_settings(GlobalSettingsUpdate { network_proxy: Some(String::new()), ..Default::default() }),
                |wb, res, cx| match res {
                    Ok(_) => wb.load_doctor(cx),
                    Err(e) => wb.notify_user(Tone::Danger, e),
                },
            );
        }
        cx.notify();
    }

    pub(crate) fn render_proxy_block(&self, cx: &mut Context<Self>) -> Div {
        let l = self.lang;
        let saved = Self::engine(cx).settings().network_proxy;
        let fixed = self.settings.proxy_fixed.unwrap_or(!saved.is_empty());
        let system = self.doctor.ready().map(|d| d.proxy_env.https_proxy.clone()).unwrap_or_default();
        let quiet = || div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED));
        div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div().flex().child(
                    segmented()
                        .child(
                            segment("proxy-system", l.t("跟随系统", "Follow the system"), !fixed)
                                .on_click(cx.listener(|wb, _, _, cx| wb.follow_system_proxy(cx))),
                        )
                        .child(segment("proxy-fixed", l.t("固定端口", "Fixed port"), fixed).on_click(cx.listener(|wb, _, _, cx| {
                            wb.settings.proxy_fixed = Some(true);
                            cx.notify();
                        }))),
                ),
            )
            .when(!fixed, |d| {
                d.child(quiet().child(match (system.is_empty() || !saved.is_empty(), l) {
                    (true, _) => l
                        .t("系统里没有设代理的话，就是直接连接。", "Connects directly unless the system has a proxy set.")
                        .to_string(),
                    (false, Lang::Zh) => format!("现在用的是系统变量里的 {system}"),
                    (false, Lang::En) => format!("Using {system} from the system's variables"),
                }))
            })
            .when(fixed, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(div().w(px(240.)).min_w(px(160.)).child(self.settings.proxy.clone()))
                        .child(if self.settings.proxy_busy {
                            button_disabled("proxy-save", l.t("正在测试…", "Testing…"))
                        } else {
                            button("proxy-save", l.t("保存并测试", "Save & test"), BtnKind::Primary)
                                .on_click(cx.listener(|wb, _, _, cx| wb.save_proxy(cx)))
                        }),
                )
                .when_some(self.settings.proxy_status.clone(), |d, (ok, msg)| {
                    d.child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(6.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(if ok { theme::p().GREEN_INK } else { theme::p().RED_INK }))
                            .child(div().pt(px(3.)).child(glyph(if ok { "ok" } else { "failed" }, 13.)))
                            .child(div().flex_1().min_w(px(0.)).child(msg)),
                    )
                })
                .child(quiet().child(l.t(
                    "三家命令行、检查更新、裁判接口和内置终端都走这个端口。代理没开时会连不上，Parley 不会改成直连。",
                    "The three CLIs, update checks, the arbiter API and the built-in terminal all use this port. With the proxy down they fail; Parley does not fall back to a direct connection.",
                )))
            })
    }
}
