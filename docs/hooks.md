# Hooks

A hook is a command of yours that runs at a certain moment: before a tool call, after an edit, when
the agent wants to stop. It can add something to the conversation, change what happens, or forbid it.

Hooks have the format of [Claude Code's hooks](https://code.claude.com/docs/en/hooks), so scripts
written for those work here as well. With `"compat": { "claudeSettings": true }` in your
[settings](settings.md), `vh` even reads them from Claude Code's settings files.

For tools and commands of your own, or for something that needs to keep running, write an
[extension](extensions.md) instead.

## Examples

Format the code after each change, and forbid `npm` in a project that uses `pnpm`:

```json
{
  "hooks": {
    "PostToolUse": [
      {
        "matcher": "Edit|Write",
        "hooks": [{ "type": "command", "command": "cargo fmt" }]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "if": "Bash(npm *)", "command": "echo 'Use pnpm here' >&2; exit 2" }
        ]
      }
    ]
  }
}
```

A hook [gets](#what-a-hook-gets) what the call is about. This one formats only the file that has
changed:

```json
{
  "hooks": {
    "PostToolUse": [
      {
        "matcher": "Edit|Write",
        "hooks": [
          { "type": "command", "command": "npx prettier --write \"$(jq -r .tool_input.file_path)\"" }
        ]
      }
    ]
  }
}
```

It needs [jq](https://jqlang.org), which does not come with Git for Windows. The quotes around `$(…)`
keep paths with spaces and backslashes whole.

Let the agent only stop when the tests pass:

```json
{
  "hooks": {
    "Stop": [
      { "hooks": [{ "type": "command", "command": "npm test > /dev/null 2>&1 || { echo 'The tests fail' >&2; exit 2; }" }] }
    ]
  }
}
```

Tell the agent something at the start of each session:

```json
{
  "hooks": {
    "SessionStart": [
      { "hooks": [{ "type": "command", "command": "echo \"Open tickets: $(cat TICKETS)\"" }] }
    ]
  }
}
```

## Events

| Event | When | The matcher is about | What a hook can do |
| --- | --- | --- | --- |
| `PreToolUse` | before a tool call, and before any question about it | the tool | block, allow, ask, change the input, add context |
| `PermissionRequest` | when you would be asked, also in print mode | the tool | answer for you, change the input |
| `PostToolUse` | after a call that worked | the tool | add context, replace the result |
| `PostToolUseFailure` | after a call that failed | the tool | add context |
| `UserPromptSubmit` | when you send a message | | block it, add context, name the session |
| `Stop` | when the agent is done | | make it go on |
| `SubagentStart` | before a subagent works | its type | add context for it |
| `SubagentStop` | when a subagent is done | its type | make it go on |
| `SessionStart` | when a session begins or goes on | `startup`, `resume`, `clear`, `fork` or `compact` | add context, name the session |
| `SessionEnd` | when a session ends | `clear`, `resume` or `other` | |
| `PreCompact` | before the conversation is summarized | `manual` or `auto` | block it, say what matters |
| `Notification` | when the agent needs you | `permission_prompt`, `question`, `plan` or `idle_prompt` | |

## Which hooks run

A `matcher` that only has letters, digits, `_`, `-`, spaces, `,` and `|` is a list of exact names,
such as `Edit|Write`. Anything else is a regular expression that has to match some part of the name,
such as `mcp__.*__delete`. Without a matcher, or with `*`, the hooks run always.

Tools have the names that they have in Claude Code: `Read`, `Write`, `Edit`, `Bash`, `Grep`, `Glob`,
`WebFetch`, `Agent` (or `Task`), `mcp__server__tool`. The names of `vh` itself work as well.
`general-purpose` and `Explore` are the built-in types of subagents.

`if` takes a [permission rule](permissions.md#rules), for events that are about a tool. The hook only
runs for calls that the rule covers. If a command cannot be understood, the hook runs.

All hooks for an event run at the same time. The same hook in two files runs once.

## Settings of a hook

| | |
| --- | --- |
| `type` | `command` |
| `command` | runs in bash, or in PowerShell if there is no bash |
| `args` | with it, `command` is a program that starts without a shell and gets these arguments as they are |
| `if` | a permission rule that the call has to fit |
| `timeout` | in seconds: 600 without it, 30 for `UserPromptSubmit`, 1.5 for `SessionEnd` |
| `shell` | `bash` or `powershell` |
| `async` | `true`: runs beside the agent. What it has to say reaches the agent with its next request |
| `asyncRewake` | `true`: like `async`, but exit code 2 wakes the agent, which then gets what the hook printed |
| `onFailure` | `block`: if the hook itself fails or takes too long, what it was asked about does not happen. Use this for guards. Without it, or with `continue`, everything goes on |

Commands run in the working folder. `CLAUDE_PROJECT_DIR` is the root of the project, also as
`${CLAUDE_PROJECT_DIR}` in `command` and `args`.

## What a hook gets

A JSON object on standard input:

```json
{
  "hook_event_name": "PreToolUse",
  "session_id": "…",
  "transcript_path": "…",
  "cwd": "/home/me/project",
  "permission_mode": "default",
  "model": "claude-opus-5-6",
  "effort": { "level": "high" },
  "tool_name": "Bash",
  "tool_input": { "command": "npm test" },
  "tool_use_id": "…"
}
```

| Event | More fields |
| --- | --- |
| `PreToolUse` | `tool_name`, `tool_input`, `tool_use_id` |
| `PermissionRequest` | `tool_name`, `tool_input`, `permission_suggestions` |
| `PostToolUse` | as before, and `tool_response`, `duration_ms` |
| `PostToolUseFailure` | as before, and `error`, `is_interrupt`, `duration_ms` |
| `UserPromptSubmit` | `prompt` |
| `Stop`, `SubagentStop` | `last_assistant_message`, `stop_hook_active` (the agent goes on because of a hook), `background_tasks` |
| `SubagentStop` | `agent_transcript_path` |
| `SessionStart` | `source`, `session_title` |
| `SessionEnd` | `reason` |
| `PreCompact` | `trigger`, `custom_instructions` |
| `Notification` | `notification_type`, `message` |

In a subagent, all of them have `agent_id` and `agent_type`. The input of tools for files has
`file_path`, and that of an edit with one replacement `old_string` and `new_string`. The transcript is in the
[format of vh](sessions.md#the-file), not in that of Claude Code.

## What a hook answers

**By exit code.** 0 means that all is well. 2 blocks, and what the hook wrote to standard error says
why. Any other code is a failure: you see a notice, and everything goes on, unless `onFailure` is
`block`.

What a hook prints as plain text reaches the model at `UserPromptSubmit` and `SessionStart`, and the
summary at `PreCompact`.

**As JSON** on standard output, for more than that:

```json
{
  "systemMessage": "You see this",
  "hookSpecificOutput": {
    "permissionDecision": "deny",
    "permissionDecisionReason": "The model sees this",
    "additionalContext": "This as well"
  }
}
```

| Field | |
| --- | --- |
| `systemMessage` | a message for you |
| `continue`: `false`, `stopReason` | ends the run |
| `decision`: `block`, `reason` | blocks; at `Stop`, the agent goes on because of the reason; at `PostToolUse`, the reason is added to the result |

These belong into `hookSpecificOutput`:

| Field | Event | |
| --- | --- | --- |
| `additionalContext` | most | text for the model |
| `permissionDecision` | `PreToolUse` | `allow`, `ask` or `deny`, with `permissionDecisionReason` |
| `updatedInput` | `PreToolUse` | the whole new input |
| `decision` | `PermissionRequest` | `{"behavior": "allow", "updatedInput": …}` or `{"behavior": "deny", "message": …, "interrupt": …}` |
| `updatedToolOutput` | `PostToolUse` | what the model sees instead of the result |
| `sessionTitle` | `SessionStart`, `UserPromptSubmit` | a name for the session |

If hooks disagree, the strictest answer counts. No hook can allow what a `deny` rule forbids, or
answer for you where an `ask` rule wants you to be asked.

A `Stop` hook can make the agent go on eight times in a row. Then it is ignored until the agent has
called a tool again.

## What is different here

Only hooks of the type `command` run. Those of the types `http`, `mcp_tool`, `prompt` and `agent` are
named when `vh` starts and then left out; with `onFailure: "block"`, they block. Events that `vh` does
not have are ignored in Claude Code's files. `updatedPermissions`, `CLAUDE_ENV_FILE` and
`terminalSequence` do nothing.

Hooks of a project only run once you [trust](permissions.md#trust) it. `vh` shows them before you
decide.
