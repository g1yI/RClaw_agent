import type { api, ChatMeta, LlmState, MultiChatBrief, MultiChatDto, SendExpectation } from "./api";

// 与后端 is_summary_chat 共用格式。总结会话归入分组，但不属于群发成员。
const summaryId = /^(ms-\d+-[a-f0-9]+)-s-(standard|concise|detailed|comparison)-\d+-[a-f0-9]{12}$/;

export function groupOf(id: string) {
  return /^(ms-\d+-[a-f0-9]+)-\d+$/.exec(id)?.[1] ?? summaryId.exec(id)?.[1];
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

function memberIds(group: MultiChatBrief) {
  const origin = groupOrigin(group.id);
  if (!/^ms-\d+-[a-f0-9]+$/.test(origin) || group.participants < 2 || group.participants > 8) return [];
  return Array.from({ length: group.participants }, (_, i) => origin + "-" + (i + 1));
}

export function activeMemberGroup(id: string, groups: MultiChatBrief[], from: string | null) {
  const parent = groupOf(id);
  if (!parent) return;
  const matches = groups.filter((g) => groupOrigin(g.id) === parent &&
    (summaryMode(id) ? memberIds(g).length > 0 : memberIds(g).includes(id)));
  return matches.find((g) => g.id === from) ?? matches.find((g) => g.id === parent) ?? matches[0];
}

export interface SidebarGroup extends MultiChatBrief {
  members: ChatMeta[];
  updated_at: number;
  unreadCount: number;
}

// 只在侧栏归拢，发送、同步和删除仍使用完整的会话列表。最后一个分组删除后，
// 未勾选的成员自动回到原来的项目、置顶或归档位置。
export function sidebarSessions(all: ChatMeta[], briefs: MultiChatBrief[]) {
  const byId = new Map(all.map((chat) => [chat.chat_id, chat]));
  const summaries = new Map<string, string[]>();
  for (const chat of all) {
    const parent = summaryId.exec(chat.chat_id)?.[1];
    if (!parent) continue;
    const ids = summaries.get(parent) ?? [];
    ids.push(chat.chat_id);
    summaries.set(parent, ids);
  }
  const hidden = new Set<string>();
  const groups: SidebarGroup[] = briefs.map((brief) => {
    const ids = memberIds(brief);
    if (ids.length) ids.push(...(summaries.get(groupOrigin(brief.id)) ?? []));
    const members = ids.flatMap((id) => {
      const chat = byId.get(id);
      if (!chat) return [];
      hidden.add(id);
      return [chat];
    });
    const updated_at = Math.max(brief.updated_ts * 1000, ...members.map((c) => c.updated_at));
    const unreadCount = members.filter((c) => c.unread_reply_id).length;
    return { ...brief, members, updated_at, unreadCount };
  });
  groups.sort((a, b) => b.updated_at - a.updated_at);
  return { chats: all.filter((c) => !hidden.has(c.chat_id)), groups };
}

export async function readGroup(id: string, bridge: Pick<typeof api, "multiChatGet" | "chatLlmState">,
  onDetail?: (group: MultiChatDto) => void) {
  const group = await bridge.multiChatGet(id);
  // 总结记录不依赖子会话当前的模型。展示时先交付分组，广播预检仍要等所有模型读完。
  onDetail?.(group);
  const states = await Promise.all(group.members.map(async ({ id }) =>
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
    return [{ id, label, recordId: chat.record_id, expected }];
  });
}
