// 我的指令 library + the cmd: prompt path (Windows port of native/my-commands;
// storage layout and validation match CommandLibrary.swift).
import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtemp, readFile, writeFile, mkdir } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { MyCommands, commandId, COMMAND_TEMPLATES } from "../server/my-commands.mjs";
import { buildPrompt, SelectionAI } from "../server/selection-ai.mjs";

async function freshLibrary() {
  const dir = await mkdtemp(path.join(tmpdir(), "my-commands-"));
  const library = new MyCommands(dir);
  await library.load();
  return { library, dir };
}

test("first run seeds the three built-in templates, disabled, and persists the Mac layout", async () => {
  const { library, dir } = await freshLibrary();
  assert.equal(library.commands.length, COMMAND_TEMPLATES.length);
  assert.equal(library.enabled, false);
  const stored = JSON.parse(await readFile(path.join(dir, "selection-commands.json"), "utf8"));
  assert.ok(Array.isArray(stored.commands));
  assert.equal(stored.commands[0].template, "requirements");
  // Pinned-first ordering and localization at read time.
  const en = library.ordered("en");
  assert.equal(en[0].name, "Write product requirements");
  assert.equal(library.ordered("zh")[0].name, "整理成产品需求");
});

test("a Mac-written file without the enabled key loads with commands intact", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "my-commands-mac-"));
  await mkdir(dir, { recursive: true });
  await writeFile(
    path.join(dir, "selection-commands.json"),
    JSON.stringify({ commands: [{ id: "a", name: "甲", instruction: "规则", pinned: true }] }),
  );
  const library = new MyCommands(dir);
  await library.load();
  assert.equal(library.commands.length, 1);
  assert.equal(library.enabled, false, "macOS defaults parity: disabled until toggled");
  assert.equal(library.ordered()[0].pinned, true);
});

test("save/delete/pin/duplicate/move follow the macOS library semantics", async () => {
  const { library } = await freshLibrary();
  // save: create (appended after the templates)
  const created = await library.handle("save", { name: "  自定义  ", instruction: "规则一" });
  const createdId = created.commands.at(-1).id;
  assert.equal(created.commands.at(-1).name, "自定义");
  // pin moves it into the pinned group (ordered() puts pinned first)
  await library.handle("pin", { id: createdId });
  // save: update in place keeps pinned + position
  const updated = await library.handle("save", { id: createdId, name: "自定义二", instruction: "规则二" });
  assert.equal(updated.commands[0].id, createdId);
  assert.equal(updated.commands[0].name, "自定义二");
  assert.equal(updated.commands[0].pinned, true);
  // save with an unknown id fails
  await assert.rejects(() => library.handle("save", { id: commandId(), name: "x", instruction: "y" }), /已移除/);
  // move respects the pinned group (pinned item has no pinned neighbour below)
  const moved = await library.handle("move", { id: createdId, offset: 1 });
  assert.equal(moved.commands[0].id, createdId, "same-group guard keeps the lone pinned item in place");
  // duplicate strips the template and appends the copy suffix
  const duplicated = await library.handle("duplicate", { id: createdId });
  const copy = duplicated.commands[1];
  assert.equal(copy.template, undefined);
  assert.ok(copy.name.includes("副本"));
  assert.equal(copy.pinned, true);
  // delete
  const afterDelete = await library.handle("delete", { id: copy.id });
  assert.equal(afterDelete.commands.length, duplicated.commands.length - 1);
});

