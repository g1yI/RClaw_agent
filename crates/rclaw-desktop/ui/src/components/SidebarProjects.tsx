/** 侧栏「按项目」视图（docs/projects-sidebar-design.md §5.3–§5.5）。
 *
 * 布局自上而下：置顶会话 → 置顶项目 → 「项目」分区（非置顶项目 + 标题右侧
 * 收起/展开全部、+ 新项目）→ 「任务」分区（无有效归属会话 + 新建对话）。
 * 项目行可展开列出成员会话（复用 Sidebar 的会话行渲染 + 相对时间），成员与
 * 任务区每页 5 条「显示更多」。会话可拖进项目（桌面），项目行可拖拽排序
 * （限同置顶段）。视图内不提供批量多选；切到本视图时 Sidebar 已退出多选模式。
 */
import { useEffect, useMemo, useRef, useState } from "react";

import { useBackClose } from "../lib/backNav";
import type { ChatMeta, ProjectMeta } from "../lib/api.ts";
import type { SidebarGroup } from "../lib/multiSession";
import { buildProjectsView, type PendingProjects } from "../lib/projectView.ts";
import {
  ChevronsDownUpIcon,
  ChevronsUpDownIcon,
  FolderIcon,
  FolderOpenIcon,
  PlusIcon,
} from "./NavIcons";

const PAGE_SIZE = 5;

/** 会话拖拽载荷标记：chatRow 写入、项目行消费（SidebarProjects 两侧共用）。 */
export const CHAT_DRAG_TYPE = "application/x-rclaw-chat";
/** 项目行拖拽排序载荷标记（同置顶段内换序）。 */
const PROJECT_DRAG_TYPE = "application/x-rclaw-project";

/** 拖拽载荷的运行时解析（r2 P2-6 / r3 P2）：字段类型不对就整体拒绝，不降级成
 *  占位移动；epoch 为占位代次凭据（可选）。 */
function parseChatDragPayload(raw: string):
  | {
      chatId: string;
      recordId: number | undefined;
      source: number | null;
      epoch: number | undefined;
    }
  | null {
  let data: unknown;
  try {
    data = JSON.parse(raw);
  } catch {
    return null;
  }
  if (typeof data !== "object" || data === null) return null;
  const d = data as Record<string, unknown>;
  if (typeof d.chatId !== "string" || d.chatId === "") return null;
  if (d.recordId !== undefined && typeof d.recordId !== "number") return null;
  if (d.source !== undefined && d.source !== null && typeof d.source !== "number") return null;
  if (d.epoch !== undefined && typeof d.epoch !== "number") return null;
  return {
    chatId: d.chatId,
    recordId: d.recordId as number | undefined,
    source: (d.source as number | null | undefined) ?? null,
    epoch: d.epoch as number | undefined,
  };
}

/** 项目展开状态（localStorage，抽屉卸载不丢；compact 重开可重置分页）。
 *  同时承载分区折叠（groups/tasks/pinnedProjects/pinned 键）。 */
