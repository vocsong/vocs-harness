# MCP servers

[MCP](https://modelcontextprotocol.io) servers give the agent more tools: for an issue tracker, a
database, a browser. `vh` works with servers that run on your machine (stdio) and with those on the
web (HTTP).

```sh
vh mcp add docs https://example.com/mcp
vh mcp add github https://api.githubcopilot.com/mcp -H 'Authorization: Bearer ${GITHUB_TOKEN}'
vh mcp add files -- npx -y @modelcontextprotocol/server-filesystem ~/notes
vh mcp add db -e DATABASE_URL='${DATABASE_URL}' -- my-db-server --read-only
```

If the documentation of a server has a line for Claude Code, write `vh` in the place of `claude`:
`vh mcp add --transport http notion https://mcp.notion.com/mcp`.

| Command | |
| --- | --- |
| `vh mcp`, `vh mcp list` | list the servers and check that they work |
| `vh mcp tools [SERVER]` | show what their tools do |
| `--json`, with `list` and `tools` | print JSON |
| `vh mcp add-json NAME JSON` | add one from its [settings](#settings) |
| `vh mcp remove NAME` | remove one |
| `--project`, with `add` and `remove` | use the project's `.mcp.json` instead of your settings |
| `-s`, `--scope`, with `add` and `remove` | where it is saved: `user` for you everywhere, which is the default, `project` for `.mcp.json`, or `local` for you in this project |
| `-t`, `--transport`, with `add` | `http` or `stdio`. Follows from the rest if you leave it out |
| `-e`, `--env NAME=VALUE`, with `add` | an environment variable for the command |
| `-H`, `--header 'NAME: VALUE'`, with `add` | a header for every request to the address |
| `--timeout MS`, with `add` | give up on a call after this many milliseconds |

In a session, `/mcp` shows the servers, and `/mcp reconnect NAME` starts one again.

## Settings

`vh mcp add` writes this for you. Servers of your own are in your [settings](settings.md) under
`mcpServers`, those for you in one project in its `.vocs-harness/settings.local.json`, and those of a
project in its `.mcp.json`, which has the same format as in Claude Code:

```json
{
  "mcpServers": {
    "db": {
      "command": "my-db-server",
      "args": ["--read-only"],
      "env": { "DATABASE_URL": "${DATABASE_URL}" }
    },
    "github": {
      "type": "http",
      "url": "https://api.githubcopilot.com/mcp",
      "headers": { "Authorization": "Bearer ${GITHUB_TOKEN}" },
      "timeout": 60000
    }
  }
}
```

| | |
| --- | --- |
| `type` | `stdio` or `http` (also `streamable-http`). Follows from the rest if it is missing |
| `command`, `args`, `env` | the program for a server on this machine |
| `url`, `headers` | the address of one on the web |
| `timeout` | how long a call may take, in milliseconds |
| `disabled` | `true` switches the server off |

`${NAME}` is replaced with an environment variable when the server starts, and
`${NAME:-default}` has a value for the case that there is none. A server whose variable is missing does
not start, and you are told which one it was.

The servers of a project only start once you [trust](permissions.md#trust) it.

## How the agent uses them

The agent does not get every tool of every server up front, which would fill its context. It gets a
list of names and one tool, `mcp`, with which it looks up what a tool needs and calls it.

Every call asks for approval, unless a rule allows it:

```json
{ "permissions": { "allow": ["mcp__docs", "mcp__github__get_*"], "deny": ["mcp__github__delete_*"] } }
```

`mcp__docs` covers all tools of the server `docs`. Characters other than letters, digits, `-` and `_`
in a name become `_`.

Servers start with the session. The first message waits up to five seconds for them; one that takes
longer comes in when it is ready. A server that nobody has used for half an hour is stopped, and
starts again when it is needed.

## Limits

Signing in to a server with OAuth is not supported: give it a token in `headers`. The old transport
over server-sent events is not supported either. Of what a server can offer, `vh` uses the tools, not
prompts and resources. If a server asks you something, the question appears like one of the agent.