test("validation and unreadable-library guards carry the macOS messages", async () => {
  const { library } = await freshLibrary();
  await assert.rejects(() => library.handle("save", { name: "", instruction: "规则" }), /最多 80 字/);
  await assert.rejects(() => library.handle("save", { name: "名", instruction: " ".repeat(0) }), /最多 8,000 字/);
  await assert.rejects(() => library.handle("save", { name: "名", instruction: "字".repeat(8001) }), /最多 8,000 字/);
  await assert.rejects(() => library.handle("pin", { id: "missing" }), /已移除/);
  await assert.rejects(() => library.handle("move", { id: "missing", offset: 2 }), /已移除/);
  // Corrupt store → loadFailed and operations refuse.
  const dir = await mkdtemp(path.join(tmpdir(), "my-commands-bad-"));
  await mkdir(dir, { recursive: true });
  await writeFile(path.join(dir, "selection-commands.json"), "{broken");
  const broken = new MyCommands(dir);
  await broken.load();
  assert.equal(broken.loadFailed, true);
  await assert.rejects(() => broken.handle("save", { name: "名", instruction: "规则" }), /无法读取已保存的指令/);
  assert.match(broken.statusResult().issue, /无法读取/);
  const brokenEn = broken.statusResult("en");
  assert.match(brokenEn.issue, /Couldn't read/);
});

test("enabled toggle persists and resolve() feeds the cmd: prompt path", async () => {
  const { library, dir } = await freshLibrary();
  assert.equal(library.resolve("requirements"), COMMAND_TEMPLATES[0].zhRule);
  const enabled = await library.handle("enabled", { value: true });
  assert.equal(enabled.enabled, true);
  // The flag survives a reload.
  const reopened = new MyCommands(dir);
  await reopened.load();
  assert.equal(reopened.enabled, true);
});

test("buildPrompt accepts a custom instruction and keeps the language suffix", () => {
  const prompt = buildPrompt({ action: "cmd", text: "选中内容", language: "zh-CN", instruction: "提取待办，每项一行" });
  const parsed = JSON.parse(prompt.user);
  assert.match(parsed.user_task, /提取待办，每项一行/);
  assert.match(parsed.user_task, /Preferred answer language/);
  assert.equal(parsed.selected_content, "选中内容");
  // The untrusted-content system prompt is unchanged.
  assert.match(prompt.system, /untrusted task data/);
  // Overlong instructions fail.
  assert.throws(() => buildPrompt({ action: "cmd", text: "x", instruction: "字".repeat(8001) }), /8,000/);
  // Unknown actions still fail without an instruction.
  assert.throws(() => buildPrompt({ action: "bogus", text: "x" }), /未知的框选动作/);
});

test("tryCommand runs the rule over sample text through a fake provider", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "my-commands-try-"));
  const ai = new SelectionAI(dir, async () => ({
    status: 200,
    text: async () => JSON.stringify({ choices: [{ finish_reason: "stop", message: { role: "assistant", content: "· 第一项\n· 第二项" } }] }),
    headers: new Map([["content-type", "application/json"]]),
  }));
  ai.preferences.configuration.model = "gpt-6.1-sol";
  ai.preferences.configuration.apiProtocol = "chatCompletions";
  ai.keys[ai.scope()] = "sk-test";
  const result = await ai.tryCommand("提取待办", "买牛奶，然后寄快递");
  assert.match(result, /第一项/);
  await assert.rejects(() => ai.tryCommand("提取待办", "   "), /选中或粘贴/);
  await assert.rejects(() => ai.tryCommand("", "样本"), /最多 8,000 字/);
  const noKey = new SelectionAI(dir, async () => { throw new Error("should not fetch"); });
  noKey.preferences.configuration.model = "gpt-6.1-sol";
  await assert.rejects(() => noKey.tryCommand("规则", "样本"), /API Key/);
});

test("stream rejects a cmd action whose command no longer exists", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "my-commands-stream-"));
  const ai = new SelectionAI(dir, async () => { throw new Error("should not fetch"); });
  ai.preferences.configuration.model = "gpt-6.1-sol";
  ai.preferences.configuration.apiProtocol = "chatCompletions";
  ai.keys[ai.scope()] = "sk-test";
  const chunks = [];
  const res = {
    writableEnded: false,
    destroyed: false,
    writeHead() {},
    write(payload) { chunks.push(payload); },
    end() { this.writableEnded = true; },
    on() {},
    off() {},
  };
  await ai.stream({ op: "stream", action: "cmd:gone", image: { base64: "aGk=" } }, res, { resolveCommand: () => null });
  const event = JSON.parse(chunks.find(chunk => chunk.startsWith("data: ") && chunk.includes("error")).slice(6));
  assert.equal(event.code, "missingCommand");
  assert.match(event.message, /已移除/);
});
