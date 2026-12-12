"""Unified git diff parser producing structured file/hunk/line objects for desktop UIs."""

from __future__ import annotations

import re
from typing import Any

_DIFF_HEADER_RE = re.compile(r"^diff --git a/(.*?) b/(.*)$")
_HUNK_HEADER_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@(.*)$")


def parse_unified_diff(diff_text: str, *, max_lines_per_file: int = 2000) -> dict[str, Any]:
    """Parse standard `git diff` unified output into structured files and hunks."""
    files: list[dict[str, Any]] = []
    current_file: dict[str, Any] | None = None
    current_hunk: dict[str, Any] | None = None
    old_no = 0
    new_no = 0
    file_line_count = 0
    total_additions = 0
    total_deletions = 0

    for line in diff_text.splitlines():
        m_diff = _DIFF_HEADER_RE.match(line)
        if m_diff:
            old_path, new_path = m_diff.group(1), m_diff.group(2)
            current_file = {
                "path": new_path,
                "old_path": old_path,
                "status": "M",
                "is_binary": False,
                "additions": 0,
                "deletions": 0,
                "truncated": False,
                "hunks": [],
            }
            files.append(current_file)
            current_hunk = None
            file_line_count = 0
            continue

        if current_file is None:
            continue

        if line.startswith("new file mode "):
            current_file["status"] = "A"
            continue
        if line.startswith("deleted file mode "):
            current_file["status"] = "D"
            continue
        if line.startswith("rename from "):
            current_file["status"] = "R"
            current_file["old_path"] = line[len("rename from ") :]
            continue
        if line.startswith("rename to "):
            current_file["status"] = "R"
            current_file["path"] = line[len("rename to ") :]
            continue
        if line.startswith("Binary files ") or line == "GIT binary patch":
            current_file["is_binary"] = True
            continue
        if line.startswith(("--- ", "+++ ", "index ", "old mode ", "new mode ", "similarity index ")):
            continue

        m_hunk = _HUNK_HEADER_RE.match(line)
        if m_hunk:
            old_start = int(m_hunk.group(1))
            old_lines = int(m_hunk.group(2)) if m_hunk.group(2) is not None else 1
            new_start = int(m_hunk.group(3))
            new_lines = int(m_hunk.group(4)) if m_hunk.group(4) is not None else 1
            old_no = old_start
            new_no = new_start
            current_hunk = {
                "header": line,
                "old_start": old_start,
                "old_lines": old_lines,
                "new_start": new_start,
                "new_lines": new_lines,
                "lines": [],
            }
            current_file["hunks"].append(current_hunk)
            continue

        if current_hunk is None:
            continue

        if line.startswith("\\ No newline at end of file"):
            if file_line_count < max_lines_per_file:
                current_hunk["lines"].append(
                    {"kind": "meta", "old_no": None, "new_no": None, "text": line}
                )
            continue

        if line.startswith("+"):
            current_file["additions"] += 1
            total_additions += 1
            if file_line_count < max_lines_per_file:
                current_hunk["lines"].append(
                    {"kind": "add", "old_no": None, "new_no": new_no, "text": line[1:]}
                )
                file_line_count += 1
            else:
                current_file["truncated"] = True
            new_no += 1
        elif line.startswith("-"):
            current_file["deletions"] += 1
            total_deletions += 1
            if file_line_count < max_lines_per_file:
                current_hunk["lines"].append(
                    {"kind": "del", "old_no": old_no, "new_no": None, "text": line[1:]}
                )
                file_line_count += 1
            else:
                current_file["truncated"] = True
            old_no += 1
        elif line.startswith(" ") or line == "":
            if file_line_count < max_lines_per_file:
                current_hunk["lines"].append(
                    {"kind": "ctx", "old_no": old_no, "new_no": new_no, "text": line[1:] if line else ""}
                )
                file_line_count += 1
            else:
                current_file["truncated"] = True
            old_no += 1
            new_no += 1

    return {
        "files": files,
        "total_files": len(files),
        "total_additions": total_additions,
        "total_deletions": total_deletions,
    }
