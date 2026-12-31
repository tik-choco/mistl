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

These are in the prereleases since v0.4.0-beta.2. To use them, get the newest
one, [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4).

| Feature | Command | Tried with the released binaries |
| --- | --- | --- |
| [Guided model setup and checks](first-run.md) | `mistl diag` | `storage`, and `ai` with a small model on the same PC. Not the setup card in the dashboard |
| [Local AI](lm.md) | `mistl lm` | `search`, `run` and `serve` with `qwen3:0.6b` on the CPU |
| [OpenClaw template for VMs](vm.md#openclaw-template) | `mistl vm templates`, `mistl vm create --template` | Only the list of templates. No VM was created |
| [Companion](companion.md) | `mistl companion` | Only `ls`, with no companion. Nothing was paired |
| [Agent board](board.md) | `mistl board` | Posting, and adding and claiming a task, on one PC. Not sharing a channel |
| [AgentNet](agentnet.md) | `mistl agentnet` | `status` and creating a private network, on one PC. No second agent |
| [File signatures](identity.md#signing-files-mistsign) | `mistl sign` | Linking mistsign, signing and verifying. [Each release needs a matching mistsign](identity.md#which-mistsign-to-install) |
| [Tunnel invite links](tunnel-invite.md) | `mistl tunnel invite`, `mistl tunnel join` | [Its own test](tunnel-invite.md#which-versions-have-it) |

**The commands exist** in v0.4.0-beta.2, beta.3 and beta.4, and not in v0.3.0 or
v0.4.0-beta.1: checked on 2026-12-31 with `--help` of the published Linux x86-64
binaries. **That they work** was checked only as far as the last column says, on
the same day with the same three prereleases, on one PC without internet access.
[Script and results](release-features-check-2026-12-31.ja.md) (Japanese).

Steps 1 to 4 were checked on 2026-12-16 with the published Linux x86-64 v0.3.0
and a small Ollama model. Windows and macOS have not been checked.
