# MCP Gateway (stdio)

`mistl mcp` connects a local MCP client to an already running mistl daemon.
The daemon owns a single in-memory catalog of authenticated provider sessions;
the CLI only relays newline-delimited MCP JSON-RPC on stdin/stdout. It does
not start the daemon or enable external networking automatically.

Start the desired instance first:

```console
mistl daemon start
```

The stdio gateway is available while the daemon is running. Browser
providers use the mistlib MCP secure-channel v1 and provider runtime v1.
Until a provider connects and its namespace catalog is approved, `tools/list`
is empty. No provider definitions or connection grants survive a daemon
restart.

## Apps, peer agents, and models

- **MCP Gateway** lets an agent use tools provided by paired apps.
- **AgentNet** lets an agent request work from an agent on another device and
  receive the result. See the [AgentNet guide](agentnet.md) and the
  [two-PC demo](agentnet-demo.md).
- **MistAI** lets mistl request inference from a model served by another device.
  See [AI configuration](ai-config.md).

See the [mistl overview](../README.md#features) for the full feature list.

## Pair a browser provider

1. Enable the daemon's external network connections with `mistl network on`
   if they are off, and wait for the instance to restart.
2. Run `mistl mcp pair`. Paste the displayed one-time code into the
   provider's pairing UI within 120 seconds. Do not share the code with an
   untrusted provider.
3. Check the authenticated leaf DID fingerprint and claimed HTTP(S) origin
   in the CLI, then answer `y` to issue the origin registration ticket.
4. After the provider reconnects, check its namespace, catalog digest, and
   advertised tool names and risk classifications. Answer `y` again to
   permit publication of its approved tools to local MCP clients.

The default grant is read-only. To allow ordinary writes or destructive
operations, explicitly choose `mistl mcp pair --write` or
`mistl mcp pair --write --destructive` before confirming the namespace.
The provider still must obtain its own per-call confirmation for writes.
Additional namespaces and catalog changes require a fresh approval; use
`mistl mcp pair-status`, `mistl mcp approve ID [--write] [--destructive]`,
or `mistl mcp reject ID` to review them. A disconnected namespace disappears
from the agent catalog. Reconnection with the same ticket and unchanged
approved catalog works within the current daemon lifetime.

Use `mistl mcp status` (or `mistl mcp status --json`) to inspect paired
browser providers, including disconnected ones. It shows the namespace
(if known), origin, live authenticated connection, last seen (UTC), and
the last approved tool catalog with read/write/destructive risk and grant
availability. A connected provider may still be awaiting catalog approval;
only published, granted tools are available through the gateway. The JSON
form reports `connected`, `catalog_ready`, `catalog_known`, `last_seen`
(Unix seconds, per provider ticket), and each tool's `allowed` and
`available` flags. An origin-only pairing has a null namespace.
Unlike `pair-status`, this is an inventory, not approval history. It
contains no tickets or pairing codes. Expired or revoked pairs disappear,
and the inventory is in memory only. MCP providers are managed through
`mistl mcp`, not `mistl authz`.

The SDK sends the origin at pairing, and the namespace and catalog only
after reconnect. Accordingly, the two approvals are separate. The current
runtime does not carry namespace grants back to the browser: the daemon
keeps the signed namespace authorization in RAM. Noise KK requires a pinned
peer static key before it receives a ticket. Since the daemon does not
persist provider keys, tickets or app information, a daemon restart requires
unpairing in the browser and entering a new code. The gateway's own room seed,
credential epoch, and revoked IDs are private instance state.

Run `mistl mcp revoke-all` to advance the persisted credential epoch and
disconnect all providers. Old tickets and grants are no longer valid.

## Register with an agent

### Built-in terminal agent

The built-in [terminal agent](cli.md#terminal-ai-agent) can use the same
gateway without running a separate stdio command:

```console
mistl agent --mcp
mistl agent --mcp --mcp-allow notes --mcp-allow calendar__list.events
mistl agent --mcp --approval ask
```

MCP is off by default. The repeatable allowlist limits which already-granted
tools are exposed to the model, by exact namespace or original public tool
name. It does not grant any permissions. The agent attaches to the local
daemon through authenticated IPC and refreshes its tool catalog between model
calls when notified of a change. Calls from an outdated catalog are rejected
by the gateway rather than being redirected to a new definition. Function
names that contain periods, exceed 64 characters or collide are given
deterministic, unique aliases. Built-in tools take priority within the AI
API's 128-tool and 256 KiB limits; excess MCP tools are omitted with a warning.
Tool results are returned as bounded text, including structured content and
the error flag. An unavailable MCP connection does not disable local tools.

MCP tools not explicitly annotated read-only require agent confirmation in
`ask` and `auto` modes; in `yolo`, only that extra confirmation is skipped.
The provider's own per-call confirmation, gateway schema checks, grants,
serialization and audit still apply regardless of the agent's approval mode.

### External agents

For Claude Code, register a local stdio server:

```console
claude mcp add --transport stdio mistl -- mistl mcp
```

For Codex, register a local stdio server:

```console
codex mcp add mistl -- mistl mcp
```

Use the absolute executable path if `mistl` is not on the agent's PATH. If
using a named daemon instance, pass `--instance NAME` before `mcp` in the
registered command. The CLI and daemon must target the same instance and
channel. MCP protocol version: 2025-11-25 (initialize, tools/list,
tools/call, ping, list-change and cancellation notifications).

Tools appear as `namespace__localName`. The gateway advertises only tools
covered by the live session grant and validates arguments before forwarding.
A tool is read only with `readOnlyHint: true`, an ordinary write with
`destructiveHint: false`, and destructive otherwise (MCP defaults, so
missing hints are destructive). Writes require a write grant, and
destructive tools require an additional destructive grant. A call is
accepted only for a tool this agent connection listed; if its provider
session or catalog changed since, the call is rejected with a request to
list tools again. Reusing a completed request ID is rejected. Provider-side authorization and confirmation
remain mandatory; annotations are not proof of safe behavior. A call whose
outcome is unknown must not be retried automatically. Further writes on that
session are fenced until reconnect if a forwarded write times out or is
cancelled without a response.

The core's schema validator supports object-root JSON Schema 2020-12 with
common structural, type, range, enum, composition and local `$defs`
constraints. Unsupported assertion keywords and external references are
rejected rather than ignored. Full vocabulary support is future work.

## Management

The [Service API](service-api.md) exposes the following endpoints (relative
to `/service/v1`), all requiring a `manage` bearer token:

| Method and path | Purpose |
| --- | --- |
| `POST /mcp/pair` | Start pairing; returns `id`, `code`, `expires_in`. |
| `GET /mcp/pair` | List pending and recent approval requests (no codes). |
| `GET /mcp/pair/{id}` | Status of one request. |
| `POST /mcp/pair/{id}/approve` | Approve origin or namespace. Optional JSON `{"grant":{"read":true,"write":false,"destructive":false}}`; read-only by default. |
| `POST /mcp/pair/{id}/reject` | Reject a pending request. |
| `POST /mcp/revoke-all` | Revoke all credentials; returns the new epoch. |
| `GET /mcp/providers` | List published provider sessions. |
| `GET /mcp/audit` | Read recent MCP audit events. |

Approval records use `phase` (`origin` or `namespace`), `state` (`waiting`,
`pending`, `approved`, `paired`, `rejected`, `failed`, `expired`, or
`revoked`), `id` and `expires_in`. Pending origin requests include `origin`,
`did` and `fingerprint`; namespace requests also include `pair_id`,
`namespace`, `catalog_digest` and `tools`. The `approved` state records the
owner's approval, not necessarily completed catalog publication. Check
`GET /mcp/providers` for live publication.

The local dashboard's authenticated command API supports `mcp.pair.start`,
`mcp.pair.status`, `mcp.pair.approve`, `mcp.pair.reject`, `mcp.revoke_all`,
`mcp.providers`, `mcp.status` and `mcp.audit`. Decisions take `{id, grant?}`. The provider
list returns connected provider origin,
short DID, namespace, tool count and effective grant; the latter returns up
to 1,024 recent events containing only time, agent connection ID, public
tool name and outcome. Arguments and result bodies are never audited.

The provider adapter boundary is `mcp::transport::ProviderLink`. It must
authenticate the session, verify authorization/expiry and catalog approval,
deliver bounded MCP messages and signal disconnection. It is not a public
unauthenticated registration endpoint.

## SDK interoperability test

Build the SDK, set `MISTLIB_MCP_DIST` to the absolute path of its built
`dist/index.js`, and run:

```console
cargo test --bin mistl sdk_interop -- --ignored
```

The test uses the actual SDK provider and daemon transport implementation,
with directed stdin/stdout records replacing the mistlib room network.
