// Drives `vh acp` with the official SDK of the Agent Client Protocol, as an editor would, and checks
// every message with the SDK's own schema. The answers come from the stand-in for the Claude API.
//
//   cargo build --bins --examples
//   npm install --prefix <folder> @agentclientprotocol/sdk
//   node scripts/acp-sdk.mjs <folder>/node_modules/@agentclientprotocol/sdk [program]
//
// Without a program, it takes the one in target/debug.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { Readable, Writable } from "node:stream";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = path.join(path.dirname(fileURLToPath(import.meta.url)), "..");
const exe = process.platform === "win32" ? ".exe" : "";
const [sdk, wanted = path.join(root, `target/debug/vh${exe}`)] = process.argv.slice(2);
const program = path.resolve(wanted);
const standIn = path.join(root, `target/debug/examples/mock_api${exe}`);
if (!sdk || !existsSync(path.join(sdk, "dist/acp.js")) || !existsSync(program) || !existsSync(standIn)) {
  console.error("usage: node scripts/acp-sdk.mjs <path to @agentclientprotocol/sdk> [program]");
  console.error("The program and the stand-in come from: cargo build --bins --examples");
  process.exit(2);
}
const load = (file) => import(pathToFileURL(path.resolve(sdk, "dist", file)));
const { ClientSideConnection, ndJsonStream } = await load("acp.js");
const schema = await load("schema/zod.gen.js");

const folder = realpathSync(mkdtempSync(path.join(tmpdir(), "vh-acp-")));
const [home, cwd] = [path.join(folder, "home"), path.join(folder, "work")];
mkdirSync(home);
mkdirSync(cwd);
const written = path.join(cwd, "sdk.txt");

