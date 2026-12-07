# Playing on a Minecraft Java server with friends through a MISTL tunnel

English · [日本語](minecraft-tunnel.ja.md) · [简体中文](minecraft-tunnel.zh.md)

This guide lets friends use your existing Minecraft Java Edition server through MISTL's TCP tunnel, without modifying the server.
The host (the person running the server) keeps the server listening only on their own PC and publishes it to the tunnel with `mistl tunnel serve`.
Each player opens a local port with `mistl tunnel connect` and connects to `localhost` from Minecraft.

> [!IMPORTANT]
> **This guide has not been tried with real Minecraft yet.** The commands have been checked against the current `mistl`
> implementation, but no Minecraft client and server have been connected through the tunnel yet.
> There are no latency or connection success figures yet, so this guide gives none. Measure them with the
> [measurement script](#measurement-script) and record them in [Manual checks and results](#manual-checks-and-results).

Not covered:

- **Bedrock Edition** uses UDP and is out of scope.
- No server mods, plugins or changes to the server itself.
- This repository does not include or download the Minecraft server. Get it from the official source yourself, and read and
  accept the [Minecraft EULA](https://aka.ms/MinecraftEULA) yourself before running it.

## How it works

```text
Player's PC                                              Host's PC
Minecraft ─▶ 127.0.0.1:25565 ─▶ mistl ══ tunnel ══▶ mistl ─▶ 127.0.0.1:25565 ─▶ Minecraft server
           (connect listener)                   (approval per connection)
```

- The server listens only on `127.0.0.1`, so it cannot be reached directly from the LAN or the internet.
- When a peer in the room connects, the host's `mistl tunnel serve 25565` waits for the host to approve that
  connection, then connects to the host's own `127.0.0.1:25565`.
- The player's `mistl tunnel connect <room> 25565:25565` listens on the player's `127.0.0.1:25565` and forwards
  each connection to the peer in the room that publishes `tcp:25565`.
- The server sees every tunnelled connection as coming from `127.0.0.1`, so it cannot tell players apart by IP address
  (`ban-ip` and the like). To limit who can join, use Minecraft's whitelist (`white-list`).
- Keep `online-mode=true`. This guide makes no change that weakens Minecraft's authentication.
- Whether the two PCs can connect depends on both networks.

## What you need

| | Host | Player |
| --- | --- | --- |
| Minecraft | Java Edition server (obtained by you, EULA accepted) and a client to test with | Java Edition client (same version as the server) |
| MISTL | `mistl` with external connections on | `mistl` with external connections on |
| Contact | A private way to exchange the room and Node IDs (such as a direct message) | Same |

## Host

### 1. Make the server listen only on this PC

Set these in the server's `server.properties`, then restart the server.

```properties
server-ip=127.0.0.1
server-port=25565
online-mode=true
```

Check that the server runs by connecting to `localhost` from Minecraft on the host PC. With a copy of this repository,
the [measurement script](#measurement-script) works too:

```sh
node scripts/minecraft-ping.mjs --count 3
```

### 2. Turn external connections on and start the tunnel

```sh
mistl network on
mistl network status     # wait until "state" is "on"
mistl tunnel start
```

`mistl network on` restarts the daemon to apply the change. `tunnel start` joins the configured room
(the first time, it generates one and saves it).

### 3. Look up the room and hand it over safely

```sh
mistl tunnel room
```

This prints `room: <room>`. Send `<room>` only to your players, through a private channel such as a direct message.

- Anyone who knows the room can join it and ask to connect. Keep it out of streams, screenshots, public posts and
  forums.
- The room is a short ID, not a secret key. You confirm who is connecting when you approve, in step 5.
- If you think the room has leaked, switch to a new one with `mistl tunnel room --new` and send the new ID.
  Afterwards, check with `mistl tunnel ls` that the `tcp:25565` serve forward is still there.

### 4. Publish port 25565

```sh
mistl tunnel serve 25565
mistl tunnel ls
```

`serve` prints `room: <room>` and `serving tcp:25565`. In `tunnel ls`, `DIRECTION` is `serve`, `TARGET` is
`tcp:25565` and `STATE` is `listening`.

### 5. Approve connections

When a player's Minecraft connects, a pending approval appears on the host.

```sh
mistl tunnel status
```

The output (JSON) lists each pending approval under `pending_auth`:

```text
"pending_auth": [
  { "id": <id>, "peer_id": "<node-id>", "forward_key": "tcp:25565",
    "target_addr": "127.0.0.1:25565", "proto": "tcp", "verified": true, "did": "<did>" }
]
```

1. Ask the player for the `self_id` (their Node ID) shown by `mistl tunnel status` on their side, through the same
   private channel as the room.
2. Check that `peer_id` matches the player's `self_id`. Deny connections that don't match or that you don't expect.
3. Approve or deny:

```sh
mistl tunnel approve <id>              # allow this connection only
mistl tunnel approve <id> --remember   # allow, and remember this peer
mistl tunnel deny <id>                 # deny this connection only
mistl tunnel deny <id> --remember      # deny, and keep denying automatically
```

- Approval is asked **for each TCP connection**. Minecraft opens one connection to show the server list entry and
  another to join, so without `--remember` you approve each time. Connections from the same peer to the same forward
  that arrive together are grouped into one pending entry, and one approval applies to all of them.
- `--remember` records the pair of that peer (its DID) and this forward (`tcp:25565`) in the trust list, and later
  connections are allowed automatically. Only peers with `verified: true` are recorded. For a peer with
  `verified: false`, the approval is one-off and nothing is stored.
- A pending approval expires after 180 seconds and counts as denied. Minecraft may give up before that; after
  approving, refresh the server list in Minecraft.
- Don't use `[tunnel] auto_accept` for this: it allows every connection from anyone in the room.
- The tunnel page of the dashboard (`mistl ui`) also shows and approves pending connections.

## Player

### 1. Install mistl

Download the file for your OS from [Releases](https://github.com/tik-choco/mistl/releases/latest), extract it and run
`mistl install` (it copies mistl to a per-user location and enables start at login). Then turn external connections on:

```sh
mistl network on
mistl network status     # wait until "state" is "on"
```

### 2. Connect to the tunnel

Use the room you received from the host.

```sh
mistl tunnel connect <room> 25565:25565
mistl tunnel ls
mistl tunnel status      # tell the host your self_id (your Node ID)
```

- `25565:25565` means "listen on port 25565 of this PC and reach port 25565 on the peer".
- `connect` prints `connecting tcp:25565 (local port 25565)`. In `tunnel ls`, `DIRECTION` is `connect` and
  `LISTEN` is `25565`.
- `connect` switches the tunnel to `<room>`. The tunnel is in one room at a time.
- If more than one peer in the room publishes `tcp:25565`, pick one by Node ID: `25565:25565@<peer-id>`.

### 3. Connect from Minecraft

1. Open **Multiplayer** in Minecraft Java Edition.
2. Choose **Add Server**, enter `localhost` as the **Server Address** and press **Done**
   (**Direct Connection** works the same way).
3. Ask the host to approve. If the list entry fails to load, press **Refresh** after the approval.
4. Select the server and join. Without `--remember`, the join connection needs approval too.

If `localhost` doesn't work, try `127.0.0.1`.

### 4. If port 25565 is in use

If something else on your PC, such as your own Minecraft server, already uses port 25565, `connect` fails with
`127.0.0.1:25565 is already in use by another program; choose a different port`. Listen on another port:

```sh
mistl tunnel rm tcp:25565                  # only if an earlier connect is still there
mistl tunnel connect <room> 25566:25565
```

In Minecraft, connect to `localhost:25566`. A forward is identified by the peer's port (`tcp:25565`), so remove the
old one with `rm` before changing the local port; otherwise `connect` fails with
`forward already exists: tcp:25565`.

## Stopping

| Action | Command | Effect |
| --- | --- | --- |
| Remove the forward | `mistl tunnel rm tcp:25565` | Removes the forward and deletes it from the saved list. Run `serve` / `connect` again to use it. |
| Stop the tunnel | `mistl tunnel stop` | Leaves the room. Forwards stay saved and return on the next `mistl tunnel start`. Also stops joining automatically when the daemon starts. |
| Stop external connections | `mistl network off` | Stops all of MISTL's external connections. |

The host also stops the Minecraft server as usual. After `mistl tunnel start`, the tunnel rejoins the room whenever
the daemon starts; use `mistl tunnel stop` to prevent that.

## Revoking an approval

An allow (or deny) recorded with `--remember` can be removed from the trust list while the tunnel is running.

```sh
mistl tunnel trust
mistl tunnel trust --revoke <peer_id>@<forward_key>
```

- `<peer_id>` is the value in the `PEER` column of `mistl tunnel trust` (the DID recorded by `--remember`).
- `<forward_key>` is `tcp:25565` in this guide. If the `TARGET` column is empty, use `forward_key` from `trust` in
  `mistl tunnel status`.
- Revoking applies to new connections. To cut connections that are already open, remove the forward with
  `mistl tunnel rm tcp:25565`, then publish it again with `mistl tunnel serve 25565` if needed.

## Reconnecting

- **When Minecraft loses the connection**: on both sides, check in `mistl tunnel status` that `running` is `true` and
  that `peers` contains the other side's Node ID, then reconnect from Minecraft. If the peer stays missing from
  `peers`, try `mistl tunnel stop` then `mistl tunnel start` (saved forwards come back).
- **After restarting the PC or the daemon**: if external connections are on and you ran `mistl tunnel start` (and not
  `tunnel stop`), the tunnel rejoins the same room when the daemon starts and restores saved forwards. If not, run
  `mistl tunnel start`.
- Without `--remember`, every reconnection needs the host's approval again.

## Troubleshooting

Check from the top:

1. **Server**: on the host PC, can Minecraft connect to `localhost`, or does
   `node scripts/minecraft-ping.mjs --count 1` report `ok`?
2. **External connections**: is `state` `on` in `mistl network status` on both sides?
3. **Room**: on both sides, is `running` `true` in `mistl tunnel status`, and is `room` the same (compare privately)?
4. **Can they see each other**: does each side's `peers` contain the other's Node ID (`self_id`)? If not, wait a little
   or try `mistl tunnel stop` then `mistl tunnel start`. Some networks may keep the peers from seeing each other.
5. **Forwards**: does the host's `mistl tunnel ls` show the `serve` forward `tcp:25565` (`listening`), and the
   player's a `connect` forward `tcp:25565` (with the port in use under `LISTEN`)? If `STATE` is `error`, read `error`
   in `forwards` of `mistl tunnel status`.
6. **Approval**: are there entries left in the host's `pending_auth`? In the player's `forwards`, `awaiting_approval`
   `true` means waiting for the host, and a value in `denied_at_ms` means the connection was denied.
7. **Remembered deny**: does the host's `trust` contain a `deny` for that peer? If so, remove it as in
   [Revoking an approval](#revoking-an-approval).
8. **Notices**: are there errors or denials in `notices` and `events` of `mistl tunnel status`?
9. **Port**: is port 25565 in use on the player's PC ([If port 25565 is in use](#4-if-port-25565-is-in-use))?
10. **Minecraft version**: do the client and server versions match?

## Measurement script

`scripts/minecraft-ping.mjs` runs on Node.js alone, with no extra packages. Run it from the root of this repository.
It uses the Minecraft Java Server List Ping to measure these over several attempts:

- `connect_ms`: time to establish the TCP connection
- `status_ms`: round trip from the status request to its response (the server information JSON)
- `ping_ms`: round trip from ping to pong

```sh
node scripts/minecraft-ping.mjs                          # 20 attempts to 127.0.0.1:25565, 1 s apart
node scripts/minecraft-ping.mjs --port 25566 --count 50
node scripts/minecraft-ping.mjs --help
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--host` / `--port` | `127.0.0.1` / `25565` | What to measure |
| `--count` | `20` | Planned attempts |
| `--interval-ms` | `1000` (`500` with `--recover`) | Wait between attempts |
| `--timeout-ms` | `5000` (`3000` with `--recover`) | Limit for one attempt |
| `--max-bytes` | `262144` | Largest packet accepted |
| `--protocol-version` | `-1` | Protocol number sent in the handshake |
| `--label` | none | Name stored in the result (`direct`, `tunnel`, ...; letters, digits and `. _ -`, up to 32) |
| `--json` | | Print JSON instead of the table |
| `--out <file>` | | Also write the JSON to a file |

Reading the results:

- Planned (`planned`), successful (`ok`), failed (`failed`), timed out (`timeout`) and not run (`not_run`) attempts
  are counted separately. The success rate is `ok / planned`: failures, timeouts and attempts skipped by Ctrl+C stay in
  the denominator.
- The median (`median`) and p95 (nearest rank) use successful attempts only. When every attempt failed, they are
  `null`.
- Failures are counted by reason (`refused`, `closed`, `malformed`, `too_large`, `timeout`, ...).
- A reply that is too large, cut off, malformed or missing ends that attempt as failed or timed out, and the run
  continues.
- The JSON contains no room, Node ID, host name or IP address, player names or server description. The target is
  recorded only as `loopback` / `remote` plus the port, and the server information JSON is only checked for validity
  and measured for size.
- Exit status: `0` when every planned attempt succeeded, `1` otherwise, `2` for invalid arguments.

### Comparing direct and tunnelled connections

Measure twice with the same settings (`--count`, `--interval-ms`, `--timeout-ms`, ...) and compare:

```sh
# Host PC: directly to the server
node scripts/minecraft-ping.mjs --label direct --count 50 --out direct.json
# Player PC: through the tunnel's local port
node scripts/minecraft-ping.mjs --label tunnel --count 50 --out tunnel.json
# Collect both files on one PC and compare
node scripts/minecraft-ping.mjs --compare direct.json tunnel.json
```

- The comparison shows `tunnel - direct` and warns when the settings differ.
- Every attempt opens a new TCP connection, so **the host must approve with `--remember` first** when measuring through
  the tunnel. Otherwise the approval wait ends up in the results, or attempts time out.
- Through the tunnel, `connect_ms` is the time to reach the listener on the player's own PC. The round trip through
  the tunnel shows in `status_ms` (which includes setting up the connection on the host side) and `ping_ms`.
- The server logs one status request per attempt. Keep the count and interval modest.

### Time until the server answers again after a cut

```sh
node scripts/minecraft-ping.mjs --recover --label tunnel-restart --out recover.json
```

1. Run the command on the player's PC and wait for a run of `ok`.
2. Cut the path (for example, `mistl tunnel stop` on the host).
3. Restore it (for example, `mistl tunnel start` on the host).
4. The script stops at the first `ok` after the cut and prints the result.

`recovery_ms` runs from the start of the first failed attempt to the end of the first successful one after it;
`gap_ms` runs from the last success before the cut to that same point. Precision depends on the interval
(`--interval-ms`) and the time one attempt takes. After `--max-wait-ms` (default 300000) the run ends as
`not_recovered`.

## Unit tests

These check VarInt and packet building and parsing, split reads, invalid lengths and the statistics (including runs
where every attempt fails), without listening on any port:

```sh
node --test scripts/minecraft-ping.test.mjs
```

## Manual checks and results

These checks need a real server, more than one PC or listening ports, and are not part of the automated tests.
Don't write rooms, Node IDs, DIDs, IP addresses or player names in the record.

Record the environment: date, `mistl --version`, Minecraft version, and each side's type of connection (home fibre,
mobile, ...).

| # | Check | How | Result (not run / OK / NG) | Notes |
| --- | --- | --- | --- | --- |
| 1 | Server listens only on this PC | `node scripts/minecraft-ping.mjs --count 3` succeeds on the host, and another device on the same LAN cannot reach the host's port 25565 | not run | |
| 2 | Shows in the server list | After `connect`, the server appears in the player's server list (after approval) | not run | |
| 3 | Can join and play | Join with `online-mode=true`; moving and placing blocks work | not run | |
| 4 | No entry without approval | After the host runs `deny`, the player can neither list nor join the server | not run | |
| 5 | `--remember` | After `approve <id> --remember`, reconnecting raises no pending approval | not run | |
| 6 | Peer with `verified: false` | Approval is one-off and nothing is added to the trust list | not run | |
| 7 | Revoking | After `trust --revoke`, a new connection is pending again | not run | |
| 8 | Changing the port | Joining works with `25566:25565` and `localhost:25566` | not run | |
| 9 | Reconnecting | Joining works again after `tunnel stop` → `tunnel start` and after a daemon restart | not run | |
| 10 | Approval wait vs Minecraft timeout | When approval is delayed, how long Minecraft waits before giving up | not run | |
| 11 | Separate networks | Joining works between two PCs not on the same LAN (for example, one on a mobile connection) | not run | |
| 12 | Several players | Two or more players can join at once | not run | |
| 13 | `prevent-proxy-connections=true` | Whether joining works on a server with this setting | not run | |
| 14 | Latency comparison | Measure direct and tunnelled with the same settings | not run | median / p95 / success rate |
| 15 | Recovery after a cut | Measure `recovery_ms` with `--recover` | not run | how the path was cut, and the value |
