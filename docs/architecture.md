# Architecture

## Scope

MISTL is a general-purpose daemon. It owns capabilities that many applications
share; applications own what they do with them.

| MISTL | Applications built on MISTL |
| --- | --- |
| Identity, transport, storage, tunnels, relays, inference, agent execution, scheduling, hosting, access control | Workflows that combine these for a purpose, domain data, prompts and presets for a use case |
| Wire formats and adapters needed to interoperate with peers | The user experience for end users of those formats |
| Configuration, running state, connections, resources and diagnostics in the dashboard and CLI | Tutorials with sample content, demos |

Rules for changes:

- The dashboard configures, monitors and diagnoses one feature at a time. It
  has no scenario that chains features, and the binary embeds no sample data.
- A functional check is a `diag.<feature>` command (`src/diag.rs`): neutral
  input, no dependency on other checks, nothing left behind. Behavior across
  features is covered by E2E tests such as `tests/storage_agent_e2e.rs`.
- Prompts, templates and rooms for a use case are configuration supplied by the
  user or an application. A built-in value stays only as a default that
  existing configurations rely on.

Some parts predate these rules. They stay because configurations, commands or
peers depend on them; do not extend them with new use cases:

| Part | Why it stays |
| --- | --- |
| Bot sources and sinks for `tc-news` articles and `tc-chat` posts, default room `tc-global-articles` | Saved `bot.pipelines` and the signed wire formats. Use the `webhook` sink to hand items to an application |
| Built-in prompt of the bot `summarize` step (a Japanese read-aloud script) | Default for pipelines without `prompt`. Set `prompt` on the step to replace it |
| `tc-chat` relay and its read-only message view (`chat.*`) | Relays signed history between peers; writing messages belongs to tc-chat |
| Direct messages (`dm.*`) and the dashboard messenger | Public commands, stored history and the peer wire format |
| Media generation form and results in the AI panel (`ai.media.*`) | Public commands and stored jobs |
| VRChat-compatible stream URL (`vrchat_url`) | Field of `stream.*` responses; the stream itself is plain RTSP |

## Components

```
mistl <subcommand>  --(JSON over loopback TCP)-->  mistl daemon run
                                                     ├─ identity  (did:key ed25519, profile)
                                                     │    ├─ crypto.rs      (tc-storage-compatible AES-GCM+PBKDF2 envelope)
                                                     │    ├─ delegation.rs  (root -> leaf DID delegation: issue/verify)
                                                     │    └─ pairing.rs     (mistlib-room code pairing, issuer side)
                                                     ├─ storage   (mistlib StorageEngine + NativeBlockStore)
                                                     ├─ stream    (screen capture or p2p WebRTC relay → RTP → RTSP server)
                                                     ├─ chat_relay (verifies/persists tc-chat wires over net)
                                                     ├─ ai        (mistai protocol v1 over net + local OpenAI-compatible HTTP)
                                                     ├─ board     (agent bulletin board and tasks, synced over agentnet, kept in escrow)
                                                     ├─ diag      (independent checks of single features)
                                                     ├─ web       (embedded dashboard + /api/call bridge into the same router)
                                                     └─ net       (shared mistlib WebRTC/Nostr transport: one engine, multiple rooms)
```

- IPC discovery info is written to `data\daemon.json` (port + random token); only the
  local user can connect
- `daemon.lock` in the same directory is held by the daemon from before it writes
  `daemon.json` until it exits. Clients take it shared to tell "not running" from
  "starting or stopping", and remove a stale `daemon.json` only while they hold it
- tc-storage interop: DID format, AES-256-GCM + PBKDF2-SHA256 (210k) envelopes
  (`identity::crypto`), CID semantics
- DID delegation (`identity::delegation` + `identity::pairing`): root/leaf
  chain issuance, byte-compatible with mistai's independent TypeScript
  implementation of the same spec — see [identity.md](identity.md)
- mistlink interop: AVPro-friendly dummy SPS/PPS RTSP keepalive, PT 96 / SSRC 0x12345678
- `stream` backends: `native` captures via Windows.Graphics.Capture and encodes with
  OpenH264 in-process; `ffmpeg` spawns ffmpeg (gdigrab → MPEG-TS → demux) as a fallback;
  `relay` (via `stream relay`) receives a tc-chat WebRTC screen share over mistlib and
  re-serves it (H264 passthrough, Opus→AAC transcode, RTCP sender reports for lipsync)
- `ai` speaks mistai protocol v1 on the wire (`provider_hello` / `llm_request` /
  `llm_response_chunk` with seq reordering / `llm_response_done`), so browser-based
  mistai consumers and providers in the same room interoperate; the `net` module
  multiplexes `ai`, `chat_relay`, and the other room protocols over mistlib's
  single raw-message handler by message shape

## Tunnel rooms

The daemon runs one tunnel session per room, up to eight. Each has its own
transport handle, forwards, approval queues, graph and stdio executor. All
sessions share the trust store, proposal rules and one forward store keyed
by room and target. The first start assigns older untagged forwards to the
primary room. Leaving one room releases only its transport reference.

`tunnel.status` lists rooms with the primary first. It combines the peers,
forwards, requests, events and notices across sessions. The top-level room,
identity, join state and graph describe the primary.

## Storage block exchange