const children = [];
process.on("exit", () => {
  children.forEach((child) => child.kill());
  try {
    rmSync(folder, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
  } catch (error) {
    complain(`${folder} is still there: ${error.message}`);
  }
});

const problems = [];
const complain = console.error;
console.error = (...words) => {
  problems.push(words.map(String).join(" "));
  complain(...words);
};

/** Starts the stand-in. It prints the settings that lead to it. */
async function startApi() {
  const api = spawn(standIn, ["127.0.0.1:0"], { stdio: ["ignore", "pipe", "inherit"] });
  children.push(api);
  let printed = "";
  for await (const chunk of api.stdout) {
    printed += chunk;
    try {
      const settings = JSON.parse(printed.slice(printed.indexOf("{")));
      writeFileSync(path.join(home, "settings.json"), JSON.stringify({ ...settings, compat: { claude: false } }));
      return;
    } catch {
      // There is more to come.
    }
  }
  throw new Error("the stand-in for the API has ended");
}

/** Checks a value with the SDK's own schema, and reports fields that it does not know. */
function valid(name, value) {
  const parsed = schema[name].parse(value);
  const unknown = new Set();
  const compare = (ours, theirs, place) => {
    if (Array.isArray(ours)) return ours.forEach((item, at) => compare(item, theirs?.[at], `${place}[]`));
    if (ours === null || typeof ours !== "object") return;
    for (const key of Object.keys(ours)) {
      if (theirs === undefined || theirs === null || !(key in theirs)) unknown.add(`${place}.${key}`);
      else compare(ours[key], theirs[key], `${place}.${key}`);
    }
  };
  compare(value, parsed, name);
  if (unknown.size > 0) problems.push(`unknown fields: ${[...unknown].join(", ")}`);
  return value;
}

/** An editor with its own process. What it answers to questions has to be put into `answers` first. */
async function open(clientCapabilities) {
  const child = spawn(program, ["acp"], {
    cwd,
    stdio: ["pipe", "pipe", "inherit"],
    env: { ...process.env, VH_HOME: home },
  });
  children.push(child);
  const editor = { updates: [], questions: [], answers: [], waiting: [] };
  const answer = (kind) => (params) => {
    valid(kind, params);
    editor.questions.push(params);
    const next = editor.answers.shift();
    assert(next, `nobody expected this question: ${JSON.stringify(params)}`);
    return next(params);
  };
  const client = {
    sessionUpdate(params) {
      valid("zSessionNotification", params);
      editor.updates.push(params.update);
      editor.waiting.splice(0).forEach((done) => done());
    },
    requestPermission: answer("zRequestPermissionRequest"),
    createElicitation: answer("zCreateElicitationRequest"),
  };
  const stream = ndJsonStream(Writable.toWeb(child.stdin), Readable.toWeb(child.stdout));
  editor.agent = new ClientSideConnection(() => client, stream);
  editor.take = () => editor.updates.splice(0);
  editor.see = async (test) => {
    while (!editor.updates.some(test)) await new Promise((done) => editor.waiting.push(done));
  };
  editor.end = async () => {
    const gone = new Promise((done) => child.on("exit", done));
    child.stdin.end();
    assert.equal(await gone, 0);
  };
  const clientInfo = { name: "sdk-check", version: "1" };
  editor.hello = await editor.agent.initialize({ protocolVersion: 1, clientCapabilities, clientInfo });
  valid("zInitializeResponse", editor.hello);
  return editor;
}

const choose = (optionId) => () => ({ outcome: { outcome: "selected", optionId } });
const step = (name) => console.log(`ok  ${name}`);
const kinds = (updates) => updates.map((update) => update.sessionUpdate);

await startApi();
const fs = { readTextFile: true, writeTextFile: true };
let editor = await open({ fs, elicitation: { form: {} }, session: { notices: {}, compaction: {} } });
step(`initialize: ${editor.hello.agentInfo.name} ${editor.hello.agentInfo.version}`);

const session = valid("zNewSessionResponse", await editor.agent.newSession({ cwd, mcpServers: [] }));
const { sessionId } = session;
step("session/new");

const prompt = async (text, expected = "end_turn") => {
  const answer = await editor.agent.prompt({ sessionId, prompt: [{ type: "text", text }] });
  assert.equal(valid("zPromptResponse", answer).stopReason, expected);
};
await prompt("run echo hello from the sdk");
assert(kinds(editor.take()).includes("tool_call"));
step("a command that needs no approval");

editor.answers.push(choose("once"));
await prompt("write sdk.txt written through the sdk");
assert.equal(readFileSync(written, "utf8").trim(), "written through the sdk");
assert.equal(editor.questions.at(-1).toolCall.content.at(-1).type, "diff");
step("approve an edit");

editor.answers.push(choose("decline"));
await prompt("write sdk.txt something else");
assert.equal(readFileSync(written, "utf8").trim(), "written through the sdk");
step("decline an edit");

editor.take();
const slow = prompt("long", "cancelled");
await editor.see((update) => update.sessionUpdate === "agent_message_chunk");
await editor.agent.cancel({ sessionId });
await slow;
step("cancel");

editor.answers.push(({ requestedSchema }) => {
  const [field] = Object.keys(requestedSchema.properties);
  return { action: "accept", content: { [field]: "blue" } };
});
await prompt("ask Which color?");
step("a question as a form");

valid("zSetSessionModeResponse", await editor.agent.setSessionMode({ sessionId, modeId: "plan" }));
editor.answers.push(choose("default"));
await prompt("plan Do nothing at all");
const modes = editor.take().filter((update) => update.sessionUpdate === "current_mode_update");
assert.deepEqual(modes.map((update) => update.currentModeId), ["plan", "default"]);
step("plan mode");

const { options } = session.configOptions.find((option) => option.id === "model");
const haiku = options.flatMap((option) => option.options ?? [option]).find((option) => /haiku/.test(option.value));
const set = await editor.agent.setSessionConfigOption({ sessionId, configId: "model", value: haiku.value });
valid("zSetSessionConfigOptionResponse", set);
assert.equal(set.configOptions.find((option) => option.id === "model").currentValue, haiku.value);
step("another model");

editor.take();
await prompt("/compact");
assert(kinds(editor.take()).some((kind) => /compaction/.test(kind)));
step("/compact");

valid("zCloseSessionResponse", await editor.agent.closeSession({ sessionId }));
await editor.end();
step("session/close");

// Another process goes on, for a client that can do less.
editor = await open({ fs, terminal: false, elicitation: { form: {} } });
const isListed = async () => {
  const list = valid("zListSessionsResponse", await editor.agent.listSessions({ cwd }));
  return list.sessions.some((session) => session.sessionId === sessionId);
};
assert(await isListed());
step("session/list");

valid("zResumeSessionResponse", await editor.agent.resumeSession({ sessionId, cwd, mcpServers: [] }));
assert.deepEqual(kinds(editor.updates).filter((kind) => !/commands|usage/.test(kind)), []);
await prompt("read sdk.txt");
step("session/resume");

await editor.agent.closeSession({ sessionId });
editor.take();
valid("zLoadSessionResponse", await editor.agent.loadSession({ sessionId, cwd, mcpServers: [] }));
assert(kinds(editor.take()).includes("user_message_chunk"));
step("session/load");

const copy = await editor.agent.unstable_forkSession({ sessionId, cwd, mcpServers: [] });
assert.notEqual(valid("zForkSessionResponse", copy).sessionId, sessionId);
for (const id of [copy.sessionId, sessionId]) {
  valid("zDeleteSessionResponse", await editor.agent.deleteSession({ sessionId: id }));
}
assert(!(await isListed()));
step("session/fork and session/delete");

await editor.end();
console.log(problems.length > 0 ? `PROBLEMS\n${[...new Set(problems)].join("\n")}` : "no problems");
process.exit(problems.length > 0 ? 1 : 0);
