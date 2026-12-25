# Development instances and external connections

Local builds, including `cargo build --release`, identify themselves as **dev**.
The release workflow stamps **stable**. Optimization is independent of the
distribution channel. `mistl --version` and `mistl build-info` describe the CLI
binary; `mistl daemon status` reports the daemon's build and connection mode.

Development dashboards show the version, build ID, instance, and mistlib version
at the top even when developer logging is disabled. The build ID hashes source
inputs and build settings; it is not the executable's checksum. Unknown source
provenance is reported as unknown, not inferred from the current checkout.

## Separate instances

```console
just dev
just watch
just stop
mistl --instance repro-123 daemon start
mistl --instance repro-123 network status
```

The default dev instance is unique to the build's worktree. Each instance has
separate configuration, identity keys, data, IPC token, log, and default ports.
Stable/default retains its existing OS data/config paths. Other instances use
`instances/<channel>/<instance>` under those OS paths. `--state-dir <root>` uses
`<root>/<channel>/<instance>/{config,data}` for isolated tests or portable state.
Do not manually point storage blocks, exports, sync folders, or jobs at another
instance's files. Existing configuration is not automatically copied into dev.

`just release` now builds without stopping or starting a daemon. `just dev` and
`just watch` stop only the worktree's own recognized daemon. Old executables that
cannot identify their instance must be stopped with their original CLI before
rebuilding; no process is killed by name.

`just stop` stops the worktree's development daemon without building or starting
it. It uses the debug binary, falling back to the release binary if needed, and
waits for the daemon to shut down. An already stopped daemon is a no-op.

## External connections ON/OFF

```console
mistl network off
mistl network on
mistl network status
```

