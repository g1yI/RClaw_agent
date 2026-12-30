/** 侧栏：会话列表（最近 / 智能体 / 群聊 / 归档）+ 搜索 + 新建分裂菜单 + 设置。
 *
 * 桌面常驻（可收起为图标栏）；移动端放进抽屉（compact=true 时不渲染收起逻辑与用量卡
 * 之外的桌面噪音）。聊天/房间/菜单状态仍由 App 持有，这里只负责呈现与触发。
 * 「按项目」视图（docs/projects-sidebar-design.md）渲染在 SidebarProjects，
 * 通过侧栏顶部的筛选按钮切换。
 */
import { useEffect, useMemo, useRef, useState } from "react";

import type {
  BotEntry,
  ChatsBulkChatRef,
  ChatMeta,
  GroupRoom,
  MultiChatBrief,
  ProjectMeta,
  SyncSessionMark,
  UsageSnapshot,
} from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { sidebarSessions, type SidebarGroup } from "../lib/multiSession";
import type { SummaryJob } from "../lib/useSummaryJobs";
import { SummaryStatus } from "./MultiChatSummary";
import { formatRelativeTime } from "../lib/projectTime";
import type { PendingProjects } from "../lib/projectView";
import { syncTitle } from "../lib/syncUi";
import { SyncMarkTags } from "./SyncBits";
import { UnreadBadge } from "./UnreadBadge";
import ScrollingTitle from "./ScrollingTitle";
import { ActivityIcon, BotIcon, FilterIcon, GlobeIcon, ImportIcon, PlusIcon, SearchIcon, SweepIcon, UsersIcon } from "./NavIcons";
import SidebarProjects, { CHAT_DRAG_TYPE } from "./SidebarProjects";

function MultiChatIcon() {
  return (
    <svg width={18} height={18} viewBox="0 0 24 24" fill="none" stroke="currentColor"
      strokeWidth={1.8} strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
      <path d="M5 3h10a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2H8l-5 4V5a2 2 0 0 1 2-2Z" />
      <path d="M21 8v13l-5-4H9m-2-9h6" />
    </svg>
  );
}

function DocIcon() {
  return (
    <svg
      width={16}
      height={16}
      viewBox="0 0 16 16"
      fill="none"
      stroke="currentColor"
      strokeWidth={1.3}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <path d="M4 1.8h5.2L12.4 5v9.2H4z" />
      <path d="M9 1.8V5h3.4" />
      <path d="M5.8 8h4.6M5.8 10.4h4.6" />
    </svg>
  );
}

export interface SidebarProps {
  compact: boolean;
  collapsed: boolean;
  onToggleCollapse?: () => void;
  chats: ChatMeta[];
  rooms: GroupRoom[];
  activeId: string;
  /** 当前打开的群聊房间（侧栏对应行常驻滚动；没有打开时为 undefined）。 */
  activeRoomId?: string;
  busyByChat: Record<string, boolean>;
  syncMarks: Record<string, SyncSessionMark>;
  syncOn: boolean;
  importBusy: boolean;
  activityCount: number;
  activityPulse: boolean;
  usage: UsageSnapshot | null;
  homePath?: string;
  /** 长会话名是否滚动显示（设置 → 通用与外观）。 */
  titleScroll: boolean;
  /** 外部（右键菜单「重命名」）发起的行内编辑请求：nonce 变化即进入该行的编辑态。 */
  renameRequest?: {
    chatId: string;
    title: string;
    /** 打开菜单时那一行的记录主键：提交时带回后端做同事务校验。 */
    recordId?: number;
    /** 重试时原样恢复的草稿（可为空串 = 用户清空了标题、要恢复派生标题）。 */
    draft?: string;
    /** 入队时的编辑代次：消费时若已被更新的编辑推进，这次请求作废。 */
    token: number;
    /** 入队那一刻该 chat 是否本地占位（消费时 `localChatIds` 可能已被刷新清掉）。 */
    wasLocal?: boolean;
    nonce: number;
  } | null;
  /** 请求已消费：App 只在 token 仍是当前请求时清掉它（避免误清新请求）。 */
  onRenameRequestConsumed?: (token: number) => void;
  /**
   * 消费菜单请求的专属入口：入队 token 仍是当前代次才分配新 token（否则返回 null）。
   * 与双击入口 `onRenameEditStart` 分开——双击总是开启新编辑。
   */
  onRenameRequestStart?: (
    requestToken: number,
    chatId?: string,
    isRetry?: boolean,
    wasLocal?: boolean,
  ) => number | null;
  onOpenChat: (id: string) => void;
  onOpenRoom: (id: string) => void;
  onChatMenu: (chatId: string, title: string, recordId: number | undefined, x: number, y: number, trigger: HTMLElement) => void;
  onRoomMenu: (room: GroupRoom, x: number, y: number) => void;
  /** 保存标题：ok=成功；retry=瞬时失败（可带着草稿重试）；stale=记录已换代（别再用旧身份重试）。 */
  onRename: (
    chatId: string,
    title: string,
    recordId?: number,
  ) => Promise<"ok" | "retry" | "stale">;
  /** 瞬时失败后重新发起编辑：交给 App 持有（抽屉关闭卸载本实例后，重开时仍能恢复草稿）。 */
  onRenameRetry?: (
    chatId: string,
    title: string,
    recordId: number | undefined,
    token: number,
  ) => void;
  /** 开始一次编辑：App 记录跨挂载代次，旧的 retry 不能覆盖新编辑。返回本次编辑的 token。 */
  onRenameEditStart: (
    chatId?: string,
    isRetry?: boolean,
    wasLocal?: boolean,
  ) => number;
  /** 编辑结束（成功 / 记录换代 / Esc 取消）：按 token 让旧 retry 失效。 */
  onRenameEditEnd: (token: number) => void;
  onArchive: (chatId: string, recordId: number | undefined) => void;
  onRestore: (chatId: string, recordId: number | undefined) => void;
  onDeleteChat: (chatId: string, title: string, recordId: number | undefined) => void;
  /** 打开「清空 / 归档全部会话」确认框（对话框与执行在 App 持有）。 */
  onBulkCleanup: () => void;
  /** 批量勾选删除：把多选模式里勾中的会话清单交给 App（弹确认框并执行）。
   *  置顶与普通都可以勾选，勾选即意图。 */
  onBatchDelete: (targets: ChatsBulkChatRef[]) => void;
  /** 批量勾选归档：同上，动作是归档（可恢复）。 */
  onBatchArchive: (targets: ChatsBulkChatRef[]) => void;
  /** 批量多选状态（在 App 持有：compact 抽屉关闭会卸载本组件，提升后未处理的
   *  选择在重开抽屉后仍可继续）。 */
  bulkSelect: {
    mode: boolean;
    /** 勾选集：Map 存储（合法导入的会话 ID 可能是 `__proto__`/`constructor`
     *  等原型属性名，普通对象存不了/会误读）。 */
    selected: Map<string, number>;
    /** 选择轮次：手动「取消」/重新「批量管理…」各 +1；批量请求发起时捕获，
     *  回执只收敛同轮的选择（旧回执不清掉新一轮对同一行的重新勾选）。 */
    round: number;
  };
  /** 函数式更新：update 基于【最新】的模式+勾选计算，与 App 的回执收敛、
   *  用户勾选互不覆盖（整对象快照写入会在交错时丢失更新）。 */
  onBulkSelectChange: (update: (prev: {
    mode: boolean;
    selected: Map<string, number>;
    round: number;
  }) => { mode: boolean; selected: Map<string, number>; round: number }) => void;
  onNewChat: () => void;
  onNewLocalChat: () => void;
  onImportBundle: (file: File) => void;
  onOpenBotChat: (name: string) => void;
  onOpenGroupCreate: () => void;
  onOpenMultiChat: () => void;
  /** 并行对话分组摘要（侧栏分组行；App 持有并刷新）。 */
  multiChats: MultiChatBrief[];
  summaryJobs: ReadonlyMap<string, SummaryJob>;
  /** 打开某个已存对比会话（App 设目标并拉起对比页）。 */
  onOpenMultiChatSession: (id: string) => void;
  /** 删除某个对比会话（App 弹确认并级联删除）。 */
  onDeleteMultiChat: (id: string, title: string) => void;
  /** 重命名群聊（App 调 groupRename + 刷新列表；失败 toast 并返回 false）。 */
  onRoomRename: (id: string, name: string) => Promise<boolean>;
  /** 重命名对比会话（App 调 multiChatRename + 刷新摘要；失败 toast 并返回 false）。 */
  onMultiRename: (id: string, title: string) => Promise<boolean>;
  /** 群聊 ⋯ 菜单「重命名」发起的行内编辑请求（菜单在 App 层渲染）：nonce 变化
   *  即进入该群聊行的编辑态。与普通会话的 renameRequest 同模式；本行的编辑
   *  状态留在 Sidebar 内（安卓抽屉关闭会丢编辑，重开菜单可再发起）。 */
  roomRenameRequest?: { id: string; name: string; nonce: number } | null;
  onRoomRenameRequestConsumed?: () => void;
  onManageBots: () => void;
  onOpenActivity: () => void;
  onOpenBrowser?: () => void;
  /** 打开内置文档浏览器（docs/document-browser-design.md）。 */
  onOpenDocuments?: () => void;
  loadBots: () => Promise<BotEntry[]>;
  // ---- 侧栏项目分组（docs/projects-sidebar-design.md）----
  projects: ProjectMeta[];
  pendingProjectByChat: PendingProjects;
  /** 会话当前归属查询（App 的 resolveChatSource：全量清单 + pending，r2 P1-3）。 */
  sourceOf: (chatId: string) => number | null;
  /** 会话代次查询（App 的 chatEpochLiveRef）：占位拖拽载荷携带起拖时代次凭据
   *  （r3 P2，投放时与当前比对）。 */
  chatEpochOf: (chatId: string) => number;
  onNewChatInProject: (projectId: number) => void;
  onProjectCreate: () => void;
  onProjectEdit: (id: number) => void;
  onProjectPin: (id: number, pinned: boolean) => void;
  onProjectDelete: (id: number, name: string) => void;
  onProjectReorder: (ids: number[]) => void;
  onMoveChatToProject: (
    projectId: number | null,
    chatId: string,
    recordId: number | undefined,
    expectedSource: number | null,
    dragEpoch?: number,
  ) => void;
  onOpenProjectManagement: () => void;
  /** 有 pending ask_user 提问的会话键（docs/ask-user-design.md v3 §5 徽标）。 */
  pendingAskChats: string[];
}

