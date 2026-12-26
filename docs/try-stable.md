# Try the stable release (v0.3.0)

English · [日本語](try-stable.ja.md) · [简体中文](try-stable.zh.md)

From the download to a first answer from an AI model, using only what is in
v0.3.0. The other guides here describe the development version; what is not in
v0.3.0 is listed [at the end](#not-in-v030).

You need an OpenAI-compatible server with a chat model, for example
[Ollama](https://ollama.com) with a model already pulled, or a hosted service
with an API key. v0.3.0 cannot run a model by itself. Without one, do steps 1
and 2 only.

## 1. Get v0.3.0

Download the archive for your platform from the
[v0.3.0 release](https://github.com/tik-choco/mistl/releases/tag/v0.3.0) and
extract it. Open a terminal in that folder and check the version:

```sh
./mistl --version
```

The first line must say `0.3.0 stable`. On Windows, type `.\mistl.exe`
instead of `./mistl` in every command.

## 2. Start it and store a file

```sh
./mistl daemon start
./mistl store put README.md
./mistl store get <cid> --output copy.md
```

`store put` prints the CID, which starts with `baf`. This works
without any connection to the outside. The daemon also starts at your next
login from now on; `./mistl autostart disable` turns that off.

## 3. Choose a model

Run `./mistl ui` to open the dashboard.

1. Turn on **External connections** at the top and wait until it shows ON. AI
   needs this even for a model on the same PC. It also connects MISTL to its
   peer-to-peer network.
2. Open **AI → Connections** and press **+ Add connection**. Enter a name and
   the **Base URL** (Ollama on this PC: `http://127.0.0.1:11434/v1`). A hosted
   service also needs its API key. Press **Add**.
3. Open **AI → Tasks** and press **Select a model** next to **Default model**.
   In the left column, select the connection you just added, then choose a
   model on the right. Until you select the connection, the list may say
   **No matching models**.

## 4. Get the first answer

```sh
./mistl ai chat "Say hello in one short sentence."
```

The answer is the `content` field of the JSON output. `./mistl agent` starts a
conversation in the terminal.

| Message | What to do |
| --- | --- |
| `external connections are OFF or switching` | Turn on **External connections**. If you just did, wait a few seconds until it shows ON |
| **No matching models** for your connection | Check that the server is running, has a model, and that the base URL is right |

## Stop or remove it

`./mistl daemon stop` stops the daemon, and `./mistl autostart disable` keeps it
from starting at login.

## Guides for v0.3.0

Read these at the v0.3.0 tag, so that they match your binary:
[README](https://github.com/tik-choco/mistl/blob/v0.3.0/README.md) ·
[CLI reference](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/cli.md) ·
[AI configuration](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/ai-config.md) ·
[Virtual machines](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/vm.md) ·
[Web sites and games](https://github.com/tik-choco/mistl/blob/v0.3.0/docs/web.md)

## Not in v0.3.0

These are in the prerelease
[v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4).

| Feature | Command |
| --- | --- |
| [Guided model setup and checks](first-run.md) | `mistl diag` |
| [Local AI](lm.md) | `mistl lm` |
| [OpenClaw template for VMs](vm.md#openclaw-template) | `mistl vm templates`, `mistl vm create --template` |
| [Companion](companion.md) | `mistl companion` |
| [Agent board](board.md) | `mistl board` |
| [AgentNet](agentnet.md) | `mistl agentnet` |
| [File signatures](identity.md#signing-files-mistsign) | `mistl sign` |

[Tunnel invite links](tunnel-invite.md) (`mistl tunnel invite` and `join`) are
not in v0.3.0 either. They are in the prerelease
[v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4).

Checked on 2026-12-16 with the published Linux x86-64 binaries and a small
Ollama model: steps 1 to 4, and the missing commands, with v0.3.0. On
2026-12-26, `--help` of the published Linux x86-64 v0.4.0-beta.4 listed all of
them. Windows and macOS have not been checked.
