# 15 分钟上手，在自己的电脑上用自己的数据

[English](first-run.md) · [日本語](first-run.ja.md) · 简体中文

保存三份虚构笔记，用 Agent 生成摘要，然后重启守护进程，取回笔记和摘要并再次提问。
开始前，请将 `mistl` 加入 `PATH`，准备好本仓库的副本，以及一个已启动、可调用聊天模型的 OpenAI 兼容端点。
使用 Ollama 时，请先准备好模型。使用托管服务时，需要该服务的 HTTPS 基础 URL、模型 ID 和 API 密钥。

从仓库根目录开始，在同一个 sh 会话中完成以下步骤，也可以使用[非交互脚本](#非交互脚本)，其中提供 PowerShell 版本。
指南使用独立实例和虚构笔记。使用本机回环端点时，模型请求留在本机。使用托管服务时，请求摘要的虚构笔记会发送给该服务。

## 1. 保存虚构笔记（4 分钟）

```sh
demo=$(mktemp -d "${TMPDIR:-/tmp}/mistl-first-run.XXXXXXXX")
mkdir "$demo/notes"
cp examples/first-run/*.md "$demo/notes/"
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

## 2. 连接自己的模型（4 分钟）

将两条命令中的 `<model-id>` 替换为端点提供的准确模型 ID。示例使用 Ollama 的本机回环地址。
如果使用其他服务，请改用它指定的 OpenAI 兼容基础 URL，例如以 `/v1` 结尾的地址。此操作只替换本次体验实例的提供商列表。

```sh
first_run config set ai.providers '[{"id":"first-run-http","label":"First run","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["<model-id>"]}]'
first_run config set ai.default_ref '{"provider_id":"first-run-http","model":"<model-id>"}'
```

如果服务需要密钥，请打开第 1 步输出的控制面板 URL，在 AI 的连接列表中打开 **First run** 卡片，在 **API key** 中输入自己的密钥并按 Enter 保存。
有关字段说明，参见 [AI 配置参考](ai-config.md#user-configuration)。

MISTL 的外部连接开关也控制本机 AI。开启后，重复运行 `daemon status`，直到 `network.state` 为 `on`。
切换会短暂重启该实例，并允许已配置的网络服务运行。

```sh
first_run network on
first_run daemon status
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

## 3. 生成并保存摘要（3 分钟）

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

## 4. 重启、取回文件并再次提问（4 分钟）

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
`store ls` 显示四项的 CID、文件名、大小和存入时间。每次 `store get` 都会显示 `saved ... to ...`，摘要内容一致时 `cmp` 没有输出。
新启动的 Agent 会回答，周六先给花盆制作新标签。

**遇到问题时。** 重启超时，请查看 `first_run daemon status`。文件找不到时，请确认仍在使用同一个实例，并在 `store ls` 中核对 CID 和文件名。
如果 Agent 无法回答，请检查 `first_run ai status`，若 `serving` 为 `null`，重新运行 `first_run ai serve start`。

## 可选。询问 tc-note 中的虚构笔记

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

## 试用目标和观察清单

目标是 **5 位首次使用者中至少 4 位** 在 **15 分钟内** 完成第 1–4 步，并且其中**至少 3 位**在下一周再次使用这套流程。
从可执行文件和模型准备就绪时开始计时。

- [ ] 记录参与者代号、操作系统、shell、端点类型和开始时间。
- [ ] 记录在外部连接关闭时获得三个笔记 CID 的时间。
- [ ] 记录确认 API 开始监听、保存可用摘要并获得 CID 的时间。
- [ ] 记录重新启动后恢复文件和 Agent 再次回答的时间。
- [ ] 记录耗时、卡住的位置和提供的帮助，省略 API 密钥和笔记内容。
- [ ] 在下一周确认是否复用流程以及用于什么场景。
