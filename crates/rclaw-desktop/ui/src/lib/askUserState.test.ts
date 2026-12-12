/** ask_user 前端状态合并规则（docs/ask-user-design.md v3 §5）的纯函数测试。 */
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  applyAskEvent,
  asksForChat,
  chatIdsWithPending,
  dropChatAsks,
  emptyAskState,
  mergeAskSnapshot,
  settleAskLocal,
} from "./askUserState.ts";
import type { AskUserPendingItem } from "./api.ts";

let eventSeq = 0;
const pendingEvent = (
  questionId: string,
  chatId: string,
  seq?: number,
  createdAtMs?: number,
) =>
  ({
    kind: "pending",
    question_id: questionId,
    channel: "desktop",
    chat_id: chatId,
    questions: [
      {
        header: "标题",
        question: "正文",
        options: [{ value: "a", label: "A" }],
        allowFreeText: false,
        multiSelect: false,
      },
    ],
    deadline_epoch_ms: 1000,
    created_at_ms: createdAtMs ?? 0,
    seq: seq ?? ++eventSeq,
  }) as const;

const snapshotItem = (
  questionId: string,
  chatId: string,
  registeredSeq?: number,
  createdAtMs?: number,
): AskUserPendingItem =>
  ({
    question_id: questionId,
    channel: "desktop",
    chat_id: chatId,
    questions: [],
    deadline_epoch_ms: 2000,
    seq: registeredSeq ?? ++eventSeq,
    created_at_ms: createdAtMs ?? 0,
  });

const settledEvent = (questionId: string, seq?: number) =>
  ({
    kind: "settled",
    question_id: questionId,
    terminal: "answered",
    seq: seq ?? ++eventSeq,
  }) as const;

test("Pending 加条 / Settled 删条 + 墓碑", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  assert.equal(state.map.q1.chat_id, "chat-1");
  state = applyAskEvent(state, settledEvent("q1"));
  assert.equal(state.map.q1, undefined);
  assert.ok(state.settledIds.has("q1"), "终态记墓碑");
  // 重复 Settled 幂等：不改变 map/墓碑（R5-P1-01：允许推进观测序号，
  // 因此不再断言返回原引用）。
  const lastSeqBefore = state.lastSeq;
  const again = applyAskEvent(state, settledEvent("q1"));
  assert.equal(again.map.q1, undefined, "重复 Settled 不复活条目");
  assert.ok(again.lastSeq >= lastSeqBefore, "观测序号单调不减");
});

test("Settled 对不存在的条目也记墓碑（在途快照晚到的防复活前提）", () => {
  const state = applyAskEvent(emptyAskState(), settledEvent("q1"));
  assert.ok(state.settledIds.has("q1"));
  assert.equal(state.map.q1, undefined);
});

test("快照替换：以快照为权威重建条目集（codex r1 P1-14 修订旧 union）", () => {
  let state = emptyAskState();
  // 事件先到：q1 的 deadline 是 1000（事件值）。
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  // 快照（q1 当前值 + q2 新值）：替换式合并——快照是注册表在拉取时刻的权威
  // 全量，事件先行条目的旧值被注册表现值覆盖（双方同源，不存在「旧值更真」）。
  state = mergeAskSnapshot(
    state,
    [snapshotItem("q1", "chat-1"), snapshotItem("q2", "chat-2")],
    eventSeq,
  );
  assert.equal(state.map.q1.deadline_epoch_ms, 2000, "快照值为权威");
  assert.equal(state.map.q2.chat_id, "chat-2");
});

test("Settled 之后晚到的快照不得复活已收口的问题（codex r2 P1-2）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  state = applyAskEvent(state, settledEvent("q1"));
  // 在途快照（settle 完成前发起）晚到：q1 已在墓碑 → 不复活。
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1")], eventSeq);
  assert.equal(state.map.q1, undefined);
});

