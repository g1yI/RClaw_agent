import { useEffect, useState } from "react";
import { api, type BotEntry, type BotMemory, type BotMemoryChange } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { useFocusTrap } from "../lib/focusTrap";
import { SYNC_BTN as BTN, SYNC_BTN_PRIMARY as PRIMARY, SYNC_INPUT as INPUT } from "../lib/syncUi";
import { SyncConfirm } from "./SyncBits";

const labels = { memory: "长期记忆", user: "用户画像", daily: "每日笔记" };
type Draft = { original: string | null; content: string; date: string };
type Deletion = Extract<BotMemoryChange, { action: "remove" | "remove_daily" | "reset" }>;

export default function BotMemoryPanel({ bot, onClose }: { bot: BotEntry; onClose: () => void }) {
  const [data, setData] = useState<BotMemory | null>(null);
  const [target, setTarget] = useState<keyof BotMemory>("memory");
  const [draft, setDraft] = useState<Draft | null>(null);
  const [pending, setPending] = useState<Deletion | null>(null);
  const [busy, setBusy] = useState(false);
  // 变更请求（保存/删除/重置）进行中：不能取消草稿或关闭面板，失败时保留草稿与结果。
  // 只读请求（刷新/列表/打开编辑）仍允许关闭，卸载后由 React 丢弃在途结果。
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const daily = target === "daily";
  const adding = draft?.original === null;
  const dateTaken = adding && daily && data?.daily.includes(draft.date);
  const total = data ? data.memory.length + data.user.length + data.daily.length : 0;

  function back() {
    if (saving) return;
    if (!draft) return onClose();
    setDraft(null);
    setError("");
  }
  useBackClose(true, back);
  // 弹窗内的 Tab 焦点循环；确认框打开时焦点在它的 trap 里（不属于本层 dialog），
  // 本层 trap 见焦点不在根内会直接让位。
  const trapRef = useFocusTrap<HTMLDivElement>(
    `${target}:${draft ? (adding ? "add" : "edit") : "list"}`,
  );

  async function load(change?: BotMemoryChange) {
    setBusy(true);
    if (change) setSaving(true);
    setError("");
    try {
      if (change) {
        await api.botMemoryUpdate(bot.name, change);
        setDraft(null);
      }
      setData(await api.botMemory(bot.name));
    } catch (e) {
      setError(String(e));
    } finally {
      setPending(null);
      setBusy(false);
      if (change) setSaving(false);
    }
  }
  useEffect(() => { void load(); }, [bot.name]);
  useEffect(() => {
    if (busy || saving || pending || draft) return;
    const un = api.onSync((event) => {
      if (event.kind === "reload" && event.what === "memory") void load();
    });
    return () => { void un.then((fn) => fn()); };
  }, [bot.name, busy, saving, pending, draft]);

  async function select(item: string, remove: boolean) {
    setBusy(true);
    setError("");
    try {
      const original = daily ? await api.botDailyRead(bot.name, item) : item;
      if (!remove) {
        setDraft({ original, content: original, date: daily ? item : "" });
      } else if (daily) {
        setPending({ action: "remove_daily", date: item, original });
      } else {
        setPending({ action: "remove", target, original });
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  function save() {
    if (!draft || busy) return;
    const { original, date, content } = draft;
    if (daily) return load({ action: "save_daily", original, date, content });
    return original === null
      ? load({ action: "add", target, content })
      : load({ action: "replace", target, original, content });
  }

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/50 p-3">
      <div ref={trapRef} role="dialog" aria-modal="true" aria-label="记忆管理" tabIndex={-1}
        className="flex h-[80vh] max-h-[42rem] w-full max-w-xl flex-col rounded-xl border border-[#2a2f3a] bg-[#161a22] p-4 text-xs text-gray-300 shadow-2xl">
        <div className="flex items-center gap-2">
          <h2 className="mr-auto min-w-0 truncate text-sm font-medium text-gray-100">记忆管理 · @{bot.name}</h2>
          {!draft && <button className={BTN} disabled={busy} onClick={() => void load()}>刷新</button>}
          <button className={BTN} disabled={saving} onClick={back}>{draft ? "取消" : "关闭"}</button>
        </div>
        {draft ? (
          <div className="mt-4 flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto">
            <h3>{adding ? "新增" : "编辑"}{labels[target]}</h3>
            {daily && (
              <input type="date" aria-label="日期" className={INPUT} value={draft.date}
                disabled={!adding || busy} onChange={(e) => setDraft({ ...draft, date: e.target.value })} />
            )}
            {dateTaken && <p className="text-amber-400">当天已有笔记，请返回列表编辑或选择其他日期。</p>}
            <textarea autoFocus aria-label={labels[target]} value={draft.content} disabled={busy}
              className={`${INPUT} min-h-28 flex-1 resize-none p-3 text-sm leading-relaxed`}
              onChange={(e) => setDraft({ ...draft, content: e.target.value })} />
            <div className="flex items-center justify-between gap-2">
              <span className="text-gray-400">{daily ? "一天一份笔记，保存时会隐藏密钥并整理首尾空白" : "每次编辑一条，换行会合并为空格"}</span>
              <button className={PRIMARY} disabled={busy || !draft.content.trim() || (daily && !draft.date) || dateTaken}
                onClick={() => void save()}>保存</button>
            </div>
          </div>
        ) : (
          <>
            <div className="mt-4 flex gap-1 border-b border-[#2a2f3a]">
              {(["memory", "user", "daily"] as const).map((key) => (
                <button key={key} aria-pressed={target === key} disabled={busy}
                  className={`flex-1 border-b-2 py-2 ${target === key ? "border-indigo-400 text-indigo-300" : "border-transparent text-gray-400"}`}
                  onClick={() => { setTarget(key); setError(""); }}>
                  {labels[key]} {data?.[key].length}
                </button>
              ))}
            </div>
            <div className="min-h-0 flex-1 overflow-y-auto py-2">
              {busy && <p className="py-4 text-center text-gray-400">请稍候…</p>}
              {!busy && data?.[target].length === 0 && (
                <p className="py-12 text-center text-gray-400">暂无{labels[target]}</p>
              )}
              {data?.[target].map((item, index) => (
                <div key={index} className="flex items-start gap-2 border-b border-[#2a2f3a] py-3">
                  <p className="min-w-0 flex-1 break-words py-1.5 leading-relaxed">{item}</p>
                  <button className={BTN} disabled={busy} onClick={() => void select(item, false)}>{daily ? "查看 / 编辑" : "编辑"}</button>
                  <button className={`${BTN} hover:text-red-400`} disabled={busy} onClick={() => void select(item, true)}>删除</button>
                </div>
              ))}
            </div>
            <div className="flex items-center justify-between gap-2 pt-3">
              <button className="py-2 text-red-400 disabled:opacity-40" disabled={busy || !data || !total}
                onClick={() => setPending({ action: "reset" })}>重置全部记忆</button>
              <button className={PRIMARY} disabled={busy || !data} onClick={() => {
                const now = new Date();
                const date = new Date(now.getTime() - now.getTimezoneOffset() * 60000).toISOString().slice(0, 10);
                setDraft({ original: null, content: "", date });
                setError("");
              }}>新增{labels[target]}</button>
            </div>
          </>
        )}
        {error && <p role="alert" className="mt-2 max-h-28 overflow-y-auto break-words text-red-400">{error}</p>}
      </div>
      {pending && (
        <SyncConfirm danger busy={busy} onCancel={() => setPending(null)} onConfirm={() => void load(pending)}
          title={pending.action === "reset" ? `重置 @${bot.name} 的全部记忆？` : `删除这条${labels[target]}？`}
          confirmText={pending.action === "reset" ? "确认重置" : "确认删除"}>
          {pending.action === "reset"
            ? "将清空此智能体的长期记忆、用户画像和所有每日笔记。保留角色配置和聊天记录，其他智能体不受影响。"
            : <p className="max-h-40 overflow-y-auto whitespace-pre-wrap break-words">{pending.action === "remove_daily" && pending.date + "\n"}{pending.original}</p>}
          <p>操作无法在此撤销。若已启用多端同步，长期记忆、用户画像和每日笔记的删除可能同步到其他设备。</p>
        </SyncConfirm>
      )}
    </div>
  );
}
