# Tunnel Node Graph

Open **Join room** in the Tunnel panel, enter a room ID or invite link, and click **Connect**. Each joined room has a card. Joining another room keeps existing connections open. Filter forwards by room to distinguish services with the same target.

The graph shows overlapping room circles. A peer can belong to more than one room. Links, permissions, approvals and traffic are separate in each room. Remembered trust decisions and automatic proposal rules apply across rooms.

## Operation

1. The graph arranges nodes automatically. Drag a circle to move it, or focus it and use the arrow keys; moved nodes stay in place until you change rooms or reload. Drag the background to pan, use the wheel or pinch to zoom, and double-click the background or press `0` / Home to fit. The fit button also shows the whole graph.
2. Click a circle (or press Enter / Space with it focused) to open its forwards and actions. To link nodes, drag the small handle visible on hover or focus onto another circle, or click the two handles in turn. You can also press `L` on a focused node, or choose `Link` in its dialog, then click or press Enter on the destination. Esc cancels linking. Click a line (or press Enter / Space with it focused) for link details and removal. Direct links are solid green, one-sided links are dashed yellow, and room broadcast is faint and dashed. Legacy peers can receive proposals. Their graph settings cannot be edited remotely.
3. Click a peer’s circle or their name below the graph to open their dialog. Its dialog lists the forwards already between the two nodes, then **Connect from this node**: one entry per service the peer published (`Connect to TCP 127.0.0.1:22`) and `Connect to a port on this peer` (a proposal the peer must accept; works with nodes that do not support the graph). Each entry opens the wizard below with the peer already chosen, so it starts at the address question; `Back` on the first question returns to the peer's dialog. The local address defaults to the remote port (ports below 1024 are shifted by 10000, so `:22` becomes `127.0.0.1:10022`). The peer's own forwards and `+ Add a forward on the peer` (needs the peer's permission) follow below.
4. Choose **+ Port forwarding** at the top of the panel for the full wizard. The add button in your own node’s dialog opens the same wizard. The wizard asks one question per screen. Answers are kept when you go `Back`; press Esc or click × to cancel.
   1. **What do you want to do?** On your own node, choose from these three options. On another node, only `Publish a service on this node` and `Connect to a service a peer published` are available, when the owner grants permission.
      - **Use a port on a peer** (`propose`): Choose the peer node (selected automatically if there is only one node in the room; the list always shows the full Node ID), then the address on the peer (for example, `127.0.0.1:22`) and TCP/UDP, then the address on this node that will accept connections (`127.0.0.1:port`). Sending the proposal delivers it to the peer; forwarding does not start until the peer accepts. This also works with nodes that do not support the graph.
      - **Connect to a service a peer published** (`connect`): Choose from the list of published services (the service determines the protocol), then specify the address on this node that will accept connections.
      - **Publish a service on this node** (`serve`): Specify the host:port and TCP/UDP for a service listening on this node.
   Any address can be entered as a bare port (`22` or `:22`), which means `127.0.0.1:22`.
   The daemon checks while you type whether it can listen on the address for this node. If another program is using it, `Next` stays disabled and an available port is suggested. The daemon also performs the same check when adding the forward and rejects it if the address is unavailable.
   2. Finally, review the details in the form “this node → peer” and confirm with `Add` (`Send proposal` for `propose`).
5. **Port forwarding** lists local listeners and published services. Filter by **Use** or **Publish**. Open a row’s menu to copy its address or remove the forward. The graph shows port numbers on the circles. Hover or focus a node to see addresses and protocols, or open its dialog for the full list and live counters. Traffic particles show transfer direction when the peer is known. Remote removal is available for graph-managed forwards with the owner's permission.
6. A proposal remains under **Used by this node** with **Awaiting approval** until the peer accepts. Click **Cancel** to withdraw it. A dashed orange line shows an outgoing wait. A dashed gray outline marks a peer with a request waiting on you. Open **Waiting for your decision** to review incoming requests. Check the full peer ID, verified DID when present, and exact target before approving.
7. A connect forward can also show **Awaiting approval** when the service owner has parked the connection. If the owner refuses, the row shows **Denied** for about two minutes (see “Approval notices”). Proposal outcomes also appear in the **Audit log**.
8. If multiple connections to the same forward arrive from the same peer at once, they are grouped into one pending approval, and a single approval applies to all waiting connections. When communication requires approval, the peer node must allow it (by responding to a `propose` or approving a connection to a service). Permission to edit links is separate from approval to connect to a service.

### Proposal rules

Proposal rules automatically approve or deny incoming forward proposals. Manage
them under **Automatic approval rules** or with the CLI, even while the tunnel session is stopped. With no matching rule, the proposal waits for a manual decision.

A rule matches the proposing node, protocol, and the host and port on this node
that the proposal asks to reach. A matching deny always wins over any matching
allow, regardless of rule order. Only a proposal that arrived in the peer's
authenticated session is ever considered: one sent outside a session is dropped
on arrival and never reaches a rule or the pending queue, so every peer a rule
sees has a verified DID. Adding a rule also re-evaluates proposals already
waiting for a decision. If automatic approval cannot complete, the proposal stays pending.

By default, a rule matches any peer, protocol, and port, but only loopback
hosts: `localhost`, addresses in `127.0.0.0/8`, or `::1`. A peer can be a
node ID (16 hex characters, or `k1` and 32 lowercase ones), a verified `did:key`, or `*` for any node. Ports can be a
number, an inclusive range, a comma-separated list of either, or `*`. Hosts can
be `loopback`, a comma-separated list of exact host names or IP addresses, or
`*`. Host list matching is case-insensitive. In an allow rule, `--hosts "*"`
can permit access to non-loopback hosts, including LAN hosts.

```console
$ mistl tunnel rule ls
$ mistl tunnel rule add allow --peer 0123456789abcdef --proto tcp --ports "22,80,8000-8100" --note "SSH and web"
$ mistl tunnel rule add deny --peer 1234567890abcdef --hosts "*"
$ mistl tunnel rule rm r-1a2b3c4d
```

The daemon assigns the rule ID shown by `ls`. The separate trust list governs
connection authorization and is still managed with `mistl tunnel trust`.

### Approval notices (when connecting)

When a service owner puts a connection on hold for approval, the owner sends the connecting node a small notice `{"t":"mistl-tunnel-auth-v1","state":"pending|allowed|denied","forward_key":..,"target":..,"proto":..,"ts":..}`. Within each room, waits from the same connecting node, forward, and destination are grouped into one row, so a notice is sent once while pending and once when resolved. This message uses a `t` tag and has no `kind` / `type` / `v`, so existing `P2pPayload`, tc-chat, and mistai handlers, as well as older mistl and `p2p`, ignore it.

- Notices are display-only. The receiver accepts one only if the transport sender is the peer of one of its `connect` forwards and `forward_key` identifies that same forward (`…@<peer>` with a node scope must match the sender; without a scope, the sender must be a peer that could actually be the destination of that forward). A notice from another node cannot put a different forward into “Waiting for approval”.
- State is retained with count and time limits (pending approvals for the owner's 180-second decision window plus a margin; denied notices for 120 seconds) and appears in `tunnel.status` `forwards[]` (`connect`) as `awaiting_approval` / `awaiting_since_ms` / `approval_peer_id` / `denied_at_ms`.
- Proposal cancellation also uses a `t`-tagged message (`mistl-tunnel-propose-cancel-v1`); only the `req_id` of the proposing sender can be cancelled.

### Peer names

If the profile feature (`window.MistlPeers`) is available, the graph, proposal wizard, and approval cards show display names. Names are self-reported by peers, so pending rows and confirmation screens always show the full Node ID next to the name.

### Tunnel chat removed

Room chat (`tunnel.chat.send`, `mistl tunnel chat`, the dashboard chat tab, and TUI `c`) has been replaced by direct messaging and removed. Messages `{"kind":"chat"}` from older mistl or `p2p` are still received and ignored (`P2pPayload::Chat` remains for parsing). **Remembered decisions** and **Audit log** are tabs below the graph, alongside **Automatic approval rules**.

Node positions stay in memory until reload. Connection permissions, link edit permissions, edit locks, and forwards added from the graph are saved per room in the daemon data directory at `tunnel/graphs/<room-hash>.json`. Forwards are restored when the session resumes.

## Broadcast and locking

Open your own node, then choose `Node settings`.

- **Broadcast ON**: Allows communication with all nodes in the room. Existing forward approvals and trust settings still apply. ON is the default for compatibility.
- **Broadcast OFF**: Allows communication only with peers connected by an explicit link. Both ends must allow the peer. To limit communication to one other node, turn OFF on both ends and connect them with a link.
- **Edit lock**: Rejects changes to links and forward settings from other nodes. Existing communication continues, and the owner can still edit. This is not a password setting.

Broadcast means making the node visible in the room and allowing communication. It does not replicate the same TCP/UDP data to every node. A link represents permission to communicate over the tunnel; it does not represent a change to the physical WebRTC connection or confirm connectivity.

## Permissions

On your own node, open `Node settings` → “Connection permissions” to grant each of the following individually for a peer's Node ID. All are denied by default. Links and permissions apply to a verified peer under either of its [node IDs](peer-session.md#node-ids).

- Change links involving this node
- Add forwards (including publishing local services)
- Remove forwards

With permission, you can connect nodes other than the one you are operating. Changes at both ends require link-edit permission from both owners. Only an owner can change Broadcast, the lock, or permissions themselves. The owner's daemon validates requests using the identity of the actual transport sender node.

Changes at each end are confirmed separately, so if one end rejects or disconnects, only part of the change may take effect. An error is shown; inspect the updated links and retry. A missing response is never reported as success.

## Compatibility and verification

The peer must also run a compatible version to share the graph or edit it remotely. Existing `p2p` message formats are preserved, and `kind: graph` has been added for graph messages. An unsupported node is shown as “Graph unsupported or waiting for state”, and remote editing is disabled.

Verification commands:

```text
npm test
cargo test --offline tunnel:: -- --test-threads=1
```

This includes DOM interaction tests and daemon tests for permissions, locks, save failures, cancellation of connections while awaiting approval, room isolation, and data-path control. Rendering in a real browser and communication between multiple real devices require separate verification.
