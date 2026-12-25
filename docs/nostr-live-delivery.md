# Live event delivery in the Nostr relay

How the embedded relay (`src/nostr`) finds the WebSocket connections a new event
concerns, and the measurements behind it. This is about one relay and its own
clients. What relays send to each other (`interest.rs`, `mesh.rs`) is separate and
was not changed by the index, and neither was the Nostr protocol.

**Status: the index is off by default.** It missed one of the criteria set before
measuring (memory per connection, see [Decision](#decision)). Every event is offered
to every connection, as before the index existed. To try or compare the index:

```toml
[nostr]
live_index = true   # applies when the relay starts
```

## Design

By default every accepted event goes to one broadcast channel of 1,024 events. It
wakes every connection, and each checks the event against its own subscriptions. A
connection more than 1,024 events behind misses the oldest.

With `live_index`, `src/nostr/subs.rs` keeps an index instead:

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
  oldest events are dropped, as by default, but only events that may concern the
  connection count.
- **Order.** Accepted events get a sequence number, and all connections see the same
  order. A REQ notes the number at its history query, so an event is sent either as
  history or live, not both and not neither. The default way can send an event
  twice if it is accepted just before the REQ, as history and again live.
- **Replacing a REQ** (mistlib does this as room scopes rotate): signaling kinds
  25049 and 25050 are never stored, so an event still queued for the old filters is
  delivered if it also matches the new ones. After CLOSE, the same ID starts afresh.
- **Locks** are never held while sending to a client. Accepting events is serialized
  until they are queued; in a huge room that is the longest lock (see Limits).

With the index on, `mistl nostr status --json` reports counters under `live_index`:
`dispatched`, `candidates`, `filter_checks`, `queued` and `dropped`. Otherwise it is
`null`.

## Decision

The criteria were set before measuring, together with the rule that the default does
not change unless all are met:

| Criterion | Outcome |
|---|---|
| 100,000 random operations agree with checking every filter | Met, no mismatch |
| 1,000+ connections, many rooms: at most half the CPU, p99 no worse | Met, at most 1/7 of the CPU |
| 1–10 connections, one huge room, constant REQ replacement: within 10%, 20 µs or the spread between runs | Met for CPU, huge rooms and REQ replacement. At 1–10 connections the spread was too wide to tell for p99 |
| No additional loss | Met, nothing lost, duplicated or unexpected in any run |
| At most 4 KiB more memory per connection | **Not met**: 2 KB with mistlib's two subscriptions, but 20 KB, or 29 KB if their values are not shared, with 32 |

So the default stays. The index was briefly the default between commits `53e8f3b` and
`f10a4fb`, against this rule.

## Memory

Two different things, measured separately.

### Idle subscriptions

Growth of one process holding 10,000 connections' subscriptions, no event sent.
Medians of five runs, bytes per connection. "Own values": the extra subscriptions of
each connection name a value nobody else uses, the worst case for the index.

| Subscriptions | Default | Index | Difference |
|---|---|---|---|
| 2, mistlib's | 2,707 | 4,768 | +2,061 |
| 32 | 28,306 | 48,404 | +20,098 |
| 32, own values | 28,282 | 57,006 | +28,724 |

Built in stages, the index itself accounts for 1,294, 15,140 and 24,999 bytes
of these, and the empty queue for 459 to 675. The rest is what a connection
remembers about its REQs. Most of the cost is therefore per subscription, not per
connection.

### Clients that stop reading

Real relay process on loopback. 50 healthy clients in 5 rooms get 50 small events/s
for 20 s. Meanwhile other clients subscribe, then never read, and 8 MiB of 48 KiB
events is sent for each of them, or the same 8 MiB for all. Medians of five runs. Peak
RSS is the server process's highest value in that time (`VmHWM`, reset after the
clients connected); growth is from just before the events started. Socket buffers are
kernel memory and not included.

| Not reading | Events | Delivery | Idle RSS (MB) | Peak RSS (MB) | Growth (MB) | Healthy p50 (µs) | Healthy p99 (µs) | Healthy lost |
|---|---|---|---|---|---|---|---|---|
| 0 | – | default | 49 | 59 | 10 | 236 | 504 | 0 of 20,071 |
| 0 | – | index | 49 | 59 | 10 | 207 | 438 | 0 of 20,071 |
| 32 | different | default | 75 | 162 | 87 | 236 | 520 | 0 of 20,071 |
| 32 | different | index | 70 | 186 | 116 | 240 | 504 | 0 of 20,071 |
| 128 | different | default | 99 | 206 | 105 | 274 | 991 | 0 of 20,071 |
| 128 | different | index | 102 | 468 | 367 | 266 | 565 | 0 of 20,071 |
| 200 | different | default | 116 | 236 | 120 | 266 | 2,261 | 0 of 20,071 |
| 200 | different | index | 118 | 672 | 556 | 244 | 598 | 0 of 20,071 |
| 200 | the same | default | 99 | 143 | 44 | 283 | 1,163 | 0 of 20,071 |
| 200 | the same | index | 100 | 145 | 44 | 227 | 582 | 0 of 20,071 |

- **Memory:** with different events for each client the index needs far more, because
  every client has its own queue, while the default keeps one buffer for all. The
  queues then held 413 MB for 200 clients. If the events are the same for all, the
  queues share them and the peak is the same as by default.
- **Healthy clients** lost nothing either way. Their p99 stayed near 0.6 ms with the
  index and rose to 1–2 ms by default, where they also have to look at the events
  meant for others.
- Every stalled queue reached its 2 MiB limit and then dropped its oldest events. How
  many the stalled clients lost by default was not recorded.

## Delivery

The in-memory part was measured before the default was restored, with the same
index and a copy of the default delivery loop. The real-WebSocket part was repeated
with the current code.

A first version checked all filters before queueing. It was faster with many rooms
but made p99 in one room of 10,000 and 100,000 members 42% and 56% worse
(`rejected-mem.csv`), so the check for
tag hits moved to the connections.

### In memory

Medians at a fixed event rate, default → index. Five runs, three at 100,000.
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

Separate server process on loopback, signed events, default → index. Three runs of
the current code, switching only `live_index`. CPU is the server's, including
signature checks.

| Connections | Rooms | CPU per event (µs) | p50 (µs) | p95 (µs) | p99 (µs) |
|---|---|---|---|---|---|
| 1 | one | 250 → 150 | 236 → 170 | 332 → 266 | 369 → 364 |
| 10 | 3, even | 350 → 250 | 195 → 231 | 324 → 315 | 512 → 549 |
| 10 | one | 400 → 300 | 211 → 252 | 1,393 → 1,458 | 21,758 → 21,758 |
| 100 | 10, even | 1,000 → 325 | 236 → 231 | 455 → 397 | 844 → 446 |
| 100 | 10, Zipf | 3,225 → 425 | 479 → 252 | 893 → 471 | 1,098 → 631 |
| 100 | one | 3,625 → 1,600 | 647 → 631 | 21,234 → 21,758 | 32,244 → 32,244 |
| 100 | 10, even, 50 rotations per second | 2,150 → 750 | 283 → 236 | 631 → 356 | 860 → 496 |
| 100 | 10, even, 4 more clients that never read | 1,225 → 300 | 244 → 215 | 496 → 315 | 680 → 365 |
| 500 | 50, even | 20,225 → 375 | 1,458 → 283 | 2,851 → 422 | 3,310 → 471 |

In one room, sending to every member dominates, so latency does not improve. The
20–30 ms tail there is the same either way; it was the delayed ACK described in
[Registration](#registration) and is gone since. Earlier runs on a busier host
(`compare-ws.csv`, and 1,000 connections in `compare-ws1000.csv`) show the same
picture with higher values.

## Registration

Until December 2026 connecting 1,000 clients took 43–51 s, with or without the index.
This page used to blame the merging of all subscriptions on every REQ. That was
mostly wrong: a single client also took 41 ms, which is the delayed ACK of
Linux. The relay flushes each reply, and Nagle's algorithm held the second one back until
the client acknowledged the first. The same wait hit any REQ with history (`EVENT`, then
`EOSE`) and live events that follow each other closely. Two changes, both independent of
`live_index`:

- The relay sets `TCP_NODELAY` on accepted connections.
- `Relay::set_interest` still merges everything from scratch, but borrows the values
  instead of copying them, and merges once instead of twice when no cluster peer has
  reported subscriptions.

Real WebSockets, one client after the other, two REQs each, before → after. Medians of
three runs (500 connections: two; 1,000 before: one), nothing lost, duplicated or
unexpected in any of them. CPU and latency are from the events sent afterwards. Different
rows were measured at the same time on the 32-thread host, before and after in turn.

| Connections | Rooms | Registration (s) | CPU per event (µs) | p50 (µs) | p99 (µs) | RSS (MB) |
|---|---|---|---|---|---|---|
| 10 | one | 0.41 → 0.002 | 400 → 400 | 244 → 299 | 21,234 → 532 | 43 → 46 |
| 100 | 10, even | 4.14 → 0.060 | 1,800 → 1,600 | 356 → 348 | 1,065 → 647 | 58 → 59 |
| 100 | one | 4.12 → 0.057 | 2,150 → 2,150 | 532 → 532 | 21,234 → 1,040 | 58 → 58 |
| 100 | 10, even, 50 rotations per second | 4.13 → 0.057 | 2,400 → 1,700 | 299 → 307 | 958 → 696 | 60 → 61 |
| 100 | 10, even, 50 rotations per second, `live_index` | 4.13 → 0.061 | 850 → 550 | 274 → 248 | 778 → 422 | 55 → 61 |
| 500 | 50, even | 21 → 0.49 | 17,900 → 19,150 | 1,458 → 1,475 | 3,211 → 2,949 | 121 → 126 |
| 1,000 | 100, even | 43 → 1.74 | 45,550 → 45,000 | 3,310 → 3,178 | 6,226 → 6,226 | 198 → 200 |

`Relay::set_interest` alone, without sockets, before → after. Medians of three runs, total
for all connections. Register and rotate are two calls per connection, disconnect one.

| Connections | Rooms | Register (ms) | Rotate (ms) | Disconnect (ms) | Longest 1% of rotate calls from (µs) |
|---|---|---|---|---|---|
| 100 | 10, even | 20 → 8.10 | 42 → 17 | 9.93 → 4.05 | 299 → 105 |
| 256 | 25, even | 166 → 67 | 377 → 156 | 84 → 34 | 762 → 324 |
| 1,000 | 100, even | 3,301 → 1,361 | 6,659 → 2,876 | 1,664 → 688 | 3,375 → 1,491 |
| 1,000 | one | 2,424 → 996 | 5,432 → 2,125 | 1,248 → 512 | 6,750 → 1,130 |

Before release, the new merge was compared with the old code over 4,600 random
operations (REQs, replacing, leaving, expiry, coming back, merges over the limits), checked
after 2,150 of them, without a difference. A test in `src/nostr/mod.rs` keeps comparing what is published with a full merge.

**Not done: incremental merging.** Keeping counts of every value could avoid much of the
remaining 1.4 ms per call at 1,000 connections; it was not built or measured. At the default limit of 256 connections
a call takes at most about 0.3 ms, so it does not justify a second copy of the
subscriptions that has to stay correct through expiry, limits and fallbacks. It is worth
another look if relays with thousands of connections become common.

## Limits

- **Noisy host.** Other work ran on the same 32-thread machine, with load averages
  from about 4 to over 150 for the `compare-*` results and below 5 for `optin-*`. Variants alternated within each repetition, so compare
  columns, not absolute values. `compare-small` ran at the highest load and
  `compare-small-overlapped` partly overlapped another benchmark; their p99 values
  decide nothing.
- **Registration** was measured on loopback only, without TLS and without a cluster peer.
- **One huge room** still costs time in proportion to its members. At 100,000
  members, queueing one room-wide event took 70 ms (p99), and other events and REQs
  wait for it.
- **Stalled clients**: at most 2 MiB each, so 512 MiB at the default limit of 256
  connections. That is the limit multiplied, not a measurement; the highest measured
  is in the table above, with 200 stalled clients. A client that accepts nothing for
  30 s is disconnected either way, so longer stalls were not measured.
- **Not measured**: more than 1,000 real connections, real networks and TLS, several
  publishers competing for the lock (tested for correctness only), lock waiting time
  on its own, clients that read slowly rather than not at all, other operating systems,
  and hours of continuous use. The results say nothing about larger scales.

## Reproduce

`just bench-nostr-live --out target/nostr-bench` (Linux, loopback only) runs
everything, both ways with one binary. `just test-connect-eval --live-index` connects
real mistlib nodes through a relay that uses the index; without the flag, the default.

Raw results are in [`nostr-live-delivery/`](nostr-live-delivery), one CSV row per run
and phase, with every measured field. Print them with
`node scripts/bench-nostr-live.mjs --report FILE.csv...`.

| Files | Recorded |
|---|---|
| `baseline-*` | at `14ff479`, before the index existed |
| `rejected-mem` | with the first version of the index |
| `compare-*` | `14ff479` against the index as in `53e8f3b` |
| `registration-*` | before and after the changes under [Registration](#registration) |
| `optin-*` | after the default was restored: real WebSockets, stalled clients, idle memory |
