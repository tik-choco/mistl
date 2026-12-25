# AI providers and model references

## External application registrations

Other local applications use the versioned external registration API rather than
reading or changing `config.toml`. The CLI transports JSON unchanged, with the
owner supplied by `--owner` (a JSON owner, if present, must match):

```sh
mistl ai external apply --owner my-app < registration.json
mistl ai external get --owner my-app
mistl ai external get
mistl ai external remove --owner my-app
```

`apply` reads one JSON object from stdin; every command writes JSON to stdout.
Failures return a nonzero exit code and an `error: ...` line on stderr. Global
`--instance` and `--state-dir` select the same daemon instance as other commands.

```json
{
  "providers": [
    {"id":"local","label":"Local HTTP","base_url":"http://localhost:11434/v1","api_key":"","enabled":true}
  ],
  "rooms": [
    {"room":"shared-room","consume":true,"provide":true,"shared":[{"provider_id":"local","model":"example-model"}]}
  ]
}
```

IPC commands and responses:

- `ai.external.apply {owner,label?,providers,rooms}` returns
  `{owner,applied:true,warnings:[...]}`. It replaces that owner's entire registration;
  an identical payload is a no-op, including its update timestamp.
- `ai.external.remove {owner}` returns `{owner,removed:bool}`; repeated removal is safe.
- `ai.external.get {owner?}` returns `{registrations:[{owner,label,providers,rooms,
  updated_at,status:{rooms:[{room,joined,providing,peers,models}]},warnings:[...]}]}`.
  Every provider API key is masked as `"***"`, including empty keys.

Only the token-authenticated local CLI IPC caller can apply registrations.
Dashboard callers, including remote sessions, can get and remove registrations.
The dashboard shows external contributions read-only, with an owner badge and a
confirmed unregister action per owner. Registration commands also work offline;
room activity resumes when network connections are enabled.

Owners must match `[a-z0-9][a-z0-9-]{0,31}`; the display label defaults to the owner.
Each registration accepts at most 64 HTTP/HTTPS providers, 64 rooms and 512 total
shared references. Provider ids and room ids must be unique within the registration.
Room ids use 1–64 characters from `[A-Za-z0-9_-]`. Shared references must identify
providers in the same registration and have nonempty model ids. Validation failure
rejects the entire replacement, preserving the existing registration.

Registrations, including their real keys, persist atomically in the instance's
private `<data_dir>/ai-external.json`; they are never copied into `config.toml`.
At runtime, HTTP provider ids become `ext:<owner>:<id>`. Contributions to a user's
enabled Room are merged with `provide = user OR external` and an ordered union of
shared references (user references first). Owners merge with the same OR/union
rules. A missing Room becomes an enabled effective provider with id
`ext:<owner>:room:<room>`; `consume` keeps the room joined. A user-disabled Room
wins, remains unavailable, and produces a warning in apply/get.

Apply/remove reconcile room membership and advertisements live. `ai.status.rooms`
includes external rooms and an `owners` array. The local `/v1/rooms/{room}/...`
routes accept enabled rooms created solely by external registrations. Removing
one owner leaves other owners' and user contributions intact. An application that
registers again can restore its removed contribution.

## User configuration

Configure an HTTP endpoint in `ai.providers`, then select models directly with
`{ provider_id, model }`. Model names are raw upstream ids; labels identify
providers for display only. OpenAI chat passthrough preserves temperature;
the typed LLM protocol used by CLI and bot tasks retains its existing behavior.
Bot chat tasks can carry their own `reasoning_effort`.

```toml
[ai]
default_ref = { provider_id = "http", model = "example-model" }
default_reasoning_effort = "medium"
tts = { provider_id = "http", model = "speech-model", voice = "speaker", speed = 1.25, lang_voices = { en = "english-speaker" } }
stt = { provider_id = "http", model = "transcription-model" }

[[ai.providers]]
id = "http"
label = "My endpoint"
base_url = "http://localhost:8000/v1"
api_key = ""
enabled = true
models = ["example-model"]
provide = false
shared = []

[[ai.providers]]
id = "room"
label = "Team"
base_url = "mist-network://team-room"
api_key = ""
enabled = true
models = []
provide = true
shared = [{ provider_id = "http", model = "example-model" }]
```

`models` and optional RFC 3339 `models_fetched_at` are discovery caches. HTTP
providers default to enabled, with empty caches. Room providers use an empty
API key and a `mist-network://<room>` URL.

