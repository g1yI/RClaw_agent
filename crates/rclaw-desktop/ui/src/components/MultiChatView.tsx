import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, type ChatMeta, type LlmState, type MultiChatBrief, type MultiChatDto, type MultiChatSummary,
  type SendExpectation, type SummaryDraft, type SyncSessionMark } from "../lib/api";
import { groupOf, groupTargets, memberTitle, readGroup, sidebarSessions, summaryChats, summaryMode } from "../lib/multiSession";
import { useBackClose } from "../lib/backNav";
import { useFocusTrap } from "../lib/focusTrap";
import type { Entry } from "./Chat";
import { AssistantMarkdown } from "./Markdown";
import { ChatsIcon, FolderIcon, PlusIcon, TrashIcon } from "./NavIcons";
import { SummaryDeleteDialog, SummaryForm, SummaryIcon, SummaryRecord, summaryModeTitle } from "./MultiChatSummary";
import { UnreadBadge } from "./UnreadBadge";
import { SyncMarkTags } from "./SyncBits";
import ModelThinkingPicker from "./ModelThinkingPicker";
import WebLoginDialog from "./WebLoginDialog";
import GlmPhoneLoginDialog from "./GlmPhoneLoginDialog";

type Ticket = Awaited<ReturnType<typeof api.sendTicketIssue>>;
interface Props {
  groupId: string | null;
  showSummary: boolean;
  visit: number;
  briefs: MultiChatBrief[];
  text: string;
  onTextChange: (value: string, sent?: string) => void;
  onSummary: (draft: SummaryDraft) => void;
  onChatMenu: (id: string, title: string, recordId: number | undefined, x: number, y: number, trigger: HTMLElement) => void;
  syncMarks: Record<string, SyncSessionMark>;
  chats: ChatMeta[];
  pendingAskChats: readonly string[];
  entries: Map<string, Entry[]>;
  isBusy: (id: string) => boolean;
  onMember: (id: string) => void;
  onOpen: (id: string | null) => void;
  onDelete: (id: string, title: string) => void;
  onRefresh: (created?: MultiChatBrief) => Promise<ChatMeta[]>;
  onSend: (id: string, text: string, expected: SendExpectation, ticket: Ticket, recordId: number) => Promise<boolean>;
  onClose: () => void;
  onError: (error: string) => void;
  suspendBack: boolean;
  blockPointer: boolean;
}

const button = "shrink-0 rounded-lg border border-[#2a2f3a] px-3 py-2 text-sm text-gray-300 hover:bg-[#1a2030] disabled:opacity-50";
const primary = "shrink-0 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white hover:bg-indigo-500 disabled:opacity-40";
const field = "min-w-0 rounded-lg border border-[#2a2f3a] bg-[#0f131b] px-3 py-2 text-sm";
const maxMembers = 8;

// 同一个会话只保留一份外发预览。所有请求落定后才允许重试，避免迟到的旧预览覆盖新票据。
async function settleAll<T>(requests: Promise<T>[]) {
  const results = await Promise.allSettled(requests);
  return results.map((result) => {
    if (result.status === "rejected") throw result.reason;
    return result.value;
  });
}

