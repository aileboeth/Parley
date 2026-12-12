# Parley Frontend & Tauri 2 Desktop Handoff

> **Role Split**: Antigravity owns the local Python backend (`server/`) and zero-dependency CLI (`cli/parley.py`). **Claude owns the Tauri 2 desktop shell and the entire frontend UI.**
>
> **Design Note**: The user specifically noted aesthetic fatigue with the TableZero ivory editorial theme — discuss a fresh desktop visual direction with the user first (`discuss-design-first`) before designing the UI.

---

## 1. Runtime Layout & Tauri 2 Sidecar Integration

- **Repository**: `D:\agent\antigravity\parley`
- **Data Home (`PARLEY_HOME`, default `D:\agent\parley`)**:
  - `config.toml` — global editable settings (`vendor_ports`, `vendor_models`, `routing_table`)
  - `data\parley.db` — SQLite WAL (`repos`, `jobs`, `job_turns`, `worktree_slots`, `events`)
  - `data\jobs\<job_id>\turn_<n>.jsonl` & `blocked.patch`
  - `worktrees\<repo_slug>\<vendor>` — 1 fixed worktree per `(repo, vendor)`
  - `hooks\pre-push` — global seat-only push blocker (never touches target repos)
  - `claude-home\` — isolated `CLAUDE_CONFIG_DIR` (env-block synced, hooks stripped)

### Launching & Stopping the Backend from Tauri 2
Start the backend child process (without inheriting an open terminal window):
```text
D:\agent\antigravity\parley\.venv\Scripts\python.exe -X utf8 -m server.app --host 127.0.0.1 --port 8766 --allow-shutdown
```
- **Optional Auth**: Set `PARLEY_TOKEN=<random_hex>` in the backend process env. When set, every HTTP endpoint (except `/api/v1/health`) accepts `Authorization: Bearer <token>` or `X-Parley-Token: <token>`, and WebSocket accepts `?token=<token>`. When unset (local dev), loopback requests work without a token.
- **CORS / Origins already allowed**:
  - `http://127.0.0.1:*`, `http://localhost:*`, `http://[::1]:*`
  - `http://tauri.localhost`, `https://tauri.localhost`, `tauri://localhost`
- **Readiness probe**: Poll `GET http://127.0.0.1:8766/api/v1/health` until `200 OK` (`{"ok": true, ...}`).
- **Clean exit**: On Tauri app quit, call `POST http://127.0.0.1:8766/api/v1/system/shutdown` (enabled by `--allow-shutdown`), then reap the child PID if still alive after 2s.
- **Dev isolation (never touch user data while testing UI)**:
  Launch a dedicated backend with `PARLEY_HOME=<temp_dir>` and `--port 8799`.
- **Important proxy note**: User's Windows environment has `HTTP_PROXY=http://127.0.0.1:7890` and empty `NO_PROXY`. In Rust (`reqwest`), build the loopback client with `.no_proxy()`. In WebView2, fetch `http://127.0.0.1:8766` directly (never `localhost`, which can resolve to `::1`).

---

## 2. REST API Surface (`/api/v1/*`)

Interactive OpenAPI schema is also live at `http://127.0.0.1:8766/docs`.

### System, Diagnostics, Quota & Settings

| Method & Path | Purpose | Key Request / Response |
| :--- | :--- | :--- |
| `GET /api/v1/health` | Sidecar readiness & counters | `{ok, version, pid, parley_home, ws_url, head_seq, active_jobs, total_jobs}` |
| `GET /api/v1/doctor` | Vendor binary paths, Claude isolated login status + 1-line login cmd, Codex `config.toml` active model (sanitized), proxy env, worktree slots | `{parley_home, hooks_pre_push, claude_env_sync, proxy_env, vendors: {claude, codex, agy}, slots, routing_table}` |
| `GET /api/v1/usage?refresh=false&repo_path=...` | Cached `agy usage` quota rows + Parley local token & cache hit telemetry | `{agy: {available, fetched_at, quotas: [{group, metric, value, remaining_pct, resets_at}], error}, local_stats}` |
| `GET /api/v1/stats?repo_path=...` | Per-vendor job count, test pass/fail, tokens, `cache_hit_ratio` | `{total_jobs, vendors: {claude, codex, agy}}` |
| `GET /api/v1/settings` | Global settings snapshot (`config.toml`) | `{parley_home, host, port, vendor_ports, vendor_models, routing_table}` |
| `PUT /api/v1/settings` | Update & save global settings | Body: `{vendor_ports?, vendor_models?, routing_table?}` |
| `POST /api/v1/system/shutdown` | Clean daemon shutdown (`--allow-shutdown`) | `{shutting_down: true, pid}` |

### Repositories & `.parley.toml`

