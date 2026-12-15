//! Settings: four calm tabs (General, Agents & login, Permissions & timeouts, Storage & updates),
//! language, look, global hotkey (unbound by default), close-to-tray + native notifications,
//! session hygiene & storage GC, vendor diagnostics + 3-vendor terminal login, model catalog
//! status, and GitHub Releases auto-update + repository links.

use gpui::{div, prelude::*, px, relative, ClickEvent, Context, Entity, FontWeight, SharedString, Subscription, Window};
use parley_core::{
    config::ClaudeExecutionMode, detect_install_kind, open_external_url, CatalogSource,
    ClaudeWritePermission, GlobalSettingsUpdate, InstallKind, RoomGcReport, RoomGcRequest,
    StagedUpdate, UpdateCheckResult, UpdateDownloadProgress, Vendor, VendorQuotaSnapshot,
    ENGINE_VERSION, RELEASES_URL, REPO_URL,
};

use super::components::{
    brand, button, button_disabled, button_icon, callout, check_box, chip, glyph, grow, icon,
    segment, segmented, BtnKind, Tone,
};
// Settings render as the body of the Settings dialog (see room_modal.rs).
use super::format;
use super::i18n::Lang;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c, ThemeKind};
use super::{Load, Workbench};
use crate::host::ParleyHost;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    Agents,
    Permissions,
    StorageUpdates,
}

#[derive(Clone, Debug)]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate(UpdateCheckResult),
    Available(UpdateCheckResult),
    Downloading {
        check: UpdateCheckResult,
        progress: Option<UpdateDownloadProgress>,
    },
    Ready {
        check: UpdateCheckResult,
        staged: StagedUpdate,
        confirm_interrupt: bool,
    },
    Applying(String),
    Failed(String),
}

impl UpdatePhase {
    pub fn has_attention(&self) -> bool {
        matches!(
            self,
            UpdatePhase::Available(_)
                | UpdatePhase::Downloading { .. }
                | UpdatePhase::Ready { .. }
        )
    }

    pub fn rail_banner_label(&self, l: Lang) -> Option<String> {
        match self {
            UpdatePhase::Available(c) => Some(match l {
                Lang::Zh => format!("发现新版本 v{}", c.latest_version),
                Lang::En => format!("Update v{} available", c.latest_version),
            }),
            UpdatePhase::Downloading { check, progress } => {
                let pct = progress
                    .as_ref()
                    .and_then(|p| {
                        p.total_bytes.filter(|&t| t > 0).map(|t| {
                            ((p.downloaded_bytes as f64 / t as f64) * 100.0).clamp(0.0, 100.0)
                        })
                    })
                    .map(|v| format!(" {v:.0}%"))
                    .unwrap_or_default();
                Some(match l {
                    Lang::Zh => format!("下载 v{}{pct}…", check.latest_version),
                    Lang::En => format!("Downloading v{}{pct}…", check.latest_version),
                })
            }
            UpdatePhase::Ready { check, .. } => Some(match l {
                Lang::Zh => format!("v{} 已就绪，点击安装", check.latest_version),
                Lang::En => format!("v{} ready to install", check.latest_version),
            }),
            _ => None,
        }
    }
}

pub struct SettingsState {
    pub tab: SettingsTab,
    pub hotkey: Entity<TextInput>,
    pub hotkey_status: Option<(bool, SharedString)>,
    pub gc_busy: bool,
    pub gc_report: Option<RoomGcReport>,
    pub install_kind: InstallKind,
    pub update: UpdatePhase,
    pub pending_data_home: Option<String>,
    _sub: Subscription,
}

impl SettingsState {
    pub fn new(_window: &mut Window, cx: &mut Context<Workbench>, lang: Lang) -> Self {
        let current = cx.global::<ParleyHost>().engine.settings().global_hotkey;
        let hotkey = cx.new(|cx| {
            let mut t = TextInput::single(
                cx,
                lang.t("例如 Ctrl+Alt+P；留空表示不绑定", "e.g. Ctrl+Alt+P; leave empty to unbind"),
            )
            .mono();
            t.set_text(current, cx);
            t
        });
        let sub = cx.subscribe(&hotkey, |wb, input, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => {
                let spec = input.read(cx).text().trim().to_string();
                wb.apply_hotkey(spec, cx);
            }
            InputEvent::Cancel => {
                wb.try_close_modal(cx);
            }
            _ => {}
        });
        Self {
            tab: SettingsTab::General,
            hotkey,
            hotkey_status: None,
            gc_busy: false,
            gc_report: None,
            install_kind: detect_install_kind(),
            update: UpdatePhase::Idle,
            pending_data_home: parley_core::config::read_parley_home_marker()
                .map(|p| p.to_string_lossy().to_string()),
            _sub: sub,
        }
    }
}