test("快照是权威重建：事件流丢包后 union 留下的孤项被清除（codex r1 P1-14）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  state = applyAskEvent(state, pendingEvent("q2", "chat-2"));
  // Settled(q2) 丢失，快照里只有 q1：替换式合并保留 q1、清掉 q2 孤项。
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1")], eventSeq);
  assert.equal(state.map.q1.chat_id, "chat-1", "快照内的条目保留");
  assert.equal(state.map.q2, undefined, "漏收 Settled 的 q2 被快照清除");
});

test("终态后重放的 Pending 不复活（codex r1 P1-14）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  state = applyAskEvent(state, settledEvent("q1"));
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  assert.equal(state.map.q1, undefined);
});

test("快照读取后到达的新 Pending 保留（codex r2 P1-03）", () => {
  let state = emptyAskState();
  // 事件 q1(seq=1) 先进 map；注册表随后发布 q2(seq=2)——RPC 快照（seq=1，读取
  // 时刻早于 q2 发布）不含 q2，但晚于 q1。
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1));
  state = applyAskEvent(state, pendingEvent("q2", "chat-2", 2));
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1")], 1);
  assert.equal(state.map.q1.chat_id, "chat-1", "快照内的条目保留");
  assert.equal(state.map.q2.chat_id, "chat-2", "比快照新的 q2 不被替换吞掉");
  // 孤项判定仍成立：事件序号 ≤ 快照序号且不在快照里 → 清除。
  state = applyAskEvent(state, settledEvent("q1", 3)); // 收口 q1（seq=3）
  state = mergeAskSnapshot(state, [], 3);
  assert.equal(state.map.q1, undefined, "快照后收口 → 已删除");
  assert.equal(state.map.q2, undefined, "q2 lastSeq=2 ≤ 快照 seq=3 且不在快照 → 孤项清除");
});

test("更旧的快照拒收（R3-P2-01）：被新快照清掉的孤项不被旧快照加回", () => {
  let state = emptyAskState();
  // Pending(q,1) → 丢失 Settled → 新快照 S2（seq=10）清掉孤项 → 旧快照 S1（seq=5）
  // 仍含 q：seq ≤ 已合并快照序号 → 拒收，q 不复活。
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1));
  state = mergeAskSnapshot(state, [], 10);
  assert.equal(state.map.q1, undefined);
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1")], 5);
  assert.equal(state.map.q1, undefined, "旧快照不得回放已清除的孤项");
  // 同一快照重复合并同样拒收（幂等，不重做替换）。
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1")], 10);
  assert.equal(state.map.q1, undefined);
});

test("被快照覆盖的 Pending 拒收、快照之后的 Pending 照常接受（R3-P2-01）", () => {
  let state = emptyAskState();
  state = mergeAskSnapshot(state, [], 5);
  assert.equal(state.snapshotSeq, 5);
  // seq=3 的 Pending 在快照（seq=5）之前发布：不在快照里 = 已收口，拒收。
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 3));
  assert.equal(state.map.q1, undefined);
  // seq=7 的 Pending 在快照之后发布：正常进 map。
  state = applyAskEvent(state, pendingEvent("q2", "chat-2", 7));
  assert.equal(state.map.q2.chat_id, "chat-2");
});

test("换代失效集：清掉的 pending 不被在途旧快照/重放事件带回新会话（R3-P2-03）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1));
  state = dropChatAsks(state, "chat-1", 0);
  assert.equal(state.map.q1, undefined);
  // 换代前读取的快照（仍含 q1）晚到：失效集拦下，不复活。
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1")], 1);
  assert.equal(state.map.q1, undefined, "旧代问题不进新会话");
  // 重放的 Pending 同样拦下。
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1));
  assert.equal(state.map.q1, undefined);
  // 新代自己的问题（新 id、注册时刻晚于换代时刻 0）不受影响。
  state = applyAskEvent(state, pendingEvent("q2", "chat-1", 2, 50));
  assert.equal(state.map.q2.chat_id, "chat-1");
});

