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
 *
 *  行身份（R11-P2-01 + R12-P2-01/02）：注册项/事件/快照都携带会话行 record_id。
 *  当前 chats 行身份未知或与条目不一致时，条目**不渲染、不可提交**，先进入
 *  parkedByRecord 候选；chats 列表确认当前行后由 reconcileChatRecordIds 判定：
 *  身份一致 → 投影回可见 map（这是新代自己的合法提问），不一致 → 丢弃（旧代）。
 */

import type { AskUserEvent, AskUserPendingItem } from "./api.ts";

/** 交互宿主渠道：与 runtime gate() 的白名单一致。 */
const INTERACTIVE_CHANNEL = "desktop";

const isInteractive = (channel: string | undefined): boolean =>
  channel === INTERACTIVE_CHANNEL;

export interface PendingAskItem {
  chat_id: string;
  /** 注册时的会话行身份（R11-P2-01）：与 chatRecordIds 比对，旧代提问拒收。 */
  record_id?: number | null;
  questions: AskUserPendingItem["questions"];
  deadline_epoch_ms: number;
  /** 该条目对应的注册表事件序号（快照合并据此保留「比快照新」的条目）。 */
  lastSeq: number;
  /** 候选来源（R12-P2-02）：true = 来自全量快照（权威）；false = 来自 Pending
   *  事件。仅 parkedByRecord 中的候选使用；投影回 map 后清除。 */
  fromSnapshot?: boolean;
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
  /** 每 chat 当前会话行身份（R11-P2-01）：chats 列表 refresh 时更新。
   *  事件/快照项携带注册时的 record_id——与当前行不一致 = 旧代提问，永久拒收。
   *  这是**不依赖有界水位表**的判据：容量淘汰与 WebView 重载（状态清空后
   *  先收到快照、后收到 chats 列表）都靠它兜底。 */
  chatRecordIds: Map<string, number>;
  /** 每 chat 历史最大已确认行号（R14-P2-03）：与 `chatRecordIds`（当前**可展示**
   *  身份，未确认时为缺席）分离——`dropChatAsks`/占位行只撤销展示资格，历史
   *  最大值保留，旧列表回包永远不会把确认过的行号降级重新采信。 */
  chatRecordMax: Map<string, number>;
  /** 行身份待定候选（R12-P2-02）：事件/快照项带 record_id 但当前行身份未知或
   *  与缓存不一致——不渲染、不可提交，暂存等待 chats 列表确认。reconcile 时
   *  身份与当前行一致的投影回 map（新代自己的合法提问，不受旧代墙钟/序号水位
   *  误杀）；不一致的丢弃（旧代）。 */
  parkedByRecord: PendingAskMap;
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
/** parkedByRecord 非快照候选容量上限（R12-P2-02 + R13-P3-02）：快照候选是
 *  权威活跃集（规模由后端全局 pending 上限约束），不在此淘汰；只对事件源
 *  候选按插入序淘汰最旧，避免候选积压无限增长。 */
const PARKED_BY_RECORD_MAX = 128;

export function emptyAskState(): AskUserState {
  return {
    map: Object.create(null) as PendingAskMap,
    settledIds: new Set(),
    snapshotSeq: null,
    invalidatedIds: new Set(),
    lastSeq: 0,
    chatInvalidatedAt: new Map(),
    chatInvalidatedAtMs: new Map(),
    chatRecordIds: new Map(),
    chatRecordMax: new Map(),
    parkedByRecord: Object.create(null) as PendingAskMap,
  };
}

/** 行身份判定（R12-P2-01/02）：
 *  - 条目/事件没有 record_id（旧形态、非桌面发送轮）→ 无法判定，按旧防线；
 *  - 当前 chats 列表尚未加载该会话（unknown）或与缓存不一致（mismatch）→
 *    **不直接放行也不直接丢弃**，暂存候选等列表确认；
 *  - 两侧相等 → 当前代（可渲染；免于旧代墙钟/序号水位误杀）。 */
type RecordDecision = "unbound" | "unknown" | "current" | "mismatch";

function recordDecision(
  state: AskUserState,
  chatId: string,
  recordId: number | null | undefined,
): RecordDecision {
  if (recordId === undefined || recordId === null) return "unbound";
  const current = state.chatRecordIds.get(chatId);
  if (current === undefined) return "unknown";
  return current === recordId ? "current" : "mismatch";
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

/** 观察到数值行身份时推进历史最大行号（R15-P3-03）：只更新 floor，不直接
 *  放行当前身份（当前身份仍以列表确认为准）；供 chatsRef/项目依赖与提交核对
 *  共用同一身份下限。 */
function advanceRecordMax(
  state: AskUserState,
  chatId: string,
  recordId: number | null | undefined,
): AskUserState {
  if (recordId === undefined || recordId === null) return state;
  const previous = state.chatRecordMax.get(chatId);
  if (previous !== undefined && recordId <= previous) return state;
  const next = new Map(state.chatRecordMax);
  next.set(chatId, recordId);
  return { ...state, chatRecordMax: next };
}

/** 把一条行身份待定候选放入 parked：
 *  - 序号更大 → 替换；同序号时**快照项优先于事件项**（R13-P2-01：事件先到、
 *    随后包含它的全量快照到达，必须把候选标记为权威快照来源，否则会被
 *    reconcile 误判为「已被快照覆盖且缺席」而丢弃）；
 *  - 容量只淘汰事件源候选（快照候选是权威活跃集，R13-P3-02）。 */
function parkInto(
  parked: PendingAskMap,
  questionId: string,
  item: PendingAskItem,
): PendingAskMap {
  const existing = parked[questionId];
  if (existing) {
    if (existing.lastSeq > item.lastSeq) return parked;
    if (existing.lastSeq === item.lastSeq) {
      // 快照项优先；同为事件项或已有快照项时保持现状。
      if (existing.fromSnapshot || !item.fromSnapshot) return parked;
    }
  }
  const next = Object.assign(Object.create(null) as PendingAskMap, parked);
  // R15-P3-02：同 id 冲突替换时保留快照来源（曾被权威快照确认过的条目不应
  // 因更高序号的事件候选覆盖而降级为事件候选、进而被容量淘汰误删）。
  next[questionId] = {
    ...item,
    fromSnapshot: item.fromSnapshot === true || existing?.fromSnapshot === true,
  };
  const eventCandidates = Object.keys(next).filter(
    (key) => next[key].fromSnapshot !== true,
  );
  while (eventCandidates.length > PARKED_BY_RECORD_MAX) {
    const oldest = eventCandidates.shift();
    if (oldest === undefined) break;
    delete next[oldest];
  }
  return next;
}

/** 从 parked 移除（无该 id 时返回原引用）。 */
function withoutParked(state: AskUserState, questionId: string): PendingAskMap {
  if (state.parkedByRecord[questionId] === undefined) return state.parkedByRecord;
  const next = Object.assign(Object.create(null) as PendingAskMap, state.parkedByRecord);
  delete next[questionId];
  return next;
}

/** 按会话清理 ask 状态（codex r2 P3-04 + R3-P2-03）：换代/删除会话时清其
 *  pending 条目，并把清掉的 id 记入**有界失效集**——同键重建后旧代卡片不得
 *  经由在途旧快照/重放 Pending 复活。墓碑**保留**（不再随换代删除）：墓碑是
 *  「该 id 已终态」的事实，删除会让在途 Settled 后的旧快照复活条目；容量由
 *  settledIds 的 FIFO 上限约束。
 *
 *  R12-P2-02：parked 候选不清——它们尚未渲染；下一次 reconcile 会按确认后的
 *  当前行身份决定投影（旧代行身份永不匹配 AUTOINCREMENT 新行）。
 *  R13-P2-03：同时**撤销该 chat 的已确认行身份**——换代后在列表重新确认前，
 *  任何旧代问题都不得按旧身份进入可见集合（新事件/快照会先进入隐藏候选）。 */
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
  const chatRecordIds = new Map(state.chatRecordIds);
  chatRecordIds.delete(chatId);
  return {
    map,
    settledIds: state.settledIds,
    snapshotSeq: state.snapshotSeq,
    invalidatedIds,
    lastSeq: state.lastSeq,
    chatInvalidatedAt,
    chatInvalidatedAtMs,
    chatRecordIds,
    chatRecordMax: state.chatRecordMax,
    parkedByRecord: state.parkedByRecord,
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
    // R15-P3-03：数值行身份推进历史最大行号（floor），可见性判定仍以列表确认
    // 为准；WebView 重载后快照/事件先到、首个列表陈旧时也能保住下限。
    state = advanceRecordMax(state, event.chat_id, event.record_id);
    // 终态后重放的 Pending 不复活（P1-14：乱序/重放序列不得残留墓碑条目）。
    if (state.settledIds.has(event.question_id)) return state;
    // 换代失效（R3-P2-03）：旧代清理过的 id 不因迟到事件/旧快照回流新会话。
    if (state.invalidatedIds.has(event.question_id)) return state;
    // R12-P2-01/02：行身份未知/与缓存不一致 → 暂存候选（不渲染、不可提交）。
    // 已被快照覆盖的事件若不在此后的快照里 = 已收口，候选无意义。
    const decision = recordDecision(state, event.chat_id, event.record_id);
    if (decision === "unknown" || decision === "mismatch") {
      if (state.snapshotSeq !== null && event.seq <= state.snapshotSeq) return state;
      return {
        ...state,
        parkedByRecord: parkInto(state.parkedByRecord, event.question_id, {
          chat_id: event.chat_id,
          record_id: event.record_id,
          questions: event.questions,
          deadline_epoch_ms: event.deadline_epoch_ms,
          lastSeq: event.seq,
          fromSnapshot: false,
        }),
        lastSeq: Math.max(state.lastSeq, event.seq),
      };
    }
    if (decision === "unbound") {
      // R4-P2-03：无行身份的旧形态走墙钟 + 序号水位（原有防线）。行身份与当前
      // 行一致的条目**免于**这两道旧代判据——它们证明条目属于当前代（R12-P2-02：
      // 换代检测滞后时，新代提问的注册时刻/序号可能早于 UI 记录的换代水位）。
      const invalidatedAtMs = state.chatInvalidatedAtMs.get(event.chat_id);
      if (invalidatedAtMs !== undefined && event.created_at_ms <= invalidatedAtMs) {
        return state;
      }
      const invalidatedAt = state.chatInvalidatedAt.get(event.chat_id);
      if (invalidatedAt !== undefined && event.seq <= invalidatedAt) return state;
    }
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
      record_id: event.record_id,
      questions: event.questions,
      deadline_epoch_ms: event.deadline_epoch_ms,
      // 记录事件序号：快照合并据此保留「比快照新」的条目（P1-03）。
      lastSeq: event.seq,
      fromSnapshot: false,
    };
    return {
      map,
      settledIds: state.settledIds,
      snapshotSeq: state.snapshotSeq,
      invalidatedIds: state.invalidatedIds,
      lastSeq: Math.max(state.lastSeq, event.seq),
      chatInvalidatedAt: state.chatInvalidatedAt,
      chatInvalidatedAtMs: state.chatInvalidatedAtMs,
      chatRecordIds: state.chatRecordIds,
      chatRecordMax: state.chatRecordMax,
      parkedByRecord: withoutParked(state, event.question_id),
    };
  }
  // settled：终态是权威收口——条目移除并记墓碑（防在途快照复活）。候选同样
  // 清掉（它可能随后被列表确认，但已终态）。
  // R5-P1-01：即使命中墓碑（重复/迟到的真实广播），也要推进观测序号——
  // 否则后续换代水位会用陈旧值，且本地 RPC 收口（不推进序号）不会污染全局。
  const parked = state.parkedByRecord[event.question_id];
  if (state.map[event.question_id] === undefined) {
    if (state.settledIds.has(event.question_id) && parked === undefined) {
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
      chatRecordIds: state.chatRecordIds,
      chatRecordMax: state.chatRecordMax,
      parkedByRecord: withoutParked(state, event.question_id),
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
    chatRecordIds: state.chatRecordIds,
    chatRecordMax: state.chatRecordMax,
    parkedByRecord: withoutParked(state, event.question_id),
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
  const pendingCandidate = state.parkedByRecord[questionId] !== undefined;
  const tombstoned = state.settledIds.has(questionId);
  if (!known && !pendingCandidate && tombstoned) return state;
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
    chatRecordIds: state.chatRecordIds,
    chatRecordMax: state.chatRecordMax,
    parkedByRecord: withoutParked(state, questionId),
  };
}

/** 快照替换式合并（P1-14 + P1-03 序号修正 + R3-P2-01 快照序号门）：以快照为
 *  权威重建 desktop 条目集（跳过墓碑与换代失效集），**但保留 lastSeq >
 *  snapshotSeq 的事件条目**——它们是快照读取之后才发布的新 Pending，替换不得
 *  吞掉；其余不在快照中的条目（lastSeq ≤ snapshotSeq）是事件流丢包后的孤项，
 *  由快照清除。更旧的快照（seq ≤ 已合并的最新快照序号）拒收：它们不含其后
 *  事件/快照的事实，回放会把已清除的孤项复活。
 *
 *  R12-P2-02：行身份未知/不一致的快照项不丢弃，进入 parked 候选——它们可能
 *  属于当前行（UI 缓存滞后）。候选随快照推进清理：不在新快照内且序号被覆盖
 *  = 已收口。 */
export function mergeAskSnapshot(
  state: AskUserState,
  list: AskUserPendingItem[],
  snapshotSeq: number,
): AskUserState {
  if (state.snapshotSeq !== null && snapshotSeq <= state.snapshotSeq) return state;
  const map = Object.create(null) as PendingAskMap;
  let parked = state.parkedByRecord;
  // R15-P3-03：快照里的数值行身份推进历史最大行号（floor），即使该条目本身
  // 因身份未知/不匹配被暂存或被过滤。
  let recordMax = state.chatRecordMax;
  const inSnapshot = new Set<string>();
  for (const item of list) {
    if (!isInteractive(item.channel)) continue;
    inSnapshot.add(item.question_id);
    if (typeof item.record_id === "number") {
      const previous = recordMax.get(item.chat_id);
      if (previous === undefined || item.record_id > previous) {
        recordMax = new Map(recordMax);
        recordMax.set(item.chat_id, item.record_id);
      }
    }
    if (state.settledIds.has(item.question_id)) continue;
    if (state.invalidatedIds.has(item.question_id)) continue;
    const candidate: PendingAskItem = {
      chat_id: item.chat_id,
      record_id: item.record_id,
      questions: item.questions,
      deadline_epoch_ms: item.deadline_epoch_ms,
      // 注册序号（R4-P2-03）；缺省（旧形态快照项）退回快照时刻。
      lastSeq: item.seq ?? snapshotSeq,
      fromSnapshot: true,
    };
    const decision = recordDecision(state, item.chat_id, item.record_id);
    if (decision === "unknown" || decision === "mismatch") {
      parked = parkInto(parked, item.question_id, candidate);
      continue;
    }
    if (decision === "unbound") {
      // R4-P2-03：无行身份的旧形态走墙钟 + 序号水位（原有防线）。
      const invalidatedAtMs = state.chatInvalidatedAtMs.get(item.chat_id);
      if (invalidatedAtMs !== undefined && (item.created_at_ms ?? 0) <= invalidatedAtMs) {
        continue;
      }
      const invalidatedAt = state.chatInvalidatedAt.get(item.chat_id);
      if (invalidatedAt !== undefined && item.seq <= invalidatedAt) continue;
    }
    map[item.question_id] = {
      chat_id: candidate.chat_id,
      record_id: candidate.record_id,
      questions: candidate.questions,
      deadline_epoch_ms: candidate.deadline_epoch_ms,
      lastSeq: candidate.lastSeq,
      // 保留来源（R14-P3-01）：可见项被撤回隐藏时按快照源豁免事件候选容量。
      fromSnapshot: true,
    };
  }
  // 候选过期清理（R12-P2-02）：序号已被本次快照覆盖、且不在本次快照里的
  // 候选——若来自更早的快照（或事件），说明它在快照前已收口，不再恢复。
  let parkedChanged = false;
  const pruned = Object.create(null) as PendingAskMap;
  for (const [questionId, item] of Object.entries(parked)) {
    if (item.lastSeq <= snapshotSeq && !inSnapshot.has(questionId)) {
      parkedChanged = true;
      continue;
    }
    pruned[questionId] = item;
  }
  if (parkedChanged) parked = pruned;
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
    chatRecordIds: state.chatRecordIds,
    chatRecordMax: recordMax,
    parkedByRecord: parked,
  };
}

