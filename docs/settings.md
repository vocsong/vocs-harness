# Settings

Settings are JSON files. `vh config` shows yours, and `vh config set` changes one value:

```sh
vh config set model sonnet:high
vh config set permissions.allow "Bash(npm test:*)" "Bash(cargo test:*)"
vh config get permissions.allow
vh config unset model
vh config path
```

Several values make a list. For anything else than text, write JSON: `true`, `5` or `{…}`. It checks
the name and the value before it saves them. In files that you edit yourself, unknown names
and values that cannot work are reported when `vh` starts. Such a value is left out, and the rest of
the file still counts.

## Where they are

| File | For |
| --- | --- |
| `~/.vocs-harness/settings.json` | you, everywhere |
| `.vocs-harness/settings.json` in the project | everyone who works on the project |
| `.vocs-harness/settings.local.json` in the project | you, in this project. "Allow in this project" is saved here. Leave it out of git |
| `.mcp.json` in the project | the project's [MCP servers](mcp.md), as in Claude Code |

They are read in this order. Lists grow, maps are merged by name, and a single value replaces the one
before it. The project is the closest folder above the working folder that has a `.git`, or the
working folder itself.

A project's files only take effect once you [trust](permissions.md#trust) it. Until then, only their
`ask` and `deny` rules count. `keys` and `bell` are yours alone.

`VH_HOME` moves `~/.vocs-harness` to another place.

## All settings

This example shows every setting. None of them is needed.

```json
{
  "$schema": "",
  "model": "opus",
  "effort": "high",
  "permissionMode": "default",
  "permissions": {
    "allow": ["Bash(npm test:*)", "WebFetch(domain:docs.rs)"],
    "ask": ["Bash(git push:*)"],
    "deny": ["Read(.env)"],
    "additionalDirectories": ["../shared"]
  },
  "hooks": {
    "PostToolUse": [
      { "matcher": "Edit|Write", "hooks": [{ "type": "command", "command": "npm run format" }] }
    ]
  },
  "mcpServers": {
    "docs": { "type": "http", "url": "https://example.com/mcp" }
  },
  "extensions": ["./my-extension.ts", { "name": "other", "command": "my-program", "args": ["--serve"] }],
  "providers": {
    "local": { "baseUrl": "http://localhost:9000/v1", "models": [{ "id": "my-model" }] }
  },
  "compaction": { "auto": true, "atTokens": 300000 },
  "subagents": { "model": "sonnet", "maxConcurrent": 4, "maxTotal": 50 },
  "cacheTtl": "1h",
  "fallbacks": true,
  "webSearch": true,
  "maxRetries": 8,
  "shell": "/usr/local/bin/bash",
  "tools": ["default"],
  "env": { "NODE_ENV": "development" },
  "compat": { "claude": true, "claudeSettings": false },
  "keys": { "send": "ctrl+enter", "newLine": "enter" },
  "bell": true
}
```

| Setting | Meaning | Without it |
| --- | --- | --- |
| `model` | the [model](models.md) for new sessions | Claude Opus 5.6 |
| `effort` | how hard it works: `low`, `medium`, `high`, `xhigh`, `max` | what the model's maker recommends |
| `permissionMode` | the [mode](permissions.md#modes) for new sessions | `default` |
| `permissions` | [rules](permissions.md#rules), and `additionalDirectories` that count like the working folder | |
| `hooks` | [commands](hooks.md) that run at certain moments | |
| `mcpServers` | [MCP servers](mcp.md) | |
| `extensions` | [extensions](extensions.md) besides those in the `extensions` folders. A path is relative to the settings file | |
| `providers` | other [providers](models.md#your-own-providers) and models, or other addresses and keys for known ones | |
| `compaction` | `auto` summarizes a long conversation by itself, `atTokens` says when. See [Compaction](models.md#compaction) | on, depends on the model |
| `subagents` | the `model` for subagents, how many run at once (`maxConcurrent`) and how many a session may start (`maxTotal`) | same model, 6, 100 |
| `cacheTtl` | how long Claude's prompt cache lives: `5m` or `1h`. An hour costs more to write and pays off if you often pause longer | `5m` |
| `fallbacks` | let another Claude model answer when the first one declines; see [Refusals](models.md#refusals) | on |
| `webSearch` | let Claude search the web with Anthropic's own tool, which is billed by Anthropic. A `deny` rule for [`WebSearch`](permissions.md#everything-else) switches it off as well | on |
| `maxRetries` | how often a request is repeated when the provider is overloaded or cannot be reached | 8 |
| `shell` | the bash to use, if `vh` does not find it. PowerShell, zsh and others that know `-c` work as well, but with them [every command asks](permissions.md#commands) | bash; on Windows Git Bash, else PowerShell |
| `tools` | the [tools](customizing.md#tools) to offer: names, `default` or `minimal` | all |
| `env` | environment variables for commands | |
| `compat.claude` | read skills, commands, agent types, rules and CLAUDE.md from `.claude` folders | on |
| `compat.claudeSettings` | also use the permission rules and hooks in Claude Code's own settings files | off |
| `keys` | other [keys](usage.md#keys) | |
| `bell` | ring the bell when the agent needs you and the terminal is not in front | on |

In `providers` and `mcpServers`, `$NAME` and `${NAME}` stand for environment variables, and
`${NAME:-default}` for one that may be missing. That way, keys stay out of the files.

## Environment variables

| Variable | |
| --- | --- |
| `VH_HOME` | where `vh` keeps settings, sessions and logs, instead of `~/.vocs-harness` |
| `ANTHROPIC_API_KEY` and others | [keys](models.md#signing-in) of the providers |
| `VISUAL`, `EDITOR` | the editor for Ctrl+G |
| `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY` | the proxy for requests |

Commands that the agent runs get `VH=1`, so that your scripts can tell.

## What else is in the folder

`~/.vocs-harness` also has `sessions/`, `checkpoints/` (files as they were before the agent changed
them, for 60 days), `logs/` (long output, up to 64 MB of each command, for 14 days), `docs/` (these
pages, for the agent), `trust.json`, `history.jsonl` (your prompts) and, if you make them,
`AGENTS.md`, `rules/`, `skills/`, `commands/`, `agents/` and `extensions/`.