Model lists refresh automatically when AI settings, a picker or a shared-model
checklist opens. Cached entries remain visible while discovery runs. Creation,
connection edits and re-enabling also trigger discovery. Each provider has one
in-flight request; successful results throttle revalidation for ten seconds.
Disabled providers are never fetched, and failures retain the previous cache.
Cards show fetching, success with a model count, or a short error with the full
message in its tooltip. No model-list polling runs while these views are closed.
The daemon also discovers HTTP models at startup and after connection edits,
subject to the external connection switch. Accepted room hellos update the
room cache and timestamp, including shared-list changes and withdrawals.

Providing runs automatically whenever any enabled Room has `provide = true`,
including after daemon startup and live `config.set ai.providers` changes.
The Sharing tab's room chips control these flags. `mistl ai provide start`
sets `provide = true` on every enabled Room with a nonempty shared list and
prints those room ids; it preserves other rooms' flags. `mistl ai provide stop`
clears `provide` on all Rooms, including disabled ones. Both commands save the
same configuration the dashboard uses. External connections OFF pause sharing
while keeping the room flags saved. Each room advertises only its
`shared` references that resolve to enabled HTTP providers. Room models cannot
be re-shared. Duplicate raw ids select the first usable reference in that room's
shared list.

An inbound named LLM request must match that room's shared models. A nonempty
unshared name is rejected with `model_not_shared` when its shared list is
nonempty, including when its references are currently disabled or unavailable.
An empty model uses an enabled HTTP `default_ref`, otherwise the first usable
shared reference. With no shared list, requests use the configured default.

Rooms referenced by the default, a bot task, TTS/STT, or `provide = true` stay
joined. Other enabled rooms join on demand during model discovery. Disabling or
removing a room releases the AI service's room membership. Other daemon services
may still use the same room independently.

Disabling a provider preserves all model references. A task whose provider is
disabled can use the configured default at runtime if it is usable; otherwise
it errors. A missing provider, missing default or blank model does not select
some other provider or the first cached model.

The local OpenAI-compatible API uses enabled providers' raw model ids in
`GET /v1/models`. Chat requests resolve through `default_ref` and the provider
model caches; Room defaults retain network routing. Voice endpoints use `ai.tts`
and `ai.stt`; a Room voice model can use `network-auto` to defer model selection
to a remote voice provider. Speech requests carry optional `speed` and
`response_format` fields over wire v1. Speed must be a finite number from 0.25
through 4.0. Formats are `mp3`, `opus`, `aac`, `flac`, `wav` and `pcm`.
Malformed or unsupported wire hints are ignored without rejecting synthesis.
An absent speed uses `ai.tts.speed`, or the upstream default when unset.
Consumers send a format only when the caller explicitly selects one. A backend
may return a different container; consumers trust `tts_response.mime`, and
local HTTP responses use the upstream's actual Content-Type (or
`application/octet-stream` if no type is reported).
If an upstream explicitly rejects `response_format` with HTTP 400/422,
mistl retries once without that hint while preserving speed.
Speech also forwards additional JSON fields (for example `instructions`,
object-form `voice`, `stream_format` and vendor options) directly and through
updated room providers. Extra fields cannot replace the routed `model` or
`input`. Transcription forwards additional multipart text fields, preserving
their order and repeated names (for example `language`, `prompt`, `temperature`,
`response_format`, `timestamp_granularities[]`, `include[]`, `chunking_strategy`
and `stream`). The successful upstream body and Content-Type are preserved,
including JSON, verbose JSON, text, SRT and VTT. Responses are buffered, even
for `stream=true`, and limited to 1 MiB for transcription. Additional fields
are limited to 8 KiB of encoded metadata per request (at most 64 fields for
transcription). Older room providers ignore the additional fields and return
the legacy `{"text":"..."}` transcription response; updated providers keep
this response shape for older clients.

Typed chat requests carry the task's `reasoning_effort` through `llm_request`,
including bot transforms and legacy room routes. Providers forward a supplied
string verbatim, overriding their upstream default; absence preserves that
default. `none` is an explicit override, and unknown future request values pass through.
The configured default task effort is `ai.default_reasoning_effort`: exactly
`none`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. Unset sends no
effort; `none` sends the literal string. Invalid configuration values are
rejected by `config set` and ignored with a warning on load.

A room provider uses this effort for any incoming chat request that omits
`reasoning_effort`; a request value always wins, including for shared models.
The local chat APIs and `mistl ai chat` inherit it when the model is omitted
or resolves to `ai.default_ref`. Another model gets no configured task effort.
On room-scoped routes, an explicit model must match the default reference's
room as well as its raw model id to inherit the effort. An omitted model
(including `network-auto`) uses the default task effort.

