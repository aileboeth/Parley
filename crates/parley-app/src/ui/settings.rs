//! Settings: language, global hotkey (unbound by default), close-to-tray, vendor diagnostics
//! and the isolated Claude login.

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, SharedString, Subscription, Window};
use parley_core::{GlobalSettingsUpdate, Vendor};

use super::components::{brand, button, check_box, glyph, grow, segment, segmented, BtnKind, Tone};
use super::format;
use super::i18n::Lang;
use super::jobs::header_bar;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c};
use super::{Load, MainView, Workbench};
use crate::host::ParleyHost;

pub struct SettingsState {
    pub hotkey: Entity<TextInput>,
    pub hotkey_status: Option<(bool, SharedString)>,
    _sub: Subscription,
}

impl SettingsState {
    pub fn new(_window: &mut Window, cx: &mut Context<Workbench>, lang: Lang) -> Self {
        let current = cx.global::<ParleyHost>().engine.settings().global_hotkey;
        let hotkey = cx.new(|cx| {
            let mut t = TextInput::single(cx, lang.t("例如 Ctrl+Alt+P；留空表示不绑定", "e.g. Ctrl+Alt+P; leave empty to unbind")).mono();
            t.set_text(current, cx);
            t
        });
        let sub = cx.subscribe(&hotkey, |wb, input, ev: &InputEvent, cx| {
            if *ev == InputEvent::Submit {
                let spec = input.read(cx).text().trim().to_string();
                wb.apply_hotkey(spec, cx);
            }
        });
        Self { hotkey, hotkey_status: None, _sub: sub }
    }
}

impl Workbench {
    /// Register with the OS first; persist only what the OS accepted.
    fn apply_hotkey(&mut self, spec: String, cx: &mut Context<Self>) {
        let l = self.lang;
        let status = match crate::desktop::apply_global_hotkey(cx, &spec) {
            Ok(()) => {
                let update = GlobalSettingsUpdate { global_hotkey: Some(spec.clone()), ..Default::default() };
                match Self::engine(cx).update_settings(update) {
                    Ok(_) if spec.is_empty() => (true, l.t("已解除全局快捷键。", "Global hotkey unbound.").into()),
                    Ok(_) => (true, format!("{} {spec}", l.t("已绑定：", "Bound:")).into()),
                    Err(e) => (false, e.to_string().into()),
                }
            }
            Err(e) => (false, format!("{} {e}", l.t("没有保存：", "Not saved:")).into()),
        };
        self.settings.hotkey_status = Some(status);
        cx.notify();
    }

