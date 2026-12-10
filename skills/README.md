# MISTL skills for AI agents

Instructions that let a coding agent install and operate `mistl` without the web dashboard. Each
directory is one skill in the [Agent Skills](https://agentskills.io) format: a `SKILL.md` with
`name` and `description` front matter.

| Skill | Use it when |
| --- | --- |
| [mistl](mistl/SKILL.md) | Installing mistl, running an isolated instance, sharing files, ports, models or a task board between machines, or serving the board over MCP |

To install, copy the skill directory into the directory your agent reads skills from, for example
`.claude/skills/` (Claude Code) or `.agents/skills/` in your project. Copy it from the same
release tag as the `mistl` you run. To add P2P networking inside your own app, use
[MistLib](https://github.com/tik-choco-lab/mistlib) and its skills instead.

The skill points to the CLI help and [docs/](../docs/) rather than repeating them. `cargo test
agent_docs` checks that every `mistl` command named in the skill and in [llms.txt](../llms.txt)
exists in the CLI of the same commit, and that their links to this repository resolve.

[llms.txt](../llms.txt) is the short, single-file summary for agents that do not load skills.
