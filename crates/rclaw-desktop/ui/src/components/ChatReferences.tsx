import { useEffect, useMemo, useRef, useState } from "react";
import { api, type ChatMeta, type MultiChatBrief } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { useFocusTrap } from "../lib/focusTrap";
import { sidebarSessions, summaryMode } from "../lib/multiSession";
import { toggleExcerpt, type ChatExcerpt } from "../lib/chatReferences";
import { ChatsIcon, SearchIcon } from "./NavIcons";

const panel = "rounded-xl border border-[#2a2f3a] bg-[#141821]";
const action = "min-h-10 shrink-0 rounded-lg px-2 text-xs font-medium text-indigo-300 hover:bg-indigo-500/10 disabled:opacity-40";
const primary = "min-h-10 shrink-0 rounded-lg bg-indigo-600 px-4 text-sm font-medium text-white hover:bg-indigo-500 disabled:opacity-40";
type Source = { title: string; kind: string } & ({ chat: string; record: number } | { group: string });
type Reply = ChatExcerpt & { info: string };

export function ReferenceIcon() {
  return <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor"
    strokeWidth="1.8" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
    <path d="M21 14a3 3 0 0 1-3 3H9l-5 4v-4.8A3 3 0 0 1 3 14V6a3 3 0 0 1 3-3h12a3 3 0 0 1 3 3Z" />
    <path d="M8 8h2v2a3 3 0 0 1-2 2.8M14 8h2v2a3 3 0 0 1-2 2.8" />
  </svg>;
}

export function ExcerptStrip({ items, review, remove }: {
  items: ChatExcerpt[]; review: () => void; remove: (item: ChatExcerpt) => void;
}) {
  return <div className="mx-2 mt-2 flex items-center gap-1 text-xs text-indigo-200">
    <button className="flex h-9 shrink-0 items-center gap-1 rounded-lg px-1.5 hover:bg-indigo-500/10"
      aria-label={`查看已选的 ${items.length} 段引用`} onClick={review}><ReferenceIcon />引用 {items.length}</button>
    <div className="flex min-w-0 gap-1.5 overflow-x-auto overscroll-contain">
      {items.map((item, i) =>
        <div key={i} className="flex shrink-0 items-center rounded-lg bg-indigo-500/10">
          <button className="h-9 max-w-32 truncate pl-2 text-left" title={item.title} onClick={review}>
            {i + 1} · {item.title}
          </button>
          <button className="h-9 w-8 shrink-0 text-base" aria-label={`移除第 ${i + 1} 段引用`} onClick={() => remove(item)}>×</button>
        </div>)}
    </div>
  </div>;
}

