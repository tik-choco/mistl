# Peer sessions

The sender node id of a room message is a claim: mistlib delivers it as a
routing hint, and anyone in a room can state another member's id. A **peer
session** replaces that claim with a key the peer proved it holds, so the
tunnel, AI, escrow and capability services can decide access on a real
`did:key` instead of a stated node id.

The byte layout is final. It is specified in the protocol repository
(`docs/plans/auth/session.md`), and the shared vectors
(`src/net/session/fixtures/auth-session-v1.json`, a copy of its
`auth-session-v1.json`) run in this repository's tests. Update the copy together
with the protocol repository.

## What a session proves

A session is a Noise `XX` handshake (`Noise_XX_25519_ChaChaPoly_SHA256`, no
pre-shared key) whose transcript both ends then sign with their DID key. It is
bound to one **room**, both **node ids** and one **purpose**, so a transcript
cannot be reused in another room, with another peer, or for another service.

When a message decrypts in a session, it is attributed to the peer's
authenticated DID (an `AuthenticatedPeer`). Everything else is *unverified*:
useful as a reply address and for rate limiting, never for access.

Purposes are independent sessions:

| Purpose | Carries |
| --- | --- |
| `tunnel` | tunnel connect/data/close, proposals, approval notices, stdio |
| `ai` | inference requests, their replies, per-peer announcements |
| `escrow` | escrow client requests and replies |
| `capability` | [Grants](authorization.md) and [state records](state-records.md) |
| `chat`, `profile` | app data of the same name; mistl answers handshakes for apps but sends nothing itself |

An INIT for an unknown purpose is ignored. Older mistl versions therefore do not
answer `chat` and `profile`: a caller must treat the timeout as an
unauthenticated peer, not as permission to go on without a session.

The implementation lives in `src/net/session/` (state machine and framing) over
the shared Noise parts in `src/net/noise.rs`, which the MCP gateway
(`src/mcp/secure/`) shares with its own domain.

## Frames

A session frame is ignored by every existing room handler because it starts
with a zero byte, which no JSON message does.

```
magic   kind  sid        body
00 6d 73 01 | KK | 16 bytes | ...
```

- **magic** `00 6d 73 01` (`\0 m s \1`).
- **kind**: `01` INIT, `02` RESPONSE, `03` FINISH, `04` ACCEPT, `05` DATA,
  `06` RESET.
- **sid**: 16 random bytes chosen by the initiator, naming this handshake.

Handshake frames are capped at 2048 bytes.

### Handshake

```
INIT     -> len(1) purpose-bytes  Noise msg1
RESPONSE <- Noise msg2
FINISH   -> Noise msg3 (64 bytes)  sealed binding proof (initiator)
ACCEPT   <- sealed binding proof (responder)
```

The Noise **prologue** ties the handshake to its context; it is
length-prefixed so no two field lists collide:

```
"mistl/peer-session\0\1"
  then, each as u16-BE length + bytes: room, initiator, responder, purpose, hex(sid)
```

After the Noise handshake finishes, each side sends a **binding proof**,
encrypted in the fresh Noise transport: a JSON object `{"v":1,"did":...,
"sig":<base64url>}` whose signature covers

```
"mistl/peer-session/v1/binding|" <role> "\0"  handshake-hash(32)
```

