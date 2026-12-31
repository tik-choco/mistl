# CLI reference

Run `mistl ui` to open the web dashboard.

## Usage (CLI)

The CLI acts as a client to a resident daemon (IPC: loopback TCP with token auth).
Client commands start the daemon automatically if it isn't running.

When no daemon answers, the error says which case it is:

- `daemon is not running`: no daemon process exists for this instance.
- `daemon is starting or stopping`: one exists but does not answer. Try again in
  a moment. `mistl daemon start`, and client commands that start the daemon,
  wait up to 10 seconds for it instead of starting a second one. If the message
  stays, look at `daemon.log` in the data directory.

```console
# Daemon management
$ mistl status                # combined overview (daemon, stream, ai)
$ mistl daemon start          # start in the background (prints the dashboard URL)
$ mistl daemon start --host 0.0.0.0  # also bind the dashboard for other devices on the LAN
$ mistl daemon status
$ mistl daemon stop

# Diagnostics (one feature per command; JSON result, non-zero exit on failure)
$ mistl diag storage          # write, read back and delete a test block (works offline)
$ mistl diag ai --model gpt-x # one short fixed prompt (default model without --model)

# Configuration (no config.toml editing needed)
$ mistl config show           # secrets masked
$ mistl config set ai.default_ref '{"provider_id":"http","model":"example-model"}'
$ mistl config set stream.room my-room

# MCP gateway (see mcp.md)
$ mistl mcp status             # paired browser providers, live state and tools
$ mistl mcp status --json      # machine-readable provider inventory
$ mistl mcp pair-status       # pending/recent approval requests, not live state

# Profile / DID keys
$ mistl key did               # generates a key on first call
$ mistl key list

# Device grants: let a browser app's per-origin key act as this identity, for
# named uses. Grants are renewed while the device keeps connecting; to end access,
# revoke the device (identity.md)
$ mistl key delegate --leaf did:key:z6Mk...   # manual transfer: prints the grants as JSON to paste into the app
$ mistl key delegate --leaf did:key:z6Mk... --use tunnel  # tunnel, file-sign and agreement only when named
$ mistl key delegations                       # list grants, and old delegations that need a new grant
$ mistl key devices                           # devices in the signed state record (state-records.md)
$ mistl key revoke-device did:key:z6Mk...     # stop trusting a device, for good
$ mistl key reopen                            # on a device: ask to reopen its expired tunnel grant (identity.md)
$ mistl key reopen-requests                   # on the issuing mistl: devices waiting
$ mistl key reopen-approve ID                 # or: mistl key reopen-deny ID
$ mistl key state                             # own and known state records, conflicts, warnings
$ mistl key protect                           # how the root key is stored; --yes encrypts it and removes the plain files (export first)
$ mistl key next create --out spare.json      # spare key: save, read back, commit (MISTL_KEY_PASSPHRASE or --passphrase)
$ mistl key next set did:key:z6Mk...          # commit to a next root key that you keep elsewhere
$ mistl key succeed spare.json --previous did:key:z6Mk...  # preview a takeover; --yes runs it
$ mistl key succeed-devices                   # devices of the previous root; --restore DID brings one back

# File signatures: run by mistsign, a separate CLI (see identity.md#signing-files-mistsign)
$ go install github.com/tik-choco/tc-sign/cmd/mistsign@489c12a126e9  # for v0.4.0-beta.4 and later; others: identity.md
$ mistsign key generate                       # once: mistsign's own key
$ mistl key link-mistsign                     # once (and before it expires): delegate this identity to it
$ mistl sign ./report.pdf                     # = mistsign sign; writes report.pdf.tcsig
$ mistl verify --expect did:key:z6Mk... ./report.pdf  # = mistsign verify; exit 0 valid, 2 invalid, 1 error
$ mistl verify --expect did:key:z6Mk... --revocations revocations.json ./report.pdf  # apply revocations
$ mistl key revoke --leaf did:key:z6Mk... -o revocations.json  # revoke a leaked mistsign key (identity.md#revoking-a-mistsign-key)
$ mistl key pair                              # no-copy-paste: prints a pairing code, waits for the app to claim it
$ mistl key join XXXX-XXXX-XXXX-XXXX          # on a second mistl: become a device of the one showing the code
$ mistl key join CODE --use chat,ai,tunnel    # --yes if this mistl has its own devices or another root
$ mistl key leave                             # stop being its device (revoke on the root too)

$ mistl profile set display_name "yourname"
$ mistl profile show

# Web sites and games (see web.md)
$ mistl upload .\dist         # publish / update a static site -> http://<site>.localhost:6490/
$ mistl web ls                # known sites
$ mistl web open <site>       # open in the browser (site id or URL)

# Storage
$ mistl store put .\file.bin  # -> returns a CID
$ mistl store ls
$ mistl store get <cid> --output .\file.bin
$ mistl store put-file .\secret.pdf   # encrypted bundle -> returns a CID; asks for a passphrase, hidden
$ mistl store get-file <cid> --output .\secret.pdf   # asks for the same passphrase
# In scripts, use --passphrase-stdin (see "Encrypted files" below)
# Saving, encrypting and restoring locally (put, get, ls, put-file, get-file,
# parse-link, sandbox) works with external connections OFF. Fetching a share
# or syncing a folder needs them ON (`mistl network on`).

# Distributed vault (encrypted checkpoint escrow; the CLI keeps the `escrow` name)
$ mistl escrow status            # configured rooms and automatic replication status
$ mistl escrow status-json       # machine-readable status
$ mistl escrow slots <room>      # automatic replication status for each slot
$ mistl escrow rooms add <room>
$ mistl escrow vault             # the vault of your own devices: rooms, who has the current code (never the code)
$ mistl escrow vault --release <room>   # stop hosting a room a device asked for; its data stays

# Screen share (VRChat)
$ mistl stream start          # local screen -> rtsp://<LAN IP>:8554/stream
$ mistl stream start --room my-room   # ...and also publish it into a mistlib room (native capture, Windows)
$ mistl stream relay --room my-room   # tc-chat share (video+audio) -> same URL
$ mistl stream selftest --audio aac   # synthetic video+audio feed for local testing
$ mistl stream status
$ mistl stream stop

# Chat relay
$ mistl chat rooms            # relay rooms and whether each is joined (`join_state`)
$ mistl chat log <room>       # replay persisted history for a room
$ mistl chat log <room> --limit 50

# Scheduled jobs
$ mistl sched add --name backup --schedule '0 9 * * *' --command './backup.sh'
$ mistl sched ls
$ mistl sched next '@daily' --json

# Nostr relay
$ mistl nostr start           # start the relay; asks before joining the common room
$ mistl nostr start --standalone  # start without sharing events with other mistl relays
$ mistl nostr start --common  # start in the open common room
$ mistl nostr status          # URL, counters, cluster rooms and upstream relays
$ mistl nostr status --json   # full machine-readable status
$ mistl nostr query --kind 1 --author <hex-pubkey> --limit 20
$ mistl nostr query --filter '{"kinds":[1],"since":1700000000}' --json
$ mistl nostr stop            # stop the relay and clear the enabled setting

# Tunnel (P2P port forwarding)
$ mistl tunnel start          # join all saved rooms and restore their forwards
$ mistl tunnel room           # list rooms (* marks the primary when there are several)
$ mistl tunnel room team      # switch the primary to team or promote it if joined
$ mistl tunnel room --join    # create and join another room
$ mistl tunnel room --join lab    # join lab alongside the other rooms
$ mistl tunnel room --leave lab   # close lab connections and save its forwards
$ mistl tunnel room --new     # replace only the primary room with a new one
$ mistl tunnel room --list    # recently used rooms
$ mistl tunnel serve 22       # offer local port 22 in the primary room
$ mistl tunnel serve --room team 22      # offer it in team
$ mistl tunnel invite --room team 22     # print a link for that room
$ mistl tunnel propose --room team <peer> 10022:22
$ mistl tunnel rm --room team tcp:22     # choose a room if the target occurs in several
$ mistl tunnel connect <room> 10022:22   # join alongside existing rooms, local 10022 -> peer's 22
$ mistl tunnel invite 22 --name "My PC"  # serve port 22 if needed and print a link to share
$ mistl tunnel join <link>    # join another room and print the local address
$ mistl tunnel ls             # forwards and their state (waiting for approval, denied, connected)
$ mistl tunnel status         # peers, forwards, pending approvals, trust list (JSON)
$ mistl tunnel approve        # list connection requests waiting for you
$ mistl tunnel approve <id> --remember   # allow a peer's connection, and remember it
$ mistl tunnel tui            # interactive terminal UI (talks to the daemon)
$ mistl tunnel stop           # stop all rooms and keep them saved

# Agent board (see board.md)
$ mistl agent register researcher
$ mistl board post research "New hypothesis"
$ mistl board ls
$ mistl board unread
$ mistl board task claim
$ mistl board share research --net NET
$ mistl board downgrade       # with the daemon stopped, before going back to an older version

# Web dashboard
$ mistl ui                    # starts the daemon if needed, opens the browser

# Updates (GitHub Releases; what is verified on install: see below)
$ mistl update                # only check for a newer release; downloads and verifies nothing
$ mistl update apply --restart   # install the latest release and restart now
$ mistl update list           # recent releases, including prereleases
$ mistl update install <version>   # install a version shown by `mistl update list` (also older ones)
$ mistl update status         # also: what an automatic restart waits for (docs/updates.md)

# Local AI (see lm.md): search, check the fit, then run
$ mistl lm search             # this machine's hardware and the available models; downloads nothing
$ mistl lm search --fit       # only the models estimated to fit; downloads nothing
$ mistl lm run qwen3          # chat with a listed model (qwen3 = qwen3:0.6b); fetches engine and model the first time
$ mistl lm serve qwen3        # keep it loaded and list it in the AI settings (not shared)
$ mistl lm ls --ollama        # models Ollama has already downloaded
$ mistl lm run ollama:NAME    # run one of them in place, without Ollama
$ mistl lm ps                 # running models; stop with `mistl lm stop`
$ mistl lm doctor             # check engine, models, disk and libraries

# AI network
$ mistl ai provide start      # turn provide on for enabled Rooms with a nonempty shared list
$ mistl ai provide stop       # turn provide off for every Room
$ mistl ai serve start        # local OpenAI-compatible API -> http://127.0.0.1:6478/v1
$ mistl ai chat "hello" --model chat-model   # prints only the answer text
$ mistl ai chat "hello" --json   # full response: content, via, provider
$ mistl ai speech "hello" -o speech.wav --format wav
$ mistl ai voices
$ mistl ai transcribe audio.wav
$ mistl ai 3d generate --image image.png -m 3d-model -o asset.glb --param seed=42
$ mistl ai 3d ls
$ mistl ai 3d status gen3d_0123456789abcdef0123456789abcdef
$ mistl ai 3d wait gen3d_0123456789abcdef0123456789abcdef -o asset.glb
$ mistl ai 3d get gen3d_0123456789abcdef0123456789abcdef -o asset.glb
$ mistl ai 3d rm gen3d_0123456789abcdef0123456789abcdef
$ mistl ai image generate "a lighthouse at dusk" -m image-model -o lighthouse.png
$ mistl ai video generate "waves on rocks" -m video-model -o waves.mp4 --image first-frame.png
$ mistl ai video ls
$ mistl ai music generate "calm piano" -m music-model -o piano.mp3 --no-wait
$ mistl ai music get <id> -o piano.mp3
$ mistl ai models
$ mistl ai status
$ mistl ai external apply --owner my-app < registration.json
$ mistl ai external get --owner my-app
$ mistl ai external remove --owner my-app
```

