# Use your own data on your PC in 15 minutes

English · [日本語](first-run.ja.md) · [简体中文](first-run.zh.md)

Store three fictional notes, use the Agent to summarize them, then recover the
notes and summary after restarting the daemon. Get `mistl` as described in
[Install](../README.md#install), put it on `PATH`, and check that
`mistl --version` runs. If `mistl install` added it, open a new terminal first.
You also need a copy of this repository at the same version as this guide (it
has the sample notes and scripts) and a running OpenAI-compatible endpoint with
a chat model ready to use. For Ollama, have a model installed before you start.
A hosted endpoint needs its own HTTPS base URL, model ID, and API key.

Run the numbered steps in the same sh session from the repository root, or
use the [non-interactive scripts](#non-interactive-scripts). On Windows, use an
sh such as Git Bash for the numbered steps, or run the PowerShell script with
PowerShell 7.4 or later. The walkthrough creates a separate instance and uses only
the sample notes. With a loopback endpoint, model requests stay on your PC.
A hosted provider receives the fictional notes you ask the Agent to summarize.

## 1. Store the fictional notes (4 minutes)

```sh
demo=$(mktemp -d "${TMPDIR:-/tmp}/mistl-first-run.XXXXXXXX")
mkdir "$demo/notes"
cp examples/first-run/*.md "$demo/notes/"
printf 'first-run files: %s\n' "$demo"
first_run() { mistl --instance first-run --state-dir "$demo/state" --no-tray "$@"; }

first_run autostart disable
first_run daemon start
first_run network status
cd "$demo/notes"
garden_cid=$(first_run store put desk-garden.md)
reading_cid=$(first_run store put reading-corner.md)
weekend_cid=$(first_run store put weekend-plan.md)
printf '%s\n' "$garden_cid" "$reading_cid" "$weekend_cid"
```

**Expected output.** Daemon startup prints status and a dashboard URL. Network
status shows `"state": "off"`. Each `store put` prints one CID, an identifier
starting with `b`. Keep all three in this shell for retrieval later.

**If you get stuck.** Check `mistl --version`, run `first_run daemon status`, and
check that the three Markdown files are in the current directory. If the daemon
is already running for this directory, continue after `daemon status` responds.
Use `store put` for these notes. It works with external connections off.

**If you closed the shell.** From the repository root, set `demo='...'` to the
printed `first-run files` path and run the `first_run() { ... }` line again.
`first_run store ls` lists each CID with its filename, so set `garden_cid=...`
and the others again before you continue.

## 2. Connect your model (4 minutes)

Replace `<model-id>` in both commands with the exact model ID your endpoint
serves. For Ollama, that is the `NAME` column of `ollama list`. For other
services, it is an `id` returned by `/models` under the base URL.
The example uses Ollama's loopback address. For another provider,
change the base URL to its OpenAI-compatible base, such as one ending in `/v1`.
This replaces the provider list only in the walkthrough instance.

```sh
first_run config set ai.providers '[{"id":"first-run-http","label":"First run","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["<model-id>"]}]'
first_run config set ai.default_ref '{"provider_id":"first-run-http","model":"<model-id>"}'
```

If your provider requires a key, open the dashboard URL printed in step 1.
In **AI → Connections**, open the **First run** card, enter your key in
**API key**, and press Enter. The provider settings are described in the
[AI configuration reference](ai-config.md#user-configuration).

MISTL's external connection switch also gates local AI. Turn it on now. The
switch briefly restarts this instance and permits its configured network
services to run. The second line below checks `daemon status` every second
until `network.state` is `on`. If it has not returned after 30 seconds, press
Ctrl+C and check `first_run daemon status`.

```sh
first_run network on
until first_run daemon status 2>/dev/null | grep -q '"state": "on"'; do sleep 1; done
first_run network status
```

```sh
first_run ai serve start
first_run ai status
```

**Expected output.** Both configuration commands report `"saved": true`.
Once the connection switch is on, `ai serve start` reports `"serving": true`
and a loopback `listen` address. `ai status` shows that address as the
`serving` value. The isolated instance can use a different port from the
default instance. The Agent discovers it automatically.

**If you get stuck.** If status reports `restarting` or the daemon briefly
doesn't respond, wait and retry `daemon status`. If serving is `null`, check
that the switch is on and rerun `ai serve start` to see any bind error. For a
failed model call, check that the upstream is running, the base URL is correct,
and the model ID and any required key are valid. `ai status` confirms the
local listener. The next step checks the model connection.

## 3. Summarize and store the result (3 minutes)

```sh
first_run agent --approval ask -p 'Use read_file to read desk-garden.md, reading-corner.md and weekend-plan.md. Summarize the plans in three Markdown bullets and include the first Saturday task. Return only the summary.' > "$demo/summary.md"
cat "$demo/summary.md"
```

Once you see the summary, save it and keep its CID.

```sh
summary_cid=$(first_run store put "$demo/summary.md")
printf '%s\n' "$summary_cid"
```

**Expected output.** `summary.md` contains the Agent's Markdown response,
including the plan to make new garden labels first. `store put` prints the
summary's CID. Tool activity and model errors appear in the terminal.

**If you get stuck.** Check that the current directory contains the three
notes, then read the Agent's error and recheck step 2. If the model struggles
to call `read_file`, retry with `--tool-mode prompt` or a chat model with tool
support. Store the summary after you see a usable answer.

## 4. Restart, recover, and ask again (4 minutes)

```sh
first_run daemon restart
first_run store ls
first_run store get "$garden_cid" --output "$demo/restored/desk-garden.md"
first_run store get "$reading_cid" --output "$demo/restored/reading-corner.md"
first_run store get "$weekend_cid" --output "$demo/restored/weekend-plan.md"
first_run store get "$summary_cid" --output "$demo/restored/summary.md"
cmp "$demo/summary.md" "$demo/restored/summary.md"

cd "$demo/restored"
first_run agent --approval ask -p 'Use read_file to read the restored summary.md and weekend-plan.md. What is the first Saturday task? Answer in one sentence.'
```

**Expected output.** `daemon restart` waits and reports `"restarted": true`
with the new PID. `store ls` shows the four CIDs, filenames, sizes, and
timestamps. Each `store get` reports `saved ... to ...` and creates the
`restored` directory if needed, and `cmp` is silent
when the summary matches. The new Agent session answers that the garden
labels come first on Saturday.

**If you get stuck.** Check `first_run daemon status` if the restart times
out. Check the instance and match each CID to its filename in `store ls` if
a file is missing. If the Agent fails, check `first_run ai status` and run
`first_run ai serve start` again if `serving` is `null`.

## Optional. Ask about a fictional note in tc-note

Create a fictional note in tc-note and run `first_run mcp pair`. Paste the
code into **Settings → Agent tools** in the app and approve the origin and
catalog in the terminal. Then run these commands.

```sh
first_run mcp status
first_run agent --mcp --mcp-allow tc-note --approval ask -p 'Use the tc-note read-only tools to list the titles of the fictional notes.'
```

**Expected output.** `mcp status` lists `tc-note` as connected with read-only
tools available. The Agent returns the note titles.

**If you get stuck.** Keep tc-note open and check the connection and catalog
in `mcp status`. After a daemon restart, unpair in the app and pair again.
See the [MCP pairing guide](mcp.md#pair-a-browser-provider).

When you finish the manual walkthrough, run `first_run daemon stop`. The
files stay in `$demo`. If you used a hosted key, the instance keeps it in its
configuration. Clear the key or remove the demo directory when you are done
with the example files. After stopping the daemon, `cd` back to the repository
root and run `rm -rf "$demo"` to remove everything, including the instance state.

## Non-interactive scripts

Set your endpoint and exact model ID, then run the script from the repository
root. The sh version needs Python 3 and the PowerShell version needs 7.4 or
later.

```sh
export MISTL_FIRST_RUN_BASE_URL='http://127.0.0.1:11434/v1'
export MISTL_FIRST_RUN_MODEL='<model-id>'
sh scripts/first-run.sh
```

```powershell
$env:MISTL_FIRST_RUN_BASE_URL = 'http://127.0.0.1:11434/v1'
$env:MISTL_FIRST_RUN_MODEL = '<model-id>'
pwsh -NoProfile -NonInteractive -File scripts/first-run.ps1
```

If your provider requires a key, supply it through `MISTL_FIRST_RUN_API_KEY`
using your usual secret-loading method. Each script writes settings for a
fresh instance, stores the notes while external connections are off, then
enables connections for the Agent steps. It compares all four restored files
with the originals and stops the daemon at the end. The printed directory
contains the CIDs, the summary, the recovered files, the follow-up answer,
and the instance state. Keep that directory private if it contains a key.
On a failure, check the terminal output and the daemon log in that directory.
