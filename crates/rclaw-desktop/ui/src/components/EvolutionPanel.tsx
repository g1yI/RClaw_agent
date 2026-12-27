import { useCallback, useEffect, useRef, useState } from "react";
import { api, type EvolutionInfo, type Insights, type NoteSnapshot } from "../lib/api";
import { SyncConfirm } from "./SyncBits";

function Flag({ on, label }: { on: boolean; label: string }) {
  return (
    <div className="flex items-center gap-2 rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 py-2">
      <span className={`h-2 w-2 rounded-full ${on ? "bg-emerald-500" : "bg-gray-600"}`} />
      <span className={`text-xs ${on ? "text-gray-300" : "text-gray-500"}`}>{label}</span>
      <span className={`ml-auto text-[10px] ${on ? "text-emerald-400" : "text-gray-600"}`}>
        {on ? "开启" : "关闭"}
      </span>
    </div>
  );
}

/** 水平条目条：label + 按占比渲染的条形 + 数值。 */
function BarRow({
  label,
  count,
  max,
  suffix,
}: {
  label: string;
  count: number;
  max: number;
  suffix?: string;
}) {
  const pct = max > 0 ? Math.max(4, Math.round((count / max) * 100)) : 4;
  return (
    <div className="flex items-center gap-3">
      <span className="w-28 shrink-0 truncate font-mono text-xs text-gray-300" title={label}>
        {label}
      </span>
      <div className="h-2 min-w-0 flex-1 overflow-hidden rounded-full bg-[#1a2030]">
        <div className="h-full rounded-full bg-indigo-500/70" style={{ width: `${pct}%` }} />
      </div>
      <span className="w-16 shrink-0 text-right text-[10px] text-gray-500">
        {count}
        {suffix ?? ""}
      </span>
    </div>
  );
}

const labels = { memory: "长期记忆", user: "用户画像", daily: "每日工作笔记", summary: "会话摘要副本" };
type Target = keyof typeof labels;
type Draft = { name: string; original: string | null; content: string };
const editButton = "shrink-0 rounded-lg border border-[#363e50] px-3 py-1 text-xs text-indigo-300 hover:bg-indigo-500/10 disabled:opacity-50";
const clearButton = "rounded-lg px-2 py-1 text-xs text-red-400 hover:bg-red-500/10 disabled:opacity-50";

function NoteClearDialog({ target, all, busy, onCancel, onConfirm }: {
  target: "daily" | "summary";
  all: boolean;
  busy: boolean;
  onCancel: () => void;
  onConfirm: (selected: NoteSnapshot[]) => void;
}) {
  const [files, setFiles] = useState<NoteSnapshot[]>([]);
  const [selected, setSelected] = useState(new Set<string>());
  const [message, setMessage] = useState("正在核对文件…");
  useEffect(() => {
    let active = true;
    api.evolutionNoteClearPreview(target).then((list) => {
      if (!active) return;
      setFiles(list);
      if (all) setSelected(new Set(list.map((f) => f.name)));
      setMessage(list.length ? "" : "没有可清理的文件，请返回后刷新。");
    }).catch((e) => { if (active) setMessage(String(e)); });
    return () => { active = false; };
  }, [target, all]);
  const daily = target === "daily";
  const every = selected.size === files.length;
  return (
    <SyncConfirm title={daily ? "清理每日工作笔记" : "清空会话摘要副本？"}
      danger busy={busy} confirmDisabled={!selected.size}
      confirmText={`确认清空（${selected.size} 份）`} onCancel={onCancel}
      onConfirm={() => onConfirm(files.filter((file) => selected.has(file.name)))}>
      {message ? <p role="status" className="break-words">{message}</p> : daily ? (
        <>
          <p>启用记忆同步后，其他设备也会删除勾选日期的工作笔记。</p>
          <div className="flex items-center justify-between">
            <span>已选 {selected.size} / {files.length} 天</span>
            <button disabled={busy} className="px-2 py-1 text-indigo-300"
              onClick={() => setSelected(new Set(every ? [] : files.map((f) => f.name)))}>
              {every ? "取消全选" : "全选"}
            </button>
          </div>
          <div className="max-h-56 overflow-y-auto rounded-lg border border-[#2a2f3a]">
            {files.map(({ name }) => (
              <label key={name} className="flex cursor-pointer items-center gap-3 px-3 py-2.5 hover:bg-indigo-500/10">
                <input type="checkbox" className="h-4 w-4 accent-indigo-500" disabled={busy}
                  checked={selected.has(name)} onChange={(e) => {
                    const next = new Set(selected);
                    if (e.target.checked) next.add(name);
                    else next.delete(name);
                    setSelected(next);
                  }} />
                <span className="font-mono text-gray-200">{name}</span>
              </label>
            ))}
          </div>
        </>
      ) : <p>将删除 {files.length} 份会话摘要副本。开启摘要副本同步后，删除也会传到其他设备。聊天记录、模型上下文和其他记忆都会保留。</p>}
      {!message && <p>此操作无法撤销。</p>}
    </SyncConfirm>
  );
}

