/** ask_user 前端状态（docs/ask-user-design.md v3 §5）：纯函数 reducer + 事件合并规则。
 *
 *  数据形态：null-prototype 记录（question_id → 条目），与 publishPending 同款——
 *  chat_id/question_id 来自 IPC，不踩原型链。
 *
 *  渠道过滤（codex r1 P1-11）：只有 desktop 渠道的条目进状态——卡片与徽标都渲染在
 *  桌面会话里，非 desktop 条目（wxbot 等）既无法应答也不该显示。
 *
 *  合并规则（codex r2 P1-2：先订阅后快照 + 终态覆盖；r1 P1-14 补强）：
 *  - 事件（订阅先行）是权威增量：Pending 加条（墓碑内的 id 拒绝——终态后重放不复活）、
 *    Settled 删条并记入 settledIds；
 *  - 快照（挂载/回前台/重载后拉取）做**替换式**合并：以快照为权威重建桌面条目集，
 *    跳过 settledIds——事件流丢包（Lagged）后快照是唯一权威，union 会把已不存在的
 *    孤项永远留下；快照取自订阅之后的注册表，先于快照的事件都已体现在其中；
 *  - settledIds 只影响本进程会话期：完整重载后快照即权威（runtime 注册表已终态
 *    的条目不在快照里），无需持久化 tombstone。
 */

import type { AskUserEvent, AskUserPendingItem } from "./api.ts";

/** 交互宿主渠道：与 runtime gate() 的白名单一致。 */
const INTERACTIVE_CHANNEL = "desktop";

const isInteractive = (channel: string | undefined): boolean =>
  channel === INTERACTIVE_CHANNEL;

export interface PendingAskItem {
  chat_id: string;
  questions: AskUserPendingItem["questions"];
  deadline_epoch_ms: number;
  /** 该条目对应的注册表事件序号（快照合并据此保留「比快照新」的条目）。 */
  lastSeq: number;
}

/** question_id → 条目（null-prototype）。 */
export type PendingAskMap = Record<string, PendingAskItem>;

/** ask_user 前端状态：pending 记录 + 本会话期终态墓碑 + 快照/失效簿记。 */
export interface AskUserState {
  map: PendingAskMap;
  /** 已收到 Settled 的 question_id：快照合并与重放事件跳过（防复活）。 */
  settledIds: Set<string>;
  /** 最近一次已合并的**全量快照**序号（R3-P2-01）：更旧的快照拒收；seq ≤ 它的
   *  Pending 已被该快照覆盖（注册表在快照同锁取表+序号），不再接受。null =
   *  本会话期还没合并过快照。不取「任意事件的最大序号」充当——事件序号与
   *  快照序号语义不同。 */
  snapshotSeq: number | null;
  /** 换代失效集（R3-P2-03）：dropChatAsks 清掉的 pending id——在途旧快照/旧
   *  Pending 不得把它们带进换代后的新会话。有界（按插入序淘汰）。 */
  invalidatedIds: Set<string>;
  /** 观测到的最大注册表序号（R4-P2-03）：事件与快照 seq 的水位，作为换代时
   *  「registry 当时序号」的下界估计。 */
  lastSeq: number;
  /** 每 chat 换代失效水位（R4-P2-03）：chat_id → 换代时刻已观测的最大序号。
   *  注册序号 ≤ 该水位的条目/事件属于旧代；> 水位的是换代后注册的新问题。
   *  Map 保插入序（R5-P2-02：对象键序会把整数样键排在前面、更新不动位置），
   *  容量超限按「最久未换代」淘汰。 */
  chatInvalidatedAt: Map<string, number>;
  /** 每 chat 换代墙钟（R4-P2-03 主判据）：chat_id → 换代时刻的 Date.now()
   *  （runtime 与 UI 同进程同钟）。注册时刻 ≤ 该值的旧问题——事件与快照项都
   *  携带 created_at_ms——一律不得进入换代后的新会话，包括换代时尚未观测到
   *  序号（水位不可知）的延迟事件/延迟快照。Map 同上（R5-P2-02）。 */
  chatInvalidatedAtMs: Map<string, number>;
}

/** settledIds 容量上限（codex r2 P3-04）：长期进程墓碑只增不减——按插入序
 *  （Set 语义）淘汰最旧的；真实防复活窗口由 runtime 的 TTL 墓碑兜底。 */