export default function MultiChatView({
  groupId, showSummary, visit, briefs, text, onTextChange, onSummary, onChatMenu, syncMarks, chats, pendingAskChats, entries, isBusy, onMember, onOpen, onRefresh, onSend,
  onDelete, onClose, onError, suspendBack, blockPointer,
}: Props) {
  const [count, setCount] = useState(2);
  const [name, setName] = useState("");
  const [detail, setDetail] = useState<MultiChatDto>();
  const [models, setModels] = useState<Record<string, LlmState>>({});
  const [reload, setReload] = useState(0);
  const [page, setPage] = useState<"group" | "groups" | "summary" | "records">(showSummary ? "summary" : "group");
  const [edit, setEdit] = useState<{ count: number } | { id: string; label: string }>();
  const editDialog = useFocusTrap<HTMLDivElement>(!!edit);
  const [selection, setSelection] = useState<Set<string>>();
  const [deletion, setDeletion] = useState<MultiChatSummary[]>();
  const requestVersion = useRef(0);
  const [login, setLogin] = useState<{ vendor: string; label: string }>();
  const [phone, setPhone] = useState(false);
  const [pending, setPending] = useState(false);
  const [confirm, setConfirm] = useState<{ body: string; rows: string[]; accept: () => Promise<void> }>();
  const [failed, setFailed] = useState<string[]>([]);
  const [loadError, setLoadError] = useState("");
  const [modelError, setModelError] = useState("");
  const alive = useRef(true);
  const lock = useRef(false);
  const composer = useRef<HTMLTextAreaElement>(null);
  const members = detail?.members ?? [];
  // 归档保留分组关系和原编号。只有未归档成员进入当前列表和发送预检。
  const activeMembers = members.filter((m) => !chats.some((c) => c.chat_id === m.id && c.archived));
  const targets = groupTargets(activeMembers, chats, models);
  const modelsReady = !modelError && activeMembers.every((member) => !!models[member.id]);
  const title = briefs.find((b) => b.id === groupId)?.title || "并行对话";
  const busyIds = activeMembers.filter((m) => isBusy(m.id)).map((m) => m.id).join(",");
  // 归档和恢复会改变可用于总结的回答，分组成员清单本身不变。
  const archivedIds = members.filter((m) => chats.some((c) => c.chat_id === m.id && c.archived)).map((m) => m.id).join(",");
  const busy = !!busyIds || pending;
  const legacy = !!groupId && !groupId.startsWith("ms-");
  const summaries = detail?.summaries ?? [];
  const history = groupId && !legacy ? summaryChats(groupId, chats).filter((c) => !c.archived) : [];
  const historyStatus = history.some((chat) => pendingAskChats.includes(chat.chat_id)) ? "待应答"
    : history.some((chat) => chat.unread_reply_id) ? "未读"
    : history.some((chat) => isBusy(chat.chat_id)) ? "回复中" : "";
  const summaryPage = page === "summary";
  const visible = summaryPage ? history.map((chat) => ({
    id: chat.chat_id, label: summaryModeTitle(summaryMode(chat.chat_id)!), preview: chat.record_id && !chat.has_custom_title ? chat.title : "",
  })) : activeMembers;
  const selected = selection ? summaries.filter((item) => selection.has(item.id)) : [];
  const allSelected = selected.length > 0 && selected.length === summaries.length;
  const current = deletion && new Map(summaries.map((item) => [item.id, item]));
  const staleDelete = !!deletion?.some((item) => {
    const next = current?.get(item.id);
    return !next || next.content !== item.content || next.model !== item.model || next.template !== item.template || next.ts !== item.ts;
  });
  const refresh = () => setReload((n) => n + 1);
  const back = () => {
    if (edit) {
      if (!pending) setEdit(undefined);
    } else if (deletion) {
      if (!pending) setDeletion(undefined);
    } else if (selection) setSelection(undefined);
    else if (confirm) setConfirm(undefined);
    else if (page !== "group") {
      requestVersion.current++;
      setPage(page === "records" && !legacy ? "summary" : "group");
    } else onClose();
  };
  useBackClose(!suspendBack && !login && !phone, back);
  useLayoutEffect(() => {
    const input = composer.current;
    if (!input) return;
    input.style.height = "auto";
    input.style.height = input.scrollHeight + "px";
  }, [text, page, activeMembers.length]);

  useEffect(() => {
    alive.current = true;
    return () => { alive.current = false; };
  }, []);

  // 从侧栏重新选择当前组时回到成员列表，保留群发输入框的草稿。
  useEffect(() => {
    requestVersion.current++;
    setPage(showSummary ? "summary" : "group");
    setEdit(undefined);
    setConfirm(undefined);
    setSelection(undefined);
    setDeletion(undefined);
  }, [visit, showSummary]);

  useEffect(() => {
    if (!groupId || !reload) return;
    let cancelled = false;
    let received = false;
    void (async () => {
      const { models: states } = await readGroup(groupId, api, (group) => {
        if (cancelled) return;
        received = true;
        setDetail(group);
        if (!group.summaries.length) setSelection(undefined);
        setLoadError("");
      }, (id) => !chats.some((c) => c.chat_id === id && c.archived));
      if (cancelled) return;
      setModels((current) => Object.fromEntries(Object.entries(states).map(([id, state]) =>
        [id, current[id]?.revision > state.revision ? current[id] : state])));
      setModelError("");
    })().catch((error) => {
      if (cancelled) return;
      if (received) {
        setModelError(String(error));
        return;
      }
      setDetail(undefined);
      requestVersion.current++;
      setEdit(undefined);
      setConfirm(undefined);
      setSelection(undefined);
      setDeletion(undefined);
      setLoadError(String(error));
    });
    return () => { cancelled = true; };
  }, [groupId, reload, busyIds, archivedIds, briefs]);

  useEffect(() => {
    if (!groupId) return;
    let active = true;
    const parent = groupId.split("_copy_", 1)[0];
    const pending = api.onLlmStateChanged(({ chat_id, state }) => {
      if (!active || groupOf(chat_id) !== parent || summaryMode(chat_id)) return;
      setModels((prev) => prev[chat_id]?.revision > state.revision
        ? prev : { ...prev, [chat_id]: state });
    });
    const sync = api.onSync((event) => {
      if (!active) return;
      if (event.kind === "reload" && event.what === "session_models") refresh();
      if (event.kind === "sessions" && (event.list || event.chats.some((c) =>
        c.channel === "desktop" && groupOf(c.chat_id) === parent))) refresh();
    });
    const web = api.onWebEvent((event) => {
      if (active && (event.kind === "catalog_updated" || event.kind === "credential_changed")) refresh();
    });
    // 首读等订阅就绪，读期间的模型变更也按版本合并。
    const listeners = Promise.allSettled([pending, sync, web]);
    void listeners.then(() => { if (active) refresh(); });
    return () => {
      active = false;
      void listeners.then((results) => {
        for (const result of results) if (result.status === "fulfilled") result.value();
      });
    };
  }, [groupId]);

  async function run(action: () => Promise<void>) {
    if (lock.current) return;
    lock.current = true;
    setPending(true);
    try {
      await action();
    } catch (error) {
      onError(String(error));
    } finally {
      lock.current = false;
      if (alive.current) setPending(false);
    }
  }

  async function create() {
    const title = name.trim() || "并行对话 · " + new Date().toLocaleString();
    const id = await api.multiChatCreate(count, title);
    const member_ids = Array.from({ length: count }, (_, i) => id + "-" + (i + 1));
    await onRefresh({ id, title, member_ids, participants: count, updated_ts: Math.floor(Date.now() / 1000) });
    if (alive.current) onOpen(id);
  }

  async function editMembers() {
    if (!groupId || !edit) return;
    if ("count" in edit) await api.multiChatAddMembers(groupId, edit.count);
    else await api.multiChatRemoveMissingMember(groupId, edit.id);
    if (alive.current) {
      setEdit(undefined);
      refresh();
    }
    await onRefresh();
  }

  // 签票时冻结每个会话自己的记录、模型和版本。先完成所有外发预检，再并行投递。
  async function broadcast() {
    const body = text.trim();
    if (!body || busy || !modelsReady || !targets.length) return;
    const request = ++requestVersion.current;
    const kind = await api.classifyMessage(body);
    if (kind !== "ordinary") {
      throw new Error(kind === "pairing_code" ? "消息含配对码，已拦截" : "命令请在单独会话中发送");
    }
    const ready = await settleAll(targets.map(async (target) => {
      const { id, expected, recordId, label } = target;
      try {
        const ticket = await api.sendTicketIssue(id, body, recordId, expected, []);
        const args = [id, body, [] as string[], ticket.ticketId, ticket.sendId] as const;
        const status = await api.webEgressStatus(...args);
        const approval = status?.state === "needs_new_authorization"
          ? await api.webEgressPreview(...args) : status;
        if (status?.state === "retry" || approval?.state === "retry") throw new Error("请刷新登录状态后重试");
        return { ...target, ticket, approval };
      } catch (error) {
        throw new Error(label + " · " + String(error));
      }
    }));
    if (!alive.current || request !== requestVersion.current) return;
    const confirmations = ready.map(({ label, expected, approval }) => {
      const range = approval?.state === "needs_new_authorization"
        ? `，向 ${approval.vendor_label} 发送 ${approval.messages} 条历史（${approval.chars} 字）` : "";
      return label + " · " + expected.model + range;
    });
    setConfirm({ body, rows: confirmations, accept: async () => {
      setConfirm(undefined);
      if (!groupId) return;
      // 会话列表读取还会消费首发建行回执，必须由 App 统一处理。
      const rows = await onRefresh();
      const live = await readGroup(groupId, api, undefined, (id) => !rows.some((c) => c.chat_id === id && c.archived));
      const current = groupTargets(live.group.members, rows, live.models);
      if (live.group.members.length !== members.length || members.some((m, i) => m.id !== live.group.members[i].id) ||
          JSON.stringify(current) !== JSON.stringify(targets)) {
        throw new Error("分组成员、模型或会话记录已变化，请重新发送");
      }
      if (!alive.current || request !== requestVersion.current) return;
      await settleAll(ready.map(async ({ id, ticket, approval }) => {
        if (approval?.state === "needs_new_authorization") {
          await api.webConfirmEgress(id, approval.preview_id, body, [], ticket.ticketId, ticket.sendId);
        }
      }));
      if (!alive.current || request !== requestVersion.current) return;
      const results = await Promise.all(ready.map(({ id, expected, ticket, recordId }) =>
        onSend(id, body, expected, ticket, recordId)));
      const rejected = ready.filter((_, i) => !results[i]).map((item) => item.id);
      setFailed(rejected);
      if (results.some(Boolean)) onTextChange("", text);
      refresh();
      if (rejected.length) onError("部分会话投递失败，请进入对应会话查看");
    }});
  }

  async function summary(mode: string) {
    if (!groupId || busy) return;
    const request = ++requestVersion.current;
    const draft = await api.multiChatSummaryDraft(groupId, mode);
    if (alive.current && request === requestVersion.current) onSummary(draft);
  }

  async function deleteSummaries() {
    if (!groupId || !deletion?.length || staleDelete || legacy) return;
    // 冻结确认时的 ID。全选后同步到本机的新总结也必须保留。
    const ids = new Set(deletion.map((item) => item.id));
    try {
      await api.multiChatDeleteSummaries(groupId, [...ids]);
      if (alive.current) {
        setSelection(undefined);
        setDetail((old) => old && { ...old, summaries: old.summaries.filter((item) => !ids.has(item.id)) });
      }
    } finally {
      if (alive.current) {
        setDeletion(undefined);
        refresh();
      }
    }
    await onRefresh();
  }

  const answers = activeMembers.filter((m) => m.preview && chats.some((c) => c.chat_id === m.id && c.record_id)).length;
  const heading = page === "groups" ? "全部分组" : page === "records" ? `旧版总结 · ${summaries.length} 份`
    : summaryPage ? "对话总结" : groupId ? title : "新建并行对话";
  return (
    <section aria-label="并行对话" className={`absolute inset-0 flex min-w-0 flex-col bg-[#0f131b] text-gray-200 ${blockPointer ? "pointer-events-none z-30" : "z-40"}`}
      style={{ paddingTop: "env(safe-area-inset-top)", paddingBottom: "env(safe-area-inset-bottom)" }}>
      <fieldset disabled={!!confirm || !!deletion || !!edit} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className="flex shrink-0 items-center gap-1 border-b border-[#2a2f3a] bg-[#141821] px-2 py-2 sm:gap-3 sm:px-4">
        <button className="flex h-10 w-9 shrink-0 items-center justify-center rounded-lg hover:bg-[#1a2030]" onClick={back} aria-label="返回">
          <svg width="20" height="20" viewBox="0 0 20 20" stroke="currentColor" fill="none" strokeWidth="1.8"
            strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="m12 4-6 6 6 6" /></svg>
        </button>
        <div className="min-w-0 flex-1">
          <h2 className="truncate text-sm font-semibold" title={heading}>{heading}</h2>
          {(summaryPage || page === "records") && <p className="truncate text-xs text-gray-400" title={title}>{title}</p>}
        </div>
        {page === "group" && <button className="flex h-10 shrink-0 items-center gap-1.5 rounded-lg px-2 text-sm text-gray-300 hover:bg-[#1a2030] disabled:opacity-50"
          disabled={pending} onClick={() => { setPage("groups"); void onRefresh().catch((error) => onError(String(error))); }}>
          <span className="hidden sm:inline"><FolderIcon /></span>全部分组
        </button>}
        {page === "groups" && <button className={button + " flex items-center gap-1"} onClick={() => { setPage("group"); onOpen(null); }}><PlusIcon />新建</button>}
        {page === "group" && groupId && (!legacy || summaries.length > 0) &&
          <button className={primary + " relative flex items-center gap-1 max-sm:px-3"} disabled={pending}
            onClick={() => setPage(legacy ? "records" : "summary")}>
            <SummaryIcon />总结
            {historyStatus && <span className="rounded bg-black/20 px-1 text-[10px] leading-4">{historyStatus}</span>}
          </button>}
        {page === "records" && !legacy && summaries.length > 0 &&
          <button className={button} disabled={pending} onClick={() => setSelection(selection ? undefined : new Set())}>
            {selection ? "取消选择" : "选择"}
          </button>}
      </header>
      <div key={selection ? "select" : page} className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        <div className={`mx-auto flex w-full flex-col ${summaryPage ? "max-w-2xl gap-4 p-4 sm:pt-8" : "max-w-3xl gap-3 p-4"}`}>
          {page === "groups" ? <>
            {!briefs.length && <p className="text-sm text-gray-400">暂无分组</p>}
            {sidebarSessions(chats, briefs).groups.map((item) =>
              <div key={item.id} className="flex items-center gap-2 border-b border-[#2a2f3a] pb-2">
                <button className="flex min-w-0 flex-1 items-center gap-2 py-2 text-left" onClick={() => { setPage("group"); onOpen(item.id); }}>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-sm font-semibold">{item.title || "并行对话"}</span>
                    <span className="mt-1 block text-xs text-gray-400">{item.participants} 个会话 · {new Date(item.updated_at).toLocaleString()}</span>
                  </span>
                  <UnreadBadge count={item.unreadCount} />
                </button>
                <button className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-gray-400 hover:bg-[#1a2030] hover:text-red-400"
                  aria-label={`删除分组 ${item.title}`} title="删除分组" onClick={() => onDelete(item.id, item.title)}><TrashIcon /></button>
              </div>)}
          </> : !groupId ? <>
            <label className="mt-3 text-sm" htmlFor="group-count">想同时开启几个会话？</label>
            <select id="group-count" className={field} value={count} onChange={(e) => setCount(Number(e.target.value))}>
              {[2,3,4,5,6,7,8].map((n) => <option key={n} value={n}>{n} 个会话</option>)}
            </select>
            <input className={field} value={name} onChange={(e) => setName(e.target.value)}
              maxLength={120} aria-label="分组名称" placeholder="分组名称（可选）" />
            <p className="text-xs leading-5 text-gray-400">创建后分别设置模型、思考强度和联网搜索。可重复使用同一模型，每个会话独立保存。</p>
            <button className={primary} disabled={pending} onClick={() => void run(create)}>创建并配置</button>
          </> : loadError ? <button className={button} onClick={refresh}>{loadError} · 重试</button>
          : !detail ? <p>正在读取会话…</p>
          : page === "records" ? <>
            {summaries.slice().reverse().map((item, i) =>
              <SummaryRecord key={item.id} item={item} latest={i === 0} onError={onError} pending={pending}
                onDelete={legacy ? undefined : () => setDeletion([item])} selected={selection?.has(item.id)}
                onToggle={() => {
                  const next = new Set(selection);
                  if (!next.delete(item.id)) next.add(item.id);
                  setSelection(next);
                }} />)}
            {!summaries.length && <p className="text-sm text-gray-400">暂无总结记录</p>}
          </> : <>
            {summaryPage ? <>
              <SummaryForm answers={answers} total={activeMembers.length} pending={pending} running={!!busyIds}
                onChoose={(mode) => void run(() => summary(mode))} />
              <div className="mt-1 flex items-center gap-2 border-t border-[#2a2f3a] pt-4">
                <h3 className="text-sm font-semibold">历史总结</h3>
                <span className="text-xs tabular-nums text-gray-400">{history.length} 个会话</span>
                {summaries.length > 0 && <button className="ml-auto min-h-9 text-xs text-indigo-300 hover:underline"
                  disabled={pending} onClick={() => setPage("records")}>旧版总结 · {summaries.length} 份 ›</button>}
              </div>
              {!history.length && <p className="rounded-xl border border-dashed border-[#2a2f3a] px-4 py-8 text-center text-sm text-gray-400">
                新建的总结会话会保存在这里
              </p>}
            </> : !legacy && <>
              <div className="flex items-center justify-between gap-2">
                <h3 className="text-sm font-semibold">子会话 <span className="ml-1 text-xs font-normal tabular-nums text-gray-400">{activeMembers.length}{archivedIds ? " 个" : " / " + maxMembers}</span></h3>
                <button className={button + " flex items-center gap-1 text-indigo-300"} disabled={pending || members.length >= maxMembers}
                  onClick={() => setEdit({ count: 1 })}><PlusIcon />添加会话</button>
              </div>
              {!activeMembers.length && <p className="rounded-xl border border-dashed border-[#2a2f3a] px-4 py-8 text-center text-sm text-gray-400">
                {members.length ? "所有子会话均已归档，可在「设置 → 已归档的会话」恢复。" : "添加会话后即可群发消息，历史总结仍可查看。"}
              </p>}
              {!!activeMembers.length && members.length >= maxMembers && archivedIds &&
                <p className="text-xs text-gray-400">分组已满，已归档的会话仍占用名额。可在「设置 → 已归档的会话」管理。</p>}
              {modelError && <button className={button} onClick={refresh}>模型读取失败 · {modelError} · 重试</button>}
            </>}
            {legacy && <p className="text-xs text-gray-400">旧版对比记录 · 只读</p>}
            {detail.legacy.map(([who, content], i) => <article key={i}>
              <h3 className="text-sm font-semibold">{who}</h3><AssistantMarkdown content={content} />
            </article>)}
            {visible.map(({ id, label, preview }) => {
              const chat = chats.find((c) => c.chat_id === id);
              const timestamp = summaryPage && chat ? new Date(chat.updated_at).toLocaleString() : "";
              const fallback = summaryPage ? label : label + (models[id] ? " · " + models[id].model.model : "");
              const name = chat?.has_custom_title ? chat.title : fallback;
              const actionName = memberTitle(chat, timestamp ? label + " · " + timestamp : chat?.has_custom_title ? label : fallback);
              const canManage = chat && (summaryPage || chat.record_id);
              const openMenu = (trigger: HTMLElement, x: number, y: number) =>
                onChatMenu(id, actionName, chat?.record_id, x, y, trigger);
              const state = models[id];
              const running = isBusy(id);
              const missing = !chat;
              const waiting = !missing && pendingAskChats.includes(id);
              const log = entries.get(id) ?? [];
              const latest = log[log.length - 1];
              let user: Entry | undefined;
              for (let i = log.length - 1; i >= 0; i--) {
                if (log[i].role === "user") { user = log[i]; break; }
              }
              const failedSend = failed.includes(id) || user?.sendFailed;
              const unsaved = user?.unsaved || latest?.unsaved;
              const idleStatus = summaryPage ? (chat?.record_id ? "打开" : "草稿")
                : preview ? "已回答" : user ? "暂无回答" : "待提问";
              const snippet = summaryPage ? latest?.content?.slice(0, 140) || preview
                : preview && !failedSend && !unsaved ? preview : latest?.content?.slice(0, 140);
              const update = (request: () => Promise<LlmState>) => run(async () => {
                const next = await request();
                setModels((prev) => prev[id]?.revision > next.revision ? prev : { ...prev, [id]: next });
              });
              return <article key={id} className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-3 hover:border-[#40485a]">
                <div className="flex items-center gap-2" data-chat-row
                  onContextMenu={(e) => {
                    if (!canManage || running || pending) return;
                    e.preventDefault();
                    openMenu(e.currentTarget.querySelector("button:last-child") ?? e.currentTarget, e.clientX, e.clientY);
                  }}>
                  <button className="min-w-0 flex-1 text-left" disabled={missing} onClick={() => onMember(id)}>
                    <span className="flex items-center gap-2 text-sm">
                      <strong className="min-w-0 flex-1 truncate" title={name}>{name}</strong>
                      {!!chat?.unread_reply_id && <UnreadBadge />}
                      <span className={waiting ? "font-medium text-amber-400" : running ? "text-indigo-300" : "text-gray-400"}>
                        {missing ? "不在本机" : waiting ? "点此应答" : running ? "回复中…" : failedSend ? "投递失败" : unsaved ? "未保存" : chat?.unread_reply_id ? "" : idleStatus} ›
                      </span>
                    </span>
                    <span className="mt-1 flex items-center gap-2 text-xs text-gray-400">
                      <span className="min-w-0 flex-1 truncate">{running ? latest?.content || "正在处理…" : snippet || (summaryPage ? "打开总结会话" : chat ? "打开独立会话" : "可移除此会话位置")}</span>
                      <SyncMarkTags mark={syncMarks[id]} />
                    </span>
                    {(chat?.has_custom_title || timestamp) && <span className="mt-1 block truncate text-xs tabular-nums text-gray-400">
                      {[chat?.has_custom_title && label, timestamp].filter(Boolean).join(" · ")}
                    </span>}
                  </button>
                  {canManage ? <button type="button" title="会话操作" aria-label={actionName + " 的更多操作"}
                    className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-xl text-gray-400 hover:bg-[#222938] hover:text-gray-100 disabled:opacity-40"
                    disabled={running || pending} onClick={(e) => {
                      const rect = e.currentTarget.getBoundingClientRect();
                      openMenu(e.currentTarget, rect.right - 176, rect.bottom + 4);
                    }}>⋯</button> : <button type="button"
                    className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-gray-400 hover:bg-red-500/10 hover:text-red-400 disabled:opacity-40"
                    aria-label={"移除" + name} title="从分组移除"
                    disabled={running || pending} onClick={() => setEdit({ id, label })}><TrashIcon /></button>}
                </div>
                {/* 保存时只暂时禁用控件。busy 会收起菜单，只在会话真的运行时传入。 */}
                {!summaryPage && state && !missing && <fieldset disabled={pending} className="mt-2 flex min-w-0 items-center justify-between border-t border-[#2a2f3a] pt-1">
                  <ModelThinkingPicker state={state} busy={running} compact={false} suspended={suspendBack || !!login || phone}
                    onOpen={refresh}
                    onModelSelect={(value, s) => update(() => api.chatSetModel(id, value, s.model.provider, s.model.model, s.revision))}
                    onThinkingSelect={(value, s) => update(() => api.chatSetThinking(id, value, s.model.provider, s.model.model, s.revision))}
                    onWebSearch={(value, s) => update(() => api.chatSetWebSearch(id, value, s.model.provider, s.model.model, s.revision))}
                    onWebLogin={(vendor, label) => setLogin({ vendor, label })}
                    onGlmPhoneLogin={() => setPhone(true)}
                    onWebClear={(vendor) => run(async () => { await api.webClearCredential(vendor); refresh(); })}
                  />
                  <span className="shrink-0 text-xs text-gray-400">
                    {state.search?.supported ? (state.search.current ? "联网开" : "联网关")
                      : state.model.models.find((m) => m.model === state.model.model)?.tier === "paid" ? "未配置搜索" : ""}
                  </span>
                </fieldset>}
              </article>;
            })}
          </>}
        </div>
      </div>
      {page === "records" && selection && <div className="border-t border-[#2a2f3a] bg-[#141821]">
        <div className="mx-auto flex max-w-3xl items-center gap-3 px-4 py-3 text-sm">
          <label className="flex min-h-10 cursor-pointer items-center gap-2">
            <input type="checkbox" checked={allSelected} className="h-4 w-4 accent-indigo-500"
              onChange={() => setSelection(new Set(allSelected ? [] : summaries.map((item) => item.id)))} />全选
          </label>
          <span aria-live="polite" className="flex-1 text-xs tabular-nums text-gray-400">已选 {selected.length} 份</span>
          <button className="shrink-0 rounded-lg bg-red-500 px-3 py-2 font-medium text-white disabled:opacity-40"
            disabled={!selected.length || pending} onClick={() => setDeletion(selected.slice().reverse())}>删除所选</button>
        </div>
      </div>}
      {page === "group" && activeMembers.length > 0 && <footer className="shrink-0 border-t border-[#2a2f3a]">
        <div className="mx-auto w-full max-w-3xl px-4 py-3">
          <div className="chat-composer flex items-end gap-3 rounded-2xl border border-[#2a2f3a] bg-[#141821] py-2.5 pl-3.5 pr-2.5 shadow-md transition-colors focus-within:border-indigo-500/70">
            <label className="flex min-w-0 flex-1 cursor-text flex-col gap-1">
              <textarea ref={composer} rows={1} value={text} disabled={pending} aria-label="群发消息"
                onChange={(e) => onTextChange(e.target.value)} placeholder="输入消息…"
                className="block max-h-[min(7.5rem,25vh)] min-h-6 w-full resize-none bg-transparent text-[15px] leading-6 text-gray-200 outline-none" />
              <span id="broadcast-recipients" className="flex items-center gap-1.5 text-xs tabular-nums text-gray-400" aria-live="polite">
                <ChatsIcon />
                {modelError ? "模型读取失败" : !modelsReady ? "正在读取会话…" : targets.length ? `同时发给 ${targets.length} 个会话` : "暂无可群发的会话"}
              </span>
            </label>
            <button aria-label="发送" aria-describedby="broadcast-recipients" title="发送"
              className="mb-0.5 flex h-10 w-10 shrink-0 items-center justify-center rounded-full bg-indigo-600 text-white shadow-sm transition-colors enabled:hover:bg-indigo-500 disabled:opacity-40"
              onClick={() => void run(broadcast)} disabled={busy || !modelsReady || !targets.length || !text.trim()}>
              <svg width="20" height="20" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.5"
                strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="M12 19V5m-7 7 7-7 7 7" /></svg>
            </button>
          </div>
        </div>
      </footer>}
      </fieldset>
      {edit && <div className="absolute inset-0 z-50 flex items-center justify-center bg-black/50 p-4">
        <div ref={editDialog} role="dialog" aria-modal="true" aria-labelledby="member-edit-title"
          className="flex max-h-full w-full max-w-sm flex-col gap-4 overflow-y-auto rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 text-sm shadow-xl">
          <h3 id="member-edit-title" className="font-semibold">{"count" in edit ? "添加会话" : `从分组移除「${edit.label}」？`}</h3>
          {"count" in edit ? <>
            <div className="flex items-center justify-between">
              <label htmlFor="add-count">添加数量</label>
              <select id="add-count" className={field} value={edit.count} disabled={pending}
                onChange={(e) => setEdit({ count: Number(e.target.value) })}>
                {Array.from({ length: maxMembers - members.length }, (_, i) => <option key={i} value={i + 1}>{i + 1} 个会话</option>)}
              </select>
            </div>
            <p className="text-xs leading-5 text-gray-400" aria-live="polite">{members.length + edit.count > maxMembers
              ? "成员已变化，请重新选择数量。"
              : `添加后共 ${activeMembers.length + edit.count} 个会话。新会话从空白开始，可单独选择模型，参与之后的群发和总结。`}</p>
          </> : <p className="text-xs leading-5 text-gray-400">本机没有该会话的记录。移除后它将不再参与群发和总结。分组变动会随分组同步，其他设备上的聊天记录会保留。</p>}
          <div className="flex justify-end gap-2">
            <button className={button} disabled={pending} onClick={back}>取消</button>
            <button className={primary} disabled={pending || ("count" in edit && members.length + edit.count > maxMembers)}
              onClick={() => void run(editMembers)}>{"count" in edit ? "确认添加" : "确认移除"}</button>
          </div>
        </div>
      </div>}
      {deletion && <SummaryDeleteDialog items={deletion} pending={pending} stale={staleDelete}
        onCancel={back} onConfirm={() => void run(deleteSummaries)} />}
      {confirm && <div className="absolute inset-0 z-50 flex items-center justify-center bg-black/50 p-4">
        <div role="dialog" aria-label="确认发送" className="flex max-h-full w-full max-w-md flex-col gap-3 rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 text-sm">
          <h3 className="font-semibold">同时发送给 {confirm.rows.length} 个会话？</h3>
          <div className="min-h-0 overflow-y-auto break-words">
            <p className="mb-3 whitespace-pre-wrap text-gray-400">{confirm.body}</p>
            {confirm.rows.map((row) => <p key={row} className="mb-1">{row}</p>)}
            <p className="mt-3 text-xs text-gray-400">各会话使用各自的历史和工具权限。付费请求可能分别计费。</p>
          </div>
          <div className="flex justify-end gap-2">
            <button className={button} onClick={back}>取消</button>
            <button className={primary} disabled={busy} onClick={() => void run(confirm.accept)}>确认发送</button>
          </div>
        </div>
      </div>}
      {login && <WebLoginDialog {...login} onClose={() => setLogin(undefined)} onDone={() => { setLogin(undefined); refresh(); }} />}
      {phone && <GlmPhoneLoginDialog onClose={() => setPhone(false)} onDone={refresh} />}
    </section>
  );
}
