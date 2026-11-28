// Voice Control interpret op (Windows port of LabVoiceControl.interpret):
// the model turns the spoken command into a plan JSON over the action
// catalog. The transcription itself runs in the shell (voice-input cloud ASR
// channel); this suite covers the model round trip only.
import assert from "node:assert/strict";
import { test } from "node:test";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { SelectionAI, VOICE_CONTROL_INSTRUCTIONS } from "../server/selection-ai.mjs";

const PLAN = JSON.stringify({ steps: [{ id: "add:keyboard-pocket" }] });

function fakeProvider(content) {
  return async () => ({
    status: 200,
    text: async () => JSON.stringify({ choices: [{ finish_reason: "stop", message: { role: "assistant", content } }] }),
    headers: new Map([["content-type", "application/json"]]),
  });
}

async function configuredAI(dir, provider) {
  const ai = new SelectionAI(dir, provider);
  ai.preferences.configuration.model = "gpt-6.1-sol";
  ai.preferences.configuration.apiProtocol = "chatCompletions";
  ai.keys[ai.scope()] = "sk-test";
  return ai;
}

test("interpretCommand returns the model plan through a fake provider", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "voice-control-interpret-"));
  let captured;
  const ai = await configuredAI(dir, async (url, init) => {
    captured = JSON.parse(init.body);
    return fakeProvider(PLAN)(url, init);
  });
  const catalog = "add:keyboard-pocket 把键盘口袋放到侧栏";
  const plan = await ai.interpretCommand("把键盘口袋放到侧栏", catalog, "studio", "zh-CN");
  assert.equal(plan, PLAN);
  // The system prompt carries the plan instructions plus the catalog
  // (chatCompletions keeps it as the first message).
  assert.match(captured.messages[0].content, /Output only JSON/);
  assert.match(captured.messages[0].content, /把键盘口袋放到侧栏/);
  assert.match(captured.messages[0].content, new RegExp(catalog.slice(0, 12)));
  // The user turn is the strict JSON envelope (LabVoiceControl parity).
  const envelope = JSON.parse(captured.messages.at(-1).content);
  assert.equal(envelope.command, "把键盘口袋放到侧栏");
  assert.equal(envelope.currentPage, "studio");
  assert.equal(envelope.interfaceLanguage, "简体中文");
  const enAI = await configuredAI(await mkdtemp(path.join(tmpdir(), "voice-control-nokey-")), async () => { throw new Error("should not fetch"); });
  enAI.keys[enAI.scope()] = "";
  await assert.rejects(() => enAI.interpretCommand("x", "cat", "p", "en"), /API Key/);
});

test("interpretCommand validates lengths and rejects an empty model answer", async () => {
  const dir = await mkdtemp(path.join(tmpdir(), "voice-control-bounds-"));
  const ai = await configuredAI(dir, fakeProvider(""));
  await assert.rejects(() => ai.interpretCommand("", "cat", "p", "zh-CN"), /指令格式无效或过长/);
  await assert.rejects(() => ai.interpretCommand("字".repeat(4097), "cat", "p", "zh-CN"), /指令格式无效或过长/);
  await assert.rejects(() => ai.interpretCommand("好的", "字".repeat(32769), "p", "zh-CN"), /指令格式无效或过长/);
  await assert.rejects(() => ai.interpretCommand("好的", "cat", "", "zh-CN"), /指令格式无效或过长/);
  await assert.rejects(() => ai.interpretCommand("好的", "cat", "页".repeat(65), "zh-CN"), /指令格式无效或过长/);
  // An empty provider answer surfaces the parse guard.
  await assert.rejects(() => ai.interpretCommand("好的", "cat", "p", "zh-CN"), /服务没有返回回答文本/);
  // No model configured → the settings-page pointer.
  const bare = new SelectionAI(dir, async () => { throw new Error("should not fetch"); });
  await assert.rejects(() => bare.interpretCommand("好的", "cat", "p", "zh-CN"), /模型与 API/);
});

test("the voice-control instructions match the LabVoiceControl copy", () => {
  assert.match(VOICE_CONTROL_INSTRUCTIONS, /at most 6 steps/);
  assert.match(VOICE_CONTROL_INSTRUCTIONS, /add:keyboard-pocket, then/);
  assert.match(VOICE_CONTROL_INSTRUCTIONS, /shortcut:voice-input/);
  assert.match(VOICE_CONTROL_INSTRUCTIONS, /Never invent actions/);
});
