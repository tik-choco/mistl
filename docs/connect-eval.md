# Connection evaluation (loopback)

`scripts/test-connect-eval.mjs` measures first connection, direct-message
delivery and reconnection between two mistl daemons on one machine. It uses
no external services: a third daemon runs the embedded Nostr relay on
`127.0.0.1` as the only signaling server, and the peers have `ice_servers = []`
(no STUN or TURN), update checks off, and their own temporary state
directories. It starts and stops only its own daemons.

```console
cargo build --locked
just test-connect-eval --trials 10 --messages 10 --json target/connect-eval/report.json
just test-connect-eval-report     # offline check of the report logic
```

Options: `--bin PATH` (default `target/debug/mistl`), `--trials N` (5),
`--messages M` per direction (10), `--timeout SECS` per phase (60),
`--json PATH`, `--keep` (keep state directories and daemon output). It prints a
Markdown summary and exits nonzero on any failed measurement, isolation
violation or leftover process.

## What each trial measures

Each trial creates two new identities (`one`, `two`) in a new room.

| Metric | Measured from | Until |
| --- | --- | --- |
| first connect | `network on` on both peers | each lists the other online in the room |
| first message | `network on` on both peers | a DM is delivered (receiver history and sender status `delivered`) in each direction |
| message exchange | each send | delivered; `M` per direction |
| reconnect graceful | `two` restarted after `daemon stop` reports network `on` | a DM is delivered both ways |
| reconnect SIGKILL | `two` restarted after `kill -9` reports network `on` | a DM is delivered both ways |
| reconnect network off/on | `two` back `on` after `network off` then `network on` | a DM is delivered both ways |

Undelivered DMs are resent (a DM is sent once by mistl). The report counts the
attempts, and also gives each reconnect time measured from the exit of the old
process.

On Linux the script samples the daemons' sockets with `ss` every 2 seconds and
fails if a connected socket has a peer outside loopback and this machine's own
interface addresses. ICE/QUIC uses unconnected UDP sockets, which show no peer
in `ss`; without STUN/TURN and with a loopback-only signaling relay, ICE can
pair only this machine's host candidates (for example a LAN or bridge address).

## Results (2026-12-10)

Environment: Linux x86_64 (kernel 7.0), Node 22.22, debug build of mistl
`6048f39` plus the changes below. 10 trials, 10 messages per direction, 60 s
timeout. Isolation check passed in both runs (no external connections).

SDK versions:

| SDK | Version | Evaluated here |
| --- | --- | --- |
| Native (mistlib Rust crates, used by mistl) | `0.8.0-beta.6`, commit `17cdb6a` (`v0.8.0-beta.6-41-g17cdb6a`, the `MISTLIB_REF` pin) | yes |
| Web (npm / CDN `@tik-choco/mistlib`) | `0.8.0-beta.6` (beta tag) / `0.7.3` (latest tag) | no |
| Unity (`com.tik-choco.mistlib`) | `0.7.1` (mistlib-unity), or the mistlib-examples wrapper on `0.8.0-beta.6` | no |

The released `v0.8.0-beta.6` native library is not the same build as the pin:
mistl builds a `develop` commit 41 commits later.

### Re-run on mistlib v0.8.0-beta.7 (2026-12-12)

`MISTLIB_REF` now points at the `v0.8.0-beta.7` release (`8ec9705`), which
contains `17cdb6a`. Same machine, mistl `98756df` plus the pin change, 10
trials, 10 messages per direction. Every step passed (10/10), 200/200 DMs
delivered, isolation check passed.

| Metric | median / p95 (max) |
| --- | --- |
| first connect | 0.78 / 1.28 |
| first message, both directions | 1.03 / 1.78 |
| message exchange (200 DMs) | latency 0.12 (max 0.17) |
| reconnect graceful | 0.11 / 0.11 |
| reconnect SIGKILL | 0.11 / 0.61 |
| reconnect network off/on | 0.11 / 0.11 |

Reconnect after SIGKILL no longer takes about 11 seconds in most runs. Times
are from `network on` of the restarted daemon.

Times in seconds, median / p95 (max), successes out of 10:

| Metric | Before (`6048f39`) | After |
| --- | --- | --- |
| first connect | 10/10, 1.09 / 1.29 | 10/10, 0.99 / 1.28 |
| first message, both directions | 10/10, 1.29 / 1.79 | 10/10, 1.29 / 1.78 |
| message exchange (200 DMs) | 200/200, latency 0.12 (max 0.17) | 200/200, latency 0.12 (max 0.17) |
| reconnect graceful | 10/10, 28.68 / 29.18 | 10/10, 0.11 / 0.61 |
| reconnect SIGKILL | 9/10, 11.23 / 11.24 | 10/10, 11.24 / 12.14 |
| reconnect network off/on | 10/10, 24.17 / 25.67 | 10/10, 0.11 / 0.11 |

"Before" counts a SIGKILL case where no DM got through within 60 s as a
failure. With the changes, SIGKILL recovery is 0.1 s in 2 runs out of 10 and
about 11 s in the others.

### Changes made from these results

- **DID hello after a reconnect** (`src/net/peer_auth.rs`): `dm.send` needs the
  peer's DID hello to be verified again after a restart. The peer answered a
  hello at most once every 10 seconds, so the hello the restarted node sent at
  connect was not answered when the previous session had started less than
  10 seconds earlier. The peer's own hello could also be lost while the
  restart settled. The restarted node then waited for the next 30-second
  broadcast. Now the reply throttle (2 s) is cleared on every connect and
  disconnect, and the connect hello is repeated after 1.5, 4 and 10 seconds
  while the peer is unverified. The wire format is unchanged.
- **DM acks have their own rate budget** (`src/dm/limits.rs`): a peer was
  allowed 30 messages *and acks* per minute. In a two-way conversation of about
  15 messages a minute, acks were dropped, so messages that had arrived stayed
  `sent` on the sender. Acks now have their own budget of 30 per peer per
  minute; the overall limit of 300 per minute is unchanged. Messages above
  30 per peer per minute are still dropped without notice to the sender.

### Remaining issues

- **SIGKILL:** after `kill -9`, the surviving peer keeps the old ICE+QUIC
  link until it reports `Failed`, about 8 seconds later. The new link comes up
  only after that, even though mistlib has already logged that the node
  rebound to a new signaling key (`peer restarted (rejoin)`). This is in mistlib, not mistl.
- **Reorder buffer:** after a restart the restarted node sometimes logs
  `[Reorder] dropping late/duplicate message ... seq=N already past
  next_expected=M` for messages from the surviving peer. No DM was lost in
  these runs, but this is in mistlib's outgoing-sequence reset.

## Not executed

- Two machines on a LAN, real NAT traversal, TURN
- Public Nostr relays (see `just test-node-reuse-e2e`)
- Web/Wasm SDK and Unity SDK, and peers on different SDK or engine versions
- Release builds, Windows and macOS
- Long-running sessions and more than two peers
