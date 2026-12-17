# Local model choice in MISTL LM

`mistl lm hardware` reports OS observations: available RAM, free cache disk,
logical CPU count, and known GPUs. Linux also accounts for visible cgroup v2
memory limits, counting current usage conservatively. On macOS, available
RAM is estimated from free + inactive pages; it is not dedicated VRAM.
Windows reports available physical memory. Missing values are shown as
unknown instead of being substituted with a guess.

`mistl lm search` includes the hardware report and local fit estimates for the
pinned Qwen3 catalog, including non-fitting rows and their reasons. For example:

```console
mistl lm search qwen --fit --json
mistl lm search --installed
mistl lm recommend --mode best
mistl lm run
mistl lm run --best
mistl lm run auto:fast
```

- The default preference is the 1.7B variant if it fits, then the smallest
  fitting variant. `--best` / `auto:quality` prefer a larger variant;
  `--fast` / `auto:fast` prefer a smaller variant. Those are size policies,
  not measured speed or quality. The coding, agent, creative, and Japanese
  profiles use those same curated models and say task benchmarks are absent.
- Report commands are read-only and do not download. `run auto` can download
  only an exact pinned variant, using the normal download verification. Under
  `--offline`, it requires the relevant cached model and engine. Explicit
  names like `qwen3:4b` keep their existing behavior.
- RAM estimates use file size, fixed compute/runtime allowance, a per-context
  KV cache estimate (based on the official Qwen3 layer and head counts and the
  llama.cpp default FP16 key/value caches) and reserve. Default auto requires a full CPU fallback fit;
  dedicated GPU free-memory fit is reported separately, never assumed from
  total VRAM or from adding multiple GPUs together. The actual engine chooses
  offload for the selected device. Do not compare estimates with measured RSS.
- Unreported RAM or disk space can prevent automatic selection. With little RAM
  available, try reducing context (e.g. `--ctx 4096`). No cache
  cleaning or deletion is triggered. `--all` includes non-fitting variants
  (the default), and `--installed` uses a matching local cache record.
- `--latest` cannot assert that a build pin is the latest release. Speed is
  explicitly unknown without comparable measurements for the model digest,
  backend, hardware and context. `--task` does not invent task benchmarks.
  There are no explicitly classified uncensored models in the curated catalog.

`search --json` and the dashboard bridge share one local report structure with
unknown values represented as null. See [local inference](lm.md) for details.
