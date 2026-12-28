import test from "node:test";
import assert from "node:assert/strict";
import { activeMemberGroup, groupOf, groupTargets, readGroup } from "./multiSession.ts";
import type { LlmState } from "./api";

const members = [1, 2, 3].map((index) => ({
  id: "ms-123-abcdef-" + index, label: "会话 " + index, preview: "",
}));
const chats = members.map(({ id }, i) => ({
  chat_id: id, title: "问题", updated_at: 0, record_id: i + 1, archived: false,
}));
const models = Object.fromEntries(members.map(({ id }, i) => [id, {
  revision: i + 3,
  model: { provider: "zhipu", model: "glm-5.4" },
} as LlmState]));

test("同款模型按独立会话和选择版本签票，不按模型去重", () => {
  const targets = groupTargets(members, chats, models);
  assert.deepEqual(targets.map((t) => [t.id, t.recordId, t.expected.revision]),
    members.map((m, i) => [m.id, i + 1, i + 3]));
  assert.equal(groupOf(targets[0].id), "ms-123-abcdef");
  assert.equal(groupOf("main"), undefined);
});

test("删除或归档成员后不重新创建，不影响其他成员", () => {
  const targets = groupTargets(members, [chats[0], { ...chats[1], archived: true }], models);
  assert.deepEqual(targets.map((t) => t.id), [members[0].id]);
  assert.deepEqual(groupTargets(members, [], models), []);
});

test("确认广播时重读模型版本，即使模型同名也能发现另一窗口的修改", async () => {
  const states = { ...models };
  const bridge = {
    async multiChatGet() { return { members, legacy: [], summaries: [] }; },
    async chatLlmState(id: string) { return states[id]; },
  };
  const first = await readGroup("ms-123-abcdef", bridge);
  const targets = groupTargets(first.group.members, chats, first.models);
  const id = members[1].id;
  states[id] = { ...states[id], revision: 99 };
  const next = await readGroup("ms-123-abcdef", bridge);
  assert.notDeepEqual(groupTargets(next.group.members, chats, next.models), targets);
  assert.equal(targets[1].expected.revision, 4);
});

test("冲突副本和原分组共用独立会话，返回时优先来源分组", () => {
  const id = members[0].id;
  const group = { id: "ms-123-abcdef", participants: 3, updated_ts: 0, title: "分组" };
  const copy = { ...group, id: group.id + "_copy_" + "a".repeat(32) };
  const other = { ...group, id: "ms-999-abcdef" };
  assert.equal(activeMemberGroup(id, [copy, group], copy.id), copy);
  assert.equal(activeMemberGroup(id, [copy, group], null), group);
  assert.equal(activeMemberGroup(id, [copy, other], other.id), copy);
  assert.equal(activeMemberGroup("main", [copy, group], copy.id), undefined);
});
