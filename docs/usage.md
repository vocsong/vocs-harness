# Using vh

```sh
vh                                       # start in this folder
vh "fix the failing test"                # start with a prompt
vh -c                                    # go on with the last session of this folder
vh -r                                    # choose an earlier session from a list
vh -m sonnet:high @notes.md "do it"      # choose a model and attach a file
vh -p "what does main.rs do?"            # print the answer and exit
```

`vh doctor` checks whether everything is there: the shell, git, credentials, settings, servers. How
to sign in or use another provider is in [Models](models.md).

The agent works in the folder where you start it. It reads files there without asking and asks
before it changes something or runs a command that could; see [Permissions](permissions.md). If the
folder brings settings of its own, such as hooks, `vh` asks whether you trust it. Until you do, they
are off.

## Prompts

- **Enter** sends. For a new line, press Shift+Enter or Ctrl+J, or end the line with `\`.
- `@` and a path mention a file, and the agent reads it if it needs to. Tab completes it. Images
  behind an `@` are attached, and so are images that you paste with Ctrl+V.
- `/` starts a [command](#slash-commands), one of [your own](customizing.md#commands) or a
  [skill](customizing.md#skills).
- `!git status` runs a command in the shell. The agent sees it and its output with your next
  message. With `!!`, the command stays between you and the shell.
- **Up** in an empty field brings back earlier prompts, and Ctrl+R searches them.

### While the agent works

You can go on writing. What happens to a message depends on how you send it:

| Key | The message |
| --- | --- |
| Enter | reaches the agent after its current step, so you can steer it |
| Alt+Enter or Ctrl+Q | waits until the agent is done |
| Up in an empty field, Alt+Up | takes waiting messages back into the field |

**Esc** stops the agent. What it did stays, and messages that it has not seen yet come back into the
field. Pressing Esc twice in an empty field goes back to an [earlier prompt](sessions.md#going-back).

When the agent needs an answer, a dialog takes the place of the field, once you have stopped typing.
The arrow keys, a number or `y` go to a choice, and only **Enter** takes it, also if you have put
`send` on [another key](#keys). Anything else that you write is an answer in words: the agent may not
do what it wanted, and reads why. **Esc** says no and stops the agent.

Nothing that you type approves something by accident. Enter counts once you can have read the
question: after a quarter of a second, or after a whole one if there is a text in the field. Words that
you go on writing before that still get into the field, and the question waits for your next pause.

The title of the window shows `●` while the agent works and `?` while it waits for you. If your
terminal reports that it is not in front, it also rings the bell; `"bell": false` in the
[settings](settings.md) turns that off.

### Long work

Commands that take long can run in the background, and so can subagents. The agent is told when they
end, and goes on by itself if it was idle. `/jobs` shows them.

When the conversation gets too long for the model, a summary takes its place and the work goes on;
see [Compaction](models.md#compaction).

## Slash commands

| Command | |
| --- | --- |
| `/help` | show the important keys, and all commands |
| `/keys` | show all keys, and their names for the settings |
| `/model [name]` | choose the model |
| `/effort [level]`, `/thinking` | choose how hard the model works |
| `/mode [mode]` | choose what the agent may do without asking |
| `/plan [prompt]` | switch to plan mode, which changes nothing |
| `/new`, `/clear` | start a new conversation |
| `/resume [session]`, `/sessions` | go on with an earlier session of this folder |
| `/rewind`, `/undo`, `/checkpoint` | go back to an earlier prompt, also with files |
| `/tree` | go to any point of the session, on any branch |
| `/fork` | go on in a copy of the session |
| `/name [name]`, `/rename` | name the session |
| `/compact [what to keep]` | summarize the conversation to free the context |
| `/copy` | copy the last answer |
| `/export [file]` | write the conversation as an HTML page |
| `/session`, `/status`, `/cost`, `/usage` | show the session, its files and its cost |
| `/jobs`, `/tasks` | show background jobs. `/jobs job_1` shows the output of one, `/jobs stop job_1` stops it |
| `/permissions`, `/allow` | show the permission rules. `/permissions allow Bash(npm test:*)` allows something until the session ends |
| `/mcp` | show the MCP servers. `/mcp reconnect github` starts one again |
| `/extensions` | show the extensions |
| `/skills` | show the skills |
| `/agents` | show the types of subagents |
| `/init` | let the agent write an AGENTS.md for this project |
| `/trust` | [trust](permissions.md#trust) this project: its hooks, servers, extensions and rules |
| `/reload` | read instructions, skills, commands and extensions again |
| `/quit`, `/exit` | quit |

## Keys

| Key | Name | |
| --- | --- | --- |
| Enter | `send` | send (a working agent gets it after its current step) |
| Alt+Enter, Ctrl+Q | `queue` | send once the agent is done |
| Alt+Up, Alt+Q | `unqueue` | take waiting messages back into the field |
| Shift+Enter, Ctrl+J, Ctrl+Enter | `newLine` | new line |
| Esc | `stop` | stop the agent or leave a menu; twice: rewind to a prompt |
| Ctrl+C | `cancel` | stop the agent, empty the field, or quit |
| Ctrl+D | `quit` | quit, if the field is empty |
| Shift+Tab | `mode` | next permission mode |
| Ctrl+P, Alt+P | `model` | choose a model |
| Ctrl+O | `details` | show or hide all output and thinking |
| Ctrl+G | `openEditor` | write in your own editor (`$VISUAL` or `$EDITOR`) |
| Ctrl+V, Alt+V | `pasteImage` | paste an image or text from the clipboard |
| Ctrl+X | `copyReply` | copy the last answer |
| Ctrl+R | `history` | search what you wrote before |
| Ctrl+L | `redraw` | draw everything again |
| Ctrl+Z, not on Windows | `suspend` | suspend (`fg` brings it back) |
| Tab | `complete` | complete a command or a file name |
| Up, Down | `up`, `down` | move, or the message before and after |
| PageUp, PageDown | `pageUp`, `pageDown` | move by a page in menus |
| Left, Ctrl+B; Right, Ctrl+F | `left`, `right` | one character |
| Ctrl+Left, Alt+Left, Alt+B; Ctrl+Right, Alt+Right, Alt+F | `wordLeft`, `wordRight` | one word |
| Home, Ctrl+A; End, Ctrl+E | `lineStart`, `lineEnd` | start and end of the line |
| Backspace, Shift+Backspace, Ctrl+H; Delete | `deleteBack`, `deleteForward` | delete a character |
| Ctrl+W, Alt+Backspace, Ctrl+Backspace; Alt+D, Alt+Delete, Ctrl+Delete | `deleteWordBack`, `deleteWord` | delete a word |
| Ctrl+U; Ctrl+K | `deleteToStart`, `deleteToEnd` | delete to the start or end of the line |
| Ctrl+Y; Alt+Y | `yank`, `yankOlder` | insert what was deleted last; then: what was deleted before that |
| Ctrl+-; on Windows also Ctrl+Z, elsewhere also Ctrl+/, Ctrl+_ and Ctrl+7 | `undo` | undo |

The names are for the settings. A key, several, or none:

```json
{
  "keys": {
    "send": "ctrl+enter",
    "newLine": ["enter", "shift+enter"],
    "copyReply": []
  }
}
```

A key is a character or one of `enter`, `escape`, `tab`, `space`, `backspace`, `delete`, `insert`,
`home`, `end`, `pageup`, `pagedown`, `up`, `down`, `left`, `right`, `f1`…`f12`, with `ctrl+`, `alt+`
and `shift+` before it. Some terminals cannot tell all of them apart, for example Shift+Enter and
Enter.

## Print mode

`vh -p` prints the answer and exits, for scripts and CI. It also starts by itself if there is no
terminal.

```sh
git diff | vh -p "review this"
vh -p --output-format json "which licences do we use?" | jq -r .result
vh -p --allow "Bash(cargo test:*)" --permission-mode acceptEdits "fix the tests"
```

What comes through a pipe goes behind the prompt, or is the prompt if there is none. It has to begin
within three seconds.

Nobody can approve anything here, so the agent is told that it may not do what would need a question.
Allow what it needs with `--allow` or a [mode](permissions.md#modes). Background jobs end with the
program.

| `--output-format` | |
| --- | --- |
| `text` | only the answer |
| `json` | one object with the answer, the cost and the session |
| `stream-json` | one object per line: first the session, then all [events](rpc.md#events), then what `json` gives. `--partial` adds the text as the model writes it |

```json
{
  "type": "result",
  "subtype": "success",
  "is_error": false,
  "result": "The answer",
  "outcome": { "kind": "done" },
  "num_turns": 3,
  "duration_ms": 8120,
  "total_cost_usd": 0.0421,
  "usage": {
    "input_tokens": 5120,
    "output_tokens": 480,
    "cache_read_input_tokens": 9216,
    "cache_creation_input_tokens": 2048
  },
  "session_id": "…",
  "session_file": "…",
  "model": "anthropic/claude-opus-5-6"
}
```

`subtype` is `success`, `error_max_turns`, `error_empty_reply` or `error_during_execution`. The exit code is 0 if the
agent finished, 1 if it did not, and 130 if it was stopped.

For a program that wants to talk back, there is [RPC](rpc.md), and for editors [ACP](acp.md).

## Options

| Session | |
| --- | --- |
| `-C`, `--cwd DIR` | work in this folder instead of the current one |
| `-c`, `--continue` | go on with the last session of this folder |
| `-r`, `--resume [SESSION]` | go on with a session, given by id, name or file; without a value, choose one |
| `--fork SESSION` | go on with a copy of a session |
| `--no-session` | do not save the session |
| `-n`, `--name NAME` | give the session a name |

| Model | |
| --- | --- |
| `-m`, `--model MODEL` | the model, for example `opus`, `sonnet:high` or `openai/gpt-5.5` |
| `--effort LEVEL` | `low`, `medium`, `high`, `xhigh` or `max` |
| `--max-turns N` | stop after this many requests to the model |
| `--system-prompt TEXT` | replace the system prompt; `@file` reads it from a file |
| `--append-system-prompt TEXT` | add to the system prompt; `@file` reads it from a file |
| `--no-instructions` | leave out AGENTS.md and CLAUDE.md files |

| Permissions | |
| --- | --- |
| `--permission-mode MODE` | what the agent may do without asking |
| `--yolo` | never ask, and allow everything except what a deny rule forbids |
| `--allow RULE`, `--deny RULE` | allow or forbid matching calls; can be given several times |
| `--add-dir DIR` | open another folder as well |
| `--trust` | trust this project, just this once |

| Tools | |
| --- | --- |
| `-t`, `--tools TOOLS` | offer only these tools, separated by commas; `minimal` means read, write, edit and bash |
| `--exclude-tools TOOLS` | leave out these tools |
| `-e`, `--extension PATH` | load an extension from this file or folder |
| `--no-extensions` | do not load the extensions in your folders and settings |

| Output | |
| --- | --- |
| `-p`, `--print` | print the answer and exit |
| `--output-format FORMAT` | what `--print` writes |
| `--partial` | include text in `stream-json` as the model writes it |
| `--verbose` | show tool calls on stderr while `--print` works |

An argument like `@file` attaches that file. Several of Claude Code's names work as well, such as
`--dangerously-skip-permissions`, `--allowedTools` and `--disallowedTools`.

## Other commands

| Command | |
| --- | --- |
| `vh sessions` | list the sessions of this folder, with `--all` of every folder. `vh sessions delete ID` deletes one |
| `vh export [SESSION]` | write a session as an [HTML page](sessions.md#exporting). `-o`, `--output FILE` says where, and `-` prints it |
| `vh models [NAME]` | list the [models](models.md) |
| `vh trust [DIR]` | show what a folder wants to do, and [trust](permissions.md#trust) it. `-y`, `--yes` does not ask, `--revoke` takes it back, `--list` shows all answers |
| `vh mcp` | list, add and remove [MCP servers](mcp.md) |
| `vh extensions` | list [extensions](extensions.md) and check that they start |
| `vh config` | show or change your [settings](settings.md) |
| `vh rpc` | take commands as [JSON lines](rpc.md) |
| `vh acp` | work with an [editor](acp.md) |
| `vh doctor` | check the setup |

`vh sessions`, `vh models`, `vh mcp list`, `vh mcp tools` and `vh extensions` print JSON with
`--json`.
