# .parley.toml 说明

放在工作文件夹的根目录，不是 Git 仓库也可以。所有字段都可以不写。

第一次写好或改过以后，要到「群设置」里看一眼内容，点「信任这份配置」才会生效；`readonly_paths`、`exclusive_resources` 和 `[parley.acceptance]` 例外，写上就生效。AI 改不了这个文件：一改就会被拦下并撤回。

```toml
[parley]
# 每轮改完文件后自动运行。退出码不是 0 就算没通过，结果会显示在卡片上，也会告诉下一轮的 AI。
test_cmd = "python check.py"
test_timeout_sec = 1800            # 默认 300，最长 14400（4 小时）

# 不许 AI 动的文件或文件夹，也可以写通配符。改了会自动恢复，改过的版本另存一份。
readonly_paths = ["raw_data/", "release_v1/", "check.py"]

# AI 用脚本驱动的其他软件。它们在干活时，这一轮不会因为“没有输出”被中断。
activity_processes = ["OpticStudio.exe"]
heartbeat_files = ["run.log"]      # 这些文件有更新，也算还在干活

# 同一时间只许一个 AI 用的软件。名字随便起，写了同一个名字的项目会互相排队，
# 动手的回合和后台任务都算；只讨论不改文件的回合不用排队。
exclusive_resources = ["zemax"]

# 不是 Git 仓库的文件夹，每轮开始前会备份，用来撤回。超出上限的文件改了就撤不回来。
backup_max_file_mb = 50
backup_max_total_mb = 200

# 安全限制
max_file_size_mb = 5.0             # Git 仓库里超过就拦下；普通文件夹里只提醒
max_deleted_files = 15             # 一轮删除超过这个数就拦下

# 验收指标，见下面
[parley.acceptance]
result_file = "results.json"
rules = ["mtf_min >= 0.40", "rms_max <= 4.5", "abs(wfno - 2.0) <= 0.005"]
```

## 按指标验收

`[parley.acceptance]` 由 Parley 检查，不由 AI 说了算。每次改完文件、每个后台任务跑完后，卡片上会列出每条规则过没过、数值是多少、比上次好了还是差了，AI 也会收到同样的结果。没达标不会自动重来，由你或裁判决定下一步。

- `result_file` 是工作文件夹里的一个 JSON 文件。
- 规则写成“数值 比较符号 数值”，比较符号可用 `>=` `<=` `>` `<` `==` `!=`。
- 数值可以是结果里的字段（`fields[0].rms`、`limits.rms`，名字里有特殊字符就加引号：`"mtf-min"`）、加减乘除、`abs()` `min()` `max()` `sqrt()`。
- 结果文件这次没有更新时会注明“是以前的数字”。

更复杂的检查写成脚本交给 `test_cmd`，不达标就返回非 0，再把脚本放进 `readonly_paths`。`test_cmd` 只在这一轮改动了文件时才会运行。

## 后台任务

命令要跑很久（仿真、训练、渲染）时，AI 会把它交给 Parley，然后先结束回复。任务有自己的卡片，可以看日志、停止；跑完后 Parley 自动叫醒那个 AI 接着干。你也可以直接说“放到后台跑”。

- 只有能动手的回合可以开。Claude 不是「全权限」时不能开。
- 默认最多跑 12 小时，AI 可以改，上限 72 小时。
- 用隔离分支时，任务在最近一次提交的单独副本里跑，不影响 AI 继续用它的工作目录；没提交进 Git 的文件不在副本里。
- 退出 Parley（不是关窗口）会停掉任务，卡片会注明。
- Claude 的 5 小时额度用到 90% 时不会自动叫醒，卡片下面会写明。
- 规则写在每个 AI 的开场说明里，更新 Parley 之前就在用的群要「清空上下文」一次，AI 才知道有这个功能。

## 已知限制

- 验收只看结果文件里的数字，AI 仍可能直接改结果文件。要防这一点，就让 `test_cmd` 每次重新算出它。
- Git 仓库里，被 `.gitignore` 忽略的文件不在检查范围内，`readonly_paths` 护不住它们。
- `node_modules`、`target`、`dist`、`build`、`.venv` 这类文件夹在普通文件夹模式下不检查、不备份。
- 「同时开发」时几个成员同时写一个文件夹，改动分不清是谁的，所以整批合成一张卡片，撤回也是一起撤。
