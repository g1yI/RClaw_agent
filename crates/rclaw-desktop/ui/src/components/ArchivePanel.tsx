import { useEffect, useMemo, useState } from "react";
import type { ChatMeta, ChatsBulkChatRef, MultiChatBrief, SyncSessionMark } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { activeMemberGroup, summaryMode } from "../lib/multiSession";
import { syncTitle } from "../lib/syncUi";
import { summaryModeTitle } from "./MultiChatSummary";
import { ArchiveIcon, SearchIcon } from "./NavIcons";
import { SyncMarkTags } from "./SyncBits";
import { UnreadBadge } from "./UnreadBadge";

export interface ArchivePanelProps {
  chats: ChatMeta[];
  groups: MultiChatBrief[];
  syncMarks: Record<string, SyncSessionMark>;
  busy: boolean;
  onBatchDelete: (targets: ChatsBulkChatRef[]) => void;
  onRestore: (id: string, recordId: number) => Promise<void>;
  onMenu: (id: string, title: string, recordId: number, x: number, y: number, trigger: HTMLElement) => void;
}

export default function ArchivePanel({ chats, groups, syncMarks, busy, onBatchDelete, onRestore, onMenu }: ArchivePanelProps) {
  const [query, setQuery] = useState("");
  const [restoring, setRestoring] = useState<number>();
  const [selected, setSelected] = useState<Map<string, number>>();
  useBackClose(!!selected, () => setSelected(undefined));
  const rows = useMemo(() => chats.flatMap((chat) => {
    const { chat_id: id, record_id: recordId } = chat;
    if (!chat.archived || recordId === undefined) return [];
    const group = activeMemberGroup(id, groups, null);
    const mode = summaryMode(id);
    const label = mode ? summaryModeTitle(mode) : group ? "会话 " + (group.member_ids.indexOf(id) + 1) : "";
    const groupTitle = group && (group.title || "并行对话");
    const time = new Date(chat.updated_at).toLocaleString();
    // 自动生成的总结标题是提示词，普通成员的群发问题可能相同。按分组和成员位置区分。
    const title = syncTitle(chat.has_custom_title ? chat.title : label || chat.title || id, syncMarks[id]);
    const detail = [mode && "总结", groupTitle, chat.has_custom_title && label].filter(Boolean).join(" · ");
    const name = [detail, title, mode && time].filter(Boolean).join(" · ");
    return [{ id, recordId, title, detail, name, time, unread: !!chat.unread_reply_id, updated: chat.updated_at, original: chat.title }];
  }).sort((a, b) => b.updated - a.updated), [chats, groups, syncMarks]);
  const search = query.trim().toLowerCase();
  const visible = useMemo(() => search ? rows.filter((row) =>
    [row.name, row.original, row.id].some((value) => value.toLowerCase().includes(search))) : rows, [rows, search]);
  // 只提交当前搜索结果中仍在归档、且未被同步替换的记录。
  const targets = useMemo(() => selected ? visible.flatMap(({ id, recordId }) =>
    selected.get(id) === recordId ? [{ chat_id: id, record_id: recordId }] : []) : [], [visible, selected]);
  useEffect(() => {
    if (selected && (!rows.length || targets.length !== selected.size)) {
      setSelected(targets.length ? new Map(targets.map((t) => [t.chat_id, t.record_id])) : undefined);
    }
  }, [selected, targets, rows.length]);
  const all = visible.length > 0 && targets.length === visible.length;
  const Content = selected ? "label" : "div";

  return (
    <div className="h-full overflow-y-auto p-4">
      <div className="mx-auto max-w-2xl">
        <p className="text-xs leading-5 text-gray-400">恢复后，会话将回到侧栏或原来的并行分组。</p>
        <label className="mt-4 flex items-center gap-2 rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 text-gray-400 focus-within:border-indigo-400">
          <SearchIcon />
          <input type="search" value={query} onChange={(e) => { setQuery(e.target.value); if (selected) setSelected(new Map()); }}
            aria-label="搜索已归档的会话" placeholder="搜索会话或分组名称"
            className="h-10 min-w-0 flex-1 bg-transparent text-sm text-gray-100 outline-none" />
        </label>
        {!!rows.length && <div className="mt-2 flex items-center justify-between gap-2 text-xs text-gray-300">
          {selected ? <>
            <label className="flex h-9 cursor-pointer items-center gap-2 pl-3">
              <input type="checkbox" className="h-4 w-4 accent-indigo-500" checked={all}
                disabled={busy || !visible.length}
                onChange={() => setSelected(all ? new Map() : new Map(visible.map(({ id, recordId }) => [id, recordId])))} />
              全选
            </label>
            <button disabled={!targets.length || busy} onClick={() => onBatchDelete(targets)}
              className="ml-auto h-9 rounded-lg bg-red-500/10 px-3 text-red-400 hover:bg-red-500/20 disabled:opacity-50">
              删除（{targets.length}）
            </button>
          </> : <span className="text-gray-400 tabular-nums" role="status">
            {search ? `${visible.length} / ${rows.length}` : rows.length} 个会话 · 最近更新
          </span>}
          <button disabled={busy || restoring !== undefined} onClick={() => setSelected(selected ? undefined : new Map())}
            className="h-9 rounded-lg px-3 text-indigo-300 hover:bg-indigo-500/10 disabled:opacity-50">
            {selected ? "取消" : "多选"}
          </button>
        </div>}
        {!visible.length ? (
          <div className="mt-4 flex flex-col items-center gap-3 rounded-xl border border-dashed border-[#2a2f3a] py-10 text-sm text-gray-400">
            <ArchiveIcon />
            {search ? "没有匹配的会话" : "暂无已归档的会话"}
          </div>
        ) : (
          <ul className="mt-1 overflow-hidden rounded-xl border border-[#2a2f3a] bg-[#141821]">
            {visible.map(({ id, recordId, name, title, detail, time, unread }) => (
              <li key={recordId} data-chat-row
                className="flex items-center gap-1 border-b border-[#2a2f3a] py-3 pl-3 pr-1 last:border-b-0 hover:bg-[#1a1f29]"
                onContextMenu={(e) => {
                  if (selected) return;
                  e.preventDefault();
                  const trigger = e.currentTarget.querySelector<HTMLButtonElement>("button:last-child");
                  if (trigger && !trigger.disabled) onMenu(id, name, recordId, e.clientX, e.clientY, trigger);
                }}>
                <Content className={`mr-1 flex min-w-0 flex-1 items-center gap-3 ${selected ? "cursor-pointer" : ""}`} title={name}>
                  {selected && <input type="checkbox" className="h-4 w-4 shrink-0 accent-indigo-500"
                    disabled={busy} checked={selected.get(id) === recordId} aria-label={"选择 " + name}
                    onChange={(e) => {
                      const next = new Map(selected);
                      if (e.target.checked) next.set(id, recordId);
                      else next.delete(id);
                      setSelected(next);
                    }} />}
                  <span className="min-w-0 flex-1">
                    <span className="flex items-center gap-2">
                      <span className="truncate text-sm font-medium text-gray-100">{title}</span>
                      {unread && <UnreadBadge />}
                    </span>
                    {detail && <span className="mt-1 block truncate text-xs text-indigo-300">{detail}</span>}
                    <span className="mt-1 flex flex-wrap items-center gap-x-2 text-[11px] tabular-nums text-gray-400">
                      <span className="truncate">更新于 {time}</span>
                      <SyncMarkTags mark={syncMarks[id]} />
                    </span>
                  </span>
                </Content>
                {!selected && <>
                  <button className="h-9 shrink-0 rounded-lg bg-indigo-500/10 px-3 text-xs text-indigo-200 hover:bg-indigo-500/20 disabled:opacity-50"
                    disabled={busy || restoring !== undefined} aria-label={"恢复 " + name}
                    onClick={async () => {
                      setRestoring(recordId);
                      try { await onRestore(id, recordId); } finally { setRestoring(undefined); }
                    }}>{restoring === recordId ? "恢复中" : "恢复"}</button>
                  <button title="会话操作" aria-label={name + " 的更多操作"} disabled={busy || restoring === recordId}
                    className="h-10 w-10 shrink-0 rounded-lg text-xl text-gray-400 hover:bg-[#222938] hover:text-gray-100 disabled:opacity-40"
                    onClick={(e) => {
                      const rect = e.currentTarget.getBoundingClientRect();
                      onMenu(id, name, recordId, rect.right - 176, rect.bottom + 4, e.currentTarget);
                    }}>⋯</button>
                </>}
              </li>
            ))}
          </ul>
        )}
      </div>
    </div>
  );
}
