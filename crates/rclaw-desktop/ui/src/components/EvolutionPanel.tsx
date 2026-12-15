import { useCallback, useEffect, useState } from "react";
import { api, type EvolutionInfo, type Insights } from "../lib/api";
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

function MemoryDocument({ target, text, refresh }: {
  target: "memory" | "user";
  text: string | null;
  refresh: () => Promise<void>;
}) {
  const label = target === "memory" ? "长期记忆" : "用户画像";
  const [draft, setDraft] = useState<{ original: string; content: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [confirmClear, setConfirmClear] = useState(false);
  const [error, setError] = useState("");

  async function startEdit() {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      // 重新读取最新全文作为 original：自动复盘/同步可能已改过原文，拿旧 text
      // 进入编辑会让保存阶段永远冲突。
      const latest = await api.evolutionInfo();
      const value = (target === "memory" ? latest.memory_md : latest.user_md) ?? null;
      if (value === null) throw new Error("读取失败，请稍后重试");
      setDraft({ original: value, content: value });
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    if (!draft || busy) return;
    setBusy(true);
    setError("");
    try {
      await api.evolutionMemorySave(target, draft.original, draft.content);
      setDraft(null);
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setConfirmClear(false);
      setBusy(false);
    }
  }

  return (
    <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
      <div className="mb-2 flex flex-wrap items-center justify-between gap-2">
        <h2 className="text-sm font-medium text-gray-200">
          {target === "memory" ? "MEMORY.md" : "USER.md"}（{label}）
        </h2>
        {!draft && text !== null && (
          <button disabled={busy}
            className="rounded-lg border border-[#363e50] px-3 py-1 text-xs text-indigo-300 hover:bg-indigo-500/10 disabled:opacity-50"
            onClick={() => void startEdit()}>编辑</button>
        )}
      </div>
      {draft ? (
        <>
          <textarea autoFocus aria-label={label} value={draft.content} disabled={busy}
            onChange={(e) => setDraft({ ...draft, content: e.target.value })}
            className="w-full resize-y rounded-lg border border-[#363e50] bg-[#10141c] p-3 font-mono text-xs leading-relaxed text-gray-200 focus:border-indigo-400 focus:outline-none"
            rows={9} placeholder="- 每行一条" />
          <p className="mt-1 text-xs leading-relaxed text-gray-400">
            编辑主控的{label}。说明写在列表前，每条记录以「- 」开头。保存时会自动隐藏密钥等敏感信息。
          </p>
          {error && <p role="alert" className="mt-2 break-words text-xs text-red-400">{error}</p>}
          <div className="mt-3 flex justify-end gap-2 text-xs">
            <button disabled={busy}
              onClick={() => { setDraft(null); setError(""); void refresh(); }}
              className="rounded-lg border border-[#363e50] px-3 py-1.5 text-gray-300">取消</button>
            <button disabled={busy || draft.content === draft.original}
              onClick={() => draft.content.trim() ? void save() : setConfirmClear(true)}
              className="rounded-lg bg-indigo-600 px-3 py-1.5 text-white disabled:opacity-50">
              {busy ? "保存中…" : "保存"}
            </button>
          </div>
        </>
      ) : (
        <>
          <pre className="max-h-72 overflow-y-auto whitespace-pre-wrap break-words text-xs leading-relaxed text-gray-400">
            {text === null ? "读取失败，请检查文件权限和路径后刷新。" : text || "（空）"}
          </pre>
          {error && <p role="alert" className="mt-2 break-words text-xs text-red-400">{error}</p>}
        </>
      )}
      {confirmClear && (
        <SyncConfirm title={`清空主控的${label}？`} confirmText="确认清空" danger busy={busy}
          onCancel={() => setConfirmClear(false)} onConfirm={() => void save()}>
          保存空白内容会删除主控的全部{label}。启用多端同步时，删除可能同步到其他设备。
        </SyncConfirm>
      )}
    </div>
  );
}

/** 自进化信息面板：开关状态 + 学习洞察 + 长期记忆正文 + 技能库位置。 */
export default function EvolutionPanel({ agentReady }: { agentReady: boolean }) {
  const [info, setInfo] = useState<EvolutionInfo | null>(null);
  const [insights, setInsights] = useState<Insights | null>(null);
  const [error, setError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    try {
      setInfo(await api.evolutionInfo());
      setInsights(await api.insights());
      setError(null);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  useEffect(() => {
    if (agentReady) void refresh();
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

          <MemoryDocument target="memory" text={info.memory_md} refresh={refresh} />
          <MemoryDocument target="user" text={info.user_md} refresh={refresh} />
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