function loadExpanded(): Record<string, boolean> {
  try {
    const raw = localStorage.getItem("rclaw_sidebar_projects");
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, boolean>;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

function saveExpanded(map: Record<string, boolean>) {
  try {
    localStorage.setItem("rclaw_sidebar_projects", JSON.stringify(map));
  } catch {
    /* localStorage 不可用时仅本次生效 */
  }
}

export interface SidebarProjectsProps {
  chats: ChatMeta[];
  groups: SidebarGroup[];
  renderGroupRow: (group: SidebarGroup) => React.ReactNode;
  projects: ProjectMeta[];
  pending: PendingProjects;
  /** 搜索词（先过滤再分页）。 */
  query: string;
  /** 会话行渲染（Sidebar.chatRow 的项目视图形态：相对时间 + 可拖拽；source =
   *  该行当前有效归属，写进拖拽载荷供后端核对来源预期）。 */
  renderSessionRow: (chat: ChatMeta, sourceProjectId: number | null) => React.ReactNode;
  /** 会话当前归属查询（App 的 resolveChatSource：全量清单 + pending，r2 P1-3
   *  ——与后端 DB 真实归属同口径，软删项目成员也查得到）。 */
  sourceOf: (chatId: string) => number | null;
  /** 会话代次查询（透传给 Sidebar.chatRow 的拖拽载荷，r3 P2）。 */
  chatEpochOf: (chatId: string) => number;
  onNewChatInProject: (projectId: number) => void;
  onNewChat: () => void;
  onProjectCreate: () => void;
  onProjectEdit: (id: number) => void;
  onProjectPin: (id: number, pinned: boolean) => void;
  /** 删除前由 App 弹确认框。 */
  onProjectDelete: (id: number, name: string) => void;
  onProjectReorder: (ids: number[]) => void;
  onOpenProjectManagement: () => void;
  /** 拖拽/移动会话入项目：recordId undefined = 占位（App 走 pending 迁移），
   *  expectedSource = 调用方所见当前归属（后端事务内核对），dragEpoch = 起拖时
   *  占位代次凭据（App 投放时比对，r3 P2）。 */
  onMoveChatToProject: (
    projectId: number | null,
    chatId: string,
    recordId: number | undefined,
    expectedSource: number | null,
    dragEpoch?: number,
  ) => void;
  compact: boolean;
}

interface ProjectBucket {
  project: ProjectMeta;
  members: ChatMeta[];
}

function ProjectRow(props: {
  bucket: ProjectBucket;
  expanded: boolean;
  onToggleExpand: () => void;
  renderSessionRow: (chat: ChatMeta, source: number | null) => React.ReactNode;
  sourceOf: (chatId: string) => number | null;
  onOpenMenu: (x: number, y: number) => void;
  dragProps: React.HTMLAttributes<HTMLDivElement> & { draggable?: boolean };
  dropIndicator: "before" | "after" | null;
  compact: boolean;
  onNewChatInProject: () => void;
}) {
  const { bucket, expanded, onToggleExpand, renderSessionRow } = props;
  const project = bucket.project;
  const [limit, setLimit] = useState(PAGE_SIZE);
  const visible = bucket.members.slice(0, limit);
  return (
    <div>
      <div
        className={`group/project-row relative flex h-7 items-center rounded-lg transition text-gray-400 hover:bg-[#1a1f29] ${
          props.dropIndicator ? "bg-[#1a2030]" : ""
        }`}
        {...props.dragProps}
      >
        {props.dropIndicator && (
          <span
            className={`absolute left-1 right-1 h-0.5 bg-indigo-400 ${
              props.dropIndicator === "before" ? "-top-px" : "-bottom-px"
            }`}
          />
        )}
        <button
          onClick={onToggleExpand}
          onContextMenu={(e) => {
            e.preventDefault();
            e.stopPropagation();
            props.onOpenMenu(e.clientX, e.clientY);
          }}
          className="flex min-w-0 flex-1 items-center gap-1.5 px-1.5 py-1 text-left"
          title={
            project.dir
              ? `${project.name}（${bucket.members.length} 个会话，右键/⋯ 更多操作）\n工作目录：${project.dir}`
              : `${project.name}（${bucket.members.length} 个会话，右键/⋯ 更多操作）`
          }
          data-project-row={project.name}
        >
          <span className="shrink-0 text-gray-500">
            {expanded ? <FolderOpenIcon /> : <FolderIcon />}
          </span>
          <span className="min-w-0 flex-1 truncate text-xs max-md:text-[13px]">{project.name}</span>
          {project.pinned && (
            <span title="已置顶" className="shrink-0 text-[10px] text-amber-400/90">
              📌
            </span>
          )}
        </button>
        <button
          onClick={(e) => {
            e.stopPropagation();
            props.onNewChatInProject();
          }}
          title="在此项目中新建对话"
          className={`mr-0.5 hidden shrink-0 rounded px-1 py-0.5 text-gray-500 transition hover:text-gray-200 group-hover/project-row:block ${
            props.compact ? "!block" : ""
          }`}
        >
          <PlusIcon />
        </button>
        <button
          onClick={(e) => {
            e.stopPropagation();
            const r = e.currentTarget.getBoundingClientRect();
            props.onOpenMenu(r.left, r.bottom + 4);
          }}
          title="项目操作"
          className={`mr-1 hidden shrink-0 rounded px-1.5 py-0.5 text-xs leading-none text-gray-500 transition hover:text-gray-200 group-hover/project-row:block ${
            props.compact ? "!block" : ""
          }`}
        >
          ⋯
        </button>
      </div>
      {expanded && (
        <div className="ml-3 space-y-0.5 border-l border-[#252b36] pl-1">
          {visible.map((chat) => renderSessionRow(chat, props.sourceOf(chat.chat_id)))}
          {bucket.members.length > visible.length && (
            <button
              onClick={() => setLimit((n) => n + PAGE_SIZE)}
              className="w-full rounded px-2 py-1 text-left text-[11px] text-gray-500 transition hover:text-gray-300"
            >
              显示更多
            </button>
          )}
          {bucket.members.length === 0 && (
            <div className="px-2 py-1 text-[11px] text-gray-600">暂无会话</div>
          )}
        </div>
      )}
    </div>
  );
}

export default function SidebarProjects(props: SidebarProjectsProps) {
  const {
    chats,
    projects,
    pending,
    query,
    renderSessionRow,
    sourceOf,
    onNewChatInProject,
    onNewChat,
    onProjectCreate,
    onProjectEdit,
    onProjectPin,
    onProjectDelete,
    onProjectReorder,
    onOpenProjectManagement,
    onMoveChatToProject,
    compact,
  } = props;
  const [expanded, setExpanded] = useState(() => loadExpanded());
  useEffect(() => {
    const refresh = () => setExpanded(loadExpanded());
    window.addEventListener("rclaw-sync-preferences", refresh);
    return () => window.removeEventListener("rclaw-sync-preferences", refresh);
  }, []);
  const [menu, setMenu] = useState<{ project: ProjectMeta; x: number; y: number } | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const [dragOver, setDragOver] = useState<{ id: number; where: "before" | "after" } | null>(null);
  const dragFrom = useRef<number | null>(null);
  /** 拖拽起点的置顶态：dragover 阶段就拒绝跨置顶段（r1 P2-3，避免先可投放后拒绝）。 */
  const dragFromPinned = useRef<boolean | null>(null);
  const [taskLimit, setTaskLimit] = useState(PAGE_SIZE);

  useEffect(() => {
    if (!menu) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Node)) return;
      if (menuRef.current?.contains(target)) return;
      setMenu(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setMenu(null);
    };
    document.addEventListener("pointerdown", onDown, true);
    window.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("pointerdown", onDown, true);
      window.removeEventListener("keydown", onKey);
    };
  }, [menu]);

  // 项目行菜单的 Android 返回键（r2 P2-5）：此前只监听 Esc，系统返回会落到
  // 底层抽屉或退出应用。
  useBackClose(menu !== null, () => setMenu(null));

  // 单项切换按【实际展开态】取反（r1 P2-4）：缺省键显示为展开，首击应折叠。
  const toggleExpand = (id: number) => {
    setExpanded((prev) => {
      const key = String(id);
      const next = { ...prev, [key]: !(prev[key] !== false) };
      saveExpanded(next);
      return next;
    });
  };

  /** 分区折叠（与项目展开同一持久化地图，抽屉卸载不丢）。分区键语义 = true 折叠、
   *  缺省展开；项目键语义相反（缺省展开、false 折叠），取反公式各自对应。 */
  const toggleSection = (key: "groups" | "tasks" | "pinnedProjects" | "pinned") => {
    setExpanded((prev) => {
      const next = { ...prev, [key]: !(prev[key] === true) };
      saveExpanded(next);
      return next;
    });
  };

  const view = useMemo(
    () => buildProjectsView({ projects, chats, pending, query }),
    [projects, chats, pending, query],
  );

  const expandedCount = [...view.projects, ...view.pinnedProjects].filter(
    (b) => expanded[String(b.project.id)] !== false,
  ).length;
  const hasExpanded = expandedCount > 0;
  const toggleAll = () => {
    const next = !hasExpanded;
    setExpanded((prev) => {
      // 保留分区折叠键（groups/tasks/…），只重写项目展开段。
      const map: Record<string, boolean> = { ...prev };
      for (const b of [...view.projects, ...view.pinnedProjects]) {
        map[String(b.project.id)] = next;
      }
      saveExpanded(map);
      return map;
    });
  };

  // 项目拖拽排序：限同置顶段（对齐 ZCode index.tsx:256-265 的约束）；dragover
  // 阶段就按来源置顶态拒绝跨段（r1 P2-3），不先展示可投放、松手才拒绝。
  const projectDragProps = (bucket: ProjectBucket) => ({
    draggable: !compact,
    onDragStart: (e: React.DragEvent) => {
      if (compact) return;
      dragFrom.current = bucket.project.id;
      dragFromPinned.current = bucket.project.pinned;
      e.dataTransfer.setData(PROJECT_DRAG_TYPE, String(bucket.project.id));
      e.dataTransfer.effectAllowed = "move";
    },
    onDragOver: (e: React.DragEvent) => {
      if (compact || dragFrom.current === null || dragFrom.current === bucket.project.id) return;
      if (!e.dataTransfer.types.includes(PROJECT_DRAG_TYPE)) return;
      if (dragFromPinned.current !== bucket.project.pinned) return;
      e.preventDefault();
      const rect = e.currentTarget.getBoundingClientRect();
      const where = e.clientY < rect.top + rect.height / 2 ? "before" : "after";
      if (dragOver?.id !== bucket.project.id || dragOver.where !== where) {
        setDragOver({ id: bucket.project.id, where });
      }
    },
    onDrop: (e: React.DragEvent) => {
      if (compact) return;
      setDragOver(null);
      const fromId = dragFrom.current;
      dragFrom.current = null;
      if (fromId === null || fromId === bucket.project.id) return;
      const source = [...view.projects, ...view.pinnedProjects].find(
        (b) => b.project.id === fromId,
      );
      const target = bucket.project;
      // 跨置顶段不交换（保持 pinned 段内换序）。
      if (!source || source.project.pinned !== target.pinned) return;
      const ordered = [...view.projects, ...view.pinnedProjects]
        .map((b) => b.project.id)
        .filter((id) => id !== fromId);
      const idx = ordered.indexOf(target.id);
      const where = dragOver?.where ?? "after";
      ordered.splice(where === "before" ? idx : idx + 1, 0, fromId);
      onProjectReorder(ordered);
    },
    onDragEnd: () => {
      dragFrom.current = null;
      dragFromPinned.current = null;
      setDragOver(null);
    },
  });

  // 项目行接受会话拖放（桌面）：占位（无 recordId）走 pending 迁移。载荷做运行时
  // 校验（r1 P2-3）：chatId 必须是字符串，recordId/source 类型按字段收紧。
  const chatDropProps = (projectId: number) => ({
    onDragOver: (e: React.DragEvent) => {
      if (compact) return;
      if (!e.dataTransfer.types.includes(CHAT_DRAG_TYPE)) return;
      e.preventDefault();
      e.dataTransfer.dropEffect = "move";
      e.stopPropagation();
    },
    onDrop: (e: React.DragEvent) => {
      if (compact) return;
      e.preventDefault();
      e.stopPropagation();
      const raw = e.dataTransfer.getData(CHAT_DRAG_TYPE);
      if (!raw) return;
      const payload = parseChatDragPayload(raw);
      if (!payload) return;
      onMoveChatToProject(
        projectId,
        payload.chatId,
        payload.recordId,
        payload.source,
        payload.epoch,
      );
    },
  });

  const sectionHeader = (
    label: string,
    count: number,
    collapsedNow: boolean,
    onToggle: () => void,
    actions?: React.ReactNode,
  ) => (
    <div className="mt-2 flex items-center justify-between rounded-lg px-1 py-0.5">
      <button
        onClick={onToggle}
        className="flex min-w-0 items-center gap-1 text-[11px] text-gray-500 transition hover:text-gray-300"
      >
        <span>{label}</span>
        <span className="text-gray-600">（{count}）</span>
        <span className="text-gray-600">{collapsedNow ? "▸" : "▾"}</span>
      </button>
      {actions}
    </div>
  );

  const projectsCollapsed = expanded.groups === true;
  const tasksCollapsed = expanded.tasks === true;
  const pinnedProjectsCollapsed = expanded.pinnedProjects === true;
  const pinnedSessionsCollapsed = expanded.pinned === true;

  const iconBtn =
    "flex h-6 w-6 shrink-0 items-center justify-center rounded text-gray-500 transition hover:bg-[#1a1f29] hover:text-gray-200";

  const renderProjectRow = (bucket: ProjectBucket, acceptChatDrop: boolean) => (
    <div
      key={bucket.project.id}
      {...(acceptChatDrop ? chatDropProps(bucket.project.id) : {})}
      className={`rounded-lg ${dragOver?.id === bucket.project.id ? "bg-[#1a2030]" : ""}`}
    >
      <ProjectRow
        bucket={bucket}
        expanded={expanded[String(bucket.project.id)] !== false}
        onToggleExpand={() => toggleExpand(bucket.project.id)}
        renderSessionRow={renderSessionRow}
        sourceOf={sourceOf}
        onOpenMenu={(x, y) => setMenu({ project: bucket.project, x, y })}
        dragProps={projectDragProps(bucket)}
        dropIndicator={dragOver?.id === bucket.project.id ? dragOver.where : null}
        compact={compact}
        onNewChatInProject={() => onNewChatInProject(bucket.project.id)}
      />
    </div>
  );

  const tasks = useMemo(
    () => [...view.tasks, ...props.groups].sort((a, b) => b.updated_at - a.updated_at),
    [view.tasks, props.groups],
  );
  const taskLimitCapped = Math.min(taskLimit, tasks.length);

  return (
    <div>
      {view.pinnedSessions.length > 0 && (
        <>
          {sectionHeader("置顶", view.pinnedSessions.length, pinnedSessionsCollapsed, () =>
            toggleSection("pinned"),
          )}
          {!pinnedSessionsCollapsed && (
            <div className="space-y-0.5">
              {view.pinnedSessions.map((chat) => renderSessionRow(chat, sourceOf(chat.chat_id)))}
            </div>
          )}
        </>
      )}
      {view.pinnedProjects.length > 0 && (
        <>
          {sectionHeader(
            "已置顶项目",
            view.pinnedProjects.length,
            pinnedProjectsCollapsed,
            () => toggleSection("pinnedProjects"),
          )}
          {!pinnedProjectsCollapsed &&
            view.pinnedProjects.map((bucket) => renderProjectRow(bucket, true))}
        </>
      )}
      {sectionHeader(
        "项目",
        view.projects.length,
        projectsCollapsed,
        () => toggleSection("groups"),
        <span className="flex items-center gap-0.5">
          <button
            onClick={toggleAll}
            disabled={view.projects.length + view.pinnedProjects.length === 0}
            title={hasExpanded ? "收起全部项目" : "展开全部项目"}
            aria-label={hasExpanded ? "收起全部项目" : "展开全部项目"}
            className={`${iconBtn} disabled:opacity-40`}
          >
            {hasExpanded ? <ChevronsDownUpIcon /> : <ChevronsUpDownIcon />}
          </button>
          <button onClick={onProjectCreate} title="新项目" aria-label="新项目" className={iconBtn}>
            <PlusIcon />
          </button>
        </span>,
      )}
      {!projectsCollapsed && (
        <div className="space-y-0.5">
          {view.projects.map((bucket) => renderProjectRow(bucket, true))}
          {view.projects.length === 0 && (
            <div className="px-2 py-1.5 text-[11px] text-gray-600">还没有项目</div>
          )}
        </div>
      )}
      {sectionHeader(
        "任务",
        tasks.length,
        tasksCollapsed,
        () => toggleSection("tasks"),
        <button onClick={onNewChat} title="新建对话" aria-label="新建对话" className={iconBtn}>
          <PlusIcon />
        </button>,
      )}
      {!tasksCollapsed && (
        <div className="space-y-0.5">
          {tasks.slice(0, taskLimitCapped).map((item) => "chat_id" in item
            ? renderSessionRow(item, sourceOf(item.chat_id))
            : props.renderGroupRow(item))}
          {tasks.length > taskLimitCapped && (
            <button
              onClick={() => setTaskLimit((n) => n + PAGE_SIZE)}
              className="w-full rounded px-2 py-1 text-left text-[11px] text-gray-500 transition hover:text-gray-300"
            >
              显示更多
            </button>
          )}
          {tasks.length === 0 && (
            <div className="px-2 py-1.5 text-[11px] text-gray-600">暂无会话</div>
          )}
        </div>
      )}
      {menu && (
        <div
          ref={menuRef}
          data-project-menu
          className="fixed z-50 max-h-[min(20rem,calc(100dvh-8px))] min-w-40 overflow-y-auto rounded-lg border border-[#2a2f3a] bg-[#141821] py-1 shadow-xl"
          style={{
            left: Math.min(menu.x, window.innerWidth - 176),
            top: Math.min(menu.y, window.innerHeight - 200),
          }}
        >
          <button
            className="block w-full rounded-md px-3 py-1.5 text-left text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
            onClick={() => {
              const id = menu.project.id;
              setMenu(null);
              onProjectEdit(id);
            }}
          >
            编辑项目
          </button>
          <button
            className="block w-full rounded-md px-3 py-1.5 text-left text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
            onClick={() => {
              const { id, pinned } = menu.project;
              setMenu(null);
              onProjectPin(id, !pinned);
            }}
          >
            {menu.project.pinned ? "取消置顶" : "置顶"}
          </button>
          <button
            className="block w-full rounded-md px-3 py-1.5 text-left text-xs text-red-400 transition hover:bg-red-500/10 hover:text-red-300"
            onClick={() => {
              const { id, name } = menu.project;
              setMenu(null);
              onProjectDelete(id, name);
            }}
          >
            删除项目
          </button>
          {!compact && (
            <>
              <div className="my-1 border-t border-[#252b36]" />
              <button
                className="block w-full rounded-md px-3 py-1.5 text-left text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
                onClick={() => {
                  setMenu(null);
                  onOpenProjectManagement();
                }}
              >
                管理项目…
              </button>
            </>
          )}
        </div>
      )}
    </div>
  );
}