type GroupKey = "pinned" | "recent" | "bots" | "rooms" | "multi" | "archived";

function loadCollapsedGroups(): Record<string, boolean> {
  try {
    const raw = localStorage.getItem("rclaw_sidebar_groups");
    if (!raw) return {};
    const parsed = JSON.parse(raw) as Record<string, boolean>;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

/** 会话行左侧状态指示：空闲 = 实心绿点；运行中 = 旋转弧环（SVG 圆环用
 *  stroke-dasharray 切出弧段，整枚 svg 匀速自转；两种状态共用 12px 占位，
 *  切换时标题不横跳）。样式见 index.css 的 rclaw-status-*。 */
function SessionStatusIndicator({ busy }: { busy: boolean }) {
  if (!busy) {
    return (
      <span title="空闲" className="ml-2.5 flex h-3 w-3 shrink-0 items-center justify-center">
        <span className="rclaw-status-idle h-2 w-2 rounded-full bg-emerald-500" />
      </span>
    );
  }
  return (
    <span
      title="Agent 工作中"
      role="status"
      aria-label="Agent 工作中"
      className="ml-2.5 flex h-3 w-3 shrink-0 items-center justify-center"
    >
      <svg
        className="rclaw-status-ring block h-3 w-3"
        viewBox="0 0 16 16"
        fill="none"
        aria-hidden="true"
      >
        <circle cx="8" cy="8" r="5.75" stroke="currentColor" strokeOpacity="0.22" strokeWidth="1.8" />
        <circle
          cx="8"
          cy="8"
          r="5.75"
          stroke="currentColor"
          strokeWidth="1.8"
          strokeLinecap="round"
          strokeDasharray="14 23"
        />
      </svg>
    </span>
  );
}

export default function Sidebar({
  compact,
  collapsed,
  onToggleCollapse,
  chats: allChats,
  rooms,
  activeId,
  activeRoomId,
  busyByChat,
  syncMarks,
  syncOn,
  importBusy,
  activityCount,
  activityPulse,
  usage,
  homePath,
  titleScroll,
  renameRequest,
  onRenameRequestConsumed,
  onRenameRequestStart,
  onOpenChat,
  onOpenRoom,
  onChatMenu,
  onRoomMenu,
  onRename,
  onRenameRetry,
  onRenameEditStart,
  onRenameEditEnd,
  onArchive,
  onRestore,
  onDeleteChat,
  onBulkCleanup,
  onBatchDelete,
  onBatchArchive,
  bulkSelect,
  onBulkSelectChange,
  onNewChat,
  onNewLocalChat,
  onImportBundle,
  onOpenBotChat,
  onOpenGroupCreate,
  onOpenMultiChat,
  multiChats,
  summaryJobs,
  onOpenMultiChatSession,
  onDeleteMultiChat,
  onRoomRename,
  onMultiRename,
  roomRenameRequest,
  onRoomRenameRequestConsumed,
  onManageBots,
  onOpenActivity,
  onOpenBrowser,
  onOpenDocuments,
  loadBots,
  projects,
  pendingProjectByChat,
  sourceOf,
  chatEpochOf,
  onNewChatInProject,
  onProjectCreate,
  onProjectEdit,
  onProjectPin,
  onProjectDelete,
  onProjectReorder,
  onMoveChatToProject,
  onOpenProjectManagement,
  pendingAskChats,
}: SidebarProps) {
  const { chats, groups } = useMemo(() => sidebarSessions(allChats, multiChats), [allChats, multiChats]);
  const [search, setSearch] = useState("");
  // 视图切换（按类型 / 按项目；docs/projects-sidebar-design.md §5.2）。
  // localStorage 持有：compact 抽屉卸载重开后恢复（保存过的选择）。
  const [sidebarView, setSidebarView] = useState<"type" | "projects">(() =>
    localStorage.getItem("rclaw_sidebar_view") === "projects" ? "projects" : "type",
  );
  const [viewMenuOpen, setViewMenuOpen] = useState(false);
  const viewMenuRef = useRef<HTMLDivElement>(null);
  const viewBtnRef = useRef<HTMLButtonElement>(null);
  // 分钟级时钟：项目视图的相对时间刷新（r2 P2-11，可见侧栏共用）。
  const [timeNow, setTimeNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setTimeNow(Date.now()), 60_000);
    return () => clearInterval(timer);
  }, []);
  const switchView = (next: "type" | "projects") => {
    setSidebarView(next);
    try {
      localStorage.setItem("rclaw_sidebar_view", next);
    } catch {
      /* localStorage 不可用时仅本次生效 */
    }
    // 项目视图不提供批量多选（r1 P1-5）：切入时退出多选模式（清空勾选并推进轮次）。
    if (next === "projects") {
      onBulkSelectChange((prev) => ({
        mode: false,
        selected: new Map<string, number>(),
        round: prev.round + 1,
      }));
    }
  };
  const [collapsedGroups, setCollapsedGroups] =
    useState<Record<string, boolean>>(loadCollapsedGroups);
  const [newMenuOpen, setNewMenuOpen] = useState(false);
  const [bots, setBots] = useState<BotEntry[]>([]);
  const [botsError, setBotsError] = useState<string | null>(null);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameDraft, setRenameDraft] = useState("");
  /** 进入编辑时那一行的记录主键：提交时交给后端做「同一条记录」校验。 */
  const [renamingRecord, setRenamingRecord] = useState<number | undefined>(undefined);
  /** 编辑代次：提交失败时只有代次未变才回填，避免覆盖用户刚打开的另一行编辑。 */
  const renameSeq = useRef(0);
  /** 键盘聚焦的行（chat_id 或 `room:<id>`）：标题 span 收不到父按钮的焦点事件，由行驱动。 */
  const [focusedRow, setFocusedRow] = useState<string | null>(null);
  /** 本次编辑在 App 的跨挂载代次 token：retry 时带回，App 据此拒绝覆盖更新的编辑。 */
  const editToken = useRef<number | null>(null);
  const renameInputRef = useRef<HTMLInputElement | null>(null);
  /** 群聊/对比会话行的行内改名（2026-12-09 问题 1）：kind=room|multi。两者
   *  都不用双击进入——双击的首击会先触发打开会话/群聊（覆盖层页挡住第二击，
   *  codex 评审 P1），群聊走 ⋯ 菜单的「重命名」，对比行有 ✎ 按钮。编辑状态
   *  留在本组件（安卓抽屉关闭会丢编辑，重开菜单可再发起，与批量勾选的提升
   *  不同：改名是单行短操作）。 */
  const [kindedRename, setKindedRename] = useState<
    { kind: "room" | "multi"; id: string; initial: string } | null
  >(null);
  const [kindedDraft, setKindedDraft] = useState("");
  /** 行内改名编辑代次（codex r5 P2）：每次进入编辑 +1——失败回执只在
   *  「仍是同一次编辑」时恢复目标与草稿，绝不把 A 的草稿填进 B 的编辑。 */
  const kindedEditSeqRef = useRef(0);
  // 批量勾选删除：多选模式与勾选集合在 App 持有（compact 抽屉关闭会卸载本组件，
  // 状态提升后才不会丢）。勾选按 (chat_id, record_id) 身份记录——同键重建的新行
  // 不继承旧勾选。正在工作的会话禁勾（后端也会跳过）。勾中的会话全部消失（删除
  // 完成）时自动退出；部分存活（忙碌跳过）时修剪掉已消失的条目、保持模式。
  const selectableChats = useMemo(
    () => chats.filter((c) => c.record_id !== undefined),
    [chats],
  );
  // 按当下身份修剪的勾选集：同键换代 / 已删除的条目不计入计数、按钮与提交清单
  // （三个消费点用同一份数据，不会出现「计数 2、实际可提交 1」或旧主键入参）。
  // busyByChat 是普通对象（既有结构）：合规导入的会话 ID 可能撞上
  // Object.prototype 属性名（`constructor` 等），继承来的成员不算忙碌——
  // 只认可自有布尔值，且各处判定统一走这里。
  const isBusy = (chatId: string) =>
    Object.prototype.hasOwnProperty.call(busyByChat, chatId) &&
    busyByChat[chatId] === true;
  // 勾选集用 Map 存储：合规导入允许的会话 ID 含 `constructor`、`__proto__` 等
  // 与 Object.prototype 属性同名的键，普通对象会把继承成员误读成忙碌/勾选态、
  // `__proto__` 键也写不进自有属性；Map 对任意键安全。
  const liveSelected = useMemo(() => {
    const live = new Map<string, number>();
    for (const [chatId, recordId] of bulkSelect.selected) {
      if (selectableChats.some((c) => c.chat_id === chatId && c.record_id === recordId)) {
        live.set(chatId, recordId);
      }
    }
    return live;
  }, [bulkSelect.selected, selectableChats]);
  const selectedCount = liveSelected.size;
  // 身份修剪 + 全部失效退出走同一函数式入口（与回执收敛、用户勾选互不覆盖）。
  // 无可修剪且不退出时返回原对象让 React 跳过重渲，避免 effect 循环。
  useEffect(() => {
    if (!bulkSelect.mode) return;
    onBulkSelectChange((prev) => {
      const pruned = new Map<string, number>();
      for (const [chatId, recordId] of prev.selected) {
        if (selectableChats.some((c) => c.chat_id === chatId && c.record_id === recordId)) {
          pruned.set(chatId, recordId);
        }
      }
      const allGone = prev.selected.size > 0 && pruned.size === 0;
      if (!allGone && pruned.size === prev.selected.size) {
        return prev;
      }
      return { mode: prev.mode && !allGone, selected: pruned, round: prev.round };
    });
  }, [bulkSelect, bulkSelect.mode, bulkSelect.selected, selectableChats, onBulkSelectChange]);
  // 单行勾选按 onChange 传入的【点击后的新值】确定意图：true = 本次点击把行勾上
  // → 选中意图（加入并带回多选模式；回执自动退出后用户重新勾选也照常带回）；
  // false = 本次点击把行取消 → 取消意图（按行身份移除；回执已先行移除则 bail-out
  // no-op，绝不反向把条目加回来）。
  const toggleSelect = (chat: ChatMeta, checked: boolean) => {
    onBulkSelectChange((prev) => {
      const next = new Map(prev.selected);
      if (checked) {
        if (next.get(chat.chat_id) === chat.record_id) return prev;
        next.set(chat.chat_id, chat.record_id as number);
        return { mode: true, selected: next, round: prev.round };
      }
      if (next.get(chat.chat_id) !== chat.record_id) return prev;
      next.delete(chat.chat_id);
      return { ...prev, selected: next };
    });
  };
  // 右键 / 长按菜单的「重命名」由 App 发起（菜单在 App 层渲染）：请求到达即进入
  // 对应行的编辑态。依赖整个请求对象：同一行连续重命名（nonce 递增）也会重新进入。
  useEffect(() => {
    if (!renameRequest) return;
    // 菜单入口的普通会话改名也是「新的编辑」（codex r7 P2）：让群聊/对比行
    // 的待恢复失败回填作废，避免 autoFocus 抢焦点触发误提交。
    kindedEditSeqRef.current += 1;
    const token = renameRequest.token;
    // 消费时再校验一次代次：请求已渲染下来、effect 还没跑的间隙里，用户可能双击了
    // 另一行（代次已推进）——此时旧请求作废，不能把编辑态抢回来。
    const granted = onRenameRequestStart
      ? onRenameRequestStart(
          token,
          renameRequest.chatId,
          renameRequest.draft !== undefined,
          renameRequest.wasLocal === true,
        )
      : onRenameEditStart(
          renameRequest.chatId,
          renameRequest.draft !== undefined,
          renameRequest.wasLocal === true,
        );
    onRenameRequestConsumed?.(token);
    if (granted === null) return;
    renameSeq.current += 1;
    editToken.current = granted;
    setRenamingId(renameRequest.chatId);
    // draft 存在时原样恢复（含空串：用户在清空标题、retry 不能变成会话 ID）。
    setRenameDraft(
      renameRequest.draft !== undefined
        ? renameRequest.draft
        : renameRequest.title || renameRequest.chatId,
    );
    setRenamingRecord(renameRequest.recordId);
  }, [
    renameRequest,
    onRenameRequestConsumed,
    onRenameRequestStart,
    onRenameEditStart,
  ]);
  // 输入框挂载后滚进可见区（长列表里菜单可能贴着屏幕边缘弹出）。
  useEffect(() => {
    if (renamingId) renameInputRef.current?.scrollIntoView({ block: "nearest" });
  }, [renamingId]);
  const [archivedOpen, setArchivedOpen] = useState(
    () => localStorage.getItem("rclaw_sidebar_archived_open") === "1",
  );
  useEffect(() => {
    const refresh = () => {
      setCollapsedGroups(loadCollapsedGroups());
      setSidebarView(localStorage.getItem("rclaw_sidebar_view") === "projects" ? "projects" : "type");
      setArchivedOpen(localStorage.getItem("rclaw_sidebar_archived_open") === "1");
    };
    window.addEventListener("rclaw-sync-preferences", refresh);
    return () => window.removeEventListener("rclaw-sync-preferences", refresh);
  }, []);
  const toggleArchived = () => {
    setArchivedOpen((v) => {
      const next = !v;
      try {
        localStorage.setItem("rclaw_sidebar_archived_open", next ? "1" : "0");
      } catch {
        /* localStorage 不可用时仅本次生效 */
      }
      return next;
    });
  };
  const inputRef = useRef<HTMLInputElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const newBtnRef = useRef<HTMLButtonElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);
  useBackClose(newMenuOpen, () => setNewMenuOpen(false));

  useEffect(() => {
    if (!newMenuOpen) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Node)) return;
      if (menuRef.current?.contains(target) || newBtnRef.current?.contains(target)) return;
      setNewMenuOpen(false);
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [newMenuOpen]);

  useEffect(() => {
    if (!newMenuOpen) return;
    setBotsError(null);
    void loadBots()
      .then(setBots)
      .catch((e) => setBotsError(String(e)));
  }, [newMenuOpen, loadBots]);

  // 视图筛选菜单：外点 / Esc / 返回键关闭（镜像 newMenu 的收起模式，r1 P2-2）。
  useBackClose(viewMenuOpen, () => setViewMenuOpen(false));
  useEffect(() => {
    if (!viewMenuOpen) return;
    const onDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Node)) return;
      if (viewMenuRef.current?.contains(target) || viewBtnRef.current?.contains(target)) return;
      setViewMenuOpen(false);
    };
    document.addEventListener("pointerdown", onDown, true);
    return () => document.removeEventListener("pointerdown", onDown, true);
  }, [viewMenuOpen]);

  const toggleGroup = (key: GroupKey) => {
    setCollapsedGroups((prev) => {
      const next = { ...prev, [key]: !prev[key] };
      try {
        localStorage.setItem("rclaw_sidebar_groups", JSON.stringify(next));
      } catch {
        /* localStorage 不可用时仅本次生效 */
      }
      return next;
    });
  };

  const query = search.trim().toLowerCase();
  const match = (text: string) => !query || text.toLowerCase().includes(query);
  const bySearch = (c: ChatMeta) => match(c.title || c.chat_id) || match(c.chat_id);
  // 搜到成员也只展示其分组。
  const visibleMulti = !query ? groups : groups.filter(
    (item) => match(item.title) || match(item.id) || item.members.some(bySearch),
  );
  const showMulti = visibleMulti.length > 0;

  const { pinned, recent, botChats, archived } = useMemo(() => {
    // 置顶会话单独成区放在最前（跨「最近 / 智能体」分组，否则置顶的 bot 会话
    // 仍被压在全部普通会话之后）；组内顺序沿用后端的 pinned 优先 + updated_at。
    const pinned: ChatMeta[] = [];
    const recent: ChatMeta[] = [];
    const botChats: ChatMeta[] = [];
    const archived: ChatMeta[] = [];
    for (const chat of chats) {
      if (chat.archived) {
        archived.push(chat);
      } else if (chat.pinned) {
        pinned.push(chat);
      } else if (chat.chat_id.startsWith("bot-")) {
        botChats.push(chat);
      } else {
        recent.push(chat);
      }
    }
    return { pinned, recent, botChats, archived };
  }, [chats]);

  const visible = (list: ChatMeta[]) => (query ? list.filter(bySearch) : list);
  const visibleRooms = query
    ? rooms.filter((room) => match(room.name) || match(room.id))
    : rooms;

  const startRename = (chat: ChatMeta) => {
    renameSeq.current += 1;
    // 普通会话改名也是「新的编辑」（codex r6 P2）：群聊/对比行的失败回执
    // 不得再恢复本行的编辑态抢走焦点（autofocus 会让普通行失焦并提交）。
    kindedEditSeqRef.current += 1;
    editToken.current = onRenameEditStart(chat.chat_id);
    setRenamingId(chat.chat_id);
    setRenameDraft(chat.title || chat.chat_id);
    setRenamingRecord(chat.record_id);
  };
  const commitRename = async () => {
    const id = renamingId;
    if (!id) return;
    // 空标题交给后端「恢复自动派生标题」（chat_rename 的空串语义），不再当成取消。
    // 重试带回**原始草稿**（只在提交时 trim）：空白差异不能在重试里被吞掉。
    const rawDraft = renameDraft;
    const title = rawDraft.trim();
    const recordId = renamingRecord;
    const token = editToken.current ?? -1;
    const seq = ++renameSeq.current;
    setRenamingId(null);
    setRenamingRecord(undefined);
    const result = await onRename(id, title, recordId).catch(() => "retry" as const);
    if (result !== "retry" || seq !== renameSeq.current) {
      // 成功 / 记录已换代（App 已回读列表并提示）/ 用户已开始另一行编辑：都不回填。
      if (result !== "retry") {
        // 只清理仍是本次编辑的本地 token（用户已开新编辑时别动它）。
        if (editToken.current === token) editToken.current = null;
        onRenameEditEnd(token);
      }
      return;
    }
    // 瞬时失败：带着原始草稿重新发起编辑。交给 App（抽屉可能已卸载本实例，重开时要恢复；
    // 且 App 会核对编辑代次，旧的 retry 不会覆盖抽屉重开后的新编辑）。
    if (onRenameRetry) {
      onRenameRetry(id, rawDraft, recordId, token);
    } else {
      setRenamingId(id);
      setRenameDraft(rawDraft);
      setRenamingRecord(recordId);
    }
  };

  // ⋯ 菜单的「重命名」由 App 发起（菜单在 App 层渲染）：请求到达即进入对应
  // 群聊行的编辑态（镜像普通会话 renameRequest 的消费模式）。
  useEffect(() => {
    if (!roomRenameRequest) return;
    kindedEditSeqRef.current += 1;
    // 反向同理（codex r7 P2）：普通行未完成的失败回填作废，避免它抢焦点。
    renameSeq.current += 1;
    setKindedRename({
      kind: "room",
      id: roomRenameRequest.id,
      initial: roomRenameRequest.name,
    });
    setKindedDraft(roomRenameRequest.name);
    onRoomRenameRequestConsumed?.();
    // 依赖整个请求对象：同一行连续重命名（nonce 递增）也会重新进入。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [roomRenameRequest]);

  /** 群聊/对比会话改名提交（2026-12-09 问题 1）：服务端 trim 后的值是唯一
   *  裁决（长度/配对码在 Rust 侧校验），失败已由 App toast——不回填草稿、
   *  不搬普通会话那套跨挂载重试（单行短操作，重试可从菜单/按钮再发起）。 */
  const commitKindedRename = async () => {
    const target = kindedRename;
    if (!target) return;
    const value = kindedDraft;
    const editSeq = kindedEditSeqRef.current;
    setKindedRename(null);
    setKindedDraft("");
    // 与进入编辑时的初始值相同则跳过（codex r2 P2）：第一次改名回读前
    // 重开同一行会带旧标题，未改字符的失焦提交会排进串行写队列，把用户
    // 随后看到的新标题再写回旧值。
    if (value === target.initial) return;
    const ok =
      target.kind === "room"
        ? await onRoomRename(target.id, value)
        : await onMultiRename(target.id, value);
    if (ok) return;
    // 失败保留草稿（codex r4 P2）：服务端拒绝（编排进行中/校验失败）已由
    // App toast；恢复编辑态免得重输。只在**编辑代次未变**时恢复（codex r5
    // P2）——期间用户已开始别的行编辑时，目标与草稿都不动。
    if (kindedEditSeqRef.current !== editSeq) return;
    setKindedRename(target);
    setKindedDraft(value);
  };

  const rowClass = (active: boolean) =>
    `group flex items-center rounded-lg transition ${
      active ? "bg-[#1a2030] text-indigo-200" : "text-gray-400 hover:bg-[#1a1f29]"
    }`;

  /** 项目视图形态（projectView=true）：行尾显示相对时间（更新时间），行可拖拽
   *  进项目（CHAT_DRAG_TYPE 载荷含 recordId 与 source=当前有效归属；占位无
   *  record_id 由 App 走 pending 迁移）。相对时间格式见 lib/projectTime
   *  （docs/projects-sidebar-design.md §5.5）。 */
  const chatRow = (
    chat: ChatMeta,
    projectView = false,
    sourceProjectId: number | null = null,
  ) => {
    const member = /^ms-\d+-[a-f0-9]+-(\d+)$/.exec(chat.chat_id);
    const title = syncTitle(chat.title || (member ? "会话 " + member[1] : chat.chat_id), syncMarks[chat.chat_id]);
    const busy = isBusy(chat.chat_id);
    return (
      <div
        key={chat.chat_id}
        data-chat-row
        className={rowClass(activeId === chat.chat_id)}
        draggable={projectView && !compact}
        onDragStart={
          projectView
            ? (e) => {
                if (compact) return;
                e.dataTransfer.setData(
                  CHAT_DRAG_TYPE,
                  JSON.stringify({
                    chatId: chat.chat_id,
                    recordId: chat.record_id,
                    source: sourceProjectId,
                    epoch: chatEpochOf(chat.chat_id),
                  }),
                );
                e.dataTransfer.effectAllowed = "move";
              }
            : undefined
        }
      >
        {bulkSelect.mode && !projectView && chat.record_id !== undefined && (
          <input
            type="checkbox"
            checked={bulkSelect.selected.get(chat.chat_id) === chat.record_id}
            onChange={(e) => toggleSelect(chat, e.currentTarget.checked)}
            onClick={(e) => e.stopPropagation()}
            disabled={busy}
            title={busy ? "Agent 工作中，跳过" : undefined}
            aria-label={`选择会话 ${title}`}
            className="ml-2.5 h-3.5 w-3.5 shrink-0 accent-indigo-500 disabled:opacity-40"
          />
        )}
        {renamingId !== chat.chat_id && <SessionStatusIndicator busy={busy} />}
        {pendingAskChats.includes(chat.chat_id) && (
          <span
            title="有提问等待你的应答（进入会话在输入框上方作答）"
            aria-label="待应答提问"
            className="ml-1 flex h-4 min-w-4 shrink-0 items-center justify-center rounded-full bg-amber-500/20 px-1 text-[10px] font-semibold text-amber-300"
          >
            ?
          </span>
        )}
        {renamingId === chat.chat_id ? (
          <input
            ref={renameInputRef}
            autoFocus
            value={renameDraft}
            onChange={(e) => setRenameDraft(e.target.value)}
            onClick={(e) => e.stopPropagation()}
            onKeyDown={(e) => {
              // 输入法用回车确认候选时不提交（codex r7 基线 P2）。
              if (e.key === "Enter" && !e.nativeEvent.isComposing) {
                void commitRename();
              }
              else if (e.key === "Escape") {
                // Esc 在此消费（codex r1 P1-4）：不再冒泡到 document 的全局
                // Esc 处理器——否则同一次 Esc 会穿过侧栏关掉前景覆盖层
                // （群聊/对比页）。IME 组合中的 Esc 交给输入法取消组合：
                // 照样消费冒泡，但不退出编辑。
                e.stopPropagation();
                if (e.nativeEvent.isComposing) return;
                const token = editToken.current;
                if (token !== null) {
                  if (editToken.current === token) editToken.current = null;
                  onRenameEditEnd(token);
                }
                setRenamingId(null);
              }
            }}
            onBlur={() => void commitRename()}
            maxLength={120}
            placeholder={chat.chat_id}
            className="min-w-0 flex-1 rounded-md border border-indigo-500/50 bg-[#161a22] px-2 py-1 text-xs text-gray-200 outline-none"
          />
        ) : (
          <button
            onClick={() => onOpenChat(chat.chat_id)}
            onDoubleClick={() => startRename(chat)}
            onFocus={() => setFocusedRow(chat.chat_id)}
            onBlur={() => setFocusedRow(null)}
            onContextMenu={(e) => {
              e.preventDefault();
              onChatMenu(
                chat.chat_id,
                chat.title || chat.chat_id,
                chat.record_id,
                // 与「⋯」按钮同一约束：菜单有最小宽度，贴右缘时往回收。
                Math.min(e.clientX, window.innerWidth - 176),
                Math.max(4, Math.min(e.clientY, window.innerHeight - 260)),
                e.currentTarget,
              );
            }}
            className="min-w-0 flex-1 px-2 py-1.5 text-left max-md:py-2.5"
            title={`${title}（双击重命名，右键更多操作）`}
          >
            <div className="flex flex-wrap items-center gap-x-1.5 gap-y-0.5 [&>span]:max-w-full">
              <span className={`flex min-w-0 items-center gap-1 truncate text-xs max-md:text-[13px] ${chat.unread_reply_id ? "grow basis-10 font-medium" : ""}`}>
                {chat.pinned && (
                  <span title="已置顶" className="shrink-0 text-[10px] text-amber-400/90">
                    📌
                  </span>
                )}
                {chat.chat_id.startsWith("bot-") && (
                  <span className="shrink-0 text-gray-500">
                    <BotIcon />
                  </span>
                )}
                <ScrollingTitle
                  text={title}
                  enabled={titleScroll}
                  active={!activeRoomId && activeId === chat.chat_id}
                  engaged={focusedRow === chat.chat_id}
                  className="min-w-0 flex-1"
                />
              </span>
              <SyncMarkTags mark={syncMarks[chat.chat_id]} />
              {!!chat.unread_reply_id && <UnreadBadge />}
            </div>
          </button>
        )}
        {projectView && renamingId !== chat.chat_id && (
          <span
            title={`更新于 ${formatRelativeTime(chat.updated_at, timeNow)}`}
            className={`mr-0.5 shrink-0 text-[10px] leading-none text-gray-600 ${chat.unread_reply_id && !busy ? "group-hover:hidden" : ""}`}
          >
            {formatRelativeTime(chat.updated_at, timeNow)}
          </span>
        )}
        {!busy && renamingId !== chat.chat_id && (
          <>
            <button
              onClick={(e) => {
                e.stopPropagation();
                const r = e.currentTarget.getBoundingClientRect();
                onChatMenu(
                  chat.chat_id,
                  chat.title || chat.chat_id,
                  chat.record_id,
                  Math.min(r.left, window.innerWidth - 176),
                  Math.max(4, Math.min(r.bottom + 4, window.innerHeight - 260)),
                  e.currentTarget,
                );
              }}
              title="会话操作"
              className={`mr-0.5 hidden shrink-0 rounded px-1.5 py-0.5 text-xs leading-none text-gray-500 transition group-hover:block hover:text-gray-200 ${
                projectView && compact ? "!block" : ""
              }`}
            >
              ⋯
            </button>
            <button
              onClick={() => onArchive(chat.chat_id, chat.record_id)}
              title="归档此会话"
              className="mr-1 hidden rounded px-1 text-[10px] text-gray-500 transition hover:text-amber-300 group-hover:block"
            >
              归档
            </button>
          </>
        )}
      </div>
    );
  };

  const roomRow = (room: GroupRoom) => (
    <div key={room.id} className={rowClass(false)}>
      <span
        title={room.running ? "编排进行中" : "空闲"}
        className={`ml-3 h-2 w-2 shrink-0 rounded-full ${
          room.running ? "animate-pulse bg-emerald-400" : "bg-emerald-500/60"
        }`}
      />
      {kindedRename?.kind === "room" && kindedRename.id === room.id ? (
        <input
          ref={renameInputRef}
          autoFocus
          value={kindedDraft}
          onChange={(e) => setKindedDraft(e.target.value)}
          onClick={(e) => e.stopPropagation()}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) {
              void commitKindedRename();
            } else if (e.key === "Escape") {
              // Esc 在此消费（codex r1 P1-4）：不冒泡到 document 的全局 Esc
              // 处理器（否则会关掉前景覆盖层）。IME 组合中的 Esc 交给输入法
              // 取消组合：照样消费冒泡，但不退出编辑。
              e.stopPropagation();
              if (e.nativeEvent.isComposing) return;
              setKindedRename(null);
            }
          }}
          onBlur={() => void commitKindedRename()}
          placeholder={room.name}
          className="min-w-0 flex-1 rounded-md border border-indigo-500/50 bg-[#161a22] px-2 py-1 text-xs text-gray-200 outline-none"
        />
      ) : (
        <button
          onClick={() => onOpenRoom(room.id)}
          onFocus={() => setFocusedRow(`room:${room.id}`)}
          onBlur={() => setFocusedRow(null)}
          className="min-w-0 flex-1 px-2 py-1.5 text-left max-md:py-2.5"
          title={`${room.name}（${room.members.length} 个成员，⋯ 菜单可重命名）`}
        >
          <span className="flex min-w-0 items-center gap-1 truncate text-xs max-md:text-[13px]">
            <span className="shrink-0 text-gray-500">
              <UsersIcon />
            </span>
            <ScrollingTitle
              text={room.name}
              enabled={titleScroll}
              active={room.id === activeRoomId}
              engaged={focusedRow === `room:${room.id}`}
              className="min-w-0 flex-1"
            />
          </span>
        </button>
      )}
      <button
        onClick={(e) => {
          const r = e.currentTarget.getBoundingClientRect();
          onRoomMenu(room, r.left, Math.min(r.bottom + 4, window.innerHeight - 160));
        }}
        title="群聊操作"
        className="mr-1 shrink-0 rounded px-1.5 py-0.5 text-xs leading-none text-gray-500 transition hover:text-gray-200"
      >
        ⋯
      </button>
    </div>
  );

  /** 并行对话分组行（镜像 chatRow 的行样式；行尾 × 删除，2026-12-09 问题 6）。 */
  const multiRow = (item: SidebarGroup) => (
    <div key={`multi:${item.id}`} className={rowClass(item.members.some((c) => c.chat_id === activeId))}>
      {kindedRename?.kind === "multi" && kindedRename.id === item.id ? (
        <input
          ref={renameInputRef}
          autoFocus
          value={kindedDraft}
          onChange={(e) => setKindedDraft(e.target.value)}
          onClick={(e) => e.stopPropagation()}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.nativeEvent.isComposing) {
              void commitKindedRename();
            } else if (e.key === "Escape") {
              // Esc 在此消费（同上）：不冒泡到 document 的全局 Esc 处理器。
              // IME 组合中的 Esc 交给输入法取消组合：照样消费冒泡，不退出。
              e.stopPropagation();
              if (e.nativeEvent.isComposing) return;
              setKindedRename(null);
            }
          }}
          onBlur={() => void commitKindedRename()}
          placeholder={item.title || "并行对话"}
          className="min-w-0 flex-1 rounded-md border border-indigo-500/50 bg-[#161a22] px-2 py-1 text-xs text-gray-200 outline-none"
        />
      ) : (
        <button
          onClick={() => onOpenMultiChatSession(item.id)}
          onFocus={() => setFocusedRow(`multi:${item.id}`)}
          onBlur={() => setFocusedRow(null)}
          className="flex min-w-0 flex-1 flex-wrap items-center gap-x-1.5 gap-y-0.5 px-2 py-1.5 text-left max-md:py-2.5"
          title={`${item.title || "并行对话"}（${item.participants} 个会话，✎ 可重命名）`}
        >
          <span title="并行对话" className="shrink-0 text-indigo-400"><MultiChatIcon /></span>
          {(summaryJobs.get(item.id)?.state === "running" || item.members.some((c) => isBusy(c.chat_id))) && <SessionStatusIndicator busy />}
          {item.members.some((c) => pendingAskChats.includes(c.chat_id)) && (
            <span title="有子会话等待应答" className="text-xs text-amber-400">?</span>
          )}
          <span className="flex min-w-0 grow basis-8 items-center gap-1 truncate text-xs max-md:text-[13px]">
            <ScrollingTitle
              text={item.title || "并行对话"}
              enabled={titleScroll}
              active={item.members.some((c) => c.chat_id === activeId)}
              engaged={focusedRow === `multi:${item.id}`}
              className={item.unreadCount ? "min-w-0 flex-1 font-medium" : "min-w-0 flex-1"}
            />
          </span>
          <SummaryStatus job={summaryJobs.get(item.id)} />
          <UnreadBadge count={item.unreadCount} />
        </button>
      )}
      <button
        onClick={(e) => {
          e.stopPropagation();
          const initial = item.title || "并行对话";
          kindedEditSeqRef.current += 1;
          renameSeq.current += 1;
          setKindedRename({ kind: "multi", id: item.id, initial });
          setKindedDraft(initial);
        }}
        title="重命名此分组"
        className="shrink-0 rounded px-1 text-[10px] text-gray-500 transition hover:text-gray-200"
      >
        ✎
      </button>
      <button
        onClick={() => onDeleteMultiChat(item.id, item.title || "并行对话")}
        disabled={summaryJobs.get(item.id)?.state === "running"}
        title="删除此分组"
        className="mr-1 shrink-0 rounded px-1 text-[10px] text-gray-500 transition hover:text-red-400"
      >
        ×
      </button>
    </div>
  );

  const groupHeader = (key: GroupKey, label: string, count: number) => (
    <button
      onClick={() => toggleGroup(key)}
      className="mt-2 flex w-full items-center justify-between rounded-lg px-2 py-1 text-[11px] text-gray-500 transition hover:text-gray-300"
    >
      <span>
        {label}
        {count > 0 ? `（${count}）` : ""}
      </span>
      <span>{collapsedGroups[key] ? "▸" : "▾"}</span>
    </button>
  );

  // 搜索时按过滤结果显示分组（零命中不渲染空标题）；无搜索时按有无内容显示。
  const shown = (list: ChatMeta[]) => (query ? visible(list).length : list.length);
  const showPinned = shown(pinned) > 0;
  const showRecent = shown(recent) > 0;
  const showBots = shown(botChats) > 0;
  const showRooms = query ? visibleRooms.length > 0 : rooms.length > 0;
  const showArchived = shown(archived) > 0;
  // 多选操作条「全选」的作用范围：与逐行复选框【实际渲染】的可操作范围一致——
  // 分组按当前展开状态过滤，搜索命中自动展开；折叠分组里未显示的行看不见、也
  // 不可操作，不进全选（否则确认框数量与界面对不上，折叠行会被悄悄纳入清单）。
  const rendered = (list: ChatMeta[], key: GroupKey) =>
    collapsedGroups[key] && !query ? [] : visible(list);
  const visibleSelectable = [
    ...rendered(pinned, "pinned"),
    ...rendered(recent, "recent"),
    ...rendered(botChats, "bots"),
    ...(archivedOpen || query ? visible(archived) : []),
  ].filter((c) => c.record_id !== undefined && !isBusy(c.chat_id));
  const scopeAllSelected =
    visibleSelectable.length > 0 &&
    visibleSelectable.every((c) => liveSelected.get(c.chat_id) === c.record_id);

  if (collapsed && !compact) {
    return (
      <div className="relative flex h-full flex-col items-center gap-1 py-3">
        <button
          ref={newBtnRef}
          onClick={() => setNewMenuOpen((v) => !v)}
          title="新建"
          className="flex h-9 w-9 items-center justify-center rounded-lg text-lg text-gray-400 transition hover:bg-[#1a1f29] hover:text-indigo-300"
        >
          ＋
        </button>
        <button
          onClick={() => {
            onToggleCollapse?.();
            setTimeout(() => searchRef.current?.focus(), 60);
          }}
          title="搜索会话"
          className="flex h-9 w-9 items-center justify-center rounded-lg text-gray-400 transition hover:bg-[#1a1f29] hover:text-gray-200"
        >
          <SearchIcon />
        </button>
        <button
          onClick={onBulkCleanup}
          title="清空 / 归档全部会话"
          aria-label="清空 / 归档全部会话"
          className="flex h-9 w-9 items-center justify-center rounded-lg text-gray-400 transition hover:bg-[#1a1f29] hover:text-gray-200"
        >
          <SweepIcon />
        </button>
        {onOpenDocuments && (
          <button
            onClick={onOpenDocuments}
            title="文档"
            aria-label="文档"
            className="flex h-9 w-9 items-center justify-center rounded-lg text-gray-400 transition hover:bg-[#1a1f29] hover:text-gray-200"
          >
            <DocIcon />
          </button>
        )}
        <button
          onClick={onOpenActivity}
          title="活动"
          className="relative flex h-9 w-9 items-center justify-center rounded-lg text-gray-400 transition hover:bg-[#1a1f29] hover:text-gray-200"
        >
          <ActivityIcon />
          {activityCount > 0 && (
            <span className="absolute right-1 top-1 h-2 w-2 rounded-full bg-amber-400" />
          )}
        </button>
        <div className="flex-1" />
        <div className="w-full px-1 pb-1 text-center text-[10px] leading-4 text-gray-400">
          <div title="上下文使用">
            {usage && usage.context_length > 0
              ? `${Math.round((usage.request_used / usage.context_length) * 100)}%`
              : "—"}
          </div>
          <div title="内存占用">
            {usage && usage.rss_bytes > 0
              ? `${Math.round(usage.rss_bytes / (1024 * 1024))} MiB`
              : "—"}
          </div>
        </div>
        <button
          onClick={onToggleCollapse}
          title="展开侧栏"
          className="flex h-9 w-9 items-center justify-center rounded-lg text-xs text-gray-500 transition hover:bg-[#1a1f29] hover:text-gray-200"
        >
          »
        </button>
        {newMenuOpen && (
          <div ref={menuRef} className="absolute left-14 top-3 z-50">
            {newMenu()}
          </div>
        )}
      </div>
    );
  }

  /** 新建菜单。compact（安卓抽屉）已把新建/仅本机/导入/并行对话/文档提到外面，菜单只留
   *  群聊与智能体入口，触发器也换成机器人图标；固定宽度防止长名字撑出抽屉。 */
  function newMenu() {
    const item =
      "block w-full whitespace-nowrap rounded-md px-3 py-1.5 text-left text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100";
    return (
      <div
        className={`${compact ? "w-full" : "min-w-44"} rounded-xl border border-[#2a2f3a] bg-[#141821] py-1 shadow-2xl`}
      >
        {!compact && (
          <>
            <button
              className={item}
              onClick={() => {
                setNewMenuOpen(false);
                onNewChat();
              }}
            >
              新建对话
            </button>
            {syncOn && (
              <button
                className={item}
                onClick={() => {
                  setNewMenuOpen(false);
                  onNewLocalChat();
                }}
              >
                仅本机对话
              </button>
            )}
            <button
              className={item}
              disabled={importBusy}
              onClick={() => {
                setNewMenuOpen(false);
                inputRef.current?.click();
              }}
            >
              {importBusy ? "导入中…" : "导入会话包…"}
            </button>
            <div className="my-1 border-t border-[#252b36]" />
          </>
        )}
        <button
          className={item}
          onClick={() => {
            setNewMenuOpen(false);
            onOpenGroupCreate();
          }}
        >
          发起群聊…
        </button>
        {!compact && (
          <button
            className={item}
            onClick={() => {
              setNewMenuOpen(false);
              onOpenMultiChat();
            }}
          >
            并行对话…
          </button>
        )}
        {!compact && onOpenDocuments && (
          <button
            className={item}
            onClick={() => {
              setNewMenuOpen(false);
              onOpenDocuments();
            }}
          >
            文档…
          </button>
        )}
        {bots.length > 0 && (
          <>
            <div className="px-3 py-1 text-[10px] uppercase tracking-wide text-gray-600">
              与智能体对话
            </div>
            <div className="max-h-40 overflow-y-auto">
              {bots.map((bot) => (
                <button
                  key={bot.name}
                  className={item}
                  title={compact ? `${bot.title} @${bot.name}` : undefined}
                  onClick={() => {
                    setNewMenuOpen(false);
                    onOpenBotChat(bot.name);
                  }}
                >
                  <span className={compact ? "flex min-w-0 items-start gap-1.5" : "inline-flex items-center gap-1.5"}>
                    <span className={compact ? "mt-px shrink-0 text-gray-500" : ""}>
                      <BotIcon />
                    </span>
                    {compact ? (
                      <span className="min-w-0 flex-1">
                        <span className="block truncate">{bot.title}</span>
                        <span className="block whitespace-normal break-words text-xs leading-4 text-gray-400">
                          @{bot.name}
                        </span>
                      </span>
                    ) : (
                      <>
                        {bot.title}
                        <span className="text-gray-600">@{bot.name}</span>
                      </>
                    )}
                  </span>
                </button>
              ))}
            </div>
          </>
        )}
        {botsError && <div className="px-3 py-1 text-[10px] text-red-400">{botsError}</div>}
        <div className="my-1 border-t border-[#252b36]" />
        <button
          className={item}
          onClick={() => {
            setNewMenuOpen(false);
            onManageBots();
          }}
        >
          管理智能体…
        </button>
      </div>
    );
  }

  const actionClass = compact
    ? "flex h-11 min-w-0 flex-1 items-center justify-center rounded-lg border border-[#2a2f3a] text-gray-300 transition active:bg-[#1a1f29] [&>svg]:h-[18px] [&>svg]:w-[18px]"
    : "flex h-8 w-8 shrink-0 items-center justify-center rounded-lg text-gray-400 transition hover:bg-[#1a1f29] hover:text-gray-200";
  const sessionSearch = (
    <label className="relative flex min-w-[5.5rem] flex-1 items-center">
      <span className="pointer-events-none absolute left-2 text-gray-400">
        <SearchIcon />
      </span>
      <input
        ref={searchRef}
        value={search}
        onChange={(e) => setSearch(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.stopPropagation();
            setSearch("");
            e.currentTarget.blur();
          }
        }}
        aria-label="搜索会话"
        placeholder="搜索会话"
        className={`w-full min-w-0 rounded-lg border border-[#2a2f3a] bg-[#10141c] pl-7 pr-2 text-xs text-gray-200 outline-none transition focus:border-indigo-500/50 ${
          compact ? "h-11" : "h-8"
        }`}
      />
    </label>
  );

  return (
    <div className="relative flex h-full min-h-0 flex-col">
      <input
        ref={inputRef}
        type="file"
        className="hidden"
        onChange={(e) => {
          const file = e.target.files && e.target.files[0];
          e.target.value = "";
          if (file) onImportBundle(file);
        }}
      />
      <div className="flex items-center gap-2 px-3 pb-1 pt-3">
        {!compact && (
          <div className="rclaw-logo h-8 w-8 shrink-0" aria-hidden="true" />
        )}
        <span className="min-w-0 flex-1 truncate font-semibold text-gray-100">RClaw</span>
        <button
          ref={newBtnRef}
          onClick={() => setNewMenuOpen((v) => !v)}
          title={compact ? "群聊与智能体" : "新建"}
          aria-label={compact ? "群聊与智能体" : undefined}
          aria-expanded={compact ? newMenuOpen : undefined}
          className={
            compact
              ? "ml-auto flex h-11 w-11 items-center justify-center rounded-lg text-gray-400 transition active:bg-[#1a1f29] active:text-indigo-300"
              : "ml-auto flex h-8 items-center gap-0.5 rounded-lg px-2 text-base leading-none text-gray-400 transition hover:bg-[#1a1f29] hover:text-indigo-300"
          }
        >
          {compact ? (
            <span className="flex items-center gap-0.5">
              <BotIcon />
              <span className="text-[9px] leading-none">▾</span>
            </span>
          ) : (
            <>
              ＋<span className="text-[10px]">▾</span>
            </>
          )}
        </button>
        {!compact && (
          <button
            onClick={onToggleCollapse}
            title="收起侧栏"
            className="rounded-md px-1.5 py-1.5 text-gray-500 transition hover:bg-[#1a1f29] hover:text-gray-200"
          >
            «
          </button>
        )}
      </div>
      {newMenuOpen && (
        <div
          ref={menuRef}
          className={`absolute z-50 ${
            compact ? "right-3 top-14 w-[15rem] max-w-[calc(100%_-_1.5rem)]" : "left-3 top-12"
          }`}
        >
          {newMenu()}
        </div>
      )}
      {compact && (
        <div className="grid grid-cols-5 items-center gap-1.5 px-3 pb-1.5">
          <button
            onClick={onNewChat}
            className={`flex h-11 min-w-0 items-center justify-center gap-1 rounded-lg border border-indigo-500/40 bg-indigo-500/10 text-[13px] font-medium text-indigo-200 transition active:bg-indigo-500/20 ${syncOn ? "col-span-2" : "col-span-3"}`}
          >
            <PlusIcon />
            新建对话
          </button>
          {syncOn && (
            <button
              onClick={onNewLocalChat}
              title="新对话只保存在本机、不参与多端同步"
              className={`${actionClass} text-xs`}
            >
              仅本机
            </button>
          )}
          <button
            onClick={() => inputRef.current?.click()}
            disabled={importBusy}
            title={importBusy ? "导入中…" : "导入会话包"}
            aria-label={importBusy ? "导入中" : "导入会话包"}
            className={`${actionClass} disabled:opacity-50`}
          >
            <ImportIcon />
          </button>
          {/* 并行对话（设计稿 §25）：会话列表侧栏顶部直达入口（与新建对话同排）。 */}
          <button
            onClick={onOpenMultiChat}
            title="并行对话（向多个独立会话同时提问并总结回答）"
            aria-label="并行对话"
            className={actionClass}
          >
            <MultiChatIcon />
          </button>
        </div>
      )}
      {/* 抽屉的两排按钮共用五列，搜索独占一行。桌面侧栏拖窄时整组按钮换行。 */}
      <div className="flex flex-wrap items-center gap-1.5 px-3 pb-1.5">
        {!compact && sessionSearch}
        <div className={compact ? "relative flex w-full gap-1.5" : "relative ml-auto flex gap-1"}>
          <button
            ref={viewBtnRef}
            onClick={() => setViewMenuOpen((v) => !v)}
            title="筛选视图"
            aria-label="筛选视图"
            aria-expanded={viewMenuOpen}
            className={actionClass}
          >
            <FilterIcon />
          </button>
          {viewMenuOpen && (
            <div
              ref={viewMenuRef}
              className="absolute right-0 top-full z-50 min-w-36 rounded-xl border border-[#2a2f3a] bg-[#141821] py-1 shadow-2xl"
            >
              {(
                [
                  ["type", "按类型"],
                  ["projects", "按项目"],
                ] as const
              ).map(([value, label]) => (
                <button
                  key={value}
                  onClick={() => {
                    setViewMenuOpen(false);
                    switchView(value);
                  }}
                  className="flex w-full items-center justify-between gap-2 rounded-md px-3 py-1.5 text-left text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
                >
                  <span>{label}</span>
                  {sidebarView === value && <span className="text-indigo-400">✓</span>}
                </button>
              ))}
            </div>
          )}
          {onOpenDocuments && (
            <button
              onClick={onOpenDocuments}
              title="文档：全部文档与收藏夹"
              aria-label="文档"
              className={actionClass}
            >
              <DocIcon />
            </button>
          )}
          <button
            onClick={onBulkCleanup}
            title="清空 / 归档全部会话"
            aria-label="清空 / 归档全部会话"
            className={actionClass}
          >
            <SweepIcon />
          </button>
          {compact && (
            <button
              onClick={onOpenActivity}
              title={activityCount > 0 ? `活动，${activityCount} 项活跃任务` : "活动"}
              aria-label={activityCount > 0 ? `活动，${activityCount} 项活跃任务` : "活动"}
              className={`relative ${actionClass}`}
            >
              <ActivityIcon />
              {activityCount > 0 && (
                <span
                  className={`absolute -right-1 -top-1 min-w-3.5 rounded-full bg-amber-400 px-1 text-[9px] leading-[14px] text-black ${
                    activityPulse ? "animate-pulse" : ""
                  }`}
                >
                  {activityCount}
                </span>
              )}
            </button>
          )}
          {compact && onOpenBrowser && (
            <button
              onClick={onOpenBrowser}
              title="浏览器"
              aria-label="浏览器"
              className={actionClass}
            >
              <GlobeIcon />
            </button>
          )}
        </div>
        {compact && sessionSearch}
      </div>
      {bulkSelect.mode ? (
        // 多选模式的操作条：勾选数量 / 全选 / 归档 / 删除 / 取消。归档与删除分别
        // 交给 App 弹确认框（归档可恢复；删除走回收站、多端传播）。
        // 「全选」只覆盖【当前搜索范围内】非忙碌的持久化行——与逐行复选框的
        // 可操作范围一致，不会把未显示的行或忙碌行偷偷卷进清单；范围内为空时
        // 不改变选择（含其他搜索范围里已勾选的）。
        <div className="flex items-center gap-2 px-3 pb-1 text-[11px]">
          <span className="text-gray-400">已选 {selectedCount}</span>
          <button
            onClick={() => {
              // 范围为空：不改变选择（其他搜索范围里已勾选的保留）。
              if (visibleSelectable.length === 0) {
                return;
              }
              onBulkSelectChange((prev) => {
                if (scopeAllSelected) {
                  // 只取消当前范围内的勾选；其他搜索范围里已勾选的保留。
                  const next = new Map(prev.selected);
                  for (const c of visibleSelectable) next.delete(c.chat_id);
                  return { ...prev, selected: next };
                }
                // 全选是明确的加入意图：若期间回执把最后一项清空并自动退出了
                // 多选模式，这里把模式一并带回（与单行勾选同一口径；条仍可见，
                // 新勾选不会落成隐藏选择，重新进入多选也就不会清掉它）。
                const next = new Map(prev.selected);
                for (const c of visibleSelectable) {
                  next.set(c.chat_id, c.record_id as number);
                }
                return { mode: true, selected: next, round: prev.round };
              });
            }}
            disabled={visibleSelectable.length === 0}
            className="rounded px-1 py-0.5 text-gray-500 transition hover:text-gray-300 disabled:opacity-40"
          >
            {scopeAllSelected ? "全不选" : "全选"}
          </button>
          <span className="flex-1" />
          <button
            onClick={() => {
              const targets = [...liveSelected].map(([chat_id, record_id]) => ({
                chat_id,
                record_id,
              }));
              onBatchArchive(targets);
            }}
            disabled={selectedCount === 0}
            className="rounded-md border border-indigo-500/50 bg-indigo-500/10 px-2.5 py-1 font-medium text-indigo-200 transition hover:bg-indigo-500/20 disabled:opacity-40"
          >
            归档（{selectedCount}）
          </button>
          <button
            onClick={() => {
              const targets = [...liveSelected].map(([chat_id, record_id]) => ({
                chat_id,
                record_id,
              }));
              onBatchDelete(targets);
            }}
            disabled={selectedCount === 0}
            className="rounded-md bg-red-600/90 px-2.5 py-1 font-medium text-white transition hover:bg-red-500 disabled:opacity-40"
          >
            删除（{selectedCount}）
          </button>
          <button
            onClick={() => {
              // 手动取消 = 结束本轮：轮次 +1，让旧请求的迟到回执不再清掉
              // 之后新一轮的选择（回执只收敛发起时的同一轮）。
              onBulkSelectChange((prev) => ({
                mode: false,
                selected: new Map<string, number>(),
                round: prev.round + 1,
              }));
            }}
            className="rounded px-1 py-0.5 text-gray-500 transition hover:text-gray-300"
          >
            取消
          </button>
        </div>
      ) : (
        // 批量入口只在「按类型」视图提供（r1 P1-7）：项目视图渲染不到 Bot 会话
        // 与分页外/折叠中的行，不能把看不见的会话选进删除清单。清扫按钮保持全局。
        sidebarView === "type" &&
        selectableChats.length > 0 && (
          <div className="px-3 pb-1 text-right">
            <button
              onClick={() => {
                // 重新进入 = 开启新一轮（同「取消」，旧回执不跨轮收敛）。
                onBulkSelectChange((prev) => ({
                  mode: true,
                  selected: new Map<string, number>(),
                  round: prev.round + 1,
                }));
              }}
              className="rounded px-1.5 py-0.5 text-[11px] text-gray-500 transition hover:text-gray-300"
            >
              批量管理…
            </button>
          </div>
        )
      )}
      <div className="min-h-0 flex-1 overflow-y-auto px-3 pb-2">
        {sidebarView === "projects" ? (
          // 「按项目」视图（docs/projects-sidebar-design.md）：置顶会话 → 置顶项目 →
          // 项目 → 任务。会话行复用 chatRow 的项目形态（相对时间 + 可拖拽）。
          <SidebarProjects
            chats={chats}
            groups={visibleMulti}
            renderGroupRow={multiRow}
            projects={projects}
            pending={pendingProjectByChat}
            query={query}
            renderSessionRow={(chat, source) => chatRow(chat, true, source)}
            sourceOf={sourceOf}
            chatEpochOf={chatEpochOf}
            onNewChatInProject={onNewChatInProject}
            onNewChat={onNewChat}
            onProjectCreate={onProjectCreate}
            onProjectEdit={onProjectEdit}
            onProjectPin={onProjectPin}
            onProjectDelete={onProjectDelete}
            onProjectReorder={onProjectReorder}
            onOpenProjectManagement={onOpenProjectManagement}
            onMoveChatToProject={onMoveChatToProject}
            compact={compact}
          />
        ) : (
          <>
        {showPinned && (
          <>
            {groupHeader("pinned", "置顶", shown(pinned))}
            {(!collapsedGroups.pinned || query) && (
              <div className="space-y-0.5">{visible(pinned).map((c) => chatRow(c))}</div>
            )}
          </>
        )}
        {showRecent && (
          <>
            {groupHeader("recent", "最近", shown(recent))}
            {!collapsedGroups.recent || query ? (
              <div className="space-y-0.5">{visible(recent).map((c) => chatRow(c))}</div>
            ) : null}
          </>
        )}
        {showBots && (
          <>
            {groupHeader("bots", "智能体", shown(botChats))}
            {!collapsedGroups.bots || query ? (
              <div className="space-y-0.5">{visible(botChats).map((c) => chatRow(c))}</div>
            ) : null}
          </>
        )}
        {showMulti && (
          <>
            {groupHeader("multi", "并行对话", visibleMulti.length)}
            {!collapsedGroups.multi || query ? (
              <div className="space-y-0.5">{visibleMulti.map(multiRow)}</div>
            ) : null}
          </>
        )}
        {showRooms && (
          <>
            {groupHeader("rooms", "群聊", showRooms ? visibleRooms.length : rooms.length)}
            {!collapsedGroups.rooms || query ? (
              <div className="space-y-0.5">{visibleRooms.map(roomRow)}</div>
            ) : null}
          </>
        )}
        {showArchived && (
          <>
            <button
              onClick={toggleArchived}
              className="mt-2 flex w-full items-center justify-between rounded-lg px-2 py-1 text-[11px] text-gray-500 transition hover:text-gray-300"
            >
              <span>已归档（{shown(archived)}）</span>
              <span>{archivedOpen || query ? "▾" : "▸"}</span>
            </button>
            {(archivedOpen || query) && (
              <div className="space-y-0.5">
                {visible(archived).map((chat) => (
                  <div key={chat.chat_id} className={rowClass(false)}>
                    {bulkSelect.mode && chat.record_id !== undefined && (
                      <input
                        type="checkbox"
                        checked={bulkSelect.selected.get(chat.chat_id) === chat.record_id}
                        onChange={(e) => toggleSelect(chat, e.currentTarget.checked)}
                        onClick={(e) => e.stopPropagation()}
                        disabled={isBusy(chat.chat_id)}
                        aria-label={`选择会话 ${chat.title || chat.chat_id}`}
                        className="ml-2.5 h-3.5 w-3.5 shrink-0 accent-indigo-500 disabled:opacity-40"
                      />
                    )}
                    <div className="flex min-w-0 flex-1 flex-wrap items-center gap-x-1.5 gap-y-0.5 px-2 py-1.5">
                      <ScrollingTitle
                        text={chat.title || chat.chat_id}
                        enabled={titleScroll}
                        active={false}
                        className="min-w-0 grow basis-8 text-xs text-gray-400"
                      />
                      {!!chat.unread_reply_id && <UnreadBadge />}
                    </div>
                    <button
                      onClick={() => onRestore(chat.chat_id, chat.record_id)}
                      title="恢复此会话"
                      className="mr-1 rounded px-1 text-[10px] text-gray-500 transition hover:text-emerald-300"
                    >
                      恢复
                    </button>
                    <button
                      onClick={() => onDeleteChat(chat.chat_id, chat.title || chat.chat_id, chat.record_id)}
                      title="永久删除此会话"
                      className="mr-1 rounded px-1 text-[10px] text-gray-500 transition hover:text-red-400"
                    >
                      删除
                    </button>
                  </div>
                ))}
              </div>
            )}
          </>
        )}
        {!showPinned &&
          !showRecent &&
          !showBots &&
          !showMulti &&
          !showRooms &&
          !showArchived && (
          <div className="px-2 py-2 text-xs text-gray-600">
            {query ? "没有匹配的会话" : "暂无会话"}
          </div>
        )}
          </>
        )}
      </div>
      {(
        <div className="mx-3 mb-2 space-y-1 rounded-xl border border-[#2a2f3a] bg-[#141821] px-3 py-2 text-[11px] text-gray-400">
          <div className="flex items-center justify-between">
            <span className="flex items-center gap-1.5">
              <span
                className={`inline-block h-1.5 w-1.5 rounded-full ${
                  usage && usage.context_length > 0 && usage.request_used / usage.context_length > 0.8
                    ? "bg-red-500"
                    : "bg-indigo-500"
                }`}
              />
              上下文
              {usage && usage.context_length > 0
                ? ` ${Math.round((usage.request_used / usage.context_length) * 100)}%`
                : " —"}
            </span>
            {usage && (
              <span className="tabular-nums">
                {Math.round(usage.request_used / 1000)}K / {Math.round(usage.context_length / 1000)}K
              </span>
            )}
          </div>
          <div className="flex items-center justify-between">
            <span className="flex items-center gap-1.5">
              <span className="inline-block h-1.5 w-1.5 rounded-full bg-emerald-500/80" />
              内存
            </span>
            <span className="tabular-nums">
              {usage && usage.rss_bytes > 0
                ? `${Math.round(usage.rss_bytes / (1024 * 1024))} MiB`
                : " —"}
            </span>
          </div>
        </div>
      )}
      {homePath && (
        <div className="mx-3 mb-2 truncate text-[10px] text-gray-400" title={homePath}>
          {homePath}
        </div>
      )}
    </div>
  );
}
