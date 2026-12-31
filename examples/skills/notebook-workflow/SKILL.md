---
name: notebook-workflow
description: Edit and execute an existing Python 3 Jupyter Notebook in the Workspace while preserving its cell structure and metadata. Use when a task asks to change or rerun an .ipynb file.
---

# Notebook 工作流

先确认要改的文件和单元格 ID、是否需要执行、运行所需的数据，以及可能写入哪些文件。本流程适用于工作区中的 Notebook Format v4 文件和静态文本输出。每个单元格必须有唯一且非空的 ID，`metadata.kernelspec.name` 必须指定 Python 3 内核。

按已有授权复用或准备 Workspace 内的 Python venv、`nbformat`、`nbclient` 和声明的 Python 3 kernel。新建环境时，可用 Strong 内可见的 Python 运行 `python3 -m venv .venv`，再按已有包源访问授权运行 `.venv/bin/python -m pip install nbformat nbclient ipykernel`。

确认 `metadata.kernelspec.name` 对应的 kernelspec 能被 venv 找到，且 `argv` 指向 Strong 内可见的 Python。例如名为 `python3` 的 spec 可放在 `.venv/share/jupyter/kernels/python3/kernel.json`，其 `argv` 可设为 `["/workspace/.venv/bin/python", "-m", "ipykernel_launcher", "-f", "{connection_file}"]`，`display_name` 设为 `Python 3`，`language` 设为 `python`。首次准备环境或修改 venv、kernelspec 后，在 Strong 中确认依赖能导入。设置超时，用两个单元格检查内核和工作目录。第一格给变量赋值，第二格读取变量并输出工作目录。缺少依赖或 kernel 不可用时，报告具体问题并按已有授权准备。

编辑程序和 kernel 在同一次 Strong `process.run` 中运行。显式指定工作区范围并关闭网络。Full 模式下省略两项会使用 Host 范围。工具按进程意图审批。外层 `cwd` 相对于工作区，根目录可用 `.` 或省略。

```json
{
  "schema_version": 1,
  "argv": [".venv/bin/python", "-c", "<Python program>"],
  "cwd": ".",
  "timeout_ms": 300000,
  "filesystem_scope": "workspace",
  "network_scope": "denied"
}
```

将 Python 程序作为一个 argv 参数传入。先从原始 JSON 检查 cell ID，再用 `nbformat` 读取和校验；读取时可能自动补缺失 ID 或改写重复 ID，`NO_CONVERT` 不会关闭这些修复。

```python
from io import StringIO
import json
import nbformat

path = "/workspace/report.ipynb"
with open(path, encoding="utf-8") as file:
    source = file.read()
raw = json.loads(source)
cells = raw.get("cells") if isinstance(raw, dict) else None
if isinstance(cells, list) and all(isinstance(cell, dict) for cell in cells):
    cell_ids = [cell.get("id") for cell in cells]
    if any(not isinstance(cell_id, str) or not cell_id for cell_id in cell_ids) or len(cell_ids) != len(set(cell_ids)):
        raise ValueError("Notebook cell IDs must be non-empty and unique")

notebook = nbformat.read(StringIO(source), as_version=nbformat.NO_CONVERT)
if notebook.nbformat != 4:
    raise ValueError("Notebook format must be v4")
nbformat.validate(notebook)
kernel_name = notebook.metadata.get("kernelspec", {}).get("name")
if not kernel_name:
    raise ValueError("Notebook must declare a kernel name")
```

确认内核使用 Python 3。遇到缺失或重复的 ID、格式错误或不可用的内核时，报告具体问题，在授权范围内处理后继续。用 `cell.id` 定位单元格，只修改指定的 `source`。保留单元格数量、顺序、类型、ID、其他单元格的源码、自定义元数据和 Markdown 或 raw 单元格的附件。

用户要求执行时，按声明的规格启动新内核，按顺序运行代码单元格。`nbclient` 默认跳过空白源码和带 `skip-execution` 标签的单元格。若任务要求运行带该标签的单元格，将 `skip_cells_with_tag` 设为这个文件中未使用的标签。保留原元数据，报告实际执行范围。

在 `NotebookClient` 中设置错误处理、单格超时和启动超时，把内核工作目录传给 `execute`。

```python
from nbclient import NotebookClient

client = NotebookClient(
    notebook,
    kernel_name=kernel_name,
    timeout=60,
    startup_timeout=60,
    force_raise_errors=True,
    raise_on_iopub_timeout=True,
)
client.execute(cwd="/workspace")
```

这里的 `/workspace` 是 Strong 内的 kernel 工作目录，与外层相对的 `process.run` `cwd` 不同。根据 Notebook 的数据路径选择 kernel 工作目录，并确认 kernelspec 中的相对 argv 能从该目录启动。总运行期限由外层 `timeout_ms` 控制。

完成编辑和要求的执行后，再校验并写回目标文件。

```python
nbformat.validate(notebook)
nbformat.write(notebook, path, version=nbformat.NO_CONVERT)
```

执行或校验出错时报告失败，跳过写回。若写回失败或超时，检查目标文件并按需要从备份或 Git 恢复。运行代码单元格会更新 `outputs` 和 `execution_count`，也可能更新 cell `metadata.execution` 和 Notebook `metadata.language_info`。只编辑未重跑时，已有输出仍是旧结果。

核对修改后的源码、执行输出和保留的结构。内核和脚本直接写入工作区的文件不在受管回退范围内。需要撤销时使用项目备份或 Git。交付时报告文件、执行结果和产生的文件修改。

在 TUI 用 `/open --external report.ipynb` 将文件交给本地 Notebook 查看器，在查看器中定位 cell 并阅读内容和静态文本输出。涉及 widget 或其他 MIME 输出时，使用能呈现相应内容的查看器核对。
