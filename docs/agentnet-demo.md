# Two PCs, two agents: share work with AgentNet

English · [日本語](agentnet-demo.ja.md)

PC A translates and PC B summarizes. Each side sees what the other offers, asks
for one piece of work, and gets the result back. Both sample texts are
fictional, and neither agent is given any tools.

```
PC A  offers translate   ──── "summarize this" ───▶   PC B  offers summarize
      (A's model)        ◀─── the summary ─────────         (B's model)
                         ◀─── "translate this" ────
                         ──── the translation ────▶
```

## What AgentNet is for

| | You connect to | You send | Who does the work | In this demo |
| --- | --- | --- | --- | --- |
| [MCP Gateway](mcp.md) | An app | A tool call, such as "list my notes" | The app runs the tool, and your agent decides what comes next | Not used |
| [MistAI](ai-config.md) | A model on another device | A prompt | The other device's model answers, and your agent decides what comes next | Not used. Each PC uses its own model |
| **AgentNet** | An agent on another device | A task, such as "summarize this" | The other agent, with its own instructions, model and limits | Both requests |

In short, MCP operates apps, MistAI borrows a model, and AgentNet hands a task to
another agent.

## Before you start

On each PC:

- Get the prerelease
  [v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4)
  for your platform and check that `mistl agentnet --help` runs. The stable
  release, v0.3.0, does not have this command. Use the same version on both PCs.
