//! Dialogs: create a room, edit a room (binding, edit mode, auto-detected model/effort pickers,
//! auto-chat, archive, reset sessions, delete) and the Settings dialog frame.

use gpui::{
    div, prelude::*, px, relative, AnyElement, Context, Entity, Focusable, FontWeight, SharedString,
    Subscription, Window,
};
use parley_core::{
    resolve_model_effort_selection, split_saved_model_effort, CatalogSource, CreateRoomRequest,
    ForkRoomRequest, RoomCollabMode, RoomEditMode, RoomMemberRecord, RoomRecord,
    UpdateRoomMemberRequest, UpdateRoomRequest, Vendor, VendorModelCatalog, VendorModelOption,
};

use super::components::OwnWheel;
use super::chat::small_btn;
use super::components::{
    brand, button, button_disabled, button_icon, check_box, field_label, icon, icon_button,
    segment, segmented, tip, BtnKind, Tone,
};
use super::format;
use super::i18n::Lang;
use super::settings::default_login_cmd;
use super::text_input::{InputEvent, TextInput};
use super::theme::{self, c};
use super::{Load, Modal, Workbench};
use crate::host::ParleyHost;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModalDropdown {
    Model,
    Effort,
}

pub struct RoomForm {
    /// The room being edited; `None` while creating one.
    pub editing: Option<String>,
    /// Cached snapshot of the edited room record (avoids synchronous DB reads on save).
    pub cached_room: Option<RoomRecord>,
    /// Cached members of the edited room (used for context badge / Compact / Reset when editing a non-open room).
    pub cached_members: Vec<RoomMemberRecord>,
    pub title: Entity<TextInput>,
    /// Optional room-specific instructions appended to the L1 protocol (<= 4,000 chars).
    pub custom_prompt: Entity<TextInput>,
    /// Repository to bind; `None` = discussion only.
    pub repo: Option<String>,
    /// Cached `(is_git_repo, has_git_head)` for `repo`, refreshed off the UI thread when `repo` changes or Git is initialized.
    pub git_status: (bool, bool),
    pub git_status_seq: u64,
    pub edit_mode: RoomEditMode,
    pub collab_mode: RoomCollabMode,
    pub members: [bool; 3],
    /// Selected catalog option ID (`""` = CLI/config default) or custom ID.
    pub member_models: [String; 3],
    /// Selected UI reasoning effort (`""` = model/CLI default).
    pub member_efforts: [String; 3],
    /// When true, vendor `ix` shows the inline custom model ID text box.
    pub custom_model_mode: [bool; 3],
    pub custom_model_inputs: [Entity<TextInput>; 3],
    /// Expanded model or effort dropdown inside the Members card.
    pub open_dropdown: Option<(usize, ModalDropdown)>,
    /// Debounce guard so clicking the toggle button while a dropdown is open closes it cleanly
    /// instead of re-opening right after `on_mouse_down_out`.
    pub dropdown_dismissed: Option<((usize, ModalDropdown), std::time::Instant)>,
    /// Whether the collapsible "More models" overflow section is expanded per vendor.
    pub show_overflow: [bool; 3],
    pub auto_chat: bool,
    pub max_rounds: u8,
    pub archived: bool,
    pub error: Option<SharedString>,
    pub saving: bool,
    pub init_git_busy: bool,
    pub confirm_delete: bool,
    /// Move focus to `title` on the next modal render (used when opening Edit Room asynchronously).
    pub pending_focus_title: bool,
    _subs: Vec<Subscription>,
}

pub(crate) fn member_ix(v: Vendor) -> usize {
    match v {
        Vendor::Claude => 0,
        Vendor::Codex => 1,
        Vendor::Agy => 2,
    }
}

/// Find the catalog option matching `model_id` (case-insensitive).
pub(crate) fn find_model_option<'a>(
    cat: Option<&'a VendorModelCatalog>,
    model_id: &str,
) -> Option<&'a VendorModelOption> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    cat?.models
        .iter()
        .find(|m| m.id.eq_ignore_ascii_case(trimmed))
}

/// Find the catalog's default `VendorModelOption` (`is_default`, or matching `default_model`).
pub(crate) fn find_default_model_option(cat: &VendorModelCatalog) -> Option<&VendorModelOption> {
    if let Some(opt) = cat.models.iter().find(|m| m.is_default) {
        return Some(opt);
    }
    let dm = cat.default_model.trim();
    if !dm.is_empty() {
        return cat.models.iter().find(|m| m.id.eq_ignore_ascii_case(dm));
    }
    None
}

/// Effective default model label for a vendor (e.g. `"Opus 5.5"` or `"gpt-6-luna"`).
pub(crate) fn default_model_hint(cat: Option<&VendorModelCatalog>) -> Option<String> {
    let cat = cat?;
    if let Some(opt) = find_default_model_option(cat) {
        return Some(opt.label.clone());
    }
    let dm = cat.default_model.trim();
    if !dm.is_empty() {
        return Some(dm.to_string());
    }
    None
}

/// Supported reasoning efforts for the chosen model (falls back to the catalog's default model's
/// efforts when `model_id` is empty, or generic levels when using an unrecognized custom model).
pub(crate) fn supported_efforts_for_model(
    cat: Option<&VendorModelCatalog>,
    model_id: &str,
    custom_mode: bool,
) -> Vec<String> {
    if custom_mode {
        return vec![
            "low".to_string(),
            "medium".to_string(),
            "high".to_string(),
            "xhigh".to_string(),
            "max".to_string(),
        ];
    }
    let Some(cat) = cat else {
        return vec!["low".to_string(), "medium".to_string(), "high".to_string()];
    };
    if let Some(opt) = find_model_option(Some(cat), model_id) {
        return opt.efforts.clone();
    }
    // `model_id == ""` (default): use the default model's efforts if known.
    if let Some(opt) = find_default_model_option(cat) {
        return opt.efforts.clone();
    }
    vec!["low".to_string(), "medium".to_string(), "high".to_string()]
}

/// Effective default effort hint for display inside `"默认 (<effort>)"`.
pub(crate) fn default_effort_hint(
    cat: Option<&VendorModelCatalog>,
    model_id: &str,
) -> Option<String> {
    let cat = cat?;
    let opt = find_model_option(Some(cat), model_id).or_else(|| {
        model_id
            .trim()
            .is_empty()
            .then(|| find_default_model_option(cat))
            .flatten()
    });
    if let Some(opt) = opt {
        if let Some(de) = opt.default_effort.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(de.trim().to_string());
        }
    }
    let de = cat.default_effort.trim();
    (!de.is_empty()).then(|| de.to_string())
}

/// Display label for a model trigger button.
pub(crate) fn model_button_label(
    cat: Option<&VendorModelCatalog>,
    model_id: &str,
    l: Lang,
) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        match default_model_hint(cat) {
            Some(hint) => match l {
                Lang::Zh => format!("默认 · {hint}"),
                Lang::En => format!("Default · {hint}"),
            },
            None => l.t("默认模型", "Default").to_string(),
        }
    } else if let Some(opt) = find_model_option(cat, trimmed) {
        opt.label.clone()
    } else {
        trimmed.to_string()
    }
}

/// Display label for an effort trigger button.
pub(crate) fn effort_button_label(
    cat: Option<&VendorModelCatalog>,
    model_id: &str,
    effort: &str,
    l: Lang,
) -> String {
    let eff = effort.trim();
    if !eff.is_empty() {
        return eff.to_string();
    }
    match default_effort_hint(cat, model_id) {
        Some(hint) => match l {
            Lang::Zh => format!("默认 · {hint}"),
            Lang::En => format!("default · {hint}"),
        },
        None => l.t("默认强度", "default").to_string(),
    }
}

/// Resolve UI selection into exact `(model, effort)` persisted on `RoomMemberRecord`.
pub(crate) fn resolve_member_model_effort(
    cat: Option<&VendorModelCatalog>,
    selected_model: &str,
    selected_effort: &str,
    custom_mode: bool,
    custom_text: &str,
) -> (String, String) {
    if custom_mode {
        return (custom_text.trim().to_string(), selected_effort.trim().to_string());
    }
    let m = selected_model.trim();
    let e = selected_effort.trim();
    if m.is_empty() {
        // When default model uses folded effort-specific variant IDs (e.g. Antigravity),
        // fold explicit effort directly onto the default option's variant ID.
        if !e.is_empty() {
            if let Some(opt) = cat.and_then(find_default_model_option) {
                if !opt.effort_model_ids.is_empty() {
                    return resolve_model_effort_selection(opt, e);
                }
            }
        }
        // Default model: keep effort only if supported by default model (or unrestricted).
        let supported = supported_efforts_for_model(cat, "", false);
        let eff = if e.is_empty() {
            String::new()
        } else if let Some(canon) = supported.iter().find(|s| s.eq_ignore_ascii_case(e)) {
            canon.clone()
        } else if supported.is_empty() {
            String::new()
        } else {
            e.to_string()
        };
        return (String::new(), eff);
    }
    if let Some(opt) = find_model_option(cat, m) {
        resolve_model_effort_selection(opt, e)
    } else {
        (m.to_string(), e.to_string())
    }
}

/// When switching to `next_model_id`, drop `current_effort` if unsupported by the new model.
pub(crate) fn sanitize_effort_for_model(
    cat: Option<&VendorModelCatalog>,
    next_model_id: &str,
    current_effort: &str,
    custom_mode: bool,
) -> String {
    let eff = current_effort.trim();
    if eff.is_empty() {
        return String::new();
    }
    let supported = supported_efforts_for_model(cat, next_model_id, custom_mode);
    supported
        .iter()
        .find(|s| s.eq_ignore_ascii_case(eff))
        .cloned()
        .unwrap_or_default()
}

impl Workbench {
    pub(crate) fn model_catalog_for(&self, v: Vendor) -> Option<&VendorModelCatalog> {
        self.model_catalog.vendors.get(v.as_str())
    }

    pub(crate) fn agy_model_quota_pct(&self, opt: &VendorModelOption) -> Option<f64> {
        let agy = &self.usage.ready()?.agy;
        if !agy.available {
            return None;
        }
        let hint = if !opt.id.trim().is_empty() {
            opt.id.as_str()
        } else {
            opt.label.as_str()
        };
        parley_core::usage::agy_remaining_pct_for_model(&agy.quotas, hint)
    }

    fn new_form(
        &mut self,
        editing: Option<String>,
        title: String,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> RoomForm {
        let l = self.lang;
        let input = cx.new(|cx| {
            let mut t = TextInput::single(
                cx,
                l.t("留空将根据首条消息自动命名", "Leave blank to auto-title from first message"),
            );
            t.set_text(title, cx);
            t
        });
        let mut subs = Vec::new();
        subs.push(cx.subscribe(&input, |wb, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => wb.save_room_form(cx),
            InputEvent::Cancel => {
                if !wb.close_modal_dropdown(cx) {
                    wb.try_close_modal(cx);
                }
            }
            _ => {}
        }));
        let custom_prompt = cx.new(|cx| {
            TextInput::multi(
                cx,
                l.t(
                    "可选：例如「优先写单元测试」「避免引入新依赖」",
                    "Optional: e.g. \"Prefer unit tests\", \"Avoid adding new crates\"",
                ),
                2,
            )
            .auto_grow(5)
        });
        subs.push(cx.subscribe(&custom_prompt, |wb, _, ev: &InputEvent, cx| {
            if *ev == InputEvent::Cancel && !wb.close_modal_dropdown(cx) {
                wb.try_close_modal(cx);
            }
        }));
        let mk_custom_model = |cx: &mut Context<Self>| {
            cx.new(|cx| TextInput::single(cx, l.t("输入模型 ID", "Enter model ID")).mono())
        };
        let custom_model_inputs = [
            mk_custom_model(cx),
            mk_custom_model(cx),
            mk_custom_model(cx),
        ];
        for model_input in &custom_model_inputs {
            subs.push(cx.subscribe(model_input, |wb, _, ev: &InputEvent, cx| match ev {
                InputEvent::Submit => wb.save_room_form(cx),
                InputEvent::Cancel => {
                    if !wb.close_modal_dropdown(cx) {
                        wb.try_close_modal(cx);
                    }
                }
                _ => {}
            }));
        }
        let pending_focus_title = if let Some(w) = window {
            let fh = input.focus_handle(cx);
            w.focus(&fh, cx);
            false
        } else {
            true
        };
        let default_collab = if Self::engine(cx).config_snapshot().arbiter.is_enabled() {
            RoomCollabMode::Auto
        } else {
            RoomCollabMode::Discuss
        };
        RoomForm {
            editing,
            cached_room: None,
            cached_members: Vec::new(),
            title: input,
            custom_prompt,
            repo: None,
            git_status: (false, false),
            git_status_seq: 0,
            edit_mode: RoomEditMode::Isolated,
            collab_mode: default_collab,
            members: [true; 3],
            member_models: [String::new(), String::new(), String::new()],
            member_efforts: [String::new(), String::new(), String::new()],
            custom_model_mode: [false; 3],
            custom_model_inputs,
            open_dropdown: None,
            dropdown_dismissed: None,
            show_overflow: [false; 3],
            auto_chat: true,
            max_rounds: 0,
            archived: false,
            error: None,
            saving: false,
            init_git_busy: false,
            confirm_delete: false,
            pending_focus_title,
            _subs: subs,
        }
    }

