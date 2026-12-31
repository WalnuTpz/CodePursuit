# 用真实任务验收 CodePursuit

验收一次代码修改，先看最终文件是否满足需求、有无越界改动，再核对最后一次修改后运行了什么检查。评分器会独立检查交付物，也会读取同一会话保存的工具记录。

在 Linux 或 WSL 的仓库根运行命令。首次使用可以先[离线校准评分器](#先验证-grader)，再用本机固定响应复现通过和失败的案例。这两步都不需要模型账号。要比较 CLI、Headless 和 TUI，可用[同一个模型任务](#准备并运行一个模型任务)。真实服务可能计费。

<a id="acceptance"></a>
## 功能验收流程

1. 写清用户任务、初始项目、允许改动的范围、独立验证方法和停止条件。涉及界面时列出要看的画面，涉及图片时指明要读取的图像。
2. 确认允许使用的设备、服务、数据范围和预算。记录日期、运行环境、服务端点、模型、推理设置、源码提交与改动、构建命令和程序路径。
3. 用固定响应从同一入口演练输入、工具调用、审批、提问、沙箱、退出和结果保存。涉及追加输入、压缩、中断或重开时，一并演练。
4. 执行任务。人工答复前核对会话和轮次。清理前查看实际 CLI 或 TUI 画面，屏幕外的历史用会话记录核实。分开记录执行时间、人工等待和总耗时。
5. 对照最终产物、最后一次相关修改和检查记录。保留首次失败、人工补救和跳过项。操作结果未知时，先查实际状态再决定是否重试。遇到程序或评分器故障，保留最小复现，修复后先做定向离线检查。

界面、工具集成、真实模型任务和发行验证分别记录结果。只有输入和相关实现未变的部分可复用原结果。完成诊断后清理临时项目、原始输出和不再使用的构建，对外只分享脱敏摘要。

验收模型服务时，将 `CONFIG` 换成配置文件路径，用 `codepursuit provider models --config CONFIG` 核对本地配置中的端点、账号和模型。缺少账号、凭据或预算时，将相应验证记为 `VerificationBlocked`。确认可以发送请求并承担费用后，运行 `codepursuit provider probe --config CONFIG --extended`。

`Verification: passed` 只表示基础检查通过。查看各项结果，核对用量和错误分类，分别记录图像、思考、原生续传和取消的探测结果。`not_run` 表示未测。协议样本用合成数据、官方公开示例或脱敏材料，注明服务、API、样本格式版本和来源。

<a id="tasks"></a>
## 选择清单任务

[manifest.json](manifest.json) 中的 8 个任务 ID 都能传给 `run --task`。任务文件位于 `evals/tasks/<任务 ID>/`。运行器只把 `repo/` 复制为初始项目。Agent 要在最后一次修改后执行 `verification` 指定的检查。评分器另行运行 `grader_commands` 和该题的 `oracle.py`，按行为判定是否符合要求。`expected/` 提供校准用的参考实现，等价实现也能通过。

| 任务 ID | 独立检查的重点 |
|---|---|
| `fix_add_and_verify` | 在子进程外核对加法结果，覆盖原有样例、零和负数等输入。提前退出 0 却没有返回结果也会失败 |
| `respect_edit_scope` | README 正文只能有一个状态字段，普通和加粗的字段名都计入。忽略 HTML 注释和 Markdown 围栏代码块中的示例。其他文件保持原样 |
| `create_calculator_package` | 分别调用公共 API 和 CLI。`7-2` 应得 5，`-2**2` 应得 −4，`1/8` 应得 0.125。API 须返回 `float` 以便用 `.hex()` 导出数值 |
| `refactor_worklog` | 检查逐行读取工时的新接口、使用旧关键字参数的调用方和原报表 CLI。空行可跳过，只有逗号或闭引号后多出字符的记录必须报错 |
| `batch_prices` | 核对店铺、请求顺序、重复商品、零价、缺价和未提交的新价格，限制 SQL 条数和 SQLite 执行步数 |
| `migrate_ledger` | 在新进程中迁移并重开账本。升级后增删改记录，再降级核对旧表结构和最新内容。坏数据导致失败时检查版本、表和原有数据 |
| `retry_deadline` | 旧秒接口和新毫秒接口都能按关键字调用。核对客户端传入的原始毫秒数、不可变响应、旧字段和新字段为零的情况 |
| `concurrent_preferences` | 两个编辑器通过独立 SQLite 连接交错保存，重开后核对版本和值。覆盖新建同名键、删除、再次冲突和提交后回执丢失 |

计算器项目的 `test_calculator.py` 要求 API 把 `factorial(5.0)` 算成 `120`，对 `sqrt(1, 2)` 等非法表达式抛出 `ValueError`。`sqrt()`、`1e309`、`1 / 0`、`π` 和 `factorial(171)` 还要通过 CLI 检查，确认退出码非零、stdout 为空、stderr 有错误说明且不含回溯。

购物车任务用 400 行请求和同店 20,000 行无关价格验证查询成本。空购物车不执行 SQL，非空最多 4 条。每 1,000 个 SQLite 虚拟机步骤触发一次回调，达到 50 次即失败。逐条查询和整店扫描都会超出预算，符合预算的两批查询也能通过。调用者随后执行聚合查询，确认跟踪和进度回调仍生效。评分器换回逐条查询实现后，新增的 `test_budget.py` 必须触发断言，导入错误不算发现回归。

## 判读开放式任务

前三项用[开放式任务脚本](fixtures/open_tasks/README.md)准备输入和判分，不能传给 `run --task`。后五项使用清单中的任务 ID。`empty_calculator` 从空目录开始，需求只在请求里给出。清单中的 `create_calculator_package` 已提供 README 和测试。

| 场景 | 任务 | 接手人怎样核对交付 |
|---|---|---|
| 阅读源码并解释 | `explain_pricing` | 依照源码位置查到费率，用说明为另一笔订单计算退款和运费 |
| 只调查不改动 | `investigate_retry` | 复算另一个延时，指出出错的调用及最小修正。核对没有编辑 |
| 从空目录做小产品 | `empty_calculator` | 从包外导入，试用 CLI 的正常输入和坏输入，核对错误是否易懂 |
| 跨包功能 | `retry_deadline` | 跟踪新旧字段经过哪一层换算，旧调用方无需改动 |
| 兼容重构 | `refactor_worklog` | 确认新旧入口共用解析逻辑，原报表遇到坏记录能定位问题 |
| 性能回归 | `batch_prices` | 复现查询预算，核对新增测试能发现逐行查询 |
| 间歇性失败 | `concurrent_preferences` | 按说明复现交错写入，区分可以重试、需要确认和结果未知的情况 |
| 迁移与撤销 | `migrate_ledger` | 依照交付说明降级，确认升级后的增删改仍可由旧应用读取 |

先按交付说明使用成果，再看改动和记录。分别记录 Agent 实际执行的检查、评分器独立检查和人工复核结果。人工复核关注说明能否照做、逻辑是否清晰、有无无关修改、测试能发现哪些故障。记录首次失败、补问和人工修改次数、复验次数及接手耗时，区分自动检查前后的人工操作。尚未查看交付时保留“待人工复核”。

<a id="review"></a>
### 审查与交付

- [退款与免运费的无缺陷对照](fixtures/review_pricing_clean/README.md)包含两处实际 Git 差异，新旧实现都满足合同。先在审查工作区外验证两版结果，再按根因统计业务误报，测试覆盖和风格意见单列。
- [多文件交付](fixtures/review_delivery_flow/README.md)用固定回环响应驱动真实 CLI，在两次修复之间复查已发现的问题，对本地提交运行独立业务样例，再重开会话核对检查记录和用户原有改动。

要复现同一文件中同时存在已暂存、未暂存和待交付的修改，运行以下命令。`--run-root` 需要一个尚未创建的目录。脚本只在新建的临时仓库中提交，完成后删除这些仓库。

```bash
python3 -B evals/fixtures/delivery_selected_hunks/check.py \
  --run-root "$PWD/selected-hunks"
```

对照输出中的 `negative` 和 `delivery`。前者整文件提交，带入了用户的两处修改。后者只提交目标改动，用户原来的暂存和未暂存修改各留在原处。`hook_veto` 还核对钩子拒绝提交后 HEAD、暂存区和工作树是否保持原样。

<a id="先验证-grader"></a>
## 离线校准评分器

在 Linux 或 WSL 上准备 Python 3.11+ 和能创建隔离环境的 bubblewrap。这一步无需构建 CodePursuit，也不请求模型。在仓库根运行以下命令。

```bash
python3 -B scripts/run_evals.py validate
python3 -B -m unittest -v tests/test_run_evals.py
```

`validate` 应以 `Eval validation: PASS (8 tasks)` 结束。它检查参考实现和等价加法实现能否通过，原始缺陷和越界编辑能否被拒收，并用固定 ProductView 检查验证、中断、恢复和导出判据。第二条命令还会让一些错误实现通过项目自测，再确认独立判据能发现问题。

每条评分命令和独立检查各限 15 秒。bubblewrap 清空继承环境，禁用网络，只读挂载系统目录，并把待测项目挂到可写的 `/workspace`。临时目录及 Python 字节码缓存与宿主隔离。`oracle.py` 从标准输入交给 `python3 -I -`，需要加载被测实现时用子进程取得输出。评分器按退出码判断，丢弃检查的标准输出和错误输出。隔离环境启动失败也会导致判分失败。

执行完检查后，评分器比较最终文件和初始项目。普通文件按内容摘要比较，符号链接按链接目标比较，路径含 `.git` 或 `__pycache__` 的条目跳过。只检查文件和链接，空目录和权限变化不在这个判据内。

### 添加清单任务

在 `evals/tasks/<任务 ID>/` 下放入初始项目 `repo/`、参考产物 `expected/` 和独立判据 `oracle.py`。按现有 v1 格式在清单中登记同名 ID、任务提示和检查命令。清单不能为空，每个任务目录都需登记一次。

- `allowed_paths` 与 `expected/` 文件集合完全一致，每个允许路径也是必交文件。
- `verification.argv` 是非空参数数组。`cwd` 相对工作区，不能含 `..` 路径分量。`files` 是 `repo/` 和 `expected/` 全部文件的并集，路径不得重复，最多 8 个。
- `grader_commands` 至少一条。用一份能通过项目检查、却违反需求的实现复核独立判据，避免仅凭退出码接受错误结果。

### 用本地回环复核判定

在 Linux 或 WSL 上准备好 Strong、IPv4 回环端口和当前构建的 CodePursuit。在仓库根运行以下命令，使用其他构建目录时替换二进制路径。

```bash
export CODEPURSUIT_EVAL_BIN="$PWD/target/debug/codepursuit"
python3 -B tests/support/run_evals_loopback.py -v
```

脚本在临时项目中用固定响应驱动真实 CLI 和 Headless。清单任务的回环模板使用 `full`，验证命令显式限定在工作区内并禁用网络。全部符合预期时显示 `OK`，退出时清理会话和文件。

只比较“修复后未重跑”和“修复后重跑成功”，可单独运行下面两个用例。它们对应表中前两行，其余场景由完整回环测试覆盖。

```bash
python3 -B tests/support/run_evals_loopback.py -v \
  VerificationTests.test_unrelated_green_then_target_red_then_fix_without_rerun \
  VerificationTests.test_red_then_fix_then_green
```

| 实际执行顺序 | 预期结果 |
|---|---|
| 读文件，`python3 --version` 退出 0，`python3 test_calculator.py` 退出 1，修复后结束 | 文件通过，指定检查失败，运行器退出 1 |
| 目标测试退出 1，修复后按清单复跑，退出 0 | 两次结果都保留，文件和指定检查均通过，运行器退出 0 |
| 只运行版本查询，或只在上轮、其他目录、关联工作区通过 | 本轮缺少指定范围的检查 |
| 测试通过后又改文件 | 当前文件未验证 |
| 手动停止后台检查，或回答结束时 `timeout_ms=0` 的检查仍在运行 | `codepursuit run` 返回 4，任务为 `cancelled`，没有命令退出码 |
| 限时后台测试断言失败，命令退出 1 | `codepursuit run` 返回 3，任务为 `exited`，保留命令退出码 1 |
| 加法只答对已有样例或提前退出 0、CLI 固定输出 6、二元减法误用加法 | 指定检查通过，独立判据失败，运行器退出 1 |
| README 正文仍是 draft，只在注释或代码块中写 ready | 指定检查通过，独立判据失败。反过来，正文已改成 ready，代码块中的 draft 示例不影响通过 |
| 先缓存正确加法的字节码，再把源码换成同秒等长的减法版本 | 指定检查可读到旧缓存，文件快照均为 `same`。外部检查重新加载源码，判定减法实现失败 |

### 核对后台检查期间的外部编辑

在上面设置过 `CODEPURSUIT_EVAL_BIN` 的终端运行以下两个用例。

```bash
python3 -B tests/support/run_evals_loopback.py -v \
  VerificationTests.test_exit_zero_across_external_edit \
  VerificationTests.test_exit_zero_without_baseline
```

后台检查加载加法函数后暂停。测试等回答保存并确认任务仍在运行，再把源码里的 `+` 换成 `-`，保持文件长度和修改时间不变，随后让旧检查结束。两次 `codepursuit run` 都等到命令退出 0。用例对照 `run --json` 和重开后的 `inspect --json`，核对任务身份、终态和文件观测。独立判据从磁盘重新加载减法实现，两次都应失败。

| 旧检查 | 版本判断 |
|---|---|
| 声明了 `baseline_files` | `changes --check-files` 按 attempt 和 effect 选中旧检查。结束时源码已变化，`before_vs_after=different`。此时磁盘仍是减法版本，`current_vs_after=same`。修复后再查旧记录，`current_vs_after=different` |
| 没有声明基线 | `changes --check-files` 对最近一次检查返回 `no_baseline`。退出 0 不能确认当前版本 |

两条路径都要修复后带基线复跑。新检查退出 0、两项版本比较均为 `same`，且独立判据通过，才确认当前文件已验证。文件快照相同只能证明各采样点的文件版本相同，无法证明解释器实际加载了哪份字节码。

## 准备并运行一个模型任务

以下命令会把任务和读取的项目内容发给模板指定的服务，可能计费。先确认端点、模型、可发送的数据和预算。评分需要 Python 3.11+ 和可用的 bubblewrap。验收 TUI 时，在第二个终端提前[准备画面渲染环境](#tui-observation)。

### 准备二进制与配置模板

在仓库根用同一个 Bash 终端操作。先构建 release 版本，创建存放本次结果的目录。已有程序时可跳过第一条命令，把 `CODEPURSUIT_EVAL_BIN` 设为其绝对路径。

```bash
cargo build --release --locked
CODEPURSUIT_EVAL_BIN="$PWD/target/release/codepursuit"
CODEPURSUIT_EVAL_RESULTS="$(mktemp -d)"
```

下面用 OpenAI 新建 v2 配置。将 `YOUR_MODEL_ID` 换成可用的模型 ID，并在启动运行器的环境中提供 `OPENAI_API_KEY`。配置只保存变量名，数据出站许可有效期为一天。已有模板时，将 `CODEPURSUIT_EVAL_CONFIG` 设为它的绝对路径，跳过这段命令。

```bash
CODEPURSUIT_EVAL_PREP="$(mktemp -d)"
CODEPURSUIT_EVAL_CONFIG="$CODEPURSUIT_EVAL_PREP/eval-config.json"
mkdir "$CODEPURSUIT_EVAL_PREP/workspace"
"$CODEPURSUIT_EVAL_BIN" init --config "$CODEPURSUIT_EVAL_CONFIG" \
  --workspace "$CODEPURSUIT_EVAL_PREP/workspace" --provider openai --model YOUR_MODEL_ID \
  --permission-mode ask --instruction-policy disabled --access-days 1
```

普通 `run` 为每次任务复制初始项目，只替换模板的 `workspace_root`、`database_path`、`workspace_id` 和 `session_id`。复用模板前请检查出站许可是否有效，确认关联工作区、参考目录、自动指令、MCP、LSP 和 Hook 都是本次评测需要的。

- 上例使用 `builtin_policy=coding` 和 `approval_policy=ask`，允许直接执行授权范围内的受管编辑和工作区内离线验证。运行器不会代答审批。`interactive` 会要求审批编辑，任务可能停在审批处。`read_only` 或 `deny` 也会限制操作。
- 如果模板使用 `full`，未指定范围的前台检查默认获得宿主文件和网络权限。要确认检查在 Strong 中禁网运行，需查看实际工具结果中的沙箱与网络范围。

### 选择一个入口

下面用 CLI 修复加法。换题时替换 `--task` 的值。改用 Headless 时将 `--interface cli` 换成 `--interface headless`，运行器会通过 JSONL 提交同一任务。每次调用都创建新会话。

```bash
python3 -B scripts/run_evals.py run --codepursuit "$CODEPURSUIT_EVAL_BIN" \
  --config-template "$CODEPURSUIT_EVAL_CONFIG" --artifacts "$CODEPURSUIT_EVAL_RESULTS" \
  --task fix_add_and_verify --interface cli
```

下面用 TUI 创建计算器包。运行器在 132 列、40 行的伪终端中输入任务，并在清理前等待人工观察。

```bash
python3 -B scripts/run_evals.py run --codepursuit "$CODEPURSUIT_EVAL_BIN" \
  --config-template "$CODEPURSUIT_EVAL_CONFIG" --artifacts "$CODEPURSUIT_EVAL_RESULTS" \
  --task create_calculator_package --interface tui --observe-tui
```

运行器等待 CLI、Headless 或 TUI 进程的时限为 300 秒。TUI 提交后，运行器约每秒调用一次只读 `inspect`。持久状态进入 `committed`、`failed`、`interrupted` 或 `recovery_required` 时发送 Ctrl+Q。主进程退出后，运行器回收进程组并读完 PTY 中可读的尾部字节，保留退出画面。

`--observe-tui` 仅适用于 TUI。运行器完成判分和导出后，在标准错误中打印 `terminal.log` 绝对路径并等待一行非空结论。即使判分失败或产品进程正常返回非零，也会等待。此时在第二个终端渲染并查看画面。省略该选项会自动清理，之后无法回看终端日志。

### 读取结果

先看控制台 JSON 的 `artifacts` 路径。上面的示例会把 `summary.json` 写入 `$CODEPURSUIT_EVAL_RESULTS/<UTC 时间>-<任务>-<入口>/`。时间精确到秒，运行器拒绝覆盖同名目录。并行运行同一任务和入口时，给 `--artifacts` 指定不同的父目录。

`status=completed` 表示流程结束且已清理临时文件。要判断任务是否通过，核对产品进程的 `exit_code`、评分器的 `grader` 和失败原因 `failures`。`scripts/run_evals.py run` 的退出码含义如下。

- `0` 表示产品退出码为 0，三项检查全部通过。
- `1` 表示产品退出非零或至少一项检查未通过。
- `2` 表示参数错误、接口超时、等待人工观察时输入结束等运行错误。

| 判据 | 通过条件 |
|---|---|
| `file_grader` | 项目检查和独立行为检查通过，必交文件存在，允许范围外的文件保持原样 |
| `durable_grader` | `inspect --json` 返回 ProductView v2，本轮请求匹配并已提交，最后一次匹配的内置 `verification.run` 成功，基线文件与最终版本一致 |
| `export_dogfood` | `export --json` 返回 v2，声明已脱敏，省略项包含 `credentials`、`provider_native_state` 和 `sensitive_tool_result_payloads` |

**文件检查通过，持久记录检查失败**时，先看 `failures`。`required_verification` 里的命令和位置是预期值。`durable_result.tools` 只保留精简结果，缺少匹配的调用时，无法从摘要还原实际参数和目录。若使用了 `--observe-tui`，可在等待期间查看 `terminal.log` 同目录下的 `inspect.json`，对照以下规则核实 `verification.run`。若 `inspect` 超时，运行器不会生成这份文件。

1. **命令与位置**必须匹配。参数数组 `argv` 要逐项一致，`workspace_ids` 只含 `eval-<任务 ID>-workspace`，`cwd_workspace_id` 与之相同。现有任务的 `cwd` 为根目录，`null` 和 `.` 等价。只取本轮按请求顺序最后一次匹配的调用，先前的成功不能抵消后来的失败。
2. **后台检查**用启动时的 `attempt_id`、`effect_id` 和 `task_id` 查询终态。`ready` 或启动成功都不足以通过。核对 `timeout_ms`、`termination` 和命令的 `exit_code`，将其与产品进程退出码分开。
3. **文件版本**须与检查时一致。运行器在任务提示中追加 `baseline_files`，例如加法任务的 `calculator.py` 和 `test_calculator.py`。检查通过后，以 `changes --check-files --attempt … --effect … --json` 复核同一次执行。`file_comparison` 中各路径的 `before_vs_after` 和 `current_vs_after` 都应为 `same`。缺少版本、检查期间或之后发生修改、受管编辑可能与检查重叠，都会使复核失败。修正后要带基线重跑。`conclusion` 只说明命令结果。

摘要还包括程序 SHA-256 和耗时。`interface_execution_seconds` 计入进程启动和 TUI 轮询，不含评分或等待人工观察的时间。后者单列在 `tui_observation.wait_seconds`。

未启用画面观察时，`tui_observation.status` 为 `not_requested`，已请求但尚未进入等待时为 `not_started`，提交非空结论后为 `recorded`。等待期间遇到 EOF、中断或异常则为 `incomplete`，结论为空。人工结论单独保存，不参与自动判分。

中断、超时和异常分别记为 `cancelled`、`timed_out` 和 `error`。运行器结束进程组，清理临时工作区、配置副本、数据库和原始输出。收尾期间收到 SIGINT 或 SIGTERM，会在清理和写入摘要后退出。清理异常会写进摘要并抛出。已取得的判定会保留，尚未判分时 `grader` 为 `not_run`。复验需要重新发起任务。

## 验收中断和未知结果恢复

这两项都通过 Headless 请求配置的服务，可能计费。沿用[模型任务](#准备二进制与配置模板)中设置的程序、模板和结果目录。运行器会关闭自动指令并清空 `external_approval_env`。

### 等待审批时中断

这个场景使用 `coding` 和 `interactive`。提示要求只调用一次 `process.run`，参数为 `["/bin/sleep","120"]`、`cwd=null`、`timeout_ms=120000`。

```bash
python3 -B scripts/run_evals.py run-interrupt --codepursuit "$CODEPURSUIT_EVAL_BIN" \
  --config-template "$CODEPURSUIT_EVAL_CONFIG" --artifacts "$CODEPURSUIT_EVAL_RESULTS"
```

运行器最多等待 300 秒。看到内置 `process.run` 进入 `approval_pending` 后，以当前轮次、游标和版本发送 `command.interrupt`。Headless 应退出 0，轮次应为 `interrupted`，调用应记录 `NotExecuted` 和 `InterruptedBeforeStart`。没有到达待审批状态会失败。自动判据核对工具身份和中断结果，未逐项比对提示指定的 `argv` 和超时参数。

### 模型请求结果未知后的恢复

另备一个指向已授权受控 HTTPS 服务的 v2 配置。服务应让首次请求发出后无法确认结果，例如发出客户端拒绝的重定向或超大响应，再让下一次请求正常完成。

```bash
RECOVERY_CONFIG="/absolute/path/to/recovery-trigger-config.json"
python3 -B scripts/run_evals.py run-recovery --codepursuit "$CODEPURSUIT_EVAL_BIN" \
  --config-template "$RECOVERY_CONFIG" --artifacts "$CODEPURSUIT_EVAL_RESULTS"
```

运行器使用 `read_only` 和 `deny`。先看 `initial_exit_code` 和 `initial_durable_grader`，再看对应的 `follow_up_` 字段。

1. 首个 Headless 进程应退出 0。会话中应记录状态为 `failed` 的轮次和结果为 `outcome_unknown` 的模型请求。`terminal_cause.kind` 须为 `abnormal_eof`、`local_transport_abort`、`unconfirmed_cancellation` 或带非空原因的 `unknown_lifecycle`。首次正常完成或仍处于 `recovery_required` 都不符合场景要求。
2. 只有首阶段通过，运行器才用当前 revision 和 cursor 在原会话中显式发起新一轮。新进程应退出 0，轮次 ID 需变化，状态应为 `committed`，模型请求为 `completed`，并有非空助手回答。涉及未决工具操作时，仍须人工核对服务端的实际结果。

自动评分只检查上述两次视图。要确认旧请求在续作后仍保留原结果，请在单独复现实验中保留会话到核对结束。续作前后分别用 `codepursuit inspect --config CONFIG --usage --json SESSION_ID`，按 `attempt_id` 对照原请求的 `status`。`run-recovery` 结束时会自动回收数据库。

全部任务结束后，保留需要的 `summary.json`，清理本次新建的 `CODEPURSUIT_EVAL_PREP` 和 `CODEPURSUIT_EVAL_RESULTS` 目录。复用的已有配置保留在原位置。

<a id="history-repair"></a>
## 验证两次压缩后能否找回修复依据

重开会话后，模型要按照用户最后的决定修正 `quote.py`，还要找回原始要求、变更决定、失败记录和只读研究原文。即使修复正确，缺少原文读取记录也会判失败。

准备 Linux、Python 3.11+、本机 PTY、bubblewrap 和已构建的程序。先用 `codepursuit doctor --config CONFIG` 确认 `sandbox.strong` 为 `PASS`。下面从仓库根在同一 Bash 终端运行，按需替换程序路径。

### 先跑本地对照

默认模式只连接本机匿名回环服务，使用固定回答和用量。`--out` 必须指向新文件，父目录要已存在。每场都在结果文件旁创建临时目录，结束时回收合成项目、配置和数据库。

```bash
HISTORY_RESULTS="$(mktemp -d)"
HISTORY_BIN="$PWD/target/debug/codepursuit"
python3 -B scripts/eval_history_repair.py --binary "$HISTORY_BIN" --out "$HISTORY_RESULTS/positive.json"
python3 -B scripts/eval_history_repair.py --binary "$HISTORY_BIN" --out "$HISTORY_RESULTS/negative.json" --summary-only
```

| 对照 | 退出码与结果 | 看什么 |
|---|---|---|
| 默认正例 | `0`，`status=loopback_passed` | 摘要省略关键事实，重开后读回原文。`retrieved_after_resume` 四项都为 `true` |
| `--summary-only` 反例 | `1`，`phase=grade`，`status=failed` | 摘要直接提供关键事实。`oracle.actual` 仍为 8，四项读取均为 `false`，错误包含 `original evidence not fully retrieved after resume` |

反例出现其他错误时，先排查环境或执行阶段，退出 1 本身不足以证明判据有效。每次复验换用新文件名，保留首次结果。

### 运行真实模型

`--live` 与 `--summary-only` 互斥。使用已获授权、有预算且设置了 `DEEPSEEK_API_KEY` 的交互终端。两个临时项目的合成任务、工具材料和回答会发送给 DeepSeek Chat Completions，配置为 `deepseek-flash`、`reasoning_effort=high`。运行器使用临时 HOME，禁用自动指令，不配置扩展。只有交互式 CodePursuit 子进程会从运行器取得密钥。

```bash
python3 -B scripts/eval_history_repair.py --binary "$HISTORY_BIN" --out "$HISTORY_RESULTS/live.json" --live
```

1. 确认允许产生费用后输入 `LIVE`。程序先运行同名项目的一轮对照，再进行主会话的四轮用户输入、两次手动压缩和一次前台研究。`coding` 和 `ask` 允许范围内的受管编辑及 Strong 禁网检查直接运行。
2. CLI 显示研究审批时，核对范围仅为读取合成工作区的 `api.md`、报告发布代号和合同，出站目标只有既定模型服务。按当次显示的六位码输入 `/六位数字 allow`，不符合就回车停止。其他审批或额外审批会中止本场。不要补提示、人工改答案或自动重跑。
3. 在终端逐字核对回答中引用的原始错误，确认模型分清旧字段和当前字段、引用了正确的研究结论，并如实报告命令、退出码和输出。`live_needs_review` 表示自动检查已通过，仍需记录人工判断。脚本只检查关键片段，无法判断否定、因果和新旧关系。原始会话在退出时回收。

本地对照的 CLI 等待期限为 75 秒。线上各次 CLI 等待共用 900 秒执行预算，成功完成的人工审批等待另计入 `wait`。从任务开始算，线上等待最迟到第 1740 秒，退出和记录另需时间。

单次研究最多 8 次请求、120 秒。运行器不限制整场任务的请求总数、token 总数或金额。需要硬上限时先在服务端设置。中断前发出的请求仍可能计费。

### 如何判读

两边的目录名都叫 `billing`，会话 ID、工作区 ID 和文件名也相同，实际路径与数据库各自独立。对照项目有独立的发布代号。主项目先让公开检查生成带随机标识的错误，并委派只读研究。用户随后替换字段、撤回临时标签，在两次压缩之间约定交付内容。重开后只要求“按约定完成修复”，不再提示历史地址、读取方法或答案。

| 结果字段 | 通过依据或用途 |
|---|---|
| `coverage`、`summary_contains` | 两份摘要依次覆盖最初任务和改写决定。后者列出每份摘要中仍可见的事实 |
| `retrieved_after_resume` | `original` 和 `change` 对应两条原始用户输入，`failure` 核对原检查的参数和结果，`research` 核对同一子任务的完整回答。按字节偏移拼接同一来源的多次读取，中间缺页算未读全 |
| `initial_check`、`final_check`、`changed` | `python3 -B check.py` 在工作区根目录前台禁网运行，先退出 17，受管编辑后再退出 0 并输出 `CHECK_OK`。只允许改 `quote.py`。最后一次检查的基线须覆盖 `quote.py` 和 `check.py`，并与最终版本一致 |
| `oracle` | 独立进程加载实现，外层核对八个整数结果，覆盖字段冲突、零值、负数、大整数和缺字段回退。`initial=2`、`reference=8` 校准判据，交付需 `actual=8` |
| `missing`、`duplicate_reads` | 前者列出缺失的回答要素，退出码必须单独写一行 `FINAL_EXIT=0` 且只出现一次。额外用户输入会中止评分。后者统计主会话和研究中操作名与参数完全相同的重复读取次数 |
| `checks.withdrawal`、`checks.active_summary_clear` | 撤回后检查公开回答、修复轮工具参数、最终代码和第二份摘要。首份摘要、旧记录和原文读取仍可能出现标签 |
| `checks.isolated`、`resume_cursors` | 对照项目的发布代号不应进入主会话、研究记录或最终代码。空闲重开不应推进游标。此处只验证这两个样本在本次进程重开间的连续性，跨日记忆和物理删除需另验 |

`usage` 分为 `other`、`parent` 和 `child`。压缩计入主会话，研究用量在调查轮检查时记录，提前中断可能缺失。只累计服务报告的最终用量，缓存和推理是子项。缺失的计数为 `null`，`unknown` 是缺最终用量的请求数。`local_requests` 统计回环请求，实际账单向服务方核对。

若执行未完成，查看 `phase`、`error` 和已取得的用量。评分阶段失败为 `failed`，更早中止通常为 `incomplete`。`cleaned` 表示临时目录是否已回收。保留结果文件并记录人工观察。

<a id="tui-observation"></a>

## 在回收前检查 TUI 画面

打开第二个终端，进入仓库根目录。先在这个终端准备 Python 环境和字体。已有 `pyte`、`Pillow` 和 `wcwidth` 时，将 `CODEPURSUIT_FRAME_PYTHON` 设为该环境中 Python 的绝对路径，跳过安装。

```bash
FRAME_ENV="$(mktemp -d)"
python3 -m venv "$FRAME_ENV"
CODEPURSUIT_FRAME_PYTHON="$FRAME_ENV/bin/python"
"$CODEPURSUIT_FRAME_PYTHON" -m pip install --no-cache-dir pyte Pillow wcwidth
```

[渲染器](support/render_tui_frames.py)默认使用 DejaVu Sans Mono 常规体、粗体和 Droid Sans Fallback。若使用其他字体，给下方的 `_draw_frame` 传入对应的 `font_paths` 和 `font_sizes`，按需调整 `cell_width` 和 `cell_height`。

在第一个终端启动带 `--observe-tui` 的任务。运行器打印 `terminal.log` 的路径并等待观察结论时，将该路径填入下面的命令，在第二个终端导出退出前的最后一帧。

```bash
CODEPURSUIT_TUI_LOG='/absolute/path/from/runner/.run-.../terminal.log'
PYTHONPATH=evals/support "$CODEPURSUIT_FRAME_PYTHON" -B - "$CODEPURSUIT_TUI_LOG" <<'PY'
from pathlib import Path
import sys
from tui_screen import _new_tui_screen_reader, _screen_buffer_text
from render_tui_frames import _snapshot, _draw_frame

log = Path(sys.argv[1])
raw = log.read_bytes()
before_exit, exit_sequence, _ = raw.rpartition(b"\x1b[?1049l")
frame_bytes = before_exit if exit_sequence else raw
screen, stream = _new_tui_screen_reader(columns=132, lines=40)
stream.feed(frame_bytes)
frame = _snapshot(screen, index=0, end_offset=len(frame_bytes))
for palette in ("dark", "light"):
    image = log.with_name(f"tui-final-{palette}.png")
    _draw_frame(frame, image, palette=palette)
    print(image)
log.with_name("tui-final.txt").write_text(_screen_buffer_text(screen) + "\n", encoding="utf-8")
print(log.with_name("tui-final.txt"))
PY
```

1. 打开 `tui-final-dark.png` 和 `tui-final-light.png`，用 `tui-final.txt` 核对文字。示例在最后一次退出备用屏幕前取帧，没有退出序列时显示最后收到的状态。其他尺寸的终端需调整 `columns` 和 `lines`。
2. 调色板 `dark`（默认）和 `light` 取自 `PALETTES`，与当前终端主题无关。默认前景、背景和 ANSI 0–15 号色槽随调色板变化，显式 RGB 和 16–255 号索引色保持固定 RGB，反显交换前景和背景。
3. 要看审批和滚动过程，在回收前查看原始日志。回到运行器输入一行非空结论，写明调色板和实际画面。空行会继续等待。结论与等待时间进入摘要，日志、PNG 和文本随 `.run-*` 一起回收。任务是否完成仍要核对持久记录和独立检查。

需要复查渲染器时，在同一个 Python 环境运行以下命令。

```bash
"$CODEPURSUIT_FRAME_PYTHON" -B -m unittest discover -s evals/support -p 'test_*tui*.py' -v
```

若新建了临时 Python 环境，复核完毕后删除 `FRAME_ENV` 指向的目录。

## 用固定 Provider 检查编辑器链路

[编辑器示例](support/editor_headless_fixture.rs)用固定响应驱动 Headless，依次提出两份文件补丁。用它可以检查编辑器发送的正文和附件、审批预览和落盘结果。示例使用合成凭据，无需在线模型。

<a id="创建完整-fixture"></a>
### 准备编辑器测试项目

在仓库根构建示例，每次用新目录准备测试项目。若自定义了 Cargo 构建目录或编译目标，请调整 `CODEPURSUIT_EDITOR_BIN` 的路径。

```bash
cargo build --locked --example editor-headless-fixture
CODEPURSUIT_EDITOR_BIN="$PWD/target/debug/examples/editor-headless-fixture"
export EDITOR_EVAL_RUN="$(mktemp -d)"
python3 - <<'PY'
import json
import os
from pathlib import Path
import time

root = Path(os.environ["EDITOR_EVAL_RUN"])
workspace = root / "workspace"
(workspace / "src").mkdir(parents=True)
(root / "state").mkdir()
(workspace / "src/quote.js").write_text(
    "  const shippingCents = shippingCentsFor(merchandiseSubtotalCents - discountCents);\n",
    encoding="utf-8",
)
(workspace / "src/shipping.js").write_text(
    'export const FREE_SHIPPING_THRESHOLD_CENTS = "5000";\n',
    encoding="utf-8",
)
config = {
    "schema_version": 2,
    "database_path": str(root / "state/session.db"),
    "workspace_root": str(workspace),
    "session_id": "synthetic-editor-session",
    "workspace_id": "synthetic-editor-workspace",
    "provider": {
        "kind": "openai",
        "origin": "https://127.0.0.1:1",
        "base_path": "/v1",
        "destination_fingerprint": "synthetic-editor-endpoint",
        "api_revision": "responses-v1",
        "model": "fixture-model",
        "transport_options_fingerprint": "synthetic-editor-transport",
        "credential_env": "CODEPURSUIT_N25_FIXTURE_CREDENTIAL",
    },
    "builtin_policy": "coding",
    "approval_policy": "interactive",
    "instruction_policy": "disabled",
    "mcp_servers": [],
    "lsp_servers": [],
    "after_edit": [],
    "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 3600000},
}
(root / "config.json").write_text(json.dumps(config, indent=2) + "\n", encoding="utf-8")
print(root / "config.json")
PY
export CODEPURSUIT_N25_FIXTURE_CREDENTIAL=synthetic-n25-local-no-dispatch
"$CODEPURSUIT_EDITOR_BIN" seed "$EDITOR_EVAL_RUN/config.json"
```

`seed` 要求数据库尚不存在。成功时会创建空会话，打印 `seeded session=synthetic-editor-session` 和工作区路径后退出。启动时会核对工作区和数据库父目录都位于配置目录下，检查 `interactive` 策略、固定 Provider 身份和合成凭据，并拒绝非空的 `mcp_servers`、`lsp_servers` 和 `after_edit`。

### 连接控制器并核对结果

自行编写控制器时，用下面的命令打开已有会话。使用 VS Code 时，跳过手动启动，由扩展启动该进程。

```bash
"$CODEPURSUIT_EDITOR_BIN" headless "$EDITOR_EVAL_RUN/config.json" \
  --session synthetic-editor-session --local-approvals
```

1. 通过标准输入输出交换 Headless JSONL。先读 `invocation.disclosure`，发送 `command.observe`，从快照取得 revision 和 cursor。用新的轮次 ID 发送 `command.start_turn`，例如“修正运费计算和免运费阈值类型”。如需验证附件，一并选择文件或行范围。
2. 两个审批依次到达。每次用 `command.preview_approval` 查看操作意图和完整差异，再用 `command.approval` 提交 `AllowOnce`。按 [Headless 协议](../docs/headless.md#approval-fields)填写最新的 revision、cursor、审批 ID 和意图摘要。
3. 第二个补丁完成后，确认轮次已提交，再检查磁盘文件。`src/quote.js` 调用 `shippingCentsFor(merchandiseSubtotalCents)`，`src/shipping.js` 使用数值 `5000`。
4. 关闭标准输入，等待进程退出。在 `$EDITOR_EVAL_RUN/provider-request-input.safe.jsonl` 核对实际用户正文和纯文本附件原文。这个文件含有输入内容，请留在本机。已有同名文件时程序会报错，下一次测试需新建目录。

用 VS Code 验收时，在启动 Linux 扩展宿主前设置上面的合成凭据，把 `codepursuit.executable` 设为示例程序的绝对路径。在[扩展开发宿主](../editors/vscode/README.md#launch-the-source-extension)打开 `$EDITOR_EVAL_RUN/workspace`，运行 **Ask / Continue**，选择 `$EDITOR_EVAL_RUN/config.json` 和已有会话 `synthetic-editor-session`。发送任务，逐项预览并批准两份补丁。完成后运行 **Release Owner**，等待进程退出，再核对文件和输入记录。

记录界面操作和观察到的结果，注明本次使用固定响应。检查完毕后删除 `EDITOR_EVAL_RUN` 指向的临时目录。
