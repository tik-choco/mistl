# Tunnel invite links

> **Development version only.** `mistl tunnel invite` and `join` are not in v0.3.0 or v0.4.0-beta.1.
> To use them, [build the `develop` branch](building.md). For the stable release, see
> [Try the stable release](try-stable.md).

An invite link lets someone reach a TCP or UDP service on your PC, such as a
game server or a web app, without typing room ids and ports. The guest needs
only MISTL and the application itself. No ports are opened on either router.

## Host

Turn external connections on once, then make the link:

```console
$ mistl network on                          # waits until connections are on
$ mistl tunnel invite 8080 --name "Demo"    # shares local port 8080 and prints the link
```

`invite` starts the tunnel and serves the port if that was not done yet, the
same as `mistl tunnel serve 8080`. Use `udp://9000` for UDP, and name several
services to put them in one link: `mistl tunnel invite 8080 udp://9000`.

In the dashboard, turn on **External connections** at the top, then press
**Invite link** on the current room card. Use **Join room** to connect or create a room first if needed. If nothing is shared yet, it asks for
the port (`8080`, or `udp:9000`). With several shared services, pick one first.

Send the link privately. When the guest first connects, approve them in the
**Waiting for your decision** list of the dashboard, or on the command line:

```console
$ mistl tunnel approve                      # lists the waiting requests
ID      PEER            SERVICE   VERIFIED
3       <guest node>    tcp:8080  yes
$ mistl tunnel approve 3 --remember
```

Check the peer and the service before approving. With `--remember` (the
**Remember this decision** checkbox in the dashboard), later connections from that guest to the
service need no approval. It is not kept for an unverified peer.

## Guest

1. Get the same development version of MISTL and turn external connections on
   (the dashboard switch, or `mistl network on`).
2. Open **Join room** in the Tunnel panel, paste the link into **Room id or invite link**, check the
   host and services shown, and confirm. Or run `mistl tunnel join <link>`.
   `mistl tunnel join -` reads the link from stdin and keeps it out of the
   shell history.
3. Open the address it shows, for example `127.0.0.1:8080`, in the application.
   The host may have to approve this first connection.

The dashboard keeps the address on screen with the state of the connection,
and `mistl tunnel ls` shows the same in its STATE column:

| State | Meaning |
| --- | --- |
| `waiting for the host to approve` | Your application connected and the host has not decided yet. |
| `denied by the host` | The host refused. Ask them before trying again. |
| `connected` | An application connection is open. |
| `listening` (ready) | The address is open; nothing is connected right now. |
| `error: ...` | The local address could not be opened, for example because the port is in use. |

**Next time**, open the same address. MISTL restores the tunnel when its daemon
starts, so there is nothing to join again. If the tunnel was stopped or you
changed rooms, use the same link again. It keeps the local address.

The local port is the service's port (ports below 1024 move up by 10000). If it
is in use, the next free one is chosen. `--port` picks one yourself.

## Security

- The link contains the room id, the host's node id, the service ports and the
  name. It is encoded, not encrypted. Anyone who has it can enter the room.
- It approves nobody. The host's usual approval applies to each connection,
  including `tunnel.auto_accept` and `tunnel.allow_peers` if you set them.
- The guest's connection is pinned to the host's node id, and listens on
  `127.0.0.1` only.
- Links do not expire. To stop sharing, remove the service (`mistl tunnel rm tcp:8080`).
  To keep someone out, also revoke their remembered approval
  (`mistl tunnel trust --revoke <peer>@tcp:8080`). `mistl tunnel room --new`
  moves to a new room, and everyone then needs a new link.

## Use from another application

MISTL handles the room, the tunnel, approvals and reconnection. It does not
know what runs over them. Starting the service, its settings, accounts, data
and its own user interface belong to the application. Call the `mistl` command:

| Purpose | Command |
| --- | --- |
| Publish and make a link | `mistl tunnel invite <port> --name <label> --json` (serves the port if needed) |
| Join | `mistl tunnel join - --json`, with the link on stdin |
| Requests waiting for the host | `pending_auth[]` in `mistl tunnel status` (`mistl tunnel approve` lists them for people) |
| Approve or deny | `mistl tunnel approve <id> [--remember]`, `mistl tunnel deny <id>` |
| State on the guest | `forwards[]` in `mistl tunnel status`: `state`, `active_conns`, `awaiting_approval`, `denied_at_ms` |
| Stop sharing | `mistl tunnel rm tcp:<port>` |

`invite --json` returns `link`, `room`, `peer`, `services` and `name`.
`join --json` returns `room`, `peer`, `name`, `previous_room` (set when the
tunnel left another room) and, for each service, `proto`, `port`, `target`,
`local` (the address to open) and `already_connected` (the local listener
already existed; it does not mean that the host is online).

The format is `mistl://tunnel/` followed by unpadded base64url JSON:

```json
{"v":1,"room":"dummy-room","peer":"0123456789abcdef","services":[{"proto":"tcp","port":8080}],"name":"Demo"}
```

Treat the link as opaque and pass it to `mistl`. `v` changes when the format
becomes incompatible.

## Limitations

- The operating system does not open `mistl://` links yet. Paste them.
- MISTL is in one tunnel room at a time. Joining an invite for another room
  leaves the current one. MISTL shows how to go back.

## Checking it

`just test-tunnel-invite-e2e` runs the whole flow with two isolated daemons on
one machine: share with one `tunnel invite <port>`, list and approve once, then reconnect after the application, the guest and
the host were each restarted. It needs network access. It does not cover two
separate networks or a real application. For that, follow the steps above on
two PCs with different internet connections, then restart each side in turn
and open the same address again.
