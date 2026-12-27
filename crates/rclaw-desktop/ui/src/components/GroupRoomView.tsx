import { HistoryChange, displayedText, useHistoryChanges } from "./HistoryChanges";
/** 群聊房间视图：转录 + 活动流 + 输入框（@mention 芯片插入）。
 *
 * 从 BotsPanel 抽出：设置里的「智能体」管理与 App 级群聊前景共用同一个房间视图。
 */
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { api, effortLabel, type BotEntry, type GroupLine, type GroupRoom, type LlmState, type WebVendorDto } from "../lib/api";
import ScrollingTitle from "./ScrollingTitle";
import ModelThinkingPicker from "./ModelThinkingPicker";

const PANEL =
  "flex h-full min-h-0 flex-col overflow-hidden rounded-xl border border-[#2a2f3a] bg-[#161a22]";
const BTN =
  "rounded-lg border border-[#2a2f3a] bg-[#1a1f29] px-3 py-1.5 text-xs text-gray-300 transition hover:border-indigo-500/50 hover:text-indigo-200 disabled:cursor-not-allowed disabled:opacity-40";
const BTN_PRIMARY =
  "rounded-lg bg-indigo-500/80 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:cursor-not-allowed disabled:opacity-40";
const INPUT =
  "w-full rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 py-1.5 text-xs text-gray-200 outline-none transition focus:border-indigo-500/60";

function sortUniqueLines(lines: GroupLine[]): GroupLine[] {
  const bySeq = new Map<number, GroupLine>();
  for (const line of lines) bySeq.set(line.seq, line);
  return Array.from(bySeq.values()).sort((a, b) => a.seq - b.seq);
}

function gapNextSeq(lines: GroupLine[]): { target: number; from: number; to: number } | null {
  for (let i = 1; i < lines.length; i++) {
    if (lines[i].seq > lines[i - 1].seq + 1) {
      return { target: lines[i].seq, from: lines[i - 1].seq + 1, to: lines[i].seq - 1 };
    }
  }
  return null;
}

function activeGapInfo(
  lines: GroupLine[],
  skipped: Set<number>,
): { target: number; from: number; to: number } | null {
  for (let i = 1; i < lines.length; i++) {
    if (
      lines[i].seq > lines[i - 1].seq + 1 &&
      !skipped.has(lines[i].seq)
    ) {
      return {
        target: lines[i].seq,
        from: lines[i - 1].seq + 1,
        to: lines[i].seq - 1,
      };
    }
  }
  return null;
}

const ACTIVITY_LABEL: Record<string, string> = {
  queued: "已受理",
  working: "思考中",
  passed: "弃权 (pass)",
  settled: "已收敛",
  capped: "达到上限",
  failed: "失败",
  timeout: "超时",
  cancelled: "已取消",
};