impl Workbench {
    fn pick_custom_data_home(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let pick = cx
            .global::<ParleyHost>()
            .pick_repo_folder(l.t("选择 Parley 数据目录", "Choose Parley data folder"));
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = pick.await else { return };
            let path_for_write = path.clone();
            let _ = this.update(cx, |wb, cx| {
                wb.run_blocking(
                    cx,
                    move |_| parley_core::config::write_parley_home_marker(Some(&path_for_write)),
                    move |wb, res, cx| match res {
                        Ok(saved) => {
                            let saved_s = saved.to_string_lossy().to_string();
                            wb.settings.pending_data_home = Some(saved_s.clone());
                            let msg = match l {
                                Lang::Zh => format!("已将数据目录设为 {saved_s}，重启 Parley 后生效（如需保留旧记录，退出后可将原数据目录内容复制过去）。"),
                                Lang::En => format!("Data folder set to {saved_s}. Restart Parley to apply (copy existing files after quitting if you want to keep old history)."),
                            };
                            wb.notify_user(Tone::Success, msg);
                            cx.notify();
                        }
                        Err(e) => wb.notify_user(Tone::Danger, e),
                    },
                );
            });
        })
        .detach();
    }

    fn reset_custom_data_home(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        self.run_blocking(
            cx,
            move |_| parley_core::config::write_parley_home_marker(None),
            move |wb, res, cx| match res {
                Ok(default_path) => {
                    wb.settings.pending_data_home = None;
                    let def_s = default_path.to_string_lossy().to_string();
                    let msg = match l {
                        Lang::Zh => format!("已恢复默认数据目录（{def_s}），重启 Parley 后生效。"),
                        Lang::En => format!("Restored default data folder ({def_s}). Restart Parley to apply."),
                    };
                    wb.notify_user(Tone::Success, msg);
                    cx.notify();
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            },
        );
    }

    fn open_local_folder(&mut self, path: String, cx: &mut Context<Self>) {
        let p = std::path::PathBuf::from(path);
        if let Err(e) = crate::desktop::open_folder_in_explorer(&p) {
            self.notify_user(Tone::Danger, e);
            cx.notify();
        }
    }

    /// Persist a `GlobalSettingsUpdate` off the UI thread so `config.toml` disk writes never stall GPUI.
    fn update_global_settings(
        &mut self,
        update: GlobalSettingsUpdate,
        reload_doctor: bool,
        cx: &mut Context<Self>,
    ) {
        self.run_blocking(
            cx,
            move |eng| eng.update_settings(update).map(|_| ()),
            move |wb, res, cx| match res {
                Ok(()) => {
                    if reload_doctor {
                        wb.load_doctor(cx);
                        wb.refresh_models(None, true, cx);
                    }
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            },
        );
    }

    /// Register with the OS first; persist only what the OS accepted.
    fn apply_hotkey(&mut self, spec: String, cx: &mut Context<Self>) {
        let l = self.lang;
        match crate::desktop::apply_global_hotkey(cx, &spec) {
            Ok(()) => {
                let spec_for_msg = spec.clone();
                let update = GlobalSettingsUpdate {
                    global_hotkey: Some(spec),
                    ..Default::default()
                };
                self.run_blocking(
                    cx,
                    move |eng| eng.update_settings(update).map(|_| ()),
                    move |wb, res, _| {
                        wb.settings.hotkey_status = Some(match res {
                            Ok(()) if spec_for_msg.is_empty() => {
                                (true, l.t("已解除全局快捷键。", "Global hotkey unbound.").into())
                            }
                            Ok(()) => (true, format!("{} {spec_for_msg}", l.t("已绑定：", "Bound:")).into()),
                            Err(e) => (false, e.into()),
                        });
                    },
                );
            }
            Err(e) => {
                self.settings.hotkey_status =
                    Some((false, format!("{} {e}", l.t("没有保存：", "Not saved:")).into()));
            }
        }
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

    pub(crate) fn open_external(&mut self, url: &str, cx: &mut Context<Self>) {
        let url = url.to_string();
        self.run_blocking(
            cx,
            move |_| open_external_url(&url),
            |wb, res, _| {
                if let Err(e) = res {
                    wb.notify_user(Tone::Danger, e);
                }
            },
        );
    }

    pub(crate) fn check_for_updates(&mut self, force: bool, silent: bool, cx: &mut Context<Self>) {
        if matches!(
            self.settings.update,
            UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::Applying(_)
        ) {
            return;
        }
        if silent && !matches!(self.settings.update, UpdatePhase::Idle) {
            return;
        }
        if !silent {
            self.settings.update = UpdatePhase::Checking;
            cx.notify();
        }
        self.run_blocking(
            cx,
            move |eng| eng.check_for_updates(force),
            move |wb, res, _| match res {
                Ok(check) => {
                    wb.settings.install_kind = check.install_kind;
                    if check.update_available {
                        wb.settings.update = UpdatePhase::Available(check);
                    } else if !silent || matches!(wb.settings.update, UpdatePhase::Idle) {
                        wb.settings.update = UpdatePhase::UpToDate(check);
                    }
                }
                Err(e) => {
                    if silent {
                        tracing::warn!("Background update check skipped: {e}");
                    } else {
                        wb.settings.update = UpdatePhase::Failed(e);
                    }
                }
            },
        );
    }

    pub(crate) fn on_update_progress(
        &mut self,
        progress: UpdateDownloadProgress,
        cx: &mut Context<Self>,
    ) {
        if let UpdatePhase::Downloading {
            progress: ref mut slot,
            ..
        } = self.settings.update
        {
            *slot = Some(progress);
            cx.notify();
        }
    }

    fn start_update_download(&mut self, cx: &mut Context<Self>) {
        let check = match &self.settings.update {
            UpdatePhase::Available(c) => c.clone(),
            _ => return,
        };
        self.settings.update = UpdatePhase::Downloading {
            check: check.clone(),
            progress: None,
        };
        let check_for_done = check.clone();
        self.run_blocking(
            cx,
            move |eng| eng.download_update(&check),
            move |wb, res, _| match res {
                Ok(staged) => {
                    wb.settings.update = UpdatePhase::Ready {
                        check: check_for_done,
                        staged,
                        confirm_interrupt: false,
                    };
                }
                Err(e) => {
                    wb.settings.update = UpdatePhase::Failed(e);
                }
            },
        );
        cx.notify();
    }

    fn apply_ready_update(&mut self, cx: &mut Context<Self>) {
        let (staged, already_confirmed) = match &self.settings.update {
            UpdatePhase::Ready {
                staged,
                confirm_interrupt,
                ..
            } => (staged.clone(), *confirm_interrupt),
            _ => return,
        };

        let has_running = !self.active.is_empty() || !self.active_jobs.is_empty();
        if has_running && !already_confirmed && staged.install_kind != InstallKind::Dev {
            if let UpdatePhase::Ready {
                ref mut confirm_interrupt,
                ..
            } = self.settings.update
            {
                *confirm_interrupt = true;
            }
            cx.notify();
            return;
        }

        let l = self.lang;
        let pid = std::process::id();
        self.run_blocking(
            cx,
            move |eng| eng.apply_staged_update(&staged, pid),
            move |wb, res, cx| match res {
                Ok(res) => {
                    if res.should_quit {
                        wb.settings.update = UpdatePhase::Applying(
                            l.t(
                                "正在退出并启动更新程序，稍后将自动重新打开 Parley…",
                                "Closing Parley to apply the verified update and relaunch…",
                            )
                            .to_string(),
                        );
                        cx.global::<ParleyHost>().quit_app();
                    } else {
                        wb.notify_user(Tone::Success, res.message);
                    }
                }
                Err(e) => {
                    wb.settings.update = UpdatePhase::Failed(e);
                }
            },
        );
        cx.notify();
    }

    fn render_update_banner(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let l = self.lang;
        match &self.settings.update {
            UpdatePhase::Available(check) => {
                let release_url = check.release_url.clone();
                let notes_preview = preview_notes(&check.release_notes, 8);
                let can_auto_download =
                    check.asset.is_some() && check.sha256sums_url.is_some();
                let asset_meta = check.asset.as_ref().map(|a| {
                    let mb = a.size as f64 / (1024.0 * 1024.0);
                    format!("{} ({mb:.1} MB)", a.name)
                });
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .p(px(14.))
                        .rounded(px(theme::p().R_CARD))
                        .border_1()
                        .border_color(c(theme::p().BORDER_CONTROL))
                        .bg(c(theme::p().BLUE_TINT))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(icon("package", 16., theme::p().BLUE_INK))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c(theme::p().TEXT))
                                        .child(match l {
                                            Lang::Zh => format!(
                                                "发现新版本 v{} → v{}",
                                                check.current_version, check.latest_version
                                            ),
                                            Lang::En => format!(
                                                "Update available: v{} → v{}",
                                                check.current_version, check.latest_version
                                            ),
                                        }),
                                )
                                .child(div().flex_1())
                                .when_some(asset_meta, |d, m| {
                                    d.child(
                                        div()
                                            .font_family(theme::p().FONT_MONO)
                                            .text_size(px(theme::p().TEXT_XS))
                                            .text_color(c(theme::p().MUTED))
                                            .child(m),
                                    )
                                }),
                        )
                        .when(!notes_preview.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_size(px(theme::p().TEXT_SM))
                                    .text_color(c(theme::p().TEXT_2))
                                    .child(notes_preview),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .when(can_auto_download, |d| {
                                    d.child(
                                        button_icon(
                                            "upd-download",
                                            "arrow-down",
                                            l.t("下载并校验更新", "Download & verify"),
                                            BtnKind::Primary,
                                        )
                                        .on_click(cx.listener(|wb, _, _, cx| {
                                            wb.start_update_download(cx);
                                        })),
                                    )
                                })
                                .child(
                                    button(
                                        "upd-open-release",
                                        l.t("查看 Release", "View release"),
                                        BtnKind::Secondary,
                                    )
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        wb.open_external(&release_url, cx);
                                    })),
                                )
                                .when(!can_auto_download, |d| {
                                    d.child(
                                        div()
                                            .text_size(px(theme::p().TEXT_XS))
                                            .text_color(c(theme::p().MUTED))
                                            .child(l.t(
                                                "该版本缺少对应资产或 SHA256SUMS.txt，请前往发布页手动下载。",
                                                "Matching asset or SHA256SUMS.txt is missing; download from GitHub Releases.",
                                            )),
                                    )
                                }),
                        ),
                )
            }
            UpdatePhase::Downloading { check, progress } => {
                let (phase_label, ratio, detail) = match progress {
                    Some(p) => {
                        let phase_str = match p.phase.as_str() {
                            "fetching_checksum" => {
                                l.t("正在获取 SHA256SUMS.txt…", "Fetching SHA256SUMS.txt…")
                            }
                            "verifying" => {
                                l.t("正在校验 SHA-256 哈希…", "Verifying SHA-256 checksum…")
                            }
                            _ => l.t("正在下载更新包…", "Downloading update…"),
                        };
                        let r = p
                            .total_bytes
                            .filter(|&t| t > 0)
                            .map(|t| (p.downloaded_bytes as f32 / t as f32).clamp(0.0, 1.0));
                        let det = match p.total_bytes.filter(|&t| t > 0) {
                            Some(t) => format!(
                                "{:.1} / {:.1} MB ({:.0}%)",
                                p.downloaded_bytes as f64 / (1024.0 * 1024.0),
                                t as f64 / (1024.0 * 1024.0),
                                r.unwrap_or(0.0) * 100.0
                            ),
                            None if p.downloaded_bytes > 0 => format!(
                                "{:.1} MB",
                                p.downloaded_bytes as f64 / (1024.0 * 1024.0)
                            ),
                            None => String::new(),
                        };
                        (phase_str, r.unwrap_or(0.15), det)
                    }
                    None => (l.t("准备下载…", "Preparing download…"), 0.08, String::new()),
                };

                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .p(px(14.))
                        .rounded(px(theme::p().R_CARD))
                        .border_1()
                        .border_color(c(theme::p().BORDER_CONTROL))
                        .bg(c(theme::p().SUBTLE))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(match l {
                                    Lang::Zh => format!("正在更新到 v{}", check.latest_version),
                                    Lang::En => format!("Updating to v{}", check.latest_version),
                                }))
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .font_family(theme::p().FONT_MONO)
                                        .text_size(px(theme::p().TEXT_XS))
                                        .text_color(c(theme::p().MUTED))
                                        .child(detail),
                                ),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(5.))
                                .rounded(px(3.))
                                .bg(c(theme::p().SEGMENT_BG))
                                .overflow_hidden()
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(ratio))
                                        .rounded(px(3.))
                                        .bg(c(theme::p().BLUE)),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().MUTED))
                                .child(phase_label),
                        ),
                )
            }
            UpdatePhase::Ready {
                check,
                staged,
                confirm_interrupt,
            } => {
                let release_url = check.release_url.clone();
                let short_sha = staged.sha256.chars().take(12).collect::<String>();
                let is_dev = staged.install_kind == InstallKind::Dev;
                let action_label = if is_dev {
                    l.t("查看校验文件路径", "Show verified path")
                } else if *confirm_interrupt {
                    l.t("确认中断回复并立即更新", "Confirm interrupt & update now")
                } else {
                    match staged.install_kind {
                        InstallKind::Installed => l.t("安装更新并重启", "Install & restart"),
                        InstallKind::Portable => l.t("替换并重启", "Replace & restart"),
                        InstallKind::Dev => l.t("查看校验文件路径", "Show verified path"),
                    }
                };
                let btn_kind = if *confirm_interrupt {
                    BtnKind::Confirm
                } else {
                    BtnKind::Primary
                };

                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(10.))
                        .p(px(14.))
                        .rounded(px(theme::p().R_CARD))
                        .border_1()
                        .border_color(c(theme::p().GREEN_LINE))
                        .bg(c(theme::p().GREEN_TINT))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(glyph("ok", 14.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c(theme::p().TEXT))
                                        .child(match l {
                                            Lang::Zh => format!(
                                                "Parley v{} 已下载并通过 SHA-256 校验",
                                                staged.version
                                            ),
                                            Lang::En => format!(
                                                "Parley v{} downloaded & SHA-256 verified",
                                                staged.version
                                            ),
                                        }),
                                )
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .font_family(theme::p().FONT_MONO)
                                        .text_size(px(theme::p().TEXT_XS))
                                        .text_color(c(theme::p().MUTED))
                                        .child(format!("sha256:{short_sha}…")),
                                ),
                        )
                        .when(*confirm_interrupt, |d| {
                            d.child(
                                div()
                                    .text_size(px(theme::p().TEXT_SM))
                                    .text_color(c(theme::p().AMBER_INK))
                                    .child(l.t(
                                        "当前还有 AI 正在回复，重启会中断进行中的任务；再次点击确认立即更新。",
                                        "Replies are still running and will be interrupted on restart; click again to proceed.",
                                    )),
                            )
                        })
                        .when(is_dev, |d| {
                            d.child(
                                div()
                                    .font_family(theme::p().FONT_MONO)
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().TEXT_2))
                                    .child(staged.file_path.clone()),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    button("upd-apply", action_label, btn_kind).on_click(
                                        cx.listener(|wb, _, _, cx| wb.apply_ready_update(cx)),
                                    ),
                                )
                                .child(
                                    button(
                                        "upd-ready-release",
                                        l.t("查看 Release", "View release"),
                                        BtnKind::Secondary,
                                    )
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        wb.open_external(&release_url, cx);
                                    })),
                                ),
                        ),
                )
            }
            UpdatePhase::Applying(msg) => Some(callout(
                Tone::Success,
                div().text_size(px(theme::p().TEXT_SM)).child(msg.clone()),
            )),
            _ => None,
        }
    }

    pub(crate) fn render_settings_body(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let l = self.lang;
        let tab = self.settings.tab;
        let has_update_dot = self.settings.update.has_attention();
        let has_agent_attention = self.doctor.ready().map(|rep| {
            Vendor::ALL.into_iter().any(|v| {
                rep.vendors
                    .get(v.as_str())
                    .map(|d| !d.available || d.auth_initialized == Some(false))
                    .unwrap_or(false)
            })
        }).unwrap_or(false);

        let tab_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .pb(px(4.))
            .child(
                segmented()
                    .child(
                        segment("set-tab-general", l.t("常规", "General"), tab == SettingsTab::General)
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.settings.tab = SettingsTab::General;
                                cx.notify();
                            })),
                    )
                    .child(
                        segment("set-tab-agents", l.t("代理与登录", "Agents & login"), tab == SettingsTab::Agents)
                            .when(has_agent_attention && tab != SettingsTab::Agents, |d| {
                                d.gap(px(5.)).child(div().size(px(5.)).rounded_full().bg(c(theme::p().AMBER_INK)))
                            })
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.settings.tab = SettingsTab::Agents;
                                cx.notify();
                            })),
                    )
                    .child(
                        segment("set-tab-perms", l.t("权限与超时", "Permissions & timeouts"), tab == SettingsTab::Permissions)
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.settings.tab = SettingsTab::Permissions;
                                cx.notify();
                            })),
                    )
                    .child(
                        segment("set-tab-storage", l.t("存储与更新", "Storage & updates"), tab == SettingsTab::StorageUpdates)
                            .when(has_update_dot && tab != SettingsTab::StorageUpdates, |d| {
                                d.gap(px(5.)).child(div().size(px(5.)).rounded_full().bg(c(theme::p().BLUE)))
                            })
                            .on_click(cx.listener(|wb, _, _, cx| {
                                wb.settings.tab = SettingsTab::StorageUpdates;
                                cx.notify();
                            })),
                    ),
            );

        let content = match tab {
            SettingsTab::General => self.render_settings_general(cx),
            SettingsTab::Agents => self.render_settings_agents(cx),
            SettingsTab::Permissions => self.render_settings_permissions(cx),
            SettingsTab::StorageUpdates => self.render_settings_storage_updates(cx),
        };

        div()
            .w_full()
            .min_w(px(0.))
            .px(px(24.))
            .py(px(18.))
            .flex()
            .flex_col()
            .gap(px(22.))
            .child(tab_bar)
            .child(content)
    }

    fn render_settings_general(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let l = self.lang;
        let settings = cx.global::<ParleyHost>().engine.settings();

        let lang_row = div().flex().child(
            segmented()
                .child(segment("lang-zh", "中文", l == Lang::Zh).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::Zh, cx))))
                .child(segment("lang-en", "English", l == Lang::En).on_click(cx.listener(|wb, _, _, cx| wb.set_lang(Lang::En, cx)))),
        );

        let look = theme::kind();
        let serif = self.prefs.serif_ai;
        let look_row = div()
            .w_full()
            .min_w(px(0.))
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
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(div().w(px(300.)).min_w(px(180.)).child(self.settings.hotkey.clone()))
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
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                check_box("tray", tray, l.t(
                    "关闭窗口时留在托盘：任务继续跑，parley 命令行也能连上",
                    "Keep running in the tray when the window closes: jobs continue and the parley CLI still connects",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate { minimize_to_tray: Some(!tray), ..Default::default() },
                        false,
                        cx,
                    );
                })),
            )
            .child(
                check_box("notify-done", notify_done, l.t(
                    "窗口在后台时弹出系统通知与侧边栏提醒（仅显示群名与状态，绝不泄露消息正文或代码）",
                    "Send Windows notification & sidebar dot when background replies finish (room & status only, never message or code)",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate { notify_on_complete: Some(!notify_done), ..Default::default() },
                        false,
                        cx,
                    );
                })),
            );

        div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(24.))
            .child(section(l.t("界面语言", "Language"), None, lang_row))
            .child(section(
                l.t("界面风格", "Look"),
                Some(l.t("清爽工具：冷白、细线，像 Linear / Raycast。米白：米白底、墨黑字、陶土橙点缀、衬线标题，像 anthropic.com。切换马上生效。", "Crisp: cool white and hairlines, like Linear / Raycast. Ivory: ivory ground, ink text, a clay accent and serif titles, like anthropic.com. Applies at once.")),
                look_row,
            ))
            .child(section(
                l.t("全局快捷键", "Global hotkey"),
                Some(l.t("默认不绑定。设置后在任何地方按下即可呼出或收起 Parley；被别的程序占用时不会保存。", "Unbound by default. Once set, pressing it toggles Parley forward or hidden from anywhere; taken shortcuts are not saved.")),
                hotkey_row,
            ))
            .child(section(l.t("关闭窗口与提醒", "Window & alerts"), None, tray_row))
    }

    fn render_settings_agents(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let l = self.lang;
        let claude_mode = Self::engine(cx).config_snapshot().claude_execution_mode;
        let refreshing_models = self.is_refreshing_models();

        let mut vendors = div()
            .flex()
            .flex_col()
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(theme::p().BORDER))
            .overflow_hidden();

        match &self.doctor {
            Load::Ready(report) => {
                for (ix, v) in Vendor::ALL.into_iter().enumerate() {
                    let Some(d) = report.vendors.get(v.as_str()) else { continue };
                    let cat = self.model_catalog.vendors.get(v.as_str());
                    let mut facts: Vec<String> = Vec::new();
                    let effective_model = d
                        .configured_model
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| cat.map(|c| c.default_model.as_str()).filter(|s| !s.is_empty()));
                    if let Some(m) = effective_model {
                        facts.push(format!("{} {m}", l.t("默认模型", "default")));
                    }
                    if let Some(cat) = cat {
                        let src = match cat.source {
                            CatalogSource::LiveCli => l.t("实时检测", "live"),
                            CatalogSource::LocalCache => l.t("本地缓存", "cached"),
                            CatalogSource::Fallback => l.t("内置列表", "fallback"),
                        };
                        facts.push(match l {
                            Lang::Zh => format!("{} 个可选模型（{src}）", cat.models.len()),
                            Lang::En => format!("{} models ({src})", cat.models.len()),
                        });
                    }
                    if let Some(p) = &d.model_provider {
                        if !p.is_empty() {
                            facts.push(format!("{} {p}", l.t("提供方", "provider")));
                        }
                    }
                    if let Some(e) = &d.model_reasoning_effort {
                        if !e.is_empty() {
                            facts.push(format!("{} {e}", l.t("推理强度", "effort")));
                        }
                    }
                    if let Some(am) = &d.auth_method {
                        if !am.is_empty() {
                            match &d.plan_tier {
                                Some(tier) if !tier.is_empty() => facts.push(format!("{am} ({tier})")),
                                _ => facts.push(am.clone()),
                            }
                        }
                    }
                    if d.isolated_from_ide == Some(true) {
                        facts.push(l.t("独立目录隔离", "isolated home").into());
                    } else if v == Vendor::Claude && d.available {
                        facts.push(l.t("复用本机 Claude 登录", "system default login").into());
                    }
                    let quota_line: Option<(String, u32)> = self.usage.ready().and_then(|u| match v {
                        Vendor::Agy if u.agy.available => {
                            let fmt_pool = |pool: parley_core::usage::AgyQuotaPool, title: &str| -> Option<String> {
                                let rows = parley_core::usage::agy_pool_rows(&u.agy.quotas, pool);
                                let parts: Vec<String> = rows
                                    .iter()
                                    .filter_map(|r| {
                                        let pct = r.remaining_pct?;
                                        let m = r.metric.to_ascii_lowercase();
                                        let lbl = if m.contains("five") || m.contains("5") {
                                            l.t("5小时", "5h")
                                        } else if m.contains("week") || m.contains("7") {
                                            l.t("每周", "weekly")
                                        } else {
                                            r.metric.as_str()
                                        };
                                        Some(format!("{lbl} {pct:.0}%"))
                                    })
                                    .collect();
                                (!parts.is_empty()).then(|| format!("{title}：{}", parts.join(" · ")))
                            };
                            let mut segs = Vec::new();
                            if let Some(g) = fmt_pool(parley_core::usage::AgyQuotaPool::Gemini, "Gemini") {
                                segs.push(g);
                            }
                            if let Some(c) = fmt_pool(parley_core::usage::AgyQuotaPool::ClaudeAndGpt, "Claude/GPT") {
                                segs.push(c);
                            }
                            (!segs.is_empty()).then(|| (segs.join("  |  "), theme::p().GREEN_INK))
                        }
                        Vendor::Claude => format_settings_vendor_quota_line(Vendor::Claude, &u.claude, claude_mode, l)
                            .map(|(txt, is_live)| (txt, if is_live { theme::p().GREEN_INK } else { theme::p().MUTED })),
                        Vendor::Codex => format_settings_vendor_quota_line(Vendor::Codex, &u.codex, claude_mode, l)
                            .map(|(txt, is_live)| (txt, if is_live { theme::p().GREEN_INK } else { theme::p().MUTED })),
                        _ => None,
                    });
                    let (glyph_name, state) = if !d.available {
                        ("failed", l.t("没找到", "Not found"))
                    } else if d.auth_initialized == Some(false) {
                        ("review", l.t("还没登录", "Not signed in"))
                    } else {
                        ("ok", l.t("可用", "Ready"))
                    };
                    let needs_login = d.available && d.auth_initialized == Some(false);
                    let claude_isolated = d.isolated_from_ide == Some(true);
                    let login_cmd = d.login_command.clone().unwrap_or_else(|| default_login_cmd(v).to_string());
                    let login_hint = if v == Vendor::Claude && claude_isolated {
                        l.t(
                            "当前已开启 Claude 独立目录隔离，需在这里运行一次 `claude auth login`；关闭隔离即可直接复用本机登录。",
                            "Isolated Claude home is enabled; run `claude auth login` once here, or disable isolation to reuse your system login.",
                        )
                        .to_string()
                    } else {
                        match l {
                            Lang::Zh => format!("未检测到登录态；点击右侧按钮在内置终端运行 `{login_cmd}` 即可。"),
                            Lang::En => format!("Not signed in; click Sign in to run `{login_cmd}` in the built-in terminal."),
                        }
                    };
                    vendors = vendors.child(
                        div()
                            .flex()
                            .items_start()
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
                                    .child(div().font_family(theme::p().FONT_MONO).text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).truncate().child(if d.binary.is_empty() { "—".to_string() } else { d.binary.clone() }))
                                    .when(!facts.is_empty(), |el| el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().TEXT_2)).child(facts.join(" · "))))
                                    .when_some(quota_line, |el, (ql, color)| el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(color)).child(ql)))
                                    .when(needs_login, |el| {
                                        el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(login_hint))
                                    })
                                    .when(!d.available && !d.hint.is_empty(), |el| el.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().RED_INK)).child(d.hint.clone()))),
                            )
                            .when(needs_login, |el| {
                                el.child(
                                    button(("vendor-login", v as usize), l.t("在内置终端登录", "Sign in"), BtnKind::Primary)
                                        .on_click(cx.listener(move |wb, _, window, cx| wb.open_vendor_login(v, window, cx))),
                                )
                            }),
                    );
                }
            }
            Load::Failed(e) => {
                vendors = vendors.child(div().p(px(12.)).text_color(c(theme::p().RED_INK)).child(e.clone()))
            }
            _ => {
                vendors = vendors.child(div().p(px(12.)).text_color(c(theme::p().MUTED)).child(l.t("正在检测三家 CLI…", "Checking the three CLIs…")))
            }
        }

        let actions = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(if refreshing_models {
                button_disabled("refresh-models-btn", l.t("正在刷新模型…", "Refreshing models…"))
            } else {
                button_icon("refresh-models-btn", "refresh", l.t("刷新模型列表", "Refresh models"), BtnKind::Secondary)
                    .on_click(cx.listener(|wb, _, _, cx| wb.refresh_models(None, true, cx)))
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(180.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().MUTED))
                    .child(l.t(
                        "自动从本地配置与官方 CLI 读取可用模型和推理强度，不消耗任何额度。",
                        "Auto-discovers available models and reasoning efforts from official CLIs using zero tokens.",
                    )),
            );

        div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(20.))
            .child(section(
                l.t("三家代理与模型检测", "Vendors & model discovery"),
                Some(l.t(
                    "对话始终在各家官方客户端内运行；Claude 额度通过官方 statusLine 与本轮回报在本地更新，Codex 读取本地会话日志，Antigravity 使用 agy usage，绝不读取第三方凭据或向额度接口发起额外请求。",
                    "Chats run in each official CLI; Claude quota updates locally via official statusLine & turn telemetry, Codex reads local session logs, and Antigravity uses agy usage — zero third-party credential reads or extra quota HTTP requests.",
                )),
                div().flex().flex_col().gap(px(12.)).child(vendors).child(actions),
            ))
    }

    fn render_settings_permissions(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let l = self.lang;
        let settings = cx.global::<ParleyHost>().engine.settings();

        let auto_undo = settings.direct_auto_undo_commits;
        let set_auto_undo = |on: bool| {
            move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if on == auto_undo {
                    return;
                }
                wb.update_global_settings(
                    GlobalSettingsUpdate { direct_auto_undo_commits: Some(on), ..Default::default() },
                    false,
                    cx,
                );
            }
        };
        let direct_row = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div().flex().child(
                    segmented()
                        .child(segment("direct-undo", l.t("自动撤销", "Undo them"), auto_undo).on_click(cx.listener(set_auto_undo(true))))
                        .child(segment("direct-report", l.t("只提醒", "Only report them"), !auto_undo).on_click(cx.listener(set_auto_undo(false)))),
                ),
            )
            .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().TEXT_2)).child(if auto_undo {
                l.t(
                    "这一轮里多出来的提交会被自动撤掉，改动留在工作区，照常扫描，也能一键撤回。AI 干活时你不碰电脑，选这个。",
                    "Commits made during the turn are undone; the changes stay in your working tree, get scanned and can be reverted in one click. Pick this if you leave the computer alone while the AI works.",
                )
            } else {
                l.t(
                    "这一轮里多出来的提交和分支变化都不动，只在卡片上提醒；点「撤回本轮」会连提交一起撤销。你会一边看 AI 干活一边自己提交或切分支，选这个。",
                    "Commits and branch changes made during the turn are left alone and flagged on the card; \"Revert this turn\" undoes the commits too. Pick this if you commit or switch branches yourself while the AI works.",
                )
            }));

        let claude_perm = settings.claude_write_permission;
        let claude_instructions = settings.claude_load_project_instructions;
        let claude_exec_mode = settings.claude_execution_mode;
        let claude_relay_cap = settings.claude_auto_relay_max_rounds;
        let set_claude_perm = |perm: ClaudeWritePermission| {
            move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if perm == claude_perm {
                    return;
                }
                wb.update_global_settings(
                    GlobalSettingsUpdate {
                        claude_write_permission: Some(perm),
                        ..Default::default()
                    },
                    false,
                    cx,
                );
            }
        };
        let set_claude_exec_mode = |mode: ClaudeExecutionMode| {
            move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if mode == claude_exec_mode {
                    return;
                }
                wb.update_global_settings(
                    GlobalSettingsUpdate {
                        claude_execution_mode: Some(mode),
                        ..Default::default()
                    },
                    false,
                    cx,
                );
            }
        };
        let set_claude_relay_cap = |rounds: u32| {
            move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if rounds == claude_relay_cap {
                    return;
                }
                wb.update_global_settings(
                    GlobalSettingsUpdate {
                        claude_auto_relay_max_rounds: Some(rounds),
                        ..Default::default()
                    },
                    false,
                    cx,
                );
            }
        };
        let claude_row = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(l.t("Claude 执行模式", "Claude execution mode")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .min_w(px(0.))
                            .child(
                                segmented()
                                    .child(
                                        segment(
                                            "claude-exec-pty",
                                            l.t(
                                                "交互式终端 ConPTY（推荐 · 原生 5h 额度）",
                                                "Interactive ConPTY (Recommended · Native 5h quota)",
                                            ),
                                            claude_exec_mode == ClaudeExecutionMode::InteractivePty,
                                        )
                                        .on_click(cx.listener(set_claude_exec_mode(
                                            ClaudeExecutionMode::InteractivePty,
                                        ))),
                                    )
                                    .child(
                                        segment(
                                            "claude-exec-headless",
                                            l.t("无头模式 -p（回退）", "Headless -p (Fallback)"),
                                            claude_exec_mode == ClaudeExecutionMode::HeadlessPrint,
                                        )
                                        .on_click(cx.listener(set_claude_exec_mode(
                                            ClaudeExecutionMode::HeadlessPrint,
                                        ))),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().TEXT_2))
                            .child(claude_execution_mode_desc(claude_exec_mode, l)),
                    ),
            )
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .min_w(px(0.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(l.t("Claude 自动互聊护栏上限", "Claude auto-relay cap")),
                            )
                            .child(
                                segmented()
                                    .child(
                                        segment(
                                            "claude-relay-0",
                                            claude_auto_relay_preset_label(0, l),
                                            claude_relay_cap == 0,
                                        )
                                        .on_click(cx.listener(set_claude_relay_cap(0))),
                                    )
                                    .child(
                                        segment(
                                            "claude-relay-1",
                                            claude_auto_relay_preset_label(1, l),
                                            claude_relay_cap == 1,
                                        )
                                        .on_click(cx.listener(set_claude_relay_cap(1))),
                                    )
                                    .child(
                                        segment(
                                            "claude-relay-2",
                                            claude_auto_relay_preset_label(2, l),
                                            claude_relay_cap == 2,
                                        )
                                        .on_click(cx.listener(set_claude_relay_cap(2))),
                                    )
                                    .child(
                                        segment(
                                            "claude-relay-3",
                                            claude_auto_relay_preset_label(3, l),
                                            claude_relay_cap == 3,
                                        )
                                        .on_click(cx.listener(set_claude_relay_cap(3))),
                                    )
                                    .child(
                                        segment(
                                            "claude-relay-5",
                                            claude_auto_relay_preset_label(5, l),
                                            claude_relay_cap == 5,
                                        )
                                        .on_click(cx.listener(set_claude_relay_cap(5))),
                                    )
                                    .child(
                                        segment(
                                            "claude-relay-10",
                                            claude_auto_relay_preset_label(10, l),
                                            claude_relay_cap == 10,
                                        )
                                        .on_click(cx.listener(set_claude_relay_cap(10))),
                                    ),
                            )
                            .when_some(custom_claude_auto_relay_hint(claude_relay_cap, l), |d, hint| {
                                d.child(
                                    div()
                                        .min_w(px(0.))
                                        .text_size(px(theme::p().TEXT_XS))
                                        .text_color(c(theme::p().MUTED))
                                        .child(hint),
                                )
                            }),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().TEXT_2))
                            .child(claude_auto_relay_helper_text(l)),
                    ),
            )
            .child(
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(l.t("写轮次命令权限", "Write-turn command permissions")),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .min_w(px(0.))
                            .child(
                                segmented()
                                    .child(
                                        segment(
                                            "claude-perm-full",
                                            l.t("全权限（推荐）", "Full access (recommended)"),
                                            claude_perm == ClaudeWritePermission::FullAccess,
                                        )
                                        .on_click(cx.listener(set_claude_perm(ClaudeWritePermission::FullAccess))),
                                    )
                                    .child(
                                        segment(
                                            "claude-perm-safe",
                                            l.t("安全写入", "Safe write"),
                                            claude_perm == ClaudeWritePermission::SafeWrite,
                                        )
                                        .on_click(cx.listener(set_claude_perm(ClaudeWritePermission::SafeWrite))),
                                    )
                                    .child(
                                        segment(
                                            "claude-perm-edits",
                                            l.t("仅改文件", "Edits only"),
                                            claude_perm == ClaudeWritePermission::EditsOnly,
                                        )
                                        .on_click(cx.listener(set_claude_perm(ClaudeWritePermission::EditsOnly))),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().TEXT_2))
                    .child(claude_write_permission_desc(claude_perm, l)),
            )
            .child(
                check_box(
                    "claude-load-instructions",
                    claude_instructions,
                    l.t(
                        "加载项目里的 CLAUDE.md 与 .claude/rules（阻断仓库 Hook；继承你的 Claude 设置时，你的全局 CLAUDE.md 由 Claude Code 自己加载）",
                        "Load the project's CLAUDE.md & .claude/rules (repo hooks stay blocked; when inheriting your Claude setup, Claude Code loads your global CLAUDE.md itself)",
                    ),
                )
                .min_w(px(0.))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate {
                            claude_load_project_instructions: Some(!claude_instructions),
                            ..Default::default()
                        },
                        false,
                        cx,
                    );
                })),
            )
            .child({
                let inherit_mcp = settings.claude_inherit_user_mcp_and_skills;
                check_box(
                    "claude-inherit-mcp-skills",
                    inherit_mcp,
                    l.t(
                        "继承本机 MCP、Skills 与插件（推荐，与原生 Claude Code 一致）",
                        "Inherit user MCP servers, skills & plugins (recommended, native parity)",
                    ),
                )
                .min_w(px(0.))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate {
                            claude_inherit_user_mcp_and_skills: Some(!inherit_mcp),
                            ..Default::default()
                        },
                        false,
                        cx,
                    );
                }))
            })
            .child({
                let cur_compact = settings.claude_autocompact_tokens;
                let set_compact = |toks: u64| {
                    move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                        if toks == cur_compact {
                            return;
                        }
                        wb.update_global_settings(
                            GlobalSettingsUpdate {
                                claude_autocompact_tokens: Some(toks),
                                ..Default::default()
                            },
                            false,
                            cx,
                        );
                    }
                };
                div()
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(l.t("Claude 自动压缩阈值", "Claude auto-compact window")),
                            )
                            .child(
                                segmented()
                                    .child(segment("claude-ac-auto", l.t("原生（推荐）", "Native (rec)"), cur_compact == 0).on_click(cx.listener(set_compact(0))))
                                    .child(segment("claude-ac-200k", "200k", cur_compact == 200_000).on_click(cx.listener(set_compact(200_000))))
                                    .child(segment("claude-ac-300k", "300k", cur_compact == 300_000).on_click(cx.listener(set_compact(300_000))))
                                    .child(segment("claude-ac-500k", "500k", cur_compact == 500_000).on_click(cx.listener(set_compact(500_000)))),
                            ),
                    )
                    .child(
                        div()
                            .min_w(px(0.))
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().TEXT_2))
                            .child(l.t(
                                "默认沿用 Claude 原生满血窗口（1M / auto）并支持在输入框随时 /compact 手动压缩；如需省流量也可选择固定阈值自动换挡。",
                                "Uses Claude's full native window (1M / auto) by default, with on-demand /compact in chat; pick a lower cap only if you prefer aggressive auto-compaction.",
                            )),
                    )
            });

        let idle_sec = settings.idle_timeout_sec;
        let max_turn_sec = settings.max_turn_timeout_sec;
        let set_idle_timeout = |sec: u64| {
            move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if sec == idle_sec {
                    return;
                }
                wb.update_global_settings(
                    GlobalSettingsUpdate {
                        idle_timeout_sec: Some(sec),
                        ..Default::default()
                    },
                    false,
                    cx,
                );
            }
        };
        let set_max_turn_timeout = |sec: u64| {
            move |wb: &mut Self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if sec == max_turn_sec {
                    return;
                }
                wb.update_global_settings(
                    GlobalSettingsUpdate {
                        max_turn_timeout_sec: Some(sec),
                        ..Default::default()
                    },
                    false,
                    cx,
                );
            }
        };
        let timeout_row = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .min_w(px(0.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .min_w(px(0.))
                    .child(
                        div()
                            .w(px(110.))
                            .flex_none()
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().TEXT_2))
                            .child(l.t("空闲超时", "Idle timeout")),
                    )
                    .child(
                        segmented()
                            .child(
                                segment("idle-180", l.t("180 秒", "180s"), idle_sec == 180)
                                    .on_click(cx.listener(set_idle_timeout(180))),
                            )
                            .child(
                                segment("idle-300", l.t("300 秒", "300s"), idle_sec == 300)
                                    .on_click(cx.listener(set_idle_timeout(300))),
                            )
                            .child(
                                segment("idle-600", l.t("600 秒", "600s"), idle_sec == 600)
                                    .on_click(cx.listener(set_idle_timeout(600))),
                            )
                            .child(
                                segment("idle-0", l.t("不限", "Off"), idle_sec == 0)
                                    .on_click(cx.listener(set_idle_timeout(0))),
                            ),
                    )
                    .when_some(custom_idle_timeout_hint(idle_sec, l), |d, hint| {
                        d.child(
                            div()
                                .min_w(px(0.))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().MUTED))
                                .child(hint),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(10.))
                    .min_w(px(0.))
                    .child(
                        div()
                            .w(px(110.))
                            .flex_none()
                            .text_size(px(theme::p().TEXT_SM))
                            .text_color(c(theme::p().TEXT_2))
                            .child(l.t("单轮总上限", "Total cap")),
                    )
                    .child(
                        segmented()
                            .child(
                                segment("max-turn-0", l.t("不限", "Unlimited"), max_turn_sec == 0)
                                    .on_click(cx.listener(set_max_turn_timeout(0))),
                            )
                            .child(
                                segment("max-turn-600", l.t("10 分钟", "10m"), max_turn_sec == 600)
                                    .on_click(cx.listener(set_max_turn_timeout(600))),
                            )
                            .child(
                                segment("max-turn-1800", l.t("30 分钟", "30m"), max_turn_sec == 1800)
                                    .on_click(cx.listener(set_max_turn_timeout(1800))),
                            ),
                    )
                    .when_some(custom_max_turn_timeout_hint(max_turn_sec, l), |d, hint| {
                        d.child(
                            div()
                                .min_w(px(0.))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().MUTED))
                                .child(hint),
                        )
                    }),
            )
            .child(
                div()
                    .min_w(px(0.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().TEXT_2))
                    .child(l.t(
                        "连续无输出且无进程 CPU/磁盘活动达到空闲超时才中断，正在流式输出或执行构建/测试时不会误杀。",
                        "Cancels only after silence with no CPU/disk activity exceeds the idle timeout; active streaming, builds, and tests keep running.",
                    )),
            );

        div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(24.))
            .child(section(
                l.t("直接改模式：改代码期间出现的提交", "Direct edit: commits made during a turn"),
                Some(l.t(
                    "直接改模式下，AI 改代码的这一轮里仓库要是多了新提交，Parley 分不出是 AI 做的还是你做的。",
                    "In a direct-edit room Parley cannot tell whether a commit made during a write turn came from the AI or from you.",
                )),
                direct_row,
            ))
            .child(section(
                l.t("Claude Code 执行模式、权限与护栏", "Claude Code mode, permissions & guardrails"),
                Some(l.t(
                    "选择 Claude 的本地运行方式、自动互聊轮次护栏、写轮次命令放行等级，以及项目规范与压缩策略。",
                    "Configure Claude's local execution mode, auto-relay guardrail cap, write-turn permissions, project instructions, and compaction.",
                )),
                claude_row,
            ))
            .child(section(
                l.t("单轮超时", "Turn timeouts"),
                Some(l.t(
                    "适用于所有群聊（包含纯讨论群）。",
                    "Applies to all rooms, including discussion-only rooms.",
                )),
                timeout_row,
            ))
    }

    fn render_settings_storage_updates(&mut self, cx: &mut Context<Self>) -> gpui::Div {
        let l = self.lang;
        let host = cx.global::<ParleyHost>();
        let settings = host.engine.settings();
        let pipe = host.pipe_name.clone();
        let update_banner = self.render_update_banner(cx);

        let isolate_codex = settings.isolate_codex_home;
        let isolate_claude = settings.isolate_claude_home;
        let gc_busy = self.settings.gc_busy;
        let gc_report = self.settings.gc_report.clone();
        let hygiene_row = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                check_box("isolate-claude", isolate_claude, l.t(
                    "隔离 Claude 账号目录（默认关闭，直接复用你本机已登录的 Claude Code；开启后在独立目录单独登录）",
                    "Isolate Claude account directory (off by default to reuse your existing Claude Code login; when on, sign in separately)",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate { isolate_claude_home: Some(!isolate_claude), ..Default::default() },
                        true,
                        cx,
                    );
                })),
            )
            .child(
                check_box("isolate-codex", isolate_codex, l.t(
                    "隔离 Codex 会话目录（同步认证与配置，会话留在 Parley 内部，不污染个人 ~/.codex 与 TokenPulse）",
                    "Isolate Codex sessions inside Parley (syncs auth & config, keeps personal ~/.codex and TokenPulse clean)",
                ))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate { isolate_codex_home: Some(!isolate_codex), ..Default::default() },
                        true,
                        cx,
                    );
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

        let auto_update = settings.auto_check_updates;
        let kind_label = match self.settings.install_kind {
            InstallKind::Installed => l.t("安装版", "Installed"),
            InstallKind::Portable => l.t("便携版", "Portable"),
            InstallKind::Dev => l.t("开发构建", "Dev build"),
        };
        let checking_or_busy = matches!(
            self.settings.update,
            UpdatePhase::Checking | UpdatePhase::Downloading { .. } | UpdatePhase::Applying(_)
        );
        let update_status_el: Option<gpui::Div> = match &self.settings.update {
            UpdatePhase::UpToDate(c_res) => Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().GREEN_INK))
                    .child(glyph("ok", 13.))
                    .child(match l {
                        Lang::Zh => format!("已是最新版本（v{}）", c_res.current_version),
                        Lang::En => format!("Up to date (v{})", c_res.current_version),
                    }),
            ),
            UpdatePhase::Available(c_res) => Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().BLUE_INK))
                    .child(icon("package", 13., theme::p().BLUE_INK))
                    .child(match l {
                        Lang::Zh => format!("发现新版本 v{}（可在上方卡片一键下载并校验）", c_res.latest_version),
                        Lang::En => format!("Update v{} available (use the card above to download & verify)", c_res.latest_version),
                    }),
            ),
            UpdatePhase::Failed(err) => Some(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.))
                    .w_full()
                    .min_w(px(0.))
                    .text_size(px(theme::p().TEXT_SM))
                    .text_color(c(theme::p().RED_INK))
                    .child(div().pt(px(2.)).child(glyph("failed", 13.)))
                    .child(div().flex_1().min_w(px(0.)).child(format!("{} {err}", l.t("更新检查/下载失败：", "Update failed:")))),
            ),
            _ => None,
        };

        let about_row = div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .font_family(theme::p().FONT_MONO)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(format!("Parley v{ENGINE_VERSION}")),
                    )
                    .child(chip().child(kind_label))
                    .child(div().flex_1())
                    .child(
                        button("about-repo", l.t("GitHub 仓库", "GitHub Repo"), BtnKind::Secondary)
                            .on_click(cx.listener(|wb, _, _, cx| wb.open_external(REPO_URL, cx))),
                    )
                    .child(
                        button("about-releases", "Releases", BtnKind::Secondary)
                            .on_click(cx.listener(|wb, _, _, cx| wb.open_external(RELEASES_URL, cx))),
                    ),
            )
            .child(
                check_box(
                    "auto-check-updates",
                    auto_update,
                    l.t(
                        "启动时静默检查更新（仅访问 GitHub Releases API，下载强制校验 SHA256SUMS.txt，无遥测）",
                        "Quietly check for updates on launch (GitHub Releases API only, mandatory SHA256SUMS.txt verification, zero telemetry)",
                    ),
                )
                .on_click(cx.listener(move |wb, _, _, cx| {
                    wb.update_global_settings(
                        GlobalSettingsUpdate {
                            auto_check_updates: Some(!auto_update),
                            ..Default::default()
                        },
                        false,
                        cx,
                    );
                })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(if checking_or_busy {
                        button_disabled("upd-check", l.t("处理中…", "Working…"))
                    } else {
                        button_icon("upd-check", "refresh", l.t("检查更新", "Check for updates"), BtnKind::Secondary)
                            .on_click(cx.listener(|wb, _, _, cx| wb.check_for_updates(true, false, cx)))
                    })
                    .when_some(update_status_el, |d, el| d.child(grow().child(el))),
            );

        let install_dir_str = parley_core::config::parley_install_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        let data_home_str = settings.parley_home.clone();
        let has_env_override = std::env::var("PARLEY_HOME")
            .ok()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let custom_marker = self.settings.pending_data_home.clone();
        let restart_needed = custom_marker
            .as_deref()
            .map(|m| !m.eq_ignore_ascii_case(&data_home_str))
            .unwrap_or(false);
        let open_data_path = data_home_str.clone();
        let open_inst_path = install_dir_str.clone();

        let storage_box = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(12.))
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(theme::p().BORDER))
            .bg(c(theme::p().CARD_BG))
            .child(kv(
                l.t("程序安装目录", "Program folder"),
                if install_dir_str.is_empty() {
                    "—".to_string()
                } else {
                    install_dir_str.clone()
                },
            ))
            .child(kv(l.t("当前数据目录", "Data folder"), data_home_str.clone()))
            .when(restart_needed, |d| {
                let target = custom_marker.clone().unwrap_or_default();
                d.child(callout(
                    Tone::Warn,
                    div().text_size(px(theme::p().TEXT_SM)).child(match l {
                        Lang::Zh => format!("下次重启将使用新数据目录：{target}"),
                        Lang::En => format!("Next restart will use data folder: {target}"),
                    }),
                ))
            })
            .when(has_env_override, |d| {
                d.child(div().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().MUTED)).child(
                    l.t(
                        "当前检测到环境变量 PARLEY_HOME，其优先级高于此处设置。",
                        "Environment variable PARLEY_HOME is set and takes precedence over this setting.",
                    ),
                ))
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        button_icon("open-data-dir", "folder-plus", l.t("打开数据目录", "Open data folder"), BtnKind::Secondary)
                            .on_click(cx.listener(move |wb, _, _, cx| wb.open_local_folder(open_data_path.clone(), cx))),
                    )
                    .when(!install_dir_str.is_empty(), |d| {
                        d.child(
                            button("open-inst-dir", l.t("打开程序目录", "Open install folder"), BtnKind::Secondary)
                                .on_click(cx.listener(move |wb, _, _, cx| wb.open_local_folder(open_inst_path.clone(), cx))),
                        )
                    })
                    .child(
                        button("change-data-dir", l.t("更改数据目录…", "Change data folder…"), BtnKind::Secondary)
                            .on_click(cx.listener(|wb, _, _, cx| wb.pick_custom_data_home(cx))),
                    )
                    .when(custom_marker.is_some(), |d| {
                        d.child(
                            button("reset-data-dir", l.t("恢复默认", "Reset default"), BtnKind::Secondary)
                                .on_click(cx.listener(|wb, _, _, cx| wb.reset_custom_data_home(cx))),
                        )
                    }),
            )
            .child(div().text_size(px(theme::p().TEXT_XS)).text_color(c(theme::p().MUTED)).child(
                l.t(
                    "程序本体与数据目录分开存放；每个群聊还可以单独绑定任意本地文件夹（或不绑定文件夹，直接使用群默认工作区）。",
                    "Executables and user data are separate; each room can also bind any local folder or work in its default room workspace.",
                ),
            ));

        let env = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(kv(l.t("当前版本", "Version"), format!("v{ENGINE_VERSION} ({})", self.settings.install_kind.as_str())))
            .child(kv(l.t("项目仓库", "Repository"), REPO_URL))
            .child(kv(l.t("命名管道", "Named pipe"), format!("{pipe} · {}", if self.ipc_online { l.t("在线", "online") } else { l.t("离线", "offline") })))
            .when_some(self.doctor.ready().map(|d| d.proxy_env.https_proxy.clone()).filter(|p| !p.is_empty()), |d, p| d.child(kv("HTTPS_PROXY", p)));

        div()
            .w_full()
            .min_w(px(0.))
            .flex()
            .flex_col()
            .gap(px(24.))
            .when_some(update_banner, |d, banner| d.child(banner))
            .child(section(
                l.t("关于与更新", "About & updates"),
                Some(l.t("从官方 GitHub Releases 检测更新，自动匹配当前安装版或便携版资产并强制校验 SHA-256。", "Checks official GitHub Releases, matches your installed or portable build, and enforces SHA-256 verification.")),
                about_row,
            ))
            .child(section(
                l.t("程序与数据目录", "Install & data folders"),
                Some(l.t("安装目录只放程序本体；聊天记录、缓存与默认工作区存放在数据目录中，可独立移到其他磁盘。", "Install folder holds executables only; transcripts, caches, and default workspaces live in the data folder and can move to another drive.")),
                storage_box,
            ))
            .child(section(
                l.t("会话隔离与存储清理", "Session hygiene & GC"),
                Some(l.t("管理 Claude / Codex 目录隔离、裁剪超限事件日志与过期溢出文件，以及清理孤儿分支和残留目录。", "Control Claude / Codex home isolation and reclaim excess event logs, expired spill transcripts, orphan branches and leftover session dirs.")),
                hygiene_row,
            ))
            .child(section(l.t("运行环境", "Environment"), None, env))
    }
}

