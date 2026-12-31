import test from "node:test";
import assert from "node:assert/strict";
import { activeMemberGroup, groupOf, groupTargets, memberTitle, readGroup, sidebarSessions, summaryChats, summaryMode, updateBroadcastDraft } from "./multiSession.ts";
import type { LlmState } from "./api";

const members = [1, 2, 3].map((index) => ({
  id: "ms-123-abcdef-" + index, label: "会话 " + index, preview: "",
}));
const chats = members.map(({ id }, i) => ({
  chat_id: id, title: "问题", updated_at: 0, record_id: i + 1, archived: false,
}));
const group = { id: "ms-123-abcdef", participants: 3, member_ids: members.map((m) => m.id), updated_ts: 0, title: "分组" };
const fourthId = group.id + "-4";
const four = { ...group, participants: 4, member_ids: [...group.member_ids, fourthId] };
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

test("并行卡片和群发确认采用自定义名称，清空后恢复默认标签", () => {
  const named = { ...chats[0], title: "价格对比", has_custom_title: true };
  const summary = { ...named, chat_id: group.id + "-s-concise-123-123456789abc" };
  assert.equal(memberTitle(summary, "简洁总结"), "简洁总结 · 价格对比");
  assert.equal(memberTitle({ ...summary, has_custom_title: false }, "简洁总结"), "简洁总结");
  assert.equal(memberTitle(undefined, "会话 4"), "会话 4");
  const sameName = { ...chats[1], title: named.title, has_custom_title: true };
  const targets = groupTargets(members, [named, sameName, chats[2], summary], models);
  assert.deepEqual(targets.map((t) => t.label), ["会话 1 · 价格对比", "会话 2 · 价格对比", "会话 3"]);
  assert.deepEqual(targets.map((t) => t.id), group.member_ids);
});

test("子会话模型读取失败仍能看到已保存的总结，广播预检保持失败", async () => {
  const saved = { id: "s1", ts: 1, content: "保留的总结", model: "model", template: "standard" };
  const group = { members, legacy: [], summaries: [saved] };
  const bridge = {
    async multiChatGet() { return group; },
    async chatLlmState() { throw new Error("模型不可用"); },
  };
  let detail;
  await assert.rejects(readGroup("ms-123-abcdef", bridge, (value) => { detail = value; }), /模型不可用/);
  assert.deepEqual(detail, group);
  await assert.rejects(readGroup("ms-123-abcdef", bridge), /模型不可用/);
});

test("删除或归档成员后不重新创建，不影响其他成员", () => {
  const targets = groupTargets(members, [chats[0], { ...chats[1], archived: true }], models);
  assert.deepEqual(targets.map((t) => t.id), [members[0].id]);
  assert.deepEqual(groupTargets(members, [], models), []);
});

test("归档或本机缺失的成员保留原位置，读取模型时可跳过", async () => {
  const loaded: string[] = [];
  const bridge = {
    async multiChatGet() { return { members, legacy: [], summaries: [] }; },
    async chatLlmState(id: string) { loaded.push(id); return models[id]; },
  };
  const result = await readGroup(group.id, bridge, undefined, (id) => id === members[1].id);
  assert.deepEqual(loaded, [members[1].id]);
  assert.deepEqual(result.group.members, members);
  assert.deepEqual(Object.keys(result.models), loaded);
});

test("四个会话删去两个、增加三个后，侧栏和群发只采用当前五个成员的真实标识", () => {
  const added = ["1800000000000000001", "1800000000000000002", "1800000000000000003"]
    .map((n) => group.id + "-" + n);
  const ids = [four.member_ids[1], fourthId, ...added];
  const current = { ...four, participants: ids.length, member_ids: ids };
  const history = group.id + "-s-concise-123-123456789abc";
  const rows = [...four.member_ids, ...added, history].map((chat_id, i) => ({ ...chats[0], chat_id, record_id: i + 1 }));
  const states = Object.fromEntries(rows.map((c) => [c.chat_id, models[members[0].id]]));
  const detail = ids.map((id, i) => ({ id, label: "会话 " + (i + 1), preview: "" }));
  const grouped = sidebarSessions(rows, [current]);
  assert.deepEqual(grouped.groups[0].members.map((m) => m.chat_id), ids);
  assert.deepEqual(grouped.groups[0].summaries, [rows[7]]);
  assert.deepEqual(grouped.chats, [rows[0], rows[2]]);
  assert.equal(activeMemberGroup(rows[2].chat_id, [current], null), undefined);
  assert.equal(activeMemberGroup(added[2], [current], null), current);
  const targets = groupTargets(detail, rows, states);
  assert.deepEqual(targets.map((t) => t.id), ids);
  assert.deepEqual(targets.map((t) => t.recordId), [2, 4, 5, 6, 7]);
});

