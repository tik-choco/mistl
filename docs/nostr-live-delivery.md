# Live event delivery in the Nostr relay

How the embedded relay (`src/nostr`) finds the WebSocket connections a new event
concerns, and the measurements behind it. This is about one relay and its own
clients. What relays send to each other (`interest.rs`, `mesh.rs`) is separate and
was not changed, and neither was the Nostr protocol.

## Design

Before, every accepted event woke every connection, and each connection checked it
against its own subscriptions. Now `src/nostr/subs.rs` keeps an index:

| Subscription filter | Found by |
|---|---|
| `kinds` and `#p` | each (kind, `#p` value) |
| `kinds` and `#d`, or a `#p` list that is too long | each (kind, `#d` value) |
| `kinds` only | kind |
| no `kinds`, or more than 64 keys | checked for every event |
| an empty list anywhere | never, as it cannot match |

- **The index only narrows.** `Filter::matches` still decides. For a tag hit the
  connection itself checks, in parallel with the others; for the broader rows the
  relay checks before waking anyone.
- **One queue per connection**, at most 1,024 events and 2 MiB. When it is full the
  oldest events are dropped, as before, but only that connection is affected, and
  only events that may concern it count.
- **Order.** Accepted events get a sequence number, and all connections see the same
  order. A REQ notes the number at its history query, so an event is sent either as
  history or live, not both and not neither. The old code could send it twice.
- **Replacing a REQ** (mistlib does this as room scopes rotate): signaling kinds
  25049 and 25050 are never stored, so an event still queued for the old filters is
  delivered if it also matches the new ones. After CLOSE, the same ID starts afresh.
- **Locks** are never held while sending to a client. Accepting events is serialized
  until they are queued; in a huge room that is the longest lock (see Limits).

`mistl nostr status --json` reports the counters under `live`: `dispatched`,
`candidates`, `filter_checks`, `queued` and `dropped`.

## Result

The index replaces delivery to every connection. Criteria were set before measuring:

| Criterion | Outcome |
|---|---|
| 100,000 random operations agree with checking every filter | Met, no mismatch |
| 1,000+ connections, many rooms: at most half the CPU, p99 no worse | Met, at most 1/7 of the CPU |
| 1–10 connections, one huge room, constant REQ replacement: within 10%, 20 µs or the spread between runs | Met for CPU, huge rooms and REQ replacement. At 1–10 connections p99 differences are within the spread, which was wide |
| No additional loss | Met, nothing lost, duplicated or unexpected in any run |
| At most 4 KiB more memory per connection | Met for mistlib's two subscriptions (2 KB). **Not met with 32 subscriptions per connection (24 KB)**; accepted because the default limit of 256 connections makes that about 6 MB |

A first version checked all filters before queueing. It was faster with many rooms
but made p99 in one room of 10,000 and 100,000 members 42% and 56% worse
(`rejected-mem.csv`), so the check for
tag hits moved to the connections.

### In memory

Medians at a fixed event rate, before → after. Five runs, three at 100,000.
Two subscriptions per connection, shaped like mistlib's; 70% of events go to one
member, the rest to the whole room. CPU is the whole process, including building the
JSON that would be sent.

| Connections | Rooms | CPU per event (µs) | p50 (µs) | p95 (µs) | p99 (µs) |
|---|---|---|---|---|---|
| 1 | one | 101 → 69 | 47 → 49 | 85 → 73 | 178 → 176 |
| 10 | 3, even | 174 → 135 | 64 → 59 | 145 → 124 | 186 → 430 |
| 10 | one | 169 → 145 | 56 → 62 | 97 → 186 | 195 → 291 |
| 100 | 10, even | 416 → 148 | 81 → 63 | 158 → 110 | 248 → 248 |
| 100 | 10, even, 10 rotations per event | 621 → 529 | 75 → 89 | 231 → 240 | 471 → 373 |
| 1,000 | 100, even | 4,002 → 166 | 598 → 67 | 1,098 → 128 | 1,360 → 145 |
| 1,000 | 100, Zipf | 3,837 → 237 | 463 → 116 | 877 → 227 | 1,040 → 598 |
| 1,000 | one | 4,408 → 1,271 | 582 → 340 | 1,262 → 680 | 1,491 → 893 |
| 1,000 | 100, even, 10 rotations per event | 4,133 → 551 | 496 → 108 | 893 → 240 | 1,040 → 266 |
| 1,000 | one, 10 rotations per event | 3,131 → 1,360 | 299 → 365 | 549 → 565 | 647 → 647 |
| 10,000 | 1,000, even | 39,278 → 163 | 4,915 → 62 | 8,323 → 89 | 9,044 → 97 |
| 10,000 | 1,000, Zipf | 39,181 → 321 | 5,177 → 178 | 8,061 → 299 | 9,044 → 315 |
| 10,000 | one | 43,676 → 8,589 | 6,488 → 2,589 | 9,830 → 4,915 | 10,355 → 5,439 |
| 10,000 | 1,000, even, 10 rotations per event | 38,740 → 609 | 5,308 → 137 | 8,520 → 240 | 8,782 → 248 |
| 10,000 | 1,000, even, 10% with a filter without `kinds` | 38,860 → 1,347 | 4,915 → 471 | 8,192 → 1,040 | 8,782 → 1,196 |
| 10,000 | one, 10 rotations per event | 34,355 → 6,209 | 4,096 → 2,720 | 6,357 → 4,522 | 7,143 → 5,046 |
| 100,000 | 10,000, even | 408,702 → 190 | 55,050 → 58 | 80,740 → 91 | 84,935 → 101 |
| 100,000 | 10,000, Zipf | 388,829 → 411 | 50,856 → 186 | 80,740 → 307 | 84,935 → 315 |
| 100,000 | one | 472,983 → 198,980 | 57,147 → 27,001 | 84,935 → 49,807 | 91,226 → 51,905 |

