# 会话、数据与故障处理

在项目目录运行 `codepursuit resume`，忘了项目在哪儿就用 `codepursuit resume --all`。用 ↑↓ 选择会话，按 F3 预览。确认是要找的任务后，按 Esc 返回列表，再按 Enter 打开。

[回退修改](#回退受管修改) · [查执行记录](#查找历史和执行记录) · [备份与恢复](#备份与恢复原生数据) · [删除会话](#删除会话与清理残留) · [按错误码排查](#error-index)

## 会话历史与项目文件

**打开昨天的会话，看到的仍是今天的代码。** 会话保存对话、设置、草稿和执行记录。切换会话或从旧请求分支时，共用同一个工作区的会话都能看到最新文件。

CodePursuit 用文件工具创建、修改、删除或移动文件时，会保存版本和回退所需的内容。这些操作称为**受管修改**。检查点只能用来回退这类修改。空目录、命令和外部编辑器的写入、Git 暂存区及远端操作需用原工具或备份处理。

下文的 `SESSION_ID` 等大写标记要换成实际值。把 `CONFIG` 或 `/absolute/config.json` 换成 `init` 或 `/status` 显示的配置路径。路径含空格时加引号。

## 新建与恢复会话

在已初始化项目的根目录或子目录选一条命令。

```bash
codepursuit                    # 打开配置指定的默认会话
codepursuit new                # 新会话，使用全屏界面
codepursuit new --cli          # 新会话，使用行式 CLI
codepursuit resume             # 选择这个项目的会话
codepursuit resume SESSION_ID  # 直接打开指定会话
```

`new` 采用配置中的模型和回复语言，草稿、队列和持续目标（Goal）都是空的。**记下启动时显示的续作命令。** 下次直接运行 `codepursuit` 会打开默认会话。

- 数据库尚未创建时，第一次 `new` 会建立默认会话，退出后可用 `run` 继续。
- 数据库已经存在时，`new` 分配新 ID，配置中的默认 ID 不变。即使删光了会话也一样。删掉默认会话后，`doctor` 和 `run` 会报告找不到该 ID。用 `resume` 选择已有会话，或用 `new` 另建。

全屏界面和选择器要求标准输入、输出都连接终端，`new --cli` 只要求终端输入。脚本续作要提供已有会话 ID，通过管道传入非空正文。`--json` 要求非终端输入。

```bash
printf '%s\n' '继续剩余检查并说明结果' | \
  codepursuit resume --config /absolute/config.json SESSION_ID --json
```

检查退出码和返回视图中的 `runtime.turn.turn_id`。如果上一轮仍在等待审批、回答或恢复，`resume --json` 会返回原轮次并退出 4。管道里的文字没有提交。先在原会话处理待办事项，再决定是否发送。

看到 `resume.incompatible_drift` 时，核对原来的服务连接、配置和工作区。如果只有 MCP 配置变化，关闭占用数据库的实例后，用 `codepursuit mcp reload --config CONFIG SESSION_ID` 更新绑定。

### 给会话命名

在 CLI 或 TUI 输入 `/rename 修复付款回调`，用 `/rename` 查看名字，`/rename --clear` 清除。名字限单行，最多 200 个 Unicode 字符，去除首尾空白，不能含控制字符。重名时用项目路径和 ID 区分。

名字只在本地整理会话时使用，不发送给模型。改名保留 ID、历史、草稿、附件和队列。新建、分支时默认未命名，备份会保留已有名字。

### 跨项目查找

```bash
codepursuit sessions list --all
codepursuit resume --all
```

第一条命令只读列出默认配置下的项目与会话，第二条打开跨项目选择器。TUI 可输入 `/resume --all`，或在会话选择器按 Ctrl+A。项目离线或配置损坏时，先看列表中的原因，其他项目仍可选择。手工配置用 `codepursuit resume --config /absolute/config.json` 单独打开。

### 按上次进度找会话

假设几个项目都在做结算，你只记得最近让其中一个改用 stdin，还留了一份草稿。

1. 运行 `codepursuit resume --all`，输入 `checkout stdin has:draft`。`checkout` 可匹配项目路径，`stdin` 可匹配最近的请求。`has:draft` 只选有草稿的会话，单独输入 `draft` 也会匹配名字或请求。
2. 用 ↑↓ 选择。最近执行过的会话排在前面。按 F3 核对项目、会话名、ID、模型和待办状态。预览显示最近的请求和同一轮最后保存的回复，各最多 2048 个字符。首条本地请求最多显示 8192 个字符，相同的请求文字只展示一次。
3. 看 `Last recorded check`。这是本会话最后记录的 `verification.run`，可能早于当前修改。`background · running` 表示正在运行，`failed · exit 7` 表示失败。`exit unknown` 表示没有退出码，`no conclusion` 表示无法判断结果。
4. 用 ↑↓、PgUp/PgDn 或 Home/End 阅读。按 Esc 或 F3 回到原筛选和选中行，**在列表里按 Enter** 打开。预览只读本地记录。打开会话不请求模型，配置了 HTTPS MCP 时可能联网获取工具目录。

搜索不区分大小写，按空白分词，每个词都要匹配。可查名字、模型、会话 ID、父会话和父检查点 ID、状态、首问和最近请求各自的前 240 个字符。跨项目还可查工作区路径。搜索不含草稿和队列正文。Goal 自动发起的任务不会替换最近的用户请求。

列表按页读取，页头显示进度。每个项目的列表与预览共用打开时的快照。要看刚发生的变化，关掉列表再打开。

### 在界面内切换

TUI 用 Ctrl+N 或 `/new` 新建，Ctrl+P 或 `/resume` 选会话。行式 CLI 的 `/resume` 列出会话，`/new` 新建。两种界面都可用 `/resume SESSION_ID` 直接切换。

新建、切换、分支或回退前，先等当前工作结束。用 `/tasks` 查看后台任务。如需提前停止某一项，用 `/tasks stop TASK_ID`，再看结果是否已保存。

改过配置文件后，`/new` 和 Ctrl+N 仍沿用已加载的配置。输入 `/config` 对照当前设置和磁盘配置。`/config keep` 保持当前会话，`/config new` 按刚才的预览新建。准备失败时仍留在原会话。另从终端启动 `codepursuit new` 会重新读配置文件。

### 重开后继续工作

| 之前在做什么 | 重新打开后 |
|---|---|
| 写草稿或编辑恢复项 | 正常切换或退出会保存草稿并把编辑副本合回原项。异常退出后以最近保存的版本为准。用 `/draft` 找回未发输入，用 `/attach` 核对附件 |
| 排队等待发送 | 队列保持暂停。用 `/queue` 核对顺序，`/queue show ID` 查看内容，`/queue send` 继续 |
| 运行后台任务 | 用 `/tasks` 查记录。重开不会重新启动进程 |
| 推进 Goal | 关闭进程会暂停目标，保留累计用量。用 `/goal status` 核对进度，按需调整预算。要继续原轮次，先用 `/goal resume` 恢复，再回答或审批 |
| 等待回答或审批 | 若原问题仍在，重新输入未提交的答案。若仍待本地审批，TUI 按 F2，CLI 输入 `/approval` |

**退出方式会影响能否继续原轮次。** TUI 等待回答或本地审批时，Ctrl+Q 会中断本轮，恢复 Goal 也不会重开这一轮。在 `External approval` 或 `Review only` 卡片上，Ctrl+Q 会保留待审批请求并退出。

## 从历史请求分支

要从当前进度试另一种做法，等会话空闲后输入 `/fork`。新会话继承已经接纳的历史和设置。要重做较早的请求，请按下面的步骤选起点。

1. 用 `/fork --from` 查看可选请求。TUI 显示选择器，CLI 按时间从早到晚编号。输入 `/fork --from 2` 可选第二条请求。每轮只列最初的问题。
2. 记下提示中的父会话和新会话 ID。新会话只继承选定请求之前的历史，选中的请求与附件选择成为未发送的草稿。先检查草稿再发送，整文件附件按发送时的当前文件读取。原会话已有的草稿和队列留在原处。
3. 用 `/rename 备用方案` 给分支命名。以后在同一项目用 `/resume 父会话ID` 继续原任务。跨项目遇到同名会话时，用 `codepursuit sessions list --all` 核对项目和 ID。

**分支共用项目文件。** 切回父会话后，用 `/changes` 检查分支留下的改动。写入所依据的文件版本已过期时，先让模型重读，再按当前内容修改。删除分支也会保留项目文件。

用量按各会话发起的模型请求分别统计。继承历史不会再次计入旧请求的用量，后续发送历史作为上下文时，服务仍可能计入新请求的输入用量。

## 回退受管修改

在开始修改前，用 `/checkpoint` 记下检查点 ID。要回退时，先处理正在运行的任务。**应用回退会改写共用的项目文件。** 原会话保留完整历史，恢复后的子会话沿用检查点之前的对话。

1. 用 `/changes`、`/changes --staged` 检查当前工作区和暂存区，另存需要保留的改动。
2. 输入 `/rewind` 预览，或用 `/rewind --to CHECKPOINT_ID` 指定检查点。逐项查看 `Change` 列出的文件、`Blocker` 指出的冲突和 `Limitation` 提示的范围。停在预览即可取消。
3. 核对完毕后，在 TUI 先按 Esc 关闭预览。输入 `/rewind --apply` 应用。程序会重新核对刚才的计划和文件版本。计划或会话发生变化时，重新预览再决定。

### 在终端单独回退

关闭使用同一数据组的会话界面。第一条命令在修改前运行，第二条在需要回退时运行。

```bash
codepursuit checkpoint --config /absolute/config.json SESSION_ID
codepursuit rewind --config /absolute/config.json --to CHECKPOINT_ID SESSION_ID
```

核对预览，将同一次输出中的 `Preview ID` 填入 `PREVIEW_ID`，保持配置、会话和检查点一致。

```bash
codepursuit rewind --config /absolute/config.json --to CHECKPOINT_ID \
  --apply --confirm-scope PREVIEW_ID SESSION_ID
```

如果缺少确认值，或会话版本、恢复进度、计划有变化，命令退出 4 并显示当前预览。成功后用结果中的子会话 ID 运行 `codepursuit resume --config /absolute/config.json CHILD_SESSION_ID`。

### 中断后继续回退

多个文件会依次恢复。中断后保留原会话，先别发新任务。

1. 关闭使用同一数据库的实例，对原会话和同一检查点重新预览。核对已有子会话、已恢复路径和剩余操作。
2. 检查 `Check previous write` 标出的文件。上次写入可能已经生效。程序会在继续前核实实际状态。已恢复且后续不再用到的文件可以保留新修改，移动操作还依赖的路径仍会核对。
3. 确认新预览后，用新的 `Preview ID` 继续。结果记在原来的子会话中。完成后再预览只显示已有结果。若无法判断文件是否已恢复后又被删除，程序会停下。保留现场，核对子会话和磁盘文件。

独立命令的 JSON 版本为 4。`preview_id` 是本次确认所需的值，`existing_child_session_id` 标出已有子会话。`completed_paths` 列出预览时已恢复的路径。`changes` 列出剩余操作，其中 `requires_reconciliation` 为 `true` 表示需要核实先前的写入。已结束的回退及本次应用的最终结果见 `outcome`。发生冲突或需要人工恢复时，命令退出码为 4。

### 保留两次受管操作之间的修改

例如，助手把文件从 A 改为 B，你改成 C，助手重读后又在 C 上追加了 D。退回 A 会覆盖你的修改。预览会列出 B 和 C 的长度、普通权限和 SHA-256 摘要前缀，并阻止整次回退。文件被删除时，对应一侧显示 `absent`。移动会同时核对源和目标。JSON 的 `blockers` 中的 `intervening_change` 用 `previous_result` 和 `next_base` 标出这两个版本。

如果在第一次受管修改之后、第二次之前建过检查点，改用它的 ID 重新预览。这样可以只撤掉 D，保留 C。没有合适的检查点时，先保留工作区里的 C+D，再取回 C 对照合并。在独立命令预览中找到 `--copy-before` 后的 ID，或读取 JSON 中的 `copy_before`。把下面的 `COPY_ID` 换成该 ID。

```bash
saved=$(mktemp -d) &&
codepursuit rewind --config /absolute/config.json --to CHECKPOINT_ID \
  --copy-before "COPY_ID" SESSION_ID > "$saved/before" &&
printf '已保存到 %s\n' "$saved/before"
```

命令成功后，新文件包含 C 的原始字节。请对照预览核对权限。若命令失败，重定向可能已经创建了空文件。断点处文件不存在或备份标为敏感时，`copy_before` 为 `null`。另存副本后，原计划仍会阻止覆盖。

遇到 `OutcomeUnknown` 或 `RecoveryRequired`，先[核对实际文件与恢复记录](#outcome-unknown)。

## 查找历史和执行记录

在原会话用 `/status` 看设置、上下文和用量。要找发过的请求，用 TUI 的 Ctrl+R。要找报错或回复，用 Ctrl+F 或 `/search not_found` 搜索已保存消息和工具详情。搜索不区分大小写。行式 CLI 按发生顺序列出最近 20 个命中行，长行只显示命中附近的片段。

### 在 TUI 回读和复制

按 Ctrl+F 输入片段，用 ↑↓ 切换命中，终端光标随选中行移动。继续输入或退格时光标回到搜索词。按 Enter 阅读原文，再用方向键、PgUp/PgDn 或滚轮查看前后文。阅读时保留进入时的内容，后台继续接收回复。按 n 或 N 跳到下一处或上一处，按 `/` 回到搜索并刷新，Esc 回到原对话位置和草稿。

复制跨屏代码时，在原文里按住 Shift 用方向键或 PgUp/PgDn 扩选，也可以按住鼠标左键，滚动后继续拖选。按 Ctrl+C 向终端发送复制请求。未选择文字时复制光标所在的整条消息。代码缩进、Markdown 表格和链接保留原样，屏幕折行不计入正文。每次最多 128 KiB，超出时会提示分段选择。

终端不会回报剪贴板结果。请粘贴核对。请求失败时选区仍在，可再次按 Ctrl+C，或缩小选区分段复制。

要看命令输出，按 Ctrl+O 查看活动详情。在进程工具详情中按 `o` 打开保留的输出，`s` 切换标准输出和错误流，`n` 或 `p` 翻页。

### 从另一终端查看

```bash
codepursuit sessions list --config /absolute/config.json
codepursuit sessions show --config /absolute/config.json SESSION_ID
codepursuit inspect --config /absolute/config.json SESSION_ID
```

`list` 列出 ID、名字或请求描述、游标（cursor）、版本（revision）和分支关系（lineage）。`show` 查看会话绑定、运行状态与来源。`inspect` 读取已保存的 `ProductView`、工具结果与恢复记录。任务还在运行时也可用 `inspect` 查看已保存的进度。

调查和编码子任务各有自己的历史。从父任务结果或 `/tasks TASK_ID` 复制**子会话 ID**，在另一终端查看。

```bash
codepursuit inspect --config /absolute/config.json --research RESEARCH_SESSION_ID
codepursuit inspect --config /absolute/config.json --coding CODING_SESSION_ID
```

### 在本机核对失败的步骤

等待回复时，可在另一终端运行第一条命令。任务结束后，用其余命令对照用量、文件修改和检查结果。把 `pricing.py` 换成项目内的相对路径。

```bash
codepursuit inspect --config CONFIG --json SESSION_ID
codepursuit inspect --usage --config CONFIG --json SESSION_ID
codepursuit changes --history --path pricing.py --config CONFIG --json SESSION_ID
codepursuit changes --check-files --config CONFIG --json SESSION_ID
```

1. 在 `items` 中按 `content.kind=user` 和 `content.value.text` 找到原文，记下 `content.value.turn_id`。等待时 `current_attempt.outcome` 为空表示尚无结果。结束后核对 `attempt_id` 和 `terminal_cause`，未发送或响应被拒时分别看 `dispatch_not_started` 和 `response_rejection`。
2. 用 `turn_id` 和 `attempt_id` 对照用量报告的 `requests` 与工具记录。定位 `managed_history` 里的操作时一起核对 `attempt_id` 和 `tool_call_id`，不同请求可能复用同一个工具调用 ID。
3. 若前后两次检查都选了同一文件，在 `verifications` 各项的 `file_baseline.files` 中比较上一次的 `after.read_version` 和下一次的 `before.read_version`。
4. 最后一条命令比较最近一次检查和磁盘现状。`current_vs_after` 为 `same` 表示文件与检查结束时一致。加 `--list` 查历史，再将它换成 `--attempt ATTEMPT_ID --effect EFFECT_ID` 复查某一次。

这些输出和截图可能包含原话、路径或源码。请留在本机，需要协助时用 `export --diagnostic --preview` 预览诊断报告。

<a id="history-tools"></a>
### 让助手核对当时的原文

> 上次我拒绝那条命令时，具体要求保留什么？请查原记录。

即使上下文已经压缩，主会话仍可在 Build 或 Plan 模式下查询历史。历史工具只读本地记录，请助手查证会调用模型。

`history.list` 按新到旧列出来源，默认 10 项，最多 20 项。可用 `kind` 筛选。每页只搜索有限范围，即使没有命中，只要返回 `next_before` 就可用它作为下一页的 `before`（不含该位置）。要查摘要覆盖的原文，从 `covered_ledger_entries` 开始。

用 `ledger_index` 和 `source_id` 调用 `history.read`，按 `next_offset` 续读同一条 UTF-8 JSON 记录，默认每页 4096 字节，最多 8192 字节。

| `kind` | 能找回的内容 | 怎么核对 |
|---|---|---|
| `user`、`assistant` | 原始输入、已提交的公开回答 | 按轮次、请求和回答条目区分同轮的多段回复。附件只列元数据 |
| `approval`、`question` | 已确认的拒绝理由，已答问题的原文、选项及答案 | 只列带说明的拒绝。新操作仍需按当前规则审批 |
| `verification`、`process` | 已结算的检查、前台命令的原参数、结果和输出引用 | `settled` 表示已记录结果，仍要看退出状态。用原 `attempt_id`、`effect_id` 和流名调用 `process.output.read` 取保留输出 |
| `file` | 成功的 `workspace.read`、`git.read_file`、`reference.read` 文本片段 | 看原路径、版本、提交与 blob、参考根 ID、范围和裁剪标记。只包括当时返回的部分 |
| `web`、`mcp` | 成功保存的原网页、保留全文的 MCP 结果（含失败诊断） | 用原调用身份交给 `web.read` 或 `mcp_result.read`，离线时也可取回 |
| `research` | `foreground_answer` 或 `background_launch` | 后台先用 `task_id` 查询 `agent.research.status`，再凭 `result_source` 让 `agent.research.read` 读回答 |
| `coding` | `foreground_checks` 或 `background_launch` | 后台先查 `agent.coding.status`，再像前台一样用 `verification_source` 调用 `agent.coding.check.read` 和 `agent.coding.output.read` |

后台的 `launch_state=accepted` 表示当时已接纳启动，`result_available` 表示保存了启动结果。子任务最终状态要另查。分支能查继承范围内的输入、回答、检查和可见来源，调查和编码只列本会话发起的调用。敏感参数、路径和正文按记录类别省略。

需要重看用户发过的图片时，用同一组 `ledger_index`、`source_id` 和附件数组中从 0 开始的 `attachment_index` 调用 `history.image.read`。Responses、Messages 或 GenerateContent 可把保存在内容库（CAS）的原图送给本次模型，每次一张，每张最多 4 MiB。源文件改动或删除后仍取原图，内容库缺失时会报错。

## 导出可读记录

需要他人协助排障时，优先用 `--diagnostic`。报告先给出当前轮状态、这一轮最后一次模型尝试的序号和已知终态分类，再列出全会话的模型尝试次数、工具提案数和固定诊断码。报告省略会话 ID、项目路径、问题与回答、附件和补丁、子任务内容及服务端原始错误。诊断 JSON 的 `kind` 为 `session_diagnostic`，`schema_version` 为 2。

```bash
codepursuit export --config /absolute/config.json --diagnostic --markdown --preview SESSION_ID
```

`--preview` 先在标准错误中显示报告，输入 `yes` 并回车后才把同一份报告写入标准输出。直接回车、其他回答或输入结束都会取消，标准输出为空。若用 shell 的 `>` 重定向，即使取消，shell 也可能已创建或清空目标文件。请选新文件名。

例如，`current_turn` 为 `failed`，`current_turn_attempt` 的 `number` 为 6、`terminal_code` 为 `provider.invalid_request`，表示本轮第六次模型尝试遇到请求无效的问题。即使 `codes` 还列出 `tool.failed`，也可能是之前有一次检查未通过。先核对最后一次请求和已完成的修改，再决定是否继续。

### 阅读自己的会话

要自己阅读对话和操作细节，省略 `--diagnostic`。**对话正文、普通工具的输入和输出中都可能有凭据。** 先在项目外准备只有自己能访问的目录，把下面的 `/absolute/private` 换成这个目录。请用新文件名，`>` 会清空已有文件。

```bash
codepursuit export --config /absolute/config.json --markdown SESSION_ID > /absolute/private/session.md
codepursuit export --config /absolute/config.json --json SESSION_ID > /absolute/private/session.json
```

默认输出缩进 JSON，`--json` 输出紧凑 JSON，`--markdown` 输出 Markdown，结果写入 stdout。`schema_version` 为 2，`disclosure` 说明过滤范围。内容包括对话、运行状态、路径、附件元数据、工具参数与结果、用量、计划、审查和本地命令记录。回答可能复述文件原文。

导出会省略用于认证的凭据配置和账号资料、原始恢复记录、CAS 字节、模型服务的私有续作状态，以及标为敏感的工具结果正文。需要恢复完整任务数据时，使用下一节的原生备份。

## 备份与恢复原生数据

**备份前先另存项目和未采用的编码成果。** `backup` 按整库保存任务数据。要在另一台机器或新目录继续工作，还需要一份项目副本。

| 原生备份包含 | 需要另行保全 |
|---|---|
| 主会话和子会话数据库、历史事件、私有续作、恢复与待清理记录 | 主工作区和关联工作区、Git 暂存区、未跟踪文件、隔离编码工作区 |
| 草稿、恢复副本、队列、长材料、已捕获的附件和输出、受管修改备份 | 草稿和附件引用但尚未捕获的文件 |
| 会话配置快照、本次备份指定的配置文件 | 其他配置文件、规则与 Skill、参考目录、工具链、环境凭据和外部 MCP OAuth 存储 |

数据库和备份含私有资料，CodePursuit 不为它们加密。先查看占用，找出需要另存的目录。

```bash
codepursuit data usage --config /absolute/config.json
```

主库为 `session.db` 时，`session.db.research-data/` 和 `session.db.coding-data/` 保存子库。`coding_roots` 单列 `session.db.coding-roots/` 里的独立 Git 仓库和工作文件，它们计入 `Total`，备份时需另存。统计使用文件表观大小，符号链接只计链接自身，运行中的文件大小可能变化。

### 创建备份并核对配置

先关闭使用这个数据库的实例，选一个尚不存在的输出目录。它须在所有工作区之外，与配置、数据库、内容库和子库分开。`database_path` 要直接指向原库，写入锁、SQLite 日志和内容库都以该文件名为前缀。若符号链接或多重硬链接导致写入停止，先保全数据库与伴随文件，再核对路径和归属。

```bash
codepursuit backup --config /absolute/config.json --output /absolute/new-backup
```

确认命令成功退出并看到 `backup complete` 后，保存整个输出目录，包括 `source-config.json` 和 `data/`。备份包含已提交的 WAL 内容和待清理记录，程序会按父会话核对子库、授权和内容库。

**同一数据库用过不同配置时，查看标准错误中的 `history only` 提示。** 加 `--json` 也会显示。列出的会话能读历史，但要换回匹配的配置才能绑定项目副本继续工作。例如 `"legacy" (different instruction_policy)` 表示指令策略不同。参考目录不可用时，程序仍会备份历史。等目录恢复访问并试恢复成功后再移走原件。

`source-config.json` 只保存本次指定的配置。若不同会话使用的服务、账号、工具、指令策略、工作区或参考目录不同，请分别备份到新目录。只切换同一连接的模型无需另做备份。

```bash
codepursuit backup --config /absolute/old-config.json --output /absolute/old-backup
```

### 从备份继续任务

恢复到尚不存在的新目录，目标位于备份配置的主工作区、关联工作区和只读参考目录之外，且与备份输入目录互不包含。

```bash
codepursuit restore --from /absolute/new-backup --output /absolute/new-restored-data
```

命令成功退出并显示 `restore complete` 后，核对新配置和会话列表。若命令失败，即使目录已生成，也要先核对内容和存储状态，暂缓运行 `resume`。

```bash
codepursuit config show --config /absolute/new-restored-data/config.json
codepursuit sessions list --config /absolute/new-restored-data/config.json
```

默认恢复只更新数据位置，保留原会话的工作区身份。原项目暂时不可用时，也可以读取或导出已恢复的父子历史。准备好原项目、凭据、工具链和草稿引用的文件后，按需重新登录 MCP，再选会话续作。原数据与恢复数据各有写入锁。两份数据指向同一项目时，只用其中一份继续执行。

```bash
codepursuit resume --config /absolute/new-restored-data/config.json SESSION_ID
```

### 在独立项目副本继续工作

先单独复制项目，核对分支、工作文件和暂存区，准备好工具和凭据。`restore --project-copy` 会创建一个继承对话历史的新分支，绑定到副本，设为默认会话。原会话保留原工作区绑定、草稿、待发输入和原编码工作区的授权。

- `--project-copy` 指定主项目副本。有关联可写工作区时，再加 `--linked-copy /absolute/linked-copy`。仅重命名原目录无法建立独立副本。
- 副本要与原目录、其他工作区、参考目录、备份和恢复数据分开。程序逐级检查目录，不跟随符号链接。确保子目录可读，副本中没有原工作区、隔离编码目录或 CodePursuit 内容库。
- 只读参考目录必须在原路径可访问且身份未变。同路径下新建的副本也无法替代。若原目录不可用，先用默认恢复读取或导出历史，再按新环境另建会话。

把 `SOURCE_ID` 换成与备份配置匹配的源会话 ID，`new-session` 换成未使用的 ID。源会话仍在执行、需要恢复或有未确认的受管修改时，先用默认恢复检查情况。

```bash
codepursuit restore --from /absolute/new-backup --output /absolute/rebound-data \
  --project-copy /absolute/project-copy --session SOURCE_ID --as new-session
```

命令成功退出并显示 `restore complete` 后，核对新配置中的项目路径，再打开新分支。创建分支失败时不会发布新目录。

```bash
codepursuit resume --config /absolute/rebound-data/config.json new-session
```

### 旧会话与备份配置不匹配时

看到 `history only` 时，先确认原参考目录身份未变，再用匹配的旧配置所做的备份和另一份项目副本恢复。有关联可写工作区时同样要指定 `--linked-copy`。

```bash
codepursuit restore --from /absolute/old-backup --output /absolute/old-data \
  --project-copy /absolute/old-project-copy --session OLD_ID --as old-continued
```

恢复成功并核对配置后，用 `codepursuit resume --config /absolute/old-data/config.json old-continued` 打开新分支。

**只有新备份和旧配置时**，可从恢复数据补做备份。

1. 不加 `--project-copy`，把新备份恢复到 `/absolute/new-restored-data`。用 `codepursuit inspect --config /absolute/new-restored-data/config.json OLD_ID` 核对旧会话。
2. 在备份目录外复制旧配置。只把副本的 `database_path` 改为恢复出的 `config.json` 中的 `database_path`，保留原工作区设置。
3. 用配置副本执行 `backup`，输出到新的 `/absolute/old-backup`。确认程序能核对配置，且 `OLD_ID` 未列为 `history only`，再按上例绑定项目副本。保留原备份。

### 取回未采用的编码修改

从原父会话的历史中找到隔离编码子会话 ID。先列出受管文件，再用 `--path` 查看修改记录。找出需要的 `mutation_id`，把对应版本另存到已有目录下的新文件。若已经切换到新分支，仍用原先发起任务的 `PARENT_ID`。

```bash
config=/absolute/new-restored-data/config.json
codepursuit changes --config "$config" --history --coding CHILD_ID PARENT_ID
codepursuit changes --config "$config" --history --coding CHILD_ID --path src/lib.rs PARENT_ID
codepursuit changes --config "$config" --history --coding CHILD_ID --path src/lib.rs \
  --mutation MUTATION_ID --save /absolute/recovered/lib.rs PARENT_ID
```

提取只读取已保存且确认完成的写入。删除和移动没有新内容，可选择原路径上较早的写入。敏感内容或未确认生效的修改无法提取。外部命令直接写入工作树的文件需从另存的工作区取回。选择项目、数据和编码目录之外的新文件，目标文件系统需支持 Linux 匿名临时文件。已有文件不会被覆盖。若文件已经发布但父目录同步失败，先核对文件内容，再决定是否重试。

### 备份或恢复没有完成时

备份和恢复都会核对清单。缺少必需子库、不能确认是否已经创建、授权与父会话不符或专属目录中有来历不明的资料时，命令停止并指出相关对象。保留原件，核对报告中的会话和任务 ID，找回对应数据库、日志及 CAS 后重试。不要新建空库替代原始记录。

旧版可能把 `session.db` 和 `session.sqlite` 的子库都放在 `session.research/` 和 `session.coding/`。备份会按父记录查找并验证对应的旧文件，在输出副本中使用新目录名。同一子会话在新旧目录中都有数据库时，程序会指出两份文件的位置并停止。核对两份历史后，把暂不采用的一份连同它的 CAS 另存到项目数据目录以外，再重试。存在归属冲突时，先关闭相关实例，保留原件。按项目分别复制主库、伴随文件、CAS 和核对过的子库到不同目录，用指向副本的配置分别备份。确认能从还原后的数据读出父子记录再继续使用。

如果 `backup` 或 `restore` 发布目录后打开或同步其父目录失败，命令仍返回错误，并指出已经发布的输出路径、原错误和持久性尚未确认。保留该目录，先核对内容与所在存储的状态。备份可恢复到另一个新目录验证。修复权限或存储问题后，如需重新执行，使用新的输出路径。同一输出路径仍会被拒绝，命令不会自动删除或覆盖它。

格式不兼容时保留原件，用创建备份时的程序恢复。找不到原程序时，先核对[数据库版本](#database-version)。

## 删除会话与清理残留

删除前先关闭占用数据组的会话，预览要移除的范围。

```bash
codepursuit sessions delete --config /absolute/config.json --preview SESSION_ID
```

核对目标会话、后代、独占 CAS 文件、子库、隔离编码目录及未决状态。要取消，停在预览即可。若提示仍有编码成果，先[另存并处理最新任务](usage.md#release-coding-workspace)，再预览。确认后把本次 `Scope token` 填入 `SCOPE_TOKEN`。

```bash
codepursuit sessions delete --config /absolute/config.json --apply \
  --confirm-scope SCOPE_TOKEN SESSION_ID
```

确认值只适用于预览时的范围。数据变化时重新预览。存在未确认的操作时，先核对文件或远端效果。决定放弃恢复机会后，才在应用命令中加入 `--discard-unresolved`。此选项仍会保留尚未保全的编码成果。

应用后，所选会话及后代从列表和查询中移除，程序随后清理相关子库和独占内容。其他会话历史、草稿或队列仍引用的附件会保留。项目文件、导出记录和以前的备份仍在，从旧备份恢复也会带回其中的历史。

### 继续清理文件

如果文件清理中断，已经移除的会话不会重新出现。待清理的文件仍占空间，重开后也会保留清理进度。根据提示关闭占用数据库的程序或修复目录权限，然后执行以下命令。

```bash
codepursuit sessions delete --config /absolute/config.json --retry
```

`--retry` 只继续待处理的文件清理，无须再给会话 ID、确认令牌或丢弃选项。若从清理中断时的备份恢复，在恢复副本中另行处理待清理项。

清理期间如果子库出现新草稿等变化，重试会保留子库。隔离工作区若有新写入，残留目录可能已不完整。先停止写入，复制到目录外并核对。根据提示移出阻塞的新增或修改文件，或把子库恢复到确认删除时的状态，再重试。无法核实时，保留待清理项。

用 `codepursuit data usage --config /absolute/config.json` 查看磁盘占用。清理独占内容文件后，它们使用的空间可以归还文件系统。SQLite 会复用空闲页，数据库文件大小可能不变。删除只处理能确认归属的内容。删除前已失去引用的文件仍可能留在内容目录中，原生备份也会复制该目录。删除会话无法保证介质上的旧字节全部擦除。

<a id="error-index"></a>
## 按错误码或现象查找

| 看到什么 | 先做什么 |
|---|---|
| 找不到程序、`product.invalid_json`、`product.invalid_configuration` | [核对程序和配置](#找不到程序或配置) |
| 项目不对、原会话不见了 | [检查工作区根和数据库路径](#wrong-workspace) |
| `product.credential_missing`、`product.credential_invalid`、`provider.authentication`、HTTP 401 或 403、`product.egress_expired` | [区分凭据、服务权限和请求许可](#credentials) |
| `sandbox.strong` 失败、找不到编译器或依赖 | [核对实际执行环境](#沙箱工具链或依赖不可用) |
| `unsupported SQLite schema`、`unsupported Durable Event schema` | [保全原件并找到兼容程序](#database-version) |
| `session.owner_busy`、`resume.incompatible_drift` | [核对占用和会话绑定](#会话被占用或绑定变化) |
| 等待审批、队列暂停、工具未执行、HTTP 429 | [找到需要你处理的操作](#任务停住或输入没有发送) |
| 输入或响应超限、附件变化、写入冲突 | [按出错环节缩小输入或重新读取](#上下文附件与文件版本) |
| `Broken pipe`、`run.outcome_unknown`、`session.input_outcome_unknown`、`OutcomeUnknown`、`abnormal_eof`、`RecoveryRequired` | [核对原输入、请求和实际效果](#outcome-unknown) |
| 终端显示异常、无法换行或复制 | [恢复终端](#终端显示与输入) |
| 发现漏洞、怀疑资料外泄或发生未经许可的操作 | [暂停相关任务，限制影响](#private-report) |
| 需要联系维护者 | [普通问题](#feedback)和[会话打不开](#feedback-storage)都可以只发文字 |

运行中用 `/status` 查看当前任务。若已退出，用以下命令查已保存的会话。把 `CONFIG` 和 `SESSION_ID` 换成实际配置路径和会话 ID。

```bash
codepursuit sessions list --config CONFIG
codepursuit inspect --config CONFIG SESSION_ID
```

`run --json` 退出 3 时，请求可能尚未发出，也可能已到达服务。标准输出为空时先看标准错误。有 JSON 时先核对本次输入是否接纳，再看本轮状态。即使回答已保存，后台检查仍可能失败。

## 启动与配置

### 找不到程序或配置

用 `command -v codepursuit` 确认 PATH 选中了哪个程序，再用该路径执行 `--version`。从源码构建时可直接运行 `./target/debug/codepursuit --version`，发布构建用 `./target/release/codepursuit --version`。并存多个版本时，诊断和恢复使用选定程序的绝对路径。

默认配置从启动目录向上查找。最近的项目配置损坏时，先修复报错指向的文件。`init` 提示配置已存在时，更新已有配置，或为新项目选新路径。WSL 中使用 Linux 路径，配置里的相对路径按启动目录解析。

- `product.invalid_json` 按提示的行、列或字段位置修复 JSON。语法损坏、重复键等问题用编辑器修正。
- `product.invalid_configuration` 核对字段取值和依赖关系。支持单项更新的字段可用 `codepursuit config set --config CONFIG response_language en` 这样的命令修复，也可用 `config unset` 移除可选设置。整份候选配置有效才会写回。
- `product.unsupported_schema` 或 `unsupported product config schema_version` 表示配置格式不匹配。先核对原程序和格式版本，保留原配置。

修改后运行 `codepursuit config show --config CONFIG` 查看设置，再用 `codepursuit doctor --config CONFIG` 检查环境。

<a id="wrong-workspace"></a>
### 工作区根目录选错

先暂停发送和修改。父子项目都做过 `init` 时，最近的配置决定默认工作区和会话库。保留两份设置，按以下顺序核对。

1. 在原启动目录和目标项目根分别运行 `codepursuit doctor`。对照标准错误中的 `codepursuit: config` 路径和 `process.environment.host` 行的 `Root cwd`。Strong 的 `/workspace` 是沙箱内路径，无法区分两个项目。
2. 在原启动目录显式指定目标配置，核对 `workspace_root`、`database_path` 和实际打开的项目。还可用 `codepursuit sessions list --all` 查找默认配置下的会话。自行指定的配置请用 `sessions list --config CONFIG`。

   ```bash
   codepursuit config show --config CONFIG --json
   codepursuit doctor --config CONFIG
   ```

3. 确认无误后运行 `codepursuit tui --config CONFIG`。显式选择只对当前命令生效。下次省略 `--config` 仍从当前目录向上找最近的项目配置。

已经在错误的项目操作过时，先回原会话核对修改和外部效果。切换配置不会撤销已完成的操作。

<a id="credentials"></a>
### 凭据或许可问题

在启动 CodePursuit 的同一终端做本地检查。下面两条命令不会向模型服务验证密钥。

```bash
codepursuit provider models --config CONFIG --json
codepursuit doctor --config CONFIG
```

看 `credential_env` 指定的变量名和 `credential_presence`，不要打印变量值。`doctor` 退出 4 时逐项检查 `FAIL`，一项通过仍可能有其他失败。

| 提示 | 下一步 |
|---|---|
| `missing`、`is not set`、`product.credential_missing` 或 `resume.credential_missing` | 启动进程未收到变量。核对变量名，在导出该变量的终端启动 |
| `invalid`、`is invalid`、`product.credential_invalid` 或 `resume.credential_invalid` | 检查复制时带入的空格和换行。要求 1 至 4096 个不含空格的可见 ASCII 字符 |
| `provider.credential` 为 `PASS` | 再看 `credential_presence`。HTTPS 的 `present` 表示找到了凭据且本地格式检查通过。`live_verification: not_run` 时，已失效的密钥也可能通过 |
| `not_required` 或 `loopback_access_denied` | 回环 HTTP 连接不发送凭据，`not_required` 也会显示 `PASS`。被拒时检查本地服务的访问策略 |
| `provider.authentication` 或 `authentication` | 用 `inspect` 看本次请求。HTTPS 返回 401 时核对目标地址、凭据是否过期或已撤销。403 时先核对资源和模型权限 |
| `provider.egress` 失败或 `product.egress_expired` | 模型请求许可与凭据分别检查。先看截止时间，换密钥无法续期。仅查看、导出和备份可保留过期状态 |

需要换密钥时，通过自己的凭据管理方式提供新值，或按[隐藏输入示例](distribution/INSTALL.md#3-设置凭据并做本地诊断)在单独终端设置变量。重做本地检查，从同一环境重开会话。关闭临时终端可丢弃该终端的临时设置。

若决定继续向原服务发送数据，可设置未来的 Unix 毫秒时间戳。例如在 Linux 上续期 30 天，随后重新打开会话。

```bash
codepursuit config set --config CONFIG egress.expires_at_unix_ms "$(date -d '+30 days' +%s)000"
```

`doctor` 的 `provider.capability` 固定显示 `WARN`（`unknown`），在线探测成功后也一样。若需验证模型能力，运行 `codepursuit provider probe --config CONFIG`，直接查看这次探测的结果。它向所选服务发送最多 4 个合成请求（回环 HTTP 最多 3 个），可能计费。远程 MCP 使用独立的许可期限。

### 沙箱、工具链或依赖不可用

在实际运行环境里执行 `doctor`。`sandbox.strong` 失败时，核对 `/usr/bin/bwrap`、所需选项和 Linux 命名空间、挂载能力。在容器或 WSL 内也需单独检查。

`product.toolchains_unavailable` 或找不到依赖时，核对 Linux 工具链。Rust 应指向含 rustc、cargo 和 lib 的实际 sysroot，Node 应指向具体版本根。Cargo 缓存需要索引与已解包源码，Node 项目也要准备运行依赖。`doctor` 的版本探针通过后，再在 Strong 中执行项目检查。

同一命令只在 Full 下找不到依赖时，对照审批或记录中的 `Effective`、工作目录、PATH 和缓存位置。Full 省略范围时默认用 Host，配置的只读 Cargo 缓存只挂载到 Strong 的 `CARGO_HOME`。需要离线验证时，明确要求工作区和禁网。需要 Host 才能安装依赖时，先核对文件与网络权限。工具链的挂载路径见 [Strong 工具链](configuration.md#strong-工具链)。

<a id="database-version"></a>
### 数据库版本不匹配

`unsupported SQLite schema 34. This build requires 35` 表示读到 34，程序要求 35。即使两份程序都显示 `0.0.0`，格式也可能不同。先关闭所有使用这组数据的实例，保留原件。不要改版本号、删表或混用不同时间的文件。

1. **暂时找不到原程序**时，从原配置的 `database_path` 定位主库。按[应急保全清单](distribution/SCHEMA_MIGRATION.md#无法运行原版本时的应急保全)将配置、主库、WAL、SHM、CAS 和完整子库一起复制到项目外的私有目录。另存项目、隔离编码工作区与 Git 状态。手工副本不能直接用 `restore` 导入。
2. **找到创建会话的程序**后，对照 `--version` 的来源和格式号，用它运行 `sessions list --config CONFIG` 和 `inspect --config CONFIG SESSION_ID`，核对最后一轮记录。
3. 仍用该程序创建原生备份，再恢复到另一个新目录。用恢复出的 `config.json` 重复列表和检查。备份恢复保留原格式，试用新程序请另建配置和数据目录。

不兼容的程序也无法导出诊断。求助时可直接填[会话打不开的反馈模板](#feedback-storage)。

### 会话被占用或绑定变化

| 提示 | 如何处理 |
|---|---|
| `session.owner_busy`、`Session already has a writer` | 同一数据库已有写入者。回到该实例继续，或正常关闭它再重开。即使会话 ID 不同也可能共用同一把锁 |
| `session.owner_lock_error` | 检查提示中的目录和访问权限，处理锁文件读写错误 |
| `resume.incompatible_drift`、`session.configuration_mismatch` | 对照原配置，恢复原模型连接、账户和工作区绑定。若有意更换连接、根目录、规则策略、工具链、Hook 或 LSP，可保留原会话并用 `codepursuit new --config CONFIG` 新建 |
| `session.mcp_reload_uncertain` | MCP 设置是否已保存尚未确认。用选定配置重开原会话，仍提示 MCP 不匹配时再按下方操作 |

如果只有 MCP 配置变化，先关闭占用同一数据库的实例，再运行以下命令。重载会启动或连接所配置的 MCP 服务，验证工具目录后更新绑定。确认成功再恢复会话。

```bash
codepursuit mcp reload --config CONFIG SESSION_ID
codepursuit resume --config CONFIG SESSION_ID
```

## 任务停住或输入没有发送

先看本轮是否仍在运行。一次工具失败后模型可能还在处理。已失败或中断时，先核对已完成的结果，再明确提交剩余任务。

| 状态或诊断 | 如何继续 |
|---|---|
| Pending approval（本地审批） | TUI 关闭帮助或详情，按 F2 查看，再用 Y/N/R 决定。按 Ctrl+Q 会中断本轮。行式 CLI 输入 `/approval`，按显示的六位码回复，例如 `/123456 allow` 或 `/123456 deny` |
| `External approval` 或 `Review only` | TUI 按 Ctrl+Q 保留待审批请求并退出。`external` 由外部控制器决定。`Review only` 表示当前策略没有审批通道，恢复可审批的配置后重开原会话再决定。在卡片上按 Esc 会中断本轮，详情中第一次 Esc 只关闭详情 |
| Pending question | 直接回答，或用 `/answer 原文` 发送容易被识别为命令的回答。普通队列不会替你回答。**在 TUI 回答框输入 `/exit` 并按 Enter 会把它当作答案发出。** 要中断本轮并退出，按 Ctrl+Q |
| `/queue` 显示 PAUSED | 失败、中断或重开后，先核对队首，再用 `/queue send` 继续。要编辑时用 CLI 的 `/queue recall` 或在 TUI 空输入框按 ↑ |
| `session.attachment_rejected`、`session.skill_rejected` | 用 `/attach`、`/skills` 核对来源、名称和内容。查看 `/draft list` 或普通草稿，修正后明确发送相应输入 |
| `session.instructions_rejected` | 检查提示中的规则文件是否可读、是否为 UTF-8、是否超限。已有工具结果仍保留 |
| `not_found`、`not_directory`、`not_started` | 核对路径、工作目录、命令和启动原因。验证超时或取消时，另查期限、进程输出和文件变化 |
| `not executed`、`session.tool_planning_rejected` | 先看本轮状态。后者表示本轮在这些工具启动前失败，按参数诊断修正后发新消息 |
| `session.tool_preparation_rejected` | 该次写入未启动。重新读取文件，之前的批准不覆盖新修改 |
| `Not sent`、`session.provider_not_started` | 此次模型请求在本地停止。检查预算、许可、身份和请求大小。更新配置或凭据后重开，发送新消息 |
| `provider.rate_limit`、HTTP 429 或 503 | 先看是否已安排自动重试和等待时间。`provider.quota_or_billing` 需核对额度和消费上限。等待中不要重复提交 |

## 上下文、附件与文件版本

### 上下文超限或压缩失败

`session.context_token_limit` 表示超出 token 预算。用 `/status` 看估算值、输入上限、输出预留和来源。`session.context_limit` 还可能是单个片段过大。输入上限未知时使用 256 KiB 字节门槛，单个文本片段和工具结果各有 64 KiB 上限。图像 token 中无法估算的部分单列。

缩小本次输入或工具输出，把大文件改为相关行范围。旧历史过长且会话空闲时，用 `/compact 要保留的重点` 生成摘要，再提交剩余任务。压缩会请求模型服务。

`session.compaction_failed` 表示新摘要未提交。上一份摘要和已完成结果仍保留。检查服务诊断和输入规模后再明确继续。`session.context_encoding` 还需检查所选模型、工具和上下文配置。

### 响应容量超限

服务已完成请求时，本地仍可能拒绝整批回答和工具提案。被拒的工具不会执行。服务终态、已报告用量、实际字节数和上限仍可核对，较早的回答和工具结果也会保留。

| 错误码 | 按 UTF-8 字节计算的上限 | 下次请求怎么改 |
|---|---|---|
| `session.response_assistant_text_capacity_exceeded` | 一项公开正文的全部分段共 64 KiB | 缩短每项回答 |
| `session.response_tool_arguments_capacity_exceeded` | 一次工具调用的 JSON 参数 64 KiB | 拆成多次小修改 |
| `session.response_replay_capacity_exceeded` | 本次全部回答正文和模型原生续作数据合计 256 KiB，原生数据也可能带有正文副本 | 缩小任务，分轮完成 |

可降低 `provider.max_output_tokens` 后重开会话，但 token 数不能直接限定回放字节数。需要继续时请发新消息。若对应错误码以 `session.compaction_response_` 开头，新摘要也未提交，可用更简短的重点重新压缩。

### 附件内容变化

选中的行与预览不同时，重新执行 `/attach-lines START:END PATH` 并核对预览。普通整文件附件在发送或入队时重读，已变换或重置的图片使用草稿里保存的副本。已排队的任务使用入队时捕获的材料。要改用新文件，等会话空闲、队列暂停后用 `/queue recall ID` 取回草稿，再重新选择、核对和提交。

完整文本和所选行均须为 UTF-8，最多 64 KiB。行选择的源文件最多 4 MiB。PNG、JPEG、WebP 每张最多 4 MiB，一次上下文中原始图片合计最多 8 MiB。

### 受管编辑拒绝旧版本

整文件覆盖和删除需要最近成功的 `workspace.read` 返回的 `read_version`。文件内容或普通权限变化后，旧版本失效。要求模型重新读取，依据当前内容提出新修改。

精确补丁需要匹配当前文本。受管移动要求目标不存在，两端在同一挂载。`workspace.read` 能为最多 64 MiB 的文件取得版本，二进制可用 `metadata_only`。受管写入保留普通权限，新建文件默认私有。进程直接写入不产生受管回退记录。

<a id="outcome-unknown"></a>
## Provider 中断与 RecoveryRequired

`Broken pipe` 表示下游程序提前关闭了管道。此时 `run` 可能已保存回答，Headless 也可能尚未开始执行。先查原会话。Headless 控制器按[重连补读](headless.md#reconnect)核对原命令 ID、轮次和快照。

```bash
codepursuit inspect --config CONFIG --json SESSION_ID
codepursuit export --config CONFIG --diagnostic --json SESSION_ID
```

### 1. 核对输入是否接纳

- `run.rejected` 表示没有为这条输入创建新轮次。看 `problem.code` 和 `provider_dispatched`。例如旧历史已送去压缩，但新输入仍超限，这时可能已产生模型用量。
- `run.outcome_unknown` 或 `session.input_outcome_unknown` 表示输入是否被接纳尚未确认。`inspect` 可能显示上一轮。打开原会话，用 `/draft list`、`/draft show ID` 找到对应恢复项。结果未知时用 `/draft check ID` 按原提交身份核实。找不到记录或仍无法确认时保留现场，暂缓重发。
- 已接纳时，核对 `runtime.turn.turn_id` 和本轮工具记录。若回答已提交，直接取回原回答。等待审批或回答时，处理原请求。

### 2. 核对模型是否完成请求

例如，响应提前结束时，`inspect` 可能同时出现以下字段（节选）。

```json
{
  "runtime": {"turn": {"state": "failed"}},
  "current_attempt": {
    "outcome": "outcome_unknown",
    "terminal_cause": {"kind": "abnormal_eof"}
  }
}
```

本轮已失败，这次请求的最终结果仍未知。对应诊断的 `current_turn_attempt.terminal_code` 为 `provider.abnormal_eof`。`codes` 汇总整个会话，也可能包含旧错误。

连接中断、传输响应超过 16 MiB 或进程退出时，服务可能已经完成请求并计费。按请求标识核对服务记录和用量。查不到记录时保留未知状态，重发不能验证上一次是否成功。

如果只有模型响应中断，工具效果都已确定，可在原会话输入 `/partial`，用 `/partial show ATTEMPT ITEM` 本地查看已保存的公开片段。未完成回复中的工具提案不会执行。仍需补全时用 `/partial continue ATTEMPT` 或发送剩余任务，这会发起新请求，可能计费。

### 3. 核对工具、文件和远端效果

出现 `tool.outcome_unknown`、`shell.outcome_unknown` 或 `RecoveryRequired` 时，检查进程退出与输出、实际文件和外部服务记录。可按受影响路径查受管修改历史。需要完整对话时再使用普通 `export`，只留在本机。

```bash
codepursuit changes --config CONFIG --history --path src/affected.rs SESSION_ID
```

原会话暂时不能开始新轮次时，可在另一会话按已授权范围只读核实。新会话不会解除原会话的恢复限制。

如果需要撤销受管修改，关闭占用数据库的实例，对原会话和较早的检查点预览回退范围。

```bash
codepursuit rewind --config CONFIG --to CHECKPOINT_ID SESSION_ID
```

遇到冲突先保留现有文件，核对差异。确认要[应用回退](#回退受管修改)时，用这次预览的 `Preview ID`。中断后先对同一检查点重新预览，确认已恢复和剩余的路径。回退无法撤销 shell、MCP 或远端操作。

## 终端显示与输入

TUI 的输入和输出都要连接真实终端。需要管道或重定向时用 `codepursuit run`。终端无法区分 Shift+Enter 时，用 Ctrl+J 换行。

异常退出后先确认 CodePursuit 进程已结束，再运行 `stty sane`，必要时执行 `reset` 恢复显示。随后检查会话记录。

TUI 复制发送 OSC52 请求，注意提示使用 BEL。没有效果时检查终端是否启用相应功能。外部编辑依赖 `VISUAL` 或 `EDITOR`，外部查看依赖本机打开器。核对环境和程序路径后重试。

## 保存数据与反馈问题

会话可读时，可关闭相关实例后创建原生备份。若已无法读取，先[保全完整数据组](distribution/SCHEMA_MIGRATION.md#无法运行原版本时的应急保全)。备份、日志和原始诊断留在本机。

<a id="private-report"></a>
### 涉及隐私或安全时

先暂停受影响的任务。误发资料时，立即限制共享链接和附件的访问。凭据可能泄露时，到签发方撤销或更换凭据。遇到意外操作，保留原会话和文件，先[核对实际结果](#outcome-unknown)，不要重复执行。

**请勿在 Issue 中披露细节。** 用 `codepursuit feedback --private` 在本机准备草稿。核实接收人和可见范围后，只私下发送不含凭据、项目原文和附件的摘要。无法确认时，草稿留在本机。

<a id="feedback"></a>
### 准备普通问题反馈

**公开反馈只用虚构材料复现。** 涉及隐私或安全时，请先[限制影响](#private-report)。

运行 `codepursuit feedback` 打印带版本、来源和格式号的本地草稿。命令不打开会话，也不保存或发送报告。请在本机编辑副本。

仓库开放 Issues 时，先搜索固定错误码。有相同问题时，在原帖补充复现条件。要新建问题，选 Issues → New issue → [普通问题](../.github/ISSUE_TEMPLATE/bug_report.md)。

没有反馈命令时可自行填写。用程序的 `--version` 或包内 `PROVENANCE.json` 的 `source.revision` 辨认来源。未知项写“未知”，省略账号、真实路径、原始输出和不能公开的标识。

```text
程序或示例来源、系统和使用入口
在空项目中用虚构材料复现的最短步骤
预期结果
实际结果、固定错误码和退出码
```

<a id="feedback-storage"></a>
### 会话打不开时怎么报

先保全原件。反馈时只需提供以下信息，无需附上数据库、会话 ID、配置、日志或诊断。

```text
失败程序来源、上次能读取的程序来源
失败的子命令、错误类别和退出码
读到的格式号 / 程序要求的格式号
原件是否保全、是否有可用备份
```

例如 `unsupported SQLite schema 34. This build requires 35` 填“SQLite 34 / 35”。没有格式提示就省略这一行。

### 确需补充诊断时

会话可读且原程序支持该选项时，先在本机预览。

```bash
codepursuit export --config CONFIG --diagnostic --markdown --preview SESSION_ID
```

预览显示在标准错误。输入 `yes` 并回车后才把同一报告写到标准输出，直接回车取消。两种情况都可能退出 0。保存时只重定向标准输出到新文件，避免用 `2>&1` 混入预览。即使取消，shell 也可能已经创建或清空目标文件。

分享前打开文件检查标题和内容。`Session diagnostic` 是最小报告。`Session export` 是私人记录，可能包含原话、路径和工具输出。两者都可能标为版本 2。

<a id="feedback-check"></a>
### 收到处理办法后如何复查

收到撤回通知时，先停用受影响的版本，保留原始数据。拿到修订版后，用 `--version` 核对来源，再用原来的虚构示例复查。

- 环境问题可重跑 `codepursuit doctor --config CONFIG`，对照上次失败的检查项。
- 会话恢复后，用新配置运行 `sessions list` 和 `inspect`，核对原会话、最后一轮状态和已保存的成果。操作结果未知时先查已有记录。
- 误分享的材料只在原私密对话核对可见范围。

在原对话回复程序来源、复查步骤和结果，列出仍失败或无法确认的部分。仍未恢复时保留原件。

<a id="feedback-follow-up"></a>
### 维护者如何回复和更正

先处理仍在外泄的资料和可能丢失的数据。确认原对话的读者范围，告知谁已接手、哪些操作要暂停、下一步查什么。用同一虚构示例核对修正前后的结果，再在原对话回复。

```text
受影响的来源和格式、尚未核实的范围
现在可用的办法、应暂停的操作
更正内容、修改来源、是否已有修订包
复查步骤和预期结果
```

旧建议有误时，在原帖标明作废步骤、替代步骤和补救办法。撤回安装包时，通过原交付渠道通知可联系的用户。涉及隐私的访问限制和副本去向只在私密对话中确认。