function MemoryDocument({ target, info, refresh, onDirty }: {
  target: Target;
  info: EvolutionInfo;
  refresh: () => Promise<void>;
  onDirty: (target: Target, dirty: boolean) => void;
}) {
  const label = labels[target];
  const collection = target === "daily" || target === "summary";
  const files = target === "daily" ? info.daily_dates : target === "summary" ? info.summary_files : null;
  const documentKey = target === "memory" ? "memory_md" : "user_md";
  const text = collection ? null : info[documentKey];
  const [selected, setSelected] = useState("");
  const name = files?.includes(selected) ? selected : files?.[0] ?? "";
  const [draft, setDraft] = useState<Draft | null>(null);
  const [busy, setBusy] = useState(false);
  const [clearOriginal, setClearOriginal] = useState<string | null>(null);
  const [clearMode, setClearMode] = useState<"pick" | "all" | null>(null);
  const [error, setError] = useState("");
  const adding = draft?.original === null;
  const dateTaken = adding && files?.includes(draft.name);
  const dirty = draft !== null && draft.content !== (draft.original ?? "");

  useEffect(() => { onDirty(target, dirty); }, [dirty, onDirty, target]);

  function newDaily() {
    const now = new Date();
    const today = new Date(now.getTime() - now.getTimezoneOffset() * 60000).toISOString().slice(0, 10);
    setError("");
    setDraft({ name: today, original: null, content: "" });
  }

  async function startEdit() {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      // 重新读取最新全文作为 original：自动复盘/同步可能已改过原文，拿旧 text
      // 进入编辑会让保存阶段永远冲突。
      const value = collection
        ? await api.evolutionNoteRead(target, name)
        : (await api.evolutionInfo())[documentKey];
      if (value === null) throw new Error("读取失败，请稍后重试");
      setDraft({ name, original: value, content: value });
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function save(confirmed?: NoteSnapshot[]) {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      if (collection && confirmed) {
        await api.evolutionNoteClear(target, confirmed);
      } else if (!collection && clearOriginal !== null) {
        await api.evolutionMemorySave(target, clearOriginal, "");
      } else if (collection && draft) {
        await api.evolutionNoteSave(target, draft.name, draft.original, draft.content);
        setSelected(draft.name);
      } else if (!collection && draft && draft.original !== null) {
        await api.evolutionMemorySave(target, draft.original, draft.content);
      }
      setDraft(null);
      await refresh();
    } catch (e) {
      setError(String(e));
      if (!draft) await refresh();
    } finally {
      setClearOriginal(null);
      setClearMode(null);
      setBusy(false);
    }
  }

  return (
    <section aria-label={label} className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
      <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
        <h2 className="text-sm font-medium text-gray-200">
          {collection ? label : `${target === "memory" ? "MEMORY.md" : "USER.md"}（${label}）`}
          {collection && files && <span className="ml-2 text-xs text-gray-500">{files.length} 份</span>}
        </h2>
        {!draft && !collection && text !== null && (
          <div className="ml-auto flex items-center gap-1">
            <button disabled={busy || !text.trim()} className={clearButton} onClick={() => setClearOriginal(text)}>清空</button>
            <button disabled={busy} className={editButton} onClick={() => void startEdit()}>编辑</button>
          </div>
        )}
        {!draft && collection && files && (
          <div className="ml-auto flex flex-wrap items-center justify-end gap-1">
            {target === "daily" && files.length > 0 && (
              <button disabled={busy} className="px-2 py-1 text-xs text-indigo-300 disabled:opacity-50"
                onClick={() => setClearMode("pick")}>按日期清理</button>
            )}
            {files.length > 0 && (
              <button disabled={busy} className={clearButton} onClick={() => setClearMode("all")}>清空全部</button>
            )}
            {target === "daily" && (
              <button disabled={busy} className={editButton} onClick={newDaily}>新建笔记</button>
            )}
          </div>
        )}
      </div>
      {collection && (
        <p className="mb-2 text-xs leading-relaxed text-gray-400">
          {target === "daily"
            ? "按日期记录当天的工作。近期笔记会作为对话参考。开启记忆同步后，追加会合并，修改和删除会同步到其他设备。"
            : "这里修改 Markdown 副本，开启摘要副本同步后会同步到其他设备。会话历史和模型上下文保持不变。下次压缩该会话时会覆盖副本。"}
        </p>
      )}
      {draft ? (
        <>
          {adding ? (
            <div className="mb-2 text-xs">
              <input type="date" aria-label="笔记日期" value={draft.name} disabled={busy}
                className="max-w-full rounded-lg border border-[#363e50] bg-[#10141c] px-2 py-1.5 text-gray-200"
                onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
              {dateTaken && <p className="mt-1 text-amber-500">当天已有笔记，请选择其他日期或取消后编辑原笔记。</p>}
            </div>
          ) : collection && <p className="mb-2 break-all font-mono text-xs text-gray-300">{draft.name}</p>}
          <textarea autoFocus aria-label={label} value={draft.content} disabled={busy}
            onChange={(e) => setDraft({ ...draft, content: e.target.value })}
            className="w-full resize-y rounded-lg border border-[#363e50] bg-[#10141c] p-3 font-mono text-xs leading-relaxed text-gray-200 focus:border-indigo-400 focus:outline-none"
            rows={9} placeholder={collection ? "在这里编辑 Markdown 正文" : "- 每行一条"} />
          <p className="mt-1 text-xs leading-relaxed text-gray-400">
            {!collection && "说明写在列表前，每条记录以「- 」开头。"}
            {target === "daily" && "每天一份，最多 12000 字符（含末尾换行）。"}
            保存时会自动隐藏密钥等敏感信息。
          </p>
          <div className="mt-3 flex justify-end gap-2 text-xs">
            <button disabled={busy}
              onClick={() => { setDraft(null); setError(""); void refresh(); }}
              className="rounded-lg border border-[#363e50] px-3 py-1.5 text-gray-300">取消</button>
            <button disabled={busy || !dirty || dateTaken || (collection && (!draft.name || !draft.content.trim()))}
              onClick={() => draft.content.trim() ? void save() : setClearOriginal(draft.original)}
              className="rounded-lg bg-indigo-600 px-3 py-1.5 text-white disabled:opacity-50">
              {busy ? "保存中…" : "保存"}
            </button>
          </div>
        </>
      ) : collection ? (
        <>
          {name ? (
            <div className="flex items-center gap-2">
              <select aria-label={target === "daily" ? "选择笔记日期" : "选择会话摘要"}
                className="min-w-0 flex-1 rounded-lg border border-[#363e50] bg-[#10141c] px-2 py-1.5 text-xs text-gray-200"
                value={name} disabled={busy} onChange={(e) => { setSelected(e.target.value); setError(""); }}>
                {files?.map((file) => <option key={file} value={file}>{file}</option>)}
              </select>
              <button disabled={busy} className={editButton} onClick={() => void startEdit()}>查看 / 编辑</button>
            </div>
          ) : (
            <p className="text-xs text-gray-500">{files ? `暂无${label}` : "读取失败，请检查目录权限后刷新。"}</p>
          )}
        </>
      ) : (
        <pre className="max-h-72 overflow-y-auto whitespace-pre-wrap break-words text-xs leading-relaxed text-gray-400">
          {text === null ? "读取失败，请检查文件权限和路径后刷新。" : text || "（空）"}
        </pre>
      )}
      {error && <p role="alert" className="mt-2 break-words text-xs text-red-400">{error}</p>}
      {clearOriginal !== null && (
        <SyncConfirm title={`清空主控的${label}？`} confirmText="确认清空" danger busy={busy}
          onCancel={() => setClearOriginal(null)} onConfirm={() => void save()}>
          此操作将清空主控的全部{label}，其他记忆和聊天记录会保留。启用多端同步时，删除可能同步到其他设备。
        </SyncConfirm>
      )}
      {collection && clearMode && (
        <NoteClearDialog target={target} all={clearMode === "all"} busy={busy}
          onCancel={() => setClearMode(null)} onConfirm={(items) => void save(items)} />
      )}
    </section>
  );
}

