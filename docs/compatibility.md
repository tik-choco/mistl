# Compatibility with published releases

What a new version of mistl keeps working for clients and data of the
published releases, how that is checked, and what is deprecated. Updating the
binary itself is covered in [updates.md](updates.md).

## What is kept

For every release pinned in [`tests/compat/releases.json`](../tests/compat/releases.json)
(today v0.3.0 and v0.4.0-beta.1 to v0.4.0-beta.4):

| Surface | Kept |
| --- | --- |
| CLI | Every command and long option stays. The old CLI works against a new daemon, the new CLI against an old daemon |
| HTTP | Dashboard pages and assets, `/api/*` downloads, Service API `/service/v1/*`, the OpenAI-compatible `/v1/*`: same status codes and top-level JSON keys |
| MCP | `mistl mcp` (stdio) of either version against the daemon of the other: `initialize` and `tools/list` |
| State | A new version opens the state an old one wrote: identity (same DID), profile, settings, stored content, API tokens, scheduled jobs, and board posts without metadata (since v0.4.0-beta.2). The old version opens it again afterwards, also after the new one saved its settings |
| Identity backup | `key export` of one version imports into the other, same DID |
| P2P | DMs between versions |

One exception: v0.4.0-beta.2 and v0.4.0-beta.3 cannot read [board](board.md) posts
with metadata. These are refused in shared channels until you allow them, and
`mistl board downgrade` prepares the board for an older version. See
[board.md](board.md#go-back-to-an-older-version).

## How it is checked

| Check | When | Covers |
| --- | --- | --- |
| `cargo test --test compat_state` ([`tests/compat_state.rs`](../tests/compat_state.rs)) | Every push, with the other tests (`just ci`, `release.yml`) | The state files the releases wrote ([`tests/compat/fixtures/`](../tests/compat/fixtures)) pass `daemon state-check` unchanged; a newer state format and a damaged file are refused; every pinned release has such files; every command and option in [`cli-v0.4.0-beta.1.txt`](../tests/compat/cli-v0.4.0-beta.1.txt), [`cli-v0.4.0-beta.3.txt`](../tests/compat/cli-v0.4.0-beta.3.txt) and [`cli-v0.4.0-beta.4.txt`](../tests/compat/cli-v0.4.0-beta.4.txt) still exists. Offline, a few seconds |
| `just test-compat-e2e` ([`scripts/test-compat-e2e.mjs`](../scripts/test-compat-e2e.mjs)) | By hand; weekly and before every release in CI ([`compat.yml`](../.github/workflows/compat.yml)) | Everything in the table above with the real release binaries, each SHA-256 checked against the pin. Offline except `--p2p` (public signaling). About 10 s, 20 s with `--p2p` |
| `just test-board-compat-e2e --old <v0.4.0-beta.3>` ([`scripts/test-board-compat-e2e.mjs`](../scripts/test-board-compat-e2e.mjs)) | By hand | Board metadata with the real release: a shared channel with an older member, and going back and updating again without losing posts. Loopback only, about 90 s |
| `ONLY=state just test-migration-e2e <old> <new>` | By hand | The updater's data check and state snapshot, see [updates.md](updates.md#what-was-checked) |

A tag runs the cross-version check before anything is published: `release.yml`
calls `compat.yml` and the release job waits for it. A failure stops the
release: GitHub skips a job whose needed job failed, and the release job has no
condition that would run it anyway. `tests/compat_state.rs` fails on every push
if that chain is broken (`compat` no longer needed, `always()`, `failure()` or
`cancelled()` on the release job, `continue-on-error` or `|| true` in
`compat.yml`). The weekly run uses `--p2p` and the default branch, since GitHub
runs schedules, and offers the manual run, only for workflows on that branch.
Each run uploads `matrix.json` and `matrix.md` as the `compat-matrix` artifact.

Run it locally with a stable-channel build:

```sh
MISTL_BUILD_CHANNEL=stable cargo build --profile lab --bin mistl
just test-compat-e2e --new target/lab/mistl [--p2p] [--out DIR]
```

It downloads the pinned binaries once into `$TMPDIR/mistl-compat-cache` (or
`--cache DIR`), or takes local copies with `--old TAG=PATH`. Every daemon runs in
its own home and state directory, offline unless `--p2p` is given. Only Linux
x86_64 binaries are pinned.

### After a release

Add the release to `tests/compat/releases.json` (tag, commit, SHA-256 of the
Linux x86_64 binary from `SHA256SUMS.txt`, build id from `mistl --version`), and
add a fixture: start the release on a fresh instance, set a setting, stop it,
and copy `config/config.toml`, `data/ui-state.json`, `data/network-state.json`
and, since v0.4.0-beta.2, `data/state-format.json` to
`tests/compat/fixtures/<tag>/`. Never add identity keys, dashboard or API
tokens. If the release added commands or options, add a CLI list made from its
`--help` output and name it in `tests/compat_state.rs`. What only newer releases
have (commands, dashboard files, board posts) is checked from the release that
added it, see `hasBeta2` in the script.

## Results

### Develop `5edb208` and `cb4d463`, all five pinned releases

2026-12-26, x86_64 Linux, isolated like the release candidate below. Stable
channel `lab` builds (version not stamped, `0.1.0`) against the published
binaries, each matching its pinned SHA-256 and build id. This took two runs:
`5edb208` against the first four releases, and `cb4d463` against v0.4.0-beta.4.
The two commits differ only in `docs/` and `tests/`, not in the source of mistl.

| | v0.3.0 | v0.4.0-beta.1 | v0.4.0-beta.2 | v0.4.0-beta.3 | v0.4.0-beta.4 |
| --- | --- | --- | --- | --- | --- |
| Develop commit | `5edb208` | `5edb208` | `5edb208` | `5edb208` | `cb4d463` |
| Passed | 112 | 112 | 141 | 141 | 142 |
| Failed | 0 | 0 | 0 | 0 | 0 |
| `n/a` | 10 | 10 | 7 | 7 | 7 |
| Changed | 1 | 1 | 1 | 1 | 0 |

The run of `cb4d463` also covered v0.3.0 and v0.4.0-beta.1, with the same
numbers. The change is the same `notice` key as below, which v0.4.0-beta.4
already has. v0.4.0-beta.4 also accepts state format 2 in its state check and
refuses format 3.

**Not** run: P2P, and opening a protected root key with v0.4.0-beta.4.

### Develop `fe1a11e`, with v0.4.0-beta.2 and v0.4.0-beta.3 pinned

2026-12-25, x86_64 Linux, isolated like the release candidate below. A stable
channel `lab` build of `fe1a11e` (version not stamped, `0.1.0`) against the four
published binaries, each matching its release's `SHA256SUMS.txt`:

| | v0.3.0 | v0.4.0-beta.1 | v0.4.0-beta.2 | v0.4.0-beta.3 |
| --- | --- | --- | --- | --- |
| Passed | 112 | 112 | 141 | 141 |
| Failed | 0 | 0 | 0 | 0 |
| `n/a` | 10 | 10 | 7 | 7 |
| Changed | 1 | 1 | 1 | 1 |

The change is one more key, `notice`, in `GET /service/v1/caps`. A key that is
only added does not fail the check (it does with `--strict`). For the two newer
releases the run also covers the commands and dashboard files they added, the
local AI API of the old daemon, and board posts through update and downgrade.

P2P with v0.4.0-beta.2 and v0.4.0-beta.3 was **not** run: nothing was exchanged
over a real network.

### Release candidate `0d912c1`

2026-12-18, x86_64 Linux, in an isolated network namespace (bubblewrap
`--unshare-net`: loopback only, no route to any relay or signaling server) with
its own home and state directories. The candidate was built from a clean
checkout of develop `0d912c1` the way `compat.yml` builds it (stable channel,
`lab` profile, stamped `0.4.0-beta.2`, mistlib `8ec9705`):

| Binary | Commit | SHA-256 |
| --- | --- | --- |
| Candidate | `0d912c1`, clean | `b335ba8aa6bb89e99f3bdaf7d6eb2d28036580a8b4e0f89f38a177f531f45c75` |
| v0.3.0 (published) | `ba20778` | `376a7f8cd3b0cde6250513a2ca6b308a88217a52c536200160ee13b08aa2f40d` |
| v0.4.0-beta.1 (published) | `1a58ae8` | `d4254216374c68e189a1a99de4dbefa5f9755be5335e9c0caa989c19a24b2940` |

Every check passed against both releases, with the same `n/a` as below
([matrix](compat/matrix-2026-12-18-0d912c1.md), [`.json`](compat/matrix-2026-12-18-0d912c1.json)).
P2P was **not** run: without a network there is no signaling server, and the
published releases cannot use a local one.

To see the gate stop, the same commit was built with one change: `instance.json`
written with `"schema":2`. The run exited with 1 and 12 failures: each old
client and old state against that build, for example "Instance marker" and the
new daemon not starting on old state
([report](compat/broken-marker-2026-12-18.md)). In CI that exit fails the
`compat` job, so the release job is skipped.

### Develop before the commit

2026-12-18, x86_64 Linux: a build of develop (`0b96723` plus the changes of that
day) stamped `0.4.0-beta.2`, against the published binaries. Full matrix:
[compat/matrix-2026-12-18.md](compat/matrix-2026-12-18.md) and
[`.json`](compat/matrix-2026-12-18.json).

| | v0.3.0 | v0.4.0-beta.1 |
| --- | --- | --- |
| Pinned commit | `ba20778` | `1a58ae8` |
| Binary SHA-256 | `376a7f8c…` | `d4254216…` |
| Old CLI → new daemon, 22 commands | Pass (3 `n/a`) | Pass (3 `n/a`) |
| New CLI → old daemon, 22 commands | Pass (3 `n/a`) | Pass (3 `n/a`) |
| HTTP, 45 requests | Pass (3 `n/a`, see below) | Pass (same) |
| MCP both ways | Pass | Pass |
| Upgrade, then downgrade | Pass | Pass |
| Identity backup both ways | Pass | Pass |
| DM old → new, new → old | Pass, discovery 3.7 s, delivery 3 to 8 ms | Pass, discovery 4.4 s, delivery 3 ms |
| Commands and options removed since | None of 255 commands and 1,352 options | None (same set) |

`n/a` in the matrix: `config get` refuses to run offline in all three versions,
old daemons do not start the local AI API offline so `/v1/*` was only checked on
the new one, a missing MCP pairing and a missing route answer alike (404), and
old releases cannot add a scheduler job offline.

### What a new version changes in old state

From the upgrade run, files under the instance directory:

| File | Change | Old versions afterwards |
| --- | --- | --- |
| `data/identity/identity.json` | Added: the identity in one file. The old key files stay as they were | Use the old files, same DID |
| `data/identity/*`, only after `mistl key protect --yes` | The key is encrypted, `key.pkcs8.b64` is a note | Up to v0.4.0-beta.3: stop with an error, and do not create a new key. [Refuse rollback](updates.md#rollback-with-a-protected-root-key) to these releases while protected. v0.4.0-beta.4 has `key protect` itself |
| `data/state-format.json` | Added: `{"format":1,"written_by":...}`. Format 2 while the root key is protected | v0.3.0 and v0.4.0-beta.1 ignore it. v0.4.0-beta.2 and beta.3 refuse format 2 in their state check, v0.4.0-beta.4 accepts it |
| `data/authz/tokens.json` | Rewritten when a token is used (last use) | Read it, the token still works |
| `config/config.toml` | Rewritten in the new shape when a setting is saved, with every new section | Ignore the sections they do not know |

## Deprecated

Nothing of the CLI, the HTTP routes or MCP has been removed or deprecated since
v0.3.0. These settings are still read but are moved to their new place the first
time a config is loaded, and are no longer written:

| Old setting | Now |
| --- | --- |
| `[ai] upstream_url`, `upstream_api_key`, `default_model`, `temperature` | An entry of `[[ai.providers]]` and a preset |
| `[ai] room_id`, `presets`, `default_preset_id`, `tts_preset_id`, `stt_preset_id`, `advertised_models` | `[ai] default_ref`, `tts`, `stt` and the providers' `shared` models |
| `[stream] relay_room`, `share_room` | `[stream] room` |
| `[mailbox] chat_rooms`, `chat_relay` | `[chat_relay] rooms`, `enabled` |
| `[storage] room_id = "a"` | `room_ids = ["a"]` (the old form is still accepted) |

A config moved this way cannot go back to the old fields. v0.3.0 and
v0.4.0-beta.1 already read the new ones, so this does not stop a downgrade.

Rules for later changes:

- A command or option stays listed and working. Say in its help that it is
  deprecated and what replaces it, and add it to the table above.
  `tests/compat_state.rs` fails when one disappears.
- A setting that changes its name is read under both names and written under the
  new one.
- `data/instance.json` stays exactly `{"schema":1,"channel":...,"instance":...}`.
  Published releases refuse to start on any other content, an extra field too.
- A release that writes state the previous releases cannot read raises
  `STATE_FORMAT` (`src/update/state_format.rs`). Releases with the data check
  then refuse to update to an older version on that data, and the cross-version
  check shows the break.
- A rollback keeps `auth-state/`, `identity/grants.json` and
  `identity/revocations.json` as the newer release wrote them, but restores
  `state-format.json`. A release that changes one of these files must therefore
  still read the previous form, and must recognize the form from the file itself,
  not from `STATE_FORMAT`. The older release
  [refuses the file](updates.md#device-permissions-after-a-rollback) until it is
  updated again, so keep writing the previous form for one release if you can.
  For `grants.json`, see [below](#version-of-identitygrantsjson).

### Version of `identity/grants.json`

The file names its own form in `v`. Version 1 is the form v0.4.0-beta.4
published, and does not change any more. mistl reads `v` before anything else and
refuses a version it does not know with an error that names it. The file stays
as it is.

- Any change to the form raises `v` to 2 or higher, also a field that is only
  added: version 1 is read strictly, so an unknown field in it counts as damage.
- A release that knows a newer version still reads version 1.
- If possible, the first release that reads the new version keeps writing the
  previous one, without the new fields, and only the next release writes the new
  one. Going back by one release then still works.

Limits:

- v0.4.0-beta.4 parses the whole file before it looks at `v`. It refuses a newer
  version too and leaves the file alone, but if a field was added, its error is
  about an unknown field and does not mention the version. From that error alone,
  a newer file cannot be told from a damaged one.
- `state-format.json` does not show the version of `grants.json`. Its format only
  says whether the root key is protected, and a rollback restores it but not
  `grants.json`. The data check before an update does not look at `grants.json`
  either.
- Going back by hand to a development build from before v0.4.0-beta.4 is not
  covered. Some of these builds also write `v: 1` but do not know all of its
  fields, and refuse the file.

## Incompatible or not checked

- **Updating from v0.4.0-beta.1 and earlier.** Their updater has neither the data
  check nor the snapshot; the first move runs it. Follow
  [the manual steps](updates.md#moving-from-an-older-release).
- **Going back after a new version kept running.** The snapshot is restored only
  after a crash at startup, or with `mistl update restore-state`. An old version
  reads the new state as shown above, but nothing guarantees it for a later
  state format. The updater refuses to go back to v0.4.0-beta.3 or
  earlier on format 2 (protected root key).
- **Not run:** Windows, macOS and aarch64 binaries; P2P over a local relay (the
  old releases have no `[network] signaling_relays`); tunnels, VMs and inference
  between versions; MCP with a paired provider; storage folder sync, escrow and
  web hosting between versions; settings and state of features not used in the
  runs (for example VM definitions, bot pipelines, Nostr events), and setting
  values that only the new version knows (an old version may refuse such a
  `config.toml`).