pub(crate) fn default_login_cmd(v: Vendor) -> &'static str {
    match v {
        Vendor::Claude => "claude auth login",
        Vendor::Codex => "codex login",
        Vendor::Agy => "agy login",
    }
}

fn preview_notes(raw: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.len() <= max_lines {
        lines.join("\n")
    } else {
        format!("{}\n…", lines[..max_lines].join("\n"))
    }
}

fn section(title: &'static str, note: Option<&'static str>, body: impl IntoElement) -> impl IntoElement {
    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(
            div()
                .w_full()
                .min_w(px(0.))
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

const IDLE_TIMEOUT_PRESETS: [u64; 4] = [180, 300, 600, 0];
const MAX_TURN_TIMEOUT_PRESETS: [u64; 3] = [0, 600, 1800];
const CLAUDE_AUTO_RELAY_PRESETS: [u32; 6] = [0, 1, 2, 3, 5, 10];

fn format_settings_vendor_quota_line(
    v: Vendor,
    q: &VendorQuotaSnapshot,
    claude_mode: ClaudeExecutionMode,
    l: Lang,
) -> Option<(String, bool)> {
    if q.available && !q.windows.is_empty() {
        let parts: Vec<String> = q
            .windows
            .iter()
            .map(|w| {
                let lbl = match w.label.as_str() {
                    "5h" => l.t("5小时", "5h"),
                    "weekly" => l.t("每周", "weekly"),
                    other => other,
                };
                format!("{lbl} {:.0}%", w.remaining_pct)
            })
            .collect();
        return Some((
            format!("{}：{}", l.t("剩余额度", "Quota"), parts.join(" · ")),
            true,
        ));
    }
    match (v, q.status.as_str()) {
        (Vendor::Claude, "pending") => Some((
            match claude_mode {
                ClaudeExecutionMode::InteractivePty => l.t(
                    "额度：待首轮对话后通过官方 statusLine 更新",
                    "Quota: updates after first Claude turn via official statusLine",
                ),
                ClaudeExecutionMode::HeadlessPrint => l.t(
                    "额度：待首轮对话后从本轮回报更新",
                    "Quota: updates after first Claude turn from turn telemetry",
                ),
            }
            .to_string(),
            false,
        )),
        (Vendor::Codex, "custom_provider") => Some((
            l.t(
                "额度：自定义 API 服务商（无订阅额度）",
                "Quota: custom API provider (no subscription quota)",
            )
            .to_string(),
            false,
        )),
        (Vendor::Codex, "pending") => Some((
            l.t(
                "额度：待首轮对话后从本地会话日志更新",
                "Quota: updates after first Codex turn from local session logs",
            )
            .to_string(),
            false,
        )),
        _ => None,
    }
}

fn claude_execution_mode_desc(mode: ClaudeExecutionMode, l: Lang) -> &'static str {
    match mode {
        ClaudeExecutionMode::InteractivePty => l.t(
            "在本地 ConPTY 终端内运行未修改的原生交互式 claude.exe，原生支持 5 小时额度 statusLine 与自动压缩（推荐）。",
            "Runs unmodified interactive claude.exe locally inside ConPTY for native 5h quota statusLine and native auto-compact (recommended).",
        ),
        ClaudeExecutionMode::HeadlessPrint => l.t(
            "使用无头 `claude -p` 逐轮执行，作为 ConPTY 异常时的兼容回退路径。",
            "Runs per-turn headless `claude -p` invocations as a compatibility fallback when ConPTY is unavailable.",
        ),
    }
}

fn claude_auto_relay_preset_label(rounds: u32, l: Lang) -> &'static str {
    match rounds {
        0 => l.t("不限 (默认)", "Unlimited (default)"),
        1 => "1",
        2 => "2",
        3 => "3",
        5 => "5",
        10 => "10",
        _ => "",
    }
}

