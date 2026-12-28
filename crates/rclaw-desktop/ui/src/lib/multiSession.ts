import type { ChatMeta, LlmState, MultiChatDto, SendExpectation } from "./api";

export function groupOf(id: string) {
  return /^(ms-\d+-[a-f0-9]+)-\d+$/.exec(id)?.[1];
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