const SETTLED_IDS_MAX = 512;
/** invalidatedIds 容量上限（R3-P2-03）：换代失效标记与墓碑同性质（防复活），
 *  同样按插入序淘汰；真实窗口由 runtime 墓碑 + 事件序号兜底。 */
const INVALIDATED_IDS_MAX = 256;
/** chatInvalidatedAt 容量上限（R4-P2-03）：每 chat 换代水位，chat 数量级小；
 *  超限按插入序淘汰最旧（被淘汰的 chat 退回 invalidatedIds/墓碑防线）。 */
const CHAT_INVALIDATED_MAX = 64;

export function emptyAskState(): AskUserState {
  return {
    map: Object.create(null) as PendingAskMap,
    settledIds: new Set(),
    snapshotSeq: null,
    invalidatedIds: new Set(),
    lastSeq: 0,
    chatInvalidatedAt: new Map(),
    chatInvalidatedAtMs: new Map(),
  };
}

/** 追加墓碑并在超限时按插入序淘汰最旧条目。 */
function addSettledId(settledIds: Set<string>, questionId: string): Set<string> {
  const next = new Set(settledIds).add(questionId);
  if (next.size <= SETTLED_IDS_MAX) return next;
  for (const id of next) {
    next.delete(id);
    if (next.size <= SETTLED_IDS_MAX) break;
  }
  return next;
}

/** 追加换代失效标记并在超限时按插入序淘汰最旧条目（R3-P2-03）。 */
function addInvalidatedId(
  invalidatedIds: Set<string>,
  questionId: string,
): Set<string> {
  const next = new Set(invalidatedIds).add(questionId);
  if (next.size <= INVALIDATED_IDS_MAX) return next;
  for (const id of next) {
    next.delete(id);
    if (next.size <= INVALIDATED_IDS_MAX) break;
  }
  return next;
}

/** 记录某 chat 的换代标记（R4-P2-03 + R5-P2-02）：取 max（同一 chat 多次换代
 *  单调推进）；先删再插把该 chat 移到 Map 尾部（「最近换代」序）。超限从头部
 *  淘汰最久未换代的 chat（被淘汰的 chat 退回墓碑/快照序号门防线）。 */
function recordChatMark(
  marks: Map<string, number>,
  chatId: string,
  value: number,
): Map<string, number> {
  const next = new Map(marks);
  const merged = Math.max(next.get(chatId) ?? 0, value);
  next.delete(chatId);
  next.set(chatId, merged);
  while (next.size > CHAT_INVALIDATED_MAX) {
    const oldest = next.keys().next().value;
    if (oldest === undefined) break;
    next.delete(oldest);
  }
  return next;
}

/** 按会话清理 ask 状态（codex r2 P3-04 + R3-P2-03）：换代/删除会话时清其
 *  pending 条目，并把清掉的 id 记入**有界失效集**——同键重建后旧代卡片不得
 *  经由在途旧快照/重放 Pending 复活。墓碑**保留**（不再随换代删除）：墓碑是
 *  「该 id 已终态」的事实，删除会让在途 Settled 后的旧快照复活条目；容量由
 *  settledIds 的 FIFO 上限约束。 */
export function dropChatAsks(
  state: AskUserState,
  chatId: string,
  /** 换代时刻墙钟（`Date.now()`，调用方传入）：注册于其前的旧问题一律拦下。
   *  runtime 与 UI 同进程同钟，事件/快照项携带注册时刻（R4-P2-03）。 */
  nowMs: number,
): AskUserState {
  const map = Object.create(null) as PendingAskMap;
  let invalidatedIds = state.invalidatedIds;
  for (const [questionId, item] of Object.entries(state.map)) {
    if (item.chat_id === chatId) {
      invalidatedIds = addInvalidatedId(invalidatedIds, questionId);
      continue;
    }
    map[questionId] = item;
  }
  // 两道判据：① 墙钟（主判据——含换代时尚未观测到序号的延迟事件/快照）；
  // ② 已观测最大序号水位（钟异常时兜底）。换代后注册（时刻更晚/序号更大）
  // 的新问题照常进入。
  const watermark = Math.max(state.snapshotSeq ?? 0, state.lastSeq);
  const chatInvalidatedAt = recordChatMark(state.chatInvalidatedAt, chatId, watermark);
  const chatInvalidatedAtMs = recordChatMark(state.chatInvalidatedAtMs, chatId, nowMs);
  return {
    map,
    settledIds: state.settledIds,
    snapshotSeq: state.snapshotSeq,
    invalidatedIds,
    lastSeq: state.lastSeq,
    chatInvalidatedAt,
    chatInvalidatedAtMs,
  };
}

