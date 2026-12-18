# Cross-version compatibility

Generated 2026-12-18T02:26:49.775Z

| Check | v0.3.0 | v0.4.0-beta.1 |
| --- | --- | --- |
| cli / old client → new daemon / daemon lifecycle | fail | fail |
| cli / new client → old daemon / status | pass | pass |
| cli / new client → old daemon / daemon status | pass | pass |
| cli / new client → old daemon / build-info | pass | pass |
| cli / new client → old daemon / key did | pass | pass |
| cli / new client → old daemon / key list | pass | pass |
| cli / new client → old daemon / profile show | pass | pass |
| cli / new client → old daemon / config show | pass | pass |
| cli / new client → old daemon / store ls --json | pass | pass |
| cli / new client → old daemon / sched ls | pass | pass |
| cli / new client → old daemon / authz token list --json | pass | pass |
| cli / new client → old daemon / vm ls --json | pass | pass |
| cli / new client → old daemon / tunnel ls | pass | pass |
| cli / new client → old daemon / update status | pass | pass |
| cli / new client → old daemon / nostr status --json | pass | pass |
| cli / new client → old daemon / web ls --json | pass | pass |
| cli / new client → old daemon / config get stream.frame_rate | n/a | n/a |
| cli / new client → old daemon / config get stream.max_width | n/a | n/a |
| cli / new client → old daemon / config get scheduler.enabled | n/a | n/a |
| cli / new client → old daemon / config set stream.frame_rate 25 | pass | pass |
| cli / new client → old daemon / profile set display_name Compat E2E | pass | pass |
| cli / new client → old daemon / store put FILE --json | pass | pass |
| cli / new client → old daemon / store get CID --output FILE --json | pass | pass |
| cli / new client → old daemon / daemon lifecycle | pass | pass |
| http / old / daemon lifecycle and HTTP setup | pass | pass |
| http / new / daemon lifecycle and HTTP setup | fail | fail |
| mcp / old client → new daemon / initialize and tools/list | fail | fail |
| mcp / new client → old daemon / initialize and tools/list | pass | pass |
| upgrade / seed disabled scheduler job | n/a | n/a |
| upgrade / old state and file hashes | pass | pass |
| upgrade / reopen old state with new daemon | fail | fail |
| upgrade / migration file diff | pass | pass |
| downgrade / reopen new state with old daemon | skipped | skipped |
| backup / old → new / encrypted envelope and DID | fail | fail |
| backup / new → old / encrypted envelope and DID | fail | fail |
| p2p / DM exchange | skipped | skipped |

## Failures

- v0.3.0 / cli / old client → new daemon / daemon lifecycle (fail) — Instance marker
- v0.3.0 / http / new / daemon lifecycle and HTTP setup (fail) — Instance marker
- v0.3.0 / mcp / old client → new daemon / initialize and tools/list (fail) — Instance marker
- v0.3.0 / upgrade / reopen old state with new daemon (fail) — daemon start — error: daemon (pid 332) did not become ready within 5s; check $ROOT/work/v0-3-0-migration/state/stable/v0-3-0-migration/data/daemon.log
- v0.3.0 / backup / old → new / encrypted envelope and DID (fail) — Instance marker
- v0.3.0 / backup / new → old / encrypted envelope and DID (fail) — Instance marker
- v0.4.0-beta.1 / cli / old client → new daemon / daemon lifecycle (fail) — Instance marker
- v0.4.0-beta.1 / http / new / daemon lifecycle and HTTP setup (fail) — Instance marker
- v0.4.0-beta.1 / mcp / old client → new daemon / initialize and tools/list (fail) — Instance marker
- v0.4.0-beta.1 / upgrade / reopen old state with new daemon (fail) — daemon start — error: daemon (pid 768) did not become ready within 5s; check $ROOT/work/v0-4-0-beta-1-migration/state/stable/v0-4-0-beta-1-migration/data/daemon.log
- v0.4.0-beta.1 / backup / old → new / encrypted envelope and DID (fail) — Instance marker
- v0.4.0-beta.1 / backup / new → old / encrypted envelope and DID (fail) — Instance marker
