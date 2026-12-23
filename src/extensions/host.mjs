// Runs one extension of vh that is a JavaScript or TypeScript module.
//
// vh starts it as `node host.mjs FILE` and talks JSON-RPC with it on stdin and stdout; see
// docs/extensions.md. The default export of the module gets an API that follows the one of pi's
// extensions, so that many of those run here as they are.

import { spawn } from "node:child_process";
import { EventEmitter } from "node:events";
import { existsSync, readFileSync, statSync } from "node:fs";
import * as nodeModule from "node:module";
import { dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const file = process.argv[2];

// Connection --------------------------------------------------------------------------------------

// Only messages may go to stdout. Whatever else is printed ends up in the log of the extension.
const write = process.stdout.write.bind(process.stdout);
process.stdout.write = process.stderr.write.bind(process.stderr);

let nextId = 1;
/** Our requests that have no answer yet. */
const waiting = new Map();
/** What stops the requests that we work on. */
const serving = new Map();

function send(message) {
  // The first line break ends whatever a child process may have written to our stdout.
  write(`\n${JSON.stringify({ jsonrpc: "2.0", ...message })}\n`);
}

function notify(method, params) {
  send({ method, params });
}

/** Sends a request. It is taken back when the signal fires. */
function request(method, params = {}, signal = undefined) {
  const answer = new Promise((resolve, reject) => {
    const id = nextId++;
    const cancel = () => {
      if (waiting.delete(id)) {
        notify("$/cancel", { requestId: id });
        reject(new DOMException("cancelled", "AbortError"));
      }
    };
    if (signal?.aborted) return reject(new DOMException("cancelled", "AbortError"));
    signal?.addEventListener("abort", cancel, { once: true });
    const done = (settle) => (value) => {
      signal?.removeEventListener("abort", cancel);
      settle(value);
    };
    waiting.set(id, { resolve: done(resolve), reject: done(reject) });
    send({ id, method, params });
  });
  // Many callers do not wait for the answer, and for them a failure must not end the process.
  answer.catch((error) => {
    if (error.name !== "AbortError") console.error(`${method} failed: ${error.message}`);
  });
  return answer;
}

function receive(message) {
  if (message.method === undefined) {
    const waiter = waiting.get(message.id);
    waiting.delete(message.id);
    if (message.error) waiter?.reject(new Error(message.error.message));
    else waiter?.resolve(message.result);
  } else if (message.method === "$/cancel") {
    serving.get(message.params.requestId)?.abort();
  } else if (message.method === "event") {
    follow(message.params);
    // One after the other, as handlers build on what earlier ones did.
    settled = settled.then(() => dispatch(message.params));
  } else if (message.id !== undefined) {
    serve(message);
  }
}

/** Fulfilled once all events so far were handled. */
let settled = Promise.resolve();

async function serve({ id, method, params }) {
  const controller = new AbortController();
  serving.set(id, controller);
  try {
    if (!Object.hasOwn(methods, method)) {
      return send({ id, error: { code: -32601, message: `Method not found: ${method}` } });
    }
    await settled;
    const result = await methods[method](params, controller.signal);
    publish();
    send({ id, result: result ?? {} });
  } catch (error) {
    if (!controller.signal.aborted) console.error(error);
    send({ id, error: { code: -32603, message: messageOf(error) } });
  } finally {
    serving.delete(id);
  }
}

function listen() {
  let parts = [];
  process.stdin.setEncoding("utf8");
  process.stdin.on("data", (chunk) => {
    let start = 0;
    // Only this character ends a message. JSON strings can hold other line separators.
    for (let end; (end = chunk.indexOf("\n", start)) >= 0; start = end + 1) {
      const line = parts.join("") + chunk.slice(start, end);
      parts = [];
      if (line.trim()) receive(JSON.parse(line));
    }
    parts.push(chunk.slice(start));
  });
  process.stdin.on("end", () => process.exit(0));
}

function messageOf(error) {
  return String(error?.message ?? error);
}

process.removeAllListeners("warning");
process.on("warning", (warning) => {
  // Reading TypeScript is still experimental in Node.js 22, which is no news to anyone here.
  if (warning.name !== "ExperimentalWarning") console.error(warning.stack);
});
process.on("uncaughtException", (error) => {
  console.error(error);
  // vh shows the last line to the user.
  console.error(messageOf(error));
  process.exit(1);
});

// Session -----------------------------------------------------------------------------------------

/** What `initialize` said. */
let info = {};
/** What is known about the session. */
const state = { running: false, tools: [] };
let idle = [];

/** Keeps `state` up to date, before any handler sees the event. */
function follow(event) {
  switch (event.type) {
    case "session":
      Object.assign(state, event.state, { tools: event.tools });
      break;
    case "run_start":
      state.running = true;
      break;
    case "run_end":
      state.running = false;
      idle.forEach((resolve) => resolve());
      idle = [];
      break;
    case "usage":
      state.contextTokens = event.contextTokens;
      state.contextLimit = event.contextLimit;
      break;
    case "model_changed":
      state.model = event.model;
      state.effort = event.effort;
      break;
    case "mode_changed":
      state.mode = event.mode;
      break;
  }
}

/** The events for `follow`. */
const FOLLOWED = ["session", "run_start", "run_end", "usage", "model_changed", "mode_changed"];

/** Reads the session file, which is where pi's extensions look for their state. */
const sessionManager = {
  read: { size: -1, entries: [], leaf: null },

  load() {
    const path = state.sessionFile;
    if (!path || !existsSync(path)) return { entries: [], leaf: null };
    // The file only ever grows.
    const { size } = statSync(path);
    if (size !== this.read.size || path !== this.read.path) {
      const entries = [];
      let leaf = null;
      for (const line of readFileSync(path, "utf8").split("\n").slice(1)) {
        try {
          const entry = JSON.parse(line);
          leaf = entry.type === "head" ? entry.target : entry.id;
          entries.push(entry);
        } catch {
          // An empty or damaged line.
        }
      }
      this.read = { path, size, entries, leaf: leaf ?? null };
    }
    return this.read;
  },

  getEntries() {
    return this.load().entries.flatMap(piEntries);
  },

  getBranch(from = undefined) {
    const { entries, leaf } = this.load();
    const byId = new Map(entries.map((entry) => [entry.id, entry]));
    const branch = [];
    for (let at = byId.get(from ?? leaf); at; at = byId.get(at.parentId)) branch.push(at);
    return branch.reverse().flatMap(piEntries);
  },

  getEntry(id) {
    return this.load().entries.filter((entry) => entry.id === id).flatMap(piEntries)[0];
  },

  getLeafId() {
    return this.load().leaf;
  },

  getLeafEntry() {
    return this.getEntry(this.getLeafId());
  },

  getSessionId: () => state.sessionId,
  getSessionFile: () => state.sessionFile ?? undefined,
  getSessionName: () => state.sessionName ?? undefined,
  getCwd: () => info.cwd,
};

/** Turns one of our entries into the entries that pi would have for it. */
function piEntries({ id, parentId, timestamp, ...entry }) {
  const base = { id, parentId, timestamp };
  if (entry.type === "message") {
    return piMessages(entry.message).map((message) => ({ ...base, type: "message", message }));
  }
  const own = `extension:${info.name}:`;
  if (entry.type === "custom" && entry.name.startsWith(own)) {
    const customType = entry.name.slice(own.length);
    return [{ ...base, type: "custom", customType, data: entry.data }];
  }
  return [{ ...base, ...entry }];
}

function piMessages(message) {
  switch (message.role) {
    case "user":
      return [{ role: "user", content: message.content.map(piBlock) }];
    case "assistant":
      return [piReply(message)];
    case "tool_results":
      return message.results.map(piResult);
    default:
      return [];
  }
}

function piReply({ content, provider, model, stop_reason, usage }) {
  const stopReason = stop_reason === "tool_use" ? "toolUse" : "stop";
  return { role: "assistant", content: content.map(piBlock), provider, model, stopReason, usage };
}

function piResult({ tool_use_id, tool_name, content, details, is_error }) {
  return {
    role: "toolResult",
    toolCallId: tool_use_id,
    toolName: tool_name,
    content: content.map(piBlock),
    details,
    isError: is_error ?? false,
  };
}

function piBlock(block) {
  switch (block.type) {
    case "tool_use":
      return { type: "toolCall", id: block.id, name: block.name, arguments: block.input };
    case "image":
      return { type: "image", data: block.source.data, mimeType: block.source.media_type };
    default:
      return block;
  }
}

// The API -----------------------------------------------------------------------------------------

const tools = new Map();
const commands = new Map();
const handlers = new Map();
const contexts = [];
/** Tools that this extension has switched off. The model still sees them, but cannot use them. */
let off = new Set();
const warnings = new Set();
/** What this extension uses and vh does not have. */
const missing = new Set();
let started = false;

/** What this extension adds to vh. */
function offer() {
  const names = [...handlers.keys()];
  const events = new Set([...FOLLOWED, ...names.flatMap((name) => NEEDS[name] ?? [])]);
  for (const name of names) if (EVENTS.has(name)) events.add(name);
  if (handlers.has("before_agent_start")) events.add("compaction_end");
  return {
    tools: [...tools.values()].map((tool) => ({
      name: tool.name,
      description: [tool.description, ...(tool.promptGuidelines ?? [])].join("\n"),
      inputSchema: tool.parameters ?? tool.inputSchema,
      readOnly: tool.readOnly ?? false,
    })),
    commands: [...commands].map(([name, { description = "", hint = "" }]) => ({
      name,
      description,
      hint,
    })),
    hooks: [...new Set([...names, off.size && "tool_call"].map((name) => HOOKS[name]))].filter(Boolean),
    events: [...events],
    context: contexts.join("\n\n") || undefined,
  };
}

let changed = false;

/** Something was added. What comes at once is sent at once. */
function add() {
  if (!started || changed) return;
  changed = true;
  queueMicrotask(publish);
}

function publish() {
  if (changed) notify("extension/update", offer());
  changed = false;
}

/** Tells the user something about this extension, but only once. */
function warn(text) {
  if (warnings.has(text)) return;
  warnings.add(text);
  // Before the start, the warnings go out with the answer to `initialize`.
  if (started) notify("ui/notify", { level: "warning", text });
}

function lacks(what) {
  if (started) warn(`${what} does not work in vh`);
  // The user gets one line for all of these.
  else missing.add(what);
}

/** Answers every name that `target` lacks with a function that does nothing but warn. */
function lenient(target, prefix) {
  return new Proxy(target, {
    get(target, key) {
      if (key in target || typeof key === "symbol" || key === "then" || key === "toJSON") {
        return target[key];
      }
      return () => lacks(`${prefix}${key}`);
    },
  });
}

/** What our events are called in pi, or what a handler for one of pi's events needs. */
const NEEDS = {
  session_start: ["session"],
  session_tree: ["session"],
  session_shutdown: [],
  session_compact: ["compaction_end"],
  agent_start: ["run_start"],
  agent_end: ["run_end"],
  agent_settled: ["run_end"],
  turn_start: ["reply_start"],
  turn_end: ["reply_start", "reply_end", "tool_end"],
  message_end: ["user_message", "reply_end"],
  tool_execution_start: ["tool_start"],
  tool_execution_update: ["tool_progress"],
  tool_execution_end: ["tool_end"],
  model_select: ["model_changed"],
};
const HOOKS = {
  tool_call: "tool_call",
  tool_result: "tool_result",
  input: "prompt",
  before_agent_start: "prompt",
};
/** Our own events, which handlers get as they are. */
const EVENTS = new Set(
  `run_start run_end user_message reply_start thinking_start thinking_delta text_delta web_search
  call_start call_delta reply_end reply_discarded retry tool_start tool_progress tool_end queue
  compaction_start compaction_end usage mode_changed model_changed job subagent moved notice status
  commands_changed renamed session`.split(/\s+/),
);

/** Texts that this extension sent, to recognize them when they come by as input. */
const sent = [];

const api = lenient(
  {
    /** The model gets a tool with the next conversation if the current one has begun already. */
    registerTool(tool) {
      tools.set(tool.name, tool);
      add();
    },
    registerCommand(name, command) {
      commands.set(name, typeof command === "function" ? { handler: command } : command);
      add();
    },
    on(event, handler) {
      if (!NEEDS[event] && !HOOKS[event] && !EVENTS.has(event)) {
        return lacks(`the event ${event}`);
      }
      handlers.set(event, [...(handlers.get(event) ?? []), handler]);
      add();
    },
    /** Text for the model at the start of every conversation. */
    addContext(text) {
      contexts.push(text);
      add();
    },

    sendUserMessage(content, { deliverAs } = {}) {
      sent.push(textOf({ content }));
      return request("session/send", { content, when: deliverAs === "steer" ? "steer" : "later" });
    },
    sendMessage({ content }, { deliverAs, triggerTurn } = {}) {
      const when = { steer: "steer", followUp: "later" }[deliverAs];
      const fallback = triggerTurn && deliverAs !== "nextTurn" ? "later" : "next";
      if (when || fallback === "later") sent.push(textOf({ content }));
      return request("session/send", { content, when: when ?? fallback });
    },

    /** Data that stays with the session, and goes back in time with it. */
    getState: async (key) => (await request("state/get", { key })).value ?? undefined,
    setState: (value, key) => request("state/set", { key, value: value ?? null }),
    appendEntry: (type, data) => request("state/set", { key: type, value: data ?? null }),

    getSessionName: () => state.sessionName ?? undefined,
    setSessionName(name) {
      state.sessionName = name;
      return request("session/set", { name });
    },
    async setModel(model) {
      const id = typeof model === "string" ? model : `${model.provider}/${model.id}`;
      try {
        await request("session/set", { model: id });
        return true;
      } catch {
        return false;
      }
    },
    getThinkingLevel: () => state.effort,
    setThinkingLevel: (effort) => request("session/set", { effort }),
    setMode: (mode) => request("session/set", { mode }),

    getAllTools() {
      const names = new Set([...state.tools, ...tools.keys()]);
      return [...names].map((name) => ({ name, ...tools.get(name) }));
    },
    getActiveTools() {
      const names = api.getAllTools().map(({ name }) => name);
      return names.filter((name) => !off.has(name));
    },
    setActiveTools(active) {
      const names = api.getAllTools().map(({ name }) => name);
      off = new Set(names.filter((name) => !active.includes(name)));
      add();
    },
    getCommands: () => [...commands].map(([name, { description }]) => ({ name, description })),
    registerFlag(name, { default: value }) {
      flags.set(name, value);
    },
    getFlag: (name) => flags.get(name),
    exec,
    events: new EventEmitter(),
  },
  "",
);
const flags = new Map();

/** Runs a program and collects what it prints. */
function exec(command, args = [], { cwd = info.cwd, signal, timeout } = {}) {
  // Windows does not start a shell script by itself.
  if (info.bash && command.endsWith(".sh")) [command, args] = [info.bash, [command, ...args]];
  return new Promise((resolve) => {
    const stdio = ["ignore", "pipe", "pipe"];
    const child = spawn(command, args, { cwd, signal, timeout, stdio, windowsHide: true });
    const output = { stdout: "", stderr: "" };
    for (const stream of ["stdout", "stderr"]) {
      child[stream]?.setEncoding("utf8").on("data", (text) => (output[stream] += text));
    }
    child.on("error", (error) => {
      resolve({ ...output, stderr: output.stderr || error.message, code: 1, killed: child.killed });
    });
    child.on("close", (code) => resolve({ ...output, code: code ?? 1, killed: child.killed }));
  });
}

/** There are no colours here, so every function of the theme returns its text. */
const theme = new Proxy({}, { get: () => (...args) => String(args.at(-1) ?? "") });

const nothing = () => {};
/** These only decorate pi's terminal, so an extension works without them. */
const DECORATION = `setWidget setFooter setHeader setTitle setTheme setWorkingMessage
  setWorkingVisible setWorkingIndicator setHiddenThinkingLabel setToolsExpanded
  setEditorComponent addAutocompleteProvider`.split(/\s+/);

/** What handlers and tools get besides the event. `said` collects notices. */
function context(signal = undefined, said = undefined) {
  /** Asks the user. Gives `undefined` if there is no answer. */
  const ask = async (question, options, { signal: own, timeout } = {}) => {
    // Extensions expect one of their options, not something else.
    const closed = options.length > 0;
    const signals = [signal, own, timeout && AbortSignal.timeout(timeout)].filter(Boolean);
    try {
      const params = { question, options, closed };
      const { answer } = await request("ui/ask", params, AbortSignal.any(signals));
      return answer ?? undefined;
    } catch (error) {
      if (error.name === "AbortError") return undefined;
      throw error;
    }
  };
  const ui = {
    notify(text, level = "info") {
      if (said) said.push(String(text));
      else notify("ui/notify", { text: String(text), level });
    },
    setStatus: (key, text) => notify("ui/status", { key, text: text ?? "" }),
    async confirm(title, message = "", options = {}) {
      const question = [title, message].filter(Boolean).join("\n");
      return (await ask(question, [{ label: "Yes" }, { label: "No" }], options)) === "Yes";
    },
    select(title, options, more) {
      const choice = (option) => (typeof option === "string" ? { label: option } : option);
      return ask(title, options.map(choice), more);
    },
    input: (title, _placeholder, options) => ask(title, [], options),
    editor: (title, text = "") => ask([title, text].filter(Boolean).join("\n\n"), []),
    onTerminalInput: () => nothing,
    theme,
  };
  for (const name of DECORATION) ui[name] = nothing;

  return lenient(
    {
      cwd: info.cwd,
      projectRoot: info.projectRoot,
      hasUI: info.interactive,
      mode: info.interactive ? "rpc" : "print",
      signal,
      ui: lenient(ui, "ctx.ui."),
      sessionManager: lenient(sessionManager, "ctx.sessionManager."),
      modelRegistry: lenient({ find: (provider, id) => ({ provider, id }) }, "ctx.modelRegistry."),
      get model() {
        if (!state.model) return undefined;
        const slash = state.model.indexOf("/");
        const [provider, id] = [state.model.slice(0, slash), state.model.slice(slash + 1)];
        return { provider, id, name: id, contextWindow: state.contextLimit };
      },
      get thinkingLevel() {
        return state.effort;
      },
      isIdle: () => !state.running,
      isProjectTrusted: () => info.trusted,
      hasPendingMessages: () => false,
      waitForIdle: () => new Promise((resolve) => (state.running ? idle.push(resolve) : resolve())),
      abort: () => request("session/abort"),
      compact({ customInstructions, onComplete = nothing, onError = nothing } = {}) {
        request("session/compact", { instructions: customInstructions }).then(onComplete, onError);
      },
      getContextUsage() {
        const { contextTokens: tokens = 0, contextLimit: contextWindow = 0 } = state;
        return { tokens, contextWindow, percent: contextWindow && (tokens / contextWindow) * 100 };
      },
      getSystemPrompt: () => "",
    },
    "ctx.",
  );
}

/** The text in a message, a tool result or a part of one. */
function textOf(value) {
  if (typeof value === "string") return value;
  const content = value?.content ?? value?.text ?? "";
  if (typeof content === "string") return content;
  return content.map((part) => part.text ?? "").join("\n");
}

// Events ------------------------------------------------------------------------------------------

const turn = { index: 0, open: false, message: undefined, results: [] };
let sessionId;
/** What `before_agent_start` added last. It stays in the conversation, so once is enough. */
let addedPrompt = "";

function* endTurn() {
  if (turn.open) {
    const { index: turnIndex, message, results: toolResults } = turn;
    yield { type: "turn_end", turnIndex, message, toolResults };
    Object.assign(turn, { index: turnIndex + 1, open: false, message: undefined, results: [] });
  }
}

/** Says what pi would call something that happened. */
function* translate(event) {
  switch (event.type) {
    case "session":
      addedPrompt = "";
      if (sessionId === state.sessionId) {
        yield { type: "session_tree", newLeafId: sessionManager.getLeafId(), oldLeafId: null };
        break;
      }
      if (sessionId) yield { type: "session_shutdown", reason: "new" };
      yield { type: "session_start", reason: sessionId ? "new" : "startup" };
      sessionId = state.sessionId;
      break;
    case "compaction_end":
      addedPrompt = "";
      if (!event.error) yield { type: "session_compact" };
      break;
    case "run_start":
      turn.index = 0;
      yield { type: "agent_start" };
      break;
    case "run_end":
      yield* endTurn();
      yield { type: "agent_end", messages: [] };
      yield { type: "agent_settled" };
      break;
    case "reply_start":
      yield* endTurn();
      turn.open = true;
      yield { type: "turn_start", turnIndex: turn.index, timestamp: Date.now() };
      break;
    case "user_message":
      yield { type: "message_end", message: piMessages({ role: "user", ...event })[0] };
      break;
    case "reply_end":
      turn.message = piReply(event.message);
      yield { type: "message_end", message: turn.message };
      break;
    case "tool_start":
      yield {
        type: "tool_execution_start",
        toolCallId: event.id,
        toolName: event.name,
        args: event.input,
      };
      break;
    case "tool_progress":
      yield { type: "tool_execution_update", toolCallId: event.id, partialResult: event.text };
      break;
    case "tool_end": {
      const { toolCallId, toolName, isError, ...result } = piResult(event.result);
      turn.results.push({ toolCallId, toolName, isError, ...result });
      yield { type: "tool_execution_end", toolCallId, toolName, isError, result };
      break;
    }
    case "model_changed":
      yield { type: "model_select", model: context().model, source: "set" };
      break;
  }
}

async function emit(event) {
  for (const handler of handlers.get(event.type) ?? []) {
    try {
      await handler(event, context());
    } catch (error) {
      console.error(error);
      const text = `its handler for ${event.type} failed: ${messageOf(error)}`;
      notify("ui/notify", { level: "error", text });
    }
  }
}

async function dispatch(event) {
  for (const translated of translate(event)) await emit(translated);
  await emit(event);
}

// Requests ----------------------------------------------------------------------------------------

const methods = {
  async initialize(params) {
    info = params;
    await load();
    if (missing.size) {
      warn(`${[...missing].join(", ")} ${missing.size > 1 ? "do" : "does"} not work in vh`);
    }
    started = true;
    return { ...offer(), warnings: [...warnings] };
  },

  /** Only asks whether everything so far was dealt with. */
  async sync() {},

  async "tool/call"({ callId, name, input }, signal) {
    const tool = tools.get(name);
    const update = (partial) => notify("tool/progress", { callId, text: textOf(partial) });
    const args = tool.prepareArguments?.(input) ?? input;
    const result = await tool.execute(callId, args, signal, update, context(signal));
    if (typeof result === "string") return { content: result };
    if (result === undefined || result?.content !== undefined) return result;
    return { content: JSON.stringify(result, null, 2) };
  },

  async "command/run"({ name, args }, signal) {
    // Nobody sees notices in a run without a user, so there they become the result.
    const said = info.interactive ? undefined : [];
    const result = await commands.get(name).handler(args, context(signal, said));
    const { message, prompt } = typeof result === "string" ? { message: result } : (result ?? {});
    return { message: [...(said ?? []), message].filter(Boolean).join("\n"), prompt };
  },

  async "hook/tool_call"({ callId, tool, input }, signal) {
    const before = JSON.stringify(input);
    const event = { type: "tool_call", toolCallId: callId, toolName: tool, input };
    if (off.has(tool)) return { block: true, reason: `${info.name} has switched off this tool` };
    const permissions = [];
    for (const handler of handlers.get("tool_call") ?? []) {
      const result = await handler(event, context(signal));
      if (result?.block) return { block: true, reason: result.reason };
      permissions.push(result?.permission);
    }
    return {
      input: JSON.stringify(event.input) === before ? undefined : event.input,
      permission: ["ask", "allow"].find((permission) => permissions.includes(permission)),
    };
  },

  async "hook/tool_result"({ callId, tool, input, content, isError, details }, signal) {
    const event = { type: "tool_result", toolCallId: callId, toolName: tool, input };
    Object.assign(event, { content, isError, details: details ?? undefined });
    const changes = {};
    for (const handler of handlers.get("tool_result")) {
      const result = (await handler(event, context(signal))) ?? {};
      for (const key of ["content", "isError", "details"]) {
        if (result[key] !== undefined) changes[key] = event[key] = result[key];
      }
    }
    return changes;
  },

  async "hook/prompt"({ text }, signal) {
    const known = sent.indexOf(text);
    const source = known < 0 ? (info.interactive ? "interactive" : "rpc") : "extension";
    if (known >= 0) sent.splice(known, 1);
    const added = [];
    let current = text;
    for (const handler of handlers.get("input") ?? []) {
      const event = { type: "input", text: current, images: [], source };
      const result = (await handler(event, context(signal))) ?? {};
      if (result.action === "handled") return { handled: true };
      if (result.block) return { block: true, reason: result.reason };
      if (result.context) added.push(result.context);
      current = result.text ?? current;
    }
    // vh's system prompt is fixed for a conversation, so additions to it go beside the message.
    let systemPrompt = "";
    for (const handler of handlers.get("before_agent_start") ?? []) {
      const event = { type: "before_agent_start", prompt: current, images: [], systemPrompt };
      const result = (await handler(event, context(signal))) ?? {};
      if (result.message) added.push(textOf(result.message));
      systemPrompt = result.systemPrompt ?? systemPrompt;
    }
    if (systemPrompt.trim() && systemPrompt !== addedPrompt) added.push(systemPrompt.trim());
    addedPrompt = systemPrompt;
    return {
      text: current === text ? undefined : current,
      context: added.join("\n\n") || undefined,
    };
  },

  async shutdown() {
    // `vh extensions` starts extensions only to list them, and then there is no session to end.
    if (sessionId) await emit({ type: "session_shutdown", reason: "quit" });
  },
};

// Loading -----------------------------------------------------------------------------------------

const OPTIONAL = Symbol("optional");
const plain = (type) => (options) => ({ type, ...options });

/** The part of TypeBox that descriptions of tools use. */
const builders = {
  String: plain("string"),
  Number: plain("number"),
  Integer: plain("integer"),
  Boolean: plain("boolean"),
  Null: plain("null"),
  Any: (options) => ({ ...options }),
  Unknown: (options) => ({ ...options }),
  Unsafe: (schema) => ({ ...schema }),
  Literal: (value, options) => ({ const: value, ...options }),
  Enum: (values, options) => ({ enum: Object.values(values), ...options }),
  Array: (items, options) => ({ type: "array", items, ...options }),
  Union: (anyOf, options) => ({ anyOf, ...options }),
  Record: (_, additionalProperties, options) => ({
    type: "object",
    additionalProperties,
    ...options,
  }),
  Optional: (schema) => ({ ...schema, [OPTIONAL]: true }),
  Object(properties, options) {
    const required = Object.keys(properties).filter((key) => !properties[key][OPTIONAL]);
    return { type: "object", properties, ...(required.length && { required }), ...options };
  },
  Partial: ({ required: _, ...schema }) => schema,
};
const Type = new Proxy(builders, {
  get(builders, key) {
    if (key in builders || typeof key === "symbol") return builders[key];
    throw new Error(`Type.${key} needs the real package: npm install typebox`);
  },
});

/** vh shortens long results itself. */
function whole(content) {
  const totalLines = content.split("\n").length;
  const totalBytes = Buffer.byteLength(content);
  return {
    content,
    truncated: false,
    truncatedBy: null,
    totalLines,
    totalBytes,
    outputLines: totalLines,
    outputBytes: totalBytes,
  };
}

/** Stand-ins for packages that come with pi. An extension that brings the real ones uses those. */
const PACKAGES = {
  typebox: { Type },
  "pi-ai": {
    Type,
    StringEnum: (values, options) => ({ type: "string", enum: [...values], ...options }),
  },
  "pi-coding-agent": {
    CONFIG_DIR_NAME: ".vocs-harness",
    DEFAULT_MAX_BYTES: 50 * 1024,
    DEFAULT_MAX_LINES: 2000,
    defineTool: (tool) => tool,
    formatSize: (bytes) => `${(bytes / 1024).toFixed(1)}KB`,
    getAgentDir: () => info.home,
    isToolCallEventType: (tool, event) => event.toolName === tool,
    truncateHead: whole,
    truncateTail: whole,
    withFileMutationQueue: (_path, work) => work(),
  },
  "pi-tui": {
    // For shortcuts, which do not work here. This only keeps an extension that has some alive.
    Key: new Proxy({}, { get: (_, modifier) => (key) => `${String(modifier)}+${key}` }),
  },
  "pi-agent-core": {},
};

function standIn(specifier) {
  if (/^(@sinclair\/)?typebox($|\/)/.test(specifier)) return "typebox";
  const found = /^@(?:earendil-works|mariozechner)\/(pi-[a-z-]+)/.exec(specifier)?.[1];
  return found && Object.hasOwn(PACKAGES, found) ? found : undefined;
}

/** The names that a module imports from a package. */
function importedNames(source, specifier) {
  const names = new Set();
  const from = specifier.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  const imports = new RegExp(`\\b(?:import|export)\\b([^;'"]*?)\\bfrom\\s*["']${from}["']`, "g");
  for (const [, clause] of source.matchAll(imports)) {
    for (const item of (/\{([^}]*)\}/.exec(clause)?.[1] ?? "").split(",")) {
      const name = /^\s*(?!type\s)([\w$]+)/.exec(item)?.[1];
      if (name) names.add(name);
    }
  }
  names.delete("default");
  return names;
}

