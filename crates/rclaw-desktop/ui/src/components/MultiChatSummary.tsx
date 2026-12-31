import { useEffect, useState } from "react";
import type { MultiChatSummary } from "../lib/api";
import { useFocusTrap } from "../lib/focusTrap";
import { writeClipboard } from "../lib/syncUi";
import { AssistantMarkdown } from "./Markdown";
import { SearchIcon, TrashIcon } from "./NavIcons";

const templates = [
  { id: "standard", title: "综合总结", hint: "归纳共识与分歧", path: "M3 3h10v10H3z M5.5 6h5m-5 2.2h5m-5 2.2h3" },
  { id: "concise", title: "精简要点", hint: "提炼结论和建议", path: "M3 4h.3M6 4h7M3 8h.3M6 8h7M3 12h.3M6 12h4" },
  { id: "detailed", title: "深入分析", hint: "评估依据与不足" },
  { id: "comparison", title: "对比表格", hint: "按关键维度比较", path: "M2 3h12v10H2z M2 6h12M2 9.5h12M6 6v7M10 6v7" },
];

const panel = "rounded-xl border border-[#2a2f3a] bg-[#141821]";

export function SummaryIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor"
      strokeWidth="1.45" strokeLinejoin="round" strokeLinecap="round" aria-hidden="true">
      <path d="M6.6 2.5c.9 4.3 1.8 5.3 5.7 6-3.9.8-4.8 1.8-5.7 6-.8-4.2-1.8-5.2-5.4-6 3.6-.7 4.6-1.7 5.4-6ZM12.7 1v4m-2-2h4" />
    </svg>
  );
}

