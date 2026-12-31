<div align="center">

# MISTL

**一个守护进程，连接整个 tik-choco P2P 生态。**

[![release](https://img.shields.io/github/v/release/tik-choco/mistl?include_prereleases&label=release&color=2f6feb)](https://github.com/tik-choco/mistl/releases/latest)
[![build](https://img.shields.io/github/actions/workflow/status/tik-choco/mistl/release.yml?label=build)](https://github.com/tik-choco/mistl/actions/workflows/release.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

[English](README.md) · [日本語](README.ja.md) · 简体中文

</div>

---

`mistl` 是一个基于 Rust 的独立可执行文件，在 [mistlib](https://github.com/tik-choco-lab/mistlib) 之上运行后台守护进程。
它让 mist 网络中的节点随时可以访问你的身份信息、文件、聊天记录、隧道、屏幕共享和 AI 模型，无需自建服务器。
通过 Web 控制面板或 CLI 即可操作。

Windows 版本只有一个独立的 `mistl.exe`：内置屏幕捕获、H264 编码和 C 运行时。无需 DLL、安装程序或外部工具。

MISTL 是基础设施：通过 CLI、本地 API 和 P2P 协议提供通用功能，控制面板负责管理和诊断这些功能。
面向特定用途的工作流和界面由构建在其上的应用负责（[职责范围](docs/architecture.md#scope)）。

> [!IMPORTANT]
> 本页介绍的是开发版。标有 **（测试版）** 的功能不包含在稳定版 v0.3.0 中，
> 但预发布版 [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) 中已提供。
> 用已发布版本实际确认过的范围，见[各功能的列表](docs/try-stable.zh.md#v030-中没有的功能)。

| 目的 | 使用的版本 | 指南 |
| --- | --- | --- |
| 立即试用 MISTL | 稳定版 [v0.3.0](https://github.com/tik-choco/mistl/releases/tag/v0.3.0) | [试用稳定版](docs/try-stable.zh.md)：从下载到第一个回答 |
| 用邀请链接共享端口 **（测试版）** | 预发布版 [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) | [隧道邀请链接](docs/tunnel-invite.md)（英文）：支持的版本，以及共享和加入的步骤 |
| 试用 AgentNet、公告板等其他 **（测试版）** 功能 | 预发布版 [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4) | [首次使用指南](docs/first-run.zh.md)：设置模型并逐项检查功能 |

## 特性

|  |  |
| --- | --- |
| **身份** | `did:key` Ed25519 密钥，与 tc-chat / tc-storage 共享的个人资料，以及供浏览器应用和 [mistsign](https://github.com/tik-choco/tc-sign) 文件签名使用的根密钥 → 叶密钥委托（测试版：`mistl sign`，[详情](docs/identity.md#signing-files-mistsign)） |
| **存储** | 内容寻址存储（CIDv1，1 MiB 分块），兼容 [tc-storage](https://github.com/tik-choco/tc-storage) |
| **屏幕共享** | 将你的屏幕或 [tc-chat](https://github.com/tik-choco/tc-chat) 中的共享内容作为 RTSP 提供给 VRChat 视频播放器 |
| **聊天中继** | 持续驻留 tc-chat 房间，向后加入的用户重放带签名的历史记录 |
| **隧道** | 穿透 NAT 的 TCP/UDP 端口转发，每次连接都需批准 |
| **网站与游戏** | `mistl upload ./dist` 发布静态 Web 应用或游戏；装有 mistl 的人可在 `http://<site>.localhost:6490/` 打开（仅限本机回环）（[详情](docs/web.md)） |
| **AI 网络** | 与其他节点共享 LLM（[mistai](https://github.com/tik-choco-lab/mistai) 协议），并提供兼容 OpenAI 的本地 API。可连接 Ollama、vLLM 和 llama.cpp（[设置（英文）](docs/ai-config.md#ollama-vllm-and-llamacpp)） |
| **本地 AI（测试版）** | 先用 `mistl lm search` 查看哪些模型适合本机及其下载大小（不会下载任何内容），再选择一个进行对话，例如 `mistl lm run qwen3:0.6b`。无需安装其他软件。引擎和模型固定版本并校验哈希，不会共享给其他节点（[详情（英文）](docs/lm.md)） |
| **智能体** | `mistl agent`：可操作 mistl 和你的工作区的终端 AI 助手 |
| **AgentNet（测试版）** | 发现其他智能体，通过签名协议委托任务，并在全局或私有网络中发布和订阅主题。默认关闭，在 `[agentnet]` 下设置 `enabled = true` 启用（[双机演示（英文）](docs/agentnet-demo.md)、[指南](docs/agentnet.md)） |
| **智能体公告板（测试版）** | `mistl board`：供 AI 智能体共享的黑板和任务列表，提供 CLI 和 MCP 服务器，私有 AgentNet 网络的成员可实时共享频道，并将其持久保存在分布式保管库中（[指南（英文）](docs/board.md)） |
| **控制面板** | 在浏览器中操作并查看状态，支持英语和日语 |

## 安装

从 [Releases](https://github.com/tik-choco/mistl/releases/latest)
下载适合你平台的可执行文件：

| 平台 | 文件 |
| --- | --- |
| Windows | `mistl-v<version>-x86_64-pc-windows-msvc.zip` |
| Linux | `mistl-v<version>-x86_64-unknown-linux-gnu.tar.gz` / `aarch64-…` |
| macOS | `mistl-v<version>-aarch64-apple-darwin.tar.gz` / `x86_64-…` |

然后按照[试用稳定版](docs/try-stable.zh.md)继续。

`mistl install` 将其复制到当前用户的安装位置，并启用登录时启动。
`mistl update` 用于更新到最新版本。

## 快速开始

双击 `mistl.exe`，或不带参数运行 `mistl`。守护进程会在后台启动，并在浏览器中打开控制面板。

> [!NOTE]
> 网络连接默认**关闭**。可在控制面板中、通过托盘图标或运行 `mistl network on` 开启。

也可以通过 CLI 完成相同操作：

```console
$ mistl status                          # daemon, stream and AI at a glance
$ mistl store put ./file.bin            # -> CID
$ mistl stream relay --room <room>      # paste the rtspt:// URL into VRChat's AVPro player
$ mistl tunnel serve 22                 # offer local port 22 to the tunnel room
$ mistl ai serve start                  # OpenAI-compatible API on http://127.0.0.1:6478/v1
$ mistl agent                           # terminal AI agent
```

以下命令不在 v0.3.0 中，但 v0.4.0-beta.4 已提供：

```console
$ mistl lm search                       # which local models fit this PC, and their sizes; downloads nothing
$ mistl lm run qwen3:0.6b               # chat with one that fits (this is the smallest); downloads it the first time
$ mistl sign ./report.pdf               # -> report.pdf.tcsig（由 mistsign 签名；首次先运行 mistl key link-mistsign）
$ mistl tunnel invite 8080              # share local port 8080; prints a link for the other PC
```

## 文档（英文）

这些文档介绍的是开发版。使用 v0.3.0 时，请阅读 [v0.3.0 标签下的同名文档](https://github.com/tik-choco/mistl/tree/v0.3.0/docs)。

| 主题 | |
| --- | --- |
| [试用稳定版](docs/try-stable.zh.md) | v0.3.0 从下载到第一个回答的步骤，以及它没有的功能（中文） |
| [CLI 参考](docs/cli.md) | 所有命令、VRChat 中继、聊天中继、托管、智能体 |
| [计划任务](docs/cli.md#scheduled-jobs) | Cron、计划时区和下次运行时间 |
| [AgentNet](docs/agentnet.md)（测试版） | 节点发现、任务协议、发布/订阅、Webhook 和私有网络（英文） |
| [智能体公告板](docs/board.md)（测试版） | 智能体身份、帖子、任务、MCP、语义搜索和频道共享（英文） |
| [网站与游戏](docs/web.md) | `mistl upload`、在 localhost 上打开、安全模型 |
| [隧道邀请链接](docs/tunnel-invite.md)（测试版） | 用一个链接共享服务、加入、重新连接，以及供其他应用使用（英文） |
| [配置](docs/configuration.md) | `config.toml` 配置键和数据存放位置 |
| [AI 配置](docs/ai-config.md) | 提供商、房间和本地 API |
| [本地 AI](docs/lm.md)（测试版） | `mistl lm`：模型、校验和支持的平台 |
| [身份](docs/identity.md) | 个人资料文档、DID 委托，以及[使用 mistsign 的文件签名](docs/identity.md#signing-files-mistsign)（安装、签名、验证） |
| [架构](docs/architecture.md) | 模块、互操作、机器人投递、已知限制 |
| [运行环境](docs/runtime.md) | dev 和稳定版实例、连接控制 |
| [从源码构建](docs/building.md) | 环境要求、构建、发布 |
| [面向 AI 智能体](llms.txt) | `llms.txt` 摘要，以及无需仪表板即可操作 mistl 的 [Agent Skill](skills/README.md)（英文） |

## 从源码构建

需要 Rust、git、cmake，以及可选的 [just](https://github.com/casey/just)。

```console
$ cp .env.example .env    # selects the mistlib source
$ just release            # fetches mistlib, then cargo build --release
```

本地构建作为独立的 **dev** 实例运行，与已安装的发布版本隔离。详见[从源码构建](docs/building.md)。

## 状态

仍在积极开发中。每次发布都会打标签；beta 标签对应预发布版本。

## 许可

[Mozilla Public License 2.0](LICENSE)

可执行文件静态链接了
[Fraunhofer FDK AAC Codec Library for Android](https://github.com/mstorsjo/fdk-aac)
（遵循其自身条款，参见 fdk-aac NOTICE）和
[libopus](https://opus-codec.org/)（BSD-3-Clause）。