mistl keeps its blocks in `NativeBlockStore` and file metadata in
`store-index.json`. A process-wide `mistlib::storage::BlockProvider` registration
serves local blocks to peers in every joined room, including rooms joined by
bots, folder shares or other features outside `storage.room_ids`. Rooms that
mistlib joined only for a web page (`peer_relay.local_link`) are not served.
Another exception
is the public web room `mistl-web-v1`: there the provider answers only for
blocks of sites published or installed here (`src/web_host/serving.rs`). When
the provider declines, mistlib still looks in its own storage cache, which mistl
cannot scope by room. Serving a missing block never triggers another remote fetch.

`RoomPeerResolver` uses `mistlib::storage::fetch_block` for missing manifests and
chunks. `Store::get` uses the configured storage rooms; `Store::get_remote` uses
only the caller's rooms. Room attempts run concurrently and share one budget
per missing block (five seconds by default), with an 8 MiB receive ceiling per
block. The first successful attempt wins; failures in one room do not prevent
another from succeeding, and remaining attempts are cancelled on success or
timeout. A local hit needs no room or network budget.

mistlib handles discovery, response chunking, sender/room binding, cancellation
and CID verification for native and browser peers. Storage frames do not pass
through mistl's raw event handlers. `fetch_block` does not write to mistlib's
separate storage cache; mistl's `StorageEngine` retains fetched blocks in its
own store.

## Bot delivery and scheduled jobs

Bot pipelines save transformed content and per-sink delivery receipts before
marking an article processed. Failed or timed-out sinks retry on later pipeline
runs, including after a daemon restart; successful sinks are skipped and LLM/TTS
transformations are reused. A sink has a 120-second deadline. An incomplete
delivery makes the run unsuccessful; inspect `mistl bot items` for individual
sink errors and `mistl bot logs` for run outcomes.

A `summarize` step accepts `prompt`, the instructions sent to the model as the
system message, for example `{"kind":"summarize","prompt":"List the action
items in English."}`. Without it, the built-in prompt asks for a Japanese
read-aloud script of up to 1500 characters.

Pending deliveries are retained in `bot-outbox-<pipeline hash>.json` under the
data directory (up to 100 per pipeline). A full queue stops new imports rather
than deleting undelivered content. Restore the failed destination and run the
pipeline again, or let its schedule retry. Current sink settings are used for
retries; changing a sink configuration treats it as a new destination. Disabling
a pipeline pauses its retries. Existing processed-item files remain compatible;
items marked processed by older versions are not automatically replayed.

Delivery is at-least-once: if a remote destination accepts a send just before a
crash, timeout, or local checkpoint failure, a retry may duplicate that send.
Successful local checkpoints prevent ordinary retries from resending to healthy
sinks. Unavailable source CIDs rotate through the polling budget so an old failed
prefix does not indefinitely block newer items.

Scheduled jobs retain only the last 64 KiB of combined stdout/stderr while they
run. The one-hour deadline includes waiting for output pipes to close. Timeout
ends the scheduler's wait and kills the shell if it is still running; detached
descendant processes are not yet fully supervised.

### Scheduler time zone design

Schedules use the daemon's [local time zone](cli.md#scheduled-jobs). Job
creation and update timestamps and run records are UTC.

Per-job selection is deferred because IANA support requires a time zone
database across supported platforms, and jobs in different zones would change
both the saved job format and the CLI output. A follow-up can implement it in
these steps.

- Choose a portable IANA database and define how updates to its rules ship.
  Use the existing evaluator with the job's selected zone and cache the next
  fire as a UTC instant.
- Add an optional job field accepting `local`, `UTC`, or an IANA name.
  Treat missing fields in existing jobs as `local`. Validate names in
  `sched add`, `sched set`, and `sched next` through the same parser.
- Display the zone per job in `sched ls` and use the same display in
  `sched next`. Cover existing job files and previews across DST boundaries
  in more than one zone.

## Known limitations (v0.1)

- `stream` local capture is video-only (audio_capture is ignored); relayed shares carry
  audio. Inbound NACK is not implemented (loss shows until the next keyframe; the relay
  requests one every 5s)
- Cascade (`[stream] cascade`) v1: a follower's own PLI targets the leader's
  re-published track, which isn't forwarded back to the original sharer -- only the
  leader's PLI actually reaches it, so a late-joining follower's keyframe wait is
  bounded by the leader's ~5s PLI cadence rather than its own. A relay that's already
  locked onto the sharer when a new leader is elected doesn't re-request the sharer's
  tracks either; it relies on either already being connected to the new leader's
  re-publish or receiving a fresh negotiation
- No bot capability advertisement (every connected peer is treated as a bot candidate)
- `ai` implements the mistai protocol's chat, and TTS/STT once `ai.tts`/
  `ai.stt` are configured (otherwise voice requests get an immediate
  `voice_error`); `raft_message` scheduling is passed through untouched
- The local API server (`ai serve`) has no auth; keep `api_listen` on loopback unless
  the network is trusted. Browser pages from other origins are refused unless listed
  in `ai.api_allowed_origins`
- The web dashboard requires a session. Open it with `mistl ui`, the tray, or the URL
  shown by `mistl daemon status`; keep `[ui] listen` on loopback unless the network is
  trusted
