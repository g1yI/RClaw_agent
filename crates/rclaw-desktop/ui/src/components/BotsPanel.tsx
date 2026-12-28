/**
* Bot Mode 面板（ADR-0006）：bot 花名册 + 编辑器 + 群聊房间。
 *
 * - 花名册：新建 / 编辑 / 删除 bot（persona、模型与思考档位、工具面收窄），
 *   「打开会话」进入该 bot 的专属聊天（普通会话，chat_id = bot-<name>）。
 * - 群聊：选择 2-6 个 bot 建群；房间视图 = 转录 + 活动流 + 输入框（@mention 芯片）。
 *   一条消息触发后端串行轮转编排（3 轮 / 10 条 / 补轮 2 次上限），增量经 group 事件刷新。
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { api, type BotEntry, type BotProvider, type GroupRoom } from "../lib/api";
import { useCompactLayout } from "../lib/compactLayout";
import BotMemoryPanel from "./BotMemoryPanel";
import GroupCreateDialog from "./GroupCreateDialog";
import { SyncConfirm } from "./SyncBits";

const PANEL =
  "flex h-full min-h-0 flex-col overflow-hidden rounded-xl border border-[#2a2f3a] bg-[#161a22]";
const BTN =
  "rounded-lg border border-[#2a2f3a] bg-[#1a1f29] px-3 py-1.5 text-xs text-gray-300 transition hover:border-indigo-500/50 hover:text-indigo-200 disabled:cursor-not-allowed disabled:opacity-40";
const BTN_PRIMARY =
  "rounded-lg bg-indigo-500/80 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:cursor-not-allowed disabled:opacity-40";
const INPUT =
  "w-full rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 py-1.5 text-xs text-gray-200 outline-none transition focus:border-indigo-500/60";

type BotConfirmation =
  | { name: string; action: "reset" | "delete" | "recreate" | "orphan" }
  | { name: string; action: "factory"; reset: (name: string) => Promise<void> };

/** bot 编辑器草稿。 */
interface BotDraft {
  existing: boolean;
  name: string;
  title: string;
  description: string;
  persona: string;
  provider: string;
  model: string;
  effort: string;
  denied_tools: string;
}

const EMPTY_DRAFT: BotDraft = {
  existing: false,
  name: "",
  title: "",
  description: "",
  persona: "",
  provider: "",
  model: "",
  effort: "",
  denied_tools: "",
};

function draftOf(bot: BotEntry): BotDraft {
  return {
    existing: true,
    name: bot.name,
    title: bot.title,
    description: bot.description,
    persona: bot.persona,
    provider: bot.provider ?? "",
    model: bot.model ?? "",
    effort: bot.effort ?? "",
    denied_tools: bot.denied_tools.join(", "),
  };
}

