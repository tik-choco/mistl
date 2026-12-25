# Preview local model cache use

`mistl lm optimize` is a **local, read-only preview**. It never creates a
cache, downloads files, changes the default model, switches or stops sessions,
or removes any files. `--dry-run` makes the same behavior explicit.

```sh
mistl lm optimize
mistl lm optimize --dry-run --keep qwen3:4b
mistl lm --json optimize --dry-run
```

The report covers recognized models from this build's pinned catalog in the
selected cache. It reports observed model bytes, cached verification status,
and reasons to keep a model. An [MLX edition](lm.md#mlx) has its own row. `--keep MODEL` can be repeated to record explicit
intent in this preview; it is not a persistent pin. The catalog default is the
model reached by `qwen3`, not every application's currently selected model.
In-progress or unreadable session records do not count as proof of inactivity.
No session identifiers, ports, API keys or file paths are included.

Other apps may be configured to use the same models even when MISTL has no
running local session. No complete inventory of those references exists, so
this command makes no removal recommendation and reports zero reclaimable bytes.
That means *not verified safe to remove*, not that there is nothing on disk.
Installed non-catalog files and other caches are outside this report.
