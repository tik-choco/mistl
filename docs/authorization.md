# Authorization (`mistl authz`)

mistl decides locally who may use the services this node provides. Each
node keeps its own policy; nothing is synchronised between nodes.

With no policy configured, every service behaves exactly as before:
**access is open by default**, and nothing becomes stricter until you
configure it.

State lives in `<data_dir>/authz/` (`policy.json`, `tokens.json`,
`usage.json`, `issued.json`, `held.json`, `revoked.json`) and is written
with private file permissions. Manage it with `mistl authz ...` or the
dashboard's **Access** panel.

### Damaged or unreadable state

Only a file that does not exist counts as "not configured". If a file exists
but cannot be read or is not valid, the daemon still starts, logs a warning and
lists the file in `mistl authz show` and the **Access** panel:

| File | Until it is repaired |
| --- | --- |
| `policy.json` | Every peer is refused for AI and escrow, capabilities included, and the local API requires a token. Policy changes are refused. |
| `revoked.json` | Every capability is refused, because a revoked one could not be recognised. Capability changes are refused. Allow rules and open mode keep working. |
| `tokens.json` | No API token is valid. |
| `usage.json` | Usage counters start again from zero; the limits themselves still apply. |
| `issued.json`, `held.json` | The lists are empty. |

`policy.json` and `revoked.json` are never replaced while they are damaged. The
others are rewritten by the next change, after a copy of the damaged content has
been kept as `<file>.corrupt-<time>-<random>` in the same directory; a file that
could not be read or copied is not rewritten.

To recover, repair the file or restore it from a backup, then run
`mistl daemon restart`. Removing `policy.json` instead starts over with **open
access** and no deny rules. To start over closed, replace it with:

```json
{"ai":{"mode":"allowlist"},"escrow":{"mode":"allowlist"},"api":{"require_token":true}}
```

Replacing `revoked.json` with `[]` accepts capabilities again, including any
whose revocation was recorded only in that file.

## Who is asking

Access decisions are made on an **authenticated peer session**, not on the
sender node id that a message states for itself. The tunnel, AI, escrow and
capability services each open a session with the peer — a Noise XX handshake
whose transcript both ends sign with their `did:key` — before any of the
checks below apply (see [peer sessions](peer-session.md)). A message that
decrypts in that session carries the peer's real DID; anything else is
*unverified* and keyed as `unverified:<node>`.

- An **allow** rule (DID or node id) matches only a peer whose DID comes from
  its session. A stated node id alone never grants access.
- A **deny** rule matches a node id even when it is unverified, or a
  session DID. Deny always wins.
