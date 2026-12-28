# Local AI (`mistl lm`)

> **Prerelease only.** `mistl lm` is not in the stable release, v0.3.0. To use it, get
> [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4). For the stable release, see
> [Try the stable release](try-stable.md).

Runs a language model on this machine. Nothing has to be installed first: no
Ollama, Python or Docker.

## Start here

**1. Check this machine.** This only reads; it downloads nothing:

```console
$ mistl lm search
```

Look at three things in each model's line:

| In the line | Meaning |
| --- | --- |
| `fit:` | `fits estimate` means that the estimated RAM and disk space are available now. It is an estimate, not a test run. Anything else is the reason why the model does not fit or cannot be judged, such as `insufficient ram estimate` or `ram unknown` |
| The size after the quantization, such as `609.8 MiB` | The model file to download. The first run also downloads an engine, usually 15 to 30 MiB. `additional cache disk` is the free space needed, not the download size |
| `speed:` | `measured` was saved earlier on this CPU, `~` is an estimate, and `Unknown` means there is nothing comparable to go by. `Unknown` is normal on a new machine and does not mean that the model will not run |

**2. Run a model that fits.** Use its name from the list. For the smallest one:

```console
$ mistl lm run qwen3:0.6b                     # chat; the first run downloads the engine and the model
$ mistl lm run qwen3:0.6b "What is 17 + 26?"  # one answer on stdout
$ git diff | mistl lm run qwen3:0.6b "Summarize this change"
```

If no model fits, close other programs or try `mistl lm search --ctx 4096`, and
give `run` the same `--ctx`. A model you name is downloaded and started even if
`search` says that it does not fit; only `mistl lm run auto` chooses by the fit.

[Local model choice](lm-hardware.md) has the exact conditions, the other `search`
options, `recommend` and `run auto`.

The code is the `crates/mistlm` library; `mistl lm` is its only entry point.

## Models

| Name | Download | RAM used | Notes |
| --- | --- | --- | --- |
| `qwen3` = `qwen3:0.6b` | 610 MiB | 1.6 GB | The smallest |
| `qwen3:1.7b` | 1749 MiB | 2.8 GB | In between |
| `qwen3:4b` | 2382 MiB | up to 5.4 GB | The largest |

All are GGUF files published by Qwen under Apache-2.0. RAM is the peak measured
with the default 8192-token context. Their answer quality has not been evaluated
under equal conditions: a larger file is no proof of better answers, and any of
them can be wrong about simple facts. Thinking is off unless `--think` is given.

### Models you already have in Ollama

`ollama:NAME[:TAG]` runs a model that Ollama has downloaded, with mistl's
llama.cpp. Ollama does not have to be running, and the model is not copied.

```console
$ mistl lm ls --ollama                 # what Ollama has here, and what cannot be used
$ mistl lm run ollama:smollm2:135m
$ mistl lm serve ollama:smollm2:135m   # also in the AI settings and the local API
```

- mistl looks in `OLLAMA_MODELS`, or else in `~/.ollama/models` and, on Linux,
  the service's `/usr/share/ollama/.ollama/models`. Your user may not be allowed
  to read the latter; use Ollama's API then.
- `ls --ollama` looks at each file without hashing it. `verified` was hashed
  before and has not changed; `unverified` has the right size but has not been
  hashed yet. A file that is missing, has the wrong size or cannot be read is
  listed as not usable, with the reason. `--json` has these as `status`:
  `verified`, `unverified`, `missing`, `size_mismatch`, `unreadable` or
  `unsupported`.
- The file is compared with the SHA-256 in Ollama's manifest before its first
  use, and again if its size or time changes. mistl never writes to Ollama's
  directory: `ollama pull` repairs a damaged file and `ollama rm` removes one.
  A file that fails is refused before an engine is downloaded.
- Only the GGUF file is used. The chat template comes from that file; the
  template, system prompt and parameters set in Ollama are not applied, nor is
  a separate image part. Answers can therefore differ from Ollama's.
