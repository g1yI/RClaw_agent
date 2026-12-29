import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { api } from "../lib/api";

type Changes = Record<number, string | null>;
const empty: Changes = {};

export function useHistoryChanges(chat: string, instance: string | null) {
  const [state, setState] = useState({ chat, instance, changes: empty });
  const request = useRef(0);
  useEffect(() => {
    if (!chat || instance === "") return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const refresh = () => {
      const n = ++request.current;
      void api.syncMessageEdits(chat, instance, null).then((changes) => {
        if (request.current !== n) return;
        setState((s) => s.chat === chat && s.instance === instance &&
          JSON.stringify(changes) === JSON.stringify(s.changes) ? s : { chat, instance, changes });
      }).catch(() => {
        if (request.current === n) setState({ chat, instance, changes: empty });
      });
    };
    refresh();
    const unsub = api.onSync(() => {
      clearTimeout(timer);
      timer = setTimeout(refresh, 300);
    });
    return () => {
      ++request.current;
      clearTimeout(timer);
      void unsub.then((fn) => fn()).catch(() => {});
    };
  }, [chat, instance]);
  const changes = chat === state.chat && instance === state.instance ? state.changes : empty;
  const save = async (id: number, text: string | null) => {
    const n = ++request.current;
    const next = await api.syncMessageEdits(chat, instance, [id, text]);
    if (n === request.current) setState({ chat, instance, changes: next });
  };
  return { changes, save };
}

export function displayedText(text: string, change?: string | null) {
  return change == null ? text : change || "［已撤回］";
}

export function HistoryChange({ history, id, text, menuClass, onClose }: {
  history: ReturnType<typeof useHistoryChanges>;
  id?: number;
  text: string;
  menuClass?: string;
  onClose?: () => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    if (draft !== null && !dialog.current?.open) dialog.current?.showModal();
  }, [draft]);
  if (!id || history.changes[id] === undefined) return null;
  const change = history.changes[id];
  const close = () => { setDraft(null); onClose?.(); };
  const save = async (value: string | null) => {
    setSaving(true);
    try {
      await history.save(id, value);
      close();
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };
  return <>
    <button className={menuClass ?? "mx-1 text-[11px] text-gray-500 hover:text-indigo-300"}
      title="更正、撤回或恢复多端显示" onClick={() => { setError(""); setDraft(change ?? text); }}>
      {menuClass ? "更正或恢复多端显示" : change === null ? "更正" : change === "" ? "恢复" : "已更正"}
    </button>
    {draft !== null && createPortal(
      <dialog ref={dialog} className="m-auto w-[min(92vw,30rem)] max-w-lg rounded-xl bg-[#161a22] p-5 text-sm text-gray-200 backdrop:bg-black/50"
        onCancel={close} onContextMenu={(e) => e.stopPropagation()} onClick={(e) => e.stopPropagation()}>
        <h3 className="font-medium">更正多端显示</h3>
        <p className="my-3 text-xs text-gray-400">只改变已配对设备的聊天显示。原始记录、附件、已有分支和模型上下文会保留。撤回后可恢复原文。</p>
        <textarea className="w-full rounded border border-gray-600 bg-transparent p-2" rows={6}
          value={draft} onChange={(e) => setDraft(e.target.value)} />
        {error && <p className="text-xs text-red-400">{error}</p>}
        <div className="mt-3 flex flex-wrap justify-end gap-4 text-xs">
          <button onClick={close}>取消</button>
          {change !== null && <button disabled={saving} onClick={() => void save(null)}>恢复原文</button>}
          {change !== "" && <button disabled={saving} onClick={() => void save("")}>撤回</button>}
          <button disabled={saving || !draft.trim()} className="text-indigo-300 disabled:opacity-40" onClick={() => void save(draft)}>保存更正</button>
        </div>
      </dialog>, document.body
    )}
  </>;
}
