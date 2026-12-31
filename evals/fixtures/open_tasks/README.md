# 读仓、只读调查与空仓实现

`check.py` 只准备输入和核对本地记录。它不启动产品。用 Python 3.11 或更新版在仓库根运行。下例中的 DIR 是尚未创建的独立目录，父目录必须存在。

```bash
python3 -B evals/fixtures/open_tasks/check.py prepare investigate_retry "$DIR"
python3 -B evals/fixtures/open_tasks/check.py grade investigate_retry "$DIR"
```

两条命令之间用准备步骤打印的 Session ID、Workspace ID 和工作区路径运行一次新会话，原样提交 `prompt.txt`。只将 `workspace/` 交给产品。将本次 `inspect --json` 的输出留在 `$DIR/inspect.json`。模型调用按[验收约定](../../README.md)单独授权。

- `investigate_retry` 复用跨包项目的故障版本。核对实际与期望时间、调用行、库函数位置。独立检查用回答中的 `delay_divisor` 把另一条响应换算成截止时间。人工检查说明能否让接手人找对改动位置。
- `explain_pricing` 复用定价对照项目。核对退款、免运费阈值两侧及对应源码行。再用 `refund_per_unit_cents`、`shipping_fee_cents` 和 `free_from_cents` 处理后续订单。金额须为整数分，免费时填 0。人工检查客服能否据此解释下一单。
- 上述两项使用 `read_only`，用 `workspace.read` 一次读完每个文件。审批策略可用 `ask`。验收核对本轮记录、回答和准备时的目录及文件元数据。运行期间请保留原目录。留有操作记录或元数据变化的还原写入也会被拒收。
- `empty_calculator` 从空目录开始，使用 `coding` 和 `ask`。再将本轮指定检查对应的 `changes --check-files --json` 输出保存到 `$DIR/comparison.json`。独立目录会复用原计算器测试和判据。人工核对使用入口、异常提示和复验步骤。

退出 0 表示自动检查通过。人工比对 `handoff` 和实际行为，记录[接手观察](../../README.md#判读开放式任务)。自动检查只确认这段文字非空。全自动的固定回环校准见 [run_evals_loopback.py](../../../tests/support/run_evals_loopback.py)，只验证工具与判分。