| Method & Path | Purpose | Key Request / Response |
| :--- | :--- | :--- |
| `GET /api/v1/repos` | List registered repos with live git state & `.parley.toml` | `{repos: [{repo_id, name, path, exists, live: {current_branch, head_sha, is_dirty, dirty_files, parley_branches, has_parley_toml, slots}, config}]}` |
| `POST /api/v1/repos` | Register & validate a local git repo | Body: `{path, name?}` |
| `GET /api/v1/repos/{repo_id}` | Single repo detail + live git status | Same as item above |
| `DELETE /api/v1/repos/{repo_id}` | Unregister repo (never deletes files on disk) | `{deleted: true, repo_id}` |
| `GET /api/v1/repos/{repo_id}/config` | Read parsed `.parley.toml` (or defaults) | `{repo_id, path, has_parley_toml, config}` |
| `PUT /api/v1/repos/{repo_id}/config` | Write validated `.parley.toml` cleanly | Body: `RepoConfigUpdateRequest` (`test_cmd`, `bootstrap_files`, `max_deleted_files`, `max_file_size_mb`, `lockfiles`, `install_cmds`, `vendor_models`, timeouts...) |
| `GET /api/v1/repos/{repo_id}/files?q=&limit=300` | Tracked files via `git ls-files` for UI `@files` picker | `{repo_id, path, files: string[], count}` |

### Dispatch (`delegate` / `consult` / `review` / `wait`)

| Method & Path | Purpose | Key Request / Response |
| :--- | :--- | :--- |
| `POST /api/v1/delegate` | Start a new coding job (`parley/<job_id>`) or resume an existing job (`job_id`) | Body: `{vendor, repo_path, task, user_verbatim?, job_id?, base_branch?, allowed_paths?, model?, effort?, timeout_sec?}` → returns `Job` |
| `POST /api/v1/consult` | Parallel read-only blind consultation across multiple vendors | Body: `{vendors: ["codex","agy"], repo_path, question, user_verbatim?, files?, model_overrides?, timeout_sec?}` → `{group_id, job_ids, jobs}` |
| `POST /api/v1/review` | Cross-vendor read-only review of a delegate job's diff + test output | Body: `{target_job_id, reviewer, instructions?, model?, timeout_sec?}` → returns `Job` |
| `POST /api/v1/wait` | Server-side event wait (mainly used by `parley wait`) | Body: `{job_ids, mode: "all"|"any", timeout_sec}` → `{done, mode, jobs}` |

### Consult Groups, Jobs, Structured Diff, Merge Preview & Actions

| Method & Path | Purpose | Key Request / Response |
| :--- | :--- | :--- |
| `GET /api/v1/consults?repo_path=&limit=30` | List consult groups with all vendor jobs embedded | `{consults: [{group_id, repo_path, question, user_verbatim, jobs}]}` |
| `GET /api/v1/consults/{group_id}` | Single consult group for side-by-side verbatim comparison | `{group_id, repo_path, question, user_verbatim, files, jobs}` |
| `GET /api/v1/jobs?ids=&group_id=&repo_path=&kind=&status=&limit=50` | Filtered job list | `{jobs: Job[]}` |
| `GET /api/v1/jobs/{job_id}?log_tail=60` | Full job detail + `turns[]` + linked `reviews[]` + parsed `log_tail[]` | `Job` + `{turns, reviews, log_tail: [{raw, parsed}]}` |
| `DELETE /api/v1/jobs/{job_id}` | Delete non-running job record from history | `{deleted: true, job_id}` |
| `GET /api/v1/jobs/{job_id}/log?tail=120&turn_no=` | Tail raw + parsed lines for latest or specific turn | `{job_id, vendor, status, lines, parsed_lines}` |
| `GET /api/v1/jobs/{job_id}/diff?format=structured\|raw` | File/hunk/line JSON diff (`structured`, default) or raw unified diff (`raw`) | See Section 4 |
| `GET /api/v1/jobs/{job_id}/patch` | Raw text of `blocked.patch` when a job was safety-blocked | `text/plain` |
| `GET /api/v1/jobs/{job_id}/merge-preview` | Non-destructive `git merge-tree` dry-run conflict & dirty-main check | `{target_branch, branch_name, main_is_clean, dirty_files, has_conflicts, conflict_files, can_merge}` |
| `POST /api/v1/jobs/{job_id}/merge` | Merge `parley/<job_id>` into clean main repo | Body: `{no_ff: true, cleanup_session: false, delete_branch: false}` |
| `POST /api/v1/jobs/{job_id}/cleanup` | Permanently clean up native vendor session (`claude purge` / `codex delete --force` / `agy conversations clean`) | `{cleaned: bool, ...}` |
| `POST /api/v1/jobs/{job_id}/cancel` | Cancel queued/running job & terminate Win32 Job Object tree | `{job_id, cancel_requested: true}` |
| `POST /api/v1/jobs/{job_id}/unblock` | Resolve safety-blocked job | Body: `{action: "discard" \| "apply_patch"}` |
| `GET /api/v1/slots?repo_path=` | List fixed worktree slots & quarantine states | `{slots: [...]}` |
| `POST /api/v1/slots/clear-quarantine` | Manually clear slot quarantine flag | Body: `{repo_path, vendor}` |

