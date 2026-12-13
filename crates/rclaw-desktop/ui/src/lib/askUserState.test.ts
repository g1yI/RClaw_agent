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
  reconcileChatRecordIds,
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

test("行身份绑定：冲突项暂存候选、确认后丢弃；当代与无绑定正常（R11-P2-01 + R12-P2-02）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "chat-1", record_id: 2 }]);
  // 旧记录（record_id=1）的迟到 Pending：与当前行 2 不符 → 暂存候选，不渲染。
  state = applyAskEvent(state, {
    ...pendingEvent("q-old", "chat-1", 1, 50),
    record_id: 1,
  });
  assert.equal(state.map["q-old"], undefined, "旧代 Pending 不得渲染");
  assert.ok(state.parkedByRecord["q-old"], "冲突项暂存等列表确认");
  // 旧代快照项同样暂存（不因一次快照直接丢弃新代可能）。
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q-old2", "chat-1", 1, 50), record_id: 1 }],
    2,
  );
  assert.equal(state.map["q-old2"], undefined, "旧代快照项不得渲染");
  // 当前记录（2）正常进入，并记录行身份供提交核对。
  state = applyAskEvent(state, {
    ...pendingEvent("q-new", "chat-1", 3, 300),
    record_id: 2,
  });
  assert.equal(state.map["q-new"].record_id, 2);
  // 无行身份的旧形态事件不按行身份误杀（退回墙钟/序号防线）。
  state = applyAskEvent(state, pendingEvent("q-legacy", "chat-1", 4, 300));
  assert.equal(state.map["q-legacy"].chat_id, "chat-1");
  // 列表再次确认当前仍是 2：快照源候选确认旧代——保持隐藏（rowid 不复用，
  // 永不投影），不渲染、不提交。事件源 q-old 已被后续快照缺席清理。
  state = reconcileChatRecordIds(state, [{ chat_id: "chat-1", record_id: 2 }]);
  assert.equal(state.map["q-old"], undefined);
  assert.equal(state.map["q-old2"], undefined);
  assert.ok(state.parkedByRecord["q-old2"], "候选保留但永不投影（隐藏）");
});

test("重载补刀：快照先到（行身份未知）暂存候选，列表到达后按当前行投影/丢弃（R12-P2-02）", () => {
  let state = emptyAskState();
  // WebView 重载：状态清空，快照先到——chatRecordIds 尚空，不能直接渲染。
  state = mergeAskSnapshot(
    state,
    [
      { ...snapshotItem("q-old", "chat-1", 1, 50), record_id: 1 },
      { ...snapshotItem("q-keep", "chat-2", 2, 50), record_id: 9 },
    ],
    2,
  );
  assert.equal(state.map["q-old"], undefined, "当前行未知：不渲染");
  assert.equal(state.map["q-keep"], undefined, "当前行未知：不渲染");
  assert.ok(state.parkedByRecord["q-old"], "旧项暂存");
  assert.ok(state.parkedByRecord["q-keep"], "当代项暂存");
  // chats 列表到达：chat-1 当前行是 2（换代过）；chat-2 是 9（未换代）。
  state = reconcileChatRecordIds(state, [
    { chat_id: "chat-1", record_id: 2 },
    { chat_id: "chat-2", record_id: 9 },
  ]);
  assert.equal(state.map["q-old"], undefined, "旧代候选不渲染");
  assert.equal(state.map["q-keep"].chat_id, "chat-2", "当代候选投影回可见");
  assert.ok(state.parkedByRecord["q-old"], "旧代候选保持隐藏（不删除）");
  assert.equal(state.parkedByRecord["q-keep"], undefined);
  // 列表无变化时返回原引用（避免无谓重渲染）。
  assert.equal(
    reconcileChatRecordIds(state, [
      { chat_id: "chat-1", record_id: 2 },
      { chat_id: "chat-2", record_id: 9 },
    ]),
    state,
  );
});