function Replies({ source, items, toggle, open }: {
  source: Source;
  items: ChatExcerpt[];
  toggle: (item: ChatExcerpt) => void;
  open: (reply: Reply) => void;
}) {
  const [replies, setReplies] = useState<Reply[]>([]);
  const [before, setBefore] = useState<number>();
  const [older, setOlder] = useState<number>();
  const [error, setError] = useState("");
  const [retry, setRetry] = useState(0);
  const [loading, setLoading] = useState(true);
  useEffect(() => {
    let active = true;
    setError("");
    setLoading(true);
    void (async () => {
      const { title, kind } = source;
      if ("group" in source) {
        const detail = await api.multiChatGet(source.group);
        if (active) setReplies(detail.summaries.slice().reverse().map((s) => ({
          source: "summary:" + s.id, title, kind, text: s.content,
          info: new Date(s.ts * 1000).toLocaleString() + " · " + s.model,
        })));
        return;
      }
      const page = await api.chatReferencePage(source.chat, source.record, before);
      if (!active) return;
      if (page.record_id !== source.record) throw new Error("会话记录已变化，请重新选择");
      const next = page.entries.map((m) => ({
        source: source.record + ":" + m.id, title, kind, text: m.content,
        info: new Date(m.ts * 1000).toLocaleString() + (m.model ? " · " + m.model : ""),
      })).filter((row) => row.text.trim());
      setReplies((prev) => before ? [...prev, ...next] : next);
      setOlder(page.has_older && page.oldest_id > 0 && (!before || page.oldest_id < before) ? page.oldest_id : undefined);
    })().catch((err) => { if (active) setError(String(err)); })
      .finally(() => { if (active) setLoading(false); });
    return () => { active = false; };
  }, [source, before, retry]);

  return <div className="min-h-0 flex-1 space-y-3 overflow-y-auto overscroll-contain p-4">
    {replies.map((reply) => {
      const selected = items.some((r) => r.source === reply.source && r.text === reply.text);
      return <div key={reply.source} className={panel + " px-3 pb-1 pt-3"}>
        <div className="break-words text-xs text-gray-400">{reply.info}</div>
        <button className="mt-2 block w-full text-left" onClick={() => open(reply)}>
          <span className="line-clamp-4 whitespace-pre-wrap text-sm leading-relaxed [overflow-wrap:anywhere]">{reply.text.slice(0, 360)}</span>
        </button>
        <div className="mt-2 flex items-center justify-between border-t border-[#2a2f3a]">
          <button className={action} onClick={() => open(reply)}>查看并选段</button>
          <button className={action} aria-pressed={selected} onClick={() => toggle(reply)}>
            {selected ? "取消整条引用" : "引用整条"}
          </button>
        </div>
      </div>;
    })}
    {loading ? <p role="status">正在读取…</p> : error ? <div role="alert" className="break-words text-red-400">
      {error}<button className={action} onClick={() => setRetry((v) => v + 1)}>重试</button>
    </div> : older ? <button className={action + " w-full"} onClick={() => setBefore(older)}>加载更早的回复</button>
      : !replies.length && <p className="py-8 text-center text-gray-400">暂无可引用的{source.kind}</p>}
  </div>;
}

function Passage({ reply, items, add }: { reply: Reply; items: ChatExcerpt[]; add: (item: ChatExcerpt) => void }) {
  const ref = useRef<HTMLTextAreaElement>(null);
  const [selection, setSelection] = useState("");
  useEffect(() => {
    // 移动端拖动选择手柄时，WebView 不一定触发 input 的 select 事件。
    const update = () => {
      const el = ref.current;
      if (el && document.activeElement === el) setSelection(el.value.slice(el.selectionStart, el.selectionEnd));
    };
    document.addEventListener("selectionchange", update);
    return () => document.removeEventListener("selectionchange", update);
  }, []);
  const selected = items.some((r) => r.source === reply.source && r.text === selection);
  return <div className="flex min-h-0 flex-1 flex-col gap-3 p-4">
    <p className="text-xs leading-5 text-gray-400">长按或拖动选中文字，可从同一条回复摘录多段。</p>
    <textarea ref={ref} className={panel + " min-h-0 w-full flex-1 resize-none p-3 text-sm leading-relaxed outline-none focus:border-indigo-500"}
      aria-label="选取回复中的文字" readOnly value={reply.text}
      onSelect={(e) => {
        const el = e.currentTarget;
        setSelection(el.value.slice(el.selectionStart, el.selectionEnd));
      }} />
    <button className={primary} disabled={!selection.trim() || selected} onMouseDown={(e) => e.preventDefault()}
      onClick={() => add({ ...reply, text: selection })}>
      {selected ? "已加入引用" : selection.trim() ? `引用选中的 ${selection.length} 字` : "请先选中文字"}
    </button>
  </div>;
}

