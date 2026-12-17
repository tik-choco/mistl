# Local performance evidence for selecting MISTL LM models

Reuse [benchmark capture JSON](lm-benchmark.md); run each intended model
separately in the same isolated instance and hardware configuration. This
offline reducer does not start inference or select a winner.

```sh
node scripts/reduce-lm-model-evidence.mjs \
  --provenance local-measured --run-id workstation-a-cpu-01 \
  --expect-model qwen3:0.6b --expect-model qwen3:4b small.json medium.json
node --test scripts/test-lm-model-evidence.mjs
```

Use `--provenance fixture` for tests or simulated captures, or leave the
provenance as `unverified`. `local-measured` is the operator's declaration, not
attestation by the tool. Verify the serving model, effective device and runtime
settings separately. Do not combine capture files with different hosts, device
or backend, application version, context, thread count, generation budget,
trial layout, or prompt hashes. Each model carries its GGUF and source JSON
SHA-256; different weights under the same model name need separate reports.
The configured hardware/profile and exact workload must match, but agreement
cannot prove equal physical hardware or effective server settings by itself.

For the first API request and later single/parallel batches the report emits
TTFT, wall-clock batch output tokens/s, and engine-reported prompt and decode
rates where present. It distinguishes missing counters from zero, records
token-count distributions, and calls out observed reasoning even in the
reasoning-disabled profile. The first API request is not a cold start.
Different models can generate different numbers of tokens; the reducer does
not produce speedup ratios, relative quality judgments or recommendation
scores. It flags unmeasured models, does not impute missing measurements,
and does not download or fetch benchmarks. RAM/VRAM, setup, load and power
are not available from this input schema.

The command writes JSON to stdout. To persist, explicitly supply
`--output path.json`; an existing path is never overwritten.
