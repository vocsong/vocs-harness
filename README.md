# vocs-harness

`vh` is a coding agent for your terminal, written in Rust. It takes the small, open core of
[pi](https://github.com/earendil-works/pi) and the safety and teamwork of
[Claude Code](https://code.claude.com/docs), and closes gaps that each of them leaves.

It is a single program of 15 MB. It works with Claude, ten other providers and models on your own
machine, and it reads the `CLAUDE.md` files, rules, skills, commands and agents that you already have.

## Why not just pi or Claude Code?

Because so far you had to choose. **pi** is small, open and works with any model, but it does not ask
before it runs a command, cannot take back changes to your files, and leaves subagents and plan mode to
extensions. **Claude Code** has all of that, but it only supports Claude models, and its source is not
open. `vh` gives you both halves:

| | pi | Claude Code | `vh` |
| --- | --- | --- | --- |
| Models | many providers | Claude only | Claude, ten others, local ones, your own endpoints |
| Asks before it acts | with an extension | yes | yes |
| Plan mode and subagents | with an extension | yes | yes |
| Background jobs | not documented | yes | yes |
| Hooks as plain scripts | not documented | yes | yes, the same JSON as Claude Code |
| Rewind takes back file changes | with an extension | yes, but usually not those of subagents | yes, those of subagents too |
| After a rewind, the other branch is | still there | kept if you branched first | still there |
| Extensions | TypeScript, inside pi | plugins, hooks, MCP | any language, each in its own process |
| Reads Claude Code's skills, commands, agents and hooks | no | yes | yes |
| Runs on | Node.js | its own program | its own program |
| License | MIT | all rights reserved | MIT |

### What `vh` adds

- **It understands a command before it runs.** `vh` knows with which options `sort`, `find` or `git log`
  only read, follows `cd` through the line, and asks if it cannot tell. `sort a.txt` runs,
  `sort -o a.txt b.txt` asks, and so does `echo $API_KEY`, because the output could be a secret.
- **A cloned repository cannot run anything behind your back.** The git settings of a repository can
  name a program that even `git status` starts. `vh` reads these settings first, in submodules as well,
  and asks. Hooks and MCP servers of a project stay off until you trust it, also in scripts with
  `vh -p`, where Claude Code uses them without asking.
- **Your own edits survive.** If you change a file while the agent works, a rewind or a new write does
  not overwrite it. You hear about it instead, even if the session goes on another day.
- **An extension cannot take the agent down.** If one that guards tool calls crashes, the call is
  blocked and does not slip through.

### When the others are the better choice

- You want to use a **subscription**. pi signs in with ChatGPT, GitHub Copilot and more, and Claude Code
  with your Claude plan. `vh` needs API keys or the sign-in of the `ant` CLI.
- You need a **sandbox of the operating system**, a desktop or web app, plugins, managed settings for a
  company, or Bedrock, Vertex AI and Foundry. Claude Code has them.
- You want to **change the interface itself**, with themes and components of your own. pi is made for it.
- You connect to **MCP servers with OAuth**. Both can do that, `vh` cannot yet.
- You want something **proven**. `vh` is new. Its tests run against a stand-in for the Claude API, and it
  has seen little real work so far.

The comparison is from December 2026 and follows the documentation of
[pi](https://github.com/earendil-works/pi/tree/main/packages/coding-agent) and
[Claude Code](https://code.claude.com/docs). Both move fast, so tell us if something is out of date.

## Quick start

You need [Rust](https://rustup.rs) 1.94.1 or newer, and git. On Windows, install
[Git for Windows](https://gitforwindows.org): the agent works with its bash.

```sh
cargo install --locked --path .
```

That puts `vh` into `~/.cargo/bin`. Sign in to Claude, and start it in a project:

```sh
ant auth login   # or set ANTHROPIC_API_KEY, ant CLI: https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart
vh doctor        # checks the setup
vh               # starts in the current folder
```

For another provider, set its key instead and choose a model, for example with `OPENAI_API_KEY` and
`vh -m openai/gpt-5.5`. [Models](docs/models.md) lists all of them, also those that run on your own
machine.

```sh
vh "fix the failing test"            # start with a prompt
vh -c                                # go on with the last session
git diff | vh -p "review this"       # print the answer and exit
```

## What it feels like

- **Lean if you want it.** `vh --tools minimal` gives the model four tools and a short system prompt.
- **You can write while it works.** Enter steers the agent after its current step, Alt+Enter waits until
  it is done.
- **You can change the model** and its provider in the middle of a conversation.
- **MCP servers cost the context one tool and a list of names,** however many tools they bring.
- **What went to the model is never rewritten,** so prompt caches stay warm and Claude can keep its
  earlier thinking.
- **Most of pi's example extensions run unchanged,** and so do hook scripts for Claude Code.
- **Other programs can use it:** scripts with `vh -p`, your own apps with JSON lines, and editors such as
  Zed with ACP.

## Documentation

| Page | |
| --- | --- |
| [Using vh](docs/usage.md) | prompts, slash commands, keys, print mode, options |
| [Permissions](docs/permissions.md) | modes, rules, trust, and what counts as harmless |
| [Models](docs/models.md) | signing in, providers, effort, compaction |
| [Settings](docs/settings.md) | every setting, and where the files are |
| [Instructions, skills, commands and subagents](docs/customizing.md) | teaching it how you work |
| [Hooks](docs/hooks.md) | running your own programs at certain moments |
| [MCP servers](docs/mcp.md) | connecting tools and services |
| [Extensions](docs/extensions.md) | adding tools, commands and checks |
| [Sessions](docs/sessions.md) | resuming, going back, exporting |
| [Editors and other apps](docs/acp.md) | ACP in Zed, JetBrains and Vocs Code |
| [RPC](docs/rpc.md) | controlling it from another program |

The agent has these pages, too, so you can also just ask it: "Set up a hook that formats the code
after every edit."

## Good to know

- Permissions are not a sandbox. A command that you allow runs with all your rights. For code that you
  do not trust, use a container or a virtual machine.
- MCP servers that take a token work. Only those that insist on OAuth do not, yet.

## Development

```sh
cargo test                      # needs git, and Node.js 22.15 or newer for the extensions
cargo clippy --all-targets
cargo run --example mock_api    # a stand-in for the Claude API, to try vh without a key
```

[`scripts/acp-sdk.mjs`](scripts/acp-sdk.mjs) drives `vh acp` with the official ACP SDK. Its first lines
say how to run it.

How it is built, and why, is in the [specification](docs/specs/2026-12-23-vocs-harness.md).

## License

[MIT](LICENSE). The list of models of other providers comes from
[pi-ai](https://github.com/earendil-works/pi/tree/main/packages/ai), also under the
[MIT license](src/provider/models.LICENSE).

This is an independent project. Neither Earendil nor Anthropic has made or endorsed it.