test("缓存落后：新代提问被暂存，列表更新后恢复且不被旧代水位误杀（R12-P2-02）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  // 快照同时含旧代 q7 与新代 q8（x/8）——UI 缓存仍是 7。
  state = mergeAskSnapshot(
    state,
    [
      { ...snapshotItem("q7", "x", 11, 100), record_id: 7 },
      { ...snapshotItem("q8", "x", 12, 100), record_id: 8 },
    ],
    12,
  );
  assert.equal(state.map["q7"].chat_id, "x", "缓存内旧代条目按旧判据可见");
  assert.equal(state.map["q8"], undefined, "新代条目不能按旧缓存直接渲染");
  assert.ok(state.parkedByRecord["q8"], "新代候选暂存");
  // 换代检测与列表更新：dropChatAsks 记录旧代水位（时间晚于 q8 注册）。
  state = dropChatAsks(state, "x", 200);
  assert.equal(state.map["q7"], undefined, "旧代可见条目被清理");
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.equal(state.map["q8"].chat_id, "x", "新代候选投影回可见（不受旧代水位误杀）");
  assert.equal(state.parkedByRecord["q8"], undefined);
  assert.equal(state.map["q7"], undefined, "旧代不复活");
  // 原序号快照重放被序号门拒收，q8 保留。
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q8", "x", 12, 100), record_id: 8 }],
    12,
  );
  assert.equal(state.map["q8"].chat_id, "x");
});

test("事件源候选：确认后投影；被更新快照覆盖且缺失则丢弃（R12-P2-02）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  state = applyAskEvent(state, {
    ...pendingEvent("q8", "x", 13, 100),
    record_id: 8,
  });
  assert.ok(state.parkedByRecord["q8"]);
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.ok(state.map["q8"], "事件源候选（seq 13 > 快照号）投影");
  // 另一路：事件源候选被后续快照（seq 13）覆盖且快照不含它 = 已收口。
  let s2 = emptyAskState();
  s2 = reconcileChatRecordIds(s2, [{ chat_id: "y", record_id: 7 }]);
  s2 = applyAskEvent(s2, {
    ...pendingEvent("q9", "y", 13, 100),
    record_id: 8,
  });
  assert.ok(s2.parkedByRecord["q9"]);
  s2 = mergeAskSnapshot(s2, [], 13);
  assert.equal(s2.parkedByRecord["q9"], undefined, "被快照覆盖且缺失 = 已收口");
});

test("候选收到 Settled 也收口，后续列表确认不复活", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  state = applyAskEvent(state, {
    ...pendingEvent("q8", "x", 1, 100),
    record_id: 8,
  });
  assert.ok(state.parkedByRecord["q8"]);
  state = applyAskEvent(state, settledEvent("q8", 2));
  assert.equal(state.parkedByRecord["q8"], undefined);
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.equal(state.map["q8"], undefined);
});

test("事件先到、随后快照仍含该项：候选升级为快照来源并正常投影（R13-P2-01）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  state = applyAskEvent(state, {
    ...pendingEvent("q8", "x", 12, 100),
    record_id: 8,
  });
  assert.ok(state.parkedByRecord["q8"], "事件先到：暂存");
  // 订阅先行后的正常时序：包含 q8 的全量快照（同注册序号）随后到达。
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q8", "x", 12, 100), record_id: 8 }],
    12,
  );
  assert.equal(
    state.parkedByRecord["q8"].fromSnapshot,
    true,
    "同序号快照项必须覆盖事件候选来源",
  );
  state = dropChatAsks(state, "x", 200);
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.ok(state.map["q8"], "列表确认后恢复，不被误判为已收口");
});

test("旧列表回包不得删除新代候选（R13-P2-02）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q8", "x", 12, 100), record_id: 8 }],
    12,
  );
  assert.ok(state.parkedByRecord["q8"]);
  // 早于换代发出的列表回包（仍为 7）到达：快照已把历史最大行号推进到 8，
  // 旧列表不得降级当前身份——候选不会被删除（按 floor 投影为可见）。
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  assert.ok(state.map["q8"], "旧列表不删除/不降级候选（floor=8 生效）");
  // 新列表确认 8：仍可见。
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.ok(state.map["q8"]);
});