test("换代保留墓碑：Settled 后换代，重放 Pending 仍不复活（R3-P2-03）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1));
  state = applyAskEvent(state, settledEvent("q1", 2));
  state = dropChatAsks(state, "chat-1", 0);
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1));
  assert.equal(state.map.q1, undefined);
  assert.ok(state.settledIds.has("q1"), "墓碑不随换代删除（容量由 FIFO 上限约束）");
});

test("换代时未知的旧问题也被墙钟拦下（R4-P2-03）", () => {
  let state = emptyAskState();
  // 旧会话 c 在 t=100 登记 q，Pending 与含 q 的快照都延迟未到——换代（t=200）
  // 时 map 里没有 q、序号也未观测过，仅靠 invalidatedIds/seq 水位拦不住；
  // 墙钟判据：created_at_ms ≤ 换代时刻 = 旧代。
  state = dropChatAsks(state, "chat-1", 200);
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 1, 100));
  assert.equal(state.map.q1, undefined, "换代后到达的旧代 Pending 被墙钟拦下");
  state = mergeAskSnapshot(state, [snapshotItem("q1", "chat-1", 1, 100)], 4);
  assert.equal(state.map.q1, undefined, "换代后到达的旧代快照项被墙钟拦下");
  // 换代后注册的新问题（created_at_ms 晚于换代时刻）照常进入。
  state = applyAskEvent(state, pendingEvent("q2", "chat-1", 5, 300));
  assert.equal(state.map.q2.chat_id, "chat-1");
  // 若 q 在换代前已进 map（事件先到），换代清掉后同样不得回流。
  let state2 = emptyAskState();
  state2 = applyAskEvent(state2, pendingEvent("q1", "chat-1", 1, 100));
  state2 = dropChatAsks(state2, "chat-1", 200);
  state2 = mergeAskSnapshot(state2, [snapshotItem("q1", "chat-1", 1, 100)], 4);
  assert.equal(state2.map.q1, undefined);
  assert.equal(asksForChat(state2, "chat-1").length, 0, "同键新会话不显示旧问题");
});

test("换代判据只作用于该会话，其它会话与换代后新问题不受影响（R4-P2-03）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1", 3, 100));
  state = applyAskEvent(state, pendingEvent("q9", "chat-2", 4, 100));
  state = dropChatAsks(state, "chat-1", 200);
  // chat-2 未换代：其历史问题与后续问题都正常。
  state = applyAskEvent(state, pendingEvent("q3", "chat-2", 5, 300));
  assert.equal(state.map.q9.chat_id, "chat-2", "未换代会话的既有问题保留");
  assert.equal(state.map.q3.chat_id, "chat-2");
  // chat-1 换代后注册的新问题（created_at 晚于换代时刻）正常进入。
  state = applyAskEvent(state, pendingEvent("q2", "chat-1", 6, 300));
  assert.equal(state.map.q2.chat_id, "chat-1");
});

test("RPC 本地收口不推进全局序号，换代后新问题仍可达（R5-P1-01）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-a", 1, 100));
  // RPC 先返回：本地收口（不推进序号）。
  state = settleAskLocal(state, "q1");
  assert.equal(state.map.q1, undefined);
  assert.ok(state.settledIds.has("q1"));
  assert.equal(state.lastSeq, 1, "本地收口不得抬高全局序号");
  // 真实广播后到：命墓碑幂等，但推进观测序号。
  state = applyAskEvent(state, settledEvent("q1", 2));
  assert.equal(state.lastSeq, 2, "真实广播（即便命墓碑）推进观测序号");
  // 另一会话换代：水位取 2，而不是被毒化成上限。
  state = dropChatAsks(state, "chat-c", 200);
  assert.equal(state.chatInvalidatedAt.get("chat-c"), 2);
  assert.equal(state.lastSeq, 2);
  // 换代后该会话的新问题（seq=3、时刻 300）照常进入。
  state = applyAskEvent(state, pendingEvent("q3", "chat-c", 3, 300));
  assert.equal(state.map.q3.chat_id, "chat-c", "换代后新问题不被陈旧水位误拒");
  // 快照路径同样可见。
  state = mergeAskSnapshot(state, [snapshotItem("q3", "chat-c", 3, 300)], 3);
  assert.equal(state.map.q3.chat_id, "chat-c");
});

