# 数据格式、备份与恢复

**换版本前，用原程序[备份会话](#backup)，另存项目、Git 状态和隔离编码工作区。** 当前开发版不会自动迁移旧数据。备份保留原格式，恢复只写入新目录。

如果新程序读不出旧会话，先保留原件并核对下方版本。原程序无法运行时，先[停机保全整组数据](#无法运行原版本时的应急保全)。已有完整备份时，可直接[恢复到新目录](#restore)。

以下命令中的路径和 ID 请换成实际值，含空格的路径加引号。并存多个版本时，用程序的绝对路径替代 `codepursuit`。

<a id="formats"></a>
## 当前数据与协议版本

开发版 `0.0.0` 的程序、存储和接口分别标记版本。模型私有续作数据随会话编码保存，没有独立的协议版本。

| 数据或协议 | 版本 | 用途 |
|---|---:|---|
| Product config | 2 | 模型服务、工作区、扩展和本机运行选项 |
| SQLite database | 35 | 会话、事件、恢复记录、草稿、输入提交身份与编辑副本、本地材料、队列、工作区绑定、目标和子任务 |
| Durable Event | 1.7 | 持久事件的外层字段与内容 |
| Headless JSONL | `skein.interface.v1` | 本机命令、事件和快照 |
| Invocation disclosure | 5 | 调用前的模型服务、权限、工作区、沙箱和出站信息，含适用的 Responses 请求服务层 |
| ProductView | 2 | 各客户端共享的运行视图 |
| Session export | 2 | 按类别过滤的私人阅读记录 |
| Session diagnostic | 2 | 只含固定状态、分类和计数的排障报告 |
| MCP | 2026-07-28 | 当前协商版本，也识别 2025-11-25 |
| LSP | 3.17 | 只读语言服务 |
| Hook invocation | 1 | 编辑后检查的调用描述 |

<a id="readers"></a>
## 打开数据时如何检查兼容

运行 `codepursuit --version`，核对来源和最后一行。多个开发快照可能都显示 `0.0.0`。

```text
SQLite 35 · Durable Event 1.7 · Product config 2
```

- `Source archive` 后的完整提交号应与包内 `PROVENANCE.json` 的 `source.revision` 一致。
- `Source checkout base` 只标明本地构建的基础提交，可能另有未提交修改。显示 `Source unknown` 或只打印版本号时，按安装记录找回原程序和配置。

配置、数据库和事件格式都要精确匹配，程序还会检查数据库结构和记录之间的引用。旧开发格式和未知的未来版本都会被拒绝。

| 提示 | 如何判断 |
|---|---|
| `unsupported SQLite schema 34. This build requires 35` | 现有数据库为 34，当前程序要求 35 |
| `unsupported Durable Event schema` | 数据库中记录的事件版本与程序要求不符 |
| `unsupported product config schema_version` | 配置版本不符。当前程序要求 2，可在配置文件中查看 `schema_version` |

找到创建数据的程序或对应提交的源码，用兼容程序列出会话、备份并试恢复。不要改版本号、删表、给字段改名或混用不同时间的数据库和预写日志（WAL）。要试用新程序，另建配置和数据目录。

### 哪些记录会影响恢复结果

| 引入记录的 SQLite 版本 | 恢复后保留的内容 |
|---|---|
| 35 | 记录创建目标时会话最后提交的版本。暂停、重开和恢复后，完成报告仍核对同一目标期间的检查。替换目标后重新起算 |
| 34 | 编码任务结果未知时，单独保存用户核对后允许父会话继续的时间。子任务结果和隔离目录仍保留原状态 |
| 33 | 保存会话名称 |
| 32 | 固定图片保存原图和结果的内容引用、尺寸与版本化变换参数。草稿、恢复副本、队列和历史可分别持有引用 |

主库保存子任务的授权和历次结果，研究回答正文在子库中。同一研究子会话可保留多次调用，父任务按会话和模型请求读取对应回答。任务仍在运行、已请求停止或结果未知时，其他任务不能占用该子会话。

后台编码任务保留父子身份、确认范围和结算结果。隔离工作区保留原提交、创建方式、准备阶段和归属记录。同一父会话最多同时接纳两个不同的后台编码子任务，结果未知或目录归属待核时仍受限制。删除会话后，`pending_session_delete` 中的 `coding_roots_json` 会保留待清理目录的身份、所属数据组和保留原因。

<a id="backup"></a>
## 创建一致备份

1. 关闭使用这组数据的实例。确认配置中的 `database_path` 指向原库。配置使用相对路径时，请从原启动目录运行。
2. 选择尚不存在的输出目录，放在主项目、关联工作区和只读参考目录外，与配置、数据库、内容目录、子库和隔离工作区分开。
3. 用兼容程序列出会话，确认要保存的会话在列表中，再执行备份。

```bash
codepursuit sessions list --config /absolute/path/config.json
codepursuit backup --config /absolute/path/config.json --output /absolute/path/new-backup
```

成功时显示 `backup complete` 和数据库、会话、引用对象及待处理修改的数量。核对统计和警告，保存整个目录，包括 `source-config.json` 和 `data/`。

**备份中的 `source-config.json` 指向原数据。** 要打开恢复副本，请使用恢复目录中新生成的 `config.json`。

程序锁定主库和所需子库，核对审查、研究和编码子库的归属及授权，复制内容存储（CAS）并校验历史引用。SQLite 备份已纳入 WAL 中的提交，无需另加原库的 WAL 或 SHM 文件。

| 原生备份保存 | 另行保存 |
|---|---|
| 主库、子库、配置快照、模型私有续作数据、恢复和待清理记录 | 主项目、关联项目、隔离编码工作区、Git 历史和暂存区、未跟踪文件 |
| 草稿、恢复副本、队列、已捕获附件、固定图片原图和结果、已保存的本地材料原文 | 尚未捕获的文件内容，如只在草稿中选中的普通文件 |
| CAS 中的长工具输出、MCP 全文、已抓取的网页正文与受管修改备份 | 其他配置、个人规则和 Skills、参考目录、工具链、环境凭据与外部 MCP OAuth 存储 |

HTTPS 模型配置只保存凭据变量名，恢复后需要重新提供变量值。Custom 的回环 IP HTTP 连接不配置凭据。CodePursuit 不加密 SQLite 和备份。请存放在个人目录，需要加密时使用加密文件系统或卷。

### 备份成功但有警告

同一主库可以有多份启动配置，一次备份只带入指定的那份。即使用 `--json`，警告仍写到标准错误。

- `history only` 列出的会话已保留历史，但无法用本次配置在项目副本上继续。例如 `different instruction_policy` 表示指令策略不匹配。若只读参考目录仍保留原身份，用各会话的匹配配置分别备份到新目录。同一连接上仅改变默认模型无需另做备份。
- `Could not verify settings for --project-copy` 表示尚未确认能否在项目副本上继续。先检查参考目录是否能访问、有无重叠，再按提示检查配置，实际试恢复后再处置原件。

若原库已离线，但还留着匹配配置，先按下节默认方式恢复。在备份目录外复制旧配置，只把副本的 `database_path` 改为恢复后 `config.json` 中的值。用配置副本另做备份，确认目标会话不再列为 `history only`，再绑定项目副本。保留原备份不变。

<a id="restore"></a>
## 恢复并继续会话

要查看历史或在原项目继续工作，用下面的默认恢复命令。要在另一份项目上继续工作，使用下方的 `--project-copy` 命令。两种方式都需要新目录，放在主项目、关联工作区和只读参考目录外，与备份、原数据库及其伴随目录分开。

```bash
codepursuit restore --from /absolute/path/new-backup --output /absolute/path/new-restored-data
```

命令成功并显示 `restore complete` 后，检查新目录的 `config.json`。默认恢复只改变数据位置，保留原工作区绑定，不自动启动会话。列出会话，用列表中的 ID 核对最后一轮和已保存结果。确认前保留原数据和完整备份。

```bash
codepursuit sessions list --config /absolute/path/new-restored-data/config.json
codepursuit inspect --config /absolute/path/new-restored-data/config.json SESSION_ID
```

**原项目仍可用时**，准备凭据环境、工具链、草稿引用的源文件和所需 MCP 登录，再恢复交互。原库与恢复库各自加锁，指向同一项目时只选一份继续工作。

```bash
codepursuit resume --config /absolute/path/new-restored-data/config.json SESSION_ID
```

Linux 工作区根身份包括设备号、inode、权限模式和 UID，运行时还会核对挂载身份。受管修改另查文件版本。项目复制或移动后，即使路径相同，也可能无法用原绑定续作。原项目不可用时仍可先查看或导出历史。

### 使用独立的项目副本

**`--project-copy` 和 `--linked-copy` 只能重新绑定可写工作区。** 只读参考目录须在原路径可访问，且目录身份与源会话记录一致。即使路径和内容相同，新建的副本也无法替代原目录。若无法保留原身份，按上文默认恢复，用 `inspect` 查看或用 `export` 导出历史，再用适合新环境的配置另建会话。

先自行准备项目副本，核对分支、暂存区和工作文件。仅给原目录改名不能建立副本。副本及子目录应可读，与原项目、隔离编码目录、备份、数据目录、只读参考目录和其他工作区互不包含。

选择配置匹配且状态稳定的源会话 `SOURCE_ID`。如果仍在执行、处于 `RecoveryRequired` 或有未结算的受管修改，先用默认恢复核对状态。用未占用的 ID 创建分支。**仅当原配置有关联可写工作区时**，在恢复命令中加上 `--linked-copy /absolute/path/linked-copy`，指定另行准备的关联副本。

```bash
codepursuit restore --from /absolute/path/new-backup --output /absolute/path/copy-data \
  --project-copy /absolute/path/project-copy --session SOURCE_ID --as new-session
```

成功后，生成的配置默认选中新分支 `new-session`。它继承对话历史，绑定项目副本。原工作区绑定、草稿、待发输入和编码工作区的授权都留在原会话。隔离编码目录仍归原数据组所有，恢复副本可以查历史，不能接管或删除原目录。核对新配置后再继续。

```bash
codepursuit resume --config /absolute/path/copy-data/config.json new-session
```

<a id="interrupted"></a>
### 备份或恢复中断

先确认进程已退出，保留原件。若提示缺少内容或子库归属不符，先保全整组数据，核对父会话、子库、授权与 CAS 的来源。不要从其他项目补入同名文件。

| 目标目录 | 下一步 |
|---|---|
| 尚未出现 | 解决空间不足、数据库占用或权限问题后重试。同级隐藏目录 `.目标名.codepursuit-*.tmp` 可能只写了一部分，请勿改名使用 |
| 已出现，但命令未确认成功 | 保留该目录。备份可试恢复到另一个新目录。恢复结果可用原程序列出会话，核对附件和最后一轮。仍无法确认时，用完整输入另选新目录重做 |

例如，`was published, but durability is not confirmed` 表示目标目录已生成，但未能确认父目录已同步到磁盘。恢复后继续任务前，先核对文件和远端操作，避免重复执行。

<a id="export-delete"></a>
## 分享记录与删除数据

### 给他人排障

```bash
codepursuit export --config /absolute/path/config.json --diagnostic --preview --markdown SESSION_ID
```

确认标题为 `Session diagnostic`。预览写到标准错误，输入 `yes` 并回车才会把同一报告写到标准输出。直接回车取消也会返回 0。

要保存时，只把标准输出重定向到新的私人文件。即使取消，shell 也可能已经创建或清空目标文件。用 `2>&1` 还会把预览写进去。分享前请打开文件检查。

**`--preview` 只能与 `--diagnostic` 一起用。** 两者都省略时，`export` 生成私人阅读记录 `Session export`，其中可能包含代码、附件元数据和凭据。两种导出均可能标为版本 2，都不能导入。

误发时先限制原件和引用的访问，核实其他副本。凭据可能暴露时请撤销或更换。用 `codepursuit feedback --private` 在本机查看模板，核实私密接收人后再报告。

### 读取诊断 JSON

把 `--markdown` 换成 `--json`。报告固定为 `kind: session_diagnostic`、`schema_version: 2`，省略服务端原文和代码。

| 字段 | 含义 |
|---|---|
| `current_turn` | 当前轮状态，无当前轮时为 `idle` |
| `current_turn_attempt` | 当前轮最后一次模型尝试。`number` 从 1 开始，`terminal_code` 为本地终态分类，未记录时为 `null`。当前轮没有模型尝试时整个字段为 `null` |
| `model_attempts`、`tool_calls` | 全会话开始的模型尝试次数和记录的工具提案数。内部回退记录不计作模型尝试，提案数不等于实际执行次数 |
| `codes` | 全会话的固定诊断码，按名称排序、去重 |

请求未发出时记为 `provider.not_dispatched`，响应被本地拒绝时记为 `provider.response_rejected`。旧版诊断 v1 没有 `current_turn_attempt`，无法从汇总码判断当前轮情况。

### 删除会话

关闭占用数据组的实例，先预览目标会话、后代、独占内容、子库和未决记录。要取消，停在预览即可。

```bash
codepursuit sessions delete --config /absolute/path/config.json --preview SESSION_ID
```

决定删除后，把本次 `Scope token` 原样填入命令，沿用相同配置和会话 ID。若仍有未决记录，先查文件、进程和外部服务。只有决定放弃相应恢复记录时才加 `--discard-unresolved`。删除不会撤销已发生的操作。

```bash
codepursuit sessions delete --config /absolute/path/config.json --apply --confirm-scope SCOPE_TOKEN SESSION_ID
```

退出码为 4 时，先看 `Session deletion` 后的状态。

- `blocked` 表示没有提交新的删除。按提示处理阻塞原因，范围已变化时重新预览并核对新的确认值。
- `cleanup_pending` 表示会话删除已提交，部分文件尚待清理。重开和备份恢复都会保留清理进度。处理占用或权限问题后，用下方命令继续清理，无须再给会话 ID。

```bash
codepursuit sessions delete --config /absolute/path/config.json --retry
```

若删除了默认会话，配置中的 ID 不会自动改变。用 `codepursuit resume --config /absolute/path/config.json SESSION_ID` 打开保留的会话，或用 `codepursuit new --config /absolute/path/config.json` 新建。

其他会话仍引用的内容、以前的备份和导出会保留。从旧备份恢复会带回其中的历史。删除无法保证介质上的旧字节全部擦除。

## 无法运行原版本时的应急保全

关闭所有使用这组数据的实例和写入进程。从原配置的 `database_path` 定位数据，相对路径以原启动目录为基准。把同一时点的文件和目录一起复制到项目外的私有目录，保留原件、原始版本号和绝对路径。

以下以 `/data/session.db` 为例。当前伴随目录名在数据库完整文件名后追加后缀。复制实际存在的内容，保留相对位置。

| 位置 | 保全内容 |
|---|---|
| 原配置文件 | 实际使用的配置，可能位于数据库目录之外 |
| `/data/session.db`、`/data/session.db-wal`、`/data/session.db-shm` | 主库及仍存在的 WAL/SHM |
| `/data/session.db.cas/` | 完整 CAS 目录 |
| `/data/session.db.research-data/`、`/data/session.db.coding-data/` | 完整子会话目录，包括各自数据库、WAL/SHM 和 CAS |

另存主项目、关联工作区、Git 状态和未跟踪文件。用过独立编码工作区时，也保存 `/data/session.db.coding-roots/` 和旧版 `/data/session.coding-workspaces/` 中的工作文件及 Git 状态。未合入的修改可能只存在这些目录里。原生备份不复制这些工作文件。

**发现旧版的 `session.research/` 或 `session.coding/` 时，先完整保全。** 不同主库可能共用旧目录，旧版 `backup` 可能把其他项目的历史一起打包。按父会话记录逐一核实子库归属，把每个项目的主库、伴随文件、CAS 和已确认的子库分别复制到独立目录。再用兼容程序和指向该项目数据副本的配置备份。归属不明或新旧目录各有一份历史时，保留全部原件，核实来源后再继续。

只复制主库可能漏掉仍在 WAL 中的提交。少了 CAS，附件、工具结果或受管文件备份可能缺失。应急副本没有原生备份的目录结构，不能直接交给 `codepursuit restore --from`。找到兼容程序后，先检查副本，再按上文创建一致备份。

<a id="published-migration"></a>
## 正式发行后的升级

首次正式发行后，用户数据格式变化时，发行包须提供经过测试的迁移步骤和兼容说明。迁移须原子完成，失败时保留可读取的原状态。不能因缺少迁移而丢弃已发布版本的数据。

升级前阅读目标版本随包的兼容说明，创建一致备份，再执行该版本规定的步骤。保留原程序、来源信息和备份，直到新版本能打开数据、通过检查并继续会话。若不兼容或迁移失败，保留现场，用原版本和完整备份恢复到新目录，避免让不同版本交替写入同一数据组。

### 发行维护者如何准备首发样本

首发前没有已发布的前驱格式。以下演练用同一份程序生成、备份和恢复合成数据，为日后的跨版本迁移留存样本。脚本在对应版本的源码仓库中。

在 Linux 或 WSL 上准备 Python 3.11+、支持故障注入的 `strace` 和可运行 Strong 隔离的 bubblewrap。允许本机回环、Unix 套接字和伪终端。在源码根目录把 `bin` 指向已核对来源的程序，执行一次临时演练。

```bash
bin=/absolute/path/codepursuit
python3 -IB tests/support/release_data.py "$bin"
```

脚本用临时主目录和固定的本机服务创建父会话及研究子会话，提交附件并批准两次操作。MCP 服务收到一次调用后断开，父会话保留 `OutcomeUnknown`。TUI 在另一会话中保存未发草稿。

脚本在恢复写盘时注入 `ENOSPC`，在发布恢复目录前用 `SIGKILL` 中断进程。两次都要保全原件和备份，目标路径仍可用于重新恢复。成功后核对配置、主库、子库、附件原文、审批和未决效果，在 TUI 重开草稿，分别观察恢复副本和原会话。应看到 `Provider requests 3, MCP deliveries 1, replays 0` 和 `Same-format restore passed`。默认退出时清理临时数据。

要留存样本，使用首发程序并指定个人目录下尚不存在的路径。仅保留成功运行生成的完整备份，保持目录结构和权限。随原发行包记录程序来源、格式版本和最后一行的程序与备份联合摘要。每次新建的会话身份不同，核验时使用该次记录的摘要。

```bash
sample=/absolute/path/private/first-release
python3 -IB tests/support/release_data.py "$bin" --keep "$sample"
```

日后将 `sha256` 设为记录的 64 位十六进制摘要。用原程序和对应源码校验程序与样本，再向临时目录重复故障和恢复检查。此时只读取恢复结果，无需原临时项目和回环服务。

```bash
python3 -IB tests/support/release_data.py "$bin" --verify "$sample" --sha256 "$sha256"
```

同版演练只能证明样本可用。每次变更已发布格式前，逐个列出受影响的来源版本、目标版本、迁移前提、事务边界和验证方法。先用原版确认备份可恢复，再在副本上运行真实迁移，覆盖会改变恢复结论的中断点、空间不足、重启和退回。核对内容等价、未决操作没有重放、原版仍能恢复。
