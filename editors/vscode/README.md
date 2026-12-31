<a id="use-codepursuit-in-vs-code"></a>

# 在 VS Code 中使用 CodePursuit

运行 **CodePursuit: Ask / Continue** 发送任务、审批工具操作或回答问题。在 **输出 → CodePursuit** 查看进度和结果。断线后，在原项目再运行一次这个命令，先核对已保存的回答。

扩展启动本机 Headless 进程来控制会话，历史保存在本地数据库。要换到终端继续，请先运行 **CodePursuit: Release Owner**，等进程退出。

<a id="prepare-a-session"></a>

## 准备会话

需要 VS Code 1.85 或更高版本、可信的 Linux 工作区和可运行的 [CodePursuit](../../docs/distribution/INSTALL.md)。使用 Remote WSL 时，扩展和程序都在 WSL 中运行，路径和环境变量取自 Linux 扩展宿主。

已有配置可以直接用。`workspace_root` 的真实路径须与打开的项目文件夹一致。扩展从所选项目根目录解析配置中的相对路径。

新建配置时，在目标项目根目录运行以下命令。把 `my-project` 换成项目独用的目录名，把 `YOUR_MODEL_ID` 换成可用的模型 ID。

```bash
config="$HOME/.local/share/codepursuit/my-project/codepursuit-editor.json"
codepursuit init \
  --config "$config" \
  --workspace "$PWD" \
  --provider openai \
  --model YOUR_MODEL_ID \
  --permission-mode ask \
  --access-days 30 &&
codepursuit config set --config "$config" approval_policy interactive
```

`init` 创建配置和目录。首次打开会话时，同一目录下会出现 `codepursuit-editor.json.db`。将整个目录留在仓库外，删除前备份会话数据。换终端后，请重新设置 `config` 变量。

- **审批策略**　示例在首次启动前设置 `interactive`，便于逐次审阅受管编辑。扩展也支持 `ask` 和 `auto` 主会话，这两种策略可能自动执行符合条件的编辑。
- **凭据**　在启动扩展宿主前设置配置指定的环境变量，上例为 `OPENAI_API_KEY`。在已打开的集成终端里设置变量只影响该终端和它的子进程。使用 Remote WSL 时，在 WSL 的启动环境里设置后重启扩展宿主。受支持的 Custom 回环 HTTP 连接免凭据。
- **发送范围**　打开会话可能联系配置的 MCP 服务器。确认发送任务后，会话历史、所选材料和工具读取的项目内容可能发给模型服务并产生费用。

<a id="launch-the-source-extension"></a>

## 启动源码扩展

扩展可直接从源码启动，无需安装 npm 依赖或编译。默认从扩展宿主的 `PATH` 查找 `codepursuit`。要指定程序，在宿主对应的用户或机器设置中填写 Linux 绝对路径。

```json
{
  "codepursuit.executable": "/home/me/.local/bin/codepursuit"
}
```

1. 在 Linux 或 Remote WSL 窗口打开本仓库的 `editors/vscode` 目录，选择 **运行和调试 → Run CodePursuit Extension (Linux/WSL)**。
2. 在新开的扩展开发宿主中打开目标项目，确认可信后信任工作区。若终端或其他编辑器正在控制该数据库，先让原进程退出。
3. 运行 **CodePursuit: Ask / Continue**。多根工作区先按完整路径选择项目，再选配置文件。在准备配置的终端运行 `printf '%s\n' "$config"` 可查看路径。
4. 首次创建时核对会话 ID、工作区、数据库路径和审批策略，再选 **Create Session**。若本应有历史却看到创建提示，请取消并找回原库。已有数据库可选配置中的会话、上次用过的会话，或用 **Enter an existing Session ID…** 输入已有 ID。
5. 在 **输出 → CodePursuit** 核对工作区、审批策略、模型和凭据状态。可用 `codepursuit provider models --config "$config"` 对照服务地址和 `endpoint-` 短标识。服务能否接受请求要等实际调用才能确认。

在可信工作区的可编辑文本里，依次按 **Ctrl+K**、**Ctrl+Alt+P** 可调用 **Ask / Continue**。在终端或只读预览中请用命令面板。要改快捷键，在键盘快捷方式中搜索 `codepursuit.askContinue`。

<a id="send-a-task-with-editor-context"></a>

## 发送选区、文件或诊断

