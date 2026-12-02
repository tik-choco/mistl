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

## Nostr discovery: activity-aware robustness

This is a separate, millisecond-resolution event model of mistlib's anonymous
Nostr discovery, **not** the B-prime pull/shard approximation above. It
simulates one room and one logical relay cluster (no inter-relay amplification).
The default matrix has four room sizes, six scenarios and six rows per
scenario/size (144 cases):

~~~console
cargo run --offline --release --manifest-path tools/signal-sim/Cargo.toml --target-dir target/signal-sim -- --discovery
~~~

| Condition | Kind-25049 ad delivery | Kind-25050 Request and identity reply |
|---|---|---|
| BASE | Full room push | Broadcast room sentinel (today) |
| 2b-only-K4 / K8 | Newcomer-biased sampled push and replay (K=4/8) | Broadcast sentinel |
| 2c-only | Full room push | Directed to intended ephemeral pubkey |
| 2b+2c-K4 / K8 | Newcomer-biased sampled push and replay (K=4/8) | Directed |

2c is a **behavioral** counterfactual: it removes third-party mailbox activity
observations as well as deliveries. The logical broadcast NodeId in the encrypted
identifying Request is unchanged; only the outer receiver tag differs. It is
not a post-hoc reweighting of BASE event counts.

For a quick paired sensitivity run, restrict scenarios, room sizes, seed,
sampling budget or degree:

~~~console
cargo run --offline --release --manifest-path tools/signal-sim/Cargo.toml --target-dir target/signal-sim -- --discovery --discovery-n 50,200 --discovery-scenarios high-churn,mass-departure --discovery-k 4,8 --seed 43 --discovery-output target/signal-sim/liveness-check.csv
~~~

Use --discovery --help for all flags. --discovery-extra-policies optionally
adds the earlier uniform/sticky sampling policies. Default outputs (the
graph and Markdown paths derive from --discovery-output):

- target/signal-sim/results-liveness.csv: summary per condition/scenario/N,
  delivery rates, latency, missed milestones, dead attempts and overlay health.
- target/signal-sim/results-liveness-components.csv: 2 s graph snapshots,
  including warm-up and follow-up, with live population and component sizes.
- target/signal-sim/results-liveness.md: full Markdown tables printed to stdout.

### Workload and disruption scenarios

Initial joins for N = 50, 200, 1000, 5000 are independently uniform in [0,60) s.
Churn starts at t=60 s: a Poisson process with intensity N/mean replaces a
uniform occupied slot with a fresh session at the same millisecond
(exponential session lifetimes; initial sessions survive the join ramp).
Conditions share all session lifetimes, ad refresh phases and initial join
times per scenario/N/seed; relay sampling, request timing and overlay use
separate deterministic RNG streams.

| Scenario | Workload | Load/graph measurement | Joiner cohort |
|---|---|---|---|
| steady | No departures | [0,600) s | Initial joins |
| churn | Mean session 3600 s | [600,1200) s | Joins in window |
| high-churn | Mean session 300 s | [600,1200) s | Joins in window |
| mass-departure | Random floor(N/2) leave at t=300; replacements join uniformly over [300,360) s, no further churn | [0,900) s | Replacement joins |
| reconnect | All relay clients disconnect at t=300 and reconnect at t=300.5; all re-subscribe and re-advertise | [0,900) s | Initial joins |
| long-run | Mean session 3600 s, run to t=3600 | [600,3600) s | Joins in window |

Each case extends 300 s after measurement for follow-up; churn continues in
the tail. Warm-up/tail do not contribute to reported relay rates. --session-s
overrides the mean for churn and long-run; high-churn remains 300 s. The
reconnect uses the median first reconnect backoff (500 ms, real +/-20% jitter;
core signaling/reconnect.rs). It preserves session pubkeys, local discovery
and exchange state, the relay's warm cache and established P2P links: relay
disconnect does not itself disconnect WebRTC. No messages are delivered
during the blackout; attempted identifying sends spend their reservations.
All clients resubscribe before re-announcing; cache replay is deduplicated
by event. This synchronized outage models an ad burst, not an ICE restart.

### Relay advertisements and receiver topology

- Each session gets a fresh anonymous ephemeral pubkey. Kind-25049 ads are
  published at join and independent intervals of 225-375 s (TTL 600 s;
  native signaling/nostr/refresh.rs), carrying a signed session-age hint
  but no NodeId or topology rank. Departed members' ads/bindings remain in
  received tables until their original expiry, even though their P2P links
  are removed immediately. Replacements are fresh sessions; stable NodeId
  rebinding and revocation are not modeled.
- **Full:** live push to all relay subscribers, including publisher (which
  ignores its own event); no retained ephemeral-event replay on subscribe.
  **Newcomer-K:** uniform live push to up to K distinct other subscribers,
  plus K distinct ads sampled from the warm relay cache on subscribe.
  Cache holds one latest ad per pubkey, at most 256 newest distinct keys
  (configurable); expiry respects original publication, so departed keys
  are eligible until expiry/eviction. No oracle or secret-rank sorting.
  **Uniform-K** (optional): uniform live push only. **Sticky-K** (optional):
  randomly retain 75% of prior recipients (round up the rotation count),
  fill from others excluding departed and, if possible, rotated recipients.
