# Authorization (`mistl authz`)

mistl decides locally who may use the services this node provides. Each
node keeps its own policy and usage meters. Peers exchange signed Grants and State records.

With no policy configured, every service behaves exactly as before:
**access is open by default**, and nothing becomes stricter until you
configure it.

State lives in `<data_dir>/authz/` (`policy.json`, `tokens.json`,
`usage.json`, `grants-issued.json`, `grants-held.json`, `grants-blocked.json`) and is written
with private file permissions. Manage it with `mistl authz ...` or the
dashboard's **Access** panel.

### Damaged or unreadable state

Only a file that does not exist counts as "not configured". If a file exists
but cannot be read or is not valid, the daemon still starts, logs a warning and
lists the file in `mistl authz show` and the **Access** panel:

| File | Until it is repaired |
| --- | --- |
| `policy.json` | Every peer is refused for AI and escrow, capabilities included, and the local API requires a token. Policy changes are refused. |
| `grants-blocked.json` | Grant-based access is refused until the local blocks can be read. |
| `tokens.json` | No API token is valid. |
| `usage.json` | Grant-based access that needs usage meters is refused. Other counters follow the existing recovery rules. |
| `grants-issued.json`, `grants-held.json` | Grants from the damaged file are unavailable. |

`policy.json` and `grants-blocked.json` are preserved in place while damaged. The
others are rewritten by the next change, after a copy of the damaged content has
been kept as `<file>.corrupt-<time>-<random>` in the same directory; a file that
could not be read or copied is not rewritten.

To recover, repair the file or restore it from a backup, then run
`mistl daemon restart`. Removing `policy.json` instead starts over with **open
access** and no deny rules. To start over closed, replace it with:

```json
{"ai":{"mode":"allowlist"},"escrow":{"mode":"allowlist"},"api":{"require_token":true}}
```

Restore local blocks from a backup to preserve the Grant IDs that were blocked on this node. The issuing node records signed revocations in its State record.

## Who is asking

An **authenticated peer session** proves the holder DID. The tunnel, AI, escrow and
capability purposes each use a session with the peer. A Noise XX handshake
binds both ends to their `did:key` signatures. A message that
decrypts in that session carries the peer's real DID; anything else is
*unverified* and keyed as `unverified:<node>`. See [peer sessions](peer-session.md).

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

The signed DID hello provides presence and addressing information. Tunnel and
stdio requests and all Grant exchanges require authenticated sessions. AI and
escrow can still serve plaintext requests in open mode. Those requests are
metered as unverified, and cannot use Grants or allow rules. A peer that has
advertised support for the relevant session purpose must use its session.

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

## Signed Grants and device identities

Each Grant gives one holder a scope with a single use. A `guest` Grant permits
another person to act under an approved issuer's authority. A `device` Grant
issued by a person to their device lets that device match the person's local
rules for the verified scope. Giving a device a Grant and allowing its person
are separate actions. Issuing a device Grant adds its DID and kind to the
signed State record. Peers who receive the record can see those fields.

```json
{"t":"mist-grant","v":1,"id":"0123456789abcdef0123456789abcdef","iss":"did:key:<issuer>","aud":"did:key:<holder>","rel":"guest","use":"ai","act":["infer"],"res":"*","nbf":1797984000000,"exp":1798588800000,"par":null,"lim":{"period":"day","max_requests":100},"to":["did:key:<provider>"],"sig":"<base64url-signature>"}
```

```sh
mistl authz cap issue 'did:key:<guest>' ai --max-requests 100 --deliver
mistl authz cap issue 'did:key:<guest>' escrow --action read --resource 'team%2Fvault/0123456789abcdef0123456789abcdef'
mistl authz cap issue 'did:key:<device>' tunnel --rel device --action connect --resource 'tcp/localhost/443'
mistl authz cap import grant.json
mistl authz cap verify grant.json --use tunnel --action connect --resource 'tcp/localhost/443'
mistl authz cap list
mistl authz cap revoke 0123456789abcdef0123456789abcdef
mistl authz cap revoke 0123456789abcdef0123456789abcdef --local
```

