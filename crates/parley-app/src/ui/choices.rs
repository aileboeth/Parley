//! Interactive multi-agent choice cards (`parley-choices` fenced JSON blocks):
//! - Extracts fenced ```parley-choices blocks out of Markdown prose so raw JSON never appears in
//!   the timeline (and hides partial JSON under a calm "preparing options…" pill while streaming).
//! - Renders crisp single-select (radio) and multi-select (checkbox) interactive cards inline.
//! - Coordinates multiple agents emitting choice cards in the same round: selections accumulate
//!   locally without premature firing, and a unified bar above the composer lets the user submit
//!   every agent's choices together in ONE structured message (preserving any extra composer notes).

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use parley_core::{RoomMessageStatus, RoomSender, SendRoomMessageRequest, Vendor};
use serde_json::Value;

use super::chat::{small_btn, small_btn_disabled, small_solid};
use super::components::{brand, icon, live_dot, tip};
use super::format;
use super::i18n::Lang;
use super::theme::{self, c};
use super::Workbench;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceOption {
    pub label: String,
    pub desc: String,
    pub recommended: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceQuestion {
    pub id: String,
    pub question: String,
    pub multi: bool,
    pub options: Vec<ChoiceOption>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChoiceCardOwner {
    Vendor(Vendor),
    Arbiter,
}

impl ChoiceCardOwner {
    fn display_name(self, l: Lang) -> &'static str {
        match self {
            ChoiceCardOwner::Vendor(v) => format::member_name(v),
            ChoiceCardOwner::Arbiter => l.t("裁判", "Arbiter"),
        }
    }

    fn vendor(self) -> Option<Vendor> {
        match self {
            ChoiceCardOwner::Vendor(v) => Some(v),
            ChoiceCardOwner::Arbiter => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedChoiceBlock {
    pub questions: Vec<ChoiceQuestion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceExtract {
    /// Complete parsed choice card ready for interaction.
    Ready(ParsedChoiceBlock),
    /// An unclosed `parley-choices` fence is currently streaming.
    Streaming,
}

fn detect_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&ch| ch == first).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed[count..];
    if first == '`' && rest.contains('`') {
        return None;
    }
    Some((first, count, rest.trim()))
}

fn is_fence_close(trimmed: &str, ch: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn parse_option_value(v: &Value) -> Option<ChoiceOption> {
    let (raw_label, desc, explicit_rec) = match v {
        Value::String(s) => (s.trim().to_string(), String::new(), false),
        Value::Object(map) => {
            let label = map
                .get("label")
                .or_else(|| map.get("title"))
                .or_else(|| map.get("text"))
                .or_else(|| map.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let desc = map
                .get("desc")
                .or_else(|| map.get("description"))
                .or_else(|| map.get("detail"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string();
            let rec = map
                .get("recommended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (label, desc, rec)
        }
        _ => return None,
    };
    if raw_label.is_empty() {
        return None;
    }
    let low = raw_label.to_ascii_lowercase();
    let inferred_rec = raw_label.contains("（推荐）")
        || raw_label.contains("(推荐)")
        || low.contains("(recommended)");
    let recommended = explicit_rec || inferred_rec;
    let clean_label = raw_label
        .replace("（推荐）", "")
        .replace("(推荐)", "")
        .replace("(Recommended)", "")
        .replace("(recommended)", "")
        .trim()
        .to_string();
    let label = if clean_label.is_empty() {
        raw_label
    } else {
        clean_label
    };
    Some(ChoiceOption {
        label,
        desc,
        recommended,
    })
}

fn parse_choice_json(raw: &str) -> Option<ParsedChoiceBlock> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let q_arr = match &val {
        Value::Object(map) => map.get("questions")?.as_array()?,
        Value::Array(arr) => arr,
        _ => return None,
    };
    let mut questions = Vec::new();
    for (idx, qv) in q_arr.iter().enumerate() {
        let Some(obj) = qv.as_object() else { continue };
        let question = obj
            .get("question")
            .or_else(|| obj.get("title"))
            .or_else(|| obj.get("prompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if question.is_empty() {
            continue;
        }
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("q{}", idx + 1));
        let multi = obj
            .get("multi")
            .or_else(|| obj.get("is_multi_select"))
            .or_else(|| obj.get("multi_select"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let options: Vec<ChoiceOption> = obj
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(parse_option_value).collect())
            .unwrap_or_default();
        if options.is_empty() {
            continue;
        }
        questions.push(ChoiceQuestion {
            id,
            question,
            multi,
            options,
        });
    }
    if questions.is_empty() {
        None
    } else {
        Some(ParsedChoiceBlock { questions })
    }
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(n.len())
        .any(|w| w.eq_ignore_ascii_case(n))
}

/// Split out a fenced ```parley-choices JSON block from Markdown prose.
/// If multiple blocks exist in one message, their questions are merged into a single card.
/// When `is_active` is true and an unclosed `parley-choices` fence is still streaming, hides the
/// raw JSON and returns `ChoiceExtract::Streaming`; when `is_active` is false (finished/cancelled/
/// truncated message), preserves the raw unclosed block in prose instead of showing a permanent
/// "preparing options…" placeholder.
pub fn extract_choices_from_markdown(md: &str, is_active: bool) -> (String, Option<ChoiceExtract>) {
    if !contains_ascii_ignore_case(md, "parley-choices") {
        return (md.to_string(), None);
    }
    let mut prose = String::with_capacity(md.len());
    let mut merged_questions: Vec<ChoiceQuestion> = Vec::new();
    let mut streaming_open = false;

    let mut in_any_fence = false;
    let mut in_choices_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut choice_buf = String::new();
    let mut choice_raw_block = String::new();

    for line in md.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let trimmed = content.trim();

        if in_choices_fence {
            choice_raw_block.push_str(line);
            if is_fence_close(trimmed, fence_char, fence_len) {
                if let Some(parsed) = parse_choice_json(&choice_buf) {
                    merged_questions.extend(parsed.questions);
                } else {
                    // Malformed JSON: preserve original text so nothing is lost.
                    prose.push_str(&choice_raw_block);
                }
                in_choices_fence = false;
                in_any_fence = false;
                choice_buf.clear();
                choice_raw_block.clear();
            } else {
                choice_buf.push_str(line);
            }
            continue;
        }

        if in_any_fence {
            prose.push_str(line);
            if is_fence_close(trimmed, fence_char, fence_len) {
                in_any_fence = false;
            }
            continue;
        }

        if let Some((ch, len, info)) = detect_fence_open(trimmed) {
            let lang = info.split_whitespace().next().unwrap_or("");
            if lang.eq_ignore_ascii_case("parley-choices") {
                in_any_fence = true;
                in_choices_fence = true;
                fence_char = ch;
                fence_len = len;
                choice_buf.clear();
                choice_raw_block.clear();
                choice_raw_block.push_str(line);
                continue;
            } else {
                in_any_fence = true;
                fence_char = ch;
                fence_len = len;
                prose.push_str(line);
                continue;
            }
        }

        prose.push_str(line);
    }

    if in_choices_fence {
        if is_active {
            streaming_open = true;
        } else {
            // Finished/truncated message with unclosed fence: keep raw markdown visible instead of
            // locking the bubble onto an eternal "preparing options…" spinner.
            prose.push_str(&choice_raw_block);
        }
    }

    let extract = if streaming_open {
        Some(ChoiceExtract::Streaming)
    } else if !merged_questions.is_empty() {
        Some(ChoiceExtract::Ready(ParsedChoiceBlock {
            questions: merged_questions,
        }))
    } else {
        None
    };

    (prose.trim_end().to_string(), extract)
}

impl Workbench {
    /// Committed order key `(display_seq.unwrap_or(msg_id), msg_id)` of the latest committed
    /// user message in the active room (choice cards at or before this key are superseded).
    pub(crate) fn latest_user_order_key(&self) -> (i64, i64) {
        self.room
            .as_ref()
            .and_then(|rv| {
                rv.msgs
                    .iter()
                    .rev()
                    .find(|m| m.rec.sender == RoomSender::User)
                    .map(|m| super::committed_order_key(&m.rec))
            })
            .unwrap_or((0, 0))
    }

    /// Members in the active room that still have a `Streaming` or `Queued` message.
    /// Scans both `active_runs` and `msgs` (streaming first, preserving live run order rather than
    /// hardcoded `Vendor::ALL`); if a vendor has both `Streaming` and `Queued`, `Streaming` wins.
    pub(crate) fn active_room_members_status(
        &self,
        exclude_vendor: Option<Vendor>,
    ) -> Vec<(Vendor, RoomMessageStatus)> {
        let Some(rv) = self.room.as_ref() else {
            return Vec::new();
        };
        let mut streaming: Vec<Vendor> = Vec::new();
        let mut queued: Vec<Vendor> = Vec::new();
        for m in rv.active_runs.iter().chain(rv.msgs.iter()) {
            let Some(v) = m.vendor() else {
                continue;
            };
            if exclude_vendor == Some(v) {
                continue;
            }
            match m.rec.status {
                RoomMessageStatus::Streaming => {
                    if !streaming.contains(&v) {
                        streaming.push(v);
                    }
                    queued.retain(|q| *q != v);
                }
                RoomMessageStatus::Queued => {
                    if !streaming.contains(&v) && !queued.contains(&v) {
                        queued.push(v);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::with_capacity(streaming.len() + queued.len());
        for v in streaming {
            out.push((v, RoomMessageStatus::Streaming));
        }
        for v in queued {
            out.push((v, RoomMessageStatus::Queued));
        }
        out
    }

    /// Pending unanswered choice cards in the latest round of the active room.
    pub(crate) fn pending_choice_cards(&self) -> Vec<(i64, ChoiceCardOwner, ParsedChoiceBlock)> {
        let Some(rv) = self.room.as_ref() else {
            return Vec::new();
        };
        if rv.room.archived || rv.has_newer {
            return Vec::new();
        }
        let latest_user_key = self.latest_user_order_key();
        let mut out = Vec::new();
        for m in &rv.msgs {
            let id = m.rec.msg_id;
            let key = super::committed_order_key(&m.rec);
            if is_choice_card_superseded(rv.has_newer, key, latest_user_key, false)
                || m.rec.status != parley_core::RoomMessageStatus::Done
                || self.choice_submitted.contains(&id)
                || self.choice_dismissed.contains(&id)
            {
                continue;
            }
            let owner = if let Some(v) = m.vendor() {
                ChoiceCardOwner::Vendor(v)
            } else if m.is_arbiter_decision() {
                ChoiceCardOwner::Arbiter
            } else {
                continue;
            };
            if let Some(ext) = m.choices() {
                if let ChoiceExtract::Ready(block) = ext.as_ref() {
                    out.push((id, owner, block.clone()));
                }
            }
        }
        out
    }

    pub(crate) fn toggle_choice_option(
        &mut self,
        msg_id: i64,
        q_ix: usize,
        opt_ix: usize,
        multi: bool,
        cx: &mut Context<Self>,
    ) {
        let entry = self.choice_selections.entry((msg_id, q_ix)).or_default();
        if multi {
            if let Some(pos) = entry.iter().position(|&x| x == opt_ix) {
                entry.remove(pos);
            } else {
                entry.push(opt_ix);
                entry.sort_unstable();
            }
        } else if entry.as_slice() == [opt_ix] {
            entry.clear();
        } else {
            entry.clear();
            entry.push(opt_ix);
        }
        self.remeasure_msg(msg_id);
        cx.notify();
    }

    /// Count `(answered_questions, total_questions)` for a choice card.
    pub(crate) fn choice_card_progress(&self, msg_id: i64, block: &ParsedChoiceBlock) -> (usize, usize) {
        let answered = block
            .questions
            .iter()
            .enumerate()
            .filter(|(qix, _)| {
                self.choice_selections
                    .get(&(msg_id, *qix))
                    .map(|v| !v.is_empty())
                    .unwrap_or(false)
            })
            .count();
        (answered, block.questions.len())
    }

    /// Submit one or more pending choice cards as a single coordinated user message.
    /// Automatically appends any extra text currently typed in the composer.
    pub(crate) fn submit_choice_cards(&mut self, card_msg_ids: Vec<i64>, cx: &mut Context<Self>) {
        let l = self.lang;
        let Some(rv) = self.room.as_ref() else { return };
        if rv.room.archived {
            return;
        }
        let room_id = rv.room.room_id.clone();
        let collab_mode = rv.room.collab_mode;
        let jumped_old = rv.has_newer;
        let pending = self.pending_choice_cards();
        let chosen_cards: Vec<(i64, ChoiceCardOwner, ParsedChoiceBlock)> = pending
            .into_iter()
            .filter(|(id, _, _)| card_msg_ids.contains(id))
            .collect();
        if chosen_cards.is_empty() {
            return;
        }

        let multi_agent = chosen_cards.len() > 1;
        let mut sections: Vec<String> = Vec::new();
        let mut total_picked = 0usize;

        for (mid, owner, block) in &chosen_cards {
            let mut lines: Vec<String> = Vec::new();
            for (qix, q) in block.questions.iter().enumerate() {
                let picked_idxs = self
                    .choice_selections
                    .get(&(*mid, qix))
                    .cloned()
                    .unwrap_or_default();
                if picked_idxs.is_empty() {
                    continue;
                }
                let labels: Vec<&str> = picked_idxs
                    .iter()
                    .filter_map(|&ix| q.options.get(ix).map(|o| o.label.as_str()))
                    .collect();
                if labels.is_empty() {
                    continue;
                }
                total_picked += 1;
                let joined = labels.join(if l == Lang::Zh { "、" } else { ", " });
                lines.push(format!("{}. {}：{}", qix + 1, q.question, joined));
            }
            if !lines.is_empty() {
                if multi_agent || *owner == ChoiceCardOwner::Arbiter {
                    sections.push(format!("【{}】\n{}", owner.display_name(l), lines.join("\n")));
                } else {
                    sections.push(lines.join("\n"));
                }
            }
        }

        if total_picked == 0 {
            return;
        }

        let editing_old_msg = self
            .pending_edit
            .as_ref()
            .is_some_and(|pe| pe.room_id == room_id);
        let extra_note = if editing_old_msg {
            String::new()
        } else {
            self.composer.read(cx).text().trim().to_string()
        };
        let header = l.t("我已确认以下选项：", "Selected options:");
        let mut final_text = format!("{header}\n\n{}", sections.join("\n\n"));
        if !extra_note.is_empty() {
            final_text.push_str(&format!(
                "\n\n{}：{extra_note}",
                l.t("补充说明", "Additional notes")
            ));
        }

        // Mark all submitted cards cleanly and remeasure them so they collapse to confirmed state.
        let submitted_ids: Vec<i64> = chosen_cards.iter().map(|(mid, _, _)| *mid).collect();
        for mid in &submitted_ids {
            self.choice_submitted.insert(*mid);
            self.remeasure_msg(*mid);
        }

        if !jumped_old {
            if let Some(rv_mut) = self.room.as_mut() {
                rv_mut.follow_tail();
            }
        }
        if !extra_note.is_empty() {
            self.composer.update(cx, |t, cx| t.set_text("", cx));
        }
        let req = SendRoomMessageRequest {
            room_id,
            text: final_text,
            targets: Vec::new(),
            allow_write: collab_mode.allows_write(),
            reply_to_msg_id: None,
            files: Vec::new(),
            images: Vec::new(),
            timeout_sec: None,
            collab_mode: Some(collab_mode),
        };
        let restore = super::SendRestore {
            text: extra_note,
            allow_write: collab_mode.allows_write(),
            attach_files: Vec::new(),
            staged_images: Vec::new(),
            choice_msg_ids: submitted_ids,
        };
        self.dispatch(req, Some(restore), cx);
        cx.notify();
    }

    pub(crate) fn dismiss_choice_cards(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        for id in ids {
            self.choice_dismissed.insert(id);
            self.remeasure_msg(id);
        }
        cx.notify();
    }

    /// Render the interactive choice card embedded inside an AI or arbiter message.
    pub(crate) fn render_choice_card(
        &self,
        msg_id: i64,
        owner: ChoiceCardOwner,
        extract: &ChoiceExtract,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let l = self.lang;
        match extract {
            ChoiceExtract::Streaming => div()
                .mt(px(8.))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(theme::p().R_CARD))
                .bg(c(theme::p().SUBTLE))
                .border_1()
                .border_color(c(theme::p().BORDER))
                .flex()
                .items_center()
                .gap(px(6.))
                .text_size(px(theme::p().TEXT_SM))
                .text_color(c(theme::p().MUTED))
                .child(live_dot())
                .child(icon("list", 13., theme::p().BLUE_INK))
                .child(l.t("正在整理交互选项…", "Preparing interactive options…"))
                .into_any_element(),
            ChoiceExtract::Ready(block) => {
                let latest_user_key = self.latest_user_order_key();
                let (archived, has_newer, msg_order_key) = self
                    .room
                    .as_ref()
                    .map(|r| {
                        let key = r
                            .find_msg(msg_id)
                            .map(|m| super::committed_order_key(&m.rec))
                            .unwrap_or((msg_id, msg_id));
                        (r.room.archived, r.has_newer, key)
                    })
                    .unwrap_or((false, false, (msg_id, msg_id)));
                let submitted = self.choice_submitted.contains(&msg_id);
                let dismissed = self.choice_dismissed.contains(&msg_id);
                let superseded = is_choice_card_superseded(has_newer, msg_order_key, latest_user_key, submitted);
                let interactive = !archived && !submitted && !dismissed && !superseded;

                let (answered, total) = self.choice_card_progress(msg_id, block);
                let pending_count = self.pending_choice_cards().len();

                let status_badge: Option<(SharedString, u32, u32)> = if submitted {
                    Some((l.t("已提交选择", "Submitted").into(), theme::p().GREEN_TINT, theme::p().GREEN_INK))
                } else if dismissed {
                    Some((l.t("已忽略", "Dismissed").into(), theme::p().SEGMENT_BG, theme::p().MUTED))
                } else if superseded {
                    Some((l.t("已有后续回复", "Answered").into(), theme::p().SEGMENT_BG, theme::p().MUTED))
                } else {
                    Some((
                        match l {
                            Lang::Zh => format!("待确认 · {answered}/{total}"),
                            Lang::En => format!("Pending · {answered}/{total}"),
                        }
                        .into(),
                        theme::p().BLUE_TINT,
                        theme::p().BLUE_INK,
                    ))
                };

                let mut card = div()
                    .mt(px(10.))
                    .rounded(px(theme::p().R_CARD))
                    .bg(c(if interactive { theme::p().BG } else { theme::p().SUBTLE }))
                    .border_1()
                    .border_color(c(if interactive {
                        theme::p().FOCUS_BORDER
                    } else {
                        theme::p().BORDER
                    }))
                    .overflow_hidden()
                    .child(
                        div()
                            .px(px(12.))
                            .py(px(8.))
                            .bg(c(theme::p().SUBTLE))
                            .border_b_1()
                            .border_color(c(theme::p().BORDER_SOFT))
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .child(match owner {
                                ChoiceCardOwner::Vendor(v) => brand(v, 14.).into_any_element(),
                                ChoiceCardOwner::Arbiter => icon("brain", 14., theme::p().BLUE_INK).into_any_element(),
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(theme::p().TEXT_SM))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c(theme::p().TEXT))
                                    .child(match l {
                                        Lang::Zh => format!("{} 的决策选项", owner.display_name(l)),
                                        Lang::En => format!("{}'s options", owner.display_name(l)),
                                    }),
                            )
                            .when_some(status_badge, |d, (txt, bg, fg)| {
                                d.child(
                                    div()
                                        .px(px(6.))
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .bg(c(bg))
                                        .text_size(px(11.))
                                        .text_color(c(fg))
                                        .child(txt),
                                )
                            }),
                    );

                let mut body = div().p(px(12.)).flex().flex_col().gap(px(12.));
                for (qix, q) in block.questions.iter().enumerate() {
                    let selected_list = self
                        .choice_selections
                        .get(&(msg_id, qix))
                        .cloned()
                        .unwrap_or_default();
                    let mut q_box = div().flex().flex_col().gap(px(6.)).child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(6.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .text_size(px(theme::p().TEXT_MD))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c(theme::p().TEXT))
                                    .child(format!("{}. {}", qix + 1, q.question)),
                            )
                            .when(q.multi, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .mt(px(2.))
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(c(theme::p().SEGMENT_BG))
                                        .text_size(px(11.))
                                        .text_color(c(theme::p().MUTED))
                                        .child(l.t("多选", "Multi")),
                                )
                            }),
                    );

                    for (oix, opt) in q.options.iter().enumerate() {
                        let picked = selected_list.contains(&oix);
                        let multi = q.multi;
                        let indicator = if multi {
                            div()
                                .size(px(14.))
                                .flex_none()
                                .rounded(px(3.5))
                                .border_1()
                                .border_color(c(if picked { theme::p().BLUE } else { theme::p().BORDER_CONTROL }))
                                .when(picked, |d| {
                                    d.bg(c(theme::p().BLUE))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon("check", 10., theme::p().ON_INK))
                                })
                        } else {
                            div()
                                .size(px(14.))
                                .flex_none()
                                .rounded_full()
                                .border_1()
                                .border_color(c(if picked { theme::p().BLUE } else { theme::p().BORDER_CONTROL }))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(picked, |d| {
                                    d.child(div().size(px(7.)).rounded_full().bg(c(theme::p().BLUE)))
                                })
                        };

                        let mut opt_row = div()
                            .id(SharedString::from(format!("choice-{msg_id}-{qix}-{oix}")))
                            .flex()
                            .items_start()
                            .gap(px(8.))
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(theme::p().R_CONTROL))
                            .border_1()
                            .border_color(c(if picked {
                                theme::p().FOCUS_BORDER
                            } else {
                                theme::p().BORDER_SOFT
                            }))
                            .bg(c(if picked {
                                theme::p().BLUE_TINT
                            } else {
                                theme::p().BG
                            }))
                            .when(interactive, |d| {
                                d.cursor_pointer()
                                    .when(!picked, |d| d.hover(|s| s.bg(c(theme::p().HOVER))))
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        wb.toggle_choice_option(msg_id, qix, oix, multi, cx);
                                    }))
                            })
                            .child(div().pt(px(2.)).child(indicator))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap(px(6.))
                                            .child(
                                                div()
                                                    .text_size(px(theme::p().TEXT_SM))
                                                    .font_weight(if picked {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(c(theme::p().TEXT))
                                                    .child(opt.label.clone()),
                                            )
                                            .when(opt.recommended, |d| {
                                                d.child(
                                                    div()
                                                        .px(px(5.))
                                                        .py(px(1.))
                                                        .rounded(px(4.))
                                                        .bg(c(theme::p().GREEN_TINT))
                                                        .text_size(px(10.5))
                                                        .text_color(c(theme::p().GREEN_INK))
                                                        .child(l.t("推荐", "Recommended")),
                                                )
                                            }),
                                    )
                                    .when(!opt.desc.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .text_size(px(theme::p().TEXT_XS))
                                                .text_color(c(theme::p().MUTED))
                                                .child(opt.desc.clone()),
                                        )
                                    }),
                            );
                        if !interactive && !picked {
                            opt_row = opt_row.opacity(0.65);
                        }
                        q_box = q_box.child(opt_row);
                    }
                    body = body.child(q_box);
                }

                card = card.child(body);

                if interactive {
                    let active_others = self.active_room_members_status(owner.vendor());
                    if let Some(notice) = format_active_peers_choice_notice(&active_others, l) {
                        card = card.child(
                            div()
                                .px(px(12.))
                                .py(px(6.))
                                .bg(c(theme::p().AMBER_TINT))
                                .border_t_1()
                                .border_color(c(theme::p().AMBER_LINE))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_size(px(theme::p().TEXT_XS))
                                .text_color(c(theme::p().AMBER_INK))
                                .child(live_dot())
                                .child(notice),
                        );
                    }
                    let mut footer = div()
                        .px(px(12.))
                        .py(px(8.))
                        .bg(c(theme::p().SUBTLE))
                        .border_t_1()
                        .border_color(c(theme::p().BORDER_SOFT))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.));

                    if pending_count > 1 {
                        footer = footer
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(140.))
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().MUTED))
                                    .child(match l {
                                        Lang::Zh => format!("本轮共有 {pending_count} 位成员提出选项，可在底部栏一键「全部提交」"),
                                        Lang::En => format!("{pending_count} agents proposed options; submit all together below"),
                                    }),
                            )
                            .child(
                                small_btn(SharedString::from(format!("choice-skip-{msg_id}")), true)
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        wb.dismiss_choice_cards(vec![msg_id], cx);
                                    }))
                                    .child(l.t("忽略", "Skip")),
                            )
                            .when(answered > 0, |d| {
                                d.child(
                                    small_btn(SharedString::from(format!("choice-only-{msg_id}")), false)
                                        .tooltip(tip(l.t("仅发送这张卡片的选择", "Submit only this card")))
                                        .on_click(cx.listener(move |wb, _, _, cx| {
                                            wb.submit_choice_cards(vec![msg_id], cx);
                                        }))
                                        .child(l.t("仅提交此卡", "Submit this")),
                                )
                            });
                    } else {
                        footer = footer
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(120.))
                                    .text_size(px(theme::p().TEXT_XS))
                                    .text_color(c(theme::p().FAINT))
                                    .child(l.t(
                                        "点选后提交；输入框里写的内容会自动作为补充说明一并发送",
                                        "Click options then submit; composer text is attached as notes",
                                    )),
                            )
                            .child(
                                small_btn(SharedString::from(format!("choice-skip-{msg_id}")), true)
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        wb.dismiss_choice_cards(vec![msg_id], cx);
                                    }))
                                    .child(l.t("忽略", "Skip")),
                            )
                            .child(if answered > 0 {
                                let submit_lbl: SharedString = if answered < total {
                                    format!("{} ({answered}/{total})", l.t("提交选择", "Submit choices")).into()
                                } else {
                                    l.t("提交选择", "Submit choices").into()
                                };
                                small_solid(SharedString::from(format!("choice-submit-{msg_id}")), false)
                                    .on_click(cx.listener(move |wb, _, _, cx| {
                                        wb.submit_choice_cards(vec![msg_id], cx);
                                    }))
                                    .child(icon("check", 12., theme::p().ON_INK))
                                    .child(submit_lbl)
                                    .into_any_element()
                            } else {
                                small_btn_disabled(
                                    SharedString::from(format!("choice-submit-dis-{msg_id}")),
                                    l.t("请先点选选项", "Select an option"),
                                )
                                .into_any_element()
                            });
                    }
                    card = card.child(footer);
                }

                card.into_any_element()
            }
        }
    }

    /// Unified multi-agent decision bar rendered above the composer when 2+ agents have pending
    /// choice cards in the current round, letting the user answer all of them in ONE reply.
    pub(crate) fn render_multi_choice_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.pending_choice_cards();
        if pending.len() < 2 {
            return None;
        }
        let l = self.lang;
        let mut total_answered = 0usize;
        let all_ids: Vec<i64> = pending.iter().map(|(id, _, _)| *id).collect();
        let all_ids_skip = all_ids.clone();

        let mut badges = div().flex().flex_wrap().items_center().gap(px(6.)).flex_1().min_w(px(0.));
        badges = badges.child(
            div()
                .text_size(px(theme::p().TEXT_SM))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c(theme::p().BLUE_INK))
                .child(l.t("待确认选项：", "Pending choices:")),
        );
        for (mid, owner, block) in &pending {
            let (ans, tot) = self.choice_card_progress(*mid, block);
            total_answered += ans;
            let done = ans == tot && tot > 0;
            let target_mid = *mid;
            let jump_tip = match l {
                Lang::Zh => format!("点击定位到 {} 的选项卡片", owner.display_name(l)),
                Lang::En => format!("Click to jump to {}'s options", owner.display_name(l)),
            };
            badges = badges.child(
                div()
                    .id(("multi-choice-jump", target_mid as usize))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .px(px(7.))
                    .py(px(2.))
                    .rounded(px(4.))
                    .bg(c(if done { theme::p().GREEN_TINT } else { theme::p().BG }))
                    .border_1()
                    .border_color(c(if done { theme::p().GREEN_LINE } else { theme::p().BORDER_CONTROL }))
                    .text_size(px(theme::p().TEXT_XS))
                    .text_color(c(if done { theme::p().GREEN_INK } else { theme::p().TEXT_2 }))
                    .cursor_pointer()
                    .hover(|s| s.border_color(c(theme::p().FOCUS_BORDER)))
                    .tooltip(tip(jump_tip))
                    .on_click(cx.listener(move |wb, _, _, cx| {
                        wb.jump_to_msg_in_room(target_mid, cx);
                    }))
                    .child(match *owner {
                        ChoiceCardOwner::Vendor(v) => brand(v, 12.).into_any_element(),
                        ChoiceCardOwner::Arbiter => icon(
                            "brain",
                            12.,
                            if done { theme::p().GREEN_INK } else { theme::p().BLUE_INK },
                        )
                        .into_any_element(),
                    })
                    .child(format!("{} {ans}/{tot}", owner.display_name(l))),
            );
        }

        let active_peers = self.active_room_members_status(None);
        let active_notice = format_active_peers_choice_notice(&active_peers, l);

        Some(
            div()
                .id("multi-choice-bar")
                .mb(px(8.))
                .px(px(12.))
                .py(px(8.))
                .rounded(px(theme::p().R_CARD))
                .bg(c(theme::p().BLUE_TINT))
                .border_1()
                .border_color(c(theme::p().FOCUS_BORDER))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.))
                        .child(badges)
                        .child(
                            small_btn("multi-choice-skip", true)
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.dismiss_choice_cards(all_ids_skip.clone(), cx);
                                }))
                                .child(l.t("全部忽略", "Dismiss all")),
                        )
                        .child(if total_answered > 0 {
                            small_solid("multi-choice-submit-all", false)
                                .on_click(cx.listener(move |wb, _, _, cx| {
                                    wb.submit_choice_cards(all_ids.clone(), cx);
                                }))
                                .child(icon("check", 12., theme::p().ON_INK))
                                .child(l.t("全部提交", "Submit all"))
                                .into_any_element()
                        } else {
                            small_btn_disabled(
                                "multi-choice-submit-disabled",
                                l.t("点选上方卡片后提交", "Pick options above"),
                            )
                            .into_any_element()
                        }),
                )
                .when_some(active_notice, |d, notice| {
                    d.child(
                        div()
                            .pt(px(5.))
                            .border_t_1()
                            .border_color(c(theme::p().BORDER_SOFT))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(theme::p().TEXT_XS))
                            .text_color(c(theme::p().AMBER_INK))
                            .child(live_dot())
                            .child(notice),
                    )
                })
                .into_any_element(),
        )
    }
}