- A DID can have two [node ids](peer-session.md#node-ids). A rule that names
  either one holds for the session DID whichever id the peer uses, and both
  share one usage account.
- Rules can expire (`--ttl 7d`, `--expires <RFC3339>`).
- Usage and per-peer limits are metered on the session DID. An unverified
  sender is metered apart, under `unverified:<node>`, so a claimed node id
  never spends another peer's quota.

A session is bound to one room, both node ids and one purpose, so it cannot be
replayed into another room or for another service.

**Impersonation inside a room.** A session closes the gap where another member
of the same room could pose as an allowed peer by stating its node id: the
services above now act on the DID the session authenticated. The signed DID
hello (`net::peer_auth`) is now only presence, display and addressing.

Two levels of strictness apply to a message that arrives outside a session:

- **Tunnel and stdio require a session, always.** A connect, data, close,
  forward proposal or stdio open that does not arrive in the peer's session is
  dropped before any policy, allow rule, trust decision or human approval
  prompt — in open mode too. A peer too old to run sessions cannot use the
  tunnel at all; there is no plaintext fallback and no setting to re-enable
  one. This is the invariant the impersonation fix rests on: a stated node id
  can no longer reach a forward.
- **AI, escrow and capability still serve open mode in plaintext.** There a
  message without a session is accepted but treated as *unverified*
  (`unverified:<node>`): it never matches an allow rule, capability or
  per-peer limit, and once a peer has shown it uses sessions for that service,
  its later plaintext for it is dropped as a downgrade.

**Browsers (until the browser side ships sessions).** A web peer does not open
sessions yet. For AI, escrow and capability it still works in open mode,
metered as `unverified:<node>`; in allowlist mode, or against an allow rule,
capability or per-peer limit, it is refused, because it cannot present an
authenticated DID. It cannot use the tunnel or stdio at all until it ships
sessions. For rooms that must serve such peers over AI/escrow, keep the
service open, use a room name that is hard to guess, and keep authentication
on anything you forward (SSH keys, passwords).

## Stage 1 — access control

```
mistl authz mode ai allowlist          # only allowed peers may run inference
mistl authz allow add ai did:key:z6Mk... --ttl 7d
mistl authz deny add escrow 0123456789abcdef
mistl authz limits escrow --max-stored 2GiB             # per-node storage cap
mistl authz limits escrow --subject did:key:z6Mk... --max-stored 10GiB
```

- **AI provider**: every request type (chat, TTS, STT, OpenAI passthrough)
  is checked before the existing per-peer concurrency limiter. A refused
  request gets an error reply whose `code` is `forbidden` or
  `usage_limit_exceeded`; direct hello replies are not sent to peers that are
  not allowed.
- **Escrow**: client `escrow_get` (read) and `escrow_put` / `escrow_delete`
  (write) are checked; `escrow_hello` stays open. Traffic between storage
  providers (mesh replication, Raft clusters) is not affected. The
  per-node cap counts the bytes that a node uploaded directly; replicas
  pulled from other providers, and records stored before this feature, count
  only toward the global `escrow.max_total_bytes`. Over-cap uploads are
  refused with the existing `quota` code.

## Stage 2 — API tokens and usage limits

The local OpenAI-compatible API (`ai.api_listen`) accepts `mst_...` bearer
tokens:

```
mistl authz token create laptop --model chat-model-mini --max-requests 500 --period day --ttl 30d
mistl authz api require-token on       # refuse requests without a live token
mistl authz token revoke <id>
```

- The secret is printed once and only its SHA-256 hash is stored.
- `require_token` is off by default. When it is off, requests without a
  token, or with a non-`mst_` key such as `sk-dummy`, keep working, but an
  unknown, revoked or expired `mst_` token is refused. Turn it on whenever
  `ai.api_listen` is reachable from other machines; the daemon logs a
  warning if it is not.
- A token can restrict models (`GET /v1/models` is filtered, other models
  get `403 model_not_allowed`) and usage (`429 usage_limit_exceeded`).
  A missing or invalid token gets `401`.

Cumulative usage limits (`--period day|month|total`, `--max-requests`,
`--max-output-chars`) apply per peer node for P2P inference and per
token for the API. They are separate from the concurrency limits, which are
unchanged. Periods use UTC. `mistl authz usage` shows the meters. To bound
memory, at most 4096 accounts are tracked; any account beyond that shares
the overflow meter `*`, which is checked against the default limits.

For billing or membership backends, see the [Service API](service-api.md) for scoped HTTP access, grants, consumer credentials, and usage events.

## Stage 3 — delegation with signed capabilities

A capability is a signed JSON grant from an issuer DID to a holder DID
(`aud`):

```json
{"t":"mistl-cap-v1","id":"<32 hex>","fromId":"did:key:<issuer>","aud":"did:key:<holder>",
 "svc":"ai","act":["infer"],"res":"*","nbf":1700000000000,"exp":1700604800000,
 "lim":{"period":"day","max_requests":100},"to":["did:key:<provider>"],"signature":"..."}
```

```
# Alice (the AI provider) lets Bob use her AI for 7 days, at most 100 requests a day
mistl authz cap issue did:key:<bob> ai --ttl 7d --max-requests 100 --deliver
# Alice lets Bob read one escrow slot she wrote
mistl authz cap issue did:key:<bob> escrow --action read --resource <room>/<slot> --deliver
# Bob passes a narrower part of his capability on to Carol
mistl authz cap issue did:key:<carol> ai --ttl 1d --parent <held id>
mistl authz cap revoke <id>
```

- The holder's node presents its capabilities to the providers they name
  (`to`, or else the root issuer) with `mistl-cap-present-v1`. The
  provider accepts a capability only if `aud` is the presenting peer's
  verified DID.
- Its root issuer must be trusted by the provider. A trusted root is one of:
  - the provider's own DID;
  - a DID in the service's issuer list (`mistl authz issuer add ai <did>`);
  - for an exact escrow slot, the DID that signed the slot's current head.
- Each link of a delegation chain (at most 3 links) must narrow the one
  before it: the same service, a subset of its actions and resources, an
  expiry no later than the parent's, and limits no looser than the parent's.
- The access order is: deny, then allow rule, then a valid capability, then
  open mode. A capability's `lim` is metered on its own account in addition
  to the node's limits.
- **Revocation**. `mistl authz cap revoke <id>` on the issuing node
  broadcasts a signed `mistl-cap-revoke-v1` right away and again every 5
  minutes until the capability expires. Providers accept a revocation only
  from a trusted issuer or from an issuer in a chain they hold.
  `--local` revokes a capability on this provider only, effective
  immediately and independent of the issuer.
- An issuer may push (`--deliver`) at most 16 capabilities to a holder,
  and only from its own node.

## Not covered (stage 4)

Usage meters and policies are per node. Limits are not aggregated across
several providers, and grants and revocations are not synchronised by
consensus. Revocation reaches offline providers only through the issuer's
periodic re-broadcast, or through `--local` on that provider.
