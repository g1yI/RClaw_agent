import { useEffect, useState } from "react";
import type { MultiChatSummary, SummaryPreview } from "../lib/api";
import type { SummaryJob } from "../lib/useSummaryJobs";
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

export function SummaryStatus({ job }: { job?: SummaryJob }) {
  if (!job) return null;
  return <span role="status" className={`shrink-0 text-xs ${job.state === "failed" ? "text-amber-400" : "text-indigo-300"}`}>
    {job.state === "running" ? "正在总结" : job.state === "saved" ? "总结完成" : "总结失败"}
  </span>;
}

export function SummaryIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor"
      strokeWidth="1.45" strokeLinejoin="round" strokeLinecap="round" aria-hidden="true">
      <path d="M6.6 2.5c.9 4.3 1.8 5.3 5.7 6-3.9.8-4.8 1.8-5.7 6-.8-4.2-1.8-5.2-5.4-6 3.6-.7 4.6-1.7 5.4-6ZM12.7 1v4m-2-2h4" />
    </svg>
  );
}

interface Props {
  template: string;
  onTemplate: (value: string) => void;
  model: string;
  onModel: (value: string) => void;
  options: { value: string; label: string }[];
  answers: number;
  total: number;
  preview?: SummaryPreview;
  pending: boolean;
}

export function SummaryForm({ template, onTemplate, model, onModel, options, answers, total, preview, pending }: Props) {
  if (preview) {
    const { sources, omitted } = preview;
    return <>
      <div className={panel + " p-4 text-sm"}>
        <div className="flex items-center justify-between gap-2">
          <h3 className="font-semibold">接收方</h3>
          <span className="text-xs text-indigo-300">{templates.find((t) => t.id === template)?.title}</span>
        </div>
        <div className="mt-2 break-all font-medium">{preview.model}</div>
        <div className="mt-1 break-all text-xs text-gray-400">{preview.endpoint}</div>
      </div>
      <div className={panel + " px-4 text-sm"}>
        <h3 className="flex items-center justify-between py-3 font-semibold">问答来源
          <span className="text-xs font-normal text-gray-400">已选取 {sources.length} 份回答</span>
        </h3>
        {sources.map((source, i) => (
          <div key={i} className="flex items-center gap-3 border-t border-[#2a2f3a] py-3">
            <span className="min-w-0 flex-1 break-words">{source.label}</span>
            <span className="shrink-0 text-xs tabular-nums text-gray-400">{source.chars.toLocaleString()} 字</span>
          </div>
        ))}
      </div>
      {omitted > 0 && <p role="status" className="text-sm text-amber-400">受模型输入长度限制，已省略 {omitted} 份回答。</p>}
      {sources.length === 1 && <p className="text-xs text-gray-400">只有一份回答可用，本次只能总结这份回答。</p>}
      <details className={panel + " px-4"}>
        <summary className="cursor-pointer py-3 text-sm font-medium">查看完整发送内容</summary>
        <pre className="select-text whitespace-pre-wrap border-t border-[#2a2f3a] py-3 font-sans text-xs leading-5 text-gray-300 [overflow-wrap:anywhere]">{preview.prompt}</pre>
      </details>
      <p className="text-xs leading-5 text-gray-400">
        {pending ? "可以先返回分组，完成后在「总结记录」中查看。" : "确认后会将上述内容发送给所选模型。付费模型可能产生费用。"}
      </p>
    </>;
  }
  return <>
    <fieldset disabled={pending} className="min-w-0">
      <legend className="mb-3 text-sm font-semibold">总结方式</legend>
      <div className="grid grid-cols-2 gap-2 sm:gap-3">
        {templates.map(({ id, title, hint, path }) => {
          const selected = id === template;
          return <label key={id} className={`cursor-pointer rounded-xl border p-3 has-[:focus-visible]:outline has-[:focus-visible]:outline-2 has-[:focus-visible]:outline-offset-2 sm:p-4 ${selected
            ? "border-indigo-500 bg-indigo-500/10" : "border-[#2a2f3a] bg-[#141821] hover:bg-[#1a2030]"}`}>
            <input type="radio" name="summary-template" className="sr-only" aria-label={title} value={id}
              checked={selected} onChange={() => onTemplate(id)} />
            <span className={`flex items-center gap-1.5 text-sm font-semibold ${selected ? "text-indigo-200" : "text-gray-200"}`}>
              {path ? <svg width="16" height="16" aria-hidden="true" viewBox="0 0 16 16" fill="none" stroke="currentColor"
                strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round"><path d={path} /></svg> : <SearchIcon />}
              {title}
              {selected && <svg width="16" height="16" className="ml-auto" viewBox="0 0 16 16" fill="none"
                stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="m3 8 3 3 7-7" /></svg>}
            </span>
            <span className="mt-2 block text-xs leading-5 text-gray-400">{hint}</span>
          </label>;
        })}
      </div>
    </fieldset>
    <label className="mt-2 text-sm font-semibold">总结模型
      <select className="mt-3 block w-full min-w-0 truncate rounded-xl border border-[#2a2f3a] bg-[#141821] px-3 py-3 text-sm font-normal"
        aria-label="总结模型" disabled={pending} value={model} onChange={(e) => onModel(e.target.value)}>
        <option value="paid">当前默认付费模型</option>
        {!model && <option value="" disabled>原模型已不可用，请重新选择</option>}
        {options.map(({ value, label }) => <option key={value} value={value}>{label}</option>)}
      </select>
    </label>
    <p className="text-xs leading-5 text-gray-400">
      {answers ? `${total} 个会话，${answers} 份回答可用。每个会话只取最近一次在本机完成的问答，发送前可预览。`
        : "还没有可总结的回答。请先返回分组提问。"}
    </p>
  </>;
}

const summaryTitle = (item: MultiChatSummary) => templates.find((t) => t.id === item.template)?.title ?? "对话总结";
const summaryInfo = (item: MultiChatSummary) => new Date(item.ts * 1000).toLocaleString() + " · " + item.model;

function SummarySnippet({ item, latest }: { item: MultiChatSummary; latest?: boolean }) {
  return <span className="block min-w-0 flex-1 text-sm">
    <span className="font-semibold">{summaryTitle(item)}</span>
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
          {summaryTitle(item)}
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
          disabled={pending} aria-label={`删除总结 ${summaryTitle(item)} · ${summaryInfo(item)}`} title="删除这份总结"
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