- AI requests use `*`. An escrow resource is `<room>/<slot>`, and a Grant
  can scope all slots with `<room>/*`. Write each room as one segment. Escape a
  slash as `%2F`, a percent sign as `%25`, and other bytes outside
  `A-Z a-z 0-9 . _ ~ : -` as uppercase `%XX`.
- TCP and UDP use `connect` and a resource of `tcp/<host>/<port>` or
  `udp/<host>/<port>`. The built-in stdio forward uses `stdio` and
  `stdio/stdio`. Tunnel and agreement Grants last at most 24 hours.
  AI and escrow Grants default to 7 days and last at most 14 days.
- For a guest chain, the verifier trusts its own DID or a configured issuer
  for the service. For escrow there is also an exact-slot rule when the
  Grant's authority signed the current slot head. Use `--parent <held-id>`
  to issue a narrower Grant. Chains have at most three links.
- A deny rule matching the holder or any DID in a signed presented chain
  takes precedence, including when that chain is expired, revoked, or scoped
  to another use. A person's allow rule and usage account apply when a
  Grant verifies for the actual action and resource. Authorization activity
  reports the holder DID and any resolved person DID.
- A tunnel device needs a State record that lists it, issued by its root
  within the last 24 hours. Remembered allows for a person require a fresh
  Grant check at each connection. A remembered deny for the holder or a
  chain DID takes precedence. Known root succession stops authorization
  under the retired identity. A State conflict stops tunnel authorization
  under the affected identity.
- Usage is charged to every link with `lim` under its own `(iss, id)`.
  A request that exceeds any link's budget is denied before charging any
  link. Escrow Grant byte counters account for PUT bytes against the
  Grant's period. Ordinary escrow storage limits use the retained bytes
  of the resolved account.

### Exchange, renewal, and revocation

Grants travel as JSON strings in authenticated `capability` sessions. The
envelope for a batch is
`{"t":"mist-auth","v":1,"type":"grant","grants":["<Grant JSON>"]}`.
A holder presents Grants bound to its session DID. It sends them to the
verifiers in `to` when present, to the authority for unrestricted guest Grants,
and to capability peers for unrestricted device Grants.

A delivery is accepted when the authenticated sender is the issuer and the
receiver is the audience. Each issuer can deliver up to 16 held Grants. A newer
delivery for the same issuer, relationship, use, resource, and verifier set
replaces the older Grant when its expiry is later.

An issuer's revoke command adds the ID to its signed State record. Peers
exchange State with their contacts over the capability session. An offline
peer can apply the revocation when it receives the record. `--local` blocks
the Grant ID on the current node independently of the issuer.

### Local files and IPC

`grants-issued.json` and `grants-held.json` contain arrays of canonical Grant
JSON strings. `grants-blocked.json` stores local blocks, for example
`[{"id":"0123456789abcdef0123456789abcdef","at":1797984000000}]`. The legacy
`issued.json`, `held.json`, and `revoked.json` files stay in place. Reissue
legacy capabilities as Grants to use them with this version.

The `authz.cap.*` IPC names stay available. Issue accepts
`{"aud":"did:key:<holder>","use":"ai","rel":"guest","actions":["infer"],"resource":"*","ttl_secs":604800,"limits":{"period":"day","max_requests":100},"deliver":true}`.
The service argument is also accepted as an alias of `use`. The issue reply
wraps the signed object as `{"cap":{...},"delivered":true}`. Import and verify
accept `{"cap":"<Grant JSON>"}`. Verify may also specify `use`, `action`,
and `resource`. Usage entries under `usage.json`'s `grants` object are keyed
by `<issuer DID>/<grant ID>`. Each entry stores its request and output
counters, period start, last use, Grant purpose, period, and expiry. A
nonzero PUT byte counter appears as `stored_bytes`.