/** Source code for a stand-in with everything that the importing module asks for. */
function standInSource(name, specifier, parent) {
  const known = PACKAGES[name];
  const names = new Set(Object.keys(known));
  if (parent?.startsWith("file:")) {
    const source = readFileSync(fileURLToPath(parent), "utf8");
    importedNames(source, specifier).forEach((name) => names.add(name));
  }
  // A function works as a base class as well, and it only fails when it is really used.
  const failing = (name) =>
    function () {
      throw new Error(`${name} from ${specifier} does not work in vh`);
    };
  for (const name of names) known[name] ??= failing(name);
  globalThis[STAND_INS] = PACKAGES;
  const from = `globalThis[Symbol.for("vh.packages")][${JSON.stringify(name)}]`;
  return [...names].map((name) => `export const ${name} = ${from}.${name};`).join("\n");
}
const STAND_INS = Symbol.for("vh.packages");

const TYPESCRIPT = /\.[mc]?ts$/;

function toJavaScript(source, sourceUrl) {
  try {
    return nodeModule.stripTypeScriptTypes(source, { sourceUrl });
  } catch {
    // Enums and the like need more than leaving out types.
    const options = { mode: "transform", sourceMap: true, sourceUrl };
    return nodeModule.stripTypeScriptTypes(source, options);
  }
}

