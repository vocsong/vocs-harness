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
closest one. Only files in `rules/` all count. `"compat": { "claude": false }` in the
[settings](settings.md) leaves out the `.claude` folders.

`/reload` reads everything again in a running session.

## Instructions

What the agent should always know: how to build and test, conventions, what to leave alone. `/init`
lets the agent write a first version.

| File | |
| --- | --- |
| `~/.vocs-harness/AGENTS.md` | for all your projects. If there is none, `~/.claude/CLAUDE.md` |
| `AGENTS.md`, or else `CLAUDE.md` or `.claude/CLAUDE.md` | for the folder that it is in, and everything below |
| `AGENTS.local.md`, or else `CLAUDE.local.md` | the same, but only for you. Leave it out of git |
| `rules/*.md` in one of the [folders above](#where-the-files-are) | more of them, one file for each topic |

The files from the root of the project down to the working folder are read at the start. Those of
folders further down come in when the agent goes there.

A file in `rules/` can be about some files only. It names them with `paths` and comes in when the
agent reads or edits one of them:

```markdown
---
paths: src/api/**/*.ts, tests/api/**
---

Every endpoint checks its input and has a test.
```

The patterns start from the folder that `.claude` or `.vocs-harness` is in, and those in your own
folders from where you start `vh`. One without a slash, such as `*.md`, fits files in every folder.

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
Several skills can be together in one more folder, as in `skills/web/forms/SKILL.md`.

You can start a skill yourself with `/release`, or with `/skill:release` if something else has that
name. `/skills` shows all of them. The first lines can hold more [fields](#fields), and the text can
have [arguments](#arguments) and [commands that run first](#commands-that-run-first).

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

`/review error handling` sends it. A file in a subfolder, such as `commands/db/migrate.md`, becomes
`/db:migrate`. A command or a skill of yours with the name of a [built-in one](usage.md#slash-commands) takes
its place. In a project, that needs [trust](permissions.md#trust).

What follows applies to commands and skills alike.

### Arguments

| | In `.vocs-harness` | In `.claude` |
| --- | --- | --- |
| all that you write after the name | `$ARGUMENTS` or `$@` | `$ARGUMENTS` |
| the first word, the second word | `$1`, `$2` | `$0`, `$1` |
| the same, in both kinds of folders | `$ARGUMENTS[0]`, `$ARGUMENTS[1]` | `$ARGUMENTS[0]`, `$ARGUMENTS[1]` |
| a word that is missing | leaves nothing | leaves the text as it is |
| with a default | `${1:-main}`, `${@:-everything}` | |
| from the second word on, and two words from there | `${@:2}`, `${@:2:2}` | |

Quotes keep words together: `/review "error handling" src` has two. `\$1` stands for a plain `$1`. If
no place in the text takes an argument, all of them go behind it.

`${CLAUDE_SKILL_DIR}` is the folder of the file, `${CLAUDE_PROJECT_DIR}` the root of the project,
`${CLAUDE_SESSION_ID}` the session and `${CLAUDE_EFFORT}` the effort. A path like `@docs/style.md` says
which file the agent should read.

### Commands that run first

The agent often has to know how things are. A command in backticks behind a `!`, or a block that
begins with ```` ```! ````, runs before the message is sent, and what it prints takes its place.
`.vocs-harness/commands/commit.md`:

````markdown
---
description: Commits the changes
allowed-tools: Bash(git add:*), Bash(git commit:*)
---

What changed: !`git status --short`

```!
git diff HEAD
git log --oneline -5
```

Commit this with a message in the style of the last ones. $ARGUMENTS
````

The `!` has to be at the start of a line or behind a space. These commands need your
[permission](permissions.md) like those of the agent, and `vh` asks before it runs the first one. If
you decline one, or if one fails, nothing is sent and your text is in the field again. In print mode
nobody can be asked, so allow what they need with `--allow`.

### Fields

| Field | |
| --- | --- |
| `name` | what comes behind the `/`, only for skills. Without it, or if it has spaces, the name of the folder |
| `description` | what it is for. Without it, the first line of the text |
| `when_to_use` | when the agent should use the skill, if the description does not say so |
| `argument-hint` | what you see behind the name while you write, such as `[file] [format]` |
| `arguments` | names for the words: with `issue, branch`, `$issue` is the first one |
| `allowed-tools` | [rules](permissions.md#rules) for what needs no approval |
| `disallowed-tools` | rules for what is forbidden |
| `model`, `effort` | another [model](models.md#choosing-one), another effort |
| `disable-model-invocation` | `true`: only you can start the skill |
| `user-invocable` | `false`: only the agent can start it |
| `shell` | `bash` or `powershell`: what the commands that run first are written for. If `vh` has the other one, it says so and sends nothing |

Rules, model and effort apply from the moment you send it until the agent is done, and then
everything is as before. Only a subagent that goes on in the background still keeps to what is
forbidden. In a project that you do not [trust](permissions.md#trust), `allowed-tools`, `model` and
`effort` have no effect. If the agent opens a skill by itself, it only reads the text. That allows
nothing and changes no model, and if it needs what a command in the text prints, it has to run it like
any other.

`context: fork` and `hooks` have no effect here; `vh` says so when you use such a file. `paths` is
ignored, so the agent always knows about the skill.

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

The text is its system prompt. `/agents` shows all types. The files can also be in folders, such as
`agents/review/security.md`.

| Field | |
| --- | --- |
| `name`, `description` | have to be there. The agent chooses a type by its description |
| `tools` | what it can use. Without it, all tools that a subagent can have |
| `disallowedTools` | what it cannot use |
| `model` | another [model](models.md#choosing-one). `inherit` or nothing means that of the main agent |
| `effort` | another effort |
| `permissionMode` | `plan`: it can look but change nothing. `acceptEdits` or `dontAsk`: its own [mode](permissions.md#modes) as long as the session has the default one. With anything else, that of the session applies |
| `maxTurns` | after so many replies it has to stop |
| `skills` | names of skills that it knows from the start |
| `background` | `true`: the agent never waits for it |
| `omitClaudeMd` | `true`: it does not begin with your [instructions](#instructions), only with those of folders that it goes into |
| `autoCompactWindow` | summarizes its conversation at so many tokens, if that is earlier than usual |

In the lists of tools, an entry like `Bash(git log:*)` stands for all of `Bash`; what it may do there is
a matter of your [rules](permissions.md#rules). `acceptEdits`, `model` and `effort` have no effect in a
project that you do not [trust](permissions.md#trust). `hooks`, `isolation`, `memory`, `experimental` and
definitions of servers in `mcpServers` have no effect here; `vh` says so when the agent uses such a type.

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