1. 在编辑器里选中一段代码，运行 **Ask / Continue**。会话空闲时选 **Enter a short prompt…**，输入“解释这段代码遇到空输入时会怎样，先不修改文件”。
2. 勾选 **Current selection**。也可以多选 **Active file**、**Choose file(s)…** 和单条诊断。只发指令时，单独选 **No editor context**。
3. 核对确认框中的 **Project**、指令来源、文件路径、行范围、诊断和字节数，选择 **Send to CodePursuit**。扩展不会替你保存编辑器内容。

| 所选材料 | 发给会话的内容 |
|---|---|
| 已保存的整文件 | 文件附件，按原始字节的 SHA-256 摘要核对 |
| 已保存的完整行 | 指定行的附件，摘要包含原有换行符 |
| 半行、未保存的文件或未命名缓冲区中的文字 | 带来源和位置的内联文本快照 |
| 诊断 | 文字、位置、来源和代码。诊断代码的链接留在 VS Code |

**跳到诊断位置。** 选取已保存的文件后，还可勾选这些文件已有的诊断。在确认框选 **Open diagnostic…** 会跳到当前缓冲区的对应位置，保留未保存的文字，这次不发送任务。返回后用 **Ask / Continue** 取回短指令，重新选择上下文。

**使用多行指令。** 先选中文字，再选 **Use the selected editor text as a multiline prompt**。选区带有来源和范围，开头的 `/skill` 或 `/coding-role` 按字面文字处理。

**调用 Skill。** 在短指令中输入 `/skill NAME 任务` 或 `/coding-role NAME 任务`。即使选择 **No editor context**，或只选了对应 `SKILL.md` 的一行，也会发送整份配方。发送前可用 `codepursuit skills show --config "$config" NAME` 核对来源和全文。只想附上几行时，用普通指令并选 **Current selection**。

**修改草稿。** 取消发送或输入被拒后，选 **Edit your short prompt draft…** 修改短指令，再选上下文。短草稿按工作区、数据库文件和会话分开保存在内存中，任务被接纳或宿主关闭后清除。多行指令需重新选择。

发送前扩展会复查缓冲区、诊断和文件版本，包括指向同一文件的其他路径。若内容已变或检查期间出现未保存的编辑，请重新选择并确认。Headless 接纳附件时还会核对摘要。

指令、内联快照、诊断、来源标签和分隔符合计最多 **64 KiB UTF-8**。编码后的整行 JSONL 含换行最多 128 KiB。超限时缩小选区或另附已保存的文件。

附件的源文件最多 4 MiB，每份文本附件或所选行最多 64 KiB。模型和接口支持图片时，可附上 PNG、JPEG 或 WebP，当前上下文中的图片合计最多 8 MiB。扩展不渲染 Notebook 或 PDF 页面。

### 读懂检查结果

在输出面板按 Turn ID 跟踪同一轮。`[delivered]` 表示命令已送达，此时可能还在压缩上一轮。`[accepted]` 表示新一轮已开始。`committed` 表示本轮已提交，检查仍可能失败。

- `[committed answer]` 是已提交的回答。`[unfinished text]` 是保存下来的未完成片段。
- `[committed tool item]` 显示工具结果。提案因参数有误被拒时会看到 `outcome=NotExecuted`。受管编辑获批后，如果适用规则已变或无法确认，编辑不会执行。当前轮的工具详情显示 `state=failed`，重连时补读历史轮的结果事件则显示 `outcome=NotExecuted`。这两种情况下，本轮仍可能有已提交的回答。
- `[verification]` 显示前台 `verification.run` 的结论以及已记录的退出码、沙箱和网络权限。未启动、超时或取消都不能确认通过。修改文件后需重新检查，后续成功不会改写原失败记录。

<a id="work-with-several-projects"></a>

## 切换项目

每个项目准备一份配置。切换编辑器标签页会保留已选项目，发送前请看 **Project**。多根工作区中，文件、选区和诊断须属于所选文件夹。嵌套打开的子目录按独立项目处理，已指定路径的未命名缓冲区按该路径归属。要引用 Git 历史等虚拟文档，可先把内容复制到项目内的普通文件。CodePursuit 的只读预览不能作为指令或附件。

运行 **CodePursuit: Switch Workspace** 选择新目录。若已连接其他项目，核对活动任务后选 **Release and wait**。取消会保留原项目。等进程退出，再用 **Ask / Continue** 选择新配置和会话。原项目的短草稿仍归原会话。

