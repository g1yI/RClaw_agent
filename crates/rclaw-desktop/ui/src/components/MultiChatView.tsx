import { useEffect, useRef, useState } from "react";
import { api, type ChatMeta, type LlmState, type MultiChatBrief, type MultiChatDto, type MultiChatSummary,
  type SendExpectation, type SummaryPreview } from "../lib/api";
import { groupOf, groupTargets, readGroup, sidebarSessions } from "../lib/multiSession";
import type { useSummaryJobs } from "../lib/useSummaryJobs";
import { useBackClose } from "../lib/backNav";
import type { Entry } from "./Chat";
import { AssistantMarkdown } from "./Markdown";
import { FolderIcon, PlusIcon, TrashIcon } from "./NavIcons";
import { SummaryDeleteDialog, SummaryForm, SummaryIcon, SummaryRecord, SummaryStatus } from "./MultiChatSummary";
import { UnreadBadge } from "./UnreadBadge";
import ModelThinkingPicker from "./ModelThinkingPicker";
import WebLoginDialog from "./WebLoginDialog";
import GlmPhoneLoginDialog from "./GlmPhoneLoginDialog";

type Ticket = Awaited<ReturnType<typeof api.sendTicketIssue>>;
interface Props {
  groupId: string | null;
  visit: number;
  briefs: MultiChatBrief[];
  summariesState: ReturnType<typeof useSummaryJobs>;
  chats: ChatMeta[];
  pendingAskChats: readonly string[];
  entries: Map<string, Entry[]>;
  isBusy: (id: string) => boolean;
  onRestore: (id: string, recordId?: number) => Promise<void>;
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

// 同一个会话只保留一份外发预览。所有请求落定后才允许重试，避免迟到的旧预览覆盖新票据。
async function settleAll<T>(requests: Promise<T>[]) {
  const results = await Promise.allSettled(requests);
  return results.map((result) => {
    if (result.status === "rejected") throw result.reason;
    return result.value;
  });
}

export default function MultiChatView({
  groupId, visit, briefs, summariesState, chats, pendingAskChats, entries, isBusy, onMember, onOpen, onRefresh, onSend,
  onDelete, onClose, onError, onRestore, suspendBack, blockPointer,
}: Props) {
  const [count, setCount] = useState(2);
  const [name, setName] = useState("");
  const [detail, setDetail] = useState<MultiChatDto>();
  const [models, setModels] = useState<Record<string, LlmState>>({});
  const [reload, setReload] = useState(0);
  const [text, setText] = useState("");
  const [page, setPage] = useState<"group" | "groups" | "summary" | "records">("group");
  const [summarizer, setSummarizer] = useState("paid");
  const [template, setTemplate] = useState("standard");
  const [preview, setPreview] = useState<SummaryPreview>();
  const [selection, setSelection] = useState<Set<string>>();
  const [deletion, setDeletion] = useState<MultiChatSummary[]>();
  const previewRequest = useRef(0);
  const [login, setLogin] = useState<{ vendor: string; label: string }>();
  const [phone, setPhone] = useState(false);
  const [working, setWorking] = useState(false);
  const { jobs, summarize, dismiss } = summariesState;
  const job = groupId ? jobs.get(groupId) : undefined;
  const summarizing = job?.state === "running";
  const pending = working || summarizing;
  const [confirm, setConfirm] = useState<{ body: string; rows: string[]; accept: () => Promise<void> }>();
  const [failed, setFailed] = useState<string[]>([]);
  const [loadError, setLoadError] = useState("");
  const [modelError, setModelError] = useState("");
  const alive = useRef(true);
  const lock = useRef(false);
  const members = detail?.members ?? [];
  const targets = groupTargets(members, chats, models);
  const modelsReady = !modelError && members.every((member) => !!models[member.id]);
  const title = briefs.find((b) => b.id === groupId)?.title || "并行对话";
  const busyIds = members.filter((m) => isBusy(m.id)).map((m) => m.id).join(",");
  const busy = !!busyIds || pending;
  const legacy = groupId && !groupId.startsWith("ms-");
  const summaries = detail?.summaries ?? [];
  const latestSummary = summaries[summaries.length - 1];
  const savedJob = job?.state === "saved" ? job : undefined;
  const awaitingSaved = savedJob && !summaries.some((s) => s.id === savedJob.id);
  const selected = selection ? summaries.filter((item) => selection.has(item.id)) : [];
  const allSelected = selected.length > 0 && selected.length === summaries.length;
  const current = deletion && new Map(summaries.map((item) => [item.id, item]));
  const staleDelete = !!deletion?.some((item) => {
    const next = current?.get(item.id);
    return !next || next.content !== item.content || next.model !== item.model || next.template !== item.template || next.ts !== item.ts;
  });
  const refresh = () => setReload((n) => n + 1);
  const back = () => {
    if (deletion) {
      if (!pending) setDeletion(undefined);
    } else if (selection) setSelection(undefined);
    else if (confirm) setConfirm(undefined);
    else if (page !== "group") {
      // 发出后返回仅离开页面，迟到的结果不能再切走用户当前所在的页。
      previewRequest.current++;
      if (!preview || pending) setPage("group");
      setPreview(undefined);
    } else onClose();
  };
  useBackClose(!suspendBack && !login && !phone, back);
  useEffect(() => {
    alive.current = true;
    return () => { alive.current = false; };
  }, []);

  // 从侧栏重新选择当前组时回到成员列表，保留群发输入框的草稿。
  useEffect(() => {
    previewRequest.current++;
    setPage("group");
    setPreview(undefined);
    setConfirm(undefined);
    setSelection(undefined);
    setDeletion(undefined);
  }, [visit]);

  useEffect(() => {
    if (groupId && !suspendBack && page === "records" && savedJob && !awaitingSaved) {
      dismiss(groupId, savedJob);
    }
  }, [groupId, page, suspendBack, savedJob, awaitingSaved, dismiss]);

  useEffect(() => {
    if (!groupId || !reload) return;
    let cancelled = false;
    let received = false;
    void (async () => {
      const { models: states } = await readGroup(groupId, api, (group) => {
        if (cancelled) return;
        received = true;
        setDetail(group);
        // 只以保存后发起的回读为准，兼容另一台设备已删除这份总结。
        if (savedJob && !group.summaries.some((s) => s.id === savedJob.id)) dismiss(groupId, savedJob);
        if (!group.summaries.length) setSelection(undefined);
        setLoadError("");
      });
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
      previewRequest.current++;
      // 后台刷新使预览失效时退回分组，避免任务成功后仍停在空白的第一步。
      setPage((current) => current === "summary" ? "group" : current);
      setPreview(undefined);
      setConfirm(undefined);
      setSelection(undefined);
      setDeletion(undefined);
      setLoadError(String(error));
    });
    return () => { cancelled = true; };
  }, [groupId, reload, busyIds, briefs, savedJob, dismiss]);

  useEffect(() => {
    if (!groupId) return;
    let active = true;
    const parent = groupId.split("_copy_", 1)[0];
    const pending = api.onLlmStateChanged(({ chat_id, state }) => {
      if (!active || groupOf(chat_id) !== parent) return;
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
    if (lock.current || summarizing) return;
    lock.current = true;
    setWorking(true);
    try {
      await action();
    } catch (error) {
      onError(String(error));
    } finally {
      lock.current = false;
      if (alive.current) setWorking(false);
    }
  }

  async function create() {
    const title = name.trim() || "并行对话 · " + new Date().toLocaleString();
    const id = await api.multiChatCreate(count, title);
    await onRefresh({ id, title, participants: count, updated_ts: Math.floor(Date.now() / 1000) });
    if (alive.current) onOpen(id);
  }

  // 签票时冻结每个会话自己的记录、模型和版本。先完成所有外发预检，再并行投递。
  async function broadcast() {
    const body = text.trim();
    if (!body || busy || !modelsReady || !targets.length) return;
    const request = ++previewRequest.current;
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
    if (!alive.current || request !== previewRequest.current) return;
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
      const live = await readGroup(groupId, api);
      const current = groupTargets(live.group.members, rows, live.models);
      if (JSON.stringify(current) !== JSON.stringify(targets)) {
        throw new Error("分组成员、模型或会话记录已变化，请重新发送");
      }
      if (!alive.current) return;
      await settleAll(ready.map(async ({ id, ticket, approval }) => {
        if (approval?.state === "needs_new_authorization") {
          await api.webConfirmEgress(id, approval.preview_id, body, [], ticket.ticketId, ticket.sendId);
        }
      }));
      if (!alive.current) return;
      const results = await Promise.all(ready.map(({ id, expected, ticket, recordId }) =>
        onSend(id, body, expected, ticket, recordId)));
      const rejected = ready.filter((_, i) => !results[i]).map((item) => item.id);
      setFailed(rejected);
      if (results.some(Boolean)) setText("");
      refresh();
      if (rejected.length) onError("部分会话投递失败，请进入对应会话查看");
    }});
  }

  async function summary() {
    if (!groupId) return;
    const request = ++previewRequest.current;
    if (!preview) {
      const result = await api.multiChatPreview(groupId, summarizer, template);
      if (alive.current && request === previewRequest.current) setPreview(result);
      return;
    }
    try {
      const saved = await summarize(groupId, summarizer, template, preview.preview_id);
      if (alive.current) {
        setDetail((old) => !old || old.summaries.some((s) => s.id === saved.id)
          ? old : { ...old, summaries: [...old.summaries, saved] });
        if (request === previewRequest.current) {
          setPreview(undefined);
          setPage("records");
        }
      }
    } catch (error) {
      onError(`${title} · 总结失败 · ${String(error)}`);
    } finally {
      if (alive.current) setPreview(undefined);
    }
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

  const options = (Object.values(models)[0]?.model.models ?? []).map((m) => ({
    value: m.tier === "free" ? m.model : "paid:" + m.model,
    label: (m.tier === "free" ? "网页" : "付费") + " · " + m.label,
  }));
  // 目录刷新后保留失效的选择并要求重选，避免下拉框显示默认项、请求却仍使用原模型。
  const selectedModel = summarizer === "paid" || options.some((o) => o.value === summarizer) ? summarizer : "";
  const answers = members.filter((m) => m.preview).length;
  const summaryPage = page === "summary";
  const heading = page === "groups" ? "全部分组" : page === "records" ? `总结记录 · ${summaries.length} 份`
    : summaryPage ? preview ? "确认发送" : "生成总结" : groupId ? title : "新建并行对话";
  return (
    <section aria-label="并行对话" className={`absolute inset-0 flex min-w-0 flex-col bg-[#0f131b] text-gray-200 ${blockPointer ? "pointer-events-none z-30" : "z-40"}`}
      style={{ paddingTop: "env(safe-area-inset-top)", paddingBottom: "env(safe-area-inset-bottom)" }}>
      <fieldset disabled={!!confirm || !!deletion} className="flex min-h-0 min-w-0 flex-1 flex-col">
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
          disabled={working && !summarizing} onClick={() => { setPage("groups"); void onRefresh().catch((error) => onError(String(error))); }}>
          <span className="hidden sm:inline"><FolderIcon /></span>全部分组
        </button>}
        {page === "groups" && <button className={button + " flex items-center gap-1"} onClick={() => { setPage("group"); onOpen(null); }}><PlusIcon />新建</button>}
        {page === "group" && members.length > 0 &&
          <button className={primary + " flex items-center gap-1 max-sm:px-3"} disabled={busy} onClick={() => setPage("summary")}><SummaryIcon />总结</button>}
        {summaryPage && <span className="px-2 text-xs tabular-nums text-gray-400">第 {preview ? 2 : 1} 步，共 2 步</span>}
        {page === "records" && !legacy && summaries.length > 0 &&
          <button className={button} disabled={pending} onClick={() => setSelection(selection ? undefined : new Set())}>
            {selection ? "取消选择" : "选择"}
          </button>}
      </header>
      <div key={preview ? "preview" : selection ? "select" : page} className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        <div className={`mx-auto flex w-full flex-col ${summaryPage ? "max-w-2xl gap-4 p-4 sm:pt-8" : "max-w-3xl gap-3 p-4"}`}>
          {(page === "group" || page === "records") && summarizing && <p role="status" className="flex items-center gap-2 text-sm text-indigo-300">
            <span className="h-4 w-4 animate-spin rounded-full border-2 border-current border-t-transparent" aria-hidden="true" />
            正在生成总结…
          </p>}
          {page === "records" && awaitingSaved && !loadError &&
            <p role="status" className="text-sm text-indigo-300">正在读取最新总结…</p>}
          {page !== "groups" && groupId && job?.state === "failed" &&
            <div role="alert" className="flex items-center gap-2 break-words text-sm text-amber-400">
              <span className="min-w-0 flex-1">总结失败 · {job.message}</span>
              <button className={button} onClick={() => dismiss(groupId, job)}>关闭</button>
            </div>}
          {page === "groups" ? <>
            {!briefs.length && <p className="text-sm text-gray-400">暂无分组</p>}
            {sidebarSessions(chats, briefs).groups.map((item) =>
              <div key={item.id} className="flex items-center gap-2 border-b border-[#2a2f3a] pb-2">
                <button className="flex min-w-0 flex-1 items-center gap-2 py-2 text-left" onClick={() => { setPage("group"); onOpen(item.id); }}>
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-sm font-semibold">{item.title || "并行对话"}</span>
                    <span className="mt-1 block text-xs text-gray-400">{item.participants} 个会话 · {new Date(item.updated_at).toLocaleString()}</span>
                  </span>
                  <SummaryStatus job={jobs.get(item.id)} />
                  <UnreadBadge count={item.unreadCount} />
                </button>
                <button className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-gray-400 hover:bg-[#1a2030] hover:text-red-400"
                  disabled={jobs.get(item.id)?.state === "running"}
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
          : summaryPage ? <>
            <SummaryForm template={template} onTemplate={setTemplate} model={selectedModel} onModel={setSummarizer}
              options={options} pending={pending} answers={answers} total={members.length} preview={preview} />
            <div className="sticky bottom-0 flex gap-2 bg-[#0f131b] py-3">
              {preview && !pending && <button className={button} onClick={back}>返回修改</button>}
              <button className={primary + " flex min-h-11 flex-1 items-center justify-center gap-2"} disabled={busy || (!preview && (!answers || !selectedModel))} onClick={() => void run(summary)}>
                {pending && <span className="h-4 w-4 animate-spin rounded-full border-2 border-current border-t-transparent" aria-hidden="true" />}
                {preview ? pending ? "正在生成总结…" : "确认发送并总结" : pending ? "正在准备预览…" : "预览发送内容"}
              </button>
            </div>
          </> : page === "records" ? <>
            {summaries.slice().reverse().map((item, i) =>
              <SummaryRecord key={item.id} item={item} latest={i === 0} onError={onError} pending={pending}
                onDelete={legacy ? undefined : () => setDeletion([item])} selected={selection?.has(item.id)}
                onToggle={() => {
                  const next = new Set(selection);
                  if (!next.delete(item.id)) next.add(item.id);
                  setSelection(next);
                }} />)}
            {!summaries.length && !summarizing && !awaitingSaved && <p className="text-sm text-gray-400">暂无总结记录</p>}
          </> : <>
            {(latestSummary || summarizing || savedJob) &&
              <button className="rounded-xl bg-indigo-500/10 p-3 text-left text-sm font-medium text-indigo-200 hover:bg-indigo-500/15"
                onClick={() => setPage("records")}>
                <span className="flex items-center gap-2"><SummaryIcon />查看总结
                  {savedJob && <SummaryStatus job={savedJob} />}
                  <span className="ml-auto text-xs">{awaitingSaved ? "正在读取…" : `总结记录 · ${summaries.length} 份 ›`}</span>
                </span>
                {!awaitingSaved && latestSummary && <span className="mt-1.5 line-clamp-2 break-words font-normal text-gray-300">{latestSummary.content.slice(0, 180)}</span>}
              </button>}
            {modelError && <button className={button} onClick={refresh}>模型读取失败 · {modelError} · 重试</button>}
            {legacy && <p className="text-xs text-gray-400">旧版对比记录 · 只读</p>}
            {detail.legacy.map(([who, content], i) => <article key={i}>
              <h3 className="text-sm font-semibold">{who}</h3><AssistantMarkdown content={content} />
            </article>)}
            {members.map(({ id, label, preview }) => {
              const chat = chats.find((c) => c.chat_id === id);
              const state = models[id];
              const running = isBusy(id);
              const missing = !chat || chat.archived;
              const waiting = !missing && pendingAskChats.includes(id);
              const log = entries.get(id) ?? [];
              const latest = log[log.length - 1];
              let user: Entry | undefined;
              for (let i = log.length - 1; i >= 0; i--) {
                if (log[i].role === "user") { user = log[i]; break; }
              }
              const failedSend = failed.includes(id) || user?.sendFailed;
              const unsaved = user?.unsaved || latest?.unsaved;
              const snippet = preview && !failedSend && !unsaved ? preview : latest?.content?.slice(0, 140);
              const update = (request: () => Promise<LlmState>) => run(async () => {
                const next = await request();
                setModels((prev) => prev[id]?.revision > next.revision ? prev : { ...prev, [id]: next });
              });
              return <article key={id} className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-3">
                <button className="block w-full text-left" disabled={missing} onClick={() => onMember(id)}>
                  <span className="flex items-center gap-2 text-sm">
                    <strong className="min-w-0 flex-1 truncate">{label} · {state?.model.model}</strong>
                    {!!chat?.unread_reply_id && <UnreadBadge />}
                    <span className={waiting ? "font-medium text-amber-400" : running ? "text-indigo-300" : "text-gray-400"}>
                      {missing ? "已归档或不在本机" : waiting ? "点此应答" : running ? "回复中…" : failedSend ? "投递失败" : unsaved ? "未保存" : chat?.unread_reply_id ? "" : preview ? "已回答" : user ? "暂无回答" : "待提问"} ›
                    </span>
                  </span>
                  <span className="mt-1 block truncate text-xs text-gray-400">{running ? latest?.content || "正在处理…" : snippet || "打开独立会话"}</span>
                </button>
                {chat?.archived && <button className={button} disabled={running || pending}
                  onClick={() => void run(async () => { await onRestore(id, chat.record_id); refresh(); })}>恢复此会话</button>}
                {/* 保存时只暂时禁用控件。busy 会收起菜单，只在会话真的运行时传入。 */}
                {state && !missing && <fieldset disabled={pending} className="mt-2 flex min-w-0 items-center justify-between border-t border-[#2a2f3a] pt-1">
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
      {page === "group" && members.length > 0 && <div className="mx-auto flex w-full max-w-3xl items-end gap-2 p-3">
        <textarea rows={2} className={field + " flex-1 resize-none"} value={text} disabled={pending}
          onChange={(e) => setText(e.target.value)} placeholder={`同时发给 ${targets.length} 个会话…`} />
        <button className={primary} onClick={() => void run(broadcast)} disabled={busy || !modelsReady || !targets.length || !text.trim()}>发送</button>
      </div>}
      </fieldset>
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