/** 群聊房间视图：转录 + 活动流 + 输入框（@mention 芯片插入）。 */
export default function GroupRoomView({
  id,
  bots,
  titleScroll,
  nameOverride,
  onError,
  onClose,
}: {
  id: string;
  bots: BotEntry[];
  /** 长群名是否滚动显示（设置 → 通用与外观，与侧栏同一开关）。 */
  titleScroll: boolean;
  /** 顶栏房间名的 App 侧覆盖（2026-12-09 问题 1）：侧栏 ⋯ 改名成功后
   *  App 刷新 rooms 快照，本 prop 随即带上新名——顶栏即时跟随，不为一个
   *  标题重拉整份历史。App 尚未列出该房间时回落本页自己的快照名。 */
  nameOverride?: string;
  onError: (msg: string | null) => void;
  onClose: () => void;
}) {
  const [room, setRoom] = useState<GroupRoom | null>(null);
  const [failed, setFailed] = useState(false);
  const [text, setText] = useState("");
  const transcriptRef = useRef<HTMLDivElement>(null);
  // 群聊历史向前翻页（docs/chat-history-replay.md）：归档旧行（按 seq 升序前插）
  // + 分页元信息。房间实例变化（删除重建）时清空，不串旧实例记录。
  const [olderLines, setOlderLines] = useState<GroupLine[]>([]);
  const [hasOlder, setHasOlder] = useState(false);
  const [retainedFrom, setRetainedFrom] = useState(0);
  const [archiveError, setArchiveError] = useState<string | null>(null);
  const roomRef = useRef<GroupRoom | null>(null);
  roomRef.current = room;
  const [olderLoading, setOlderLoading] = useState(false);
  const instanceIdRef = useRef<string | null>(null);
  // 已确认无法恢复的缺口右边界 seq：不再反复请求同一缺失区间，允许越过缺口继续
  // 向前分页。实例更换时重置。
  const skippedGapTargetsRef = useRef<Set<number>>(new Set());
  // 服务端/页面已确认没有更早可恢复历史（无进展翻页）后终止循环，避免沿用
  // 旧 retained_from 重新推导出 hasOlder=true。
  const olderExhaustedRef = useRef(false);
  const olderPrevHeightRef = useRef<{
    scrollHeight: number;
    scrollTop: number;
  } | null>(null);
  // 群房间的模型选择：每个成员的实际轮次是独立的 grp-<gid>-<member> 会话，
  // 这里按成员分别读写同一个会话级选择器。
  const [modelMember, setModelMember] = useState("");
  const [summaryMember, setSummaryMember] = useState("");
  const [summarizing, setSummarizing] = useState(false);
  const [membersOpen, setMembersOpen] = useState(false);
  const [webVendors, setWebVendors] = useState<WebVendorDto[]>([]);
  const [llm, setLlm] = useState<{ chatId: string; state: LlmState } | null>(null);
  const llmSeq = useRef(0);
  const llmRevision = useRef(0);
  const memberChatId =
    room && room.id === id && room.members.includes(modelMember)
      ? `grp-${id}-${modelMember}`
      : "";
  const activeMemberRef = useRef(memberChatId);
  activeMemberRef.current = memberChatId;
  const memberGen = useRef(0);
  const refreshSeq = useRef(0);
  const idRef = useRef(id);
  idRef.current = id;

  const acceptRoomSnapshot = useCallback(
    (
      prev: GroupRoom | null,
      next: GroupRoom,
      allowInstanceChange: boolean,
    ): GroupRoom => {
      if (!prev) return next;
      const prevInst = prev.instance_id ?? "";
      const nextInst = next.instance_id ?? "";
      if (prevInst !== nextInst) {
        return allowInstanceChange ? next : prev;
      }
      const prevVer = prev.version ?? 0;
      const nextVer = next.version ?? 0;
      return nextVer < prevVer ? prev : next;
    },
    [],
  );

  const refresh = useCallback(async () => {
    const seq = ++refreshSeq.current;
    try {
      const next = await api.groupHistory(id);
      // 并发/跨房间刷新按发起序号丢弃过期响应；同实例的旧版本快照也不得回滚。
      if (seq !== refreshSeq.current || idRef.current !== id) return;
      setRoom((prev) => acceptRoomSnapshot(prev, next, true));
      setFailed(false);
    } catch (e) {
      if (seq !== refreshSeq.current || idRef.current !== id) return;
      // 首次加载失败必须可感知：room 保持 null 时界面只会停在「加载中」，
      // 记录失败态给出重试入口（运行期刷新失败仍走父级 toast）。
      setFailed((prev) => prev || roomRef.current === null);
      onError(String(e));
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [id, onError, acceptRoomSnapshot]);

  useEffect(() => {
    void refresh();
    const sync = api.onSync((event) => {
      if (event.kind === "reload" && event.what === "groups") void refresh();
    });
    const un = api.onGroup((payload) => {
      if (payload.id === id) void refresh();
    });
    return () => {
      void un.then((fn) => fn());
      void sync.then((fn) => fn());
    };
  }, [id, refresh]);

  // 同实例刷新时跟踪房间窗口：热窗口前进时把被移出窗口的旧行并回 olderLines
  // （按 seq 合并保留已加载页），不能清空旧页——否则用户已翻出的归档历史会消失；
  // 缺口由这些“刚被移出热窗口的行”和后续翻页补齐。
  const roomOldestRef = useRef(0);
  const olderLinesRef = useRef<GroupLine[]>([]);
  olderLinesRef.current = olderLines;
  const prevRoomLinesRef = useRef<GroupLine[]>([]);
  useLayoutEffect(() => {
    if (!room) return;
    const instance = room.instance_id ?? "";
    const roomOldest = room.lines[0]?.seq ?? 0;
    if (instanceIdRef.current !== instance) {
      instanceIdRef.current = instance;
      skippedGapTargetsRef.current = new Set();
      olderPrevHeightRef.current = null;
      setOlderLoading(false);
      olderExhaustedRef.current = false;
      olderLinesRef.current = [];
      setOlderLines([]);
      setHasOlder(!!room.has_older);
      setRetainedFrom(room.retained_from ?? 0);
      setArchiveError(room.archive_error ?? null);
      roomOldestRef.current = roomOldest;
      prevRoomLinesRef.current = room.lines;
      return;
    }
    const prevOldest = roomOldestRef.current;
    let merged = olderLinesRef.current;
    if (roomOldest > prevOldest && prevOldest > 0) {
      const bySeq = new Map<number, GroupLine>();
      for (const line of merged) bySeq.set(line.seq, line);
      for (const line of prevRoomLinesRef.current) {
        if (line.seq < roomOldest && !bySeq.has(line.seq)) {
          bySeq.set(line.seq, line);
        }
      }
      merged = Array.from(bySeq.values()).sort((a, b) => a.seq - b.seq);
      olderLinesRef.current = merged;
      setOlderLines(merged);
    }
    const retained = room.retained_from ?? 0;
    const combined = sortUniqueLines([...merged, ...room.lines]);
    const oldestLoaded = combined[0]?.seq ?? roomOldest;
    const gap = activeGapInfo(combined, skippedGapTargetsRef.current) !== null;
    const serverHasOlder = !!room.has_older;
    setHasOlder(
      gap ||
        (!olderExhaustedRef.current &&
          (retained > 0 && oldestLoaded > 0
            ? serverHasOlder && oldestLoaded > retained
            : serverHasOlder)),
    );
    if (retained > 0) setRetainedFrom(retained);
    setArchiveError(room.archive_error ?? null);
    roomOldestRef.current = roomOldest;
    prevRoomLinesRef.current = room.lines;
  }, [room]);

  const history = useHistoryChanges(room?.id ?? "", room?.instance_id ?? "");
  const displayLines = useMemo(() => {
    if (!room) return [] as GroupLine[];
    if (instanceIdRef.current !== (room.instance_id ?? "")) return room.lines;
    return sortUniqueLines([...olderLines, ...room.lines]);
  }, [olderLines, room]);

  const loadOlder = async () => {
    if (!room || olderLoading) return;
    const instance = room.instance_id ?? "";
    const loaded = sortUniqueLines([...olderLinesRef.current, ...room.lines]);
    // 热窗口跳变可能在已加载页与热窗口之间留下缺口：优先从缺口右边界向前
    // 取缺失区间，而不是只看最老 seq 导致缺口永远补不上、还误报历史完整。
    const skippedGaps = skippedGapTargetsRef.current;
    const isCurrent = () =>
      idRef.current === id && instanceIdRef.current === instance && skippedGapTargetsRef.current === skippedGaps;
    const gapInfo = activeGapInfo(loaded, skippedGaps);
    // 已在最老边界穷尽时仍要允许补缺口：后续热窗口跳变可能新暴露中部缺口
    // （上方 effect 已按 gap 置 hasOlder=true），只有既穷尽又无活跃缺口才返回。
    if (olderExhaustedRef.current && gapInfo === null) return;
    const gapTarget = gapInfo?.target ?? null;
    const before = gapTarget ?? loaded[0]?.seq ?? 0;
    if (before <= 0) {
      olderExhaustedRef.current = true;
      setHasOlder(false);
      return;
    }
    // 独立记录派发时的热窗口边界：翻到更早分页时 before 已进入归档区间，
    // 不能用它判断热窗口是否前进（第九百行左右会被误判并发变化而丢弃分页）。
    const hotOldestAtDispatch = room.lines[0]?.seq ?? 0;
    setOlderLoading(true);
    try {
      let page = await api.groupHistoryBefore(id, instance, before, 200);
      if (!isCurrent()) return;
      const additional: GroupLine[] = [...page.lines];
      // 只有热窗口边界相对派发时前进了才算并发推进（从当前边界重取，补齐缺口）；
      // 普通归档翻页 before 本来就小于热窗口，不得当成并发变化。两次结果都保留，
      // 不能丢弃第一次取回的更早页。
      const currentOldest = roomRef.current?.lines[0]?.seq ?? 0;
      const windowAdvanced =
        hotOldestAtDispatch > 0 && currentOldest > hotOldestAtDispatch;
      if (windowAdvanced) {
        const gapPage = await api.groupHistoryBefore(id, instance, currentOldest, 200);
        if (!isCurrent()) return;
        additional.push(...gapPage.lines);
        page = gapPage;
      }
      // 合并到已加载旧页（按 seq 保序去重），绝不在热窗口前进时清掉先前加载的页。
      const previousCount = olderLinesRef.current.length;
      const merged = sortUniqueLines([...olderLinesRef.current, ...additional]);
      const added = merged.length - previousCount;
      // 响应有效且即将插入时才记录基线，等待期间热窗口可能已经滚动。
    const el = transcriptRef.current;
    olderPrevHeightRef.current = el && added > 0
      ? { scrollHeight: el.scrollHeight, scrollTop: el.scrollTop }
      : null;
    olderLinesRef.current = merged;
      setOlderLines(merged);
      const retained = page.retained_from ?? 0;
      setRetainedFrom(retained);
      const combined = sortUniqueLines([...(roomRef.current?.lines ?? room.lines), ...merged]);
      const oldestLoaded = combined[0]?.seq ?? 0;
      const pageHasOlder = page.has_older === true;
      let nextHasOlder: boolean;
      if (added === 0 && gapTarget === null) {
        // 空页/全重复页或无更早标记：没有取得任何进展就终止，绝不按旧
        // retained_from 或重复请求重新推导 hasOlder=true 形成死循环。
        nextHasOlder = false;
      } else {
        if (added === 0) {
          // 服务端对缺失归档段无进展：记录该缺口不可恢复，不再反复请求；下一次
          // 翻页从当前最老已加载行继续向前，绝不让 hasOlder 永远卡住。
          skippedGaps.add(gapTarget as number);
          const detail = gapInfo
            ? `seq ${gapInfo.from}–${gapInfo.to}`
            : `seq ${gapTarget} 之前`;
          setArchiveError(`历史归档存在缺失区间（${detail}），无法恢复；已跳过该缺口`);
        } else {
          setArchiveError(null);
        }
        const gap = activeGapInfo(combined, skippedGaps) !== null;
        nextHasOlder =
          gap ||
          (pageHasOlder &&
            (retained > 0 && oldestLoaded > 0
              ? oldestLoaded > retained
              : added > 0 || pageHasOlder));
      }
      if (!nextHasOlder) olderExhaustedRef.current = true;
      setHasOlder(nextHasOlder);
    } catch (e) {
      if (isCurrent()) {
        olderPrevHeightRef.current = null;
        onError(String(e));
      }
    } finally {
      if (isCurrent()) setOlderLoading(false);
    }
  };

  useLayoutEffect(() => {
    const pending = olderPrevHeightRef.current;
    if (!pending) return;
    olderPrevHeightRef.current = null;
    const el = transcriptRef.current;
    if (!el) return;
    const delta = el.scrollHeight - pending.scrollHeight;
    if (delta > 0) el.scrollTop = pending.scrollTop + delta;
  }, [olderLines]);

  useEffect(() => {
    if (!room) return;
    if (!room.members.includes(modelMember)) {
      setModelMember(room.members[0] ?? "");
    }
  }, [room, modelMember]);

  const allMembers = room
    ? [
        ...room.members.map((member) => ({
          id: `bot:${member}`,
          label: `@${member}`,
        })),
        ...(room.web_members ?? []).map((member) => ({
          id: `web:${member.model}`,
          label: member.label,
        })),
      ]
    : [];
  useEffect(() => {
    if (!room) return;
    if (!allMembers.some((member) => member.id === summaryMember)) {
      setSummaryMember(allMembers[0]?.id ?? "");
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [room]);

  useEffect(() => {
    if (!membersOpen || webVendors.length > 0) return;
    void api
      .webVendors()
      .then(setWebVendors)
      .catch(() => undefined);
  }, [membersOpen, webVendors.length]);

  const updateWebMember = async (
    model: string,
    patch: { effort?: string | null; search?: boolean; label?: string },
  ) => {
    if (!room) return;
    try {
      const next = await api.groupUpdateWebMember(
        room.id,
        model,
        patch.effort === undefined ? undefined : patch.effort,
        patch.search,
        patch.label,
      );
      setRoom((prev) => acceptRoomSnapshot(prev, next, false));
    } catch (error) {
      onError(String(error));
    }
  };

  const summarize = async () => {
    if (!room || !summaryMember || summarizing) return;
    setSummarizing(true);
    try {
      await api.groupSummarize(room.id, summaryMember);
    } catch (error) {
      const text = String(error);
      // 免费模型成员首次外发需要按用途（summary）确认：预览→确认→重试一次。
      const member = (room.web_members ?? []).find(
        (item) => `web:${item.model}` === summaryMember,
      );
      if (text.includes("请先确认向该厂商外发总结内容") && member) {
        try {
          const preview = await api.groupEgressPreview(
            room.id,
            member.vendor,
            "summary",
            // 总结：三处调用传同一个冻结席 ID（R3 P1-02）。
            undefined,
            summaryMember,
          );
          if (
            window.confirm(
              `将把本房间 ${preview.messages} 条讨论（约 ${preview.chars} 字）作为总结输入发送给 ${preview.vendor_label}。免费产品可能留存请求内容，继续？`,
            )
          ) {
            await api.groupConfirmWebEgress(
              room.id,
              member.vendor,
              preview.preview_id,
              "summary",
              undefined,
              summaryMember,
            );
            await api.groupSummarize(room.id, summaryMember);
            return;
          }
          return;
        } catch (retryError) {
          onError(String(retryError));
          return;
        }
      }
      onError(text);
    } finally {
      setSummarizing(false);
    }
  };

  const applyLlm = useCallback((chatId: string, next: LlmState) => {
    if (chatId !== activeMemberRef.current) return;
    if (next.revision < llmRevision.current) return;
    llmRevision.current = next.revision;
    setLlm({ chatId, state: next });
  }, []);
  const refreshLlm = useCallback(() => {
    if (!memberChatId || activeMemberRef.current !== memberChatId) {
      setLlm(null);
      return;
    }
    const gen = memberGen.current;
    const seq = ++llmSeq.current;
    api
      .chatLlmState(memberChatId)
      .then((next) => {
        if (
          gen === memberGen.current &&
          seq === llmSeq.current &&
          activeMemberRef.current === memberChatId
        ) {
          applyLlm(memberChatId, next);
        }
      })
      .catch(() => {
        /* 保留最近一次有效快照 */
      });
  }, [applyLlm, memberChatId]);
  useEffect(() => {
    memberGen.current += 1;
    llmSeq.current += 1;
    llmRevision.current = 0;
    setLlm(null);
    void refreshLlm();
  }, [memberChatId, refreshLlm]);
  useEffect(
    () => () => {
      memberGen.current += 1;
      llmSeq.current += 1;
    },
    [],
  );
  useEffect(() => {
    if (!memberChatId) return;
    let active = true;
    const pending = api.onLlmStateChanged((payload) => {
      if (
        active &&
        activeMemberRef.current === memberChatId &&
        payload.chat_id === memberChatId
      ) {
        applyLlm(memberChatId, payload.state);
      }
    });
    // 订阅完成后再补读一次：首读与订阅建立之间的提交不会漏收。
    void pending.then((unlisten) => {
      if (!active) {
        unlisten();
        return;
      }
      void refreshLlm();
    });
    return () => {
      active = false;
      void pending.then((unlisten) => unlisten());
    };
  }, [applyLlm, memberChatId, refreshLlm]);

  // 自动跟随只在「新消息 seq 增长」且用户原本就在底部附近时发生；活动流/热窗口
  // 等长替换不再把正在读旧消息的用户强行拉回底部，数组满后新消息也能触发跟随。
  const newestSeq = useMemo(() => {
    if (!room) return 0;
    return room.lines.reduce((max, line) => Math.max(max, line.seq), 0);
  }, [room]);
  const nearBottomRef = useRef(true);
  const lastFollowedRef = useRef<{ instance: string; seq: number } | null>(null);
  useEffect(() => {
    const el = transcriptRef.current;
    if (!el || !room) return;
    const instance = room.instance_id ?? "";
    const prev = lastFollowedRef.current;
    lastFollowedRef.current = { instance, seq: newestSeq };
    if (!prev || prev.instance !== instance) {
      el.scrollTop = el.scrollHeight;
      nearBottomRef.current = true;
      return;
    }
    if (newestSeq > prev.seq && nearBottomRef.current) {
      el.scrollTop = el.scrollHeight;
    }
  }, [newestSeq, room?.instance_id]);

  const send = useCallback(async () => {
    const body = text.trim();
    if (!body || room?.running) return;
    try {
      await api.groupSend(id, body);
      // 回执到达时编辑器可能已输入下一条（R19-17）：只在仍是本次正文时清空。
      setText((current) => (current.trim() === body ? "" : current));
    } catch (e) {
      const message = String(e);
      const confirmNeed = /NEED_EGRESS_CONFIRM:([a-z0-9_,\-]+)/.exec(message);
      if (!confirmNeed) {
        // 失败（如仍有编排在跑）时保留输入，用户不必重敲。
        onError(message);
        return;
      }
      // 首发确认绑定「这一条拟发正文」（R6）：逐厂商预览、确认后用同一条正文重发。
      try {
        for (const vendor of confirmNeed[1].split(",")) {
          const member = (room?.web_members ?? []).find(
            (item) => item.vendor === vendor,
          );
          const preview = await api.groupEgressPreview(id, vendor, "member", body);
          if (
            !window.confirm(
              // r10-P2：计数=各席投影保留范围的**最大值**（同意书按任何一席
              // 的实际上界承诺）；chars 是总输入（含席位指令与本条消息）。
              `将向 ${preview.vendor_label}（${member?.label ?? vendor}）发送：本房间至多 ${preview.messages} 条历史、连同本条消息合计至多约 ${preview.chars} 字（各席因名称长度略有差异）。免费产品可能留存请求内容，继续？`,
            )
          ) {
            return;
          }
          await api.groupConfirmWebEgress(
            id,
            vendor,
            preview.preview_id,
            "member",
            body,
          );
        }
        await api.groupSend(id, body);
        // R16-07/P2：函数式更新读取**当时**的编辑器内容——闭包里的 text 在
        // await 之后仍是旧值，比较恒成立。
        setText((current) => (current.trim() === body ? "" : current));
      } catch (retryError) {
        onError(String(retryError));
      }
    }
  }, [text, room, id, onError]);

  if (!room) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 text-sm text-gray-500">
        {failed ? "群聊加载失败" : "加载中…"}
        <div className="flex gap-2">
          {failed && (
            <button
              onClick={() => void refresh()}
              className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 transition hover:text-gray-100"
            >
              重试
            </button>
          )}
          <button
            onClick={onClose}
            className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 transition hover:text-gray-100"
          >
            返回列表
          </button>
        </div>
      </div>
    );
  }

  const titleOf = (name: string) =>
    bots.find((b) => b.name === name)?.title ?? name;

  return (
    <div className={`${PANEL} p-0`}>
      <div className="flex items-center justify-between border-b border-[#2a2f3a] px-4 py-2">
        <div className="flex min-w-0 items-center gap-1">
          <button
            onClick={onClose}
            title="返回列表"
            aria-label="返回群列表"
            className="mr-1 flex h-7 w-7 shrink-0 items-center justify-center rounded-lg text-gray-400 transition hover:bg-[#1a2030] hover:text-gray-100"
          >
            ←
          </button>
          <div className="min-w-0">
          <div className="flex min-w-0 items-center gap-1 text-sm font-medium text-gray-100">
            <span className="shrink-0">👥</span>
            <ScrollingTitle
              text={nameOverride || room.name}
              enabled={titleScroll}
              className="min-w-0 flex-1"
            />
            {room.running && (
              <span className="shrink-0 text-xs text-emerald-400">编排进行中…</span>
            )}
          </div>
          <div className="truncate text-[11px] text-gray-500">
            {[
              ...room.members.map((m) => `@${m}`),
              ...(room.web_members ?? []).map((member) => member.label),
            ].join("  ")}
          </div>
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          <select
            value={summaryMember}
            onChange={(e) => setSummaryMember(e.target.value)}
            className="rounded-lg border border-[#2a2f3a] bg-[#1a1f29] px-1.5 py-1 text-[10px] text-gray-300 outline-none"
            aria-label="选择要总结的群成员"
          >
            {allMembers.map((member) => (
              <option key={member.id} value={member.id}>
                {member.label}
              </option>
            ))}
          </select>
          <button
            type="button"
            disabled={!summaryMember || summarizing || room.running}
            onClick={() => void summarize()}
            className="rounded-lg border border-indigo-400/40 px-2 py-1 text-[10px] text-indigo-200 transition hover:bg-indigo-500/10 disabled:cursor-not-allowed disabled:opacity-40"
            title="让该成员对房间讨论做一次总结发言"
          >
            {summarizing ? "总结中…" : "总结"}
          </button>
          <button
            type="button"
            onClick={() => setMembersOpen((open) => !open)}
            className="rounded-lg border border-[#2a2f3a] px-2 py-1 text-[10px] text-gray-300 transition hover:bg-[#1a2030]"
            title="设置免费模型成员的档位/搜索/显示名"
          >
            成员设置
          </button>
          <select
            value={modelMember}
            onChange={(e) => setModelMember(e.target.value)}
            className="rounded-lg border border-[#2a2f3a] bg-[#1a1f29] px-1.5 py-1 text-[10px] text-gray-300 outline-none"
            aria-label="选择要设置模型的群成员"
          >
            {room.members.map((m) => (
              <option key={m} value={m}>
                @{m}
              </option>
            ))}
          </select>
          {llm && llm.chatId === memberChatId && (
            <ModelThinkingPicker
              key={memberChatId}
              state={llm.state}
              busy={room.running}
              compact={false}
              onOpen={refreshLlm}
              onModelSelect={async (model, expected) => {
                const gen = memberGen.current;
                const chat = memberChatId;
                try {
                  const next = await api.chatSetModel(
                    chat,
                    model,
                    expected.model.provider,
                    expected.model.model,
                    expected.revision,
                  );
                  if (gen === memberGen.current && activeMemberRef.current === chat) {
                    applyLlm(chat, next);
                  }
                } catch (e) {
                  if (gen === memberGen.current && activeMemberRef.current === chat) {
                    onError(String(e));
                    refreshLlm();
                  }
                }
              }}
              onThinkingSelect={async (value, expected) => {
                const gen = memberGen.current;
                const chat = memberChatId;
                try {
                  const next = await api.chatSetThinking(
                    chat,
                    value,
                    expected.model.provider,
                    expected.model.model,
                    expected.revision,
                  );
                  if (gen === memberGen.current && activeMemberRef.current === chat) {
                    applyLlm(chat, next);
                  }
                } catch (e) {
                  if (gen === memberGen.current && activeMemberRef.current === chat) {
                    onError(String(e));
                    refreshLlm();
                  }
                }
              }}
            />
          )}
          {room.running && (
            <button className={BTN} onClick={() => void api.groupCancel(id).catch((e) => onError(String(e)))}>
              取消编排
            </button>
          )}
        </div>
      </div>

      {membersOpen && (
        <div className="border-b border-[#2a2f3a] bg-[#141821] px-4 py-2 text-[11px]">
          <div className="mb-1 text-gray-500">
            免费模型成员设置（档位/搜索只影响后续轮次）
          </div>
          {(room.web_members ?? []).length === 0 && (
            <div className="text-gray-600">本房间没有免费模型成员。</div>
          )}
          {(room.web_members ?? []).map((member) => {
            const spec = webVendors
              .flatMap((vendor) => vendor.models)
              .find((model) => model.canonical === member.model);
            return (
              <div
                key={member.model}
                className="mb-1 flex flex-wrap items-center gap-2 rounded border border-[#2a2f3a] px-2 py-1"
              >
                <span className="text-gray-300">{member.label}</span>
                <span className="text-gray-600">{member.model}</span>
                <input
                  defaultValue={member.label}
                  onBlur={(event) => {
                    const label = event.target.value.trim();
                    if (label && label !== member.label) {
                      void updateWebMember(member.model, { label });
                    }
                  }}
                  className="w-24 rounded border border-[#2a2f3a] bg-[#12151d] px-1 py-0.5"
                  aria-label="成员显示名"
                  maxLength={20}
                />
                <select
                  value={member.effort ?? ""}
                  onChange={(event) =>
                    void updateWebMember(member.model, {
                      effort: event.target.value,
                    })
                  }
                  className="rounded border border-[#2a2f3a] bg-[#12151d] px-1 py-0.5"
                  aria-label="思考档位"
                  disabled={!(spec?.thinking_levels.length ?? 0)}
                >
                  <option value="">默认档位</option>
                  {(spec?.thinking_levels ?? []).map((level) => (
                    <option key={level} value={level}>
                      {effortLabel(level)}
                    </option>
                  ))}
                </select>
                <label
                  className={`flex items-center gap-1 ${
                    spec?.web_search ? "" : "opacity-40"
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={!!member.search && !!spec?.web_search}
                    disabled={!spec?.web_search}
                    onChange={(event) =>
                      void updateWebMember(member.model, {
                        search: event.target.checked,
                      })
                    }
                  />
                  联网
                </label>
              </div>
            );
          })}
        </div>
      )}

      <div
        ref={transcriptRef}
        onScroll={(event) => {
          const el = event.currentTarget;
          nearBottomRef.current =
            el.scrollHeight - el.scrollTop - el.clientHeight < 80;
        }}
        className="min-h-0 flex-1 space-y-2 overflow-y-auto px-4 py-3"
      >
        {hasOlder && (
          <div className="flex justify-center py-1">
            <button
              onClick={() => void loadOlder()}
              disabled={olderLoading}
              className={BTN}
            >
              {olderLoading ? "加载中…" : "加载更早消息"}
            </button>
          </div>
        )}
        {archiveError && (
          <div className="flex items-center justify-center gap-2 py-1 text-[11px] text-amber-300/80">
            <span>历史归档暂时不可用：{archiveError}</span>
            <button
              onClick={() => void refresh()}
              className="rounded border border-amber-400/30 px-1.5 py-0.5 text-[10px] text-amber-200 hover:bg-amber-400/10"
            >
              重试
            </button>
          </div>
        )}
        {retainedFrom > 1 && (
          <div className="py-1 text-center text-[11px] text-gray-600">
            更早的发言已不在保留范围内（当前保留自序号 {retainedFrom} 起）
          </div>
        )}
        {displayLines.length === 0 && (
          <div className="py-6 text-center text-xs text-gray-600">
            还没有消息。发一条任务试试，比如「@researcher 先查资料，@critic 复核」。
          </div>
        )}
        {displayLines.map((line) => {
          if (line.who === "user") {
            return (
              <div key={line.seq} className="flex justify-end">
                <div className="max-w-[80%] rounded-xl rounded-br-sm bg-indigo-500/20 px-3 py-2 text-xs leading-relaxed whitespace-pre-wrap text-indigo-100">
                  {displayedText(line.text, history.changes[line.seq])}
                  <HistoryChange history={history} id={line.seq} text={line.text} />
                </div>
              </div>
            );
          }
          const bot = line.who.replace(/^bot:/, "");
          const webMember = line.who.startsWith("web:")
            ? room.web_members?.find(
                (member) => `web:${member.model}` === line.who,
              )
            : undefined;
          return (
            <div key={line.seq} className="flex justify-start">
              <div>
                <div className="mb-0.5 text-[10px] text-gray-500">
                  {webMember
                    ? `🌐 ${webMember.label}（${webMember.model}）`
                    : `🤖 ${titleOf(bot)} @${bot}`}
                </div>
                <div className="max-w-[80%] rounded-xl rounded-bl-sm border border-[#2a2f3a] bg-[#1a1f29] px-3 py-2 text-xs leading-relaxed whitespace-pre-wrap text-gray-200">
                  {displayedText(line.text, history.changes[line.seq])}
                  <HistoryChange history={history} id={line.seq} text={line.text} />
                </div>
              </div>
            </div>
          );
        })}
        {room.running && (
          <div className="px-1 text-[11px] text-gray-500">
            {(() => {
              const last = room.activities[room.activities.length - 1];
              if (!last) return "编排进行中…";
              if (last.kind === "working") return `@${last.who} 正在思考…`;
              return ACTIVITY_LABEL[last.kind] ?? last.kind;
            })()}
          </div>
        )}
      </div>

      {/* 活动流（最近 5 条）。 */}
      <div className="max-h-24 overflow-y-auto border-t border-[#2a2f3a] px-4 py-1.5">
        {room.activities.slice(-5).map((a, i) => (
          <div key={i} className="truncate text-[10px] text-gray-600">
            {a.who ? `@${a.who} ` : ""}
            {ACTIVITY_LABEL[a.kind] ?? a.kind}
            {a.detail ? `：${a.detail}` : ""}
          </div>
        ))}
      </div>

      <div className="border-t border-[#2a2f3a] px-4 py-2">
        <div className="mb-1.5 flex flex-wrap gap-1">
          {room.members.map((m) => (
            <button
              key={m}
              className="rounded border border-[#2a2f3a] px-1.5 py-0.5 text-[10px] text-gray-400 transition hover:border-indigo-500/50 hover:text-indigo-200"
              onClick={() => setText((t) => `${t}@${m} `)}
            >
              @{m}
            </button>
          ))}
        </div>
        <div className="flex items-center gap-2">
          <textarea
            className={`${INPUT} min-h-10 flex-1 resize-none`}
            rows={2}
            value={text}
            disabled={room.running}
            onChange={(e) => setText(e.target.value)}
            onKeyDown={(e) => {
              // 输入法用回车确认候选时不发送（codex r9 基线 P1）：与对比页/
              // 会话页同一 isComposing 守卫。
              if (e.key === "Enter" && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault();
                void send();
              }
            }}
            placeholder={
              room.running
                ? "编排进行中，收敛或取消后可继续…"
                : "输入任务（Enter 发送，@名字 点名成员，Shift+Enter 换行）"
            }
          />
          <button className={BTN_PRIMARY} disabled={room.running || text.trim() === ""} onClick={() => void send()}>
            发送
          </button>
        </div>
      </div>
    </div>
  );
}