发送、审批或回答期间若增删根目录、更换项目或失去信任，请回到原可信目录重新核对。提交时断线，先在原项目核对保存的轮次，再切换。

<a id="review-a-tool-action-or-answer-a-question"></a>

## 审批工具操作或回答问题

看到 `[approval]` 或 `[question]` 提示等待处理时，再运行 **Ask / Continue**。有多个待审批操作时先选一项。遇到问题时，从选项中选择或在输入框中作答。普通任务运行期间可以等待或中断，扩展不支持插入新指令。

**受管文件编辑。** 创建、替换、打补丁或删除文件时，在只读差异中核对工作区、根目录、路径和增删行。内容敏感、过大或为二进制时，无法预览文本，扩展不会提供 **Allow once**。差异编辑器跟随当前主题，支持高对比度。关闭 **Diff Editor: Render Side By Side** 可改为行内查看。

**移动文件。** 核对工作区、源路径和目标路径。移动无需文本差异，也可以批准移动二进制文件。目标路径必须不存在。

扩展按目标工作区的根目录检查未保存的编辑，移动时检查两端。另一工作区的同名文件不会阻止审批。无法定位或检查目标、预览不完整或目标有未保存的编辑时，请先处理再预览。

**其他工具。** 在只读详情中核对参数、资源、出站目标和效果。扩展会遮盖识别出的敏感值。对内置 `process.run` 和 `verification.run`，查看 **Effective** 列出的实际权限。两种模式下的命令写入都不受管，进程也没有逐站点授权清单。

| 模式 | 允许的访问 |
|---|---|
| Strong | 可写入选定工作区，配置的参考目录和工具链只读，禁止联网 |
| Guarded Host | 以宿主账号的权限访问文件和网络，包括可读凭据。请求任一主机权限都会得到这两项权限 |

**提交决定。** 选 **Allow once** 或 **Deny**。拒绝时可附说明，留空即可省略。只想离线检查时，可拒绝主机命令并要求改用 Strong。按 Esc 会保留待决状态，单独关闭差异窗口也不会决定审批。

提交前扩展会核对轮次、版本、工具调用、审批 ID 和意图摘要，允许编辑前还会复查目标缓冲区。问题或审批已变时，请重新查看。批准后用工具结果和实际文件确认操作是否生效。

<a id="move-between-the-editor-and-terminal"></a>

## 中断任务或交还终端

| 目标 | 操作 | 结果 |
|---|---|---|
| 停止当前轮次 | 运行 **CodePursuit: Interrupt**，等待同一轮的终态 | 请求中断本轮并停止会话中受监督的后台任务。已生效的修改保留，远端结果可能未知 |
| 在终端继续 | 运行 **CodePursuit: Release Owner**，核对活动任务数，选 **Release and wait** | 已接纳的任务可能继续到结算。待审批项和问题留待重连，进程退出时停止仍受监督的后台任务 |

看到 `[released]` 后，在 Linux 终端进入扩展选中的**原项目根目录**，以便相对路径仍指向原库。沿用 `[handoff]` 中的配置路径和会话 ID，将命令开头的 `codepursuit` 换成扩展实际使用的程序路径。下例中的路径和 `SESSION_ID` 都要替换。

```bash
cd /absolute/path/to/project &&
  /home/me/.local/bin/codepursuit resume --config /absolute/path/to/config.json SESSION_ID
```

后台任务历史较长时，面板显示总数和活动任务，交还后还会输出 `codepursuit export` 命令。在原项目用同一程序执行，查看 `background_tasks` 了解详情。导出含会话正文，请按项目数据保管。

<a id="reconnect"></a>

### 断线后核对原任务

1. 记下输出中的 Turn ID 和最后状态，等原进程确认退出。在原项目运行 **Ask / Continue**。扩展会读取已保存的记录，不会重发指令、审批决定或回答。
2. 有待确认的提交或决定时，扩展会打开原数据库和会话。若配置已移动，选 **Locate configuration…** 并指定仍指向原库的配置。扩展核对数据库的实际路径和文件身份，同 ID 的副本不能代替原库。
3. 在 `[reconnected]` 下核对原轮的工具结果和回答。若终端后来又完成了任务，在 `[current]` 下另查最新轮次。遇到游标过期，再运行 **Ask / Continue** 补读。核对完再发新任务。