    pub(crate) fn render_settings(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let host = cx.global::<ParleyHost>();
        let settings = host.engine.settings();
        let pipe = host.pipe_name.clone();

        let lang_row = div().flex().child(
            segmented()
                .child(segment("lang-zh", "中文", l == Lang::Zh).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::Zh, cx))))
                .child(segment("lang-en", "English", l == Lang::En).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::En, cx)))),
        );

        let hotkey_status = self.settings.hotkey_status.clone();
        let hotkey_row = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().w(px(280.)).child(self.settings.hotkey.clone()))
                    .child(button("hotkey-apply", l.t("应用", "Apply"), BtnKind::Primary).on_click(cx.listener(|wb, _, _, cx| {
                        let spec = wb.settings.hotkey.read(cx).text().trim().to_string();
                        wb.apply_hotkey(spec, cx);
                    })))
                    .child(button("hotkey-clear", l.t("解除绑定", "Unbind"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                        wb.settings.hotkey.update(cx, |t, cx| t.set_text("", cx));
                        wb.apply_hotkey(String::new(), cx);
                    }))),
            )
            .when_some(hotkey_status, |d, (ok, msg)| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_color(c(if ok { theme::GREEN_INK } else { theme::RED_INK }))
                        .child(glyph(if ok { "ok" } else { "failed" }, 13.))
                        .child(msg),
                )
            });

        let tray = settings.minimize_to_tray;
        let tray_row = check_box("tray", tray, l.t(
            "关闭窗口时留在托盘：任务继续跑，parley 命令行也能连上",
            "Keep running in the tray when the window closes: jobs continue and the parley CLI still connects",
        ))
        .on_click(cx.listener(move |wb, _, _, cx| {
            let update = GlobalSettingsUpdate { minimize_to_tray: Some(!tray), ..Default::default() };
            if let Err(e) = Self::engine(cx).update_settings(update) {
                wb.notify_user(Tone::Danger, e.to_string());
            }
            cx.notify();
        }));

        let mut vendors = div().flex().flex_col().rounded(px(theme::R_CARD)).border_1().border_color(c(theme::BORDER)).overflow_hidden();
        match &self.doctor {
            Load::Ready(report) => {
                for (ix, v) in Vendor::ALL.into_iter().enumerate() {
                    let Some(d) = report.vendors.get(v.as_str()) else { continue };
                    let mut facts: Vec<String> = Vec::new();
                    if let Some(m) = &d.configured_model {
                        facts.push(format!("{} {m}", l.t("模型", "model")));
                    }
                    if let Some(p) = &d.model_provider {
                        facts.push(format!("{} {p}", l.t("提供方", "provider")));
                    }
                    if let Some(e) = &d.model_reasoning_effort {
                        facts.push(format!("{} {e}", l.t("推理强度", "effort")));
                    }
                    if d.isolated_from_ide == Some(true) {
                        facts.push(l.t("与 IDE 数据隔离", "isolated from the IDE").into());
                    }
                    let (glyph_name, state) = if !d.available {
                        ("failed", l.t("没找到", "Not found"))
                    } else if d.auth_initialized == Some(false) {
                        ("review", l.t("还没登录", "Not signed in"))
                    } else {
                        ("ok", l.t("可用", "Ready"))
                    };
                    let needs_login = v == Vendor::Claude && d.available && d.auth_initialized == Some(false);
                    vendors = vendors.child(
                        div()
                            .flex()
                            .gap(px(12.))
                            .px(px(14.))
                            .py(px(12.))
                            .when(ix > 0, |el| el.border_t_1().border_color(c(theme::BORDER)))
                            .child(div().pt(px(1.)).child(brand(v, 20.)))
                            .child(
                                grow()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(div().font_weight(FontWeight::SEMIBOLD).child(format::vendor_name(v)))
                                            .child(glyph(glyph_name, 13.))
                                            .child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(state)),
                                    )
                                    .child(div().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::FAINT)).child(if d.binary.is_empty() { "—".to_string() } else { d.binary.clone() }))
                                    .when(!facts.is_empty(), |el| el.child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::TEXT_2)).child(facts.join(" · "))))
                                    .when(needs_login, |el| {
                                        el.child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(l.t(
                                            "Parley 用一个独立的账号目录运行 Claude，需要在这里登录一次；不影响你平时用的 Claude。",
                                            "Parley runs Claude with its own isolated home; sign in once here. Your everyday Claude is not affected.",
                                        )))
                                    })
                                    .when(!d.available && !d.hint.is_empty(), |el| el.child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::RED_INK)).child(d.hint.clone()))),
                            )
                            .when(needs_login, |el| {
                                el.child(button("claude-login", l.t("在内置终端登录", "Sign in"), BtnKind::Primary).on_click(cx.listener(|wb, _, window, cx| {
                                    wb.terminals.update(cx, |t, cx| t.open_claude_login(window, cx));
                                    wb.view = MainView::Terminal;
                                    cx.notify();
                                })))
                            }),
                    );
                }
            }
            Load::Failed(e) => vendors = vendors.child(div().p(px(12.)).text_color(c(theme::RED_INK)).child(e.clone())),
            _ => vendors = vendors.child(div().p(px(12.)).text_color(c(theme::MUTED)).child(l.t("正在检测三家 CLI…", "Checking the three CLIs…"))),
        }

        let env = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(kv(l.t("数据目录", "Data folder"), settings.parley_home.clone()))
            .child(kv(l.t("命名管道", "Named pipe"), format!("{pipe} · {}", if self.ipc_online { l.t("在线", "online") } else { l.t("离线", "offline") })))
            .when_some(self.doctor.ready().map(|d| d.proxy_env.https_proxy.clone()).filter(|p| !p.is_empty()), |d, p| d.child(kv("HTTPS_PROXY", p)));

        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                header_bar()
                    .px(px(24.))
                    .child(grow().text_size(px(theme::TEXT_LG)).font_weight(FontWeight::SEMIBOLD).child(l.t("设置", "Settings")))
                    .child(button("recheck", l.t("重新检测", "Check again"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                        wb.doctor = Load::Loading;
                        wb.load_doctor(cx);
                        wb.load_usage(true, cx);
                        cx.notify();
                    }))),
            )
            .when_some(self.render_notice(cx), |d, n| d.child(n))
            .child(
                div().id("settings-body").flex_1().min_h(px(0.)).overflow_y_scroll().child(
                    div()
                        .max_w(px(760.))
                        .px(px(36.))
                        .py(px(24.))
                        .flex()
                        .flex_col()
                        .gap(px(28.))
                        .child(section(l.t("界面语言", "Language"), None, lang_row))
                        .child(section(
                            l.t("全局快捷键", "Global hotkey"),
                            Some(l.t("默认不绑定。设置后在任何地方按下都会把 Parley 叫到前台；被别的程序占用时不会保存。", "Unbound by default. Once set it brings Parley forward from anywhere; a combination another app already uses is not saved.")),
                            hotkey_row,
                        ))
                        .child(section(l.t("关闭窗口时", "When the window closes"), None, tray_row))
                        .child(section(
                            l.t("三家代理", "Vendors"),
                            Some(l.t("每家都在自己的官方客户端里运行，Parley 不代理请求、不读取登录凭据。", "Each runs in its own official client; Parley never proxies requests or reads credentials.")),
                            vendors,
                        ))
                        .child(section(l.t("运行环境", "Environment"), None, env)),
                ),
            )
    }
}

fn section(title: &'static str, note: Option<&'static str>, body: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_size(px(theme::TEXT_LG)).font_weight(FontWeight::SEMIBOLD).child(title))
                .when_some(note, |d, n| d.child(div().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(n))),
        )
        .child(body)
}

fn kv(label: &'static str, value: impl Into<SharedString>) -> impl IntoElement {
    div()
        .flex()
        .gap(px(12.))
        .child(div().w(px(120.)).flex_none().text_size(px(theme::TEXT_SM)).text_color(c(theme::MUTED)).child(label))
        .child(grow().font_family(theme::FONT_MONO).text_size(px(theme::TEXT_SM)).text_color(c(theme::TEXT_2)).child(value.into()))
}
