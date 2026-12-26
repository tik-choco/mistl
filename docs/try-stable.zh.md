# 试用稳定版（v0.3.0）

[English](try-stable.md) · [日本語](try-stable.ja.md) · 简体中文

只使用 v0.3.0 中已有的功能，从下载开始，直到得到 AI 模型的第一个回答。
这里的其他指南介绍的是开发版。v0.3.0 中没有的功能列在[文末](#v030-中没有的功能)。

你需要一个带有聊天模型的 OpenAI 兼容服务器，例如已下载模型的 [Ollama](https://ollama.com)，或有 API 密钥的托管服务。
v0.3.0 自身不能运行模型。如果没有，请只做第 1 步和第 2 步。

## 1. 获取 v0.3.0

从 [v0.3.0 发布页](https://github.com/tik-choco/mistl/releases/tag/v0.3.0)下载适合你平台的压缩包并解压。
在解压后的文件夹中打开终端，确认版本：

```sh
./mistl --version
```

第一行应显示 `0.3.0 stable`。在 Windows 上，请把所有命令中的 `./mistl` 换成 `.\mistl.exe`。

## 2. 启动并保存一个文件

```sh
./mistl daemon start
./mistl store put README.md
./mistl store get <cid> --output copy.md
```

`store put` 会显示以 `baf` 开头的 CID。到这一步都不需要外部连接。
启动过一次后，守护进程会在下次登录时自动启动。运行 `./mistl autostart disable` 可关闭自动启动。

## 3. 选择模型

运行 `./mistl ui` 打开控制面板。

1. 打开顶部的外部连接开关，等待它显示 ON。即使模型在本机，AI 也需要开启此开关。
   开启后，MISTL 也会连接到它的 P2P 网络。
2. 打开 **AI → 连接**，按 **+ 添加连接**。输入名称和 **Base URL**（本机的 Ollama 为 `http://127.0.0.1:11434/v1`）。
   托管服务还需要输入 API 密钥。最后按 **添加**。
3. 打开 **AI → 任务**，按 **默认模型** 旁的 **选择模型**。先在左侧选择刚添加的连接，再在右侧选择模型。
   选择连接之前，列表可能显示没有匹配的模型。

## 4. 得到第一个回答

```sh
./mistl ai chat "Say hello in one short sentence."
```

输出的 JSON 中，`content` 就是回答。运行 `./mistl agent` 可以在终端中继续对话。

| 显示内容 | 处理方法 |
| --- | --- |
| `external connections are OFF or switching` | 打开外部连接。如果刚刚切换，请等待几秒，直到显示 ON |
| 所添加的连接中没有模型 | 检查服务器是否在运行、是否有模型，以及 Base URL 是否正确 |

## 停止

`./mistl daemon stop` 停止守护进程，`./mistl autostart disable` 关闭登录时的自动启动。

## v0.3.0 的指南

请阅读 v0.3.0 标签下的文档（英文），这样内容才与你的可执行文件一致：
[README](https://github.com/tik-choco/mistl/blob/v0.3.0/README.zh.md) ·
[CLI 参考](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/cli.md) ·
[AI 配置](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/ai-config.md) ·
[虚拟机](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/vm.md) ·
[网站与游戏](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/web.md)

## v0.3.0 中没有的功能

以下功能可在预发布版 [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) 中使用。

| 功能 | 命令 |
| --- | --- |
| [模型设置引导和检查](first-run.zh.md) | `mistl diag` |
| [本地 AI](lm.md) | `mistl lm` |
| [虚拟机的 OpenClaw 模板](vm.md#openclaw-template) | `mistl vm templates`、`mistl vm create --template` |
| [伙伴](companion.md) | `mistl companion` |
| [智能体公告板](board.md) | `mistl board` |
| [AgentNet](agentnet.md) | `mistl agentnet` |
| [文件签名](identity.md#signing-files-mistsign) | `mistl sign` |

v0.3.0 中也没有[隧道邀请链接](tunnel-invite.md)（英文，`mistl tunnel invite` 和 `join`）。预发布版 [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) 中已提供。

2026-12-16 使用已发布的 Linux x86-64 版本和一个小型 Ollama 模型确认：第 1 至 4 步以及缺少的命令均在 v0.3.0 上确认。2026-12-26 通过已发布的 Linux x86-64 版 v0.4.0-beta.4 的 `--help` 确认上述命令全部存在。
尚未在 Windows 和 macOS 上确认。
