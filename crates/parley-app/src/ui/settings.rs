//! Settings: language, global hotkey (unbound by default), close-to-tray, vendor diagnostics
//! and the isolated Claude login.

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, SharedString, Subscription, Window};
use parley_core::{GlobalSettingsUpdate, RoomGcReport, RoomGcRequest, Vendor};

use super::components::{brand, button, button_disabled, check_box, glyph, grow, segment, segmented, BtnKind, Tone};
// Settings render as the body of the Settings dialog (see room_modal.rs).
use super::format;
use super::i18n::Lang;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c, ThemeKind};
use super::{Load, Workbench};
use crate::host::ParleyHost;

pub struct SettingsState {
    pub hotkey: Entity<TextInput>,
    pub hotkey_status: Option<(bool, SharedString)>,
    pub gc_busy: bool,
    pub gc_report: Option<RoomGcReport>,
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
        Self { hotkey, hotkey_status: None, gc_busy: false, gc_report: None, _sub: sub }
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

    fn run_storage_gc(&mut self, dry_run: bool, cx: &mut Context<Self>) {
        if self.settings.gc_busy {
            return;
        }
        self.settings.gc_busy = true;
        let engine = Self::engine(cx);
        let req = RoomGcRequest {
            dry_run,
            ..RoomGcRequest::default()
        };
        self.run_async(cx, async move { engine.gc_storage(req).await }, |wb, res, _| {
            wb.settings.gc_busy = false;
            match res {
                Ok(report) => wb.settings.gc_report = Some(report),
                Err(e) => wb.notify_user(Tone::Danger, e),
            }
        });
        cx.notify();
    }

