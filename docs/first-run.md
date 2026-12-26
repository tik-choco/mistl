# First-run guide

English · [日本語](first-run.ja.md) · [简体中文](first-run.zh.md)

> **Prerelease only.** The model setup card and `mistl diag` are not in
> the stable release, v0.3.0. With that release, follow
> [Try the stable release](try-stable.md) instead.

Start the daemon, set a default model, and check each feature on its own.
Get the prerelease
[v0.4.0-beta.4](https://github.com/tik-choco/mistl/releases/tag/v0.4.0-beta.4)
for your platform, use that binary as `mistl`, and check that
`mistl diag --help` runs. For AI you also need a running
OpenAI-compatible endpoint with a chat model. Skip step 2 if you do not use AI.
To chat without another server, see [Local AI](lm.md).

## 1. Start the daemon

```sh
mistl daemon start
```

Open the URL on the last line, after `dashboard:`. Later, `mistl ui` opens the
dashboard again. To keep a trial apart from your usual instance, add
`--instance <name> --state-dir <empty directory> --no-tray` after `mistl` in
every command.

External connections start **OFF**. Storage and the dashboard work on this PC
alone. Chat, tunnels, the AI network and sharing with other PCs need them ON:
use the **External connections** switch at the top of the dashboard, or
`mistl network on`. The instance restarts briefly when you switch.

To let others recognize you, set a display name under **Overview → Profile**,
or run `mistl profile set display_name <name>`.

## 2. Set up your first model

Open **AI → Tasks**. The **Set up your first model** card appears while no
default model is set.

1. Under **Add a connection**, press **+ Add connection**. Enter a name and
   the **Base URL**. For Ollama on this PC, use `http://127.0.0.1:11434/v1`.
   For a hosted service, also enter its API key. Then press **Add**.
2. If the card shows **External connections are OFF**, turn on the **External
   connections** switch at the top of the page and wait until it shows ON. The
   instance restarts briefly. AI needs this even for a model on the same PC.
3. Under **Choose a model**, select a model and press **Use this model**.

**Can't reach** means the server isn't running or the base URL is wrong.
**… its model list is empty** means no model is installed or loaded there. Fix
it and press **Retry**, or type the exact ID under **Model ID**.

The same from the command line (replace `<model-id>`; this replaces the
provider list of the instance):

```sh
mistl config set ai.providers '[{"id":"local","label":"Local","base_url":"http://127.0.0.1:11434/v1","api_key":"","enabled":true,"models":["<model-id>"]}]'
mistl config set ai.default_ref '{"provider_id":"local","model":"<model-id>"}'
mistl network on
```

Enter API keys in the dashboard so they stay out of your shell history. See the
[AI configuration reference](ai-config.md#user-configuration) for all settings.

## 3. Check each feature

Open **Diagnostics** and press **Run check** on the feature you want to check,
or use the command line. The checks do not depend on each other.

| Check | Command | What it does |
| --- | --- | --- |
| Storage | `mistl diag storage` | Writes, reads back and deletes one small random block. Works with external connections OFF |
| AI inference | `mistl diag ai [--model <id>]` | Sends one short fixed message to the default or given model. A hosted service may charge for it |

A failed check shows the reason and the underlying error. The command prints
the result as JSON and exits with a non-zero status if the check failed. For
more detail, turn on **Developer mode** in **Diagnostics** to see the daemon's
debug logs.

## Next steps

- Store and retrieve files: [CLI reference](cli.md)
- Use the model from other apps: `mistl ai serve start`
  ([local API](ai-config.md))
- Work with files and tools in a terminal: [`mistl agent`](cli.md#terminal-ai-agent)
- Share a local port with another PC: `mistl tunnel invite <port>`
  ([tunnel invite links](tunnel-invite.md))
- Publish a static site or game: `mistl upload ./dist` ([web sites](web.md))
