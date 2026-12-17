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

Normally the result is not stored. On Linux x86_64, explicitly record
a result and retrieve it with the same context and effective CPU thread
count:

```sh
mistl lm benchmark qwen3:0.6b --ctx 4096 --threads 4 --record
mistl lm search --device cpu --ctx 4096 --threads 4 --fastest
```

The private record is local to this machine, cache and boot. It contains
the pinned model and engine-tree hashes and a local hashed machine
binding that is never emitted. Search checks the current pinned engine
tree and the identity/timestamps of the unchanged, fully verified GGUF
file, without rehashing the multi-GB model. Model, engine, settings or
CPU environment changes can invalidate a record. Copied cache trees,
other boots, different profiles, auto/GPU, and unsupported platforms
show **Unknown**. Search does not create records, fetch data, import
benchmark JSON, or start inference. Root and the same local OS user are
outside this record's trust boundary; it is not a signed performance
attestation.

Only fitting models with measurements can be marked fastest measured;
unmeasured models may still be faster. The measured rate is decode
tokens/s for this short, warm serial workload, not a cold-start,
concurrency, quality or GPU score.