test("删至一个或零个会话仍能打开历史总结，副本按自己的成员清单归拢", () => {
  const empty = { ...group, participants: 0, member_ids: [] };
  const copy = { ...group, id: group.id + "_copy_" + "a".repeat(32), participants: 1, member_ids: [members[2].id] };
  const draft = { ...chats[0], chat_id: group.id + "-s-standard-123-123456789abc", record_id: undefined };
  const grouped = sidebarSessions([...chats, draft], [empty, copy]);
  assert.deepEqual(grouped.chats, chats.slice(0, 2));
  assert.deepEqual(grouped.groups[0].members, []);
  assert.deepEqual(grouped.groups[1].members, [chats[2]]);
  assert.deepEqual(grouped.groups[0].summaries, [draft]);
  assert.equal(activeMemberGroup(draft.chat_id, [empty, copy], null), empty);
  assert.equal(activeMemberGroup(chats[2].chat_id, [empty, copy], empty.id), copy);
});

test("同步合并后超出本机人数上限的分组仍可见，其他分组的会话不会被错误归拢", () => {
  const rows = Array.from({ length: 10 }, (_, i) => ({ ...chats[0], chat_id: group.id + "-" + (i + 1) }));
  const merged = { ...group, participants: rows.length, member_ids: rows.map((c) => c.chat_id) };
  const unrelated = { ...merged, id: "ms-999-abcdef" };
  const grouped = sidebarSessions(rows, [merged, unrelated]);
  assert.deepEqual(grouped.groups[0].members, rows);
  assert.deepEqual(grouped.groups[1].members, []);
  assert.equal(activeMemberGroup(rows[9].chat_id, [merged, unrelated], unrelated.id), merged);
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
  const copy = { ...group, id: group.id + "_copy_" + "a".repeat(32) };
  const other = { ...group, id: "ms-999-abcdef" };
  assert.equal(activeMemberGroup(id, [copy, group], copy.id), copy);
  assert.equal(activeMemberGroup(id, [copy, group], null), group);
  assert.equal(activeMemberGroup(id, [copy, other], other.id), copy);
  assert.equal(activeMemberGroup("main", [copy, group], copy.id), undefined);
});

test("侧栏将四个成员归拢为一个分组，保留普通会话，按最近成员活动排序", () => {
  const group = { ...four, updated_ts: 1, title: "四个会话" };
  const other = { ...group, id: "ms-123-ffff", updated_ts: 2 };
  const main = { ...chats[0], chat_id: "main" };
  const fourth = { ...chats[0], chat_id: group.id + "-4", updated_at: 2500 };
  const rows = [main, { ...chats[0], pinned: true }, chats[1], chats[2], fourth];
  const grouped = sidebarSessions(rows, [other, group]);
  assert.deepEqual(grouped.chats, [main]);
  assert.deepEqual(grouped.groups.map((g) => g.id), [group.id, other.id]);
  assert.deepEqual(grouped.groups[0].members, rows.slice(1));
  assert.equal(grouped.groups[0].updated_at, 2500);
  assert.equal(grouped.groups[1].updated_at, 2000);
});

test("未读数不包含归档成员，恢复后原组和冲突副本同步显示", () => {
  const group = four;
  const copy = { ...group, id: group.id + "_copy_" + "a".repeat(32) };
  const main = { ...chats[0], chat_id: "main", unread_reply_id: 123 };
  const pinned = { ...chats[0], pinned: true, unread_reply_id: 321 };
  const archived = { ...chats[1], archived: true, unread_reply_id: 456 };
  const rows = [main, pinned, archived, chats[2]];
  const grouped = sidebarSessions(rows, [group, copy]);
  assert.deepEqual(grouped.groups.map((g) => g.unreadCount), [1, 1]);
  assert.deepEqual(grouped.groups.map((g) => g.participants), [3, 3]);
  assert.deepEqual(grouped.chats, [main]);
  const read = { ...pinned, unread_reply_id: null };
  assert.equal(sidebarSessions([main, read, archived], [group]).groups[0].unreadCount, 0);
  const restored = sidebarSessions([main, read, { ...archived, archived: false }], [group, copy]);
  assert.deepEqual(restored.groups.map((g) => g.unreadCount), [1, 1]);
  assert.deepEqual(restored.groups.map((g) => g.participants), [4, 4]);
  assert.deepEqual(sidebarSessions(rows, []).chats, [main, pinned, chats[2]]);
});

