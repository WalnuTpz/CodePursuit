# 测试 CodePursuit 的一次修改

在仓库根运行下面的命令。修复缺陷时，先用原始输入写一条回归测试，确认修复前能复现问题。修复后，除了检查输出，还要看保存的状态和实际文件是否符合预期。

普通自动化测试使用固定响应、本机服务和合成凭据，无需 API 密钥。要判断真实模型能否完成用户任务，按[功能验收流程](../evals/README.md#acceptance)单独验证。

<a id="risk-based-checks"></a>
## 为改动选择检查

| 风险 | 常见改动 | 怎样判断覆盖足够 |
|---|---|---|
| R0 | 文档、索引、格式 | 核对链接和示例，按命令帮助、参数解析和配置读写代码确认用法 |
| R1 | 局部实现、普通依赖 | 运行直接覆盖改动的单元或集成测试 |
| R2 | 公共合同、共享状态 | 加测合同、集成、事件回放和相关调用方 |
| R3 | 权限、持久化、不可逆操作 | 验证权限边界、故障点、恢复和实际操作结果，按场景补任务验收 |

修改 Agent 或运行时的核心行为，至少从外部运行一项集成测试或真实任务。例如，修改会话恢复后，重开原数据库，核对用户草稿、已完成的操作和仍待处理的请求。

### 按用户入口选测

用过滤词缩小范围时核对实际执行数。若只看到 `0 tests`，检查测试目标和过滤词是否匹配。

| 修改范围 | 定向命令 |
|---|---|
| 初始化、配置发现与默认会话 | `cargo test --locked --test m6_init_workspace --test a2_default_session --test m6_binary_contract` |
| 配置解析、并发保存与诊断 | `cargo test --locked --test m6_product_config --test m6_config_file --test a3_config_writes --test m6_doctor_toolchains` |
| 模型设置与重开时显示的信息 | `cargo test --locked --test a4_session_options`。只测 OpenAI 服务层级时追加 `responses_service_tier`，Anthropic 速度用 `messages_speed` |
| CLI 分派、附件与运行中输入 | `cargo test --locked --test m6_binary_contract --test m6_cli_contract --test m6_run_invocation` |
| TUI 布局、输入和菜单 | `cargo test --locked --lib tui::`，再用 `cargo test --locked --test m6_tui_contract --test n19_notifications_contract` 验证终端行为 |
| Headless 审批、提问、重开和大结果 | `cargo test --locked --test m6_interface_contract --test m6_headless_jsonl --test m6_headless_turn --test b13_headless_large_results` |
| Headless 客户端、慢读者与快照分页 | `cargo test --locked --test i3_headless_wire --test i2_slow_reader --test i2_snapshot_pages` |
| VS Code 控制器 | `node --test editors/vscode/test/*.test.js` 和 `cargo test --locked --test n25_editor_process` |
| 权限、项目规则和 Skill | `cargo test --locked --test b4_permissions --test g1_rules --test g2_skill_invocation` |
| 长首轮、压缩与输入队列 | `cargo test --locked --test e1_long_first_turn --test k1_queue_compaction` |
| 目标完成与编程子任务恢复 | `cargo test --locked --test e4_goal --test e7_coding_recovery` |
| 只读研究与子任务查看 | `cargo test --locked --lib research` 和 `cargo test --locked --test m6_research_inspection_contract` |
| 导航和关联工作区 | `cargo test --locked --test n14_project_navigation_contract --test n22_linked_workspace_flow --test n22_cli_workspace_contract` |
| 备份、导出、用量和删除 | `cargo test --locked --test n18_backup_contract --test m6_export_contract --test n18_data_usage --test n18_session_delete` |

### 按共享组件选测

| 修改范围 | 定向命令 |
|---|---|
| 上下文、状态归约和协议类型 | `cargo test --locked -p codepursuit-core -p codepursuit-protocol` |
| 工具参数和执行 | `cargo test --locked --lib tools::` 和 `cargo test --locked --test m6_coding_tools` |
| 长行搜索、编辑保真和输出文本 | `cargo test --locked --test f1_long_search --test f2_edit_fidelity --test f5_output_text` |
| 工作区差异、后台验证 | `cargo test --locked --test m6_workspace_changes --test m6_background_verification` |
| Provider 编码、续传和流式响应 | `cargo test --locked -p codepursuit-providers` 和 `cargo test --locked --test m2_provider_runtime_roundtrip` |
| SQLite、内容存储和删除 | `cargo test --locked -p codepursuit-storage` |
| 中断、崩溃与重开 | `cargo test --locked --test m0_effect_failpoints --test m0_replay_matrix --test m1_managed_write_crash_recovery --test m1_sqlite_transaction_crash --test m1_cas_mutation_crash` |
| 检查点、分支与回退 | `cargo test --locked --test m4_checkpoint_rewind`。按需运行 `cargo test --locked -p codepursuit-storage current_fork` 或换用 `request_fork` |
| 文件访问、Strong 与进程 | `cargo test --locked -p codepursuit-platform` |
| MCP | `cargo test --locked --test m6_mcp_contract --test g4_mcp --test g5_service_isolation` 和 `cargo test --locked -p codepursuit-extensions --test mcp_contract` |
| LSP 与 Hook | `cargo test --locked --test m6_lsp_contract --test m6_hooks_contract --test g6_lsp` 和 `cargo test --locked -p codepursuit-extensions --test hooks_lsp_contract` |

### 检查脚本和示例

| 要检查的行为 | 定向命令 |
|---|---|
| 生产依赖方向 | `python3 -B scripts/check_a0.py` |
| `check.sh` 的退出码和跳过报告 | `python3 -B -m unittest discover -s tests -p 'test_check_script.py'` |
| 诊断输出、准备异常和中断回收 | `python3 -B -m unittest discover -s tests -p 'test_diagnostic_retention.py'` |
| 审查示例与 Vim 选区 | `python3 -B examples/test_review_diff.py` 和 `python3 -B examples/vim/test_selection.py -v` |
| 任务评分器 | `python3 -B scripts/run_evals.py validate` 和 `python3 -B -m unittest -v tests/test_run_evals.py`，需要可用的 bubblewrap |

以下三份指南直接参与测试。修改示例、标题或表格后，检查测试能否找到并使用更新后的内容。

| 文档 | 检查如何读取 |
|---|---|
| [Headless 最小控制器](../docs/headless.md#minimal-controller) | `python3 -IB tests/support/documented_controller.py target/debug/codepursuit` 执行锚点下第一个 Python 代码块，核对 `session_id=controller-example`、`revision=0`、`cursor=0` 和 `turn=null`。先构建程序或换成已有路径 |
| [数据格式说明](../docs/distribution/SCHEMA_MIGRATION.md) | `m6_binary_contract` 和离线安装测试从版本表核对 `SQLite database`、`Durable Event` 和 `Product config` |
| [安装指南](../docs/distribution/INSTALL.md) | `release_lifecycle.py` 按首行和后续语句定位四段 Bash，在目标环境执行 |

## 准备与完整检查

在 Linux 或 WSL 上准备 [Rust 1.97.1、rustfmt 和 Clippy](../development/README.md#准备源码与工具链)，以及 Git、Python 3.11+、Node.js、OpenSSL 和 bubblewrap。确认主机允许创建命名空间和挂载，能使用伪终端（PTY）和本机回环端口。依赖已全部缓存时可设置 `CARGO_NET_OFFLINE=true`。

```bash
./scripts/check.sh
```

脚本按以下顺序运行，遇到失败就停止。

1. 检查生产依赖图，运行 Python 审查示例和 Vim 选区测试。
2. 用 `run_evals.py validate` 离线校准评分器，再用 unittest 运行 `tests/test_*.py`。即使没有启用严格模式，校准仍需 bubblewrap。
3. 用 `node --test` 运行 VS Code 客户端测试。缺少 Node.js 时脚本退出 127。
4. 依次运行 `cargo fmt --all -- --check`、`cargo clippy --locked --workspace --all-targets -- -D warnings` 和 `cargo test --locked --workspace --all-targets`。脚本用 `--show-output` 收集 Rust 测试的实际通过项和跳过项。

**怎样读跳过项**

- 缺少工具链根、未配置 Jedi 或缺少 `/etc/alternatives` 时，脚本会先打印 `SKIP` 和对应过滤词。
- 部分 Rust 测试在环境不满足时打印 `SKIP:` 并提前返回，Rust 汇总仍会计为通过。统计覆盖时扣除这些用例，单独运行可加 `-- --nocapture` 查看原因。
- 缺少 Vim 或所需功能时，选区测试会说明原因。Ubuntu 归档签名测试缺少本地 Noble `InRelease`、归档密钥环或 `gpgv` 时会跳过。

### 在本机复现 CI 的必测项

准备含 npm 的 Node.js、含 `rust-analyzer` 和 `rust-src` 的 Rust 工具链，以及能够运行 Strong 的主机。可在仓库根用 `rustup component add rust-analyzer rust-src` 补齐组件。用下面的命令替代上面的普通检查，环境设置仅在子 Shell 内生效。

```bash
(
  set -eu
  export CODEPURSUIT_REQUIRE_STRONG_SANDBOX=1
  CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT="$(rustc --print sysroot)"
  node_binary="$(node -p 'process.execPath')"
  CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT="${node_binary%/bin/node}"
  export CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT
  export CODEPURSUIT_TEST_RUST_ANALYZER_TOOLCHAIN_ROOT="$CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT"
  time ./scripts/check.sh
)
```

只要环境中存在 `CODEPURSUIT_REQUIRE_STRONG_SANDBOX`，脚本就要求三个工具链根均非空。恢复普通模式用 `unset CODEPURSUIT_REQUIRE_STRONG_SANDBOX`。

严格模式核对五项实际通过记录，分别是 Strong 隔离、离线 Cargo 与 npm、后台 Node、rust-analyzer 跨模块查询和悬停提示。任何一项漏跑、忽略或跳过都会失败。重命名这些测试时，同步更新 `scripts/check.sh` 和 `tests/test_check_script.py`。

[CI 工作流](../.github/workflows/ci.yml)使用 Ubuntu 24.04、Python 3.12 和 Node.js 22，关闭 dev 与 test 配置的调试信息，限时 45 分钟。若 Ubuntu 限制非特权用户命名空间，CI 会在临时运行机上从 `apparmor-profiles` 提取并加载 `bwrap-userns-restrict`，保留系统限制。之后以普通用户预检用户、进程和网络命名空间。预检失败时，从日志区分配置提取失败、加载失败和隔离环境创建失败。

<a id="dependency-boundaries"></a>
## 检查依赖方向

改动 crate 依赖后，在仓库根运行 `python3 -B scripts/check_a0.py`。正常会显示 `Repository boundaries: PASS`。如果输出 `codepursuit-core -> codepursuit-protocol -> codec -> rusqlite`，说明新增的编解码器使 Core 间接依赖 SQLite。把数据库操作移回存储层，协议层保留数据合同，再重跑检查。

脚本读取 `cargo metadata --format-version 1 --locked --all-features` 的解析图，按包 ID 跟踪普通依赖和构建依赖，跳过纯开发依赖。它启用工作区全部特性，不按主机平台过滤，所以可能报告本机没有编译的路径。离线运行需要提前缓存这些依赖。

- Core 不能引入根包、具体适配器或项目使用的 HTTP、SQLite 和终端界面库。引入新的实现库时，核对[检查脚本](../scripts/check_a0.py)中的 `CORE_FORBIDDEN`。同一包内的调度分支需要通过行为测试和代码审查判断。
- 各生产包都不能直接或间接引入 `codepursuit-testkit`，开发依赖可以使用它。

修改检查本身时，运行 `python3 -B -m unittest discover -s tests -p 'test_check_a0.py'`。测试在临时目录生成仅含本地路径依赖的 Cargo 工作区，覆盖改名、可选特性、平台条件、构建依赖和同名包的不同版本。

<a id="test-layers"></a>
## 各层测试的对象与判据

| 要确认的问题 | 怎样测试 |
|---|---|
| 计算本身是否正确 | 用单元测试固定状态归约、预算、路径归一化或能力解析的输入，核对确定性输出 |
| 调用方能否正确交换数据 | 用合同测试约束命令、事件、工具参数、Provider 和存储接口。所有正式适配器都要验证必需合同，Supported 和 Preview 能力另验对应断言 |
| 操作与记录是否一致 | 用脚本模拟模型响应，让程序操作真实工作区，核对操作顺序和 SQLite 中的提交记录 |
| 进程中断后能否继续 | 在操作开始、数据库提交或文件发布前后注入故障。重开会话，比较持久事件、状态和实际文件。同一事务中恢复结论相同的位置选代表性用例 |
| 用户能否看清和操作 | 内存终端检查布局和事件处理，真实 PTY 检查键盘、尺寸、焦点、挂起和退出后的终端状态。GUI、读屏和安装行为到对应环境验证 |

## 运行真实 Strong 与工具链测试

先运行 `codepursuit doctor --config CONFIG`，确认 `sandbox.strong` 为 `PASS`。下例在 Strong 中离线运行 Cargo 和 npm，请把 Node 根换成实际安装目录。Rust 根应含 `bin/cargo` 和 `bin/rustc`，Node 根应含 `bin/node` 和 `bin/npm`。

```bash
CODEPURSUIT_REQUIRE_STRONG_SANDBOX=1 \
CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT="$(rustc --print sysroot)" \
CODEPURSUIT_TEST_NODE_TOOLCHAIN_ROOT=/absolute/node-install-root \
cargo test --locked -p codepursuit-platform --test strong_sandbox \
  strong_sandbox_runs_explicit_rust_and_node_toolchains_offline -- --exact --nocapture
```

单独运行这个用例只需上述两个工具链根，严格模式下缺任意一个都会失败。默认 Rust 工程无第三方依赖。要检查缓存依赖，另设 `CODEPURSUIT_TEST_CARGO_REGISTRY` 指向本地 Cargo 的 `registry` 目录，其中需有启用 `derive` 的 `serde` 及其传递依赖的索引和已解包源码。

## 复现典型跨组件行为

### 修改、验证与重开

`m6_headless_turn` 从 Headless 发起审批、创建嵌套文件、应用补丁并运行检查，核对失败后能否继续或重开 SQLite 会话。附件和 Skill 用例会在捕获内容后修改源文件，检查后续读取能否取回原文。`tui::scenario_tests::tui_executes_and_reopens_a_managed_write_scenario` 则从 TUI 核对受管写入和重开后的画面。

`n22_linked_workspace_flow` 在主工作区与关联工作区读写相同的相对路径，检查 Strong 挂载、重开、工作区缺失时的状态保留和离线历史读取。用 `CODEPURSUIT_REQUIRE_STRONG_SANDBOX=1` 要求实际执行隔离检查。

### 输入、通知与终端恢复

`m6_cli_contract` 控制事件到达顺序，检查运行中追加指令、输入排队、附件和输入结束。`m6_tui_contract` 使用 PTY 检查键盘、补全、切换、缩放和终端恢复。`n19_notifications_contract` 检查审批、答问、受管修改、追加和重开时的 BEL、焦点与退出行为。宿主提示音、任务栏和读屏语音需要实际设备。

### 原生续传与容量限制

```bash
cargo test --locked --test m2_provider_runtime_roundtrip \
  gemini_long_decode_owner_replay_capacity_rejection_survives_cli_and_follow_up \
  -- --exact --nocapture
```

测试把两段固定响应经 Gemini 适配器交给 Owner，检查累计容量超限后程序是否在本地拒绝请求，核对各次请求的终态与用量，确认没有执行工具。用 Cargo 构建的 CLI 重开同一数据库，核对 `inspect`、交互式 `/status`、显式新请求的上下文和原记录。此用例不请求在线 Gemini。

### HTTPS 调用收到后丢失响应

在 `m6_mcp_contract` 的[本地 HTTPS 恢复测试](support/n10_https_tls/README.md)中，服务收到 `tools/call` 后断开连接。客户端应记录 `OutcomeUnknown`、要求人工核对并阻止重新加载。重开后会重新发现服务，原调用的接收次数应仍为一次。

`g4_mcp` 在 Linux 上用实际 CLI、Python 3 回环服务和 Strong 沙箱，核对模型看到的工具目录、审批和服务收到的参数。`g5_service_isolation` 检查慢服务是否影响其他服务，以及重开后的 UTF-16 位置。

### 实际语言服务器

`g6_lsp` 在 Linux 上通过真实 CLI、Python 3 回环服务和 Strong 验证推送与拉取诊断、跨文件重命名预览、只读范围、乱序反馈和格式化后的重新查询。它用脚本模拟语言服务器。验证实际安装的服务器时，可分别运行下面两组 `m6_lsp_contract` 用例。

```bash
CODEPURSUIT_TEST_JEDI_BUNDLE=/absolute/path/to/jedilsp \
  cargo test --locked --test m6_lsp_contract installed_jedi -- --nocapture

CODEPURSUIT_REQUIRE_STRONG_SANDBOX=1 \
CODEPURSUIT_TEST_RUST_ANALYZER_TOOLCHAIN_ROOT="$(rustc --print sysroot)" \
  cargo test --locked --test m6_lsp_contract installed_rust_analyzer -- --nocapture
```

- **Jedi** 需要已安装的依赖目录，能从中导入 `jedi_language_server.cli`。测试把目录复制到临时工作区，执行 UTF-16 跨文件查询、编辑后位置查询和重开。未配置时跳过。
- **rust-analyzer** 需要同一工具链的 `rust-analyzer`、`rustc`、`cargo` 和 `rust-src`。测试只读挂载工作区和工具链，禁用网络，使用临时 Cargo target。它核对跨模块定义、Unicode 引用位置和局部变量推断类型。编辑后用旧版本请求 hover 应被拒绝，重新读取后再查应得到新类型。严格模式下缺语言服务根或 Strong 不可用都会失败。指定了根但组件不全也会失败。普通 Rust 工具链根由 `CODEPURSUIT_TEST_RUST_TOOLCHAIN_ROOT` 单独提供。

### 多根项目和编辑器进程

`n25_editor_process` 用操作系统管道驱动 Product 和 Headless，覆盖连续审批、预览、提问、正文分页、输入结束、写入锁和重开。Node 测试检查客户端如何处理协议消息、显示结果和提供操作选项。

`i3_headless_wire` 在 Unix 上需要 Python 3、Node.js 和本机回环端口。它运行 Headless 最小控制器示例，把同一组启动信息和事件交给 VS Code 客户端与 Python 控制器，检查服务断连后拒绝写入的决定是否已保存。

### 在本机交还待审批的会话

在 Linux 或 WSL 的仓库根，准备已构建的 CLI、Python 3、Node.js 和本机回环端口。将路径换成待测程序。

```bash
CODEPURSUIT_BIN="$PWD/target/debug/codepursuit" python3 -IB tests/support/local_handoff.py -v
```

脚本用固定响应模拟模型，无需桌面。应有 5 项通过。

- **输出管道关闭（1 项）**　`run --json` 的结果无法写出时，轮次可能已经提交。Headless 在确认新命令前失去输出端时，会话保持原状。两种进程都返回 3，重试前用 `inspect` 确认实际状态。
- **直接交还（2 项）**　编辑器预览并拒绝合成写入。持锁时仍可读历史，第二个写入者被拒，交还后终端能继续。另一项关闭回环服务并暂时移走项目。项目恢复后仍能拒绝，模型续答失败，重开可见已保存的决定。
- **本机配对（2 项）**　客户端通过临时 Unix 套接字和一次性配对码连接。只读端能预览，只有一个审批端能拒绝。核对撤权、断线后重新配对和回复丢失后的状态。拒绝已保存、模型仍在续答时，双方能查到原决定，重开不会重复拒绝。配对只用于本机测试。

### 在隔离的无头浏览器中接力

用 Playwright 操作两个独立页面，验证只读端和审批端如何接手同一项待审批写入。页面通过测试脚本连接本机 Unix 套接字。浏览器使用临时用户目录，在独立的网络和挂载命名空间中启动，无需桌面或账号。

在 Linux 或 WSL2 上准备已构建的 CLI、Python 3、Node.js、本机回环端口、bubblewrap 和可用的用户命名空间。安装相互兼容的 Playwright Core 与 Chromium Headless Shell。下例中填入实际的包目录和可执行文件路径，脚本会将这两个目录只读挂载到浏览器环境。

```bash
export CODEPURSUIT_BIN="$PWD/target/debug/codepursuit"
export PLAYWRIGHT_CORE=/path/to/node_modules/playwright-core
export CHROMIUM_HEADLESS_SHELL=/path/to/chrome-headless-shell-linux64/chrome-headless-shell
python3 -IB tests/support/browser_handoff.py
```

两组都应只保存一次拒绝，目标文件未创建。需要复核画面时，加上 `--screens 新目录` 保存合成任务截图。

- **回环服务正常**时，最终显示 `committed`。只读端能预览，无权拒绝。审批端被占用时，第二个审批端无法接手。撤权会清空预览，重新配对后才能拒绝。
- **拒绝已保存、回复尚未到达**时再次撤权，页面应提示重新配对核对决定。重连后两端都能查到拒绝，终端接手后能开始新一轮。
- **回环服务离线**时，审批端断开重连后仍能拒绝，模型续答状态为 `failed`。

<a id="evidence"></a>
## 保存可复用的结果

记录本次改动、运行命令、所测版本和实际结果。区分自动化测试、工具集成、真实模型任务、目标主机沙箱和发行验证。保留首次失败、`SKIP`、`UNAVAILABLE` 和未运行项。若整组失败而单跑通过，分别记录两次的环境、等待时间和结果，同等条件下给出总次数和失败次数。

真实服务、实际主机、签名和发布的结果通常无法只靠源码复现。请保留一份可复核的记录，写清提交号和未提交改动、构建命令、程序路径、输入、环境、复现步骤、观察结果和限制。模型任务还需注明端点、模型和设置，核对最终产物和会话记录。

只对外共享脱敏摘要。把复现问题所需的输入缩到最小，保留触发失败的断言。配置、数据库、原始日志和模型请求留在本机，完成诊断后清理临时文件和进程。

以下测试可单独保存精简结果。运行前把对应变量设为结果目录的绝对路径。

| 环境变量 | 目录和文件 |
|---|---|
| `CODEPURSUIT_N25_PROCESS_ARTIFACTS` | 尚未创建的目录，写入 `result.json` |
| `CODEPURSUIT_N19_NOTIFICATION_ARTIFACTS` | 尚未创建的目录，写入 `notifications-on.json` 和 `notifications-off.json` |
| `CODEPURSUIT_N10_HTTPS_ARTIFACTS` | 每项写入独立的 `run-*/result.json`，包含子测试状态和已取得的记录 |

<a id="offline-package"></a>
## 在 Linux 和 WSL 验收同一个离线候选包

在一台构建机上准备好[项目工具链](../development/README.md#准备源码与工具链)、Python 3.11+、tar 和 `Cargo.lock` 对应的本地依赖缓存。从可信源码仓库根目录运行以下命令。构建脚本离线编译当前 `HEAD` 的源码，生成未签名的本地测试包。

```bash
out="$(mktemp -d)" &&
python3 -B scripts/build_release.py --output-dir "$out" &&
python3 -B scripts/verify_release.py "$out"/codepursuit-*.tar.gz
```

核验成功后，记录输出中的 `source revision` 和 `archive sha256`。将同一归档、相邻的同名 `.sha256` 文件和 [release_lifecycle.py](support/release_lifecycle.py) 复制到各目标环境。脚本会执行包内的程序和 `INSTALL.md` 中的 Bash 命令，只用于已确认来源的候选。

目标平台为 `x86_64-unknown-linux-gnu`，在可执行的 Linux 文件系统上用普通用户运行。准备 Python 3.11+、Bash、GNU coreutils、tar、gzip、Git 和 bubblewrap，确认本机回环、伪终端和 Strong 隔离可用。将 `archive` 设为归档路径，`revision` 和 `sha256` 分别设为核实过的 40 位提交号和 64 位归档摘要，使用小写十六进制。输出目录应当尚未创建，父目录要已存在。

```bash
python3 -IB release_lifecycle.py --archive "$archive" --revision "$revision" \
  --sha256 "$sha256" --output "$PWD/offline results"
```

成功时最后显示 `L3 passed`，目录中只保留 `summary.json`。失败时先查摘要中的 `error` 和已完成的步骤。

1. 脚本在路径含空格的空用户目录中安装程序，检查摘要错误、工具缺失和重复安装时的行为。
2. 本机回环服务给出固定工具调用。CLI 在 Strong 中禁网验证合成项目，修复前后检查分别退出 13 和 0。TUI 重开时不发新请求。
3. 脚本移走原数据库和项目，把备份恢复到独立项目副本，移走备份后继续修改。
4. 脚本分别模拟切换前失败、同包重装后丢失执行权限，检查能否恢复原程序、卸载后能否保留用户文件。

两端各保留一份结果，核对程序和归档摘要相同。该脚本无需源码、Rust 工具链、外部网络或模型凭据。源码对应关系、重建、正式签名和已发布版本间的迁移需分别验证。

<a id="history-performance"></a>
## 测量长历史的本地成本

先测整段会话，再单测上下文编译、分支重开、TUI 绘制或 Markdown 高亮来定位耗时。这些手动检查使用固定输入，不请求在线模型。比较版本时保持输入、构建配置和环境一致。先确认结果等价，再比较中位数、范围和异常值。小样本耗时不作为 CI 门限。

在 Linux 上准备固定的 Rust 工具链和 Python 3.11+。在仓库根运行，输出文件名须未使用。

```bash
HISTORY_RESULTS="$(mktemp -d)"
python3 -B scripts/measure_history.py --calls 100 1000 10000 \
  --output "$HISTORY_RESULTS/summary.json"
```

脚本默认编译 release 版库测试程序，为每个规模分别启动准备进程和测量进程。它用固定模型事件触发 `workspace.read`，实际读文件并将会话写入 SQLite。查看 `build` 和 `runs` 中各阶段结果，核对已结算的调用数、历史条数和字节数。

- 默认 `--history-shape fixed-turns` 每轮完成 100 次读取，观察总历史增长。`single-turn` 将所有读取放入一轮，当前轮状态也随之增长。每次固定响应提出 100 次读取，按两项一组派发，测试依次读取。每组结果会标明计时是否包含下一次请求的上下文编译。两种模式都使用未压缩的历史，比较时分开统计。
- 分别看完整生成规则目录、查询会话缓存、编译上下文和重开会话的耗时。每批缓存查询重复 100,000 次，报告单次平均值。查询结果必须与重新生成的目录一致。编译分别测默认字节预算和用于观察历史增长的较大实验预算。
- 首次打开与同进程重复打开都保留系统页缓存。峰值内存包括本阶段装载历史和此前操作的开销。
- `--build-timeout`、`--prepare-timeout` 和 `--measure-timeout` 的默认值依次为 900、900 和 180 秒。`--test-binary` 可指定已有的库测试程序，用 `--build-label` 记录来源。外部构建由调用者回收。
- 脚本退出时写入 JSON，失败、超时或取消也会保存已取得的结果。脚本自动清理临时工作区、数据库及伴随文件、原始日志和自己创建的构建目录。

<a id="context-cost"></a>
### 单测 Core 上下文编译

```bash
CODEPURSUIT_CONTEXT_COMPILE_CALLS=10000 \
CODEPURSUIT_CONTEXT_COMPILE_SCENARIO=summary \
cargo test --locked -p codepursuit-core --release --test context_compile_performance \
  measure_context_compile_performance -- --ignored --exact --nocapture
```

调用数可选 `100`、`1000`、`10000`，默认 `1000`。场景可选 `plain`（默认，无审批反馈）、`feedback`（稀疏拒绝说明）或 `summary`（压缩后保留当前要求、拒绝说明和未决本地命令）。`ContextCompiler.compile` 处理合成历史，每轮 100 个工具调用，同名调用 ID 在不同尝试中复用。

每次输出一行 JSON，包含历史与片段规模、默认预算结果和五次编译耗时。输入构造、内容核对和指纹计算都在计时外。比较片段来源、内容指纹和预算结果时，注意本项不含 Session、存储、Provider 编码和模型耗时。

<a id="ancestry-cost"></a>
### 分开测量 SQLite 和会话重开

```bash
cargo test --locked --release -p codepursuit-storage --lib \
  sqlite::ancestry_tests::measure_ancestry_open -- --ignored --exact --nocapture
```

存储测试通过状态归约和 SQLite 日志提交问答，逐层建立分支，再向祖先追加记录。默认深度为 1 和 8，`CODEPURSUIT_B20_ANCESTRY_SUFFIXES` 默认 `0,4,32` 轮，`CODEPURSUIT_B20_ANCESTRY_REPEATS` 默认 3 次。每行 JSON 给出继承条目数、实际解码的祖先事件和账本行数、UTF-8 字节数及打开耗时。解码计数不含当前会话的本地回放，打开耗时包含结构和全库外键检查。测试自行回收临时数据库。

要看父会话变长是否拖慢分支重开，用下面的测试读取真实文件。`CODEPURSUIT_PERF_RESULT` 须为绝对路径，父目录需已存在。测试会覆盖同名结果，示例每次创建新目录。

```bash
ANCESTRY_RESULTS="$(mktemp -d)"
CODEPURSUIT_PERF_RESULT="$ANCESTRY_RESULTS/ancestry.json" \
CODEPURSUIT_PERF_BUILD_LABEL=release-before \
cargo test --locked --release --lib session::history_performance::ancestry_control \
  -- --ignored --exact --nocapture --test-threads=1
```

深度 1 和 8 的分支继承相同的两次读取。向原父会话追加 1,000 次读取，比较同一批分支追加前后的打开成本。JSON 记录准备时间、存储规模、Journal 与 Session 的首次和五次重复打开，并核对来源、上下文和规则目录。会话打开耗时已包含打开日志的时间。所有打开共用进程和系统缓存。数据库行数表示输入规模，实际解码量看上面的存储测试。正常退出或 panic 时会回收临时目录，外层强制终止后需检查并回收本次专用 `TMPDIR`。

<a id="tui-cost"></a>
### 测量内存终端绘制

```bash
cargo test --locked --release --lib tui::tests::measure_tui_history_cost \
  -- --ignored --exact --nocapture --test-threads=1
```

测试在 132 列、40 行的 TestBackend 中执行实际 TUI 更新、快照发布和绘制。合成 ProductView 每轮 100 个工具调用，无需执行工具或创建数据库。

- 100、1,000、10,000 次调用共用相同尾部内容。各测首次布局，再为 PageUp、PageDown、底部流式更新和离开底部后的更新各取 30 个样本。
- 另用 1,000 次调用的历史接收一段 32 KiB 流式正文，随后重绘同一正文、PageUp 和 PageDown，各取 10 个样本。

标准输出 JSON 列出实际条目、正文与参数及结果的 UTF-8 字节数、准备时间和每帧耗时。Terminal 绘制耗时已包含 Renderer 的时间。正文、样式、行标记、链接命中和阅读锚点在计时外比较，排除页眉历史计数。各规模在同一进程依次运行，首次布局可能包含初始化。本项逐次消费快照，不模拟 16 ms 帧调度。从真实输入到画面的延迟见 [PTY 响应测量](../scripts/README.md#response)。

<a id="markdown-cost"></a>
### 分解 Markdown 排版与高亮

以下用例只测正文处理。总时间已含解析、高亮、换行和其余事件处理与分配。样式、文字和链接区间在计时外核对。比较 debug 版本时去掉 `--release`，涉及 `B20_PROFILE_LABEL` 时同时改为 `debug`。

```bash
cargo test --locked --release --lib \
  tui::render::transcript::markdown::tests::measure_markdown_stage_cost \
  -- --ignored --exact --nocapture --test-threads=1
```

在 132 列渲染约 32 KiB 的中文与 ASCII 混合代码。闭合 Rust 代码块、块后追加文字、未闭合代码块追加和未知语言各测首次与五次重复渲染。计时包含解析器构造和迭代。最后一组固定闭合代码块，连续六轮变更后文和链接标签，交替先测完整高亮或缓存路径，核对调用次数和完整输出。首次高亮单列。

```bash
cargo test --locked --release --lib \
  tui::render::transcript::markdown::tests::measure_markdown_stage_cost_open_block_append \
  -- --ignored --exact --nocapture --test-threads=1
```

从约 32 KiB 的未闭合 Rust 代码块开始，连续追加六次，保留同一份缓存。每步对照完整与增量高亮，记录实际高亮行数、分段耗时和首次填充成本。单独追加换行时，若 Markdown 处理后的正文不变，应为零次高亮。其他追加只重算原尾行与新行，仍需完整解析和按当前宽度重排。

```bash
B20_SCENARIO=ordinary B20_PROFILE_LABEL=release \
cargo test --locked --release --lib \
  tui::render::transcript::markdown::tests::measure_first_code_highlight_cost \
  -- --ignored --exact --nocapture --test-threads=1
```

首帧测试每次进程只选一个输入。`ordinary` 为约 32 KiB 中文与 ASCII 混合的 Rust 代码，`original` 为 64 KiB 长标识符，`comment` 为等字节、等行数的注释对照。后两项以 160 列渲染。首轮包含语法集和主题的延迟初始化，立即报告正文大小、行数与解析、高亮、换行耗时。随后单列同进程完整渲染和一致性核对耗时。

- 默认 `B20_TRACE=off`。定位停顿时用 `stage` 标记高亮起止，`line` 标记每行进入与退出。输出会影响耗时，做对照时关闭。外部超时只能说明该阶段尚未完成。
- `B20_SCENARIO=split_original` 要求关闭跟踪。它先初始化语法集和主题，再对两条长标识符行分别计时语法解析与样式迭代。核对结果和两种状态与完整 `HighlightLines` 调用一致，不测 Markdown 排版。
