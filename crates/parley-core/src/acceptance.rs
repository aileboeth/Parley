//! Acceptance rules: the user states in `.parley.toml` what the numbers in a result file must
//! satisfy, and Parley (not the agent) checks them after each change and background task.

use std::path::{Component, Path};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_RESULT_BYTES: u64 = 20 * 1024 * 1024;

/// `[parley.acceptance]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcceptanceConfig {
    /// JSON file relative to the workspace.
    pub result_file: String,
    /// `mtf_min >= 0.40`, `abs(wfno - 2.0) <= 0.005`, `fields[0].rms < limits.rms`, …
    pub rules: Vec<String>,
}

impl AcceptanceConfig {
    pub fn is_empty(&self) -> bool {
        self.result_file.is_empty() || self.rules.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcceptanceItem {
    pub rule: String,
    pub passed: bool,
    /// Left side of the rule.
    pub value: Option<f64>,
    /// The same value at the previous check in this room.
    pub previous: Option<f64>,
    /// Closer to (or further past) the limit than at the previous check; `None` when unchanged.
    pub improved: Option<bool>,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AcceptanceReport {
    pub result_file: String,
    pub passed: bool,
    /// The result file is older than the turn or task: these are earlier numbers.
    pub stale: bool,
    pub items: Vec<AcceptanceItem>,
    /// The result file could not be read.
    pub error: String,
}

impl AcceptanceReport {
    pub fn passed_count(&self) -> usize {
        self.items.iter().filter(|i| i.passed).count()
    }

    /// For the agents' context.
    pub fn context_line(&self) -> String {
        let verdict = if self.passed { "PASSED" } else { "FAILED" };
        if !self.error.is_empty() {
            return format!("acceptance (checked by Parley): {verdict} - {}", self.error);
        }
        let items: Vec<String> = self
            .items
            .iter()
            .map(|i| {
                let mark = if i.passed { "ok" } else { "NOT MET" };
                match i.value {
                    _ if !i.error.is_empty() => format!("{} [{mark}: {}]", i.rule, i.error),
                    Some(v) => format!("{} [{mark}, got {}]", i.rule, format_number(v)),
                    None => format!("{} [{mark}]", i.rule),
                }
            })
            .collect();
        let stale = if self.stale {
            format!("; {} was not updated, these are old numbers", self.result_file)
        } else {
            String::new()
        };
        format!("acceptance (checked by Parley): {verdict} - {}{stale}", items.join("; "))
    }
}

/// Up to six significant digits, without trailing zeros.
pub fn format_number(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return format!("{v}");
    }
    let magnitude = v.abs().log10().floor() as i32;
    if !(-5..12).contains(&magnitude) {
        return format!("{v:.4e}");
    }
    let decimals = (5 - magnitude).max(0) as usize;
    let s = format!("{v:.decimals$}");
    if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    }
}

/// Check the rules against the result file under `dir`. `None` when nothing is configured.
pub fn evaluate(
    cfg: &AcceptanceConfig,
    dir: &Path,
    since: SystemTime,
    previous: Option<&AcceptanceReport>,
) -> Option<AcceptanceReport> {
    if cfg.is_empty() {
        return None;
    }
    let mut report = AcceptanceReport {
        result_file: cfg.result_file.clone(),
        ..Default::default()
    };
    let (json, modified) = match read_result(dir, &cfg.result_file) {
        Ok(ok) => ok,
        Err(e) => {
            report.error = e;
            return Some(report);
        }
    };
    report.stale = modified.is_some_and(|m| m < since);
    for rule in &cfg.rules {
        let mut item = AcceptanceItem {
            rule: rule.clone(),
            ..Default::default()
        };
        match check_rule(rule, &json) {
            Ok(outcome) => {
                item.passed = outcome.passed;
                item.value = Some(outcome.left);
                item.previous = previous
                    .and_then(|p| p.items.iter().find(|i| i.rule == *rule))
                    .and_then(|i| i.value);
                item.improved = item.previous.and_then(|before| outcome.improved_from(before));
            }
            Err(e) => item.error = e,
        }
        report.items.push(item);
    }
    report.passed = report.items.iter().all(|i| i.passed);
    Some(report)
}

fn read_result(dir: &Path, rel: &str) -> Result<(Value, Option<SystemTime>), String> {
    let rel_path = Path::new(rel);
    let inside = rel_path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !inside {
        return Err(format!("result_file 要写工作文件夹里的相对路径：{rel}"));
    }
    let path = dir.join(rel_path);
    let meta = std::fs::metadata(&path).map_err(|_| format!("找不到结果文件 {rel}"))?;
    if meta.len() > MAX_RESULT_BYTES {
        return Err(format!("结果文件 {rel} 超过 20 MB"));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("读不了结果文件 {rel}：{e}"))?;
    let text = String::from_utf8_lossy(&bytes);
    let json = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{rel} 不是有效的 JSON：{e}"))?;
    Ok((json, meta.modified().ok()))
}

#[derive(Clone, Copy, PartialEq)]
enum Cmp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
    Ne,
}

struct Outcome {
    left: f64,
    right: f64,
    cmp: Cmp,
    passed: bool,
}

