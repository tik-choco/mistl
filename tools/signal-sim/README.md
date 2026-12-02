# Signaling relay simulator

Dependency-free (std only), deterministic steady-state rate model plus a
discrete-time churn simulation. From the repository root:

```console
cargo test --offline --manifest-path tools/signal-sim/Cargo.toml --target-dir target/signal-sim
cargo run --offline --release --manifest-path tools/signal-sim/Cargo.toml --target-dir target/signal-sim -- --g 8,16
```

The default is `--g 8`; use `--help` for all flags. Each run prints two
Markdown tables and replaces `target/signal-sim/results.csv` and
`target/signal-sim/results-churn.csv` (override with `--output` and
`--churn-output`; the second file defaults to the directory of the first).
Multiple group sizes share the same seeded workload and proposed churn
schedule; the flat A baselines are emitted only once. The steady-state relay
counts (`--m`) and churn counts (`--churn-m 100,1000,10000`) are independent.

## Steady-state model

- Each relay has exactly K clients (default 20). Each client joins one room,
  drawn from a seeded Zipf distribution (default exponent 1), and publishes
  at constant expected rates. Room count defaults to `max(1, M*K/10)`.
  A targeted event chooses uniformly among all other clients (none if only
  one exists). Every ad in the original designs delivers once to every member
  of its room, including the publisher.
- **A-uncapped:** every nonleader sends every event to the leader, which sends
  it to every follower (including the source follower). The source can deliver
  locally immediately; local duplicate deliveries are suppressed. Every
  relay sends a hello to every other relay at 0.2/s; the leader sends 2/s
  heartbeats to every follower, which replies at the same rate.
- **A-cap:** cap each relay's tracked peers at 64, using a balanced clockwise
  neighbor set on the ring for hello counts. Assume optimistically that all
  publishers can still reach one leader. Its heartbeat and event fanout are
  restricted to its tracked followers, so uncovered relays receive only local
  events. This is illustrative incomplete delivery, not an admission or
  partition model; it is excluded from the churn simulation.
- **B:** stable 64-bit hashes place nodes on a clockwise consistent-hash ring
  (one token per relay). Contiguous chunks of at most g nodes form groups;
  each group's first node is leader, and leaders are grouped recursively.
  A physical leader can participate on multiple levels. Heartbeats and hellos
  are counted independently in each group. Target pubkey hashes are conditioned
  on their home relay (exactly K clients per relay). Rooms hash directly to ring
  successors. Publishers send one ad to the rendezvous (unless local), and room
  members subscribe directly there, with one delivery per member per ad.
