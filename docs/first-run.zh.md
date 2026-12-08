# 15 分钟上手，在自己的电脑上用自己的数据

[English](first-run.md) · [日本語](first-run.ja.md) · 简体中文

保存三份虚构笔记，用自己的模型生成摘要，然后重启守护进程，取回笔记和摘要并再次提问。
开始前，请按[安装](../README.zh.md#安装)获取 `mistl` 并加入 `PATH`，确认 `mistl --version` 可以运行。
如果是通过 `mistl install` 加入的，请先打开新的终端。还需要启动一个可调用聊天模型的 OpenAI 兼容端点。MISTL 不会下载模型。
使用 Ollama 时，请先装好模型。使用托管服务时，需要该服务的 HTTPS 基础 URL 和 API 密钥。

主要步骤是[在控制面板中完成](#在控制面板中完成)。[在命令行中完成](#在命令行中完成)的步骤和[非交互脚本](#非交互脚本)用 Agent 完成同样的流程，需要与本指南同一版本的仓库副本（包含示例笔记和脚本）和模型 ID。
使用本机回环端点时，模型请求留在本机。使用托管服务时，虚构笔记和摘要会发送给该服务。

## 在控制面板中完成

### 1. 打开 AI → 任务

启动 MISTL，打开它显示的控制面板 URL。

```sh
mistl daemon start
```

如果想与平时使用的实例分开试用，可以改用 `mistl --instance first-run --state-dir <空目录> --no-tray daemon start` 启动另一个实例，并打开它显示的 URL。
在侧边栏打开 **AI**，再打开 **任务** 选项卡。

### 2. 设置第一个模型

未设置默认模型时，会显示 **设置第一个模型** 卡片。

1. 在 **添加连接** 下点击 **+ 添加连接**，输入名称和 **Base URL**。本机的 Ollama 使用 `http://127.0.0.1:11434/v1`。
   托管服务还需要输入 API 密钥。最后点击 **添加**。
2. 如果卡片显示 **外部连接已关闭**，请阅读 MISTL 为什么需要开启它，以及开启后会发生什么。
   点击 **显示开关位置** 会指向页面顶部的 **External connections**（外部连接）开关。请自己开启，并等到显示 ON。
   实例会短暂重启。MISTL 不会自动开启。
3. 在 **选择模型** 下从列表中选择模型，点击 **使用此模型**。

**遇到问题时。** 卡片会说明哪一步失败以及下一步操作。
**无法连接到** 表示服务器没有运行，或 Base URL 有误。请检查这两项；如果是托管服务，还要在 **AI → 连接** 中检查密钥，然后点击 **重试**。
**模型列表为空** 表示服务器上没有安装或加载模型。装好模型后点击 **重试**。
两种情况下，都可以在 **模型 ID** 中输入准确的 ID，然后点击 **使用此模型 ID**。

### 3. 用示例笔记试用

在同一选项卡的 **用示例笔记试用** 中按顺序操作。

1. **保存示例笔记** 将三篇虚构笔记保存到存储。外部连接关闭时也可用。
2. **生成摘要并保存** 请默认模型生成摘要并保存。如果连接不在本机上，会显示提示，说明哪个服务会收到笔记和摘要。
   勾选 **将虚构笔记发送到 …** 后才能继续。
3. **重启 MISTL** 重启实例。页面可能会重新加载。
4. **恢复并再次提问** 从存储读回四个文件，并向模型询问周六的第一项任务。

**预期结果。** 完成的步骤会显示勾号。文件名为 `mistl-sample-desk-garden.md`、`mistl-sample-reading-corner.md`、`mistl-sample-weekend-plan.md` 和 `mistl-sample-summary.md`。
恢复后，每个文件都标为 **一致**，回答会说周六先给花盆制作新标签。

**遇到问题时。** **… 的模型没有返回回复** 表示需要检查模型 ID、模型是否已加载或密钥。可以使用 **重试**、**打开连接** 或 **选择其他模型**。
示例可以随时重新运行。再次保存笔记不会产生重复。每次生成的摘要都会另存一份，恢复时使用最新的一份。不会更改你的其他文件和 AI 设置。

## 在命令行中完成

从仓库根目录开始，在同一个 sh 会话中完成以下步骤，也可以使用[非交互脚本](#非交互脚本)。
在 Windows 上，请用 Git Bash 等 sh 完成带编号的步骤；没有 sh 时，用 PowerShell 7.4 或更高版本运行脚本。
这些步骤使用独立实例和虚构笔记。

### 1. 保存虚构笔记（4 分钟）

```sh
demo=$(mktemp -d "${TMPDIR:-/tmp}/mistl-first-run.XXXXXXXX")
mkdir "$demo/notes"
cp examples/first-run/*.md "$demo/notes/"
printf 'first-run files: %s\n' "$demo"
first_run() { mistl --instance first-run --state-dir "$demo/state" --no-tray "$@"; }

first_run autostart disable
first_run daemon start
first_run network status
cd "$demo/notes"
garden_cid=$(first_run store put desk-garden.md)
reading_cid=$(first_run store put reading-corner.md)
weekend_cid=$(first_run store put weekend-plan.md)
printf '%s\n' "$garden_cid" "$reading_cid" "$weekend_cid"
```

**预期输出。** 启动时会显示守护进程状态和控制面板 URL。外部连接状态为 `"state": "off"`。
每次 `store put` 都返回一个以 `b` 开头的内容标识符 CID。保留当前 shell 会话，以便稍后使用这些 CID。

**遇到问题时。** 运行 `mistl --version` 和 `first_run daemon status`，并确认当前目录中有三份 Markdown 文件。
如果该目录的守护进程已经运行，在 `daemon status` 响应后继续。这里使用的 `store put` 在外部连接关闭时也可用。

**关闭了 shell 时。** 在仓库根目录，将输出的 `first-run files` 路径设为 `demo='...'`，并重新运行 `first_run() { ... }` 这一行。
`first_run store ls` 会同时列出 CID 和文件名，请重新设置 `garden_cid=...` 等变量后继续。

### 2. 连接自己的模型（4 分钟）

将两条命令中的 `<model-id>` 替换为端点提供的准确模型 ID。示例使用 Ollama 的本机回环地址。
Ollama 的模型 ID 是 `ollama list` 的 `NAME` 列；其他服务的模型 ID 是基础 URL 下 `/models` 返回的 `id`。
如果使用其他服务，请改用它指定的 OpenAI 兼容基础 URL，例如以 `/v1` 结尾的地址。此操作只替换本次体验实例的提供商列表。

```sh
first_run config set ai.providers '[{"id":"first-run-http","label":"First run","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["<model-id>"]}]'
first_run config set ai.default_ref '{"provider_id":"first-run-http","model":"<model-id>"}'
```

如果服务需要密钥，请打开第 1 步输出的控制面板 URL，在 AI 的连接列表中打开 **First run** 卡片，在 **API key** 中输入自己的密钥并按 Enter 保存。
有关字段说明，参见 [AI 配置参考](ai-config.md#user-configuration)。

MISTL 的外部连接开关也控制本机 AI。切换会短暂重启该实例，并允许已配置的网络服务运行。
下面第二行每秒检查一次 `daemon status`，直到 `network.state` 为 `on`。如果 30 秒后仍未返回，按 Ctrl+C 停止，并查看 `first_run daemon status`。

```sh
first_run network on
until first_run daemon status 2>/dev/null | grep -q '"state": "on"'; do sleep 1; done
first_run network status
```

```sh
first_run ai serve start
first_run ai status
```

**预期输出。** 两条配置命令都显示 `"saved": true`。外部连接开启后，`ai serve start` 显示 `"serving": true`
和一个本机回环 `listen` 地址。`ai status` 的 `serving` 字段显示该地址。独立实例可能使用与默认实例不同的端口，Agent 会自动找到它。

**遇到问题时。** 如果状态是 `restarting` 或守护进程暂时没有响应，稍等后重试 `daemon status`。
如果 `serving` 为 `null`，请确认外部连接已开启，再运行 `ai serve start` 查看是否有绑定错误。
模型调用失败时，检查上游是否运行，并核对基础 URL、模型 ID 和所需密钥。`ai status` 用于确认本地 API 正在监听，下一步会实际调用模型。

### 3. 生成并保存摘要（3 分钟）

```sh
first_run agent --approval ask -p '用 read_file 读取 desk-garden.md、reading-corner.md 和 weekend-plan.md。用中文写三条 Markdown 摘要，包含周六要先完成的事。只返回摘要。' > "$demo/summary.md"
cat "$demo/summary.md"
```

看到可用的摘要后，将它保存并保留 CID。

```sh
summary_cid=$(first_run store put "$demo/summary.md")
printf '%s\n' "$summary_cid"
```

**预期输出。** `summary.md` 包含 Agent 的 Markdown 摘要，其中提到周六先给花盆制作新标签。
`store put` 返回摘要的 CID。工具活动和模型错误会显示在终端。

**遇到问题时。** 确认当前目录中有三份笔记，然后查看 Agent 的错误并检查第 2 步的设置。
如果模型无法调用 `read_file`，可加上 `--tool-mode prompt` 重试，或换用支持工具调用的聊天模型。确认摘要内容后再保存。

### 4. 重启、取回文件并再次提问（4 分钟）

```sh
first_run daemon restart
first_run store ls
first_run store get "$garden_cid" --output "$demo/restored/desk-garden.md"
first_run store get "$reading_cid" --output "$demo/restored/reading-corner.md"
first_run store get "$weekend_cid" --output "$demo/restored/weekend-plan.md"
first_run store get "$summary_cid" --output "$demo/restored/summary.md"
cmp "$demo/summary.md" "$demo/restored/summary.md"

cd "$demo/restored"
first_run agent --approval ask -p '用 read_file 读取恢复后的 summary.md 和 weekend-plan.md。周六先做什么？请用一句中文回答。'
```

**预期输出。** `daemon restart` 等待新进程启动，返回 `"restarted": true` 和新的 PID。
`store ls` 显示四项的 CID、文件名、大小和存入时间。每次 `store get` 都会显示 `saved ... to ...`，并在需要时创建 `restored` 目录。摘要内容一致时 `cmp` 没有输出。
新启动的 Agent 会回答，周六先给花盆制作新标签。

**遇到问题时。** 重启超时，请查看 `first_run daemon status`。文件找不到时，请确认仍在使用同一个实例，并在 `store ls` 中核对 CID 和文件名。
如果 Agent 无法回答，请检查 `first_run ai status`，若 `serving` 为 `null`，重新运行 `first_run ai serve start`。

### 可选。询问 tc-note 中的虚构笔记

在 tc-note 中创建一份虚构笔记，然后运行 `first_run mcp pair`。将配对码粘贴到应用的**设置 → Agent 工具**中，
并在终端中确认来源和工具列表。

```sh
first_run mcp status
first_run agent --mcp --mcp-allow tc-note --approval ask -p '使用 tc-note 的只读工具，列出虚构笔记的标题。'
```

**预期输出。** `mcp status` 显示 `tc-note` 已连接且有可用的只读工具。Agent 返回笔记标题。

**遇到问题时。** 保持 tc-note 打开，用 `mcp status` 检查连接和工具列表。守护进程重启后，请在应用中解除配对并重新配对。
参见 [MCP 配对指南](mcp.md#pair-a-browser-provider)。

手动体验结束后，运行 `first_run daemon stop`。文件保留在 `$demo` 中。如果配置了托管密钥，它也会保存在实例配置中。
用完示例文件后，可以清除密钥或删除该目录。
停止守护进程后，用 `cd` 回到仓库根目录并运行 `rm -rf "$demo"`，即可删除包括实例状态在内的全部文件。

## 非交互脚本

设置端点和准确的模型 ID，然后从仓库根目录运行。sh 版本需要 Python 3，PowerShell 版本需要 7.4 或更高版本。

```sh
export MISTL_FIRST_RUN_BASE_URL='http://127.0.0.1:11434/v1'
export MISTL_FIRST_RUN_MODEL='<model-id>'
sh scripts/first-run.sh
```

```powershell
$env:MISTL_FIRST_RUN_BASE_URL = 'http://127.0.0.1:11434/v1'
$env:MISTL_FIRST_RUN_MODEL = '<model-id>'
pwsh -NoProfile -NonInteractive -File scripts/first-run.ps1
```

如果提供商需要密钥，请通过常用的密钥加载方式设置 `MISTL_FIRST_RUN_API_KEY`。
两个脚本都会配置新实例，在外部连接关闭时保存笔记，然后开启连接以运行 Agent。脚本会比对四份恢复的文件与原文件，并在结束时停止守护进程。
终端会显示保存 CID、摘要、恢复的文件、再次提问的答案和实例状态的目录。使用过密钥时，请将该目录保持为私有。
如果脚本失败，请查看终端输出和该目录中的守护进程日志。
