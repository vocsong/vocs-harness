# RPC: driving vh from another program

`vh rpc` reads commands as JSON lines on standard input, and writes answers, events and questions as
JSON lines to standard output. It takes the same [options](usage.md#options) as `vh`. Messages for
people go to standard error.

For a single question and its answer, [print mode](usage.md#print-mode) is simpler. Editors have a
protocol of their own, [ACP](acp.md).

## A client

```js
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const vh = spawn("vh", ["rpc"], { stdio: ["pipe", "pipe", "inherit"] });
const send = (command) => vh.stdin.write(JSON.stringify(command) + "\n");

createInterface({ input: vh.stdout }).on("line", (line) => {
  const message = JSON.parse(line);
  if (message.type === "ready") {
    send({ type: "prompt", message: "What does this project do?" });
  } else if (message.type === "text_delta") {
    process.stdout.write(message.text);
  } else if (message.type === "request") {
    // Say no to everything that needs approval.
    send({ type: "answer", requestId: message.requestId, decision: "decline", approve: false, text: null });
  } else if (message.type === "run_end") {
    send({ type: "shutdown" });
  }
});
```

## Messages

Every line is an object with a `type`. Lines end with `\n`; other Unicode line separators can be part
of a string. The first line is:

```json
{ "type": "ready", "protocol": 1, "version": "0.1.0", "state": { "sessionId": "…", "running": false } }
```

After that, `vh` writes three kinds of messages, in the order in which things happen:

- **responses**, one for each command: `{"type": "response", "command": "prompt", "success": true}`,
  with the `id` that you gave the command, with `data` if there is any, and with `error` if it did not
  work,
- **questions**, which wait for your answer: `{"type": "request", …}`; see [below](#questions),
- **events**: everything else; see [below](#events).

The session ends when you close standard input or send `shutdown`.

## Commands

A command is an object with a `type`, and an `id` if you want to recognize the response. You can send
the next one before that comes: they take effect in the order in which you send them. `answer` and
`abort` count at once, and `bash`, `compact`, `reload` and a `/name` that runs something do not hold up
what comes after them.

### Messages to the agent

| `type` | Fields | |
| --- | --- | --- |
| `prompt` | `message`, `images`, `streamingBehavior` | sends a message. If the agent is working, `streamingBehavior` has to say what happens: `steer` or `followUp` |
| `steer` | `message`, `images` | reaches the agent after its current step |
| `follow_up` | `message`, `images` | waits until the agent is done |
| `clear_queue` | | takes back the messages that wait; `data` has them |
| `abort` | | stops the agent and waits until it has stopped |

`images` is a list of `{"data": "<base64>"}`. A message like `/name` starts a command, a skill or a
command of an extension. `data` is `{"running": …, "message": …}`: whether the agent works now, and
what a command has to say to the user.

### The session

| `type` | Fields | `data` |
| --- | --- | --- |
| `get_state` | | the [state](#state) |
| `get_messages` | | the messages of the current context, as in the [session file](sessions.md#the-file) |
| `get_entries` | | `{"leaf", "entries"}`: all entries of the session |
| `new_session` | | the new state |
| `switch_session` | `session`: id, name or file | the new state |
| `fork` | `entry`, or nothing for the whole conversation | the new state |
| `move_to` | `entry`, `files` | goes to an entry, with `files: true` also with the files: `{"prompt", "restored", "skipped"}` |
| `restore_files` | `entry` | the same, but only with the files |
| `set_name` | `name` | |
| `compact` | `instructions` | |
| `export_html` | `outputPath` | `{"path"}` |

`move_to` an earlier prompt goes to the point before it and gives its text back as `prompt`.
`restored` is a list of files, and `skipped` one of pairs: a file, and why it was left alone.

### Model, permissions and tools

| `type` | Fields | `data` |
| --- | --- | --- |
| `get_models` | | the models that can be used |
| `set_model` | `model`, as for [`-m`](models.md#choosing-one) | `{"model", "effort"}` |
| `set_effort` | `effort` | `{"effort"}` |
| `set_mode` | `mode` | |
| `allow` | `rule` | |
| `get_commands` | | what can be started with `/`: `name`, `description`, `hint`, and `kind`: `command`, `skill` or `extension` |
| `reload` | | |
| `bash` | `command`, `private` | runs a command for the user: `{"output", "isError", "details"}`. The agent sees it with the next message, unless `private` is `true` |
| `answer` | `requestId` and the answer | |
| `shutdown` | | |

`compact`, `bash`, `reload` and commands of extensions can take long. Other commands are answered in
the meantime.

### State

```json
{
  "sessionId": "…",
  "sessionName": null,
  "sessionFile": "…",
  "cwd": "/home/me/project",
  "model": "anthropic/claude-opus-5-6",
  "effort": "medium",
  "mode": "default",
  "running": false,
  "contextTokens": 18250,
  "contextLimit": 1000000,
  "usage": { "input": 5120, "output": 480, "cache_read": 9216, "cache_write": 2048, "cost": 0.0421 },
  "runningJobs": 0
}
```

## Questions

When the agent needs the user, it waits for an `answer` with the same `requestId`. An answer that does
not fit gets an error, and the question stays open. If the agent stops waiting, for example because it
was stopped, you get `{"type": "request_withdrawn", "requestId": "…"}`.

```json
{
  "type": "request",
  "requestId": "request_1",
  "kind": "approval",
  "request": {
    "call": { "id": "…", "name": "bash", "input": { "command": "npm install" } },
    "title": "npm install",
    "reason": "runs a command",
    "suggestions": ["Bash(npm install:*)"]
  }
}
```

| `kind` | `request` | Answer |
| --- | --- | --- |
| `approval` | as above; with `agent` if a subagent wants it | `decision`: `once`, `session`, `project` or `decline`. For `session` and `project`, `rules` replaces the suggestions. For `decline`, `feedback` tells the agent why, and `stop: true` stops it |
| `plan` | `plan`, as Markdown | `approve`: `true` or `false`, with the `mode` to go on in, or `feedback` |
| `question` | `question`, `options` with `label` and `description`, `multiple`, `closed` | `text`, or `null` for no answer. If `closed`, the answer has to be one of the options; with `multiple`, several of them joined by `, ` |

## Events

These are also what `--output-format stream-json` prints, and what [extensions](extensions.md) can
watch. New ones can come up in later versions, so ignore what you do not know.

| `type` | Fields | |
| --- | --- | --- |
| `run_start` | | the agent begins to work |
| `run_end` | `outcome`, `unsent` | it is idle again. `unsent` are messages that it did not get |
| `user_message` | `entry`, `origin`, `content` | a message is part of the conversation now |
| `reply_start` | `model` | a request goes to the model |
| `thinking_start` | | the model thinks |
| `thinking_delta` | `text` | a summary of what it thinks |
| `text_delta` | `text` | the next piece of text |
| `call_start` | `id`, `name` | it writes a tool call |
| `call_delta` | `id`, `json` | the next piece of its input |
| `web_search` | `query` | it searched the web |
| `reply_end` | `entry`, `message` | the complete reply, which replaces the pieces |
| `reply_discarded` | `reason` | the pieces since `reply_start` are void |
| `retry` | `attempt`, `max`, `delayMs`, `error` | a request failed and is sent again. The pieces are void |
| `tool_start` | `id`, `name`, `title`, `input` | a call runs, or was refused and ends at once |
| `tool_progress` | `id`, `text` | the latest output |
| `tool_end` | `id`, `result` | |
| `queue` | `steering`, `followUps` | the messages that wait |
| `compaction_start` | `trigger` | |
| `compaction_end` | `tokensBefore`, `error` | |
| `usage` | `contextTokens`, `contextLimit`, `total` | after every reply |
| `mode_changed` | `mode` | |
| `model_changed` | `model`, `effort` | |
| `job` | `id`, `title`, `running`, `text` | a background job started or ended |
| `subagent` | `call`, `id`, `kind`, `description`, `event` | an event of a subagent, and the tool call that it works for |
| `moved` | `restored`, `skipped` | the conversation is at another point, so what was shown is out of date |
| `notice` | `level`: `info`, `warning` or `error`; `text` | something for the user |
| `status` | `source`, `text` | an extension shows something for a while; `null` takes it away |
| `commands_changed` | | `get_commands` has something else now |
| `renamed` | `name` | the session has another name |

The pieces (`text_delta`, `thinking_delta`, `call_delta`) and `tool_progress` are only in `stream-json`
with `--partial`.

`outcome` is an object with a `kind`: `done`, `aborted` (the user stopped it), `declined` (the user
declined a call and wants to say something), `refused` with a `reason` (the model did not answer),
`stopped` with a `reason` (a hook or extension ended the run), `limit` with `turns`, or `failed` with an
`error`.

A `result` has the fields of a [tool result](sessions.md#the-file) in the session file. Its `details`
depend on the tool: `diff`, `added`, `removed` and `path` for an edit, `exitCode`, `seconds` and `log`
for a command, `agent`, `kind`, `calls` and `usage` for a subagent. `seen` is the version of a file that
the model knows now.