```sh
mistl config set ai.default_reasoning_effort medium
mistl config get ai.default_reasoning_effort
mistl ai chat "Explain this" --reasoning-effort high
mistl config set ai.tts.speed 1.25
mistl config get ai.tts.speed
mistl config set ai.default_reasoning_effort null
mistl config set ai.tts.speed null
```
Legacy typed room chat uses the streaming LLM protocol, even when the local HTTP
client asks for a non-streaming result.

## Ollama, vLLM and llama.cpp

All three work through their OpenAI-compatible API. Add a connection in the
dashboard's AI settings, or an entry in `ai.providers`:

| Server | Base URL (default port) | API key |
| --- | --- | --- |
| Ollama | `http://127.0.0.1:11434/v1` | empty |
| vLLM (`vllm serve MODEL`) | `http://127.0.0.1:8000/v1` | the value of `--api-key`, if set |
| llama.cpp (`llama-server -m FILE`) | `http://127.0.0.1:8080/v1` | the value of `--api-key`, if set |

`mistl lm serve` needs no entry: it starts its own llama.cpp and
[registers itself](lm.md#using-it-from-mistl). It can also run
[models Ollama has already downloaded](lm.md#models-you-already-have-in-ollama).

mistl does not install or start vLLM or Ollama. `mistl network on` is required,
even for a server on `127.0.0.1`; only `mistl lm serve` works while external
connections are OFF.

The models then appear in `mistl ai models`, and `mistl ai serve start` offers
them all at `http://127.0.0.1:6478/v1`. The model name selects the server:

```sh
curl http://127.0.0.1:6478/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"MODEL","messages":[{"role":"user","content":"hi"}]}'
```

Tested on 2026-12-25 on Linux x86_64 on the CPU with Ollama 0.40.22, vLLM
0.35.0 and `mistl lm serve` (llama.cpp b13358), each with SmolLM2 135M: model
list, chat, streaming, JSON Schema output, `/completions` and `/responses`.
Tool calls and embeddings depend on the model and on how the server was started;
mistl passes on its error. vLLM on a GPU has not been tested.

## Room-scoped local API and OpenAI tunnel

With `mistl ai serve start`, the default base is `http://127.0.0.1:6478/v1`.
Alongside the existing default routes, the following routes select a room
directly, independently of `ai.default_ref`, `ai.tts` and `ai.stt`:

| Method | Route (relative to the base) | Behavior |
| --- | --- | --- |
| GET | `/rooms/{room}/models` | Currently advertised raw model ids in that room; no cached or other-room models |
| POST | `/rooms/{room}/chat/completions` | Raw JSON/SSE through `oai_chat`; legacy peers use `llm_request` for text or buffered `oai` for image content |
| POST | `/rooms/{room}/responses` | Stateless Responses API JSON/SSE through `oai_responses`; no legacy fallback |
| POST | `/rooms/{room}/completions` | Legacy text Completions JSON/SSE through `oai_completions`; explicit model required |
| POST | `/rooms/{room}/audio/speech` | That room's advertised TTS service, forwarding `speed`, `response_format` and bounded additional JSON fields |
| POST | `/rooms/{room}/audio/transcriptions` | Multipart upload and additional text fields to that room's advertised STT service; preserves the upstream response with updated providers |
| POST | `/rooms/{room}/audio/translations` | Standard multipart through `oai_multipart`; explicit model required |
| POST | `/rooms/{room}/images/variations` | Standard multipart through `oai_multipart`; explicit model required |
| POST | `/rooms/{room}/embeddings` | JSON passthrough to the room's advertised embedding model |
| POST | `/rooms/{room}/moderations` | JSON passthrough to the room's advertised moderation model |
| POST | `/rooms/{room}/systemone` | System One decision request (`{model?, state, questions, ...}`, as Ollama's `/v1/systemone`) relayed over the room's `oai` tunnel; upstream status and body are returned as-is |

URL-encode the whole room id as one path segment (for example `team/one` becomes
`team%2Fone`). It must exactly match an enabled `mist-network://<room>` entry in
`ai.providers`; an absent or disabled room returns HTTP 404 with a clear message.
Requests join enabled rooms on demand. An omitted, empty or `network-auto` chat
model defers selection to the remote provider. Voice model/voice/language fields
are forwarded under the existing voice protocol rules.

```console
$ curl http://127.0.0.1:6478/v1/rooms/team-room/chat/completions \
    -H "Content-Type: application/json" \
    -d '{"model":"example-model","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high","stream":true}'
```

Room providers also advertise `oai` when a usable HTTP target exists. The
mistai-compatible `oai_request` / `oai_response` / `oai_error` tunnel allows
`POST /chat/completions`, `GET /models`, `POST /embeddings`, `POST /moderations` and `POST /systemone`
(decision models, e.g. an Ollama upstream), plus the relayed media paths described
under the tc-ai-api passthrough below. It resolves the
model against that room's shared refs with the same rules as LLM requests,
including `model_not_shared`, first-match ordering and empty-model defaults
where supported.
Only the resolved provider's API key is used. The tunnel relays upstream
status, content type and body.
Redirects are not followed.

The tunnel base64-encodes the entire body before splitting into 12 KiB character
chunks. Camel-case metadata (`contentType`, plus response `status`) appears on
sequence zero only. Requests and responses are capped at 24 MiB of base64
(18 MiB decoded), with a 120-second deadline. Provider reassembly additionally
limits per-peer/global pending requests and total buffered bytes, expires idle
buffers and drops them on disconnect. Replies are bound to the transport sender.
The local API retains its body limits: 2 MiB JSON and 10 MiB multipart.

Both chat routes resolve the provider and rewrite only `model` (and add a
configured `reasoning_effort` when absent). HTTP providers and room peers
advertising the additive v1 `oai_chat` service receive all other JSON fields
unchanged, including image/audio parts, arbitrary vendor fields and stream
options. The upstream's status, content type and body are returned unchanged,
including errors and multiple choices. SSE bytes, including usage and
`[DONE]`, are relayed incrementally without synthesizing events.
Authorization usage limits continue to count output characters; when the
upstream reports token usage, those counts are also available in debug telemetry
and in the unchanged response.
The chat response limit is 18 MiB decoded and the deadline is at most 120 seconds.
After the response starts, a 30-second idle timeout bounds stalled streams.
For incremental room chat, the consumer opts in using the existing request
`contentType` parameter `application/json; mistl-stream=1`. Each response
chunk is independently base64 encoded, with a bounded sequence count;
old buffered v1 replies still decode. Without this opt-in, the ordinary
buffered v1 framing is unchanged.
If no matching remote peer advertises `oai_chat`, an advertised local room
model (or a usable local default when the model is omitted) can use the same
HTTP passthrough without a P2P round trip. Otherwise
text chat retains the legacy `llm_request` path and image chat retains its
buffered `oai` adapter.
`POST /v1/responses` and `POST /v1/rooms/{room}/responses` follow the same raw
JSON/SSE relay, with an explicit `model` and only that field rewritten. For a
room, only peers advertising `oai_responses` (an additive v1 service) are
eligible; a model without a supporting provider returns an OpenAI-style 404.
Direct HTTP providers receive the request at `<base_url>/responses`. Upstream
status, content type, JSON and incremental SSE are returned unchanged, within
the same body and time limits as chat. Output text characters are metered and
`input_tokens`/`output_tokens` are observed from the upstream usage data.
This is a stateless relay: `store` (including omission) and
`previous_response_id` pass through unchanged, but mistl does not pin a
response id to a provider. Use `store: false` for independent requests; a
follow-up referencing a stored response may reach a different provider.
Retrieval/deletion (`GET`/`DELETE /responses/{id}`), cancellation and
`/responses/{id}/input_items` return 404 unsupported.
Legacy `POST /v1/completions` (also room-scoped) uses the same raw JSON/SSE
relay, requiring an explicit model. Room peers must advertise the additive v1
`oai_completions` service; no legacy fallback is attempted. Direct HTTP
providers receive `<base_url>/completions`. The chat body and time limits
apply; only the model is rewritten, and output text characters are metered.
Arbitrary tunnel paths are not exposed.
`POST /v1/embeddings` and `POST /v1/moderations` also work unscoped, resolving
an explicit `model` through `ai.providers`, or through room discovery on the
room-scoped routes. Both accept JSON (2 MiB locally) and relay upstream status,
content type and body unchanged (18 MiB result cap, 120-second deadline).
On these local HTTP routes an omitted or empty `model` returns 400
`missing_required_parameter`; mistl does not guess an embedding or moderation
model. The upstream receives the resolved model name, with all other request
fields preserved. Legacy direct tunnel requests to `/embeddings` may still
use the provider's default model.
The unscoped `POST /v1/systemone` takes the same decision body and resolves its
`model` like chat completions (omitted: `ai.default_ref`). An HTTP provider
receives it at `<base_url>/systemone` with only `model` rewritten; a Room
provider relays it over that room's `oai` tunnel. Upstream status and body are
returned as-is, so a model that is not a decision model surfaces the upstream's
own error. Both decision routes honour `mst_` tokens like chat.

### tc-ai-api passthrough

Register a tc-ai-api gateway (or any server with the same API) as an ordinary
HTTP provider, e.g.
`base_url = "http://localhost:8087/v1"`, and its endpoints become reachable
through the local API and, when its models are shared, across rooms:

| Method | Route (relative to the base) | Behavior |
| --- | --- | --- |
| POST | `/audio/speech` | Additional top-level fields (`keep_alive`, `instructions`, object-form `voice`, `stream_format`, ...) pass through to HTTP and updated room TTS providers |
| POST | `/audio/transcriptions` | Additional multipart text fields pass through; updated providers preserve the successful upstream body and Content-Type |
| GET | `/audio/voices`, `/voices` (also root `/voices`) | The `ai.tts` provider's catalog as returned upstream; a Room synthesizes it from advertised voices |
| POST | `/images/edits`, `/rooms/{room}/images/edits` | JSON or standard multipart; legacy room peers receive converted JSON |
| POST | `/images/variations` | Standard multipart, with explicit `model` |
| POST | `/audio/translations` | Standard multipart, with explicit `model`; upstream status, MIME and body preserved |
| POST | `/game/act` | Forwards the game action request as JSON with a required `model`. A multipart `image` part is converted to a JSON data URL |
| POST | `/motion/inbetween` | Forwards the JSON request with a required `model` and returns the upstream status, content type and bytes, including JSON, BVH and CSV |
| GET | `/motion/clips?model=<id>` | Lists sample clips. mistl requires `model` to select a provider (400 `missing_required_parameter` when absent) and forwards the query unchanged |
| GET | `/motion/skeletons/{model}` | Returns the joint order. URL-encode the model as one segment. mistl decodes it for routing and sends the resolved model in the upstream path |
| POST | `/3d/generations` | JSON, or multipart converted to JSON (the `image` part becomes a data URL). `model` is required (400 `missing_required_parameter` otherwise); mistl has no built-in default model |
| GET | `/3d/generations` | Jobs this daemon created (per route), newest first |
| GET, DELETE | `/3d/generations/{id}` | Job status / delete |
| GET | `/3d/generations/{id}/content` | The artifact, fetched in 8 MiB range windows and streamed as one 200 response (client `Range` is ignored) |
| GET | `/models/{id}` | One entry of `GET /models` |

All 3D routes also exist under `/rooms/{room}/...`, and `/rooms/{room}/audio/voices`.
Returned `data[].url` values point back at the local API route that
served the job, so clients never see the provider's own address. For synchronous
image requests explicitly asking for `response_format: "b64_json"`, URL-only
results are downloaded and encoded as Base64 on the provider, within the
route's response body limit. Upstream statuses and error bodies are relayed
as-is, including
TTS validation errors (4xx and 503) that previously became 502.

Unscoped requests resolve `model` like chat; follow-up requests for a job id go
to the provider or room that created it. Ids this daemon did not create (or
forgot after a restart) return 404. Over a room the consumer picks a peer
advertising `oai` with the requested model, so sharing the provider's
3D model ids in a room's `shared` list enables 3D for its peers. The
providing peer binds every job id to the requesting peer: other peers get 404
for it and the job list only shows the caller's jobs (bounded, 25 h). The tunnel
gains these 3D paths (`GET`/`POST`/`DELETE`, `?range=start-end` on content
only); the original mistai paths remain supported. Synchronous generations get a
35-minute deadline, content windows 5 minutes. Requests over a room are limited
by the tunnel's 18 MiB body cap; locally the 3D body caps follow the upstream
(about 26.8 MiB JSON, 20 MiB + 128 KiB multipart).

Image edits resolve the model like 3D requests; share the gateway's image model
ids in the room to make them available to peers. The upstream status, content
type and body are relayed verbatim (JSON or binary image), except for the
URL-to-Base64 conversion described above. `X-Model` and `X-Processing-Ms`
headers are not forwarded. The local multipart limit is 32 MiB + 128 KiB per
request and the response limit is 128 MiB. Room requests are limited to 18 MiB
(including base64 expansion for the legacy JSON adapter; 413 if exceeded),
and room results to 18 MiB (502
`response_too_large` if exceeded). The deadline is 10 minutes.

The game and motion endpoints also work under `/rooms/{room}/...`. Their models
are discoverable over a room when the gateway lists them in `/v1/models` and
the provider shares them with the room. The game action deadline is 2 minutes,
including cold load, and all three motion endpoints have a 5-minute deadline
(a cold start may first build an inference plan).
Standard multipart on image edits/variations, audio translations, and
video/music submissions is forwarded unchanged to HTTP providers or room peers
advertising the additive mistai v1 service `oai_multipart`. The existing
seq-zero `contentType` carries the original boundary. Only the single
explicit text `model` part is rewritten; repeated fields such as `image[]`,
binary masks, and ordering survive byte-for-byte. Translations use the 10 MiB
audio upload cap and return upstream status, MIME and body unchanged.
Room requests/responses retain the 18 MiB tunnel cap. For legacy room peers,
image edits and video/music submissions retain their previous JSON conversion
and the cap applies after conversion (including base64 expansion); translations
and variations require a capable peer. JSON requests remain supported on
edits and video/music. Raw multipart requests do not use the JSON image
adapter's response-format retry or URL-to-base64 normalization.

Game actions use the image edit upload caps (32 MiB + 128 KiB multipart or about
42.8 MiB JSON). Motion inbetween uses the 2 MiB JSON cap. Room uploads stay within
18 MiB after multipart conversion, and game and motion responses are capped at
18 MiB for both HTTP providers and rooms.

Lifecycle routes sit at the API root and only reach local HTTP providers
(never peers). Each provider's origin is its `base_url` without `/v1`:

- `GET /health` — `{"status":"ok","backends":{"<provider id>":"ok"|"unreachable"}}`.
- `GET /api/ps` — every provider's loaded models, `backend` prefixed with the provider id.

TTS upstream requests now allow 600 seconds (cold model loads and GPU queueing)
and input up to 10 000 characters.

From the CLI, use `mistl ai speech`, `mistl ai voices`, `mistl ai transcribe`,
`mistl ai image edit` and `mistl ai 3d` to access these routes. Add `--room <room>`
to select a Room; image editing and 3D generation require an explicit `-m <model>`:

```console
$ mistl ai image edit --image input.png -m image-model -o edited.webp --param output_format=webp --room my-room
```

Image editing requests binary output; use `--param key=value` for other upstream
fields. See the [CLI reference](cli.md) for more examples and file options.

### Media generation (image, video, music)

mistl does not generate media itself. It makes generation models that live
behind an HTTP provider (a gateway, a local server, or a cloud API behind a
gateway) usable through the local API and by the peers of a room. The provider's
API key stays in its `ai.providers` entry and is never sent to peers.

**Describing models.** An HTTP provider can say what each upstream model
produces and whether using it may cost money:

```toml
[ai.providers.model_info."video-model"]
kind = "video"      # chat, image, video, music, speech, 3d, other
metered = true      # using this model may incur charges for the provider
```

When the model is shared with a room, the room's peers see this metadata
(`provider_hello` gains an optional `modelInfo` object; older peers ignore it).
`mistl ai status` and the dashboard show it per room, and the local API's
`GET /v1/models` entries gain `kind` and `metered`. The dashboard lets you set
both per model in the sharing settings.

**Routes.** Relative to the local API base, also under `/rooms/{room}/...`.
Every request names a `model`, which is resolved like chat:

| Method | Route | Behavior |
| --- | --- | --- |
| POST | `/images/generations` | OpenAI Images API request, relayed as JSON; synchronous. Same deadline (10 min) and result limits as image edits (128 MiB locally, 18 MiB over a room). For both image routes, `response_format: "b64_json"` causes the provider to fetch and inline upstream image URLs within the result size limit |
| POST | `/videos`, `/music` | Creates a job (OpenAI Videos API shape). JSON or standard multipart; legacy room peers receive JSON data URLs |
| GET | `/videos`, `/music` | Jobs this daemon created, newest first |
| GET, DELETE | `/videos/{id}`, `/music/{id}` | Job status (`queued`, `in_progress`, `completed`, `failed`) / delete |
| GET | `/videos/{id}/content`, `/music/{id}/content` | The result, fetched in 8 MiB range windows and streamed as one 200 download (`?variant=` is passed upstream; client `Range` is ignored) |

The upstream must implement these routes; mistl relays status codes and bodies
as-is. Results larger than 18 MiB need `Range` support on the content route
(mistl requests `bytes=start-end` windows and stops at a short window or 416). Job ids must match `[A-Za-z0-9_-]{1,128}`. As with 3D jobs, the providing
peer binds every job to the peer that created it, and follow-up requests go to
the provider or room that created the job. Creating a job has a 5-minute
deadline and each content window 5 minutes.

**Dashboard and daemon jobs.** The dashboard's AI page has a **Generate**
wizard (kind, model, prompt, a confirmation step for metered models) and a
list of generated files with status, preview, download and remove. It is
backed by the `ai.media.generate`, `ai.media.list` and `ai.media.remove`
commands. Results are stored under `<data_dir>/ai-media/` (at most 100 jobs
and 4 running at once, 2 GiB per job). Generations still running when the
daemon stops are marked failed.

**CLI.**

```console
$ mistl ai image generate "a lighthouse at dusk" -m image-model -o lighthouse.png
$ mistl ai video generate "waves on rocks" -m video-model -o waves.mp4 --param seconds=8 --room my-room
$ mistl ai music generate "calm piano" -m music-model -o piano.mp3 --no-wait
$ mistl ai music status <id>
$ mistl ai music download <id> -o piano.mp3
```

### API errors

An explicit model that cannot be resolved from an enabled provider's advertised,
cached or configured models returns HTTP 404 before an upstream call, with an
OpenAI-compatible error body:

```json
{"error":{"message":"The model `unknown-model` does not exist or is not available from enabled providers.","type":"invalid_request_error","param":"model","code":"model_not_found"}}
```

This applies to chat (including streaming requests) and the local speech and
transcription endpoints. Room routes check the room's current advertisements,
including image chat, and reject unknown names immediately when at least one
provider for the requested service supplies a model list. They do not wait for discovery to
reject a known mismatch. With no providers, the existing no-provider error remains;
legacy providers without model lists retain pass-through behavior. Omitted or
empty models keep the configured default behavior; room `network-auto` requests
still defer selection to the remote provider.

`model_not_found` is a local API resolution error. The wire-level
`model_not_shared` refusal remains distinct: a providing peer rejects a named
model outside its configured shared list, even if that model exists upstream.
Chat passthrough returns upstream HTTP errors as-is. Transport failures retain
the generic HTTP 502 response before headers; an interrupted SSE response closes
without a fabricated completion event. A Room provider runs two relayed (`oai`)
requests at a time for each peer. This daemon queues further ones in order and
sends one again if the provider refused it before starting it, for up to 60
seconds; a request that still has no turn gets `503` with code `provider_busy`
and `Retry-After`, and was not started. Any other failure is returned without
sending the request again, since the upstream may already have run it.
`mistl ai chat` prints the model resolution message through its normal
CLI error path.

### Browser apps (CORS)

Native OpenAI clients send no `Origin` and are unaffected. A web page served
from another origin (for example a tc-* app) is refused with HTTP 403
`origin not allowed`, including its `OPTIONS` preflight, until its origin is
listed in `ai.api_allowed_origins`. The project's own web apps
(`https://tik-choco.github.io`, `https://app.tik-choco.com`) are listed by
default; set the list to `[]` to allow none. To add your own:

```console
$ mistl config set ai.api_allowed_origins '["https://example.com", "http://localhost:5173"]'
```

HTTP(S) entries are exact origins (`scheme://host[:port]`, no path, no wildcard);
case, a trailing `/` and default ports are normalized. The list is read on
every request, so changes apply immediately. A listed origin gets `204` for
preflights (`GET, POST, DELETE, OPTIONS`, the requested header names, and
`Access-Control-Allow-Private-Network: true` when the browser asks) and
`Access-Control-Allow-Origin` on every response. Only list sites you trust:
a listed page can use your providers without further prompts. The setting can
only be changed locally (CLI or a loopback dashboard session).

#### Browser extensions

Chrome and Firefox extension origins can also be explicitly allowlisted for
the local OpenAI-compatible HTTP API only. No extension origins are allowed by
default. Use `chrome-extension://<extension-id>` with exactly 32 lowercase
letters from `a` through `p`, or `moz-extension://<uuid>` with a canonical
lowercase hyphenated UUID. Extension origins must match exactly: no wildcard,
userinfo, port, path (including a trailing `/`), query or fragment.

In Chrome, open `chrome://extensions`, enable Developer mode, and copy the
extension's ID. The development build of tc-jukebox has ID
`cchepdchomekhaciimneaklbbkkjcghi`; the Chrome Web Store build has a different
ID, so check the installed extension. In Firefox, open
`about:debugging#/runtime/this-firefox` (This Firefox), find the extension's
Internal UUID, and use that UUID rather than the add-on ID.

Other browsers use the same two schemes, but the ID depends on where the
extension came from, so always copy it from the browser that will call mistl:

- Chromium-based browsers (Brave, Edge, Opera, Vivaldi) send
  `chrome-extension://<id>`, even where the address bar shows `extension://`.
  An install from the Chrome Web Store keeps the store's ID in every Chromium
  browser; an Edge Add-ons (or other store) build has its own ID. An unpacked
  build whose manifest sets `key` has the same ID everywhere. Open the
  browser's extensions page (`brave://extensions`, `edge://extensions`, ...)
  to read it.
- Firefox-based browsers send `moz-extension://<uuid>`, and the UUID is random
  per profile, so each machine needs its own entry.
- Safari (`safari-web-extension://`) is not supported: its UUID is random per
  install.

`config set` replaces the entire array. First read your current entries, then
include all the ones you want to keep along with the new extension origin.
For example, if your list still contains the two built-in web origins:

```console
$ mistl config get ai.api_allowed_origins
$ mistl config set ai.api_allowed_origins '["https://tik-choco.github.io", "https://app.tik-choco.com", "chrome-extension://cchepdchomekhaciimneaklbbkkjcghi"]'
```

If the current array contains other entries, preserve them in the replacement;
if it is empty, include only the extension origins you intend to allow.
Unlisted extension origins are refused just like unlisted web origins.

Bot transforms use `model = { provider_id, model }`, optional `reasoning_effort`
for summarize/translate, and optional `voice` for TTS. A missing TTS voice uses
`ai.tts.voice` when the same provider is selected.

## IPC

- `config.set` accepts whole-array `ai.providers`, `ai.default_ref`, `ai.tts`
  and `ai.stt`. Null clears either voice setting. Membership and advertisements
  are applied live. Masked `api_key = "***"` values retain the existing secret
  only when the provider id and endpoint origin match.
- The dashboard reads settings with `POST /api/call`
  `{"cmd":"config.show","args":{}}`. HTTP replies wrap the command result
  as `{"ok":true,"data":...}`; errors use `{"ok":false,"error":"..."}`.
  The dashboard's `api()` helper unwraps `data`. The config result contains
  `{"ai":{"default_reasoning_effort":"medium","tts":{"provider_id":"http","model":"speech-model","voice":"speaker","lang_voices":{},"speed":1.25}}}`
  alongside the other fields. Either new optional value is JSON `null` when
  unset; `ai.tts` itself can also be `null`.
- Write the default effort with
  `{"cmd":"config.set","args":{"path":"ai.default_reasoning_effort","value":"high"}}`
  and speed with
  `{"cmd":"config.set","args":{"path":"ai.tts.speed","value":1.25}}`.
  Use `"value":null` to clear either option. Speed requires an existing
  `ai.tts` configuration and preserves its model, voice and language mappings.
  Whole-object `ai.tts` writes also accept `speed`. Successful writes return
  `{"saved":true,"applies":"applied immediately"}` and refresh the provider
  live. Authenticated dashboard callers can use both keys.
- `config.get {"path":"ai.default_reasoning_effort"}` or
  `config.get {"path":"ai.tts.speed"}` returns the scalar value directly.
  Like `config.show`, it masks secrets before selecting a field.
- `ai.provide.start` / `ai.provide.stop` edit room flags with the CLI semantics
  above. Their replies include `rooms: string[]` (selected room ids for start;
  previously flagged room ids for stop) and the actual `providing` state.
- `ai.upstream_models { "provider_id": "http" }` returns
  `{ "models": ["example-model"], "live": true }`. An HTTP discovery failure
  returns the cache with `live: false` and optional `error: string`. Room
  discovery joins on demand and waits up to ten seconds for an advertisement;
  success returns live models, while failure returns the cache and error.
  Successful live reads persist the cache and timestamp. Startup discovery and
  dashboard calls share the same deduplication and throttle.
- `ai.status.rooms` is an array of
  `{ "provider_id": "room", "room": "team-room", "enabled": true,
  "joined": true, "providing": true, "peers": 2, "models": ["example-model"] }`;
  `peers` is a count. `models` is null before an accepted advertisement, otherwise
  the current live catalog. The dashboard uses its existing status poll to update
  open lists when room hellos arrive. Top-level `providing` is true iff at least
  one `rooms[].providing` is true; it reports active sharing, not a global switch.

## Migration

`Config::load` migrates legacy upstream fields, presets, default/voice preset
ids, bot preset ids and `advertised_models` once, then saves the current shape.
New default/voice/task assignments win. Task reasoning effort is preserved,
otherwise inherited from the old preset. TTS voice/language settings survive.
When `ai.default_reasoning_effort` is unset and legacy presets remain, the
effort of the preset referenced by `default_preset_id` is copied once. An
existing value (including `none`) wins. Invalid inherited effort is ignored
with a warning.
An unresolved legacy bot preset remains an unusable reference so it cannot
silently become the default.

Legacy `room_id` creates a Room provider only if its URL does not already
exist. Legacy shared preset ids (or matching raw ids) become that room's shared
references; network presets are excluded. If advertisements exist without a
legacy room, migration uses the compatibility rendezvous room. Any legacy
advertisements enable that room's `provide` flag. Legacy fields remain readable
but are never serialized or accepted by `config.set`. Migration is idempotent.

The retired `ai-provide-state.json` global flag is ignored and removed at daemon
startup, even when it contains invalid JSON. Room flags take precedence over
either legacy flag value; no global provide state is written anymore.