function addHooks() {
  nodeModule.registerHooks({
    resolve(specifier, context, next) {
      try {
        return next(specifier, context);
      } catch (error) {
        const name = standIn(specifier);
        if (name) {
          const query = new URLSearchParams({ specifier, parent: context.parentURL ?? "" });
          return { url: `vh:${name}?${query}`, format: "module", shortCircuit: true };
        }
        // TypeScript is often imported without its ending, or with the one it would compile to.
        if (/^\.\.?\//.test(specifier)) {
          const stem = specifier.replace(/\.[mc]?js$/, "");
          for (const end of [".ts", ".mts", "/index.ts", ".js", ".mjs", "/index.js"]) {
            try {
              return next(stem + end, context);
            } catch {
              // Try the next one.
            }
          }
        }
        throw error;
      }
    },
    load(url, context, next) {
      if (url.startsWith("vh:")) {
        const { pathname, searchParams } = new URL(url);
        const [specifier, parent] = [searchParams.get("specifier"), searchParams.get("parent")];
        const source = standInSource(pathname, specifier, parent);
        return { format: "module", source, shortCircuit: true };
      }
      if (url.startsWith("file:") && TYPESCRIPT.test(new URL(url).pathname)) {
        const text = readFileSync(fileURLToPath(url), "utf8");
        const isModule = /^\s*(import|export)\b/m.test(text);
        const format = url.endsWith(".cts") || !isModule ? "commonjs" : "module";
        return { format, source: toJavaScript(text, url), shortCircuit: true };
      }
      return next(url, context);
    },
  });
}

async function load() {
  if (nodeModule.registerHooks && nodeModule.stripTypeScriptTypes) {
    addHooks();
    process.setSourceMapsEnabled(true);
  } else if (TYPESCRIPT.test(file)) {
    throw new Error(`TypeScript needs Node.js 22.15 or later, and this is ${process.version}`);
  }
  // pi's loader offers these to modules as well.
  globalThis.require = nodeModule.createRequire(pathToFileURL(file));
  globalThis.__filename = file;
  globalThis.__dirname = dirname(file);

  let extension = await import(pathToFileURL(file).href).catch((error) => {
    if (/^Cannot find package/.test(error.message)) {
      error.message += `. Its folder may need "npm install"`;
    }
    throw error;
  });
  while (extension && typeof extension !== "function") extension = extension.default;
  if (!extension) throw new Error("its default export has to be a function");
  await extension(api);
}

listen();
