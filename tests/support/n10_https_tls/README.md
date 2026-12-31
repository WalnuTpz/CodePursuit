<a id="local-https-response-loss-fixture"></a>
# 验证 MCP 服务收到调用后丢失响应的恢复行为

服务已收到 `tools/call`，客户端却没拿到结果。此时重发可能重复执行操作。这个测试用脚本提供模型回答，通过实际的 ureq/Rustls 传输连接[本机 HTTPS 服务](server.py)，核对重开后的会话状态和服务端收到的请求。

<a id="run-the-recovery-test"></a>
## 运行恢复测试

准备 Python 3、支持 `req -addext` 的 `openssl` 和可用的 IPv4 回环端口。在仓库根运行以下命令。缺少 Python 或 OpenSSL 会使测试失败。

```bash
cargo test --locked --test m6_mcp_contract \
  n10_remote_https_response_loss_is_unknown_and_reopen_does_not_resend \
  -- --exact --nocapture
```

[测试](../../m6_mcp_contract.rs)在 `127.0.0.1` 的临时端口启动服务。服务把每个 JSON-RPC 请求写入日志并同步到磁盘。它先响应 `server/discover` 和 `tools/list`，收到调用 `inspect` 的 `tools/call` 后直接断开连接。

| 阶段 | 测试检查什么 |
|---|---|
| 丢失响应 | 轮次进入 `RecoveryRequired`。工具和操作结果均为 `OutcomeUnknown`，恢复方式为 `ManualRecovery`，没有可用的 MCP 结果 |
| 尝试重新加载 MCP | 未决操作阻止重新加载，服务端没有收到新请求 |
| 重开同一会话 | 保留未决操作和原游标。客户端只重新发现服务、列出工具。累计只有一次 `tools/call` 和一次模型请求 |

测试应显示 `1 passed`。实际使用中，重开后仍需人工核对服务端的操作结果。

同一服务还支持 307 重定向。运行 `cargo test --locked --test m6_mcp_contract b6_mcp_ -- --nocapture` 可另验两个场景。等待审批期间出站许可过期，即使随后批准，操作也应记为 `Failed`，服务端收不到调用。收到重定向后，客户端应保留未知结果，不连接第二个端口，也不重发调用。

<a id="certificates-and-retained-output"></a>
## 证书和结果保存

OpenSSL 每次生成带 `IP:127.0.0.1` SAN 的自签名证书。根包通过开发依赖启用 `codepursuit-extensions` 的 `test-support` 特性，仅为本次端点临时注册 Rustls 测试信任根。

服务在权限为 `0700` 的临时目录中生成私钥，将私钥权限设为 `0600`。加载到 TLS 上下文后，服务先删除该目录，再处理请求。子测试结束后，父测试会清理公钥证书、请求日志、配置、数据库和 XDG 状态，子测试失败时也会清理。

要保留结果，运行前执行 `export CODEPURSUIT_N10_HTTPS_ARTIFACTS="$(mktemp -d)"`。每项测试在该目录写一份 `run-*/result.json`。用完后执行 `unset CODEPURSUIT_N10_HTTPS_ARTIFACTS`，后续测试就会恢复默认行为。

- `status` 为 `passed` 或 `failed` 时，查看 `test`、`exit_code` 和 `receipt`。子进程未写出记录时，`receipt` 为 `null`。响应丢失用例通过时，`receipt` 中的 `tools_call_count` 和 `provider_request_count` 都为 `1`，`initial_cursor` 与 `reopened_cursor` 相同。
- `status` 为 `launch_failed` 时，查看 `error` 中的启动错误。