export function SummaryForm({ answers, total, pending, running, onChoose }: {
  answers: number;
  total: number;
  pending: boolean;
  running: boolean;
  onChoose: (mode: string) => void;
}) {
  return <section aria-label="新建总结">
    <div className="mb-3 flex items-center justify-between gap-2">
      <h3 className="text-sm font-semibold">新建总结</h3>
      <span className="text-xs tabular-nums text-gray-400">{total} 个会话 · {answers} 份回答可用</span>
    </div>
    <div className="grid grid-cols-2 gap-2 sm:grid-cols-4 sm:gap-3">
      {templates.map(({ id, title, hint, path }) =>
        <button key={id} className={panel + " min-w-0 p-3 text-left enabled:hover:border-indigo-400 enabled:hover:bg-indigo-500/10 disabled:opacity-50"}
          disabled={pending || running || !answers} onClick={() => onChoose(id)}>
          <span className="flex items-center gap-2 text-sm font-semibold text-indigo-200">
            {path ? <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" aria-hidden="true"><path d={path} /></svg> : <SearchIcon />}
            {title}
          </span>
          <span className="mt-1 block text-xs text-gray-400">{hint}</span>
        </button>)}
    </div>
    <p role="status" className="mt-2 text-xs leading-5 text-gray-400">
      {running ? "还有会话正在回复，完成后即可新建总结。"
        : !answers ? "暂无可用回答。请先返回分组提问。"
        : "选择方式后，会将最近的问答填入新会话。你可以修改草稿、选择模型，再点击发送。"}
    </p>
  </section>;
}

export const summaryModeTitle = (mode: string) => templates.find((t) => t.id === mode)?.title ?? "对话总结";
const summaryInfo = (item: MultiChatSummary) => new Date(item.ts * 1000).toLocaleString() + " · " + item.model;

function SummarySnippet({ item, latest }: { item: MultiChatSummary; latest?: boolean }) {
  return <span className="block min-w-0 flex-1 text-sm">
    <span className="font-semibold">{summaryModeTitle(item.template)}</span>
    {latest && <span className="ml-2 text-xs text-indigo-300">最新</span>}
    <span className="mt-1 block break-words text-xs text-gray-400">{summaryInfo(item)}</span>
    <span className="mt-2 line-clamp-2 break-words text-gray-300">{item.content.slice(0, 180)}</span>
  </span>;
}

export function SummaryRecord({ item, latest, selected, onToggle, onDelete, pending, onError }: {
  item: MultiChatSummary;
  latest: boolean;
  selected?: boolean;
  onToggle: () => void;
  onDelete?: () => void;
  pending: boolean;
  onError: (message: string) => void;
}) {
  const [expanded, setExpanded] = useState(latest);
  const [copied, setCopied] = useState(false);
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 1800);
    return () => window.clearTimeout(timer);
  }, [copied]);
  if (selected !== undefined) {
    return <label className={`flex cursor-pointer items-start gap-3 rounded-xl border p-3 sm:p-4 ${selected
      ? "border-indigo-500 bg-indigo-500/10" : "border-[#2a2f3a] bg-[#141821] hover:bg-[#1a2030]"}`}>
      <input type="checkbox" className="mt-0.5 h-4 w-4 shrink-0 accent-indigo-500"
        checked={selected} disabled={pending} onChange={onToggle} />
      <SummarySnippet item={item} latest={latest} />
    </label>;
  }
  return (
    <article className={panel + " px-3 sm:px-4"}>
      <div className="sticky top-0 flex items-center gap-1.5 bg-[#141821]">
        <button aria-expanded={expanded} onClick={() => setExpanded(!expanded)}
          className="flex min-h-11 min-w-0 flex-1 items-center gap-2 text-left text-sm font-semibold">
          <svg className={expanded ? "" : "-rotate-90"} width="14" height="14" viewBox="0 0 16 16" fill="none"
            stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            <path d="m3 6 5 5 5-5" />
          </svg>
          {summaryModeTitle(item.template)}
          {latest && <span className="text-xs font-normal text-indigo-300">最新</span>}
        </button>
        {expanded && <button className="flex min-h-11 shrink-0 items-center gap-1.5 text-xs font-medium text-indigo-300 hover:underline" aria-live="polite"
          onClick={() => void writeClipboard(item.content).then(() => setCopied(true)).catch(() => onError("复制失败，请手动选择总结内容"))}>
          <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4"
            strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
            {copied ? <path d="m3 8 3 3 7-7" /> : <><rect x="5" y="5" width="9" height="9" rx="1.5" /><path d="M10.5 3V2H3.5A1.5 1.5 0 0 0 2 3.5v7h1" /></>}
          </svg>
          {copied ? "已复制" : "复制总结"}
        </button>}
        {onDelete && <button className="flex h-10 w-10 shrink-0 items-center justify-center rounded-lg text-gray-400 hover:bg-[#1a2030] hover:text-red-400 disabled:opacity-50"
          disabled={pending} aria-label={`删除总结 ${summaryModeTitle(item.template)} · ${summaryInfo(item)}`} title="删除这份总结"
          onClick={onDelete}><TrashIcon /></button>}
      </div>
      <p className="break-words pb-3 text-xs text-gray-400">{summaryInfo(item)}</p>
      {!expanded && <p className="mb-3 line-clamp-2 break-words text-sm text-gray-300">{item.content.slice(0, 180)}</p>}
      {expanded && <div className="border-t border-[#2a2f3a] pb-4 pt-1">
        <AssistantMarkdown content={item.content} className="select-text text-sm text-gray-200 [&_h1]:text-lg [&_h2]:text-base" />
      </div>}
    </article>
  );
}

export function SummaryDeleteDialog({ items, stale, pending, onCancel, onConfirm }: {
  items: MultiChatSummary[];
  stale: boolean;
  pending: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  const dialog = useFocusTrap<HTMLDivElement>();
  return <div className="absolute inset-0 z-50 flex items-center justify-center bg-black/50 p-4">
    <div ref={dialog} role="alertdialog" aria-modal="true" aria-labelledby="delete-summary-title" tabIndex={-1}
      className={panel + " flex max-h-[85vh] w-full max-w-md flex-col gap-3 p-4 text-sm"}>
      <h3 id="delete-summary-title" className="font-semibold">删除这 {items.length} 份总结？</h3>
      <ul className="min-h-0 overflow-y-auto overscroll-contain">
        {items.map((item) => <li key={item.id} className="border-t border-[#2a2f3a] py-3"><SummarySnippet item={item} /></li>)}
      </ul>
      {stale ? <p role="alert" className="text-red-400">所选总结已变化，请取消后重新选择。</p>
        : <p className="text-xs leading-5 text-gray-400">分组和子会话会保留。总结删除后无法恢复，已同步的总结也将从其他设备删除。</p>}
      <div className="flex shrink-0 justify-end gap-3">
        <button className="px-3 py-2" disabled={pending} onClick={onCancel}>取消</button>
        <button className="rounded-lg bg-red-500 px-3 py-2 font-medium text-white disabled:opacity-50"
          disabled={pending || stale} onClick={onConfirm}>{pending ? "正在删除…" : `删除 ${items.length} 份总结`}</button>
      </div>
    </div>
  </div>;
}
