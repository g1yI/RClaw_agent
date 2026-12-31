import { useEffect, useState } from "react";
import { api, type ChatMeta, type ChatsBulkChatRef, type MultiChatBrief, type MultiChatDto } from "../lib/api";
import { useFocusTrap } from "../lib/focusTrap";
import { activeMemberGroup, summaryChats, summaryMode } from "../lib/multiSession";

interface Props {
  id: string;
  title: string;
  groups: MultiChatBrief[];
  chats: ChatMeta[];
  refreshChats: (options: { throwOnError: boolean }) => Promise<ChatMeta[]>;
  busy: boolean;
  isBusy: (id: string) => boolean;
  onCancel: () => void;
  onConfirm: (targets: ChatsBulkChatRef[], purge: boolean) => void;
}

export default function MultiChatDeleteDialog({
  id, title, groups, chats, refreshChats, busy, isBusy, onCancel, onConfirm,
}: Props) {
  const dialog = useFocusTrap<HTMLDivElement>();
  const legacy = !id.startsWith("ms-");
  const [members, setMembers] = useState<Array<MultiChatDto["members"][number] & {
    recordId?: number;
  }>>();
  const [error, setError] = useState("");
  // 勾选绑定当时的记录，不能误删同步期间同名重建的新会话。
  const [selected, setSelected] = useState(new Map<string, number>());
  // 彻底删除只授权给本次勾选的清单。每次增减或重选都会创建新的 Map。
  const [purgeSelection, setPurgeSelection] = useState<typeof selected>();
  const purge = selected === purgeSelection;
  useEffect(() => {
    if (legacy) return;
    let cancelled = false;
    // 先固定行身份再读预览。弹窗打开期间重建的同名记录必须重新确认。
    void refreshChats({ throwOnError: true })
      .then(async (snapshot) => {
        if (cancelled) return;
        const detail = await api.multiChatGet(id);
        if (cancelled) return;
        setError("");
        const summaries = summaryChats(id, snapshot).filter((chat) => chat.record_id).map((chat) => ({
          id: chat.chat_id, label: "总结会话", preview: new Date(chat.updated_at).toLocaleString(),
        }));
        setMembers([...detail.members, ...summaries].filter((m) =>
          !snapshot.some((c) => c.chat_id === m.id && c.archived)
        ).map((member) => ({
          ...member,
          recordId: snapshot.find((chat) => chat.chat_id === member.id)?.record_id,
        })));
      })
      .catch((e) => {
        if (!cancelled) {
          setSelected(new Map());
          setMembers(undefined);
          setError(String(e));
        }
      });
    return () => { cancelled = true; };
  }, [id, legacy, refreshChats]);

  const rows = (members ?? []).map((m) => {
    const chat = chats.find((c) => c.chat_id === m.id);
    const status = chat?.record_id !== m.recordId ? "记录已变，请重新打开"
      : chat?.archived ? "已归档" : !m.recordId ? "不在本机" : isBusy(m.id) ? "正在工作" : "";
    return { ...m, chat, status };
  });
  const available = new Map(rows.flatMap(({ chat, status }) =>
    !status && chat?.record_id ? [[chat.chat_id, chat.record_id] as const] : []));
  const stale = [...selected].some(([key, record]) => available.get(key) !== record);
  const all = available.size > 0 && selected.size === available.size && !stale;
  const others = groups.filter((g) => g.id !== id);
  const shared = [...selected.keys()].some((chat) => activeMemberGroup(chat, others, null));
  const summaryRows = rows.filter((m) => summaryMode(m.id));
  const sections = [
    { label: "子会话", items: rows.filter((m) => !summaryMode(m.id)) },
    { label: "总结会话", items: summaryRows },
  ];
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-4">
      <div ref={dialog} role="alertdialog" aria-modal="true" aria-label="删除分组"
        className="flex max-h-[85vh] w-full max-w-md flex-col gap-3 overflow-y-auto overscroll-contain rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 text-sm text-gray-200">
        <div className="min-h-24 space-y-3 overflow-y-auto">
          <h2 className="line-clamp-2 break-words font-semibold">删除「{title}」？</h2>
          <p className="text-gray-400">{legacy ? "旧版对比记录和总结" : "分组和旧版总结"}将随分组同步从所有设备删除，不进入会话回收站。</p>
          {!legacy && <>
            <p className="text-gray-400">可勾选要一起删除的子会话和总结会话。未勾选的会话和「设置 → 已归档的会话」中的记录会保留。</p>
            {error ? <p role="alert" className="break-words text-red-400">无法读取子会话，当前只能删除分组。{error}</p>
              : !members ? <p>正在读取子会话…</p> : <>
                {!!rows.length && <label className="flex items-center gap-2">
                  <input type="checkbox" className="h-4 w-4 accent-indigo-500" checked={all}
                    disabled={busy || (!available.size && !selected.size)}
                    onChange={() => setSelected(all || stale ? new Map() : available)} />
                  {stale ? "清空选择" : "全选可删除的会话" + (summaryRows.length ? "（含总结）" : "")} · 已选 {selected.size}
                </label>}
                {sections.map((section) => section.items.length > 0 && <div key={section.label}>
                  <h3 className="mb-1 text-xs text-indigo-300">{section.label} · {section.items.length}</h3>
                  {section.items.map(({ id, label, preview, chat, status }) =>
                    <label key={id} className="flex items-center gap-2 border-t border-[#2a2f3a] py-2">
                      <input type="checkbox" className="h-4 w-4 shrink-0 accent-indigo-500"
                        checked={selected.has(id)} disabled={busy || (!!status && !selected.has(id))}
                        onChange={(e) => {
                          const next = new Map(selected);
                          if (e.target.checked && chat?.record_id) next.set(id, chat.record_id);
                          else next.delete(id);
                          setSelected(next);
                        }} />
                      <span className="min-w-0 flex-1">
                        <span className="block truncate">{label}{chat?.title ? " · " + chat.title : ""}</span>
                        {preview && <span className="block truncate text-xs text-gray-400">{preview}</span>}
                      </span>
                      <span className="text-xs text-gray-400">{status || (chat?.archived ? "已归档" : "")}</span>
                    </label>)}
                </div>)}
              </>}
          </>}
        </div>
        {stale ? <p role="alert" className="shrink-0 text-red-400">所选会话已变化或正在工作，请重新选择。</p>
          : !!selected.size && <div className="shrink-0 space-y-2 border-t border-[#2a2f3a] pt-3 text-xs leading-relaxed">
            {shared && <p className="text-amber-400">删除后，其他分组也无法访问这些共用会话。</p>}
            <p className="text-gray-300">已同步会话将从所有设备删除，默认按各端回收站设置保留（0 天不保留）。仅本机或尚未完成首次同步的会话无法恢复。</p>
            <label className="flex cursor-pointer items-start gap-2 text-red-400">
              <input type="checkbox" className="mt-0.5 h-4 w-4 shrink-0 accent-red-500"
                disabled={busy} checked={purge} onChange={(e) => setPurgeSelection(e.target.checked ? selected : undefined)} />
              彻底删除，所有设备均跳过回收站，无法恢复
            </label>
          </div>}
        <div className="flex shrink-0 justify-end gap-3">
          <button className="px-3 py-2" onClick={onCancel}>取消</button>
          <button className="rounded-lg bg-red-500 px-3 py-2 text-white disabled:opacity-50"
            disabled={busy || stale || (!legacy && !members && !error)}
            onClick={() => onConfirm(Array.from(selected, ([chat_id, record_id]) => ({ chat_id, record_id })), purge)}>
            {selected.size ? `${purge ? "彻底删除" : "删除"}分组和 ${selected.size} 个会话` : legacy ? "删除" : "仅删除分组"}
          </button>
        </div>
      </div>
    </div>
  );
}
