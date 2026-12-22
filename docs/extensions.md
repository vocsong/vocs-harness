# Extensions

An extension is a program of yours that takes part in a session. It can add tools and slash
commands, check or change what the agent does, watch events, ask you questions and keep data in the
session.

Each extension runs in a process of its own. It can be written in any language, and it cannot take
`vh` down with it. JavaScript and TypeScript files need nothing but Node.js: `vh` runs them in a
small host whose API follows the one of [pi](https://github.com/earendil-works/pi)'s extensions, so
many of those run unchanged.

## A first extension

Save this as `~/.vocs-harness/extensions/hello.ts`:

```ts
export default function (vh) {
  vh.registerTool({
    name: "greet",
    description: "Greets someone by name",
    parameters: {
      type: "object",
      properties: { name: { type: "string" } },
      required: ["name"],
    },
    readOnly: true,
    execute: (id, { name }) => `Hello ${name}!`,
  });

  vh.registerCommand("standup", {
    description: "Asks for a summary of yesterday",
    handler: (args) => ({ prompt: `Summarize yesterday's commits. ${args}` }),
  });

  vh.on("tool_call", (event) => {
    if (event.toolName === "bash" && event.input.command.includes("git push")) {
      return { block: true, reason: "I push myself" };
    }
  });
}
```

`vh extensions` shows whether it loads and what it adds. In a running session, `/reload` takes in
changes.

## Where extensions come from

| Place | Loaded |
| --- | --- |
| `~/.vocs-harness/extensions/` | always |
| `extensions` in the settings | always; from project settings only if the project is trusted |
| `.vocs-harness/extensions/` in the project | only if the project is trusted |
| `-e PATH` on the command line | always |

An extension that comes later in this list replaces one with the same name. `--no-extensions`
leaves out all but those from `-e`.

In a folder of extensions, each of these is one:

- a file that ends in `.ts`, `.mts`, `.cts`, `.js`, `.mjs` or `.cjs`; it runs in Node.js 22.15 or
  later (JavaScript also in older versions)
- a `.py` or `.sh` file, or a program; it has to speak the [protocol](#the-protocol) itself
- a folder with an `index` file of these kinds, or with a `package.json` that names files under
  `vh.extensions` or `pi.extensions`

Names that begin with `.` or `_` are skipped. If an extension needs npm packages, give it a folder
with a `package.json` and run `npm install` there.

In the settings, an entry is a path or a command:

```json
{
  "extensions": [
    "tools/my-extension.ts",
    { "name": "db", "command": "uv", "args": ["run", "/home/me/db.py"], "env": { "DB": "test" } }
  ]
}
```

A path is relative to the folder of the settings file, and so is a command that contains a slash.
Arguments are passed on as they are, and the program runs in the folder of the session.

> [!WARNING]
> An extension can do everything that you can. Only install what you trust.

## The JavaScript API

The default export is a function that gets the API. It can be `async`; `vh` waits for it, for up to
10 seconds.

### Tools

```ts
vh.registerTool({
  name: "deploy",
  description: "Deploys the app to staging",
  parameters: { type: "object", properties: { version: { type: "string" } } },
  readOnly: false,
  async execute(id, params, signal, onUpdate, ctx) {
    onUpdate("Uploading");
    const { code, stderr } = await vh.exec("./deploy.sh", [params.version], { signal });
    if (code !== 0) throw new Error(stderr);
    return { content: [{ type: "text", text: "Deployed" }], details: { version: params.version } };
  },
});
```

- `parameters` is a JSON Schema. `vh` checks the input before the call. `Type` from `typebox` and
  `StringEnum` from pi work as well.
- A tool with `readOnly: true` runs without approval, also in plan mode. Any other one needs
  approval like an MCP tool; the rule for it is its name, for example `deploy`.
- The result is a string, an object with `content` (text and images), or any other value, which
  becomes JSON. An error that is thrown goes to the model. `details` stays in the session and in
  events, but the model does not see it.
- `onUpdate` shows progress to the user. `signal` fires when the user stops the call.
- A tool with the name of a built-in one replaces it. It then needs the same approval as the
  original would for the same input.

A conversation keeps the tools that it began with, because changing them would throw away the
model's earlier thinking and the prompt cache. Tools that are registered while the extension loads
or in its `session_start` handler are there from the first message. Later ones come in after a
compaction or in a new session. `setActiveTools(names)` works at any time: the model still sees the
other tools, but calls to them are refused.

### Commands

```ts
vh.registerCommand("fix-issue", {
  description: "Works on an issue",
  hint: "NUMBER",
  async handler(args, ctx) {
    const issue = await fetchIssue(args);
    return { message: `Issue: ${issue.title}`, prompt: `Fix this issue:\n${issue.body}` };
  },
});
```

`message` is for the user, `prompt` goes to the model. A string is a message. A command can return
nothing at all and use `ctx.ui` and `vh.sendUserMessage` instead.

### Hooks

Hooks run before something happens and can change it. If several extensions have the same hook, each
sees what the earlier ones changed.

| Hook | Gets | Can return |
| --- | --- | --- |
| `tool_call` | `toolName`, `toolCallId`, `input` | `{ block: true, reason }`, `{ permission: "allow" }` or `{ permission: "ask" }`. Changes to `event.input` count |
| `tool_result` | the same and `content`, `isError`, `details` | new `content`, `isError` or `details` |
| `input` | `text`, `source` | `{ action: "transform", text }`, `{ action: "handled" }`, `{ block: true, reason }`, `{ context }` |
| `before_agent_start` | `prompt`, `systemPrompt` | `{ message }` or `{ systemPrompt }`; both go to the model beside the message |

- A `tool_call` hook that fails, or gives no answer within 60 seconds, blocks the call, because it
  could be a guard. Time in which it asks the user something does not count.
- `permission: "allow"` skips the question to the user, but not a `deny` or `ask` rule and not plan
  mode.
- The `tool_call` and `tool_result` hooks also run for the calls of subagents.

### Events

`vh.on(name, handler)` also works for events, which only tell what happened:

- as in pi: `session_start`, `session_shutdown`, `session_tree`, `session_compact`, `agent_start`,
  `agent_end`, `agent_settled`, `turn_start`, `turn_end`, `message_end`, `tool_execution_start`,
  `tool_execution_update`, `tool_execution_end`, `model_select`
- every event of the [RPC mode](rpc.md#events), as it is there

Handlers run one after the other, in the order of the events.

### The session

| Call | Does |
| --- | --- |
| `sendUserMessage(content, { deliverAs })` | sends a message as if the user had written it. While the agent works, `"steer"` gets it in after the current step and `"followUp"` after the run |
| `sendMessage({ content }, { deliverAs: "nextTurn" })` | tells the model something with the next message, without starting a run |
| `setState(value, key?)`, `getState(key?)` | keeps data in the session. When the user goes back in the conversation, so does the data |
| `setModel(name)`, `setThinkingLevel(level)`, `setMode(mode)`, `setSessionName(name)` | change the session |
| `addContext(text)` | tells the model something at the start of every conversation |
| `getAllTools()`, `getActiveTools()`, `setActiveTools(names)` | the tools |
| `exec(command, args, { cwd, signal, timeout })` | runs a program; gives `{ stdout, stderr, code, killed }` |

### The context

Handlers get a context as their last argument:

- `cwd`, `projectRoot`, `hasUI` (is there someone to ask?), `signal`, `model`, `thinkingLevel`
- `ui.notify(text, level)`, `ui.setStatus(key, text)`, `ui.confirm(title, message)`,
  `ui.select(title, options)`, `ui.input(title)`. The last three return `undefined`, or `false`
  for `confirm`, if there is no answer.
- `sessionManager.getEntries()`, `getBranch()`, `getSessionId()`, `getSessionFile()` and more
- `isIdle()`, `waitForIdle()`, `abort()`, `compact()`, `getContextUsage()`, `isProjectTrusted()`

In a run without a user (`vh -p`), what a command says with `ui.notify` becomes the output.

### What pi's extensions cannot do here

Custom components and renderers, keyboard shortcuts, model providers, and the events `context`,
`user_bash`, `resources_discover` and `session_before_*` do not exist. Nor do pi's own tools as
functions (`createBashTool` and so on), labels on entries (`setLabel`), and the ways to leave the
session (`newSession`, `fork`, `switchSession`, `navigateTree`, `reload`). An extension that uses one
of these still loads if it can, and `vh` says once what does not work.

## The protocol

`vh` starts the program and speaks JSON-RPC 2.0 with it: one message per line, requests of `vh` on
stdin, everything from the extension on stdout. Other lines on stdout and all of stderr go to
`~/.vocs-harness/logs/extensions/NAME.log`. If the program ends, the last line of its log is the
reason that the user sees, and it is started again when it is needed, up to three times.

This is a complete extension in Python:

```python
import json, sys

