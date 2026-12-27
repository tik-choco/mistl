# Updates

How the self-updater (`mistl update`, `[update]`) behaves today, what has been
checked, and what is planned. Signing is covered in
[release-signing.md](release-signing.md).

## How an update happens

1. The daemon asks GitHub for the newest release 30 s after start and then every
   `update.check_interval_hours` (default 6). Prereleases are offered only with
   `update.prerelease = true` or to a build that is itself a prerelease.
2. It downloads `SHA256SUMS.txt`. In a build with an embedded release key, the
   signature must verify before any checksum is used. With two embedded keys
   (minisign and SLH-DSA), both signatures must.
3. It downloads the compressed archive, checks its SHA-256, unpacks the binary in
   memory and checks that against the checksum of the **raw** binary. If the
   archive is missing or fails any check, it downloads the raw binary instead.
   Before this download, the running version is copied to `update-backup/` in the
   instance's data directory and the copy is run once with `--version`. If that
   fails, an automatic update is postponed until the next check.
4. The new binary is written next to the current one and run the same way. If it
   cannot start here (for example because the system's glibc is too old) or
   reports another version, it is dropped.
5. The new binary checks the instance's owner marker, config, state format and
   top-level JSON files. It reads the data without starting a daemon or changing
   any files. If it reports a problem, the update is rejected. Older releases
   without this check can still be installed, unless the root key is
   [protected](identity.md#protecting-the-key): they cannot read it.
6. The new binary replaces the executable with a rename.
7. With `update.auto_restart`, the daemon restarts once nothing is in use.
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
| VMs | Yes: a guest that is starting, running or stopping, a VM operation, a leftover QEMU process, membership in a VM group (HA). A running guest with [`[vm] keep_on_restart`](vm.md#keep-guests-running-while-the-daemon-restarts) does not count, because the next daemon takes it over (`"survives_restart": true`) |

- If the VM state cannot be read, the daemon does not restart by itself. The
  reason is then `vm: state unknown: ...`.
- Work that ended less than 60 s ago still counts, because it may be one step of
  a longer job. The check runs once a minute and there is no upper limit on the
  wait: a host with a VM that never stops and does not survive a restart keeps the
  old version until someone restarts it. `mistl daemon restart`, or `mistl update apply --restart`, restarts at once
  and **shuts running VMs down**, except those started with
  [`[vm] keep_on_restart`](vm.md#keep-guests-running-while-the-daemon-restarts).
- After preparing the rollback copy, the daemon rechecks active work
  and automatic update policy before asking to restart. Work arriving in the
  remaining gap after the final check can still be cut off.
- A restart caused by saving a setting waits only for streams and tunnel
  connections, not for VMs.

### Rollback with a protected root key

**Refuse the rollback** if the target mistl cannot read the
[protected root key](identity.md#protecting-the-key), including when it lacks
`daemon state-check`. This policy applies to automatic and manual rollback,
including an OS slot switch. The policy allows no override, even for urgent
VM recovery. If an older error message suggests removing protection, keep
the key protected and choose a compatible build.
An unreadable key would disable operations that require the owner's identity.
Keeping the current version leaves the option to relax this rule later, once
recovery tests show that the same DID and signing still work across the switch.

The updater checks candidates before installation. Do not assume this check
also runs when a supervisor restores a binary, someone copies a file or the
bootloader selects a slot. Apply the same rule when choosing a recovery path.

Two MISTL OS decisions remain in effect:

- **Keep the existing shared overlay.** A mistl installed in the shared upper
  layer takes precedence across A/B slots. Without it, the selected slot
  supplies mistl. Switching slots alone therefore guarantees neither a change
  of version nor compatibility. Revisit pinning if a required OS rollback
  cannot retain a compatible mistl. Test both slots and fallback boot with
  and without the shared binary before changing the mechanism.
- **Leave existing plaintext in OS snapshots.** Automatic cleanup could
  destroy the last recoverable copy. Restrict access as for a private key.
  `mistl key protect` does not secure these separate OS backups. Reconsider
  cleanup only after an independent protected backup has restored the same
  DID and vault codes in a recovery test and the owner approves deletion.

#### Urgent VM recovery

1. If the guest is reachable, leave it running. Avoid stopping the daemon
   or rebooting just to revert mistl. Check [guest survival](vm.md#keep-guests-running-while-the-daemon-restarts)
   before any restart.
2. Keep or return to the last working OS slot with a compatible mistl.
   Before switching, identify the binary that would actually run, including
   any shared override. Run that binary's `daemon state-check` against the
   existing instance with the service's user, config and data directories.
   If the check is unavailable or fails, stay on the compatible system or
   obtain a compatible build. Do not unprotect the key, restore plaintext
   or roll back instance state to get past a refusal.
3. Start the compatible service if needed. Check `mistl daemon status` and
   compare the DID from `mistl key protect` with the recorded root DID.
   A state check alone does not verify key store access. If the identity
   cannot be unlocked or differs, stop here and follow
   [key recovery](identity.md#key-stores-and-rollback).
4. Check `mistl vm status <id>`. For a stopped guest, confirm no other host
   owns its disk before running `mistl vm start <id>`. For an unmanaged
   guest the same command retries takeover. Never launch a second copy.
   Recheck status and verify the guest's service responds.

### When the new version does not work

After the old daemon stops, the kept copy of the old version saves small config
and data files under `update-backup/state/` in the instance's data directory.
It then starts the new daemon and watches it for 60 s. If the new daemon crashes
or exits with an error, the old files are restored before the old version is
put back and started. This restores files the new version changed or removed.
Files it added stay in place and are logged. A failed snapshot is logged and
the new daemon still starts.

The failed version is recorded (`rejected` in `mistl update status`) and
automatic updates skip it. The next release is tried as usual, and
`mistl update apply` tries the same one again.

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
- The root key, its backups and the vault codes in `identity/`. They are never
  put into a snapshot, and are not restored from one made by v0.4.0-beta.3 or
  earlier, so that no plain copy outlives or undoes `mistl key protect`.
- Device permissions and revocations: `auth-state/`, `identity/grants.json` and
  `identity/revocations.json`. They are never put into a snapshot, and are not
  restored from one made by v0.4.0-beta.4 or earlier, neither after a crash nor by
  `mistl update restore-state`. See [below](#device-permissions-after-a-rollback).
- Files over 8 MiB, files skipped once the snapshot would exceed 64 MiB, and
  excluded files such as daemon logs, VM disks, model caches, and store blocks.

Before a manual rollback, [check the target version](#rollback-with-a-protected-root-key).
If compatible, stop the daemon and run `mistl update restore-state`. It
restores the latest snapshot and reports the versions and file counts. Use
`--json` for a JSON summary. To put the old executable back too, copy
`update-backup/mistl` (`mistl.exe` on Windows) over the executable (`exe_path`
in `mistl update status`). [Board](board.md) posts written since the snapshot are
not lost: they stay in a copy, whose path is printed, and `mistl board import`
adds them after updating again. The `restore-state` of v0.4.0-beta.3 and earlier
does not keep this copy, so run the command of the newer version before you put
the old executable back. The copy of the executable uses as much disk space as
the executable and is replaced by each update.

#### Device permissions after a rollback

The current `auth-state/`, `identity/grants.json` and `identity/revocations.json`
always stay, also what the failed version wrote. An older copy would bring back
a device you removed, and the daemon would sign a second state record under a
number its peers already have. That is a [conflict](state-records.md#conflicts-and-succession),
which stops issuing.

If the newer version wrote one of these files in a form the old version cannot
read, the old version leaves the file as it is and does not start over with an
empty one:

| File | In the old version |
| --- | --- |
| `auth-state/records.json` | Grant access is blocked, so devices cannot connect as you. `mistl key state` shows why. The rest of the daemon runs |
| `identity/grants.json` | No grants are issued or renewed. Existing ones work until they expire, and `mistl key revoke-device` still removes a device |
| `identity/revocations.json` | `mistl key revoke` is refused, because its new document would lose earlier revocations. If they were not imported into the state records yet, Grant access is blocked too |

To get out of this, install the newer version again or a later one that reads the
file (`mistl update apply`; the version that failed is skipped only by automatic
updates). Do not delete the files or put older copies back.

The `restore-state` of v0.4.0-beta.4 and earlier does put the old files back. Run
the command of the newer version instead, before you put the old executable back.
The return after a crash is also carried out by the version being replaced, so
an update from one of those releases can still put them back. Check
`mistl key devices` afterwards, and revoke a device again if it is no longer shown
as revoked.

### Moving from an older release

An update is carried out by the version being replaced, so the first move to a
release with this protection still runs the old updater (v0.4.0-beta.1 and
earlier):

| | First move, old updater | Updates after that |
| --- | --- | --- |
| Checksums, and signature if the old build has a key | Yes | Yes |
| Download | Raw binary | Archive |
| Trial run, copy of the old version, return after a crash | **No** | Yes |
| Pre-update data check and state snapshot | **No** | Yes, once the running version supports them |
| Automatic restart waits for | Streams and tunnel connections only. **Running VMs are shut down** | Everything listed above |

The new release cannot add this afterwards, so do the first move by hand. With the
default settings v0.4.0-beta.1 restarted by itself about a minute after it
downloaded the update and shut the running VM down. Start with step 1 **before**
a newer release is out, or as soon as you can. These steps were
[run on Linux](#what-was-checked); the Windows commands were not.

1. Turn the old updater off. This applies at once, even while a restart is due.

   ```sh
   mistl config set update.auto_restart false
   mistl config set update.auto_apply false
   mistl update status
   ```

2. Keep a copy of the old version outside its directory. `exe_path` from
   `mistl update status` is the file to copy; the copy must report the old version.

   ```sh
   cp "<exe_path>" ~/mistl-old && ~/mistl-old --version
   ```
   ```powershell
   Copy-Item "<exe_path>" "$HOME\mistl-old.exe"; & "$HOME\mistl-old.exe" --version
   ```

   If `staged` was not `null`, the file has already been replaced. Then take the
   old version from the running daemon on Linux (`pid` is in `mistl daemon status`):
   `cp /proc/<pid>/exe ~/mistl-old`. On other systems download it from its release
   page, with the version and system in the file name, and compare it with
   `SHA256SUMS.txt`.

3. Download the new version. This does not restart anything, and VMs keep running.
   The other commands try the new program. If one fails, put the old file back as
   [below](#if-the-new-version-does-not-start); the old daemon is still running, so
   nothing has stopped yet.

   ```sh
   mistl update apply
   mistl --version         # the new version
   mistl status            # the new program talks to the old daemon
   ```

   From here on, every daemon start uses the new version, so do not reboot and do
   not change settings that restart the daemon until you are ready.

4. When it suits, finish streams, transfers and other work, stop each VM
   (`mistl vm ls`, `mistl vm stop <id>`) and restart.

   ```sh
   mistl daemon restart
   mistl daemon status     # "version" is the new one
   mistl vm start <id>     # for each VM
   ```

5. Only now turn automatic updates on again. Before the restart the old updater
   would still act on it.

   ```sh
   mistl config set update.auto_apply true
   mistl config set update.auto_restart true
   ```

#### If the new version does not start

Use this procedure only if the kept copy can [read the current key](#rollback-with-a-protected-root-key).
After the restart `mistl daemon status` fails, and the old updater does not bring
anything back. If a daemon of the new version is still running, stop it first. When
the new program does not work at all, the kept copy takes the same commands
(`~/mistl-old daemon stop`). Put the copy in place and start the daemon. Leave
automatic updates off, and try again by hand with a later release.

```sh
cp ~/mistl-old "<exe_path>.new" && mv "<exe_path>.new" "<exe_path>"
mistl daemon start
```
```powershell
Copy-Item "$HOME\mistl-old.exe" "<exe_path>" -Force
mistl daemon start
```

If you put the old file back before any restart, `mistl daemon start` is not
needed. The daemon still believes the update is in place, so restart it when
convenient before you run `mistl update apply` again.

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

The [first move](#moving-from-an-older-release) on the same day and platform, with
`just test-migration-e2e`: the published v0.4.0-beta.1 file, unmodified, updating
itself to a build of this checkout stamped `0.4.0-beta.2`. The releases came from
a local stand-in for GitHub, unsigned like the published ones. Each case had a
running QEMU guest (TCG) with a file in it.

| Case | Result |
| --- | --- |
| Nothing prepared, automatic updates on | Restarted by itself after 68 and 75 s (two runs), guest shut down, no copy of the old version. The guest started again with its file |
| Steps 1 to 4 | No restart in 150 s after step 1 and another 150 s after step 3, guest running. After step 4 same identity and settings, guest starts with its file |
| After step 5, next update crashes at startup | Waited for the guest, restarted once it was stopped, and the version from the first move came back by itself. Guest starts with its file |
| Step 1 only after the old updater had replaced the file | The restart that was due did not happen in 200 s. Old version copied from `/proc/<pid>/exe` |
| New version broken, noticed in step 3 | Old file put back, daemon and guest not interrupted |
| New version broken, restarted anyway | Daemon stayed down until the copy was put back. Guest starts with its file |
| Back to v0.4.0-beta.1 after the new version had used the same state | Starts, guest starts with its file |

The data check and the state snapshot, on 2026-12-18: two builds of this checkout,
`0.4.0-beta.2` updating itself to `0.4.0-beta.3` from the same stand-in for GitHub
(`just test-migration-e2e` with `ONLY=state`, no VM).

| Case | Result |
| --- | --- |
| `state-format.json` says format 99 | `update apply` refused with "cannot use this instance's data: ... state format 99", executable unchanged, version recorded as rejected. After format 1 was put back, `update apply` staged it |
| Restart into the new version | Snapshot with `config.toml` in `update-backup/state/`, new version runs |
| Next release changes `config.toml` and `ui-state.json`, then exits with an error | Previous version back by itself, both files byte for byte as before (2 restored, 11 unchanged) |
| `mistl update restore-state` | Refused while the daemon runs. Once stopped, it put back a damaged `config.toml` |

Which old clients and which old state the new version accepts is in
[compatibility.md](compatibility.md).

Under a running guest with `[vm] keep_on_restart`, on 2026-12-17: two builds of this
checkout, `0.9.0` and `0.9.1`, with the same stand-in for GitHub (`just
test-migration-e2e` with `ONLY=kept`, TCG).

| Case | Result |
| --- | --- |
| `mistl update apply --restart` | New version runs; same QEMU process and SSH connection, longest silence 0.38 s |
| Next update crashes at startup | Previous version back by itself and has the guest; same QEMU process and SSH connection, longest silence 0.38 s |

With real `mistl lm` inference, on 2026-12-16 and without internet access: two
builds of this checkout, `0.9.0` updating itself to `0.9.1` from a stand-in for
GitHub (`just test-lm-update-e2e`, Qwen3 0.6B on one CPU thread).

| Case | Result |
| --- | --- |
| Streamed API answer running when the restart was due, then an `ai chat` | Both complete (86 s and 24 s), `waits for ai: 1 running` shown |
| Idle afterwards, model still served, `GET /v1/models` every 2 s | Restarted 69 s after the last answer |
| `mistl lm run` during that restart | Complete. It talks to the engine directly, so it does not hold the restart either |
| After the restart | Same engine process, model usable from the new version, model and engine files untouched |
| API client and `ai chat` killed during an answer | Restarted, but the killed `ai chat` counted as work for another 462 s: the daemon finishes its answer (limit 600 s) |

With both at once, on 2026-12-18: a guest with `[vm] keep_on_restart` that hashes a
chain, one SSH connection that stays open until the last row, and a model answering. Two builds of this checkout, `0.9.0` and `0.9.1`, no network, automatic
updates on, no command given for the updates (`just test-update-busy`, TCG, Ubuntu
24.04 guest with 1 vCPU and 1 GiB, Qwen3 0.6B on one CPU thread).

| Case | Result |
| --- | --- |
| `0.9.1` downloaded during an answer | Not restarted until the answer was complete (225 s), `waits for ai: 1 running` shown. Before this change the running guest still held the restart 240 s after the answer |
| Idle afterwards, guest still working | Restarted 77 s after the answer. No daemon for 0.2 s, guest managed again after 0.4 s, next answer complete after 1.1 s |
| Next update takes the guest over, then dies after 25 s | `0.9.1` back after 0.1 s, guest managed again after 0.3 s, next answer complete after 0.7 s |
| Next update crashes at startup | `0.9.1` back after 0.3 s, guest managed again after 0.5 s, next answer complete after 0.9 s |
| All of the above | Same QEMU and engine process, guest not rebooted, no step of the chain and no SSH line missing, longest silence 0.34 s, model files untouched |
| 130 s after that | The version that failed is not tried again |
| Guest without the setting, next update | Not restarted for 130 s after the wait was first shown, `waits for vm: <id> is running` |

Unit tests cover broken, truncated, oversized and swapped archives, a wrong or
missing signature (either of the two, by another key, or of an older release), a candidate that crashes, hangs or reports another version,
and a full disk. The ones for the candidate check and the swap use Unix scripts,
so they do not run on Windows. `tests/update_watch.rs` does: real processes undo a
new version that cannot be executed, and one that exits with an error while its
file is in use. It also removes a device and revokes a key after the snapshot,
and lets a new version crash after it signed a state record: the revocations
stay, and a peer that has all records sees no conflict. A local AI API
request, a scheduled job, a store upload and a test stream were also seen live in
`restart_blocked_by`; the other kinds were not tried live.

| Platform | State |
| --- | --- |
| Linux x86_64 | Unit and live tests |
| Windows x86_64 | New update code type-checked; CI builds it and runs the unit tests and `tests/update_watch.rs` on each push to `develop`. A complete update that replaces a running `.exe`, and the first move, have not been tried live |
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

**VMs that survive an update.** By default the daemon owns the QEMU processes: it
shuts guests down when it stops, and on Linux QEMU is killed if the daemon dies.
[`[vm] keep_on_restart`](vm.md#keep-guests-running-while-the-daemon-restarts)
lets a guest outlive a restart by hand, without a separate VM service: QEMU runs on
its own, and the next daemon finds it by process identity and reconnects over QMP.
Still missing, in this order:

1. Guests with `passt`, and a systemd service of MISTL OS that allows them to stay
   (`KillMode=process`, tried in a VM).
2. A check that the version to be started can take the guests over. The updater
   only moves to newer versions and relies on them to do so. It does not go back
   if one cannot: the guest then keeps running as `unmanaged`.
3. Template VMs, whose SSH forward belongs to the daemon.
4. For HA, no second start: the lease must outlive the daemon, and members of a
   group must not restart at the same time.

**Smaller gaps.** Watching the first start after a reboot, noticing a new version
that hangs, resuming a broken-off download, and seeing the P2P and web visitors
listed above.