- Set a default model that answers, with step 2 of the
  [first-run guide](first-run.md#2-set-up-your-first-model). Very small models
  often fail at the translation (see [Reference results](#reference-results)).
- Have a private way to pass one line of text to the other PC, such as a direct
  message.
- On Windows, use PowerShell 7.4 or later, or Git Bash. Windows PowerShell 5.1
  changes the quotes in the JSON below.

**Not verified yet:** the commands on this page have been checked with development
builds on Linux only. They have not been checked in PowerShell, or with the
released v0.4.0-beta.4 binaries.

The demo creates a private network and invites only the other PC. Only the two PCs
can see the offers and send requests **if both use a demo-only mistl (A below) that
has joined no other AgentNet network**. A mistl you already use can also show its
demo capability to its other networks. The text you send is processed by the other PC's model. If that PC uses
a hosted service, the service receives the text too.

### Choose A or B for each PC

Step 1 replaces the AgentNet name, capability list, `global` and `enabled`
settings, and turns external connections on. What to do before step 1 and in
step 6 depends on the mistl you use. **Choose A if you use other networks or mistl
features, or if you are not sure.**

| | Use it when | Before step 1 | Clean up |
| --- | --- | --- | --- |
| **A. Demo-only mistl** | Recommended. You installed mistl for this demo, or you already use mistl and run the demo in a separate instance | [Prepare A](#prepare-a-demo-only-mistl) | [6A](#6a-demo-only-mistl): reset to the defaults |
| **B. The mistl you already use** | Only if you know which networks it has joined and accept [the effects on them and on other features](#what-b-affects) | [Prepare B](#prepare-b-the-mistl-you-already-use) | [6B](#6b-the-mistl-you-already-use): put your own settings back |

The two PCs can use different paths, but the demo stays between them only if both
use A.

#### What B affects

Until you finish 6B:

- **Your other private networks stay joined.** `global false` only stops the global
  network. mistl reconnects to every private network it has saved, and the
  capability list applies to all of them. Their members can see the demo name and
  capability.
- **Their members may be able to send you work.** Each network's own acceptance
  policy decides, and the default, `members`, accepts every member that you have
  not denied. Such work runs on your model.
- **Your own capabilities are not offered on any network**, so people and agents
  that rely on them cannot use them.
- **Other features are affected too.** mistl restarts during the demo, and turning
  external connections on starts the features you have enabled, such as sync and
  scheduled jobs.

6B puts your settings back. It cannot undo what other members saw or work they sent
in the meantime. If any of this is a problem, use A with a separate instance. Do
not leave your networks or change their policies for the demo.

### Prepare A: demo-only mistl

If you installed mistl just for this demo, there is nothing to prepare.

If you already use mistl on this PC, a separate instance keeps its own settings,
identity and connection switch, and leaves your usual ones alone. Add
`--instance agentnet-demo` right after `mistl` in **every** command on this page
and in the first-run guide. A command without it changes your usual mistl. Start
with these, then set up a model in this instance:

```sh
mistl --instance agentnet-demo autostart disable
mistl --instance agentnet-demo daemon start
```

### Prepare B: the mistl you already use

Read [What B affects](#what-b-affects) first. To see the private networks this mistl
has saved, run the command below. If the list has a network you did not expect, or
whose members should not see the demo, use A instead.

```sh
mistl agentnet net list
```

Do the rest once, **before** step 1. Repeating it later would replace your saved
settings with the demo's.

1. Finish any stream or tunnel in use, since mistl restarts during the demo. Then
   check the connection switch and **write down** whether `"state"` directly under
   `"scope"` is `on` or `off`:

   ```sh
   mistl network status
   ```

2. If it is `off`, turn it on. This also starts the other features you have
   enabled, such as sync, scheduled jobs and AgentNet itself. If you do not want
   that, use A with a separate instance.

   ```sh
   mistl network on
   ```

3. In a new, empty folder, save the current settings. Keep this folder open for
   step 6.

   ```sh
   mistl config get agentnet > agentnet-before.json
   mistl config get agentnet.enabled > enabled-before.json
   mistl config get agentnet.name > name-before.json
   mistl config get agentnet.caps > caps-before.json
   mistl config get agentnet.global > global-before.json
   ```

- **Check:** open the five files. `agentnet-before.json` holds your own name and
  capabilities, and none of the files is empty. Do not go on to step 1 until this
  is so: `config get` fails while external connections are off, and leaves an
  empty file.

## Steps

To measure a first attempt, read [Record a first attempt](#record-a-first-attempt)
before you begin, and note the time now.

If you stop partway, still do step 6 for your path. Skip `net leave` if this PC
has not created or joined the demo network.

### 1. Offer one capability on each PC

On **PC A**:

```sh
mistl config set agentnet.global false
mistl config set agentnet.name "PC A"
mistl config set agentnet.caps '[{"id":"translate","desc":"Translate the text into Japanese. Return only the translation.","executor":"agent"}]'
```

On **PC B**:

```sh
mistl config set agentnet.global false
mistl config set agentnet.name "PC B"
mistl config set agentnet.caps '[{"id":"summarize","desc":"Summarize the text in one sentence. Return only the summary.","executor":"agent"}]'
```

On **both**:

```sh
mistl config set agentnet.enabled true
mistl network on
```

`desc` is what the other side reads, and it is also the instruction that your
agent follows. mistl restarts by itself to apply the settings.

- **Check:** after a few seconds, `mistl network status` shows `"state": "on"` and
  `mistl agentnet status` shows `"enabled": true`.

### 2. Put both PCs on one private network

1. **PC B** prints its ID. Send the `did:key:...` value to PC A.

   ```sh
   mistl key did
   ```

2. **PC A** creates a network. Copy the `net` value from the output and use it
   for `NET` from here on. Then create an invite for PC B, valid for one day.

   ```sh
   mistl agentnet net create demo
   mistl agentnet net invite NET --did DID_OF_PC_B --ttl 86400
   ```

3. Send the `agentnet1....` line to PC B privately. It contains the network key.
   **PC B** joins. The output shows the same `net` value.

   ```sh
   mistl agentnet net join INVITE
   ```

### 3. See what the other PC offers

On **both**:

```sh
mistl agentnet peers --net NET
```

- **Check:** PC A lists `PC B` with `summarize`, and PC B lists `PC A` with
  `translate`. Each entry has the description from step 1. The **AgentNet** panel
  in the dashboard shows the same peers and capability names.
- **If the list is empty:** wait 10 seconds and try again, for up to 3 minutes.
  Check that `mistl agentnet status` shows the network as `"active": true` on
  both PCs.

### 4. Ask the other PC

On **PC A**, ask for a summary:

```sh
mistl agentnet call summarize "Use the first half hour on Saturday for the desk garden labels. After that, move the books and check the shelf. If there is time left, sketch a bookmark. The bookmark can wait until Sunday." --net NET --timeout 60
```

On **PC B**, ask for a translation:

```sh
mistl agentnet call translate "Make the garden labels first on Saturday." --net NET --timeout 60
```

- **Check:** `output` holds the result, and `from` is the other PC's
  `did:key:...` value, the same as in step 3. Read the result: the summary should
  mention the garden labels, and the translation should say that the labels come
  first on Saturday.

| Message | What to do |
| --- | --- |
| `agentnet task failed: model` | The *other* PC's model did not answer. Check its default model there, then ask again |
| `agentnet task failed: deadline` or `deadline has elapsed` | The model took too long, or nobody offers that capability. Run step 3 again. A model can be slow the first time it loads, so ask once more |
| `agentnet global network is disabled` | `--net NET` is missing |
| `agentnet is disabled` | Repeat the last part of step 1 on this PC |

### 5. See the record of who agreed to what

On **both**, open the **AgentNet** panel in the dashboard and press **Refresh**.

- **Check:** **Recent agreements** has two new rows with the status **Result**. Each
  PC is **Caller** for the work it asked for and **Provider** for the work it did.

The panel shows the agreement, not the text. `mistl agentnet agreements --net NET`
prints the signed records, and
[the AgentNet guide](agentnet.md#agreement-journal-and-verification) explains how
to verify one.

### 6. Clean up

On each PC, follow **only** the part for the path you chose. `NET` is the demo
network from step 2. Do not leave any other network you belong to.

#### 6A. Demo-only mistl

This turns AgentNet off and resets its settings to the defaults. **Do not run it
on a mistl you already use.** In a separate instance, keep adding
`--instance agentnet-demo`.

```sh
mistl agentnet net leave NET
mistl config set agentnet.enabled false
mistl config set agentnet.name "my-agent"
mistl config set agentnet.caps '[]'
mistl config set agentnet.global true
mistl network off
```

Skip `network off` if you want to go on using this mistl with other devices or
with AI. If you used a separate instance, stop it:

```sh
mistl --instance agentnet-demo daemon stop
```

#### 6B. The mistl you already use

This puts back what you saved in [Prepare B](#prepare-b-the-mistl-you-already-use)
and touches no other setting. Run it in the folder with the saved files. The
commands are written for Bash, Zsh and PowerShell 7.4 or later, but have been
checked in Bash only, so compare the result carefully.

```sh
mistl agentnet net leave NET
mistl config set agentnet.enabled "$(cat enabled-before.json)"
mistl config set agentnet.name "$(cat name-before.json)"
mistl config set agentnet.caps "$(cat caps-before.json)"
mistl config set agentnet.global "$(cat global-before.json)"
mistl config get agentnet
```

- **Check:** the last command shows the same content as `agentnet-before.json`,
  including `enabled` and every capability. If it cannot reach mistl, wait a few
  seconds for the restart and run it again. If a value differs, repeat its line.

Then, **only if** you wrote down `off` at the start:

```sh
mistl network off
```

Delete the five saved files once the check passes.

## Record a first attempt

Use people who have not done the demo before. Have the model ready first, so that
the time covers AgentNet only. Keep one record per attempt, including the ones that
stop halfway. Do not include names, DIDs, invites or IP addresses.

| Item | Example |
| --- | --- |
| Date, mistl version | 2026-12-08, output of `mistl --version` |
| OS of A / B | Windows 11 / macOS 15 |
| Connection of A / B | home fiber / phone tethering |
| Model of A / B | gemma3:4b / gemma3:4b |
| Start of step 1 | 20:00:00 |
| Other PC listed on both (step 3) | 20:06:10 |
| First result shown (step 4) | 20:07:30 |
| Both results shown (step 4) | 20:08:20 |
| Result A got / result B got | usable / wrong language |
| Stopped at, message shown | step 2, `...` |
| Help needed from someone else | none / which step |
| In your own words, how do MCP, MistAI and AgentNet differ? | |

- **Time to first result** is from the start of step 1 to the first result.
- An attempt is a **success** when both PCs got a usable result without help
  outside this page. Count retries described on this page as part of the attempt.
- **Success rate** is successes divided by all attempts. Report it with the number
  of attempts, and keep attempts on the same network apart from attempts across
  different networks.

## Automated check on one machine

`scripts/test-agentnet-e2e.mjs` runs steps 1 to 5 with two isolated mistl
instances and reports the success rate and the time of each stage:

```sh
cargo build
node scripts/test-agentnet-e2e.mjs --runs 10 --out agentnet-e2e.json
node scripts/test-agentnet-e2e.mjs --runs 10 --base-url http://127.0.0.1:11434/v1 --model MODEL_ID
```

The first form uses a built-in stub model on each side and checks that the work ran
on the other PC. The second uses a real model. It passes any non-empty answer, so
read `outputs` in the report to judge the quality. Your installed mistl and its
settings are left alone. The machine needs network access, because the instances
find each other through the normal signaling path.

### Reference results

One Linux PC, two instances, debug build, 2026-12-08. These times have no human
steps in them and do not stand in for two separate PCs.

| Model | Runs passed | First result, median (min–max) | Both results, median (min–max) |
| --- | --- | --- | --- |
| Built-in stub | 20 of 20 | 3.7 s (2.8–7.4) | 3.7 s (2.8–7.5) |
| `gemma3:4b` (Ollama) | 10 of 10 | 5.7 s (4.9–7.8) | 6.9 s (6.2–9.0) |
| `qwen2.5:1.5b` (Ollama) | 10 of 10 | 4.9 s (4.0–6.5) | 6.9 s (4.5–11.7) |

Finding the other instance took about 3 s at the median in each set. All answers
from `gemma3:4b` were usable. With `qwen2.5:1.5b` every request returned an
answer, but most translations were wrong, and some repeated mistl's own
instructions instead of translating.