    pub(crate) fn render_settings_body(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let l = self.lang;
        let host = cx.global::<ParleyHost>();
        let settings = host.engine.settings();
        let pipe = host.pipe_name.clone();

        let lang_row = div().flex().child(
            segmented()
                .child(segment("lang-zh", "中文", l == Lang::Zh).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::Zh, cx))))
                .child(segment("lang-en", "English", l == Lang::En).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::En, cx)))),
        );

        let look = theme::kind();
        let serif = self.prefs.serif_ai;
        let look_row = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div().flex().child(
                    segmented()
                        .child(segment("look-crisp", l.t("清爽工具", "Crisp"), look == ThemeKind::Crisp).on_click(cx.listener(move |wb, _, _, cx| wb.set_theme(ThemeKind::Crisp, serif, cx))))
                        .child(segment("look-ivory", l.t("米白", "Ivory"), look == ThemeKind::Ivory).on_click(cx.listener(move |wb, _, _, cx| wb.set_theme(ThemeKind::Ivory, serif, cx)))),
                ),
            )
            .when(look == ThemeKind::Ivory, |d| {
                d.child(
                    check_box("serif-ai", serif, l.t("AI 回复用衬线字（像 claude.ai 的对话）", "Set AI replies in a serif (like claude.ai)"))
                        .on_click(cx.listener(move |wb, _, _, cx| wb.set_theme(ThemeKind::Ivory, !serif, cx))),
                )
            });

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
                        .text_color(c(if ok { theme::p().GREEN_INK } else { theme::p().RED_INK }))
                        .child(glyph(if ok { "ok" } else { "failed" }, 13.))
                        .child(msg),
                )
            });

        let tray = settings.minimize_to_tray;
        let notify_done = settings.notify_on_complete;
        let tray_row = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                check_box("tray", tray, l.t(
                    "关闭窗口时留在托盘：任务继续跑，parley 命令行也能连上",
                    "Keep running in the tray when the window closes: jobs continue and the parley CLI still connects",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    let update = GlobalSettingsUpdate { minimize_to_tray: Some(!tray), ..Default::default() };
                    if let Err(e) = Self::engine(cx).update_settings(update) {
                        wb.notify_user(Tone::Danger, e.to_string());
                    }
                    cx.notify();
                })),
            )
            .child(
                check_box("notify-done", notify_done, l.t(
                    "后台回复完成时在托盘与侧边栏轻提醒（绝不显示消息正文或代码）",
                    "Show quiet tray & sidebar indicator when background replies finish (never leaks message or code content)",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    let update = GlobalSettingsUpdate { notify_on_complete: Some(!notify_done), ..Default::default() };
                    if let Err(e) = Self::engine(cx).update_settings(update) {
                        wb.notify_user(Tone::Danger, e.to_string());
                    }
                    cx.notify();
                })),
            );

        let isolate_codex = settings.isolate_codex_home;
        let gc_busy = self.settings.gc_busy;
        let gc_report = self.settings.gc_report.clone();
        let hygiene_row = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                check_box("isolate-codex", isolate_codex, l.t(
                    "隔离 Codex 会话目录（同步认证与配置，会话留在 Parley 内部，不污染个人 ~/.codex 与 TokenPulse）",
                    "Isolate Codex sessions inside Parley (syncs auth & config, keeps personal ~/.codex and TokenPulse clean)",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    let update = GlobalSettingsUpdate { isolate_codex_home: Some(!isolate_codex), ..Default::default() };
                    if let Err(e) = Self::engine(cx).update_settings(update) {
                        wb.notify_user(Tone::Danger, e.to_string());
                    } else {
                        wb.load_doctor(cx);
                    }
                    cx.notify();
                })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(if gc_busy {
                        button_disabled("gc-preview", l.t("扫描中…", "Scanning…"))
                    } else {
                        button("gc-preview", l.t("扫描可清理项", "Preview GC"), BtnKind::Secondary)
                            .on_click(cx.listener(|wb, _, _, cx| wb.run_storage_gc(true, cx)))
                    })
                    .child(if gc_busy {
                        button_disabled("gc-apply", l.t("清理中…", "Cleaning…"))
                    } else {
                        button("gc-apply", l.t("立即清理", "Clean now"), BtnKind::Primary)
                            .on_click(cx.listener(|wb, _, _, cx| wb.run_storage_gc(false, cx)))
                    }),
            )
            .when_some(gc_report, |d, rep| {
                let prefix = if rep.dry_run {
                    l.t("可清理：", "Reclaimable: ")
                } else {
                    l.t("已清理：", "Cleaned: ")
                };
                let summary = match l {
                    Lang::Zh => format!(
                        "{prefix}事件 {} 条 · 溢出文件 {} 个 · 孤儿分支 {} 个 · 残留目录 {} 个",
                        rep.pruned_events,
                        rep.pruned_spill_files,
                        rep.deleted_branches.len(),
                        rep.cleaned_orphan_dirs.len()
                    ),
                    Lang::En => format!(
                        "{prefix}{} events · {} spill files · {} orphan branches · {} leftover dirs",
                        rep.pruned_events,
                        rep.pruned_spill_files,
                        rep.deleted_branches.len(),
                        rep.cleaned_orphan_dirs.len()
                    ),
                };
                d.child(
                    div()
                        .text_size(px(theme::p().TEXT_SM))
                        .text_color(c(theme::p().TEXT_2))
                        .child(summary),
                )
            });

        let mut vendors = div().flex().flex_col().rounded(px(theme::p().R_CARD)).border_1().border_color(c(theme::p().BORDER)).overflow_hidden();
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
                            .when(ix > 0, |el| el.border_t_1().border_color(c(theme::p().BORDER)))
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
                                            .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(state)),
                                    )
                                    .child(div().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(if d.binary.is_empty() { "—".to_string() } else { d.binary.clone() }))
                                    .when(!facts.is_empty(), |el| el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().TEXT_2)).child(facts.join(" · "))))
                                    .when(needs_login, |el| {
                                        el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(l.t(
                                            "Parley 用一个独立的账号目录运行 Claude，需要在这里登录一次；不影响你平时用的 Claude。",
                                            "Parley runs Claude with its own isolated home; sign in once here. Your everyday Claude is not affected.",
                                        )))
                                    })
                                    .when(!d.available && !d.hint.is_empty(), |el| el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().RED_INK)).child(d.hint.clone()))),
                            )
                            .when(needs_login, |el| {
                                el.child(button("claude-login", l.t("在内置终端登录", "Sign in"), BtnKind::Primary).on_click(cx.listener(|wb, _, window, cx| wb.open_claude_login(window, cx))))
                            }),
                    );
                }
            }
            Load::Failed(e) => vendors = vendors.child(div().p(px(12.)).text_color(c(theme::p().RED_INK)).child(e.clone())),
            _ => vendors = vendors.child(div().p(px(12.)).text_color(c(theme::p().MUTED)).child(l.t("正在检测三家 CLI…", "Checking the three CLIs…"))),
        }

        let env = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(kv(l.t("数据目录", "Data folder"), settings.parley_home.clone()))
            .child(kv(l.t("命名管道", "Named pipe"), format!("{pipe} · {}", if self.ipc_online { l.t("在线", "online") } else { l.t("离线", "offline") })))
            .when_some(self.doctor.ready().map(|d| d.proxy_env.https_proxy.clone()).filter(|p| !p.is_empty()), |d, p| d.child(kv("HTTPS_PROXY", p)));

        div()
            .px(px(24.))
            .py(px(20.))
            .flex()
            .flex_col()
            .gap(px(26.))
            .child(section(l.t("界面语言", "Language"), None, lang_row))
            .child(section(
                l.t("界面风格", "Look"),
                Some(l.t("清爽工具：冷白、细线，像 Linear / Raycast。米白：米白底、墨黑字、陶土橙点缀、衬线标题，像 anthropic.com。切换马上生效。", "Crisp: cool white and hairlines, like Linear / Raycast. Ivory: ivory ground, ink text, a clay accent and serif titles, like anthropic.com. Applies at once.")),
                look_row,
            ))
            .child(section(
                l.t("全局快捷键", "Global hotkey"),
                Some(l.t("默认不绑定。设置后在任何地方按下都会把 Parley 叫到前台；被别的程序占用时不会保存。", "Unbound by default. Once set it brings Parley forward from anywhere; a combination another app already uses is not saved.")),
                hotkey_row,
            ))
            .child(section(l.t("关闭窗口与提醒", "Window & alerts"), None, tray_row))
            .child(section(
                l.t("会话隔离与存储清理", "Session hygiene & GC"),
                Some(l.t("管理 Codex 隔离、裁剪超限事件日志与过期溢出文件，以及清理孤儿分支和残留目录。", "Control Codex session isolation and reclaim excess event logs, expired spill transcripts, orphan branches and leftover session dirs.")),
                hygiene_row,
            ))
            .child(section(
                l.t("三家代理", "Vendors"),
                Some(l.t("每家都在自己的官方客户端里运行，Parley 不代理请求、不读取登录凭据。", "Each runs in its own official client; Parley never proxies requests or reads credentials.")),
                vendors,
            ))
            .child(section(l.t("运行环境", "Environment"), None, env))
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
                .child(div().text_size(px(theme::p().TEXT_LG)).font_weight(FontWeight::SEMIBOLD).child(title))
                .when_some(note, |d, n| d.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(n))),
        )
        .child(body)
}

fn kv(label: &'static str, value: impl Into<SharedString>) -> impl IntoElement {
    div()
        .flex()
        .gap(px(12.))
        .child(div().w(px(120.)).flex_none().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(label))
        .child(grow().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().TEXT_2)).child(value.into()))
}
