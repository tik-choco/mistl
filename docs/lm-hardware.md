# Local model choice in MISTL LM

`mistl lm hardware` reports OS observations: available RAM, free cache disk,
logical CPU count, and known GPUs. Linux also accounts for visible cgroup v2
memory limits, counting current usage conservatively. On macOS, available
RAM is estimated from free + inactive pages; it is not dedicated VRAM.
Windows reports available physical memory. Missing values are shown as
unknown instead of being substituted with a guess.

`mistl lm doctor` shows the same total and available RAM. For each installed
model it compares the RAM estimate below, at the default context, with the RAM
available now, as `search` does. Total RAM never stands in for unknown available
RAM: the fit is then `Unknown`. Available RAM changes, so two commands run at
different times can differ. `mistl lm --offline doctor` makes no network request.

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
  fitting variant. `--best` / `auto:quality` take the largest fitting file,
  a size policy that says nothing about quality.
- `--fast` / `auto:fast` and `recommend --mode fast` take the fastest model, like
  `search --fastest`, if every fitting model has a
  [saved measurement](lm-cpu-benchmark.md) that is valid for this machine, engine,
  context and thread count, and the run uses the CPU. If one is missing, or a GPU may be
  used, they take the smallest fitting file and say that this is not measured
  speed. Estimates (`~`) are shown but never complete the set. `search --fastest`
  does use estimates and incomplete measurements, so it can then name another
  model. None of these commands starts a benchmark.
- The coding, agent, creative, and Japanese
  profiles use those same curated models and say task benchmarks are absent.
  `search --task coding` chooses like `run auto:coding`; an unknown task is named
  as such and changes nothing.
- **Answer quality is not evaluated.** Every report says so, and by what the
  model was chosen instead: in JSON `quality` (`not_evaluated`) and `selected_by`
  (`largest_fitting`, `smallest_fitting`, `default_model`, `measured_speed`,
  `estimated_speed`, or `null` without a recommendation). The text of `search`,
  `recommend` and `run auto`, and the dashboard, are written from the same values.
  Quality may only rank models once one evaluation for a stated use has run
  the exact pinned files (GGUF hash and quantization), with the same engine, prompts,
  context, sampling and scoring. Published scores of the unquantized models do not
  count: the catalog mixes Q8_0 and Q4_K_M.
- The report names the device the run would use. `Runs on: CPU` means that no GPU
  can be tried, with the reason if there is one. If a GPU may be used, the engine
  still has to find it. A `--device` that cannot be used says why.
- Report commands are read-only and do not download. `run auto` can download
  only an exact pinned variant, using the normal download verification. Under
  `--offline`, it requires the relevant cached model and engine. Explicit
  names like `qwen3:4b` keep their existing behavior.
- RAM estimates use file size, fixed compute/runtime allowance, a per-context
  KV cache estimate (based on the official Qwen3 layer and head counts and the
  llama.cpp default FP16 key/value caches) and reserve. Default auto requires a full CPU fallback fit;
  dedicated GPU free-memory fit is reported separately, never assumed from
  total VRAM or from adding multiple GPUs together. It only looks at GPUs the
  selected backend can use: an NVIDIA card does not count for `--device rocm`, and
  no card counts when the CPU is selected. The actual engine chooses
  offload for the selected device. Do not compare estimates with measured RSS.
- Unreported RAM or disk space can prevent automatic selection. With little RAM
  available, try reducing context (e.g. `--ctx 4096`). No cache
  cleaning or deletion is triggered. `--all` includes non-fitting variants
  (the default), and `--installed` uses a matching local cache record.
- `--latest` sorts by the day the publisher created the Hugging Face repository
  and marks models younger than 90 days as new. It cannot assert that a build pin
  is the latest release. Speed is
  measured, estimated (`~`, see [the check](lm-speed-estimate-2026-12-17.ja.md)), or
  explicitly unknown without comparable measurements for the model digest,
  backend, hardware and context. `--task` does not invent task benchmarks.
  There are no explicitly classified uncensored models in the curated catalog.

`search --json` and the dashboard bridge share one local report structure with
unknown values represented as null. See [local inference](lm.md) for details.


## Optional Hugging Face metadata

`mistl lm discover qwen --refresh` fetches **public metadata only** from Hugging
Face into a bounded local snapshot. It neither downloads nor installs model
weights. Later `mistl lm discover qwen` reads the snapshot without a network
request. `--offline --refresh` is refused.

Normal `mistl lm search` remains restricted to the curated catalog. `--all`,
`--latest`, and `--uncensored` can include a separate, cached metadata
section. The timestamp is the publisher's **last modified time**, not a release
date. Uncensored entries appear only when explicitly requested and are marked
as publisher-tagged. A discovered repository is never selected by
`run auto`; fit, speed, and checksums not independently verified remain
unknown or publisher-reported. `--fit` and `--installed` never include those
unverified rows. Discovering a model does not grant installation permission.
