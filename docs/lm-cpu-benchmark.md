# Measure a cached model on this machine

```sh
mistl lm benchmark qwen3:0.6b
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
mistl lm benchmark qwen3:0.6b --record
mistl lm search
mistl lm search --fastest
```

The defaults of both commands match (8192 tokens, the usual thread count), and
the Dashboard uses them too. With other values, pass the same `--ctx` and
`--threads` to both. Search shows the result if the run would use the CPU: with
`--device cpu`, or with `auto` when no GPU can be tried. If `auto` may use a GPU,
the speed stays **Unknown**, because a CPU result does not describe that run.

A saved speed is not the speed at the moment of the search: search neither
measures nor looks at the current load, and a busy machine is slower. Each speed
says so, and whether it was measured at low load. In JSON, `speed_conditions`
has the measured model, time, load average at the start, `low_load`, context,
threads and workload; `reflects_current_load` is always false. Low load means at
most 10 on 32 CPU threads, and the same share on other CPUs. `low_load` is null
if the record does not contain the load.

Other models can then show a low-load guide, such as `~21.7 tok/s at low load
(estimated from qwen3:0.6b measured earlier on this CPU)`, before they are downloaded. This happens only
on the CPU, engine, models and settings where the estimate was
[checked against measurements](lm-speed-estimate-2026-12-17.ja.md), and only from
a record made while the machine was not busy. Everything else stays **Unknown**.

The private record is local to this machine, cache and boot. It contains
the pinned model and engine-tree hashes and a local hashed machine
binding that is never emitted. Search checks the current pinned engine
tree and the identity/timestamps of the unchanged, fully verified GGUF
file, without rehashing the multi-GB model. Model, engine, settings or
CPU environment changes can invalidate a record. The CPU quota of the cgroup
counts, its path does not (cgroup v2), so another terminal and the Dashboard see
the same record; CPU weights are not compared. Copied cache trees, other boots,
different profiles, GPU runs, and unsupported platforms show **Unknown**. Search does not create records, fetch data, import
benchmark JSON, or start inference. Root and the same local OS user are
outside this record's trust boundary; it is not a signed performance
attestation.

`--fastest` orders by saved speeds and estimates, and says which one the
recommended model has. It names models that were not measured at low load, because
they may be faster than shown; models without either may still be faster. The measured rate is decode
tokens/s for this short, warm serial workload, not a cold-start,
concurrency, quality or GPU score.

`mistl lm run auto:fast` and `recommend --mode fast` make the same choice only once
every fitting model is measured with the same `--ctx` and `--threads`; until then they
take the smallest fitting model.
