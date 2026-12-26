# 首次使用指南

[English](first-run.md) · [日本語](first-run.ja.md) · 简体中文

> **本指南适用于测试版。** 稳定版 v0.3.0 中没有模型设置卡片和 `mistl diag`。
> 使用稳定版时，请改为按照[试用稳定版](try-stable.zh.md)操作。

启动守护进程，设置默认模型，然后逐项检查各个功能。
请从预发布版 [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) 下载适合你平台的可执行文件，把它作为 `mistl` 使用，并确认 `mistl diag --help` 可以运行。
使用 AI 时，还需要一个正在运行、带有聊天模型的 OpenAI 兼容端点。不使用 AI 时，请跳过第 2 步。
如果想不依赖其他服务器进行对话，请参阅[本地 AI](lm.md)（英文）。

## 1. 启动守护进程

```sh
mistl daemon start
```

打开最后一行 `dashboard:` 之后的 URL。之后可用 `mistl ui` 重新打开控制面板。
如果想与平时使用的实例分开试用，请在每条命令的 `mistl` 之后加上
`--instance <名称> --state-dir <空目录> --no-tray`。

外部连接一开始为 **OFF**。存储和控制面板只在本机即可使用。
聊天、隧道、AI 网络以及与其他电脑共享需要将其打开。
请使用控制面板顶部的 **外部连接** 开关，或运行 `mistl network on`。切换时实例会短暂重启。

为了让他人识别你，请在 **概览 → 个人资料** 中设置显示名称，
或运行 `mistl profile set display_name <名称>`。

## 2. 设置第一个模型

打开 **AI → 任务**。未设置默认模型时，会显示 **设置第一个模型** 卡片。

1. 在 **添加连接** 中按下添加连接按钮，输入名称和 **Base URL**。本机的 Ollama 使用 `http://127.0.0.1:11434/v1`。
   托管服务还需要输入 API 密钥。最后按 **添加**。
2. 如果卡片提示外部连接为 OFF，请打开页面顶部的 **外部连接** 开关，并等待它显示 ON。
   实例会短暂重启。即使模型在本机，AI 也需要开启此开关。
3. 在 **选择模型** 中选择一个模型并确认使用。

无法连接表示服务器未运行，或 Base URL 有误。模型列表为空表示服务器上没有安装或加载模型。
修正后重试，或在 **模型 ID** 中输入准确的 ID。

也可以使用命令行。请替换 `<model-id>`。此命令会替换该实例的提供商列表。

```sh
mistl config set ai.providers '[{"id":"local","label":"Local","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["<model-id>"]}]'
mistl config set ai.default_ref '{"provider_id":"local","model":"<model-id>"}'
mistl network on
```

请在控制面板中输入 API 密钥，以免留在 shell 历史中。全部设置见 [AI 配置参考](ai-config.md#user-configuration)。

## 3. 逐项检查功能

打开 **诊断**，在要检查的功能上按 **开始检查**，也可以使用命令行。各项检查互不依赖。

| 检查 | 命令 | 内容 |
| --- | --- | --- |
| 存储 | `mistl diag storage` | 写入一小块随机数据，读回核对后删除。外部连接为 OFF 时也可使用 |
| AI 推理 | `mistl diag ai [--model <id>]` | 向默认或指定的模型发送一条简短的固定消息。托管服务可能会收费 |

检查未通过时，会显示原因和原始错误。命令以 JSON 输出结果，未通过时返回非零退出码。
如需更多信息，请在 **诊断** 中启用开发者模式，查看守护进程的调试日志。

## 下一步

- 保存和取回文件：[CLI 参考](cli.md)
- 在其他应用中使用模型：`mistl ai serve start`（[本地 API](ai-config.md)）
- 在终端中处理文件和使用工具：[`mistl agent`](cli.md#terminal-ai-agent)
- 与其他电脑共享本机端口：`mistl tunnel invite <端口>`（[隧道邀请链接](tunnel-invite.md)）
- 发布静态网站或游戏：`mistl upload ./dist`（[网站](web.md)）
