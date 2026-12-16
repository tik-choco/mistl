# Local AI (`mistl lm`)

Runs a language model on this machine. Nothing has to be installed first: no
Ollama, Python or Docker.

```console
$ mistl lm run qwen3                     # chat; the first run downloads about 635 MB
$ mistl lm run qwen3 "What is 17 + 26?"  # one answer on stdout
$ git diff | mistl lm run qwen3:4b "Summarize this change"
```

The code is the `crates/mistlm` library; `mistl lm` is its only entry point.

## Models

| Name | Download | RAM used | Notes |
| --- | --- | --- | --- |
| `qwen3` = `qwen3:0.6b` | 610 MiB | 1.6 GB | Fast and small. Often wrong about facts, including simple ones |
| `qwen3:1.7b` | 1749 MiB | 2.8 GB | In between |
| `qwen3:4b` | 2382 MiB | up to 5.4 GB | The most reliable of the three |

All are GGUF files published by Qwen under Apache-2.0. RAM is the peak measured
with the default 8192-token context. Thinking is off unless `--think` is given.

## Commands

| Command | |
| --- | --- |
| `run MODEL [PROMPT]` | Chat, or answer one prompt (argument, stdin or both). `--system`, `--think`, `--ctx`, `--threads`, `--verbose` |
| `serve MODEL` | Keep a model loaded in the background and list it in mistl's AI settings |
| `ps`, `stop [MODEL]` | Running sessions |
| `search [TEXT]`, `show MODEL` | The models this version knows, with source, revision, hash and license |
| `pull MODEL`, `ls`, `rm MODEL`, `rm --engine` | The cache |
| `update` | Bring the cache in line with this mistl version. New pins arrive with a mistl update |
| `doctor` | Check platform, disk, engine, models (full hash), libraries, network. Exits non-zero on a failure |

`--offline` never uses the network. Once a model is there, `run` does not need
it either. `--json` gives machine-readable output.

## What is downloaded, and what may run

- The engine is the official llama.cpp build **b13358** from
  `github.com/ggml-org/llama.cpp` (MIT). Models come from fixed revisions on
  `huggingface.co`. Version, source, size and SHA-256 are compiled into mistl.
  The pins are in `crates/mistlm/src/engine.rs` and `catalog.rs`.
- An archive is checked before it is unpacked. The installed engine directory is
  checked again **before every start**: a changed, missing or additional file
  means it is not run, but downloaded again (or refused with `--offline`).
- A model is hashed after download. Later runs compare size and modification
  time, and hash it again if they differ. `doctor` always hashes.
- Interrupted downloads resume. A finished file with a wrong hash is deleted.
- Only `llama-server` and its libraries are unpacked. It runs on the CPU with an
  empty environment, listens on a random `127.0.0.1` port and requires a random
  key for each session. Its own web page and network access are turned off.

The cache is separate from mistl's data: `~/.cache/mistlm` on Linux,
`~/Library/Caches/com.tik-choco.mistlm` on macOS,
`%LOCALAPPDATA%\tik-choco\mistlm\cache` on Windows. Change it with `--cache-dir`
or `MISTLM_CACHE_DIR`. `mistl uninstall` leaves it in place.

## Using it from mistl

`mistl lm serve qwen3` registers the model as a read-only
[external registration](ai-config.md#external-application-registrations) of this
instance, named "mistl lm". The dashboard, `mistl ai chat` and the local
OpenAI-compatible API (`mistl ai serve start`) can then use it. `mistl lm stop`
removes it.

- The registration contains **no room**, so peers are not offered the model.
  It is shared only if you choose it yourself, either in a room's shared models
  or as the default model while a room without a shared list is provided.
  mistl never distributes model files.
- These features need `mistl network on`: while external connections are OFF,
  mistl's AI API is closed even for models on this machine. `mistl lm run` works
  either way.
- After a crash or power loss the entry can stay behind without a model. Run
  `mistl lm stop` or `serve` again to clear it.

## Platforms

| | Pinned | Run so far |
| --- | --- | --- |
| Linux x86_64 | yes | Yes: Ubuntu, Ryzen 9 7950X, 2026-12-16 |
| Linux arm64, macOS arm64, Windows x86_64 / arm64 | yes, archive hashes checked | **No** |
| macOS x86_64 | no (no official build in this release) | — |
| GPU | not used, on any platform | — |

Linux needs glibc 2.34 or newer, OpenSSL 3, libstdc++ and libgomp. `doctor` names
the package if one is missing (`sudo apt install libgomp1`). Windows needs the
Microsoft Visual C++ Redistributable 2015–2022.

On macOS, an engine can outlive a `mistl lm` process that was killed with
`kill -9`. Linux and Windows end it together with its owner.

Speed on that Linux machine while it was busy with other work (load average
35–65), default 8 threads: 9–32 tokens/s for `qwen3:0.6b`, 13–14 for `1.7b`,
3–9 for `4b`. An idle machine has not been measured.

## Checking it

```console
$ just test-lm-e2e              # empty home, real downloads, failures; Linux
$ cargo test -p mistlm
```

To move a pin: take size and hash of the new files from a trusted download,
update the tables, put the five archives in a directory and run
`MISTLM_TEST_ARCHIVES=DIR cargo test -p mistlm -- --ignored`. It fails until the
tree hashes match the unpacked files.
