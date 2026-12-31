# 构建、运行和验证 CodePursuit

先从源码构建程序，再用一个临时项目检查配置和沙箱。整个过程无需 API 密钥。只有最后的可选模型任务会把项目内容发给模型服务。

## 准备源码与工具链

在 Linux 或 WSL 的 Bash 中操作。准备 Git、C 编译器、链接器和 rustup。WSL 请使用 Linux 文件系统中的目录和工具，例如在 `$HOME` 下开发。

已有源码时直接进入仓库根目录。首次获取源码可以用 HTTPS 克隆。

```bash
git clone https://github.com/WalnuTpz/CodePursuit.git codepursuit
cd codepursuit
```

[项目工具链](../rust-toolchain.toml)固定为 Rust 1.97.1，包含 rustfmt 和 Clippy。在仓库根安装并确认版本。

```bash
rustup toolchain install 1.97.1 --profile minimal --component rustfmt --component clippy
rustc --version
cargo --version
```

运行 Strong 沙箱需要 `/usr/bin/bwrap` 支持 `--disable-userns`、`--ro-bind-fd` 和 `--bind-fd`，主机允许创建命名空间和挂载。下文用 `doctor` 实测。完整测试还需要 Python 3.11+、Node.js 和 OpenSSL。

## 构建并确认当前二进制

以下命令在仓库根的同一个 Bash 终端中执行。Cargo 按 `Cargo.lock` 获取依赖，已缓存全部依赖时可给构建命令加 `--offline`。

```bash
cargo build --locked
CODEPURSUIT_DEV_BIN="$PWD/target/debug/codepursuit"
"$CODEPURSUIT_DEV_BIN" --version
"$CODEPURSUIT_DEV_BIN" --help
```

`--version` 显示包版本、源码标识以及 SQLite、持久事件和配置的版本。`--help` 应列出 `init`、`run` 和 `doctor` 等命令。

如果自定义了构建目录，用 `cargo metadata --format-version 1 --locked --no-deps` 查看 `target_directory`，据此调整 `CODEPURSUIT_DEV_BIN`。指定编译目标时，`debug` 前还有目标三元组目录。

## 使用独立配置完成本地检查

新建一个只含 README 的工作区。把配置文件放在工作区外，避免测试程序把它当成项目文件。

```bash
CODEPURSUIT_DEV_RUN="$(mktemp -d)"
CODEPURSUIT_DEV_CONFIG="$CODEPURSUIT_DEV_RUN/config.json"
mkdir -m 700 "$CODEPURSUIT_DEV_RUN/workspace"
printf '# Development fixture\n\nA workspace for checking CodePursuit changes.\n' \
  > "$CODEPURSUIT_DEV_RUN/workspace/README.md"

"$CODEPURSUIT_DEV_BIN" init --config "$CODEPURSUIT_DEV_CONFIG" \
  --workspace "$CODEPURSUIT_DEV_RUN/workspace" \
  --provider openai --model local-check-only \
  --permission-mode ask --instruction-policy disabled
"$CODEPURSUIT_DEV_BIN" config show --config "$CODEPURSUIT_DEV_CONFIG"
"$CODEPURSUIT_DEV_BIN" provider models --config "$CODEPURSUIT_DEV_CONFIG"
```

`config show` 中的 `workspace_root` 应指向刚建的 `workspace/`。`approval_policy` 为 `ask`，`instruction_policy` 为 `disabled`，不自动加载规则和 Skill 元数据。`provider models` 只读本地配置，列出的 `local-check-only` 是刚写入的占位 ID。服务端是否提供某个模型，需另行向服务查询。

显式指定 `init --config PATH` 时，程序创建 v2 配置，遇到已有文件会拒绝覆盖。`database_path` 是 `PATH` 追加 `.db`。首次创建会话后，配置旁会出现 `config.json.db` 和保存会话内容的 `config.json.db.cas/`，SQLite 还可能生成 `-wal` 和 `-shm` 文件。省略 `--config` 时，程序按工作区在 XDG 目录中分别存放配置和数据，`run` 从当前目录向上查找最近的默认配置。