---

## 3. Real-Time WebSocket Protocol (`WS /ws/events`)

Connect to `ws://127.0.0.1:8766/ws/events` (optional query params: `since_seq=<int>`, `job_id=<id>`, `token=<token>`).

1. Immediately on connect, server sends:
   ```json
   {"type": "hello", "version": "0.1.0", "head_seq": 42, "job_id_filter": null}
   ```
2. If `since_seq` was passed and `< head_seq`, server replays all durable milestone events with `seq > since_seq` in order.
3. Live event frames:
   - **Durable milestones** (`seq` is a positive integer persisted in SQLite):
     - `job.created`: `{seq, ts, type, job_id, payload: {job}}`
     - `job.turn_started`: `{seq, ts, type, job_id, payload: {job_id, turn_no, vendor, branch_name?}}`
     - `job.safety_warning`: `{seq, ts, type, job_id, payload: {job_id, warnings: string[]}}`
     - `job.safety_blocked`: `{seq, ts, type, job_id, payload: {job_id, hard_blocks: string[], blocked_patch_path}}`
     - `job.test_started`: `{seq, ts, type, job_id, payload: {job_id, cmd}}`
     - `job.test_finished`: `{seq, ts, type, job_id, payload: {job_id, exit_code, output_tail}}`
     - `job.status_changed`: `{seq, ts, type, job_id, payload: {job_id, old_status?, new_status, vendor?, summary?, job?}}`
     - `job.merged`: `{seq, ts, type, job_id, payload: {job_id, merged, merge_commit, branch, job}}`
     - `job.cleaned`: `{seq, ts, type, job_id, payload: {job_id, vendor}}`
     - `repo.updated`: `{seq, ts, type, job_id: "", payload: {action, repo_id, path?}}`
     - `slot.updated`: `{seq, ts, type, job_id: "", payload: {repo_path, vendor, quarantined}}`
   - **High-frequency live log stream** (`seq: null`, `stream_seq: int`, not written to SQLite `events`):
     - `job.log_line`:
       ```json
       {
         "seq": null,
         "stream_seq": 108,
         "ts": "2026-12-12T08:30:00+00:00",
         "type": "job.log_line",
         "job_id": "j_1a2b3c4d",
         "payload": {
           "job_id": "j_1a2b3c4d",
           "turn_no": 1,
           "vendor": "claude",
           "line_no": 14,
           "parsed": {"kind": "tool_use", "tools": ["Edit"], "text": "tool: Edit"},
           "raw": "{...}"
         }
       }
       ```
   - **Keepalive**: Server sends `{"type": "ping", "head_seq": 42}` every 20s idle; client may send `"ping"` and receive `{"type": "pong", "head_seq": 42}`.

---

## 4. Structured Diff Schema (`GET /api/v1/jobs/{job_id}/diff?format=structured`)

```json
{
  "base_branch": "main",
  "target_ref": "parley/j_1a2b3c4d",
  "truncated": false,
  "total_files": 2,
  "total_additions": 45,
  "total_deletions": 8,
  "files": [
    {
      "path": "server/auth.py",
      "old_path": "server/auth.py",
      "status": "M",
      "is_binary": false,
      "additions": 30,
      "deletions": 8,
      "truncated": false,
      "hunks": [
        {
          "header": "@@ -10,5 +10,9 @@ def verify():",
          "old_start": 10,
          "old_lines": 5,
          "new_start": 10,
          "new_lines": 9,
          "lines": [
            {"kind": "ctx", "old_no": 10, "new_no": 10, "text": "    if not token:"},
            {"kind": "del", "old_no": 11, "new_no": null, "text": "        return False"},
            {"kind": "add", "old_no": null, "new_no": 11, "text": "        raise AuthError()"}
          ]
        }
      ]
    }
  ]
}
```

---

## 5. Job Lifecycle States & Structured Payloads

- **Job statuses**: `queued` → `running` → `awaiting_review` (delegate) / `completed` (consult, review) / `blocked` (safety block or agent reported `blocked`/`needs_input`) / `failed` / `cancelled` → `merged` (delegate after merge).
- **Graceful fallback**: `job.structured` is `null` if a vendor CLI failed strict JSON schema output; fall back to `job.raw_text` / `job.summary` + `diff_stat` without treating the job as failed.
- **Consult verbatim rule**: Never summarize or paraphrase `consult` outputs in the UI — display each vendor's `structured` (or `raw_text`) side-by-side verbatim alongside `user_verbatim`.