impl Outcome {
    fn improved_from(&self, before: f64) -> Option<bool> {
        if (self.left - before).abs() <= 1e-12 * self.left.abs().max(before.abs()).max(1.0) {
            return None;
        }
        match self.cmp {
            Cmp::Ge | Cmp::Gt => Some(self.left > before),
            Cmp::Le | Cmp::Lt => Some(self.left < before),
            Cmp::Eq => Some((self.left - self.right).abs() < (before - self.right).abs()),
            Cmp::Ne => None,
        }
    }
}

fn check_rule(rule: &str, json: &Value) -> Result<Outcome, String> {
    let mut p = Parser {
        src: rule.chars().collect(),
        at: 0,
        json,
    };
    let left = p.sum()?;
    let cmp = p.comparison()?;
    let right = p.sum()?;
    p.space();
    if p.at < p.src.len() {
        return Err(format!("看不懂「{}」", p.src[p.at..].iter().collect::<String>()));
    }
    if !left.is_finite() || !right.is_finite() {
        return Err("算出来的不是有效数字".to_string());
    }
    // Decimal input such as 2.005 - 2.0 must not miss a 0.005 limit by a rounding error.
    let eps = 1e-12 * left.abs().max(right.abs()).max(1.0);
    let passed = match cmp {
        Cmp::Ge => left >= right - eps,
        Cmp::Gt => left > right + eps,
        Cmp::Le => left <= right + eps,
        Cmp::Lt => left < right - eps,
        Cmp::Eq => (left - right).abs() <= eps,
        Cmp::Ne => (left - right).abs() > eps,
    };
    Ok(Outcome {
        left,
        right,
        cmp,
        passed,
    })
}

struct Parser<'a> {
    src: Vec<char>,
    at: usize,
    json: &'a Value,
}

