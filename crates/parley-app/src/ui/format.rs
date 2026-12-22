//! Display formatting: vendor names, times, durations, token counts, previews.

use chrono::{DateTime, Local, Utc};
use parley_core::Vendor;

use super::i18n::Lang;

/// Product name in lists and settings ("Claude Code").
pub fn vendor_name(v: Vendor) -> &'static str {
    match v {
        Vendor::Claude => "Claude Code",
        Vendor::Codex => "Codex",
        Vendor::Agy => "Antigravity",
    }
}

/// Name a member goes by in the chat and in `@mentions` ("Claude").
pub fn member_name(v: Vendor) -> &'static str {
    match v {
        Vendor::Claude => "Claude",
        Vendor::Codex => "Codex",
        Vendor::Agy => "Antigravity",
    }
}

pub fn parse_ts(iso: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(iso).ok().map(|d| d.with_timezone(&Utc))
}

/// Local time for today, date + time for older items.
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

/// Clean local `HH:MM` clock label for mid-turn narration rows (no elapsed offset).
pub fn hhmm(iso: &str) -> String {
    parse_ts(iso)
        .map(|d| d.with_timezone(&Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// Short relative label for the room list: "11:32", "昨天", "周二", "12-03".
pub fn when_short(iso: &str, l: Lang) -> String {
    let Some(d) = parse_ts(iso).map(|d| d.with_timezone(&Local)) else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let day = d.date_naive();
    let days = (today - day).num_days();
    match days {
        0 => d.format("%H:%M").to_string(),
        1 => l.t("昨天", "Yesterday").to_string(),
        2..=6 => {
            use chrono::Datelike;
            let ix = day.weekday().num_days_from_monday() as usize;
            match l {
                Lang::Zh => ["周一", "周二", "周三", "周四", "周五", "周六", "周日"][ix].to_string(),
                Lang::En => ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][ix].to_string(),
            }
        }
        _ => d.format("%m-%d").to_string(),
    }
}

/// `m:ss` clock for running replies.
pub fn duration(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn elapsed_since(iso: &str) -> String {
    parse_ts(iso).map(|d| duration((Utc::now() - d).num_seconds())).unwrap_or_default()
}

/// "41 秒" / "6 分 12 秒" / "1 小时 3 分".
pub fn took(secs: f64, l: Lang) -> String {
    let s = secs.round().max(0.) as i64;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    match l {
        Lang::Zh if h > 0 => format!("{h} 小时 {m} 分"),
        Lang::Zh if m > 0 => format!("{m} 分 {sec} 秒"),
        Lang::Zh => format!("{sec} 秒"),
        Lang::En if h > 0 => format!("{h}h {m}m"),
        Lang::En if m > 0 => format!("{m}m {sec}s"),
        Lang::En => format!("{sec}s"),
    }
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
/// Clamps to `1..=99` whenever both `input > 0` and `cache_read > 0` so partial hits like
/// `99.54%` never display a misleading `100%` (reserved strictly for `input == 0`).
pub fn cache_ratio(input: i64, cache_read: i64) -> Option<u32> {
    let total = input + cache_read;
    if total <= 0 {
        return None;
    }
    let rounded = ((cache_read as f64 / total as f64) * 100.0).round() as u32;
    let clamped = if input > 0 && cache_read > 0 {
        rounded.clamp(1, 99)
    } else {
        rounded.min(100)
    };
    Some(clamped)
}

/// The JSON string at the start of `rest`, also when the record was cut off inside it.
fn json_string_prefix(rest: &str) -> Option<String> {
    if let Some(Ok(v)) = serde_json::Deserializer::from_str(rest).into_iter::<String>().next() {
        return Some(v);
    }
    // At most a `\uXXXX` escape is left incomplete at the cut.
    let body = rest.trim_end_matches('…');
    let ends = body.char_indices().map(|(i, _)| i).chain([body.len()]);
    ends.rev()
        .take(7)
        .filter(|end| *end > 0)
        .find_map(|end| serde_json::from_str::<String>(&format!("{}\"", &body[..end])).ok())
        .map(|v| format!("{v}…"))
}

/// Everything recorded about a tool step, laid out for reading: a command with its real line
/// breaks, other arguments as indented JSON.
pub fn tool_full(detail: &str) -> String {
    let d = detail.trim();
    if let Some(at) = d.starts_with('{').then(|| d.find("\"command\":")).flatten() {
        if let Some(cmd) = json_string_prefix(d[at + "\"command\":".len()..].trim_start()) {
            return cmd;
        }
    }
    match serde_json::from_str::<serde_json::Value>(d) {
        Ok(serde_json::Value::Object(args)) => match args.values().next() {
            // One plain argument needs no braces around it.
            Some(serde_json::Value::String(only)) if args.len() == 1 => only.clone(),
            _ => serde_json::to_string_pretty(&args).unwrap_or_else(|_| d.to_string()),
        },
        _ => d.to_string(),
    }
}

/// One-line, length-capped text for list rows (the full text is shown elsewhere).
/// The argument worth reading in a tool step. Vendors record the raw input (`{"file_path":"a.ts"}`),
/// possibly cut off mid-way, so this scans instead of parsing the whole object.
pub fn tool_detail(detail: &str, max_chars: usize) -> String {
    const KEYS: [&str; 9] =
        ["file_path", "notebook_path", "path", "command", "pattern", "query", "url", "skill", "description"];
    let d = detail.trim();
    if d.starts_with('{') {
        for key in KEYS {
            let Some(at) = d.find(&format!("\"{key}\"")) else { continue };
            let rest = d[at + key.len() + 2..].trim_start();
            let Some(rest) = rest.strip_prefix(':').map(str::trim_start) else { continue };
            if !rest.starts_with('"') {
                continue;
            }
            if let Some(v) = json_string_prefix(rest).filter(|v| !v.trim().is_empty()) {
                return one_line(&v, max_chars);
            }
        }
    }
    one_line(d, max_chars)
}

pub fn one_line(text: &str, max_chars: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > max_chars {
        let cut: String = flat.chars().take(max_chars).collect();
        format!("{cut}…")
    } else {
        flat
    }
}

/// "820 B", "12 KB", "3.4 MB".
pub fn file_size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{} KB", bytes.div_ceil(1024)),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.),
    }
}

/// Last path component of a repository path ("D:\\x\\parley" → "parley").
pub fn repo_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_naturally() {
        assert_eq!(took(41.2, Lang::Zh), "41 秒");
        assert_eq!(took(372.0, Lang::Zh), "6 分 12 秒");
        assert_eq!(took(372.0, Lang::En), "6m 12s");
        assert_eq!(duration(52), "0:52");
    }

    #[test]
    fn repo_names() {
        assert_eq!(repo_name(r"D:\agent\antigravity\parley"), "parley");
        assert_eq!(repo_name("/home/u/micabar/"), "micabar");
    }

    #[test]
    fn cache_ratio_clamps_partial_hits_to_1_through_99() {
        // 99.54% cache hit with non-zero uncached input must display 99%, never fake 100%.
        assert_eq!(cache_ratio(46, 9_954), Some(99));
        // Tiny non-zero cache hit clamps up to 1%.
        assert_eq!(cache_ratio(9_999, 1), Some(1));
        // Pure cache hit (`input == 0`) genuinely displays 100%.
        assert_eq!(cache_ratio(0, 10_000), Some(100));
        // Pure uncached input displays 0%.
        assert_eq!(cache_ratio(1_000, 0), Some(0));
        // Zero total returns None.
        assert_eq!(cache_ratio(0, 0), None);
        // Ordinary mid-range percentage rounds normally.
        assert_eq!(cache_ratio(200, 800), Some(80));
    }

    #[test]
    fn tool_detail_picks_the_readable_argument() {
        assert_eq!(tool_detail(r#"{"file_path":"src/a.ts","limit":20}"#, 80), "src/a.ts");
        assert_eq!(tool_detail(r#"{"description":"List","command":"rg \"x\" src"}"#, 80), "rg \"x\" src");
        // Cut off after the useful part, or in the middle of it.
        assert_eq!(tool_detail(r#"{"path": "D:\\a\\b.rs", "content": "fn ma"#, 80), "D:\\a\\b.rs");
        assert_eq!(tool_detail(r#"{"file_path":"src/lo"#, 80), "src/lo…");
        assert_eq!(tool_detail(r#"{"command":"cd x && echo \"a\" \u4f…"#, 80), "cd x && echo \"a\" …");
        assert_eq!(tool_full(r#"{"command":"cd x\npython -","timeout":5}"#), "cd x\npython -");
        assert_eq!(tool_full(r#"{"path":"a"}"#), "a");
        assert_eq!(tool_full(r#"{"path":"a","limit":5}"#).lines().count(), 4);
        assert_eq!(tool_full("exit code 1"), "exit code 1");
        assert_eq!(tool_detail("exit code 1", 80), "exit code 1");
    }
}