with `<role>` the signer's role (`initiator` / `responder`). A proof is
accepted only if the signature verifies **and** the node id the frame came from is
one of the [DID's node ids](#node-ids), so no one can complete a handshake as
another node. A failed handshake or binding consumes the state.

### Data

```
DATA -> nonce(u64-BE)  ciphertext
```

Nonces are explicit (the transport may drop or reorder), counted so none
repeats, and checked against a replay window of 2048. A frame that does not
verify changes nothing — anyone in the room can send one, so it must never end
the session.

The plaintext is framed so large messages survive the per-frame limit:

- first byte `0`: the rest is the whole message;
- first byte `1`: a part — `id(u32-BE) index(u16-BE) count(u16-BE)` then the
  chunk. Chunks are 32 KiB; a message is at most 8 MiB.

### Reset

A `RESET` names a sid and carries no body. It is unauthenticated, so it only
makes the receiver start a fresh handshake before its next send; it never
tears down a live session. A node that lost its keys (a restart) answers an
unknown DATA sid with one RESET, at most once a second per peer.

## Node IDs

A peer may use either of two node ids that belong to its DID:

- **64-bit**: the first 16 hex characters of `sha256(did)`. mistl uses this one
  for itself.
- **Key-bound**, 128-bit: `k1` and the first 16 bytes of
  `sha256("mistlib/node-id/v1" || 0x00 || raw Ed25519 public key)` in lowercase
  hex. mistl accepts it from peers.

`identity::did_has_node_id` is the only check. An id of the form `k1` + 32
lowercase hex characters is compared with the key-bound id alone and never
falls back to the 64-bit one. Everything else, such as an uppercase or
shortened `k1` id, is compared with the 64-bit id and so refused. The prologue
always contains the ids exactly as they arrived.

Rules, trust decisions, graph links and permissions that name a node id are
matched against the authenticated DID, so they hold for both ids. Quotas are
counted under the 64-bit id. In relay consensus a DID is one member, under the
id it was first seen with.

Shared folder allowlists are stored, and only the DID links the two ids. A node
id on such a list is therefore replaced by the DID once that peer makes a signed
request. If a node id is revoked before its DID is known, the revocation is
saved with the entries that may be the peer's other id: they stop applying to
that peer, also after a restart, and are removed at its next request. `mistl
store folder-access revoke` lists them as `unresolved`; revoking by DID removes
them at once. Builds without this do not keep the note, so revoke by DID before
going back to one.

Before mistl or its peers switch to key-bound ids, the places that build an id
from a DID, rather than check one, have to follow:

- `Identity::node_id` (this node's own id);
- agentnet direct sends (`src/agentnet/mod.rs`);
- the escrow mesh's fetch sources (`src/escrow/mesh/service.rs`);
- the `requester_node_id` shown for folder access requests
  (`src/storage/folder_owner.rs`);
- stored ids: escrow and VM members, `migration_seed`, `target@node` forwards
  and invite links, and a remote node's graph link to this node.

## Lifetime, limits and races

- Handshake attempt: 10 s. Rekey after 30 min or 2³⁰ messages; a session
  neither sends nor receives after 60 min.
- Both sides may open at once; within 10 s they settle on the session the
  smaller node id initiated.
- A transport reconnect, or a peer that forgot its keys, triggers a new
  handshake while late messages of the old session still decrypt.
- Per link: 4 sessions, 4 half-open responses. Pending responses: 64 per room,
  256 in total, oldest evicted first. Links: 256 per room, 1024 in total.
  INIT: 30/min per stated peer, 1200/min overall. RESET: 1/s per peer.

Because a stated `from` is forgeable, every counter has a global cap as well as
a per-peer one, and filling a table only delays others for as long as the
flooder keeps sending.

## Falling back, and not downgrading

A node advertises the purposes it runs sessions for in its signed DID hello
(`"ses":[...]`, part of the signed payload; older nodes ignore it). mistl does
not advertise `chat` and `profile`: peers drop the plaintext of an advertised
purpose, and the chat relay broadcasts posts, which carry their own signature,
in plaintext. Once a peer
has either advertised a purpose or completed a session for it, it is **known**
for that purpose: its later plaintext for that purpose is dropped, and this
node will not answer it in plaintext either. That removes the downgrade where
an attacker suppresses the handshake to be served in the clear.

For a peer not yet known, `tunnel` tries one handshake (it is a point-to-point
service); `ai`, `escrow` and `capability` wait until the hello announces
support, so a room full of browsers that never answer does not make every
message block.