/** 自进化信息面板：开关状态 + 学习洞察 + 长期记忆正文 + 技能库位置。 */
export default function EvolutionPanel({ agentReady, onEditorDirtyChange }: {
  agentReady: boolean;
  onEditorDirtyChange: (dirty: boolean) => void;
}) {
  const [info, setInfo] = useState<EvolutionInfo | null>(null);
  const [insights, setInsights] = useState<Insights | null>(null);
  const [error, setError] = useState<string | null>(null);
  const modified = useRef(new Set<Target>());
  const onDirty = useCallback((target: Target, dirty: boolean) => {
    if (dirty) modified.current.add(target);
    else modified.current.delete(target);
    onEditorDirtyChange(modified.current.size > 0);
  }, [onEditorDirtyChange]);
  useEffect(() => () => onEditorDirtyChange(false), [onEditorDirtyChange]);

  const refreshId = useRef(0);
  const refresh = useCallback(async () => {
    const id = ++refreshId.current;
    try {
      const next = await api.evolutionInfo();
      if (id !== refreshId.current) return;
      setInfo(next);
      const stats = await api.insights();
      if (id !== refreshId.current) return;
      setInsights(stats);
      setError(null);
    } catch (e) {
      if (id === refreshId.current) setError(String(e));
    }
  }, []);

  useEffect(() => {
    if (!agentReady) return;
    void refresh();
    const un = api.onSync((event) => {
      if (event.kind === "reload" && event.what === "memory") void refresh();
    });
    return () => { void un.then((fn) => fn()); };
  }, [agentReady, refresh]);

  const maxDay = insights
    ? Math.max(1, ...insights.days.map((d) => d.user_msgs + d.assistant_msgs))
    : 1;
  const maxTool = insights?.top_tools[0]?.count ?? 1;

  return (
    <div className="h-full overflow-y-auto p-6 max-md:p-3">
      <div className="mb-4 flex items-center justify-between">
        <h1 className="text-base font-semibold text-gray-100">自进化</h1>
        <button
          onClick={() => void refresh()}
          className="rounded-lg border border-[#2a2f3a] px-3 py-1 text-xs text-gray-400 transition hover:border-[#3a4150] hover:text-gray-200"
        >
          刷新
        </button>
      </div>

      <p className="mb-4 rounded-lg border border-[#2a2f3a] bg-[#141821] px-4 py-3 text-xs text-gray-500">
        RClaw 在每次对话后自动复盘：把偏好与事实沉淀进长期记忆（MEMORY.md / USER.md），
        把重复工作固化成技能，并由 curator 定期整理技能库。这些产物都是数据目录里的纯文本，
        可直接查看或手工修正。
      </p>

      {error && (
        <div className="mb-4 rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-sm text-red-300">
          {error}
        </div>
      )}
      {!agentReady && (
        <div className="rounded-lg border border-[#2a2f3a] bg-[#141821] px-4 py-3 text-sm text-gray-500">
          agent 启动后可用。
        </div>
      )}

      {info && (
        <div className="space-y-4">
          <div className="grid grid-cols-2 gap-2">
            <Flag on={info.auto_memory} label="自动记忆（每轮沉淀 MEMORY/USER）" />
            <Flag on={info.auto_evolve} label="自进化 review（沉淀技能改动）" />
            <Flag on={info.skill_curator} label="技能 curator（定期整理技能库）" />
            <Flag on={info.session_compression} label="会话自动压缩（上下文超限时摘要化）" />
          </div>

          {insights && (
            <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
              <h2 className="mb-1 text-sm font-medium text-gray-200">学习洞察</h2>
              <p className="mb-3 text-[10px] text-gray-600">
                会话 {insights.total_chats}（归档 {insights.archived_chats}）· 消息{" "}
                {insights.total_messages} · 记忆占用{" "}
                {Math.round((insights.memory_used / Math.max(1, insights.memory_limit)) * 100)}
                %（{insights.memory_used}/{insights.memory_limit}）
              </p>

              {/* 近 14 天活跃：竖条图 */}
              <div className="mb-4">
                <div className="mb-1 text-xs text-gray-400">近 14 天活跃</div>
                <div className="flex h-20 items-end gap-1">
                  {insights.days.map((d) => {
                    const total = d.user_msgs + d.assistant_msgs;
                    const h = Math.max(2, Math.round((total / maxDay) * 100));
                    return (
                      <div
                        key={d.date}
                        className="group relative flex h-full min-w-0 flex-1 flex-col justify-end"
                        title={`${d.date}：user ${d.user_msgs} · assistant ${d.assistant_msgs}`}
                      >
                        <div
                          className={`w-full rounded-t ${total > 0 ? "bg-indigo-500/70" : "bg-[#1a2030]"}`}
                          style={{ height: `${h}%` }}
                        />
                      </div>
                    );
                  })}
                </div>
                <div className="mt-1 flex gap-1 text-center text-[9px] text-gray-600">
                  {insights.days.map((d) => (
                    <span key={d.date} className="min-w-0 flex-1">
                      {d.date.slice(8)}
                    </span>
                  ))}
                </div>
              </div>

              {/* 工具调用 Top */}
              {insights.top_tools.length > 0 && (
                <div className="mb-4">
                  <div className="mb-2 text-xs text-gray-400">工具调用 Top {insights.top_tools.length}</div>
                  <div className="space-y-1.5">
                    {insights.top_tools.map((t) => (
                      <BarRow key={t.name} label={t.name} count={t.count} max={maxTool} />
                    ))}
                  </div>
                </div>
              )}

              {/* 技能使用 Top */}
              {insights.top_skills.length > 0 && (
                <div className="mb-4">
                  <div className="mb-2 text-xs text-gray-400">技能使用 Top {insights.top_skills.length}</div>
                  <div className="space-y-1.5">
                    {insights.top_skills.map((s) => (
                      <BarRow
                        key={s.name}
                        label={s.name}
                        count={s.use_count}
                        max={Math.max(1, ...insights.top_skills.map((x) => x.use_count))}
                        suffix={` · 改 ${s.patch_count}`}
                      />
                    ))}
                  </div>
                </div>
              )}

              {/* 最近技能变更（M2 台账） */}
              {insights.recent_mutations.length > 0 && (
                <div>
                  <div className="mb-2 text-xs text-gray-400">最近技能变更</div>
                  <div className="space-y-1 font-mono text-[10px] text-gray-500">
                    {insights.recent_mutations.map((m) => (
                      <div key={m.id} className="flex items-center gap-2">
                        <span className="text-gray-600">{m.ts}</span>
                        <span
                          className={
                            m.action === "rollback"
                              ? "text-amber-400"
                              : m.actor === "background_review"
                                ? "text-emerald-400"
                                : "text-sky-400"
                          }
                        >
                          {m.action}
                        </span>
                        <span className="truncate">{m.skill || "—"}</span>
                        {m.undo_of && <span className="text-gray-600">↩ {m.undo_of}</span>}
                      </div>
                    ))}
                  </div>
                </div>
              )}
            </div>
          )}

          {(["memory", "user", "daily", "summary"] as const).map((target) => (
            <MemoryDocument key={target} target={target} info={info} refresh={refresh} onDirty={onDirty} />
          ))}
          <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
            <h2 className="mb-1 text-sm font-medium text-gray-200">技能库</h2>
            <p className="font-mono text-xs break-all text-gray-500">{info.skills_dir}</p>
            <p className="mt-1 text-xs text-gray-600">
              技能清单与禁能开关见「技能」页；归档技能位于其下 .archive/。
            </p>
          </div>
        </div>
      )}
    </div>
  );
}
