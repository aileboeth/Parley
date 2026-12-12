//! Display formatting: sort codes, status vocabulary, times, token counts.

use chrono::{DateTime, Local, Utc};
use parley_core::{JobKind, JobRecord, JobStatus, Vendor};

use super::i18n::Lang;

/// Waybill-style sort code: vendor (or kind) prefix + the first four hex digits of the id.
pub fn sort_code(job: &JobRecord) -> String {
    let prefix = match job.kind {
        JobKind::Review => "RV",
        JobKind::Consult => "CS",
        JobKind::Delegate => vendor_prefix(job.vendor),
    };
    format!("{prefix}-{}", short_hex(&job.job_id))
}

pub fn group_code(group_id: &str) -> String {
    format!("CS-{}", short_hex(group_id))
}

fn short_hex(id: &str) -> String {
    id.split_once('_')
        .map(|(_, rest)| rest)
        .unwrap_or(id)
        .chars()
        .take(4)
        .collect::<String>()
        .to_uppercase()
}

pub fn vendor_prefix(v: Vendor) -> &'static str {
    match v {
        Vendor::Claude => "CL",
        Vendor::Codex => "CX",
        Vendor::Agy => "AG",
    }
}

/// "第 3 回合" / "Turn 3".
pub fn turn(n: impl std::fmt::Display, l: Lang) -> String {
    match l {
        Lang::Zh => format!("第 {n} 回合"),
        Lang::En => format!("Turn {n}"),
    }
}

pub fn vendor_name(v: Vendor) -> &'static str {
    match v {
        Vendor::Claude => "Claude Code",
        Vendor::Codex => "Codex",
        Vendor::Agy => "Antigravity",
    }
}

/// Plain status words for a job (the glyph carries the colour).
pub fn status_words(job: &JobRecord, l: Lang) -> &'static str {
    match job.status {
        JobStatus::Queued => l.t("排队中", "Queued"),
        JobStatus::Running => match job.kind {
            JobKind::Delegate => l.t("运行中", "Running"),
            JobKind::Review => l.t("审查中", "Reviewing"),
            JobKind::Consult => l.t("思考中", "Thinking"),
        },
        JobStatus::AwaitingReview => l.t("待你审查", "Needs your review"),
        JobStatus::Completed => match job.kind {
            JobKind::Review => match review_verdict(job) {
                Some(true) => l.t("审查通过", "Approved"),
                Some(false) => l.t("要求修改", "Changes requested"),
                None => l.t("已审查", "Reviewed"),
            },
            _ => l.t("已回答", "Answered"),
        },
        JobStatus::Blocked if job.blocked_patch_path.is_empty() => l.t("等你回答", "Waiting for you"),
        JobStatus::Blocked => l.t("安全扫描拦下", "Blocked by safety scan"),
        JobStatus::Failed => l.t("失败", "Failed"),
        JobStatus::Merged => l.t("已合并", "Merged"),
        JobStatus::Cancelled => l.t("已取消", "Cancelled"),
    }
}

/// Asset name of the circular status glyph for a job.
pub fn glyph_name(job: &JobRecord) -> &'static str {
    match job.status {
        JobStatus::Queued => "queued",
        JobStatus::Running => "running",
        JobStatus::AwaitingReview => "review",
        JobStatus::Completed => match job.kind {
            JobKind::Review if review_verdict(job) == Some(false) => "review",
            _ => "ok",
        },
        JobStatus::Blocked if job.blocked_patch_path.is_empty() => "review",
        JobStatus::Blocked => "blocked",
        JobStatus::Failed => "failed",
        JobStatus::Merged => "merged",
        JobStatus::Cancelled => "cancelled",
    }
}

/// `Some(true)` approve, `Some(false)` request_changes, `None` no structured verdict.
pub fn review_verdict(job: &JobRecord) -> Option<bool> {
    match job
        .structured
        .as_ref()?
        .get("verdict")?
        .as_str()?
    {
        "approve" => Some(true),
        "request_changes" => Some(false),
        _ => None,
    }
}
pub fn parse_ts(iso: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Local wall-clock time, `HH:MM:SS`.
pub fn clock(iso: &str) -> String {
    parse_ts(iso)
        .map(|d| d.with_timezone(&Local).format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

/// Local date + time for older items, time only for today.
pub fn when(iso: &str) -> String {
    let Some(d) = parse_ts(iso).map(|d| d.with_timezone(&Local)) else {
        return String::new();
    };
    if d.date_naive() == Local::now().date_naive() {
        d.format("%H:%M").to_string()
    } else {
        d.format("%m-%d %H:%M").to_string()
    }
}

pub fn duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn elapsed_since(iso: &str) -> String {
    parse_ts(iso)
        .map(|d| duration((Utc::now() - d).num_seconds()))
        .unwrap_or_default()
}

pub fn tokens(n: i64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Share of input served from the prompt cache.
pub fn cache_ratio(input: i64, cache_read: i64) -> Option<u32> {
    let total = input + cache_read;
    (total > 0).then(|| ((cache_read as f64 / total as f64) * 100.0).round() as u32)
}

/// One-line, length-capped title for list rows (verbatim text is shown in full elsewhere).
pub fn one_line(text: &str, max_chars: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max_chars {
        let cut: String = flat.chars().take(max_chars).collect();
        format!("{cut}…")
    } else {
        flat
    }
}
