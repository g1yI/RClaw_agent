import { useEffect, useRef, useState } from "react";
import { api, type ChatMeta, type LlmState, type MultiChatBrief, type MultiChatDto,
  type SendExpectation, type SummaryPreview } from "../lib/api";
import { groupOf, groupTargets, readGroup } from "../lib/multiSession";
import { useBackClose } from "../lib/backNav";
import type { Entry } from "./Chat";
import { AssistantMarkdown } from "./Markdown";
import ModelThinkingPicker from "./ModelThinkingPicker";
import WebLoginDialog from "./WebLoginDialog";
import GlmPhoneLoginDialog from "./GlmPhoneLoginDialog";

type Ticket = Awaited<ReturnType<typeof api.sendTicketIssue>>;
interface Props {
  groupId: string | null;
  briefs: MultiChatBrief[];
  chats: ChatMeta[];
  entries: Map<string, Entry[]>;
  isBusy: (id: string) => boolean;
  onMember: (id: string) => void;
  onOpen: (id: string | null) => void;
  onDelete: (id: string, title: string) => void;
  onRefresh: () => Promise<ChatMeta[]>;
  onSend: (id: string, text: string, expected: SendExpectation, ticket: Ticket, recordId: number) => Promise<boolean>;
  onClose: () => void;
  onError: (error: string) => void;
  suspendBack: boolean;
  blockPointer: boolean;
}

const button = "shrink-0 rounded-lg border border-[#2a2f3a] px-3 py-2 text-sm text-gray-300 hover:bg-[#1a2030] disabled:opacity-50";
const primary = "shrink-0 rounded-lg bg-indigo-500 px-4 py-2 text-sm font-medium text-white disabled:opacity-40";
const field = "min-w-0 rounded-lg border border-[#2a2f3a] bg-[#0f131b] px-3 py-2 text-sm";
const templates = [["standard", "标准"], ["concise", "精简"], ["detailed", "详尽"], ["comparison", "对比表"]];

// 同一个会话只保留一份外发预览。所有请求落定后才允许重试，避免迟到的旧预览覆盖新票据。
async function settleAll<T>(requests: Promise<T>[]) {
  const results = await Promise.allSettled(requests);
  return results.map((result) => {
    if (result.status === "rejected") throw result.reason;
    return result.value;
  });
}