export default function BotsPanel({
  agentReady,
  rooms,
  onRoomsChanged,
  onDeleteRoom,
  onFactoryReset,
  onOpenChat,
  onOpenRoom,
  onCreateIntent,
}: {
  agentReady: boolean;
  /** App 持有的群房间快照（单一数据源）。 */
  rooms: GroupRoom[];
  /** 创建/删除群聊后刷新 rooms。 */
  onRoomsChanged: () => void;
  onDeleteRoom: (room: GroupRoom) => void;
  onFactoryReset: (name: string) => Promise<void>;
  onOpenChat: (chatId: string) => void;
  onOpenRoom: (roomId: string) => void;
  /** 「建群」弹窗的导航意图（codex r5 基线 P2）：App 推进前景代次，较早的
   *  Bot revive 回执不得在弹窗打开后关掉设置、丢掉建群输入。 */
  onCreateIntent?: () => void;
}) {
  const compact = useCompactLayout();
  const [bots, setBots] = useState<BotEntry[]>([]);
  const [providers, setProviders] = useState<BotProvider[]>([]);
  const [draft, setDraft] = useState<BotDraft | null>(null);
  const [templates, setTemplates] = useState(new Map<string, string>());
  const [orphans, setOrphans] = useState(new Map<string, string>());
  const [memoryBot, setMemoryBot] = useState<BotEntry | null>(null);
  const [pending, setPending] = useState<BotConfirmation | null>(null);
  const [busy, setBusy] = useState(false);
  const provider = providers.find((entry) => entry.name === draft?.provider);
  const model = provider?.models.find((entry) => entry.model === draft?.model);
  const efforts = (draft?.model ? model?.efforts : provider?.efforts) ?? [];
  const unavailable = !!draft?.provider && (
    !provider ||
    (!!draft.model && !model) ||
    (!!draft.effort && !efforts.some((option) => option.value === draft.effort))
  );
  const active = draft?.existing ? bots.find((b) => b.name === draft.name) : undefined;
  const duplicate = draft && !draft.existing && bots.some((b) => b.name === draft.name.trim());
  const missing = [...templates].filter(([name]) => !bots.some((b) => b.name === name));
  const [creatingGroup, setCreatingGroup] = useState(false);
  /** 建群弹窗实例代次（codex r7 P2）：每次打开 +1 并作为 key——上一实例
   *  的迟到回执不得关闭（用户已重开的）新弹窗、丢掉新输入。 */
  const [creatingSeq, setCreatingSeq] = useState(0);
  const creatingSeqRef = useRef(0);
  const [error, setError] = useState<string | null>(null);
  const [templateError, setTemplateError] = useState<string | null>(null);
  const [orphanError, setOrphanError] = useState<string | null>(null);

  const refresh = useCallback(async () => {
    // 各来源独立结算：模板/孤儿读取失败不能连带阻断原有花名册刷新。
    const [listRes, templatesRes, orphansRes] = await Promise.allSettled([
      api.botsList(),
      api.botTemplates(),
      api.botOrphans(),
    ]);
    if (templatesRes.status === "fulfilled") {
      setTemplates(new Map(Object.entries(templatesRes.value)));
      setTemplateError(null);
    } else {
      setTemplateError(`读取内置模板失败：${String(templatesRes.reason)}`);
    }
    if (orphansRes.status === "fulfilled") {
      setOrphans(new Map(Object.entries(orphansRes.value)));
      setOrphanError(null);
    } else {
      setOrphanError(`读取残留自定义数据失败：${String(orphansRes.reason)}`);
    }
    if (listRes.status === "rejected") throw listRes.reason;
    setBots(listRes.value);
    return listRes.value;
  }, []);

  useEffect(() => {
    if (!agentReady) return;
    void refresh().catch((e) => setError(String(e)));
    void api
      .botProviders()
      .then(setProviders)
      .catch((e) => setError(String(e)));
  }, [agentReady, refresh]);

  const saveBot = useCallback(async () => {
    if (!draft || busy || duplicate) return;
    setBusy(true);
    setError(null);
    try {
      await api.botSave({
        name: draft.name.trim(),
        title: draft.title,
        description: draft.description,
        persona: draft.persona,
        provider: draft.provider || null,
        model: draft.model || null,
        effort: draft.effort || null,
        deniedTools: draft.denied_tools
          .split(/[,\s]+/)
          .map((s) => s.trim())
          .filter(Boolean),
      });
      setDraft(null);
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }, [draft, busy, duplicate, refresh]);

  async function changeBot(change: BotConfirmation) {
    if (busy) return;
    const { name, action } = change;
    setBusy(true);
    setError(null);
    try {
      if (action === "delete") {
        await api.botDelete(name);
        setDraft((current) => current?.name === name ? null : current);
      } else if (action === "orphan") {
        await api.botCleanupOrphan(name);
      } else if (action === "factory") {
        await change.reset(name);
      } else {
        await api.botRestore(name, action === "recreate");
      }
      const list = await refresh();
      const restored = list.find((b) => b.name === name);
      if ((action === "reset" || action === "factory") && restored) setDraft(draftOf(restored));
    } catch (e) {
      setError(String(e));
      // 失败后可能只完成了部分清理（如数据目录已删/定义已删），刷新花名册与磁盘对齐。
      await refresh().catch(() => {});
    } finally {
      setPending(null);
      setBusy(false);
    }
  }

  if (!agentReady) {
    return (
      <div className="flex h-full items-center justify-center text-sm text-gray-500">
        agent 未就绪
      </div>
    );
  }

  return (
    <div className="flex h-full min-h-0 gap-3 p-3 max-md:flex-col max-md:overflow-y-auto">
      {memoryBot && <BotMemoryPanel bot={memoryBot} onClose={() => setMemoryBot(null)} />}
      {pending && (
        <SyncConfirm
          title={pending.action === "delete" ? `删除 @${pending.name}？`
            : pending.action === "orphan" ? `清理 @${pending.name} 的自定义残留数据？`
            : pending.action === "factory" ? `将 @${pending.name} 恢复出厂设置？`
            : pending.action === "recreate" ? `恢复 @${pending.name} 的内置智能体？`
            : `恢复 @${pending.name} 的默认配置？`}
          confirmText={pending.action === "delete" ? "确认删除" : pending.action === "orphan" ? "确认清理" : pending.action === "factory" ? "确认恢复并清空" : pending.action === "recreate" ? "确认恢复" : "确认恢复"}
          danger
          busy={busy}
          onCancel={() => setPending(null)}
          onConfirm={() => void changeBot(pending)}
        >
          {pending.action === "delete"
            ? "删除此智能体的配置和全部独立记忆。聊天记录会保留，重新添加也无法找回已删除的记忆。"
            : pending.action === "orphan"
              ? `该名字没有智能体定义，但残留了显式自定义标识的数据目录（含独立记忆）。清理后无法恢复，之后可重新恢复为内置智能体。不影响其他智能体。`
              : pending.action === "factory" ? (
              <>
                <p>恢复「{templates.get(pending.name)}」的默认配置，放弃未保存的修改，清空长期记忆、用户画像和所有每日笔记。</p>
                <p>彻底删除该智能体私聊收件箱的记录（含队友交接）和摘要。保留独立的同步分支、群聊上下文、公共记录和其他智能体的数据。</p>
                <p className="text-red-300">私聊清除后不进回收站，无法撤销。已同步的收件箱记录也会从其他设备删除。配置、长期记忆、用户画像和每日笔记的变化会按同步设置传到其他设备。</p>
              </>
            )
            : pending.action === "recreate"
              ? `恢复「${templates.get(pending.name)}」的默认角色。若该名字下仍残留旧数据目录，其独立记忆会被清空且无法恢复；已存在的可用角色定义不会被覆盖。`
              : `将覆盖当前配置和未保存的修改，恢复「${templates.get(pending.name)}」的显示名、职责、角色设定、模型和工具权限。记忆与聊天记录会保留。`}
        </SyncConfirm>
      )}
      {creatingGroup && (
        <GroupCreateDialog
          key={creatingSeq}
          bots={bots}
          onClose={() => setCreatingGroup(false)}
          onCreated={() => {
            // 只有发起创建的实例仍是最新实例时才关闭弹窗（codex r7 P2）：
            // 过期回执只刷新群聊列表。
            if (creatingSeqRef.current === creatingSeq) {
              setCreatingGroup(false);
            }
            onRoomsChanged();
          }}
        />
      )}
      {/* 左列：花名册 + 群聊列表。移动端进入编辑/建群/房间时整列让位（全屏化）。 */}
      <div
        className={`flex min-h-0 w-72 shrink-0 flex-col gap-3 max-md:w-auto ${
          draft || creatingGroup ? "max-md:hidden" : ""
        }`}
      >
        <div className={`${PANEL} max-md:h-72`}>
          <div className="flex items-center justify-between border-b border-[#2a2f3a] px-3 py-2">
            <span className="text-xs font-medium text-gray-200">🤖 智能体（{bots.length}）</span>
            <div className="flex items-center gap-1">
              <button
                className={BTN}
                disabled={busy}
                onClick={() => {
                  setError(null);
                  void refresh().catch((e) => setError(String(e)));
                }}
              >
                刷新
              </button>
              <button
                className={BTN}
                disabled={busy}
                onClick={() => {
                  setDraft({ ...EMPTY_DRAFT });
                  setError(null);
                }}
              >
                新建
              </button>
            </div>
          </div>
          <div className="min-h-0 flex-1 overflow-y-auto p-2">
            {!draft && error && <div role="alert" className="p-2 text-xs text-red-400">{error}</div>}
            {!draft && templateError && (
              <div role="alert" className="p-2 text-xs text-red-400">{templateError}</div>
            )}
            {!draft && orphanError && (
              <div role="alert" className="p-2 text-xs text-red-400">{orphanError}</div>
            )}
            {bots.length === 0 && (
              <div className="px-2 py-4 text-xs leading-relaxed text-gray-600">
                还没有 bot。新建一个研究员 / 审查员 / 编辑，或组建一个群聊让它们协作。
              </div>
            )}
            {bots.map((b) => (
              <div
                key={b.name}
                className="group rounded-lg px-2 py-2 transition hover:bg-[#1a1f29]"
              >
                <div className="flex items-center justify-between gap-2">
                  <button
                    className="min-w-0 flex-1 text-left"
                    onClick={() => onOpenChat(`bot-${b.name}`)}
                    title={`打开 @${b.name} 的专属会话`}
                  >
                    <div className="truncate text-xs font-medium text-gray-200">
                      🤖 {b.title}
                      <span className="ml-1 text-gray-500">@{b.name}</span>
                    </div>
                    <div className="truncate text-[11px] text-gray-500">
                      {b.description || (b.provider ? `模型：${b.model || b.provider}` : "未设置职责")}
                    </div>
                  </button>
                  {/* 触屏无 hover：编辑/删除改为常显（桌面保持 hover 出现）。 */}
                  <div className={`${compact ? "flex" : "hidden group-hover:flex group-focus-within:flex"} shrink-0 gap-1`}>
                    <button
                      className="rounded px-1 text-[10px] text-gray-400 hover:text-indigo-300"
                      disabled={busy}
                      onClick={() => { setError(null); setDraft(draftOf(b)); }}
                      title="编辑"
                    >
                      编辑
                    </button>
                    <button
                      className="rounded px-1 text-[10px] text-gray-400 hover:text-red-400"
                      disabled={busy}
                      onClick={() => setPending({ action: "delete", name: b.name })}
                      title="删除 bot 定义与数据目录"
                    >
                      删除
                    </button>
                  </div>
                </div>
              </div>
            ))}
            {missing.length > 0 && (
              <div className="mt-2 border-t border-[#2a2f3a] px-2 pt-3">
                <div className="mb-2 text-[11px] text-gray-400">重新添加内置智能体</div>
                <div className="flex flex-wrap gap-2">
                  {missing.map(([name, title]) => (
                    <button key={name} className={BTN} disabled={busy}
                      onClick={() => setPending({ name, action: "recreate" })}>恢复{title}</button>
                  ))}
                </div>
              </div>
            )}
            {orphans.size > 0 && (
              <div className="mt-2 border-t border-[#2a2f3a] px-2 pt-3">
                <div className="mb-2 text-[11px] text-gray-400">清理残留的自定义智能体数据</div>
                <div className="flex flex-wrap gap-2">
                  {[...orphans].map(([name, title]) => (
                    <button key={name} className={BTN} disabled={busy}
                      onClick={() => setPending({ name, action: "orphan" })}>清理{title}残留</button>
                  ))}
                </div>
              </div>
            )}
          </div>
        </div>

        <div className={`${PANEL} max-md:h-60`}>
          <div className="flex items-center justify-between border-b border-[#2a2f3a] px-3 py-2">
            <span className="text-xs font-medium text-gray-200">👥 群聊（{rooms.length}）</span>
            <button
              className={BTN}
              disabled={bots.length < 2}
              title={bots.length < 2 ? "至少需要 2 个 bot" : "新建群聊"}
              onClick={() => {
                onCreateIntent?.();
                creatingSeqRef.current += 1;
                setCreatingSeq(creatingSeqRef.current);
                setCreatingGroup(true);
                setError(null);
              }}
            >
              建群
            </button>
          </div>
          <div className="min-h-0 flex-1 overflow-y-auto p-2">
            {rooms.length === 0 && (
              <div className="px-2 py-3 text-xs text-gray-600">
                群聊 = 2-6 个 bot 的有界协作房间：一条消息触发串行轮转（最多 3 轮、10 条发言、
                未回应点名补 2 轮），全员 (pass) 提前收敛。
              </div>
            )}
            {rooms.map((g) => (
              <div
                key={g.id}
                className="group flex items-center justify-between gap-2 rounded-lg px-2 py-2 transition hover:bg-[#1a1f29]"
              >
                <button
                  className="min-w-0 flex-1 text-left"
                  onClick={() => onOpenRoom(g.id)}
                >
                  <div className="truncate text-xs font-medium text-gray-200">
                    {g.running ? "🟢 " : "👥 "}
                    {g.name}
                  </div>
                  <div className="truncate text-[11px] text-gray-500">
                    {g.members.map((m) => `@${m}`).join(" ")}
                  </div>
                </button>
                <button
                  className={`${compact ? "block" : "hidden group-hover:block"} rounded px-1 text-[10px] text-gray-400 hover:text-red-400`}
                  onClick={() => onDeleteRoom(g)}
                  title="删除群聊"
                >
                  删除
                </button>
              </div>
            ))}
          </div>
        </div>
      </div>

      {/* 右列：编辑器 / 建群 / 房间视图。 */}
      <div className="min-h-0 min-w-0 flex-1 max-md:min-h-0">
        {draft ? (
          <div className={`${PANEL} overflow-y-auto p-4`}>
            <div className="mb-3 flex flex-wrap items-center gap-3">
              <span className="mr-auto break-all text-sm font-medium text-gray-100">
                {draft.existing ? `编辑 @${draft.name}` : "新建智能体"}
              </span>
              {active && (
                <button className={BTN} disabled={busy} onClick={() => setMemoryBot(active)}>记忆管理</button>
              )}
              <button disabled={busy} className="text-xs text-gray-500 hover:text-gray-300" onClick={() => setDraft(null)}>
                关闭
              </button>
            </div>
            <div className="grid grid-cols-2 gap-3 max-md:grid-cols-1">
              <label className="flex flex-col gap-1 text-[11px] text-gray-400">
                名字（唯一标识，创建后不可改）
                <input
                  className={INPUT}
                  value={draft.name}
                  disabled={draft.existing}
                  onChange={(e) => setDraft({ ...draft, name: e.target.value })}
                  placeholder="researcher（小写字母/数字/-/_，≤32 字符）"
                />
                {duplicate && <span className="text-red-400">标识已使用，请换一个名字</span>}
              </label>
              <label className="flex flex-col gap-1 text-[11px] text-gray-400">
                显示名
                <input
                  className={INPUT}
                  value={draft.title}
                  onChange={(e) => setDraft({ ...draft, title: e.target.value })}
                  placeholder="研究员"
                  maxLength={32}
                />
              </label>
              <label className="col-span-2 max-md:col-span-1 flex flex-col gap-1 text-[11px] text-gray-400">
                职责一句话（进花名册，给队友点名用）
                <input
                  className={INPUT}
                  value={draft.description}
                  onChange={(e) => setDraft({ ...draft, description: e.target.value })}
                  placeholder="负责公开信息检索与取证，输出带来源的结论"
                  maxLength={120}
                />
              </label>
              <label className="col-span-2 max-md:col-span-1 flex flex-1 flex-col gap-1 text-[11px] text-gray-400">
                角色设定（persona，作为该 bot 的系统提示人格段）
                <textarea
                  className={`${INPUT} min-h-40 flex-1 font-mono leading-relaxed`}
                  value={draft.persona}
                  onChange={(e) => setDraft({ ...draft, persona: e.target.value })}
                  placeholder={"你是一名严谨的行业研究员……\n（该 bot 拥有独立的记忆与会话；技能与文件沙箱与主控共享）"}
                />
              </label>
              <label className="flex flex-col gap-1 text-[11px] text-gray-400">
                模型服务（provider）
                <select
                  className={INPUT}
                  value={draft.provider}
                  onChange={(e) => setDraft({ ...draft, provider: e.target.value, model: "", effort: "" })}
                >
                  <option value="">跟随主控</option>
                  {draft.provider && !provider && (
                    <option value={draft.provider}>{draft.provider}（不可用）</option>
                  )}
                  {providers.map((p) => (
                    <option key={p.name} value={p.name}>{p.name}</option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[11px] text-gray-400">
                模型
                <select
                  className={INPUT}
                  disabled={!provider}
                  value={draft.model}
                  onChange={(e) => setDraft({ ...draft, model: e.target.value, effort: "" })}
                >
                  <option value="">{provider ? "默认 · " + provider.default_model : "跟随主控"}</option>
                  {draft.model && !model && (
                    <option value={draft.model}>{draft.model}（不可用）</option>
                  )}
                  {provider?.models.map((entry) => (
                    <option key={entry.model} value={entry.model}>{entry.label}</option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[11px] text-gray-400">
                思考档位
                <select
                  className={INPUT}
                  disabled={efforts.length === 0 && !draft.effort}
                  value={draft.effort}
                  onChange={(e) => setDraft({ ...draft, effort: e.target.value })}
                >
                  <option value="">{provider && !efforts.length ? "该模型不支持调节" : "默认"}</option>
                  {draft.effort && !efforts.some((option) => option.value === draft.effort) && (
                    <option value={draft.effort}>{draft.effort}（不可用）</option>
                  )}
                  {efforts.map((option) => (
                    <option key={option.value} value={option.value}>{option.label}</option>
                  ))}
                </select>
              </label>
              <label className="flex flex-col gap-1 text-[11px] text-gray-400">
                禁用工具（逗号分隔，可选）
                <input
                  className={INPUT}
                  value={draft.denied_tools}
                  onChange={(e) => setDraft({ ...draft, denied_tools: e.target.value })}
                  placeholder="cron_add, shell"
                />
              </label>
            </div>
            <p className="mt-2 text-[11px] text-gray-500">
              {providers.length
                ? "仅列出已配置的 API 服务。已在私聊或群聊中单独选择的模型优先。"
                : "要固定模型，请先在模型设置中配置 API 服务。"}
            </p>
            {unavailable && (
              <div role="alert" className="mt-2 text-xs text-red-400">
                该智能体的模型或思考档位在本机不可用，请重新选择或检查服务配置。
              </div>
            )}
            {error && <div className="mt-2 text-xs text-red-400">{error}</div>}
            <div className="mt-3 flex flex-wrap justify-end gap-2">
              {active && templates.has(active.name) && (
                <div className="mr-auto flex flex-wrap gap-2 max-md:w-full">
                  <button className={BTN} disabled={busy}
                    onClick={() => setPending({ action: "reset", name: active.name })}>恢复默认配置</button>
                  <button className="rounded-lg border border-red-500/40 px-3 py-1.5 text-xs text-red-300 hover:bg-red-500/10 disabled:opacity-40"
                    disabled={busy} onClick={() => setPending({ action: "factory", name: active.name, reset: onFactoryReset })}>
                    恢复出厂设置
                  </button>
                </div>
              )}
              <button className={BTN} disabled={busy} onClick={() => setDraft(null)}>
                取消
              </button>
              <button
                className={BTN_PRIMARY}
                disabled={
                  busy || !!duplicate || unavailable ||
                  draft.name.trim() === "" ||
                  draft.title.trim() === "" ||
                  draft.persona.trim() === ""
                }
                onClick={() => void saveBot()}
              >
                保存
              </button>
            </div>
          </div>
        ) : (
          <div className="flex h-full items-center justify-center rounded-xl border border-dashed border-[#2a2f3a] text-xs leading-relaxed text-gray-600 max-md:hidden">
            <div className="max-w-md px-6 text-center">
              <div className="mb-2 text-sm text-gray-400">Bot Mode</div>
              <p>
                每个 bot 是一个隔离的智能体：独立人格、独立记忆与会话，可固定不同模型。
                在 bot 会话里用 <code className="text-indigo-300">@名字</code> 让它把任务交接给队友；
                或在群聊里发一条任务，看它们轮转协作。
              </p>
            </div>
          </div>
        )}
      </div>
    </div>
  );
}