- Models with an adapter, split models, and models without a GGUF file (cloud
  models, for example) are refused. The pinned llama.cpp may not support every
  other model either. Ollama can still serve those: see
  [Ollama, vLLM and llama.cpp](ai-config.md#ollama-vllm-and-llamacpp).
- `--parallel` above 1 is refused because the RAM need is unknown. `auto`,
  `search`, `recommend` and `benchmark` cover the pinned models only.

Tested on Linux x86_64 on the CPU with `smollm2:135m` from Ollama 0.40.22.

## Commands

| Command | |
| --- | --- |
| `run MODEL [PROMPT]` | Chat, or answer one prompt (argument, stdin or both). `--system`, `--think`, `--ctx`, `--threads`, `--device`, `--verbose` |
| `serve MODEL` | Keep a model loaded in the background and list it in mistl's AI settings |
| `ps`, `stop [MODEL]` | Running sessions |
| `search [TEXT]`, `show MODEL` | The models this version knows, with source, revision, hash and license |
| `pull MODEL`, `ls`, `ls --ollama`, `rm MODEL`, `rm --engine` | The cache |
| `update` | Bring the cache in line with this mistl version. New pins arrive with a mistl update |
| `doctor` | Check platform, RAM, disk, GPUs, engine, models (full hash), libraries, network. Exits non-zero on a failure |

`--offline` never uses the network. Once a model is there, `run` does not need
it either. `--json` gives machine-readable output.

## GPU

`run`, `serve` and `pull` take `--device`:

| Value | |
| --- | --- |
| `auto` (default) | A GPU if one works, otherwise the CPU. If there is a GPU it cannot use, it says why. It uses CUDA and ROCm only once their engine is in the cache |
| `vulkan`, `cuda`, `rocm`, `metal` | Only that. If it does not work, the command fails with the reason and runs nothing on the CPU |
| `mlx` | Only [MLX](#mlx), another engine for Apple Silicon |
| `cpu` | Only the CPU |

```console
$ mistl lm run qwen3:4b --verbose          # names the device, layers and VRAM in use
$ mistl lm run qwen3:4b --device vulkan
$ mistl lm run qwen3:4b --device metal    # Apple Silicon macOS
$ mistl lm doctor                          # GPUs, VRAM, and why one is not used
```

- The Vulkan engine (28 MiB) is downloaded only when it is going to be used, with
  the same checks as the CPU engine. Apple Silicon uses one pinned archive
  for CPU and Metal, so switching does not download a second engine. Models
  are shared by all devices.
- The CUDA (798 MiB, 1.1 GB unpacked) and ROCm (426 MiB, 2.2 GB unpacked)
  engines are downloaded only when you name them, with `--device` on `run`,
  `serve` or `pull`. `auto` never starts such a download; it only mentions it.
  If a mistl update moves the engine pin, name the device once more.
- mistl first looks at what the system reports, so nothing is downloaded for a
  GPU whose prerequisites are already known to be missing. Then the engine lists
  the GPUs it can use. mistl takes the
  one with memory of its own and the most of it free, and puts as many layers
  there as fit. If the engine does not report at least one layer on the GPU, that
  counts as a failure.
- `doctor` tells dedicated VRAM, memory shared with the system RAM and an unknown
  size apart. Apple Silicon GPU memory is shared with system RAM. A cached,
  verified Metal engine can report the device name and memory; doctor does not
  download it just to inspect the machine.
- On Windows the `GPU` lines of `doctor` come from NVIDIA's driver tool only, so
  an AMD or Intel GPU is missing there. The Vulkan engine lists GPUs of any
  vendor; they appear under `Backend vulkan` once that engine is in the cache.
- A failure in the middle of an answer ends the session; `auto` does not switch
  then.

| Backend | State |
| --- | --- |
| Vulkan, Linux x86_64 | Pinned. **Never run on a GPU yet**: tested with a stand-in for the engine only |
| Vulkan on Linux arm64 and Windows x86_64 | Official archives pinned and hash/tree checked; GPU inference on these platforms is **not yet verified**. Windows first checks for the System32 Vulkan loader; the engine then checks for an actual usable GPU |
| Vulkan on Windows arm64 | No pin yet |
| CUDA 12.8, Linux x86_64 | Engine and NVIDIA's runtime libraries pinned and hash/tree checked. **Never run on an NVIDIA GPU yet**. Needs driver 570.26 and glibc 2.38 or newer |
| ROCm 10.0, Linux x86_64 | Engine pinned and hash/tree checked; it loads with a ROCm 10.0 installation. **Never run on an AMD GPU yet**. Needs glibc 2.38 or newer and [ROCm 10.0](#rocm) |
| CUDA and ROCm on Windows and Linux arm64 | No pin yet, so naming them always fails. `auto` tries Vulkan where it is pinned |
| Metal, Apple Silicon macOS | Uses the same verified engine archive and cache as CPU. Selection and offload parsing tested with fixtures; **not yet tested on Apple hardware** |
| MLX, Apple Silicon macOS 15 | Engine and models pinned and hash/tree checked. The server was tested on Linux with the CPU build of the same MLX version; **not yet run on Apple hardware** |

### MLX

On Apple Silicon there are two ways to use the GPU. `auto` and `--device metal`
use llama.cpp. `--device mlx` uses Apple's MLX through
[MLX-LM](https://github.com/ml-explore/mlx-lm) instead:

```console
$ mistl lm run qwen3:4b --device mlx --verbose
$ mistl lm serve qwen3:4b --device mlx
```

It needs macOS 15 or newer. You do not need Python: mistl downloads its own copy,
used for nothing else (100 MiB with MLX-LM, about 350 MB unpacked).

- `auto` never uses MLX, also after you have downloaded it. Which of the two is
  faster on your Mac has not been measured; compare the timings of `--verbose`.
- MLX does not read GGUF files. mistl downloads Qwen's own MLX edition the first
  time and keeps it next to the GGUF file. `ls` marks it with `(MLX)`; `rm MODEL`
  removes both. `ollama:NAME` models cannot be used.
- `serve`, `--parallel`, `--ctx`, `--think` and mistl's API work as with
  llama.cpp. `--threads` has no effect. Only text is supported, no images.
- Answers differ from llama.cpp's: the files are quantized in another way.

| Name | MLX edition | Download |
| --- | --- | --- |
| `qwen3:0.6b` | `Qwen/Qwen3-0.6B-MLX-8bit` | 597 MiB |
| `qwen3:1.7b` | `Qwen/Qwen3-1.7B-MLX-8bit` | 1703 MiB |
| `qwen3:4b` | `Qwen/Qwen3-4B-MLX-4bit` | 2049 MiB |

### ROCm

The official ROCm engine does not contain AMD's runtime, and mistl does not
download it. Install ROCm 10.0 from AMD; mistl looks in `/opt/rocm/core-10.0/lib`
and `/opt/rocm/lib` only, never in `LD_LIBRARY_PATH` or `ROCM_PATH`. Before every
start it checks that the version is 10.0.x and that the directory and the HIP,
hipBLAS and rocBLAS libraries belong to root and can be changed by nobody else.
Unlike the engine, these libraries are **not** compared with a pinned hash.

Your user needs access to `/dev/kfd` and `/dev/dri/renderD*` (usually the
`render` group), and the GPU must be one the engine was built for. `doctor` and
the error message name what is missing.

## What is downloaded, and what may run

- The engine is the official llama.cpp build **b13358** from
  `github.com/ggml-org/llama.cpp` (MIT). Models come from fixed revisions on
  `huggingface.co`. Version, source, size and SHA-256 are compiled into mistl.
  The pins are in `crates/mistlm/src/engine.rs` and `catalog.rs`.
- CUDA needs a second archive from the same release with NVIDIA's `libcudart`,
  `libcublas` and `libcublasLt`, under NVIDIA's license. It is pinned the same
  way and unpacked next to the engine. `libcuda.so.1` comes from your driver.
- MLX is CPython 3.13 from
  [python-build-standalone](https://github.com/astral-sh/python-build-standalone)
  and 40 wheels from PyPI: MLX-LM 0.32.2 with all its dependencies. Each has its
  own pin, in `crates/mistlm/src/mlx.rs`; `mistl lm show qwen3 --json` lists them
  on Apple Silicon. MLX-LM's server has no access key and loads any model a
  request names, so mistl runs it through a small wrapper (`mlx_server.py`) that
  requires the key, serves only the chosen model and keeps the Hugging Face
  libraries offline.
- An archive is checked before it is unpacked. The installed engine directory is
  checked again **before every start**: a changed, missing or additional file
  means it is not run, but downloaded again (or refused with `--offline`).
- A model is hashed after download. Later runs compare size and modification
  time, and hash it again if they differ. `doctor` always hashes.
- Interrupted downloads resume. A finished file with a wrong hash is deleted.
- Of llama.cpp, only `llama-server` and its libraries are unpacked. An engine runs with an
  empty environment (with ROCm, only the library directory is added), listens on
  a random `127.0.0.1` port and requires a random key for each session. Its own web page and network access are turned off.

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
- This also works while external connections are OFF (`mistl network off`). Then
  it is the **only** model mistl uses: every other provider, rooms and providing
  stay off, even an endpoint on `127.0.0.1` such as Ollama, because mistl cannot
  tell whether that one passes requests on to the internet. The API listens on
  `127.0.0.1` whatever `ai.api_listen` says. Tokens and origin checks apply as
  usual. Name the model (`--model qwen3:0.6b`) unless it is your default.
- An answer through mistl's API is cut off after `ai.request_timeout_secs`
  (120 s by default). Raise it for long answers on a slow machine.
- The model keeps running while the daemon restarts, for example for an update.
- After a crash or power loss the entry can stay behind without a model. Run
  `mistl lm stop` or `serve` again to clear it.

## Parallel requests (opt-in)

`mistl lm serve` handles one request at a time by default. Use
`mistl lm serve qwen3:4b --parallel 4 --ctx 4096` for four slots with 4096
tokens each. `--parallel` takes 1 to 8 slots. With more than one slot, mistl
checks the RAM estimate for all slots against available RAM before starting.
It refuses to start if available RAM is too low or unknown.

In parallel mode, `--queue` sets how many requests can wait (0 to 64, default
four per slot). `--queue-wait` sets the wait limit in seconds (1 to 600,
default 60). Both flags require `--parallel`. A full queue returns HTTP 503
with `queue_full` and `Retry-After: 1`. A request that reaches the wait limit
returns HTTP 503 with `queue_timeout`. GETs such as the model list bypass the
queue. A request that times out, or whose client goes away while it waits, is
dropped from the queue and never reaches the engine.

With more than one slot the engine decodes requests together, so an answer
can differ from the answer to the same request alone, even at temperature 0.
This was seen with qwen3:4b and 8 slots. Results:
[docs/lm-parallel-2026-12-18.ja.md](lm-parallel-2026-12-18.ja.md).

The loopback endpoint adds `X-Mistl-Queue-Ms` to forwarded responses. The cache
file `logs/<session-id>.queue.log` records one JSON line per request with its
outcome and timing, without prompts, answers or keys.

## Platforms

| | Pinned | Run so far |
| --- | --- | --- |
| Linux x86_64 | yes | Yes: Ubuntu, Ryzen 9 7950X, 2026-12-16 |
| Linux arm64, macOS arm64, Windows x86_64 / arm64 | yes, archive hashes checked | **No** |
| macOS x86_64 | no (no official build in this release) | — |
| GPU | see [GPU](#gpu) | **No** |

Linux needs glibc 2.34 or newer, OpenSSL 3, libstdc++ and libgomp. `doctor` names
the package if one is missing (`sudo apt install libgomp1`). Windows needs the
Microsoft Visual C++ Redistributable 2015–2022.

On macOS, llama.cpp can outlive a `mistl lm` process that was killed with
`kill -9`. Linux and Windows end it together with its owner, and MLX ends itself.

Speed on that Linux machine while it was busy with other work (load average
35–65), default 8 threads: 9–32 tokens/s for `qwen3:0.6b`, 13–14 for `1.7b`,
3–9 for `4b`. An idle machine has not been measured.

## Checking it

```console
$ just test-lm-e2e              # empty home, real downloads, OFF, failures; Linux
$ just test-lm-e2e --gpu        # qwen3:4b on the CPU and on your GPU, with speeds
$ just test-lm-e2e --offline-auto  # `run auto` without a network: what it refuses; add --cache DIR (filled) for a real answer; Linux, bwrap
$ just test-lm-search           # what `search` shows on this machine; add --simulate on Linux
$ just test-lm-update-e2e ...   # mistl updates itself during real answers; Linux
$ cargo test -p mistlm
$ cargo test -p mistlm -- --ignored --nocapture mlx_answers   # MLX with a real model; Apple Silicon, 700 MB
```

Without a Mac, `gh workflow run release.yml --ref develop -f mlx=true` runs the
last one on an Apple Silicon runner of GitHub.

To move a pin: take size and hash of the new files from a trusted download,
update the tables, put the archives in a directory and run
`MISTLM_TEST_ARCHIVES=DIR cargo test -p mistlm -- --ignored`. It fails until the
tree hashes match the unpacked files. For the MLX files alone, use
`MISTLM_TEST_MLX_ARCHIVES=DIR cargo test -p mistlm -- --ignored pinned_mlx`.