    pub(crate) fn close_modal_dropdown(&mut self, cx: &mut Context<Self>) -> bool {
        if let Some(f) = self.form_mut() {
            if f.open_dropdown.take().is_some() {
                cx.notify();
                return true;
            }
        }
        if matches!(self.modal, Some(Modal::Settings))
            && self.settings.arbiter_cli_dropdown.take().is_some()
        {
            cx.notify();
            return true;
        }
        false
    }

    /// Close the active modal unless a room save/delete is currently in flight.
    pub(crate) fn try_close_modal(&mut self, cx: &mut Context<Self>) -> bool {
        let saving = self.form_mut().map(|f| f.saving).unwrap_or(false);
        if saving {
            return false;
        }
        self.edit_room_load_seq = self.edit_room_load_seq.wrapping_add(1);
        self.settings.arbiter_cli_dropdown = None;
        if self.modal.take().is_some() {
            self.pending_focus = true;
            cx.notify();
        }
        true
    }

    fn refresh_form_git_status(&mut self, cx: &mut Context<Self>) {
        let Some((repo, seq)) = self.form_mut().map(|f| {
            f.git_status_seq = f.git_status_seq.wrapping_add(1);
            (f.repo.clone(), f.git_status_seq)
        }) else {
            return;
        };
        let Some(repo_path) = repo else {
            if let Some(f) = self.form_mut() {
                f.git_status = (false, false);
            }
            return;
        };
        let path_check = repo_path.clone();
        self.run_blocking(
            cx,
            move |_| Ok(parley_core::git_ops::fast_git_workspace_status(std::path::Path::new(&repo_path))),
            move |wb, res, _| {
                if let Ok(status) = res {
                    if let Some(f) = wb.form_mut() {
                        if f.git_status_seq == seq && f.repo.as_deref() == Some(path_check.as_str()) {
                            f.git_status = status;
                        }
                    }
                }
            },
        );
    }

    /// (Re)load whether `repo`'s `.parley.toml` commands are trusted.
    pub(crate) fn load_repo_trust(&mut self, repo: Option<String>, clear_error: bool, cx: &mut Context<Self>) {
        let Some(repo) = repo else { return };
        if clear_error {
            self.repo_trust_error.remove(&repo);
        }
        if clear_error || !matches!(self.repo_trust.get(&repo), Some(Load::Ready(_))) {
            self.repo_trust.insert(repo.clone(), Load::Loading);
        }
        let path = repo.clone();
        self.run_blocking(cx, move |eng| eng.repo_config_trust(&path), move |wb, res, _| {
            wb.repo_trust.insert(repo, match res {
                Ok(t) => Load::Ready(t),
                Err(e) => Load::Failed(e),
            });
        });
    }

    fn trust_repo_commands(&mut self, repo: String, fingerprint: String, cx: &mut Context<Self>) {
        if self.repo_trust_busy.contains(&repo) || self.repo_local_clear_busy.contains(&repo) {
            return;
        }
        self.repo_trust_busy.insert(repo.clone());
        self.repo_trust_error.remove(&repo);
        let path = repo.clone();
        self.run_blocking(cx, move |eng| eng.trust_repo_config(&path, Some(&fingerprint)), move |wb, res, cx| {
            wb.repo_trust_busy.remove(&repo);
            match res {
                Ok(t) => {
                    wb.repo_trust_error.remove(&repo);
                    wb.repo_trust.insert(repo, Load::Ready(t));
                    if let Some(f) = wb.form_mut() {
                        f.error = None;
                    }
                }
                Err(e) => {
                    wb.repo_trust_error.insert(repo.clone(), e.into());
                    wb.load_repo_trust(Some(repo), false, cx);
                }
            }
        });
        cx.notify();
    }

