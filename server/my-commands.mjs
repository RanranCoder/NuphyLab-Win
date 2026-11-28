// My Commands command library (Windows port of native/my-commands
// CommandLibrary.swift + the enabled flag macOS keeps in defaults). The file
// keeps the macOS layout ({commands:[...]}) so a settings file written by the
// Mac app still loads; the extra Windows-local `enabled` key is ignored by
// Swift's Codable decoder. Commands carry their template id and are
// localized at read time exactly like the macOS implementation.
import { readFile, writeFile, rename, mkdir } from "node:fs/promises";
import path from "node:path";
import { randomUUID } from "node:crypto";

const FILE_NAME = "selection-commands.json";

export const COMMAND_TEMPLATES = [
  {
    id: "requirements",
    zh: "整理成产品需求",
    en: "Write product requirements",
    zhRule: "将选中文字整理为产品需求，列出目标、需求和验收条件。原文未说明的信息标为待确认。",
    enRule: "Turn the selection into product requirements with goals, requirements, and acceptance criteria. Mark missing details as open questions.",
  },
  {
    id: "proofread",
    zh: "只改错别字和病句",
    en: "Correct spelling and grammar",
    zhRule: "只改正错别字和病句，保留原文语言、语气、意思和换行。只返回修改后的文字。",
    enRule: "Correct only spelling and grammar. Preserve the language, tone, meaning, and line breaks. Return only the corrected text.",
  },
  {
    id: "todos",
    zh: "提取待办",
    en: "Extract action items",
    zhRule: "从选中文字提取待办事项，每项一行。仅在原文明确提到时列出负责人和截止时间。",
    enRule: "Extract action items, one per line. Include an owner or deadline only when the selection specifies one.",
  },
];

const MESSAGES = {
  invalidCommand: {
    zh: "请填写名称（最多 80 字）和处理要求（最多 8,000 字）。",
    en: "Enter a name (up to 80 characters) and an instruction (up to 8,000 characters).",
  },
  missingCommand: { zh: "这条指令已移除。", en: "This command no longer exists." },
  unreadableLibrary: {
    zh: "无法读取已保存的指令，请先检查设置文件。",
    en: "Couldn't read your saved commands. Check the settings file before editing.",
  },
  emptyText: { zh: "请先选中或粘贴要处理的文字。", en: "Select or paste the text to process." },
  tooLong: { zh: "请缩短选区文字（最多 100 KB）。", en: "Select a shorter passage (up to 100 KB)." },
};

export class MyCommandsError extends Error {
  constructor(code, language = "zh") {
    super((MESSAGES[code] ?? MESSAGES.invalidCommand)[language === "en" ? "en" : "zh"]);
    this.code = code;
  }
}

const NAME_LIMIT = 80;
const RULE_LIMIT = 8000;

function localized(command, language) {
  const template = COMMAND_TEMPLATES.find(item => item.id === command.template);
  if (!template) return command;
  const english = language === "en";
  return { ...command, name: english ? template.en : template.zh, instruction: english ? template.enRule : template.zhRule };
}

export function validatedCommand({ id, name, instruction }) {
  const trimmedName = String(name ?? "").trim();
  const trimmedRule = String(instruction ?? "").trim();
  if (!trimmedName.length || !trimmedRule.length || trimmedName.length > NAME_LIMIT || trimmedRule.length > RULE_LIMIT) {
    throw new MyCommandsError("invalidCommand");
  }
  return { id, name: trimmedName, instruction: trimmedRule };
}

export function commandId() {
  return randomUUID();
}

export class MyCommands {
  constructor(dataDir) {
    this.file = path.join(dataDir, FILE_NAME);
    this.commands = [];
    this.enabled = false;
    this.loadFailed = false;
    this.loaded = false;
  }

