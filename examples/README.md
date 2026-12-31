# 项目工作流与自动化示例

下面的 Skill 提供可复用的开发步骤。脚本通过 `codepursuit run --json` 调用助手，可直接看 [CI 测试报告](#ci-report)、[补丁审查](#review-one-patch)或 [Vim 未保存选区](vim/README.md)。需要逐次审批或中断任务时，用 [Headless 控制器](../docs/headless.md)。

任务、附件和读取的项目资料可能发送给配置的模型服务并产生费用。先确认哪些材料可以发送。以下终端示例假定 `codepursuit` 在 PATH 中。

<a id="安装示例-skill"></a>
## 使用配置和 Skill 示例

### 准备开发会话

在 CodePursuit 仓库根目录打开 Bash。用 `project` 指定要修改的项目，用 `config` 指定项目外的配置。已有开发配置时只需设置这两个变量。首次配置请换成实际路径和模型 ID，让启动会话的终端能读取 `OPENAI_API_KEY`。

```bash
project=/absolute/path/to/project
config="$HOME/.local/share/codepursuit/my-project/config.json"
codepursuit init --config "$config" --workspace "$project" \
  --provider openai --model YOUR_MODEL_ID --permission-mode ask \
  --instruction-policy disabled --access-days 1
```

`init` 启用 `coding` 工具集。示例授权模型请求一天，`ask` 允许符合条件的受管编辑和 Strong 沙箱中的禁网命令直接执行。需要逐次审批受管编辑时，在打开会话前运行 `codepursuit config set --config "$config" approval_policy interactive`。

手写配置可参考 [config.v2.json](config.v2.json)。它使用 `read_only`、`deny` 和 `disabled`，没有编辑和进程工具。替换模型、凭据变量名、路径、会话和工作区 ID，用 `egress.expires_at_unix_ms` 设置实际许可截止时间。相对路径从程序启动目录解析。

更换 `builtin_policy` 或 `instruction_policy` 需要新会话。复制原配置，在副本中修改，再运行 `codepursuit new --config 副本路径`。已有数据库的默认会话不变，记下新 ID 以便用 `resume` 继续。只改审批策略时重开即可。

### 安装一份配方

| 任务 | 复制的目录 | 操作示例 |
|---|---|---|
| 升级依赖并复验锁文件 | [dependency-upgrade](skills/dependency-upgrade/SKILL.md) | [依赖升级](#依赖升级) |
| 提交改动并跟进一轮 CI 和评审 | [personal-delivery](skills/personal-delivery/SKILL.md) | [GitHub 草稿 PR](#个人-github-pr-交付) |
| 按 PDF 页码核对实现 | [pdf-requirements](skills/pdf-requirements/SKILL.md) | [PDF 需求到代码](#pdf-需求到代码) |
| 按单元格 ID 编辑并重跑 | [notebook-workflow](skills/notebook-workflow/SKILL.md) | [Notebook 工作流](#notebook-工作流) |

将 `skill` 设为表中的目录名。下面复制整个目录，保留 `SKILL.md` 和配套文件。若目标已有同名目录，先核对已有内容。

```bash
skill=dependency-upgrade
dest="$project/.agents/skills"
mkdir -p "$dest" &&
test ! -e "$dest/$skill" &&
cp -R "examples/skills/$skill" "$dest/" &&
codepursuit skills list --config "$config" &&
codepursuit skills show --config "$config" "$skill"
```

核对列表里的名称和来源，读完配方后运行 `codepursuit --config "$config"`。要在多个项目共用配方，可复制到 `$XDG_CONFIG_HOME/codepursuit/skills/`，该变量没有有效绝对路径时用 `$HOME/.config/codepursuit/skills/`。

<a id="workflows"></a>
## 用 Skill 完成开发任务

在 CLI/TUI 中输入 `/skill 名称 任务`。行式 CLI 中把整条请求写在一行。显式调用 `/skill` 或 `/coding-role` 时，完整的 `SKILL.md` 会作为本次消息的附件保存并发送给模型，即使 `instruction_policy` 是 `disabled`。工具和远端操作仍需相应权限。

也可以直接用自然语言交代任务。[按截图修复布局](#图片与查看器)只需附加材料。

<a id="确定交付目标"></a>
### 个人 GitHub PR 交付

用 Git 和原生 `gh` 向 GitHub.com 个人仓库的同仓分支交付一次改动。先选定 `GH_CONFIG_DIR`，确认认证后端可用。说明工作区、允许提交的文件、可交给模型和 GitHub 的内容，以及要做哪些远端操作。

```text
/skill personal-delivery 在 OWNER/REPO 的 fix-import 分支修复导入验证，只提交 src/import.py 和 tests/test_import.py。保留现有文档改动，运行检查，普通推送，创建或更新面向 main 的同一个草稿 PR，处理一轮 CI 和评审反馈。
```

只需拟稿时，把标题和正文留在对话或指定文件中，保留原暂存状态。远端目标或权限未明确时，先完成已授权的本地工作。这份配方在一轮反馈后停在草稿状态。

#### 1. 核对仓库与待提交内容

先核对仓库根、Git 目录与公共目录的绝对路径、当前分支、冲突和未跟踪文件。分开查看已暂存和未暂存的差异，按文件或改动片段认清哪些属于本次任务。

使用 Git linked worktree 时，把主仓和工作树分别配置为 `workspace_root` 和 `linked_workspace.root`，顺序不限。给关联根设置独立的 `linked_workspace.workspace_id`。两者不能嵌套，例如主仓在 `/home/me/app`，工作树可放在 `/home/me/topic`。

助手用 `workspace_id` 选择工作树，调用 `git.status` 查看状态，再用 `git.diff` 分别查询 `staged: true` 和 `staged: false` 的差异。内置查询能核对 Git 默认的绝对路径双向登记和 `../..` 形式的 `commondir`，在 Strong 中只读挂载主仓的 Git 管理目录。普通进程、`/changes` 和 `/review` 不会自动得到这项挂载。未配置主仓或无法核实登记时，需要另行获准用 Host Git 查询，并说明实际读取方式。

#### 2. 实现、验证和提交

完成修改后运行项目检查，审阅实现、测试、配置和锁文件的完整差异。处理失败或说明缺少的环境。提交时沿用已有身份，或用 `git -c` 为本次提交指定用户提供的身份，遵守项目钩子和签名设置。

| 暂存情况 | 怎样只提交本次修改 |
|---|---|
| 暂存区全部属于本次交付 | 核对 `git diff --cached` 和 `git diff --cached --check` 后正常提交 |
| 其他路径有无关暂存，目标是仅含本次修改的已跟踪文件 | 核对这些文件相对 HEAD 的完整差异。`git commit --only -- <paths>` 提交指定文件的工作树内容 |
| 同一文件混有其他人的已暂存或未暂存改动 | 若各处修改可独立应用，按下面步骤用临时索引分开提交 |

1. 相对 HEAD 准备只含任务改动的补丁。在原索引运行 `git apply --cached --check PATCH`，确认可以应用。`PATCH` 换成补丁文件。
2. 为接下来的 Git 命令逐条指定同一个新的 `GIT_INDEX_FILE`。用 `git read-tree HEAD` 初始化，`git apply --cached PATCH` 装入补丁。核对暂存差异和空白后，使用这个临时索引正常提交。
3. 核实新提交，回到原索引，用 `git apply --cached PATCH` 应用同一补丁。此时 `git diff --cached` 应只剩原暂存修改，`git diff` 应保留原未暂存修改。核对后清理临时索引。

提交与更新原索引分两步完成。中途停止时先读 HEAD 和两份差异，再接续未完成的一步。

#### 3. 推送选定分支

向远端推送时，让助手在 `process.run` 中明确指定 Host 文件和网络范围。Ask 和 Auto 的 `!` 命令在 Strong 中禁网，Full 的普通前台命令默认使用 Guarded Host。

子进程使用固定 PATH 和 `HOME=/tmp/codepursuit-home`，不会继承登录终端的认证环境。`process.run` 没有单独的环境字段。核对实际路径后，用 `/usr/bin/env` 将选定的 `GH_CONFIG_DIR` 等作为独立参数传入。后端需要时再提供本机的 `DBUS_SESSION_BUS_ADDRESS`、`XDG_RUNTIME_DIR`。

```json
{
  "schema_version": 1,
  "argv": [
    "/usr/bin/env", "GH_CONFIG_DIR=/USER/SELECTED/gh", "GIT_TERMINAL_PROMPT=0",
    "/usr/bin/git", "-C", "/ABS/WORKSPACE",
    "-c", "credential.helper=",
    "-c", "credential.https://github.com.helper=!/usr/bin/gh auth git-credential",
    "push", "https://github.com/OWNER/REPO.git", "HEAD:refs/heads/HEAD_BRANCH"
  ],
  "filesystem_scope": "host",
  "network_scope": "host"
}
```

Host 命令能访问宿主用户可读的文件。`GH_CONFIG_DIR` 选择认证配置，不限制仓库访问。示例只为本次 Git 命令指定原生 `gh auth git-credential`，Git 和 `gh` 进程会接触凭据。勿把令牌写进命令、环境变量、日志或模型上下文。认证失败时先核对账号和后端的脱敏诊断。

推送后用相同认证前缀执行 `git ls-remote --exit-code https://github.com/OWNER/REPO.git refs/heads/HEAD_BRANCH`，核对远端提交 ID 与本地 HEAD。退出码 2 表示未匹配该引用，其他非零结果按查询失败处理。遇到非快进拒绝时保留提交和索引，检查远端差异与分支关系。

#### 4. 创建或更新 draft PR

先查仓库和该分支的全部 PR 状态。下面的命令交给 `process.run` 时拆成独立参数，沿用上一步的环境和两个 Host 范围。

```sh
gh repo view OWNER/REPO --json nameWithOwner,url
gh pr list -R OWNER/REPO --head HEAD_BRANCH --state all \
  --json number,state,isDraft,headRefName,headRefOid,headRepositoryOwner,headRepository,baseRefName,url --limit 1000
```

核对来源仓库、分支、目标分支、状态和草稿标记。有唯一匹配且开放的草稿就沿用。查到关闭、已合并、目标不符或多项匹配时先确认目标。达到数量上限时继续分页，只有完整查询成功且没有匹配项才创建。

先在本地检查标题与正文文件，写清改动、验证和剩余问题，去除私有路径、凭据和原始日志。`gh pr create --dry-run` 也可能推送，预览只看本地稿件。

```sh
gh pr create -R OWNER/REPO --draft --head HEAD_BRANCH --base BASE_BRANCH \
  --title 'Describe the change' --body-file /absolute/path/pr-body.md
```

#### 5. 处理一轮反馈并读回最终状态

用 PR 编号查询当前提交 ID、检查和评审结果。

```sh
gh pr view PR_NUMBER -R OWNER/REPO \
  --json number,state,isDraft,headRefOid,reviewDecision,reviews,statusCheckRollup,url
```

需要逐行评审时可读取 `gh api --paginate repos/OWNER/REPO/pulls/PR_NUMBER/comments`。把反馈当作待核实的材料，在原范围内修正、复验、提交并普通推送。若改动或验证结论有变化，先更新本地正文，再用 `gh pr edit` 同步。最后执行 `gh pr view` 读回同一个 PR。

```sh
gh pr edit PR_NUMBER -R OWNER/REPO \
  --title 'Describe the final change' --body-file /absolute/path/pr-body.md
gh pr view PR_NUMBER -R OWNER/REPO \
  --json title,body,headRefOid,state,isDraft,reviewDecision,reviews,statusCheckRollup,url
```

交付时报告提交 ID、分支、PR URL、工作区状态和待处理事项，并逐项核对。

- 本地 HEAD、远端分支和 `headRefOid` 一致，PR 仍开放且为草稿。标题、行为、依赖版本、检查命令和通过数量与最终结果一致。
- 以最后一次 `statusCheckRollup` 为准，分开列出通过、失败、等待中和缺失的检查。新推送前的检查只对应旧提交。
- 按每条评审的 `commit.oid`、`submittedAt` 和内容判断适用范围，另列 PR 的 `reviewDecision`。缺乏对应关系时，标明“当前提交的评审未确认”。

#### 远端写入结果未知时

写入返回错误、被取消或响应中断时，先只读查询分支或 PR。即使用 MCP 写入且服务明确报错，也可能已有部分效果。查到原 PR 就沿用它。创建后一次查询为空仍可能是暂时现象，做有限次数的只读核实，结果不明时保留未知状态。

若 `OutcomeUnknown` 阻止原会话继续，可在新会话进行已授权的只读核查。原会话的未决操作仍需处理，再次写入前先确认授权范围。

### PDF 需求到代码

先确认已安装 Poppler 的 `pdfinfo` 和 `pdftotext`。把带文字层的 PDF 放在主工作区，或在新会话的配置中加入 `"reference_directories": {"shared": "/absolute/path/to/specs"}`。Strong 沙箱会把该目录只读挂载到 `/references/shared/`。

```text
/skill pdf-requirements 按 /references/shared/requirements.pdf 的导入验证要求修改解析器。标出物理页码，运行现有测试，列出待澄清要求。
```

先用 `pdfinfo` 查看物理页数，再逐页提取目标章节。以下是助手用 `process.run` 提取第 4 页的参数。所有 Poppler 调用都显式选择工作区和禁网范围，Full 模式也一样。

```json
{
  "schema_version": 1,
  "argv": ["pdftotext", "-layout", "-f", "4", "-l", "4", "/references/shared/requirements.pdf", "-"],
  "cwd": ".",
  "filesystem_scope": "workspace",
  "network_scope": "denied"
}
```

`-layout` 只近似保留位置。表格、公式和图示有歧义时，可用 `pdftoppm` 将对应页渲染为 PNG。选用支持图片的模型，用 `/attach PATH` 选中图片，再发下一条指令。扫描件需另行提供可读文字，示例不运行 OCR。

读清要求后，定位实现和测试，修改、复验并审阅差异。按“来源页 → 要求 → 实现位置 → 测试结果”逐条交付。例如 `requirements.pdf, PDF p. 4 (printed p. 2, “Import validation”)` 可以区分物理页与印刷页。缺工具、路径不可用或页面仍有歧义时，列出相应页码和待确认项。

### Notebook 工作流

这份配方处理 Notebook Format v4 的 Python 3 代码和静态文本输出。按 `cell.id` 指定目标，先确认是否要执行、执行需要哪些数据、其他单元格可能写哪些文件。

```text
/skill notebook-workflow 修复 report.ipynb 中 revenue-summary 格的计算。保留其他源码、顺序、ID、自定义元数据和附件。顺序重跑代码格，保存结果，说明实际输出和未执行的格。
```

#### 准备内核

复用项目的虚拟环境，或在根目录用 Strong 中可见的 Python 建立环境。安装依赖需要包源访问权限，可在已获授权的环境中单独完成。

```sh
python3 -m venv .venv
.venv/bin/python -m pip install nbformat nbclient ipykernel
```

`metadata.kernelspec.name` 必须指向虚拟环境能找到的 Python 3 内核。若名称为 `python3` 且需要新建内核配置，可将以下内容保存到 `.venv/share/jupyter/kernels/python3/kernel.json`。

```json
{
  "argv": ["/workspace/.venv/bin/python", "-m", "ipykernel_launcher", "-f", "{connection_file}"],
  "display_name": "Python 3",
  "language": "python"
}
```

首次准备或更换环境后，先在 Strong 中导入依赖，用两格小例子确认能按顺序赋值、读取，并核对工作目录。设置启动和单格超时。内核不可用时先解决报错。

#### 编辑、执行和保存

先检查原始 JSON 中每个单元格的 ID 非空且唯一。`nbformat` 读取时可能补齐或改写 ID，`NO_CONVERT` 也不会关闭这项处理。发现问题先确认如何修正。

下例将替换内容放在工作区根目录的 `replacement.py`，脚本放在 `edit_notebook.py`。请先备份 Notebook。脚本在执行和校验成功后才写回。只要求编辑时，省去从 `client = NotebookClient(` 到 `client.execute(...)` 的代码，原输出仍是旧结果。

```python
from io import StringIO
import json
from pathlib import Path
import sys

import nbformat
from nbclient import NotebookClient

path = Path(sys.argv[1]).resolve()
cell_id = sys.argv[2]
replacement = Path(sys.argv[3]).read_text(encoding="utf-8")
source = path.read_text(encoding="utf-8")
raw = json.loads(source)
cells = raw.get("cells") if isinstance(raw, dict) else None
if isinstance(cells, list) and all(isinstance(cell, dict) for cell in cells):
    ids = [cell.get("id") for cell in cells]
    if any(not isinstance(value, str) or not value for value in ids) or len(ids) != len(set(ids)):
        raise ValueError("Notebook cell IDs must be non-empty and unique")

notebook = nbformat.read(StringIO(source), as_version=nbformat.NO_CONVERT)
if notebook.nbformat != 4:
    raise ValueError("Notebook format must be v4")
nbformat.validate(notebook)
kernel_name = notebook.metadata.get("kernelspec", {}).get("name")
if not kernel_name:
    raise ValueError("Notebook must declare a kernel name")
target = next((cell for cell in notebook.cells if cell.id == cell_id), None)
if target is None or target.cell_type != "code":
    raise ValueError("Expected an existing code cell")
target.source = replacement

client = NotebookClient(
    notebook,
    kernel_name=kernel_name,
    timeout=60,
    startup_timeout=60,
    force_raise_errors=True,
    raise_on_iopub_timeout=True,
)
client.execute(cwd=str(path.parent))
nbformat.validate(notebook)
nbformat.write(notebook, str(path), version=nbformat.NO_CONVERT)
```

从工作区根目录调用 `process.run`。

```json
{
  "schema_version": 1,
  "argv": [".venv/bin/python", "edit_notebook.py", "report.ipynb", "revenue-summary", "replacement.py"],
  "cwd": ".",
  "timeout_ms": 300000,
  "filesystem_scope": "workspace",
  "network_scope": "denied"
}
```

脚本与内核在同一次 Strong 进程中运行。显式保留工作区、禁网两项，Full 模式省略时会使用 Host。审批按本次进程操作处理。外层 `cwd` 是工作区相对目录，内核使用沙箱内的 `path.parent`。内核配置中的相对路径也需从该目录可用。内层超时按秒，外层总期限 `timeout_ms` 按毫秒。

`nbclient` 默认跳过空白格和带 `skip-execution` 标签的格。如确实要执行有标签的格，在构造器中把 `skip_cells_with_tag` 设为该 Notebook 未用的标签，保留原元数据。交付时说明实际执行范围。

执行过的格会更新 `outputs` 和 `execution_count`，还可能更新 `metadata.execution` 和 Notebook 的 `metadata.language_info`。复查目标源码、输出，以及其他源码、格数、顺序、类型、ID、自定义元数据和 Markdown/raw 附件。

失败时记录出错的格和原因。即使脚本没有走到写回步骤，内核也可能已改动其他文件。写回失败或超时后检查目标文件。脚本和内核的写入都属于普通进程修改，需要时用 Git 或项目备份恢复。

### 图片与查看器

在 TUI 中用 `/open --external PATH` 打开 PDF 或 Notebook，在本地查看器中定位页面或单元格。查看器只用于本地阅读。要把画面交给模型，保存截图并用 `/attach PATH` 选中它。

#### 用设计说明和截图修复布局

先复现问题，记下视口、缩放、操作步骤和预期。把设计说明存成 UTF-8 文本，截图保存为 PNG。确认两份材料允许交给所选模型服务，移除无关窗口、账号和密钥，选用支持图片的模型。

例如 `index.html` 在 320 像素宽时看不到保存按钮。将两份资料放在项目外，改用实际绝对路径。退出占用同一数据库的会话，把 `config` 设为本项目的开发配置路径。

```bash
codepursuit run --config "$config" --attach /home/me/design/design.txt --attach /home/me/design/before.png -- \
  "按设计说明修复图中卡片溢出。先读 style.css，只改这份样式。320 像素宽时左右各留 16 像素，保存按钮应完整可见。"
```

审阅实际改动，以相同尺寸和缩放重新加载页面，确认无需横向滚动即可点击按钮，保存状态确实改变。再复查桌面布局。要让助手比较修复前后画面，请提供新截图。

### 依赖升级

```text
/skill dependency-upgrade 将 DEPENDENCY 升级到 TARGET_VERSION，保留现有导入和配置行为。核对官方迁移说明，更新已有锁文件，运行相关检查。
```

#### 1. 确定版本和调用处

把示例中的占位符换成包名和目标版本或范围。检查依赖声明、锁文件、当前差异和项目检查命令，区分直接依赖和传递依赖。搜索源码、配置、插件、构建脚本和测试，列出实际调用点。

例如，在运行测试的 Python 解释器中查询升级前安装的版本。`DEPENDENCY` 使用发行包名称。

```bash
.venv/bin/python -c 'from importlib.metadata import version; print(version("DEPENDENCY"))'
```

#### 2. 核对迁移依据

按项目、当前版本和目标版本查维护者发布说明、变更日志、迁移指南和 API 文档。逐个调用点记录适用的版本分界、章节或行号和链接。网络不可用时可查对应版本的本地发布包或参考目录。缺失的迁移依据先补齐，再改受影响的调用。

#### 3. 更新、复现并验证

沿用项目包管理器更新约束和锁文件，按迁移依据调整调用。在运行测试的同一环境再查实际安装版本和加载路径。以下命令可用于核对 npm 依赖树和入口。

```bash
npm ls DEPENDENCY --all
node -p 'require.resolve("DEPENDENCY")'
```

在干净副本按锁文件安装并复验。`npm ci` 会移除已有的 `node_modules`，请在副本执行。原工作目录仍可能加载旧包。联网准备依赖与 Strong 禁网验证分别指定执行范围。

实际不兼容时，先用失败输入复现，再修正并保留针对性回归测试。按项目要求运行安全、覆盖和性能检查。

#### 4. 审阅最终结果

核对代码、配置和锁文件差异，只保留本次升级和必要的兼容修改。列出新旧实际版本、官方依据、受影响调用、检查结果和未验证环境。解析、安装或检查失败时，说明停在哪一步，保留当时的文件与环境版本。若还要交付 PR，用最终提交的结果更新正文。

<a id="ci-report"></a>

## 在 CI 中读取测试报告

[ci_report.py](ci_report.py) 用 `run --attach-stdin --json` 汇总测试日志。stdout 只写通过校验的报告，stderr 输出诊断。**测试是否通过由测试进程的退出码决定。** 失败数量来自模型，请保留原日志以便核实。

### 为一次作业准备配置

准备 Python 3 和 PATH 中的 `codepursuit`。保留同目录的 `review_diff.py`，两个脚本共用 JSON 和 ProductView 校验。在 CodePursuit 仓库根目录打开 Bash。每次作业用新的目录和会话 ID，把 `YOUR_MODEL_ID` 换成实际模型。示例从环境变量 `OPENAI_API_KEY` 读取凭据。

```bash
umask 077
job="$HOME/.local/share/codepursuit/ci/test-001"
config="$job/config.json"
mkdir -p "$(dirname "$job")" &&
mkdir "$job" &&
mkdir "$job/workspace" &&
codepursuit init --config "$config" --workspace "$job/workspace" \
  --provider openai --model YOUR_MODEL_ID --permission-mode ask \
  --instruction-policy disabled --access-days 1 &&
codepursuit config set --config "$config" builtin_policy read_only &&
codepursuit config set --config "$config" approval_policy deny &&
codepursuit config set --config "$config" session_id test-001
```

确认以上步骤成功后再运行脚本。空工作区、配置、数据库和输出都归这次作业独用。脚本在读取日志前检查 v2 配置中的 `read_only`、`deny`、`disabled` 三项策略。`after_edit`、`mcp_servers` 和 `lsp_servers` 须省略、为 `null` 或为空数组。运行期间保持配置不变。

### 汇总已有日志

准备非空、无 NUL 的 UTF-8 文件 `test.log`。**日志请控制在 64 KiB 以内。** 管道材料最多 8 MiB，超过 64 KiB 会拆成多个附件。脚本只验证一份附件，长日志可能已发送却无法生成报告。请先选取包含最终测试结论的片段，去掉不宜发送的内容。

```bash
python3 -B examples/ci_report.py --config "$config" \
  < test.log > "$job/report.json" 2> "$job/report.log"
```

这条命令默认测试退出 0，成功时 `report.json` 中只有 `{"status":"pass","failed":0}`。脚本核对会话、指令、原始日志字节摘要、本轮提交状态和最后一次请求的唯一回答。若本轮出现工具调用或工具拒绝，或回答缺失、字段重复、有额外字段、`failed` 为布尔值，校验失败，stdout 为空。

### 测试失败时也保留报告

用 `--test-exit N` 传入实际测试退出码，范围为 0 到 255。

| 测试退出码 | 接受的报告 | 脚本退出码 |
|---|---|---|
| 0 | `status` 为 `pass`，`failed` 为整数 0 | 成功返回 0。校验或读写失败返回 1。CLI 非零退出时保留其正退出码，被信号终止则返回 1 |
| 非零 | `status` 为 `fail`，`failed` 为正整数 | 保留原测试退出码，即使报告生成失败也一样 |

把下面的 Bash 步骤放在创建作业配置的代码之后，用它代替汇总已有日志的命令。将 `BUILD_DIR` 设为已配置 CTest 的构建目录绝对路径。脚本末尾会退出当前 shell。若程序不在 PATH 中，给脚本加 `--codepursuit /absolute/path/to/codepursuit`。

```bash
test_exit=0
ctest --test-dir "$BUILD_DIR" --output-on-failure --no-tests=error \
  > "$job/test.log" 2>&1 || test_exit=$?
if [ "$(wc -c < "$job/test.log")" -gt 65536 ]; then
  echo "日志超过 64 KiB，请保留原日志，另选包含测试结论的片段。" >&2
  if [ "$test_exit" -ne 0 ]; then exit "$test_exit"; fi
  exit 1
fi
report_exit=0
python3 -B examples/ci_report.py --config "$config" --test-exit "$test_exit" \
  < "$job/test.log" > "$job/report.json" 2> "$job/report.log" || report_exit=$?
if [ "$test_exit" -ne 0 ]; then exit "$test_exit"; fi
exit "$report_exit"
```

### 没有完整报告时

先读 `$job/report.log`，输出中途失败也可能留下残缺的 JSON。日志和回答会进入本地会话，诊断可能包含项目路径。用原配置和会话 ID 在终端核对记录。

```bash
codepursuit inspect --config "$config" --json test-001
codepursuit resume --config "$config" test-001
```

- `run.rejected` 表示未创建新轮次。括号中是错误码。若为 `cli.material_save_failed`，查看前面的 CLI 诊断，并在会话的普通输入框执行 `/material list`。`--attach-stdin` 会先尝试保存日志，之后选取材料仍可能失败。
- `run.outcome_unknown` 或 `No complete result` 表示需要核对原会话。检查最后一轮和 `/draft list` 中的恢复项，确认是否已接纳后再决定是否重发。

<a id="review-one-patch"></a>
<a id="审查一个-patch-并保存结构化结果"></a>

## 审查补丁并保存结构化结果

[review_diff.py](review_diff.py) 用一次 `codepursuit run --json` 审查一个 UTF-8 补丁。模型可读取相关项目文本。脚本核对 ProductView 和模型回答，成功后向 stdout 和 `review-result.json` 写入同一份结果。

### 1. 准备独立的只读配置

准备 Python 3 和 PATH 中的 `codepursuit`，在 CodePursuit 仓库根目录打开 Bash，后续步骤沿用同一个终端。将 `project` 和 `YOUR_MODEL_ID` 换成实际项目和模型。`job` 指向项目外的新私有目录，目录已存在时请先查看原任务。以下示例从 `OPENAI_API_KEY` 读取凭据。

```bash
umask 077
project=/absolute/path/to/project
job="$HOME/.local/share/codepursuit/reviews/patch-review-001"
config="$job/review.json"
mkdir -p "$(dirname "$job")" &&
mkdir "$job" &&
codepursuit init --config "$config" --workspace "$project" \
  --provider openai --model YOUR_MODEL_ID --permission-mode ask \
  --instruction-policy disabled --access-days 1 &&
codepursuit config set --config "$config" builtin_policy read_only &&
codepursuit config set --config "$config" session_id patch-review-001
```

脚本要求 v2 配置、非空 `session_id`、`builtin_policy: "read_only"` 和 `approval_policy: "ask"`。`mcp_servers` 和 `lsp_servers` 须省略、为 `null` 或为空数组。`config.v2.json` 默认用 `deny`，直接传给这个脚本会被拒绝。

**确认模型可读取哪些文件。** 示例关闭规则自动加载，并使用新数据库，避免带入旧历史。自备配置时，还要检查 `instruction_policy`、`linked_workspace` 和 `reference_directories`。脚本不会检查这三项。

### 2. 选定差异

确认上一步成功后，把 `src/module.py` 换成要审查的已跟踪文件。下面导出未暂存修改，审查暂存内容时改用 `git diff --cached`。未跟踪的新文件要另行准备进补丁。

```bash
git -C "$project" diff -- src/module.py > "$job/review.patch"
```

打开 `review.patch`，确认包含要审查的差异。文件须为普通 UTF-8 文本，最多 64 KiB。脚本检查文件类型、大小和编码，再用 `--attach` 传入绝对路径。CodePursuit 接纳任务时会重新读取并保存附件。**运行期间请保持补丁不变。** 脚本核对附件路径，不比较两次读取的字节摘要。

### 3. 执行审查

```bash
python3 -B examples/review_diff.py \
  --config "$config" --patch "$job/review.patch" \
  --artifacts-dir "$job/result" \
  --focus "检查边界条件和已有调用处的兼容性"
```

`--artifacts-dir` 的父目录须已存在，最后一级必须是新目录。脚本创建的目录和文件只允许本人访问。可选 `--focus` 去掉首尾空白后最多 4 KiB UTF-8。程序不在 PATH 时可加 `--codepursuit /absolute/path/to/codepursuit`。脚本等待 CLI 结束，不单设超时或自动重试。遇到审批或用户问题会保存原始输出并给出继续处理的命令。

### 4. 读取审查结论

退出 0 时，脚本已核对会话 ID、本轮提交状态和补丁的附件路径。stdout 和 `review-result.json` 使用同一份 [v1 结果格式](review-result.v1.schema.json)。

```json
{
  "schema_version": 1,
  "session_id": "patch-review-001",
  "turn_id": "turn-id",
  "cursor": 12,
  "patch_path": "/home/me/.local/share/codepursuit/reviews/patch-review-001/review.patch",
  "review": {
    "schema_version": 1,
    "decision": "findings",
    "summary": "发现一项边界条件问题。",
    "findings": [
      {
        "severity": "high",
        "path": "src/module.py",
        "line": 42,
        "title": "空输入访问越界",
        "detail": "输入列表为空时，该分支仍读取第一个元素。"
      }
    ]
  }
}
```

`severity` 接受 `critical`、`high`、`medium`、`low` 或 `info`。`line` 为从 1 开始的整数或 `null`。`decision: "findings"` 要求至少一条记录。`no_findings` 表示本次审查没有报告问题，要求 findings 数组为空。

脚本按 `runtime.turn.turn_id` 和 `current_attempt.attempt_id` 筛选最后一次请求的回答。该请求必须已完成（`outcome` 为 `completed`），且恰好有一条匹配的 `assistant` 记录。脚本检查其正文是否为单个 JSON 对象，再核对字段、类型、枚举和结论。最后一次请求没有正文，或分成进度说明和审查结论两条记录时，脚本只保留原始输出。

| 产物 | 内容 |
|---|---|
| `run.stdout.json` | CLI 原始输出。接纳输入后是 v2 ProductView，可能包含提示词、路径和模型正文。输入被拒或接纳结果未知时是 v1 失败对象。参数或配置出错时可能为空 |
| `run.stderr.txt` | CodePursuit 原始诊断 |
| `review-result.json` | 全部成功条件通过后的结构化结果 |

成功时三份文件都在 `$job/result/`。按私有项目数据保管，分享前检查敏感信息。

### 失败与继续处理

脚本保留 CLI 的非零退出码。CLI 因信号终止时，脚本返回 128 加信号编号。CLI 失败或校验未通过时，脚本保留原始输出，不生成 `review-result.json`。若 `run.stdout.json` 为空，先读同目录的 `run.stderr.txt`。若本轮已提交却退出 3，检查 `background_tasks` 中是否有失败的后台检查。

| 退出码 | 含义与操作 |
|---|---|
| `2` | 参数、配置或发送前输入检查失败，检查补丁和出站许可 |
| `3` | 运行、存储或 I/O 失败，或脚本未能验证本次结果。先检查原始输出 |
| `4` | 需要审批、回答、恢复或其他处理。先用 `inspect` 核对会话，再按提示处理 |
| `130` | 脚本或轮次被中断。核对保存状态后决定是否继续 |

用实际会话 ID 检查原记录，若有待处理的审批或问题，再进入会话处理。

```bash
codepursuit inspect --config "$config" --json patch-review-001
codepursuit resume --config "$config" patch-review-001
```

- `run.rejected` 表示未创建新轮次。查看 `run.stdout.json` 中的 `problem.code` 和 `problem.remediation`。`turn_created` 和 `provider_dispatched` 分别表示是否创建了新轮次、是否发出模型请求，`null` 表示无法确认。旧历史压缩后新输入仍超限时，前者为 `false`，后者为 `true`。
- `run.outcome_unknown` 表示无法确认输入是否接纳。先查会话和 `/draft list` 中的恢复项，确认未接纳后再提交。
- 若工具结果为 `outcome_unknown`，或轮次为 `recovery_required`，先核实实际效果并处理未决操作。若模型请求为 `outcome_unknown`，先核实服务记录，再决定是否开始新一轮。本地中断时，远端请求可能已执行或收费。

手工处理后请重新检查会话。脚本退出后不会更新旧产物。再次运行会提交新任务，需要新的产物目录。

### 用本地调度器触发审查

让定时器或文件监听器调用上述命令。只选择允许发送的补丁和专用配置。

1. 给每次任务固定一份补丁、独立的会话 ID 和私有产物目录名。按计划时刻或文件版本区分任务。重复通知沿用原目录名，保留目录直到通知不再可能重复。目录已存在时脚本在启动 CLI 前退出 2，检查原任务，避免换目录重复提交。
2. 启动前检查开关、时限和预算。一次审查可能有多次请求，完成后用 `codepursuit inspect --config CONFIG --usage --json SESSION_ID` 核对用量。用量未知时暂停派发。
3. 仅在退出 0 时接收 `review-result.json`。遇到审批、问题或结果未知时，转交人工核查原会话。
4. 停用时先撤销后续触发。需要中断当前审查时，向前台进程组发送 Ctrl+C，再用 `inspect` 核对原会话和用量。停止调度不会取消已发出的请求。