扩展在工作区状态中保存会话和数据库身份、读取位置、条目索引和待核对轮次，不保存指令正文。看到 `[storage]` 警告时，保持窗口打开并核对会话。同一宿主重连确认任务已开始后，会清除对应短草稿。若仍看到草稿，先查历史再决定是否重发。新连接可能重新显示一次当前轮次的结果。

要查工具未执行的原因，在原项目根目录执行 `codepursuit inspect --config "$config" --json SESSION_ID`。在 `items[].content` 中按 `value.turn_id` 和 `value.tool_call_id` 查找。若同一轮里多次使用相同的调用 ID，再用 `value.attempt_id` 区分模型请求。

- 提案在审批前被拒时，查看 `kind` 为 `tool_rejected` 的条目，原因在 `value.message`。
- 批准后因规则变化或无法确认规则而停止编辑时，查看 `kind` 为 `tool` 的条目，原因在 `value.outcome.payload.reason.ProposalRejected.message`。

若轮次状态为 `recovery_required`，先交还会话，核对已保存的记录和实际文件再继续。

<a id="undo-managed-edits"></a>

## 用检查点回退受管修改

1. **编辑前创建检查点。** 等当前轮次和后台任务结束，用 **Ask / Continue** 核对未读结果。运行 **CodePursuit: Create Checkpoint**，核对项目和会话，选 **Create checkpoint**。扩展会关闭空闲进程，通过 CLI 保存检查点后重连。配置的服务可能重启。从输出复制检查点 ID。
2. **预览范围。** 运行 **CodePursuit: Rewind to Checkpoint**，输入 ID，留空选择最新检查点。选 **Preview rewind** 查看计划。核对工作区根、操作、路径以及子会话将省去的历史。命令写入和外部效果需单独处理。
3. **确认应用。** 有冲突或未保存的编辑时，先解决再预览。取消应用会重新连接原会话。选 **Apply rewind** 后，CLI 会按当前文件复查计划。成功后扩展打开恢复子会话并显示 ID，父会话保留原历史。

回退中断或重连失败时，先按输出的会话 ID [检查文件和恢复进度](../../docs/sessions.md#回退受管修改)。配置、程序或数据库变化后需重新连接和审阅。

<a id="resolve-common-problems"></a>

## 排查连接问题

| 现象 | 怎么处理 |
|---|---|
| 找不到程序或凭据 | 核对 Linux 扩展宿主的 `PATH`、`codepursuit.executable` 和凭据变量，重启宿主 |
| 工作区不匹配 | 用 **Switch Workspace** 选择与配置真实路径一致的项目 |
| 会话不存在或数据库丢失 | 找回原库并选已有 ID。全新配置用 **Create Session**，上次使用的配置若缺少数据库会阻止重连 |
| 写入权已被占用 | 同一数据库只能有一个写入进程。即使会话 ID 不同，也要等原 CLI、TUI 或编辑器进程释放写入权 |
| MCP 或 LSP 不可用 | 在输出查看服务名和原因。内置工具和其他就绪服务仍可用 |
| 审批策略不支持 | 选择 `interactive`、`ask` 或 `auto` 主会话。`external` 需要[外部审批控制器](../../docs/headless.md#使用外部审批-authority) |
| 事件不完整或响应版本不支持 | 等原进程退出，必要时升级扩展，再从最后保存的位置重连并核对原结果 |

<a id="test-and-package-the-extension"></a>

## 测试与本地打包

在 Linux 的 `editors/vscode` 目录用 Node.js 运行离线测试。

```bash
node --test test/*.test.js
```

测试模拟 VS Code API，检查命令激活、上下文、多根目录、审批、重连、进程生命周期、JSONL 和 UTF-8 分页。要检查界面交互，使用扩展开发宿主。

另行安装 `vsce` 后，在本目录运行 `vsce package` 可准备本地安装包。在 Remote WSL 窗口用 **Extensions → … → Install from VSIX…** 选择安装包，确认安装目标为 WSL。

验证安装包时，先关闭扩展开发宿主。在普通 Remote WSL 窗口打开测试项目，运行 **CodePursuit: Ask / Continue**，选择配置和空闲会话。看到 **Choose the prompt source** 时按 Esc 取消，在 **输出 → CodePursuit** 核对工作区和模型。运行 **CodePursuit: Release Owner**，选择 **Release and wait**，确认输出出现 `[released]`。