fn claude_auto_relay_helper_text(l: Lang) -> &'static str {
    l.t(
        "默认不限轮次，90% 5h 额度自动刹车；如需额外护栏可设固定轮次上限，达到后暂停 Claude 自动互聊并弹出「继续」按钮。",
        "Unlimited by default with automatic 90% 5h quota braking; optionally set a round cap to pause Claude auto-relay with a one-click Continue button.",
    )
}

fn custom_claude_auto_relay_hint(rounds: u32, l: Lang) -> Option<String> {
    if CLAUDE_AUTO_RELAY_PRESETS.contains(&rounds) {
        return None;
    }
    Some(match l {
        Lang::Zh => format!("当前自定义：{rounds} 轮（来自 config.toml）"),
        Lang::En => format!("Custom: {rounds} rounds (from config.toml)"),
    })
}

fn claude_write_permission_desc(perm: ClaudeWritePermission, l: Lang) -> &'static str {
    match perm {
        ClaudeWritePermission::SafeWrite => l.t(
            "可编辑文件并自动放行常见只读查询与构建/测试命令，拦截直接执行的破坏性或外网 shell 命令（防误操作护栏，非沙箱隔离；构建/测试脚本仍会执行仓库代码）。",
            "Edits files and auto-allows common read-only, build, and test commands while blocking direct destructive or network shell commands (footgun guard, not a sandbox — build/test scripts still run repository code).",
        ),
        ClaudeWritePermission::EditsOnly => l.t(
            "仅允许读写项目文件，禁用写轮次里的终端命令执行；需要最严格本地约束时选这个。",
            "Allows file edits only and blocks shell commands during write turns; pick this for the strictest local control.",
        ),
        ClaudeWritePermission::FullAccess => l.t(
            "允许 Claude 在写轮次里不经确认执行任意终端命令（仅在受信任仓库且明确需要时开启）。",
            "Lets Claude run any shell command without prompts during write turns (enable only in trusted repositories).",
        ),
    }
}

