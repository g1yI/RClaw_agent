/** 新建/编辑项目弹窗（docs/projects-sidebar-design.md §5.6）。
 *
 * 宿主与状态在 App（抽屉外，侧栏与设置页共用）：compact 抽屉关闭卸载侧栏不丢
 * 编辑态。保存 = 名称 + 成员变更**单事务**（project_edit，removed 也带编辑时
 * 捕获的 record_id，r3 P1-4）；占位会话（无行主键）的增删不进 DB 事务，由 App
 * 在保存成功后应用到前端待归属。保存瞬间对占位变更与 chats 现状**对账**（r1
 * P1-5）：已落库且归属已提交的占位移除转成真实 removed 纳入同一事务，新增的
 * 占位若已落库转成真实 added；身份无法确认时保持占位路径。
 * 草稿按弹窗实例初始化（不含 updated_at：保存刷新快照不重置草稿，r1 P2-1）。
 */
import { useEffect, useMemo, useState } from "react";

import type { ChatMeta, ProjectMemberChange, ProjectMeta } from "../lib/api.ts";
import { api } from "../lib/api.ts";
import type { PendingProjects } from "../lib/projectView.ts";
import { isAndroidDevice } from "../lib/useIsMobile";
import { PlusIcon } from "./NavIcons";

export interface ProjectEditorDialogProps {
  open: boolean;
  /** 编辑意图的请求 ID（null = 创建）。模式按它判定（r2 P2-4）：目标缺失时
   *  保持编辑模式 + 失效态，不误切创建。 */
  editingId: number | null;
  /** 编辑目标快照（活跃清单里查到才给；缺失配合 targetMissing 显示失效态）。 */
  project: ProjectMeta | null;
  /** 编辑目标在活跃清单里缺失（已删/快照未含）：显示失效态，禁用保存。 */
  targetMissing: boolean;
  chats: ChatMeta[];
  /** 全量项目清单（含软删，与 DB 单项目不变式同口径）：计算「未归属」候选。 */
  projects: ProjectMeta[];
  /** 占位代次读取（App 的 chatEpochLiveRef）：点选占位时捕获，保存对账与回执
   *  复核（r2 P1-5：草稿不得改到同键重建后的会话）。 */
  getChatEpoch: (chatId: string) => number;
  /** 首发凭据查询（建行事务回执，换代清除）：
   *  占位转正式 added 的身份凭据——无凭据的落库行（同键外部建行）不转正，草稿
   *  原样交给 App 按统一扫描入口裁决。 */
  hasReceipt: (chatId: string, recordId: number) => boolean;
  /** 前端待归属（占位期不落库）：本项目条目按成员渲染、可移除。 */
  pending: PendingProjects;
  busy: boolean;
  onClose: () => void;
  onCreate: (name: string, dir?: string) => Promise<boolean>;
  /** DB 保存（名称 + 成员变更单事务）。返回 false = 失败（保留弹窗）。 */
  onSave: (
    id: number,
    name: string | null,
    added: ProjectMemberChange[],
    removed: ProjectMemberChange[],
    /** 保存瞬间仍为同代占位的待归属增删（保存成功后由 App 复核身份后应用）。 */
    placeholderAdds: { chatId: string; epoch: number }[],
    placeholderRemoves: { chatId: string; epoch: number }[],
    /** 项目工作目录三态（docs/projects-directory-design.md v3 §5，显式 tag 枚举）：
     *  undefined = 不动、{mode:"clear"} = 清除、{mode:"set", path} = 设置
     *  （后端校验物理落点）。 */
    dir?: { mode: "clear" } | { mode: "set"; path: string },
  ) => Promise<{
    ok: boolean;
    appliedFormal: boolean;
    /** 补偿失败的会话（携带原始代次，r8-4：重试不得重新捕获绑定到换代后的新行）。 */
    failedRemovals: { chatId: string; epoch: number }[];
  }>;
  onDeleteProject: (id: number, name: string) => void;
}