/** 事件增量（Pending 加 / Settled 删 + 墓碑）；返回原引用表示无变化。
 *  桥侧对账快照（R3-P2-02）不走这里——它必须经 mergeAskSnapshot 才能推进
 *  快照序号门。 */
export function applyAskEvent(
  state: AskUserState,
  event: AskUserEvent,
): AskUserState {
  if (event.kind === "snapshot") return state;
  if (event.kind === "pending") {
    if (!isInteractive(event.channel)) return state;
    // 终态后重放的 Pending 不复活（P1-14：乱序/重放序列不得残留墓碑条目）。
    if (state.settledIds.has(event.question_id)) return state;
    // 换代失效（R3-P2-03）：旧代清理过的 id 不因迟到事件/旧快照回流新会话。
    if (state.invalidatedIds.has(event.question_id)) return state;
    // R4-P2-03：每 chat 换代判据——墙钟主判据（注册时刻 ≤ 换代时刻 = 旧代，
    // 含换代时还不在 map 里、序号也未被观测过的延迟事件），序号水位兜底。
    const invalidatedAtMs = state.chatInvalidatedAtMs.get(event.chat_id);
    if (invalidatedAtMs !== undefined && event.created_at_ms <= invalidatedAtMs) {
      return state;
    }
    const invalidatedAt = state.chatInvalidatedAt.get(event.chat_id);
    if (invalidatedAt !== undefined && event.seq <= invalidatedAt) return state;
    // R3-P2-01：seq ≤ 最近全量快照序号的 Pending 已被该快照覆盖（注册表侧
    // 表变更与序号同锁对齐）——快照不含它 = 它在快照前已收口，不复活。
    if (state.snapshotSeq !== null && event.seq <= state.snapshotSeq) return state;
    if (state.map[event.question_id] !== undefined) return state;
    const map = Object.assign(
      Object.create(null) as PendingAskMap,
      state.map,
    );
    map[event.question_id] = {
      chat_id: event.chat_id,
      questions: event.questions,
      deadline_epoch_ms: event.deadline_epoch_ms,
      // 记录事件序号：快照合并据此保留「比快照新」的条目（P1-03）。
      lastSeq: event.seq,
    };
    return {
      map,
      settledIds: state.settledIds,
      snapshotSeq: state.snapshotSeq,
      invalidatedIds: state.invalidatedIds,
      lastSeq: Math.max(state.lastSeq, event.seq),
      chatInvalidatedAt: state.chatInvalidatedAt,
      chatInvalidatedAtMs: state.chatInvalidatedAtMs,
    };
  }
  // settled：终态是权威收口——条目移除并记墓碑（防在途快照复活）。
  // R5-P1-01：即使命中墓碑（重复/迟到的真实广播），也要推进观测序号——
  // 否则后续换代水位会用陈旧值，且本地 RPC 收口（不推进序号）不会污染全局。
  if (state.map[event.question_id] === undefined) {
    if (state.settledIds.has(event.question_id)) {
      if (event.seq <= state.lastSeq) return state;
      return {
        ...state,
        lastSeq: event.seq,
      };
    }
    return {
      map: state.map,
      settledIds: addSettledId(state.settledIds, event.question_id),
      snapshotSeq: state.snapshotSeq,
      invalidatedIds: state.invalidatedIds,
      lastSeq: Math.max(state.lastSeq, event.seq),
      chatInvalidatedAt: state.chatInvalidatedAt,
      chatInvalidatedAtMs: state.chatInvalidatedAtMs,
    };
  }
  const map = Object.assign(Object.create(null) as PendingAskMap, state.map);
  delete map[event.question_id];
  return {
    map,
    settledIds: addSettledId(state.settledIds, event.question_id),
    snapshotSeq: state.snapshotSeq,
    invalidatedIds: state.invalidatedIds,
    lastSeq: Math.max(state.lastSeq, event.seq),
    chatInvalidatedAt: state.chatInvalidatedAt,
    chatInvalidatedAtMs: state.chatInvalidatedAtMs,
  };
}

/** RPC 本地收口（R5-P1-01）：用户应答/校验失败的本地乐观结算——删卡 + 墓碑，
 *  **不推进注册表序号**（本地合成事件没有真实序号；曾经的 MAX_SAFE_INTEGER
 *  会经换代水位复制到所有会话、永久拒收新问题）。真实广播后到时命墓碑幂等，
 *  只推进观测序号。 */
