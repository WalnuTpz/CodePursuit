# 开发脚本

在仓库根运行以下命令。Python 脚本需要 Python 3.11 或更新版本。测量 TUI 响应或工具目录前用 `cargo build --locked` 构建程序，已有构建时把 `target/debug/codepursuit` 换成实际路径。

| 目的 | 命令 | 运行范围 |
|---|---|---|
| [完整检查](../tests/README.md#准备与完整检查) | `./scripts/check.sh` | 依赖图、示例、离线判分、Python 和 Node 测试、Rust 格式、Clippy 和测试 |
| 检查依赖方向 | `python3 -B scripts/check_a0.py` | 检查 Core 是否引入具体实现，以及生产包是否引入测试包 |
| 校准任务评分器 | `python3 -B scripts/run_evals.py validate` | 仅在本机判分。[模型任务](../evals/README.md#准备并运行一个模型任务)的 `run`、`run-interrupt` 和 `run-recovery` 会请求配置的服务，可能计费 |
| [两次压缩后查找原文](../evals/README.md#history-repair) | `python3 -B scripts/eval_history_repair.py --help` | 默认使用本机回环。`--summary-only` 是预期失败的对照，`--live` 会发送付费请求 |
| [测量长历史](../tests/README.md#history-performance) | `python3 -B scripts/measure_history.py --help` | 默认编译 release 版库测试程序，也可指定已有测试程序 |
| 检查原生库和内嵌资源的致谢 | `python3 -B scripts/inspect_notices.py` | 按锁文件读取本机缓存的 Cargo 归档 |
| 构建未签名候选包 | `python3 -B scripts/build_release.py --help` | 默认导出 `HEAD` 已提交的源码，写到 `dist/`。可指定 `--revision` 和 `--output-dir` |
| [核对候选包](../docs/distribution/INSTALL.md#在本机对照源码核验) | `python3 -B scripts/verify_release.py --help` | 默认核对当前 `HEAD`。`--rebuild` 会重建两次并执行安装检查，只对受信包运行 |

表中写有 `--help` 的命令只显示用法。`check.sh` 和 `check_a0.py` 不解析这个选项，加上它仍会执行检查。

<a id="response"></a>
## 测量 TUI 响应

在 Linux 或 WSL 上准备 Git，确认 Strong 沙箱、伪终端（PTY）和 IPv4 回环端口可用。保留 Python 断言。先用默认的一对样本检查环境，再为每个场景测 20 对，保存为 JSON Lines。

```bash
python3 -B scripts/measure_response.py target/debug/codepursuit
RESULTS="$(mktemp -d)"
python3 -B scripts/measure_response.py target/debug/codepursuit --pairs 20 > "$RESULTS/response.jsonl"
echo "$RESULTS/response.jsonl"
```

`empty` 是空目录，`project` 和 `large` 分别含 128 和 10,000 个 Python 文件，`slow` 在 128 个文件的项目上增加一个每次发现服务时等待 300 ms 的 MCP 服务。每对样本先用新数据库启动（`cold`），再用新进程打开原会话（`warm`）。两次共用项目，系统文件缓存保留。

脚本在 120 列、32 行的 TUI 中提交任务，打开审批并允许一次离线检查。它用两种遍历方法核对文件数，等正确答案出现后再发一轮请求。在流式响应期间，脚本按 Ctrl+C，检查连接是否断开、中断事件是否保存。`--verbose` 把终端画面写到标准错误。

标准输出首行给出构建指纹和环境，每次启动一行，末行 `summary` 按场景和启动方式分组，使用最近秩法计算 p50、p95，并报告最大值和最慢样本号。每组不足 20 次时 p95 等于最大值。核验失败时保留已输出的样本，先看标准错误。

| 计时起点 | `ms` 中的字段 |
|---|---|
| 启动程序 | `ready` 是界面出现模型名，`input` 是首键回显，`total` 是正确答案可读 |
| 按下回车 | `ack` 是问题进入对话，`readable` 是首段回答可读，`proposal` 是审批提示出现，`action` 是检查脚本开始，`checked` 是交叉核对完成，`answer` 是正确答案可读，`settled` 等到能继续输入 |
| 按 Ctrl+C | `cancel_feedback` 是首次界面反馈，`cancel_eof` 是本机服务端收到 EOF，`cancel_done` 是界面显示已中断。连接断开只能证明本机请求流停止 |

`answer` 可拆为模拟服务处理 `model`、服务端 HTTP 收发 `http`、进程工具报告的 `tool`、模拟审批等待 `user` 和剩余的 `local`。后者包括客户端网络栈、存储、调度和绘制。两次请求的 TCP 平滑往返时间 `rtt_us` 单位是微秒，与 HTTP 收发分开看。

<a id="catalog"></a>
## 测量工具目录与压缩后的请求

测量使用真实 CLI、固定的模型响应和两个本机 MCP 服务，需要 Strong 沙箱、PTY 和 IPv4 回环端口。脚本先在无 MCP 的项目中问一次“介绍这个项目”，再用南、北两仓的同名库存工具做对照。每对样本新建两个会话，分别提供 64 个外部工具和仅供查询的两个目标工具。两组的先后顺序每对交替。

```bash
python3 -B scripts/measure_catalog.py target/debug/codepursuit --pairs 8
python3 -B scripts/measure_catalog.py target/debug/codepursuit --pairs 8 --batch
python3 -B scripts/measure_catalog.py target/debug/codepursuit --batch --idle-seconds 245 --verbose
```

默认分两次回复提出查询，`--batch` 在同一回复中提出两个独立查询。两种模式都先在 CLI 核对服务、工具、资源和参数，再逐次批准，核对服务收到的参数、返回值和历史。脚本分别统计首次查询 `Cold`、同会话再查 `Warm`、手动压缩 `summary` 和压缩后再查 `Post`。最后拒绝一次查询，检查没有派发，继续监听 200 ms。

第三条命令在首个完整目录会话的首次查询之后多等 245 秒。期间模型端或 MCP 服务收到额外请求，或 CLI 提前退出，测量都会失败。`--verbose` 在标准错误显示该会话的审批、压缩和拒绝片段。

输出为 JSON Lines。末尾的 `median` 按外部工具数列出 `Cold`、`Warm` 和 `Post` 三个阶段的中位数。

- `first_bytes` 是首个请求体大小，`total_bytes` 是该阶段所有请求体之和。`tools_bytes` 和 `mcp_bytes` 是首个请求的完整工具数组及单独编码的 MCP 数组大小。
- `wire_prefix` 和 `tools_prefix` 分别比较连续两轮查询的首个请求体和工具数组，记录从头开始相同的字节数。压缩后与压缩前最后一轮查询比较，跳过摘要请求。
- `startup_ms` 从准备临时项目计到首次输入提示，含目录、配置、回环服务、PTY 和 CLI 启动。`first_ms`、`action_ms` 和 `elapsed_ms` 从提交查询计到回环服务收完首个请求、MCP 服务收到首次调用和 CLI 给出结果。后两项含操作审批的时间。
- `north_approval_ns` 和 `north_received_ns` 以提交查询为零点，在同机单调时钟上记录批准命令写入 PTY 和北仓收到调用的时刻。南仓字段以 `south_` 开头。任一服务早于自己的批准时刻收到调用，测量就失败。

`offline_lookup` 在内存中重排已收请求，估算保留内置工具和 64 个限定名称、再精确查找两个定义的开销。第二次查询沿用已加载的定义，压缩后再次查找。`first_tools_bytes` 是首包目录大小，`tools_bytes` 和 `full_tools_bytes` 是该阶段回放和实发的目录总字节。查找次数由脚本设定，模型选择质量、服务端缓存命中和费用需另测。