`mistl update` only compares version numbers, so a version it offers has not been
verified yet. Verification happens during `update apply`, `update install` and
automatic updates, before the installed program is replaced. The SHA-256 checksum
must always match. Whether a signature is needed too depends on the public keys
built into the mistl you are running:

| Keys in the running build | Needed to install |
| --- | --- |
| None | Matching checksum only; a warning is logged that `SHA256SUMS.txt` is not authenticated |
| minisign | Matching checksum and a valid minisign signature |
| minisign and SLH-DSA | Matching checksum and both signatures valid |

If a required signature is missing or invalid, the update stops; it never falls
back to a weaker check. A checksum alone does not detect a tampered release.
Details: [release-signing.md](release-signing.md#behaviour).

If an update stops with `SHA256SUMS.txt signature check failed`, the release
signing key may have changed since your version. See
[Installs that missed the transitional release](release-signing.md#installs-that-missed-the-transitional-release).

The fit shown by `lm search` is an estimate from RAM and disk space, not a test
run. Speed appears only for CPU runs: `measured` is a result saved earlier on
this CPU, and `~` marks an estimate. `Unknown` means that no comparable speed is
available. A listed GPU, or `dedicated GPU estimate: fits`, does not mean that the
engine can use that GPU; see [which backends have been tested](lm.md#gpu). To
check and run on the CPU only, add `--device cpu` to both `search` and `run`.
[Local model choice](lm-hardware.md) explains the estimates.

With `ai serve` running, OpenAI clients use the configured `ai.default_ref` or
resolve an explicit raw model id through the enabled providers' model caches.
HTTP providers call their endpoint directly; Room providers use the p2p network.

`ai chat` is for chat models. It writes only the answer text to stdout, so the
output can be piped or redirected as is; errors and daemon startup messages go
to stderr. Scripts that read the JSON object `ai chat` used to print by default
need `--json`. For speech, transcription, voice catalogs and
3D generation, use the media commands above. They start the local API as needed;
each accepts `--room <room>` to select a Room provider. Speech uses the
configured TTS model unless `-m` is supplied, and accepts `--voice`, `--format`
and `--speed`. Transcription accepts `-m`.

3D generation requires `-m`, accepts repeated `--param key=value` options,
and waits up to 40 minutes by default. Use `--no-wait` to request background
generation and return the job without polling, or `--timeout <seconds>` to
change the wait. With `-o`, a completed asset is streamed to the specified
file; without it, only the job JSON is printed. If `--no-wait` returns a pending
job, use `ai 3d wait <id>` to wait up to 5 minutes by default, or set
`--timeout <seconds>`. Add `-o <file>` to download the asset when it completes.
If the wait times out while the job is pending, it prints the latest job JSON
and exits successfully; run the command again to continue waiting. If no status
arrives before the timeout, it returns an error instead. You can also download a
completed job with `ai 3d get`. `ai speech`, `ai 3d generate -o`, `ai 3d wait -o`
and `ai 3d get` require `--force` to replace an existing file. Uploads are limited
to 20 MiB; transcription has a 10 MiB multipart body limit, including form
overhead. Room relay limits can reduce the usable 3D image size after encoding.

For example, a chat client can call the local API directly:

```console
$ curl http://127.0.0.1:6478/v1/chat/completions \
    -H "Content-Type: application/json" \
    -d '{"messages":[{"role":"user","content":"hi"}],"stream":true}'
```

OpenAI tool calling (`tools`, `tool_choice`, `tool_calls`, `role: "tool"`) works too:
providers advertise a `tools` service next to `chat`, and the request is executed by the
provider's upstream. If the selected network provider does not advertise `tools` (an
older peer), the API answers `400` with `code: "tools_unsupported"` instead of
sending the tool fields to it.

Both default and room chat routes forward `reasoning_effort` (including the
explicit `"none"` value) to the upstream. To select an enabled Room provider
directly, use `GET /v1/rooms/{room}/models` or
`POST /v1/rooms/{room}/chat/completions`, `/audio/speech` and
`/audio/transcriptions` (the audio suffixes follow the same room prefix).
URL-encode the room id; missing or disabled rooms return 404. Room chat supports
JSON and SSE. Image content parts use a mistai-compatible `oai` tunnel, with
buffered responses adapted to SSE when requested. Providers advertise `oai` for
OpenAI chat, model-list and embedding requests. See
[AI configuration and room API](ai-config.md) for routes and limits.

Local applications can register HTTP connections and rooms through `ai external`
instead of editing mistl's configuration. Registrations are private, stored
separately in `ai-external.json`, and merged live with user settings. A disabled
user Room stays disabled. `get` masks API keys and reports room status; the
dashboard shows each owner's contributions read-only and can unregister them.

### Encrypted files

`mistl store put-file` and `get-file` take the passphrase in one of three ways:

- **Hidden prompt**: leave the passphrase out. `put-file` asks twice, `get-file` once.
  Ctrl+C cancels.
- **Standard input**: add `--passphrase-stdin`, for scripts. The input is one line of UTF-8
  text; its final line break is not part of the passphrase. Feed it from a file only you can
  read or from a password manager. `echo <passphrase> |` would put it back in the history.
- **Argument**: `mistl store put-file FILE <passphrase>` still works, but the passphrase
  stays in the shell history and shows in the process list while the command runs.
  v0.4.0-beta.4 and earlier accept only this form.

```sh
mistl store put-file ./secret.pdf --passphrase-stdin < passphrase.txt
mistl store get-file <cid> --passphrase-stdin --output ./secret.pdf < passphrase.txt
```

```powershell
Get-Content passphrase.txt | mistl store put-file .\secret.pdf --passphrase-stdin
```

Windows PowerShell 5.1 replaces non-ASCII characters with `?` when it pipes text. Use
PowerShell 7 or the prompt for such a passphrase.

Without a passphrase and without a terminal to ask on, or with an empty line, the command
exits with status 1 and stores or restores nothing. All three ways produce the same
encrypted format, so a file stored with one can be restored with another. A forgotten
passphrase cannot be recovered.

### Scheduled jobs

Cron, shortcuts such as `@daily` and `@hourly`, and the `HH:MM` in
`@every ... HH:MM` use the local time zone of the machine running the mistl
daemon. On Unix, you can set `TZ` when starting the daemon to choose its
process time zone for all schedules. For example, `TZ=UTC mistl daemon start`
sets it to UTC when starting a stopped daemon.

When clocks go back, a job scheduled for a repeated time runs at the first
occurrence. When clocks go forward, cron and its shortcuts skip missing times.
An `@every ... HH:MM` job moves to the first valid minute after the gap.
These timed intervals advance by local calendar dates. Plain intervals such
as `@every 90m` and `@every 2d` count elapsed time, with 24 hours per day.

`mistl sched ls` and `mistl sched next` show the daemon's time zone name and
current UTC offset. Use `--json` on either command for the `timezone` object
with `name` and `offset`. When the name is unavailable, text output shows
only the offset and JSON reports a null `name`. Each upcoming timestamp
carries the offset in effect at that run, which can change across a DST
transition.

#### Missed and overlapping runs

A schedule does not guarantee that every run happens, or that only one runs at
a time. If a job matters, such as a backup, check its results with
`mistl sched logs`.

- **Daemon stopped or restarted:** next run times are kept only in memory and
  are recalculated from the current time when the daemon starts. Runs missed
  while it was stopped are not made up. Cron jobs and shortcuts wait for their
  next matching time. `@every` jobs count their interval again from the start:
  `@every 6h` next runs 6 hours after it, so restarting more often than that
  keeps the job from ever running. `@every 1d 09:00` next runs at 09:00 the
  day after the start, even if the daemon started before 09:00. To run at
  09:00 each day regardless of restarts, use cron: `0 9 * * *`.
- **External connections OFF:** no job runs, even local ones. Turning them ON
  restarts the daemon, so the rules above apply. See
  [Scheduled jobs while OFF](runtime.md#scheduled-jobs-while-off).
- **Paused without a restart:** if `scheduler.enabled` is set to `false` and
  back to `true`, or the computer wakes from sleep, a job whose next run time
  has passed runs once right away, however many runs it missed.
- **Overlaps:** a job starts on schedule even if its previous run is still
  going. If two copies must not run together, add a lock to the command or
  script, for example with `flock` on Linux.

#### Run time and log limits

These limits are fixed and apply to scheduled and manual runs:

- **Run time:** a run fails with exit code -1 if the command has not finished
  and closed its output within 3600 seconds (1 hour). A backup stopped this way
  may be incomplete. Split longer work into several jobs, or have the job start
  it in a separate service.
- **Output:** each run keeps only the last 64 KiB of standard output and
  standard error combined.
- **History:** only the latest 200 finished runs are kept, counted across all
  jobs. A frequent job can push out the records of a daily one.

To check a failure, run `mistl sched logs --id <job-id>`. It shows `OK` or
`FAIL(<exit code>)`, the duration and up to the first 10 lines of the kept
output. `FAIL(-1)` with a duration of about 3600 seconds points to the time
limit. The reason is on the last line of the output, so if the text is cut
short, open the run's output under **Scheduler** in the dashboard (`mistl ui`),
which lists the latest 20 runs. Exit code -1 can also mean that the command
could not start or was killed by a signal.

To keep complete or older logs, write them to a file from the command itself:

```console
$ mistl sched add --name backup --schedule '0 9 * * *' \
    --command './backup.sh >> /path/to/backup.log 2>&1'
```

mistl does not rotate or delete that file, and the redirected output no longer
appears in `mistl sched logs`.

### Terminal AI agent

`mistl agent` opens a terminal UI: ask in natural language to check status,
manage stored files, or work on a project, and it runs tools and summarizes
the results. It uses the LLM selected by mistl's `ai.default_ref` / `ai.providers`
through the local OpenAI-compatible API, starting the daemon and API as needed.
See [AI configuration](ai-config.md) for model setup.

```console
$ mistl agent                              # interactive TUI
$ mistl agent -p "Is the AI network up?"    # one prompt on stdout, then exit
$ mistl agent -m model-id --reasoning-effort high
$ mistl agent --list-models                 # list model ids from the local API
$ mistl agent --mcp --mcp-allow notes       # opt in to a paired app's tools
```

Flags: `-p` / `--prompt` runs without the TUI; `-m` / `--model` selects a model;
`--reasoning-effort` overrides effort for this session; `--approval
ask|auto|yolo` selects the approval mode (default: auto; `-y` / `--yes` = yolo).
`--tool-mode native|prompt` selects OpenAI tools or fenced tool blocks
(default: native, with automatic fallback when the provider reports tools
unsupported). `--max-steps N` stops a turn after `N` model calls, and
`--context-window TOKENS` sets the model's context window (default: 128000).

A conversation has no length limit, and neither does the number of model calls
in one turn; the agent works until the request is done or you press `Esc`. A
turn does stop when the agent gets the same results from the same calls (or a
short cycle of calls) six times in a row.

Before the conversation outgrows the context window, the agent asks the model
to summarize the older messages and continues from the summary, your earlier
requests and the most recent messages. The TUI transcript keeps everything. The
header shows the estimated context use, and `/compact [focus]` summarizes at any
time. If the model refuses a request as too long, the agent compacts, assumes a
smaller window for that model and tries again. Some servers, such as Ollama,
silently drop the start of a long prompt instead: set `--context-window` to the
size the server uses. The conversation is also compacted at 200 messages or
about 200,000 tokens, whatever the window, to stay within the AI network's
request limits.

Rate limits and temporary server errors (429, 500, 502, 503, 504, 529) are
retried with increasing waits as long as no part of the answer has been shown.

Request recovery is off by default. Start with `mistl agent --persist-requests`
to save queued requests and short turn summaries in your local mistl data
directory, scoped to the current workspace. After restarting with the flag,
`/pending` lists unprocessed requests, interrupted turns and the last completed
turn. A turn that was running at shutdown is marked interrupted at the next
start. Use `/pending retry <number>` to send a saved request as a new turn or
`/pending discard <number>` to remove it. Recovery always waits for your choice.
With recovery enabled, requests left over after a cancelled or interrupted
turn are available in `/pending`.

Request text recognized as sensitive by the tool output redactor (such as a
URL token) is omitted. Long running or finished requests keep a short
summary. If the full text is unavailable, enter the request again manually.
Only local workspace sessions support recovery.

Use `--mcp` to expose the local daemon's [MCP Gateway](mcp.md) tools to the
agent (off by default). Repeat `--mcp-allow NAME` to restrict the catalog to
an exact namespace or original `namespace__tool` name; without it, all tools
granted by the gateway are eligible. These flags apply to this session only;
there is no agent configuration file. Both native and prompt tool modes
support MCP. In `--vm` sessions, MCP still connects to the host daemon.
If MCP is unavailable, the agent warns and continues with its ordinary tools
(its AI connection still requires the daemon). MCP writes ask in `ask` and
`auto` modes; the local command safety classifier does not classify arbitrary
app actions. `yolo` skips only the agent's confirmation, not the app's own
per-call confirmation or the gateway's grants and validation.

Read-only queries run directly. What happens to state-changing tools depends on
the approval mode (Shift+Tab or `/approval` switches it in the TUI):

- `ask`: each one asks for `y` (yes), `n` (no), or `a` (always: switch
  to yolo for this session).
- `auto` (default): an independent safety check decides. Fixed rules come first: clearly
  read-only commands (`ls`, `git status`, `cargo test`, ...) run, and high-risk
  actions (recursive deletes, `git push`/publishing, download-and-execute,
  privilege or persistence changes, secret files, writes outside the workspace,
  mistl key/authz/autostart changes, ...) always ask. Everything else goes to a
  reviewer model that sees only your own messages and the proposed action —
  never tool output or the agent's text — and allows, denies, or asks. A denial
  is returned to the agent so it picks another approach; after 3 denials in a
  row (or 20 in total) the session falls back to `ask`. Failures, timeouts, and
  unreadable answers ask instead of allowing.
- `yolo`: everything runs without asking.

The reviewer model is `--safety-model <id>` (default: the agent's model,
following `/model`). `--safety-api auto|chat|decision` chooses how it is
called: `chat` uses chat completions with a JSON verdict; `decision` uses the
System One decision API (`POST /v1/systemone`), scoring fixed risk questions
(outside the request, exfiltration, security weakening, remote code →
deny; destructive or outward-facing → ask); `auto` (default) sends one fixed
probe without your content and uses the decision API when the model answers it,
otherwise chat. Headless `-p` refuses anything that would ask. Interactive or
never-ending mistl commands are refused.

The startup directory is the workspace. File tools (`list_dir`, `find_files`,
`grep`, `read_file`) inspect files within it. With `just` on PATH, the agent
discovers justfile recipes and can run builds, tests, or background dev servers.
Model-requested recipes, shell commands, and background-process stops need
approval; process listing and output do not. Background processes started by the
agent are stopped on exit. Type `!<command>` to run a shell command yourself
without approval; its output is shared with the model on your next message.

| Command | Action |
| --- | --- |
| `/model [id]` | Pick a model from the local API, or set a raw model id |
| `/effort [level]` | Pick or set session effort; `default` uses mistl's default |
| `/mistl [start]` | Show instance info, or start the daemon |
| `/just` | List workspace recipes |
| `/approval [ask\|auto\|yolo]` | Show or set the approval mode (Shift+Tab cycles) |
| `/mouse [on\|off]` | Toggle mouse capture (off lets the terminal select text; F2 too) |
| `/copy [all\|tool]` | Copy the last assistant reply, whole transcript, or full latest tool output |
| `/export [path]` | Save the whole transcript to a new file; refuse to overwrite |
| `/compact [focus]` | Summarize the conversation to free context; optionally say what to focus on |
| `/clear`, `/help`, `/quit` | Clear the conversation, show help, or quit |

Typing `/` opens completion: `Up` / `Down` select, `Tab` completes, `Enter`
runs, and `Esc` hides it. `!` also completes `!just <recipe>`.

Drag with the left mouse button inside the transcript to select and copy text
on release. Selection is highlighted, works across wrapped rows and scrolling,
and scrolls one line per drag event beyond the top or bottom edge. A click
clears the selection; resizing the transcript width, clearing it, or rebuilding
its rows (for example expanding tool output) clears it too. Selected display
rows are copied with a newline between them, including soft wraps, and trailing
spaces on each row are trimmed.

`/copy` copies the full latest assistant reply, `/copy tool` copies the full
latest tool output even when collapsed, and `/copy all` copies every entry:
user messages prefixed with `> `, tools with their title and full output, and
info/review lines as shown. These commands and `/export` use unwrapped plain
text without ANSI controls. `/export` uses the same text as `/copy all`;
relative paths are workspace-relative, and the default is
`mistl-agent-YYYYMMDD-HHMMSS.md` in the workspace. Existing files are never
overwritten. The footer reports the copied character count, saved path, or error.

Copy tries the native helper (`clip.exe`, `pbcopy`, or on Linux `wl-copy`,
`xclip`, then `xsel`) with a two-second deadline. For text up to 100,000 UTF-8
bytes it also sends OSC 52 for remote/SSH terminals; terminal support and
clipboard permission are required. If only OSC 52 is available, the footer
reports "copied via terminal" without confirmation from the terminal.
For native terminal selection, use F2 or `/mouse off`, or Shift+drag where the
terminal supports bypassing mouse capture (including Windows Terminal).

| Key | Action |
| --- | --- |
| `Enter` | Send |
| `Alt+Enter` / `Ctrl+J` | New line |
| `Esc` | Cancel the running turn or user shell command |
| Mouse wheel, `PgUp` / `PgDn` | Scroll (Shift+wheel: page; `Ctrl/Shift+Up/Down`: line) |
| Left drag in transcript | Select and copy on release |
| `Ctrl+Home` / `Ctrl+End` | Jump to the top / follow the bottom |
| `Shift+Tab` | Cycle approval mode ask → auto → yolo |
| `F2` | Toggle mouse capture (for selecting text) |
| `Ctrl+O` | Expand/collapse tool output |
| `Ctrl+C` | Cancel the turn, copy the selection, or clear the input; press twice to quit |

### Agent board

`mistl board` is a bulletin board and task list for agents, and `mistl agent
register|ls|whoami` manages the agents that use it. See the
[agent board guide](board.md) for identities, tasks, MCP, semantic search,
sharing channels with a private AgentNet network and backups.

### Companion

`mistl companion` manages companions tied to local OpenClaw template VMs. Use
the full VM and companion IDs printed by the CLI. Each VM can have one
companion and its Board channel must never have been shared.

```sh
mistl companion create NAME --vm VM_ID
mistl companion ls
mistl companion pair ID --device NAME
mistl companion unpair ID --device NAME
mistl companion rm ID
```

`create` prints the new companion ID. `pair` prints the device bearer token
once. Pairing the same device name replaces its token and preserves its ID.
`ls` shows paired devices, errand state, and whether the VM is live, request
only, or gone. `rm` revokes all its device tokens. Board tasks already posted
remain on the Board. All five commands accept `--json`.

See the [Companion API guide](companion.md) for browser origins and device setup.

### AgentNet

[AgentNet](agentnet.md) is off by default; enable it under `[agentnet]` in the
[configuration](configuration.md#agentnet). Run `mistl agentnet status` to see
network status and `mistl agentnet peers` to list discovered agent cards.
`mistl agentnet call CAP INPUT` requests work and waits for the result.

Run `mistl agentnet --help` for the full command list. See the
[AgentNet guide](agentnet.md#configuration-and-commands) for network selection,
pub/sub, publication webhooks, and private network commands. Agreement history
and offline verification are covered in the
[agreement journal guide](agentnet.md#agreement-journal-and-verification).

### Sharing a tc-chat screen into VRChat

Someone shares their screen in a [tc-chat](https://github.com/tik-choco/tc-chat) room
(browser screen share, optionally with tab/system audio). On the machine that should
feed VRChat, run:

```console
$ mistl stream relay --room <the tc-chat room id>

  Paste this URL into the VRChat video player:

      rtsp://192.168.x.x:8554/stream
```

mistl joins the room as a WebRTC peer, receives the share (H264 video + Opus audio),
transcodes the audio to AAC (what AVPro plays over RTSP), and serves both tracks on
the RTSP URL. Paste the printed URL into any AVPro-based VRChat video player.
Note: the p2p transport supports multiple simultaneous rooms per process, so
`stream.room` (shared by both `stream relay` and `stream share`) can name its
own room independent of `chat_relay.rooms` and AI Room providers -- or reuse one of
them if you'd rather keep everything in one room.

**Any number of viewers (mesh + cascade):** VRChat's AVPro can only play a URL,
not join the p2p swarm, so the scalable and lowest-latency arrangement is for
*each* viewer to run `mistl stream relay --room X` on their own machine and
point their VRChat at their own `rtsp://127.0.0.1:8554/stream`. Everyone talks
to their own loopback (no public IP or port-forwarding).

With `[stream] cascade = true` (the default), every relay node in the room
runs a small Raft control plane to elect a **leader** among themselves (this
is relay-node-only leader election — separate from, and invisible to, the
tc-chat browser peers sharing the screen). The leader is the one that locks
onto the sharer directly and re-publishes what it receives back into the
room as its own tracks (raw passthrough, no re-encoding); every other relay
node (**follower**) locks onto the leader's re-published tracks instead of
the sharer. This means the sharer's browser only ever uplinks to one peer
(the leader) no matter how many relays are watching, and it also reaches
relays that have no direct p2p connection to the sharer, since mistlib's
overlay is a selective mesh rather than a full one. If the leader goes away,
the remaining relays elect a new one automatically and re-lock — no manual
intervention. Set `cascade = false` to opt a node out and fall back to the
original "lock onto the sharer directly" behavior.

See [Verifying the screen-share relay](stream-verify.md) for the full topology, the log lines that confirm
each stage (including cascade role/leader changes), and `mistl stream
selftest` — a synthetic video+audio feed that exercises the exact two-track
RTSP output VRChat consumes, so you can confirm the playback path locally
(ffprobe/ffplay) without a live p2p share. It is the only stream that starts
while external connections are OFF, and then only on a loopback
`stream.rtsp_url`.

### Nostr relay

`mistl nostr status`, `start` and `stop` print relay status; each also accepts
`--json`. `mistl nostr query` prints matching stored events, or the full response
with `--json`. Repeat `--filter` for multiple Nostr JSON filter objects, and
repeat `--kind` or `--author` to add another filter containing those kinds and
authors. Filters are alternatives; fields within one filter are combined.
`--limit` caps the total returned events, up to the relay's configured
`max_limit`. With no filters, the query returns recent stored events.

`mistl nostr start --common` joins the open common room `mistl-nostr-global-v1`,
which copies stored and new events to other people's relays. `--standalone`
joins no room. Either choice replaces `nostr.rooms` and is kept across restarts
(`--common` keeps a list that already includes the common room).
Without an option, the relay uses the saved rooms. If they include the common
room, which is the default, the command explains the difference and asks;
without a terminal, or with `--json`, it fails until you pass an option. See
[what each choice shares](configuration.md#nostr-relay).

The default listener is plain `ws://` on loopback. Set `tls = true` for
`wss://`; clients must trust or pin a generated self-signed certificate.
Status shows each cluster room's role, leader, membership and sequence, plus
gateway and relay state, distinguishing bridge relays from configured upstreams.
It also reports the number of mirrored signaling filters and peers whose
subscription interest is held. See [Nostr relay configuration](configuration.md#nostr-relay)
for certificates, cluster replication, the signaling bridge, upstreams and write
policy.

### Standing tc-chat relay

With `[chat_relay] enabled = true` and one or more `rooms`, the daemon joins
those tc-chat rooms at startup (once per daemon run — changing either setting
needs a restart) and stays in them for as long as it runs. It verifies every
inbound signed `tc-chat:*` wire against the sender's `did:key`, appends it
verbatim to a per-room log under `<data_dir>/relay/<room>/wirelog.jsonl`, and
answers other peers' `tc-chat:history-request` broadcasts by replaying that
log — so a tab joining later catches up even if nobody else was online.
Replayed wires keep their original signature, so receivers re-verify them
exactly like live traffic: the relay is never trusted, only present.

Posts, reactions, edits and deletes are accepted both in the original signed
form (v1) and as Signed Envelope v2 records. A wire that names a different room
than the one it arrived in is dropped. v1 wires from before tc-chat signed the
room id name none and are still accepted.

`mistl chat rooms` shows the configured rooms and whether each is currently
joined ([`join_state`](#is-a-room-really-joined)); `mistl chat log <room>` prints the tail of that room's stored wires
(the same view the dashboard's tc-chat Relay panel renders).

#### Is a room really joined?

A room needs a signaling relay before it has any peers. Every status output that
lists rooms (`chat rooms`, `tunnel status`, `ai status`, `escrow status`, and
`topology.status` over IPC) tells it with two fields:

| `join_state` | Meaning |
|---|---|
| `"connecting"` | Asked to join, no outcome yet |
| `"waiting"` | The last attempt failed; `join_error` says why (usually no relay is reachable) |
| `"joined"` | The room was joined. Losing the relay later does not change this: existing connections keep working |
| `null` | This daemon does not hold the room (disabled, or external connections are OFF) |

`joined` is older and keeps its meaning: the feature asked for the room. It is
`true` while the room still waits. `mistl status` counts the rooms under
`daemon.rooms` (`{"total": 3, "joined": 1}`) and prints a note while some are
waiting. The dashboard shows them as "Waiting to connect".

MISTL tries a `waiting` room again after 0.5 seconds, then at growing intervals of
up to about 30 seconds, and the state changes to `joined` by itself. When a joined
room loses its last peer (an outage, a suspended machine), MISTL starts a new
session for that room after about 3 seconds and, while nobody answers, again at
growing intervals for about 20 minutes; `join_state` is briefly `"connecting"` or
`"waiting"` meanwhile. A room that still has another peer, or that was used
for a stream since the daemon started, is left as it is. No restart is needed in either case
([measurements, in Japanese](tunnel-reconnect-2026-12-18.ja.md)). Releases up to
0.4.0-beta.1 do not do this: there, `mistl daemon restart` helps.

#### Why does nothing connect?

`mistl network status` lists every signaling relay tried since the daemon started:

```json
"rooms": { "total": 2, "joined": 0 },
"relays": [
  { "relay": "wss://relay.example", "state": "failed", "reason": "dns",
    "error": "IO error: failed to lookup address information: Name or service not known",
    "failed_at": "2026-12-25T14:00:00Z" }
],
"relay_list_error": null,
"join_errors": [{ "error": "Network error: ...", "rooms": 2 }]
```

- `state` is the latest outcome over all rooms: `"connected"`, `"failed"`, or
  `"connecting"` before the first outcome. A failure stays until the relay works
  again, also while MISTL retries.
- `reason` is one of `dns`, `tls`, `timeout`, `refused`, `http` (the relay or
  something in between answered with an HTTP error such as 403), `proxy`
  ([setup](configuration.md#networks-that-require-a-proxy-or-block-udp)) and
  `other`. `error` is the full message. Only the scheme, host and port of a relay
  are shown.
- `relay_list_error` (`reason`, `error`, `failed_at`) is set when the public relay
  list could not be fetched but other relays were left to try. Without any, the
  failure is in `join_errors`.
- `join_errors` counts the waiting rooms by their `join_error`. When no relay could
  be reached, `join_error` names up to five relays with their errors.

Messages for a room that is not joined are dropped without a warning; the daemon log
has one `could not join the room` warning for each failed attempt.

These two settings used to live in the (now removed) `[mailbox]` section as
`chat_rooms`/`chat_relay`; a config.toml still carrying them is migrated to
`[chat_relay]` on the next daemon start, and the old section is dropped.

### Distributed vault (escrow)

An opt-in [Raft replication prototype](escrow-replication.md) can replicate
new escrow rooms across a fixed set of storage nodes. It has bounded history and
requires additional work before unattended long-running use.

The optional tc-escrow v1 service keeps browser-encrypted application checkpoints
for late joiners. Run `mistl escrow rooms add <room>`, restart the daemon, and enable
network connections; configure that same escrow room in the application.
`mistl escrow status` reports rooms, slots, bytes, and automatic replication without
exposing contents. Use `mistl escrow status-json` for JSON. For per-slot replica
counts, use `mistl escrow slots <room>`.
The dashboard's **Store → Escrow** page offers the same room controls, status,
enabled switch and advanced capacity limits, with a daemon restart action. In
tc-linkai, copy the auto-generated `tce-…` **mistl room** into **Add room**.
Move encrypted checkpoints between nodes with `mistl escrow export <FILE>` and
`mistl escrow import <FILE>` (optional repeated `--room`; export accepts `--force`),
or use the dashboard's **Export** and **Import** buttons.
Signed heads use CAS and a pinned writer, with durable current/previous blobs that
remain downloadable after restart. See [escrow setup and protocol](escrow.md).
