# CodePursuit

![CodePursuit 在终端复现两个失败的测试，修改 pricing.py 后重跑同一条命令，两个测试全部通过](docs/assets/discount-fix.png)

CodePursuit 是一款用 Rust 编写的 AI 编程助手。它能在你的项目里实现新功能、修复错误、运行测试，也能在提交前审查代码。你可以在终端或 VS Code 里与它协作，也可以从脚本发起任务。

- **选择模型。** 支持 OpenAI、Anthropic、Gemini、DeepSeek、Z.ai、Kimi 和兼容 Chat Completions 的自建服务。
- **并行处理任务。** 让多个子任务同时排查问题，或让它们在各自的代码副本里尝试不同的实现。
- **核对改动和测试结果。** 输入 `/changes` 查看代码差异，按 `v` 对照修改前后运行的命令和退出状态。
- **继续上次的工作。** 在项目目录运行 `codepursuit resume`，找回本机保存的对话、工具记录和草稿。

## 从源码开始

在 Linux 或 WSL 上准备 Git、C 编译和链接工具、Rust 1.97.1 与 Cargo。运行禁网检查需要 `/usr/bin/bwrap`、`/usr/bin/prlimit` 和可用的 Linux 用户命名空间。如果使用 WSL，请把源码放在 Linux 文件系统中。

在 Bash 中克隆仓库并构建程序。

```bash
git clone https://github.com/WalnuTpz/CodePursuit.git &&
cd CodePursuit &&
cargo build --release --locked &&
export PATH="$PWD/target/release:$PATH" &&
codepursuit --version
```

最后一行会显示版本号和源码提交号。当前终端可以直接运行 `codepursuit`。要在新终端里也能直接使用，见[安装与更新](docs/distribution/INSTALL.md)。

### 连接模型

用 `cd` 进入要处理的项目根目录，运行初始化向导。

```bash
codepursuit init
```

按提示选择服务，填写账号可用的模型 ID。截图使用 `deepseek` 和 `deepseek-flash`。权限和项目规则两处按 Enter，采用默认的 `ask` 并关闭自动加载规则。确认输出中的 `Workspace` 和 `Model`。

使用 DeepSeek 时，在 Bash 中单独执行下一行，粘贴密钥后按 Enter。其他服务请换成[对应的环境变量](docs/distribution/INSTALL.md#credentials)。

```bash
read -rsp 'DeepSeek API key: ' DEEPSEEK_API_KEY && export DEEPSEEK_API_KEY
```

接着检查本机环境。

```bash
printf '\n'
codepursuit doctor
```

`doctor` 在本机检查配置和沙箱。首次运行时，会话库尚未创建，模型能力也未经远端验证，这两项可能显示 `WARN`。如有 `FAIL`，先按提示处理，再启动助手。

### 交给它一个任务

**默认的 `ask` 允许直接读写项目文件。** 助手还能在禁网沙箱中运行检查，在交互会话中启动编码子任务。模型请求会把对话和相关项目内容发给你选的服务，可能产生费用。

初次查看陌生项目时，先在向导创建的配置文件中将 `builtin_policy` 设为 `read_only`，并核对[工具与扩展权限](docs/configuration.md#permissions)。

```bash
codepursuit
```

在输入框写下目标、范围和检查方法，按 Enter 发送。在折扣练习中，可以直接用截图里的请求。

> 用 python3 -B -m unittest -v 复现折扣计算错误。只改 pricing.py，复验后简述原因和结果。

运行中可以用 `/steer` 补充要求。需要审批时，按 F2 核对命令、路径和网络访问范围。

按 Ctrl+O 查看工具详情。确认两次运行用了同一条命令，修改后退出码从 `1` 变为 `0`。任务结束后按 Ctrl+Q 退出。

<a id="documentation"></a>
## 继续探索

| 你想做什么 | 从这里开始 |
| --- | --- |
| 在终端工作 | [日常使用](docs/usage.md) · [命令与快捷键](docs/commands.md) · [会话恢复与排错](docs/sessions.md) |
| 调整工作环境 | [模型与权限](docs/configuration.md) · [项目规则、Skill 和扩展](docs/customization.md) |
| 接入开发工具 | [VS Code](editors/vscode/README.md) · [Headless 协议](docs/headless.md) · [脚本示例](examples/README.md) |
| 参与开发 | [开发指南](development/README.md) · [运行架构](docs/architecture.md) |

CodePursuit 采用 [MIT 许可证](LICENSE)。