def send(**message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)

for line in sys.stdin:
    message = json.loads(line)
    method, params = message.get("method"), message.get("params", {})
    if method == "initialize":
        result = {"tools": [{
            "name": "add",
            "description": "Adds two numbers",
            "readOnly": True,
            "inputSchema": {
                "type": "object",
                "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                "required": ["a", "b"],
            },
        }]}
    elif method == "tool/call":
        result = {"content": str(params["input"]["a"] + params["input"]["b"])}
    elif "id" in message:
        result = {}
    else:
        continue
    send(id=message["id"], result=result)
```

### From vh to the extension

| Method | Parameters | Result |
| --- | --- | --- |
| `initialize` | `protocol` (1), `version`, `name`, `home`, `cwd`, `projectRoot`, `trusted`, `interactive` | what the extension offers, see below |
| `tool/call` | `callId`, `name`, `input` | `content` (text or parts), `isError?`, `details?` |
| `command/run` | `name`, `args` | `message?`, `prompt?` |
| `hook/tool_call` | `callId`, `tool`, `input` | `block?`, `reason?`, `input?`, `permission?` (`allow` or `ask`) |
| `hook/tool_result` | `callId`, `tool`, `input`, `content`, `isError`, `details` | `content?`, `isError?`, `details?` |
| `hook/prompt` | `text` | `text?`, `context?`, `block?`, `reason?`, `handled?` |
| `sync` | | anything, an error too. `vh` asks before the first message of a session and goes on once there is an answer |
| `shutdown` | | anything. The process has 3 seconds to clean up |
| `event` (notification) | an event; its `type` says which | |
| `$/cancel` (notification) | `requestId` | the request is no longer needed |

What the extension offers, all of it optional:

```json
{
  "tools": [{ "name": "", "description": "", "inputSchema": {}, "readOnly": false }],
  "commands": [{ "name": "", "description": "", "hint": "" }],
  "hooks": ["tool_call", "tool_result", "prompt"],
  "events": ["run_end"],
  "context": "Text for the model at the start of every conversation"
}
```

`events` lists the types that the extension wants, or `"*"`. One type exists only here: `session`,
with `state` (as from `session/state`) and `tools`, comes after the start and whenever the user
goes to another session or another point of the conversation.

A part of `content` is `{"type": "text", "text": "…"}` or
`{"type": "image", "data": "BASE64", "mimeType": "image/png"}`.

### From the extension to vh

Requests, once `initialize` has been answered:

| Method | Parameters | Result |
| --- | --- | --- |
| `ui/ask` | `question`, `options?` (`label`, `description?`), `multiple?`, `closed?`: only the options are answers | `answer`, or null if there is none |
| `session/state` | | model, effort, mode, session, usage and more |
| `session/messages` | | `messages` that the model sees |
| `session/send` | `content`, `when?`: `later` (default), `steer`, or `next` to wait for the next message | |
| `session/set` | `model?`, `effort?`, `mode?`, `name?` | the new state |
| `session/abort` | | |
| `session/compact` | `instructions?` | |
| `state/get` | `key?` | `value` |
| `state/set` | `key?`, `value` | |

Notifications:

| Method | Parameters |
| --- | --- |
| `tool/progress` | `callId`, `text` |
| `ui/notify` | `text`, `level?`: `info`, `warning` or `error` |
| `ui/status` | `key?`, `text`; an empty text takes the status away |
| `extension/update` | everything that the extension offers now, as in the answer to `initialize` |
| `$/cancel` | `requestId` |