export default function ProjectEditorDialog(props: ProjectEditorDialogProps) {
  const {
    open,
    editingId,
    project,
    targetMissing,
    chats,
    projects,
    getChatEpoch,
    hasReceipt,
    pending,
    busy,
    onClose,
    onCreate,
    onSave,
    onDeleteProject,
  } = props;
  const [nameDraft, setNameDraft] = useState("");
  /** 本次编辑累积的成员变更（DB 会话）：key = chat_id。 */
  const [added, setAdded] = useState<ProjectMemberChange[]>([]);
  const [removed, setRemoved] = useState<ProjectMemberChange[]>([]);
  /** 占位会话变更（绑定捕获时代次；保存成功后由 App 复核身份再应用）。 */
  const [placeholderAdds, setPlaceholderAdds] = useState<{ chatId: string; epoch: number }[]>([]);
  const [placeholderRemoves, setPlaceholderRemoves] = useState<{ chatId: string; epoch: number }[]>(
    [],
  );
  const [pickerQuery, setPickerQuery] = useState("");
  const [saveError, setSaveError] = useState<string | null>(null);
  /** 项目工作目录草稿（docs/projects-directory-design.md v3 §5）：undefined =
   *  不动、null = 清除、字符串 = 设置。Android 端不渲染该行（无路径语义）。 */
  const [dirDraft, setDirDraft] = useState<string | null | undefined>(undefined);
  const isAndroid = isAndroidDevice();

  // 草稿按弹窗实例初始化（key 含请求身份 + 目标是否已取得，r3 P2：设置页先开
  // 弹窗、App 快照晚到时，「目标缺失态 → 目标出现」会重新初始化名称——此间输入
  // 框禁用，不丢用户草稿；目标已取得后的快照刷新（不含 updated_at）不重置，
  // r1 P2-1。模式按 editingId 判定，r2 P2-4）。
  const [initializedFor, setInitializedFor] = useState<string | null>(null);
  const isCreate = editingId === null;
  const openKey =
    editingId !== null ? (project ? `edit:${editingId}` : `edit-pending:${editingId}`) : "create";
  if (open && initializedFor !== openKey) {
    setInitializedFor(openKey);
    setNameDraft(project?.name ?? "");
    setAdded([]);
    setRemoved([]);
    setPlaceholderAdds([]);
    setPlaceholderRemoves([]);
    setPickerQuery("");
    setSaveError(null);
    setDirDraft(undefined);
  }
  if (!open && initializedFor !== null) {
    setInitializedFor(null);
  }

  const byChatId = useMemo(() => new Map(chats.map((c) => [c.chat_id, c])), [chats]);

  // 草稿的换代淘汰跟随 chats 更新持续执行（r8-P2-1）：显示层（hidden 集合按
  // chat_id 键控）不得让旧行草稿遮住新行；保存前的对账另有身份过滤兜底。
  useEffect(() => {
    setAdded((prev) => {
      const next = prev.filter((a) => byChatId.get(a.chat_id)?.record_id === a.record_id);
      return next.length === prev.length ? prev : next;
    });
    setRemoved((prev) => {
      const next = prev.filter((r) => byChatId.get(r.chat_id)?.record_id === r.record_id);
      return next.length === prev.length ? prev : next;
    });
    setPlaceholderAdds((prev) => {
      const next = prev.filter((a) => getChatEpoch(a.chatId) === a.epoch);
      return next.length === prev.length ? prev : next;
    });
    setPlaceholderRemoves((prev) => {
      const next = prev.filter((a) => getChatEpoch(a.chatId) === a.epoch);
      return next.length === prev.length ? prev : next;
    });
  }, [chats, byChatId, getChatEpoch]);

  /** 已归属「其它」项目的会话（严格 record_id join，含 pending 占位）。 */
  const assignedElsewhere = useMemo(() => {
    const set = new Set<string>();
    for (const p of projects) {
      if (project && p.id === project.id) continue;
      for (const m of p.members) {
        const chat = byChatId.get(m.chat_id);
        if (chat && chat.record_id === m.record_id) set.add(m.chat_id);
      }
    }
    for (const [chatId, { projectId, recordId }] of Object.entries(pending)) {
      if (project && projectId === project.id) continue;
      const chat = byChatId.get(chatId);
      if (chat?.record_id !== undefined && chat.record_id !== recordId) continue;
      set.add(chatId);
    }
    return set;
  }, [projects, chats, pending, project, byChatId]);

  /** 初始成员 = DB 成员（joins chats 取标题）+ 本项目的 pending 占位。
   *  标题只在 record_id 匹配时取 chats（r1 P2-1：同键重建的新会话标题不冒充
   *  旧成员行）。 */
  const initialMembers = useMemo(() => {
    if (!project) return [];
    const list: {
      chatId: string;
      title: string;
      recordId: number | null;
      source: "db" | "pending";
    }[] = [];
    for (const m of project.members) {
      const chat = byChatId.get(m.chat_id);
      const title =
        chat && chat.record_id === m.record_id ? chat.title || m.chat_id : m.chat_id;
      list.push({ chatId: m.chat_id, title, recordId: m.record_id, source: "db" });
    }
    for (const [chatId, { projectId, recordId }] of Object.entries(pending)) {
      if (projectId !== project.id) continue;
      if (list.some((m) => m.chatId === chatId)) continue;
      const chat = byChatId.get(chatId);
      if (chat?.record_id !== undefined && chat.record_id !== recordId) continue;
      list.push({ chatId, title: chat?.title || chatId, recordId: null, source: "pending" });
    }
    return list;
  }, [project, pending, byChatId]);

  /** 点选/移除占位时捕获的代次（弹窗层初筛；App 应用前再复核）。 */
  const capturePlaceholder = (chatId: string) => ({
    chatId,
    epoch: getChatEpoch(chatId),
  });

  /** 当前展示的成员列表：初始 − removed/占位移除 + added/占位新增。
   *  recordId 解析（r6-2）：pending 成员在会话落库后显示当前行主键——移除点击
   *  走正式路径而不是 recordId=null 的占位路径（否则「移除→加回→再移除」丢
   *  最后一次移除）；DB 成员仍用归属提交时捕获的主键（换代成员由 store 拒绝）。 */
  const memberRows = useMemo(() => {
    /** source（r7-1）：db = project.members 的正式成员（移除走正式 removed）；
     *  pending = 前端待归属成员（移除走带代次的占位路径——归属可能尚未提交，
     *  正式 removed 会零行命中、回滚整笔保存）。recordId 展示当前 chats 行。 */
    const rows: {
      chatId: string;
      title: string;
      recordId: number | null;
      source: "db" | "pending";
    }[] = [];
    const hidden = new Set<string>(removed.map((r) => r.chat_id));
    for (const a of placeholderRemoves) hidden.add(a.chatId);
    for (const m of initialMembers) {
      if (!hidden.has(m.chatId)) {
        const chat = byChatId.get(m.chatId);
        const recordId = m.recordId ?? chat?.record_id ?? null;
        const title =
          chat && (chat.record_id === recordId || recordId === null)
            ? chat.title || m.chatId
            : m.title;
        rows.push({ chatId: m.chatId, title, recordId, source: m.source });
      }
    }
    const shown = new Set(rows.map((r) => r.chatId));
    for (const a of added) {
      if (shown.has(a.chat_id)) continue;
      const chat = byChatId.get(a.chat_id);
      rows.push({
        chatId: a.chat_id,
        title: chat && chat.record_id === a.record_id ? chat.title || a.chat_id : a.chat_id,
        recordId: a.record_id,
        source: "db",
      });
      shown.add(a.chat_id);
    }
    for (const a of placeholderAdds) {
      if (shown.has(a.chatId)) continue;
      const chat = byChatId.get(a.chatId);
      rows.push({ chatId: a.chatId, title: chat?.title || a.chatId, recordId: null, source: "pending" });
      shown.add(a.chatId);
    }
    return rows;
  }, [initialMembers, added, removed, placeholderAdds, placeholderRemoves, byChatId]);

  /** 可添加的会话：未归属任何项目的普通会话（含本项目外的占位不算）。 */
  const candidates = useMemo(() => {
    const q = pickerQuery.trim().toLowerCase();
    return chats
      .filter(
        (c) =>
          !c.archived &&
          !c.chat_id.startsWith("bot-") &&
          !assignedElsewhere.has(c.chat_id) &&
          !memberRows.some((r) => r.chatId === c.chat_id) &&
          (!q ||
            (c.title || c.chat_id).toLowerCase().includes(q) ||
            c.chat_id.toLowerCase().includes(q)),
      )
      .slice(0, 30);
  }, [chats, assignedElsewhere, memberRows, pickerQuery]);

  if (!open) return null;

  const dirtyName = nameDraft.trim();
  /** 当前生效的目录值（草稿未动时回显已保存值）。 */
  const effectiveDir = dirDraft === undefined ? (project?.dir ?? null) : dirDraft;
  const hasChanges =
    dirtyName !== (project?.name ?? "") ||
    (dirDraft !== undefined && dirDraft !== (project?.dir ?? null)) ||
    added.length > 0 ||
    removed.length > 0 ||
    placeholderAdds.length > 0 ||
    placeholderRemoves.length > 0;

  /** 打开原生目录选择框；选中的原始路径进入草稿，物理校验在保存时由后端做。 */
  const pickDir = async () => {
    try {
      const picked = await api.pickDir();
      if (picked) setDirDraft(picked);
    } catch (e) {
      setSaveError(`打开目录选择失败: ${String(e)}`);
    }
  };

  /** 既有成员判定（r7-2）：正式成员（DB）或本项目 pending 成员都算——「加回」
   *  对两者的语义都是撤销移除草稿，不得产生新增（否则「移除→加回→再移除」
   *  的最后一次移除会被净结算吞掉）。 */
  const isInitialMember = (chatId: string, recordId?: number) =>
    initialMembers.some(
      (m) => m.chatId === chatId && (m.source === "pending" || recordId === undefined || m.recordId === recordId),
    );

  const addChat = (chat: ChatMeta) => {
    const recordId = chat.record_id;
    if (isInitialMember(chat.chat_id, recordId)) {
      // 加回既有成员 = 撤销移除：清掉全部移除草稿（正式 + 占位），不写新增。
      setRemoved((prev) => prev.filter((r) => r.chat_id !== chat.chat_id));
      setPlaceholderRemoves((prev) => prev.filter((a) => a.chatId !== chat.chat_id));
      setAdded((prev) => prev.filter((a) => a.chat_id !== chat.chat_id));
      setPlaceholderAdds((prev) => prev.filter((a) => a.chatId !== chat.chat_id));
      return;
    }
    if (recordId !== undefined) {
      setAdded((prev) => [
        ...prev.filter((a) => a.chat_id !== chat.chat_id),
        { chat_id: chat.chat_id, record_id: recordId },
      ]);
      // 曾被移除又加回 = 抵消（record 相同时）；残留的占位移除草稿一并抵消
      // （r5-5：同一会话身份只保留一个最终意图，否则 store 先加后删、最终被移出）。
      setRemoved((prev) =>
        prev.filter((r) => !(r.chat_id === chat.chat_id && r.record_id === recordId)),
      );
      setPlaceholderRemoves((prev) => prev.filter((a) => a.chatId !== chat.chat_id));
    } else {
      // 点选时同步捕获代次凭据（r3 P1-5：不在 setState updater 内采样）。
      const cap = capturePlaceholder(chat.chat_id);
      setPlaceholderAdds((prev) =>
        prev.some((a) => a.chatId === chat.chat_id) ? prev : [...prev, cap],
      );
      setPlaceholderRemoves((prev) => prev.filter((a) => a.chatId !== chat.chat_id));
    }
  };

  /** 移除成员（r7-1/r7-2 状态机）：撤销【本次新增】只取消新增草稿；既有成员按
   *  来源分流——db 成员走正式 removed（store 校验），pending 成员走带代次的占位
   *  路径（归属可能尚未提交，正式 removed 会零行命中、回滚整笔保存）。 */
  const removeMember = (chatId: string, source: "db" | "pending", recordId: number | null) => {
    if (added.some((a) => a.chat_id === chatId) || placeholderAdds.some((a) => a.chatId === chatId)) {
      // 本次新增（落库或占位）：只取消新增。
      setAdded((prev) => prev.filter((a) => a.chat_id !== chatId));
      setPlaceholderAdds((prev) => prev.filter((a) => a.chatId !== chatId));
      return;
    }
    if (source === "db") {
      // 同一会话只保留最新移除意图（r6-3）：旧行主键的移除草稿在换代后失效，
      // 留着会在保存净结算里吞掉新行的新增。
      setRemoved((prev) => [
        ...prev.filter((r) => r.chat_id !== chatId),
        { chat_id: chatId, record_id: recordId as number },
      ]);
      setPlaceholderRemoves((prev) => prev.filter((a) => a.chatId !== chatId));
      return;
    }
    const cap = capturePlaceholder(chatId);
    setPlaceholderRemoves((prev) =>
      prev.some((a) => a.chatId === chatId) ? prev : [...prev, cap],
    );
    setAdded((prev) => prev.filter((a) => a.chat_id !== chatId));
  };

  const save = async () => {
    setSaveError(null);
    if (isCreate) {
      const ok = await onCreate(
        dirtyName || "新项目",
        typeof dirDraft === "string" ? dirDraft : undefined,
      );
      if (ok) onClose();
      else setSaveError("创建失败，请重试");
      return;
    }
    if (!project) return;
    const nameChanged = dirtyName !== project.name;
    // 占位变更在保存瞬间对账（r1 P1-5 / r2 P1-5）：
    // - 代次已变（同键重建/删除）→ 跳过该意图（草稿不得改到换代后的会话）；
    // - 占位新增已落库且代次未变 → 转成真实 added（record 取自该行）纳入同一事务；
    // - 占位移除已落库且归属已提交（project.members 可见）→ 转成真实 removed；
    //   落库但归属尚未提交 → 保留占位路径（App 与在途提交串行结算，r2 P1-4）；
    // - 仍是占位 → 原样交给 App（带代次）。
    // 身份失效草稿先淘汰（r6-3 / r8-2）：removed/added 绑定捕获时的行主键——
    // 同键重建后旧行的草稿不得吞掉新行的新增；再按当前 project.members 归属
    // 对账——added 已是成员（幂等无意义）与 removed 已非成员（零行拒绝会回滚
    // 整笔）都直接丢弃。
    const addedValid = added.filter(
      (a) =>
        byChatId.get(a.chat_id)?.record_id === a.record_id &&
        !(project?.members ?? []).some(
          (m) => m.chat_id === a.chat_id && m.record_id === a.record_id,
        ),
    );
    const removedValid = removed.filter(
      (r) =>
        byChatId.get(r.chat_id)?.record_id === r.record_id &&
        (project?.members ?? []).some(
          (m) => m.chat_id === r.chat_id && m.record_id === r.record_id,
        ),
    );
    if (addedValid.length !== added.length) setAdded(addedValid);
    if (removedValid.length !== removed.length) setRemoved(removedValid);
    const addedNow: ProjectMemberChange[] = [...addedValid];
    const removedNow: ProjectMemberChange[] = [...removedValid];
    const placeholderAddsNow: { chatId: string; epoch: number }[] = [];
    const placeholderRemovesNow: { chatId: string; epoch: number }[] = [];
    for (const { chatId, epoch } of placeholderAdds) {
      if (getChatEpoch(chatId) !== epoch) continue;
      const chat = byChatId.get(chatId);
      if (chat && chat.record_id !== undefined && chat.record_id > 0) {
        // 占位已落库：只有带首发凭据（r4-2）才转正为正式 added；无凭据（同键
        // 外部建行）的草稿【原样透传】给 App（r4-3：不提前消费，App 的统一扫描
        // 入口按凭据裁决——凭据可能在保存 IPC 期间到达）。
        if (hasReceipt(chatId, chat.record_id)) {
          if (addedNow.some((a) => a.chat_id === chatId)) continue;
          addedNow.push({ chat_id: chatId, record_id: chat.record_id });
          continue;
        }
        placeholderAddsNow.push({ chatId, epoch });
      } else {
        placeholderAddsNow.push({ chatId, epoch });
      }
    }
    for (const { chatId, epoch } of placeholderRemoves) {
      if (getChatEpoch(chatId) !== epoch) continue;
      // pending 来源的移除一律透传给 App 串行结算（r8-1）：App 会取消 pending、
      // 等待在途提交并按 settled 结果补偿——转成正式 removed 会让 projectEdit
      // 消费掉 DB 归属却留下 pending，下一次有凭据的扫描把会话加回来。
      placeholderRemovesNow.push({ chatId, epoch });
    }
    const result = await onSave(
      project.id,
      nameChanged ? dirtyName || "新项目" : null,
      addedNow.filter((a) => !removedNow.some((r) => r.chat_id === a.chat_id)),
      removedNow.filter((r) => !addedNow.some((a) => a.chat_id === r.chat_id)),
      // 占位与正式草稿按状态机互斥（r18-P3-2 防御）：两组交叉过滤保证任何
      // 会话只走一条路径，未来状态机回归也不会让 App 侧补偿 await 到自己
      // 的编辑串行锁。
      placeholderAddsNow.filter(
        (a) =>
          !removedNow.some((r) => r.chat_id === a.chatId) &&
          !addedNow.some((x) => x.chat_id === a.chatId),
      ),
      placeholderRemovesNow.filter(
        (a) =>
          !addedNow.some((x) => x.chat_id === a.chatId) &&
          !removedNow.some((r) => r.chat_id === a.chatId),
      ),
      // 目录三态映射（undefined=Keep 不传 / null=Clear / string=Set）。
      dirDraft === undefined
        ? undefined
        : dirDraft === null
          ? { mode: "clear" as const }
          : { mode: "set" as const, path: dirDraft },
    );
    if (result.ok) {
      onClose();
      return;
    }
    if (result.appliedFormal) {
      // 部分失败（r7-3 / r8-4）：正式变更已落库——收敛已应用的草稿，重试只处理
      // 未完成的补偿；failedRemovals 保留【原始代次】（r8-4：重新捕获会绑到换代
      // 后的新行，旧移除意图经代次校验被淘汰），重试中代次已变的项自然失效。
      setAdded([]);
      setRemoved([]);
      setPlaceholderAdds([]);
      // R3-P3-04：目录已随正式变更提交——重置为 undefined（回显 App 已合并的
      // 已提交规范化路径）。保留 dirDraft 会让重试把已成功的 Set 原样重发，
      // 目录被移走/网络盘断开时会被目录校验挡住，原本只需重试的成员补偿卡死。
      setDirDraft(undefined);
      const remaining = result.failedRemovals.filter(
        (f) => getChatEpoch(f.chatId) === f.epoch,
      );
      setPlaceholderRemoves(
        remaining.map((f) => ({ chatId: f.chatId, epoch: f.epoch })),
      );
      // 失败项全部被代次淘汰（r10-P2-3 / r11-P2-3）：保存已完成，不保留弹窗
      // 重试提示。
      if (remaining.length === 0) {
        onClose();
        return;
      }
    }
    setSaveError("保存未完成，请重试");
  };

  return (
    <div
      className="fixed inset-0 z-[60] flex items-center justify-center bg-black/50 p-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget && !busy) onClose();
      }}
      data-project-editor
    >
      <div className="flex max-h-[85dvh] w-full max-w-md flex-col rounded-2xl border border-[#2a2f3a] bg-[#141821] shadow-2xl">
        <div className="px-4 pb-1 pt-3 text-sm font-semibold text-gray-100">
          {isCreate ? "创建项目" : "编辑项目"}
        </div>
        <div className="min-h-0 flex-1 overflow-y-auto px-4 py-2">
          {!isCreate && targetMissing && (
            <div className="mb-2 rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-xs text-amber-300">
              该项目已不存在或已删除。可到 设置›项目管理 恢复。
            </div>
          )}
          <label className="mb-1 block text-[11px] text-gray-500">项目名称</label>
          <input
            autoFocus
            value={nameDraft}
            onChange={(e) => setNameDraft(e.target.value)}
            maxLength={60}
            placeholder="新项目"
            disabled={busy || (!isCreate && targetMissing)}
            className="w-full rounded-lg border border-[#2a2f3a] bg-[#10141c] px-2.5 py-1.5 text-xs text-gray-200 outline-none focus:border-indigo-500/50 disabled:opacity-40"
          />
          {/* 项目工作目录（docs/projects-directory-design.md v3 §5）：桌面专属——
              成员会话的文件工具/shell 将以此目录为工作根；Android 无路径语义，
              不提供设置入口。 */}
          {!isAndroid && (
            <>
              <label className="mb-1 mt-3 block text-[11px] text-gray-500">
                工作目录（成员会话的文件操作在此目录进行）
              </label>
              <div className="flex items-center gap-1.5">
                <span
                  className="min-w-0 flex-1 truncate rounded-lg border border-[#2a2f3a] bg-[#10141c] px-2.5 py-1.5 text-xs text-gray-400"
                  title={effectiveDir ?? undefined}
                >
                  {effectiveDir ?? "未设置（仅项目分组）"}
                </span>
                <button
                  onClick={() => void pickDir()}
                  disabled={busy || (!isCreate && targetMissing)}
                  className="shrink-0 rounded-lg border border-[#2a2f3a] px-2 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] disabled:opacity-40"
                >
                  选择目录
                </button>
                {effectiveDir !== null && (
                  <button
                    onClick={() => setDirDraft(null)}
                    disabled={busy || (!isCreate && targetMissing)}
                    className="shrink-0 rounded-lg px-1.5 py-1.5 text-xs text-gray-500 transition hover:text-red-300 disabled:opacity-40"
                    title="清除工作目录"
                  >
                    清除
                  </button>
                )}
                {dirDraft !== undefined && dirDraft !== (project?.dir ?? null) && (
                  <button
                    onClick={() => setDirDraft(undefined)}
                    disabled={busy}
                    className="shrink-0 rounded-lg px-1.5 py-1.5 text-xs text-indigo-300 transition hover:text-indigo-200 disabled:opacity-40"
                    title="还原为已保存的目录"
                  >
                    还原
                  </button>
                )}
              </div>
            </>
          )}
          {!isCreate && !targetMissing && (
            <>
              <div className="mb-1 mt-3 text-[11px] text-gray-500">
                成员会话（{memberRows.length}）
              </div>
              <div className="max-h-40 space-y-0.5 overflow-y-auto rounded-lg border border-[#2a2f3a] p-1">
                {memberRows.map((m) => (
                  <div
                    key={m.chatId}
                    className="flex items-center gap-1.5 rounded px-1.5 py-1 text-xs text-gray-300"
                  >
                    <span className="min-w-0 flex-1 truncate">
                      {m.title}
                      {m.recordId === null && (
                        <span className="ml-1 text-[10px] text-gray-600">（未落库）</span>
                      )}
                    </span>
                    <button
                      onClick={() => removeMember(m.chatId, m.source, m.recordId)}
                      disabled={busy}
                      title="移出项目"
                      className="shrink-0 rounded px-1 text-gray-500 transition hover:text-red-300 disabled:opacity-40"
                    >
                      ✕
                    </button>
                  </div>
                ))}
                {memberRows.length === 0 && (
                  <div className="px-1 py-1 text-[11px] text-gray-600">还没有成员</div>
                )}
              </div>
              <div className="mb-1 mt-3 text-[11px] text-gray-500">添加会话（未归属会话）</div>
              <input
                value={pickerQuery}
                onChange={(e) => setPickerQuery(e.target.value)}
                placeholder="搜索未归属会话"
                className="w-full rounded-lg border border-[#2a2f3a] bg-[#10141c] px-2.5 py-1.5 text-xs text-gray-200 outline-none focus:border-indigo-500/50"
              />
              <div className="mt-1 max-h-40 space-y-0.5 overflow-y-auto rounded-lg border border-[#2a2f3a] p-1">
                {candidates.map((chat) => (
                  <button
                    key={chat.chat_id}
                    onClick={() => addChat(chat)}
                    disabled={busy}
                    className="flex w-full items-center gap-1.5 rounded px-1.5 py-1 text-left text-xs text-gray-400 transition hover:bg-[#1a1f29] hover:text-gray-200 disabled:opacity-40"
                  >
                    <span className="shrink-0 text-gray-500">
                      <PlusIcon />
                    </span>
                    <span className="min-w-0 flex-1 truncate">{chat.title || chat.chat_id}</span>
                  </button>
                ))}
                {candidates.length === 0 && (
                  <div className="px-1 py-1 text-[11px] text-gray-600">没有匹配的会话</div>
                )}
              </div>
            </>
          )}
          {saveError && (
            <div className="mt-2 rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-xs text-red-300">
              {saveError}
            </div>
          )}
        </div>
        <div className="flex items-center gap-2 px-4 pb-3 pt-2">
          {!isCreate && !targetMissing && project && (
            <button
              onClick={() => onDeleteProject(project.id, project.name)}
              disabled={busy}
              className="rounded-lg px-2 py-1.5 text-xs text-red-400 transition hover:bg-red-500/10 hover:text-red-300 disabled:opacity-40"
            >
              删除项目
            </button>
          )}
          <span className="flex-1" />
          <button
            onClick={onClose}
            disabled={busy}
            className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] disabled:opacity-40"
          >
            取消
          </button>
          <button
            onClick={() => void save()}
            disabled={
              busy ||
              (!isCreate && (targetMissing || (!hasChanges && dirtyName === (project?.name ?? ""))))
            }
            className="rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:opacity-40"
          >
            {busy ? "保存中…" : isCreate ? "创建" : "保存"}
          </button>
        </div>
      </div>
    </div>
  );
}