- Secret rank derives from invite secret, room and pubkey (core
  signaling/nostr/invite.rs); substitute seeded uniform 64-bit rank with
  identity tie-breaker. Receiver's ring is its own unexpired keys plus self
  and advertiser. Ordinary response remains unchanged: walk backward
  from the advertiser, wrap, and request if self is among the first two
  predecessors and pubkey was not requested in this session. Valid
  addressed identifying events admit/renew the sender's entry (TTL from
  receipt); unaddressed activity **never** renews expiry or admits a key.

### Activity, bootstrap and exchange rules

Rules follow mistlib-core/src/signaling/nostr/bootstrap.rs, exchange.rs,
identity.rs, outbox.rs, signaling/courtesy.rs and
mistlib-native/src/signaling/nostr/{processing,pacing,publish}.rs and
maintain_bootstrap in nostr.rs.

- Each receiver has local bootstrap observations and per-exchange
  observations: first ad, latest signed timestamp and sticky refreshed
  flag. Signed timestamps are quantized to Nostr's whole-second clock;
  scheduling remains in milliseconds. An ad sets refreshed if signed
  session age is at least 30 s or latest evidence spans at least 30 s
  since the earliest observed ad.
- A verified room-tagged kind-25050 identifying event encrypted for
  another key updates the latest signed timestamp and 30 s span for an
  **already admitted** bootstrap candidate and **existing** pending exchange.
  It cannot add an unknown candidate, accept another peer's payload,
  extend an ad TTL or restart the bootstrap budget. Addressed valid
  identifying events update existing/new exchange evidence via the
  payload path (not the bootstrap mailbox path); directed Offer/Answer
  marks exchange progress. Reverse author-to-observer indexes efficiently
  deliver the same local updates, without shared global liveness. In 2c
  only the actual recipient observes the Request/reply.
- Bootstrap deadline is 500 ms after first received ad, then 500 ms after
  the first poll. Poll at the per-session 1 s native sweeper cadence.
  With zero connected peers select up to four probes in round one, two
  in round two; with one connection select at most one per round.
  Exclude expired/self/requested/previously probed keys. Rank by refreshed,
  then latest signed timestamp, then forward ring order. Charge even
  empty rounds. After two rounds retain only probed hints for exchange
  ranking; reaching two healthy connections stops bootstrap permanently
  and drops queued proactive work (modeled immediately).
- Retry rank is **different**: latest signed evidence first (maximum of
  copied/local exchange and current bootstrap timestamp), then refreshed,
  then fewer retries, then stable synthetic pubkey order. Skip progressed,
  queued, not-yet-due and exhausted exchanges; protect one future retry
  reservation for each higher-ranked pending exchange, including queued
  initial work. Limit three additional attempts per pair and twelve
  retry reservations per 600 s session window. Deadlines from actual
  sends are 1.5, 3, 6, then 6 s (exponential cap); poll retries on 1 s
  cadence, only below two connections and before bootstrap. Skip idle
  maintenance ticks and resume on new work or health drop.
- **There is no hard stale-age filter or live-node oracle in mistlib.**
  Unexpired departed keys can still be selected; activity prioritizes
  fresher/sustained candidates and bounded reservations prevent indefinite
  probing. Stale evidence can outlive a peer. Publications to departed
  keys yield no reply and wait out the deadline. A broadcast to a dead
  key still reaches other live subscribers and gives sender evidence.
- Outbox capacity 32: reply before probe/retry before ordinary. Overflow
  evicts oldest lowest-priority reservation (reject new if lower priority);
  release unsent exchange reservations, not ring/previously probed
  history. Ordinary delay is independently 100-900 ms jitter anchored
  to last actual send (or insertion); minimum pacing interval 100 ms.
  Replies promote queued reciprocal work or reserve a new exchange.
  Mutual identity messages yield a minimal directed Offer/Answer and
  mark progress; a link completes after assumed uniform 300-1200 ms
  negotiation delay. Identity reply alone is not a healthy connection.

### Overlay, metrics and limits

- Overlay is an explicit undirected graph. At each 2 s tick, each node
  learns members of its component three ticks (6 s) ago and adds at most
  four random links within both that old and its current component.
  Default max degree 30, target 29 reserves a discovery slot; prune
  temporarily excessive degree randomly, preferentially preserving a
  peer's only link. Only successful discovery crosses disjoint
  components; overlay learning is optimistic, not a spatial DNVE3 model.
- Relay load counts actual subscriber deliveries (not client sends,
  bytes or relay hops): ad push/replay, all identifying requests/replies/
  probes/retries, and two directed Offer/Answer events per negotiation.
  Broadcast includes the publisher; directed delivery is zero for a
  departed target, one for a live target. Peak is max aligned 1 s bin.
  ICE, other negotiation/control messages and overlay traffic excluded.