    fn clear_repo_local_override(&mut self, repo: String, cx: &mut Context<Self>) {
        if self.repo_local_clear_busy.contains(&repo) || self.repo_trust_busy.contains(&repo) {
            return;
        }
        let l = self.lang;
        self.repo_local_clear_busy.insert(repo.clone());
        self.repo_trust_error.remove(&repo);
        let path = repo.clone();
        self.run_blocking(
            cx,
            move |eng| eng.clear_repo_local_config(std::path::Path::new(&path)),
            move |wb, res, cx| {
                wb.repo_local_clear_busy.remove(&repo);
                match res {
                    Ok(removed) => {
                        wb.repo_trust_error.remove(&repo);
                        wb.load_repo_trust(Some(repo), false, cx);
                        if removed {
                            wb.notify_user(
                                Tone::Success,
                                l.t(
                                    "已移除本机覆盖配置，恢复使用仓库默认配置。",
                                    "Removed local override and reset to repository default.",
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        wb.repo_trust_error.insert(repo.clone(), e.into());
                        wb.load_repo_trust(Some(repo), false, cx);
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn open_new_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_room_load_seq = self.edit_room_load_seq.wrapping_add(1);
        self.room_menu = None;
        self.clear_transient_popovers();
        self.chat_selection.clear();
        let mut form = self.new_form(None, String::new(), Some(window), cx);
        // Pre-check ONLY installed & signed-in vendors when diagnostics are ready.
        if let Some(report) = self.doctor.ready() {
            let mut ready_flags = [false; 3];
            for v in Vendor::ALL {
                let ix = member_ix(v);
                ready_flags[ix] = report
                    .vendors
                    .get(v.as_str())
                    .map(|d| d.available && d.auth_initialized != Some(false))
                    .unwrap_or(false);
            }
            form.members = ready_flags;
        }
        if self.room.is_none() {
            form.repo = self.home_repo.clone();
            form.collab_mode = self.home_collab_mode(cx);
            let picked = self.home_member_list();
            for v in Vendor::ALL {
                let ix = member_ix(v);
                form.members[ix] = picked.contains(&v);
                let (model, effort) = self.home_model(v);
                let cat = self.model_catalog_for(v);
                let (model, effort) = match cat {
                    Some(cat) => split_saved_model_effort(cat, &model, &effort),
                    None => (model, effort),
                };
                if !model.is_empty() && find_model_option(cat, &model).is_none() {
                    form.custom_model_mode[ix] = true;
                    let text = model.clone();
                    form.custom_model_inputs[ix].update(cx, |t, cx| t.set_text(text, cx));
                }
                form.member_models[ix] = model;
                form.member_efforts[ix] = effort;
            }
        }
        if let Some(rv) = self.room.as_ref().filter(|r| r.is_bound()) {
            form.repo = Some(rv.room.repo_path.clone());
            form.git_status = (rv.room.is_git_repo, rv.room.has_git_head);
        }
        let initial_repo = form.repo.clone();
        self.load_repo_trust(initial_repo, true, cx);
        self.modal = Some(Modal::NewRoom(form));
        self.refresh_form_git_status(cx);
        self.load_repos(cx);
        if matches!(self.doctor, Load::Failed(_)) {
            self.load_doctor(cx);
        }
        if self.model_catalog.vendors.values().any(|c| c.source == CatalogSource::Fallback) {
            self.refresh_models(None, false, cx);
        }
        cx.notify();
    }

    pub(crate) fn open_edit_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rid) = self.room.as_ref().map(|rv| rv.room.room_id.clone()) else {
            return;
        };
        self.open_edit_room_by_id(rid, window, cx);
    }

    pub(crate) fn open_edit_room_by_id(&mut self, room_id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_room_load_seq = self.edit_room_load_seq.wrapping_add(1);
        let seq = self.edit_room_load_seq;
        self.room_menu = None;
        self.clear_transient_popovers();
        self.chat_selection.clear();

        if let Some(rv) = self.room.as_ref().filter(|rv| rv.room.room_id == room_id) {
            let room = rv.room.clone();
            let member_list = rv.members.clone();
            let git_status = (room.is_git_repo, room.has_git_head);
            self.open_edit_room_from_detail(room, member_list, git_status, Some(window), cx);
            self.refresh_form_git_status(cx);
            return;
        }

        // Non-open room: load room detail and git workspace status off the UI thread.
        let rid_fetch = room_id;
        self.run_blocking(
            cx,
            move |eng| {
                let d = eng.get_room_detail(&rid_fetch, 1, None)?;
                let git_status = if d.room.repo_path.is_empty() {
                    (false, false)
                } else {
                    parley_core::git_ops::fast_git_workspace_status(std::path::Path::new(&d.room.repo_path))
                };
                Ok((d.room, d.members, git_status))
            },
            move |wb, res, cx| {
                if wb.edit_room_load_seq != seq {
                    return;
                }
                match res {
                    Ok((room, members, git_status)) => {
                        wb.open_edit_room_from_detail(room, members, git_status, None, cx);
                    }
                    Err(e) => wb.notify_user(Tone::Danger, e),
                }
            },
        );
        cx.notify();
    }

    fn open_edit_room_from_detail(
        &mut self,
        room: RoomRecord,
        member_list: Vec<RoomMemberRecord>,
        git_status: (bool, bool),
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let mut members = [false; 3];
        let mut models = [String::new(), String::new(), String::new()];
        let mut efforts = [String::new(), String::new(), String::new()];
        let mut custom_modes = [false; 3];
        for m in &member_list {
            let ix = member_ix(m.vendor);
            members[ix] = m.enabled;
            let cat = self.model_catalog_for(m.vendor);
            let (ui_model, ui_effort) = match cat {
                Some(c) => split_saved_model_effort(c, &m.model, &m.effort),
                None => (m.model.trim().to_string(), m.effort.trim().to_string()),
            };
            let is_custom = !ui_model.is_empty() && find_model_option(cat, &ui_model).is_none();
            models[ix] = ui_model;
            efforts[ix] = ui_effort;
            custom_modes[ix] = is_custom;
        }
        let mut form = self.new_form(Some(room.room_id.clone()), room.title.clone(), window, cx);
        form.custom_prompt.update(cx, |t, cx| t.set_text(room.custom_system_prompt.clone(), cx));
        for ix in 0..3 {
            if custom_modes[ix] {
                let val = models[ix].clone();
                form.custom_model_inputs[ix].update(cx, |t, cx| t.set_text(val, cx));
            }
        }
        form.member_models = models;
        form.member_efforts = efforts;
        form.custom_model_mode = custom_modes;
        form.repo = (!room.repo_path.is_empty()).then(|| room.repo_path.clone());
        form.git_status = git_status;
        form.edit_mode = room.edit_mode;
        form.collab_mode = room.collab_mode;
        form.members = members;
        form.auto_chat = room.auto_chat_enabled;
        form.max_rounds = 0;
        form.archived = room.archived;
        form.cached_room = Some(room);
        form.cached_members = member_list;
        let repo = form.repo.clone();
        self.load_repo_trust(repo, true, cx);
        self.modal = Some(Modal::EditRoom(form));
        self.load_repos(cx);
        cx.notify();
    }

    pub(crate) fn form_mut(&mut self) -> Option<&mut RoomForm> {
        match self.modal.as_mut()? {
            Modal::NewRoom(f) | Modal::EditRoom(f) => Some(f),
            Modal::Settings => None,
        }
    }

    fn save_room_form(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        // Read catalog clones first before mutating form.
        let catalogs: [Option<VendorModelCatalog>; 3] = [
            self.model_catalog_for(Vendor::Claude).cloned(),
            self.model_catalog_for(Vendor::Codex).cloned(),
            self.model_catalog_for(Vendor::Agy).cloned(),
        ];
        let Some(form) = self.form_mut() else { return };
        if form.saving {
            return;
        }
        let enabled: Vec<Vendor> = Vendor::ALL
            .into_iter()
            .filter(|v| form.members[member_ix(*v)])
            .collect();
        if enabled.is_empty() {
            form.error = Some(l.t("至少选一位成员。", "Pick at least one member.").into());
            cx.notify();
            return;
        }
        let raw_title = form.title.read(cx).text().trim().to_string();
        let custom_prompt_text = form.custom_prompt.read(cx).text().trim().to_string();
        if custom_prompt_text.chars().count() > 4_000 {
            form.error = Some(
                l.t(
                    "补充系统提示词不能超过 4,000 字。",
                    "Room system instructions must be 4,000 characters or fewer.",
                )
                .into(),
            );
            cx.notify();
            return;
        }
        let mut resolved_models: [String; 3] = [String::new(), String::new(), String::new()];
        let mut resolved_efforts: [String; 3] = [String::new(), String::new(), String::new()];
        for ix in 0..3 {
            let custom_txt = form.custom_model_inputs[ix].read(cx).text().to_string();
            let (m, e) = resolve_member_model_effort(
                catalogs[ix].as_ref(),
                &form.member_models[ix],
                &form.member_efforts[ix],
                form.custom_model_mode[ix],
                &custom_txt,
            );
            resolved_models[ix] = m;
            resolved_efforts[ix] = e;
        }
        let repo = form.repo.clone().unwrap_or_default();
        let mode = form.edit_mode;
        let collab_mode = form.collab_mode;
        let auto = form.auto_chat;
        let members = form.members;
        let editing = form.editing.clone();
        let cached_snapshot = form
            .cached_room
            .clone()
            .map(|r| (r, form.cached_members.clone()));

        match editing {
            None => {
                // Leave title empty when blank so backend marks `title_is_default = true` and
                // auto-titles cleanly from the first user message!
                let title = if raw_title.is_empty() {
                    if repo.is_empty() {
                        l.t("新的讨论", "New discussion").to_string()
                    } else {
                        format!("{} · {}", format::repo_name(&repo), l.t("讨论", "talk"))
                    }
                } else {
                    raw_title
                };
                if let Some(f) = self.form_mut() {
                    f.saving = true;
                    f.error = None;
                }
                let req = CreateRoomRequest {
                    title,
                    repo_path: repo,
                    base_branch: String::new(),
                    edit_mode: mode,
                    members: enabled,
                    auto_chat_enabled: auto,
                    auto_chat_max_rounds: Some(0),
                    write_lock_sticky: false,
                    custom_system_prompt: (!custom_prompt_text.is_empty()).then_some(custom_prompt_text),
                    collab_mode: Some(collab_mode),
                };
                self.run_blocking(
                    cx,
                    move |eng| {
                        let detail = eng.create_room(req)?;
                        let mut member_warnings: Vec<String> = Vec::new();
                        for v in Vendor::ALL {
                            let ix = member_ix(v);
                            if !resolved_models[ix].is_empty() || !resolved_efforts[ix].is_empty() {
                                if let Err(e) = eng.update_room_member(
                                    &detail.room.room_id,
                                    v,
                                    UpdateRoomMemberRequest {
                                        enabled: None,
                                        model: Some(resolved_models[ix].clone()),
                                        effort: Some(resolved_efforts[ix].clone()),
                                    },
                                ) {
                                    member_warnings.push(format!("{}: {e}", format::member_name(v)));
                                }
                            }
                        }
                        Ok((detail, member_warnings))
                    },
                    move |wb, res, cx| match res {
                        Ok((detail, warnings)) => {
                            wb.modal = None;
                            wb.reload_rooms(cx);
                            wb.open_room(detail.room.room_id, cx);
                            wb.pending_focus = true;
                            if !warnings.is_empty() {
                                wb.notify_user(
                                    Tone::Warn,
                                    match l {
                                        Lang::Zh => format!("群已创建，但部分成员模型配置未生效：{}", warnings.join("；")),
                                        Lang::En => format!("Room created, but some member settings failed: {}", warnings.join("; ")),
                                    },
                                );
                            }
                        }
                        Err(e) => {
                            if let Some(f) = wb.form_mut() {
                                f.saving = false;
                                f.error = Some(e.into());
                            } else {
                                wb.notify_user(Tone::Danger, e);
                            }
                        }
                    },
                );
            }
            Some(room_id) => {
                let current = self
                    .room
                    .as_ref()
                    .filter(|r| r.room.room_id == room_id)
                    .map(|r| (r.room.clone(), r.members.clone()))
                    .or(cached_snapshot);
                let Some((room, old_members)) = current else {
                    if let Some(f) = self.form_mut() {
                        f.error = Some(l.t("这个群已不存在。", "This room no longer exists.").into());
                    }
                    cx.notify();
                    return;
                };
                // Preserve existing title if left blank in Edit Room instead of clobbering it.
                let title = if raw_title.is_empty() {
                    room.title.clone()
                } else {
                    raw_title
                };
                if let Some(f) = self.form_mut() {
                    f.saving = true;
                    f.error = None;
                }
                let repo_changed = repo != room.repo_path;
                let mode_or_repo_changed =
                    repo_changed || (mode != room.edit_mode && !repo.is_empty());
                let req = UpdateRoomRequest {
                    title: (title != room.title).then_some(title),
                    repo_path: (repo != room.repo_path).then(|| repo.clone()),
                    edit_mode: (mode != room.edit_mode && !repo.is_empty()).then_some(mode),
                    auto_chat_enabled: (auto != room.auto_chat_enabled).then_some(auto),
                    auto_chat_max_rounds: (auto && room.auto_chat_max_rounds != 0).then_some(0),
                    write_lock_sticky: (mode_or_repo_changed && room.write_lock_sticky)
                        .then_some(false),
                    custom_system_prompt: (custom_prompt_text != room.custom_system_prompt)
                        .then_some(custom_prompt_text),
                    collab_mode: (collab_mode != room.collab_mode).then_some(collab_mode),
                    ..Default::default()
                };
                let member_patches: Vec<(Vendor, UpdateRoomMemberRequest)> = Vendor::ALL
                    .into_iter()
                    .filter_map(|v| {
                        let ix = member_ix(v);
                        let old = old_members.iter().find(|m| m.vendor == v);
                        let want_en = members[ix];
                        let had_en = old.map(|m| m.enabled).unwrap_or(false);
                        let had_model = old.map(|m| m.model.as_str()).unwrap_or("");
                        let had_effort = old.map(|m| m.effort.as_str()).unwrap_or("");
                        let en_diff = (want_en != had_en).then_some(want_en);
                        let model_diff =
                            (resolved_models[ix] != had_model).then(|| resolved_models[ix].clone());
                        let effort_diff = (resolved_efforts[ix] != had_effort)
                            .then(|| resolved_efforts[ix].clone());
                        if en_diff.is_some() || model_diff.is_some() || effort_diff.is_some() {
                            Some((
                                v,
                                UpdateRoomMemberRequest {
                                    enabled: en_diff,
                                    model: model_diff,
                                    effort: effort_diff,
                                },
                            ))
                        } else {
                            None
                        }
                    })
                    .collect();
                let id = room_id.clone();
                self.run_blocking(
                    cx,
                    move |eng| {
                        let room = eng.update_room(&id, req)?;
                        for (v, patch) in member_patches {
                            eng.update_room_member(&id, v, patch)?;
                        }
                        Ok(room)
                    },
                    move |wb, res, cx| match res {
                        Ok(_) => {
                            wb.modal = None;
                            wb.pending_focus = true;
                            if repo_changed {
                                wb.invalidate_room_skills(&room_id);
                            }
                            wb.reload_rooms(cx);
                            if wb.current_room_id() == Some(room_id.as_str()) {
                                if repo_changed {
                                    wb.load_room_skills(room_id.clone(), true, cx);
                                }
                                wb.load_room(room_id, false, cx);
                                wb.refresh_repo_dirty(cx);
                            }
                        }
                        Err(e) => {
                            if let Some(f) = wb.form_mut() {
                                f.saving = false;
                                f.error = Some(e.into());
                            } else {
                                wb.notify_user(Tone::Danger, e);
                            }
                        }
                    },
                );
            }
        }
        cx.notify();
    }

    fn pick_repo_for_form(&mut self, cx: &mut Context<Self>) {
        let l = self.lang;
        let pick = cx
            .global::<ParleyHost>()
            .pick_repo_folder(l.t(
                "选择工作文件夹（普通文件夹或 Git 仓库均可）",
                "Choose a workspace folder (plain folder or Git repo)",
            ));
        cx.spawn(async move |this, cx| {
            let Ok(Some(path)) = pick.await else { return };
            let path_str = path.to_string_lossy().to_string();
            let _ = this.update(cx, |wb, cx| {
                wb.run_blocking(
                    cx,
                    move |_| {
                        let p = std::path::Path::new(&path_str);
                        parley_core::git_ops::validate_workspace_dir(p)?;
                        let norm = parley_core::normalize_path(p).to_string_lossy().to_string();
                        let git_status = parley_core::git_ops::fast_git_workspace_status(std::path::Path::new(&norm));
                        Ok((norm, git_status))
                    },
                    |wb, res, cx| match res {
                        Ok((norm_path, git_status)) => {
                            if let Some(f) = wb.form_mut() {
                                f.repo = Some(norm_path.clone());
                                f.git_status = git_status;
                                f.git_status_seq = f.git_status_seq.wrapping_add(1);
                                f.error = None;
                            }
                            wb.load_repo_trust(Some(norm_path), true, cx);
                        }
                        Err(e) => {
                            if let Some(f) = wb.form_mut() {
                                f.error = Some(e.into());
                            }
                        }
                    },
                );
            });
        })
        .detach();
    }

    fn init_git_for_form(&mut self, folder: String, cx: &mut Context<Self>) {
        let l = self.lang;
        let editing_id = self.form_mut().and_then(|f| f.editing.clone());
        if let Some(f) = self.form_mut() {
            if f.init_git_busy {
                return;
            }
            f.init_git_busy = true;
            f.error = None;
        }
        let folder_for_bg = folder.clone();
        let folder_for_cb = folder;
        self.run_blocking(
            cx,
            move |eng| {
                let branch = parley_core::git_ops::init_git_repo_with_initial_commit(
                    std::path::Path::new(&folder_for_bg),
                )?;
                if let Some(rid) = editing_id.as_deref() {
                    if let Ok(detail) = eng.get_room_detail(rid, 1, None) {
                        if detail.room.repo_path.eq_ignore_ascii_case(&folder_for_bg) {
                            let _ = eng.init_room_git_repo(rid);
                        }
                    }
                }
                let git_status = parley_core::git_ops::fast_git_workspace_status(
                    std::path::Path::new(&folder_for_bg),
                );
                Ok((branch, git_status))
            },
            move |wb, res, cx| {
                if let Some(f) = wb.form_mut() {
                    f.init_git_busy = false;
                }
                match res {
                    Ok((branch, git_status)) => {
                        if let Some(f) = wb.form_mut() {
                            if f.repo.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&folder_for_cb)) {
                                f.git_status = git_status;
                                f.git_status_seq = f.git_status_seq.wrapping_add(1);
                            }
                        }
                        wb.load_repos(cx);
                        wb.reload_rooms(cx);
                        if let Some(rid) = wb.current_room_id().map(str::to_string) {
                            wb.load_room(rid, false, cx);
                        }
                        let msg = match l {
                            Lang::Zh => format!("已初始化 Git 仓库（分支 {branch}），现在可选用隔离分支模式。"),
                            Lang::En => format!("Initialized Git repository (branch {branch}); isolated branch mode is now available."),
                        };
                        wb.notify_user(Tone::Success, msg);
                    }
                    Err(e) => {
                        if let Some(f) = wb.form_mut() {
                            f.error = Some(e.into());
                        } else {
                            wb.notify_user(Tone::Danger, e);
                        }
                    }
                }
            },
        );
        cx.notify();
    }

    pub(crate) fn archive_room_by_id(&mut self, id: String, archived: bool, cx: &mut Context<Self>) {
        if archived {
            self.auto_relay_cap_paused.remove(&id);
        }
        self.run_blocking(
            cx,
            move |eng| {
                eng.update_room(
                    &id,
                    UpdateRoomRequest {
                        archived: Some(archived),
                        ..Default::default()
                    },
                )
            },
            move |wb, res, cx| match res {
                Ok(room) => {
                    if matches!(wb.modal, Some(Modal::EditRoom(_))) {
                        wb.modal = None;
                        wb.pending_focus = true;
                    }
                    wb.room_menu = None;
                    wb.reload_rooms(cx);
                    if archived {
                        wb.show_archived = true;
                    }
                    if wb.current_room_id() == Some(room.room_id.as_str()) {
                        wb.load_room(room.room_id, false, cx);
                    }
                }
                Err(e) => wb.notify_user(Tone::Danger, e),
            },
        );
    }

    fn archive_room(&mut self, archived: bool, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        self.archive_room_by_id(id, archived, cx);
    }

    pub(crate) fn reset_sessions_for_room(
        &mut self,
        id: String,
        vendor: Option<Vendor>,
        close_modal_on_all: bool,
        cx: &mut Context<Self>,
    ) {
        let l = self.lang;
        if vendor.is_none() || vendor == Some(Vendor::Claude) {
            self.auto_relay_cap_paused.remove(&id);
        }
        let id_done = id.clone();
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.reset_room_sessions(&id, vendor).await }, move |wb, res, cx| match res {
            Ok(_) => {
                if vendor.is_none() && close_modal_on_all && wb.modal.take().is_some() {
                    wb.pending_focus = true;
                }
                wb.refresh_room_members(&id_done, cx);
                let msg = match (l, vendor) {
                    (Lang::Zh, Some(v)) => format!("已重置 {} 的会话，其他成员缓存不受影响。", format::member_name(v)),
                    (Lang::En, Some(v)) => format!("Reset {}'s session; sibling caches stay warm.", format::member_name(v)),
                    (Lang::Zh, None) => "已重置三家在这个群的会话；聊天记录保留，下一轮会带上最近的上下文重新开始。".to_string(),
                    (Lang::En, None) => "Sessions reset for this room; the transcript stays and the next turn starts fresh with recent context.".to_string(),
                };
                wb.notify_user(Tone::Neutral, msg);
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    fn reset_sessions(&mut self, vendor: Option<Vendor>, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        self.reset_sessions_for_room(id, vendor, true, cx);
    }

    pub(crate) fn compact_member_in_room(
        &mut self,
        id: String,
        vendor: Vendor,
        cx: &mut Context<Self>,
    ) {
        if vendor == Vendor::Claude {
            self.auto_relay_cap_paused.remove(&id);
        }
        let id_done = id.clone();
        let engine = Self::engine(cx);
        self.run_async(cx, async move { engine.compact_room_member(&id, vendor, false).await }, move |wb, res, cx| match res {
            Ok(r) => {
                wb.refresh_room_members(&id_done, cx);
                // The engine's message is English; say it in the UI language.
                let l = wb.lang;
                let name = format::member_name(vendor);
                let msg = match r.mode.as_str() {
                    "native_compact" => match l {
                        Lang::Zh => format!("已原地压缩 {name} 的会话，原会话接着用。"),
                        Lang::En => format!("Compacted {name}'s session in place."),
                    },
                    "rollover" => match l {
                        Lang::Zh => format!("已为 {name} 换了新会话，下轮带摘要交接。"),
                        Lang::En => format!("Started a fresh {name} session; the next turn gets a summary handoff."),
                    },
                    "cancelled" => l.t("压缩已停止，会话保持原样。", "Compaction stopped; the session is unchanged.").to_string(),
                    _ => match l {
                        Lang::Zh => format!("{name} 没有需要压缩的会话。"),
                        Lang::En => format!("{name} has no session to compact."),
                    },
                };
                wb.notify_user(Tone::Neutral, msg);
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    fn compact_member(&mut self, vendor: Vendor, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        self.compact_member_in_room(id, vendor, cx);
    }

    pub(crate) fn fork_room_by_id(
        &mut self,
        id: String,
        up_to_msg_id: Option<i64>,
        cx: &mut Context<Self>,
    ) {
        let l = self.lang;
        let req = ForkRoomRequest {
            source_room_id: id,
            title: None,
            up_to_msg_id,
            include_summary: true,
            edit_mode: None,
            members: None,
        };
        self.run_blocking(cx, move |eng| eng.fork_room(req), move |wb, res, cx| match res {
            Ok(forked) => {
                if matches!(wb.modal, Some(Modal::EditRoom(_))) {
                    wb.modal = None;
                }
                wb.room_menu = None;
                wb.reload_rooms(cx);
                wb.open_room(forked.room.room_id, cx);
                wb.pending_focus = true;
                wb.notify_user(
                    Tone::Success,
                    match l {
                        Lang::Zh => format!("已带 {} 条记录的预算摘要开新群。", forked.carried_message_count),
                        Lang::En => format!("Forked new room with budgeted summary of {} messages.", forked.carried_message_count),
                    },
                );
            }
            Err(e) => wb.notify_user(Tone::Danger, e),
        });
    }

    fn fork_editing_room(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        self.fork_room_by_id(id, None, cx);
    }

    pub(crate) fn delete_room_by_id(&mut self, id: String, cx: &mut Context<Self>) {
        self.auto_relay_cap_paused.remove(&id);
        let engine = Self::engine(cx);
        if let Some(f) = self.form_mut().filter(|f| f.editing.as_deref() == Some(id.as_str())) {
            f.saving = true;
        }
        if let Some(m) = self.room_menu.as_mut().filter(|m| m.room_id == id) {
            m.deleting = true;
        }
        let id_done = id.clone();
        self.run_async(cx, async move { engine.delete_room(&id).await }, move |wb, res, cx| match res {
            Ok(_) => {
                if wb
                    .form_mut()
                    .and_then(|f| f.editing.as_deref())
                    == Some(id_done.as_str())
                {
                    wb.modal = None;
                    wb.pending_focus = true;
                }
                if wb.room_menu.as_ref().map(|m| m.room_id.as_str()) == Some(id_done.as_str()) {
                    wb.room_menu = None;
                }
                wb.reload_rooms(cx);
            }
            Err(e) => {
                if let Some(m) = wb.room_menu.as_mut().filter(|m| m.room_id == id_done) {
                    m.deleting = false;
                }
                if let Some(f) = wb.form_mut().filter(|f| f.editing.as_deref() == Some(id_done.as_str())) {
                    f.saving = false;
                    f.error = Some(e.into());
                } else {
                    wb.notify_user(Tone::Danger, e);
                }
            }
        });
        cx.notify();
    }

    fn delete_room(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.form_mut().and_then(|f| f.editing.clone()) else { return };
        self.delete_room_by_id(id, cx);
    }

    // --- rendering ---

    pub(crate) fn render_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let l = self.lang;
        if let Some(f) = self.form_mut() {
            if f.pending_focus_title {
                f.pending_focus_title = false;
                let fh = f.title.focus_handle(cx);
                window.focus(&fh, cx);
            }
        }
        let form_error = match self.modal.as_ref()? {
            Modal::NewRoom(f) | Modal::EditRoom(f) => f.error.clone(),
            Modal::Settings => None,
        };
        let (title, width, body, footer): (SharedString, f32, AnyElement, Option<AnyElement>) = match self.modal.as_ref()? {
            Modal::Settings => (
                l.t("设置", "Settings").into(),
                680.,
                self.render_settings_body(cx).into_any_element(),
                None,
            ),
            Modal::NewRoom(_) => (
                l.t("新建群", "New room").into(),
                640.,
                self.render_room_form(cx),
                Some(self.room_form_footer(false, cx)),
            ),
            Modal::EditRoom(_) => (
                l.t("群设置", "Room settings").into(),
                640.,
                self.render_room_form(cx),
                Some(self.room_form_footer(true, cx)),
            ),
        };

        // Settings keep one height, so the tabs do not move under the pointer.
        let tab = matches!(self.modal, Some(Modal::Settings)).then_some(self.settings.tab);
        let tabs = tab.map(|_| self.render_settings_tabs(cx));
        let card = div()
            .id("modal-card")
            .w(px(width))
            .when(tab.is_some(), |d| d.h(px(720.)))
            .max_w(relative(0.94))
            .max_h(relative(0.90))
            .overflow_hidden()
            .flex()
            .flex_col()
            .rounded(px(10.))
            .bg(c(theme::p().BG))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .shadow_lg()
            .on_mouse_down_out(cx.listener(|wb, ev: &gpui::MouseDownEvent, window, cx| {
                if super::titlebar::over_controls(ev.position, window) {
                    return;
                }
                wb.try_close_modal(cx);
            }))
            .child(
                div()
                    .h(px(52.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(22.))
                    .pr(px(10.))
                    .border_b_1()
                    .border_color(c(theme::p().BORDER))
                    .child(
                        div()
                            .flex_1()
                            .font_family(super::fonts::display())
                            .text_size(px(super::fonts::title_size().max(15.)))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(icon_button("modal-close", "x", false).on_click(cx.listener(|wb, _, _, cx| {
                        wb.try_close_modal(cx);
                    }))),
            )
            .children(tabs)
            .child(div().id(("modal-body", tab.map_or(0, |t| t as usize + 1))).flex_1().w_full().min_w(px(0.)).min_h(px(0.)).overflow_y_scroll().child(body))
            // Pinned error strip directly above the footer so validation/save errors are never hidden below the scroll fold.
            .when_some(form_error, |d, err| {
                d.child(
                    div()
                        .flex_none()
                        .px(px(18.))
                        .pt(px(10.))
                        .pb(px(4.))
                        .border_t_1()
                        .border_color(c(theme::p().BORDER_SOFT))
                        .child(super::components::callout(
                            Tone::Danger,
                            div().text_size(px(theme::p().TEXT_SM)).child(err),
                        )),
                )
            })
            .when_some(footer, |d, footer| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_end()
                        .px(px(18.))
                        .py(px(12.))
                        .border_t_1()
                        .border_color(c(theme::p().BORDER))
                        .child(footer),
                )
            });

        Some(
            div()
                .id("modal-overlay")
                .absolute()
                .top_0()
                .left_0()
                .right_0()
                .bottom_0()
                .occlude()
                .bg(theme::shade(0.18))
                .flex()
                .items_center()
                .justify_center()
                .child(super::motion::enter(card, "modal-in", 0, 26.))
                .into_any_element(),
        )
    }

    fn render_room_form(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let Some(form) = (match self.modal.as_ref() {
            Some(Modal::NewRoom(f)) | Some(Modal::EditRoom(f)) => Some(f),
            _ => None,
        }) else {
            return div().into_any_element();
        };
        let editing_id = form.editing.clone();
        let editing = editing_id.is_some();
        let cached_members = form.cached_members.clone();
        let chosen = form.repo.clone();
        let chosen_git_status = if chosen.is_some() { form.git_status } else { (false, false) };
        let open_dropdown = form.open_dropdown;
        let show_overflow = form.show_overflow;
        let members_checked = form.members;
        let member_models = form.member_models.clone();
        let member_efforts = form.member_efforts.clone();
        let custom_model_mode = form.custom_model_mode;
        let custom_model_inputs = form.custom_model_inputs.clone();

        let row = |id: SharedString, on: bool| {
            div()
                .id(id)
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .when(on, |d| d.bg(c(theme::p().SELECTED)))
                .when(!on, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                .child(
                    div()
                        .size(px(14.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(c(if on { theme::p().INK } else { theme::p().BORDER_CONTROL }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(on, |d| d.child(div().size(px(6.)).rounded_full().bg(c(theme::p().INK)))),
                )
        };
        let mut repo_list = div()
            .id("repo-choices")
            .flex()
            .flex_col()
            .gap(px(1.))
            .p(px(4.))
            .max_h(px(164.))
            .overflow_y_scroll()
            .own_wheel("repo-choices", 0)
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(theme::p().BORDER))
            .child(
                row("repo-none".into(), chosen.is_none())
                    .on_click(cx.listener(|wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            f.repo = None;
                            f.git_status = (false, false);
                            f.git_status_seq = f.git_status_seq.wrapping_add(1);
                            f.error = None;
                        }
                        cx.notify();
                    }))
                    .child(icon("message", 14., theme::p().ICON))
                    .child(div().flex_1().child(l.t(
                        "不指定文件夹（使用群默认工作区，随时可改代码）",
                        "No external folder (use room default workspace)",
                    ))),
            );
        if let Some(p) = &chosen {
            let (is_git, has_head) = chosen_git_status;
            let kind_badge = if !is_git {
                Some(l.t("文件夹", "folder"))
            } else if !has_head {
                Some(l.t("空 Git", "empty git"))
            } else {
                None
            };
            repo_list = repo_list.child(
                row("repo-current".into(), true)
                    .child(div().size(px(8.)).flex_none().rounded(px(2.5)).bg(c(theme::swatch(&format::repo_name(p)))))
                    .child(div().flex_none().child(format::repo_name(p)))
                    .when_some(kind_badge, |d, badge| {
                        d.child(
                            div()
                                .flex_none()
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(c(theme::p().SEGMENT_BG))
                                .text_size(px(11.))
                                .text_color(c(theme::p().MUTED))
                                .child(badge),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .font_family(theme::p().FONT_MONO)
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().FAINT))
                            .child(p.clone()),
                    ),
            );
        }
        repo_list = repo_list.child(
            div()
                .id("repo-pick")
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(theme::p().R_CONTROL))
                .cursor_pointer()
                .text_color(c(theme::p().MUTED))
                .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                .on_click(cx.listener(|wb, _, _, cx| wb.pick_repo_for_form(cx)))
                .child(icon("folder-plus", 14., theme::p().ICON))
                .child(if chosen.is_some() {
                    l.t("更换本地文件夹…", "Change local folder…")
                } else {
                    l.t("选择本地文件夹…", "Choose local folder…")
                }),
        );

        let mode = form.edit_mode;
        let init_git_busy = form.init_git_busy;
        let mode_block: AnyElement = if chosen_git_status == (true, true) {
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(field_label(l.t("代码怎么改", "How code changes land")))
                .child(
                    div().flex().child(
                        segmented()
                            .child(segment("mode-iso", l.t("隔离分支（推荐）", "Isolated branch (recommended)"), mode == RoomEditMode::Isolated).on_click(cx.listener(|wb, _, _, cx| {
                                if let Some(f) = wb.form_mut() {
                                    f.edit_mode = RoomEditMode::Isolated;
                                }
                                cx.notify();
                            })))
                            .child(segment("mode-direct", l.t("直接改工作区", "Edit working tree"), mode == RoomEditMode::Direct).on_click(cx.listener(|wb, _, _, cx| {
                                if let Some(f) = wb.form_mut() {
                                    f.edit_mode = RoomEditMode::Direct;
                                }
                                cx.notify();
                            }))),
                    ),
                )
                .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(if mode == RoomEditMode::Isolated {
                    l.t("每家在自己的后台分支上改，改完出一张卡片：看 Diff、预览合并、再合并到主分支。", "Each member works on its own background branch; a card lets you diff, preview the merge and merge.")
                } else {
                    l.t("改动直接写进仓库的工作区，每一轮都能一键撤回（不会动你自己没提交的改动）。", "Edits land in the working tree; each turn can be reverted in one click (your own uncommitted edits stay).")
                }))
                .when(editing, |d| d.child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(l.t("切换后三家会带着最近的聊天记录重新开始会话。", "Switching restarts the members' sessions with the recent transcript."))))
                .into_any_element()
        } else {
            let folder_for_init = chosen.clone().unwrap_or_default();
            let (desc, btn_label) = if !chosen_git_status.0 {
                (
                    l.t(
                        "普通文件夹模式：改动直接写入此目录，每轮都支持看 Diff 和一键撤回，无需 Git。如需多 AI 隔离分支并行修改，可随时初始化 Git。",
                        "Local folder mode: edits write directly here with per-turn diff & one-click revert—no Git required. Initialize Git anytime if you want isolated branches.",
                    ),
                    l.t("初始化 Git（可选）", "Init Git (optional)"),
                )
            } else {
                (
                    l.t(
                        "该 Git 仓库尚无初始提交，改动将直接写入工作区（支持 Diff 与撤回）。创建初始提交后即可使用隔离分支模式。",
                        "This Git repository has no commits yet; edits write directly with diff & revert. Create an initial commit to unlock isolated branches.",
                    ),
                    l.t("创建初始提交（可选）", "Create initial commit (optional)"),
                )
            };
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(field_label(l.t("代码怎么改", "How code changes land")))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(10.))
                        .p(px(10.))
                        .rounded(px(theme::p().R_CARD))
                        .bg(c(theme::p().SUBTLE))
                        .border_1()
                        .border_color(c(theme::p().BORDER))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(220.))
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().TEXT_2))
                                .child(desc),
                        )
                        .child(if init_git_busy {
                            button_disabled("room-init-git", l.t("初始化中…", "Initializing…")).into_any_element()
                        } else {
                            button_icon("room-init-git", "git-branch", btn_label, BtnKind::Secondary)
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.init_git_for_form(folder_for_init.clone(), cx);
                                }))
                                .into_any_element()
                        }),
                )
                .into_any_element()
        };

        // --- Members, auto-detected models & effort pickers ---
        let doctor = self.doctor.ready();
        let any_ready_vendor = doctor
            .map(|rep| {
                Vendor::ALL.into_iter().any(|v| {
                    rep.vendors
                        .get(v.as_str())
                        .map(|d| d.available && d.auth_initialized != Some(false))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(true);

        let mut members = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .p(px(8.))
            .rounded(px(theme::p().R_CARD))
            .border_1()
            .border_color(c(theme::p().BORDER));

        if !editing && doctor.is_some() && !any_ready_vendor {
            members = members.child(super::components::callout(
                Tone::Warn,
                div().text_size(px(theme::p().TEXT_SM)).child(l.t(
                    "尚未检测到已安装且已登录的 AI 客户端。点下方「登录」完成登录，或勾选后稍后再登录。",
                    "No installed & signed-in AI CLI detected yet. Click Sign in below to authenticate first.",
                )),
            ));
        }

        for v in Vendor::ALL {
            let ix = member_ix(v);
            let on = members_checked[ix];
            let diag = doctor.and_then(|rep| rep.vendors.get(v.as_str()));
            let missing = diag.map(|d| !d.available).unwrap_or(false);
            let signed_out = diag.map(|d| d.available && d.auth_initialized == Some(false)).unwrap_or(false);
            let cat = self.model_catalog_for(v).cloned();
            let model_id = member_models[ix].clone();
            let effort = member_efforts[ix].clone();
            let custom_mode = custom_model_mode[ix];
            let supported_efforts = supported_efforts_for_model(cat.as_ref(), &model_id, custom_mode);

            let live_member = editing_id.as_deref().and_then(|eid| {
                self.room
                    .as_ref()
                    .filter(|rv| rv.room.room_id == eid)
                    .and_then(|rv| rv.member(v))
                    .or_else(|| cached_members.iter().find(|m| m.vendor == v))
            });
            let ctx_badge = live_member
                .filter(|m| m.last_turn_context_tokens > 0 || m.turn_count > 0)
                .map(|m| match l {
                    Lang::Zh => format!("{} · {}轮", format::tokens(m.last_turn_context_tokens as i64), m.turn_count),
                    Lang::En => format!("{} · {}t", format::tokens(m.last_turn_context_tokens as i64), m.turn_count),
                });
            let has_session = live_member.map(|m| !m.native_session_id.is_empty()).unwrap_or(false);

            let model_open = open_dropdown == Some((ix, ModalDropdown::Model));
            let effort_open = open_dropdown == Some((ix, ModalDropdown::Effort));
            let model_label = model_button_label(cat.as_ref(), &model_id, l);
            let effort_label = effort_button_label(cat.as_ref(), &model_id, &effort, l);

            let model_control: AnyElement = if custom_mode {
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .w(px(196.))
                    .when(!on, |d| d.opacity(0.45))
                    .child(div().flex_1().min_w(px(0.)).child(custom_model_inputs[ix].clone()))
                    .child(
                        small_btn(("member-model-list", ix), true)
                            .tooltip(tip(l.t("切回自动检测模型列表", "Back to detected models")))
                            .on_click(cx.listener(move |wb, _, _, cx| {
                                if let Some(f) = wb.form_mut() {
                                    f.custom_model_mode[ix] = false;
                                    f.member_models[ix].clear();
                                    f.open_dropdown = Some((ix, ModalDropdown::Model));
                                }
                                cx.notify();
                            }))
                            .child(icon("list", 12., theme::p().ICON)),
                    )
                    .into_any_element()
            } else {
                small_btn(("member-model-btn", ix), false)
                    .w(px(196.))
                    .justify_between()
                    .when(model_open, |d| d.border_color(c(theme::p().BLUE)))
                    .when(!on, |d| d.opacity(0.45))
                    .when(open_dropdown.is_none(), |d| d.tooltip(tip(model_label.clone())))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            if let Some((prev, at)) = f.dropdown_dismissed.take() {
                                if prev == (ix, ModalDropdown::Model)
                                    && at.elapsed() < std::time::Duration::from_millis(300)
                                {
                                    return;
                                }
                            }
                            f.open_dropdown = if f.open_dropdown == Some((ix, ModalDropdown::Model)) {
                                None
                            } else {
                                Some((ix, ModalDropdown::Model))
                            };
                        }
                        cx.notify();
                    }))
                    .child(div().flex_1().min_w(px(0.)).truncate().child(model_label))
                    .child(icon(if model_open { "chevron-down" } else { "chev-updown" }, 12., theme::p().FAINT))
                    .into_any_element()
            };

            let effort_control: AnyElement = if supported_efforts.is_empty() {
                div()
                    .id(("member-effort-na", ix))
                    .flex()
                    .flex_none()
                    .items_center()
                    .h(px(24.))
                    .px(px(8.))
                    .rounded(px(theme::p().R_CONTROL))
                    .bg(c(theme::p().SUBTLE))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().DISABLED))
                    .when(!on, |d| d.opacity(0.45))
                    .when(open_dropdown.is_none(), |d| {
                        d.tooltip(tip(l.t(
                            "该模型不支持单独调节推理强度",
                            "This model does not expose reasoning effort",
                        )))
                    })
                    .child("—")
                    .into_any_element()
            } else {
                small_btn(("member-effort", ix), false)
                    .min_w(px(96.))
                    .max_w(px(156.))
                    .justify_between()
                    .when(effort_open, |d| d.border_color(c(theme::p().BLUE)))
                    .when(!on, |d| d.opacity(0.45))
                    .when(open_dropdown.is_none(), |d| {
                        d.tooltip(tip(l.t("选择推理强度", "Choose reasoning effort")))
                    })
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            if let Some((prev, at)) = f.dropdown_dismissed.take() {
                                if prev == (ix, ModalDropdown::Effort)
                                    && at.elapsed() < std::time::Duration::from_millis(300)
                                {
                                    return;
                                }
                            }
                            f.open_dropdown = if f.open_dropdown == Some((ix, ModalDropdown::Effort)) {
                                None
                            } else {
                                Some((ix, ModalDropdown::Effort))
                            };
                        }
                        cx.notify();
                    }))
                    .child(div().min_w(px(0.)).truncate().child(effort_label))
                    .child(icon("chevron-down", 11., theme::p().FAINT))
                    .into_any_element()
            };

            let status_el: Option<AnyElement> = if missing {
                let hint = diag.map(|d| d.hint.clone()).unwrap_or_default();
                Some(
                    div()
                        .id(("member-missing", ix))
                        .flex_none()
                        .px(px(6.))
                        .h(px(20.))
                        .flex()
                        .items_center()
                        .rounded(px(4.))
                        .bg(c(theme::p().RED_TINT))
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().RED_INK))
                        .when(!hint.is_empty(), |d| d.tooltip(tip(hint)))
                        .child(l.t("未安装", "Missing"))
                        .into_any_element(),
                )
            } else if signed_out {
                let cmd = diag
                    .and_then(|d| d.login_command.clone())
                    .unwrap_or_else(|| default_login_cmd(v).to_string());
                Some(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .child(
                            div()
                                .px(px(5.))
                                .h(px(20.))
                                .flex()
                                .items_center()
                                .rounded(px(4.))
                                .bg(c(theme::p().AMBER_TINT))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().AMBER_INK))
                                .child(l.t("未登录", "Signed out")),
                        )
                        .child(
                            small_btn(("member-login-btn", ix), false)
                                .h(px(22.))
                                .tooltip(tip(match l {
                                    Lang::Zh => format!("在内置终端运行 `{cmd}`"),
                                    Lang::En => format!("Run `{cmd}` in built-in terminal"),
                                }))
                                .on_click(cx.listener(move |wb, _, window, cx| {
                                    wb.open_vendor_login(v, window, cx);
                                }))
                                .child(l.t("登录", "Sign in")),
                        )
                        .into_any_element(),
                )
            } else {
                None
            };

            let mut row_wrap = div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .when(ix > 0, |d| d.pt(px(6.)).border_t_1().border_color(c(theme::p().BORDER)));

            let top_row = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.))
                .child(
                    check_box(("member-check", v as usize), on, "")
                        .when(missing || signed_out, |d| d.opacity(if on { 1. } else { 0.7 }))
                        .on_click(cx.listener(move |wb, _, _, cx| {
                            if let Some(f) = wb.form_mut() {
                                f.members[ix] = !f.members[ix];
                            }
                            cx.notify();
                        }))
                        .child(brand(v, 16.))
                        .child(div().w(px(74.)).child(format::member_name(v))),
                )
                .when_some(status_el, |d, el| d.child(el))
                .when(!missing && !signed_out, |d| {
                    d.child(model_control).child(effort_control)
                })
                .child(div().flex_1())
                .when_some(ctx_badge, |d, badge| {
                    d.child(
                        div()
                            .flex_none()
                            .font_family(theme::p().FONT_MONO)
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().FAINT))
                            .child(badge),
                    )
                })
                .when(editing && has_session, |d| {
                    d.child(
                        small_btn(("member-compact", v as usize), true)
                            .tooltip(tip(l.t("单独压缩或平滑续新该成员会话（不动其他成员）", "Compact or roll over only this member's session")))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.compact_member(v, cx)))
                            .child(icon("repeat", 12., theme::p().ICON)),
                    )
                    .child(
                        small_btn(("member-reset", v as usize), true)
                            .tooltip(tip(l.t("单独重置该成员会话", "Reset only this member's session")))
                            .on_click(cx.listener(move |wb, _, _, cx| wb.reset_sessions(Some(v), cx)))
                            .child(icon("refresh", 12., theme::p().ICON)),
                    )
                });

            row_wrap = row_wrap.child(top_row);

            if model_open {
                row_wrap = row_wrap.child(self.render_modal_model_picker(
                    v,
                    ix,
                    cat.as_ref(),
                    &model_id,
                    show_overflow[ix],
                    cx,
                ));
            } else if effort_open {
                row_wrap = row_wrap.child(self.render_modal_effort_picker(
                    ix,
                    cat.as_ref(),
                    &model_id,
                    &effort,
                    &supported_efforts,
                    cx,
                ));
            }

            members = members.child(row_wrap);
        }

        let refreshing_models = self.is_refreshing_models();
        let members_header = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(field_label(l.t("成员、模型与会话", "Members, models & sessions")))
            .child(div().flex_1())
            .child(
                small_btn("modal-refresh-models", true)
                    .h(px(22.))
                    .tooltip(tip(l.t("刷新本地及 CLI 自动检测的模型列表", "Refresh auto-detected model catalogs")))
                    .on_click(cx.listener(|wb, _, _, cx| wb.refresh_models(None, true, cx)))
                    .child(icon("refresh", 12., theme::p().ICON))
                    .child(if refreshing_models {
                        l.t("刷新中…", "Refreshing…")
                    } else {
                        l.t("刷新模型", "Refresh models")
                    }),
            );

        let prompt_len = form.custom_prompt.read(cx).text().trim().chars().count();
        let prompt_block = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(field_label(l.t("房间补充系统提示词（可选）", "Room system instructions (optional)")))
                    .child(div().flex_1())
                    .child(
                        div()
                            .font_family(theme::p().FONT_MONO)
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(if prompt_len > 4_000 { theme::p().RED_INK } else { theme::p().FAINT }))
                            .child(format!("{prompt_len} / 4000")),
                    ),
            )
            .child(form.custom_prompt.clone())
            .child(
                div()
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().FAINT))
                    .child(l.t(
                        "附加在精简群聊协议之后。修改后对新会话生效（Claude 默认快照首轮系统提示词，压缩或重置后即刻生效）。",
                        "Appended to the lean room protocol. Mid-session edits take effect on fresh sessions (after compact/reset).",
                    )),
            );

        let collab_mode = form.collab_mode;
        let arbiter_on = Self::engine(cx).config_snapshot().arbiter.is_enabled();
        let collab_desc = match collab_mode {
            RoomCollabMode::Auto if arbiter_on => l.t(
                "由裁判看每轮内容，决定讨论还是动手、谁来做，够了就及时停。",
                "Arbiter routes each turn automatically with direct stop-loss and anti-rework.",
            ),
            RoomCollabMode::Auto => l.t(
                "裁判还没开，会按「一起讨论」进行。可在「设置 → 代理与登录」里开启。",
                "Arbiter is currently off (falls back to parallel discuss); enable it in Settings → Agents & login or override in chat.",
            ),
            RoomCollabMode::Discuss => l.t(
                "各自独立出主意，不改文件。",
                "All members brainstorm read-only in parallel with zero anchor bias.",
            ),
            RoomCollabMode::ParallelDev => l.t(
                "全员同时写代码提速（聊天框左下角可随时切换）。",
                "All members code concurrently (switchable anytime in the composer).",
            ),
            RoomCollabMode::SequentialDev => l.t(
                "逐个排队接力修改，后者可见前者最新产出。",
                "Members code turn-by-turn so later peers see earlier edits.",
            ),
        };
        let set_collab = |m: RoomCollabMode| {
            move |wb: &mut Self, _: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                if let Some(f) = wb.form_mut() {
                    f.collab_mode = m;
                }
                cx.notify();
            }
        };
        let collab_block = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(field_label(l.t("协作模式", "Collaboration mode")))
            .child(
                div().flex().child(
                    segmented()
                        .child(
                            segment("modal-collab-auto", l.t("自动安排", "Auto"), collab_mode == RoomCollabMode::Auto)
                                .on_click(cx.listener(set_collab(RoomCollabMode::Auto))),
                        )
                        .child(
                            segment("modal-collab-discuss", l.t("一起讨论", "Discuss"), collab_mode == RoomCollabMode::Discuss)
                                .on_click(cx.listener(set_collab(RoomCollabMode::Discuss))),
                        )
                        .child(
                            segment("modal-collab-parallel", l.t("同时开发", "Build in parallel"), collab_mode == RoomCollabMode::ParallelDev)
                                .on_click(cx.listener(set_collab(RoomCollabMode::ParallelDev))),
                        )
                        .child(
                            segment("modal-collab-seq", l.t("轮流接力", "Take turns"), collab_mode == RoomCollabMode::SequentialDev)
                                .on_click(cx.listener(set_collab(RoomCollabMode::SequentialDev))),
                        ),
                ),
            )
            .child(
                div()
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().FAINT))
                    .child(collab_desc),
            );

        let auto = form.auto_chat;
        let auto_block = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(12.))
            .child(
                check_box(
                    "auto-chat",
                    auto,
                    l.t(
                        "AI 在回复里 @ 别人时，让对方接着说（受 Claude 护栏保护，随时可停）",
                        "When an AI @mentions another, let it answer (with Claude relay guardrails, stoppable anytime)",
                    ),
                )
                .on_click(cx.listener(|wb, _, _, cx| {
                    if let Some(f) = wb.form_mut() {
                        f.auto_chat = !f.auto_chat;
                    }
                    cx.notify();
                })),
            );

        let trust_block = chosen.as_ref().and_then(|repo| {
            let trust_err = self.repo_trust_error.get(repo).cloned();
            let trust_busy = self.repo_trust_busy.contains(repo);
            let clear_busy = self.repo_local_clear_busy.contains(repo);
            match self.repo_trust.get(repo) {
                Some(Load::Ready(t)) => {
                    let display = repo_config_display(t);
                    if display == RepoConfigDisplay::Hidden && trust_err.is_none() {
                        return None;
                    }
                    let t = t.clone();
                    let label = match display {
                        RepoConfigDisplay::LocalOverride { .. } => l.t("仓库配置", "Repository config"),
                        RepoConfigDisplay::RepoCommands
                        | RepoConfigDisplay::RepoParseError
                        | RepoConfigDisplay::Hidden => l.t("项目配置（.parley.toml）", "Project config (.parley.toml)"),
                    };
                    let mut block = div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .w_full()
                        .min_w(px(0.))
                        .child(field_label(label));

                    match display {
                        RepoConfigDisplay::LocalOverride { repo_toml_overridden } => {
                            let repo_for_clear = repo.clone();
                            let override_path = t.local_override_path.clone();
                            let reset_btn = if clear_busy {
                                button_disabled("clear-repo-local-cfg", l.t("正在恢复…", "Resetting…")).into_any_element()
                            } else if trust_busy {
                                button_disabled("clear-repo-local-cfg", l.t("恢复仓库默认", "Reset to repo default")).into_any_element()
                            } else {
                                button_icon("clear-repo-local-cfg", "rotate-ccw", l.t("恢复仓库默认", "Reset to repo default"), BtnKind::Secondary)
                                    .on_click(cx.listener(move |wb, _, _, cx| wb.clear_repo_local_override(repo_for_clear.clone(), cx)))
                                    .into_any_element()
                            };
                            let mut override_callout = super::components::callout(
                                Tone::Success,
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(8.))
                                    .w_full()
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(theme::p().TEXT_SM))
                                            .child(l.t("当前使用本机配置（存放在 Parley 数据目录，不会改动仓库文件）", "Using local override in Parley data dir (keeps repo clean)")),
                                    )
                                    .child(reset_btn),
                            )
                            .id("repo-local-override");
                            if !override_path.is_empty() {
                                override_callout = override_callout.tooltip(tip(override_path));
                            }
                            block = block.child(override_callout);
                            if repo_toml_overridden {
                                block = block.child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.))
                                        .text_size(px(theme::p().TEXT_SM))
                                        .text_color(c(theme::p().MUTED))
                                        .child(l.t(
                                            "仓库内的 .parley.toml 当前已被本机配置覆盖；点击「恢复仓库默认」后将重新生效。",
                                            "The repo's .parley.toml is currently overridden by your local config and will take effect again after resetting to repo default.",
                                        )),
                                );
                            }
                        }
                        RepoConfigDisplay::RepoCommands => {
                            let repo_for_trust = repo.clone();
                            let mut lines = div()
                                .id("repo-trust-cmds")
                                .w_full()
                                .min_w(px(0.))
                                .overflow_x_scroll()
                                .restrict_scroll_to_axis()
                                .flex()
                                .flex_col()
                                .gap(px(3.))
                                .p(px(10.))
                                .rounded(px(theme::p().R_CARD))
                                .border_1()
                                .border_color(c(if t.trusted { theme::p().BORDER } else { theme::p().AMBER_LINE }))
                                .font_family(theme::p().FONT_MONO)
                                .text_size(px(theme::p().TEXT_SM))
                                .text_color(c(theme::p().TEXT_2));
                            if !t.test_cmd.is_empty() {
                                lines = lines.child(div().whitespace_nowrap().child(format!("test_cmd = {}", t.test_cmd)));
                            }
                            for (lock, cmd) in &t.install_cmds {
                                lines = lines.child(div().whitespace_nowrap().child(format!("install [{lock}] = {cmd}")));
                            }
                            if !t.review_extra_allowed_cmds.is_empty() {
                                lines = lines.child(div().whitespace_nowrap().child(format!(
                                    "review_extra_allowed_cmds = {}",
                                    t.review_extra_allowed_cmds.join(", ")
                                )));
                            }
                            for line in &t.gated_settings {
                                lines = lines.child(div().whitespace_nowrap().child(line.clone()));
                            }
                            let fingerprint = t.fingerprint.clone();
                            let status = if t.trusted {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .w_full()
                                    .min_w(px(0.))
                                    .text_size(px(theme::p().TEXT_SM))
                                    .text_color(c(theme::p().GREEN_INK))
                                    .child(icon("check", 12., theme::p().GREEN_INK))
                                    .child(div().flex_1().min_w(px(0.)).child(l.t("已信任这份内容。文件一改就要重新信任。", "Trusted as it is now. Any change to the file needs trusting again.")))
                                    .into_any_element()
                            } else {
                                let trust_btn = if trust_busy {
                                    button_disabled("trust-repo-cmds", l.t("正在信任…", "Trusting…")).into_any_element()
                                } else if clear_busy {
                                    button_disabled("trust-repo-cmds", l.t("信任这份配置", "Trust this config")).into_any_element()
                                } else {
                                    button_icon("trust-repo-cmds", "shield", l.t("信任这份配置", "Trust this config"), BtnKind::Secondary)
                                        .on_click(cx.listener(move |wb, _, _, cx| wb.trust_repo_commands(repo_for_trust.clone(), fingerprint.clone(), cx)))
                                        .into_any_element()
                                };
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_start()
                                    .gap(px(10.))
                                    .w_full()
                                    .min_w(px(0.))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.))
                                            .text_size(px(theme::p().TEXT_SM))
                                            .text_color(c(theme::p().AMBER_INK))
                                            .child(l.t(
                                                "还没信任：这些命令和设置都不会生效（命令在 AI 沙箱之外执行）。确认内容没问题再信任。",
                                                "Not trusted: none of this applies yet (commands run outside the agents' sandboxes). Trust it once you have checked it.",
                                            )),
                                    )
                                    .child(trust_btn)
                                    .into_any_element()
                            };
                            block = block.child(lines).child(status);
                        }
                        RepoConfigDisplay::RepoParseError => {
                            let err = t.parse_error.as_deref().unwrap_or_default();
                            block = block.child(super::components::callout(
                                Tone::Danger,
                                div().text_size(px(theme::p().TEXT_SM)).child(match l {
                                    Lang::Zh => format!("无法解析 .parley.toml（已忽略其中的配置）：{err}"),
                                    Lang::En => format!("Could not parse .parley.toml (ignored): {err}"),
                                }),
                            ));
                        }
                        RepoConfigDisplay::Hidden => {}
                    }
                    if let Some(err) = trust_err {
                        block = block.child(super::components::callout(Tone::Danger, div().text_size(px(theme::p().TEXT_SM)).child(err)));
                    }
                    Some(block)
                }
                Some(Load::Failed(e)) => Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .w_full()
                        .min_w(px(0.))
                        .child(field_label(l.t("仓库里的命令（.parley.toml）", "Repository commands (.parley.toml)")))
                        .child(super::components::callout(Tone::Danger, div().text_size(px(theme::p().TEXT_SM)).child(e.clone()))),
                ),
                _ => trust_err.map(|err| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .w_full()
                        .min_w(px(0.))
                        .child(field_label(l.t("仓库里的命令（.parley.toml）", "Repository commands (.parley.toml)")))
                        .child(super::components::callout(Tone::Danger, div().text_size(px(theme::p().TEXT_SM)).child(err)))
                }),
            }
        });

        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .px(px(22.))
            .pt(px(16.))
            .pb(px(22.))
            .child(div().flex().flex_col().gap(px(6.)).child(field_label(l.t("群名", "Name"))).child(form.title.clone()))
            .child(div().flex().flex_col().gap(px(6.)).child(field_label(l.t("工作文件夹（可选）", "Workspace folder (optional)"))).child(repo_list))
            .when(chosen.is_some(), |d| d.child(mode_block))
            .when_some(trust_block, |d, b| d.child(b))
            .child(div().flex().flex_col().gap(px(6.)).child(members_header).child(members))
            .child(prompt_block)
            .child(collab_block)
            .child(div().flex().flex_col().gap(px(8.)).child(field_label(l.t("自动互聊", "Auto-chat"))).child(auto_block));

        if editing {
            let archived = form.archived;
            let confirm = form.confirm_delete;
            let editing_id = form.editing.clone().unwrap_or_default();
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .pt(px(14.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER))
                    .child(field_label(l.t("其他", "More")))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.))
                            .child(button_icon("clear-context", "rotate-ccw", l.t("清空上下文 (/clear)", "Clear context (/clear)"), BtnKind::Secondary).on_click(cx.listener(move |wb, _, _, cx| {
                                wb.modal = None;
                                wb.pending_focus = true;
                                wb.clear_context_for_room(editing_id.clone(), None, cx);
                            })))
                            .child(button_icon("fork-room", "git-branch", l.t("带摘要开新群", "Fork with summary"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| wb.fork_editing_room(cx))))
                            .child(button_icon("reset-sessions", "refresh", l.t("重置全部会话", "Reset all"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| wb.reset_sessions(None, cx))))
                            .child(
                                button_icon("archive", "archive", if archived { l.t("恢复这个群", "Restore room") } else { l.t("归档", "Archive") }, BtnKind::Secondary)
                                    .on_click(cx.listener(move |wb, _, _, cx| wb.archive_room(!archived, cx))),
                            )
                            .child(div().flex_1())
                            .when(confirm, |d| {
                                d.child(
                                    button("delete-room-cancel", l.t("取消", "Cancel"), BtnKind::Secondary)
                                        .on_click(cx.listener(|wb, _, _, cx| {
                                            if let Some(f) = wb.form_mut() {
                                                f.confirm_delete = false;
                                            }
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                button_icon("delete-room", "trash", if confirm { l.t("确认删除", "Confirm delete") } else { l.t("删除群", "Delete room") }, if confirm { BtnKind::Confirm } else { BtnKind::Danger })
                                    .on_click(cx.listener(|wb, _, _, cx| {
                                        let go = wb.form_mut().map(|f| f.confirm_delete).unwrap_or(false);
                                        if go {
                                            wb.delete_room(cx);
                                        } else if let Some(f) = wb.form_mut() {
                                            f.confirm_delete = true;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().MUTED)).child(if confirm {
                        l.t("删除会停掉进行中的回复，清掉三家在这个群的会话、未合并分支和工作目录，聊天记录也一起删除。", "Deleting stops running replies and removes the members' sessions, unmerged branches, room workspace and the transcript.")
                    } else {
                        l.t("归档会自动释放三家底层原生会话；恢复后发送消息会自动携带摘要续聊。", "Archiving releases all native CLI sessions immediately; restoring and messaging rebuilds context via summary handoff.")
                    })),
            );
        }
        col.into_any_element()
    }

    fn render_modal_model_picker(
        &self,
        vendor: Vendor,
        ix: usize,
        cat: Option<&VendorModelCatalog>,
        selected: &str,
        show_overflow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        let default_hint = default_model_hint(cat);
        let default_label = match default_hint {
            Some(h) => match l {
                Lang::Zh => format!("默认（{h}）"),
                Lang::En => format!("Default ({h})"),
            },
            None => l.t("默认（跟随客户端配置）", "Default (CLI config)").to_string(),
        };
        let cat_clone = cat.cloned();

        let mut list = div()
            .id(("modal-model-drop", ix))
            .ml(px(24.))
            .p(px(4.))
            .max_h(px(230.))
            .overflow_y_scroll()
            .own_wheel("modal-model-drop", ix as i64)
            .rounded(px(theme::p().R_CONTROL))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .bg(c(theme::p().CARD_BG))
            .shadow_sm()
            .flex()
            .flex_col()
            .gap(px(1.))
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                if let Some(f) = wb.form_mut() {
                    if let Some(prev) = f.open_dropdown.take() {
                        f.dropdown_dismissed = Some((prev, std::time::Instant::now()));
                        cx.notify();
                    }
                }
            }));

        let is_default_sel = selected.trim().is_empty();
        let cat_for_default = cat_clone.clone();
        list = list.child(
            div()
                .id(("modal-mopt-def", ix))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(6.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(is_default_sel, |d| d.bg(c(theme::p().SELECTED)))
                .when(!is_default_sel, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    if let Some(f) = wb.form_mut() {
                        f.member_models[ix].clear();
                        f.custom_model_mode[ix] = false;
                        f.member_efforts[ix] = sanitize_effort_for_model(
                            cat_for_default.as_ref(),
                            "",
                            &f.member_efforts[ix],
                            false,
                        );
                        f.open_dropdown = None;
                    }
                    cx.notify();
                }))
                .child(div().w(px(14.)).flex().justify_center().when(is_default_sel, |d| d.child(icon("check", 12., theme::p().INK))))
                .child(div().flex_1().min_w(px(0.)).truncate().text_size(px(theme::p().TEXT_SM)).font_weight(if is_default_sel { FontWeight::MEDIUM } else { FontWeight::NORMAL }).child(default_label)),
        );

        let (primary, overflow): (Vec<&VendorModelOption>, Vec<&VendorModelOption>) = match cat {
            Some(c) => (
                c.models.iter().filter(|m| !m.overflow).collect(),
                c.models.iter().filter(|m| m.overflow).collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };

        let render_opt = |opt: &VendorModelOption, oix: usize, prefix: &'static str, cx: &mut Context<Self>| {
            let active = !selected.trim().is_empty() && opt.id.eq_ignore_ascii_case(selected);
            let opt_id = opt.id.clone();
            let cat_pick = cat_clone.clone();
            let sub = opt
                .resolved_id
                .as_deref()
                .filter(|r| !r.eq_ignore_ascii_case(&opt.id))
                .map(|r| r.to_string())
                .unwrap_or_else(|| opt.id.clone());
            let quota = (vendor == Vendor::Agy)
                .then(|| self.agy_model_quota_pct(opt))
                .flatten()
                .map(|p| format!("{p:.0}%"));
            div()
                .id((prefix, ix * 1000 + oix))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(8.))
                .py(px(5.))
                .rounded(px(4.))
                .cursor_pointer()
                .when(active, |d| d.bg(c(theme::p().SELECTED)))
                .when(!active, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                .on_click(cx.listener(move |wb, _, _, cx| {
                    if let Some(f) = wb.form_mut() {
                        f.member_models[ix] = opt_id.clone();
                        f.custom_model_mode[ix] = false;
                        f.member_efforts[ix] = sanitize_effort_for_model(
                            cat_pick.as_ref(),
                            &opt_id,
                            &f.member_efforts[ix],
                            false,
                        );
                        f.open_dropdown = None;
                    }
                    cx.notify();
                }))
                .child(div().w(px(14.)).flex().justify_center().when(active, |d| d.child(icon("check", 12., theme::p().INK))))
                .child(
                    div()
                        .flex_none()
                        .max_w(px(210.))
                        .truncate()
                        .text_size(px(theme::p().TEXT_SM))
                        .font_weight(if active { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                        .child(opt.label.clone()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .font_family(theme::p().FONT_MONO)
                        .text_size(px(theme::p().TEXT_XS))
                        .text_color(c(theme::p().FAINT))
                        .child(sub),
                )
                .when_some(quota, |d, q| {
                    d.child(
                        div()
                            .flex_none()
                            .font_family(theme::p().FONT_MONO)
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().MUTED))
                            .child(q),
                    )
                })
        };

        for (oix, opt) in primary.iter().enumerate() {
            list = list.child(render_opt(opt, oix, "modal-mopt-p", cx));
        }

        if !overflow.is_empty() {
            let n = overflow.len();
            list = list.child(
                div()
                    .id(("modal-mopt-more", ix))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .mt(px(3.))
                    .pt(px(5.))
                    .px(px(8.))
                    .pb(px(4.))
                    .border_t_1()
                    .border_color(c(theme::p().BORDER_SOFT))
                    .cursor_pointer()
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(theme::p().MUTED))
                    .hover(|s| s.text_color(c(theme::p().TEXT)))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        if let Some(f) = wb.form_mut() {
                            f.show_overflow[ix] = !f.show_overflow[ix];
                        }
                        cx.notify();
                    }))
                    .child(icon(if show_overflow { "chevron-down" } else { "chevron-right" }, 11., theme::p().FAINT))
                    .child(match l {
                        Lang::Zh => format!("更多模型（{n}）"),
                        Lang::En => format!("More models ({n})"),
                    }),
            );
            if show_overflow {
                for (oix, opt) in overflow.iter().enumerate() {
                    list = list.child(render_opt(opt, oix, "modal-mopt-o", cx));
                }
            }
        }

        let current_model = selected.to_string();
        list = list.child(
            div()
                .id(("modal-mopt-custom", ix))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(8.))
                .mt(px(3.))
                .pt(px(5.))
                .px(px(8.))
                .py(px(5.))
                .border_t_1()
                .border_color(c(theme::p().BORDER_SOFT))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(theme::p().MUTED))
                .hover(|s| s.bg(c(theme::p().HOVER)).text_color(c(theme::p().TEXT)))
                .on_click(cx.listener(move |wb, _, window, cx| {
                    let fh = if let Some(f) = wb.form_mut() {
                        f.custom_model_mode[ix] = true;
                        f.open_dropdown = None;
                        let input = f.custom_model_inputs[ix].clone();
                        if !current_model.is_empty() && input.read(cx).text().trim().is_empty() {
                            input.update(cx, |t, cx| t.set_text(current_model.clone(), cx));
                        }
                        Some(input.focus_handle(cx))
                    } else {
                        None
                    };
                    if let Some(fh) = fh {
                        window.focus(&fh, cx);
                    }
                    cx.notify();
                }))
                .child(div().w(px(14.)).flex().justify_center().child(icon("pencil", 12., theme::p().ICON)))
                .child(l.t("自定义模型 ID…", "Custom model ID…")),
        );

        list.into_any_element()
    }

    fn render_modal_effort_picker(
        &self,
        ix: usize,
        cat: Option<&VendorModelCatalog>,
        model_id: &str,
        selected_effort: &str,
        supported: &[String],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        let def_hint = default_effort_hint(cat, model_id);
        let def_label = match def_hint {
            Some(h) => match l {
                Lang::Zh => format!("默认（{h}）"),
                Lang::En => format!("Default ({h})"),
            },
            None => l.t("默认强度", "Default effort").to_string(),
        };
        let mut row = div()
            .id(("modal-effort-drop", ix))
            .ml(px(24.))
            .p(px(6.))
            .rounded(px(theme::p().R_CONTROL))
            .border_1()
            .border_color(c(theme::p().BORDER_CONTROL))
            .bg(c(theme::p().CARD_BG))
            .shadow_sm()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .on_mouse_down_out(cx.listener(|wb, _, _, cx| {
                if let Some(f) = wb.form_mut() {
                    if let Some(prev) = f.open_dropdown.take() {
                        f.dropdown_dismissed = Some((prev, std::time::Instant::now()));
                        cx.notify();
                    }
                }
            }));

        let is_def = selected_effort.trim().is_empty();
        row = row.child(
            segment(("modal-eff-def", ix), def_label, is_def).on_click(cx.listener(move |wb, _, _, cx| {
                if let Some(f) = wb.form_mut() {
                    f.member_efforts[ix].clear();
                    f.open_dropdown = None;
                }
                cx.notify();
            })),
        );
        for (eix, eff) in supported.iter().enumerate() {
            let on = eff.eq_ignore_ascii_case(selected_effort.trim());
            let val = eff.clone();
            row = row.child(
                segment(("modal-eff-opt", ix * 32 + eix), eff.clone(), on).on_click(cx.listener(move |wb, _, _, cx| {
                    if let Some(f) = wb.form_mut() {
                        f.member_efforts[ix] = val.clone();
                        f.open_dropdown = None;
                    }
                    cx.notify();
                })),
            );
        }
        row.into_any_element()
    }

    fn room_form_footer(&mut self, editing: bool, cx: &mut Context<Self>) -> AnyElement {
        let l = self.lang;
        let saving = self.form_mut().map(|f| f.saving).unwrap_or(false);
        div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(div().text_size(px(theme::p().TEXT_SM)).text_color(c(theme::p().FAINT)).child(if editing { "" } else { l.t("Enter 创建", "Enter to create") }))
            .child(if saving {
                button_disabled("form-cancel", l.t("取消", "Cancel"))
            } else {
                button("form-cancel", l.t("取消", "Cancel"), BtnKind::Secondary).on_click(cx.listener(|wb, _, _, cx| {
                    wb.try_close_modal(cx);
                }))
            })
            .child(if saving {
                button_disabled("form-save", l.t("正在保存…", "Saving…"))
            } else {
                button("form-save", if editing { l.t("保存", "Save") } else { l.t("创建", "Create") }, BtnKind::Primary)
                    .on_click(cx.listener(|wb, _, _, cx| wb.save_room_form(cx)))
            })
            .into_any_element()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoConfigDisplay {
    Hidden,
    LocalOverride { repo_toml_overridden: bool },
    RepoCommands,
    RepoParseError,
}

fn repo_config_display(t: &parley_core::config::RepoConfigTrust) -> RepoConfigDisplay {
    if t.has_local_override {
        RepoConfigDisplay::LocalOverride {
            repo_toml_overridden: t.exists,
        }
    } else if t.has_commands || !t.gated_settings.is_empty() {
        RepoConfigDisplay::RepoCommands
    } else if t.parse_error.is_some() {
        RepoConfigDisplay::RepoParseError
    } else {
        RepoConfigDisplay::Hidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parley_core::config::RepoConfigTrust;
    use std::collections::BTreeMap;

    #[test]
    fn model_effort_helpers_roundtrip_and_sanitize() {
        let mut variants = BTreeMap::new();
        variants.insert("low".into(), "gemini-4-neon-low".into());
        variants.insert("xhigh".into(), "gemini-4-neon-xhigh".into());
        let cat = VendorModelCatalog {
            vendor: Vendor::Agy,
            source: CatalogSource::LiveCli,
            fetched_at: String::new(),
            default_model: "gemini-4-neon-high".into(),
            default_effort: "high".into(),
            models: vec![
                VendorModelOption {
                    id: "gemini-4-neon-high".into(),
                    label: "Gemini 4 Neon".into(),
                    resolved_id: None,
                    description: String::new(),
                    efforts: vec!["low".into(), "xhigh".into()],
                    default_effort: Some("low".into()),
                    is_default: true,
                    overflow: false,
                    effort_model_ids: variants,
                    context_window: None,
                },
                VendorModelOption {
                    id: "fast-no-effort".into(),
                    label: "Fast".into(),
                    resolved_id: None,
                    description: String::new(),
                    efforts: vec![],
                    default_effort: None,
                    is_default: false,
                    overflow: true,
                    effort_model_ids: BTreeMap::new(),
                    context_window: None,
                },
            ],
            error: String::new(),
        };

        assert_eq!(
            resolve_member_model_effort(Some(&cat), "gemini-4-neon-high", "xhigh", false, ""),
            ("gemini-4-neon-xhigh".into(), String::new())
        );
        assert_eq!(
            sanitize_effort_for_model(Some(&cat), "fast-no-effort", "xhigh", false),
            ""
        );
        assert_eq!(
            model_button_label(Some(&cat), "", Lang::Zh),
            "默认 · Gemini 4 Neon"
        );
        assert_eq!(
            resolve_member_model_effort(Some(&cat), "", "high", true, "my-custom-id"),
            ("my-custom-id".into(), "high".into())
        );
        // Agy default model (`""`) + explicit effort folds through `effort_model_ids`!
        assert_eq!(
            resolve_member_model_effort(Some(&cat), "", "xhigh", false, ""),
            ("gemini-4-neon-xhigh".into(), String::new())
        );
        // Default model + empty effort stays `("", "")` to respect CLI default.
        assert_eq!(
            resolve_member_model_effort(Some(&cat), "", "", false, ""),
            (String::new(), String::new())
        );
        // `default_effort_hint` reads the default model option's `default_effort` when `model_id == ""`.
        assert_eq!(default_effort_hint(Some(&cat), ""), Some("low".into()));
        assert_eq!(
            effort_button_label(Some(&cat), "", "", Lang::En),
            "default · low"
        );
        assert_eq!(
            effort_button_label(Some(&cat), "", "", Lang::Zh),
            "默认 · low"
        );
    }

    #[test]
    fn local_override_supersedes_untrusted_and_invalid_repo_toml() {
        let untrusted_with_override = RepoConfigTrust {
            exists: true,
            has_commands: true,
            trusted: false,
            has_local_override: true,
            ..Default::default()
        };
        assert_eq!(
            repo_config_display(&untrusted_with_override),
            RepoConfigDisplay::LocalOverride {
                repo_toml_overridden: true
            }
        );

        let invalid_toml_with_override = RepoConfigTrust {
            exists: true,
            parse_error: Some("bad toml".into()),
            has_local_override: true,
            ..Default::default()
        };
        assert_eq!(
            repo_config_display(&invalid_toml_with_override),
            RepoConfigDisplay::LocalOverride {
                repo_toml_overridden: true
            }
        );

        let override_without_repo_toml = RepoConfigTrust {
            exists: false,
            has_local_override: true,
            ..Default::default()
        };
        assert_eq!(
            repo_config_display(&override_without_repo_toml),
            RepoConfigDisplay::LocalOverride {
                repo_toml_overridden: false
            }
        );
    }

    #[test]
    fn repo_toml_modes_apply_when_no_local_override() {
        let cmds = RepoConfigTrust {
            exists: true,
            has_commands: true,
            trusted: false,
            has_local_override: false,
            ..Default::default()
        };
        assert_eq!(repo_config_display(&cmds), RepoConfigDisplay::RepoCommands);

        // A file that only raises a limit needs the same trust button.
        let limits = RepoConfigTrust {
            exists: true,
            gated_settings: vec!["max_file_size_mb = 100.0".into()],
            ..Default::default()
        };
        assert_eq!(repo_config_display(&limits), RepoConfigDisplay::RepoCommands);

        let parse_err = RepoConfigTrust {
            exists: true,
            parse_error: Some("syntax error".into()),
            has_local_override: false,
            ..Default::default()
        };
        assert_eq!(repo_config_display(&parse_err), RepoConfigDisplay::RepoParseError);

        let clean = RepoConfigTrust::default();
        assert_eq!(repo_config_display(&clean), RepoConfigDisplay::Hidden);
    }
}
