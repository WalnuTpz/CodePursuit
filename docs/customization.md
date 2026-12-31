# 定制规则、流程与工具

把每次都要遵守的约定放进项目规则。只在特定任务中使用的说明，可以保存为 Skill。两者都不会改变工具权限。

| 想做什么 | 在会话里确认 |
|---|---|
| [加载个人和项目规则](#rules) | `/status` 查看规则来源和适用目录 |
| [复用 Skill、模板和编码角色](#skills) | `/skills` 查看正文来源和调用限制 |
| [迁入其他助手的项目设置](#import-project) | `/template --preview NAME` 检查迁入的命令 |
| [编辑后自动检查](#hooks) | `/hooks` 核对命令、工作目录和超时 |
| [查询类型、定义、引用和诊断](#lsp) | `/lsp` 查看语言服务器提供的查询 |
| [连接 MCP 工具服务](#mcp) | `/mcp` 查看已加载的服务、工具和错误 |

还没有配置时，先在项目根目录运行 `codepursuit init`，记下 `Created` 一行中的文件路径。已有会话时，可在 CLI 的 `/status` 或 TUI 会话详情里找到路径。迁入其他助手的项目时，可直接按迁入步骤创建独立配置。

修改前备份原配置。在 Bash 中用 `config` 指向要修改的文件。下文的 JSON 配置片段只列出需要增改的字段，保留文件中其余内容。

```bash
config='/absolute/path/to/config.json'
codepursuit config show --config "$config"
```

更改规则来源、排除项、编辑后检查或语言服务后，再用 `config show` 检查。执行 `codepursuit new --config "$config"` 新建会话。恢复旧会话时仍需原设置。只改 MCP 服务时，可在空闲的会话中用 `/mcp reload` 重载。

<a id="rules"></a>
<a id="项目规则"></a>

## 让模型了解项目约定

把构建方式、测试要求和代码约定写进主工作区的 `AGENTS.md`。每份规则须为 UTF-8，最多 64 KiB。

```markdown
# 项目约定

修改解析器时运行 cargo test -p parser。
保留错误消息中的输入位置。新增语法需要真实输入回归。
```

将配置中的 `instruction_policy` 设为 `agents`。新建会话后，在 `/status` 中找到 `Rule source`，核对路径、适用目录和启用状态。

```json
{ "instruction_policy": "agents" }
```

### 选择自动加载范围

`instruction_policy` 必填，同时控制规则和 Skill 的自动加载。交互式 `init` 会先预览来源。直接按 Enter 或非交互运行时省略该选项，都会保存 `disabled`。要直接启用项目规则，初始化时传 `--instruction-policy agents`。

| 值 | 个人来源 | 主工作区来源 |
|---|---|---|
| `disabled` | 关闭自动加载 | 关闭自动加载。仍可显式选择 Skill |
| `personal` | 个人 `AGENTS.md` 和 Skills | 关闭项目规则及项目 Skills |
| `agents` | 个人 `AGENTS.md` 和 Skills | 项目 `AGENTS.md` 和 Skills |
| `agents_and_claude` | 与 `agents` 相同 | 项目 `AGENTS.md`、同目录链的 `CLAUDE.md` 和 Skills |

个人目录为 `$XDG_CONFIG_HOME/codepursuit`。若变量未设或使用相对路径，则使用 `$HOME/.config/codepursuit`，`HOME` 须为绝对路径。个人来源只读取这里的 `AGENTS.md` 和 `skills/` 下的 Skill。

启用项目来源后，先加载个人规则，再从主工作区根目录逐层向下加载。子目录规则只适用于该目录及其子目录。同一目录先读 `AGENTS.md`，选了 `agents_and_claude` 后再读 `CLAUDE.md`。关联项目和参考目录都不自动加载规则或 Skill。

初次查看陌生项目时，可选 `disabled` 或 `personal`。若只想让模型参考一份文件，运行 `codepursuit run --config "$config" --attach AGENTS.md "概括这份项目约定"`。这会把文件作为附件发给模型，后续请求也可能带上它，但不会开启自动规则。

### 规则何时刷新

打开会话、提交新输入或主动压缩历史时，CodePursuit 会重新读取已知目录的规则。只改规则正文时，下一次输入即可使用新版，无需新建会话。加载的规则仍受上下文容量限制。

| 何时检查 | 对本次任务的影响 |
|---|---|
| `workspace.read` 或 `workspace.list` 成功后 | 下次请求带上从主项目根目录到访问位置的最新规则。同一轮再次访问也会刷新。显式指定主项目 ID 和省略 `workspace_id` 效果相同 |
| 获准修改文件后、实际写入前 | 写入、补丁和删除检查文件所在目录。移动同时检查来源和目标。普通进程写文件不经过这项检查 |
| 重开会话 | 从历史找回成功读取、列出、编辑过的目录和需要重新判断的目录，再加载当前规则。已完成的编辑和已保存的历史保持原样 |

例如，模型提议在 `src/parser/` 新建文件，却还没读到该目录的 `AGENTS.md`。你会看到 `ProposalRejected` 和 `NotExecuted`，文件尚未创建。模型收到新规则后可以改写或放弃提案。同一批调用里先读后写，也按模型提出这批操作时看到的规则检查。

启用自动规则后，CodePursuit 在一批操作首次请求审批时保存规则范围和摘要。等待或重连期间规则有增删改动，或旧审批缺少可核对的摘要时，模型需重新判断。新提案仍需通过权限、审批和文件版本检查。外部控制器要用新的 `intent_digest` 匹配审批响应。

遇到读取失败、路径越界、文件超限或编码错误，按诊断修复文件或调整加载策略。必需来源出错会阻止打开会话或接收新输入。关闭自动加载后，状态查询和受管编辑都不会读取或发送规则正文。

### 排除指定规则文件

例如，要跳过第三方代码中的 `vendor/AGENTS.md`，保留项目其他规则和 Skill，可以加入下面的排除项。

```json
{
  "instruction_policy": "agents",
  "instruction_exclusions": [
    { "source": "workspace", "path": "vendor/AGENTS.md" }
  ]
}
```

`source` 和 `path` 必须同时匹配。`workspace` 支持项目内各目录的 `AGENTS.md` 和 `CLAUDE.md`，`personal` 只支持个人根目录的 `AGENTS.md`。上例仍会在访问 `vendor/pkg/` 时加载其中的 `AGENTS.md`，也不影响个人规则。

路径从对应来源的根目录算起，用 `/` 分隔，按字面匹配，不展开通配符。最多 4,096 字节、256 段。不能以 `/` 开头，不能含反斜杠、NUL、空路径段、`.` 或 `..`，首段不能以冒号结尾。相同来源和路径会排序去重。

也可以用命令行一次替换整个数组。要保留已有排除项，需把它们一并列出。

```bash
codepursuit config set --config "$config" instruction_exclusions \
  '[{"source":"workspace","path":"vendor/AGENTS.md"}]'
```

新建会话后，用 `/status` 确认来源旁显示 `excluded by instruction_exclusions`。排除在读取正文前生效，文件缺失、损坏或超限都不会阻止加载。显式读取和附件仍按原权限处理。要取消全部排除，用 `codepursuit config unset --config "$config" instruction_exclusions` 或将数组设为 `[]`。

会话保存创建时的排除项。新建的调查、直接审查和编码子任务沿用父会话的排除项，续作时使用子任务原有的设置。项目路径相对各子任务的实际主目录解释，隔离编码子任务使用自己的工作区。个人规则仍遵守子任务原有的来源范围。

<a id="skills"></a>
<a id="技能"></a>

## 把工作流程保存为 Skill

Skill 是有名称的任务说明，可以附带脚本和参考文件。在 Build 模式下，模型先看到可自动调用的名称和描述，按需读取正文。Plan 模式不提供这份目录。手动使用时按目的选择命令。

| 在会话中输入 | 结果 |
|---|---|
| `/skill NAME 任务` | 提交任务，完整 `SKILL.md` 作为本轮附件，保留原文 |
| `/template NAME 参数` | 展开正文，准备可编辑的草稿。不会发送，也不会授权读取仅限手动调用的 Skill |
| `/coding-role NAME 任务` | 为这次请求中新建的编码子任务选择角色和模型偏好 |

### 创建并使用一个 Skill

在主工作区创建 `.agents/skills/review/SKILL.md`。若希望模型自动发现它，选择 `agents` 或 `agents_and_claude`。使用 `disabled` 仍可手动选择，`personal` 只查个人目录。

```markdown
---
name: review
description: 审查当前改动，定位功能错误和缺少的验证。
---

阅读相关实现和测试，报告能定位的缺陷及尚未验证的部分。
给出文件、行号、触发条件和建议的验证方法。
```

在终端运行以下命令。先看列表中 `review` 的 `source` 和 `automatic`，再查看完整正文。

```sh
codepursuit skills list --config "$config"
codepursuit skills show --config "$config" review
```

确认路径和正文后，在 CLI 或 TUI 中发送任务。

```text
/skill review 检查当前修改的边界条件
```

在 TUI 中也可以输入 `/skills`，选中 `review` 后按 F3 预览全文、来源和路径。Esc 返回原来的筛选与选择。Enter 只把 `/skill review ` 填入草稿，补上任务后再发送。

列表、预览和 `skills show` 都在本机只读执行。发送时才读取当时的完整正文，并把它保存为不可变附件。文件缺失或无效时返回 `session.skill_rejected`，不会开始新一轮任务。Headless 的 `input` 也可填写 `/skill NAME 任务`。

### 格式与发现规则

项目 Skill 位于 `.agents/skills/<name>/SKILL.md`，个人 Skill 位于个人根目录的 `skills/<name>/SKILL.md`。安装或更新时复制整个 Skill 目录，保留正文引用的支持文件。可以从[示例配方](../examples/README.md)选择已有流程。

`SKILL.md` 使用 UTF-8 Markdown，文件头（frontmatter）使用 YAML，首行和结束行各单独写 `---`，至少包含 `name` 和非空 `description`。名称与目录名相同，长度为 1–64 UTF-8 字节，匹配 `^[a-z0-9]+(-[a-z0-9]+)*$`。描述最多 1024 个字符，整个文件最多 64 KiB。

每个来源只列出 `skills` 的直接子目录，常规列表最多扫描 128 个目录项，超出时报告截断状态。发现时读取 `SKILL.md` 和同一目录里可选的 `agents/openai.yaml`（同样限 64 KiB），其他支持文件留待任务需要时按相对路径读取。

`personal` 只使用个人来源。其余策略下，手动查询都先查主项目，再查个人目录，包括 `disabled`。同名项目项即使仅限手动、缺少正文或格式错误，也会挡住个人版本。要恢复个人版本，移走整个项目同名目录。

### 仅在明确选择时使用

想让一个流程只能由用户选择，在文件头设置 `disable-model-invocation: true`。完整目录导入和直接发现都识别下列限制。

| 来源 | 文件 | 设置 |
|---|---|---|
| Claude Code 和 CodePursuit | `SKILL.md` 开头的 YAML | `disable-model-invocation: true` |
| OpenCode | `SKILL.md` 开头的 YAML | `metadata: {opencode/autoinvoke: false}` |
| Codex | `agents/openai.yaml` | `policy: {allow_implicit_invocation: false}` |

推荐使用 YAML 布尔值。OpenCode 的字段也接受 0、1 和对应的字符串，以及忽略大小写和首尾空格的 `true`、`false`、`yes`、`no`、`on`、`off` 字符串。只要一处要求手动调用，其他字段就不能重新开启自动调用。复制时请保留整个目录，单独复制正文会丢失 Codex 的设置。

在 `skills list` 中查看 `automatic`。显示 `manual-only` 时，可以在 `/skills`、`skills show` 和首次设置中查看该 Skill，但模型不会自动收到它的名称和描述。模型自行按名称调用 `skill.read` 时会收到需要用户选择的提示。

需要脚本判断时，给 `skills list` 或 `skills show` 加 `--json`，分别检查 `skills[]` 或 `descriptor` 中的字段。

| 字段 | 含义 |
|---|---|
| `source`、`path`、`local_path` | 采用的来源（`workspace` 或 `personal`）、相对路径和本地路径 |
| `automatic_enabled` | 当前来源策略和调用限制是否都允许自动调用 |
| `disable_model_invocation`、`invocation_note` | Skill 本身是否限制自动调用，以及限制原因。仅由策略关闭时也会给出原因，可自动调用时原因为 `null` |
| `shadowed_personal_path` | 被有效项目项遮蔽的有效个人版本路径，没有时为 `null` |

找不到预期的 Skill 时，依次检查以下几项。

1. 查看 `issues` 和 `shadowed_names`。格式错误的同名项目目录也会挡住个人版本。若目录含 CodePursuit 无法识别的设置，可能只允许手动调用。不支持的 `user-invocable` 设置、策略格式错误或文件不可读会阻止加载。
2. 查看 `truncated`。列表被截断时，用 `skills show` 按名查询，直接检查目标文件。
3. 若 `automatic_enabled` 为 `true` 但模型仍看不到它，检查描述长度。模型收到的目录另限 32 KiB，靠后的条目可能被省略。可缩短描述或显式输入 `/skill NAME 任务`。

修复后重新打开 `/skills`。下次输入会按当前策略刷新自动目录。手动调用限制不会改变普通文件读取、命令和网络权限。

### 正文、支持文件与执行

在 Build 主会话中，模型通过 `skill.read` 读取允许自动调用的 Skill。仅限手动调用或策略为 `disabled` 时，需要你在本轮用 `/skill` 或 `/coding-role` 选择同名、同来源的 Skill。下一轮需重新选择。Plan 可用 `/skill` 附上正文。Plan、调查和编码子任务都不提供 `skill.read`。

发送消息时只保存选中的文档。支持文件在模型请求读取时才打开。读取脚本只返回文本，不会执行。检查工具详情时可按以下规则判断读到了什么。

- `name` 必填。`relative_path` 默认为 `SKILL.md`，也可以是 Skill 目录内的相对路径。只读 UTF-8 普通文件，拒绝越界和通过符号链接逃逸。
- 单个资源最多 64 MiB，每页最多 48 KiB。看到 `truncated: true` 时，下一页沿用名称和路径，将 `next_offset` 填入 `offset`（UTF-8 字节），并原样传回 `read_version`。从非零位置续读时必须有版本（`sha256:` 加 64 位小写十六进制数字）。
- 每次读取前后都会核对同一来源的正文和调用限制。文件缺失、无效、期间发生变化或正文页不匹配时，工具报告原因，不返回该页，也不改读同名个人版本。文件更新后从 0 开始，省略旧版本。历史中的原附件和已读结果仍在。

<a id="prompt-templates"></a>

### 用参数准备任务草稿

在 `.agents/skills/compare/SKILL.md` 中写入参数占位符。下面的配置还把它限制为手动调用。

```markdown
---
name: compare
description: 对比两个方案的实现和验证成本。
disable-model-invocation: true
---

比较 $1 与 $2 的实现和验证成本。
本次完整要求：$ARGUMENTS
```

在 CLI 或 TUI 中先预览，再决定是否替换原草稿。

```text
/template --preview compare "方案 A" "方案 B" 重点检查恢复行为
/template compare "方案 A" "方案 B" 重点检查恢复行为
```

第一条命令保留原草稿和附件。CLI 打印预览后回到提示符，TUI 可滚动查看，按 Esc 返回。先看路径、会话设置和工具列表，尤其留意同名项目版本是否覆盖了个人版本。

第二条命令重新读取模板，去掉文件头，将 Skill 名称、来源、相对路径和展开后的正文写进草稿。上例前两个参数分别是 `方案 A`、`方案 B`，完整要求还包括引号和后面的检查重点。

| 写法 | 展开结果 |
|---|---|
| `$ARGUMENTS` | 名称后第一个分隔空白之后的完整原参数文字，包括引号 |
| `$1` 到 `$9` | 按引号和反斜杠分词后的第 1 到第 9 个参数 |
| `$$` | 字面 `$`，如 `$$1` 生成 `$1` |

其他 `$NAME`、`$10` 等保持原文。`$ARGUMENTS` 后紧接 ASCII 字母、数字或下划线时也不会展开。替换后的值不再展开。模板里的命令和环境变量名都只是文字。

只有正文使用位置参数时才按 shell 引用语法分词。缺参数、引号未闭合或末尾有未完成的转义都会报错。词首未引用的 `#` 开始行注释，传入问题编号可用 `"#42"` 或 `\#42`。只用 `$ARGUMENTS` 时，未配对引号也会保留。

- 展开后正文为空，或加上来源超过 64 KiB 时，准备失败，原草稿和附件保持不变。审批、问答和恢复输入要先完成。
- 准备成功会替换普通草稿文字，保留附件选择。之后即使源文件改变、删除或会话重开，也沿用已准备或编辑的草稿。
- TUI 可编辑后按 Enter 发送。CLI 显示完整预览，可输入替换文字或在空闲时用 `/retry` 发送。`/draft clear` 同时清除普通草稿和附件选择。

<a id="shared-review"></a>

### 在两个仓库复用边界条件审查流程

把下面的文件保存为 `$XDG_CONFIG_HOME/codepursuit/skills/boundary-review/SKILL.md`。未设置绝对的 `XDG_CONFIG_HOME` 时，用 `$HOME/.config/codepursuit/skills/boundary-review/SKILL.md`。两个项目共用这一份文件，每次只需给出实现和约定所在的文件。

```markdown
---
name: boundary-review
description: 按约定检查实现中的边界条件。
disable-model-invocation: true
---
读取「$1」和「$2」，对照约定检查实现。只报告有依据的问题。
核对恰好达到阈值和刚超过阈值两种输入，列出没有验证的部分。
每条发现按「文件与行号 | 输入 | 预期 | 实际」输出。
```

在两个项目各自的配置里设置相同的 `provider.model`。模型支持时，也可设置相同的 `provider.reasoning_effort`。只读审查可选 `builtin_policy` 为 `read_only`、`approval_policy` 为 `interactive`，同时检查已启用的扩展。分别打开新会话以采用配置中的模型。模板本身不会更换模型或选择编码角色。

在第一个仓库的 CLI 或 TUI 输入以下命令，替换为实际文件名。

```text
/template --preview boundary-review "price rules.py" contract.md
```

核对展开后的两个文件名、会话模型、审批方式和工具列表中的 `workspace.read`。预览列出项目和个人两个路径时，实际采用项目版本。要固定使用个人版本，可在审查配置里把 `instruction_policy` 设为 `personal` 并新建会话，这也会关闭项目规则。

确认后输入 `/template boundary-review "price rules.py" contract.md`。TUI 可按 F3 复核来源和工具，再按 Esc 返回编辑。第二个仓库复用同一条命令，换成它的文件名。

### 更新、修复与取消选择

- **更新**时直接修改文件，下次展开使用新正文。要改名，先将整个目录移到 `skills/` 外，修改 `name`，再用与新名称相同的目录名放回，避开已有目录。
- **停用**时移走整个目录，检查是否有另一份同名流程生效。只设置 `disable-model-invocation: true` 仍可手动使用。
- **检查改动**时重新打开 `/skills`，核对名称和来源，按 F3 从当前文件读取正文。如果是第一次创建个人根目录，需要重开会话。

修改源文件不会改写已准备的草稿、已入队的任务或历史附件。用 `/draft clear` 清除草稿及附件选择。任务运行中发送的 Skill 会连同当时的正文加入队列，可用 `/queue` 查看，`/queue clear` 清除全部待发项。

队列暂停后，若要编辑队首，CLI 使用 `/queue recall`，TUI 在输入为空时按 Up 取回。重开会话后队列仍会暂停，须用 `/queue send` 继续。

### 为编码子任务选择角色

在 Skill 的文件头加入 `coding` 对象，即可为新编码子任务指定模型和推理强度。

```yaml
---
name: implementer
description: 实现小范围修改，并提供原检查结果。
coding:
  model: exact-model-id
  effort: null
---
```

把 `exact-model-id` 换成实际模型 ID，在第二个 `---` 后写角色正文。输入 `/coding-role implementer 从提交 <完整 OID> 后台修复 parser 并检查` 提交任务。只有这次请求中新建的编码子任务使用这个角色，父会话的设置不变。`/skills` 显示角色定义和来源。浏览器中的 Enter 仍会填入普通 `/skill`，只附上材料。

| `coding` 字段 | 省略时 | 指定时 |
|---|---|---|
| `model` | 继承父会话当前模型 | 同一 Provider 连接的精确模型 ID，非空白字符串，最多 512 字节，不能为 `null` |
| `effort` | 继承父会话当前值 | YAML `null` 表示不发推理强度参数。字符串按原值发送，连 `default` 也会作为字符串发给服务 |

角色使用目标模型的限额，所选模型和 API 仍需支持这些选项。工具权限、审批、请求额度和期限继续生效。

继续原子任务时，CodePursuit 从子会话已保存的附件取回正文，沿用原角色、模型和推理强度。源文件改动或删除不影响已保存的角色。原附件缺失时会报告失败。可以另选普通 Skill 追加材料。要换角色，需新建子任务。

<a id="import-project"></a>
## 从 Claude Code、Codex 或 OpenCode 迁入项目

先检查项目规则和已有 Skill，能直接读取的文件留在原处。只想沿用项目规则时，跳过第 2 步。前两步都在本机完成，无需 API 密钥，也不创建会话。其他客户端的对话、登录状态、权限和服务配置不会迁入。

### 对照已有项目

| 原项目 | 直接读取 | 按需迁入或另配 |
|---|---|---|
| Claude Code | 选 `agents_and_claude` 读取项目 `CLAUDE.md` 和适用的 `AGENTS.md` | 用 `skill-directory` 预览 `.claude/skills/名称`。将旧命令改写为 Skill |
| Codex | 选 `agents` 读取项目 `AGENTS.md`，直接检查 `.agents/skills/名称/SKILL.md` | 其他位置的 Skill 用 `skill-directory`。按需要从 `.codex/config.toml` 挑选模型偏好、服务，在新配置中逐项设置 |
| OpenCode | 选 `agents` 读取项目 `AGENTS.md` | 用 `opencode-command` 将 Markdown 命令转为手动模板，完整 Skill 用 `skill-directory` |

两种项目策略都启用个人 `AGENTS.md` 和个人及项目 Skills。个人 `CLAUDE.md` 不会加载。检查同一目录中的两份规则是否冲突，CodePursuit 会先读 `AGENTS.md`，再读已启用的 `CLAUDE.md`。

### 1. 先检查来源和配置

在项目根目录打开 Bash。下例创建独立的只读配置，`config` 变量也会改为指向这份新文件。把 `my-project` 换成项目独用的目录名，确认仓库外的 `import.json` 和 `import.json.db` 都未占用。将服务和模型换成实际值。

```bash
config="$HOME/.local/share/codepursuit/my-project/import.json"
codepursuit init --config "$config" --workspace "$PWD" \
  --provider openai --model YOUR_MODEL_ID \
  --permission-mode ask --instruction-policy disabled &&
codepursuit config set --config "$config" builtin_policy read_only &&
codepursuit config set --config "$config" approval_policy interactive &&
codepursuit config show --config "$config" &&
codepursuit skills list --config "$config"
```

确认三项策略为 `read_only`、`interactive` 和 `disabled`。若命令中途失败，先核对路径和错误。即使关闭自动加载，`skills list` 仍会列出可手动选择的个人和项目 Skill。

初始化默认给予 30 天模型请求许可。只读工具能读取项目文件和 Git 历史。先检查旧配置、规则、脚本和历史中有没有不能发给模型的内容，必要时只在包含获准资料的独立副本中操作。启用自动加载后，普通提问也可能带上规则以及 Skill 名称和描述。

<a id="import"></a>
### 2. 只迁入需要的任务

以 `review` 为例。先用 `codepursuit skills show --config "$config" review` 检查同名项。路径和正文都符合预期时可跳过安装。没有可用版本时，按下表选目标，再按来源选择一种格式。

#### 选目标和来源

| 目标 | 写入位置 | 同名处理 |
|---|---|---|
| `--target workspace` | 主项目的 `.agents/skills/review/` | 会优先于同名个人项。策略为 `personal` 时禁止导入项目 |
| `--target personal` | 个人目录下的 `skills/review/` | 除 `personal` 策略外，项目有同名项就会阻止导入个人目录 |

两种目标都不合并或覆盖已有文件、目录或链接。想并存时换一个名称，迁入完整目录还须在副本里同步修改 `SKILL.md` 的 `name`。下文的检查和调用也要用新名称。

源和目标路径都须能表示为 UTF-8。下面两种格式选一种，把参数保存在同一个 Bash 的 `options` 数组里。相对源路径以终端当前目录为准，项目目标以配置中的主根为准。

#### 迁入含支持文件的 Skill

`--source` 指向包含 `SKILL.md` 的目录。`--name` 要与文件头的 `name` 一致。`skill-directory` 读取原说明，不接受 `--description`，不展开或补加占位符。

```bash
options=(--config "$config" --format skill-directory
  --source "$PWD/.claude/skills/review" --name review --target workspace)
```

- 原样保留普通文件的字节、空目录和文件所有者执行位。新目录权限 `0700`，普通文件 `0600`，所有者原有执行位的文件为 `0700`。二进制附件可保存，`skill.read` 只能读 UTF-8 文本。
- 一次最多 1,024 个文件或子目录，文件共计最多 64 MiB。`SKILL.md` 和可选的 `agents/openai.yaml` 各限 64 KiB。符号链接、特殊文件、`.git` 和不合规的相对路径会报错。
- 保留 `name`、`description`、`coding` 和手动调用限制。`license`、`compatibility` 和 `metadata` 的其他值要用字符串，仅作说明。`agents/openai.yaml` 的 `interface` 必须是映射，原样保存。导入不会安装依赖、执行脚本或连接服务。

<a id="import-command"></a>
#### 迁入已有命令文件

`opencode-command` 把一个 OpenCode Markdown 命令转为手动模板。源文件须为 UTF-8 普通文件，源文件与转换后的文档各限 64 KiB。`--name` 用小写英文字母或数字，单词间可以用单个连字符，最多 64 字节。

```bash
options=(--config "$config" --format opencode-command
  --source "$PWD/.opencode/commands/review.md" --name review --target workspace)
```

| 原命令内容 | 转换或处理方式 |
|---|---|
| 文件头的 `description` | 沿用原字符串。缺失或需替换时，在数组里加 `--description "检查本次改动"` |
| 其他文件头字段 | `agent`、`model`、`subagent`、`subtask` 等均阻止安装，按需另配 |
| 独立的 `$ARGUMENTS` | 保留完整参数。没有占位符时，在去掉首尾空白的正文后追加空行和 `$ARGUMENTS` |
| `$1` 等数字参数、`$ARGUMENTS[...]` 或与字母、数字、下划线相连的 `$ARGUMENTS` | 先在副本中改写。两种格式处理剩余参数的方式不同。需要按位置取值时，可直接[编写模板](#prompt-templates) |
| 动态 shell 块（感叹号紧接反引号） | 在副本里先改写为普通任务文字 |
| 其他美元符、`@path` | 美元符转义为 `$$`。`@path` 保留字面文字，附件仍需显式选择 |

转换结果带 `disable-model-invocation: true`。使用 `/template` 展开参数。

#### 先预览，再决定是否安装

在刚才的 Bash 中运行。此时不会写入目标，也不会执行脚本。

```bash
codepursuit skills import "${options[@]}"
```

核对 `Source`、`Target`、`Changes`、`Files` 和 `Candidate SKILL.md`。预览只列出支持文件的清单，安装前还需检查它们的内容。决定取消时停在这里即可。

即使预览命令成功退出，也要检查 `Blockers`。例如 `allowed-tools`、`model` 或 `agents/openai.yaml` 中的 `dependencies` 都需要另行处理。先在副本中整理，再重新预览。无法保留原有权限限制时，暂不安装。

看到 `Blockers: none` 且候选符合预期后，把下面的 `PREVIEW_ID` 换成刚才的 `Preview ID`，用相同参数安装。

```bash
codepursuit skills import "${options[@]}" --apply PREVIEW_ID
```

安装前会重新预览，成功后显示 `Skill import: applied`。若来源内容、支持文件清单、所有者执行位、选项、目标或来源策略有变化，按提示核对新预览。若提示目录已创建但同步失败，先检查目标和 `skills show`。文件可能已经可用，断电后能否保留尚未确认。

脚本可给预览和安装命令加 `--json`。除退出码外，预览还需检查 `blockers` 为空且 `preview_id` 有值，安装后确认 `applied` 为 `true`。

<a id="verify"></a>
### 3. 验证限制后再提交任务

第一次打开会话前，按需要调整自动加载范围。只打算手动调用时，保留 `disabled`。需要项目规则时，在下面的命令中选用 `agents` 或 `agents_and_claude`。

```bash
codepursuit config set --config "$config" instruction_policy agents
```

接着检查配置和导入结果。只迁入规则时，跳过 `skills show`。

```bash
codepursuit config show --config "$config"
codepursuit skills list --config "$config"
codepursuit skills show --config "$config" review
codepursuit provider models --config "$config"
```

核对来源、实际正文和模型连接。要求手动调用的任务应显示 `manual-only`。如果只看到 `disabled by instruction_policy`，改用项目策略后模型就可能自动调用它。手动限制只约束自动目录和 `skill.read`，普通文件读取仍按当前权限执行。

若沿用 OpenAI 示例，在同一 Bash 中按提示输入密钥。其他服务请把两处变量名都换成 `provider models` 显示的 `Credential source`。完成本地诊断后启动交互式 CLI。

```bash
read -rsp 'API key: ' OPENAI_API_KEY
printf '\n'
export OPENAI_API_KEY
codepursuit doctor --config "$config" &&
codepursuit run --config "$config"
```

在提示符依次输入 `/status`、`/skills` 和 `/mcp`，核对规则、任务和服务。然后选一种方式试用。发送任务会请求模型，可能计费。

| 要验证的内容 | 在 CLI 中怎么做 |
|---|---|
| 项目规则 | 就一条有明确答案的约定提问，例如“按项目规则，编号 0042 应保留几位？” |
| 导入的命令 | 用 `/template --preview review 本次改动` 核对展开结果。去掉 `--preview` 准备草稿，空闲时用 `/retry` 发送，或用 `/draft clear` 清除草稿和附件 |
| 完整 Skill | 用 `/skill review 本次改动` 直接提交任务。需要支持文件时，核对模型读取的是预期来源 |

要撤销安装，移走此次新增的整个目标目录，重开会话后检查是否有同名项生效。已准备的草稿、已入队的任务和已接纳的历史仍保留原文。

需要编辑、执行检查或连接服务时，保留这份只读配置，另建配置和会话。核对工具权限、审批方式、检查脚本和服务地址后再打开会话。启动时就可能运行本地服务或连接远端。

<a id="hooks"></a>
<a id="编辑后检查"></a>

## 编辑后立即检查代码

要让模型在改完代码后立即看到语法或静态检查错误，把检查命令放进 `after_edit`。同一批文件修改完成后，CodePursuit 按顺序运行检查，把诊断交给模型。**检查失败也会保留已写入的修改。**

### 配置一个检查

假设 Python 项目源码在 `src/`。将下列脚本保存为主工作区的 `tools/check_syntax.py`。它会检查所有 Python 源文件，没有找到源码时明确报错。

```python
import ast
from pathlib import Path

paths = sorted(Path("src").rglob("*.py"))
if not paths:
    raise SystemExit("src/ 下没有可检查的 Python 文件")
for path in paths:
    ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
print("Python 语法检查通过")
```

选用允许编辑的配置（`builtin_policy` 为 `coding`），在最外层加入 `after_edit` 数组。

```json
{
  "after_edit": [
    {
      "id": "python-syntax",
      "command": ["python3", "-B", "tools/check_syntax.py"],
      "cwd": null,
      "timeout_ms": 30000
    }
  ]
}
```

1. 用更新后的配置新建会话，输入 `/hooks`。应能看到 `python-syntax`、工作目录 `.` 和超时 `30000 ms`。这里的 `.` 表示主项目根目录。
2. 核对启动参数。含空格的参数和空参数分别带引号。参数会出现在终端和检查记录里，别把凭据写进去。
3. 让模型用文件工具完成一次主项目编辑。在 Check 活动、工具详情或 `/changes` 中查看退出状态和诊断。上例只检查 Python 语法，验证行为还需运行项目测试。

省略 `after_edit`、设为 `null` 或 `[]` 即关闭检查。每项只接受下表字段。

| 字段 | 类型 | 要求 |
|---|---|---|
| `id` | string | 必填，非空白，最多 256 UTF-8 字节，数组内唯一 |
| `command` | string[] | 必填。第一项是非空白的程序名，其余每项是一个参数。各项都不能含 NUL，直接执行，不经 shell 展开 |
| `cwd` | string 或 `null` | 省略或 `null` 表示主项目根目录。指定时填写根目录内的相对目录，不能填 `.` |
| `timeout_ms` | 整数 | 必填，1 至 120,000 毫秒 |

### 什么时候执行，怎样处理失败

同一次模型请求中，只要主项目有一项 `workspace.write`、`workspace.patch`、`workspace.delete`、`workspace.move` 或 `agent.coding.integrate` 成功，就按配置顺序各运行一次检查。关联项目编辑、普通进程写入、只读工具、失败的编辑和重开历史都不会触发检查。

每次检查都单独记录命令、权限和结果。配置的命令在 `interactive` 下可直接执行。`deny` 会拒绝检查，`external` 仍要等外部审批。检查在 Strong 沙箱中运行，主项目只读，网络关闭，环境固定，`HOME` 与宿主隔离。请在会话外准备依赖。临时缓存可写到 `/tmp`。格式化、安装依赖和后台任务需要另行执行。

- **查看错误**时，用 `/changes` 核对已经生效的修改，再按诊断修正代码或检查环境。标准输出和标准错误各保留最多 4 KiB，超长时保留首尾并标明截断。下一次请求把这些输出当作工具结果。
- **中断后重开**不会重跑检查。看到 `OutcomeUnknown` 时，先按恢复提示核实实际结果。
- **连续 16 批检查失败**会结束本轮，编辑和诊断仍保留。整批通过才清零，未触发检查的请求和重开会话都不会清零。要验证全部改动，检查脚本还需覆盖前几批改过的文件。

**要在写入前拦下修改**，例如保护 `db/migrations`，请在文件审批时决定。

1. 把 `approval_policy` 设为 `interactive` 后重启。默认 `ask` 可能直接允许编辑。本地 Headless 控制器还需加 `--local-approvals`。
2. 在审批预览里核对主项目、`path` 和移动的 `destination`。按完整目录名比较，任一端位于保护目录就拒绝。`db/migrations-old` 属于另一个目录。预览不完整时保留待决状态或拒绝。
3. 其他编辑逐次批准，每次只允许一次。选择 `allow edits` 后，同一轮后续编辑可能跳过预览。进程、扩展等其他写入途径还需单独限制。

### 检查脚本接收的事件

脚本从标准输入接收一个 JSON 事件。例如，主工作区的 `src/main.py` 被修改后，事件包含本次检查的命令和目录。

```json
{
  "schema_version": 1,
  "event": "after_edit",
  "session_id": "session-id",
  "turn_id": "turn-id",
  "attempt_id": "attempt-id",
  "changed_paths": ["src/main.py"],
  "command": ["python3", "-B", "tools/check_syntax.py"],
  "cwd": null,
  "timeout_ms": 30000
}
```

`changed_paths` 为排序去重的主工作区相对路径。删除包含旧路径，移动包含源和目标。对象只携带事件与命令信息，排除原始模型请求和凭据。stdin 最多 64 KiB，路径清单过大时 `changed_paths` 为 `null`。脚本遇到 `null` 应做全量检查，或明确报告无法确定检查范围。

<a id="lsp"></a>
<a id="本地语言服务器"></a>

## 查询代码类型、定义、引用和诊断

语言服务器（LSP）能帮模型定位符号、查询类型和诊断，也能预览跨文件重命名。主会话在 Build 和 Plan 中都可以查询已保存的文件，`coding` 和 `read_only` 均可使用。切换模式沿用原连接。调查和编码子任务不提供 LSP。

先在会话外准备服务器及依赖。以 Python 项目为例，将 `jedi-language-server` 装到项目的 `.venv`，把下列启动命令加入配置。

```json
{
  "lsp_servers": [
    {
      "id": "python",
      "command": [
        ".venv/bin/python",
        "-c",
        "from jedi_language_server.cli import cli; cli()"
      ],
      "language_id": "python"
    }
  ]
}
```

新建会话后输入 `/lsp`。找到 `python`，检查它提供的查询或启动失败原因。若能看到 `hover`，可以让模型查询某个变量的推断类型。语言服务器在 Strong 沙箱的 `/workspace` 中运行，主项目只读，网络关闭，环境固定。

### LSP 配置与查询字段

`lsp_servers` 最多 16 项，省略、`null` 或空数组时关闭服务。每项拒绝额外字段。

| 字段 | 类型 | 要求 |
|---|---|---|
| `id` | string | 唯一，1–32 字节，匹配 `^[a-z0-9]+(-[a-z0-9]+)*$` |
| `command` | string[] | 必填。首项为非空的程序名，其余每项是一个参数。各项均不能含 NUL |
| `language_id` | string | 必填，非空白，最多 64 UTF-8 字节，不含控制字符 |
| `readiness` | string | 省略时为 `initialize`，收到初始化响应即可查询。`server_status` 等待服务器报告后台工作已停止。拒绝 `null` |

服务 ID、命令、语言标识和启动等待方式随会话保存，修改后需要新建会话。客户端使用 LSP 3.17。服务器通过标准输出交换协议消息，日志写到标准错误，后者不写入工具结果。

如果刚启动时找不到定义，可能是索引尚未建好。支持 `experimental/serverStatus` 的服务器可设 `"readiness": "server_status"`。客户端声明 `experimental.serverStatusNotification`，发出 `initialized` 后等到 `quiescent: true` 才开放查询。等待计入启动期限，可取消。未收到通知会超时。`/lsp` 显示启动时收到的 `health` 和说明，`warning` 或 `error` 不改变等待条件。

### 配置 Rust 语言服务

1. 在会话外准备好含 `rust-analyzer` 和 `rust-src` 的工具链、离线依赖和 Cargo 锁文件。
2. 运行 `rustc --print sysroot`，把输出的绝对目录填入 `process_toolchains.rust`。确认该目录下有 `bin/rust-analyzer`。
3. Strong 使用独立的离线 `CARGO_HOME`。项目使用 crates.io 时，再将 `process_toolchains.cargo_registry` 设为含索引和已解包源码的宿主目录，例如 `/home/me/.cargo/registry`。也可把依赖和 Cargo 源替换配置一起放进项目。

```json
{
  "process_toolchains": {"rust": "/absolute/path/to/rust-toolchain"},
  "lsp_servers": [{
    "id": "rust",
    "language_id": "rust",
    "readiness": "server_status",
    "command": [
      "/usr/bin/env", "CARGO_TARGET_DIR=/tmp/codepursuit-ra-target",
      "/toolchains/rust/bin/rust-analyzer"
    ]
  }]
}
```

新建会话后输入 `/lsp`，核对 `rust` 的启动状态。工具链只读挂载到 `/toolchains/rust`，构建输出放在 `/tmp/codepursuit-ra-target`。如需更新锁文件或下载依赖，先在会话外完成。

每个服务器与自己的子进程共用独立的 `/tmp`，上限为 512 MiB，按实际写入量占用内存或交换空间。关闭会话会释放临时内容，重开时重新生成。

### 查询时怎样指定文件和位置

| 工具 | 输入 | 结果 |
|---|---|---|
| `lsp.<id>.hover` | `path`, `line`, `character`, `read_version` | 位置上的类型、签名与说明，或空结果 |
| `lsp.<id>.definition` | `path`, `line`, `character`, `read_version` | 定义位置 |
| `lsp.<id>.references` | `path`, `line`, `character`, `read_version` | 包含声明位置的引用列表 |
| `lsp.<id>.rename` | `path`, `line`, `character`, `read_version`, `new_name` | 预览跨文件重命名的文本编辑建议，文件保持原样 |
| `lsp.<id>.diagnostics` | `path` | 从支持拉取的服务查询此文件的诊断 |
| `lsp.<id>.wait_diagnostics` | `path` | 对支持打开文档且没有拉取接口的服务，等待与本次文件版本匹配的诊断 |

查询的是主项目中已保存的 UTF-8 文件。`path` 用相对路径。正文最多 1 MiB，序列化后的 `didOpen` 消息连同 `Content-Length` 头也要在 1 MiB 内。JSON 转义、路径和语言名会占用部分空间，超限时查询前会报告原因。

查询类型、定义、引用或预览重命名时，先用 `workspace.read` 读取目标位置，将结果的 `read_version` 原样传给语言服务工具。搜索结果的行号只用于定位文件。两种诊断查询只需路径。

- `line`、`character` 都从 0 开始，取非负 32 位整数。`character` 按 UTF-16 单元计，普通汉字占一个，`😀` 占两个，不能指向字符中间。例如查询 `main.py` 第 2 行、UTF-16 偏移 8 的位置，传入 `line: 1`、`character: 8` 和本次读取版本。
- `new_name` 须为非空白字符串，不含控制字符。`rename` 只给建议，文件保持原样。

查询前会核对传入的版本和磁盘文件。审批期间或查询过程中源文件发生变化，本次调用就会失败。请重新读取源文件，确认位置后再查。成功结果会标明源文件版本和同步方式。其他文件的位置由语言服务器提供。

支持 `openClose` 的服务器会收到核对后的完整正文，查询结束后关闭这份文档。其他服务器只收到文件 URI，自行读取文件。编辑器中尚未保存的改动不会发给服务器。

### 跨文件修改后核对结果

例如，要把 `price.rs` 中的 `quote` 改为 `subtotal`，可以要求模型先找出定义和所有调用点，预览重命名，再修正调用处的类型错误。

1. 用 `definition` 和 `references` 定位符号。服务提供 `rename` 时，传入新名称查看建议。返回空值表示服务没有给出修改方案。
2. 在 Build 中逐个读取涉及的文件，确认位置后通过受管编辑修改。Plan 可以查看预览。
3. 查看调用文件的诊断。若 `/lsp` 列出 `diagnostics`，可直接查询。若列出 `wait_diagnostics`，客户端最多等待 3 秒，只采用与本次打开的文件和版本匹配的通知。没有通知或通知缺版本时，结果无法确认。只有服务明确返回空列表，才能确认本次报告没有诊断。
4. 运行项目检查。格式化工具改动了已检查的文件时，按新内容重新查询诊断并重跑受影响的检查。重开后可回看已保存的结果，当前文件需要重新查询。

例如，Rust 的 `let inferred = quote(2350_u16);` 没有写出变量类型。先读取文件，再对 `inferred` 的位置查询 `hover`，即可查看服务器推断的类型。返回值会保留 Markdown、纯文本或代码片段及可选范围。空结果表示服务器没有提供该位置的说明。

### 连接失败或结果不完整

MCP 和 LSP 并发启动，共用 30 秒期限和取消信号。首轮请求要等启动结束。个别服务启动失败时，查看 `/lsp` 或 `/mcp` 中的服务名和原因，内建工具和已就绪的服务仍可用。

每次查询都按当前工具策略审批，`allow edits` 只涵盖受管编辑。单次查询最多等待 30 秒，单帧最多 64 KiB，等待时还可接收累计 128 KiB 的通知。只有当前正在等待的诊断通知会被采用。

普通服务器错误只影响这次查询。断连、协议错误或接收超限会关闭连接。重开会话后重新连接，历史查询保留原结果，需要的查询请重新发起。客户端不会自动应用编辑建议、格式化文件或在后台监听诊断。

<a id="mcp"></a>
<a id="mcp-工具服务"></a>
## 接入 MCP 工具服务

MCP 让模型调用独立程序和在线工具，还能按需读取服务提供的资源和提示模板。本地程序通过标准输入输出（stdio）交换消息，在线服务通过 HTTPS 连接。

### 准备配置

1. 按服务类型选用下面的示例，把服务对象加入配置最外层的 `mcp_servers` 数组。已有其他服务时，在原数组中追加新项，每项使用不同的 `id`。
2. 核对程序、启动参数、服务地址和授权范围。保存文件不会启动程序或联网。**打开会话和重载时就会启动本地程序或向远程服务请求工具列表。**
3. 用 `codepursuit doctor --config "$config"` 检查本地环境。新建会话或输入 `/mcp reload` 更新服务，再用 `/mcp` 核对工具和错误。已有会话打不开时，可[在终端重载](#reload)。

Build 可用已加载的工具。Plan 只允许调用 `plan_search_tool` 指定的搜索工具。远程 MCP 需要独立的联网许可。`read_only` 只约束内置工具，远程服务仍可能读写服务端数据。

<a id="stdio"></a>
### 启动本地 stdio 服务

例如，主工作区已有 `tools/project_mcp.py`，它通过标准输入输出收发 MCP 消息，日志写入标准错误。

```json
{
  "mcp_servers": [
    {
      "id": "project",
      "command": ["python3", "-u", "tools/project_mcp.py"]
    }
  ]
}
```

`command` 数组第一项是程序，其余每项是一个参数，直接执行，不经 shell 展开。程序和依赖必须能在 Strong 沙箱的 `/workspace` 中运行。主项目只读，普通服务禁网，使用固定环境，不继承宿主凭据。本地查询无需配置端口。只有用浏览器联调时才需要 `preview_port`。

<a id="https"></a>
### 连接 HTTPS 服务

下例连接使用固定令牌（Bearer）的在线服务。把 `url` 换成实际地址，`egress_expires_at_unix_ms` 换成获准访问的截止时间。这里用 Unix 毫秒，示例到 2030-01-01 00:00 UTC 截止。

```json
{
  "mcp_servers": [
    {
      "id": "weather",
      "transport": "streamable_http",
      "url": "https://mcp.example.net/mcp",
      "credential_env": "MCP_WEATHER_TOKEN",
      "egress_expires_at_unix_ms": 1893456000000
    }
  ]
}
```

服务地址须为绝对 HTTPS URL，不能带用户信息、查询串或片段。主机名大小写和默认端口 443 会规范化，路径属于服务身份。连接时校验证书和主机名，不跟随重定向或使用代理。远程服务在本地沙箱之外执行，审批时须核对工具参数、认证来源、服务地址和实际效果。

| 服务要求 | 怎样配置 |
|---|---|
| 静态 Bearer | 填 `credential_env`，不在配置里写 token。变量名匹配 `^[A-Za-z_][A-Za-z0-9_]*$`，最多 128 字节。值为 1–4,096 个可见 ASCII 字符，不含空格 |
| OAuth | 省略 `credential_env`，先用 `mcp login` 登录，之后自动使用匹配服务 ID 和地址的授权 |
| 匿名 | 省略 `credential_env`，用 `mcp status` 确认该 ID 没有已存授权。同一 ID 的授权绑定其他地址时会拒绝加载 |

静态凭据只放在启动 CodePursuit 的环境中，用于认证请求头。下面的 Bash 读取不会回显输入。新终端要重新提供凭据。

```bash
read -rsp 'MCP weather token: ' MCP_WEATHER_TOKEN
printf '\n'
export MCP_WEATHER_TOKEN
```

在本机查看认证状态。省略末尾的服务 ID 会列出配置中的所有远程服务。此命令不验证 token，也不连接服务。

```sh
codepursuit mcp status --config "$config" weather
```

`static Bearer credential configured` 只表示填写了变量名。`not authenticated` 表示没有已保存的认证，匿名服务也可能正常加载。要从 OAuth 改回匿名，先关闭会话，用 `mcp logout` 清除本地授权。

在 `doctor` 的 `mcp.egress` 行核对服务 ID、主机、连接标识和期限。标识由完整的规范化地址生成，可区分同一主机上的不同路径。只续期不会改变标识。到期的服务显示 `WARN`，内置工具仍可用。获准续期后更新该服务的 `egress_expires_at_unix_ms`，再执行 `/mcp reload` 或重开会话。

<a id="oauth"></a>
### 使用 OAuth

先关闭使用该服务的会话，从配置中移除 `credential_env`。设置了静态 Bearer 时，OAuth 登录和退出都会被拒绝。

登录要求服务对首次匿名探测返回 HTTP 401，并支持 OAuth 元数据发现、授权码、PKCE S256 和无需客户端密钥的公共客户端动态注册。远程地址须全部解析到公网，混有私网地址也会失败。`127.0.0.1` 仅用于本机接收浏览器回调。

仅对信任的服务运行以下命令。`mcp login` 会先查找授权服务器，发送客户端名称和回调地址完成注册，再显示授权链接。授权服务器可能使用另一台主机。取消浏览器授权不会撤销已完成的注册。

```sh
codepursuit mcp login --config "$config" weather
```

1. 核对命令显示的授权服务器、受保护资源和申请的权限（`scope`）。确认后，手动在浏览器打开显示的授权 URL。
2. 保持命令运行，在 5 分钟内完成授权。浏览器要能访问这个 CodePursuit 进程监听的 `127.0.0.1` 回调地址。
3. 看到 `OAuth login complete` 后，运行 `codepursuit mcp status --config "$config" weather`，按下表确认结果。

本地授权保存在工作区外的 `$XDG_STATE_HOME/codepursuit/mcp-auth.json`。未设置 `XDG_STATE_HOME` 时使用 `$HOME/.local/state/codepursuit/mcp-auth.json`。已设置时必须是绝对路径。目录和文件不能向组或其他用户开放。不同项目可以共用同一份存储，服务 ID 和规范化地址要匹配。

| `mcp status` 结果 | 接下来怎么做 |
|---|---|
| `authenticated` | 打开会话，用 `/mcp` 核对发现的目录 |
| `expired` | 有刷新令牌时，客户端会在访问令牌过期或剩余不超过 30 秒时尝试刷新。无法刷新时重新登录 |
| `reauth required` 或 `reauth required (refresh uncertain)` | 重新登录。刷新结果不明时，重开也不会重用原刷新令牌 |
| `endpoint changed; login required` | 核对新地址，确认要换服务后重新登录或清除旧授权 |

重新登录会替换原授权。重开会话后才能使用新授权。若同时改了 `credential_env` 等设置，先重载 MCP 配置。要清除本地授权，请在配置中仍有该远程服务时执行以下命令。

```sh
codepursuit mcp logout --config "$config" weather
```

退出会清除这份存储里该 ID 的授权，其他共用它的项目也会受影响。要撤销服务端授权，按服务提供方的流程操作。

<a id="reload"></a>
### 更新已加载目录

**首次接入**时，在启动服务前运行以下两条命令。检查项目目录、工具链、凭据和联网许可。使用本地服务时，确认 `sandbox.strong` 行开头为 `PASS`，并在 `mcp.stdio` 行核对网络限制或预览端口。

```sh
codepursuit config show --config "$config"
codepursuit doctor --config "$config"
```

确认可以启动服务后，用 `codepursuit new --config "$config"` 新建会话。输入 `/mcp` 查看实际加载的工具，名称为 `mcp.<服务 ID>.<原工具名>`。查看列表不会重新连接服务。启动失败时，按服务旁的诊断修正配置。

**替换同名本地服务**时，用 `/config preview` 查看启动命令中哪个参数发生了变化。再用 `/mcp` 核对当前工作目录、命令标识、协议和权限。命令标识是完整参数数组按 JSON 编码后的 SHA-256 前 12 位，参数本身不显示。该标识只区分命令，不能检测同一路径上的程序内容变化。预览服务还会显示可访问的回环端口和可读写的截图目录。

**更新已有会话**时，等当前任务、审批、压缩和后台任务结束，处理完未决操作，再运行 `/mcp reload`。重载期间暂停接收新输入。

- 重载成功后，工具列表和保存的 MCP 设置一起更新。当前权限模式保留，临时重复许可清除。用 `/mcp` 复核。
- 任一候选服务的发现或验证失败，仍使用原列表。修正配置后再重载。
- 看到 `MCP configuration persistence is uncertain` 时，先退出进程，重开后核对实际采用的设置。若提示工具列表无法同步，也应停止当前会话进程。

**因 MCP 配置变化而无法重开**时，`doctor` 可能在 `session.configuration` 行显示 `FAIL`。先关闭占用该数据库的会话。确认模型连接、项目目录、检查命令和语言服务等设置仍与旧会话匹配，再把 `SESSION_ID` 换成目标会话 ID。

```sh
codepursuit mcp reload --config "$config" SESSION_ID &&
codepursuit resume --config "$config" SESSION_ID
```

要批量替换服务，可用 `config set` 传入完整数组。未列出的服务会从配置中移除。下例清空全部 MCP 配置，保存后仍需重载或新建会话。

```sh
codepursuit config set --config "$config" mcp_servers '[]'
```

**服务自行更新工具列表**时，主会话收到变更通知就会停止使用该服务的旧工具。下一轮任务前会在原连接上重新获取列表。声明 `tools.listChanged: true` 的服务也会刷新。通知或列表变化会清除该服务的临时重复许可。已发出的请求仍按原调用记录结果。

各服务并发刷新，共用 3 秒期限。断连、重复游标或超过限制时，只停用受影响的服务。运行 `/mcp` 查看原因，修复后用 `/mcp reload` 重连。

### 在 Plan 中搜索资料

1. 在 `/mcp` 中确认工具名。例如 `mcp.docs.search` 对应服务 `docs` 和原工具名 `search`。核实该工具的效果，再在此服务对象中加入 `"plan_search_tool": "search"`。每个服务可选一个原工具名，须精确匹配。`readOnlyHint` 不决定 Plan 授权。
2. 保存配置，新建会话或在空闲时运行 `/mcp reload`。用 `/mcp` 核对选择及可用性。启动时缺少选定工具会显示不可用。重载时缺少它会使整次重载失败，保留原目录和选择。要取消选择，删除该字段或改成 `null` 后重载。
3. 输入 `/plan on`，再提交任务，例如“查找这个库目标版本的官方升级说明，比较当前实现与新要求，先给出修改方案。”

搜索沿用原工具的参数格式、权限、审批方式和联网期限。远程服务会收到查询、URL 等调用参数。模型可以用 `web.fetch` 核对原文，用 `web.read` 续读已保存的正文。抓取网页要单独核对 URL 和数据去向。远程调用结果不明时记录 `OutcomeUnknown`，重开不会重发。要换用其他来源，需要重新发起调用。

#### 交给调查子任务搜索

主会话可在新建 `agent.research` 时用 `mcp_search_sources: [{"server":"docs","tool":"search"}]` 按任务授权。只接受已加载的匿名 HTTPS 服务，原工具名须匹配当前 `plan_search_tool`。省略时不授予来源。带 Bearer 或 OAuth 的服务、本地 stdio 和预览服务都不能这样授权。

审批时核对服务 ID、原工具名、完整地址和匿名身份。批准后，子任务可在本任务内自行填写该工具支持的全部参数，多次调用。子任务只能读取本地工作区，远程效果按原工具处理。它独享一条匿名连接，发现目录和调用时都不读取凭据，取消或结束不会关闭父连接。

继续调查时无需再填来源，父会话会重新审批原有来源。服务选择、配置或认证身份发生变化后，需恢复原设置或另开调查。结果不明的远程请求留在子任务记录中，重开不会重发。要访问搜索返回的新 URL，需[另行授权网页访问](usage.md#subtasks)。

### 读取服务资源和提示模板

在 Build 中运行 `/mcp`。例如，`docs` 只提供资源时，目录会列出 `mcp.docs.resources_list` 和 `mcp.docs.resources_read`。你可以要求“列出 docs 的手册，读完安装说明后标出原 URI”。服务支持提示模板时，还可以要求“列出 docs 的提示模板，查看 topic 的中文版本”。打开会话时不获取资源目录、正文或模板。列出和读取分别检查权限，这四个操作不提供临时重复许可。

| 模型可用的操作 | 输入和结果 |
|---|---|
| `mcp.docs.resources_list` | 首次用 `{}`，返回该服务的资源和 URI。有 `nextCursor` 时，下一页用 `{"cursor":"返回值"}` |
| `mcp.docs.resources_read` | 用 `{"uri":"docs://shared"}` 读取该服务已列出的文本资源。相同 URI 在不同服务上各自列出、分别读取 |
| `mcp.docs.prompts_list` | 同样分页，返回模板名称和参数说明 |
| `mcp.docs.prompts_get` | 用 `{"name":"topic","arguments":{"lang":"zh"}}` 获取已列出的模板。只传该模板列出的参数，填齐必填项，值用字符串，模板消息作为不可信工具结果交给模型 |

把 `docs` 换成实际服务 ID。URI 只传给指定的 MCP 服务，CodePursuit 不会直接打开 URI。远程服务会收到该次请求的游标、URI 或模板名和参数。返回的目录字段和文本会进入模型上下文，服务私有的 `_meta` 字段会被排除。Plan 和调查子任务不提供这些操作。若服务同时声明同名工具，目录因名称冲突被拒绝，修改服务后重载。

每种目录在每条连接上最多 32 页、128 项。只接受上页给出的下一个游标。从第一页重新列出、收到对应的目录变更通知或重连后，先前的游标和条目失效。重开会话可以回看已保存的结果，再次读取前要重新列出。

<a id="mcp-results"></a>
### 决定调用并处理结果

审批时先核对服务身份、参数和实际影响。`readOnlyHint` 和 `destructiveHint` 是服务给出的描述。CodePursuit 会分别检查权限、审批和沙箱或联网许可，再执行并保存结果。

- `interactive` 逐次询问。`ask` 和 `auto` 下远程调用等你批准。`full` 允许权限范围内的调用，仍检查地址、期限和恢复时的服务身份。`allow edits` 只涵盖受管文件编辑。
- 在 Build 主会话使用 `ask` 或 `auto` 时，可以允许重复执行符合条件的同一条 stdio 调用。CLI 输入 `/approval` 后按提示用 `/六位码 allow repeat`，TUI 按 F2 再按 P。用 `/permissions rules` 查看，用 `/permissions revoke ID` 或 `/permissions revoke all` 撤销。参数、服务身份或会话进程改变后要重新决定。

| 观察到的情况 | 保存的结果和下一步 |
|---|---|
| 传输成功、请求 ID 匹配且工具内容通过校验 | 保存确定结果。合法的 `isError: true` 表示工具失败 |
| 已解析到请求 ID 匹配的合法 JSON-RPC `error` | 记录 `Failed`。例如，HTTP 500 也能返回明确的协议错误 |
| 连接前可证明请求未发送的配置、凭据、到期、DNS 或 TCP 错误 | 保存确定失败，按诊断修复 |
| 远程连接就绪后无法确认结果，如 TLS 或写入失败、超时、取消、断连、无明确协议错误的 HTTP 失败、响应过大、工具内容不受支持、身份不符或 SSE 缺少终态 | 记录 `OutcomeUnknown` 和 `ManualRecovery`，先核对服务端实际效果 |
| 普通 stdio 的工具调用在首字节发出前失败或取消 | 按实际原因记录，服务未收到本次请求 |
| 普通 stdio 的工具请求已写入部分或全部内容，随后断连、超时、取消或无法确认响应 | 记录 `OutcomeUnknown`，先向服务查询实际结果。与本次请求匹配的合法 JSON-RPC 错误仍按明确失败处理 |

**看到 `OutcomeUnknown` 时，先查清操作是否已经完成。** 断开连接后远端仍可能完成请求。本地 stdio 服务即使只能读取项目，也可能已委托其他本地服务执行操作，因此工具调用需要手动恢复（`ManualRecovery`）。

重开后会保留历史和恢复提示，重新获取工具列表，不会重放旧的 `tools/call`。请新建会话，只批准核对状态的查询。例如创建 PR 时丢失回执，先按仓库、分支和提交号查找已创建的 PR。查询不会改变原会话中结果未知的记录。

#### 续读长结果

一次交给模型的 MCP 结果最多 64 KiB。超过上限时，可让模型继续读取已保存在本地的结果，无需再次请求服务。预览会列出原始、保留和遗漏的字节数，提供 `attempt_id`、`effect_id` 和读取提示。

只有完整响应通过校验和脱敏后，CodePursuit 才保存全文，优先保存 `structuredContent` 的规范化 JSON，否则保存拼接文本。即使工具返回 `isError: true`，也能保存完整诊断，调用仍记为失败。

1. 若上下文已经压缩，主会话先用 `history.list(kind=mcp)` 定位原调用，再用 `history.read` 取回预览和引用。敏感参数和内联正文按历史读取规则省略。
2. 调用本地 `mcp_result.read`，传入原 `attempt_id`、`effect_id`。`byte_offset` 默认 0，`byte_count` 为 4–49,152 字节，默认取上限。按返回的 `next_byte` 续读至 `eof`。起点必须在 UTF-8 字符边界，页尾会自动收缩到边界。
3. 核对页面报告的原服务、工具、资源、目的地、表示、摘要和范围。JSON 片段也是文字，要拼全再解析。

只能读取当前会话或分支点以前的结果。即使两次调用正文相同，也要用各自的 ID。正文随会话数据一起备份和恢复。主会话在 Build 和 Plan 下都能续读。获准使用 MCP 的调查子任务只能读自己的结果，启动和继续时仍需核对原来源。

全文保存失败时，保留实际调用结果和预览并说明原因。正文不可用时，读取会报错。传输不完整或超限导致结果不明时，不会把收到的前缀保存成全文。

<a id="预览截图进入模型"></a>

### 用浏览器联调本地服务并检查截图

要让会话内的浏览器访问本地前端，给一个 stdio 浏览器 MCP 服务设置 `preview_port`，例如 `5173`。重载后用 `/mcp` 核对端口，再让模型用同一端口启动前端。普通 stdio 服务仍然禁网。

若要在多次浏览器操作和审批之间保持前端运行，让模型调用 `process.run` 时指定下面这些参数，并加上项目实际的启动命令。

```json
{
  "background": true,
  "timeout_ms": 0,
  "preview_port": 5173,
  "filesystem_scope": "workspace",
  "network_scope": "denied"
}
```

#### 联调前端和 API

先按项目锁文件安装依赖。禁网运行需要在工作区或已配置的只读工具链中备齐依赖。把后续步骤要用的安装结果留在工作区，每次 Strong 命令都有独立的 `/tmp` 和回环网络。

让前端从 `CODEPURSUIT_PREVIEW_PORT` 读取端口，绑定 `127.0.0.1:<preview_port>`，通过同源 `/api/*` 代理 API。一个会话同时只有一个预览入口。

- 用项目已有的命令**一起启动前端和 API**。两者可以通过回环网络通信。把预览端口留给前端，内部端口被占用时调整 API 和代理的目标端口。停止这个任务会一起关闭两个服务。
- 项目支持通过工作区内的 Unix 套接字代理请求时，可以**独立管理 API**。先用独立的后台 `process.run` 启动 API，沿用工作区禁网范围，省略 `preview_port`。确认套接字就绪后再启动前端。分别保存两个任务 ID。修复后只需停止和重启 API，让代理连接新实例。两个独立命令不能用各自的 `127.0.0.1` 直接互连。

前端显示 `ready` 时，只能确认启动时预览端口已经监听。接下来用真实页面核对请求和结果。

1. 让会话内的浏览器 MCP 打开 `http://127.0.0.1:<preview_port>`，从页面触发请求。这个地址只在预览环境中可用，宿主浏览器无法直接访问。
2. 遇到 HTTP 500，用 `process.task.output` 读取对应任务的 `stderr` 和 `stdout`。重新提交前先查数据库和事件，确认失败请求是否已写入。修复后在原标签页刷新，复查响应、页面与保存的结果。
3. 重复启动时若返回 `start_failed`，结果的 `task_id` 属于本次失败的尝试。用 `detail` 里占用端口的原任务 ID 查询 `process.task.status`。需要替换时，对原任务调用 `process.task.stop`，等到 `confirmed_reap` 再启动。结束时分别停止仍在运行的服务。

#### 检查浏览器结果

浏览器返回纯文本且扫描未发现截图等文件变化时，成功结果保留文本格式。网络记录中的 JSON 文本可直接解析，超长结果会先显示预览。要核对实际画面，需让浏览器保存截图。

1. 配置浏览器服务，将 PNG、JPEG 或 WebP 写入 `/run/codepursuit-preview-artifacts`。例如使用 Playwright MCP 时，可通过启动命令或脚本设置 `PLAYWRIGHT_MCP_IMAGE_RESPONSES=omit` 和 `PLAYWRIGHT_MCP_OUTPUT_DIR=/run/codepursuit-preview-artifacts`。MCP 配置对象没有通用的 `env` 字段。
2. 调用截图工具时省略文件名，或指定该目录中的绝对文件名。CodePursuit 将成功调用中新建或更新的合规图片保存为工具结果快照。捕获失败或读取期间文件变化时，结果会标明未附像素。重开会话时使用已保存的快照。
3. 每张图最多 4 MiB，与用户附件共享当前上下文的 8 MiB 图片额度。模型和 API 都需支持工具结果图片及对应编码。截图会作为工具结果发给模型，注意画面中是否包含代码、用户数据或密钥。

<a id="fields"></a>
### MCP 配置字段与协议范围

`mcp_servers` 最多 16 项，省略、`null` 或空数组时关闭服务。每项拒绝额外字段，`id` 在数组内唯一，长度 1–32 字节，匹配 `^[a-z0-9]+(-[a-z0-9]+)*$`。

| 字段 | stdio | Streamable HTTP |
|---|---|---|
| `id` | 必填 | 必填 |
| `command` | 必填。数组首项为非空程序名，其余每项是一个参数，各项均不能含 NUL | 省略或 `null` |
| `transport` | 省略或 `null`。填写 `command` 后自动使用 stdio | 必填 `streamable_http` |
| `url` | 省略或 `null` | 必填绝对 HTTPS URL，最多 2048 字节 |
| `credential_env` | 省略或 `null` | 可选变量名。省略或 `null` 时使用匹配的 OAuth 授权，没有授权时匿名连接 |
| `egress_expires_at_unix_ms` | 省略或 `null` | 必填非负整数，Unix 毫秒截止时间。连接时必须仍有效 |
| `protocol_version` | 可选，默认 `2026-07-28` | 可选，默认 `2026-07-28` |
| `plan_search_tool` | 可选原工具名，允许 Plan 调用这一搜索源 | 可选原工具名，允许 Plan 调用这一搜索源 |
| `preview_port` | 可选非零端口 1–65535。所有服务中最多一项设置 | 省略或 `null` |

`plan_search_tool` 使用非空白原工具名。加上 `mcp.`、服务 ID 和分隔点后，完整名称最多 256 字节。

`protocol_version` 省略或设为 `null` 时使用 `2026-07-28`，通过 `server/discover` 发现服务。旧服务可显式选 `2025-11-25`，使用 `initialize` 和 `notifications/initialized`，远程连接继续使用服务返回的 MCP 会话 ID。其他版本会报告加载问题。只有声明了 `tools` 的服务才会收到 `tools/list`。

| 遇到超时或超限时检查 | 限制 |
|---|---|
| 服务启动 | MCP 和 LSP 并发启动，共用 30 秒。首轮请求等待启动结束 |
| 工具列表 | 每个 MCP 服务最多 128 个工具、32 页 |
| 调用 | 每次最多 30 秒，请求体和 stdio 单行最多 128 KiB |
| HTTP 响应 | 响应头最多 32 KiB，响应体最多 1 MiB |

共用同一份 OAuth 授权存储的已授权服务需要轮流访问。从核对授权到读完工具列表，其他需要这份存储的服务都要等，等待也计入启动时间。匿名连接、使用 `credential_env` 的连接和 stdio 服务无需等待。

客户端处理 stdio 和单次 HTTP 请求内的 JSON/SSE 响应及目录变更通知。暂不支持参数化资源 URI 模板、二进制资源、图片或音频消息、`input_required`、独立订阅流、服务器 GET SSE 长连接、自动重连与重放。

### 将工具参数映射到 HTTP header

如果你维护远程 MCP 服务，可以在工具的输入格式中用 `x-mcp-header` 标记需要同时放入 HTTP 请求头的参数。下例会将 `tenant` 的值同时发到 `Mcp-Param-Tenant`。

```json
{
  "type": "object",
  "properties": {
    "tenant": {"type": "string", "x-mcp-header": "Tenant"}
  }
}
```

将映射放在明确的 `properties` 路径下，可以嵌套。属性类型限 `string`、`integer` 或 `boolean`。数组项、动态属性、引用和条件或组合规则中的注解会被拒绝。请求头后缀须为非空 HTTP token，最多 128 字节，忽略大小写后不能重复。每个工具最多 64 个映射。不合规的工具不会出现在列表中。

| 参数值 | 请求头中的值 |
|---|---|
| 缺失或 `null` | 省略对应请求头 |
| 整数 | 绝对值不能超过 `9007199254740991` |
| 布尔值 | `true` 或 `false` |
| 字符串 | 可见 ASCII 且首尾无空白时直接发送。其他文字及与编码标记冲突的值按 UTF-8 做 Base64 编码，再用 `=?base64?...?=` 包裹 |

编码后单值最多 8 KiB，参数请求头的名称和值总计最多 16 KiB。映射改变后，CodePursuit 会把它视为不同的工具调用。