/// Whether a ready choice card should be treated as superseded (inactive).
/// Historical search windows (`has_newer`) always mark cards superseded; otherwise compares
/// committed `(display_seq, msg_id)` order keys so a late-finishing reply arriving after a
/// mid-run user message stays active on arrival.
pub(crate) fn is_choice_card_superseded(
    has_newer: bool,
    msg_order_key: (i64, i64),
    latest_user_order_key: (i64, i64),
    submitted: bool,
) -> bool {
    !submitted && (has_newer || msg_order_key <= latest_user_order_key)
}

/// Format a subtle notice when a choice card / bar is visible while other members in the same room
/// are still `Streaming` or `Queued`.
pub(crate) fn format_active_peers_choice_notice(
    active: &[(Vendor, RoomMessageStatus)],
    l: Lang,
) -> Option<String> {
    if active.is_empty() {
        return None;
    }
    let streaming: Vec<&'static str> = active
        .iter()
        .filter(|(_, st)| *st == RoomMessageStatus::Streaming)
        .map(|(v, _)| format::member_name(*v))
        .collect();
    let queued: Vec<&'static str> = active
        .iter()
        .filter(|(_, st)| *st == RoomMessageStatus::Queued)
        .map(|(v, _)| format::member_name(*v))
        .collect();
    let sep = if l == Lang::Zh { "、" } else { ", " };
    match (streaming.is_empty(), queued.is_empty(), l) {
        (false, true, Lang::Zh) => Some(format!("{} 仍在执行上一轮…", streaming.join(sep))),
        (false, true, Lang::En) => {
            let verb = if streaming.len() == 1 { "is" } else { "are" };
            Some(format!("{} {verb} still running the previous turn…", streaming.join(sep)))
        }
        (true, false, Lang::Zh) => Some(format!("{} 仍在排队等待执行…", queued.join(sep))),
        (true, false, Lang::En) => {
            let verb = if queued.len() == 1 { "is" } else { "are" };
            Some(format!("{} {verb} still queued…", queued.join(sep)))
        }
        (false, false, Lang::Zh) => Some(format!(
            "{} 仍在执行上一轮，{} 仍在排队…",
            streaming.join(sep),
            queued.join(sep)
        )),
        (false, false, Lang::En) => Some(format!(
            "{} still running, {} queued…",
            streaming.join(sep),
            queued.join(sep)
        )),
        (true, true, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_valid_parley_choices_and_strips_raw_json_from_prose() {
        let md = "先给你两个方案：\n\n```parley-choices\n{\n  \"questions\": [\n    {\n      \"question\": \"特效风格选哪种？\",\n      \"multi\": false,\n      \"options\": [\n        {\"label\": \"紫色碎刃粒子（推荐）\", \"desc\": \"帧率稳\"},\n        {\"label\": \"屏幕扭曲着色器\", \"desc\": \"视觉拉满\"}\n      ]\n    }\n  ]\n}\n```\n\n选完告诉我。";
        let (clean, ext) = extract_choices_from_markdown(md, false);
        assert!(!clean.contains("parley-choices"));
        assert!(clean.contains("先给你两个方案"));
        assert!(clean.contains("选完告诉我"));
        let Some(ChoiceExtract::Ready(parsed)) = ext else {
            panic!("expected ready choices");
        };
        assert_eq!(parsed.questions.len(), 1);
        assert_eq!(parsed.questions[0].options.len(), 2);
        assert!(parsed.questions[0].options[0].recommended);
        assert_eq!(parsed.questions[0].options[0].label, "紫色碎刃粒子");
    }

    #[test]
    fn streaming_unclosed_choices_block_hides_partial_json() {
        let md = "思考完成，请确认：\n\n```parley-choices\n{\"questions\": [{\"question\": \"选";
        let (clean, ext) = extract_choices_from_markdown(md, true);
        assert_eq!(clean, "思考完成，请确认：");
        assert_eq!(ext, Some(ChoiceExtract::Streaming));
    }

    #[test]
    fn active_peers_choice_notice_formats_streaming_and_queued_bilingually() {
        assert_eq!(format_active_peers_choice_notice(&[], Lang::Zh), None);

        let one = vec![(Vendor::Agy, RoomMessageStatus::Streaming)];
        assert_eq!(
            format_active_peers_choice_notice(&one, Lang::Zh).as_deref(),
            Some("Antigravity 仍在执行上一轮…")
        );
        assert!(format_active_peers_choice_notice(&one, Lang::En)
            .unwrap()
            .contains("Antigravity is still running"));

        let queued_only = vec![(Vendor::Codex, RoomMessageStatus::Queued)];
        assert!(format_active_peers_choice_notice(&queued_only, Lang::Zh)
            .unwrap()
            .contains("Codex 仍在排队"));
        assert!(format_active_peers_choice_notice(&queued_only, Lang::En)
            .unwrap()
            .contains("Codex is still queued"));

        let mixed = vec![
            (Vendor::Agy, RoomMessageStatus::Streaming),
            (Vendor::Codex, RoomMessageStatus::Queued),
        ];
        let mixed_zh = format_active_peers_choice_notice(&mixed, Lang::Zh).unwrap();
        assert!(mixed_zh.contains("Antigravity"));
        assert!(mixed_zh.contains("Codex"));
        let mixed_en = format_active_peers_choice_notice(&mixed, Lang::En).unwrap();
        assert!(mixed_en.contains("Antigravity"));
        assert!(mixed_en.contains("Codex"));
    }

    #[test]
    fn finished_truncated_choices_block_renders_raw_markdown_and_fence_is_case_insensitive() {
        let truncated = "部分输出：\n\n```parley-choices\n{\"questions\": [{\"question\": \"截断";
        let (clean_done, ext_done) = extract_choices_from_markdown(truncated, false);
        assert_eq!(ext_done, None);
        assert!(clean_done.contains("parley-choices"));
        assert!(clean_done.contains("截断"));

        let (clean_live, ext_live) = extract_choices_from_markdown(truncated, true);
        assert_eq!(clean_live, "部分输出：");
        assert_eq!(ext_live, Some(ChoiceExtract::Streaming));

        let upper = "请选：\n\n```PARLEY-CHOICES\n{\"questions\":[{\"question\":\"模式\",\"options\":[\"A\",\"B\"]}]}\n```";
        let (clean_up, ext_up) = extract_choices_from_markdown(upper, false);
        assert_eq!(clean_up, "请选：");
        assert!(matches!(ext_up, Some(ChoiceExtract::Ready(b)) if b.questions.len() == 1));
    }

    #[test]
    fn choice_card_superseded_checks_has_newer_and_committed_display_seq_order() {
        // Historical search window (`has_newer == true`): even high order key is superseded.
        assert!(is_choice_card_superseded(true, (99, 99), (50, 50), false));
        // Submitted card stays marked submitted (not superseded).
        assert!(!is_choice_card_superseded(true, (99, 99), (50, 50), true));
        // Late-finishing reply (`msg_id = 72`, `display_seq = 75`) arriving AFTER mid-run user
        // (`msg_id = 74`, `display_seq = 74`) must NOT be killed on arrival!
        assert!(!is_choice_card_superseded(false, (75, 72), (74, 74), false));
        // Reply committed BEFORE latest user message IS superseded.
        assert!(is_choice_card_superseded(false, (73, 73), (74, 74), false));
    }
}
