# Updates

How the self-updater (`mistl update`, `[update]`) behaves today, what has been
checked, and what is planned. Signing is covered in
[release-signing.md](release-signing.md).

## How an update happens

1. The daemon asks GitHub for the newest release 30 s after start and then every
   `update.check_interval_hours` (default 6). Prereleases are offered only with
   `update.prerelease = true` or to a build that is itself a prerelease.
2. It downloads `SHA256SUMS.txt`. In a build with an embedded release key, the
   signature must verify before any checksum is used.
3. It downloads the compressed archive, checks its SHA-256, unpacks the binary in
   memory and checks that against the checksum of the **raw** binary. If the
   archive is missing or fails any check, it downloads the raw binary instead.
   Before this download, the running version is copied to `update-backup/` in the
   instance's data directory and the copy is run once with `--version`. If that
   fails, an automatic update is postponed until the next check.
4. The new binary is written next to the current one and run the same way. If it
   cannot start here (for example because the system's glibc is too old) or
   reports another version, it is dropped.
5. The new binary replaces the executable with a rename.
6. With `update.auto_restart`, the daemon restarts once nothing is in use.
   Otherwise the update applies at the next daemon start.

Anything that fails before the rename leaves the current version in place. If the
daemon is killed meanwhile, a `.mistl-update-*` file may stay next to the
executable; a later update removes it once it is an hour old.

### What an automatic restart waits for

`mistl update status` lists the current reasons in `restart_blocked_by`, and
`last_result` says what a downloaded update is waiting for. `mistl status` shows
them too while an update is staged.

| In use | Seen by the updater |
| --- | --- |
| Stream, tunnel connection | Yes |
| AI | Yes: requests to the local API, `ai chat`, media jobs, requests served to peers |
| Agents | Partly: AgentNet tasks and calls, MCP tool calls, bot pipelines and scheduled jobs. A `mistl agent` session is seen only while it calls the daemon and for 60 s after |
| Transfers | Partly: store, sandbox, escrow and site uploads/downloads, shared folder sync. Blocks fetched from this node by peers are **not** seen |
| Web hosting | Partly: publishing and installing a site. Visitors are **not** seen |
| Other P2P | **No**: DMs, Nostr relay clients, escrow replication, room membership. They reconnect or retry |
| VMs | Yes: a guest that is starting, running or stopping, a VM operation, a leftover QEMU process, membership in a VM group (HA) |

- If the VM state cannot be read, the daemon does not restart by itself. The
  reason is then `vm: state unknown: ...`.
- Work that ended less than 60 s ago still counts, because it may be one step of
  a longer job. The check runs once a minute and there is no upper limit on the
  wait: a host whose VM never stops keeps the old version until someone restarts
  it. `mistl daemon restart`, or `mistl update apply --restart`, restarts at once
  and **shuts running VMs down**.
- Work that starts in the instant between the last check and the restart is cut
  off.
- A restart caused by saving a setting waits only for streams and tunnel
  connections, not for VMs.

### When the new version does not work

After the restart, the kept copy of the old version starts the new daemon and
watches it for 60 s. If the new daemon crashes or exits with an error, the old
version is put back and started. The failed version is recorded (`rejected` in
`mistl update status`) and automatic updates skip it. The next release is tried
as usual, and `mistl update apply` tries the same one again.

The copy is checked again right before an automatic restart, and once more when
the old daemon hands over. If it does not work any more, the daemon does not
restart by itself, and a restart by hand puts the old version back instead of
starting the new one unwatched. Only if that fails too does the new version start
without supervision, because the alternative is no daemon.

`mistl update apply` and `install` may go ahead without a working copy, for
example when the data directory does not allow running programs. They then report
`rollback_ready: false`, and the updater never restarts into that version by
itself. If the copy cannot be written at all, they stop too.

This does not cover:

- **The first update from a release up to v0.4.0-beta.1 to one with this
  protection.** See [below](#moving-from-an-older-release).
- A new version that keeps running but does not respond or misbehaves. It is
  left alone, because stopping it could interrupt real work.
- The first start after a reboot, a login or `mistl daemon stop`. Only a
  restart of the running daemon is watched.
- State files that a new version has already converted.

To go back by hand, stop the daemon and copy `update-backup/mistl` (`mistl.exe`
on Windows) over the executable (`exe_path` in `mistl update status`). The copy
uses as much disk space as the executable and is replaced by each update.

### Moving from an older release

An update is carried out by the version being replaced, so the first move to a
release with this protection still runs the old updater (v0.4.0-beta.1 and
earlier):

| | First move, old updater | Updates after that |
| --- | --- | --- |
| Checksums, and signature if the old build has a key | Yes | Yes |
| Download | Raw binary | Archive |
| Trial run, copy of the old version, return after a crash | **No** | Yes |
| Automatic restart waits for | Streams and tunnel connections only. **Running VMs are shut down** | Everything listed above |

The new release cannot add this afterwards. To be safe, set
`update.auto_restart` to `false` or stop the VMs first, copy the old executable
somewhere, and restart when it suits. If the new version does not start, copy the
old one back.

## What was checked

Checked on 2026-12-16 with `just test-update-e2e` on x86_64 Linux: a build of this
checkout stamped `0.4.0-beta.0` updated itself from GitHub to the published
`0.4.0-beta.1`, in an isolated home directory.

| Case | Result |
| --- | --- |
| Update, then old version again on the same state | Both start |
| New CLI with the old daemon, old CLI with the new daemon | `status` works both ways |
| New version crashes at startup | Old version back in under a second, version skipped afterwards. With the published v0.4.0-beta.1 as the updater (before this change) the daemon stayed down |
| Daemon killed at eight points during the update | The executable always ran |
| File cannot be written (size limit, like a full disk) | Error, old executable untouched, no leftovers |
| Automatic update on an idle daemon | Restarted into the new version |
| Automatic update with a running QEMU guest (TCG) | Not restarted for 2.5 minutes after it was due, guest still running, reason shown |
| Guest stopped, another VM's record damaged | Not restarted, `state unknown` shown; restarted once the record was gone |
| Running version cannot be copied | Automatic update postponed, executable and daemon untouched |
| Copy damaged after staging | No automatic restart. After a restart by hand the old version is back and running |
| Old version cannot be put back (directory not writable) | Old version started from `update-backup/` |

With real `mistl lm` inference, on the same day and without internet access: two
builds of this checkout, `0.9.0` updating itself to `0.9.1` from a stand-in for
GitHub (`just test-lm-update-e2e`, Qwen3 0.6B on one CPU thread).

| Case | Result |
| --- | --- |
| Streamed API answer running when the restart was due, then an `ai chat` | Both complete (86 s and 24 s), `waits for ai: 1 running` shown |
| Idle afterwards, model still served, `GET /v1/models` every 2 s | Restarted 69 s after the last answer |
| `mistl lm run` during that restart | Complete. It talks to the engine directly, so it does not hold the restart either |
| After the restart | Same engine process, model usable from the new version, model and engine files untouched |
| API client and `ai chat` killed during an answer | Restarted, but the killed `ai chat` counted as work for another 462 s: the daemon finishes its answer (limit 600 s) |

Unit tests cover broken, truncated, oversized and swapped archives, a wrong or
missing signature, a candidate that crashes, hangs or reports another version,
and a full disk. The ones for the candidate check and the swap use Unix scripts,
so they do not run on Windows. A local AI API
request, a scheduled job, a store upload and a test stream were also seen live in
`restart_blocked_by`; the other kinds were not tried live.

| Platform | State |
| --- | --- |
| Linux x86_64 | Unit and live tests |
| Windows x86_64 | New update code type-checked; CI builds it and runs the unit tests on each push to `develop`. Replacing and restoring a running `.exe` has not been tried live |
| macOS (both), Linux aarch64 | New update code type-checked for macOS aarch64. CI builds these only for releases; not tried |

Published releases up to v0.4.0-beta.1 have no `SHA256SUMS.txt.minisig`.
Until the key is set up, updates rely on HTTPS and the checksums.

## Download size

Published sizes are what GitHub lists. The transfer is what the updater reads
per update, excluding TLS and HTTP overhead.

| v0.4.0-beta.1 | Raw binary (before) | Archive (now) | Smaller by |
| --- | ---: | ---: | ---: |
| Windows x86_64 | 69,726,208 | 22,643,888 | 67.5 % |
| Linux x86_64 | 56,100,824 | 22,255,875 | 60.3 % |
| Linux aarch64 | 51,235,144 | 21,135,505 | 58.7 % |
| macOS x86_64 | 52,224,368 | 21,546,515 | 58.7 % |
| macOS aarch64 | 49,812,192 | 20,293,624 | 59.3 % |

Only Linux x86_64 was measured as a transfer: the updater's log shows 22,255,875
bytes for the archive. `SHA256SUMS.txt` adds 1,126 bytes, and the release query a
small JSON response. The other rows are published sizes. Installs older than
this change keep downloading the raw binary, so releases must keep both files.

Other formats for the same Linux x86_64 binary, measured locally:

| Format | Bytes |
| --- | ---: |
| zstd -19 (long window) | 15,420,670 |
| xz -6 | 14,828,600 |
| zstd patch from v0.3.0 | 7,043,913 |
| zstd patch v0.3.0-beta.17 to v0.3.0 | 5,460,250 |
| zstd patch v0.3.0-beta.16 to -beta.17 | 6,790,329 |

## Priorities

| Order | What | State | Why |
| --- | --- | --- | --- |
| 1 | Compressed download | Done | Saves about 60 % with files that are already published |
| 2 | Start check and rollback | Done, with the limits above | No server needed |
| 3 | Signed releases | Verification done, **key not set up** | Everything else relies on the checksums |
| 4 | Channels | Stable and prerelease exist | Enough for now. A separate setting for "stay on beta" can wait |
| 5 | Staged rollout | Not implemented | The client could pick its own group from a local random number and the release date. Without telemetry, a pause depends on user reports |
| 6 | Better compression (zstd or xz) | Not implemented | Another 7 MB, but needs a new release asset |
| 7 | Binary patches | Not implemented | A patch was 5 to 7 MB, about 8 MB less than zstd, but needs one asset per old version and platform, and a full download as fallback |

How others do it (official documentation, read on 2026-12-16):

- **Compression and signatures.** Tauri ships updates as `.tar.gz` (macOS) and
  requires a signature that "cannot be disabled"
  ([Tauri](https://v2.tauri.app/plugin/updater/)).
- **Patches always have a full fallback.** Sparkle's patches each upgrade "from a
  single older version", and it falls back to the full update if one is missing
  or does not apply ([Sparkle](https://www.sparkle-project.org/documentation/delta-updates/)).
  Velopack chooses between a chain of patches and the full package, and allows
  one patch per GitHub release ([Velopack](https://docs.velopack.io/packaging/deltas)).
  electron-builder downloads only changed byte ranges using a block map
  ([electron-builder](https://www.electron.build/docs/features/auto-update)).
- **Staged rollout.** Sparkle splits users into 7 fixed groups and skips the wait
  for critical updates ([Sparkle](https://sparkle-project.org/documentation/publishing/)).
  electron-builder uses a percentage in the update file; a bad version can be
  pulled only by publishing a higher one
  ([electron-builder](https://www.electron.build/docs/features/auto-update)).
- **Rollback.** Android keeps the old system in a second slot and returns to it
  when the new one fails to boot
  ([Android](https://source.android.com/docs/core/ota/ab)).
- **Engines apart from the app.** LM Studio updates its inference runtimes
  separately, automatically by default, with a switch to turn that off
  ([LM Studio](https://lmstudio.ai/blog/lmstudio-v0.3.9)).
- **Hosting.** GitHub allows up to 1000 assets per release, each under 2 GiB, with
  no bandwidth limit
  ([GitHub](https://docs.github.com/en/repositories/releasing-projects-on-github/about-releases)).

## Not implemented: next steps

**Models and inference engines (mistlm).** The plan is to update these apart from
the MISTL binary. Nothing of this exists in this repository: the updater handles
only the `mistl` executable, and neither models nor engines are in it. A design
has to settle a separate signed list with its own versions, which engine versions
a MISTL release accepts, keeping the previous engine until the new one has
answered a request, and resuming multi-gigabyte downloads.

**VMs that survive an update.** Today the daemon owns the QEMU processes: it
shuts guests down when it stops, and on Linux QEMU is killed if the daemon dies.
Waiting for guests is therefore the only safe choice. Updating under a running
guest needs these pieces, in this order:

1. A small VM service that owns QEMU and is updated rarely and separately.
2. A versioned local protocol, so that a new daemon can reconnect to guests
   started by an older one and an unknown version is refused rather than guessed.
3. A single owner per guest across restarts. `fence_previous_qemu` today *kills*
   what an earlier daemon left; it would have to hand over instead.
4. For HA, no second start: the lease must stay with the VM service, and members
   of a group must not restart at the same time.

**Smaller gaps.** Watching the first start after a reboot, noticing a new version
that hangs, resuming a broken-off download, and seeing the P2P and web visitors
listed above.