While ON, `status` also gives the [reason for each signaling relay that
cannot be reached](cli.md#why-does-nothing-connect).

The Windows tray and dashboard expose the same control. It applies to the
selected instance, including P2P, external AI requests, synchronization, webhooks,
updates, external listeners, and automatic jobs. Local dashboard/IPC and local
storage remain available. This is not a system-wide firewall and does not control
other applications or proxies. AI/stream/tunnel services are paused while OFF,
including local ones, with two exceptions:

- A model started with [`mistl lm serve`](lm.md#using-it-from-mistl) can be used
  through `mistl ai chat` and the local API on `127.0.0.1`. No other provider is
  used, and nothing is provided to peers.
- `mistl stream selftest` joins no room and runs when `stream.rtsp_url` listens
  on loopback (the default). No other stream starts until ON.

`mistl stream status` and `mistl stream stop` work while OFF.

The choice is saved immediately to `network-state.json`. Applying a change
briefly restarts **only that instance** to terminate native network threads and
existing connections. `restarting` means the transition is pending; `off` in the
new daemon means the transition has completed. `mistl network on` waits up to
60 seconds for the new daemon to report `on` before it returns, so the next
command can use the connections. ON permits configured services
to run; it does not imply that any particular remote peer is reachable.

An OFF startup never starts the network services first. OFF survives shutdown,
restart, sleep, and hibernation. ON survives restart as user intent; individual
services use their existing reconnect behavior when the network returns.
Enabled AI provide/serve, relay, folder sync, scheduler, bot and tunnel settings
remain saved; an interrupted one-shot request is not replayed. Screen-capture
sessions are not automatically restarted by this switch.

### Restarts and the node ID

The P2P node ID is derived from the identity, so a restarted daemon (stop,
`daemon restart`, an ON/OFF switch, an update) comes back under the same ID.
On a clean stop the daemon leaves its rooms first, which closes its peer
connections, so peers drop the old session at once and accept the new one.
After a crash or `kill -9` peers keep the old session until their liveness
checks give up (about 5–10 seconds). Direct messages are sent once and not
retried: one sent into that stale session is lost even though the sender shows
it as sent, not delivered. With mistlib 0.8.0-beta.7 (and the earlier
`17cdb6a` pin) a peer restarts its
numbering toward the restarted node, so traffic toward it no longer waits for
the reorder buffer's gap timeout (about 8 seconds before).

A restarted node can send direct messages only after it has verified the
peer's DID hello again. Both sides send a hello when the connection comes up,
repeat it 1.5, 4 and 10 seconds later while the peer is still unverified, and
answer the peer's hello again on every new connection. Before this, a hello
lost while the restart settled left the restarted node waiting for the next
30-second broadcast, so after a clean stop or `network off`/`on` its messages
took about 24–29 seconds to get through. In the loopback evaluation
([connect-eval.md](connect-eval.md)) this now takes 0.1–0.6 seconds. After
`kill -9` it took about 11 seconds in most runs with the `17cdb6a` pin, because
the peer kept the old connection until its liveness check failed. With mistlib
0.8.0-beta.7 the same evaluation measured about 0.1 seconds (p95 0.6) after
`kill -9` too.
`just test-node-reuse-e2e` (public relays) and `just test-connect-eval`
(loopback only) measure these with isolated daemons.

The daemon handles a restarted app the same way: requests from a peer that
comes back under the same node ID are answered again. Block transfers to such
a peer can still fail: a browser or CLI vault client (MistVault) that keeps its
node ID between runs gets its escrow requests answered on the second run, but
its block fetches or saves time out. Until that is fixed, vault clients use a
new node ID for each run, as tc-books and tc-presenter do.

New instances and legacy instances without a saved choice initially start OFF.
Select ON once to permit external connections. A corrupt/unreadable state starts
OFF with an error. Failed saves are not shown as saved; a failed OFF save stops
the daemon without restarting into a previously saved ON state.

### Scheduled jobs while OFF

Managing scheduled jobs is local and works while OFF: `mistl sched add`, `set`,
`rm`, `enable`, `disable`, `ls`, `logs` and `next`, and the same actions in the
dashboard's scheduler (a remote dashboard session still cannot define a job's
command). Running jobs does not: neither automatic runs nor
`mistl sched run`. A job is an arbitrary shell command, so mistl cannot tell
whether it connects externally, and OFF must not let it run.

While OFF, `mistl sched ls` still prints each job's next scheduled time and adds a
note on stderr that jobs are not running; `sched add`, `set` and `enable` add the
same note for an enabled job. The JSON from `sched.ls` carries
`auto_run_paused: "external_connections_off"` (or `"scheduler_disabled"` when
`scheduler.enabled` is false, `null` when jobs run). `sched run` is refused with
the reason.

Turning ON restarts the daemon, and each enabled job's next run is computed from
that start, so scheduled times that passed while OFF are skipped, not made up.

## Tray and login startup

On Windows, each daemon has an icon labeled with channel, instance and version.
The menu provides external connection control, dashboard, login startup, and exit.
`--no-tray` is available for unattended tests. Linux/macOS retain the CLI/dashboard
controls; this change adds a notification-area implementation on Windows only.

```console
mistl autostart enable
mistl autostart disable
```

Autostart registration is independent from connection mode and is scoped to the
instance, including a custom state root. Dev registrations launch their current
binary path; keep that path available or disable the entry before moving it.
Stable/default keeps the existing `mistl` login entry. Dev cannot install over or
uninstall stable. Self-update is disabled in dev/preview, including manual apply.
Stable builds enable login startup by default: the first daemon start of an
instance with no recorded choice registers it. Any explicit choice (tray,
`mistl autostart enable|disable`, `mistl install [--no-autostart]`, uninstall) is
remembered in the instance's data dir and is never overridden. Dev/preview builds
never register automatically.

`just install [mistl install args]` builds the current checkout as a stable binary
(version `<latest tag>+local`, in `target/install`) and installs it over the
per-user install, restarting the installed daemon if it was running. Self-update
keeps that build until a newer release is published.

`just install-ssh <alias>... [--start] [--release] [mistl install args]` does the
same on other machines, addressed by ssh config alias. It probes each host's
OS/arch; x86_64 Linux hosts are built through WSL on Windows (same requirements
as `just release-linux`, output in `target/install-linux`), and targets this
machine can't build (e.g. aarch64, macOS) get the newest GitHub release binary
(prereleases included), checked against its `SHA256SUMS.txt`. `--release`
uses a release binary for every host. The installed daemon is restarted if it was running; `--start` also
starts it when it was not, since login autostart does not apply to headless
servers.

## Verification

```console
cargo test --locked -- --test-threads=1
cargo build --locked
node scripts/test-network.mjs
node scripts/test-node-reuse-e2e.mjs   # needs network access
node scripts/test-connect-eval.mjs     # loopback only, no external services
node scripts/test-runtime-ui.mjs
node scripts/test-ui.mjs
```

The network smoke test creates disposable instances, verifies independent keys
and ports, blocks offline operations, manages a scheduled job while OFF without
running it, exercises ON/OFF restarts, verifies abrupt
exit recovery and corrupt-state handling, and stops only its own daemons.
It does not register login startup or reboot the PC.
