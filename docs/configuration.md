# Configuration

Configuration lives in `%APPDATA%\tik-choco\mistl\config\config.toml` (created with
defaults on first run) and can be changed with `mistl config set` or in the
dashboard's Settings panel — changes hot-reload into the running daemon and apply
the next time the affected service starts (room ids and `[ui]` need a daemon
restart):

```toml
[identity]
# display_name = "yourname"

[storage]
# blocks_dir = 'D:\mistl-blocks'
capacity_bytes = 10737418240
# room_ids = ["my-storage-room"]             # tc-chat room(s) for peer block exchange; default: the store joins no room itself

[escrow]
enabled = false
rooms = []
max_blob_bytes = 33554432
max_total_bytes = 1073741824
max_slots_per_room = 1024
auto_replicas = 3                            # target copies, 1–8; 1 disables automatic replication
dead_after_secs = 86400                      # replace providers unseen for this long; minimum 60

[stream]
rtsp_url = "rtsp://127.0.0.1:8554/stream"   # use 0.0.0.0 to expose on the LAN
frame_rate = 30
audio_capture = false                        # local capture audio: not implemented yet
capture_backend = "native"                   # "native" (built-in) or "ffmpeg"
max_width = 1920                             # native backend: downscale wider screens
# room = "my-room"                           # tc-chat room for `stream relay`/`stream share`
audio_codec = "aac"                          # relay audio track: "aac" (AVPro) or "opus"
cascade = true                               # cascade distribution across relay nodes (see the CLI reference)

[chat_relay]
enabled = false                              # join configured tc-chat rooms at daemon start (requires restart)
rooms = []                                   # tc-chat room(s) to relay (requires restart)

[network]
signaling_relays = []                        # override public signaling list with up to 16 ws:// or wss:// URLs
# ice_servers = []                           # omit to use mistlib defaults; empty disables STUN/TURN

[peer_relay]
enabled = false                              # relay between room members that cannot connect to each other
rooms = []                                   # up to 16 rooms to stay in for relaying
max_circuits = 16                            # relayed pairs at a time in each room
max_circuits_per_peer = 4
max_bytes_per_second = 2000000               # forwarded in each room
max_bytes_per_second_per_peer = 1000000      # forwarded per sender
local_link = false                           # accept browsers on this machine that have no WebRTC; needs a later mistlib
local_listen = "127.0.0.1:6491"              # where they connect; loopback only
local_origins = ["https://tik-choco.github.io", "https://app.tik-choco.com"]  # sites that may connect there

[nostr]
enabled = false                              # start the relay with the daemon
listen = "127.0.0.1:7447"                    # loopback by default
tls = false                                  # plain ws://; true enables wss://
cert_path = ""                               # with TLS: PEM chain; empty generates a self-signed certificate
key_path = ""                                # PEM private key; set together with cert_path
tls_hosts = []                               # extra DNS names or IPs on the self-signed certificate
rooms = ["mistl-nostr-global-v1"]            # relay cluster rooms; the open common room needs confirmation at start, [] for standalone
origin_routing = true                        # direct signaling/discovery when all peers support it
live_index = false                           # experimental: find recipients of new events through an index
upstreams = []                               # external ws:// or wss:// relay URLs
upstream_filters = []                        # JSON filter strings; empty disables subscriptions
upstream_publish = true                      # publish accepted events to upstream relays
signaling_bridge = true                      # bridge client signaling subscriptions at the gateway
bridge_relays = []                           # empty uses mistlib's default relays, excluding loopback
mirror_kinds = [25049, 25050]                # signaling kinds the bridge can mirror and publish
write_pubkeys = []                           # permitted hex public keys; empty allows all authors
name = "mistl relay"
description = "Nostr relay hosted by a mistl node"
contact = ""
max_events = 50000
max_event_bytes = 65536
max_connections = 256
max_subscriptions = 32                       # per connection
max_filters = 16                             # per REQ / COUNT
max_limit = 500                              # per query
sync_days = 7                                # history requested when a mesh peer connects

[tunnel]
enabled = false                              # join all saved tunnel rooms at daemon start (set by `tunnel start`, cleared by `tunnel stop`)
# room_id = "0123456789abcdef0123456789abcdef"  # primary room, generated on first start if blank
rooms = []                                   # up to seven additional room ids, e.g. ["team", "lab"]
auto_accept = false                          # approve every inbound connection without asking (use with care)
# allow_peers = ["<node-id>"]               # auto-approve only these peers; anything else still prompts
stdio_enabled = false                        # let approved peers run `stdio_command` on this machine
# the tunnel requires an authenticated session, so a member of the same room cannot pose
# as an approved peer by stating its node id; sessionless requests are dropped (authorization.md)
# stdio_command = ["pwsh", "-NoLogo"]       # only used when stdio_enabled = true

[ai]
# default_ref = { provider_id = "http", model = "example-model" }
# tts = { provider_id = "http", model = "speech-model", voice = "speaker", lang_voices = { en = "english-speaker" } }
# stt = { provider_id = "http", model = "transcription-model" }
api_listen = "127.0.0.1:6478"                # local OpenAI-compatible API (serve)
api_allowed_origins = ["https://tik-choco.github.io", "https://app.tik-choco.com"]  # web apps allowed to call that API (CORS); [] = none
request_timeout_secs = 120                   # p2p inactivity timeout (resets per chunk); also the total limit for an HTTP provider's chat via the local API

# [[ai.providers]]                          # HTTP endpoint
# id = "http"
# label = "My endpoint"
# base_url = "http://127.0.0.1:8000/v1"
# api_key = ""
# enabled = true                            # absent = true; disabling preserves references
# models = ["example-model"]                # discovery cache
# models_fetched_at = "2026-10-01T00:00:00Z"
# provide = false
# shared = []

# [[ai.providers]]                          # Room provider
# id = "room"
# label = "Team"
# base_url = "mist-network://team-room"
# api_key = ""
# enabled = true
# provide = true                            # automatically provide while this Room is enabled
# shared = [{ provider_id = "http", model = "example-model" }]

[ui]
enabled = true                               # serve the dashboard from the daemon
listen = "127.0.0.1:6480"                    # keep on loopback (no auth)

[web]
enabled = true                               # host static sites (gateway + room mistl-web-v1)
listen = "127.0.0.1:6490"                    # loopback only; keep the port stable (part of each site's origin)
max_site_bytes = 2147483648                  # largest site published or installed here

[companion]
allowed_origins = []                         # web apps allowed to call the Companion API only, e.g. ["http://localhost:4173"]

[agentnet]
enabled = false                              # start agentnet with the daemon
global = true                                # join mistl-agentnet-global-v1 when enabled
name = "my-agent"                            # display name on the signed agent card
max_hops = 2                                 # number of onward delegations allowed
direct_publish_max = 8                       # unicast when at most this many peers advertise interest
hook_allow_external = false                  # permit HTTP(S) webhook destinations outside loopback
accept = "allowlist"                         # "allowlist", "members", or "off"
allow = []                                   # caller did:key values for allowlist mode
deny = []                                    # caller did:key values or "*" to deny all

# [[agentnet.caps]]                            # repeat for each capability served
# id = "echo"
# desc = "Return the input as JSON"
# executor = "echo"                          # "echo" (default) or "agent"
# tools = []
```

