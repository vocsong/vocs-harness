# Instructions, skills, commands and subagents

All of these are Markdown files. They have the same format as in Claude Code, and `vh` finds the ones
that you already have.

## Where the files are

| Folder | For |
| --- | --- |
| `~/.claude/` | you, shared with Claude Code |
| `~/.vocs-harness/` | you |
| `.claude/` and `.vocs-harness/` in the project | everyone who works on the project |

`vh` looks into the last two in every folder from the root of the project to the one where you start
it. If two files have the same name, the one further down the list wins, and among project folders the
closest one. `"compat": { "claude": false }` in the [settings](settings.md) leaves out the `.claude`
folders.

`/reload` reads everything again in a running session.

## Instructions

What the agent should always know: how to build and test, conventions, what to leave alone. `/init`
lets the agent write a first version.

| File | |
| --- | --- |
| `~/.vocs-harness/AGENTS.md` | for all your projects. If there is none, `~/.claude/CLAUDE.md` |
| `AGENTS.md`, or else `CLAUDE.md` or `.claude/CLAUDE.md` | for the folder that it is in, and everything below |
| `AGENTS.local.md`, or else `CLAUDE.local.md` | the same, but only for you. Leave it out of git |

The files from the root of the project down to the working folder are read at the start. Those of
folders further down come in when the agent goes there.

A line `@docs/style.md` includes another file. In a project that you do not trust, that only works for
files of the project. `--no-instructions` leaves all of this out for one run.

## Skills

A skill is a set of instructions for one kind of task. The agent sees its name and description, and
reads the rest when it needs it. That way, you can have many of them without filling the context.

Save this as `.vocs-harness/skills/release/SKILL.md`:

```markdown
---
name: release
description: How to publish a new version. Use it when the user wants a release.
---

1. Run `scripts/check.sh`.
2. Write the changes since the last tag into CHANGELOG.md.
3. Run `scripts/publish.sh`; it is in the folder of this file.
```

The folder can hold scripts and other files for the skill, and the agent may read them without asking.

You can start a skill yourself with `/release`, or with `/skill:release` if something else has that
name. With `disable-model-invocation: true`, only you can. `/skills` shows all of them.

## Commands

A command is a prompt that you send often. `.vocs-harness/commands/review.md`:

```markdown
---
description: Reviews the changes on this branch
argument-hint: "[what to look at]"
---

Review the changes on this branch against main. Look for mistakes first, then for anything that could
be simpler. In particular: $ARGUMENTS
```

`/review error handling` sends it. `$ARGUMENTS` (or `$@`) stands for everything after the name, `$1`,
`$2` and so on for single words. If the text has none of these, the arguments go behind it. A file in
a subfolder, such as `commands/db/migrate.md`, becomes `/db:migrate`.

## Subagents

The agent can give a task to a subagent, which works in a context of its own and answers with one
message. That keeps long searches out of the main conversation, and several can work at the same time.
They have the same permissions, and their questions reach you as usual.

| Type | |
| --- | --- |
| `general` | can do everything except starting further subagents and asking you questions |
| `explore` | looks around without changing anything |

For a type of your own, write `.vocs-harness/agents/tester.md`:

```markdown
---
name: tester
description: Writes and fixes tests. Use it after a change to the code.
tools: Read, Edit, Write, Bash
model: sonnet
---

You write tests for this project. Cover what can go wrong, not every line. Run them before you answer.
```

`tools` limits what it can use; without it, a subagent has all tools. `model` is another
[model](models.md#choosing-one) for it; `inherit` or nothing means that of the main agent. The text is
its system prompt. `/agents` shows all types.

Six subagents can work at once, and a session can start a hundred. The
[setting](settings.md#all-settings) `subagents` changes that.

## Tools

| Tool | |
| --- | --- |
| `read`, `write`, `edit` | files; `read` also shows images |
| `bash`, `jobs` | commands, and those that run in the background |
| `grep`, `glob` | search in files and for files |
| `web_fetch` | get a web page. With Claude models, a web search comes with it |
| `agent` | start a subagent |
| `ask_user`, `exit_plan` | ask you a question, present a plan |
| `mcp` | use the tools of [MCP servers](mcp.md) |

`--tools`, `--exclude-tools` and the setting `tools` choose among them. `minimal` stands for `read`,
`write`, `edit` and `bash`. The names of Claude Code work as well, `mcp__github` offers one MCP server,
and tools of [extensions](extensions.md) have the names that those give them.

A conversation keeps the tools that it began with. New ones come in after a compaction or in a new
session.
