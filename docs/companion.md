# Companion API v1

> **Prerelease only.** `mistl companion` is not in the stable release, v0.3.0. To use it, get
> [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4). For the stable release, see
> [Try the stable release](try-stable.md).

A companion is one creature that several screens show at the same time, for example TC
Space on a PC and on a phone. This daemon keeps the only copy of it: its ID, who may
control it, a version number, its one errand and the envelope that comes back. Errands and
conversation are answered by the [OpenClaw template VM](vm.md#openclaw-template) it is tied
to. Screens can be closed at any time. The daemon and the VM carry on, and the next visit
shows the same state.

## Set up

```sh
mistl vm create --template openclaw --model MODEL --board CHANNEL
mistl companion create NAME --vm VM_ID      # prints the companion's ID
mistl companion pair ID --device desk       # prints the device's token, only once
mistl companion pair ID --device phone
mistl companion ls                          # state, devices, live or request only
mistl companion unpair ID --device phone    # its token stops working
mistl companion rm ID                       # tasks already on the Board stay there
mistl config set companion.allowed_origins '["https://app.example"]'
```

- A VM serves one companion. `CHANNEL` must never have been
  [shared](board.md#shared-channels), and cannot be shared while the companion exists.
- The API is part of the local AI API (`ai.api_listen`, by default
  `http://127.0.0.1:6478`), which a template VM starts. List the browser app's
  origin in `companion.allowed_origins`. Its pages can then call this API and nothing else.
  Origins in `ai.api_allowed_origins`, by default those of the project's public web apps,
  can call it as well, but do not add one there for a companion: that opens the AI API.
- A phone cannot reach this machine's loopback address by itself. For an Android phone on a
  USB cable, add port 6478 to the port forwarding of `chrome://inspect`, and the phone uses
  `http://localhost:6478` too. Otherwise the page needs HTTPS: let a reverse proxy on this
  machine forward only `/companion/` to the API, for example
  `tailscale serve --set-path /companion http://127.0.0.1:6478/companion`.

A device token reads and controls one companion and nothing else: no AI API, dashboard,
Board or VM command. Enter it in the app by hand. Do not put it in a URL, a room or a log.

## Requests

The base is `/companion/v1`. Each request carries `Authorization: Bearer mcd_…`. The token
says which companion and device it is. Bodies are JSON, at most 16 KiB.

| Request | Body | |
| --- | --- | --- |
| `GET /state?after=VERSION&wait=SECONDS&link=MODE` | | The state. With `after` and `wait`, waits up to 25 seconds until the version differs from `after` or the link changes. `link` is the `link.mode` you show. With it, a change between two requests is reported at once too |
| `POST /control` | `{"action":"take","force":false}` or `{"action":"release"}` | Take, renew or give up control |
| `POST /spot` | `{"version":N,"spot":"lamp"}` | Send the companion to one of its two places |
| `POST /errand` | `{"version":N,"memo":"…"}` | Prepare an errand. Nothing is sent yet |
| `POST /errand/confirm` | `{"version":N,"id":"…","digest":"…"}` | Hand over the prepared errand, after the user agreed |
| `POST /errand/cancel` | `{"version":N,"id":"…"}` | Discard an errand that is not confirmed |
| `POST /envelope/open` | `{"version":N,"id":"…"}` | Open the envelope |
| `POST /conversation` | `{"version":N,"id":"…","text":"…"}` | Say something. `id` is a new UUID for each message |

Every success returns the whole state, so there is one thing to render:

```json
{
  "api": 1,
  "version": 12,
  "companion": {"id": "5f0c…", "name": "Mochi"},
  "you": {"id": "a91e…", "name": "desk"},
  "control": {"holder": {"id": "a91e…", "name": "desk"}, "yours": true, "until_ms": 1797135030000},
  "spot": "seat",
  "link": {"mode": "live", "reason": ""},
  "errand": {
    "id": "77ab…", "state": "done", "memo": "…",
    "preview": {"channel": "companion", "body": "…", "digest": "…", "vm": "openclaw-1", "model": "…"},
    "created_ms": 1797134000000, "confirmed_ms": 1797134010000, "finished_ms": 1797134100000,
    "error": null
  },
  "envelope": {
    "id": "77ab…", "result": "…", "source": {"kind": "openclaw-vm", "vm": "openclaw-1", "model": "…"},
    "opened": false, "opened_ms": null
  },
  "conversation": [
    {"id": "…", "device": "desk", "text": "…", "state": "done", "reply": "…", "error": null, "created_ms": 1797134200000}
  ]
}
```

`control.holder`, `errand` and `envelope` can be `null`. `conversation` has the latest 50
messages, oldest first.

### Version and control

`version` goes up with every change below `companion`, except that renewing control or
letting it run out, and changes to `link`, do not count. Replace what you show unless the
version is lower than yours, which is an answer that was overtaken. An answer with the same
version can still have a new `link` or `control`.

One device controls the companion at a time. `take` gives control for 60 seconds, every
accepted change renews it, and `take` again renews it too. While another device has it,
`take` fails with `control_held`. Offer the user to move control and then send
`"force": true`. Reading needs no control.

A change is accepted only from the device in control and only with the current `version`.
It is safe to repeat a request after a lost response: confirming, opening, saying the
same `id` again, or choosing the `spot` it already has, changes nothing and returns the
state, whatever the version.

### Spot

`spot` is where the companion is or is heading: `seat`, its usual seat, or `lamp`, beside
the lamp. These are the only values, anything else is `invalid_request`, and a new
companion starts at `seat`. Only the name is shared. Where that place is in the room, the
way there and a stop on the way are up to each screen.

- The user picks a place: take control, then `POST /spot`. Move the character when the
  answer arrives, not before. If it is refused, show the returned `state`.
- A state with another `spot` arrives: walk there. On the first state after opening, put
  the character there at once.
- Never send `spot` because of a state you received, or because your own saved place
  differs. Once connected, `spot` replaces that saved place.

A daemon from before this field leaves `spot` out, and refuses `link` in `GET /state`. Keep
the place per browser then.

### Errand and envelope

| `errand.state` | |
| --- | --- |
| `draft` | Show `preview.body`, `preview.channel` and `preview.model`, and ask. Only an explicit yes may call `confirm`, with the `digest` of the preview shown |
| `waiting` | On the Board. The VM has not taken it |
| `working` | The VM has it |
| `done` | Answered. `envelope` is present |
| `failed` | `error` says why. It is not tried again |

There is one errand at a time. A new one can be prepared when there is none, when the last
one is a draft or has failed, or when its envelope has been opened. It replaces the last
one. An errand has at most one envelope, with the same ID, and the first `open` counts.

### Live or request only

`link.mode` is `live` while the VM is connected and its OpenClaw is ready. Otherwise it is
`request_only`: an errand can still be handed over and waits on the Board, but nobody is
answering, and `conversation` is refused. Show that as "request only" with `link.reason`.

Keep one `GET /state` waiting while the app is visible, with `link` set to the mode shown.
It returns within about a second when the VM stops, crashes or is ready again. A VM that
hangs without exiting is noticed after about a minute. If the request itself fails, this
daemon cannot be reached: show neither mode as current, and try again.

mistl never makes up an answer. Anything in `envelope` or `reply` came from the VM. An app
that has its own simulation for trying things out must label it and must not mix it with
this state.

### Errors

`{"error":{"code":"…","message":"…"}}`. The 409 answers also have the current `state` next
to `error`.

| Status | Code | |
| --- | --- | --- |
| 400 | `invalid_request` | Wrong body, an empty text, or more than 4000 characters |
| 401 | `unauthorized` | Unknown or removed device token |
| 404 | `not_found` | Unknown path, or the ID is not the current errand or envelope |
| 409 | `control_required`, `control_held` | Not in control, or another device is |
| 409 | `version_conflict` | Based on an older state. Show the new one and let the user decide again |
| 409 | `errand_active`, `turn_active` | The last errand or message is not finished |
| 409 | `digest_mismatch` | What was confirmed is not what would be sent |
| 409 | `channel_shared` | The Board channel has been shared, so nothing was sent |
| 503 | `request_only` | Conversation needs a live VM |

A request from an origin that is not listed gets 403 without CORS headers, which the
browser reports as a network error.

## What goes where

| | Board | VM | This daemon | App |
| --- | --- | --- | --- | --- |
| Confirmed memo and its result | yes | yes | yes | yes |
| Conversation | never | in the companion's own Gateway session | yes | yes |
| `spot` | never | never | yes | yes |
| Device tokens | never | never | hash only | its own |
| Rooms, people, coordinates, images, voice | never | never | never | keep it there |

The API has no fields for the last row and refuses unknown ones. The app must not copy such
data into a memo or message by itself.

The conversation uses the Gateway session `companion-<ID>`, which lives in the VM's state
and continues after restarts. Errands use a session of their own. The VM gets only the text
of the message. A message is given to the VM at most once. If the VM stops while answering,
the message fails and the user can send it again as a new one. The VM still has no tools:
it can only answer in text.

## Connecting an app

| This daemon | App, for example TC Space |
| --- | --- |
| Identity, control, version, `spot`, errand, envelope, conversation | Address and device token, and which of its characters stands for `companion.id` |
| Board task, Gateway session, VM | Coordinates, animation, camera, voice, the room |
| Says whether the VM is live | Shows "request only", the preview and the question before `confirm` |

The app maps the state to what it shows, for example a resident that looks busy while
`errand.state` is `waiting` or `working` and holds a letter while `envelope.opened` is
`false`. It keeps no second copy of the state, so a reload or a second screen shows the
same thing.

[`scripts/test-companion-e2e.mjs`](../scripts/test-companion-e2e.mjs) is a complete client
and checks the whole flow with a real VM (`just test-companion-e2e --base-url URL --model MODEL`).
`just test-companion-tcspace --tc-space DIR --base-url URL --model MODEL` does it through TC
Space's page in two browser profiles, and stops and crashes the VM while the pages only wait.

### Measured on 2026-12-13

On Linux **without KVM** (TCG, 2 vCPUs, an isolated daemon, `qwen2.5:1.5b`): 4.5 minutes from
`vm create` to live, about 80 seconds for an errand, under 30 seconds for two messages from
two devices, 3 minutes from a daemon restart to live. Not measured yet: KVM, a real phone.

State is stored in `companion.json` in the daemon's data directory, mode 0600 on Unix.
