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

## Current results: mistlib v0.8.0-beta.7 (2026-12-12)

Environment: Linux x86_64 (kernel 7.0), Node 22.22, debug build of mistl
`1ea8dbf` (clean), `MISTLIB_REF` = the `v0.8.0-beta.7` release (`8ec9705`).
10 trials, 10 messages per direction, 60 s timeout. Every step passed (10/10),
200/200 DMs delivered, isolation check passed. An earlier run on `98756df` plus
the same pin gave the same figures within 0.2 s.

Times in seconds, successes out of 10:

| Metric (beta.7) | Success | median | p95 (max) |
| --- | --- | --- | --- |
| first connect | 10/10 | 0.88 | 1.08 |
| first message, both directions | 10/10 | 1.28 | 1.29 |
| message exchange (200 DMs) | 200/200 | latency 0.12 | max 0.17 |
| reconnect graceful, from `network on` | 10/10 | 0.11 | 0.61 |
| reconnect graceful, from old process exit | 10/10 | 0.34 | 0.84 |
| reconnect SIGKILL, from `network on` | 10/10 | 0.11 | 0.61 |
| reconnect SIGKILL, from old process exit | 10/10 | 0.34 | 0.84 |
| reconnect network off/on, from `network on` | 10/10 | 0.11 | 0.11 |
| reconnect network off/on, from old process exit | 10/10 | 0.74 | 0.74 |

A 0.61 s value is a run where the first DM was not delivered and the resend
went through.

### What the surviving peer shows (beta.7)

Same setup, observed with `peers.ls` on the surviving daemon every 0.25 s
(3 runs with a restart 3 s after `kill -9`, 1 run without a restart):

| Case | `peers.ls` on the surviving peer |
| --- | --- |
| peer killed, restarted 3 s later | stays `online: true` throughout; the restarted daemon reached `network on` 0.23 s after start and was verified again 0.01 s after that; a DM was delivered 0.12 s after `network on` |
| peer killed, not restarted | `online: true` for 8.1 s, then `online: false` with `rooms: []` (`last_seen_ms` kept) |

No field says "reconnecting": a peer is `online` while its DID hello is
verified, and the old link is dropped about 8 seconds after `kill -9`. The
dashboard's peer list polls `peers.ls` every 10 seconds
(`src/web/assets/features/peers.js`). Before the UI change below, that could
show a killed peer as online for up to about 18 seconds (estimated from the
code, not measured). A DM sent to it in
that time stays `sent`; mistl does not resend it, and the old UI showed a
single ✓ "Sent". The dashboard's Diagnostics page has no network check.

#### What the messenger shows now

- `peers.ls` and `peers.get` add `verified_ms` to online peers: the wall-clock
  time (ms) of the newest verified DID hello across rooms. Offline peers have
  no `verified_ms`.
- The open conversation refreshes `peers.ls` on every messenger tick (3 s) and
  right after a send. The state can lag by about 3 s plus the 8 s link drop,
  not 10 s plus 8 s. The global 10 s poll is unchanged.
- The header shows "Online · confirmed 12 s ago" (also in Japanese and
  Chinese).
- A message has three wordings: "Sent — waiting for confirmation" (the
  daemon accepted it), "Delivered to the recipient" (the ack came back), and
  "Not sent: no connection to the recipient".
- A message still `sent` after 10 s (an ack normally takes about 0.12 s) shows
  `?`, the label "Not confirmed" and a "Send again" button. Text messages that
  `failed` get the button too. While any message from the last 24 hours is
  unconfirmed, a banner says that the recipient may have disconnected and
  that nothing is resent automatically.
- "Send again" is an explicit click. It sends a new message, so a recipient
  that did get the first one sees it twice. There is no automatic resend; that
  policy is still undecided.
- A `dm.send` error "is offline: no shared room" is shown as "The recipient is
  offline, so the message was not sent. Send it again when they are online."

#### Live check of the UI change

Run with `just test-peer-gone` (`--scenario peer-gone`, 3 trials by default).
Per trial it runs two isolated loopback cases: (A) `kill -9` of "two", not
restarted; (B) `kill -9`, restart 3 s later. "one" sends a DM about 1 s after
the kill, and another once "two" is seen offline (A) or verified again (B).
Every 0.25 s for 25 s it records `peers.ls`, the DM statuses, and what
`messenger.js` and `peers.js` show in happy-dom, wired to the real IPC of
"one".

Measured on 2026-12-12: Linux x86_64 (kernel 7.0), Node 22.22, debug build of
mistl `126c402` plus this change, mistlib `v0.8.0-beta.7`. 3 trials per case.
Isolation check passed (no external connections). Times are seconds after
`kill -9`; the UI is sampled every 0.25 s.