export function settleAskLocal(
  state: AskUserState,
  questionId: string,
): AskUserState {
  const known = state.map[questionId] !== undefined;
  const tombstoned = state.settledIds.has(questionId);
  if (!known && tombstoned) return state;
  const map = Object.create(null) as PendingAskMap;
  for (const [id, item] of Object.entries(state.map)) {
    if (id !== questionId) map[id] = item;
  }
  return {
    map,
    settledIds: addSettledId(state.settledIds, questionId),
    snapshotSeq: state.snapshotSeq,
    invalidatedIds: state.invalidatedIds,
    lastSeq: state.lastSeq,
    chatInvalidatedAt: state.chatInvalidatedAt,
    chatInvalidatedAtMs: state.chatInvalidatedAtMs,
  };
}

/** 快照替换式合并（P1-14 + P1-03 序号修正 + R3-P2-01 快照序号门）：以快照为
 *  权威重建 desktop 条目集（跳过墓碑与换代失效集），**但保留 lastSeq >
 *  snapshotSeq 的事件条目**——它们是快照读取之后才发布的新 Pending，替换不得
 *  吞掉；其余不在快照中的条目（lastSeq ≤ snapshotSeq）是事件流丢包后的孤项，
 *  由快照清除。更旧的快照（seq ≤ 已合并的最新快照序号）拒收：它们不含其后
 *  事件/快照的事实，回放会把已清除的孤项复活。 */
export function mergeAskSnapshot(
  state: AskUserState,
  list: AskUserPendingItem[],
  snapshotSeq: number,
): AskUserState {
  if (state.snapshotSeq !== null && snapshotSeq <= state.snapshotSeq) return state;
  const map = Object.create(null) as PendingAskMap;
  for (const item of list) {
    if (!isInteractive(item.channel)) continue;
    if (state.settledIds.has(item.question_id)) continue;
    if (state.invalidatedIds.has(item.question_id)) continue;
    // R4-P2-03：每 chat 换代判据——墙钟主判据（快照项携带注册时刻，注册于
    // 换代前的属于旧代，含「换代前发起、换代后才返回」的延迟快照），
    // 注册序号水位兜底。
    const invalidatedAtMs = state.chatInvalidatedAtMs.get(item.chat_id);
    if (invalidatedAtMs !== undefined && (item.created_at_ms ?? 0) <= invalidatedAtMs) {
      continue;
    }
    const invalidatedAt = state.chatInvalidatedAt.get(item.chat_id);
    if (invalidatedAt !== undefined && item.seq <= invalidatedAt) continue;
    map[item.question_id] = {
      chat_id: item.chat_id,
      questions: item.questions,
      deadline_epoch_ms: item.deadline_epoch_ms,
      // 注册序号（R4-P2-03）；缺省（旧形态快照项）退回快照时刻。
      lastSeq: item.seq ?? snapshotSeq,
    };
  }
  // 快照读取之后到达的新 Pending（事件序号更大）原样保留。
  for (const [questionId, item] of Object.entries(state.map)) {
    if (map[questionId] !== undefined) continue;
    if (item.lastSeq > snapshotSeq) map[questionId] = item;
  }
  return {
    map,
    settledIds: state.settledIds,
    snapshotSeq,
    invalidatedIds: state.invalidatedIds,
    lastSeq: Math.max(state.lastSeq, snapshotSeq),
    chatInvalidatedAt: state.chatInvalidatedAt,
    chatInvalidatedAtMs: state.chatInvalidatedAtMs,
  };
}

/** 有 pending 提问的会话键集合（侧栏徽标）。 */
export function chatIdsWithPending(state: AskUserState): string[] {
  const ids = new Set<string>();
  for (const item of Object.values(state.map)) ids.add(item.chat_id);
  return [...ids];
}

/** 某会话的 pending 提问（chat 页面板；按 deadline 升序——先到先答）。 */
export function asksForChat(
  state: AskUserState,
  chatId: string,
): { questionId: string; item: PendingAskItem }[] {
  const list: { questionId: string; item: PendingAskItem }[] = [];
  for (const [questionId, item] of Object.entries(state.map)) {
    if (item.chat_id === chatId) list.push({ questionId, item });
  }
  list.sort((a, b) => a.item.deadline_epoch_ms - b.item.deadline_epoch_ms);
  return list;
}