- **B-prime (B'):** same direct targeted routing and hierarchical Raft as B,
  but an ad updates a warm rendezvous store instead of being pushed to every
  member. Each member queries at its refresh rate (`--r-refresh`, default
  `--r-ad = 1/300` per client/s); each query costs one direct client-to-relay
  message and returns `min(S, shard_members - 1)` candidate ad messages,
  excluding the requester. S = `--samples 8` by default. Candidates are
  assumed uniformly sampled from the shard's stored ads. mistlib's discovery
  already narrows responses to a small number of peers; S is a model parameter,
  not a claim about its wire protocol.
  A room of N members has `ceil(N/H)` logical shards (H = `--shard-size 256`);
  shard zero uses hash(room), subsequent shards hash(room, i), mapping to
  ring successors. Collisions advance clockwise to unused relays until every
  physical relay has been used, then reuse is allowed. Each member hashes to
  one shard, so H is a target occupancy, **not** a strict cap. The CSV records
  the maximum shard count of a room and actual maximum shard occupancy.
  No cross-shard fanout, replication, expiry of ads or discovery retries.
- **C:** B-prime data routing and shards, but no Raft heartbeats or hellos.
  A relay pings one random member each 1 s protocol period; it receives an
  ack on success. Steady state is the expected healthy load of 2M transmitted
  SWIM messages/s (4 send+receive per relay/s). The failed probes and
  piggybacked membership deltas are modeled below. Gateways are recursively
  chosen by highest stable hash rank per group; the root is the highest-ranked
  live relay globally. Hash rank ties use relay ID.

## Churn and failover model

- 300 s of simulated time in 50 ms ticks. Natural session departures follow a
  seeded Poisson process, with proposed rate M / `--session-s 3600` per second.
  Proposals pick an original slot uniformly; skip already-down or
  still-joining slots and reserve at least one live relay. A replacement joins
  the same logical token/group slot after 30 s, or once the prior departure has
  converged, whichever is later. The slot represents a new session/incarnation;
  this holds the workload and group boundaries approximately constant instead
  of rebuilding the entire hierarchy on each join. A joining relay bootstraps
  from a live relay's membership snapshot. Independent RNG streams for churn
  and protocol messages keep proposed churn times/slots comparable across
  designs; actual accepted departures can differ slightly.
- At t=100 s, permanently crash the A cluster leader, B-prime root group leader,
  or C's highest-ranked live relay. A/B-prime choose the current serving leader
  (if none exists, fall back to a live node); C chooses by rank. Multiple
  gateway roles on the victim can fail simultaneously.
- **Raft (A, B-prime):** heartbeat/reply rounds every 0.5 s, all-to-all hello
  every 5 s within each logical group, and membership expires 15 s after
  the last hello. Periodic sends are synchronized and churn runs before
  sends on that tick: a crash has 10–15 s remaining until membership expiry.
  Each remaining candidate draws an election timeout in [1.5, 3] s from
  the last heartbeat. The earliest timer starts a one-tick vote round; a
  majority of tracked voter positions must be reachable. Failed elections
  retry with new timers, so a two-member group can wait for expiry. At upper
  levels, a newly elected child gateway takes over the child group's logical
  voter position; a missing gateway position expires on the same timetable.
  No artificial wait for expiry when a majority already exists.
  The local group learns a join immediately or a departure at expiry; B-prime
  propagates these deltas along the active hierarchy on heartbeat/reply rounds,
  including downward propagation. A has a single group. Periodic packet
  counts assume currently reachable group representatives, with additional
  vote attempts (including sends to stale voters) and bootstrap messages.
  This is a simplified election/control-plane model, not Raft log replication,
  dynamic joint consensus, or a guarantee of agreement during partitions.
- **SWIM (C):** relay probe phases are staggered over each 1 s period. Each
  live relay samples one random peer from its own membership view; a failed
  direct ping times out after one tick and requests up to k=3 distinct random
  helpers to probe that target. A failed indirect probe times out after another
  tick, followed by a 3-period suspicion timer. The first live confirmer
  produces the removal delta; healthy ping/ack and indirect requests
  piggyback known outstanding deltas. With fail-stop relays and a reliable
  network, indirect probes fail only for departed targets (requests or
  forwards attempted to down relays count even without a response).
  Confirmation is 3.1 s after a failed direct ping if the detector remains
  live; there is **no deterministic bound** from physical crash to first
  random probe. The correct replacement gateway starts serving once its own
  view excludes all higher-ranked departed nodes; other relays may still
  disagree. No quorum, fencing, leader lease or exclusive-leadership guarantee
  is implied.
- Both control-plane models piggyback all known outstanding membership deltas
  until globally converged (optimistic oracle for retirement); the number
  of carried records is separately measured. No packet size limit, packet loss,
  network delay except probe/vote timeouts, anti-entropy retransmit limits,
  bandwidth saturation, partitions or false suspicions. An abstract bootstrap
  exchange is two messages carrying a ring snapshot of M membership items;
  real snapshots and large delta lists may require several packets.
- For targeted signaling during churn, each original slot has K client keys.
  Clients on a failed home are disconnected for 2 s (no publications while
  disconnected); they then reconnect to the next live clockwise successor,
  and return to their original slot when a replacement joins. If the successor
  also fails, the migration is recomputed without adding an additional backoff.
  Events addressed to disconnected clients are counted separately; otherwise A
  loses remote signaling when no serving leader exists, while B-prime/C's
  direct routing loses events if the sender's stale ring selects the wrong
  home. Locally connected targets deliver even with a stale view.
  Each tick integrates exact expected uniform targeted-event counts under
  these placement assumptions, including concurrent adjacent changes; no
  all-to-all event enumeration or retries. Discovery cache availability,
  ad refresh/recovery, and upstream-only work are not part of churn losses.
- Loss columns aggregate all 300 s (including ordinary churn). Forced loss
  attributes A's cluster election outage or B-prime/C's stale routes to the
  crashed token until that departure converges; forced disconnected counts
  attempts during its 2 s backoff. These are disjoint from other loss columns
  (`forced_*` is a subset of the corresponding total). A/B-prime/C may be
  able to route targeted data before full membership convergence; in the
  direct designs gateway recovery does not itself block healthy direct routes.
- Leader p50/max is over completed failovers of contested group roles (not
  singleton passthrough positions), including naturally departed leaders.
  Forced leader time is the root role only. Member detection is the first
  confirmed removal, distinct from Raft election detection. Ring p50/max
  is elapsed time from each physical join/leave until every currently live
  relay knows that change. Report pending/superseded changes separately;
  unfinished failovers/convergences are right-censored, not counted as
  completed or zero-duration. `global_accurate_pct` is the fraction of ticks
  when all live views equal the entire actual ring; `longest_inconsistent_s`
  is the longest interval without that condition. These can be very different
  from per-change convergence at high churn.

## Accounting and interpretation

- Per-relay load is **send + receive**, including client publications and
  deliveries. Total messages/s counts each transmission once (not both ends);
  `peer_total_mps` excludes client traffic, and `swim_mps` is total SWIM
  transmissions. The leader split is heartbeat, hello, SWIM, forwarded
  event and client I/O (including query). Relay IDs are zero-based seeded
  slots; the role records highest hierarchy level, rendezvous, and whether
  it hosts a multi-shard room. p99 is nearest rank over physical relays.
- Churn membership mean/max are per-slot send+receive traffic divided by
  the full simulated duration, including any down time. Record mean/max
  are similarly counted delta/snapshot items, **not** additional packets or
  bytes. A failed transmission has no receive side. One run with a single
  seed is not a statistical tail estimate, especially for small M.
- The steady-state byte estimates multiply messages by assumed payload sizes
  (SWIM packets and queries use `--hello-bytes`); no variable-length delta
  payloads in steady state, framing, compression, acknowledgements beyond
  the modeled control protocol, or transport retries. MB/s is 1,000,000 B/s;
  the default 1 KB targeted event is 1024 bytes.
- Hops are direct relay-to-relay transmissions on a successful delivery path,
  weighted by deliveries (targeted and discovery combined), excluding
  client connections. For sampled discovery the metric measures the
  returned candidate's original publication path into the rendezvous store.
  Missing deliveries are excluded from hop averages. The ad delivery fraction
  in B-prime/C uses the bounded candidate response count, **not** the all-room
  fanout denominator of A/B. 100% sampled responses is not full-room coverage.
  `complete` is structural coverage at steady state, even for zero event rates.

The simulator scales with clients, rooms, relays and active membership changes,
not the number of all-to-all signaling messages. Results are offered load and
a controlled recovery comparison, not a throughput/latency benchmark or a
production failure-detector guarantee. It does not model malicious relays.
