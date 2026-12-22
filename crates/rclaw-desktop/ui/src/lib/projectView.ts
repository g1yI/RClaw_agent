/** 项目视图的纯选择器（docs/projects-sidebar-design.md §5.3 / §6）。
 *
 * 不发请求、不缓存事实：DB 成员（project_list）与 chats（chat_list）在本模块
 * join。规则：
 * - 成员必须 `(chat_id)` 命中且 `member.record_id === chats.record_id` 才渲染在
 *   项目下（record_id 失配 = 两份快照的短暂陈旧，按会话真实状态回退显示）；
 * - 「任务」分区 = 无有效项目归属的普通会话（软删项目成员、失配成员都视为无
 *   有效归属）；
 * - 未归档置顶会话只在「置顶」区渲染（项目成员列表、任务区去重）；
 * - bot 会话（`bot-` 前缀）不进项目视图（群聊 / 多模型对比是独立数据源，chat_list
 *   也不含它们）；
 * - 搜索先过滤再分页（本模块产出过滤后的清单，分页在组件层做）。
 * - 首发建行后到成员写入前，待归属仅对建行回执中的同一行生效。
 */
import type { ChatMeta, ProjectMeta } from "./api.ts";

/** 未发送的占位只有项目 id，建行后须携带首发回执的行号。 */
export type PendingProjects = Record<string, { projectId: number; recordId?: number }>;

/** 建行事件、列表补领和重试保存共用，仅接受本机同会话、同代的提交。 */
export function isCurrentCreation(
  chatId: string,
  clientRef: string,
  submissionEpochs: ReadonlyMap<string, number>,
  currentEpoch: number,
): boolean {
  return clientRef.startsWith(`${chatId}#`) && submissionEpochs.get(clientRef) === currentEpoch;
}

/** 一个项目在视图里的展开内容。 */
export interface ProjectBucket {
  project: ProjectMeta;
  /** 匹配成功（或 pending 占位）的成员会话，按 chats 顺序（updated_at 倒序）。 */
  members: ChatMeta[];
  /** 成员里来自前端待归属的占位（无 record_id，操作走占位路径）。 */
  placeholders: ChatMeta[];
}

export interface ProjectsView {
  /** 置顶普通会话（跨项目，置顶区独占渲染）。 */
  pinnedSessions: ChatMeta[];
  /** 置顶项目（排在普通项目分区之上，展开内容同普通项目）。 */
  pinnedProjects: ProjectBucket[];
  /** 非置顶项目（按 position 顺序）。 */
  projects: ProjectBucket[];
  /** 「任务」分区：无有效项目归属的未置顶普通会话。 */
  tasks: ChatMeta[];
  /** 每个普通会话的有效归属（含置顶；null = 未归属）。拖拽/菜单移动的来源
   *  预期（expectedSource）从这取——与渲染同一份事实，不做第二次推导。 */
  assignmentOf: (chatId: string) => number | null;
}

export interface BuildProjectsViewInput {
  /** project_list 的活跃项目（软删项由本模块过滤，调用方也可传全量）。 */
  projects: ProjectMeta[];
  /** chat_list 全量。 */
  chats: ChatMeta[];
  pending: PendingProjects;
  /** 搜索词（空串 = 不过滤；先过滤再分页）。 */
  query: string;
}

const isRegular = (chat: ChatMeta) =>
  !chat.archived && !chat.chat_id.startsWith("bot-");

const matchesQuery = (chat: ChatMeta, query: string) => {
  if (!query) return true;
  const q = query.toLowerCase();
  const title = (chat.title || chat.chat_id).toLowerCase();
  return title.includes(q) || chat.chat_id.toLowerCase().includes(q);
};

export function buildProjectsView({
  projects,
  chats,
  pending,
  query,
}: BuildProjectsViewInput): ProjectsView {
  const active = projects.filter((p) => p.deleted_at === null);
  const byChatId = new Map(chats.map((c) => [c.chat_id, c]));

  // 会话 → 有效归属项目 id（含 pending）；失配成员不算有效归属。
  const assignedProject = new Map<string, number>();
  for (const p of active) {
    for (const m of p.members) {
      const chat = byChatId.get(m.chat_id);
      // 成员只对已落库会话存在（后端保证 record_id NOT NULL）；会话缺失或换代
      // 都按「无有效归属」回退，会话本体照常按真实状态显示（不隐藏）。
      if (chat && chat.record_id === m.record_id) {
        assignedProject.set(m.chat_id, p.id);
      }
    }
  }
  // 正式归属始终优先。建行回执与列表到达顺序不定，未建行的占位仍按意图显示。
  const activeIds = new Set(active.map((p) => p.id));
  for (const [chatId, { projectId, recordId }] of Object.entries(pending)) {
    if (!activeIds.has(projectId) || assignedProject.has(chatId)) continue;
    const chat = byChatId.get(chatId);
    if (!chat || (chat.record_id !== undefined && chat.record_id !== recordId)) continue;
    assignedProject.set(chatId, projectId);
  }

  const pinnedSessions: ChatMeta[] = [];
  const tasks: ChatMeta[] = [];
  const membersByProject = new Map<number, ChatMeta[]>();
  const placeholderByProject = new Map<number, ChatMeta[]>();
  for (const chat of chats) {
    if (!isRegular(chat)) continue;
    if (!matchesQuery(chat, query)) continue;
    if (chat.pinned) {
      // 置顶会话只渲染在置顶区；归属保留，取消置顶后按原归属归队。
      pinnedSessions.push(chat);
      continue;
    }
    const projectId = assignedProject.get(chat.chat_id);
    if (projectId === undefined) {
      tasks.push(chat);
    } else {
      const bucket = membersByProject.get(projectId) ?? [];
      bucket.push(chat);
      membersByProject.set(projectId, bucket);
      if (chat.record_id === undefined) {
        const placeholders = placeholderByProject.get(projectId) ?? [];
        placeholders.push(chat);
        placeholderByProject.set(projectId, placeholders);
      }
    }
  }

  const order = (a: ProjectMeta, b: ProjectMeta) => a.position - b.position || a.id - b.id;
  const toBucket = (project: ProjectMeta): ProjectBucket => ({
    project,
    members: membersByProject.get(project.id) ?? [],
    placeholders: placeholderByProject.get(project.id) ?? [],
  });

  return {
    pinnedSessions,
    pinnedProjects: active.filter((p) => p.pinned).sort(order).map(toBucket),
    projects: active.filter((p) => !p.pinned).sort(order).map(toBucket),
    tasks,
    assignmentOf: (chatId: string) => assignedProject.get(chatId) ?? null,
  };
}