test("全部归档后保留空分组，普通、置顶和总结均不进入侧栏搜索或排序", () => {
  const main = { ...chats[0], chat_id: "main", pinned: true };
  const summary = { ...chats[0], chat_id: group.id + "-s-standard-123-123456789abc" };
  const rows = [main, ...chats, summary].map((c) =>
    ({ ...c, archived: true, updated_at: 3000, unread_reply_id: 7 }));
  const result = sidebarSessions(rows, [group]);
  assert.deepEqual(result.chats, []);
  assert.deepEqual(result.groups[0].sessions, []);
  assert.equal(result.groups[0].participants, 0);
  assert.equal(result.groups[0].updated_at, group.updated_ts * 1000);
  assert.equal(result.groups[0].unreadCount, 0);
  assert.deepEqual(result.groups[0].member_ids, chats.map((c) => c.chat_id));
  assert.deepEqual(sidebarSessions(rows, []).chats, []);
  const restored = sidebarSessions([main, ...chats, summary], [group]);
  assert.deepEqual(restored.chats, [main]);
  assert.deepEqual(restored.groups[0].sessions, [...chats, summary]);
});

test("删除分组后未选成员回到原列表，冲突副本存在时仍归拢，已删记录不会重建", () => {
  const copy = { ...group, id: group.id + "_copy_" + "a".repeat(32) };
  const remaining = [chats[0], chats[2]];
  assert.deepEqual(sidebarSessions(remaining, [copy]).chats, []);
  assert.deepEqual(sidebarSessions(remaining, [copy]).groups[0].members, remaining);
  assert.deepEqual(sidebarSessions(remaining, []).chats, remaining);
  assert.deepEqual(sidebarSessions([], []), { chats: [], groups: [] });
  const short = { ...group, participants: 2, member_ids: group.member_ids.slice(0, 2) };
  assert.deepEqual(sidebarSessions(chats, [short]).chats, [chats[2]]);
  assert.equal(activeMemberGroup(chats[2].chat_id, [short], null), undefined);
});

test("总结会话归拢到原分组和冲突副本，草稿可重开，已发消息可读，均不群发", () => {
  const copy = { ...group, id: group.id + "_copy_" + "a".repeat(32) };
  const other = { ...group, id: "ms-123-ffff" };
  const sent = { ...chats[0], chat_id: group.id + "-s-standard-123-123456789abc",
    record_id: 10, unread_reply_id: 5, updated_at: 2300 };
  const draft = { ...sent, chat_id: group.id + "-s-comparison-234-123456789abc",
    record_id: undefined, unread_reply_id: null, updated_at: 4200 };
  const archived = { ...sent, chat_id: group.id + "-s-detailed-123-123456789abc",
    record_id: 11, archived: true, unread_reply_id: null, updated_at: 1150 };
  const unrelated = { ...chats[0], chat_id: sent.chat_id + "-copy" };
  const rows = [...chats, sent, draft, unrelated, archived];
  assert.deepEqual(summaryChats(group.id, rows), [draft, sent, archived]);
  assert.deepEqual(summaryChats(copy.id, rows), [draft, sent, archived]);
  assert.deepEqual(summaryChats(other.id, rows), []);
  assert.equal(groupOf(unrelated.chat_id), undefined);
  assert.equal(summaryMode(sent.chat_id), "standard");
  assert.equal(summaryMode(draft.chat_id), "comparison");
  assert.equal(activeMemberGroup(sent.chat_id, [group, copy], copy.id), copy);
  assert.equal(activeMemberGroup(draft.chat_id, [group], null), group);
  const grouped = sidebarSessions(rows, [group, copy]);
  assert.deepEqual(grouped.chats, [unrelated]);
  assert.deepEqual(grouped.groups[0].members, chats);
  assert.deepEqual(grouped.groups[0].summaries, [sent, draft]);
  assert.deepEqual(grouped.groups.map((g) => g.unreadCount), [1, 1]);
  assert.equal(grouped.groups[0].updated_at, draft.updated_at);
  assert.equal(grouped.groups[0].participants, 3);
  assert.deepEqual(sidebarSessions(rows, []).chats, [...chats, sent, draft, unrelated]);
  const targets = groupTargets([...members, { ...members[0], id: sent.chat_id }],
    rows, { ...models, [sent.chat_id]: models[members[0].id] });
  assert.deepEqual(targets.map((t) => t.id), members.map((m) => m.id));
});

test("打开总结会话后返回，迟到的群发回执只清除对应分组已投递的草稿", () => {
  const sent = "准备群发";
  const before = new Map([["a", sent], ["b", sent]]);
  const edited = updateBroadcastDraft(before, "a", "新问题");
  assert.equal(updateBroadcastDraft(edited, "a", "", sent).get("a"), "新问题");
  const delivered = updateBroadcastDraft(before, "a", "", sent);
  assert.deepEqual([...delivered], [["b", sent]]);
  assert.equal(updateBroadcastDraft(edited, "a", "").has("a"), false);
});