  async load() {
    if (this.loaded) return;
    this.loaded = true;
    try {
      const text = await readFile(this.file, "utf8");
      const value = JSON.parse(text);
      const commands = Array.isArray(value?.commands) ? value.commands : [];
      if (commands.some(item => !item || typeof item.id !== "string" || typeof item.name !== "string" || typeof item.instruction !== "string")) {
        throw new MyCommandsError("unreadableLibrary");
      }
      const ids = new Set(commands.map(item => item.id));
      if (ids.size !== commands.length) throw new MyCommandsError("unreadableLibrary");
      this.commands = commands.map(item => ({
        id: item.id,
        name: item.name,
        instruction: item.instruction,
        pinned: item.pinned === true,
        ...(item.template ? { template: String(item.template) } : {}),
      }));
      this.enabled = value?.enabled === true;
    } catch (error) {
      if (error?.code === "ENOENT") {
        // First run: seed the three built-in templates (zh), enabled off
        // until the user turns the shortcut on (macOS defaults parity).
        this.commands = COMMAND_TEMPLATES.map(template => ({
          id: template.id,
          name: template.zh,
          instruction: template.zhRule,
          pinned: false,
          template: template.id,
        }));
        this.enabled = false;
        await this.persist().catch(() => {});
        return;
      }
      this.commands = [];
      this.enabled = false;
      this.loadFailed = true;
    }
  }

  async persist() {
    const body = JSON.stringify({ commands: this.commands, enabled: this.enabled }, null, 2);
    await mkdir(path.dirname(this.file), { recursive: true });
    const temporary = `${this.file}.${process.pid}.tmp`;
    await writeFile(temporary, body, { mode: 0o600 });
    await rename(temporary, this.file);
  }

  ordered(language = "zh") {
    const all = this.commands.map(item => localized(item, language));
    return [...all.filter(item => item.pinned), ...all.filter(item => !item.pinned)];
  }

  resolve(id) {
    return this.commands.find(item => item.id === id)?.instruction ?? null;
  }

  statusResult(language = "zh") {
    return {
      commands: this.ordered(language).map(({ id, name, instruction, pinned }) => ({ id, name, instruction, pinned })),
      enabled: this.enabled,
      issue: this.loadFailed ? new MyCommandsError("unreadableLibrary", language).message : "",
    };
  }

  async handle(operation, value = {}, { language = "zh" } = {}) {
    await this.load();
    switch (operation) {
      case "status":
        break;
      case "enabled":
        this.enabled = value?.value === true;
        await this.persist();
        break;
      case "save": {
        if (this.loadFailed) throw new MyCommandsError("unreadableLibrary", language);
        const items = this.ordered(language);
        const id = typeof value?.id === "string" && value.id ? value.id : null;
        const item = validatedCommand({ id: id ?? commandId(), name: value?.name, instruction: value?.instruction });
        const index = items.findIndex(candidate => candidate.id === id);
        if (index >= 0) {
          item.pinned = items[index].pinned;
          item.template = items[index].template;
          items[index] = item;
        } else {
          if (id) throw new MyCommandsError("missingCommand", language);
          items.push(item);
        }
        this.commands = items;
        await this.persist();
        break;
      }
      case "delete":
      case "pin":
      case "duplicate":
      case "move": {
        if (this.loadFailed) throw new MyCommandsError("unreadableLibrary", language);
        const items = this.ordered(language);
        const id = value?.id;
        const index = items.findIndex(candidate => candidate.id === id);
        if (index < 0) throw new MyCommandsError("missingCommand", language);
        if (operation === "delete") {
          items.splice(index, 1);
        } else if (operation === "pin") {
          items[index].pinned = !items[index].pinned;
        } else if (operation === "duplicate") {
          const item = { ...items[index], id: commandId(), template: undefined };
          item.name = item.name.slice(0, 70) + (language === "en" ? " (copy)" : "（副本）");
          items.splice(index + 1, 0, item);
        } else {
          const offset = value?.offset;
          if (offset !== -1 && offset !== 1) throw new MyCommandsError("invalidCommand", language);
          const dest = index + offset;
          // Same-group neighbours only; out-of-range moves are a no-op.
          if (dest < 0 || dest >= items.length || items[index].pinned !== items[dest].pinned) {
            return this.statusResult(language);
          }
          [items[index], items[dest]] = [items[dest], items[index]];
        }
        // The localized copies keep their template ids (macOS update parity),
        // so persisting them never loses localization.
        this.commands = items;
        await this.persist();
        break;
      }
      default:
        throw new MyCommandsError("invalidCommand", language);
    }
    return this.statusResult(language);
  }
}