Connections woken per event, filters checked per event, and time to apply one
rotation (two REQs), from the one-event-at-a-time phase:

| Connections | Rooms | Woken | Filters checked | Rotation p50 (µs) |
|---|---|---|---|---|
| 1,000 | 100, even | 1,000 → 4.3 | 2,000 → 8.6 | 1.8 → 8.0 |
| 10,000 | 1,000, even | 10,000 → 4.2 | 20,000 → 8.3 | 3.1 → 9.6 |
| 10,000 | 1,000, even, 10% with a filter without `kinds` | 10,000 → 20 | 21,000 → 1,057 | – |
| 100,000 | 10,000, Zipf | 100,000 → 34 | 200,000 → 68 | – |
| 100,000 | one | 100,000 → 25,001 | 200,000 → 50,002 | – |

Replacing a REQ costs a few microseconds more, and removing every connection at
once takes longer (100,000 connections: about 0.11 s → 0.53 s).

### Real WebSockets

Separate server process on loopback, signed events, four runs (two at 1,000
connections). CPU is the server's, including signature checks.

| Connections | Rooms | CPU per event (µs) | p50 (µs) | p95 (µs) | p99 (µs) |
|---|---|---|---|---|---|
| 1 | one | 400 → 250 | 356 → 365 | 696 → 827 | 1,221 → 952 |
| 10 | 3, even | 700 → 400 | 381 → 397 | 680 → 827 | 1,229 → 1,327 |
| 10 | one | 800 → 450 | 430 → 373 | 1,622 → 1,393 | 22,282 → 21,758 |
| 100 | 10, even | 4,100 → 500 | 909 → 414 | 1,786 → 811 | 2,392 → 1,130 |
| 100 | 10, Zipf | 4,475 → 700 | 942 → 598 | 1,819 → 1,688 | 2,195 → 2,392 |
| 100 | one | 5,400 → 2,000 | 1,098 → 1,360 | 22,282 → 22,807 | 32,768 → 32,768 |
| 100 | 10, even, 50 rotations per second | 5,400 → 1,250 | 778 → 389 | 1,294 → 811 | 2,982 → 2,261 |
| 100 | 10, even, 4 more clients that never read | 4,525 → 450 | 762 → 373 | 1,393 → 827 | 1,655 → 1,065 |
| 500 | 50, even | 18,450 → 525 | 2,015 → 430 | 3,768 → 778 | 4,162 → 1,098 |
| 1,000 | 100, even | 45,875 → 600 | 11,403 → 696 | 34,079 → 1,982 | 51,905 → 2,916 |

In one room, sending to every member dominates, so p50 to p99 do not improve. The
20–30 ms tail there is the same before and after.

## Limits

- **Noisy host.** Other work ran on the same 32-thread machine, with load averages
  from about 4 to over 150. Variants alternated within each repetition, so compare
  columns, not absolute values. `compare-small` ran at the highest load and
  `compare-small-overlapped` partly overlapped another benchmark; their p99 values
  decide nothing.
- **One huge room** still costs time in proportion to its members. At 100,000
  members, queueing one room-wide event took 70 ms (p99), and other events and REQs
  wait for it.
- **Registration is unchanged and slow**: connecting 1,000 clients takes 43–51 s
  either way, as every REQ recomputes the combined interest of all connections for
  relay-to-relay routing (`Relay::set_interest`). That is the next bottleneck.
- **Memory of stalled clients.** Each can hold up to 2 MiB of events, 512 MiB in
  total at the default limit, if all stall on different large events. The old shared
  buffer held at most 1,024 events. A client that accepts nothing for 30 s is
  disconnected, as before.
- **Not measured**: more than 1,000 real connections, real networks and TLS, several
  publishers competing for the lock (tested for correctness only), lock waiting time
  on its own, queue overflow under load (unit tests only), other operating systems,
  and hours of continuous use. The results say nothing about larger scales.

## Reproduce

`just bench-nostr-live --out target/nostr-bench` (Linux, loopback only).
`--baseline-bin` adds the real-WebSocket comparison with a test binary built from a
tree without the index: commit `14ff479` plus `src/nostr/bench.rs` without its
`Indexed` engine.

Raw results are in [`nostr-live-delivery/`](nostr-live-delivery), one CSV row per
run and phase, with every measured field. `baseline-*` was recorded at `14ff479` before the index was added,
`compare-*` alternates both. Print them as a table with
`node scripts/bench-nostr-live.mjs --report docs/nostr-live-delivery/compare-*.csv`.
The measured code differs from the committed code only in comments and the name of a
counter.
