# Identity

## Where the identity is stored

Everything lives in `identity/` under the data directory:

| Path | Contents |
| --- | --- |
| `identity.json` | Private key and its metadata. This is the authoritative copy. |
| `key.pkcs8.b64`, `meta.json` | The same identity in the layout of earlier releases, kept so that they can still read it. |
| `backup/<UTC timestamp>/` | The identity that `key import` replaced. |
| `preserved/<hash>/` | Copies of damaged or differing files, saved before mistl overwrote them. |

These files contain private keys. Protect copies of them accordingly.

### Saving

1. When `key import` replaces an identity, the old key and metadata are
   flushed together in a temporary backup directory. The completed backup is
   published before the new identity is committed.
2. `identity.json` is written to a temporary file, flushed, and renamed into
   place. This single rename commits the key and metadata together. On Unix,
   the containing directory is flushed after the rename.
3. `key.pkcs8.b64` and `meta.json` are then updated. If this is interrupted, the
   next load rewrites them from `identity.json`.

If an import reports that it could not confirm the save, check the stored DID
with `mistl key list` before retrying. A failure flushing the directory can
occur after the new record has been renamed into place.

### Loading and recovery

A key is used only with metadata that names the DID derived from it. mistl takes
the first of these that exists:

1. `identity.json`
2. a matching `key.pkcs8.b64` and `meta.json` (this also migrates an
   installation made by an earlier release)
3. the backup of the DID named in `meta.json`, which undoes a replacement that
   stopped halfway
4. a readable key in `key.pkcs8.b64`, then in `identity.json`, with its metadata
   rebuilt. If the creation time is lost, the current time is recorded and marked
   `created_at_estimated`.
5. the newest matching backup pair, or the newest backup with a readable key

Recovery is logged as a warning. A new identity is generated only when no
identity files or published backup files exist. If none holds a usable key,
mistl copies any damaged current files to `preserved/`, leaves the originals
in place, and reports an error. Restore a good copy of the files, or move the
whole `identity/` directory elsewhere to start over.

Deleting only some of these files does not reset the identity, because mistl
recovers it from the others.

### Going back to an earlier release

Releases that predate `identity.json` read `key.pkcs8.b64` and `meta.json`, so
they see the same identity. They do not update `identity.json`. If you import a
different identity while running one of them, delete `identity/identity.json`
before upgrading again. Otherwise the identity in `identity.json` wins, and the
imported key is only saved under `preserved/`.

## Profile document (ecosystem interop)

