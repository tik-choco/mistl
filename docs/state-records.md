# Signed state records

The daemon signs State v1 records with its current identity. A record lists
active devices, irrevocable device and Grant revocations, and an optional
commitment to a successor DID. A device entry contains its DID, kind
(`browser` or `native`), and added time. There are no device names in the
record. **Everyone who receives a record can see the device DIDs, kinds, and
count. Published lists cannot be withdrawn.** Commands that add a device
display this notice.

The first device or revocation creates sequence 1. The daemon issues at most
one record per minute, merging later changes into a durable queue. A queued
revocation takes effect locally immediately. With active devices, the daemon
refreshes the record every six hours and retries distribution every 15 minutes
if it could not send it to a peer. Peers keep the earliest observed revocation
time for each device or Grant, including when it appears in an older record.
Tunnel authorization requires a record no more than 24 hours old.

The daemon imports the leaves and earliest revocation times from an existing,
verified mistsign revocation document once per root. The import has the same
local and distribution behavior as other device revocations.

## Commands

- `mistl key state` shows the latest own record, the queued-change indicator,
  and known records, including conflicts and observed successors. Add
  `--json` for the IPC response.
- `mistl key devices` lists locally recorded devices with their kinds, added
  times, and revocation times.
- `mistl key revoke-device DID` revokes a device immediately and returns the
  updated local status.
- `mistl key next set DID` commits to an independently created successor.
  Keep its private key offline. The daemon stores the SHA-256 hash of the
  successor DID. The commitment can be set once. Before the first device or
  revocation, it is queued for the first record.

- `mistl key next create`, `mistl key succeed` and `mistl key succeed-devices`
  handle the spare key and the takeover (see
  [identity.md](identity.md#spare-key-and-takeover)).

IPC commands are local. `key.state` and `key.devices` take `{}`.
`key.next.set` and `key.revoke-device` take `{"did":"<DID>"}` and return
the same shape as `key.state`. `key.state`, `key.next.create`,
`key.next.confirm` and `key.succeed*` are also open to a dashboard session on
this machine. `own.spare` is `"missing"` or `"set"`, and `own.predecessor` is
`{"root","at"}` or `null`.

```json
{
  "own": {
    "seq": null,
    "ts": null,
    "digest": null,
    "devices": [],
    "revoked": {"devices": [], "grants": []},
    "next": null,
    "conflict": [],
    "queued": false,
    "spare": "missing",
    "predecessor": null
  },
  "others": [],
  "blocked": false,
  "warnings": ["No next root commitment is set."]
}
```

When present, each `others` entry is
`{"root":"<DID>","seq":1,"ts":1800000000000,"conflict":[],"successors":[]}`.
Successor entries are `{"did":"<DID>","at":1800000000000}`.
Conflict arrays hold the digests of the two records kept as evidence.
Device revocations have fields `did` and `at`. Grant revocations have fields
`id` and `at`. All times in JSON are Unix milliseconds.
`key.devices` returns `{"devices":[],"blocked":false,"warnings":[]}`.
Its device rows have fields `did`, `kind`, `added`, and `revoked`. The last
field is a timestamp or `null`.

## Capability-session wire

The authenticated `capability` session carries strict JSON messages. A message
with duplicate keys, unknown fields, or a size over 512 KiB is dropped. Record
and Grant entries are strings containing their respective signed JSON.

```json
{"t":"mist-auth","v":1,"type":"have","states":[{"root":"<DID>","seq":1,"digest":"<64 lowercase hex>","conflict":[]}]}
```

```json
{"t":"mist-auth","v":1,"type":"want","roots":["<DID>"]}
```

```json
{"t":"mist-auth","v":1,"type":"state","records":["<State v1 JSON>"]}
```

```json
{"t":"mist-auth","v":1,"type":"grant","grants":["<Grant v1 JSON>"]}
```

A `have` lists up to 64 records, with zero to two conflict digests per
summary. A `want` requests up to 64 roots. A `state` or `grant` contains up
to eight entries. A State record is limited to 48 KiB as received. On
establishment peers exchange summaries for their own DIDs and issuers of
grants involved in their exchange. A request about an unrelated root gets no
reply. A reply can include the latest record, both conflict records, and
retained older records carrying revocations absent from newer records.
The signature establishes a State record's authority, regardless of who
forwards it. The session DID identifies the presenter or delivery target of a
Grant and provides the key for peer rate limits.

Each root can supply one new record per minute with a burst of five. Each
peer DID can supply ten per minute. The receiver remembers records dropped
by these limits and requests them again when capacity is available.
A record can list 64 active devices, 256 revoked devices, and 128 revoked
Grants. The store keeps up to 1024 roots, including up to 256 provisional
roots from presented Grants, and 16 recent records per root plus conflict
evidence. Revocation history is limited to 1024 device and 1024 Grant entries
per root. Overflow blocks Grants from that root.

## Conflicts and succession

Conflicting signed versions are kept as evidence and shared with related
peers. An own-root conflict stops issuance. State conflict resolution through
`mistl key state --resolve` is out of scope. A successor is recognized when
its signed predecessor link matches an observed commitment. State status
marks the successor for verification through another channel. Permissions for
the old root do not transfer to it.

A peer whose session DID is a recognized successor is also sent the records of
the root it took over, so that it can list that root's devices. The successor
accepts them because its own record names that root as predecessor.

## Local file

`auth-state/records.json` lives under the daemon data directory and survives
identity changes. The daemon atomically replaces it with Unix mode `0600`.
Its top-level shape is
`{"payload":{"version":1,"signed":{"version":1,"roots":[],"checksum":"<hex>"},"local":{}},"checksum":"<hex>"}`.
The outer checksum is SHA-256 of the compact serialized payload. `signed` is
the mist-auth StateStore snapshot. `local` is keyed by root DID. Each value
holds `queued` (maps `devices`, `revoked_devices`, `revoked_grants`, and a
nullable `next`), `devices` (device history keyed by DID), and the boolean
`imported_revocations`. Signed records and queued changes are saved together.
A damaged or unreadable file stays in place and blocks Grant access. If a newer
mistl wrote it, install that version or a later one again. Otherwise restore the
newest copy of the file, then restart the daemon. An older copy brings revoked
devices back and can cause a conflict. For the same reason
[update snapshots](updates.md#device-permissions-after-a-rollback) leave this
file out.
