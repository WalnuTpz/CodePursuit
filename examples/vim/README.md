# 在 Vim 里解释一段未保存的代码

用 `v` 或 `V` 选中代码，执行 `:CodePursuitPreview` 核对文本，再用 `:CodePursuitSend` 发送。回答显示在单独的窗口。[selection.vim](selection.vim) 直接读取缓冲区，不写回源文件，不用复制寄存器，也不绑定按键。加载脚本、预览和查询会话都不会发起模型请求。

只想检查选区和发送条件，可以直接[运行离线测试](#离线验证示例)。

## 准备专用环境

这个示例用于 Linux 上的合成项目。准备支持 `+job`、`+channel`、`json_decode()` 和 `sha256()` 的 Vim 9.1，以及可信的 CodePursuit 程序。启动本机的 Chat Completions 服务，确认它无需凭据，也不会向外转发。

**选区和回答会保存到会话，后续请求可能带上已有历史。** 脚本要求模型只解释选区。请确认工作区内容和历史都适合交给该服务。下面的配置使用独立数据库，关闭规则自动加载，不接入其他工作区、参考目录、MCP、LSP 或编辑后检查。

### 首次创建练习项目

在 CodePursuit 仓库根目录打开 Bash。把 `CP_BIN` 换成程序的绝对路径，替换服务端口 `11434` 和 `YOUR_MODEL_ID`。下面用 Python 3 创建项目、配置和私有临时目录，授权本机服务一天。若 `vim-demo` 已存在，先查看原目录，继续原会话时跳过创建步骤。

```bash
umask 077
export CP_BIN=/absolute/path/to/codepursuit
export CP_CONFIG="$HOME/.local/share/codepursuit/vim-demo/config.json"
python3 - "$CP_CONFIG" <<'PY'
import json
from pathlib import Path
import sys
import time

config = Path(sys.argv[1])
root = config.parent
root.mkdir(parents=True)
project = root / "project"
project.mkdir()
(root / "tmp").mkdir()
(project / "demo.py").write_text("def double(x):\n    return x * 2\n", encoding="utf-8")
config.write_text(json.dumps({
    "schema_version": 2,
    "workspace_root": str(project), "workspace_id": "vim-workspace",
    "database_path": str(root / "session.db"), "session_id": "vim-demo",
    "builtin_policy": "read_only", "approval_policy": "deny", "instruction_policy": "disabled",
    "provider": {
        "kind": "custom", "api_surface": "chat_completions",
        "origin": "http://127.0.0.1:11434", "base_path": "/v1",
        "model": "YOUR_MODEL_ID", "api_revision": "chat-completions-v1",
        "destination_fingerprint": "vim-local", "transport_options_fingerprint": "default-v1",
    },
    "egress": {"expires_at_unix_ms": int(time.time() * 1000) + 86400000},
}), encoding="utf-8")
PY
```

自备配置时沿用这些字段和策略。`workspace_root` 和 `database_path` 必须是绝对路径，工作区目录须已存在。配置、数据库和临时目录放在工作区外。`session_id` 不能为空或以 `-` 开头。只支持 `http://127.0.0.1:端口` 和 `/v1`，省略 `credential_env`。

### 打开源文件

配置创建成功后，在 CodePursuit 仓库根目录运行下列命令。换过终端时，重新设置 `CP_BIN`、`CP_CONFIG` 和 `umask 077`。继续旧会话前先核对原轮次和模型。

```bash
demo=$(dirname "$CP_CONFIG")
TMPDIR="$demo/tmp" /usr/bin/vim -Nu NONE -i NONE -n --noplugin \
  --cmd 'set nomodeline encoding=utf-8' \
  -S "$PWD/examples/vim/selection.vim" -- "$demo/project/demo.py"
```

脚本加载时读取 `CP_BIN` 和 `CP_CONFIG`。更换路径后请重开 Vim。发送前退出占用同一数据库的其他写入进程。

## 预览、发送、核对

1. 把 `return x * 2` 改为 `return x + x`，先不保存。按 Esc 回到普通模式，再按 `V` 选中整行，按 `:`，保留自动填入的 `'<,'>` 范围，输入 `CodePursuitPreview` 并回车。
2. 在预览窗口核对服务、配置模型、工作区、数据库、会话、指令和选区字节数。示例应显示 `"    return x + x\n"`，共 17 字节。放弃时用 `:close` 返回源文件。
3. **只在预览窗口执行 `:CodePursuitSend`。** 脚本复查源缓冲区、预览和配置，再用预览时的配置副本启动 `run --json --attach-stdin`。若内容已变，关闭预览后重新选择。
4. 等待任务退出。成功时窗口显示“已核对选区和本轮回答”和解释。用 `:close` 返回源文件，未保存的修改仍在。

字符选择用 `v`。整行选择总会附加换行，`v$` 选到行尾时，除文件最后一行外也包含换行。使用 UTF-8、`selection=inclusive` 和空的 `virtualedit`。脚本不接受块选区、空选区或 NUL。

**发送前请将选区控制在 64 KiB 以内。** 更长的文本可能已经发送，却因拆成多份附件而无法核对。脚本只显示退出码为 0、本轮 `committed` 且最终请求 `completed` 的回答。它还会核对会话、指令和唯一附件的 SHA-256 摘要，要求本轮没有工具调用或工具拒绝记录，最终请求恰好有一条非空回答。

## 中断和重开

等待时用 `:CodePursuitCancel` 向子进程发送中断信号，等它退出。关闭窗口只会收起显示，任务可能仍在运行。脚本一次只运行一个操作。

用 `:CodePursuitInspect` 读取本地最新状态。退出码 0 表示查询成功。记下 Turn ID、轮次状态和“模型请求”一行。要看完整回答，在终端执行以下只读命令。自备配置时把 `vim-demo` 换成实际会话 ID。

```bash
"$CP_BIN" inspect --config "$CP_CONFIG" --json vim-demo
```

**决定是否重发时先看模型请求状态。** 即使本轮为 `failed`，模型请求仍可能是 `outcome_unknown`。退出码 130 只表示本地中断。

| 看到什么 | 下一步 |
|---|---|
| `failed invalid_request` | 服务明确拒绝了请求。核对请求和配置，再决定是否提交新任务 |
| `outcome_unknown` | 服务可能已处理请求。先核实服务记录，无法确认时不要重发 |
| 没有完整结果 | 查看窗口里最后一行诊断，再核对原会话 |
| 输入是否已接纳未知 | 在原会话执行 `/draft list` 核对恢复项，先确认是否已接纳 |
| 未创建新轮次 | 查看 `run.rejected` 的错误码、原因和处理建议。`provider_dispatched` 表示是否发出模型请求，`null` 表示无法确认 |

`--attach-stdin` 在创建轮次前尝试保存选区。即使提示 `cli.material_save_failed`，也可能是保存后选取材料失败。等子进程退出后，用以下命令打开原会话，在普通输入框执行 `/material list`，必要时用 `/material show ID` 查看原文。

```bash
"$CP_BIN" resume --config "$CP_CONFIG" vim-demo
```

**重开 Vim 继续旧会话前**，也用这条命令核对上次任务和结果。在普通输入框执行 `/status`，查看来源为 `saved Session settings` 的模型。`Loaded config model` 和 Vim 预览中的“配置模型”都只表示配置默认值。确认后关闭详情，用 `/exit` 退出空闲会话。若找不到原库或会话，先检查路径和 ID，避免 `run` 创建新库。

等进程退出后用原配置打开 Vim，通过 `:CodePursuitInspect` 核对最新轮次，再决定是否重新预览并发送。查询不会重发。

## 离线验证示例

在仓库根运行以下命令。只需 Python 3 和系统 Vim，测试会创建临时项目和独立的 HOME，用本地脚本代替 CodePursuit，全程不联网。

```bash
python3 -IB examples/vim/test_selection.py -v
```

三组测试分别核对选区字节、预览后内容或配置变化时拒绝发送，以及缺少配置字段时不启动子进程。成功时显示 `OK`。缺少 Vim 或所需功能时会显示 `skipped` 和原因。
