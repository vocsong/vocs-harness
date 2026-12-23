# Sessions

Every conversation is saved as it happens, so nothing is lost when the program or the machine stops.
If a file cannot be written, for example because the disk is full, `vh` says so and goes on. As soon
as there is room again, it saves what is missing.

```sh
vh -c                   # go on with the last session of this folder
vh -r                   # choose one from a list
vh -r "login page"      # by name, by the start of its id, or by its file
vh --fork abc123        # go on with a copy
vh sessions             # list those of this folder, with --all every folder
vh sessions delete abc123
```

In a session, `/resume` switches to another one, `/new` begins an empty one and `/name` gives it a
name. `--no-session` keeps a conversation out of the files.

A session belongs to one folder and is open in one place at a time. If it is open elsewhere already,
`--fork` goes on with a copy.

## Going back

`/rewind`, or Esc twice in an empty field, goes back to one of your earlier prompts. The prompt comes
back into the field, so you can change it and send it again. What came after it is not deleted: the
session is a tree, and you start another branch.

You choose what goes back:

- the conversation and the files,
- only the conversation,
- only the files.

`vh` restores the files that the agent changed with its tools, also through subagents, and undoes what
its commands and your hooks did to these files afterwards, such as formatting them. If one of these
files changed while a command or a hook was running, that can also have been you, so you are told where
that version is. A file that somebody else has changed since, or between two changes of the agent,
stays as it is, and you are told.
What commands did to other files, for example `rm` or a code generator, cannot be undone. This is no
replacement for git.

`/tree` shows the whole tree and goes to any point on any branch. `/fork` makes a new session from the
current branch.

## Exporting

`vh export` writes a session as one HTML page without scripts, to read or to share. It takes the last
session of the folder, or the one that you name, and `-o` chooses the file. `/export` does the same
for the running session.

The page has everything that the agent read and ran on the current branch, so look through it before
you pass it on: file contents and command output can hold secrets.

## The file

`~/.vocs-harness/sessions/<folder>/<time>_<id>.jsonl` has one JSON object per line. Subagents have
files of their own in `agents/` beside it. The first line describes the session:

```json
{ "type": "session", "version": 1, "id": "…", "timestamp": "2026-12-23T09:30:00Z", "cwd": "/home/me/project" }
```

A forked session and that of a subagent also have `parent`, the id of the session that they came from.

Every other line is an entry:

```json
{ "id": "8f3a…", "parentId": "77c1…", "timestamp": "…", "type": "message", "message": { "role": "user", "content": [{ "type": "text", "text": "Hi" }], "origin": "prompt" } }
```

Lines are only added, never changed. `parentId` makes them a tree. The conversation is the path from
the last entry up to the root; an entry of the type `head` says that it goes on somewhere else.

| `type` | Fields | |
| --- | --- | --- |
| `prefix` | `system`, `tools`, `web_search`, `effort` | the system prompt and tools, which stay the same until a compaction |
| `message` | `message` | see below |
| `model` | `provider`, `model`, `lent` | from here on, this model. If `lent` is `true`, a command wants it only until the agent is done |
| `effort` | `level`, `lent` | the same for the effort |
| `mode` | `mode` | the permission mode that the model knows of |
| `compaction` | `trigger`, `tokens_before`, `usage` | the context starts anew here, and what follows repeats what is still needed |
| `file_change` | `path`, `before`, `after`, `cause` | hashes of the contents in `~/.vocs-harness/checkpoints`, or `null` if there was no file. `cause` is `tool`, `command` if it changed while a command or a hook ran, or `undo` for a rewind |
| `agent` | `agent`, `kind`, `description`, `session` | a subagent and its file |
| `spend` | `source`, `usage` | tokens outside the conversation |
| `label` | `target`, `label` | a name for an entry |
| `name` | `name` | the name of the session |
| `head` | `target` | go on from this entry |
| `no_images` | `target`, `reason` | the provider refused the images of this message, so from here on a text stands in their place |
| `custom` | `name`, `data` | data of an extension |

The messages:

| `role` | Fields |
| --- | --- |
| `user` | `content`: parts of the type `text` or `image`; `origin`: `prompt`, `steer`, `follow_up` or `shell` for what comes from you, `context`, `summary` or `system` for what `vh`, hooks and extensions add |
| `assistant` | `content`: parts of the type `text`, `thinking`, `tool_use` and others, as the provider sent them; `api`, `provider`, `model`, `stop_reason`, `usage` |
| `tool_results` | `results`: for each call `tool_use_id`, `tool_name`, `content`, `is_error`, `details` |
| `note` | `text`: a message from `vh` itself |
| `effort` | `level`: another effort from here on |

`usage` counts `input`, `output`, `cache_read`, `cache_write` and `thinking` tokens, and has the `cost`
in dollars.
