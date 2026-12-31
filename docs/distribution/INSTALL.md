# 安装与首次运行

以下命令适用于 Linux 或 WSL 的 Bash。首次安装开发版 `0.0.0` 时，可以从源码构建。已有 Linux x86-64 候选包时，先[核验来源并解包](#candidate)。当前候选包未签名。

已有程序可直接[初始化项目](#init)。更换或移除程序前，请先按[更新与回退](#update)或[卸载步骤](#uninstall)保存数据。

## 1. 准备环境与程序

准备 GNU coreutils。项目的 Git 操作和隔离命令需要 `/usr/bin/git`、`/usr/bin/bwrap` 和 `/usr/bin/prlimit`。Strong 沙箱依赖 Linux 命名空间和挂载隔离，bubblewrap 须支持 `--disable-userns`、`--ro-bind-fd` 和 `--bind-fd`。安装后用 `codepursuit doctor` 检查主机是否支持。

WSL 中使用 Linux 工具链，将源码和工作项目放在 `/home/...` 等 Linux 路径。Windows 文件可以作为显式附件提供，盘符或 UNC 路径由 `wslpath` 转换。

<a id="build"></a>
### 从源码构建

项目源码仓库为 [WalnuTpz/CodePursuit](https://github.com/WalnuTpz/CodePursuit)。准备 Git、C 编译与链接环境，以及 `rust-toolchain.toml` 指定的 Rust **1.97.1** 和 Cargo。在仓库根目录构建程序并核对版本。

```bash
cargo build --release --locked &&
cd -- "${CARGO_TARGET_DIR:-target}/release" &&
./codepursuit --version &&
./codepursuit --help
```

依赖缓存齐全时可给构建命令加 `--offline`。若单独配置了构建路径或目标，请进入实际输出目录。核对 `Source checkout base` 后的提交号。本地构建还可能包含未提交的修改。

<a id="first-install"></a>
### 首次安装

在刚才显示版本和帮助的程序目录运行以下命令。它将 `./codepursuit` 安装到个人目录。目标已存在时会停止，保留原文件或链接。

```bash
bin="$HOME/.local/bin/codepursuit"
if [[ -e "$bin" || -L "$bin" ]]; then
  printf 'Already installed at %s. Check the existing installation.\n' "$bin" >&2
  false
else
  install -Dm755 ./codepursuit "$bin" &&
  export PATH="$HOME/.local/bin:$PATH" &&
  command -v codepursuit
fi
```

最后一行应为 `$HOME/.local/bin/codepursuit` 展开后的路径。要在新终端使用，将上面的 `export PATH` 命令加入 Bash 启动文件。

<a id="init"></a>
## 2. 在项目中初始化

**先用 `cd` 从程序目录切换到要处理的项目根目录。** 这里将成为默认工作区（Workspace）。请检查其中是否有不希望模型读取的文件，包括被 Git 忽略的认证文件。必要时准备一份只含获准内容的项目副本。

```bash
codepursuit init
```

依次选择模型服务（Provider）、填写账号可用的准确模型 ID、选择权限模式和规则来源。

- 权限处按 Enter 选择 `ask`。模型可直接读取和编辑工作区文件、运行禁网检查。交互式 Build 模式下还可以直接启动编码子任务，单独请求模型并可能计费。Host 命令可以访问宿主文件和网络，批准前请核对实际范围。
- 核对列出的个人及项目规则和 Skills。按 Enter 保持 `disabled`，暂不自动加载。选择 `agents` 会引入个人和项目的 `AGENTS.md` 及 Skill 元数据。

也可以跳过交互，直接指定选项。把 `YOUR_MODEL_ID` 换成账号可用的模型 ID。

```bash
codepursuit init --provider openai --model YOUR_MODEL_ID \
  --permission-mode ask --instruction-policy disabled
```

记下 `Created` 后的配置路径，核对 `Session database`、`Workspace` 和 `Provider`。初始化只在本机生成配置，保存凭据变量名。`Model ... (not verified)` 表示尚未请求模型。已有配置不会被覆盖，后续调整可用 `config set`。

初始化默认允许在 30 天内向所选服务发送请求。要缩短到 7 天，可在初始化时加 `--access-days 7`。专用地址、区域服务和 Custom 连接需要完整 JSON 配置，字段和示例见对应源码的 `docs/configuration.md`。

### 配置放在哪里

默认配置位于 `$XDG_CONFIG_HOME/codepursuit/workspaces/<key>/config.json`，数据库位于 `$XDG_DATA_HOME/codepursuit/workspaces/<key>/session.db`。XDG 根未设置为绝对路径时，分别使用 `$HOME/.config` 和 `$HOME/.local/share`。`<key>` 来自解析符号链接后的项目绝对路径。新配置权限为 `0600`，新状态目录为 `0700`。

从项目或子目录运行 `codepursuit` 及其 `run`、`new`、`resume`、`tui`、`doctor` 子命令，程序会向上查找最近的默认配置。要自行指定位置，可在初始化时传入 `--config`，选择工作区外的个人目录。

```bash
codepursuit init --config /absolute/config.json --provider openai --model YOUR_MODEL_ID \
  --permission-mode ask --instruction-policy disabled
```

这样生成的配置指向 `/absolute/config.json.db`。后续打开项目时请显式指定 `--config /absolute/config.json`。在其他目录初始化时，用 `--workspace /absolute/project` 指定项目根。

<a id="credentials"></a>
## 3. 设置凭据并做本地诊断

根据初始化时选择的服务，找到对应的密钥变量。

| `--provider` | 预置服务 | 默认环境变量 |
|---|---|---|
| `openai` | `api.openai.com` | `OPENAI_API_KEY` |
| `anthropic` | `api.anthropic.com` | `ANTHROPIC_API_KEY` |
| `gemini` | `generativelanguage.googleapis.com` | `GEMINI_API_KEY` |
| `deepseek` | `api.deepseek.com` | `DEEPSEEK_API_KEY` |
| `zai` | `api.z.ai` | `ZAI_API_KEY` |
| `kimi` | `api.moonshot.ai` | `MOONSHOT_API_KEY` |

以 OpenAI 为例，在 Bash 中单独执行下一行，按提示粘贴 API key 再回车。输入不会回显。使用其他服务时，请替换命令中两处变量名。

```bash
read -rsp 'OpenAI API key: ' OPENAI_API_KEY && export OPENAI_API_KEY
```

然后运行本地诊断。

```bash
printf '\n'
codepursuit doctor
```

导出的变量在当前 shell 及随后启动的子进程中有效。新终端需要重新提供，也可以让凭据管理器设置 `provider.credential_env` 指定的变量。

先看 `doctor` 选中的配置和所有 `FAIL` 项。核对 `provider.endpoint` 中的接收方和 `provider.egress` 中的许可期限。本地诊断不会向模型服务验证账号。

| 输出 | 怎样处理 |
|---|---|
| `FAIL provider.credential` | 检查当前终端导出的变量名是否和配置一致。换了终端后需要重新提供凭据 |
| `FAIL provider.egress` | 若提示 `Permission expired`，按下文的续期步骤处理 |
| `FAIL sandbox.strong` | 检查当前环境的 bubblewrap、命名空间和挂载支持。修复后重跑，直到 `sandbox.strong` 显示 `PASS` |
| `WARN session.open` | 若提示数据库尚未创建，首次打开会话会创建它。已有会话时请先核对配置和路径 |
| `WARN provider.capability` | 本地诊断不验证模型能力，即使成功探测过也显示此项。无需为清除提示重复探测 |

使用默认设置且项目依赖已就绪时，可以直接[开始任务](#start)。要改用其他变量名、续期、探测模型或配置工具链，先把 `Created` 后的实际路径填入下面的变量。

```bash
CODEPURSUIT_CONFIG_PATH='/absolute/path/printed/after/Created'
```

**改用其他变量名**时，先更新配置。以下示例将变量名改为 `MY_MODEL_KEY`。

```bash
codepursuit config set --config "$CODEPURSUIT_CONFIG_PATH" provider.credential_env MY_MODEL_KEY
```

单独执行下一行，按提示输入密钥。

```bash
read -rsp 'Provider API key: ' MY_MODEL_KEY && export MY_MODEL_KEY
```

再次检查指定配置。

```bash
printf '\n'
codepursuit doctor --config "$CODEPURSUIT_CONFIG_PATH"
```

### 续期与模型探测

许可到期后，程序会拒绝新的模型请求。仍可用 `codepursuit inspect --config "$CODEPURSUIT_CONFIG_PATH" SESSION_ID` 只读查看已保存的会话，也可导出和备份。核对 `provider.endpoint` 后，若决定继续向该服务发送请求，可将许可截止时间设为 30 天后。

```bash
codepursuit config set --config "$CODEPURSUIT_CONFIG_PATH" egress.expires_at_unix_ms "$(date -d '+30 days' +%s)000" &&
codepursuit doctor --config "$CODEPURSUIT_CONFIG_PATH"
```

确认 `provider.egress` 显示 `PASS` 后重开会话。

要查看本地连接配置，用 `codepursuit provider models --config "$CODEPURSUIT_CONFIG_PATH"`。要查询账号可用的模型，在交互界面输入 `/model`。要测试模型回复和工具调用，用 `codepursuit provider probe --config "$CODEPURSUIT_CONFIG_PATH"`，这会发送合成请求，可能计费。

### 为项目选择工具链

Strong 默认禁网，使用 `PATH=/usr/local/bin:/usr/bin:/bin` 和 `HOME=/tmp/codepursuit-home`。只用系统 Python 等程序时可跳过这一步。若项目依赖个人安装的 Rust 或 Node，请在首次创建会话前按需执行对应命令。工具链目录须位于可写工作区外。

```bash
codepursuit config set --config "$CODEPURSUIT_CONFIG_PATH" process_toolchains.rust "$(rustc --print sysroot)"
codepursuit config set --config "$CODEPURSUIT_CONFIG_PATH" process_toolchains.node /absolute/linux-node-version
```

Rust 路径应包含 `bin/rustc`、`bin/cargo` 和 `lib`。将 Node 示例路径换成含 `bin/node` 的目录。它们在沙箱中分别挂载到 `/toolchains/rust` 和 `/toolchains/node`，相应的 `bin` 目录会加入 PATH。

Cargo 项目还可配置 `process_toolchains.cargo_registry`，指向含索引和已解包源码的 registry 目录。沙箱内 Cargo 使用离线模式。先在获准的联网环境准备依赖，再在 Strong 中运行项目检查。Node 项目通常需要事先准备好 Workspace 内的依赖。最后再次运行 `doctor`，然后用项目自己的构建或测试确认依赖完整。

<a id="start"></a>
## 4. 开始任务并找回会话

在项目目录运行 `codepursuit` 打开全屏 TUI，或运行 `codepursuit run` 打开行式 CLI。全屏界面的标准输入和输出都要连接终端。发送任务时，对话和所需的项目上下文会发给配置的模型服务，可能计费。也可以直接传入一次性任务。

```bash
codepursuit run "阅读项目入口与测试配置，概括如何运行现有测试"
```

**不要把日志直接通过管道当作指令传给 `run`。** 管道中的多行文本算一次输入，以 `!` 开头时，后面的整段内容可能作为本地命令执行。用 `codepursuit run --attach-stdin '概括日志' < build.log` 将日志作为附件发送。

在交互终端逐条输入斜杠命令。用 `/status` 查看当前会话和模型，`/changes` 查看文件差异。全屏界面按 Ctrl+O、行式界面输入 `/tools` 查看工具详情，核对检查命令、工作目录和退出状态。

任务结束后，用 `/exit` 或 TUI 的 Ctrl+Q 保存草稿并退出。TUI 正在执行任务时按 Ctrl+Q 会请求中断。等待回答时，在回答框输入 `/exit` 并提交会把它作为答案发出。

运行 `codepursuit resume` 选择旧会话，或用 `codepursuit resume SESSION_ID` 直接打开。重开后先核对已保存的历史和草稿，处理待审批、待回答或需要恢复的事项。待发队列保持暂停，确认后用 `/queue send` 继续。要开始独立会话，用 `codepursuit new`，项目文件保持原状。

<a id="candidate"></a>
## 使用本地候选包

当前候选包面向 `x86_64-unknown-linux-gnu`。运行 `uname -m` 和 `getconf GNU_LIBC_VERSION`，对照这份包的架构和 glibc 要求。若启动时报 `GLIBC_… not found`，保留现有程序和数据，换用运行库匹配的主机或在本机从源码构建。

**解包前，独立核实来源提交号、目标平台、归档 SHA-256 和最新撤回通知。** 自行构建时使用当时核验过的记录。随包的 `.sha256` 文件只能检查一致性。来源无法确认、归档已撤回或核验失败时，停止安装，保留原程序和数据。已安装撤回版本时，暂停使用并按通知处理。

准备 Bash、GNU coreutils、tar 和 gzip。在可执行程序的 Linux 文件系统上，将归档与同名 `.sha256` 文件放在同一目录，在该目录打开 Bash。以下步骤在同一终端完成，摘要均用 64 个小写十六进制字符。

### 离线目标机已有核验记录

若已在可信机器上完成下述核验，包括要求的验签，带上同一归档、校验文件和核验记录即可。确认归档仍可使用，将**核验记录中的摘要**填入变量，直接[解包并核对版本](#解包并核对版本)。

```bash
verified_sha256='核验记录中的归档摘要'
```

<a id="local-verification"></a>
### 在本机对照源码核验

准备包含来源提交的可信 Git 仓库、Python 3.11+、Git、该提交指定的 Rust 工具链和 Cargo 依赖缓存。下面两种命令都会导出指定提交，离线比对包内记录、随包文档和依赖声明。静态核验不重建或运行包内程序。

根据验签要求选择一条命令，替换完整提交号、独立核实的摘要、脚本路径和归档名。脚本不查询公告。若有撤回通知，在 `&&` 前为每份已撤回归档追加一次 `--withdrawn-sha256 摘要`。成功后核对输出的来源提交号和归档摘要。

**当前未签名候选包**使用下方命令，输出会注明 `publisher signature: not checked`。若要求验签，请使用下一节的命令。

```bash
unset verified_sha256
revision='完整来源提交号'
expected_sha256='已核实的归档摘要'
python3 /absolute/path/to/codepursuit-source/scripts/verify_release.py \
  ./codepursuit-0.0.0-x86_64-unknown-linux-gnu.tar.gz \
  --expected-revision "$revision" --expected-sha256 "$expected_sha256" &&
verified_sha256="$expected_sha256"
```

<a id="publisher-signature"></a>
### 离线核验发布者签名

仅在发布者提供了签名时使用。除上节所需的仓库、工具链和缓存外，还需要可信的 `/usr/bin/gpgv`。通过独立渠道核对发布者公钥指纹和当前有效性。`gpgv` 信任环内所有公钥，不检查公钥是否过期或已撤销。请在归档目录外准备只含获准公钥的专用公钥环，用绝对路径指定。不要直接信任随包公钥或使用个人公钥环。

OpenPGP 分离签名须覆盖原始 `.sha256` 文件。文件只含一行，依次为归档摘要、两个空格、归档文件名和一个 LF 换行符。`.sha256.sig` 是示例签名文件名，请换成实际路径。

```bash
unset verified_sha256
revision='完整来源提交号'
expected_sha256='已核实的归档摘要'
archive=codepursuit-0.0.0-x86_64-unknown-linux-gnu.tar.gz
python3 /absolute/path/to/codepursuit-source/scripts/verify_release.py "$archive" \
  --expected-revision "$revision" --expected-sha256 "$expected_sha256" \
  --signature "$archive.sha256.sig" --trusted-keyring /absolute/path/to/publisher.gpg &&
verified_sha256="$expected_sha256"
```

核验通过会显示 `publisher signature: PASS (.sha256)`。只给一个验签参数、缺少验签工具或文件、签名不匹配时，脚本会在解包、重建和运行前停止。排查失败原因后，保留两个验签参数再试。

### 解包并核对版本

确认 `bundle` 与实际版本和目标一致。下面的命令会把归档复制到新目录，将副本的文件名和摘要与校验文件及 `verified_sha256` 比对，一致才解包。成功后会删除归档副本，显示版本和帮助，并进入程序目录。失败时停止安装。

```bash
bundle=codepursuit-0.0.0-x86_64-unknown-linux-gnu
archive="$bundle.tar.gz"
expected="$(cat -- "$archive.sha256")" &&
hash rm &&
stage="$(mktemp -d "$PWD/codepursuit.XXXXXXXX")" &&
(
  trap 'rm -rf -- "$stage"' EXIT
  cp -- "$archive" "$stage/" &&
  cd -- "$stage" &&
  actual="$(sha256sum -- "$archive")" &&
  if [[ "$actual" == "$expected" && "$actual" == "${verified_sha256:-}  $archive" ]]; then
    tar -xzf "$archive" &&
    rm -- "$archive" &&
    cd -- "./$bundle" &&
    ./codepursuit --version &&
    ./codepursuit --help &&
    trap - EXIT
  else
    printf '%s\n' 'Archive name or SHA-256 mismatch. Installation stopped.' >&2
    false
  fi
) &&
cd -- "$stage/$bundle"
```

核对版本输出第二行的 `Source archive` 与已确认的完整提交号及 `PROVENANCE.json` 中的 `source.revision` 一致。第三行列出 SQLite、Durable Event 和 Product config 版本。确认来源和格式后，继续[首次安装](#first-install)或[更新与回退](#update)。

### 离线查阅依赖声明

解包后直接打开 `THIRD_PARTY_NOTICES.txt`，无需联网或安装构建工具。开头列出 Cargo 依赖声明的许可和来源。搜索 `Appendix - Selected upstream materials` 可直接跳到附录，查看 `libsqlite3-sys`、`onig_sys`、`two-face` 三个包的许可、SQLite 和 Oniguruma 的相关声明，以及语法和主题资源的致谢。各包之间的依赖关系见 `SBOM.spdx.json`。

CodePursuit 采用 MIT 许可证，全文见源码仓库根目录的 `LICENSE`。当前候选包没有单独的项目 `LICENSE` 文件。要独立核对第三方声明附录，在有 Python 3.11+ 和 Cargo 缓存的机器上，进入 `source.revision` 对应的可信源码根目录，运行 `python3 scripts/inspect_notices.py`。

<a id="update"></a>
## 更新与回退

以下步骤适用于按本页命令装到 `$HOME/.local/bin/codepursuit` 的普通文件。若要并存两个版本，跳过替换，分别用程序的绝对路径启动。

**先关闭运行中的实例，用旧程序[备份会话](SCHEMA_MIGRATION.md#backup)。** 另存项目、Git 状态和隔离编码工作区，记下原配置路径和 `--version` 输出。若数据格式不同，为新程序另建配置和数据目录，保留原件。

进入已核对版本的新版程序目录。以下命令先保存原程序，成功运行新版的 `--version` 后才替换原路径。记下 `Previous version in` 后的回退目录。

```bash
bin="$HOME/.local/bin/codepursuit"
[[ -f "$bin" && ! -L "$bin" ]] &&
backup_bin="$(mktemp -d "$HOME/.local/bin/codepursuit-previous.XXXXXXXX")" &&
cp -p -- "$bin" "$backup_bin/codepursuit" &&
printf 'Previous version in %s\n' "$backup_bin" &&
install -m755 ./codepursuit "$backup_bin/next" &&
"$backup_bin/next" --version &&
mv -T -- "$backup_bin/next" "$bin"
```

更新失败时，先执行 `"$bin" --version` 核对当前程序。若已替换但无法正常使用，关闭新版，在同一终端执行下方命令。若已换终端，请先按记录重新设置 `bin` 和 `backup_bin`。

```bash
"$backup_bin/codepursuit" --version &&
mv -T -- "$backup_bin/codepursuit" "$bin" &&
"$bin" --version
```

这只切换程序。继续工作时选择原配置和与旧版匹配的数据，保留新版写过的数据。需要独立恢复时，按[恢复说明](SCHEMA_MIGRATION.md#restore)选新目录。

<a id="uninstall"></a>
## 保存数据与移除程序

关闭使用这组数据的实例。将示例中的配置路径换成实际值。备份和试恢复各用一个尚不存在的目录，放在主工作区、关联工作区和只读参考目录之外，与来源互不重叠。

```bash
codepursuit backup --config /absolute/config.json --output /absolute/new-backup &&
codepursuit restore --from /absolute/new-backup --output /absolute/new-restored-data &&
codepursuit sessions list --config /absolute/new-restored-data/config.json
```

确认列表中有要保留的会话。恢复目录中的 `config.json` 指向新数据，沿用原工作区身份。请另存项目、Git 状态、隔离编码工作区、环境凭据、个人规则和 Skills、尚未捕获的草稿附件及外部 MCP OAuth 存储。普通 `export` 只供阅读，不能用于恢复。

用 `command -v codepursuit` 确认手动安装的路径，只移除对应的程序文件。配置、项目、会话库和备份会保留。清理旧版本前，按更新时记录的路径核对，保留仍需用来读取历史数据的程序。

## 需要帮助时

运行 `codepursuit feedback` 查看带版本、来源和格式号的模板。命令只在本机打印草稿，不打开数据库或发送报告。需要中文时，在命令前加 `CODEPURSUIT_UI_LANGUAGE=zh`。

- 普通问题可在 [CodePursuit Issues](https://github.com/WalnuTpz/CodePursuit/issues) 搜索和反馈。只提供可公开的版本信息、固定错误码、退出码和虚构示例。若无法使用 Issues，请向软件提供方核实登记入口。
- 会话打不开时先保留原件，记下失败的子命令、现有格式号和程序要求的格式号。会话可读且需要补充材料时，先[预览最小诊断](SCHEMA_MIGRATION.md#export-delete)。
- 涉及漏洞、泄露或未经许可的操作时，暂停相关任务、限制分享并撤销已泄露的凭据。用 `codepursuit feedback --private` 查看私密模板。单独向维护者或软件提供方核实处理人和可见范围，确认前将草稿留在本机。请勿将详情贴到问题区。
