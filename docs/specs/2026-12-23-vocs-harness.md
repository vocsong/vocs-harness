# vocs-harness: a Rust coding-agent harness

Status: settled by the builder, 2026-12-23. The user asked for this to be built without questions or
sign-off gates, so every decision below is a default that can be changed later.

pi has a small, transparent core, a session tree, a message queue and an open extension surface, but
no permissions, no rewind and no subagents. Claude Code has those, with a heavier core and one
provider. This harness keeps pi's core and adds Claude Code's safety and orchestration, as one
native binary called `vh`.

## Settled decisions

1. **Shape.** One crate (`vocs-harness`, library + `vh` binary). User data in `~/.vocs-harness`
   (`VH_HOME` overrides it), project data in `.vocs-harness/`.
2. **Append-only history.** Everything sent to the model stays as sent. The system prompt and tool
   definitions are frozen per context and stored in the session file, so a resume replays the same
   bytes. Current Claude models reject edited histories, and prompt caching depends on it too.
3. **The system prompt holds no per-session facts.** Folder, date, git branch, instruction files and
   skill lists go in one context message at the start of a context.
4. **Compaction starts a fresh context** from one summary. Only the last message of the user is kept
   as it is, so that a task that is under way does not get lost.
5. **Providers.** Anthropic through the official `anthropic` SDK, pinned to `=0.5.0`. It handles
   credentials (including `ant auth login`), transport and errors; the request body is built here so
   that history is replayed exactly. Everything else goes through one OpenAI-compatible provider that
   speaks Chat Completions and, for OpenAI and xAI, the Responses API, because their newer models
   give their full reasoning and tool use only there.
6. **Default model** `claude-opus-5-6` at effort `medium`. Refusal fallbacks are on for models that
   support them.
7. **Tools.** pi's four (`read`, `write`, `edit`, `bash`) plus `grep`, `glob`, `web_fetch`, `agent`,
   `ask_user`, `exit_plan` and `jobs`. `--tools minimal` gives pi's four. No todo tool.
8. **MCP costs one tool, not hundreds.** A single `mcp` tool searches, describes and calls.
   Permission rules still see `mcp__server__tool`.
9. **Permissions.** Claude Code's modes (`default`, `acceptEdits`, `plan`, `dontAsk`,
   `bypassPermissions`) and rule syntax (`Bash(npm test:*)`). Deny beats ask beats allow. The calls of
   one reply are checked together, so that all questions come first. What nobody was asked about is
   checked once more right before it runs, because the calls before it can change what it does.
10. **Hooks** use Claude Code's JSON contract, so existing hook scripts work. That covers command
    hooks for the twelve events that exist here, with `if`, `args`, `async` and `onFailure`. A hook
    that cannot work here, such as one of the type `http`, is named at the start and never skipped in
    silence.
11. **Extensions are child processes** speaking JSON-RPC over stdio, in any language. They can add
    tools and commands, block or change tool calls, and prompt the user.
12. **Project trust.** Hooks, MCP servers, extensions and allow rules from a project load only after
    the user trusts that folder. The question lists what the project wants to do, in the interface and
    in `vh trust`. Nothing is trusted without a yes: where nobody can answer, `vh trust` needs `--yes`.
    Without trust, files of a project can only make things stricter. They cannot choose a model or an
    effort either, because these cost money, and they cannot be links that lead out of the project.
13. **Rewind** restores files changed by `write` and `edit`, and moves the conversation. Shell side
    effects are not tracked, and the UI says so.
14. **TUI** draws inline and keeps the terminal's own scrollback. Finished output is printed once;
    only the live area at the bottom is redrawn.
