# MISTL LM versus Ollama: local comparison

This `develop` tool measures local OpenAI-compatible streaming APIs. It does
not download a model, start a network service, contact remote nodes, or claim a
speed advantage from an unrelated model. Use Node.js 22+ and a dedicated test
machine or environment, not a running application server.

## Match the workload

1. Prepare the engine and model using `mistl lm pull MODEL`. For example:
   `qwen3:0.6b` uses `models/qwen3-0.6b/Qwen3-0.6B-Q8_0.gguf` under the
   MISTL LM cache. In a separate Ollama test instance, import **that same
   file**, not an Ollama tag of the same name. See the [Ollama GGUF import
   guide](https://docs.ollama.com/import). Check the Ollama instance actually
   imports that file, and retain its GGUF blob path for the capture.
2. Fix the CPU/GPU device, effective context **per request**, thread count,
   chat template, reasoning mode and KV-cache precision where supported. Use
   the same physical host and driver. Check server logs for effective settings
   and GPU offload; an equal configured context value is not proof of equal
   effective context. For eight simultaneous requests set
   `OLLAMA_NUM_PARALLEL=8` before running Ollama. MISTL LM starts its engine
   with one slot (`-np 1`), so it answers eight requests **one after another**:
   report that as a queue of eight, never as eight in parallel.
   Do not silently compare CPU fallback and GPU inference. The harness cannot inspect effective server settings via the
   common API. Record them under the shared environment label in a separate
   lab note, including GPU, power profile, and CPU affinity if applicable.
3. Run **one engine at a time** so a second resident model does not consume
   RAM, VRAM or CPU. Use only a loopback listener, with MISTL external
   connections OFF (`mistl network off`) in the test instance and remote
   models disabled. After assets are prepared, keep the host offline and
   avoid using production profiles. For MISTL, start the already cached model
   with `mistl lm --offline serve MODEL --ctx N --threads N --device cpu`,
   then `mistl ai serve start` on a free loopback port. The URL below is an
   example; use the returned listen address. If a local API requires auth,
   supply its token in `MISTL_BENCH_TOKEN` (not on the command line).

```sh
node scripts/bench-lm-ollama.mjs capture --engine mistl \
  --url http://127.0.0.1:11435/v1 --model qwen3:0.6b \
  --gguf /absolute/path/to/mistl-cached.gguf --context 4096 --threads 8 \
  --device cpu --backend llama.cpp --environment test-host-01 --version MISTL_VERSION \
  > mistl-bench.json

# Stop the isolated MISTL API and LM session before starting the Ollama sample.
node scripts/bench-lm-ollama.mjs capture --engine ollama \
  --url http://127.0.0.1:11434/v1 --model bench:imported \
  --gguf /absolute/path/to/ollama-gguf-blob --context 4096 --threads 8 \
  --device cpu --backend ollama-runner --environment test-host-01 --version OLLAMA_VERSION \
  > ollama-bench.json

node scripts/bench-lm-ollama.mjs compare mistl-bench.json ollama-bench.json
npm run test:lm-benchmark
```

The client hashes both GGUF files and rejects comparator runs with different
hashes or declared settings. It sends equivalent requests (temperature 0,
seed 42, fixed output budget, `reasoning_effort: none`), records the protocol
and reasoning setting, and checks usage/termination. It omits any speedup
ratio if reasoning deltas are observed or unless token counts, termination, and exact visible outputs agree for
every paired request. A complete stream without visible text is reported separately
from truncated SSE; check the endpoint's reasoning support and output budget.
Run both captures with the same current harness version. Exact agreement on this workload is a conservative
comparability check, not a broad model-quality evaluation. Alternate engine
order in repeated captures to check thermal and cache effects.

On a Linux host with at least 16 logical CPUs, `just bench-lm-ollama-cpu`
([scripts/run-lm-ollama-cpu.mjs](../scripts/run-lm-ollama-cpu.mjs)) does all of
the above in a throwaway directory. It alternates engine order, pins both
engines to the same cores, also runs both bundled `llama-server` binaries
directly with identical arguments, and times engine start to first token.
`--layout none|pinned|split` chooses whether processes are pinned, and `--phases N`
times each stage of `mistl lm serve` with strace. Results:
[2026-12-18, Ryzen 9 7950X](lm-benchmark-cpu-2026-12-18.ja.md) and
[where its TTFT and start-up gaps come from](lm-ttft-isolation-2026-12-18.ja.md), and [1 versus 8 simultaneous requests](lm-concurrency-2026-12-18.ja.md).
`--model`, `--concurrency N` and `--ollama-parallel N` select the model and how many
requests are sent at once; `--mistl-parallel N` starts `mistl lm serve --parallel N`
([opt-in slots, results](lm-parallel-2026-12-18.ja.md)); a failed capture is recorded under `failed`.
Single requests on a CPU (2026-12-19), and the roughly 18 ms first-token gap of qwen3:4b
between the two engine builds: [results](lm-ttft-4b-isolation-2026-12-19.ja.md). It mostly follows
the build settings, not the source version: [source vs build](lm-ttft-4b-source-vs-build-2026-12-19.ja.md).
It benchmarks the GGUF that `mistl lm serve MODEL` itself loads (read from
the engine's command line in a probe start), not the first `.gguf` in the
model directory, and imports that file into Ollama. While each engine is
still running, every capture, cold run and traced start hashes the files its
`llama-server` actually loaded (`-m` argument and mapped GGUF/blob files) and
fails if they differ from that GGUF. Captures record the result as
`loadedSha256`, and `compare` rejects a pair where it is missing on one side or
differs from `ggufSha256`. Captures made by hand without it compare as before.

Checks of this harness are split by what they need:

- `npm run test:lm-benchmark` (`just test-lm-benchmark`) needs no model, no
  Ollama and no network. It covers stream parsing and the `compare` rules, and
  runs `run-lm-ollama-cpu.mjs` against fake `mistl`, `ollama` and
  `llama-server` programs with a second GGUF in the model directory, which
  must be refused when Ollama loads it. Linux CI runs it on every develop
  push (`lm-benchmark` job in `.github/workflows/release.yml`), and tag
  releases wait for it.
- `just test-lm-ollama-real --mistl BIN --work DIR`
  ([scripts/test-lm-ollama-real.mjs](../scripts/test-lm-ollama-real.mjs))
  uses the real engines and a cached model, so it stays out of CI. It runs a
  short paired run with a decoy GGUF next to the model, requires every capture
  to have loaded the file in MISTL's `verified.json`, and then has a separate
  Ollama instance load a different GGUF (the model with padding appended),
  which the check must refuse. On 2026-12-18 it passed with `qwen3:0.6b`
  (sha256 `9465e63a…043bb031`), Ollama 0.40.22 and a develop debug build of
  mistl on Linux x86_64: Ollama starts its bundled `llama-server` with
  `-m <blob>`, so the blob path and its hash are visible to the check.

## Recorded and not recorded

- `firstRequest` separates the first API request from steady-state rounds;
  it is **not** a cold OS-cache, engine start, fresh install, or model load
  benchmark. The two APIs have different preloading behavior. Don't compare
  their first-request timings as model load time.
- `ttftMs` measures the first visible text chunk (not HTTP headers, role or
  hidden reasoning). `wallMs` is the whole batch; `tokensPerSec` divides
  completion tokens by that wall time, including request overhead.
- Engine-reported prompt and decode rates are separate; unsupported timings
  and unavailable usage appear as `null`. Timing data from another backend
  must not be substituted. Raw per-request rows retain token counts and output
  hashes, not answer text or tokens. Small-sample p95 is descriptive only.
- Automated cold startup, model loading, process RAM/VRAM/power sampling,
  stability soak, and independent quality checks are not covered yet. No
  hardware performance results are implied by the loopback protocol tests.
