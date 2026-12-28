import { useEffect, useRef, useState } from "react";
import { api, type ChatGoal } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { PencilIcon, TrashIcon } from "./NavIcons";

interface Props {
  chatId: string;
  recordId?: number;
  busy: boolean;
  suspended: boolean;
  webOnly: boolean;
  refreshKey: number;
}

function GoalDuration({ goal }: { goal: ChatGoal }) {
  const [, tick] = useState(0);
  useEffect(() => {
    if (goal.paused_at != null) return;
    const timer = window.setInterval(() => tick((n) => n + 1), 1000);
    return () => window.clearInterval(timer);
  }, [goal.paused_at]);
  const ms = (goal.paused_at ?? Date.now()) - goal.created_at - goal.paused_ms;
  const seconds = Math.max(0, Math.floor(ms / 1000));
  const minutes = Math.floor(seconds / 60);
  return (
    <span className="mx-1 shrink-0 tabular-nums" title="目标累计时长（不含暂停）">
      {minutes >= 60 ? `${Math.floor(minutes / 60)}h ${minutes % 60}m`
        : minutes > 0 ? `${minutes}m ${seconds % 60}s` : `${seconds}s`}
    </span>
  );
}

const iconButton = "grid h-7 w-7 shrink-0 place-items-center rounded-lg transition hover:bg-[#1a2030] disabled:opacity-40 max-md:h-9 max-md:w-9";