The user profile is a small JSON document, persisted at
`data\identity\profile.json` and returned (merged with the identity's `did`) by
`profile.show`. It is designed to be read as-is by sibling apps (tc-chat,
tc-storage) that share the same `did:key` identities and CID-addressed content
store:

```json
{
  "did": "did:key:z6Mk…",
  "display_name": "Ada",
  "bio": "Loves math",
  "avatar_cid": "baf…",
  "updated_at": "2026-07-06T12:34:56+00:00"
}
```

- `did` — the owner's `did:key` (Ed25519), the stable key other apps index by.
  mistl rejects a `did:key` whose public key is a small-order point or a
  non-canonical encoding, as mistsign and mistai do. Generated keys are never
  affected.
- `display_name`, `bio` — optional free-text fields.
- `avatar_cid` — optional. The **root CID of the profile image in the shared
  content store** (the same store as `store put` / `POST /api/store/upload`,
  CIDv1 / sha2-256 / dag-cbor `FileManifest`). The image itself is *not* inlined;
  any peer holding the block (or able to resolve it over the store) fetches the
  bytes by this CID — e.g. `GET /api/store/download?cid=<avatar_cid>` locally.
- `updated_at` — RFC 3339 timestamp of the last change, stamped on every
  `profile.set`, so a peer that has seen several copies can pick the freshest.
- Any additional string fields set via `profile.set` are preserved verbatim
  (they round-trip through the top level of the document).

Read/write it over the dashboard bridge or IPC:

- `profile.show` `{}` → the document above.
- `profile.set` `{field, value}` → sets one field (`display_name`, `bio`,
  `avatar_cid`, or a custom name); an empty `value` clears it.

The dashboard's **Profile** panel sets the avatar end-to-end: it downscales the
chosen image to 256 px client-side, uploads it to the content store
(`POST /api/store/upload`), and points `avatar_cid` at the returned CID.

## DID delegation (root/leaf)

A browser app's `did:key` is scoped to its own origin, so the same person looks
like a different identity in every browser/tab/dev-port. mistl can hold a
permanent **root** identity and sign short-lived delegations to an app's
existing per-origin **leaf** key, so peers that understand the chain treat
`leaf` messages as belonging to `root`. Chain depth is fixed at 1 (root → leaf,
no sub-delegation) and P2P messages have no revocation list — delegations are
short-lived (`exp`, recommended 60 days) and reissued rather than revoked.
Delegations to a mistsign key are the exception: verifiers of file signatures
accept mistsign revocation documents (see
[Revoking a mistsign key](#revoking-a-mistsign-key)). Full spec:
`protocol/docs/data-contracts/docs/did-delegation.md` (shared byte-for-byte
with the TypeScript implementation in mistai).

Two issuance paths:

- **Pairing** (`mistl key pair`, recommended): joins a short-lived,
  code-derived mistlib room and prints a `XXXX-XXXX-XXXX-XXXX` code. Enter
  that code in the browser app's "pair with mistl" flow; once it claims the
  code (MAC-authenticated so only someone who read/typed the code can), mistl
  signs and broadcasts a delegation, then leaves the room (one-shot — the code
  can't be reused). `--ttl` sets the issued delegation's lifetime (default
  60d), `--timeout` how long to wait for a claim (default 5m).
- **Manual transfer** (`mistl key delegate --leaf <did:key> [--ttl 60d]`):
  prints the signed `DelegationV1` JSON directly, to copy/paste (or QR) into
  an app that supports importing one.

`mistl key delegations` lists every delegation this identity has issued as
root, including expired ones.

IPC/dashboard bridge:

- `key.delegate` `{leaf, ttl?}` → `DelegationV1` JSON
- `key.delegations` `{}` → `[DelegationV1 & {expired: bool, revoked_at?: string}, ...]`
- `key.revoke` `{leaf, at?, reason?, from?: [document, ...]}` → the signed
  `tc-sign:revocation` document (see [Revoking a mistsign key](#revoking-a-mistsign-key))
- `key.pair.start` `{ttl?, timeout?}` → `{code, formatted_code, room, expires_at}`
- `key.pair.status` `{}` → `{status, code?, leaf?, app?, delegation?, expires_at?}`
- `key.pair.cancel` `{}` → `{cancelled: bool}`

### Signing files (mistsign)

File signatures are made by **mistsign**, a separate CLI (formerly tc-sign;
its repository and Go module keep the old path,
[tik-choco/tc-sign](https://github.com/tik-choco/tc-sign)). mistl does
not sign files itself: `mistl sign` and `mistl verify` run `mistsign sign` and
`mistsign verify` with the same arguments. mistsign keeps its own key, and this
identity delegates to it with the root → leaf delegation above, so its
signatures verify as this DID. The format is the detached `.tcsig` v1
(`type: "tc-sign:signature"`), unchanged by the rename: tc-sign, mistsign and the
[mistsign](https://github.com/tik-choco-lab/mistsign) library for web apps
verify each other's signatures. The library (TypeScript, npm
`@tik-choco/mistsign`) is a separate implementation with the same name; mistl
runs only the CLI.

`mistl sign`, `mistl verify`, `mistl key link-mistsign` and `mistl key revoke`
were added after v0.4.0-beta.1. With v0.4.0-beta.1, link by hand (the last
line of this section) and run `mistsign` directly.

Install (Go 1.26 or later, [go.dev/dl](https://go.dev/dl/)), then put
`$(go env GOPATH)/bin` on PATH:

```sh
go install github.com/tik-choco/tc-sign/cmd/mistsign@latest
```

mistl looks for `mistsign`, then the old name `tc-sign`, on PATH;
`MISTL_MISTSIGN=/path/to/mistsign` overrides the lookup. Without it,
`mistl sign` / `mistl verify` print these install steps and exit 1.

Set up once, then sign and verify:

```sh
mistsign key generate                  # mistsign's own key (keychain or password)
mistl key link-mistsign                # this identity delegates to it (default 60d)
mistl sign ./report.pdf                # report.pdf.tcsig; never overwrites
mistl sign --comment "v2 final" -o out.tcsig ./report.pdf
mistl verify --expect <did from mistl key did> ./report.pdf   # 0 valid, 2 invalid, 1 error
mistsign inspect ./report.pdf.tcsig    # show the signature without the file
```

`mistl key link-mistsign` reads `mistsign key did`, issues a delegation to that
key (it appears in `mistl key delegations`) and installs it with `mistsign key
link -`. `--ttl` sets its lifetime and `--keystore` selects another mistsign key
store. Re-run it before the delegation expires; signatures made after that
point carry the new one. Before signing, `mistl sign` checks the mistsign key:
it prints a hint when the key has no delegation yet, and a warning when the
key's delegation comes from another DID than this machine's mistl identity
(for example after `mistl key import`, or a key linked on another machine),
because those signatures would verify as that other DID. mistsign itself
refuses an expired delegation and warns 7 days before. Signing and verifying
work with external connections OFF. Only `key link-mistsign` needs the mistl
daemon.

When verifying, `--expect <DID>` (or mistsign's `--signers` list) is what
confirms who signed: without it, `mistl verify` only checks that the
signature is intact and reports the signer it names.

Everything else, such as RFC 3161 timestamps, applying revocation documents,
allowed-signer lists, and signature requests and agreements
(`mistsign request` / `accept`), is mistsign's. See `mistsign help` and its
README. Delegating by hand is the same as
`mistl key delegate --leaf "$(mistsign key did)" | mistsign key link -`.

#### Revoking a mistsign key

If a linked mistsign key may have leaked, revoke this identity's delegations
to it with `mistl key revoke`. It writes a mistsign revocation document
(`tc-sign:revocation` v1, the mistsign CLI's `docs/DESIGN.md` §7.2) signed by
the daemon, so the root key never leaves mistl. The mistsign CLI, the
mistsign library and the verification page read it as is.

```sh
mistl key revoke --leaf "$(mistsign key did)" --reason "key leak" -o revocations.json
mistl verify --expect <your mistl DID> --revocations revocations.json ./report.pdf
mistl key delegations                  # STATUS shows "revoked from <time>"
```

- `--at <RFC 3339>` sets when to stop trusting the key (default now). It may
  be in the past, back to when the key may have leaked. Signatures from that
  key made from then on are invalid, and so are older ones unless a verified
  RFC 3161 timestamp proves their time. The time is the root's own claim.
- Documents are cumulative: each one carries every leaf this identity revoked
  before (a leaf keeps its earlier time), and the daemon keeps the latest one
  to build on. Give verifiers only the newest document; an older one never
  un-revokes anything. `--from FILE` (repeatable) carries over documents
  issued on another machine with the same identity.
- There is no central list or P2P distribution: put the newest document
  where you hand out your signatures. Verifiers choose which documents to
  apply and cannot detect revocations they do not have.
- Then create a new mistsign key (`mistsign key generate --force`) and run
  `mistl key link-mistsign` again.
- Only file signatures and agreements read revocation documents. Delegations
  in P2P messages end at their expiry only, so keep their `--ttl` short.

`mistsign key revoke` signs with the mistsign key itself, for delegations
that key issued. Delegations from this mistl identity are revoked only with
`mistl key revoke`; do not export the root key (`mistl key export`) for it.

`just test-mistsign-e2e [--mistsign PATH]` runs this whole flow (link, sign,
verify, revoke, and the warning for a key linked to another DID) against an
installed mistsign with throwaway keys and isolated state, offline.
