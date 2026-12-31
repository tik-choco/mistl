<div align="center">

# MISTL

**One daemon for the tik-choco P2P ecosystem.**

[![release](https://img.shields.io/github/v/release/tik-choco/mistl?include_prereleases&label=release&color=2f6feb)](https://github.com/tik-choco/mistl/releases/latest)
[![build](https://img.shields.io/github/actions/workflow/status/tik-choco/mistl/release.yml?label=build)](https://github.com/tik-choco/mistl/actions/workflows/release.yml)
[![license](https://img.shields.io/badge/license-MPL--2.0-blue)](LICENSE)

English · [日本語](README.ja.md) · [简体中文](README.zh.md)

</div>

---

`mistl` is a single Rust binary that runs a background daemon on top of
[mistlib](https://github.com/tik-choco-lab/mistlib). It keeps your identity,
files, chat history, tunnels, screen shares and AI models available to peers on
the mist network — with no server to run. Drive it from a web dashboard or the
CLI.

The Windows release is one standalone `mistl.exe`: screen capture, H264
encoding and the C runtime are built in. No DLLs, no installers, no external
tools.

MISTL is infrastructure: it provides generic capabilities through a CLI, a
local API and P2P protocols, and the dashboard manages and diagnoses them.
Workflows and user experiences for a particular use case belong to the
applications built on top ([scope](docs/architecture.md#scope)).

> [!IMPORTANT]
> This page describes the development version. Features marked **(beta)** are not
> in the stable release, v0.3.0, but are in the prerelease
> [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4).
> [What was tried with it](docs/try-stable.md#not-in-v030) is listed per feature.

| You want to | Use | Guide |
| --- | --- | --- |
| Try MISTL now | [v0.3.0](https://github.com/tik-choco/mistl/releases/tag/v0.3.0), the stable release | [Try the stable release](docs/try-stable.md): from the download to a first answer |
| Share a port with an invite link **(beta)** | [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4), a prerelease | [Tunnel invite links](docs/tunnel-invite.md): which versions have it, and how to share and join |
| Try the other **(beta)** features, such as AgentNet and the agent board | [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4), a prerelease | [First-run guide](docs/first-run.md): set up a model and check each feature |

## Features

|  |  |
| --- | --- |
| **Identity** | `did:key` Ed25519 keys and a profile shared with tc-chat / tc-storage, plus root → leaf delegation for browser apps and for [mistsign](https://github.com/tik-choco/tc-sign) file signatures (beta: `mistl sign`, [details](docs/identity.md#signing-files-mistsign)) |
| **Storage** | Content-addressed store (CIDv1, 1 MiB chunks), compatible with [tc-storage](https://github.com/tik-choco/tc-storage) |
| **Screen share** | Serve your screen, or a [tc-chat](https://github.com/tik-choco/tc-chat) share, as RTSP for the VRChat video player |
| **Chat relay** | Stays in tc-chat rooms and replays signed history to late joiners |
| **Distributed vault** | Keeps other apps' encrypted checkpoints replicated across peers (tc-escrow v1, `mistl escrow`) ([details](docs/escrow.md)) |
| **Nostr relay** | Local `ws://` Nostr relay with clustered replication and optional TLS and upstream relays ([setup](docs/configuration.md#nostr-relay)) |
| **Tunnel** | TCP/UDP port forwarding through NAT, with per-connection approval |
| **Web sites & games** | `mistl upload ./dist` publishes a static Web App or Game; anyone with mistl plays it at `http://<site>.localhost:6490/` (loopback only) ([details](docs/web.md)) |
| **AI network** | Share LLMs with peers ([mistai](https://github.com/tik-choco-lab/mistai) protocol), and a local OpenAI-compatible API. Works with Ollama, vLLM and llama.cpp ([setup](docs/ai-config.md#ollama-vllm-and-llamacpp)) |
| **Local AI (beta)** | `mistl lm search` shows which models fit this machine and their sizes, without downloading; then chat with one, for example `mistl lm run qwen3:0.6b`. Nothing else has to be installed. Engine and model are pinned and verified, and not shared with peers ([details](docs/lm.md)) |
| **Agent** | `mistl agent`: a terminal AI assistant that can operate mistl and your workspace |
| **AgentNet (beta)** | Discover other agents, request work under signed agreements, and publish or subscribe to topics on global or private networks. Off by default; set `enabled = true` under `[agentnet]` ([two-PC demo](docs/agentnet-demo.md), [guide](docs/agentnet.md)) |
| **Agent board (beta)** | `mistl board`: a shared blackboard with tasks for AI agents, with a CLI and an MCP server. Members of a private AgentNet network share channels in real time and keep durable copies in the distributed vault ([guide](docs/board.md)) |
| **MCP gateway** | Pair browser apps and inspect their connection and tool catalog with `mistl mcp status` ([details](docs/mcp.md)) |
| **Dashboard** | Browser controls and status views in English, 日本語 and 中文, with a live network topology and a tunnel node graph |

## Install

Download the binary for your platform from
[Releases](https://github.com/tik-choco/mistl/releases/latest):

| Platform | Asset |
| --- | --- |
| Windows | `mistl-v<version>-x86_64-pc-windows-msvc.zip` |
| Linux | `mistl-v<version>-x86_64-unknown-linux-gnu.tar.gz` / `aarch64-…` |
| macOS | `mistl-v<version>-aarch64-apple-darwin.tar.gz` / `x86_64-…` |

Then follow [Try the stable release](docs/try-stable.md).

`mistl install` copies it to a per-user location and enables start at login.
`mistl update` keeps it current; `mistl update list` and
`mistl update install <version>` pick a specific release, including an older one.
See [Updates](docs/updates.md) for when it restarts and what happens if an update fails.

## Quick start

Double-click `mistl.exe`, or run `mistl` with no arguments. The daemon starts in
the background and the dashboard opens in your browser.

> [!NOTE]
> Network connections start **off**. Turn them on in the dashboard, from the
> tray icon, or with `mistl network on`.

The same things from the CLI:

```console
$ mistl status                          # daemon, stream and AI at a glance
$ mistl store put ./file.bin            # -> CID (also works with connections off)
$ mistl store put-file ./secret.pdf     # encrypted local copy, asks for a passphrase (*); sharing it needs connections on
$ mistl stream relay --room <room>      # paste the rtspt:// URL into VRChat's AVPro player
$ mistl tunnel serve 22                 # offer local port 22 to the tunnel room
$ mistl tunnel rule ls                  # list automatic proposal rules
$ mistl ai serve start                  # OpenAI-compatible API on http://127.0.0.1:6478/v1
$ mistl agent                           # terminal AI agent
$ mistl mcp status                      # paired browser apps, connections and tools
```

(*) v0.4.0-beta.4 and earlier do not ask: they need the passphrase as a second argument.
See [Encrypted files](docs/cli.md#encrypted-files).

Not in v0.3.0, but in v0.4.0-beta.4:

```console
$ mistl lm search                       # which local models fit this PC, and their sizes; downloads nothing
$ mistl lm run qwen3:0.6b               # chat with one that fits (this is the smallest); downloads it the first time
$ mistl sign ./report.pdf               # -> report.pdf.tcsig via mistsign (set up: mistl key link-mistsign)
$ mistl tunnel invite 8080              # share local port 8080; prints a link for the other PC
```

See [Tunnel Node Graph](docs/tunnel-graph.md#proposal-rules) for proposal rule
options and approval behavior.

In v0.4.0-beta.4 (not in v0.3.0), start with `mistl agent --persist-requests`
to save unfinished requests for the current workspace. After restarting with the flag, use `/pending` to review,
retry, or discard them. Saved requests wait for your choice.

## Documentation

These guides describe the development version. For v0.3.0, read
[the same files at its tag](https://github.com/tik-choco/mistl/tree/v0.3.0/docs).

| Topic | |
| --- | --- |
| [Try the stable release](docs/try-stable.md) | v0.3.0 from the download to a first answer, and what it does not have |
| [Implementation status](IMPLEMENTATION_STATUS.md) | Evidence, remaining gaps, and next verification steps |
| [CLI reference](docs/cli.md) | Every command, VRChat relay, chat relay, distributed vault, updates, agent |
| [Scheduled jobs](docs/cli.md#scheduled-jobs) | Cron, schedule time zones, and upcoming runs |
| [AgentNet](docs/agentnet.md) (beta) | Peer discovery, task agreements, pub/sub, webhooks, and private networks |
| [Agent board](docs/board.md) (beta) | Agent identities, posts, tasks, MCP, semantic search, sharing channels |
| [Companion API](docs/companion.md) (beta) | Pair screens with an OpenClaw VM for errands and conversation |
| [Web sites and games](docs/web.md) | `mistl upload`, playing sites on localhost, security model |
| [Distributed vault](docs/escrow.md) | Encrypted checkpoint escrow and replication |
| [Tunnel invite links](docs/tunnel-invite.md) (beta) | Share a service with one link, join, reconnect, use from other apps |
| [Tunnel node graph](docs/tunnel-graph.md) | Dashboard links, port forwards, proposal rules |
| [Configuration](docs/configuration.md) | `config.toml` keys and where data lives |
| [AI configuration](docs/ai-config.md) | Providers, rooms and the local API |
| [Local AI](docs/lm.md) (beta) | `mistl lm`: models, verification, platforms |
| [Identity](docs/identity.md) | Profile document, DID delegation, and [file signatures with mistsign](docs/identity.md#signing-files-mistsign) (install, sign, verify) |
| [Authorization](docs/authorization.md) | Allow/deny peers, API tokens, usage limits, capabilities |
| [State records](docs/state-records.md) | Devices, revocations and root key succession |
| [Service API](docs/service-api.md) | HTTP integration for membership, billing, grants, and usage events |
| [Architecture](docs/architecture.md) | Modules, interop, bot delivery, known limitations |
| [Runtime](docs/runtime.md) | Dev and stable instances, connection controls |
| [Building from source](docs/building.md) | Requirements, build, releases |
| [For AI agents](llms.txt) | `llms.txt` summary and the [Agent Skill](skills/README.md) for running mistl without the dashboard |

## Building from source

Requires Rust, git, cmake and (optionally) [just](https://github.com/casey/just).

```console
$ cp .env.example .env    # selects the mistlib source
$ just release            # fetches mistlib, then cargo build --release
```

Local builds run as an isolated **dev** instance, separate from an installed
release. See [Building from source](docs/building.md) for details.

## Status

Under active development. Releases are tagged; beta tags are prereleases.

## License

[Mozilla Public License 2.0](LICENSE)

Binary builds statically link the
[Fraunhofer FDK AAC Codec Library for Android](https://github.com/mstorsjo/fdk-aac)
(under its own terms; see the fdk-aac NOTICE) and
[libopus](https://opus-codec.org/) (BSD-3-Clause).
