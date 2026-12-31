# 命令与快捷键参考

终端命令以 `codepursuit` 开头。在全屏界面（TUI）或行式界面（CLI）中，输入 `/` 开头的[交互命令](#交互命令)，用 `!` 执行本地命令。

[启动与恢复](#启动与恢复) · [会话管理](#会话目录与检查) · [快捷键](#tui-快捷键) · [输出与退出码](#输出与退出码)

## 通用约定

`[...]` 表示可选项，`A | B` 表示二选一。把 `CONFIG`、`SESSION_ID`、`PROMPT` 等换成实际值。路径含空格、任务含多个词或参数是 JSON 时，用引号把整项括起来。配置路径相对启动目录，附件路径相对工作区。

用 `codepursuit --version` 查看版本，`codepursuit --help` 或 `codepursuit help` 查看总览。查某个命令时把 `--help` 紧跟在命令名后，如 `codepursuit sessions delete --help`。

`codepursuit`、`run`、`new`、`resume`、`tui` 和 `doctor` 会从当前目录向上找最近的项目配置。手工指定配置时加 `--config CONFIG`。管理命令按各自语法指定配置。`headless` 直接接收配置路径。

## 启动与恢复

```text
codepursuit
codepursuit --config CONFIG
codepursuit tui [--config CONFIG]
codepursuit run [--config CONFIG] [--attach FILE] [--attach-stdin] [--json] [--] [PROMPT]
codepursuit new [--config CONFIG] [--cli]
codepursuit resume [--config CONFIG] [--json] [SESSION_ID]
codepursuit resume --all
```

| 入口 | 行为 |
|---|---|
| `codepursuit` 或 `tui` | 在全屏界面打开默认会话，标准输入和输出都要连接终端 |
| `run` | 在默认会话进入行式 CLI。标准输入来自管道或文件时，把全文当作一次输入 |
| `run PROMPT` | 把整条请求作为一个参数传入。请求以 `-` 开头时用 `run -- PROMPT` |
| `run --attach FILE` | 选择文本或图片。每个文件前加一次 `--attach` |
| `run --attach-stdin PROMPT` | 从管道或文件读取材料，用参数写任务指令。可与 `--attach FILE` 合用 |
| `run --json` | 从参数或非终端标准输入接收请求，输出本次会话视图或输入失败结果 |
| `new` | 新建会话并打开 TUI。首次创建数据库时用默认 ID，已有库时另建 ID |
| `new --cli` | 新建会话并进入行式 CLI，标准输入须连接终端 |
| `resume` | 打开项目会话列表。用 ↑↓ 选择，F3 预览，Esc 返回列表，Enter 打开 |
| `resume --all` | 跨项目选择会话。只查默认配置，不能与 `--config`、`--json` 或 ID 合用 |
| `resume SESSION_ID` | 直接打开已有会话。通过管道续作时必须提供 ID |
| `resume --json SESSION_ID` | 从非终端标准输入续作。只想看已有结果时用 `inspect` |

一次性任务的正文须为非空 UTF-8 文本，最多 64 KiB。`codepursuit run "/status"` 会把 `/status` 发给模型。要查看本地状态，请在交互界面输入 `/status`。

**直接传给 `run` 的多行文本可能触发本地命令。** 空闲的编码会话处于 Build 模式时，若首字符是 `!`，程序会尝试把它后面的整段文字交给 shell 执行，包括后续各行。`--json` 不改变这项行为。要分析外来文本，用 `--attach-stdin` 把材料与指令分开。材料须为非空 UTF-8 文本，不能含 NUL，最多 8 MiB。

```bash
cat build.log | codepursuit run --attach-stdin '解释构建失败的原因'
```

要给已有会话追加任务，把请求通过管道传给 `resume`。

```bash
printf '%s\n' '检查剩余测试并报告结果' | codepursuit resume --config /absolute/config.json SESSION_ID --json
```

原任务等待审批、回答或恢复时，`resume --json` 返回原视图，`run --json` 返回 `run.rejected`。两者都退出 4，新输入都未提交。先在原会话处理待办事项，再决定是否发送。

## 初始化、诊断与配置

```text
codepursuit init [--config CONFIG] [--workspace PATH] [--provider KIND] [--model ID]
           [--permission-mode ask|auto|full]
           [--instruction-policy disabled|personal|agents|agents_and_claude]
           [--access-days DAYS]
codepursuit doctor [--config CONFIG] [--json]
codepursuit config show --config CONFIG [--json]
codepursuit config set --config CONFIG [--json] KEY VALUE
codepursuit config unset --config CONFIG [--json] KEY
```

| 参数或命令 | 含义 |
|---|---|
| `init --workspace PATH` | 默认当前目录，记录解析符号链接后的绝对路径 |
| `init --config CONFIG` | 创建指定配置，数据库路径为 CONFIG 追加 `.db`。目标须为新文件 |
| `init --provider KIND` | 可选 `openai`、`anthropic`、`gemini`、`deepseek`、`zai`、`kimi` |
| `init --model ID` | 填写账号可用的完整模型 ID。非交互初始化须给出 `--provider` 和 `--model` |
| `init --permission-mode MODE` | `ask`（默认）允许直接编辑和工作区禁网命令。`auto` 可用模型复核部分请求。`full` 直接允许授权范围内的操作，前台命令默认在宿主机运行 |
| `init --instruction-policy POLICY` | 设置自动加载规则与 Skill 的范围。终端提示时直接按 Enter，或非交互时省略此项，都采用 `disabled` |
| `init --access-days DAYS` | 允许向模型服务发请求的天数。从创建时算起，填正整数，默认 30 |
| `doctor` | 检查本地配置、路径、凭据、请求许可、会话绑定、工具链与禁网沙箱 |
| `config show` | 验证并显示配置及规则、Skill 的状态。加 `--json` 只输出配置 |
| `config set` / `unset` | 修改支持的单项，验证完整配置后原子写回 |

`init` 只创建本地配置。标准输入和输出都连接终端时会交互提问。要跳过提问，同时给出 `--provider`、`--model`、`--permission-mode` 和 `--instruction-policy`。`doctor` 用 `--version` 检查工具链，实际测试 Strong 隔离能力。要验证在线服务，用 `provider probe`。字段类型、可编辑键和生效范围见[配置参考](configuration.md)。

## Provider 检查

```text
codepursuit provider list [--json]
codepursuit provider models --config CONFIG [--json]
codepursuit provider probe --config CONFIG [--json] [--extended]
```

| 命令 | 数据来源 | 用途 |
|---|---|---|
| `list` | 本地内置定义 | 查看适配器与 API 入口 |
| `models` | 所选本地配置 | 查看模型、连接和凭据状态 |
| `probe` | 当前真实服务 | 对配置的服务地址和模型发送合成请求，可能计费 |

要查询账号的模型目录，在会话中输入 `/model`。`provider models` 只读本地配置。

`probe` 默认最多发三次模型请求，依次检查简短回复、`task.plan` 工具提案和带合成结果的后续回复。探测不会执行工具。HTTPS 还可能用无效的测试凭据发送一次请求，检查认证错误分类。匿名 HTTP 回环省略这一步。

看到 `Verification: passed` 后，可逐项查看 `checks`。`passed` 表示通过，`failed` 表示尝试后失败，`not_run` 表示未测或缺少证据，`unsupported` 表示已确认不支持。例如，只有先收到部分正文，随后收到吻合且有新增内容的完整回复，`streaming_text` 才会通过。一次收到整段时保留 `not_run`。

`--extended` 检查当前设置下能否观察到思考，并最多再发三次请求验证原生续传、图像和取消。基础探测的合成结果无法验证原生续传。停止本地传输后，服务仍可能计费。

## 会话目录与检查

```text
codepursuit sessions list --config CONFIG [--json]
codepursuit sessions list --all [--json]
codepursuit sessions show --config CONFIG [--json] SESSION_ID
codepursuit inspect --config CONFIG [--usage [--prices PRICES.json]] [--json] SESSION_ID
codepursuit inspect --config CONFIG --research RESEARCH_SESSION_ID [--usage [--prices PRICES.json]] [--json]
codepursuit inspect --config CONFIG --coding CODING_SESSION_ID [--usage [--prices PRICES.json]] [--json]
```

| 命令 | 返回内容 |
|---|---|
| `sessions list` | 当前库的会话 ID、游标、修订号和分支关系 |
| `sessions list --all` | 跨项目列出默认配置中的会话和查找时遇到的问题。不能与 `--config` 合用 |
| `sessions show` | 元数据、运行状态、绑定和分支来源 |
| `inspect` | 保存的 ProductView、工具结果、失败与恢复状态 |
| `inspect --usage` | [逐次核对用量和估价](usage.md#usage-by-request)，可选本地费率表。与 `--json` 合用时返回用量明细 v1 |
| `inspect --research` | `research-` 加 64 位小写十六进制 ID 的子会话 |
| `inspect --coding` | `coding-` 加 24 位小写十六进制 ID 的子会话 |

`inspect` 的三个目标互斥，均为只读。项目暂时离线时仍能查看已保存的历史。续作时会检查原工作区身份。

## 差异与受管恢复

```text
codepursuit changes --config CONFIG [--workspace ID] [--base REF | --staged]
              [--path PATH] [--json] [SESSION_ID]
codepursuit changes --config CONFIG --history [--workspace ID] --path PATH
              [--json] [SESSION_ID]
codepursuit changes --config CONFIG --history --coding CHILD_ID
              [--path PATH [--mutation ID --save NEW_FILE]] [--json] [PARENT_SESSION]
codepursuit changes --config CONFIG --check-files [--json] [SESSION_ID]
codepursuit changes --config CONFIG --check-files --list [--json] [SESSION_ID]
codepursuit changes --config CONFIG --check-files --attempt ATTEMPT_ID --effect EFFECT_ID [--json] [SESSION_ID]
codepursuit checkpoint --config CONFIG [--json] SESSION_ID
codepursuit rewind --config CONFIG [--json] [--apply --confirm-scope PREVIEW_ID] [--to CHECKPOINT_ID] SESSION_ID
codepursuit rewind --config CONFIG --copy-before COPY_ID [--to CHECKPOINT_ID] SESSION_ID
```

| 选择 | 读取或应用的范围 |
|---|---|
| `changes` 默认 | 未暂存的已跟踪改动和未跟踪文件 |
| `--staged` | 暂存区差异，与 `--base` 互斥 |
| `--base REF` | 指定引用与当前工作区的差异，包含未跟踪文件 |
| `--path PATH` | 相对工作区根目录的文件路径 |
| `--workspace ID` | 选择主根或关联可写根，默认主根 |
| `--history` | 指定文件的受管修改历史，不能和 `--staged` 或 `--base` 合用 |
| `--history --coding CHILD_ID` | 列出指定父会话下隔离编码任务的受管路径。加 `--path` 查看各次修改和 `mutation_id` |
| `--mutation ID --save NEW_FILE` | 从上述文件历史中选取一次写入，将保存的修改后内容提取到新文件 |
| 可选的 `SESSION_ID` | 选择会话历史和检查记录，省略时用默认会话 |
| `--check-files` | 对照最近一次检查所选的文件与当前版本。加 `--list` 查历史，或用 `--attempt` 和 `--effect` 指定检查 |
| `checkpoint` | 在会话空闲且操作结果已确认时保存检查点 |
| `rewind` | 只读预览恢复计划。用 `--to` 指定检查点，省略时选择最新检查点 |
| `rewind --apply --confirm-scope PREVIEW_ID` | 核对预览、文件和恢复进度，创建或继续同一恢复子会话。缺失或过期的确认返回 4，需重新审阅 |
| `rewind --copy-before COPY_ID` | 将两次受管操作之间保留的版本原样写到重定向的标准输出。使用预览所列的 ID，不能与 `--apply` 或 `--json` 同用 |

Git 差异可能包括任务开始前的改动。`changes --json` 的 `verifications` 列出已记录的检查，重开后仍可查。

- `elapsed_ms` 从开始监督进程算到取得结果，无记录时省略。
- `subsequent_edit` 给出本会话在检查结束后对相关工作区的一次受管修改，包括 `workspace_id`、`path` 和 `tool_call_id`。原结论和退出码保留。
- 后台检查的 `background` 包含完整命令参数 `argv`、启动时的 `attempt_id` 和 `effect_id`、任务号 `task_id` 和状态 `state`。若 `uncertain_edit` 有值，说明还无法判断该修改与检查结束的先后顺序。

单独执行 `checkpoint` 或应用 `rewind` 前，先关闭占用同一数据库的界面。预览和应用时指定同一个 `--to CHECKPOINT_ID`。把预览中的 `Preview ID` 或 JSON 的 `preview_id` 作为确认值。遇到冲突时先看[回退步骤](sessions.md#回退受管修改)。

## 会话数据与导出

```text
codepursuit export --config CONFIG [--json | --markdown] SESSION_ID
codepursuit export --config CONFIG --diagnostic [--preview] [--json | --markdown] SESSION_ID
codepursuit backup --config CONFIG --output NEW_DIRECTORY [--json]
codepursuit restore --from BACKUP_DIRECTORY --output NEW_DIRECTORY [--json]
codepursuit restore --from BACKUP_DIRECTORY --output NEW_DIRECTORY
                    --project-copy DIRECTORY [--linked-copy DIRECTORY]
                    --session SOURCE_ID --as NEW_ID [--json]
codepursuit data usage --config CONFIG [--json]
codepursuit sessions delete --config CONFIG --preview [--json] SESSION_ID
codepursuit sessions delete --config CONFIG --apply --confirm-scope TOKEN
                      [--discard-unresolved] [--json] SESSION_ID
codepursuit sessions delete --config CONFIG --retry [--json]
```

| 命令或选项 | 行为 |
|---|---|
| `export` | 输出私人阅读记录，保留对话、文件路径和普通工具结果 |
| `export --diagnostic` | 输出当前轮状态、最后一次模型尝试的序号与已知终态分类，以及会话计数和固定诊断码。加 `--preview` 后输入 `yes` 并回车才会写入 stdout，其他输入或 EOF 取消 |
| `backup` | 关闭占用数据库的实例后，把会话数据备份到新目录并校验 |
| `restore` | 恢复到新目录并生成 config.json，默认沿用原工作区身份 |
| `restore --project-copy` | 从稳定的源会话创建新分支并绑定另存的项目副本。配置有关联工作区时，同时指定它的副本 |
| `data usage` | 只读统计主库、内容库、子库、隔离编码目录和伴随文件 |
| `delete --preview` | 列出目标会话、后代、未决状态和本次删除的确认值 |
| `delete --apply --confirm-scope TOKEN` | 删除与预览确认值对应的范围 |
| `--discard-unresolved` | 仅和 `--apply` 一起使用。放弃恢复未决操作的机会，已经完成的操作仍然生效 |
| `delete --retry` | 继续上次未完成的文件清理。省略会话 ID、确认值和 `--discard-unresolved` |

两种导出都默认输出缩进 JSON，`--json` 输出紧凑 JSON，`--markdown` 输出 Markdown。后两个选项互斥。

- 普通导出和诊断报告的 `schema_version` 都是 2。分享前确认报告为 `session_diagnostic`，并检查预览内容。
- 普通导出即使标有 `disclosure.redacted`，也可能含有用户粘贴的凭据、源码和路径。过滤范围包括账号与凭据配置、原始执行和恢复记录、内容库字节、模型私有状态和敏感工具结果。
- 要恢复会话，请用 `backup`。另存项目和 Git 状态、隔离编码目录、规则与 Skill、未捕获的附件源文件、环境凭据和外部 MCP OAuth 存储。

## 扩展与控制器

```text
codepursuit skills list --config CONFIG [--json]
codepursuit skills show --config CONFIG [--json] NAME
codepursuit skills import --config CONFIG --format opencode-command --source FILE.md
              --name NAME --target personal|workspace [--description TEXT] [--json] [--apply PREVIEW_ID]
codepursuit skills import --config CONFIG --format skill-directory --source DIRECTORY
              --name NAME --target personal|workspace [--json] [--apply PREVIEW_ID]
codepursuit mcp login --config CONFIG SERVER_ID
codepursuit mcp logout --config CONFIG SERVER_ID
codepursuit mcp status --config CONFIG [SERVER_ID]
codepursuit mcp reload --config CONFIG SESSION_ID
codepursuit headless CONFIG [--session EXISTING_SESSION_ID] [--local-approvals]
```

- `skills list` 列出本地 Skill，`skills show` 查看正文。`skills import` 先预览，核对来源和目标后给原命令加 `--apply PREVIEW_ID` 才会写入。`--description` 只用于 OpenCode 命令。
- `mcp login` 和 `logout` 管理指定服务的认证。登录会联系服务，发现授权服务器并注册客户端。`status` 不指定 ID 时列出全部服务。`reload` 核对会话绑定并更新工具目录，可能启动或连接服务。
- `headless` 用标准输入和输出双向传输 JSONL。`--session` 选择已有会话。`--local-approvals` 仅适用于 `ask`、`auto` 或 `interactive`，其他策略会在第一帧前退出 2。进程退出 0 仍需核对任务状态。断线后按 [Headless 协议](headless.md#reconnect)补读原记录。

## 交互命令

除标有 CLI 或 TUI 的命令外，两种界面都能用。`TEXT` 表示要输入的文字，`focus` 表示审查或压缩的重点。

### 会话、草稿与输入

| 命令 | 用途 |
|---|---|
| `/help`、`/help zh`、`/help en` | 在空闲输入框打开本地帮助、中文或英文快速上手，不改变回复偏好 |
| `/new` | 沿用已加载的配置新建会话，项目文件保持原样 |
| `/rename [NAME \| --clear]` | 查看、更改或清除当前会话名称 |
| `/config [preview\|keep\|new]` | 预览配置变化。用 `keep` 保留当前设置，用 `new` 按刚才的预览创建新会话 |
| `/resume [SESSION_ID]` | TUI 打开选择器，CLI 列出会话。两者都可按 ID 直接切换 |
| `/resume --all` | 在 TUI 中跨项目选择默认配置里的会话 |
| `/fork` | 从已保存的对话创建分支，共用项目文件 |
| `/fork --from [N]` | 选择旧请求。N 为从 1 开始的序号，旧请求成为分支草稿 |
| `/exit [--without-saving]` | 空闲时保存并退出。加选项跳过本次保存，已自动保存的内容仍在 |
| `/quit [--without-saving]` | `/exit` 的别名。TUI 补全显示 `/exit` |

#### 找回未发送的输入

提交被拒或结果未知时，先查恢复项。它们与普通草稿分开保存，ID 可用唯一前缀。重开后不会自动重发。

| 命令 | 用途 |
|---|---|
| `/draft [list]` | 查看当前输入与未接纳恢复项的 ID、状态和预览 |
| `/draft show ID` | 查看指定恢复项的完整正文、附件和状态 |
| `/draft edit ID` | 编辑已拒绝恢复项的独立副本 |
| `/draft save` | CLI 将编辑副本合回原项，或保存未提交的指导。两者都没有时保存普通草稿 |
| `/draft cancel` | 核实并取消尚未确认的提交。CLI 还可放弃恢复项编辑或未提交的指导，返回原草稿 |
| `/draft delete ID` | 删除指定的已拒绝恢复项 |
| `/draft send ID` | 将已拒绝恢复项作为新消息发送。任务运行中会加入队列 |
| `/draft check ID` | 核实指定的未知提交结果 |
| `/draft clear` | 清除当前普通输入与附件选择 |
| `/retry` | 先核实并继续尚未确认的原提交。没有待确认提交时，CLI 重新发送保留的输入 |

CLI 编辑恢复项时，普通输入行替换副本正文，超过 64 KiB 的行另存为材料。恢复列表已满时，先清理旧项，再用 `/draft save` 保留未提交的指导。要再次指导当前任务，用 `/steer`。

#### 材料、附件与 Skill

| 命令 | 用途 |
|---|---|
| `/material [list]` | 查看本会话的材料和当前选择。只发送选中的片段，重复范围只保留一份 |
| `/material add PATH` | 导入 UTF-8 文件作为本地材料 |
| `/material show ID` | 查看材料原文 |
| `/material select ID START:END` | 追加行范围。从 1 起算，包含首尾两行 |
| `/material select ID bytes:START:END` | 追加 UTF-8 字节范围。从 0 起算，不含结束位置 |
| `/material select ID none` | 清除该材料在当前输入中的全部选择 |
| `/material replace ID N RANGE` | 在原位置替换第 N 段选择。N 从 1 起算，范围用行号或 `bytes:START:END` |
| `/material unselect ID N` | 移除第 N 段选择，后续片段重新编号 |
| `/material delete ID` | 从当前输入移除相应选择并保存，再删除原材料。其他已保存输入和队列保留自己的选择 |
| `/attach [PATH]` | 选择文件，或查看附件列表 |
| `/attach-lines START:END PATH` | 预览、选择从 1 起算、包含首尾的文本行 |
| `/image preview N` / `/image reset N` | 预览选中的 PNG 或恢复保留的原图。编号见 `/attach`，从 1 开始 |
| `/image transform N [--crop X Y W H] [--fit MAX_W MAX_H]` | 从原图裁剪或缩放，至少给一组选项。两组都给时先裁剪再缩放 |
| `/detach PATH` | 移除附件选择 |
| `/skills` | 浏览 Skill 目录 |
| `/template --preview NAME [ARGUMENTS]` | 预览展开文字、来源、会话设置和工具，保留原草稿 |
| `/template NAME [ARGUMENTS]` | 用展开文字替换普通草稿，保留附件，等待用户发送 |
| `/skill NAME TASK` | 使用选定 Skill 提交具体任务 |
| `/coding-role NAME TASK` | 为新编码子任务指定 Skill 中定义的角色说明和模型偏好 |
| `! COMMAND` | 从工作区根运行本地命令。编码会话须处于 Build 模式，先移除待发附件。`ask` 和 `auto` 禁网，`full` 使用宿主机权限 |

### 模型、权限与模式

| 命令 | 用途 |
|---|---|
| `/status` | 查看会话、配置来源、模型设置、规则、上下文和用量 |
| `/model [EXACT_MODEL_ID]` | 无参数查询账号目录，有参数直接选择当前服务的模型。模型 ID 与选项重名时用 `/model -- EXACT_MODEL_ID` |
| `/model --public-history EXACT_MODEL_ID` | 确认换模型，保留可见消息及工具调用和结果，省去不兼容的私有状态 |
| `/effort [EXACT \| default]` | 查看或选择推理强度，`default` 会省略该参数 |
| `/thinking` | 查看当前模型的思考设置 |
| `/thinking default` | 省略原生 `thinking` 参数 |
| `/thinking adaptive` | Anthropic adaptive 模式 |
| `/thinking enabled N` | Anthropic 预算，至少 1024 且小于输出上限 |
| `/thinking level EXACT` | Gemini 原生 level |
| `/thinking budget INTEGER` | Gemini 思考预算，范围为 -1 到 2147483647 |
| `/language [auto\|zh\|en\|ja\|ko\|es\|fr\|de\|pt]` | 查看或保存回复语言偏好，也可输入菜单中的名称，如 `/language 中文` |
| `/permissions [ask\|auto\|full]` | 查看或切换审批模式。进程内切换同库会话时会沿用该模式 |
| `/permissions rules` | 查看允许重复的 MCP 调用和参数 |
| `/permissions revoke ID` / `/permissions revoke all` | 撤销临时许可 |
| `/plan [on\|off\|status]` | 省略参数或用 `on` 进入规划，`status` 查看模式，`off` 回到执行（Build）模式 |
| `/plan list [BEFORE]` | 查看最近 10 个已提交回答的编号和预览，用 BEFORE 查看该编号之前的回答 |
| `/plan show N` | 在规划模式查看第 N 个回答、该轮用户要求及后续讨论 |
| `/plan implement [N]` | 将编号对应的方案与后续讨论存为普通草稿，切到 Build 后等待发送。省略编号时仅采用最近的完整回答 |
| `/goal [status]` | 查看目标、使用量和未知请求 |
| `/goal set [--tokens N] OBJECTIVE` | 保存并激活持续目标，可选正整数预算 |
| `/goal pause` / `/goal resume` / `/goal clear` | 暂停、恢复自动推进或清除目标 |
| `/goal budget N` / `/goal budget none` | 调整或移除预算，原暂停状态保留 |

可用的推理选项取决于当前 API。Anthropic 缺少模型目录信息时，单独输入 `/effort` 或 `/thinking` 会联网查询。

激活目标后，会话空闲时会自动请求模型。每次发送前检查预算，已发出的请求可能让总用量超出预算。重开时目标暂停，先用 `/goal status` 核对进度，再用 `/goal resume` 恢复。

### 运行、检查与恢复

| 命令 | 用途 |
|---|---|
| `/approval [cancel]` | 行式 CLI 查看当前审批的可用决定和六位码。按提示回复，例如 `/123456 allow`。`/approval cancel` 返回草稿，审批继续等待 |
| `/answer TEXT` | 待答时提交原文。去掉命令名及一个空格，其余文字保持原样 |
| `/steer TEXT` | 向正在进行的任务补充要求。暂时无法采用的指导可能进入暂停队列或恢复项 |
| `/queue [show ID \| recall [ID] \| delete ID \| first ID \| send \| clear]` | 查看、取回、删除、移到队首、继续或清空待发项。运行中可删除和调整顺序，取回须空闲且队列暂停 |
| `/interrupt` | 中断当前工作，并请求停止本会话的受监督后台任务 |
| `/partial [list]` | 列出已保存的未完成回答。保留列表里 ID 的引号和转义 |
| `/partial show ATTEMPT ITEM [OFFSET]` | 本地读取一页原文。续读时填上一页显示的字节位置 |
| `/partial continue ATTEMPT [说明]` | 带上原输出的来源发起新的模型请求 |
| `/compact [focus]` | 空闲时请求模型摘要旧上下文 |

待答时，`!` 开头的文字也作为答案。要原样回答一条命令，输入 `/answer /goal status`。要先中断，在 CLI 输入 `/interrupt`，或在 TUI 关闭面板和选区后按 Esc。

#### 后台任务

| 命令 | 用途 |
|---|---|
| `/tasks [TASK_ID]` | 查看后台进程和子任务的列表或详情 |
| `/tasks output TASK_ID [stdout\|stderr [OFFSET]]` | CLI 读取后台进程日志。默认从 stdout 开头读取，OFFSET 是原始输出流的字节位置，包含未保留的区间。终端进程合并两个输出流 |
| `/tasks approve TASK_ID` | 查看该后台任务的当前审批。CLI 使用新显示的六位码回复，TUI 在审批卡上决定 |
| `/tasks wait TASK_ID [WAIT_MS]` | 等待任务结束或超时，显示一次状态。默认 30000 毫秒，范围 0–30000 |
| `/tasks stop TASK_ID` | 请求停止一个指定任务。只填一个任务号，再用 `/tasks` 核对状态 |
| `/tasks acknowledge TASK_ID` | [核对中止的后台编码任务](usage.md#interrupted-coding-task)后，保留未知结果和隔离目录，允许继续父会话 |
| `/tasks release TASK_ID [--discard TOKEN]` | 释放已停止的最新编码任务工作区。有改动时先保留，按[提示另存并确认](usage.md#release-coding-workspace) |

#### 检查与回退

| 命令 | 用途 |
|---|---|
| `/checkpoint` | 会话空闲时保存检查点 |
| `/rewind [--to CHECKPOINT_ID] [--apply]` | 默认预览最近的检查点。`/rewind --apply` 应用本会话刚预览的回退计划 |
| `/changes [--workspace ID] [--staged \| --base REF]` | 查看 Git 差异。在 TUI 按 v 查看检查详情，按 Esc 返回差异 |
| `/changes ... --path PATH` | 在 CLI 中限定路径。`--path` 后所有文字都算作路径，请将它放在末尾 |
| `/changes --history [--workspace ID] --path PATH` | 在 CLI 中查受管历史，不能与 `--staged` 或 `--base` 合用。在 TUI 选择文件后按 m |
| `/changes --check-files` | 对照最近一次检查所选文件的版本与磁盘现状 |
| `/changes --check-files --list` | 列出历史检查、所选文件、尝试 ID 和效果 ID |
| `/changes --check-files ATTEMPT_ID EFFECT_ID` | 查看指定检查的文件版本比较 |
| `/changes --check-files --result` | TUI 查看上次比较的结果。要重新读取文件，运行 `/changes --check-files` |

#### 审查与复核

`/review --base HEAD --path "billing dir" 检查退款` 比较该目录的当前文件和 `HEAD`。暂存审查只评估暂存差异，工作区文件提供上下文。除 `--status` 外，[审查和复核](usage.md#review)会请求模型，可能计费。

| 命令 | 用途 |
|---|---|
| `/review [--workspace ID] [--staged \| --uncommitted \| --base REF \| --commit REV] [--path PATH] [focus]` | 只读模型审查。可在所选根检查本地改动或指定提交。选项放在 focus 前，含空格的路径用引号或反斜杠转义 |
| `/review [--workspace ID] --branch HEAD (--base BASE \| --merge-base BASE) [--path PATH] [focus]` | 审查目标分支。用 `--base` 直接比较两个版本，或用 `--merge-base` 检查分岔以来目标分支引入的变化 |
| `/review --status CHILD_ID` | 在父会话中核对已保存的分支审查与当前 Git 引用。显示原先和当前的比较起点、目标提交及基准引用的移动情况。查询只读取本地 Git |
| `/review --continue CHILD_ID FOCUS` | 在原来的子会话继续提交或分支审查。大范围 `--uncommitted` 结果显示续读命令时，可补读缺失和过期的范围 |
| `/review --recheck CHILD_ID [FOCUS]` | 在原来的子会话复核本地审查的修复，使用原选中路径与当前工作区或暂存差异。`--base` 审查保留固定基线 |

#### 查看记录、文件和服务

| 命令 | 用途 |
|---|---|
| `/tools [N [stdout\|stderr [OFFSET]]]` | CLI 按本轮调用顺序列出工具，含参数被拒的项。N 从 1 起，查看结果或未执行原因。仅有保留输出时可分流读取，OFFSET 按保留字节计数，跳过缺失区间。续读用页面给出的 `Next` 命令 |
| `/inspect` | 在 TUI 中查看最新工具活动的详情 |
| `/search [QUERY]` | TUI 搜索当前已保存会话。行式 CLI 需带搜索词，按原文查找，不区分大小写，按顺序显示最后 20 个命中行 |
| `/copy` | 在 TUI 中请求终端复制最近完整回答 |
| `/open PATH[:LINE[:COLUMN]]` / `/open PATH#LLINE` | 在 TUI 中预览磁盘文本，含空格路径加引号 |
| `/open --external PATH` | 在 TUI 中通过本地查看器打开文件 |
| `/mcp [reload]` | 查看 MCP 配置与工具，或显式重载 |
| `/lsp` | 查看语言服务配置与状态 |
| `/hooks` | 查看编辑后检查的配置与状态 |

## TUI 快捷键

按键随当前焦点处理。帮助、详情等面板优先接收自己的按键，审批卡片获得焦点时才接受审批。

| 场景 | 按键 |
|---|---|
| 发送与换行 | Enter 发送/入队，Ctrl+J 换行。部分终端也支持 Shift+Enter |
| 输入历史 | 第一行用 ↑↓ 浏览，↓ 返回草稿。空闲且队列暂停时，空输入框按 ↑ 会把队首移到草稿，↓ 不会放回。只查历史用 Ctrl+R |
| 编辑输入 | Ctrl+A/E 行首/尾，Ctrl+U/K 删到行首/尾。草稿和回答用 Ctrl+Y 粘回删除的文字 |
| 按词编辑 | Ctrl+←/→ 或 Alt+B/F 按词移动。Ctrl+Backspace 或 Alt+Backspace 向前删一段，Ctrl+Delete 或 Alt+D 向后删一段。Ctrl+W 一次删到前一个空白处 |
| 选择文字 | 草稿、回答和拒绝理由都能用 Shift+←/→ 逐字选择，Ctrl+Shift+←/→ 逐词选择。草稿和回答也可拖选 |
| 选择多处文字 | Alt+M 固定当前选区，移动后再按住 Shift 选择。Delete 或 Backspace 一起删除，Esc 取消选择 |
| 撤销编辑 | Ctrl+_ 撤销当前草稿、回答或拒绝理由的上一步文字编辑。部分键盘上按 Ctrl+Shift+- |
| 外部编辑 | Ctrl+G 用 `VISUAL` 指定的编辑器，留空时用 `EDITOR` |
| 用系统听写起草 | 普通草稿空闲时按 F9 开始接收文字，Enter 换行。先关闭系统听写，再按 F9 或 Esc 预览。预览时按 F9 继续编辑，F10 保留草稿，Ctrl+X 恢复原稿 |
| 补全 | `/` 命令，`@` 工作区路径。上下键选择，Tab/Enter 或鼠标点击接受，Esc 只关候选。继续编辑可重新打开候选 |
| 恢复清稿 | 空闲时用 Esc 或 Ctrl+C 清空普通草稿后，在空输入框按 F5 恢复正文、光标和附件选择。开始编辑新稿、切换会话或退出后失效 |
| 回答问题 | PgUp/PgDn 翻阅问题和选项，空回答框按数字选取，Enter 提交回答。原追问和附件保留，答完回到原光标位置 |
| 新建与切换 | Ctrl+N 新会话，Ctrl+P 选择会话，选择器 Ctrl+A 跨项目 |
| 帮助与详情 | 空输入 `?` 或 `/help`，Ctrl+O 查看活动或会话详情 |
| 阅读对话 | PgUp/PgDn 或滚轮，End 回到末尾，Ctrl+F 搜索会话 |
| 搜索结果 | ↑↓ 切换命中，Enter 从命中处阅读原文，Esc 返回原对话 |
| 阅读原文 | 方向键移动，PgUp/PgDn 翻页，按住 Shift 扩选。n/N 切换命中，`/` 返回搜索，Esc 返回原对话 |
| 活动焦点 | F6/Shift+F6 聚焦，F7 展开/收起，Ctrl+T 展开/收起全部工具组 |
| 分支审查状态 | 空闲时用 F6 聚焦已保存的分支审查，按 F8 核对当前 Git 引用。Esc 关闭状态面板后可接着编辑原有草稿 |
| 阅读详情 | `[`/`]` 前后活动，按面板提示分页/切流，Esc 返回 |
| 后台输出 | G 最新保留输出，n/p 分页，s 切流，o 显示/隐藏输出 |
| 差异浏览 | ↑↓ 选文件并显示差异，PgUp/PgDn 滚动，`/` 筛选，Enter 结束筛选。w 工作区、s 暂存区、m 受管历史、v 检查、r 刷新 |
| 本地审批 | F2 查看，Y/Enter 允许一次，N 拒绝，R 填写拒绝原因，Esc 回到草稿。合格文件审批用 A，本地 MCP 重复调用用 P |
| 复制 | 拖选后 Ctrl+C 请求 OSC52 复制。阅读原文时可跨屏选择，无选区时复制光标所在消息。`/copy` 复制最近完整回答 |
| 源码 | Ctrl+点击本地链接。预览中 e 编辑器、v 查看器、Esc 返回 |
| 中断 | Esc 先关当前面板、选区或候选。回到输入框后再按，运行中中断，空闲时清稿。Ctrl+C 有选区时复制，否则中断或清稿 |
| 退出与暂挂 | Ctrl+Q 保存退出，执行中会请求中断。遇到 `External approval` 或 `Review only` 时保留待审批请求。Unix 上 Ctrl+Z 暂挂，用 `fg` 返回 |

例如，光标在 `src/模块/main.rs` 末尾时，Alt+Backspace 删除 `rs`，Ctrl+W 删除整条路径。Ctrl+_ 恢复原文和光标。相邻的连续键入可一起撤销，每次粘贴单独撤销。使用终端的括号粘贴时，CR、CRLF 和 LF 都会在三个输入框中换行。

每个输入框最多保留 32 步撤销记录。撤销文字会恢复原选区，保留附件。更换附件、切到历史输入或临时命令、清稿、提交、切换会话或退出会结束这段记录。召回历史输入后，第一次编辑也能撤销，最多回到该条历史的原文。问题和审批使用各自的记录，回到草稿后可继续撤销草稿编辑。

**在 TUI 回答框中，`/exit`、`/quit` 和 `/interrupt` 都会作为答案发出。** 要中断，先关闭面板和选区，再按 Esc。回答框为空或只有空白时，Enter 会提示填写答案。

连续提问时，每道题都从开头显示。切换问题或恢复追问时，尚未处理的按键和粘贴会被忽略。重开后仍有待答问题时，按 F3 查看完整提示。未提交的答案要重新输入，已保存的追问和附件会在答完后恢复。

A 仅用于主会话 `interactive` 模式下的受管文件审批。P 只允许重复相同参数的合格本地 stdio MCP 调用。外部控制器负责 `external` 审批。复制、响铃、外部编辑和打开文件取决于终端及本机程序。`tui_notifications` 默认关闭。

## 输出与退出码

一次性 `run` 把最终回答写到标准输出（stdout），把启动信息、活动、工具详情和错误写到标准错误（stderr）。服务明确标记为 `commentary` 的进度消息也写到 stderr。没有这项标记时，保留最后一次请求的全部正文。

脚本调用 `run --json` 时，先检查退出码，再读 stdout。**退出码相同，输出格式可能不同。** 例如正文超过 64 KiB 和全空白输入都退出 2，前者返回 `run.rejected`，后者只在 stderr 提示原因。加载配置失败时也可能没有 JSON。

输入已接纳时，程序返回 ProductView v2，其中包含同一会话的旧记录。要提取本次结果，请按下面的顺序核对。

1. 核对 `session_id` 和 `runtime.turn.state`。一次性任务完成应为 `committed`，等待审批或问题时先处理原会话。
2. 遍历 `items[].content`，仅处理 `value.turn_id` 与 `runtime.turn.turn_id` 相同的条目。检查本轮所有 `tool` 的 `value.state` 和 `value.outcome`，以及 `tool_rejected`。工具被拒后模型仍可能完成回答，进程也可能退出 0。
3. 如需最后一次模型请求的回答，按原顺序收集 `kind: "assistant"` 且 `value.attempt_id` 等于 `current_attempt.attempt_id` 的 `value.text`。可能有多条，包含进度说明。没有匹配项时，保留答案缺失状态。要求单个 JSON 结果时，先确认恰好一条，再校验内容。

如果收到版本 1 的输入失败对象，按 `kind` 判断是否可以重发。

| `kind` | 接下来怎么做 |
|---|---|
| `run.rejected` | 本次没有新轮次。根据 `problem.code` 和 `problem.remediation` 处理。旧轮次仍在等待时，先用 `inspect` 查看，再用 `resume` 处理。 |
| `run.outcome_unknown` | 保存输入或确认接纳时发生故障。先核对会话和恢复项，用 `/draft check ID` 检查未知提交，确认未接纳后再提交。 |

`turn_created` 和 `provider_dispatched` 分别说明是否创建新轮次、是否发出了模型请求。`null` 表示无法确认。例如，压缩旧历史后新附件仍超过限制，前者为 `false`，后者为 `true`。这次压缩请求只含旧历史。

单次 `run` 保存回答后，会等本轮设置了执行期限的后台检查结束。脚本先读进程退出码，再看 `background_tasks` 中相应任务的终态和 `exit_code`。例如，回答已保存但检查退出 7 时，本轮仍是 `committed`，命令退出 3。未设置自动期限且仍在运行的检查会随会话关闭而取消，命令退出 4。等待时按 Ctrl+C 会停止检查并退出 130，已保存的回答可通过 `inspect` 查看。

非交互运行遇到审批或问题时会保留等待状态。需要双向响应的自动化可用 Headless。一次性命令应同时检查退出码和任务状态。

| 退出码 | 含义 |
|---|---|
| `0` | 请求或本地操作成功 |
| `2` | 参数或配置错误、许可过期、一次性任务正文超过 64 KiB 等 |
| `3` | 运行、存储或 I/O 失败。附件不存在、过大或 Skill 名称格式错误也可能在请求模型前退出 3 |
| `4` | 需要审批、回答、恢复或其他处理。部分管理命令也以此表示受阻 |
| `130` | 已中断 |

管理命令还会报告诊断检查项、探测失败原因、删除后的 `cleanup_pending` 或回退冲突。看到 `Broken pipe` 时，先[核对原输入和本轮状态](sessions.md#outcome-unknown)。回答可能已保存，直接重试可能让工具执行两次。

## 准备反馈草稿

```bash
codepursuit feedback
codepursuit feedback --private
```

两条命令都只向终端打印模板，附上程序版本、构建来源和支持的数据格式。无需配置，即使会话打不开也能用。请在本机编辑副本，勿把报告正文当作命令参数。命令不会读取会话、保存草稿或发送报告。

普通问题可按[反馈步骤](sessions.md#feedback)提供虚构示例。发现漏洞、怀疑资料外泄或发生意外操作时，先[暂停相关任务，限制影响](sessions.md#private-report)。用 `--private` 查看私密草稿模板，核实接收人和可见范围前请勿发送。