export function ChatReferencePicker({ chats, groups, current, items, review, onChange, onClose }: {
  chats: ChatMeta[];
  groups: MultiChatBrief[];
  current: string;
  items: ChatExcerpt[];
  review: boolean;
  onChange: (items: ChatExcerpt[]) => void;
  onClose: () => void;
}) {
  const [parallel, setParallel] = useState(false);
  const [query, setQuery] = useState("");
  const [source, setSource] = useState<Source>();
  const [reply, setReply] = useState<Reply>();
  const [reviewing, setReviewing] = useState(review);
  const search = query.trim().toLowerCase();
  const length = useMemo(() => items.reduce((sum, item) => sum + item.text.length, 0), [items]);
  const sources = useMemo(() => sidebarSessions(chats.filter((c) =>
    c.chat_id !== current && c.record_id && !c.chat_id.startsWith("grp-")), groups), [chats, current, groups]);
  const heading = reviewing ? "已选引用" : reply ? "选取片段" : source ? source.title : "引用对话";
  const root = useFocusTrap<HTMLDivElement>(heading);
  const back = () => {
    if (reviewing) setReviewing(false);
    else if (reply) setReply(undefined);
    else if (source) setSource(undefined);
    else onClose();
  };
  useBackClose(true, back);
  const toggle = (item: ChatExcerpt) => onChange(toggleExcerpt(items, item));
  const matches = (s: string) => s.toLowerCase().includes(search);
  const row = (chat: ChatMeta, group?: MultiChatBrief) => {
    const name = chat.title || "未命名对话";
    const summary = summaryMode(chat.chat_id);
    const position = group ? group.member_ids.indexOf(chat.chat_id) + 1 : 0;
    const member = summary ? "总结会话" : "会话 " + position;
    const title = group ? group.title + " · " + member : name;
    // 跨端合并可能超过 8 人。引用表头必须是同步端能识别的格式，避免把引文中的路径当作附件。
    const kind = !group || position > 8 ? "助手回复" : summary ? "并行对话总结" : "并行对话 · " + member;
    return <button key={chat.chat_id} className="flex w-full items-center gap-2 rounded-lg px-2 py-3 text-left hover:bg-[#1a2030]"
      onClick={() => setSource({ chat: chat.chat_id, record: chat.record_id!, title, kind })}>
      {group ? <span className="shrink-0 text-xs text-indigo-300">{member}</span> : <ChatsIcon />}
      <span className="min-w-0 flex-1 truncate" title={name}>{name}</span>
      {chat.archived && <span className="shrink-0 text-xs text-gray-400">已归档</span>}
      <span className="text-gray-400">›</span>
    </button>;
  };
  const plain = sources.chats.filter((c) => matches(c.title || "未命名对话"));
  const grouped = sources.groups.filter((g) => matches(g.title) || g.sessions.some((m) => matches(m.title)));
  return <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 sm:p-4"
    onTouchStart={(e) => e.stopPropagation()}
    onClick={(e) => { if (e.target === e.currentTarget) onClose(); }}>
    <div ref={root} role="dialog" aria-modal="true" aria-label="引用对话"
      className="flex h-full min-h-0 w-full max-w-xl flex-col bg-[#0f131b] text-sm text-gray-200 shadow-xl sm:max-h-[42rem] sm:rounded-2xl sm:border sm:border-[#2a2f3a]"
      style={{ paddingTop: "env(safe-area-inset-top)", paddingBottom: "env(safe-area-inset-bottom)" }}>
      <header className="flex shrink-0 items-center gap-2 border-b border-[#2a2f3a] p-2">
        {reviewing || source ? <button className="h-10 w-10 shrink-0 rounded-lg hover:bg-[#1a2030]" onClick={back} aria-label="返回">←</button>
          : <span className="ml-2 text-indigo-300"><ReferenceIcon /></span>}
        <h2 className="min-w-0 flex-1 truncate font-semibold" title={heading}>{heading}</h2>
        <button aria-label="关闭引用对话" className="h-10 w-10 shrink-0 rounded-lg text-xl text-gray-400 hover:bg-[#1a2030]" onClick={onClose}>×</button>
      </header>
      {reviewing && <div className="min-h-0 flex-1 space-y-3 overflow-y-auto overscroll-contain p-4">
        {items.map((item, i) => <article className={panel + " px-3 pb-3"} key={i}>
          <div className="flex items-center gap-2">
            <h3 className="min-w-0 flex-1 truncate font-medium text-indigo-200" title={item.title}>{i + 1} · {item.title}</h3>
            <button className={action} onClick={() => toggle(item)}>移除</button>
          </div>
          <p className="text-selectable select-text whitespace-pre-wrap leading-relaxed [overflow-wrap:anywhere]">{item.text}</p>
        </article>)}
        <button className={action + " w-full"} onClick={() => { setReviewing(false); setReply(undefined); setSource(undefined); }}>＋ 继续添加</button>
      </div>}
      <div className={reviewing ? "hidden" : "flex min-h-0 flex-1 flex-col"}>
        {source ? <>
          <div className={reply ? "hidden" : "flex min-h-0 flex-1 flex-col"}>
            <Replies key={"chat" in source ? source.chat : source.group} source={source} items={items} toggle={toggle} open={setReply} />
          </div>
          {reply && <Passage reply={reply} items={items} add={(item) => { toggle(item); setReply(undefined); }} />}
        </> : <>
          <div className="px-4 pt-3">
            <div className="mb-3 grid grid-cols-2 gap-1 rounded-xl bg-[#1a2030] p-1">
              {["普通对话", "并行对话"].map((name, i) => <button key={name} aria-pressed={parallel === !!i}
                className={`rounded-lg py-2 font-medium ${parallel === !!i ? "bg-[#141821] text-indigo-200 shadow-sm" : "text-gray-400"}`}
                onClick={() => { setParallel(!!i); setQuery(""); }}>{name}</button>)}
            </div>
            <label className="flex items-center gap-2 rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 text-gray-400 focus-within:border-indigo-500">
              <SearchIcon />
              <input type="search" placeholder="搜索对话或分组" aria-label="搜索对话或分组" value={query} onChange={(e) => setQuery(e.target.value)}
                className="h-10 min-w-0 flex-1 bg-transparent text-gray-200 outline-none" />
            </label>
          </div>
          <div key={String(parallel)} className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-3 py-2">
            {parallel ? grouped.map((g) => <section key={g.id} className={panel + " mb-2 p-2"}>
              <div className="flex items-center gap-1 border-b border-[#2a2f3a] pl-2">
                <h3 className="min-w-0 flex-1 truncate font-semibold" title={g.title}>{g.title}</h3>
                <button className={action} onClick={() => setSource({ group: g.id, title: g.title + " · 总结", kind: "并行对话总结" })}>旧版总结</button>
              </div>
              {g.members.map((m) => row(m, g))}
              {g.summaries.length > 0 && <details className="border-t border-[#2a2f3a]" open={!!search}>
                <summary className="cursor-pointer px-2 py-3 text-xs text-indigo-300">总结会话 · {g.summaries.length}</summary>
                {g.summaries.map((m) => row(m, g))}
              </details>}
            </section>) : plain.map((chat) => row(chat))}
            {!(parallel ? grouped : plain).length && <p className="py-10 text-center text-gray-400">{search ? "没有匹配的对话" : "暂无其他对话"}</p>}
          </div>
        </>}
      </div>
      {!reply && <footer className="shrink-0 border-t border-[#2a2f3a] px-4 py-3">
        <p className="mb-2 text-xs leading-5 text-gray-400">引用随当前消息发送，只包含选中文字、编号和来源类型。</p>
        <div className="flex items-center justify-between gap-2">
          <button className={action} disabled={!reviewing && !items.length} onClick={() => setReviewing(!reviewing)}>
            {reviewing ? "返回选择" : `已选 ${items.length} 段`} · {length.toLocaleString()} 字
          </button>
          <button className={primary} onClick={onClose}>完成</button>
        </div>
      </footer>}
    </div>
  </div>;
}