test("换代标记按最近换代淘汰，整数样键同样正确（R5-P2-02）", () => {
  let state = emptyAskState();
  // 先登记 c + 63 个其它 chat（共 64），再重复让 c 换代——c 应被移到队尾。
  for (let i = 0; i < 63; i++) state = dropChatAsks(state, `chat-${i}`, 100);
  state = dropChatAsks(state, "c", 100);
  state = dropChatAsks(state, "c", 150); // 再次换代：移到队尾
  // 再新增一个 chat 触发淘汰：最旧的 chat-0 出局，c 的标记仍在。
  state = dropChatAsks(state, "z", 150);
  assert.equal(state.chatInvalidatedAtMs.get("c"), 150, "最近换代的 c 不被淘汰");
  assert.equal(state.chatInvalidatedAtMs.has("chat-0"), false, "最久未换代的被淘汰");
  // 整数样键（合法导入 id）同语义，且满容量下按最近换代保留（R6-P3-04）。
  let s2 = emptyAskState();
  for (let i = 0; i < 63; i++) s2 = dropChatAsks(s2, `chat-${i}`, 100);
  s2 = dropChatAsks(s2, "1", 100);
  s2 = dropChatAsks(s2, "1", 150); // 重复换代：移到队尾
  s2 = dropChatAsks(s2, "z", 150); // 触发淘汰
  assert.equal(s2.chatInvalidatedAtMs.get("1"), 150, "满容量下整数样键按最近换代保活");
  assert.equal(s2.chatInvalidatedAtMs.has("chat-0"), false, "最久未换代的被淘汰");
  // 序号水位表同样保活（本用例无事件观测 → 水位 0，按 max 语义）。
  assert.equal(s2.chatInvalidatedAt.has("1"), true, "序号水位表同步保活");
});

test("非 desktop 渠道的条目不进状态（codex r1 P1-11）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, { ...pendingEvent("q1", "chat-1"), channel: "wxbot" });
  assert.equal(state.map.q1, undefined);
  // 快照同样过滤。
  state = mergeAskSnapshot(
    state,
    [snapshotItem("q2", "chat-2"), { ...snapshotItem("q3", "chat-3"), channel: "napcat" }],
    eventSeq,
  );
  assert.equal(state.map.q2.chat_id, "chat-2");
  assert.equal(state.map.q3, undefined);
});

test("chatIdsWithPending 去重多问同会话", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  state = applyAskEvent(state, pendingEvent("q2", "chat-1"));
  state = applyAskEvent(state, pendingEvent("q3", "chat-2"));
  assert.deepEqual(chatIdsWithPending(state).sort(), ["chat-1", "chat-2"]);
  // 单条收口只清自己的会话标记（chat-1 还有 q2）。
  state = applyAskEvent(state, settledEvent("q1"));
  assert.deepEqual(chatIdsWithPending(state).sort(), ["chat-1", "chat-2"]);
});

test("asksForChat 按会话过滤并按 deadline 升序", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, pendingEvent("q1", "chat-1"));
  const later = { ...pendingEvent("q0", "chat-1"), deadline_epoch_ms: 500 };
  state = applyAskEvent(state, later);
  state = applyAskEvent(state, pendingEvent("q9", "chat-2"));
  const list = asksForChat(state, "chat-1");
  assert.deepEqual(list.map((entry) => entry.questionId), ["q0", "q1"]);
});