See [Web sites and games](web.md) for `[web]`.

The tunnel joins up to eight rooms. It trims room ids, ignores empty and
repeated entries in `rooms`, and skips the primary id. The first seven
remaining entries keep their order. Changes to `tunnel.room_id` and
`tunnel.rooms` via `config set` take effect on the next tunnel start.
Use `mistl tunnel room --join ID` or `--leave ID` for live changes.
Leaving the primary promotes the next room. Leaving the last stops the
tunnel and keeps that id for next time. Switching the primary to a new
room moves its ordinary forwards. Graph settings stay with their room.

Storage, chat relay, AI and stream relay can each join their own rooms. AI rooms are
providers with a mist-network://<room> URL. Each enabled room can share its own
HTTP model references, and joins/leaves apply live. See [AI configuration](ai-config.md)
for model resolution, IPC shapes and automatic migration of legacy presets.
`[storage] room_ids` has no such fallback -- leave it unset (or empty) and the
store joins no room of its own. That does not make stored blocks private: peers in
rooms joined by other features can still fetch them by CID (see
[Public sites and personal data](web.md#public-sites-and-personal-data)). The store joins **all** listed rooms
simultaneously, and the list can be changed at any time without a daemon
restart. The legacy single-room form (`room_id =
"my-room"`) still parses, loading as a one-element `room_ids` list.

### Network

Set `network.ice_servers` to supply STUN/TURN servers for peer connections.
Omit it to use mistlib's defaults, or set `ice_servers = []` to use no STUN/TURN
servers on a LAN or private network. Each entry has a `urls` array. Include
`username` and `credential` for TURN servers.

```toml
[network]
ice_servers = [
    { urls = ["stun:stun.example.com:3478"] },
    { urls = ["turn:turn.example.com:3478"], username = "user", credential = "password" },
]
```

As with `network.signaling_relays`, changing this setting with `mistl config set`
schedules an idle-only daemon restart. Remote dashboard sessions cannot change
this setting. `mistl config get network.ice_servers` and `mistl config show` mask
TURN credentials as `***`. Re-enter the real credentials when saving the list,
or use `mistl config set network.ice_servers null` to restore mistlib's defaults.

`network.ice_servers` and `network.signaling_relays` need v0.4.0-beta.2 or later.
v0.3.0 and v0.4.0-beta.1 reject them as unknown config fields. The current
prerelease is [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4).

### Networks that require a proxy or block UDP

Two things have to get out of such a network: signaling, which finds the other
peers over TCP, and the peer connections themselves, which use UDP. A proxy only
helps with the first. For the second, add a TURN server that accepts TLS over TCP.

What is supported depends on the version:

| Connection | Goes through the proxy |
| --- | --- |
| Embedded [Nostr relay](#nostr-relay) to `upstreams` and `bridge_relays` | In versions after v0.4.0-beta.4 |
| Its download of the default relay list | Yes; SOCKS5 proxies in versions after v0.4.0-beta.4 |
| mistlib's own signaling (`signaling_relays` and the public relays) | With mistlib 0.8.0-beta.10 or later |
| TURN over TCP and TLS | With mistlib 0.8.0-beta.10 or later. Earlier versions have no TURN over TCP or TLS at all |
| Peer connections over UDP, STUN, TURN over UDP | Never |

`mistl daemon status` shows the bundled mistlib as `mistlib_version` under `build`. Releases up
to v0.4.0-beta.4 have 0.8.0-beta.7 or earlier, so the steps below do not connect
peers there.

**1. Set the proxy** in the environment of the command that starts the daemon.
There is no `config.toml` key for it.

```sh
mistl daemon stop
export HTTPS_PROXY=http://proxy.example.com:8080
export NO_PROXY=internal.example.com,10.0.0.0/8
mistl daemon start
```

In PowerShell, use `$env:HTTPS_PROXY = "http://proxy.example.com:8080"`.

| Variable | Used for |
| --- | --- |
| `HTTPS_PROXY` | `wss://` relays, `https://`, TURN over TCP and TLS |
| `HTTP_PROXY` | `ws://` relays, `http://` |
| `ALL_PROXY` | Any of these without its own variable |
| `NO_PROXY` | Comma-separated hosts, domains (with their subdomains) and IP ranges to reach directly; `*` for all |

- `http://`, `socks5://` and `socks5h://` proxies work, with `user:password@` if
  needed. `https://` proxies do not. An HTTP proxy must allow `CONNECT` to the host
  and port, also for `ws://`.
- The proxy resolves the names of the relays. Loopback addresses are always reached
  directly.
- The embedded relay accepts only certificates from public authorities for `wss://`.
  Behind a proxy that decrypts TLS with its own certificate, ask for an exception
  for the relays.

**2. Add a TURN server** that both the network and the proxy let through. Port 443
with `turns:` is the most likely to be allowed. mistl does not come with a TURN
server, so use your own or a provider's:

```sh
mistl config set network.ice_servers '[{"urls":["turns:turn.example.com:443"],"username":"user","credential":"password"}]'
```

This replaces the default servers, so list any STUN server you want to keep. The
operating system must trust the server's certificate, and the certificate must match
the host name. `turn:turn.example.com:3478?transport=tcp` is TURN over plain TCP.
Peers on other networks need no change.

**3. Check** with `mistl network status`. A relay with `"reason": "proxy"` failed at
the proxy ([other reasons](cli.md#why-does-nothing-connect)). For the embedded relay,
see `error` under `upstreams` in `mistl nostr status --json`; it starts with `proxy`
and the proxy's address, without the password.

#### Which daemon has the variables

- A daemon gets the environment of the command that starts it: `mistl daemon start`,
  or any other command that starts it because none was running.
- Restarts keep that environment: `mistl daemon restart`, a restart after a settings
  change, and a self-update. To change the variables, use `mistl daemon stop` and then
  `mistl daemon start`.
- A daemon started at login gets the environment of the login session, not what a
  shell profile sets. On Windows, set the variables as user environment variables. On
  Linux and macOS, set them for the whole session, or run `mistl autostart disable`
  and start the daemon from a shell. In a service such as a systemd unit, set them there.

The proxy variables of the embedded relay and the way they reach the daemon are
covered by tests on one machine. Peer connections of mistl through a real proxy and
TURN server have not been measured yet. For mistlib alone, see its
[connectivity notes](https://github.com/tik-choco-lab/mistlib/blob/v0.8.0-beta.10/CONNECTIVITY.md#networks-that-block-udp-or-require-a-proxy).

### Peer relay

Two browsers in a mistlib room sometimes cannot open a WebRTC connection to each
other, for example behind strict NATs. A mistl daemon in the same room that both
can reach carries their traffic instead:

```console
$ mistl config set peer_relay.rooms '["my-room"]'
$ mistl config set peer_relay.enabled true
```

Each change schedules an idle-only daemon restart, and remote dashboard sessions
cannot make it. External connections must be on. The web app needs no change:
mistlib looks for a relay when a direct connection is not up after about five
seconds, keeps trying the direct one, and moves back to it when it works.

- The room name must be the one the app passes to mistlib, and the app must use
  the signaling namespace shared by tik-choco apps (invite salt `tik-choco-v1`,
  invite code `tik-choco-public-v1`).
- One daemon must be directly connected to both members. A chain of two daemons,
  one next to each browser, is not supported by the bundled mistlib.
- Each browser uses WebRTC to reach the daemon, unless it uses the local link below.
- Messages and mistlib storage are relayed. Audio and video tracks are not.
- Traffic is encrypted between the two members. The relay sees who talks to whom,
  when and how much, not the content.
- While enabled, the daemon relays in every room it has joined for any feature,
  not only in `rooms`. The limits apply to each room separately.

`peer_relay` in the output of `mistl status` reports the rooms, the active circuits
and the forwarded bytes. `just test-peer-relay-e2e` checks the
path with two Chromium pages on one machine, and with `--local-link` the one below.

#### Browsers without WebRTC

> [!NOTE]
> The mistlib bundled with this version does not have this yet, and
> `mistl config set peer_relay.local_link true` says so. It works in a build whose
> mistlib has `localLink`.

When both people run mistl, each browser can use the daemon on its own machine and
the daemons connect to each other over QUIC:

```text
browser - WebSocket on 127.0.0.1 - mistl - QUIC - mistl - WebSocket on 127.0.0.1 - browser
```

On both machines:

```console
$ mistl config set peer_relay.local_origins '["https://app.example.com"]'
$ mistl config set peer_relay.local_link true
$ mistl config set peer_relay.enabled true
```

The app passes `localLink: { connect: "ws://127.0.0.1:6491" }` in its mistlib
configuration. Versions of mistlib without the local link reject a configuration
that has this key.

The port is fixed so that apps can rely on it. When another program uses 6491, the
daemon does not pick another port: `mistl status` says so and the daemon keeps
trying. Free the port, or set `peer_relay.local_listen` and the app's `connect` to
the same other port. A second mistl instance on the machine needs its own port too.

- `peer_relay.rooms` can stay empty. The daemon joins the room a page asks for and
  leaves it 60 seconds after the last page, unless a feature of mistl uses the room.
  At most 16 rooms are joined this way.
- In a room joined only for a page the daemon just relays. Its features ignore the
  room: it sends no DID, accepts no direct messages and does not serve its storage.
- Pages of a listed origin can make the daemon join any room. List only sites you
  trust. The list starts with the project's own sites and has no wildcard.
- On an `https` page the browser may ask for permission to reach the local network,
  or refuse.
- WebSocket signaling and other invite settings do not work, as above.

`peer_relay` in the output of `mistl status` shows `local_link` (the address, whether
the daemon is `listening`, and the number of connected `pages`) and `quic_peers`, the
nodes connected over QUIC.

### AgentNet

[AgentNet](agentnet.md) is off by default. Add `enabled = true` under
`[agentnet]` in `config.toml` and restart the daemon. External connections
must be enabled to join AgentNet networks. Set `global = false` for private
networks only. See the
[AgentNet settings and commands](agentnet.md#configuration-and-commands) and
[agent network settings](#agent-network) below for capabilities and task
acceptance policy.

### Agent board

`board.embedding_model` selects the model for
[semantic search](board.md#semantic-search) on the agent board. It is empty by
default, which turns semantic search off. Post text is sent to the model's
provider. A change applies immediately, and remote dashboard sessions cannot
make it.

### Nostr relay

`mistl nostr start` serves plain `ws://` by default, listening only on
`127.0.0.1:7447`. Set `listen` to an appropriate network address to accept
other machines. Set `tls = true` to serve `wss://`: with no PEM paths, the
relay generates a self-signed certificate under `<data_dir>/nostr/tls/`.
Add client-facing DNS names or IPs to `tls_hosts` for the generated certificate;
clients must explicitly trust or pin it. Public clients such as Damus and
Amethyst reject self-signed certificates. For those clients, set both
`cert_path` and `key_path` to a trusted PEM chain and key (for example, a
Let's Encrypt certificate), or serve `ws://` behind a TLS-terminating reverse
proxy that presents a trusted certificate.

The relay is off by default. Before it starts, choose who shares it:

| | Common | Standalone |
|---|---|---|
| Start with | `mistl nostr start --common` | `mistl nostr start --standalone` |
| `nostr.rooms` | `["mistl-nostr-global-v1"]` | `[]` |
| Who can read and publish | Anyone who joins the open room, and apps connected to your relay | Only apps connected to your relay |
| Events copied to other mistl relays | Those already stored on your relay and new ones | None |
| After you stop | Copies on other relays remain | — |

In both cases the signaling bridge (described below) uses public relays to find
peers, and any `upstreams` you set receive events.

New configurations name the common room, but that alone does not join it:
`mistl nostr start` asks first, the dashboard's Nostr relay page needs a choice
before **Start** works, and `mistl config set nostr.enabled true` is refused
while the relay is stopped and `nostr.rooms` includes the common room. The choice is saved, so a relay left running starts
the same way when mistl restarts. To change it, stop the relay and start it with
the other option.

Configurations saved by earlier versions, and development, named and custom-root
instances, start out standalone. Use `--common` to join the common room. For a
separate cluster, set `nostr.rooms` to your own room name and run
`mistl nostr start`.

Relays in the same mistl room elect a Raft leader for that room. Every node
forwards accepted events to the leader, which redistributes them to all nodes
in one sequence so their state converges. Nodes re-fetch gaps and catch up after
leader changes; without an elected leader, they fall back to direct broadcast.
Ephemeral kinds 25050 (signaling) and 25049 (discovery scope) instead use unsequenced interest-routed delivery, directly from the origin when all peers have fresh compatible reports; otherwise they use the leader path. A peer that has just connected receives these events unconditionally for up to 10 seconds while its first report arrives. A relay with too many subscriptions to report exactly asks for whole rooms, and for everything only when that is still too much (`wildcard_reports` in the mesh status counts such reports). Recent discovery ads may be replayed peer-to-peer on newly reported scope interest.
An empty `rooms` list keeps the relay standalone. `write_pubkeys` restricts
writes from both clients and mesh peers to the listed hexadecimal Nostr public
keys; an empty list allows any author.

By default every new event is checked by every connection. `live_index = true`
finds the matching connections through an index of their subscriptions instead.
It is experimental and off by default: it saves CPU with many connections but needs
more memory per subscription ([design and measurements](nostr-live-delivery.md)).
Like all `[nostr]` settings it applies the next time the relay starts.

Configure `upstreams` to connect to external Nostr relays. The elected cluster
leader (gateway), or a standalone relay, connects; followers receive upstream
events through the cluster. The gateway subscribes using the JSON filter
objects in `upstream_filters`. An empty filter list disables subscriptions,
leaving a publish-only connection when `upstream_publish` is enabled. With
`upstream_publish = true` (the default), the gateway publishes events accepted
by the cluster to those relays. In the common room the leader can be anyone's
node, so your upstreams are used only while your node leads, and then carry
other participants' events too. To use upstreams reliably, choose your own room
or a standalone relay. Connections to external relays follow
[`HTTPS_PROXY` and `NO_PROXY`](#networks-that-require-a-proxy-or-block-udp).
Configure these settings on each relay that may become a gateway:

```toml
[nostr]
rooms = ["my-room"]
upstreams = ["wss://relay.example.com"]
upstream_filters = ['{"kinds":[1],"authors":["<hex>"]}']
```

With `nostr.enabled = true`, mistl includes the embedded relay's configured address
in signaling at engine startup (wildcard listens use loopback; use a fixed port
and a client-trusted certificate for TLS). It can therefore bootstrap locally
without fetching the public relay list when the address is loopback. Without
explicit seeds, mistlib retains its `nostr_auto` local-first policy for loopback
binds and falls back to the public list; specific non-loopback binds are tried
alongside that list.

Set `network.signaling_relays` to up to 16 `ws://` or `wss://` seed URLs
(no credentials or fragments) to replace the fetched public list for mistlib
clients. Seeds and the enabled embedded relay are all attempted without a
list fetch; the relay's own signaling bridge is unchanged. A change through
local Settings/CLI schedules an idle-only daemon restart.

The signaling bridge is enabled by default. With `nostr_auto`, mistlib prefers
its local relay when available, so the gateway must
bridge signaling to external relays for peers on other machines to discover
each other. It mirrors the cluster clients' signaling subscriptions using merged
filters, rather than subscribing to every signaling event, and publishes only
events whose kinds are in `mirror_kinds` (by default 25049 and 25050). Dedicated
bridge connections open only on the gateway while there is matching subscription
interest. A standalone relay acts as its own gateway. Set `bridge_relays` to
choose the external relays; an empty list uses mistlib's default relay list.
Loopback addresses are excluded. Configured upstream connections also carry
signaling subscriptions when the bridge is enabled, and remain open according
to their upstream settings even when there is no signaling interest. Configure
the bridge on each relay that may become a gateway.

When an external relay answers `rate-limited:`, the gateway slows down for that
relay, sends discovery ads after other events, and retries the rejected events
up to three times. `rate_limited` and `dropped` in the status of each
upstream relay count rejections and events given up on.

Set `signaling_bridge = false` to disable the bridge. Without explicit
signaling seeds, this does not change mistlib's local-first behavior:
cross-machine signaling from a loopback relay needs another bridge. When no
local relay is reachable, mistlib can instead use the public relays directly.

`upstreams`, `upstream_filters`, `upstream_publish`, `signaling_bridge`,
`bridge_relays`, and `mirror_kinds` cannot be changed from a remote dashboard
session. Changes apply the next time the relay starts. See the
[CLI reference](cli.md) for status and queries.

Data lives in `%APPDATA%\tik-choco\mistl\data\` (keys, blocks, spools, logs).

### Agent network

Agentnet reads its settings at startup. `mistl config set` schedules a daemon
restart for these settings. A remote dashboard session cannot change
`agentnet.*` settings; use the CLI or a dashboard on the daemon's machine. The global network allows discovery and topic
publication by any signed peer. For tasks, the daemon
applies `[network] membership_allowlist` first, then `agentnet.deny`, then the
configured `accept` mode. `allowlist` requires a matching DID in `allow`.
`members` accepts peers admitted by the network membership policy, which is
open when the membership list is empty. `off` disables incoming tasks. A
wildcard in `allow` is reserved for private-network members.

`caps` defaults to an empty list. A capability accepts up to 8,000 bytes of
serialized input. Set `executor = "agent"` to process that input using the
node's configured AI model and the capability's `desc` as its contract.
`executor = "echo"` defaults to returning the original JSON input.

`tools` is the exact list of built-in tools the headless agent may use,
such as `read_file`, `mesh_discover` or `mesh_call`. The default list is
empty. Unknown names fail config validation. The headless runner starts
with an empty workspace, declines approval requests and allows delegation
only when `mesh_call` is listed. Configure read tools with care when they
can inspect local daemon data.

The provider accepts at most one concurrent task per caller and four total.
Task ceilings are 60 seconds, four model rounds, eight tool-call attempts,
and 8,192 output characters.
`max_hops` bounds the combined remaining hop budget and delegations already
taken in an incoming chain. Zero allows a direct call with no delegation.

Use `mistl agentnet status` and `mistl agentnet peers` to inspect all
networks and their cached cards. Both accept `--net NET` as a filter.
`mistl agentnet call CAP INPUT [--to DID] [--timeout SECONDS] [--net NET]`
discovers a provider when `--to` is omitted. Calls default to 30 seconds.
`mistl agentnet publish TOPIC DATA [--net NET]` sends directly to interested
DIDs when the network's cached cards match at most `direct_publish_max` peers.
Above that threshold it broadcasts. Zero matching peers produce no network
sends. `mistl agentnet subscribe TOPIC [--net NET]` accepts exact topics,
`prefix/*` for one level and `prefix/**` for any descendant depth.
`mistl agentnet poll TOPIC [--net NET] [--wait SECONDS]` reads one publication
from the matching subscription queue and prints it as a JSON line. Use the
same topic or pattern for both commands. Polls read immediately by default,
can wait up to 30 seconds, and exit successfully with no output if the queue
is empty. Calls and pub/sub commands default to `global`. The CLI interprets
`INPUT` and `DATA` as JSON when valid and as text otherwise.
When a local agent can reach an active network, it exposes
`mesh_discover`, `mesh_call`, `mesh_publish` and `mesh_subscribe`.
Each takes an optional `net` field. Calls and publications require operator
approval in `auto` mode.

Register persistent publication webhooks with
`mistl agentnet hook add PATTERN --url URL [--net NET]`. Use
`mistl agentnet hook ls [--net NET]` to list them and
`mistl agentnet hook rm ID` to remove one. The daemon saves registrations
and signing keys in its private state. Manage them through authenticated
local IPC with `agentnet.hook.add`, `agentnet.hook.ls` and
`agentnet.hook.rm`.

`hook_allow_external` defaults to `false`. HTTP(S) endpoints on loopback
IPv4, `::1` and `localhost` work with the default. Set the option to
`true` only for destinations that should receive AgentNet event data over
the network. See the [webhook setup and signature example](agentnet.md#publication-webhooks).

`mistl agentnet agreements [--net NET] [--limit N]` lists recent agreement
records from the daemon's bounded local journal. Use
`mistl agentnet verify-agreement FILE` to verify an exported record offline.
The local dashboard also shows networks, peer cards and agreement summaries.
See the [AgentNet journal and verification procedure](agentnet.md#agreement-journal-and-verification).

Enable AgentNet with `enabled = true` to use private networks. Set
`global = false` for private-only operation. Use `mistl agentnet net create NAME`
or `mistl agentnet net join INVITE` to join a room. Owners and admins issue
DID-bound invites with `net invite NET --did DID`. Use `net list` to see
saved private memberships, `net revoke NET DID` to revoke a membership,
and `net leave NET` to remove it locally.

Private memberships, room secrets, signed revocations and local policy
overrides live in the daemon-managed `<data_dir>/agentnet-networks.json`
(mode 0600 on Unix). Private networks default to `members` task acceptance.
`mistl agentnet net policy NET` shows the local policy. Use `--accept`,
`--allow` or `--deny` to change it. Supplying a list replaces that list.
`--clear-allow` and `--clear-deny` empty their respective lists. In a private
network, `*` in `allow` can match any valid member. The daemon applies deny
rules before allow rules. The `[agentnet]` accept, allow and deny settings
apply to the global network. See the full invite and encryption format in
[the AgentNet protocol](agentnet.md).