接下来只在诊断进程中移除 OpenAI 凭据，确认程序能说明缺少什么，并实际运行沙箱检查。

```bash
env -u OPENAI_API_KEY "$CODEPURSUIT_DEV_BIN" doctor --config "$CODEPURSUIT_DEV_CONFIG"
echo "$?"
```

预期退出码为 **4**。`doctor` 按状态、检查项和说明输出三列，可加 `--json` 读取结构化结果。即使退出码符合预期，也要逐项查看有没有其他失败。

| 检查项 | 本次预期结果 |
|---|---|
| `provider.credential` | `FAIL`，缺少 `OPENAI_API_KEY` |
| `session.open` | `WARN`，尚未创建数据库 |
| `provider.capability` | `WARN`，尚未向服务端验证模型能力 |
| `workspace.open` | `PASS`，能打开工作区 |
| `sandbox.strong` | `PASS`，在 Strong 中执行了 `/bin/true`。失败时先检查工作区、bubblewrap 和主机的命名空间与挂载支持 |

## 修改与定向验证

用触发问题的输入写回归测试，先确认它能复现故障。修改实现后重跑测试，重新构建，再从用户遇到问题的入口核对结果。

例如，修改配置解析或保存后，运行下面的测试并读取刚才创建的配置。

```bash
cargo test --locked --test m6_product_config --test m6_config_file --test a3_config_writes
cargo build --locked
"$CODEPURSUIT_DEV_BIN" config show --config "$CODEPURSUIT_DEV_CONFIG"
```

修改初始化逻辑时，加跑 `cargo test --locked --test m6_init_workspace --test m6_binary_contract`，再用新目录复查 `init`。验证恢复时则保留项目和原数据库，重开同一会话。其他改动可[按入口或组件选测](../tests/README.md#risk-based-checks)。

### 需要真实模型任务时

下面的 `run` 会把任务和读取的项目内容发给 OpenAI，可能计费。确认数据范围和预算后，将 `YOUR_MODEL_ID` 换成账号可用的模型 ID。`config set` 会修改临时配置，密钥只在子 Shell 中输入和导出。

```bash
(
  set -e
  "$CODEPURSUIT_DEV_BIN" config set --config "$CODEPURSUIT_DEV_CONFIG" provider.model YOUR_MODEL_ID
  read -rsp 'OpenAI API key ' OPENAI_API_KEY
  printf '\n'
  export OPENAI_API_KEY
  "$CODEPURSUIT_DEV_BIN" doctor --config "$CODEPURSUIT_DEV_CONFIG"
  "$CODEPURSUIT_DEV_BIN" run --config "$CODEPURSUIT_DEV_CONFIG" \
    "读取 README.md，说明这个测试项目的用途，不修改文件。"
)
```

对照 README 核实回答，确认项目文件未改动。要观察 TUI，可将最后的 `run` 命令换成 `"$CODEPURSUIT_DEV_BIN" tui --config "$CODEPURSUIT_DEV_CONFIG"`，在界面中提交任务，按 Ctrl+Q 退出。需要比较多个入口时，可用[同一任务和评分器](../evals/README.md#acceptance)核对各自的交付结果。

## 完整检查与保留结果

在仓库根运行完整检查。依赖已缓存时可设置 `CARGO_NET_OFFLINE=true`。

```bash
./scripts/check.sh
```

脚本遇到失败会停止。核对[执行顺序和跳过项](../tests/README.md#准备与完整检查)，记录源码版本、相关改动、构建命令、程序路径、实际结果和未覆盖范围。完成诊断后，删除本次 `CODEPURSUIT_DEV_RUN` 指向的临时目录。

要测试离线安装，可从当前 Git 提交[构建并核验本地安装包](../tests/README.md#offline-package)。未提交的源码和随包文档改动不会入包。