15. **Machine interfaces.** `-p` (text, json, stream-json), `rpc` (JSONL, shaped like pi's) and `acp`
    (Agent Client Protocol, for Vocs Code, Zed and others).
16. **The manual is in the program.** Its pages are written to `~/.vocs-harness/docs`, and the agent
    knows where they are, so it can answer questions about itself and set itself up. Tests compare the
    pages with the code: every setting, command, key, option and event has to be described.
17. **A harmless command is one that is understood.** The check follows `cd` through a line, knows
    what the shell makes of words, and asks when it cannot tell which file or program is meant. What is
    harmless is listed, down to the single option: a forgotten entry costs a question, not a file.
    Rules that forbid something work the other way round and apply in doubt.
18. **Git settings need trust, too.** A repository can name programs that run on `git status`. The
    harness reads those settings without git, also those of submodules, and neither it nor a harmless
    command runs git there until the user agrees, for the project or with a rule `Git(folder)` for that
    repository. What counts as a repository is what git takes for one, and git is generous. So a
    folder with a file called `HEAD` is one, and everything in it is protected like `.git`.
    Instruction files of such a project cannot include files from outside.
19. **Only Enter answers a question.** Someone may be typing when a question appears, so no letter or
    digit decides anything, and keys from before the question do not count.
20. **Command, skill and agent files of Claude Code and pi work as they are.** What such a file sets,
    its rules, model and effort, applies until the agent is done with that message. Commands in it
    (`` !`git status` ``) need permission like those of the agent. A field that has no effect here is
    named and never dropped in silence. The user's own commands take the place of built-in ones with
    the same name, those of an untrusted project do not. `rules` folders are read as well, and a file
    with `paths` in it comes in when the work gets to such a file.
21. **A file belongs to its user.** A rewind, a write and an edit never overwrite what somebody else
    changed in the meantime, and an edit keeps the encoding and the typography of what it leaves
    alone.

## Behaviour

| ID | Given | Then |
| --- | --- | --- |
| A1 | A mock API that ties each thinking block to the exact prefix that produced it, and a session with steering, a mode change, an effort change, a resume, a branch and a compaction | No request replays an edited history |
| A2 | A file with CRLF line ends, a BOM or smart quotes | `edit` changes only the requested lines and keeps the file's own style |
| A3 | Several edits in one call, one of which is missing or ambiguous | Nothing is written, and the error names the edit |
| A4 | A command that prints more than 2000 lines or 50 KB | The model gets the tail and the path of the full log |
| A5 | A timeout, or Esc | The command's whole process tree is gone, and every tool call still has a result |
| A6 | A message sent while tools run | It reaches the model after that batch, before its next reply |
| A7 | A message queued as a follow-up | It is sent only when the agent would otherwise stop |
| A8 | Default mode | Reads in the workspace and read-only commands run; edits and other commands ask |
| A9 | `Bash(git status:*)` is allowed | `git status && rm -rf x` still asks |
| A10 | Plan mode | Edits and non-read-only commands are refused until the plan is approved |
| A11 | A Claude Code `PreToolUse` hook that exits 2 | The call is blocked and its stderr reaches the model |
| A12 | An untrusted project with hooks, MCP servers, allow rules or git settings that name programs | None of them take effect |
| A13 | Files edited over several prompts | Rewinding to a prompt restores them, and skips files changed by someone else since |
| A14 | A 429, 529 or a stream that dies half-way | The request is retried with backoff, and partial output is discarded |
| A15 | A refusal, a cut-off reply or an empty reply | It is reported as such; no tool call from it runs |
| A16 | The context passes its limit | It is compacted once and the task continues |
| A17 | A background command | The agent is told when it ends, without polling |
| A18 | Two `agent` calls in one reply | They run at the same time, and each can be resumed later |
| A19 | An MCP server over stdio or HTTP | Its tools can be found and called, through the permission rules |
| A20 | An extension | It adds a tool and a command, and can block a call |
| A21 | `vh -p` | It prints only the answer, and the exit code says whether it worked |
| A22 | The real ACP SDK as a client | It can start, prompt, approve, cancel and resume a session |
| A23 | The TUI in a real pseudo-terminal | A prompt, a tool approval, streaming and exit all work |
| A24 | A crash during a tool call | The session resumes with a valid history |
| A25 | Somebody types while a question appears | Nothing is approved until they press Enter |
| A26 | A command file with `allowed-tools`, `model` and `` !`command` `` | The command runs first, with permission, and what the file allows ends with that run |
| A27 | An agent file with `disallowedTools` and `permissionMode: plan` | The subagent has no such tool and changes nothing |
| A28 | `vh trust` in a project with hooks | It shows them and trusts nothing without a yes |
| A29 | SIGTERM, SIGHUP or a closed connection | The commands and jobs of the agent end, too |
| A30 | A settings file with one wrong value | Everything else in it applies, above all its `deny` rules, and the mistake is named |

## Test seams

- **The mock Messages API** (an HTTP server in the tests) is the main seam. It speaks the real SSE
  format, signs thinking blocks over their prefix and rejects a mismatch as the real API does. It
  covers A1, A6, A7 and A14–A18. It cannot prove that the live API accepts a request; that needs a
  key, and there was none on the build machine.
- **A scripted provider** in-process for loop logic that does not depend on the wire.
- **Temp folders and real processes** for tools, hooks, MCP, extensions and checkpoints.
- **A virtual terminal** for the renderer, and a pseudo-terminal running the real binary for A23.
- **A client written for the tests** for A22, in `tests/acp.rs`. The published ACP SDK is run by hand
  with `scripts/acp-sdk.mjs`, because a test would have to download it first.

## Slices

| id | slice | depends on | acceptance |
| --- | --- | --- | --- |
| S1 | Types, session tree, paths, settings | none | A24, A30 |
| S2 | Providers, model catalog, retries, mock API | S1 | A14, A15 |
| S3 | Tools and background jobs | S1 | A2–A5 |
| S4 | Permissions, hooks, trust, checkpoints | S1 | A8–A13 |
| S5 | Agent loop, prompt, compaction, resources, subagents | S2–S4 | A1, A6, A7, A16–A18, A26, A27 |
| S6 | Command line, print, JSON and RPC modes | S5 | A21, A28, A29 |
| S7 | ACP | S5 | A22 |
| S8 | MCP and extensions | S5 | A19, A20 |
| S9 | Terminal UI | S5 | A23, A25 |
| S10 | HTML export, docs, CI | all | docs match behaviour |

- [x] S1
- [x] S2
- [x] S3
- [x] S4
- [x] S5
- [x] S6
- [x] S7
- [x] S8
- [x] S9
- [x] S10

## Out of scope

- OS-level sandboxing of commands. Permissions are a policy layer, not a security boundary.
- OAuth for MCP servers, subscription logins, and the Bedrock, Vertex and Foundry endpoints.
- Themes, vim mode, voice, and an extension marketplace.
