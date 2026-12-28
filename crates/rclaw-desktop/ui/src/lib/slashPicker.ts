import type { ToolEntry } from "./api";

export interface SlashItem {
  kind: "命令" | "工具" | "技能";
  name: string;
  description: string;
  insert: string;
  keywords?: string;
  source?: string;
  title?: string;
  path?: string;
}

// 与运行时 /help 对齐。补全只写草稿，执行和权限判断仍由原发送链负责。
const commands: SlashItem[] = [
  ["goal", "查看会话目标，或输入目标开始执行"],
  ["tools", "列出当前工具和用途"],
  ["skills", "查看或管理可用技能"],
  ["context", "查看上下文用量和剩余空间"],
  ["compact", "压缩当前会话历史"],
  ["workflow", "输入请求，设计并运行工作流"],
  ["fork", "列出可分叉的消息，或按 ID 分叉会话"],
  ["rewind", "查看回滚点，或按 ID 回滚文件"],
  ["export", "导出当前会话记录"],
  ["search", "查看或调整联网搜索来源"],
  ["searchfallback", "查看或开关搜索失败回退"],
  ["sync", "查看或管理多端同步"],
  ["log", "查看或管理日志"],
  ["cancel", "停止当前会话的任务"],
  ["clear", "清空全部会话和记忆，需再次确认"],
  ["help", "显示全部命令的用法"],
  ["goal pause", "暂停会话目标"],
  ["goal resume", "恢复已暂停的目标"],
  ["goal clear", "删除会话目标"],
].map(([name, description]) => ({ kind: "命令", name, description, insert: `/${name} ` }));

/** 只在命令位置补全，保留路径、正文以及已经输入的参数。 */
export function slashQuery(draft: string): string | null {
  const match = /^[ \t]*\/[ \t]*([^/\\\r\n]*)$/.exec(draft);
  if (!match) return null;
  const query = match[1].toLowerCase();
  const head = query.split(/\s/, 1)[0];
  if (head === "goal" && /^goal\s+\S+$/.test(query)) {
    const prefix = query.replace(/\s+/, " ");
    if (commands.some((item) => item.name.startsWith(prefix))) return prefix;
  }
  if (query !== head && commands.some((item) => item.name === head)) return null;
  return query.trim();
}

interface Skill {
  name: string;
  title: string;
  description: string;
  path: string;
}

export function slashItems(tools: ToolEntry[], skills: Skill[]): SlashItem[] {
  const items: SlashItem[] = [];
  for (const { name, enabled, description } of tools) {
    if (enabled) {
      items.push({
        kind: "工具", name, description: description || "调用工具", keywords: "tools",
        insert: `请使用工具「${name}」 `,
      });
    }
  }
  // Manifest 技能必须通过当前会话的 read 激活。项目工作目录中也可能有同名文件。
  const canRead = tools.some((tool) => tool.name === "read" && tool.enabled);
  for (const { name, title, description, path } of canRead ? skills : []) {
    const pkg = path.includes("/skills/") ? path.split("/")[0] : "";
    items.push({
      kind: "技能", name, title, path, description: description || "未提供功能描述", source: pkg,
      keywords: "skills",
      insert: `请使用技能「skills/${path}」（用 read 按 agent 存储区的绝对路径读取） `,
    });
  }
  return items.sort((a, b) => a.name.localeCompare(b.name));
}

function matchesInOrder(text: string, word: string): boolean {
  let cursor = 0;
  for (const letter of word) {
    cursor = text.indexOf(letter, cursor);
    if (cursor === -1) return false;
    cursor += letter.length;
  }
  return true;
}

function rank(item: SlashItem, word: string): number {
  const name = item.name.toLowerCase();
  if (name === word) return 0;
  if (name.startsWith(word)) return 1;
  if (name.includes(word)) return 2;
  if (matchesInOrder(name, word)) return 3;
  const title = item.title?.toLowerCase() ?? "";
  if (title.includes(word)) return 4;
  const description = item.description.toLowerCase();
  const tags = `${item.kind} ${item.keywords ?? ""} ${item.source ?? ""}`;
  if (description.includes(word) || tags.toLowerCase().includes(word)) return 5;
  if (matchesInOrder(title, word)) return 6;
  return matchesInOrder(description, word) ? 7 : Infinity;
}

export function slashMatches(query: string, extra: SlashItem[], webOnly = false): SlashItem[] {
  const available = webOnly ? [] : extra;
  const workflow = available.some((item) => item.kind === "工具" && item.name === "CreateWorkflow");
  const all = commands.filter((item) => item.name !== "workflow" || workflow).concat(available);
  if (!query) return all;
  const words = query.toLowerCase().split(/\s+/);
  return all
    .map((item) => ({ item, score: words.reduce((n, word) => n + rank(item, word), 0) }))
    .filter(({ score }) => Number.isFinite(score))
    .sort((a, b) => a.score - b.score)
    .map(({ item }) => item);
}
