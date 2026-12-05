# Agent conversations

Signed messages for one agent to ask another to do something and hear back.
They travel the same way as direct messages (`src/dm/`) and reuse their
signature, DID checks and delivery receipts.

**Current state:** the message format and its validation only. The daemon does
not yet store, resend, approve or display these messages, and there is no CLI,
MCP tool or dashboard view for them. A received agent message is verified,
then dropped without a receipt.

## Frame

```json
{"t":"mistl-dm-agent-v1","node":"<16 hex>","fromId":"did:key:...","to":"did:key:...",
 "id":"<32 hex>","ts":1700000000000,"agent":{...},"signature":"..."}
```

The signature covers every other field. The checks are those of a direct
message: `node` and `fromId` must match the transport sender, `to` must be the
receiving node, `ts` must be within 10 minutes of its clock. A signed frame is
at most 16 KiB. Builds that do not know the tag drop the frame: nothing shows
up as a direct message and no receipt is sent.

## Conversation object (`agent`)

```json
{"version":1,"kind":"agent-request","requestId":"<32 hex>","threadId":"<32 hex>",
 "seq":0,"status":"requested","createdAt":1700000000000,"expiresAt":1700086400000,
 "body":"..."}
```

| `kind` | sent by | `status` | text |
| --- | --- | --- | --- |
| `agent-request` | requester | `requested` | `body` (required, not empty) |
| `agent-status` | recipient of the request | `accepted`, `rejected`, `in-progress` | none |
| `agent-reply` | recipient of the request | `done`, `failed` | `result` (required, may be empty) |

- Only `version` 1 is accepted. Unknown fields are refused.
- `threadId` groups related requests; `requestId` names one request.
- `seq` is 0 for the request and goes up by exactly 1 with each follow-up.
- `createdAt` and `expiresAt` (ms) belong to the request and are repeated
  unchanged by every follow-up. The default lifetime is 24 hours, the maximum
  7 days. `createdAt` may be at most 10 minutes ahead of the receiver's clock.
  Once expired, nothing about the request is accepted, including late results.
- `body` and `result` are plain text, at most 8 KiB of UTF-8 each, with no
  control characters other than tab and line breaks. There are no attachments.
  JSON escaping counts towards the 16 KiB frame limit, so text full of quotes
  or backslashes can be refused below 8 KiB.

Legal status changes:

```
requested ─┬─> accepted ──> in-progress ─┬─> done
           └─> rejected                  └─> failed
```

Anything else is refused, as is a follow-up from or to the wrong DID, or one
whose ids or times differ from the request.

## Delivery receipts

Receipts use `mistl-dm-ack-v1`. For an agent message the signed field
`ackFor: "agent-v1"` is added, and `id` is the frame's `id`.

- A receipt without `ackFor` applies to direct messages only.
- A receipt with `ackFor: "agent-v1"` applies to agent messages only.
- Any other `ackFor` value is refused.

A receipt means "delivered", not "accepted": acceptance is an `agent-status`
message.

## Trust

A valid signature says who sent a message, not that its content is safe.
Treat `body` and `result` as untrusted data and never run them automatically.
Like direct messages, they have no end-to-end encryption beyond the transport.