- Join times to first degree >=1 and >=2 use a fixed 300 s window (or
  until departure) for each joiner. p50/p95/max are over completions;
  misses at 60 and 300 s include early departures (separately counted
  in CSV). Percentiles are nearest-rank; no completions gives blank
  cells. Dead attempts/probes/retries cover the same 300 s per joiner,
  even after first connection. A dead timeout is an unanswered nominal
  exchange deadline (1.5/3/6/6 s) that elapses before leave or window
  end. Wasted peer-seconds sum these waits even if parallel or another
  connection succeeds; not serialized blocked time or extra latency.
  Actual retry sends are reported separately.
- Component counts include isolates; largest fractions divide by actual
  live population. Graph summaries use (measurement start, end], absolute
  marks in time series include warm-up/tail. One-component fraction includes
  transient negotiating joiners. Mass departure reports raw first
  all-connected snapshot after t=300 (possibly immediate with survivors),
  plus recovery from t=300 to first all-connected snapshot **after the last
  replacement joins**. Reconnect recovery is zero if P2P graph stays
  connected. Recovery resolution 2 s, censored at measurement end; tables
  distinguish non-applicable from not recovered.
- This is offered-load/relative discovery health, not wall-clock WebRTC
  performance or a reliability guarantee. Assume reliable deduplicated
  logical relay, no clock skew, malicious participants, relay capacity/
  governor/backpressure, persistent replay for FULL, or network loss/ICE
  failures except the modeled blackout. Local expiry arrays use O(N^2)
  memory at fixed churn rate/run length; evidence is sparse and scoped
  to admitted candidates and pending exchanges. Small differences may
  be RNG variation; vary deterministic seeds for production tail claims.

The regression scenarios in discovery/tests.rs mirror mistlib's
sustained_signed_mailbox_activity_prioritizes_provider_before_readvertisement
and bootstrap_requests_live_alternate_excluded_by_dead_predecessors; the
latter retains eight departed unexpired ads and compares observed broadcast
activity against directed delivery. Additional tests cover retry ranking,
budget protection, timeout arithmetic, disruptions and accounting.

### Reference results (seed 42)

The default matrix produced 144 summary rows and 122,364 graph snapshots.
Selected relay deliveries/s (rounded) for N=5000:

| Scenario | BASE | 2c-only | 2b-K4 | 2b+2c-K4 | 2b-K8 | 2b+2c-K8 |
|---|---:|---:|---:|---:|---:|---:|
| steady | 1,026,225 | 76,701 | 264,823 | 293 | 387,666 | 488 |
| churn | 359,579 | 88,892 | 207,118 | 159 | 240,618 | 249 |
| high-churn | 2,940,667 | 134,877 | 819,128 | 499 | 1,216,064 | 830 |
| mass-departure | 1,104,303 | 79,065 | 300,972 | 295 | 434,156 | 488 |
| reconnect | 727,631 | 107,329 | 245,841 | 290 | 330,115 | 488 |
| long-run | 357,921 | 87,593 | 208,204 | 158 | 243,088 | 248 |

- At N=5000, across the six scenarios, switching just the mailbox routing
  moves completed first/second p95 by at most 0.041/0.045 s within each ad
  policy. In high churn BASE misses first connection by 60/300 s for 0.269%,
  2c-only for 0.249%, 2b-K4 for 0.358%, combined K4 for 0.398%.
- Sampling is the larger observed connectivity tradeoff: high-churn
  N=5000 first/second p95 goes from 0.97/1.24 s (BASE) to 1.63/2.09 s
  (combined K4); mean largest component falls 99.792% to 99.682%.
- Smaller high-churn rooms suffer more stale replay: N=50 combined K4
  first/second p95 5.70/11.57 s, 3.88 dead attempts and 10.34 expired
  peer-seconds/joiner; K8 gives 1.95/3.63 s despite more dead initial
  probes. K4 has 1.79/0.89% first misses at 60/300 s vs BASE's zero.
- N=200 mass-departure second p95 is 1.17 s BASE, 8.62 s 2b-K4,
  9.12 s combined K4, 2.19 s combined K8. No first/second connection
  misses by 60 s. Seed 43 at N=200 gives K4 second p95 8.27 s in both
  routing modes and 2.06 s combined K8.
- Every mass-departure case recovers at 60-62 s from the event (including
  the 60 s refill ramp); N=50 combined sampling takes one additional
  2 s snapshot vs sampled broadcast. All reconnect cases retain one
  component throughout the outage. At high churn N=5000 the mean giant
  component remains above 99.67%, even though simultaneous new isolates
  prevent strict all-live connectivity in the sampled graph snapshots.
- Directed routing does remove a real escape hint, as the eight-dead-key
  regression demonstrates. Its marginal effect in this workload is
  small and not consistently adverse, not evidence that the hint is
  unnecessary under loss or stale replay. The seed-43 sensitivity run
  (N=200/1000, high churn and mass departure) supports the same distinction.
- Prefer K8 or an adaptive sampling budget where the cache contains many
  stale keys; retain broadcast identity replies or distribute recent
  signed liveness hints selectively if directed Requests are adopted.
  Do not broadcast a 30 s beacon from every member indiscriminately:
  at N=5000 that would itself cost about 833,000 deliveries/s.
  These liveness-hint compensations are proposals, not measured variants.