test("行身份退回未知：可见条目撤回候选，不写墓碑（R13-P2-03）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  state = applyAskEvent(state, {
    ...pendingEvent("q8", "x", 1, 100),
    record_id: 8,
  });
  assert.ok(state.map["q8"]);
  // 列表变为同键占位行（无 record_id）：撤回隐藏，不可提交。
  state = reconcileChatRecordIds(state, [{ chat_id: "x" }]);
  assert.equal(state.map["q8"], undefined, "身份未知不渲染");
  assert.ok(state.parkedByRecord["q8"], "撤回候选等待复核");
  assert.equal(state.settledIds.has("q8"), false, "不得误写终态墓碑");
  // 再次确认 8：恢复。
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.ok(state.map["q8"]);
});

test("换代撤销已确认行身份：旧代问题不得按旧身份进入可见（R13-P2-03）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  state = dropChatAsks(state, "x", 200);
  assert.equal(state.chatRecordIds.has("x"), false, "换代后撤销旧行确认");
  // 旧代 q7 的迟到 Pending：身份未知 → 隐藏候选，不渲染。
  state = applyAskEvent(state, {
    ...pendingEvent("q7", "x", 9, 300),
    record_id: 7,
  });
  assert.equal(state.map["q7"], undefined);
  assert.ok(state.parkedByRecord["q7"]);
});

test("换代后旧列表回包不能重新确认旧行（R14-P2-03）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  state = dropChatAsks(state, "x", 200);
  assert.equal(state.chatRecordIds.has("x"), false, "展示资格已撤销");
  assert.equal(state.chatRecordMax.get("x"), 8, "历史最大行号保留");
  // 旧列表（7）到达：历史最大 8 仍生效，不得降级重新采信。
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  assert.equal(state.chatRecordIds.get("x"), 8);
  state = applyAskEvent(state, {
    ...pendingEvent("q7", "x", 9, 300),
    record_id: 7,
  });
  assert.equal(state.map["q7"], undefined, "旧代问题不因旧列表重新可见");
  assert.ok(state.parkedByRecord["q7"]);
});

test("快照候选撤回后再投影仍保留快照来源（R14-P3-01）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q8", "x", 1, 100), record_id: 8 }],
    1,
  );
  assert.ok(state.map["q8"]);
  // 身份退回未知：撤回隐藏，来源保持快照（不受事件候选容量淘汰）。
  state = reconcileChatRecordIds(state, [{ chat_id: "x" }]);
  assert.equal(state.parkedByRecord["q8"].fromSnapshot, true);
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 8 }]);
  assert.ok(state.map["q8"]);
});

test("事件/快照的 record_id 推进历史最大行号（R15-P3-03）", () => {
  let state = emptyAskState();
  state = applyAskEvent(state, {
    ...pendingEvent("q8", "x", 1, 100),
    record_id: 8,
  });
  assert.equal(state.chatRecordMax.get("x"), 8, "Pending 推进 floor");
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q9", "x", 2, 100), record_id: 9 }],
    2,
  );
  assert.equal(state.chatRecordMax.get("x"), 9, "快照推进 floor");
  // 更低值不回退（旧事件/旧快照）。
  state = applyAskEvent(state, {
    ...pendingEvent("q7", "x", 3, 100),
    record_id: 7,
  });
  assert.equal(state.chatRecordMax.get("x"), 9);
});

test("高序号事件候选覆盖快照候选时保留快照来源（R15-P3-02）", () => {
  let state = emptyAskState();
  state = reconcileChatRecordIds(state, [{ chat_id: "x", record_id: 7 }]);
  state = mergeAskSnapshot(
    state,
    [{ ...snapshotItem("q8", "x", 5, 100), record_id: 8 }],
    5,
  );
  assert.equal(state.parkedByRecord["q8"].fromSnapshot, true);
  state = applyAskEvent(state, {
    ...pendingEvent("q8", "x", 6, 100),
    record_id: 8,
  });
  assert.equal(
    state.parkedByRecord["q8"].fromSnapshot,
    true,
    "替换时保留快照来源（不降级为事件候选）",
  );
  assert.equal(state.parkedByRecord["q8"].lastSeq, 6);
});
