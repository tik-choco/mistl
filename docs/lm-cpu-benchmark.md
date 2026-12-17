# Measure a cached model on this machine

```sh
mistl lm benchmark qwen3:0.6b --ctx 4096 --threads 4
mistl lm --json benchmark qwen3:0.6b --ctx 4096 --threads 4
```

The command is opt-in, CPU-only and offline even without `--offline`. It will
not download a GGUF or engine or probe a remote provider. Prepare previously
approved assets with a separate `mistl lm pull MODEL --device cpu` command.
If the pinned model or verified engine is missing, the benchmark stops.
It fully checks the model SHA-256 and starts its own private CPU engine
instead of connecting to an existing serving session.

The result shows median first visible text latency and engine-reported
decode tokens/s from five warm serial samples after one warm-up. Each uses
a fixed synthetic workload with reasoning disabled and an output cap of
32 tokens. It does not emit the prompt, response text or host identifiers.
Use a representative idle machine and repeat if conditions vary. This does
not compare different model qualities, cold model load, or GPU performance.

The result is not automatically stored for `lm search` or the Dashboard.
Search must continue to return **Unknown** unless a trusted and compatible
local observation is available. The JSON records the verified GGUF and
engine-tree SHA-256, backend, context, threads and synthetic profile, but
an exported JSON file alone cannot verify the host or serving process.
