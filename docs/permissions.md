# Permissions

The agent reads your project freely and asks before it changes a file, runs a command that could
change something, or fetches from the internet. You decide with modes and rules how often it has to
ask.

> [!WARNING]
> This is not a sandbox. A command that you allow runs with all your rights, and so do hooks, MCP
> servers and extensions. For work that you would not trust on your own machine, use a container or a
> virtual machine.

## Modes

Shift+Tab goes to the next one. `/mode`, `--permission-mode` and the
[setting](settings.md) `permissionMode` choose one.

| Mode | |
| --- | --- |
| `default` | asks before it changes files or runs other commands than harmless ones |
| `acceptEdits` | edits files in the working folder without asking. Commands still ask |
| `plan` | changes nothing: reading, harmless commands and subagents only. The agent presents a plan, and you choose the mode in which it goes on |
| `dontAsk` | never asks, and refuses what would need approval. For scripts |
| `bypassPermissions` | never asks, and runs everything that no rule forbids. `--yolo` is short for it |

Shift+Tab only leads to `bypassPermissions` in a session that was started with it. A session that you
resume never comes back in `dontAsk` or `bypassPermissions` by itself.

`deny` and `ask` rules hold in every mode.

## Being asked

| Answer | |
| --- | --- |
| Yes | this call, once |
| Yes, and allow … in this session | adds the rule that is shown, until the session ends |
| Yes, and always allow … in this project | saves the rule for this project |
| No, and tell the agent what to do instead | the agent hears that you declined, and goes on with what you write. If you write nothing or press Esc, it stops |

Rules for the project go into `.vocs-harness/settings.local.json`.

## Rules

```json
{
  "permissions": {
    "allow": ["Bash(npm test:*)", "Bash(cargo build:*)", "WebFetch(domain:docs.rs)", "mcp__github__get_*"],
    "ask": ["Bash(git push:*)"],
    "deny": ["Read(.env)", "Read(~/.aws/**)", "Edit(migrations/**)"]
  }
}
```

A rule is the name of a tool, and in parentheses what it is about. `deny` beats `ask`, and `ask` beats
`allow`, wherever the rules come from. They have the syntax of Claude Code, whose tool names work
here, too.

### Commands

`Bash(npm test:*)` and `Bash(npm test *)` cover `npm test` with any arguments. A `*` elsewhere stands
for any text. Without a `*`, the command has to be exactly that. `Bash` alone means every command.

- In `npm test && rm -rf build`, each command needs to be allowed.
- An `allow` rule is taken by its word. A command that is too complex to check asks, and so does one
  with a variable in front of it, as in `PATH=. npm test`. Only a few variables that cannot do any harm
  are fine, such as `CI=1` and `NO_COLOR=1`.
- `deny` and `ask` rules are taken broadly. They look behind programs that start others, such as `sudo`,
  `timeout`, `xargs` and `find -exec`, into quotes and into `$(…)`, they know the values of variables
  that the line sets, and `/usr/bin/git` is `git` for them. If a part of the command is only known when
  it runs, they apply in doubt.
- On Windows, commands run in Git Bash. If there is none, they run in PowerShell. There, and in any
  other [shell](settings.md) than bash that you choose, nothing is taken for harmless, and only rules
  for the exact command or for all of `Bash` allow something.

### Files

`Read(…)` covers every tool that reads files, and `Edit(…)` every tool that changes them.

| Pattern | Means |
| --- | --- |
| `.env` | files and folders with this name, at any depth |
| `src/**`, `./src` | in the working folder. A folder covers what is in it |
| `/src/**` | from the root of the project. In your own settings: from `~/.vocs-harness` |
| `~/notes/**` | in your home folder |
| `//etc/hosts`, `C:/data/**` | an absolute path |

`deny` and `ask` rules for files also apply to files that a command names: with `Read(.env)` denied,
`cat .env`, `cat < .env`, `cp .en* x` and `git show HEAD:.env` are refused. This is a best effort. A
script, or `grep -r` over a whole folder, can still read the file. The agent's own search tools leave
such files out, and tell it so.

### Everything else

