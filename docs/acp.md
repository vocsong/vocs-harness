# Editors and other apps: ACP

`vh acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com), version 1, over
standard input and output. Every editor or app that can start an ACP agent can use `vh` with it. The
sessions are the same as in the terminal: what you begin in the editor goes on with `vh --resume`,
and the other way round.

## Setting it up

The app needs a command and its arguments: `vh` and `acp`. If it does not find `vh`, give it the
full path of the program.

**Zed**: open the agent settings, then *External Agents*, *Add Agent*, *Add Custom Agent*. Or write it
into the settings file:

```json
{
  "agent_servers": {
    "Vocs Harness": { "type": "custom", "command": "vh", "args": ["acp"], "env": {} }
  }
}
```

**JetBrains IDEs**: in the AI Chat, choose *Add Custom Agent* in the menu with the three dots. This
opens `~/.jetbrains/acp.json`:

```json
{
  "agent_servers": {
    "Vocs Harness": { "command": "vh", "args": ["acp"] }
  }
}
```

**Vocs Code**: *Settings → ACP agents → Add ACP agent*, with the id `vh`, the name `Vocs Harness`, the
command `vh` and the arguments `acp`.

The options of `vh` go behind `acp`, for example `vh acp -m sonnet --permission-mode plan`. They count
for new sessions; one that goes on keeps its own model, effort and mode. `--cwd`, `--continue`,
`--resume`, `--fork` and `--name` are refused, because these things come from the app.

`vh` has to find credentials on its own, as in the terminal. It does not offer a sign-in over ACP.

## What works

| In the app | What happens |
| --- | --- |
| Approvals | *Allow once*, *in this session*, *in this project*, or *Decline*. Changes to files come with their diff |
| Modes, models, effort | as session modes and as options of the session |
| Slash commands | `/compact`, your own commands, skills and the commands of extensions. A `/word` that is none of these goes to the model as it is |
| Questions of the model | as a form if the app has forms, otherwise as a list to choose from. If neither fits, the question is a message and your next prompt answers it |
| Plans | shown for approval. *Decline* ends the turn, so that you can say what to change |
| Attached files and selections | go to the model as text; links to files become an `@path` in the prompt. Pictures work, sound does not |
| MCP servers of the app | are there beside your own ones, over stdio and HTTP, for this session only |
| More folders | count like the working folder |
| Old sessions | can be listed, loaded with their history, resumed without it, forked and deleted |
| Stopping | ends the command that runs and keeps what was done |

A few things to know:

- The app only gets questions while it waits for an answer to a prompt, so nothing runs by itself
  between two prompts. The result of a background command arrives with your next prompt.
- Subagents show their latest steps in the tool call that started them. If one needs an approval,
  that call appears on its own.
- If the model refuses a prompt, the prompt is taken out of the conversation, because the same words
  would only be refused again. The turn ends with `refusal`.
- A project's own settings, hooks, MCP servers and extensions stay off until you trust the folder.
  The first turn says so. Run `vh trust` there once.
- `vh` reads and writes files itself. It does not use the app's file system or terminal, so text that
  is not saved yet is unknown to it.

## When something is wrong

`vh` writes its problems to standard error, which most apps put into a log. In Zed the command
`dev: open acp logs` shows all messages. To see whether `vh` answers at all, run this in a shell:

```sh
echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}' | vh acp
```

## For developers

| Method | Notes |
| --- | --- |
| `initialize` | no authentication methods |
| `session/new`, `session/load`, `session/resume`, `session/fork` | with `mcpServers` and `additionalDirectories` |
| `session/list` | pages of 100, newest first, optionally for one `cwd` |
| `session/close`, `session/delete` | |
| `session/prompt` | answers with `stopReason` and the `usage` of the turn. If the turn failed, it is an error with the usage in `data.usage` |
| `session/cancel` | |
| `session/set_mode`, `session/set_config_option` | options: `mode`, `model`, `effort` |

`$/cancel_request` works for every request. An unknown session is the error `-32002`.

Updates that depend on what the client announces: `notice` with `session.notices`,
`compaction_update` with `session.compaction`. Without them, warnings become messages of the agent
and a compaction shows as a thought. Questions use `elicitation/create` with `elicitation.form`.
