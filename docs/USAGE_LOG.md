# 用量诊断日志（usage-events.jsonl）

位置：`<PARLEY_HOME>\data\logs\usage-events.jsonl`。你的机器上是 `D:\agent\Parley\data\logs\usage-events.jsonl`。超过 20 MB 时，当前文件改名为 `usage-events.1.jsonl`，再开一个新文件。

每行一条 JSON，都带 `ts`（UTC 时间）和 `kind`。写日志出错时不会影响对话本身。

起因：2026-12-14 那次额度一下子用光，只能靠每条消息的原始 CLI 日志一点点去还原，而那些日志跟着消息走，删消息时会一起删掉（见 `REVIEW_2026-12-14.md`）。

## 记录的事件

| kind | 什么时候写 | 主要字段 |
|---|---|---|
| `room_turn` | 群里每一轮回复结束（所有成员） | `room_id`、`msg_id`、`vendor`、`model`、`effort`、`mode`（readonly / write）、`auto_round`（0 = 你发起的，≥1 = 自动接力）、`status`、`resumed_session`（是否续接了已有会话）、`session_id`，以及下面的用量字段 |
| `job_turn` | 委派 / 咨询 / 审查任务的每一轮 | `job_kind`、`job_id`、`vendor`，以及下面的用量字段 |
| `compaction` | 每次压缩或换会话（后台闲置压缩、手动 `/compact`、限额重试前换会话） | `trigger`（idle / manual / forced）、`mode`（native_compact / rollover / native_failed / noop）、`freed_tokens`、`context_after`、`duration_sec`、`quota_five_hour`、`message` |
| `rollover` | 轮次开始时自动换新会话 | `reason`（cache_expired = 闲置超过缓存时效 / threshold = 超过设置里的上限）、`context_before`，以及 `idle_minutes` 或 `threshold` |
| `permission_prompt` | Claude Code 弹出工具权限确认，Parley 自动选了 Yes | `session_id`、`answered_by`（hook = 钩子直接放行 / keyboard = 弹窗出现后按回车）、`text`（工具名和完整命令，最多 4000 字） |
| `blocked_dialog` | 其他弹窗（登录、额度、信任文件夹等）打断了这一轮 | `session_id`、`text`（弹窗全文） |
| `quota_brake` | 自动接力因 Claude 5 小时额度 ≥ 90% 跳过 Claude | `quota_five_hour`、`quota_resets_at`、`reply_to_msg_id` |

用量字段（`room_turn` 和 `job_turn` 都有）：

- `api_calls`：这一轮向模型发了几次请求（Claude）
- `input_tokens`：Claude 的这个数已经包含写入缓存的部分
- `cache_read_tokens`、`cache_creation_tokens`、`output_tokens`
- `context_tokens`：这一轮最后一次请求的上下文大小
- `session_cost_usd`：Claude Code 自己报的标价费用。**续接的会话会累计**，单轮费用 = 本轮减去同一 `session_id` 上一轮
- `quota_five_hour_start` / `quota_five_hour_end` / `quota_resets_at`：这一轮期间 Claude 报的 5 小时额度占比（0～1）和重置时间（Unix 秒）。这个读数会滞后一次请求
- `ok`、`timed_out`、`duration_sec`、`error_kind`、`error`（截断到 200 字）

## 常用分析

- **哪一轮最费额度**：同一个账号下，按时间排序后，看每一轮 `quota_five_hour_end` 比上一轮涨了多少。
- **每 1% 额度换来多少活**：用单轮费用（`session_cost_usd` 的差值）除以额度涨幅。2026-12-14 实测：以读缓存为主时约 $0.33～0.36 / 1%，以写入缓存为主时约 $0.19 / 1%。
- **上下文有没有越滚越大**：看同一 `session_id` 的 `context_tokens` 变化，再配合 `compaction` 和 `rollover` 事件，就能知道什么时候压缩过、什么时候换过会话。
- **自动接力花了多少**：把 `auto_round ≥ 1` 的 `room_turn` 单独加总。