fn custom_idle_timeout_hint(sec: u64, l: Lang) -> Option<String> {
    if IDLE_TIMEOUT_PRESETS.contains(&sec) {
        return None;
    }
    Some(match l {
        Lang::Zh => format!("当前自定义：{sec} 秒（来自 config.toml）"),
        Lang::En => format!("Custom: {sec}s (from config.toml)"),
    })
}

fn custom_max_turn_timeout_hint(sec: u64, l: Lang) -> Option<String> {
    if MAX_TURN_TIMEOUT_PRESETS.contains(&sec) {
        return None;
    }
    Some(match l {
        Lang::Zh if sec % 60 == 0 => format!("当前自定义：{} 分钟（来自 config.toml）", sec / 60),
        Lang::Zh => format!("当前自定义：{sec} 秒（来自 config.toml）"),
        Lang::En if sec % 60 == 0 => format!("Custom: {}m (from config.toml)", sec / 60),
        Lang::En => format!("Custom: {sec}s (from config.toml)"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_tabs_default_and_login_commands() {
        assert_eq!(SettingsTab::default(), SettingsTab::General);
        assert_eq!(default_login_cmd(Vendor::Claude), "claude auth login");
        assert_eq!(default_login_cmd(Vendor::Codex), "codex login");
        assert_eq!(default_login_cmd(Vendor::Agy), "agy login");
    }

    #[test]
    fn custom_idle_timeout_hint_only_for_non_presets() {
        for sec in IDLE_TIMEOUT_PRESETS {
            assert_eq!(custom_idle_timeout_hint(sec, Lang::Zh), None);
            assert_eq!(custom_idle_timeout_hint(sec, Lang::En), None);
        }
        assert_eq!(
            custom_idle_timeout_hint(240, Lang::Zh).as_deref(),
            Some("当前自定义：240 秒（来自 config.toml）")
        );
        assert_eq!(
            custom_idle_timeout_hint(240, Lang::En).as_deref(),
            Some("Custom: 240s (from config.toml)")
        );
    }

    #[test]
    fn custom_max_turn_timeout_hint_formats_minutes_and_seconds() {
        for sec in MAX_TURN_TIMEOUT_PRESETS {
            assert_eq!(custom_max_turn_timeout_hint(sec, Lang::Zh), None);
            assert_eq!(custom_max_turn_timeout_hint(sec, Lang::En), None);
        }
        assert_eq!(
            custom_max_turn_timeout_hint(900, Lang::Zh).as_deref(),
            Some("当前自定义：15 分钟（来自 config.toml）")
        );
        assert_eq!(
            custom_max_turn_timeout_hint(900, Lang::En).as_deref(),
            Some("Custom: 15m (from config.toml)")
        );
        assert_eq!(
            custom_max_turn_timeout_hint(75, Lang::Zh).as_deref(),
            Some("当前自定义：75 秒（来自 config.toml）")
        );
        assert_eq!(
            custom_max_turn_timeout_hint(75, Lang::En).as_deref(),
            Some("Custom: 75s (from config.toml)")
        );
    }

    #[test]
    fn claude_write_permission_desc_covers_all_modes() {
        for perm in [
            ClaudeWritePermission::SafeWrite,
            ClaudeWritePermission::EditsOnly,
            ClaudeWritePermission::FullAccess,
        ] {
            assert!(!claude_write_permission_desc(perm, Lang::Zh).is_empty());
            assert!(!claude_write_permission_desc(perm, Lang::En).is_empty());
        }
        assert!(claude_write_permission_desc(ClaudeWritePermission::SafeWrite, Lang::Zh).contains("非沙箱"));
        assert!(claude_write_permission_desc(ClaudeWritePermission::SafeWrite, Lang::En).contains("not a sandbox"));
        assert!(IDLE_TIMEOUT_PRESETS.contains(&600));
    }

    #[test]
    fn settings_vendor_quota_handles_pending_as_muted_informational() {
        let pending = VendorQuotaSnapshot {
            available: false,
            status: "pending".into(),
            plan: String::new(),
            fetched_at: String::new(),
            windows: Vec::new(),
            source: "Claude local telemetry".into(),
            error: String::new(),
        };
        let (zh, live_zh) = format_settings_vendor_quota_line(
            Vendor::Claude,
            &pending,
            ClaudeExecutionMode::InteractivePty,
            Lang::Zh,
        )
        .unwrap();
        assert!(!live_zh, "pending status should use muted tone, not live green or danger");
        assert!(zh.contains("statusLine"));

        let (en, live_en) = format_settings_vendor_quota_line(
            Vendor::Claude,
            &pending,
            ClaudeExecutionMode::InteractivePty,
            Lang::En,
        )
        .unwrap();
        assert!(!live_en);
        assert!(en.contains("statusLine"));

        let (hp_zh, hp_live_zh) = format_settings_vendor_quota_line(
            Vendor::Claude,
            &pending,
            ClaudeExecutionMode::HeadlessPrint,
            Lang::Zh,
        )
        .unwrap();
        assert!(!hp_live_zh);
        assert!(!hp_zh.contains("statusLine"));
        assert!(hp_zh.contains("本轮回报"));

        let (hp_en, hp_live_en) = format_settings_vendor_quota_line(
            Vendor::Claude,
            &pending,
            ClaudeExecutionMode::HeadlessPrint,
            Lang::En,
        )
        .unwrap();
        assert!(!hp_live_en);
        assert!(!hp_en.contains("statusLine"));
        assert!(hp_en.contains("turn telemetry"));

        let (codex_en, codex_live) = format_settings_vendor_quota_line(
            Vendor::Codex,
            &pending,
            ClaudeExecutionMode::InteractivePty,
            Lang::En,
        )
        .unwrap();
        assert!(!codex_live);
        assert!(codex_en.contains("local session"));
    }

    #[test]
    fn claude_execution_mode_and_auto_relay_helpers_cover_all_cases() {
        for mode in [ClaudeExecutionMode::InteractivePty, ClaudeExecutionMode::HeadlessPrint] {
            assert!(!claude_execution_mode_desc(mode, Lang::Zh).is_empty());
            assert!(!claude_execution_mode_desc(mode, Lang::En).is_empty());
        }
        assert!(claude_execution_mode_desc(ClaudeExecutionMode::InteractivePty, Lang::Zh).contains("ConPTY"));
        for r in CLAUDE_AUTO_RELAY_PRESETS {
            assert_eq!(custom_claude_auto_relay_hint(r, Lang::Zh), None);
            assert_eq!(custom_claude_auto_relay_hint(r, Lang::En), None);
            assert!(!claude_auto_relay_preset_label(r, Lang::Zh).is_empty());
            assert!(!claude_auto_relay_preset_label(r, Lang::En).is_empty());
        }
        assert_eq!(claude_auto_relay_preset_label(0, Lang::Zh), "不限 (默认)");
        assert_eq!(claude_auto_relay_preset_label(0, Lang::En), "Unlimited (default)");
        assert_eq!(claude_auto_relay_preset_label(3, Lang::Zh), "3");
        assert_eq!(claude_auto_relay_preset_label(3, Lang::En), "3");
        assert!(claude_auto_relay_helper_text(Lang::Zh).contains("默认不限轮次"));
        assert!(claude_auto_relay_helper_text(Lang::Zh).contains("90%"));
        assert!(claude_auto_relay_helper_text(Lang::En).contains("Unlimited by default"));
        assert!(claude_auto_relay_helper_text(Lang::En).contains("90%"));
        assert_eq!(
            custom_claude_auto_relay_hint(7, Lang::Zh).as_deref(),
            Some("当前自定义：7 轮（来自 config.toml）")
        );
        assert_eq!(
            custom_claude_auto_relay_hint(7, Lang::En).as_deref(),
            Some("Custom: 7 rounds (from config.toml)")
        );
    }
}