| | (A) not restarted | (B) restarted 3 s later |
| --- | --- | --- |
| `peers.ls` on "one" | `online: true` until 8.0 / 8.75 / 8.75 s | stays `online: true`; "two" verified again 0.25 s after restart |
| UI header | "Online · confirmed 6–7 s ago", then "Offline" at 9.0 s (at most 1.0 s behind the daemon) | "Online · confirmed N s ago" throughout |
| DM1 (sent 1.0 s after the kill) | accepted, stays `sent` | accepted, stays `sent`, **never arrives** on the restarted "two" |
| DM1 in the UI | ✓ until 12 s, then `?` "Not confirmed", "Send again" and the banner | same; the banner stays even after DM2 is delivered |
| DM2 | sent once "one" shows "two" offline: rejected with "is offline: no shared room", shown as the offline message | sent 0.25 s after "two" is back: `delivered` 0.25 s later, ✓✓ in the UI |

What this shows:

- While the daemon still says online, the UI cannot tell a dead peer from a
  live one. "Confirmed N s ago" only grows; healthy peers also reach up to 30 s
  (the hello interval). The ack is the reliable signal, and the UI now shows
  its absence after 10 s (12 s here, because the UI refreshes every 3 s).
- A DM sent into the dead link is lost even when the peer comes back
  quickly (B). A later delivered message does not mean the earlier one
  arrived, so the banner stays while any message from the last 24 hours is
  unconfirmed.
- Once the daemon shows the peer offline, sending fails immediately and the
  UI says so. Nothing is queued.

### Resolved with beta.7

- **Reconnect after SIGKILL** took about 11 seconds in most runs with the
  `17cdb6a` pin (p95 12.14 s, see below): the surviving peer kept the old link
  until it reported `Failed`. With beta.7 the restarted peer is connected again
  in 0.1 s (p95 0.6 s).

### Still open

- **Reorder buffer:** seen with the `17cdb6a` pin: after a restart the
  restarted node sometimes logged `[Reorder] dropping late/duplicate message
  ... seq=N already past next_expected=M` for messages from the surviving
  peer. No DM was lost. Not checked again on beta.7; if present it is in
  mistlib's outgoing-sequence reset.
- **Killed peer that does not come back** is shown online for about 8 seconds
  on the daemon (above). The UI now marks unacknowledged DMs as "Not
  confirmed" after 10 seconds, but the daemon still takes about 8 seconds to
  drop the link, and a DM sent in that time is lost (also when the peer
  restarts within 3 s).
- **Resend policy:** DMs are never resent automatically. Whether to resend
  (and how to avoid duplicates) is undecided; the UI only offers "Send again".

## Earlier results: `17cdb6a` pin (2026-12-10, superseded)

These results are kept for comparison. They are not the current figures.

Environment: Linux x86_64 (kernel 7.0), Node 22.22, debug build of mistl
`6048f39` plus the changes below. 10 trials, 10 messages per direction, 60 s
timeout. Isolation check passed in both runs (no external connections).

SDK versions at that time:

| SDK | Version | Evaluated here |
| --- | --- | --- |
| Native (mistlib Rust crates, used by mistl) | `0.8.0-beta.6`, commit `17cdb6a` (`v0.8.0-beta.6-41-g17cdb6a`, the `MISTLIB_REF` pin) | yes |
| Web (npm / CDN `@tik-choco/mistlib`) | `0.8.0-beta.6` (beta tag) / `0.7.3` (latest tag) | no |
| Unity (`com.tik-choco.mistlib`) | `0.7.1` (mistlib-unity), or the mistlib-examples wrapper on `0.8.0-beta.6` | no |

The released `v0.8.0-beta.6` native library is not the same build as the pin:
mistl built a `develop` commit 41 commits later.

Times in seconds from `network on`, median / p95 (max), successes out of 10,
all on the `17cdb6a` pin:

| Metric (`17cdb6a` pin) | Before (mistl `6048f39`) | After (mistl changes below) |
| --- | --- | --- |
| first connect | 10/10, 1.09 / 1.29 | 10/10, 0.99 / 1.28 |
| first message, both directions | 10/10, 1.29 / 1.79 | 10/10, 1.29 / 1.78 |
| message exchange (200 DMs) | 200/200, latency 0.12 (max 0.17) | 200/200, latency 0.12 (max 0.17) |
| reconnect graceful | 10/10, 28.68 / 29.18 | 10/10, 0.11 / 0.61 |
| reconnect SIGKILL | 9/10, 11.23 / 11.24 | 10/10, 11.24 / 12.14 |
| reconnect network off/on | 10/10, 24.17 / 25.67 | 10/10, 0.11 / 0.11 |

"Before" counts a SIGKILL case where no DM got through within 60 s as a
failure. With the changes, SIGKILL recovery was 0.1 s in 2 runs out of 10 and
about 11 s in the others.

### Changes made from these results (still in effect)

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

## Not executed (applies to all results above)

- Two machines on a LAN, real NAT traversal, TURN
- Public Nostr relays (see `just test-node-reuse-e2e`)
- Web/Wasm SDK and Unity SDK, and peers on different SDK or engine versions
- Release builds, Windows and macOS
- Long-running sessions and more than two peers
