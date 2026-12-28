import type { api, ChatMeta, LlmState, MultiChatBrief, MultiChatDto, SendExpectation } from "./api";

export function groupOf(id: string) {
  return /^(ms-\d+-[a-f0-9]+)-\d+$/.exec(id)?.[1];
}

export function activeMemberGroup(id: string, groups: MultiChatBrief[], from: string | null) {
  const parent = groupOf(id);
  if (!parent) return;
  const matches = groups.filter((g) => g.id === parent || g.id.startsWith(parent + "_copy_"));
  return matches.find((g) => g.id === from) ?? matches.find((g) => g.id === parent) ?? matches[0];
}

export async function readGroup(id: string, bridge: Pick<typeof api, "multiChatGet" | "chatLlmState">) {
  const group = await bridge.multiChatGet(id);
  const states = await Promise.all(group.members.map(async ({ id }) =>
    [id, await bridge.chatLlmState(id)] as const));
  return { group, models: Object.fromEntries(states) };
}

export function groupTargets(
  members: MultiChatDto["members"],
  chats: ChatMeta[],
  models: Record<string, LlmState>,
) {
  return members.flatMap(({ id, label }) => {
    const chat = chats.find((c) => c.chat_id === id);
    const state = models[id];
    if (!chat?.record_id || chat.archived || !state) return [];
    const expected: SendExpectation = {
      provider: state.model.provider,
      model: state.model.model,
      revision: state.revision,
    };
    return [{ id, label, recordId: chat.record_id, expected }];
  });
}
