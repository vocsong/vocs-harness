# vocs-harness

`vh` is a coding agent for your terminal, written in Rust. It keeps the small, open core of
[pi](https://github.com/earendil-works/pi) and adds what makes
[Claude Code](https://code.claude.com/docs) safe and capable: permissions, hooks, subagents, MCP
servers and rewind. It is a single program, it works with Claude and a dozen other providers, and it
reads the `CLAUDE.md` files, rules, skills, commands and agents that you already have.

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

## What it can do

**From pi**

- **It can be lean.** `vh --tools minimal` gives the model four tools and a short system prompt.
- **A session is a tree.** Go back to any point, try something else and keep both branches.
- **You can write while it works.** Enter steers the agent after its current step, Alt+Enter waits
  until it is done.
- **You choose the model,** and can change it and its provider in the middle of a conversation.
- **Extensions** add tools, commands and checks. They can be in any language, and most of pi's own
  examples run unchanged.

**From Claude Code**

- **Permission modes and rules** with the same syntax, and plan mode.
- **Hooks** with the same JSON, so your scripts keep working.
- **Subagents, background jobs, MCP servers, skills and slash commands.**
- **Rewind** takes back a prompt together with the changes to files that came after it.

**And some things of its own**

- **It understands commands before they run.** Harmless ones need no approval, and with
  `Bash(git status:*)` allowed, `git status && rm -rf x` still asks.
- **All MCP servers together cost the context one tool,** however many they bring.
- **What went to the model is never rewritten,** so prompt caches stay warm and Claude can keep its
  earlier thinking.
- **A repository cannot start programs before you trust it,** not even with its git settings.
- **Other programs can use it:** scripts with `vh -p`, your own apps with JSON lines, and editors such
  as Zed with ACP.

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
- `vh` uses API keys and the sign-in of the `ant` CLI. Subscriptions such as Claude Pro or ChatGPT Plus
  do not work with it, and neither do Bedrock, Vertex AI and Foundry.
- MCP servers that want a sign-in with OAuth do not work yet. Those that take a token do.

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