/** Chat 按会话与记录代次重挂载。编辑和删除确认始终绑定打开时的目标快照。 */
export default function GoalBar({ chatId, recordId, busy, suspended, webOnly, refreshKey }: Props) {
  const [current, setCurrent] = useState<ChatGoal | null>(null);
  const [form, setForm] = useState<{ action: "edit" | "clear"; goal: ChatGoal; text: string } | null>(null);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const [readFailed, setReadFailed] = useState(false);
  const requestRefresh = useRef(() => {});

  // 每次最多一个查询。流式回复中持续新增条目也能及时读到目标，查询中收到的变更合并补读。
  useEffect(() => {
    if (suspended || saving) return;
    let valid = true;
    let pending = false;
    let timer: number | undefined;
    const refresh = () => {
      if (!valid || document.hidden) return;
      pending = true;
      timer ??= window.setTimeout(read, 250);
    };
    async function read() {
      pending = false;
      try {
        const next = await api.chatGoal(chatId);
        if (!valid) return;
        setCurrent(next);
        setReadFailed(false);
      } catch {
        if (valid) setReadFailed(true);
      }
      timer = undefined;
      if (pending) refresh();
    }
    requestRefresh.current = refresh;
    refresh();
    const sync = api.onSync((event) => {
      if (event.kind !== "sessions") return;
      if (event.list || event.chats.some((c) => c.channel === "desktop" && c.chat_id === chatId)) refresh();
    });
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      valid = false;
      window.clearTimeout(timer);
      void sync.then((stop) => stop());
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [chatId, recordId, suspended, saving]);
  useEffect(() => requestRefresh.current(), [busy, refreshKey]);

  function close() {
    setForm(null);
    setError("");
  }
  useBackClose(!!form && !suspended, () => { if (!saving) close(); });

  if (suspended) return null;
  const goal = recordId == null || current?.record_id === recordId ? current : null;
  if (!goal && !form && !readFailed && !error) return null;
  const paused = goal?.paused_at != null;
  const changed = !!form && (!goal || form.goal.generation !== goal.generation ||
    form.goal.record_id !== goal.record_id || form.goal.paused_at !== goal.paused_at ||
    form.goal.paused_ms !== goal.paused_ms);
  const editing = form?.action === "edit";
  const length = editing ? Array.from(form.text.trim()).length : 0;

  async function update(action: "pause" | "resume" | "edit" | "clear") {
    const expected = form?.goal ?? goal;
    if (!expected || saving || changed) return;
    setSaving(true);
    setError("");
    try {
      setCurrent(await api.updateChatGoal(chatId, expected, action, editing ? form.text.trim() : undefined));
      close();
    } catch (err) {
      setError(String(err));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section aria-label="会话目标" className="mx-3 shrink-0 rounded-t-xl border border-b-0 border-[#2a2f3a] bg-[#1a1f29] px-2 py-0.5 text-xs text-gray-400 max-md:mx-1.5">
      {form ? (
        <div className="py-1">
          {editing && (
            <textarea
              autoFocus
              aria-label="编辑会话目标"
              rows={3}
              className="block max-h-[22vh] w-full resize-none rounded-lg border border-[#2a2f3a] bg-[#141821] px-2 py-1.5 text-sm text-gray-200 outline-none focus:border-indigo-500"
              value={form.text}
              disabled={saving}
              onChange={(e) => setForm({ ...form, text: e.target.value })}
            />
          )}
          <div className="flex items-center gap-2 pt-1">
            {editing ? (
              <span className={length > 2000 ? "text-red-300" : ""}>{length} / 2000</span>
            ) : (
              <span className="min-w-0 truncate text-gray-200" title={form.goal.objective}>删除目标？ {form.goal.objective}</span>
            )}
            <button className="ml-auto shrink-0 rounded-lg px-2 py-1.5 hover:text-gray-200" disabled={saving} onClick={close}>取消</button>
            <button
              className={`shrink-0 rounded-lg px-2.5 py-1.5 disabled:opacity-40 ${editing ? "bg-indigo-500/15 text-indigo-300" : "bg-red-500/10 text-red-300"}`}
              disabled={saving || changed || (editing && (!length || length > 2000 || form.text.trim() === form.goal.objective))}
              onClick={() => void update(form.action)}
            >
              {editing ? "保存" : "确认删除"}
            </button>
          </div>
        </div>
      ) : goal && (
        <div className="flex items-center">
          <svg className={`mr-1.5 shrink-0 ${paused ? "text-amber-300" : "text-indigo-300"}`} width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinecap="round" aria-hidden>
            <path d="M13.7 7a5.8 5.8 0 1 1-4.7-4.7M11.2 8a3.2 3.2 0 1 1-3.2-3.2M8 8l5.8-5.8M11 5V2.8M11 5h2.2" />
          </svg>
          <span className="mr-1.5 shrink-0 font-medium text-gray-200">
            {paused ? "已暂停" : "进行中"}<span className="max-md:hidden">的目标</span>
          </span>
          <span className="min-w-0 flex-1 truncate" title={goal.objective}>{goal.objective}</span>
          <GoalDuration goal={goal} />
          <button className={`${iconButton} hover:text-red-300`} disabled={saving} aria-label="删除目标" title="删除目标" onClick={() => setForm({ action: "clear", goal, text: "" })}>
            <TrashIcon />
          </button>
          <button
            className={`${iconButton} hover:text-indigo-300`}
            disabled={saving}
            aria-label={paused ? "恢复目标" : "暂停目标"}
            title={paused ? "恢复目标提醒和自动推进" : "暂停目标提醒和自动推进，当前任务仍会继续"}
            onClick={() => void update(paused ? "resume" : "pause")}
          >
            <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.3" strokeLinejoin="round" aria-hidden>
              <circle cx="8" cy="8" r="5.8" />
              {paused ? <path d="M6.6 5.6v4.8L10.5 8z" /> : <path d="M6.5 5.5v5m3-5v5" />}
            </svg>
          </button>
          <button className={`${iconButton} hover:text-indigo-300`} disabled={saving} aria-label="编辑目标" title="编辑目标" onClick={() => setForm({ action: "edit", goal, text: goal.objective })}>
            <PencilIcon />
          </button>
        </div>
      )}
      {webOnly && goal && form?.action !== "clear" && (
        <p className="pb-1">网页模型不会自动读取目标。编辑或恢复后，请重新发送目标内容。</p>
      )}
      {(changed || error || readFailed) && (
        <div role="alert" className="flex items-center gap-2 py-1 text-red-300">
          <span className="min-w-0 truncate">{changed ? "目标已变化，请取消后重新操作。" : error || "目标读取失败"}</span>
          {readFailed ? <button onClick={() => requestRefresh.current()}>重试</button> :
            !form && <button onClick={close}>关闭</button>}
        </div>
      )}
    </section>
  );
}