impl Parser<'_> {
    fn space(&mut self) {
        while self.src.get(self.at).is_some_and(|c| c.is_whitespace()) {
            self.at += 1;
        }
    }

    fn peek(&mut self) -> Option<char> {
        self.space();
        self.src.get(self.at).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        let hit = self.peek() == Some(c);
        if hit {
            self.at += 1;
        }
        hit
    }

    fn comparison(&mut self) -> Result<Cmp, String> {
        self.space();
        let two: String = self.src[self.at..].iter().take(2).collect();
        let (cmp, len) = match two.as_str() {
            ">=" => (Cmp::Ge, 2),
            "<=" => (Cmp::Le, 2),
            "==" => (Cmp::Eq, 2),
            "!=" => (Cmp::Ne, 2),
            s if s.starts_with('>') => (Cmp::Gt, 1),
            s if s.starts_with('<') => (Cmp::Lt, 1),
            _ => return Err("缺少比较符号（>= <= > < == !=）".to_string()),
        };
        self.at += len;
        Ok(cmp)
    }

    fn sum(&mut self) -> Result<f64, String> {
        let mut v = self.product()?;
        loop {
            if self.eat('+') {
                v += self.product()?;
            } else if self.eat('-') {
                v -= self.product()?;
            } else {
                return Ok(v);
            }
        }
    }

    fn product(&mut self) -> Result<f64, String> {
        let mut v = self.atom(0)?;
        loop {
            if self.eat('*') {
                v *= self.atom(0)?;
            } else if self.eat('/') {
                v /= self.atom(0)?;
            } else {
                return Ok(v);
            }
        }
    }

    fn atom(&mut self, depth: usize) -> Result<f64, String> {
        if depth > 32 || self.at > 2_000 {
            return Err("规则太长".to_string());
        }
        match self.peek() {
            Some('-') => {
                self.at += 1;
                Ok(-self.atom(depth + 1)?)
            }
            Some('(') => {
                self.at += 1;
                let v = self.sum()?;
                self.close()?;
                Ok(v)
            }
            Some(c) if c.is_ascii_digit() || c == '.' => self.number(),
            Some(c) if c.is_alphabetic() || c == '_' || c == '"' => self.name(),
            Some(c) => Err(format!("看不懂「{c}」")),
            None => Err("规则没写完".to_string()),
        }
    }

    fn close(&mut self) -> Result<(), String> {
        if self.eat(')') {
            Ok(())
        } else {
            Err("少了右括号".to_string())
        }
    }

    fn number(&mut self) -> Result<f64, String> {
        let start = self.at;
        while let Some(&c) = self.src.get(self.at) {
            let exponent_sign = matches!(c, '+' | '-')
                && self.at > start
                && matches!(self.src[self.at - 1], 'e' | 'E');
            if c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E') || exponent_sign {
                self.at += 1;
            } else {
                break;
            }
        }
        let text: String = self.src[start..self.at].iter().collect();
        text.parse().map_err(|_| format!("「{text}」不是数字"))
    }

    fn word(&mut self) -> Result<String, String> {
        if self.eat('"') {
            let start = self.at;
            while self.src.get(self.at).is_some_and(|c| *c != '"') {
                self.at += 1;
            }
            let key = self.src[start..self.at].iter().collect();
            self.at += 1;
            return Ok(key);
        }
        let start = self.at;
        while self
            .src
            .get(self.at)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_')
        {
            self.at += 1;
        }
        if start == self.at {
            return Err("少了名字".to_string());
        }
        Ok(self.src[start..self.at].iter().collect())
    }

    /// A function call or a path into the result file.
    fn name(&mut self) -> Result<f64, String> {
        let first = self.word()?;
        if self.src.get(self.at) == Some(&'(') {
            self.at += 1;
            let mut args = vec![self.sum()?];
            while self.eat(',') {
                args.push(self.sum()?);
            }
            self.close()?;
            return match (first.as_str(), args.as_slice()) {
                ("abs", [v]) => Ok(v.abs()),
                ("sqrt", [v]) => Ok(v.sqrt()),
                ("min", all) => Ok(all.iter().copied().fold(f64::INFINITY, f64::min)),
                ("max", all) => Ok(all.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
                _ => Err(format!("没有 {first}() 这个函数，可用 abs、min、max、sqrt")),
            };
        }
        let mut path = first.clone();
        let mut cur = self.json.get(&first);
        loop {
            match self.src.get(self.at) {
                Some('.') => {
                    self.at += 1;
                    let key = self.word()?;
                    path = format!("{path}.{key}");
                    cur = cur.and_then(|v| v.get(&key));
                }
                Some('[') => {
                    self.at += 1;
                    let ix = self.number()? as usize;
                    if !self.eat(']') {
                        return Err("少了 ]".to_string());
                    }
                    path = format!("{path}[{ix}]");
                    cur = cur.and_then(|v| v.get(ix));
                }
                _ => break,
            }
        }
        match cur {
            Some(Value::Number(n)) => n.as_f64().ok_or_else(|| format!("{path} 不是数字")),
            Some(Value::Bool(b)) => Ok(f64::from(u8::from(*b))),
            Some(Value::String(s)) => s.trim().parse().map_err(|_| format!("{path} 不是数字")),
            Some(_) => Err(format!("{path} 不是数字")),
            None => Err(format!("结果文件里没有 {path}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rules_cover_the_ways_people_write_limits() {
        let r = json!({
            "mtf_min": 0.42, "rms_max": "4.5", "wfno": 2.005, "ok": true,
            "fields": [{"rms": 1.0}, {"rms": 3.0}], "limits": {"rms": 2.0}, "a-b": 1, "畸变": 0.1
        });
        let pass = |rule: &str| check_rule(rule, &r).map(|o| o.passed);
        for ok in [
            "mtf_min >= 0.40",
            "rms_max <= 4.5",
            "abs(wfno - 2.0) <= 0.005",
            "fields[0].rms < limits.rms",
            "max(fields[0].rms, fields[1].rms) == 3",
            "(mtf_min + 1) * 2 > 2.8",
            "\"a-b\" == 1",
            "-mtf_min < 1e-3",
            "畸变 <= 0.1",
            "ok == 1",
        ] {
            assert_eq!(pass(ok), Ok(true), "{ok}");
        }
        assert_eq!(pass("mtf_min >= 0.5"), Ok(false));
        assert!(pass("missing > 1").unwrap_err().contains("missing"));
        for bad in ["mtf_min", "mtf_min >= ", "mtf_min >= 1 2", "exec(1) > 0", "((1) > 0", "limits > 1"] {
            assert!(pass(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn report_compares_with_the_previous_check_and_flags_old_results() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = AcceptanceConfig {
            result_file: "results.json".to_string(),
            rules: vec!["mtf >= 0.4".to_string(), "rms <= 4.5".to_string()],
        };
        assert!(evaluate(&AcceptanceConfig::default(), tmp.path(), SystemTime::now(), None).is_none());
        let start = SystemTime::now() - std::time::Duration::from_secs(5);
        let missing = evaluate(&cfg, tmp.path(), start, None).unwrap();
        assert!(!missing.passed && missing.error.contains("results.json"));

        std::fs::write(tmp.path().join("results.json"), r#"{"mtf":0.3,"rms":4.0}"#).unwrap();
        let first = evaluate(&cfg, tmp.path(), start, None).unwrap();
        assert!(!first.passed && !first.stale);
        assert_eq!(first.passed_count(), 1);
        std::fs::write(tmp.path().join("results.json"), r#"{"mtf":0.41,"rms":4.2}"#).unwrap();
        let second = evaluate(&cfg, tmp.path(), start, Some(&first)).unwrap();
        assert!(second.passed);
        assert_eq!(second.items[0].improved, Some(true));
        assert_eq!(second.items[1].improved, Some(false));
        let later = SystemTime::now() + std::time::Duration::from_secs(60);
        assert!(evaluate(&cfg, tmp.path(), later, None).unwrap().stale);

        let outside = AcceptanceConfig { result_file: "../x.json".to_string(), ..cfg };
        assert!(!evaluate(&outside, tmp.path(), start, None).unwrap().error.is_empty());
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!(format_number(0.42), "0.42");
        assert_eq!(format_number(2.0), "2");
        assert_eq!(format_number(1234.56789), "1234.57");
        assert_eq!(format_number(0.0000001), "1.0000e-7");
    }
}
