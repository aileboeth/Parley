//! Unified git diff parser producing structured file/hunk/line objects for native UIs.
//!
//! Tracks remaining old/new lines from each `@@ -a,b +c,d @@` header so deleted `-- comment`
//! lines (`--- comment`) or added `++ x` lines (`+++ x`) inside hunks are preserved verbatim.

use std::sync::OnceLock;

use regex::Regex;

use crate::models::{DiffFile, DiffHunk, DiffLine, DiffLineKind, StructuredDiff};

fn diff_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^diff --git a/(.*?) b/(.*)$").unwrap())
}

fn hunk_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)$").unwrap())
}

pub fn parse_unified_diff(diff_text: &str, max_lines_per_file: usize) -> StructuredDiff {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut old_no: usize = 0;
    let mut new_no: usize = 0;
    let mut old_left: usize = 0;
    let mut new_left: usize = 0;
    let mut file_line_count: usize = 0;
    let mut total_additions: usize = 0;
    let mut total_deletions: usize = 0;
    let mut in_hunk = false;

    for line in diff_text.lines() {
        if in_hunk && (old_left > 0 || new_left > 0) {
            let kind = if line.starts_with('+') {
                Some(DiffLineKind::Add)
            } else if line.starts_with('-') {
                Some(DiffLineKind::Del)
            } else if line.starts_with(' ') || line.is_empty() {
                Some(DiffLineKind::Ctx)
            } else if line.starts_with('\\') {
                Some(DiffLineKind::Meta)
            } else {
                None
            };

            if let Some(kind) = kind {
                if let Some(cur_file) = files.last_mut() {
                    if let Some(cur_hunk) = cur_file.hunks.last_mut() {
                        match kind {
                            DiffLineKind::Meta => {
                                if file_line_count < max_lines_per_file {
                                    cur_hunk.lines.push(DiffLine {
                                        kind: DiffLineKind::Meta,
                                        old_no: None,
                                        new_no: None,
                                        text: line.to_string(),
                                    });
                                }
                            }
                            DiffLineKind::Add => {
                                cur_file.additions += 1;
                                total_additions += 1;
                                if file_line_count < max_lines_per_file {
                                    cur_hunk.lines.push(DiffLine {
                                        kind: DiffLineKind::Add,
                                        old_no: None,
                                        new_no: Some(new_no),
                                        text: line[1..].to_string(),
                                    });
                                    file_line_count += 1;
                                } else {
                                    cur_file.truncated = true;
                                }
                                new_no += 1;
                                new_left = new_left.saturating_sub(1);
                            }
                            DiffLineKind::Del => {
                                cur_file.deletions += 1;
                                total_deletions += 1;
                                if file_line_count < max_lines_per_file {
                                    cur_hunk.lines.push(DiffLine {
                                        kind: DiffLineKind::Del,
                                        old_no: Some(old_no),
                                        new_no: None,
                                        text: line[1..].to_string(),
                                    });
                                    file_line_count += 1;
                                } else {
                                    cur_file.truncated = true;
                                }
                                old_no += 1;
                                old_left = old_left.saturating_sub(1);
                            }
                            DiffLineKind::Ctx => {
                                let text = if line.is_empty() {
                                    String::new()
                                } else {
                                    line[1..].to_string()
                                };
                                if file_line_count < max_lines_per_file {
                                    cur_hunk.lines.push(DiffLine {
                                        kind: DiffLineKind::Ctx,
                                        old_no: Some(old_no),
                                        new_no: Some(new_no),
                                        text,
                                    });
                                    file_line_count += 1;
                                } else {
                                    cur_file.truncated = true;
                                }
                                old_no += 1;
                                new_no += 1;
                                old_left = old_left.saturating_sub(1);
                                new_left = new_left.saturating_sub(1);
                            }
                        }
                    }
                }
                continue;
            }
            // Header counts out of sync: fall through as file/hunk header.
            old_left = 0;
            new_left = 0;
        }

        if let Some(caps) = diff_header_re().captures(line) {
            let old_path = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let new_path = caps.get(2).map(|m| m.as_str()).unwrap_or("").to_string();
            files.push(DiffFile {
                path: new_path,
                old_path,
                status: "M".to_string(),
                is_binary: false,
                additions: 0,
                deletions: 0,
                truncated: false,
                hunks: Vec::new(),
            });
            in_hunk = false;
            old_left = 0;
            new_left = 0;
            file_line_count = 0;
            continue;
        }

        let Some(cur_file) = files.last_mut() else {
            continue;
        };

        if line.starts_with("new file mode ") {
            cur_file.status = "A".to_string();
            continue;
        }
        if line.starts_with("deleted file mode ") {
            cur_file.status = "D".to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename from ") {
            cur_file.status = "R".to_string();
            cur_file.old_path = rest.to_string();
            continue;
        }
        if let Some(rest) = line.strip_prefix("rename to ") {
            cur_file.status = "R".to_string();
            cur_file.path = rest.to_string();
            continue;
        }
        if line.starts_with("Binary files ") || line == "GIT binary patch" {
            cur_file.is_binary = true;
            continue;
        }
        if line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("index ")
            || line.starts_with("old mode ")
            || line.starts_with("new mode ")
            || line.starts_with("similarity index ")
        {
            continue;
        }

        if let Some(caps) = hunk_header_re().captures(line) {
            let old_start: usize = caps.get(1).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
            let old_lines: usize = caps
                .get(2)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(1);
            let new_start: usize = caps.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
            let new_lines: usize = caps
                .get(4)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(1);

            old_no = old_start;
            new_no = new_start;
            old_left = old_lines;
            new_left = new_lines;
            in_hunk = true;

            cur_file.hunks.push(DiffHunk {
                header: line.to_string(),
                old_start,
                old_lines,
                new_start,
                new_lines,
                lines: Vec::new(),
            });
            continue;
        }

        if !in_hunk {
            continue;
        }

        if let Some(cur_hunk) = cur_file.hunks.last_mut() {
            if line.starts_with("\\ No newline at end of file") {
                if file_line_count < max_lines_per_file {
                    cur_hunk.lines.push(DiffLine {
                        kind: DiffLineKind::Meta,
                        old_no: None,
                        new_no: None,
                        text: line.to_string(),
                    });
                }
            } else if let Some(rest) = line.strip_prefix('+') {
                cur_file.additions += 1;
                total_additions += 1;
                if file_line_count < max_lines_per_file {
                    cur_hunk.lines.push(DiffLine {
                        kind: DiffLineKind::Add,
                        old_no: None,
                        new_no: Some(new_no),
                        text: rest.to_string(),
                    });
                    file_line_count += 1;
                } else {
                    cur_file.truncated = true;
                }
                new_no += 1;
            } else if let Some(rest) = line.strip_prefix('-') {
                cur_file.deletions += 1;
                total_deletions += 1;
                if file_line_count < max_lines_per_file {
                    cur_hunk.lines.push(DiffLine {
                        kind: DiffLineKind::Del,
                        old_no: Some(old_no),
                        new_no: None,
                        text: rest.to_string(),
                    });
                    file_line_count += 1;
                } else {
                    cur_file.truncated = true;
                }
                old_no += 1;
            } else if line.starts_with(' ') || line.is_empty() {
                let text = if line.is_empty() {
                    String::new()
                } else {
                    line[1..].to_string()
                };
                if file_line_count < max_lines_per_file {
                    cur_hunk.lines.push(DiffLine {
                        kind: DiffLineKind::Ctx,
                        old_no: Some(old_no),
                        new_no: Some(new_no),
                        text,
                    });
                    file_line_count += 1;
                } else {
                    cur_file.truncated = true;
                }
                old_no += 1;
                new_no += 1;
            }
        }
    }

    StructuredDiff {
        base_branch: String::new(),
        target_ref: String::new(),
        truncated: false,
        total_files: files.len(),
        total_additions,
        total_deletions,
        files,
    }
}
