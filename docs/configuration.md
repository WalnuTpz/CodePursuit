# 配置模型与运行环境

首次使用时，在项目根目录用 `codepursuit init` 配置公共 API。接入兼容 Chat Completions 的本机或自建服务时，直接写 [Custom 配置](#使用-custom-服务)。两种方式都可以先用 `doctor` 做本地检查。

已有会话时，在 CLI 的 `/status` 或 TUI 会话详情中找到配置路径。修改前先看[哪些设置需要新建会话](#effective-settings)。下文用 Bash 变量 `config` 保存路径，通过 `--config "$config"` 选择文件。

[查配置字段](#root-fields) · [用命令修改配置](#edit) · [切换模型](#switching) · [调整推理和输出](#model-options) · [选择权限和工具环境](#environment) · [查 API 能力](#providers)

<a id="connect"></a>
## 建立模型连接

选好项目根目录和账号可用的模型 ID。HTTPS 服务还需要 API 密钥。模型请求可能包含对话、文件和工具结果，也可能产生费用。

### 使用公共 API

在项目根目录运行 `codepursuit init`，按提示选择服务、模型、权限和规则来源。也可一次给出这四项来跳过提问。以 OpenAI 为例，把路径和 `YOUR_MODEL_ID` 换成实际值。

```bash
cd /absolute/path/to/project &&
codepursuit init --provider openai --model YOUR_MODEL_ID --permission-mode ask --instruction-policy disabled
```

记下 `Created` 一行中的配置路径。`init` 只创建本地 v2 JSON 配置，遇到已有文件会报错并保留原文件。此时还没有读取密钥、请求模型或创建会话数据库。

上例关闭了规则和 Skill 的自动加载。**默认的 `ask` 允许直接修改项目文件和运行工作区内的禁网命令。** 初次查看陌生项目时，可在打开会话前将 `builtin_policy` 改为 `read_only`，将 `approval_policy` 改为 `interactive`。

只有标准输入和输出都是终端时，`init` 才会提问。非交互运行必须给出 `--provider` 和 `--model`。

| 参数 | 取值与默认行为 |
|---|---|
| `--workspace PATH` | 默认当前目录，目录必须已存在 |
| `--config PATH` | 指定新文件。省略时为项目生成专用配置，之后在项目内启动可自动找到 |
| `--permission-mode` | `ask`（默认）、`auto`、`full`。其他审批方式在初始化后设置 |
| `--instruction-policy` | `disabled`、`personal`、`agents`、`agents_and_claude`。终端中先预览来源再选。直接按 Enter 或非交互省略时为 `disabled` |
| `--access-days` | 模型请求许可的天数，默认 30。填正整数（u32），可随时[续期](#egress) |

在启动 CodePursuit 的 Bash 中填入配置路径，然后按提示输入密钥。输入时不会回显。

```bash
config='/absolute/path/to/config.json'
read -rsp 'OpenAI API key: ' OPENAI_API_KEY
printf '\n'
export OPENAI_API_KEY
```

配置中的 `provider.credential_env` 只填变量名。换终端后重新提供变量。使用其他预置时，按下表替换 `--provider` 和两处密钥变量名，并选用该服务的模型 ID。

| `--provider` | `origin` | `base_path` | `api_revision` | 凭据变量 |
|---|---|---|---|---|
| `openai` | `https://api.openai.com` | `/v1` | `responses-v1` | `OPENAI_API_KEY` |
| `anthropic` | `https://api.anthropic.com` | `/v1` | `2023-06-01` | `ANTHROPIC_API_KEY` |
| `gemini` | `https://generativelanguage.googleapis.com` | `/v1beta` | `v1beta` | `GEMINI_API_KEY` |
| `deepseek` | `https://api.deepseek.com` | `/v1` | `chat-completions-v1` | `DEEPSEEK_API_KEY` |
| `zai` | `https://api.z.ai` | `/api/paas/v4` | `chat-completions-v1` | `ZAI_API_KEY` |
| `kimi` | `https://api.moonshot.ai` | `/v1` | `chat-completions-v1` | `MOONSHOT_API_KEY` |

使用专用或区域入口时，按服务要求修改 `origin`、`base_path` 和 `api_revision`，并更新 `destination_fingerprint` 以标识新地址。例如请求地址为 `https://api.example.com/v1/chat/completions`，前两项分别填 `https://api.example.com` 和 `/v1`。CodePursuit 会追加 `/chat/completions`。

### 使用 Custom 服务

`init` 没有 `custom` 预置。先确认服务支持 Chat Completions 和工具调用，再将下列 JSON 保存到项目外的私有文件。换成实际目录、模型 ID 和许可截止时间。示例连接免密钥的本机 HTTP 服务，许可截止到 2030-01-01 00:00 UTC。

```json
{
  "schema_version": 2,
  "database_path": "/home/me/.local/share/codepursuit/local-model/session.db",
  "workspace_root": "/home/me/project",
  "workspace_id": "local-project",
  "session_id": "local-model-session",
  "provider": {
    "kind": "custom",
    "api_surface": "chat_completions",
    "origin": "http://127.0.0.1:11434",
    "base_path": "/v1",
    "destination_fingerprint": "my-local-service",
    "api_revision": "chat-completions-v1",
    "model": "EXACT_LOCAL_MODEL_ID",
    "transport_options_fingerprint": "default-v1"
  },
  "builtin_policy": "coding",
  "approval_policy": "ask",
  "instruction_policy": "disabled",
  "egress": {"expires_at_unix_ms": 1893456000000}
}
```

- **本机 HTTP** 只接受回环 IP 地址，即 IPv4 `127.0.0.0/8` 或 IPv6 `[::1]`。请直接写 IP，`localhost` 会被拒绝。省略 `credential_env` 或填 `null`。连接使用明文，本机服务仍可自行联网或转发数据。
- **HTTPS** 将 `origin` 改为实际 HTTPS 地址，核对路径、版本和身份标签。在 `provider` 中加入 `"credential_env": "CUSTOM_API_KEY"`，再在启动终端提供同名变量。

若服务能在流式响应中报告用量，可在 `provider` 中加 `"include_streaming_usage": true`。这一选项仅适用于 Custom，省略或填 `null` 时为 `false`。服务未报告的计数保持未知。

将 `config` 设为刚保存的文件路径，例如 `config="$HOME/.config/codepursuit/local-model.json"`。

<a id="verify"></a>
## 确认配置和服务可用

先在同一个终端运行以下命令。它们只检查本机，不向模型或 MCP 服务发送请求。

```bash
codepursuit config show --config "$config"
codepursuit doctor --config "$config"
codepursuit provider models --config "$config"
```

1. 用 `config show` 核对项目根目录、数据库、权限和规则加载状态。加 `--json` 只输出原配置对象。两种输出都含私有路径和服务地址。
2. 在 `doctor` 输出中处理标为 `FAIL` 的问题。使用 Strong 沙箱前，确认 `sandbox.strong` 这一行以 `PASS` 开头。首次运行时数据库还没创建，`session.open` 会显示 `WARN`。已有数据库时，诊断会检查配置中的默认会话。`provider.capability` 始终为 `WARN`，本地检查无法验证模型能力。
3. 在 `provider models` 中核对 `Account`、`Configured model`、`Endpoint` 和 `Credential`。这里只列本地配置。要查看内置适配器，运行 `codepursuit provider list`。要查询账号的模型目录，在会话中输入 `/model`。

区分同一主机下的不同服务时，对照诊断、探测和启动提示中以 `endpoint-` 开头的短标识。它由地址、路径和目的地标签计算得出。`provider models` 和 `provider probe` 的 JSON 用 `destination_fingerprint` 显示该标识，`base_path` 显示 `<redacted>`。请求仍发往原路径。

**需要验证账号、模型和工具调用时再运行探测。探测会请求服务，可能计费。** 基础探测和扩展探测选一种即可。

```bash
codepursuit provider probe --config "$config"
```

看到 `Verification: passed` 表示基础检查通过。CodePursuit 依次检查普通回复、工具调用提案和带合成工具结果的续聊，不实际执行工具。每次响应都要有明确的结束状态，前三次至少一次报告最终用量。对应行会显示 `provider_final_usage=yes`，JSON 则看 `checks[].provider_final_usage_observed`。HTTPS 还会用无效测试凭据检查认证错误分类，最多共 4 次请求。本机 HTTP 最多 3 次。

要同时检查图像、思考、原生续传和取消，加 `--extended`。含基础检查在内，HTTPS 最多 7 次请求，本机 HTTP 最多 6 次。

```bash
codepursuit provider probe --config "$config" --extended
```

扩展结果逐项查看，`not_run` 表示未测。探测沿用当前思考参数，服务可能忽略这些参数。探测不会修改配置。

| 项目 | 怎样判断 |
|---|---|
| 图像 | 是否读对合成图的颜色顺序 |
| 思考 | 启用后，第一条回复是否带可识别的思考内容或服务报告的思考用量。只记录判定 |
| 原生续传 | 服务是否给出与本模型匹配、可用于下一次请求的状态 |
| 取消 | 收到正文后中断传输。`passed` 且 `terminal=outcome_unknown` 表示本地已停，远端结果未知 |

更换模型、账号或连接后，按需重新检查。最后可在允许发送项目材料时，用一个真实任务确认文件能否读到。

```bash
codepursuit run --config "$config" "读取项目入口和测试配置，说明如何运行现有测试"
```

核对实际读取的文件和回答。认证失败、模型权限不足或服务拒绝某个选项时，修正后再发起任务。余额耗尽或达到消费上限时，即使服务给出重试时间，CodePursuit 也不会自动重发。临时限流时，界面会显示有效的重试时间。已安排自动重试时，可在等待期间中断。

<a id="config-file"></a>
## 配置文件与精确字段

### 配置从哪里读取

显式 `--config PATH` 选择该文件，相对路径从启动目录解析。省略时，直接运行 `codepursuit` 或使用 `run`、`new`、`resume`、`tui` 和 `doctor` 从当前目录向祖先查找最近的工作区私有配置。找到后即采用这一份。如果这份配置不可读、格式错误或工作区身份不符，命令会报错并停止查找。

| 初始化方式 | 配置位置 | 数据库位置 |
|---|---|---|
| `codepursuit init` | `$XDG_CONFIG_HOME/codepursuit/workspaces/<key>/config.json` | `$XDG_DATA_HOME/codepursuit/workspaces/<key>/session.db` |
| `codepursuit init --config PATH` | 指定 PATH | PATH 追加 `.db`，例如 `config.json.db` |

`<key>` 是工作区规范化路径的字节序列计算出的 SHA-256 值。XDG 根须是绝对路径，否则分别使用 `$HOME/.config` 和 `$HOME/.local/share`。`init --workspace PATH` 可从别处初始化，之后的默认发现仍从启动目录开始。管理命令按各自语法显式提供配置路径。

默认查找只检查上表中的项目专用路径。`sessions list --all` 和终端中的 `resume --all` 可跨项目查找这类配置。显式指定的其他路径需要自行保留。若默认目录已有数据但配置丢失，`init` 会拒绝接管，先找回原配置。

例如，父项目和子项目各有一份默认配置。在子项目中直接启动会选中子项目。想留在当前目录操作父项目，给 `doctor` 和 `tui` 都加上 `--config`，指定父项目的配置路径。

沿用已有配置时，保留数据库和工作区路径。用显式路径列出会话，再选择要继续的会话。

```bash
codepursuit sessions list --config /existing/config.json
codepursuit resume --config /existing/config.json SESSION_ID
```

文件要求 UTF-8、最多 128 KiB。解析器拒绝未知字段、错误类型和枚举。`init` 写入绝对路径，新配置权限为 `0600`，新状态目录为 `0700`。手写 `database_path`、`workspace_root` 的相对路径按启动进程的当前目录解释。关联根、参考根与工具链始终要求绝对路径。

会话另存的配置快照最多 64 KiB，包含服务和检查命令等设置。若打开会话时出现 `configuration snapshot is too large`，请缩短命令参数，把内嵌脚本移到独立文件。

<a id="root-fields"></a>
### 根字段索引

推荐先用 `init` 生成路径和 ID，再按表修改。完整文件可参照 [config.v2.json](../examples/config.v2.json)。示例使用相对路径，工具只读，拒绝需审批的操作，关闭自动规则和 Skill。

| 根字段 | 要求和默认行为 |
|---|---|
| `schema_version` | 必填整数 `2` |
| `database_path`、`workspace_root` | 必填非空路径字符串。相对路径按启动目录解释 |
| `workspace_id`、`session_id` | 必填非空白字符串，分别标识主工作区和默认会话。`init` 自动生成 |
| `provider` | 必填对象，指定服务地址、模型和凭据来源，字段见下表 |
| `builtin_policy`、`approval_policy` | 必填。前者选择 `read_only` 或 `coding` 工具集，后者决定[哪些操作需要批准](#permissions) |
| `external_approval_env` | 使用 `external` 审批时必填环境变量名，其他模式省略或填 `null` |
| `instruction_policy` | 必填。选择自动加载的规则和 Skill 来源，可选 `disabled`、`personal`、`agents`、`agents_and_claude` |
| `instruction_exclusions` | 排除的规则文件数组，每项含 `source` 和 `path`。默认 `[]`，拒绝 `null` |
| `egress` | 必填对象，用 `expires_at_unix_ms` 指定模型请求许可的截止时间，单位为 Unix 毫秒 |
| `linked_workspace` | 可选对象，用 `workspace_id` 和 `root` 指定另一个可写项目。省略或 `null` 时不关联 |
| `reference_directories` | 只读参考目录对象，键为 ID，值为绝对路径。默认 `{}`，拒绝 `null` |
| `process_toolchains` | 可选对象，可指定 `rust`、`node`、`cargo_registry`。省略或 `null` 时不挂载个人工具链 |
| `response_language` | 回复语言代码，省略或 `null` 时跟随输入（`auto`） |
| `tui_notifications` | 是否启用终端提醒，布尔值，默认 `false`，拒绝 `null` |
| `mcp_servers`、`lsp_servers`、`after_edit` | 分别列出 MCP 服务、语言服务器和编辑后检查。均为对象数组，省略、`null` 或 `[]` 时关闭对应扩展 |

[项目定制](customization.md)给出了规则来源、排除项和三种扩展的配置示例，以及在会话中确认它们生效的方法。

<a id="provider-fields"></a>
### Provider 连接字段

连接身份字段、模型 ID 和 `model_limits` 的模型键都要求非空白字符串，每项最多 512 字节。下面的字段名都相对于 `provider`。

| 字段 | 类型与用途 |
|---|---|
| `kind` | 必填，`openai`、`anthropic`、`gemini`、`deepseek`、`zai`、`kimi`、`custom` |
| `api_surface` | 省略或 `null` 时采用适配器默认 API。只有 DeepSeek 支持从默认 `chat_completions` 改为 `responses` |
| `origin` | 必填。协议、主机和可选端口，不含用户信息、路径、查询串或片段。仅 Custom 回环 IP 可用 HTTP |
| `base_path` | 必填。以 `/` 开头，不含查询串、片段或 `.`、`..` 路径段。`/` 表示不加前缀 |
| `destination_fingerprint` | 必填。目的地身份标签。`init` 使用 `origin` 拼接 `base_path`，连接时另做 TLS 校验 |
| `api_revision` | 必填。API 版本身份，Anthropic 也用它设置版本请求头 |
| `account_profile` | 可选账号标签。省略或 `null` 时显示 `anonymous`，指定后显示 `profile: 标签名`。两种情况都按协议要求提供凭据 |
| `model` | 必填。新会话默认的精确模型 ID |
| `transport_options_fingerprint` | 必填。传输选项身份标签，`init` 写入 `default-v1` |
| `credential_env` | HTTPS 必填，指定存放密钥的环境变量名。Custom 回环 HTTP 必须省略或填 `null` |

以下字段可省略。`service_tier`、`anthropic_prompt_cache`、`anthropic_thinking`、`gemini_thinking` 拒绝显式 `null`。其他可选项填 `null` 与省略相同。

| 字段 | 取值与适用入口 |
|---|---|
| `reasoning_effort` | 推理强度字符串，适用于 OpenAI、Anthropic、DeepSeek、Kimi、Z.AI |
| `anthropic_thinking`、`gemini_thinking` | 思考设置对象，分别用于 Anthropic Messages 和 Gemini GenerateContent |
| `service_tier`、`anthropic_speed` | 服务层或速度字符串，分别限 OpenAI Responses 和 Anthropic Messages |
| `anthropic_prompt_cache` | Anthropic Messages 提示词缓存时长，`5m` 或 `1h` |
| `include_streaming_usage` | 是否请求流式用量，布尔值，默认 `false`，仅 Custom 可设置 |
| `max_output_tokens`、`model_limits` | 请求输出上限和模型容量，分别为正整数和按模型 ID 索引的对象 |

<a id="credentials"></a>
### 提供凭据、轮换密钥和切换账号

把密钥放在启动进程的环境变量里。`credential_env` 是变量名，非空，最多 512 字节，不含 `=` 或 NUL。密钥须为 1 至 4,096 个可见 ASCII 字符，不含空格。

用 `codepursuit provider models --config "$config" --json` 检查 `credential_presence`。

| 结果 | 下一步 |
|---|---|
| `missing` | 在启动终端设置并导出配置中指定的变量 |
| `invalid` | 检查值是否为空、含空格或超长。此时 `credential_present` 也会是 `true` |
| `present` | 本地格式检查通过。要确认账号和模型权限，需实际请求服务 |
| `not_required` | 本机 HTTP 连接免凭据 |

**同一账号换密钥**时，退出仍在用旧值的进程，在启动终端更新变量，再打开原会话。其他终端里的修改不会传给已运行的进程。服务端拒绝密钥后，修正凭据再手动发起请求。停用时移除环境变量，并在服务端撤销密钥。

**换账号**时，CodePursuit 无法从密钥判断账号。只改密钥或变量名会沿用原会话和历史。

1. 保留原配置，为新账号设置不同的 `provider.account_profile`，并在启动终端提供匹配的密钥。
2. 用 `codepursuit provider models --config "$config"` 核对 `Account`。JSON 中对应 `account_profile_identity`。这是你填写的标签。
3. 执行 `codepursuit new --config "$config"`。即使两边模型同名，新会话也从空白历史开始。要继续原任务，切回原账号，用原配置运行 `resume`。

<a id="effective-settings"></a>
### 配置何时生效

改了配置却看不到变化时，先确认自己用了哪种新建方式。新会话从空白历史开始，旧会话及其设置仍保留。

| 操作 | 用哪份设置 |
|---|---|
| 独立运行 `codepursuit new --config "$config"` | 重新读磁盘上的配置。默认打开 TUI，行式 CLI 加 `--cli`。需要终端输入 |
| 会话内 `/new` 或 TUI Ctrl+N | 沿用当前已加载环境和会话的模型选择 |
| 会话内 `/config`，确认后 `/config new` | 采用刚预览过的配置，使用新 ID，忽略配置中的 `session_id` |

要继续原任务，先在 CLI 的 `/status` 或 TUI 会话详情里对照启动配置和会话已保存的选择。

| 改了什么 | 怎样让它生效 |
|---|---|
| 模型、推理强度、思考设置、回复语言 | 文件提供新会话默认值。原会话保留已保存的选择，用 `/model`、`/effort`、`/thinking` 或 `/language` 修改当前会话 |
| OpenAI 服务层、Anthropic 速度 | 新建会话采用。恢复时沿用原选择，原来省略的选项仍省略 |
| 审批策略、`external_approval_env` | 重启进程时采用。`/permissions` 临时切换的模式会随同库的 `/new`、`/resume` 和 `/fork` 保留 |
| 输出上限、模型限额、流式用量、Messages 提示词缓存、TUI 通知、凭据、Provider 许可期限 | 更新后重开进程。已发请求按原授权结算 |
| 服务连接或账号标签 | 换连接后新建会话。恢复旧会话要使用原连接，即使两边模型名相同 |
| 项目和参考目录、`builtin_policy`、`instruction_policy`、`instruction_exclusions`、工具链、语言服务、编辑后检查 | 更改后新建会话。恢复旧会话需要这些设置和实际目录与创建时一致 |
| `mcp_servers` | 新建会话，或空闲时运行 `/mcp reload`。重载只更新 MCP 设置 |
| `session_id` | 选择普通启动的默认会话。独立 `codepursuit new` 首次创建数据库时使用此 ID，已有数据库时另建 ID，默认会话不变 |

**在运行中采用新配置**

1. 保存文件，在 CLI 或 TUI 输入 `/config` 或 `/config preview`。预览列出相对启动配置的变化，并对照当前选择与新会话默认值。预览不会请求模型、重读凭据或启动扩展。
2. 核对审批方式、参考目录的 ID 和路径，以及发生变化的 MCP、LSP 和检查命令。远程 MCP 只显示主机和端口。命令显示参数数量和首个变化的位置，`argv[0]` 代表程序。隐藏或省略的内容请在本机查看原文件。
3. 想继续原任务就输入 `/config keep`。想切换就处理完活动任务和结果不明的操作，再输入 `/config new`。它使用**上一次预览的内容**。预览后又保存过文件时，先重新预览。

切换前会检查许可、凭据和根目录，发现 MCP 工具并启动语言服务器。准备成功后，CodePursuit 保存原输入、结束旧会话的运行，再切换到新会话。准备失败时可继续旧会话。若已创建新会话，错误会给出它的 ID。

恢复时遇到 `resume.incompatible_drift`，先核对选中的配置路径和上述需要匹配的设置。误改时恢复原配置。若仅改了 MCP，可[单独更新已有会话的服务列表](customization.md#reload)。

<a id="edit"></a>
### 单项与整组修改

一次改一个键，用 `config set` 设置，`config unset` 移除。字符串直接传值，布尔值用 `true` 或 `false`，整数用十进制。对象或数组要把完整 JSON 作为一个参数传入，未列出的旧成员会被移除。

下表列出支持的全部键。其他字段直接编辑 JSON，再用 `codepursuit config show --config "$config"` 检查。

| 键 | `unset` 结果 |
|---|---|
| `session_id`、`provider.model`、`builtin_policy`、`approval_policy`、`instruction_policy`、`egress.expires_at_unix_ms` | 必填，拒绝移除 |
| `provider.api_surface` | 使用适配器默认 API |
| `provider.account_profile` | 恢复 `anonymous` 标签 |
| `provider.credential_env` | 移除，但整份配置仍须满足传输凭据要求 |
| `provider.reasoning_effort`、`provider.anthropic_thinking`、`provider.gemini_thinking`、`provider.service_tier`、`provider.anthropic_speed` | 省略请求选项 |
| `provider.max_output_tokens` | 使用适配器或服务默认 |
| `provider.anthropic_prompt_cache` | 不请求 Messages 提示词缓存 |
| `response_language`、`tui_notifications` | 恢复默认 |
| `external_approval_env` | 移除并把审批设为 `deny` |
| `process_toolchains.rust`、`process_toolchains.node`、`process_toolchains.cargo_registry` | 移除该挂载 |
| `process_toolchains` | 仅支持 unset，移除全部挂载 |
| `provider` | 完整 JSON 对象，只支持 set |
| `mcp_servers` | 只支持 set。传入完整数组，`[]` 或 `null` 清空 |
| `instruction_exclusions` | `set` 传入完整 JSON 数组，`unset` 取消全部排除 |

例如，`provider.max_output_tokens` 误写成字符串时，可直接改回正整数。

```bash
codepursuit config set --config "$config" provider.max_output_tokens 8192
codepursuit config show --config "$config"
```

命令会先改指定字段，再验证整份配置，验证通过后原子替换文件并保留原权限。报错时按字段提示修正类型或取值。若有 JSON 语法错误、重复键或其他字段同时出错，需用编辑器修复，原文件在校验失败时保持不变。

要同时更换连接地址和凭据来源，可一次替换整个 `provider`。先将原配置备份到同目录下未使用的文件名。若配置中有相对路径，恢复时回到原来的启动目录。

```bash
cp -pi -- "$config" "$config.before-provider-change"
```

下例将匿名本机服务换为需要凭据的 HTTPS 服务。请先换成自己的地址和模型。

```bash
codepursuit config set --config "$config" provider '{
  "kind": "custom",
  "api_surface": "chat_completions",
  "origin": "https://api.example.com",
  "base_path": "/v1",
  "destination_fingerprint": "custom-https-v1",
  "api_revision": "v1",
  "model": "your-model",
  "transport_options_fingerprint": "default-v1",
  "credential_env": "CUSTOM_API_KEY"
}'
```

保存时只做本地校验，原会话仍用旧连接。

- 若启动进程时已提供 `CUSTOM_API_KEY`，输入 `/config` 预览后执行 `/config new`。
- 否则先退出，在启动终端提供凭据。用 `codepursuit provider models --config "$config"` 核对新连接，再执行 `codepursuit new --config "$config"`。
- 要恢复原任务，退出进程并指定备份配置。

```bash
codepursuit resume --config "$config.before-provider-change" SESSION_ID
```

**处理写入冲突**时，先看文件是否已更新。

- **路径是符号链接**时，读取会跟随链接。写入前先确认链接指向的文件，把目标路径传给 `--config`。`init` 需要未占用的路径，指向不存在文件的链接也算占用。
- **`version conflict`** 表示文件与读取时不再一致。两个进程基于同一版本修改不同字段也会冲突。写入失败的命令退出码为 3。用 `codepursuit config show --config "$config" --json` 核对当前值，再决定是否重试。
- **父目录同步失败**时，新文件已替换旧文件，异常断电后能否保留仍不确定。命令退出码为 3，并报告读回时新内容是否可见。先核对文件，避免重复写入。

目录锁只协调 CodePursuit 进程。外部编辑器在最后一次检查与文件替换之间保存的修改可能被覆盖，请避免同时用两种方式保存。

<a id="switching"></a>
## 切换模型或 Provider

在 CLI 或 TUI 输入 `/status` 查看当前模型，再输入 `/model` 浏览目录。知道精确 ID 时，可直接输入第三条命令。

```text
/status
/model
/model EXACT_MODEL_ID
```

`/model` 会向服务请求当前账号的模型 ID 和可用元数据。TUI 可选择或取消，CLI 列出结果。翻页前重新核对许可和凭据。凭据变化时放弃本次目录，确认账号后可重新输入 `/model`。

选择保存在当前会话，换模型时会清除不适用的选项。要修改独立新建会话的默认模型，可在终端执行以下命令。

```bash
codepursuit config set --config "$config" provider.model EXACT_MODEL_ID &&
codepursuit new --config "$config"
```

### 换模型时怎样处理历史

有些模型在后续请求中需要原模型返回的签名或加密推理。切换时按提示处理。

- 要让新模型**只用可见历史**，输入 `/model --public-history EXACT_MODEL_ID`。新模型会使用其他模型的可见消息、工具调用和结果。确认也涵盖已被摘要覆盖的历史，因为从旧请求创建分支时能恢复当时的内容。同一连接上的 DeepSeek Chat 可直接沿用文本推理。
- 要**继续使用原模型的签名或加密推理**，用 `/model` 选回生成它们的精确版本。需要原生长生成续传时也请使用精确版本。
- 要**从空白对话开始**，输入 `/new`。如果新模型拒收转换后的历史，原会话仍保留已完成的结果。切换本身不会重跑工具或自动把历史发给新模型。

如果模型 ID 本身以 `--public-history ` 开头，从目录直接选择，手动输入时用 `/model -- EXACT_MODEL_ID`。

模型别名可能指向另一个实际版本。Responses 和 Gemini 可接受独立的纯文本回答，历史只保留可见正文。CodePursuit 也允许已核实的官方别名执行获准工具，例如 OpenAI 的 `gpt-4o` 对应 `gpt-4o-2024-08-06`。代理地址不沿用官方映射。无法确认映射时，请切到精确版本。Gemini 名称前面的 `models/` 不影响核对。

### 保留旧会话并切换服务

连接身份包括 `kind`、`api_surface`、`origin`、`base_path`、`destination_fingerprint`、`api_revision`、`account_profile` 和 `transport_options_fingerprint`。更换其中任何一项都需新建会话。要保留旧会话，请把新连接写入另一份配置。

```bash
codepursuit init --config /absolute/anthropic-config.json \
  --workspace /absolute/path/to/project \
  --provider anthropic --model YOUR_ANTHROPIC_MODEL_ID \
  --permission-mode ask --instruction-policy disabled
```

确认创建成功后，在 Bash 中提供密钥并检查新连接的本地设置。

```bash
read -rsp 'Anthropic API key: ' ANTHROPIC_API_KEY
printf '\n'
export ANTHROPIC_API_KEY
codepursuit doctor --config /absolute/anthropic-config.json &&
codepursuit --config /absolute/anthropic-config.json
```

新配置有独立数据库和默认会话，仍使用同一个项目目录。按需要配置其工具链、规则和关联根。回到原任务时，用 `codepursuit resume --config 原配置路径 SESSION_ID`。各会话都会看到同一项目的实际文件变化。

DeepSeek 默认使用 `chat_completions`。使用 Responses 时，在配置中明确设置 `api_surface: "responses"`，匹配服务的 `base_path` 与 revision，再新建会话。API 入口由配置选择，`/model` 选择该入口中的模型。

<a id="model-options"></a>
## 设置原生推理、输出与上下文

在会话中输入斜杠命令，修改当前会话。终端里的 `config set` 修改配置文件。推理强度和思考设置随会话保存，新默认值需新建会话才能采用。

### Effort

要调整推理强度，先在会话中输入 `/effort`，查看当前模型已知的档位。OpenAI Responses、Anthropic Messages、DeepSeek Chat/Responses、Kimi 和 Z.AI 支持 `reasoning_effort`。使用 Anthropic 时，如果还没查询过模型目录，打开推理或思考菜单会先请求目录。

- 输入 `/effort EXACT` 选择档位。把 `EXACT` 换成服务接受的值，长度为 1–64 字节，只能用 ASCII 字母、数字、下划线或连字符。
- 输入 `/effort default` 让服务自行决定。要清除思考设置，输入 `/thinking default`。

重开会话后，模型目录需要重新获取，手动选择的参数会继续发送。即使刷新后的目录显示不支持，仍需在提问前手动清除，否则服务可能拒绝请求。

要设置新会话的默认档位，在终端执行以下命令。取消默认值时用 `codepursuit config unset --config "$config" provider.reasoning_effort`。

```bash
codepursuit config set --config "$config" provider.reasoning_effort EXACT
```

### Anthropic thinking

Anthropic Messages 可以让模型自行分配思考量，也可以指定预算。当前会话按需选一条命令。

| 目的 | 会话命令 | `provider.anthropic_thinking` |
|---|---|---|
| 自适应 | `/thinking adaptive` | `{"type":"adaptive"}`，省略预算 |
| 固定预算 | `/thinking enabled 4096` | `{"type":"enabled","budget_tokens":4096}` |
| 交给服务决定 | `/thinking default` | 省略整个字段 |

固定预算至少为 1,024 个 token，并且小于实际输出上限。对象及内部字段都不接受 `null`。要把 4,096 设为新会话的默认预算，传入完整对象。

```bash
codepursuit config set --config "$config" provider.anthropic_thinking \
  '{"type":"enabled","budget_tokens":4096}'
```

CodePursuit 会把思考签名和后续请求所需的私有数据保存在本地数据库。普通视图和导出隐藏这些原始值。

### Gemini thinking

Gemini GenerateContent 支持按等级或预算控制思考，两者只能选一项。

| 目的 | 会话命令 | `provider.gemini_thinking` |
|---|---|---|
| 指定等级 | `/thinking level EXACT` | `{"level":"EXACT"}`，用服务接受的等级替换 `EXACT`，字符限制与 `/effort` 相同 |
| 指定预算 | `/thinking budget 0` | `{"budget_tokens":0}`，整数范围为 -1 至 2,147,483,647 |
| 交给服务决定 | `/thinking default` | 省略整个字段 |

对象及内部字段都不接受 `null`。0 和 -1 会按原值发送，含义由服务决定。下例将新会话的预算设为 0。

```bash
codepursuit config set --config "$config" provider.gemini_thinking '{"budget_tokens":0}'
```

### 输出上限和模型容量

`provider.max_output_tokens` 设置请求的输出上限，类型为正整数 u32。省略或 `null` 时，Anthropic 与 DeepSeek Chat 默认发送 32,000，其他入口使用服务默认。以下设置在重开后采用。

```bash
codepursuit config set --config "$config" provider.max_output_tokens 8192
```

使用支持长生成的 Gemini 模型时，只有把上限明确设为大于 65,536，才会在完整的 `CONTINUATION` 响应后自动接续。上限约束整次生成的累计输出，思考 token 也计入。每次接续单独记录请求和用量，沿用原设置。遇到 `MAX_TOKENS` 时不会自动提高上限。Goal 预算、子任务的请求数和时间限制也会影响是否继续。

`provider.model_limits` 让客户端估算一次请求能容纳多少输入。省略或填 `null` 即可不指定限额。需要指定时，把下例合入 `provider` 对象，以精确模型 ID 为键。对象不能为空，每个模型至少给出总窗口 `context_tokens`、输入 `input_tokens`、输出 `output_tokens` 中的一项。限额为正整数（u64），未给出的维度保持未知。

```json
{
  "model_limits": {
    "EXACT_MODEL_ID": {"context_tokens": 32768, "output_tokens": 8192}
  }
}
```

`model_limits` 不支持单键设置。编辑 JSON 后，用 `config show` 验证，再重开会话。显式限额优先于模型目录中的值。用 `/status` 核对总窗口、输出预留、可用输入和压缩阈值。

1. 先按请求中的输出上限预留空间。请求没有指定上限时，改用已知的模型输出限额。
2. 从总窗口减去输出预留，再与 `input_tokens` 取较小值。只知道一项时用该项。上例预留 8,192 时，可用输入为 24,576 个 token。
3. 普通请求达到可用输入的约 90% 时会尝试压缩，生成摘要时可以用完整上限。无法算出输入上限时，按准备发送的上下文字节数判断，默认门槛为 256 KiB。未估算图像 token 时会单独标明。

请求的输出上限不能超过模型的 `output_tokens`，预留后总窗口也必须还有空间，否则请求会在发送前被拒绝。上例用于 Anthropic 或 DeepSeek Chat 时，记得把 `max_output_tokens` 设为 8,192 或更低，默认的 32,000 会超出限额。

空闲时输入 `/compact 要保留的重点` 可以主动压缩历史。这会请求一次模型，原始历史仍保留。持续目标的 Goal 预算在发送前检查，当前请求可能超出剩余额度。用量未知时，后续请求暂停。

**遇到字节超限时**，调高 token 限额无效。单项回答正文最多 64 KiB，供后续请求使用的本次回答和原生续传数据合计最多 256 KiB。后者可能包含正文的原始表示，因此只看屏幕上的字数无法判断。传输请求和响应另限 16 MiB。

若完整有效的响应超出单项正文或累计限制，会话保留服务报告的结束状态和用量，并显示实际字节数与上限。本批回答和工具提案不会进入后续执行。

### Messages 提示词缓存

要让 Anthropic Messages 缓存重复使用的提示词前缀，可将 `provider.anthropic_prompt_cache` 设为 `5m` 或 `1h`。只在 Messages 上设置，不能填 `null`。下例请求缓存 5 分钟。

```bash
codepursuit config set --config "$config" provider.anthropic_prompt_cache 5m
```

重开进程后，主会话及其调查、编码子任务都会采用当前配置。CodePursuit 保持系统指令、工具目录和历史的顺序，在请求顶层发送 `cache_control`。服务根据相同前缀、模型最小长度和有效期决定是否命中。

用量中的 `input` 包含普通输入、缓存创建和缓存读取。`cached input` 是其中的读取部分。上下文和 Goal 预算按完整输入计数。选有效期前，可核对[缓存创建和读取费率](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)。

要停用缓存，运行 `codepursuit config unset --config "$config" provider.anthropic_prompt_cache` 后重开。兼容服务拒绝缓存选项时，也可这样清除后重新发起请求。

<a id="service-options"></a>
### OpenAI Responses 服务层

在 OpenAI Responses 连接中，可用 `provider.service_tier` 请求 `auto`、`default`、`flex`、`scale`、`priority`、`fast` 或 `ultrafast`。CodePursuit 原样发送所选值。账号和模型能否使用该服务层由服务端决定。省略该字段时不发送参数，服务端的项目默认值仍可能生效。

```bash
codepursuit config set --config "$config" provider.service_tier priority
```

要清除请求值，用 `codepursuit config unset --config "$config" provider.service_tier`。配置文件不接受 `null`。服务返回的实际处理层可能与请求不同，具体含义见 [Responses 参数说明](https://developers.openai.com/api/reference/resources/responses/methods/create)。

### Anthropic Messages 速度

`provider.anthropic_speed` 可设为 `standard` 或 `fast`，独立于思考设置。先核对模型和账号是否支持[快速模式](https://platform.claude.com/docs/en/build-with-claude/fast-mode)。CodePursuit 不会自动加入 Fast beta 请求头或改选模型。

```bash
codepursuit config set --config "$config" provider.anthropic_speed fast
```

要停止发送 `speed`，运行 `codepursuit config unset --config "$config" provider.anthropic_speed`，或在配置文件中将该字段设为 `null`。

### 区分请求值和实际值

服务层和速度随会话保存。恢复会话、新建子任务或换模型时保留原选择。修改文件后，先用 `/config` 预览再执行 `/config new`，或在终端运行 `codepursuit new --config "$config"`。在 CLI 的 `/status` 或 TUI 会话详情中对照启动配置、已保存的请求值和服务返回值。

| 设置 | CLI 启动行及 `inspect --json` 的请求值 | Headless 首帧 | `inspect --json` 的本次实际值 |
|---|---|---|---|
| OpenAI 服务层 | `requested_service_tier` | `provider.service_tier` | `current_attempt.actual_service_tier` |
| Anthropic 速度 | `requested_anthropic_speed` | `provider.anthropic_speed` | `current_attempt.actual_speed`，来自 `usage.speed` |

`not sent` 表示请求中省略了参数，`not reported` 表示服务未报告实际值。JSON 省略未报告的字段。服务拒绝选项时，CodePursuit 会显示原因，不自动换层、降速或重试。

<a id="environment"></a>
## 选择工作区、权限和工具环境

### 主项目、关联根与参考目录

默认操作的是 `workspace_root` 指定的主项目，`workspace_id` 是它的 ID。若要同时修改相邻的库，用 `linked_workspace` 再指定一个可写目录。只需查阅的规范、示例等放在 `reference_directories`。把下例加入配置的最外层，换成实际目录。

```json
{
  "linked_workspace": {
    "workspace_id": "shared",
    "root": "/home/me/shared-library"
  },
  "reference_directories": {
    "specs": "/home/me/project-specs",
    "examples": "/home/me/reference-project"
  }
}
```

关联项目必须填写 `workspace_id` 和 `root`。关联项目与参考目录的 ID 只用 ASCII 字母、数字、下划线或连字符，长度为 1–64。关联 ID 要与主项目 ID 不同。填写绝对目录，所有根目录须互不相同、互不包含。修改目录集合后新建会话，保留原配置供旧会话恢复。

| 操作 | 选择的根 |
|---|---|
| 附件、自动项目规则、Skills、外部打开 | 主根 |
| `workspace.*` / `git.*` | 默认主根，使用 `workspace_id` 选择关联根 |
| 进程与验证 | `workspace_ids` 选择挂载，`cwd_workspace_id` 选择工作目录根 |
| `reference.read/list/glob/search` | 通过参考 ID 读取 |
| 差异浏览 | `changes --workspace ID` 选择关联根 |

Strong 沙箱将主项目挂载到 `/workspace`，关联项目挂载到 `/workspaces/<id>`，参考目录只读挂载到 `/references/<id>`。只有主项目自动加载规则和 Skill。编辑后检查、MCP 和语言服务需在配置中明确指定。

例如主项目 `app` 与关联项目 `shared` 位于同一父目录，关联 ID 为 `lib`。构建命令同时选中两者时，可从主项目沿用 `../shared`。沙箱只为选中的目录建立链接，不挂载宿主父目录。遇到名称冲突时用固定路径 `/workspaces/lib`。

继续执行任务时，CodePursuit 会核对 ID 和实际目录，恢复后也会检查。原目录暂时不可用时，仍可用 `inspect`、`export` 和备份命令读取已保存的数据。

<a id="permissions"></a>
### 工具与审批

先用 `builtin_policy` 选择工具。`read_only` 提供文件读取与查找、Git 查询、网页读取、计划和提问等工具。`coding` 另允许通过文件工具修改项目、运行命令和执行检查。**即使选了 `read_only`，MCP 服务仍可能修改远程数据。** 只读审查前也要核对扩展。

再用 `approval_policy` 决定哪些操作需要你批准。工具权限、路径限制和联网许可仍分别检查。

| 值 | 行为 |
|---|---|
| `ask` | 无需向外发送数据且不请求宿主权限的内置操作可直接执行，包括受管编辑和 Strong 禁网命令。已授权的编辑后检查也可直接执行 |
| `auto` | 在 `ask` 基础上，请当前模型服务复核符合条件的 Host 命令和 `web.fetch` 请求。超出上下文限制、拒绝、不确定或复核失败时交给你决定 |
| `full` | 直接允许授权范围内的请求。前台进程默认使用宿主环境（Guarded Host） |
| `interactive` | 工作区和参考目录读取、Git 查询、历史和已有结果读取、已授权的编辑后检查可直接执行。其他请求交给你决定。审批文件修改时可允许本轮连续编辑 |
| `allow_once` | 需审批且符合其他策略的操作，每次自动批准一次 |
| `deny` | 拒绝需审批的请求 |
| `external` | 从指定环境变量读取与本次请求匹配的外部审批响应 |

**`ask` 和 `auto` 都允许直接启动或继续符合条件的编码子任务。** 这需要 `coding`、Build 模式和交互式 CLI 或 TUI。子任务会单独请求模型，可能产生费用。前台子任务能直接修改共享工作区。要逐次批准启动，使用 `interactive`。

配置决定启动模式。用 `/permissions full` 切换后，在当前进程输入 `/permissions ask` 可切回询问模式。获准的文件工具可以读取项目内的普通认证文件。Host 命令还可使用宿主用户的文件和网络权限，读取该用户可访问的其他认证文件。执行前请核对命令，通过 shell 或 Git 写入的内容通常无法用 `rewind` 撤回。

**自动复核**会统计历史中的公开用户消息及其标签，累计上限为 16,384 个 Unicode 标量值。超限后直接显示人工审批及原因，不再调用复核模型。压缩上下文会保留原始历史，因此不会解除限制。

**Full 下的前台命令**省略 `filesystem_scope` 和 `network_scope` 时使用宿主文件和网络。只指定 `filesystem_scope: "workspace"` 或 `network_scope: "denied"` 时，命令在工作区内禁网执行。只要任一项为 `host`，文件和网络就都使用宿主权限。后台进程必须在工作区内禁网执行，Full 下还须显式填写这两项。调用详情显示实际使用的沙箱。

要启用**外部审批**，运行 `codepursuit config set --config "$config" external_approval_env APPROVAL_RESPONSE`，审批方式会自动切换为 `external`。将 `APPROVAL_RESPONSE` 换成控制器提供[审批响应](headless.md#使用外部审批-authority)的变量名。变量名非空、最多 512 字节，不含 `=` 或 NUL。改成其他审批模式会移除该字段，用 `config unset` 移除它则回到 `deny`。

<a id="egress"></a>
### Provider 请求许可

用 `codepursuit doctor --config "$config"` 在本机核对以下几项。

- `provider.endpoint` 显示服务地址和连接标识，`provider.egress` 显示截止时间（UTC）和可能发送的材料。选区、附件和命令输出可以进入后续请求。移除草稿里的附件不会删除已保存的历史。
- `session.provider_target` 提示连接变化时，恢复原连接再继续旧会话。要使用新连接，运行 `codepursuit new --config "$config"`。
- `mcp.egress` 列出每个远程服务的目标和独立期限，`mcp.stdio` 显示本地服务的网络限制或预览端口。

模型请求、网页抓取和远程 MCP 均使用直连，不使用环境代理，也不自动跟随跳转。网络要求代理时，可用 `codepursuit inspect --config "$config" SESSION_ID` 离线查看会话。请求中途失败时先核对已记录的操作结果，再决定是否重新发起。

模型请求许可限定工作区、服务目标和期限。`egress.expires_at_unix_ms` 必填，取非负 64 位整数。到期后新请求会在发送前被拒绝，模型目录翻页时也会检查。本地历史与备份仍可用。下例在 Linux 上把截止时间设为 30 天后，保存后重开进程。

```bash
codepursuit config set --config "$config" egress.expires_at_unix_ms "$(date -d '+30 days' +%s)000"
```

续期保持原连接身份。DNS 解析和建立连接各限 10 秒。套接字读写的空闲期限为 120 秒，Custom 回环 HTTP 为 600 秒。

远程 MCP、网页抓取和 Host 命令需要各自的联网授权。

### Strong 工具链

Strong 沙箱默认禁网，使用 `PATH=/usr/local/bin:/usr/bin:/bin` 和 `HOME=/tmp/codepursuit-home`。若 `doctor` 找不到装在个人目录的 Rust 或 Node，把实际版本目录填入 `process_toolchains`。沙箱会以只读方式挂载工具链，并将其 `bin` 目录加入 `PATH`。

| 字段 | 宿主目录应包含 | 沙箱位置 |
|---|---|---|
| `rust` | 实际 sysroot 的 `bin/rustc`、`bin/cargo`、`lib` | `/toolchains/rust` |
| `node` | 实际 Linux Node 版本根的 `bin/node` | `/toolchains/node` |
| `cargo_registry` | 现有索引和已解包源码 | `/tmp/codepursuit-cargo-home/registry` |

每个字段都可省略或填 `null`。指定目录须为绝对路径并与可写工作区分离。按需执行下面的设置命令，换成实际目录，再运行 `doctor`。

```bash
codepursuit config set --config "$config" process_toolchains.rust "$(rustc --print sysroot)"
codepursuit config set --config "$config" process_toolchains.node /absolute/linux-node-version
codepursuit config set --config "$config" process_toolchains.cargo_registry /absolute/cargo-registry
codepursuit doctor --config "$config"
```

Strong 中 Cargo 使用离线模式。先在获准的联网环境准备依赖。Node 项目通常也要预先将依赖装到工作区。修改工具链后新建会话。

`doctor` 分别列出两种环境的工作目录、`PATH`、`HOME`、Cargo 设置和工具链。两者都由 CodePursuit 构造，不继承启动终端的环境变量。检查工具能否在 Strong 中启动时，查看后面的版本检查结果。

- **Strong** 的默认工作目录为 `/workspace`，使用独立的 `CARGO_HOME` 和选定的只读 Cargo registry。
- **Host** 使用项目和工具链的宿主路径，不挂载上述 registry，也不设置 Strong 专用的 Cargo 变量。Full 默认使用 Host，命令仍可选择 Strong 或指定子目录。

诊断按配置文件显示默认策略。会话内临时切换的模式请在会话中核对。

<a id="preferences"></a>
### 规则、服务与通知

会话内可输入 `/language zh` 或 `/language 中文` 选择回复语言。`auto` 跟随输入。配置文件的 `response_language` 只接受语言代码 `auto`、`zh`、`en`、`ja`、`ko`、`es`、`fr`、`de`、`pt`，省略或 `null` 时为 `auto`。

`instruction_policy` 控制自动加载的规则和 Skill。在会话中用 `/status`、`/skills`、`/hooks`、`/lsp` 和 `/mcp` 分别查看规则、Skill、编辑后检查、语言服务和 MCP 服务。

想在切到其他窗口后收到提醒，运行 `codepursuit config set --config "$config" tui_notifications true`，然后重开 TUI。默认关闭。

当窗口失焦或焦点状态未知时，TUI 会在有新问题、待审批操作、任务失败或需要恢复时响铃。正常完成的任务须持续至少 5 秒才会提醒。窗口聚焦时静音。每次提醒只发送一个 BEL 字节，是否发声或显示提示由终端设置决定。`/new`、`/resume` 和 `/fork` 沿用焦点状态。切走或重开不会重播旧提醒。

启用提醒后，终端用 Esc 后接 `[I` 或 `[O` 表示窗口获得或失去焦点。输入草稿和回答问题时，TUI 会为分段到达的信号在每段之间等待最多 175 毫秒。因此单按 Esc 会稍慢。若要在按 Esc 后输入以 `[I` 或 `[O` 开头的文字，请等界面响应，或直接粘贴整段。审批卡和权限选择器仍会立即处理单独收到的 Esc。

如果切换窗口后输入框里多出 `[I` 或 `[O`，按回车前先核对草稿、待审批操作和任务状态。保存草稿，等后台工作结束后退出。要停用焦点上报和响铃，运行以下命令后重开 TUI。

```sh
codepursuit config set --config "$config" tui_notifications false
```

如需保留提醒，可在单独的 tmux 会话中启用 `focus-events`。用 `tmux show-options -sv escape-time` 查看等待后续字节的毫秒数。等待时间要能覆盖输入分段的间隔，过长会让单按 Esc 变慢。先用无关紧要的短句切换窗口，确认草稿完整再继续。

<a id="providers"></a>
## API 能力

下表列出 `kind` 与 `api_surface` 的八种组合，以及生成请求时追加到 `base_path` 的路径。能否使用某项能力还取决于实际模型和账号。

| `kind` | `api_surface` | 追加路径 | 请求和后续对话 |
|---|---|---|---|
| `openai` | `responses`（默认） | `/responses` | 前台请求，支持 effort、服务层，保留已接纳的输出和私有推理。暂不支持后台恢复和服务端取消确认 |
| `anthropic` | `messages`（默认） | `/messages` | 支持 effort、adaptive 或预算 thinking、缓存和速度，保留内容顺序和思考签名 |
| `gemini` | `generate_content`（默认） | `/models/{model}:streamGenerateContent` | 支持 thinking 等级或预算，保留已接纳的内容片段和思考签名 |
| `deepseek` | `chat_completions`（默认） | `/chat/completions` | 支持 effort 和本入口的私有续传。含工具结果图片的请求会在发送前被拒绝 |
| `deepseek` | `responses`（须显式选择） | `/responses` | 支持 effort 和本入口的私有续传，工具图片按实际模型能力编码 |
| `zai` | `chat_completions`（默认） | `/chat/completions` | 支持 effort，保留已接纳的私有推理内容 |
| `kimi` | `chat_completions`（默认） | `/chat/completions` | 支持 effort，保留已接纳的私有推理内容，可读取目录中的上下文容量 |
| `custom` | `chat_completions`（默认） | `/chat/completions` | 兼容子集，可选流式用量。暂不支持工具结果图片和原生推理扩展 |

Gemini 的模型 ID 可以带 `models/` 前缀，拼接请求路径时会去掉一次。余下名称只用 ASCII 字母、数字、`-`、`_` 或 `.`。

流式预览只供查看。CodePursuit 确认响应身份、传输完成和结束标记后，才把输出和工具调用写入历史。后续请求所需的私有数据保存在本地，普通视图和导出隐藏原始值。图片编码取决于 API 和模型信息。

查看用量时，`final` 表示最终值，`provisional` 表示暂定值。未报告的计数保持未知，本地估算另行标注。Responses 请求失败或未完成时，若响应身份已核实，仍会保存服务报告的用量，任务状态保持原样。

Anthropic Messages 报告的普通输入、缓存创建与缓存读取合计为完整输入用量。界面分别显示已报告的创建和读取分项。两者已包含在输入与总量中。分项未报告时保持未知，缓存设置本身不产生用量。

Gemini 的输入用量包含已报告的 prompt 和工具提示词，输出用量包含已报告的候选输出和思考。缓存输入与思考仍单独显示，分别是输入与输出的子集。原始 prompt 或候选输出计数缺失时，对应分项保持未知。独立报告的总量仍可用于 Goal 计量。
