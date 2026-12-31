import type { api, ChatMeta, LlmState, MultiChatBrief, MultiChatDto, SendExpectation } from "./api";

// 与后端 is_summary_chat 共用格式。总结会话归入分组，但不属于群发成员。
const summaryId = /^(ms-\d+-[a-f0-9]+)-s-(standard|concise|detailed|comparison)-\d+-[a-f0-9]{12}$/;
const memberId = /^(ms-\d+-[a-f0-9]+)-[1-9]\d*$/;

export function groupOf(id: string) {
  return memberId.exec(id)?.[1] ?? summaryId.exec(id)?.[1];
}

export function summaryMode(id: string) {
  return summaryId.exec(id)?.[2];
}

export function summaryChats(group: string, chats: ChatMeta[]) {
  const origin = groupOrigin(group);
  return chats.filter((chat) => summaryId.exec(chat.chat_id)?.[1] === origin)
    .sort((a, b) => b.updated_at - a.updated_at);
}

// 冲突副本与原分组共用成员，和 FreeMultiStore::session_group_origin 一致。
function groupOrigin(id: string) {
  return id.replace(/_copy_[a-fA-F0-9]{32}$/, "");
}

export function activeMemberGroup(id: string, groups: MultiChatBrief[], from: string | null) {
  const parent = groupOf(id);
  if (!parent) return;
  const matches = groups.filter((g) => groupOrigin(g.id) === parent &&
    (summaryMode(id) || g.member_ids.includes(id)));
  return matches.find((g) => g.id === from) ?? matches.find((g) => g.id === parent) ?? matches[0];
}

export interface SidebarGroup extends MultiChatBrief {
  members: ChatMeta[];
  summaries: ChatMeta[];
  sessions: ChatMeta[]; // 侧栏状态、搜索覆盖普通成员与总结会话。
  updated_at: number;
  unreadCount: number;
}

// 归档会话统一在设置中管理。分组保留完整的 member_ids 以便恢复及定位，
// 侧栏的搜索、最近活动和未读计数只使用未归档会话。
export function sidebarSessions(all: ChatMeta[], briefs: MultiChatBrief[]) {
  const byId = new Map(all.map((chat) => [chat.chat_id, chat]));
  const byOrigin = new Map<string, ChatMeta[]>();
  for (const chat of all) {
    if (chat.archived) continue;
    const parent = summaryId.exec(chat.chat_id)?.[1];
    if (!parent) continue;
    const items = byOrigin.get(parent) ?? [];
    items.push(chat);
    byOrigin.set(parent, items);
  }
  const hidden = new Set<string>();
  const groups: SidebarGroup[] = briefs.map((brief) => {
    // 删除成员会留下不连续的编号。即使删空分组，也仍能找到历史总结。
    const origin = groupOrigin(brief.id);
    let participants = brief.participants;
    const members = brief.member_ids.flatMap((id) => {
      const chat = byId.get(id);
      if (!chat || memberId.exec(id)?.[1] !== origin) return [];
      if (!chat.archived) return [chat];
      participants--;
      return [];
    });
    const summaries = byOrigin.get(origin) ?? [];
    const sessions = [...members, ...summaries];
    for (const chat of sessions) hidden.add(chat.chat_id);
    const updated_at = Math.max(brief.updated_ts * 1000, ...sessions.map((c) => c.updated_at));
    const unreadCount = sessions.filter((c) => c.unread_reply_id).length;
    return { ...brief, participants, members, summaries, sessions, updated_at, unreadCount };
  });
  groups.sort((a, b) => b.updated_at - a.updated_at);
  return { chats: all.filter((c) => !c.archived && !hidden.has(c.chat_id)), groups };
}

export async function readGroup(id: string, bridge: Pick<typeof api, "multiChatGet" | "chatLlmState">,
  onDetail?: (group: MultiChatDto) => void, shouldLoadModel: (id: string) => boolean = () => true) {
  const group = await bridge.multiChatGet(id);
  // 总结记录不依赖子会话当前的模型。展示时先交付分组，广播预检仍要等所有模型读完。
  onDetail?.(group);
  const states = await Promise.all(group.members.filter(({ id }) => shouldLoadModel(id)).map(async ({ id }) =>
    [id, await bridge.chatLlmState(id)] as const));
  return { group, models: Object.fromEntries(states) };
}

// 群发回执可能在离开分组、再次进入并编辑后才到，只清掉实际投递的草稿。
export function updateBroadcastDraft(drafts: Map<string, string>, group: string, value: string, sent?: string) {
  if (sent !== undefined && drafts.get(group) !== sent) return drafts;
  const next = new Map(drafts);
  if (value) next.set(group, value);
  else next.delete(group);
  return next;
}

// 自动标题通常是相同的群发问题或总结提示词。同名会话也要能凭序号或日期区分。
export function memberTitle(chat: ChatMeta | undefined, fallback: string) {
  return chat?.has_custom_title && chat.title ? fallback + " · " + chat.title : fallback;
}

export function groupTargets(
  members: MultiChatDto["members"],
  chats: ChatMeta[],
  models: Record<string, LlmState>,
) {
  return members.flatMap(({ id, label }) => {
    const chat = chats.find((c) => c.chat_id === id);
    const state = models[id];
    if (summaryMode(id) || !chat?.record_id || chat.archived || !state) return [];
    const expected: SendExpectation = {
      provider: state.model.provider,
      model: state.model.model,
      revision: state.revision,
    };
    return [{ id, label: memberTitle(chat, label), recordId: chat.record_id, expected }];
  });
}