export default function MultiChatView({
  groupId, briefs, chats, entries, isBusy, onMember, onOpen, onRefresh, onSend,
  onDelete, onClose, onError, suspendBack, blockPointer,
}: Props) {
  const [count, setCount] = useState(2);
  const [name, setName] = useState("");
  const [detail, setDetail] = useState<MultiChatDto>();
  const [models, setModels] = useState<Record<string, LlmState>>({});
  const [reload, setReload] = useState(0);
  const [text, setText] = useState("");
  const [history, setHistory] = useState(false);
  const [summarize, setSummarize] = useState(false);
  const [summarizer, setSummarizer] = useState("paid");
  const [template, setTemplate] = useState("standard");
  const [preview, setPreview] = useState<SummaryPreview>();
  const previewRequest = useRef(0);
  const [login, setLogin] = useState<{ vendor: string; label: string }>();
  const [phone, setPhone] = useState(false);
  const [pending, setPending] = useState(false);
  const [confirm, setConfirm] = useState<{ body: string; rows: string[]; accept: () => Promise<void> }>();
  const [failed, setFailed] = useState<string[]>([]);
  const [loadError, setLoadError] = useState("");
  const alive = useRef(true);
  const lock = useRef(false);
  const members = detail?.members ?? [];
  const targets = groupTargets(members, chats, models);
  const title = briefs.find((b) => b.id === groupId)?.title || "多会话";
  const busyIds = members.filter((m) => isBusy(m.id)).map((m) => m.id).join(",");
  const busy = !!busyIds || pending;
  const legacy = groupId && !groupId.startsWith("ms-");
  const refresh = () => setReload((n) => n + 1);
  const back = () => {
    if (confirm) setConfirm(undefined);
    else if (preview) setPreview(undefined);
    else if (summarize) {
      previewRequest.current++;
      setSummarize(false);
    } else if (history) setHistory(false);
    else onClose();
  };
  useBackClose(!suspendBack && !login && !phone, back);
  useEffect(() => {
    alive.current = true;
    return () => { alive.current = false; };
  }, []);

  useEffect(() => {
    if (!groupId || !reload) return;
    let cancelled = false;
    void (async () => {
      const { group, models: states } = await readGroup(groupId, api);
      if (cancelled) return;
      setDetail(group);
      setModels((current) => Object.fromEntries(Object.entries(states).map(([id, state]) =>
        [id, current[id]?.revision > state.revision ? current[id] : state])));
      setLoadError("");
    })().catch((error) => {
      if (cancelled) return;
      setDetail(undefined);
      previewRequest.current++;
      setPreview(undefined);
      setConfirm(undefined);
      setLoadError(String(error));
    });
    return () => { cancelled = true; };
  }, [groupId, reload, busyIds, briefs]);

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
    const id = await api.multiChatCreate(count, name.trim() || "多会话 · " + new Date().toLocaleString());
    await onRefresh();
    if (alive.current) onOpen(id);
  }

  // 签票时冻结每个会话自己的记录、模型和版本。先完成所有外发预检，再并行投递。
  async function broadcast() {
    const body = text.trim();
    if (!body || busy || !targets.length) return;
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
    if (!alive.current) return;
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
    if (!preview) {
      const request = ++previewRequest.current;
      const result = await api.multiChatPreview(groupId, summarizer, template);
      if (alive.current && request === previewRequest.current) setPreview(result);
      return;
    }
    try {
      await api.multiChatSummarize(groupId, summarizer, template, preview.preview_id);
      setSummarize(false);
      await onRefresh();
    } finally {
      setPreview(undefined);
      refresh();
    }
  }

  const options = Object.values(models)[0]?.model.models ?? [];
  return (
    <section aria-label="多会话" className={`absolute inset-0 flex min-w-0 flex-col bg-[#0f131b] text-gray-200 ${blockPointer ? "pointer-events-none z-30" : "z-40"}`}
      style={{ paddingTop: "env(safe-area-inset-top)", paddingBottom: "env(safe-area-inset-bottom)" }}>
      <fieldset disabled={!!confirm} className="flex min-h-0 min-w-0 flex-1 flex-col">
      <header className="flex shrink-0 items-center gap-2 border-b border-[#2a2f3a] bg-[#141821] px-3 py-2">
        <button className={button} onClick={back} aria-label="返回">←</button>
        <h2 className="min-w-0 flex-1 truncate text-sm font-semibold">
          {history ? "历史分组" : summarize ? "总结会话" : groupId ? title : "新建多会话"}
        </h2>
        {!history && !summarize && <button className={button} disabled={pending} onClick={() => { setHistory(true); void onRefresh().catch((error) => onError(String(error))); }}>历史</button>}
        {history && <button className={button} onClick={() => { setHistory(false); onOpen(null); }}>＋ 新建</button>}
        {!history && !summarize && members.length > 0 &&
          <button className={primary} disabled={busy} onClick={() => setSummarize(true)}>总结</button>}
      </header>
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain">
        <div className="mx-auto flex w-full max-w-3xl flex-col gap-3 p-4">
          {history ? <>
            {!briefs.length && <p className="text-sm text-gray-400">暂无分组</p>}
            {briefs.map((item) => <div key={item.id} className="flex items-center gap-2 border-b border-[#2a2f3a] pb-2">
              <button className="min-w-0 flex-1 truncate py-2 text-left" onClick={() => { setHistory(false); onOpen(item.id); }}>
                {item.title} <span className="text-xs text-gray-400">{item.participants} 个会话 · {new Date(item.updated_ts * 1000).toLocaleString()}</span>
              </button>
              <button className={button} onClick={() => void onDelete(item.id, item.title)}>删除</button>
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
          : summarize ? <>
            {preview ? <>
              <p className="break-all text-sm">接收方 · {preview.endpoint} · {preview.model}</p>
              <p className="text-xs text-gray-400">{preview.sources.map((s) => s.label + " " + s.chars + " 字").join(" / ")}</p>
              {!!preview.omitted && <p className="text-sm text-amber-400">因长度限制省略了 {preview.omitted} 份回答</p>}
              <details><summary>查看完整发送内容</summary><pre className="whitespace-pre-wrap break-words text-xs">{preview.prompt}</pre></details>
            </> : <>
              <p className="text-sm">汇总每个会话最近一组已完成的本机问答。单独追问后以最新回答为准。</p>
              <select className={field} aria-label="总结模型" disabled={pending} value={summarizer} onChange={(e) => setSummarizer(e.target.value)}>
                <option value="paid">当前默认付费模型</option>
                {options.map((m) => <option key={m.model} value={m.tier === "free" ? m.model : "paid:" + m.model}>
                  {m.tier === "free" ? "网页" : "付费"} · {m.label}
                </option>)}
              </select>
              <select className={field} aria-label="总结方式" disabled={pending} value={template} onChange={(e) => setTemplate(e.target.value)}>
                {templates.map(([id,label]) => <option key={id} value={id}>{label}</option>)}
              </select>
            </>}
            <button className={primary} disabled={busy} onClick={() => void run(summary)}>
              {pending ? "处理中…" : preview ? "确认发送并总结" : "预览发送内容"}
            </button>
          </> : <>
            {legacy && <p className="text-xs text-gray-400">旧版对比记录 · 只读</p>}
            {detail.legacy.map(([who, content], i) => <article key={i}>
              <h3 className="text-sm font-semibold">{who}</h3><AssistantMarkdown content={content} />
            </article>)}
            {members.map(({ id, label, preview }) => {
              const chat = chats.find((c) => c.chat_id === id);
              const state = models[id];
              const running = isBusy(id);
              const missing = !chat || chat.archived;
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
                    <span className={running ? "text-indigo-300" : "text-gray-400"}>
                      {missing ? "已归档或不在本机" : running ? "回复中…" : failedSend ? "投递失败" : unsaved ? "未保存" : preview ? "已回答" : user ? "暂无回答" : "待提问"} ›
                    </span>
                  </span>
                  <span className="mt-1 block truncate text-xs text-gray-400">{running ? latest?.content || "正在处理…" : snippet || "打开独立会话"}</span>
                </button>
                {state && !missing && <div className="mt-2 flex items-center justify-between border-t border-[#2a2f3a] pt-1">
                  <ModelThinkingPicker state={state} busy={running || pending} compact={false} suspended={suspendBack || !!login || phone}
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
                </div>}
              </article>;
            })}
            {detail.summaries.slice().reverse().map(([model, content], i) =>
              <details key={detail.summaries.length - i} open={i === 0}>
                <summary className="cursor-pointer text-sm font-semibold">总结 · {model}</summary>
                <AssistantMarkdown content={content} />
              </details>)}
          </>}
        </div>
      </div>
      {!history && !summarize && members.length > 0 && <div className="mx-auto flex w-full max-w-3xl items-end gap-2 p-3">
        <textarea rows={2} className={field + " flex-1 resize-none"} value={text} disabled={pending}
          onChange={(e) => setText(e.target.value)} placeholder={`同时发给 ${targets.length} 个会话…`} />
        <button className={primary} onClick={() => void run(broadcast)} disabled={busy || !targets.length || !text.trim()}>发送</button>
      </div>}
      </fieldset>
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