/** 会话列表刷新时同步「当前行身份」：剔除确认属于旧代的可见条目，并把行身份
 *  待定候选按确认后的当前行重投影/丢弃（R11-P2-01 + R12-P2-02）。
 *  场景：WebView 重载后快照先到（当前行未知）、或 UI 缓存落后于 runtime 的新代
 *  提问；chats 列表到达后在这里判定。返回值引用不变 = 无变化。 */
export function reconcileChatRecordIds(
  state: AskUserState,
  rows: ReadonlyArray<{ chat_id: string; record_id?: number }>,
): AskUserState {
  const next = new Map<string, number>();
  const nextMax = new Map(state.chatRecordMax);
  for (const row of rows) {
    if (typeof row.record_id !== "number") continue;
    const knownMax = state.chatRecordMax.get(row.chat_id);
    // R14-P2-03：rowid 为 AUTOINCREMENT（单调且不复用）。历史最大值独立保留
    //（`chatRecordMax` 不随 drop/占位撤销）——旧列表回包永远不能把确认过的
    // 行号降级重新采信；当前可展示身份取「历史最大」。
    const confirmed =
      knownMax !== undefined && row.record_id < knownMax ? knownMax : row.record_id;
    nextMax.set(row.chat_id, confirmed);
    next.set(row.chat_id, confirmed);
  }
  let versionsChanged = next.size !== state.chatRecordIds.size;
  if (!versionsChanged) {
    for (const [chatId, version] of next) {
      if (state.chatRecordIds.get(chatId) !== version) {
        versionsChanged = true;
        break;
      }
    }
  }
  // 1) 可见条目：行身份退回未知（占位行/列表暂时缺失）→ 撤回隐藏候选，
  //    不渲染、不可提交（R13-P2-03）；确认不一致 → 移出可见集合（已确认旧代，
  //    rowid 不复用，永不投影）。撤回时保留来源（R14-P3-01）。
  const map = Object.create(null) as PendingAskMap;
  let mapChanged = false;
  let parked = state.parkedByRecord;
  let parkedChanged = false;
  for (const [questionId, item] of Object.entries(state.map)) {
    const current = next.get(item.chat_id);
    const bound = item.record_id !== undefined && item.record_id !== null;
    if (bound && current === undefined) {
      parked = parkInto(parked, questionId, item);
      parkedChanged = true;
      mapChanged = true;
      continue;
    }
    if (bound && current !== undefined && current !== item.record_id) {
      mapChanged = true;
      continue;
    }
    map[questionId] = item;
  }
  // 2) 候选：当前行确认且一致 → 投影回可见集合（新代自己的提问，免于旧代
  //    墙钟/序号水位误杀）。不一致或仍未知 → **继续隐藏**，不据此丢弃——列表
  //    回包可能早于候选产生（R13-P2-02 的旧列表竞态）；rowid 不复用，隐藏
  //    候选不会投影到其它代，最终由 Settled / 快照缺席清理。
  const nextParked = Object.create(null) as PendingAskMap;
  let candidatesChanged = false;
  for (const [questionId, item] of Object.entries(parked)) {
    const current = next.get(item.chat_id);
    if (current === undefined || item.record_id !== current) {
      nextParked[questionId] = item;
      continue;
    }
    if (state.settledIds.has(questionId) || state.invalidatedIds.has(questionId)) {
      candidatesChanged = true;
      continue;
    }
    if (map[questionId] === undefined) {
      map[questionId] = {
        chat_id: item.chat_id,
        record_id: item.record_id,
        questions: item.questions,
        deadline_epoch_ms: item.deadline_epoch_ms,
        lastSeq: item.lastSeq,
        // 保留来源（R14-P3-01）：再次撤回时仍按快照源豁免容量淘汰。
        fromSnapshot: item.fromSnapshot,
      };
      mapChanged = true;
    }
    candidatesChanged = true; // 已投影/去重：移出候选
  }
  let maxChanged = nextMax.size !== state.chatRecordMax.size;
  if (!maxChanged) {
    for (const [chatId, value] of nextMax) {
      if (state.chatRecordMax.get(chatId) !== value) {
        maxChanged = true;
        break;
      }
    }
  }
  if (
    !versionsChanged &&
    !maxChanged &&
    !mapChanged &&
    !parkedChanged &&
    !candidatesChanged
  ) {
    return state;
  }
  return {
    ...state,
    map: mapChanged ? map : state.map,
    parkedByRecord:
      parkedChanged || candidatesChanged ? nextParked : state.parkedByRecord,
    chatRecordIds: next,
    chatRecordMax: nextMax,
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
