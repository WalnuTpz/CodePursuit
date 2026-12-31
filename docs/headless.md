# 编写 Headless 控制器

用 `codepursuit headless` 把编辑器或脚本接到一个本地会话。控制器向子进程的 stdin 逐行写入 JSON，从 stdout 持续读取事件和快照。用户可以在任务进行中补充指导、审批操作、回答问题或中断任务。

第一次接入可以先用下面的脚本离线读一份快照。已有控制器可以直接查[协议字段](#reference)或[断线补读](#reconnect)。只需要一次性结果时，用 [`run --json`](#stdin-task)。

<a id="minimal-controller"></a>

## 跑通第一次交互

将下面的代码保存为 `observe.py`，确认 `codepursuit` 在 PATH 中，运行 `python3 observe.py`。脚本在临时目录中创建配置、工作区和空会话，只发一条 `command.observe`。这一步无需密钥或本地模型服务，也不会发出网络请求。

```python
import json
from pathlib import Path
import subprocess
import tempfile
import time

with tempfile.TemporaryDirectory(prefix="codepursuit-controller-") as directory:
    root = Path(directory)
    workspace = root / "project"
    workspace.mkdir()
    config = {
        "schema_version": 2,
        "database_path": str(root / "session.db"),
        "workspace_root": str(workspace),
        "session_id": "controller-example",
        "workspace_id": "controller-workspace",
        "provider": {
            "kind": "custom",
            "api_surface": "chat_completions",
            "origin": "http://127.0.0.1:9",
            "base_path": "/v1",
            "destination_fingerprint": "observe-only-local",
            "api_revision": "chat-completions-v1",
            "model": "unused-for-observe",
            "transport_options_fingerprint": "default-v1",
        },
        "builtin_policy": "read_only",
        "approval_policy": "deny",
        "instruction_policy": "disabled",
        "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 300000},
    }
    config_path = root / "config.json"
    config_path.write_text(json.dumps(config), encoding="utf-8")
    request = {
        "protocol": "skein.interface.v1",
        "kind": "command.observe",
        "required": True,
        "session_id": config["session_id"],
        "turn_id": None,
        "sequence": None,
        "cursor": 0,
        "payload": {"command_id": "observe-1"},
    }
    try:
        result = subprocess.run(
            ["codepursuit", "headless", str(config_path)],
            input=json.dumps(request) + "\n",
            capture_output=True, text=True, encoding="utf-8", timeout=45,
        )
    except subprocess.TimeoutExpired:
        raise SystemExit(
            "等待本地快照超过 45 秒。请确认程序版本，并在当前环境检查子进程、文件和本地通信权限。"
        ) from None
    if result.returncode:
        raise SystemExit(result.stderr or f"codepursuit exited {result.returncode}")
    frames = [json.loads(line) for line in result.stdout.splitlines()]
    known = {"invocation.disclosure", "command.ack", "event.durable", "event.durable_reference", "snapshot", "problem"}
    for frame in frames:
        assert frame["protocol"] == "skein.interface.v1"
        assert frame["session_id"] == config["session_id"]
        if frame["kind"] not in known and frame["required"]:
            raise RuntimeError("unknown required response: " + frame["kind"])
        if frame["kind"] == "problem":
            raise RuntimeError(frame["payload"])
    disclosure = next(f["payload"] for f in frames if f["kind"] == "invocation.disclosure")
    if disclosure["schema_version"] != 5:
        raise RuntimeError(f"不支持启动披露版本 {disclosure['schema_version']}，请核对协议参考。")
    assert disclosure["provider"]["transport"] == "loopback_http"
    assert disclosure["credential"]["presence"] == "not_required"
    assert any(f["kind"] == "command.ack" and f["payload"]["command_id"] == "observe-1" for f in frames)
    snapshot = next(f for f in reversed(frames) if f["kind"] == "snapshot")
    print(json.dumps({
        "session_id": snapshot["session_id"],
        "revision": snapshot["payload"]["revision"],
        "cursor": snapshot["cursor"],
        "turn": snapshot["payload"]["turn"],
    }))
```

成功时会看到下面的结果。版本和游标都是 0，`turn` 为 `null` 表示还没提交过任务。

```json
{"session_id":"controller-example","revision":0,"cursor":0,"turn":null}
```

脚本写完一行就关闭输入，读完输出并等待进程退出后删除临时目录。实际交互需要保留配置和数据库，并让子进程持续接收输入。

<a id="startup"></a>

## 准备实际任务的配置

一个会话（Session）保存历史和执行记录，每条接纳的任务开始一个轮次（Turn）。**同一数据库同时只能有一个写入进程（owner）**，即使操作不同会话也要等原进程退出。

以下示例在项目根目录配置 OpenAI。将 `my-project` 换成此项目独用的目录名，`YOUR_MODEL_ID` 换成账号可用的模型 ID。让启动 Headless 的进程继承 `OPENAI_API_KEY`。提交任务、继续执行和部分审批复核会向服务发送材料，可能产生费用。

```sh
config="$HOME/.local/share/codepursuit/my-project/headless-config.json"
codepursuit init \
  --config "$config" \
  --workspace "$PWD" \
  --provider openai \
  --model YOUR_MODEL_ID \
  --permission-mode ask \
  --instruction-policy disabled \
  --access-days 1 &&
codepursuit config set --config "$config" session_id controller-guide &&
codepursuit config set --config "$config" approval_policy interactive
```

`init` 在项目外创建配置目录。示例授权模型请求一天，关闭规则和 Skill 的自动加载。首次打开会话时，历史写入配置旁的 `headless-config.json.db`。保留整个目录，换终端后只需重新设置 `config` 变量。

示例在首次打开前将审批策略改为 `interactive`，以便逐次预览受管编辑。`ask` 和 `auto` 可能直接执行符合策略的编辑。控制器可以选择本机附件并批准真实操作，请向用户展示发送材料和审批对象。

## 启动并观察 Session

使用上一步的配置启动子进程。`headless` 直接接收配置路径，写成 `--config` 会报 `unknown headless option --config`。

```sh
codepursuit headless "$config" --local-approvals
```

1. 保持 stdin 打开，分别持续读取 stdout 和 stderr，避免管道阻塞。stdout 每行一条协议消息，stderr 输出诊断。
2. 首帧 `invocation.disclosure` 披露启动设置。核对协议、会话、工作区、模型、凭据状态、审批策略和出站范围。本例应看到 `payload.schema_version` 为 `5`，`payload.approval_authority` 为 `"local"`。本地审批权只能在启动时开启。
3. 每次写一整行 UTF-8 JSON，末尾加换行并刷新。直接在右花括号后关闭 stdin 会使最后一条请求被拒绝。

第一次连接 `controller-guide` 时发送下面一行，从位置 0 读取已有历史。

```json
{"protocol":"skein.interface.v1","kind":"command.observe","required":true,"session_id":"controller-guide","turn_id":null,"sequence":null,"cursor":0,"payload":{"command_id":"observe-1"}}
```

先等 `command.ack` 的 `payload.command_id` 匹配 `observe-1`，处理回放事件，再等 `snapshot`。收到启动披露时，进程还没取得写入权。若只收到这一帧就退出，检查 stderr 中的凭据、许可、路径和沙箱诊断。

`observe` 只读本地状态。打开配置了远程 MCP 的会话可能联系服务器。遇到 `mcp.server_unavailable` 或 `lsp.server_unavailable`，显示服务告警并继续等原观察请求的回复。

**快照游标和已读位置要分别记。** 假设最后处理的公开事件是 10，快照的 `cursor` 是 12、`payload.revision` 是 7。内部记录也占序号，这三个值可以不同。

| 下一步 | 请求的 `cursor` | `payload.expected_revision` |
|---|---|---|
| 观察 | 10 | 省略 |
| 提交任务、指导、决定、回答或中断 | 10 | 7 |
| 预览审批 | 12 | 7 |
| 分页读正文 | 12 | 省略 |

只在处理完公开事件或引用后推进已读位置。按 `sequence` 去重，把事件或引用、正文索引和位置一起保存。后面的示例分别演示不同状态，发送时按表替换。所有请求都用 `sequence: null` 和 `required: true`。

## 提交一条任务

每条请求使用新 `command_id`，每个任务使用新 `turn_id`。下面假设新会话的版本和游标都是 0。发送这行会启动模型任务。

```json
{"protocol":"skein.interface.v1","kind":"command.start_turn","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":0,"payload":{"command_id":"start-1","expected_revision":0,"turn_id":"turn-1","input":"只回复 ready，不调用工具"}}
```

内外两处 `turn_id` 必须一致。正文最多 64 KiB UTF-8，完整 JSONL 行含换行最多 128 KiB。

**收到 ACK 后继续读取，直到确认目标轮次的状态。** Headless 按事件报告进度。对于 `event.durable`，先核对 `turn_id`，再从 `payload.event.kind` 和 `payload.event.payload` 读取事件名和详情。

| 收到什么 | 控制器怎么做 |
|---|---|
| `command.ack` | 记录命令送达。程序可能还在压缩上一轮，上一轮的终态快照不能确认新任务 |
| `TurnStarted` 或新 ID 的快照 | 确认新任务已接纳 |
| `ModelAttemptStarted` | 记录请求 ID（`attempt_id`）。同一轮可有多次请求，这条事件还不能确认已发往服务 |
| `AssistantItemCommitted` | 保存该请求的 `assistant_item_id`，用来查正文 |
| `ToolProposalRecorded` | 保存 `attempt_id` 和 `tool_call_id`，等工具结算 |
| `ToolOutcomeCommitted` | 保存事件序号和结果。提案被拒时也会收到这条事件 |
| `event.durable_reference` | 保存大事件的引用和原轮次，按需补读 |
| `snapshot` | 查看 `payload.turn`，按下表继续 |
| `problem` | 保留 `payload.code`、`message` 和 `remediation`。ACK 后也可能发生错误 |

## 判断何时继续或结束

`snapshot.payload.turn` 为 `null` 时可以提交第一条任务。否则核对 `turn_id`，按 `state` 判断下一步。

| 观察状态 | 下一步 |
|---|---|
| `active` 且有审批或提问 | [预览操作或展示问题](#approval)，按当前身份答复 |
| 普通 `active` | 等待、补充指导或[中断](#state-and-recovery) |
| `interrupting`、`committing` | 继续读取，等待结算 |
| `committed` | 已提交。分别核对回答、工具结果和实际产物 |
| `interrupted`、`failed` | 已应用的修改继续保留。[检查原因](#failed-turn)后再决定是否开始新一轮 |
| `recovery_required` | 存在未决效果，先检查实际结果 |

版本冲突、审批过期或问题变化时，保留尚未确认的输入，重新观察后再决定。`problem` 没有独立的命令 ID，控制器宜串行发请求。

## 读取已提交结果

目标轮次为 `committed` 后，找出这轮最后一个 `ModelAttemptStarted` 的 `attempt_id`。按事件顺序收集同轮、同请求的 `AssistantItemCommitted`，用各自的 `assistant_item_id` 读正文。一次请求可以有多条回答。没有匹配的正文时，显示本次回答缺失。

下面读取 `turn-1` 的一个条目。替换条目 ID、原 Turn ID 和最新快照的游标。

```json
{"protocol":"skein.interface.v1","kind":"command.read_item","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":12,"payload":{"command_id":"read-1","item":{"kind":"assistant","assistant_item_id":"RETURNED_ASSISTANT_ITEM_ID"},"offset":0,"limit":4096}}
```

要读取当前轮次中已有结果的工具详情（ToolView），把 `item` 换成下面的对象。

```json
{"kind":"tool","attempt_id":"RETURNED_ATTEMPT_ID","tool_call_id":"RETURNED_TOOL_CALL_ID"}
```

查询成功只返回 `item.read`，没有 ACK。逐页拼接 `payload.content`。若 `payload.done` 为 `false`，换一个命令 ID，用返回的 `next_offset` 作下一页的 `offset`。偏移按 UTF-8 字节计算。读完所有页后，对拼好的字符串做一次 JSON 解码。

- 回答正文在 `value.text`。可以用原轮次和条目 ID 读取历史回答。
- 工具详情在 `value`，包含操作、参数、审批、效果和结果。工具查询只支持当前轮次。显示内容时保留敏感性和不可信输出标记。遇到 `OutcomeUnknown` 先核对实际效果。
- 收到 `interface.cursor_stale` 时，在原连接重新观察，用新快照游标和新命令 ID 查询原条目。收到 `interface.turn_mismatch` 时核对条目所属轮次。

<a id="read-reference"></a>

### 补读大事件和未完成的正文

事件超过行上限时，保存 `event.durable_reference` 的 `payload.event_kind`、`payload.item` 和原轮次 ID。把 `item` 原样放进读取请求，拼页解码后得到完整事件。历史工具结果也可以按原轮次和事件序号读取，例如 `{"kind":"event","sequence":42}`。

**工具没有执行时，先确认提案在哪一步被拒。** 两种情况都会生成 `ToolOutcomeCommitted` 事件。

- 提案在审批前被拒时，ProductView 只记录 `tool_rejected`。用 `kind: "tool"` 查询会返回 `interface.item_not_found`。按原轮次和序号补读结果事件。
- 受管编辑获批后，如果适用规则改变或无法确认，原来的工具条目仍在。当前轮可以直接读取工具详情，核对操作、路径和失败状态。

读取事件时，在 `event.payload` 中核对 `attempt_id` 和 `tool_call_id`。以上两种情况的 `outcome.kind` 都是 `NotExecuted`，原因在 `outcome.payload.reason.ProposalRejected.message`。确认身份和拒绝原因后，继续读取同一轮的回答。其他条目缺失时保留读取错误。

请求中断时，快照可能包含 `current_provider_observation`。从中取原 Turn ID、请求 ID 和条目 ID，用下面的 `item` 读已保存片段。

```json
{"kind":"provider_observation","attempt_id":"RETURNED_ATTEMPT_ID","assistant_item_id":"RETURNED_ITEM_ID"}
```

解码结果直接包含 `text`、原请求终态和已观察、已保留的字节数。请将片段标为未完成。需要继续时，显式发起新任务并指明要参考的来源。若快照改报 `current_provider_observation_omitted: true`，可在交还会话后用 CLI/TUI 的 `/partial` 核对保留情况。

### 重连后读取后台任务

从上次已处理的事件位置发送 `command.observe`。若快照有 `background_tasks`，直接使用其中的全部任务。如果响应改用 `background_task_history`，可以先显示总数 `total` 和活动任务 `active`，再按需补读详情。两者都没有时，当前会话没有后台任务。

第一组从任务 0 开始。将快照中 `background_task_history.item` 原样放进查询，沿用快照的 `session_id`、`turn_id` 和 `cursor`。将 `RETURNED_SNAPSHOT_ID` 换成收到的值。若快照的 `turn` 为 `null`，请求的 `turn_id` 也填 `null`。

```json
{"protocol":"skein.interface.v1","kind":"command.read_item","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":12,"payload":{"command_id":"tasks-1","item":{"kind":"background_tasks","snapshot_id":"RETURNED_SNAPSHOT_ID","start":0},"offset":0,"limit":16384}}
```

1. 按返回的 `next_offset` 继续读同一组，每次使用新的 `command_id`。拼接 `content`，直到 `done` 为 `true`，再把拼好的 JSON 解析成任务数组。
2. 将这一组的任务数加到 `start` 上。比如首组有 3 项，下一组就从 `start: 3`、`offset: 0` 读起。已读数量达到 `total` 时结束。
3. 即使事件游标没变，后台任务也可能刚刚完成。收到 `interface.item_unavailable` 或游标过期时，丢弃尚未读全的历史，再次观察并从新快照的第一组开始读取。

## 给任务补充上下文

### 附带文件和选中行

在 `command.start_turn` 的 `payload` 中加入 `attachments` 数组。传路径字符串时，程序使用接纳时读到的内容。用户已预览的文件或行范围请用带摘要的对象。

```json
[
  "notes.txt",
  {"path":"/home/me/Desktop/design.png","expected_sha256":"0000000000000000000000000000000000000000000000000000000000000000"},
  {"path":"src/main.rs","line_start":12,"line_end":18,"expected_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}
]
```

将全零值换成 SHA-256 摘要，用 64 个小写十六进制字符表示，省略 `sha256:` 前缀。整文件用全部原始字节，选区用所选行的原始 UTF-8 字节，保留原有换行符。行号从 1 开始，包含两端。接纳 Turn 前，CodePursuit 读取所选内容并核对摘要。内容有变时请重新预览并确认。

**显式调用 Skill 会发送完整配方。** `input` 以 `/skill NAME 任务` 或 `/coding-role NAME 任务` 调用配方时，即使只预览了该 `SKILL.md` 的一行，程序也会在核对选中行的摘要后，用整份文件替换这份选区附件。只想附上几行时，请用普通指令。

相对路径从工作区根目录算起。传入绝对路径会授权读取该文件，模型后续工具仍受工作区权限约束。文本附件或所选行最多 64 KiB，截取前的整个文件最多 4 MiB。支持 PNG、JPEG、WebP，当前上下文的图片合计最多 8 MiB。

### 在运行中补充指导

要修正当前任务的方向，用当前 Turn ID、最新版本和已读位置发送 `command.steer_turn`。

```json
{"protocol":"skein.interface.v1","kind":"command.steer_turn","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":10,"payload":{"command_id":"steer-1","expected_revision":7,"input":"优先检查空输入的处理，保留现有接口。"}}
```

这条命令的 ACK 表示进程已暂存指导。一次只暂存一条，进程意外退出可能丢失。保留草稿直到它随下一次模型请求保存。若收到 `session.turn_guidance_unapplied`，让用户决定是否把原文作为新任务提交。

<a id="approval"></a>

## 处理审批和用户问题

从快照的 `payload.turn.pending_approvals` 选一项，复制 `approval_id` 和 `intent_digest`。先用快照游标查询审批预览。下面的示例沿用版本 7、快照游标 12 和已读位置 10。

```json
{"protocol":"skein.interface.v1","kind":"command.preview_approval","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":12,"payload":{"command_id":"preview-1","expected_revision":7,"approval_id":"RETURNED_APPROVAL_ID","intent_digest":"RETURNED_INTENT_DIGEST"}}
```

1. 收到 `approval.preview` 后，核对命令 ID、状态版本、审批 ID、工具调用和摘要。展示操作、参数、资源、出站目的地和效果。
2. 预览受管编辑时，用 `managed_preview.workspace_id` 匹配启动披露的 `workspace.workspace_id` 或 `workspace.linked_workspaces` 中的关联工作区。按文件系统实际解析顺序定位根目录，显示根目录和相对路径。移动还要核对 `destination`。
3. 显示文本差异或移动的两端路径，检查源和目标是否有未保存的编辑。无法定位工作区、预览不完整或存在未保存的编辑时，显示原因，让用户保留待决或拒绝。
4. 用户决定后重新观察。若版本或审批对象有变，重新预览。发送允许前再检查一次目标缓冲区。决定使用已读位置作 `cursor`。

```json
{"protocol":"skein.interface.v1","kind":"command.approval","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":10,"payload":{"command_id":"approve-1","expected_revision":7,"approval_id":"RETURNED_APPROVAL_ID","intent_digest":"RETURNED_INTENT_DIGEST","decision":"AllowOnce"}}
```

用 `--local-approvals` 启动的主会话省略 `response_token`。拒绝时用 `Deny`，可附 `rejection_note`。按审批 ID、请求 ID 和工具调用关联 `ApprovalRequested` 与 `ApprovalResolved`。后者记录决定和拒绝附言，控制器可另记决定人。要确认操作有没有生效，还需核对工具结果和实际文件。

用户问题在 `payload.turn.pending_interaction`。展示 `question` 和可选的 `choices`，答复前核对问题未变，按返回的 `tool_call_id` 与 `intent_digest` 发送 `answer`，无需审批令牌。

```json
{"protocol":"skein.interface.v1","kind":"command.user_response","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":10,"payload":{"command_id":"answer-1","expected_revision":7,"tool_call_id":"RETURNED_TOOL_CALL_ID","intent_digest":"RETURNED_INTENT_DIGEST","answer":"采用现有接口。"}}
```

<a id="外部-authority"></a>
<a id="使用外部审批-authority"></a>

### 由外部控制器审批

外部审批时省略 `--local-approvals`。把配置中的 `approval_policy` 设为 `"external"`，将 `external_approval_env` 设为存放审批响应的环境变量名。首次启动可不设置该变量的值。收到待审批项后，核对预览和用户决定，生成非空秘密令牌。待审批项会保存到数据库，可以关闭输入，等原进程退出。

在重连进程的指定变量中提供以下 JSON，替换令牌、当前摘要和截止时间。

```json
{"response_token":"CONTROLLER_GENERATED_SECRET","intent_digest":"CURRENT_INTENT_DIGEST","expires_at_unix_ms":4102444800000}
```

用新环境重连原会话，重新观察并核对轮次、审批 ID、工具调用、版本和摘要。提交决定时把同一令牌放入 `payload.response_token`。当前 Unix 毫秒数达到 `expires_at_unix_ms` 即过期。校验失败时重新观察并取得有效决定。日志和录制中排除令牌。

要撤销尚未使用的绑定，停止发送决定，关闭输入，等原进程退出后移除变量并重连。仅修改父进程的环境不会撤销已读取的绑定。若已发出决定，先查 `ApprovalResolved` 和后续效果。

<a id="failed-turn"></a>

## 收到 ACK 或进程退出 0，任务却没有回答

ACK 确认命令已收到，退出码 0 说明进程正常退出。判断任务是否完成要核对 `snapshot.payload.turn` 的 `turn_id` 和 `state`。目标轮次为 `failed` 或 `interrupted` 时，报告失败或中断，保留已生效的修改。若收到 `problem`，检查 `payload.code` 和 `payload.remediation`，核对任务是否已接纳。

在另一个终端用原配置只读检查会话。把 `controller-guide` 换成实际会话 ID。控制器仍在线时可以保留连接，避免退出时停止受监督的后台任务。

```sh
codepursuit inspect --config "$config" --json controller-guide
```

确认 `session_id` 和 `runtime.turn.turn_id` 都匹配，再检查 `current_attempt`。若 `outcome` 为 `outcome_unknown`，先核实服务记录和实际效果。有 `terminal_cause` 时看 `kind`。只有 `failure` 提供 `class`、`code` 和 `message`。例如 HTTP 400 可能对应 `invalid_request`，提前断流可能只给出 `kind: "abnormal_eof"`。

Headless 快照的 `payload.current_attempt_observation` 还可以区分以下两种本地失败。

```json
{"attempt_id":"attempt-id","outcome":"completed","response_rejection":{"kind":"replay_capacity_exceeded","actual_bytes":300000,"limit_bytes":262144}}
```

服务已完成，本地因回放数据超限而拒收这批回答和工具提案。比较 `actual_bytes` 与 `limit_bytes`，要求更短的回答或拆分任务。若是单项正文或单次工具参数超限，缩小相应内容后再发起新任务。

```json
{"attempt_id":"attempt-id","outcome":null,"dispatch_not_started":{"reason":"Session Goal token budget exhausted","truncated":false}}
```

该请求在发送前被本地拒绝。这一轮失败，该次请求没有服务终态和远端用量。展示 `reason`，按 `truncated` 标明是否截断。修正原因后由用户发起新任务。若缺少这项记录，不要仅凭 `outcome: null` 推断未发送。

<a id="state-and-recovery"></a>

## 中断、释放与恢复

**中断会请求停止本会话全部受监督的后台任务。** 先核对任务范围和已经产生的效果。确定要中断后，发送绑定当前 Turn 的命令。

```json
{"protocol":"skein.interface.v1","kind":"command.interrupt","required":true,"session_id":"controller-guide","turn_id":"turn-1","sequence":null,"cursor":10,"payload":{"command_id":"interrupt-1","expected_revision":7}}
```

替换为实际 Turn ID、最新快照的 revision 和已消费的事件序号。若中断时服务恰好返回响应，可能先看到 `interrupting` 快照，再收到 `payload.code` 为 `session.runtime_error` 的 `problem`，随后才收到 `TurnInterrupted` 和 `interrupted` 快照。保留错误并继续读取，按同一 Turn 的快照确认结果。断开连接或中断任务后，核实已开始操作的实际效果。远端请求可能已经执行或收费。

要交还会话，关闭 stdin，继续读取输出并等待进程退出。已接纳的任务可能运行到结算，待审批项和问题可留到下次连接。owner 退出时会清理仍受监督的后台任务。需让这些任务继续时请保持连接。

<a id="reconnect"></a>

### 断线后补读原任务

若调用者提前关闭 stdout 读端，`run --json` 和 Headless 都可能在写回时报告 `Broken pipe` 并退出 3。此时回答可能已经提交。关闭仍打开的 stdin，等原进程退出，用原配置和 Session ID 核对记录。下面以 `controller-guide` 为例。

```sh
codepursuit inspect --config "$config" --json controller-guide
```

核对 `runtime.turn.turn_id` 和 `runtime.turn.state`。若 `run --json` 断流前没返回轮次 ID，先从 `items` 找出本次用户输入所属的轮次。确认本轮已 `committed` 后，再按本轮和最后一次请求的 ID 提取回答。

Headless 重连时用 `--session` 指定已有会话。遇到 `headless.session_not_found` 或会话描述读取失败，核对数据库路径和会话 ID。下面只观察记录，若还要本地审批，请在启动时加 `--local-approvals`。

```sh
codepursuit headless "$config" --session controller-guide
```

核对首帧的会话、工作区和协议版本。用上次保存的已读位置发送 `command.observe`，没有记录时从 0 开始。例如，处理完事件 10 后断线，即使重连时首帧的 `cursor` 已到 14，也要从 10 开始。

```json
{"protocol":"skein.interface.v1","kind":"command.observe","required":true,"session_id":"controller-guide","turn_id":null,"sequence":null,"cursor":10,"payload":{"command_id":"reconnect-1"}}
```

1. 丢弃断线前未收全的半行。按 `sequence` 去重，再核对前序号。若事件 14 的 `previous_event_sequence` 是 10，中间就没有遗漏公开事件。把新事件或引用、原 Turn 和位置 14 一起保存。
2. 核对快照的前序号与已读位置一致。快照游标不能落后于已读位置或此前的有效快照，版本不能落后于此前的版本或本次 ACK 的 `accepted_revision`。若历史不完整或状态倒退，停止消费，保留最后确认的位置。
3. 对照目标轮次的事件和快照，读取回答或检查失败原因。未查清结果前，不自动重发任务、审批或未确认的写操作。

若出现 `recovery_required`，先通过本地只读命令检查记录。

```sh
codepursuit inspect --config "$config" controller-guide
codepursuit export --config "$config" controller-guide
```

再核对文件、进程和远端服务的实际效果。若有较早的检查点，可用 `codepursuit rewind --config "$config" controller-guide` 只读预览回退范围。

**应用回退需要独占数据库。** 关闭 Headless 的 stdin，读完 stdout 和 stderr，等进程退出。退出期间任务可能继续推进，请重新运行预览，核对检查点和计划。确认后在同一命令后加 `--apply --confirm-scope PREVIEW_ID`，填入最新预览 ID。回退会创建或继续恢复子会话，只处理计划内的受管文件变化。进程写入、外部效果和 `OutcomeUnknown` 需单独处理。

<a id="stdin-task"></a>

## 从 stdin 提交一条任务

只需一次性结果时，可以单独用 `run --json`。将 `config` 设为配置文件的绝对路径，先退出占用同一数据库的写入进程。下面的命令使用配置中的会话，会向模型服务发送任务。

```sh
printf '%s\n' '只回复 ready，不调用工具' | codepursuit run --config "$config" --json
```

脚本写完任务后关闭 stdin，让 `run` 读到文件末尾。分开读取 stdout 的 JSON 和 stderr 的诊断。若管道传入日志等材料，用 `--attach-stdin` 并把指令写在命令行。可参考 [CI 日志示例](../examples/README.md#ci-report)。

- 退出 2 且 stdout 为空时，读 stderr，检查输入是否为空白、配置路径是否正确。任务超过 64 KiB 时也退出 2，此时 stdout 返回 `run.rejected`，`problem.code` 为 `cli.invalid_prompt`。
- 退出 3 时检查 stderr 中的运行、存储或读写错误。若本轮已提交，还要检查 `background_tasks` 的结果。
- 退出 4 时用 `inspect` 查看原会话，处理待审批操作、问题或恢复事项。退出 130 时核对中断前保存的记录。
- 退出 0 时，核对 `runtime.turn.state` 为 `committed`，再按 `runtime.turn.turn_id` 筛选 `items[].content` 中 `value.turn_id` 匹配的记录。检查本轮的 `tool` 和 `tool_rejected`，工具被拒后仍可能有回答。

若结果为 `run.outcome_unknown`，先核对会话和 `/draft list` 中的恢复项，查清输入是否已接纳再决定是否重发。

提取正文时，先确认 `current_attempt.outcome` 为 `completed`，按顺序收集本轮 `kind` 为 `assistant` 且 `value.attempt_id` 匹配顶层 `current_attempt.attempt_id` 的 `value.text`。缺少匹配正文时，保留答案缺失状态。需要单个 JSON 对象时，确认只有一条回答，再解析和校验正文。

<a id="reference"></a>

## Headless 协议参考

| 对象 | 当前标识 | 在哪里读取 |
|---|---|---|
| Headless 消息 | `skein.interface.v1` | 外层 `protocol` |
| 启动披露 | `5` | `invocation.disclosure` 的 `payload.schema_version` |
| 持久事件 | `{"major":1,"minor":7}` | `event.durable` 的 `payload.schema_version` 或完整事件的 `schema_version` |
| ProductView | `2` | `run --json` 接纳输入后的结果或 `inspect --json`。Headless 的 `snapshot` 只含运行状态 |

<a id="启动合同"></a>

### 启动参数

```text
codepursuit headless CONFIG [--session EXISTING_ID] [--local-approvals]
```

`CONFIG` 是位置参数。省略 `--session` 时使用配置中的 ID。新数据库会创建这个会话，已有数据库会先读取该会话的描述。显式指定 `--session` 只接受已有 ID。

`--local-approvals` 要求配置和所选主会话的审批策略均为 `ask`、`auto` 或 `interactive`。省略时仍可观察、预览和发送其他控制命令，答复审批需要[外部绑定](#外部-authority)。

<a id="protocol"></a>

### Envelope 与命令

#### Envelope

stdin 和 stdout 各行都是一个完整的 UTF-8 JSON 对象，以换行结束。每行最多 **128 KiB**，包含转义、外层字段和行尾换行。字段名和枚举区分大小写。输入外层和已知命令的数据对象会拒绝多余字段。

| 字段 | 类型 | 输入含义 |
|---|---|---|
| `protocol` | string | 固定 `"skein.interface.v1"` |
| `kind` | string | 下表中的 `command.*` |
| `required` | boolean | 已知命令和查询必须为 `true` |
| `session_id` | 非空白 string | 当前 owner 的 Session ID |
| `turn_id` | string 或 `null` | 观察时填 `null`，新任务填新 ID，轮内控制和审批预览填当前 ID。读取正文时按[查询对象](#read-item)选择 |
| `sequence` | `null` | 仅持久事件及其引用输出序号 |
| `cursor` | 非负整数 | 命令用已处理的事件位置，查询用最新快照的游标 |
| `payload` | object | 见下表 |

`revision`、`sequence`、`cursor` 均为无符号 64 位整数。JavaScript 客户端应准确处理超出安全整数范围的值，做不到时明确拒绝。命令允许携带旧游标补读，超前会被拒绝。查询要求游标精确相等。`expected_revision` 用最新快照的 `payload.revision`。

#### 命令与只读查询

每个请求使用新的 `command_id`。各项 ID 都是非空白字符串。摘要使用当前返回的完整值。

| `kind` | 完整 payload | 前提与响应 |
|---|---|---|
| `command.observe` | `command_id` | 返回 ACK、游标之后的持久事件和最新快照。不发模型请求 |
| `command.start_turn` | `command_id`, `expected_revision`（非负整数）, `turn_id`（string）, `input`（string）。可选 `attachments`（array，默认 `[]`） | 内外两处 Turn ID 相同且未使用。上一轮已结算 |
| `command.steer_turn` | `command_id`, `expected_revision`, `input`（非空白 string） | 只给当前普通活动轮次补充文字 |
| `command.interrupt` | `command_id`, `expected_revision` | 请求中断当前轮次，继续观察结算 |
| `command.approval` | `command_id`, `expected_revision`, `approval_id`, `intent_digest`, `decision`。可选 `response_token`, `rejection_note` | 绑定当前审批，`decision` 取 `AllowOnce` 或 `Deny` |
| `command.user_response` | `command_id`, `expected_revision`, `tool_call_id`, `intent_digest`, `answer`（string，最多 64 KiB UTF-8） | 使用 `pending_interaction` 中的工具调用 ID 和摘要，无需审批 token |
| `command.preview_approval` | `command_id`, `expected_revision`, `approval_id`, `intent_digest` | 绑定当前待审批项、轮次和快照游标。成功只返回 `approval.preview`，不发 ACK |
| `command.read_item` | `command_id`, `item`（selector object）, `offset`（非负整数）, `limit`（1–16384 整数） | 按[查询对象](#read-item)绑定 Turn。成功只返回 `item.read`，不发 ACK |

前六项是命令。除 `steer_turn` 外，命令通过接口校验后、执行前发送 ACK。`accepted_revision` 是收到命令时的版本。最后两项是只读查询，不会修改会话和工作区，也不会发起模型请求。配置、压缩、扩展管理、队列、后台任务控制和恢复操作请用 CLI/TUI。

#### 开始 Turn 与运行中指导

`start_turn` 的 `input` 最多 64 KiB UTF-8，完整行仍受 128 KiB 上限约束。外层和内层的 `turn_id` 必须一致。ACK 之后仍可能因输入检查失败收到 `problem`。

`steer_turn` 只给普通活动 Turn 补充文字。运行时去掉首尾空白，在进程内暂存一条指导，成功后才发 ACK。已有待处理指导时返回 `session.turn_guidance_pending`。审批、提问、压缩、Review、中断或结果未知时也可能拒绝。拒绝时没有 ACK，仍可能收到快照。

下一次模型请求前，运行时检查上下文预算和附件，将指导与新请求记录一起持久化。若轮次结束时指导仍未应用，`session.turn_guidance_unapplied` 会在 `message` 中说明原命令 ID、Turn ID 和文字。进程意外退出可能丢失暂存内容。控制器应保留草稿，直到确认指导已保存或用户另行处理。指导不会取消或重发已有工具调用。

#### 文件和精确行附件

`attachments` 接受路径字符串、`{path, expected_sha256}` 或 `{path, line_start, line_end, expected_sha256}`。后两种在接纳前核对所选字节的 SHA-256 摘要。摘要用 64 个小写十六进制字符表示，行号从 1 开始并包含两端。

- 使用不含 `..` 的工作区相对路径，或指向普通文件的 POSIX 绝对路径。控制器负责转换路径，接口不展开 `~/`、shell 引号或 Windows 路径，也不解码 URL 和 base64。绝对路径允许读取选定文件，后续工具访问仍受工作区权限约束。
- 所选源文件最多 4 MiB，截取行范围前也会检查整个文件。文本须为不含 NUL 的 UTF-8，每份整文件文本或所选行合计最多 64 KiB。图片支持 PNG、JPEG、WebP，编入当前上下文的图片合计最多 8 MiB，API 和模型都需支持。PDF 请先提取文本或渲染为 PNG。
- 输入接纳前保存不可变快照，重开后沿用原内容。ProductView 和会话导出 v2 可能显示完整本地路径、行范围及 `image_origin`（原图摘要、大小、尺寸、变换与结果尺寸）。v1 附件不接受 `material:` 标签或本地固定图片选择。
- 通过 `input` 中的 `/skill NAME 任务` 或 `/coding-role NAME 任务` 显式选用项目或个人 Skill，会附上完整配方，即使附件中只选了其中几行。后者要求配方声明编码角色。无效选择返回 `session.skill_rejected`，不创建 Turn。

<a id="responses"></a>

### 输出消息

stdout 只输出协议消息，诊断写入 stderr。接口不传递模型服务的原始响应或实时 token 流。当前输出均为 `required: true`。持久事件、引用和快照另带外层 `previous_event_sequence`，输入禁止携带此字段。

| `kind` | payload | 含义 |
|---|---|---|
| `invocation.disclosure` | 启动设置 | 发送命令前核对目标和权限 |
| `command.ack` | `command_id`, `accepted_revision` | 接收确认，发送后立即刷新输出。执行结果由后续事件和快照报告 |
| `event.durable` | DurableEvent envelope | 外层 `sequence` 和 `cursor` 都是该事件序号 |
| `event.durable_reference` | `event_kind`, `item`（event selector） | 完整事件超过单行预算时，按原序号交付可分页读取的引用 |
| `snapshot` | RuntimeSnapshot | 状态版本、当前轮次、待处理的交互和后台任务 |
| `approval.preview` | `command_id`, `revision`, `approval_id`, `intent_digest`, `tool`，可选 `managed_preview` | 当前审批详情 |
| `item.read` | `command_id`, `item`, `offset`, `content`, `next_offset`, `done` | 一页序列化后的 JSON 文本 |
| `problem` | `code`, `message`, `cause_class`, `remediation` | 稳定代码、可读原因、分类和处理动作 |

#### `invocation.disclosure`

当前披露 payload 的 `schema_version` 为 `5`。从版本 4 升级时，请在 `provider` 中接收可选的 `service_tier` 字符串。它表示会话请求的服务层，实际采用值以该次服务响应为准。只支持版本 4 的客户端应在发送命令前停止并提示升级。

可选字段可能省略。`credential.environment_variable` 可为 `null`。

| 字段 | 子字段与含义 |
|---|---|
| `schema_version` | 披露对象版本，独立于外层协议 |
| `provider` | `kind`, `origin`, `transport`, `base_path`, `destination_fingerprint`, `api_surface`, `api_revision`, `model`, `data_scope`, `capability_evidence`, `live_verification`。可选字符串有 `reasoning_effort`, `service_tier`, `anthropic_speed`, `anthropic_thinking`, `gemini_thinking` |
| `credential` | `source`, `environment_variable`, `presence`, `last_validation`，都是状态说明，不含凭据值 |
| `workspace` | `workspace_id`, `root`, `read_scope`, `managed_mutation_scope`, `process_mutation_scope`, `instruction_policy`, `instruction_trust`, `linked_instructions`。可选 `reference_directories`（ID→绝对路径 map）、`linked_workspaces`（下述数组） |
| `workspace.linked_workspaces[]` | `workspace_id`, `root`, `instruction_policy`, `skills`, `hooks`。关联根不自动继承主根扩展 |
| `approval_policy` | 启动时的审批策略字符串 |
| `approval_authority` | 可选，本地通道为 `"local"` |
| `collaboration_mode` | `"build"` 或 `"plan"` |
| `sandbox` | `required_for_process_tools`, `selected_policy`, `observed`。可选 `read_only_toolchain_roots` 路径数组 |
| `provider_egress` | `origin`, `destination_fingerprint`, `scope`, `expires_at_unix_ms`（非负整数）, `status` |

新会话的模型和请求选项来自启动配置。服务连接与历史记录匹配时，重新打开已有会话的首帧使用所选会话保存的值。例如，保存的 `anthropic_speed` 为 `fast`，即使启动配置改为 `standard`，首帧仍报告 `fast`。Responses 的 `service_tier` 同样以会话保存值为准。未指定的选项在首帧和请求中都省略。首帧在派发前生成。要核对服务回报，请查看 `inspect --json` 中的 `current_attempt.actual_speed` 或 `current_attempt.actual_service_tier`。

核对连接时，使用 `provider.origin` 和 `provider.destination_fingerprint`。后者与 `provider_egress.destination_fingerprint` 相同，格式为 `endpoint-` 加 16 位小写十六进制数。`provider.base_path` 固定为 `<redacted>`。完整路径和配置中的目的地标签只用于实际连接和本地绑定。短标识供人核对，客户端不能据此重建请求或授权。

`transport` 为 `https_tls` 或 `loopback_http`。本机回环连接的 `credential` 使用 `source: "none"`、`presence: "not_required"`、`environment_variable: null`，表示该分支免凭据。它通过明文 loopback HTTP 连接本机服务。服务自身的外发行为取决于服务配置。

HTTPS 的 `credential.presence` 为 `missing`（启动环境中缺少变量）、`invalid`（变量存在但值的格式不合法）或 `present`（本地格式检查通过）。前两种状态下进程发出披露后退出。修正启动环境后重新启动。服务端是否接受仍需实际请求确认，披露时 `last_validation` 为 `not_run`。

#### `snapshot`

| 字段 | 类型与含义 |
|---|---|
| `revision`, `context_epoch` | 非负整数，分别为状态事务版本与上下文 epoch |
| `turn` | 未有 Turn 时为 `null`，否则是下述对象 |
| `current_turn_failure_reason` | 可选。目前可为 `{"kind":"tool_feedback_limit","payload":{"limit":16}}` |
| `current_attempt_observation` | 可选。包含原 `attempt_id`、可空的远端 `outcome`，以及 `response_rejection` 或 `dispatch_not_started` 中的一项 |
| `current_provider_observation` | 可选。当前请求已保存的未完成正文来源包括 `turn_id`, `attempt_id`, `items`, `omitted_items`, `omitted_bytes` |
| `current_provider_observation.items[]` | `assistant_item_id`, `observed_bytes`, `retained_bytes`, `truncated`。保留字节大于零且不超过已观察字节，`truncated` 表示两者不等 |
| `current_provider_observation_omitted` | 可选 boolean。为 `true` 时表示已保存观察的来源元数据超出本条 snapshot 的编码预算，与 `current_provider_observation` 互斥 |
| `current_provider_retry` | 可选。当前 Turn 等候重试时包含原失败 `attempt_id`、`retry_at_unix_ms` 和 `terminal_cause` |
| `background_tasks` | 可选数组，包含当前会话的全部进程、调查和编码任务。空时省略，与 `background_task_history` 互斥 |
| `background_task_history` | 任务详情分页时提供。含总数 `total`、活动摘要数组 `active` 和首组查询对象 `item`。每条摘要含 `task_id`、`kind`、`state` 和 `ready` |
| `turn.turn_id` | 当前 Turn ID |
| `turn.state` | `active`, `interrupting`, `committing`, `committed`, `interrupted`, `failed`, `recovery_required` |
| `turn.pending_approvals[]` | `approval_id`, `tool_call_id`, `intent_digest` |
| `turn.pending_interaction` | `null` 或 `tool_call_id`, `intent_digest`, `question`, `choices`。choices 为字符串数组或 `null` |
| `background_tasks[]` | 必有 `task_id`, `state`, `ready`（boolean）, `kind`（`process`/`research`/`coding`）, `program`, `timeout_ms`。可选 `cwd`, `terminal_json`, `objective`, `child_session_id`, `model`, `effort` |

<a id="attempt"></a>

##### 请求是否发出，响应是否接纳

`current_attempt_observation` 只描述当前请求。重开后再观察仍能看到原记录，下一次请求开始后按新请求更新。

- `dispatch_not_started` 表示本地在发送前拒绝。`outcome` 为 `null`，`reason` 最多保留 1024 个 UTF-8 字节，可以为空，`truncated` 标明有无截断。仅凭终态缺失无法推断请求未发出。
- `response_rejection` 表示服务完成后，本地因容量限制未接纳回答和工具提案。服务的 `outcome` 为 `completed`，Turn 仍可为 `failed` 或 `interrupted`。对象含 `kind`、`actual_bytes` 和 `limit_bytes`，后两项按 UTF-8 计数。

| `response_rejection.kind` | 统计范围 | `limit_bytes` |
|---|---|---|
| `replay_capacity_exceeded` | 本次公开正文与原生续传数据合计 | 262144 |
| `assistant_text_capacity_exceeded` | 同一条公开正文的全部分段合计 | 65536 |
| `tool_arguments_capacity_exceeded` | 一次工具调用的完整 JSON 参数 | 65536 |

`current_provider_retry` 表示当前轮次正在等候一次额外尝试。`terminal_cause` 含 `kind: "failure"`、`class`、`code`、`message`，原请求仍记作失败。`retry_at_unix_ms` 是最早重试时间。等待期间可以中断或补充指导。新请求开始或轮次结束后该字段消失。重开不会恢复等待，可用 `inspect` 或导出查看历史计划。

##### 未完成的正文

`current_provider_observation` 给出当前请求已保存的片段。每项 `observed_bytes` 最多 64 KiB，全部 `retained_bytes` 合计最多 256 KiB。`omitted_items` 和 `omitted_bytes` 记录没有可读来源的部分。这些文字未成为已提交回答。

来源信息过大时，快照改用 `current_provider_observation_omitted: true`。可在 CLI/TUI 用 `/partial` 查看保留和省略情况。已知精确来源时，仍可用 `command.read_item` 读取历史轮次的片段。原请求结果和用量保持不变。

##### 后台任务

所有任务都可能进入 `running`、`stop_requested`、`cancelled`、`timed_out`、`failed` 或 `outcome_unknown`。进程还有 `starting`、`exited`，调查和编码正常完成为 `completed`，编码另有 `preparing`。`active` 摘要只列出准备中、启动中、运行中或已请求停止的任务。

调查的 `terminal_json` 是有大小限制的 JSON 字符串，含终态摘要和已观察到的用量，缺失用量保持未知。进程输出由输出工具分页读取。后台任务归当前 owner，重开只恢复已记录的事实。

#### `event.durable`

payload 字段为 `schema_version`（当前 `{"major":1,"minor":7}`）、`event_id`、`session_id`、`turn_id`、`sequence`、`timestamp`（`unix_milliseconds` 有符号整数及 `source` string）、`canonical_digest_input_version`（当前 `1`）、`event`。`event` 形状是 `{"kind":"...","payload":{...}}`，kind 区分大小写。

| event kind | payload 字段 |
|---|---|
| `TurnStarted`, `TurnCommitStarted`, `TurnCommitted`, `TurnInterrupted`, `RecoveryRequired` | 空对象 `{}` |
| `TurnFailed` | 可选 `reason`，同快照失败原因 |
| `ModelAttemptStarted` | `attempt_id` |
| `AssistantItemCommitted` | `attempt_id`, `assistant_item_id` |
| `ToolProposalRecorded` | `attempt_id`, `tool_call_id` |
| `ApprovalRequested` | `approval_id`, `attempt_id`, `tool_call_id` |
| `ApprovalResolved` | 上述三个 ID、`decision`, `rejection_note`（string 或 `null`） |
| `EffectPrepared`, `EffectExecutionStarted` | `attempt_id`, `tool_call_id`, `effect_id` |
| `EffectOutcomeRecorded` | 上述三个 ID、`outcome`, `result`（ToolResult 或 `null`） |
| `WorkspaceMutationPrepared` | `mutation_id`, `effect_id` |
| `WorkspaceMutationApplied`, `WorkspaceMutationFinalized` | `mutation_id` |
| `ToolOutcomeCommitted` | `attempt_id`, `tool_call_id`, `outcome`（CanonicalToolOutcome） |
| `ContextCompacted` | `context_epoch` |
| `ReviewStarted` | `turn_id`, `workspace_id`, `target`, `task`, `scope`, `resolved_base`（string 或 `null`）, 历史审查的 `resolved_head`（string）, 分支审查的 `branch` 对象, `selected_paths`（string[]）, `child_session_id`, `provider`, `model`。单个提交的 base 为第一父提交，初始提交为 `null`。 |
| `ReviewOutcomeCommitted`, `LocalShellOutcomeCommitted` | `turn_id`, `outcome`（EffectOutcome）, `result`（ToolResult 或 `null`） |
| `LocalShellStarted` | `turn_id`, `command`, `scope`（`workspace`/`host`） |

分支审查的 `branch` 含 `head_ref`、`base_ref`、`comparison`（`exact` 或 `merge_base`）和 `base_ref_commit`。还原比较时使用事件的 `resolved_base` 和 `resolved_head`。

效果 `outcome` 枚举为 `Applied`、`Cancelled`、`TimedOut`、`Failed`、`OutcomeUnknown`。内部执行记录只有一部分导出为公共 durable event，因此公共序号可能有间隔。控制器按 sequence 去重和排序，以实际事件内容更新记录。事件提供身份和提交事实，正文通过 `read_item` 读取，具体成功与失败由 outcome 描述。

#### `event.durable_reference`

持久事件连同外层字段、转义和换行超过 128 KiB 时，owner 在原位置输出引用，保留原 `session_id`、`turn_id`、`sequence`、`previous_event_sequence` 和 `cursor`。例如下面的 `payload` 指向第 42 条记录。

```json
{"event_kind":"ToolOutcomeCommitted","item":{"kind":"event","sequence":42}}
```

`item.sequence` 必须等于外层 `sequence` 和 `cursor`。保存原 Turn、引用和待补读标记后即可推进消费位置。用下面的 `event` 查询取回完整事件，再核对 `event_kind`。多个效果的中间记录和最终工具结果各有自己的序号。读取不会再次执行操作。

<a id="read-item"></a>
<a id="itemread读取已保存内容"></a>

#### 用 `item.read` 读取已保存内容

`command.read_item` 的 `payload.item` 决定要读的内容。外层 `cursor` 始终取最新快照。以下表格中的大写 ID 要替换成相应事件或快照返回的值。

| `item` | 外层 `turn_id` | 拼完整页后解析得到的 JSON |
|---|---|---|
| `{"kind":"assistant","assistant_item_id":"ID"}` | 回答原属轮次，可读历史 | `{"kind":"assistant","value":…}`，`value` 含 `turn_id`、`attempt_id`、`assistant_item_id`、`text` |
| `{"kind":"tool","attempt_id":"ATTEMPT","tool_call_id":"CALL"}` | 当前轮次，已有结果且有 ToolView | `{"kind":"tool","value":…}`，`value` 为下述 ToolView。提案在审批前被拒时[按事件读取](#read-reference) |
| `{"kind":"event","sequence":42}` | 事件原属轮次，可读历史 | 完整持久事件，与 `event.durable` 的 `payload` 相同 |
| `{"kind":"provider_observation","attempt_id":"ATTEMPT","assistant_item_id":"ID"}` | 片段原属轮次，可读历史 | 下述原始请求和已保存片段 |
| `{"kind":"background_tasks","snapshot_id":"ID","start":0}` | 当前快照的 Turn ID 或 `null` | 一个非空任务数组，与 `background_tasks` 同形 |

1. 第一页从 `offset: 0` 开始。`limit` 为 1 到 16384 字节，须能装下当前位置的一个完整字符。偏移指向**序列化 JSON 文本的 UTF-8 字节**，必须落在字符边界上。
2. 核对回复的 `command_id`、Turn、`item`、`offset`。拼接 `content`，检查 `next_offset` 等于本页起点加上 `content` 的 UTF-8 字节数。只要 `done` 为 `false`，就用新命令 ID 和返回的 `next_offset` 继续读同一项。
3. 收到 `done: true` 后对完整字符串做一次 JSON 解码。`event` 查询的序号不存在或属于非公开记录时返回 `interface.item_not_found`，轮次不符时返回 `interface.turn_mismatch`。

**未完成的正文**可来自本会话或分支实际继承的祖先记录。解码后直接读取 `source_session_id`、`turn_id`、`attempt_id`、`assistant_item_id`、`outcome`、`terminal_cause`、`observed_bytes`、`retained_bytes`、`truncated`、`text`。`text` 仅含已保存部分。`terminal_cause` 可以为 `null`。读取和重开都不会重发原请求。

**后台任务**有两层分页。数组编码超过 16 KiB 或内联后快照仍超过 128 KiB 时，`background_task_history.item` 给出首组查询对象。任务按 `task_id` 排序，`start` 是从 0 开始的下标。单条超过 16 KiB 时独占一组。`done` 只表示当前组读完。将 `start` 加上本组任务数，`offset` 归零，直到读满 `total`。下标越界返回 `interface.item_not_found`。任务变化时旧 `snapshot_id` 返回 `interface.item_unavailable`，即使游标未变也要从新快照的第一组重新开始。

#### 工具详情和执行结果

审批预览的 `tool` 和工具查询解码后的 `value` 共用 ToolView。

| 字段组 | 内容 |
|---|---|
| 身份 | `turn_id`, `attempt_id`, `tool_call_id`, `intent_digest`, `principal_kind`, `principal_id` |
| 意图 | `operation`, `arguments`（规范化 JSON 字符串）, `resources`（string[]）, `egress_destinations`（string[]） |
| 效果 | `effects[]` 含 `effect_id`, `recovery`。recovery 为 `safe_retry`, `retry_with_idempotency_key`, `reconcile_before_retry`, `manual_recovery` |
| 审批 | `approval` 为 `null` 或含 `approval_id`, `decision`（可为 `null`），可选 `rejection_note`, `permission_rule_id` |
| 结算 | `state`, `outcome`（未结算时 `null`，此查询要求已有 outcome） |

`principal_kind` 为 `builtin`、`skill`、`hook`、`mcp`、`lsp`、`runtime_subagent`。Tool state 为 `pending`、`approval_pending`、`user_input_pending`、`prepared`、`running`、`succeeded`、`cancelled`、`timed_out`、`failed`、`outcome_unknown`、`denied`、`interrupted`。

`outcome` 使用 `kind` 和 `payload` 表示 CanonicalToolOutcome。

| `kind` | `payload` |
|---|---|
| `Effect` | `effect_id`、`outcome`、`result`（ToolResult 或 `null`） |
| `Effects` | `effects` 按执行顺序排列。每项也用 `kind` 和 `payload`。`Observed` 同 `Effect`，`NotExecuted` 含 `effect_id` 和 `reason`（`InterruptedBeforeStart` 或 `PriorEffectDidNotApply`） |
| `NotExecuted` | `reason` 为 `AuthorizationDenied`、`ApprovalDenied`、`InterruptedBeforeStart` 或 `{"ProposalRejected":{"message":"..."}}` |

ToolResult 的正文、来源和附件引用分开保存。

| 字段 | 形状 |
|---|---|
| `sensitivity` | `Public`、`Workspace` 或 `Sensitive` |
| `injection_boundary` | `ToolOutput` 或 `UntrustedExternal` |
| `content` | `{"kind":"Text","value":"..."}` 或 `{"kind":"Json","value":"JSON 编码字符串"}` |
| `output_references` | 可选数组。每项 `stream`（`stdout`/`stderr`）, `digest`, `stored_bytes`, `head_bytes`, `unavailable_bytes` |
| `image_references` | 可选数组。每项 `digest`, `size_bytes`, `media_type`（PNG/JPEG/WebP 的 MIME） |
| `web_source` | 可选对象，含 `digest`、`size_bytes` 和 `source`。来源含 `url`、`http_status`、`mime`、`retrieved_at_unix_ms`、`representation`（`utf8_text` 或 `html_text`） |
| `mcp_result` | 可选对象，含 `digest`、`size_bytes` 和 `source`。来源含 `server_id`、`tool_name`、`resources`、`egress_destinations`、`representation`（`utf8_text` 或 `structured_json`） |
| `approval_rejection_feedback` | 可选数组。每项 `source_session_id`, `source_turn_id`, `source_attempt_id`, `source_tool_call_id`, `source_approval_id`, `source_intent_digest`, `note` |

空的可选数组省略。`content.value` 最多 64 KiB UTF-8。引用只提供本地记录的元数据。显示或转交内容时保留敏感性和不可信输出标记。

<a id="approval-fields"></a>

### 审批预览与决定

从最新快照的 `turn.pending_approvals` 选择一项，发送 `command.preview_approval`。核对回复的命令 ID、版本、审批 ID、意图摘要及 `tool.tool_call_id`。`tool` 提供上述 ToolView。受管文件操作还可能带有 `managed_preview`，其字段如下。

| 字段 | 含义 |
|---|---|
| `status` | `text`、`move` 或 `unavailable` |
| `workspace_id` | 已准备请求的目标工作区。只有路径摘要时可能省略，不能据此假定目标在主工作区 |
| `operation`、`path` | 操作和相对路径。移动另有同一工作区内的 `destination` |
| `base`、`proposed` | 可选文件元数据，含 `exists`。可选字段为 `digest`、`size_bytes`、`media_type`、`sensitivity`、`permissions` |
| `before_text`、`after_text` | `text` 时给出完整的前后文本 |
| `reason` | `unavailable` 的原因，如 `base_changed`、`sensitive`、`binary`、`too_large` |

- 创建时 `base.exists` 为 `false`，删除时可省略 `proposed`。结合 `operation` 判断，空字符串也可能是空文件。移动不覆盖目标，预览列出两端路径和元数据。
- 完整回复超过行上限时，程序会去掉预览正文，改报 `unavailable` 和 `too_large`。仍超限时返回 `interface.query_reply_too_large`。无法核对内容或目标时保持待决或拒绝。
- 其他工具按 `resources`、`egress_destinations` 和 `effects` 展示。内置 `process.run` 和 `verification.run` 的实际权限看 `resources` 中的 `process_scope:filesystem=…:network=…`，省略时为 `workspace` 和 `denied`。主机网络权限没有逐站点清单，不能用空目的地列表推断禁网。

`command.approval` 的 `payload.decision` 只接受 `AllowOnce` 或 `Deny`。历史事件中的 `StandingGrant` 不能作为 Headless 决定提交。仅拒绝时可带 `rejection_note`，要求非空白、最多 64 KiB UTF-8，随决定保存。答复前重新核对主会话、Turn、版本、审批 ID 和意图摘要。编码子任务的审批转发需要 CLI/TUI 的桥接通道。

<a id="本地-authority"></a>

#### 本地审批

用 `--local-approvals` 启动时省略 `response_token`，带令牌会返回 `interface.approval_authority_mismatch`。用户关闭选择器可以保留审批。批准后继续观察工具结算，核对文件实际变化。

<a id="state-reference"></a>

### 状态、重连和恢复

<a id="重连与幂等边界"></a>

owner 按序发送完整事件或引用，每批最多 64 条、1 MiB，全部送出后再发快照。编码、写入或刷新失败会中断交付。重连时从客户端保存的已读位置补读。`command_id` 用于关联请求和回复，不能保证重发只执行一次。重发前先核对原命令的结果。

#### 错误与可执行恢复

`problem` 的 `payload.cause_class` 可为 `malformed_input`、`conflict`、`authorization` 或 `recovery`。程序按 `code` 分支，向用户展示 `message` 和 `remediation`。这里没有独立的 `command_id` 字段。建议串行发请求，保留尚未确认的输入。

启动时若收到 `cause_class` 为 `recovery` 的 `mcp.server_unavailable` 或 `lsp.server_unavailable`，显示服务告警，继续等待原观察的 ACK 和快照。内置工具和其余就绪服务仍可用。可在交还会话后用 CLI/TUI 的 `/mcp` 或 `/lsp` 查看加载诊断。

| 代码族 | 处理 |
|---|---|
| `interface.invalid_json`, `invalid_envelope`, `message_too_large`, `unsupported_protocol`, `unknown_required_kind` | 检查整行 JSON、字段、协议版本和字节数 |
| `interface.revision_conflict`, `cursor_stale`, `cursor_ahead`, `session_mismatch`, `turn_mismatch` | 核对写入进程与会话，重新观察，使用匹配的版本和游标 |
| `interface.approval_binding_missing`, `approval_binding_mismatch`, `approval_authority_mismatch`, `approval_expired`, `approval_not_pending`, `unsupported_approval_decision` | 重新预览当前操作，核对审批通道和决定 |
| `interface.item_not_found`, `item_unavailable`, `invalid_item_read_limit`, `invalid_item_read_offset`, `managed_preview_failed`, `query_reply_too_large` | 核对原轮次和条目，提案被拒时读取结果事件。按错误提示刷新快照、修正分页或显示不可预览的原因 |
| `interface.user_interaction_not_pending` | 重新观察，按当前问题的工具调用 ID 和摘要提交回答 |
| `interface.recovery_required` | 先用 `inspect` 或 `export` 检查记录，再核实文件、进程或远端效果 |

表内同一行省略了重复的 `interface.` 前缀。原错误消息无法在行上限内编码时，程序改报 `interface.problem_encoding_failed`。对其他运行时和扩展错误也应保留原代码与处理建议。

<a id="compatibility"></a>

### 维护协议兼容性

外层协议、启动披露、持久事件和 ProductView 分别版本化。先核对协议、会话和消息类型，再处理正文。遇到不支持的主版本、未知的 `command.*`、未知必需消息、未知持久事件或缺少必需字段时，停止当前连接的消费并报告原因。只有未知且明确标为 `required: false`、没有事件序号的非命令通知可以跳过。披露版本 4 和 5 按各自字段表检查，版本 4 不允许 `provider.service_tier`。持久事件的次版本增加时，只有已知结构和字段仍匹配时才能继续。

#### 检查公开事件是否完整

Headless 在 `event.durable`、`event.durable_reference` 和 `snapshot` 外层输出 `previous_event_sequence`。它是当前帧之前最近一条公开事件的序号，没有公开事件时为 0。快照中的值包括截至该快照的最后一个公开事件。此字段仅用于输出，不要随输入命令发送。

- 内部记录也占用序号。例如先收到事件 3，再收到上一条指向 3 的事件 7，可以正常消费。
- 若客户端只保存到 2，收到上一条指向 3 的事件 7，就缺少事件 3。此时保留位置 2，停止处理当前连接的后续消息。新事件、引用和快照指向的前序号都必须与已保存的位置一致。若指向更早的序号或快照的 cursor 已落后于已消费的事件，也要停止。
- 事件或引用成功处理并保存后才能推进消费位置。重复事件按序号去重。ACK、查询响应、可选通知和快照都不推进消费位置。

旧版 v1 没有这个字段，仅凭序号跳跃无法判定丢帧。会严格拒绝新增输出字段的客户端应先升级解码器，再连接新版程序。首次收到这个字段后，将已启用检查的标记与消费位置一起保存。后续公开事件、引用和快照都必须带该字段，重连后继续校验。

Rust 的 `DurableEventEnvelope` 解码要求版本完全匹配。[VS Code 控制器](../editors/vscode/src/owner.js)按主版本和已知事件字段校验。对应的协议类型见 [interface.rs](../src/interface.rs) 和[持久事件定义](../crates/codepursuit-protocol/src/lib.rs)。