| Rule | Covers |
| --- | --- |
| `WebFetch(domain:docs.rs)`, `WebFetch(domain:*.example.com)` | pages of a host |
| `WebSearch` | the web search of Claude. It runs at Anthropic and cannot wait for your answer, so `ask` switches it off, just like `deny` |
| `mcp__github`, `mcp__github__get_*`, `mcp__github__create_issue` | the tools of an [MCP server](mcp.md) |
| `Agent(explore)` | a type of [subagent](customizing.md#subagents) |
| `Git(~/work/app)` | what the settings of this repository let [git](#what-needs-no-approval) run. Only for `allow` |
| `my_tool` | a tool of an [extension](extensions.md) |

## What needs no approval

**Reading** in the working folder and in folders that you added with `--add-dir` or
`additionalDirectories`. Elsewhere, reading asks.

**Harmless commands**, if they stay in those folders:

- `ls`, `cat`, `head`, `tail`, `wc`, `grep`, `rg`, `fd`, `find`, `diff`, `sort`, `jq`, `cut`, `stat`,
  `du`, `tree`, `echo`, `test`, `cd`, `sed -n '1,20p'` and others that print something,
- `git status`, `log`, `diff`, `show`, `blame`, `grep`, `ls-files` and others that look at a
  repository, also `git branch`, `tag`, `stash list` and `config` as long as they only show something,
- `--version` of common tools.

`vh` has a list of the options with which these programs only read. With any other option, a command
asks. It also asks if

- its words are only known when it runs, as in `cat $FILE`,
- it could show a variable whose name sounds like a secret, as in `echo $API_KEY`,
- it sets a variable that could change which program runs, or what that does,
- a pattern could stand for an option, as in `sort *` in a folder with a file called `-o`,
- it follows links, as `grep -R`, `find -L` and `diff -r` do, and one of them leads out of the project,
- its structure is too complex to check.

**Git** can be told to run programs by the settings of a repository, or of a submodule in it. If a
repository does that, git asks there even for `git status`, until you [trust](#trust) the project or
allow it for this repository. That adds a rule like `Git(~/work/app)`. A rule for the command, such as
`Bash(git status)`, does not cover what git starts. A partial clone asks as well, because git fetches
what it lacks at any time, from the address in its settings.

## Protected files

Some files decide what programs do later. Changing them always asks, also with `acceptEdits` and with
an `Edit` rule that covers them:

- settings of agents and editors: `.vocs-harness`, `.claude`, `.claude.json`, `.mcp.json`, `.pi`,
  `.codex`, `.cursor`, `.vscode`, `.idea`, `.devcontainer`
- git: `.git`, `.gitconfig`, `.gitmodules`, `.husky`, lefthook and pre-commit files, and everything
  in a folder with a file called `HEAD`, because git can take such a folder for a repository
- the start files of shells, `.envrc`, `.ssh`
- settings that let package managers and build tools run something: `.npmrc`, `.yarnrc.yml`,
  `.pnpmfile.cjs`, `bunfig.toml`, `.cargo`, `.mvn`, `.bazelrc` and others

## Trust

A project can bring settings that run programs on your machine. They stay off until you trust the
project:

- hooks, MCP servers and extensions
- `allow` rules, more folders, another mode, model, shell, provider or environment
- `allowed-tools`, `model` and `effort` in [commands and skills](customizing.md#fields), and `model`,
  `effort` and `acceptEdits` in types of subagents
- git settings of the repository that name programs or lead to other computers

`vh` asks when a project has something like that, and shows what it is. You can also decide with:

```sh
vh trust              # shows it, asks, and trusts this folder and everything in it
vh trust --yes        # does not ask, for scripts
vh trust --revoke
vh trust --list
vh --trust            # just this once
```

Trust also covers what changes there later, for example with the next `git pull`.

An untrusted project can make things stricter, with `deny` and `ask` rules, but never looser. Its
instructions, skills, commands and agent types load anyway: they are text for the model. What they
want to do has to be allowed by you, one by one or with your own rules.

Trust in a repository does not extend to the git settings of another repository inside it.

## For the careful

- `deny` rules for commands stop the obvious ways, not every way. If something must not happen, do not
  give the agent the means: keep production credentials out of its reach.
- Harmless commands are the programs that your `PATH` names. With a version manager such as asdf or
  mise, a file in the project can decide which program that is.
- A [hook](hooks.md) can check calls in ways that rules cannot. It can approve a call instead of you,
  but it cannot overrule a `deny` or `ask` rule.
- On Windows, a path on another computer (`\\server\share`) counts as outside, and nothing contacts
  that computer before you approve. `/tmp` is your temp folder, as in Git Bash. Other folders that only
  Git Bash knows, such as `/etc`, always ask, and rules for files do not cover them.
- Git older than 2.38 does not know one of the switches that keep it from using a repository that
  hides in another one.
