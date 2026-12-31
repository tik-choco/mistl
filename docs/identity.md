# Identity

## Where the identity is stored

Everything lives in `identity/` under the data directory:

| Path | Contents |
| --- | --- |
| `identity.json` | Private key and its metadata. This is the authoritative copy. |
| `key.pkcs8.b64`, `meta.json` | The same identity in the layout of earlier releases, kept so that they can still read it. |
| `backup/<UTC timestamp>/` | The identity that `key import` replaced. |
| `preserved/<hash>/` | Copies of damaged or differing files, saved before mistl overwrote them. |
| `vault.json` | The [vault codes](escrow.md#one-vault-for-your-own-devices) for your devices. `vault.<hash>.json` belongs to an earlier root. |

Unless the key is protected (below), these files contain private keys and vault
codes. Protect copies of them accordingly.

### Protecting the key

**Root key protection stays manual for now.** Starting or updating mistl
does not automatically remove plaintext keys. Run `mistl key protect` to
check the current state. Only run `mistl key protect --yes` once you are
ready to remove the plain copies. The default `--method auto` chooses a key
store when you run the command.

**Before protecting the key**, use `mistl key export` if you need to recover
the same root DID. Keep the export off the machine. To move the identity,
use `mistl key import` on the new machine. A [spare key](#spare-key-and-takeover)
(`mistl key next create --out FILE`) lets you take over with a **new** DID.
Keep the spare file and the current root DID off the machine. Taking over
permanently retires the previous root and cannot unlock its key.

`mistl key protect --yes` encrypts the key and removes the plain copies,
including those in `backup/`, `preserved/`, interrupted writes and the updater's
[snapshots](updates.md#when-the-new-version-does-not-work) (a snapshot keeps an
encrypted copy, which is not restored). This excludes [MISTL OS snapshots](updates.md#rollback-with-a-protected-root-key),
which may still contain plaintext. The vault codes are encrypted with it and
become `vault.json.sealed`. The dashboard shows "Key not protected" until then.

#### When to reconsider automatic protection

Removing the plain copies affects both downgrades and recovery if the key
store becomes unavailable. Revisit automation only after testing on real
machines with each proposed key store. Verify that the same DID survives a
restart and a downgrade after unprotecting, and test recovery from a lost
key store using an export and, separately, takeover with a spare key.
Even if these checks pass, deleting plaintext still requires the user's
explicit confirmation.

#### Key stores and rollback

Key protection guards against leaked files and backups. It does not stop a malicious
program that runs as the same user, and removing a file does not erase it from
snapshots, older backups or unused disk blocks.

| `--method` | Key store |
| --- | --- |
| `auto` (default) | The first of this system that works |
| `systemd-creds` | Linux with systemd 256 or later: tied to the machine and user. The TPM is not used, so a firmware update does not lock the key |
| `secret-service` | Linux desktop keyring; needs `secret-tool` (package `libsecret-tools`) and an unlocked keyring whenever mistl starts |
| `keychain` | macOS login keychain. Other programs of the same user can read it |
| `dpapi` | Windows, tied to the Windows user. Resetting that user's password as an administrator can make it unreadable |
| `passphrase` | Never chosen automatically. Start the daemon with `MISTL_IDENTITY_PASSPHRASE_FILE=/path`, for this command and every later start; the file needs at least 8 characters |

The command is refused while an update is being installed or waits for a restart,
and, once mistl has updated itself, for the first 70 s after every start. Until
then a crash could bring back the version before the update, which may not read
a protected key.

If no key store works, nothing changes and the key stays in plain files.

- The order is: write the protected `identity.json`, read it back through the
  key store and compare, then replace each plain file. After an interruption
  the DID is the same; run the command again to finish.
- If the key store cannot return the key, mistl reports an error with the DID
  and **never creates a new key** or falls back to an older one. Fix the key
  store and restart, or run `mistl key import` with an export of the identity,
  or take over with the spare key.
- `key import` and `key succeed` keep the identity protected. Their
  `backup/<timestamp>/` then holds the protected `identity.json`; to go back,
  copy it over `identity/identity.json` while mistl is stopped.
- `mistl key unprotect --yes` needs access to the key store to write the
  plain files again. This is a separate storage decision. For
  [rollback](updates.md#rollback-with-a-protected-root-key), keep protection
  enabled and use a compatible version. While protected, `key.pkcs8.b64`
  contains a note that makes older releases stop with an error. Without that
  file, the oldest releases would create a new identity.
- While the key is protected, `state-format.json` says format 2, and
  `mistl update apply --version` refuses releases that cannot read it, including
  those without a state check. `unprotect` sets it back to 1. Replacing the
  executable by hand is not checked.

IPC: `key.protection` `{}` → `{did, protected, method, plain_files}` (also open
to a dashboard session on this machine), `key.protect` `{method?, confirm}` and
`key.unprotect` `{confirm}` (CLI only) → the same. `plain_files` are relative to the
data directory, with `/` on every platform.

#### How the protection is checked

`just ci` runs these tests, on every platform unless noted.
`just test-key-protection-e2e` adds what needs a real crash or the end of the
70 s; `--refuses PATH` checks a published release against format 2.

| Property | Tests |
| --- | --- |
| Format 2 is recorded before the key is protected, and only while it is | `the_state_format_is_raised_only_while_the_key_is_protected`, `only_a_protected_key_raises_the_format_and_newer_formats_stay` |
| A release that cannot read format 2 never replaces the executable | Unix: `a_release_without_the_state_check_is_refused_only_while_the_key_is_protected`, `a_candidate_that_cannot_read_state_leaves_the_executable_in_place` |
| No key or vault code enters a snapshot | `keys_neither_enter_a_snapshot_nor_come_back_from_an_older_one` |
| Plain copies in existing snapshots are encrypted, and nothing outside them is touched | `protecting_covers_the_copies_in_update_snapshots`, `a_failed_protection_leaves_the_copies_in_update_snapshots`, Unix: `protecting_does_not_follow_links_out_of_update_snapshots` |
| Restoring a snapshot brings back neither a key nor the wrong format | `keys_neither_enter_a_snapshot_nor_come_back_from_an_older_one`, `restore_records_the_format_of_the_key_and_not_of_the_snapshot`, `the_root_key_is_not_protected_while_an_update_is_watched` |
| Protection is refused during an update and its watch, and changes nothing | `the_root_key_is_not_protected_while_an_update_is_watched`, `the_key_is_not_protected_while_an_update_is_pending_or_watched`, Unix: `a_daemon_counts_as_watched_after_any_update_until_the_window_is_over` |
| An interruption or a lost key store never changes the DID | `an_interrupted_run_keeps_the_did_and_can_be_repeated`, `a_broken_key_store_never_changes_the_did`, `an_unusable_key_store_changes_nothing`, `a_damaged_or_missing_record_does_not_bring_back_an_older_identity` |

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

1. `identity.json`. If it is protected, or was (`key.pkcs8.b64` is the note
   described above), nothing below applies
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

## Grants (root/device)

A browser app's `did:key` is scoped to its own origin, so the same person looks
like a different identity in every browser/tab/dev-port. mistl holds a
permanent **root** identity and signs short-lived **grants** to a device key.
A grant names one use; peers accept it only for that use.

| Use | Actions | Default | Maximum |
| --- | --- | --- | --- |
| `chat` | post | 14 days | 14 days |
| `profile` | publish | 14 days | 14 days |
| `ai` | infer | 7 days | 14 days |
| `escrow` | read, write | 7 days | 14 days |
| `tunnel` | connect, stdio | 24 hours | 24 hours |
| `file-sign` | sign | 7 days | 14 days |
| `agreement` | accept | 24 hours | 24 hours |

`chat`, `profile`, `ai` and `escrow` are granted by default; the others only
when named.

**Every device needs a new grant after this update.** The old delegation
(`DelegationV1`) no longer makes a sender count as the root: a message signed
by the device stays valid under the device's own DID and is labelled
`legacy_delegation`. `mistl key delegations` lists old entries as legacy.

Two issuance paths:

- **Pairing** (`mistl key pair`): prints a one-time code for a short-lived
  mistlib room. The browser sends
  `{v:2,type:"tc-did-pair:request",leaf,nonce,app,use:[...],mac}` and receives
  `{v:2,type:"tc-did-pair:response",nonce,grants:[...],mac}`, holding one grant
  per use that was both requested and allowed. If nothing can be granted, it
  receives `{v:2,type:"tc-did-pair:error",nonce,code:"rejected",message,mac}`
  and the code stays valid. Requests with a wrong MAC or shape, and version 1
  requests, get nothing.
  `--use chat,tunnel` sets what may be granted, `--ttl` how long each grant is
  valid before it must be renewed (below), `--timeout` how long to wait
  (default 5m).
- **Manual** (`mistl key delegate --leaf <did:key> [--use chat,ai] [--ttl 7d]`):
  prints `{"grants":[...]}`. A `--ttl` over a use's maximum is an error.

**`--ttl` and the period chosen in the dashboard are the validity of one grant,
not the end of the link.** While the device keeps connecting, its grants are
renewed before they expire (except `file-sign` and `agreement`) and the link
continues. To end it, revoke the device with `mistl key revoke-device DID` or in
the dashboard's list of linked apps.

While a device is connected with an authenticated session, the daemon replaces
its grants once less than half of the lifetime is left: right after the session
is set up, then every minute (at most three attempts per device and minute). Nothing is reissued for
a device that is away: everything below counts from the last grant the device
was sent.

| After the last grant expired | What happens when the device connects |
| --- | --- |
| up to 30 days, `chat`, `profile` and `escrow` | They come back without asking, and `mistl key delegations` shows when. |
| up to 30 days, `tunnel` | Reopened after you approve it here (below). |
| `ai`, `file-sign`, `agreement` | They need a new grant. |
| more than 30 days | Everything needs a new grant. |

- Each renewal counts from the time it is issued, so the expiry moves forward.
  Without a chosen period, it lasts the default of the use. A period chosen with
  `--ttl` or in the dashboard is kept, but never exceeds that default: `ai` and
  `escrow` grants issued for more than 7 days are renewed for 7 days.
- A grant with a chosen period does not come back after it expires, whatever the
  table says for `chat`, `profile` and `escrow`. This and the previous rule also
  apply to grants recorded before mistl kept track of the choice.
- Only grants to your own devices come back, never one given to another person.
- Nothing is replaced for a revoked device or grant, for a device that is not
  in the state record, or while that record is unreadable, in conflict, or
  retired by a successor. This is checked again right before sending.
- `file-sign` and `agreement` are never renewed automatically.
- An expired grant stays invalid for everyone until its replacement arrives.

**A lost device that you do not revoke** keeps being renewed while it is
online, and can return to `chat`, `profile` and `escrow` (your synced data)
for 30 days after it expires.
Revoke it with `mistl key revoke-device DID`.

### Reopening an expired tunnel grant

On the device, run `mistl key reopen` while it is connected to the mistl that
issued the grant. There, decide with `mistl key reopen-requests`,
`reopen-approve ID` or `reopen-deny ID`, or on the dashboard of that machine.
This is separate from `mistl tunnel approve`, which allows a connection.

- The new grant has the actions, resource, verifiers and limit of the last one,
  and at most its lifetime (never over 24 hours).
- A revoked device or grant, a conflicting or succeeded state record, or more
  than 30 days since expiry rules it out, even after the request was made.
- One request per device waits for 5 minutes (32 in total). A device can make
  3 new requests an hour.
- The device must be connected when you approve.

The message is specified in the protocol repository (`docs/plans/auth/grant.md`,
section "再開の依頼"). It travels on the authenticated `capability` session, at
most 1024 bytes, with exact fields; anything else is ignored, as are devices not
in the state record. Older versions ignore it. A root that has itself joined
another mistl answers `unavailable`.

- device → root: `{"t":"mist-reopen","v":1,"type":"request","use":"tunnel"}`
- root → device: `{"t":"mist-reopen","v":1,"type":"result","use":"tunnel","state":"pending"|"denied"|"unavailable"}`

Issued grants are kept in `identity/grants.json`. How its form may change is in
[compatibility.md](compatibility.md#version-of-identitygrantsjson).

IPC/dashboard bridge:

- `key.delegate` `{leaf, uses?, ttl?}` → `{grants: [GrantV1, ...]}`
- `key.delegations` `{}` → `[{id, use, aud, exp, expired, revoked_at, restored_at}, ...]`
  plus `{legacy: true, aud, exp, expired, revoked_at}` rows
- `key.revoke` `{leaf, at?, reason?, from?: [document, ...]}` → the signed
  `tc-sign:revocation` document (see [Revoking a mistsign key](#revoking-a-mistsign-key))
- `key.pair.start` `{uses?, ttl?, timeout?}` → `{code, formatted_code, room, expires_at}`
- `key.pair.status` `{}` → `{status, code?, leaf?, app?, grants?, expires_at?}`
- `key.pair.cancel` `{}` → `{cancelled: bool}`

### Spare key and takeover

A spare root key can take over when the root key is lost or leaked. Its file is
the encrypted envelope of `key.export`; keep it away from this machine and
write down the root DID.

- `mistl key next create --out FILE` creates the key, writes the file, reads it
  back and only then commits to its DID. The secret is not kept. The commitment
  cannot be changed, and reaches devices with the next state record.
- `mistl key succeed FILE --previous DID [--at TIME]` shows a preview; `--yes`
  takes over. The previous root stops for good. The first record is saved
  before the identity is switched, so an interrupted run can be repeated.
  Restart mistl afterwards, then create a new spare key.
- `mistl key succeed-devices [--restore DID]...` lists the previous root's
  devices and issues new `chat`, `profile`, `ai` and `escrow` grants to the
  chosen ones. They are sent when the device connects. The list appears once a
  peer that holds the previous root's record has connected.

IPC: `key.next.create` `{passphrase}` → `{did, root, envelope}`;
`key.next.confirm` `{data, passphrase}`; `key.succeed`
`{data, passphrase, previous, at?, dry_run?, confirm?}`;
`key.succeed.devices` `{}`; `key.succeed.restore` `{devices}`.

### A second mistl as a device

On the root run `mistl key pair` (add `--use chat,profile,ai,escrow,tunnel` to
allow tunnels); on the other machine run `mistl key join CODE`, or use More →
Join another mistl in the dashboard. The second mistl keeps its own key and DID;
the root key is never copied. It asks for `chat`, `profile`, `ai` and `escrow`;
`tunnel` (this machine can open tunnels as you) only with `--use`. `file-sign`
and `agreement` cannot be joined.

- The request has no device-kind field, so the root lists a device whose `app`
  is `mistl` as `native`. This is self-claimed and for display only.
- While joined (`identity/root.json`), `key delegate`, `key pair`,
  `key next set`, `key link-mistsign` and `authz` device grants are refused, and
  grants are not renewed for other devices. A damaged file refuses them too.
  `key did` and `key state` show `member_of`.
- A mistl with devices of its own, or with another root, needs `--yes`. Nothing
  is revoked; those devices stay tied to this machine's DID and need pairing
  with the root.
- `mistl key leave` removes the file and the held grants of that root, and
  ignores later renewals from it. Run `mistl key revoke-device DID` on the root
  too: until then the grants it issued remain valid.
- Held grants are presented on capability sessions. mistl does not yet attach
  them to the chat or profile records it sends (the Envelope v2 `grant` field),
  so peers attribute those to the device's own DID.

IPC: `key.join.start` `{code, uses?, confirm?}`, `key.join.status`,
`key.join.cancel`, `key.leave`.

### Signing files (mistsign)

File signatures are made by **mistsign**, a separate CLI (formerly tc-sign;
its repository and Go module keep the old path,
[tik-choco/tc-sign](https://github.com/tik-choco/tc-sign)). mistl does
not sign files itself: `mistl sign` and `mistl verify` run `mistsign sign` and
`mistsign verify` with the same arguments. mistsign keeps its own key, and this
identity gives it a `file-sign` grant (see above), so its signatures verify as
this DID. This needs a mistsign that understands grants; the old delegation
form is not used any more. The format is the detached `.tcsig` v1
(`type: "tc-sign:signature"`), unchanged by the rename: tc-sign, mistsign and the
[mistsign](https://github.com/tik-choco-lab/mistsign) library for web apps
verify each other's signatures. The library (TypeScript, npm
`@tik-choco/mistsign`) is a separate implementation with the same name; mistl
runs only the CLI.

`mistl sign`, `mistl verify`, `mistl key link-mistsign` and `mistl key revoke`
were added after v0.4.0-beta.1. With v0.4.0-beta.1, link by hand (the last
line of this section) and run `mistsign` directly.

#### Which mistsign to install

`mistl key link-mistsign` needs a mistsign that reads the delegation your mistl
issues. mistsign has no numbered releases, so choose by the mistl version (Go
1.26 or later, [go.dev/dl](https://go.dev/dl/)):

| mistl | Delegation | Install |
| --- | --- | --- |
| v0.4.0-beta.4 and later | grant | `go install github.com/tik-choco/tc-sign/cmd/mistsign@489c12a126e9` |
| v0.4.0-beta.2, v0.4.0-beta.3 | old form | `go install github.com/tik-choco/tc-sign/cmd/mistsign@c7ae0b19b402` |

Then put `$(go env GOPATH)/bin` on PATH. Use these commits, not `@latest`: the
install hints in v0.4.0-beta.2 to v0.4.0-beta.4 name `@latest`, which on
2026-12-31 was `c7ae0b19b402`. With v0.4.0-beta.4, `key link-mistsign` then
fails with `委任が無効です` ("the delegation is invalid"). Signing still works,
but the signature names only the mistsign key, not your mistl identity. Later
builds name the matching commit in their own hint and in `mistl sign --help`.

Checked on 2026-12-31 on Linux x86-64: with the published v0.4.0-beta.2 to
v0.4.0-beta.4, each row linked, signed and verified, and each crossed pair
failed to link. A `develop` build after v0.4.0-beta.4 passed with
`489c12a126e9` too. Releases after v0.4.0-beta.4 do not exist yet and are
unchecked, as are Windows, macOS and Linux aarch64.

#### Set up and sign

mistl looks for `mistsign`, then the old name `tc-sign`, on PATH;
`MISTL_MISTSIGN=/path/to/mistsign` overrides the lookup. Without it,
`mistl sign` / `mistl verify` print an install hint and exit 1.

Set up once, then sign and verify:

```sh
mistsign key generate                  # mistsign's own key (keychain or password)
mistl key link-mistsign                # file-sign grant (default 7d, max 14d)
mistl sign ./report.pdf                # report.pdf.tcsig; never overwrites
mistl sign --comment "v2 final" -o out.tcsig ./report.pdf
mistl verify --expect <did from mistl key did> ./report.pdf   # 0 valid, 2 invalid, 1 error
mistsign inspect ./report.pdf.tcsig    # show the signature without the file
```

`mistl key link-mistsign` reads `mistsign key did`, issues a `file-sign` grant
to that key (it appears in `mistl key delegations`) and installs it with
`mistsign key link -`. `--agreement` also links a 24-hour `agreement` grant.
`--ttl` sets the file-sign lifetime and `--keystore` selects another mistsign
key store. Re-run it before the grant expires; signatures made after that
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
README.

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
  un-revokes anything. If the daemon cannot read the one it kept, it refuses
  to issue a new one. `--from FILE` (repeatable) carries over documents
  issued on another machine with the same identity.
- There is no central list or P2P distribution: put the newest document
  where you hand out your signatures. Verifiers choose which documents to
  apply and cannot detect revocations they do not have.
- Then create a new mistsign key (`mistsign key generate --force`) and run
  `mistl key link-mistsign` again.
- Only file signatures and agreements read revocation documents. For P2P
  messages, the command also revokes the device in the signed
  [state record](state-records.md), like `mistl key revoke-device`, and stops
  its renewals. A peer that has not received that record accepts the device's
  grants until they expire; a shorter `--ttl` only shortens that time.

`mistsign key revoke` signs with the mistsign key itself, for delegations
that key issued. Delegations from this mistl identity are revoked only with
`mistl key revoke`; do not export the root key (`mistl key export`) for it.

`just test-mistsign-e2e [--mistsign PATH]` runs this whole flow (link, sign,
verify, revoke, and the warning for a key linked to another DID) against an
installed mistsign with throwaway keys and isolated state, offline.
