import { watchPreferences } from "./lib/syncPreferences";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from "react";
import { flushSync } from "react-dom";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { normalizeThinkingText } from "./lib/thinking";
import {
  api,
  isStatusLine,
  isThinkingLine,
  parseToolStatusLine,
  type AgentEvent,
  type AppVersions,
  type ChatHistoryDelta,
  type BotEntry,
  type ChatsBulkChatRef,
  type ChatMeta,
  type ConfigImportOutcome,
  type GroupRoom,
  type HistoryMsg,
  type MultiChatBrief,
  type PermissionRequest,
  type PlanStatus,
  type AskAnswer,
  type AskUserEvent,
  type ProjectMemberChange,
  type ProjectMeta,
  type Status,
  type SyncSessionMark,
  type ToolCallsEvent,
  type UpdateInfo,
  type UsageSnapshot,
} from "./lib/api";
import {
  applyFinished,
  isUnsettled,
  mergeCommitted,
  sameToolBatch,
  settleInterrupted,
  toolBatchLabel,
  viewsFromBegun,
  viewsFromSummary,
  type ToolCallView,
} from "./lib/toolCalls";
import { useAgentExecutionCounts } from "./lib/agentExecutions";
import Wizard from "./components/Wizard";
import Chat, { type Entry, type QueueItem } from "./components/Chat";
import DocViewer, { type DocTarget } from "./components/DocViewer";
import DocumentBrowser from "./components/DocumentBrowser";
import AskUserCard from "./components/AskUserCard";
import {
  applyAskEvent,
  asksForChat,
  chatIdsWithPending,
  dropChatAsks,
  reconcileChatRecordIds,
  settleAskLocal,
  emptyAskState,
  mergeAskSnapshot,
  type AskUserState,
} from "./lib/askUserState";
import {
  nextWorkspaceDirOf,
  parseMembershipVersions,
  workspaceHintOf,
} from "./lib/workspaceHint";
import type { AttachmentInput, SendExpectation } from "./lib/api";
import AgentsPanel from "./components/AgentsPanel";
import AgentExecutionDetail from "./components/AgentExecutionDetail";
import BotsPanel from "./components/BotsPanel";
import ToolsPanel from "./components/ToolsPanel";
import SkillsPanel from "./components/SkillsPanel";
import FilePanel from "./components/FilePanel";
import EvolutionPanel from "./components/EvolutionPanel";
import CronPanel from "./components/CronPanel";
import SyncPanel from "./components/SyncPanel";
import { SyncConfirm, SyncMarkTags } from "./components/SyncBits";
import { SyncChatBar, clearAttachmentChanged, isAttachmentChangedError, markAttachmentChanged, refreshSyncAttachments, useSyncAttachmentLoader } from "./components/SyncAttachments";
import { syncTitle } from "./lib/syncUi";
import { isCurrentCreation, type PendingProjects } from "./lib/projectView";
import {
  isCancelCommand,
  menuIdentityStillValid,
  nextPlaceholderSnapshot,
  resolveRequestRenameWasLocal,
  shouldAutoRetryPlaceholderRename,
} from "./lib/renameLogic";
import ConfigPanel from "./components/ConfigPanel";
import TaskOverviewPanel from "./components/TaskOverviewPanel";
import TaskPanel from "./components/TaskPanel";
import TitleBar from "./components/TitleBar";
import MobileTopBar, { Drawer, DrawerScrim } from "./components/MobileChrome";
import Sidebar from "./components/Sidebar";
import ProjectEditorDialog from "./components/ProjectEditorDialog";
import SettingsOverlay, {
  type SettingsSection,
  type SettingsState,
} from "./components/SettingsOverlay";
import ActivityOverlay, { type ActivityState } from "./components/ActivityOverlay";
import GroupRoomView from "./components/GroupRoomView";
import MultiChatView from "./components/MultiChatView";
import GroupCreateDialog from "./components/GroupCreateDialog";
import ExecutionPage from "./components/ExecutionPage";
import { CompactLayoutProvider } from "./lib/compactLayout";
import { useFocusTrap } from "./lib/focusTrap";
import PhotoEditor from "./components/PhotoEditor";
import CaptureDialog from "./components/CaptureDialog";
import KeepAliveCard from "./components/KeepAliveCard";
import { useIsMobile, isAndroidDevice } from "./lib/useIsMobile";
import { THEME_IDS, applyThemeToDocument, type ThemeId } from "./lib/themeTypes";
import { useEdgeSwipe } from "./lib/useEdgeSwipe";
import { dispatchBackKey, installBackNavigation, useBackClose } from "./lib/backNav";
import {
  AboutIcon,
  AgentsIcon,
  BotsIcon,
  ChatIcon,
  CollapseIcon,
  ConfigIcon,
  CronIcon,
  EvolutionIcon,
  ExpandIcon,
  FolderIcon,
  SkillsIcon,
  SyncIcon,
  TasksIcon,
  ToolsIcon,
} from "./components/icons";

let next_entry_id = 1;

/** 默认（首个）会话 id。 */
const DEFAULT_CHAT = "main";

/** 本地新建会话的 id（「＋」新建与删空后的裸工作会话共用）。 */
const freshChatId = () =>
  `c-${Date.now().toString(36)}${Math.floor(Math.random() * 1e4).toString(36)}`;

/** 首条消息 → 本地乐观标题：首行、按码点截 60 字符（与后端派生标题同源）。 */
function deriveLocalTitle(content: string): string {
  return [...(content.trim().split("\n")[0] ?? "")].slice(0, 60).join("") || "新对话";
}

/** 历史行的落库时间（DTO 为 unix 秒）→ Entry.ts（毫秒）；≤0 = 旧数据缺失，
 *  不填 ts（界面不渲染时间标签）。 */
function historyEntryTs(secs: number): number | undefined {
  return secs > 0 ? secs * 1000 : undefined;
}

/** 历史 DTO → Entry（保留被抑制隐藏条目时与快照/旧页/增量同一映射，codex R8 #51）。 */
function historyMsgToEntry(m: HistoryMsg): Entry {
  return {
    id: next_entry_id++,
    role: m.role,
    content: m.content,
    msgId: m.id,
    ts: historyEntryTs(m.ts),
    ...(m.tool_calls ? { tools: viewsFromSummary(m.tool_calls) } : {}),
    ...(m.model_info ? { modelInfo: m.model_info } : {}),
  };
}

/** user 行对位：直播文案可能带附件展示行（`[附件] name`），库内 user 正文可能
 *  只有文本块（旧记录）；允许「库内正文 + 附件展示行」的直播条目匹配。快照装配与
 *  增量盖章共用同一口径（2026-12-16 dsh r9 P2）。 */
function userEntryMatches(liveContent: string, committedContent: string): boolean {
  if (liveContent.trim() === committedContent.trim()) return true;
  const base = committedContent.trim();
  if (!base) return false;
  const live = liveContent.trimStart();
  if (!live.startsWith(base)) return false;
  return /^\s*\[附件\] /.test(live.slice(base.length));
}

// ---------------------------------------------------------------------------
// 多主题：dark/light 之外的背景风格。base 决定复用哪套文字调色板
// （浅色系加挂 theme-light），聊天/侧边栏背景由 index.css 的 theme-* 层接管。
// ---------------------------------------------------------------------------

const THEMES: Array<{
  id: ThemeId;
  name: string;
  base: "dark" | "light";
  desc: string;
  /** 选择器预览：聊天背景 / 侧边栏背景的代表色。 */
  swatch: [string, string];
}> = [
  { id: "dark", name: "深邃夜色", base: "dark", desc: "默认深色", swatch: ["#0f1219", "#12151d"] },
  { id: "light", name: "简约日间", base: "light", desc: "默认浅色", swatch: ["#f5f6f8", "#ffffff"] },
  { id: "starry", name: "浪漫星空", base: "dark", desc: "卡通星空深蓝紫", swatch: ["#171040", "#0a0e20"] },
  { id: "forest", name: "森林之夜", base: "dark", desc: "幽谷深绿", swatch: ["#0f1f18", "#0b1811"] },
  { id: "sakura", name: "樱花粉", base: "light", desc: "浅粉樱花", swatch: ["#fdf0f4", "#fff7fa"] },
  { id: "cream", name: "奶油暖阳", base: "light", desc: "暖阳奶油", swatch: ["#faf3e6", "#fffaf0"] },
  // 盐青护眼（SiYuan「写味 Savor」主题 Salt 配色的背景色系：主底 #eaf2f2 /
  // 面板 #dde6e5，青灰调、长时间阅读不刺眼）。
  { id: "salt", name: "盐青护眼", base: "light", desc: "青灰盐色（SiYuan Salt）", swatch: ["#eaf2f2", "#dde6e5"] },
];

// 会话文字大小（百分比）：界面偏好，存 localStorage。桌面 Ctrl+滚轮、安卓在会话里
// 双指捏合也能改（手势在 Chat 里处理，夹取与持久化在这里统一做）。
const CHAT_FONT_KEY = "rclaw_chat_font";
const CHAT_FONT_MIN = 50;
const CHAT_FONT_MAX = 220;
const CHAT_FONT_DEFAULT = 100;

function clampChatFont(value: number): number {
  if (!Number.isFinite(value)) return CHAT_FONT_DEFAULT;
  return Math.min(CHAT_FONT_MAX, Math.max(CHAT_FONT_MIN, Math.round(value)));
}

function readStoredChatFont(): number {
  // localStorage 在隐私模式 / 配额满时可能直接抛：字号只是个偏好，读不到用默认值。
  try {
    const raw = localStorage.getItem(CHAT_FONT_KEY);
    return raw === null ? CHAT_FONT_DEFAULT : clampChatFont(Number.parseInt(raw, 10));
  } catch {
    return CHAT_FONT_DEFAULT;
  }
}

/** 长会话名滚动显示：界面偏好，存 localStorage（"0" = 关闭；缺省开启）。 */
const TITLE_SCROLL_KEY = "rclaw_title_scroll";

function readStoredTitleScroll(): boolean {
  try {
    return localStorage.getItem(TITLE_SCROLL_KEY) !== "0";
  } catch {
    return true;
  }
}

/** 会话右键菜单项统一样式。 */
const CHAT_MENU_ITEM =
  "block w-full px-3 py-1.5 text-left text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100";
/** 当前归属项（「移到项目」的 ✓ 行）：禁用态样式。 */
const CHAT_MENU_ITEM_DISABLED =
  "block w-full px-3 py-1.5 text-left text-xs text-gray-500 opacity-70 cursor-default";

/** 「下一个会话」按最近修改优先（平局行主键新者优先），与侧栏的置顶排序无关——
 *  启动定位 / 归档与删除后的自动切换共用，避免旧的置顶会话抢先被打开。 */
const mostRecentChat = (list: ChatMeta[]) =>
  list.reduce<ChatMeta | null>((best, c) => {
    if (
      !best ||
      c.updated_at > best.updated_at ||
      (c.updated_at === best.updated_at && (c.record_id ?? -1) > (best.record_id ?? -1))
    ) {
      return c;
    }
    return best;
  }, null);

// 侧栏 / 右侧面板拖宽的夹取范围（px）。默认值对齐原 w-56 / w-72。
const LEFT_WIDTH_MIN = 160;
const LEFT_WIDTH_MAX = 480;
const RIGHT_WIDTH_MIN = 240;
const RIGHT_WIDTH_MAX = 560;

const clampWidth = (v: number, min: number, max: number) => Math.min(max, Math.max(min, v));

/** 从 localStorage 读宽度偏好（缺失 / 非法 / 越界时回退默认值，与写入侧同一夹取范围）。 */
function readStoredWidth(key: string, fallback: number, min: number, max: number): number {
  const v = Number.parseInt(localStorage.getItem(key) ?? "", 10);
  if (!Number.isFinite(v) || v <= 0) return fallback;
  return clampWidth(v, min, max);
}

/** 面板拖宽手柄：按住左右拖动，实时回调 clientX（App 据此算宽度）。 */
/** ask 终态的「已提示」登记（R4-P2-02）：RPC 与广播两个来源共用，每个
 *  question_id 只提示一次；有界（插入序淘汰，真实窗口由 runtime 墓碑兜底）。 */
const askNoticeSeen = new Set<string>();
const ASK_NOTICE_SEEN_MAX = 256;
function noteAskSettledOnce(questionId: string): boolean {
  if (askNoticeSeen.has(questionId)) return false;
  askNoticeSeen.add(questionId);
  if (askNoticeSeen.size > ASK_NOTICE_SEEN_MAX) {
    for (const id of askNoticeSeen) {
      askNoticeSeen.delete(id);
      if (askNoticeSeen.size <= ASK_NOTICE_SEEN_MAX) break;
    }
  }
  return true;
}

/** ask 终态 → 用户提示条文案（R3-P3-02）：广播（Settled 事件）与 RPC 回包共用
 *  同一口径——只有 timed_out 才说「超时」；取消/中止如实区分，不把「用户停止」
 *  误报成超时（RPC 忽略 terminal 时会覆盖广播先到的正确提示）。 */
function askSettleNotice(terminal: string): string {
  switch (terminal) {
    case "answered":
      return "提问已应答";
    case "timed_out":
      return "提问超时未答，会话已继续";
    case "cancelled":
      return "提问已取消";
    case "aborted":
      return "提问已中止";
    case "expired":
      // 历史回包形态（无 terminal 字段）：按超时口径，与旧文案一致。
      return "这条提问已超时收口";
    default:
      return "这条提问已失效收口";
  }
}

function ResizeHandle({ onDrag }: { onDrag: (clientX: number) => void }) {
  const onMouseDown = (e: ReactMouseEvent) => {
    e.preventDefault();
    const move = (ev: MouseEvent) => onDrag(ev.clientX);
    const up = () => {
      window.removeEventListener("mousemove", move);
      window.removeEventListener("mouseup", up);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
    };
    window.addEventListener("mousemove", move);
    window.addEventListener("mouseup", up);
    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";
  };
  return (
    <div
      onMouseDown={onMouseDown}
      title="拖动调整宽度"
      className="w-1 shrink-0 cursor-col-resize bg-transparent transition hover:bg-indigo-500/40"
    />
  );
}

/** 应用壳：向导模式 / agent 启动中 / 主界面三态。
 *
 * 会话转录与忙碌状态按 chat_id 提升到本层持有——切换页面 / 会话都不会丢失；
 * bus 事件按 chat_id 路由进对应会话的转录。 */
export default function App() {
  // C2 打包入口文档握手（R15 P1-01）：内嵌脚本加载后调用，证明当前主 WebView
  // 成功执行了打包资产。挑战由宿主在页面加载完成后注入，可能晚于 React 挂载；
  // 宿主就绪（page/pipe/GUI）也可能晚于挑战注入，因此：短退避重试 + 每次
  // `c2-entry-ready` 状态事件再试（R17/R18 P1-01）。
  // R19 P0-02：同一时刻只允许一个在途握手和一个重试计时器；成功后不再排计时器，
  // 后端对重复确认幂等且不再广播，事件驱动的一次额外确认不会形成循环。
  useEffect(() => {
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let dispose: (() => void) | undefined;
    let inFlight = false;
    let terminal = false;
    // 在途期间收到状态事件时合并成一次补跑（R20 P1-02）。
    let pendingRetry = false;
    let tries = 0;
    const clearTimer = () => {
      if (timer) {
        clearTimeout(timer);
        timer = undefined;
      }
    };
    const attempt = () => {
      if (cancelled || terminal) return;
      if (inFlight) {
        // 在途期间收到状态事件：合并成一次补跑（R20 P1-02），不能当场丢掉。
        pendingRetry = true;
        return;
      }
      clearTimer();
      inFlight = true;
      void api
        .entryReady()
        .catch((error: unknown) => {
          if (cancelled) return;
          // dev/未开放平台是确定性拒绝：记终止态，后续事件也不再发起。
          if (String(error).includes("unsupported")) {
            terminal = true;
            return;
          }
          tries += 1;
          if (tries > 240) return;
          timer = setTimeout(attempt, 250);
        })
        .finally(() => {
          inFlight = false;
          if (pendingRetry && !cancelled && !terminal) {
            pendingRetry = false;
            attempt();
          }
        });
    };
    void api
      .onC2EntryReady(() => {
        if (cancelled || terminal) return;
        // 宿主状态变化（导航完成/入口再次就绪）：重置退避并立即再握一次。
        tries = 0;
        clearTimer();
        attempt();
      })
      .then((unlisten) => {
        if (cancelled) {
          unlisten();
          return;
        }
        dispose = unlisten;
        attempt();
      })
      .catch(() => attempt());
    return () => {
      cancelled = true;
      clearTimer();
      dispose?.();
    };
  }, []);
  const [status, setStatus] = useState<Status | null>(null);
  const [agentState, setAgentState] = useState<"idle" | "starting" | "ready" | "error">("idle");
  const [agentError, setAgentError] = useState<string | null>(null);
  // 前景覆盖层（设置 / 活动 / 群聊房间）；null = 只看聊天。
  const [settings, setSettings] = useState<SettingsState | null>(null);
  const [activity, setActivity] = useState<ActivityState | null>(null);
  const [roomId, setRoomId] = useState<string | null>(null);
  // 内置文档浏览器（顶部一级入口）：全屏覆盖层，阅读器打开时保留在下方不卸载。
  const [docBrowserOpen, setDocBrowserOpen] = useState(false);
  // 多模型对比（全屏覆盖层）。
  const [multiOpen, setMultiOpen] = useState(false);
  const multiOpenRef = useRef(false);
  useEffect(() => {
    multiOpenRef.current = multiOpen;
  }, [multiOpen]);
  // 内置文档阅读器（md/xlsx）：App 级常驻，可同时保留多篇。数组顺序 = 打开先后
  // （末位在最上）；同屏只有最上层一篇可见，其余收起在后台不卸载（内容、缩放、
  // 滚动都在），再点同一文档卡片即切回。打开另一篇时旧篇经 forceMinimize 走
  // minimizeNow 快照滚动后自动收起；按返回键/Esc 收起当前篇。
  const [docReaders, setDocReaders] = useState<Array<{
    target: DocTarget;
    minimized: boolean;
    /** 本篇阅读器的编辑状态（DocViewer 上报）：任务窗接管/自动收起/移除的
     *  脏稿保护判据（codex R1 P1-10）。 */
    hasUnsaved: boolean;
  }>>([]);
  /** 阅读器实例身份：路径 + 会话 + 附件对象 + 存储来源 + 文档代数/来源消息
   *  （同一文档不同来源、同路径不同代次、同路径不同消息引用都算不同实例）。
   *  JSON 数组序列化避免分隔符歧义，与 Android doc_key 的身份口径一致。
   *  P1-05（codex R2）：storageOnly 入身份——双根下同会话「项目文档」与「同路径
   *  存储回执」必须各自实例，否则 upsert 复用旧实例会展示/保存另一棵树的文件。
   *  codex R8 #16：docIdHint/msgId 入身份——聊天卡解析出的文档代次 A/B 与重复
   *  引用（同路径不同消息）不得复用同一最小化实例，脏稿实例保持独立。 */
  const readerId = useCallback(
    (target: DocTarget) =>
      JSON.stringify([
        target.docId ?? "",
        target.docIdHint ?? "",
        target.msgId ?? 0,
        target.path,
        target.chatId ?? "",
        target.blob ?? "",
        target.storageOnly === true,
      ]),
    [],
  );
  /** 阅读器有全屏可见篇（非最小化）。 */
  const docReaderVisible = docReaders.some((r) => !r.minimized);
  /** 文档阅读器的保存句柄（按阅读器实例 id 注册；路径卡/浏览器卡共用）。 */
  const docSaveHandlersRef = useRef(new Map<string, () => Promise<boolean>>());
  /** 路径阅读器成功展示后后端解析出的真实绑定（授权根 + 完整路径），用于
   *  文档浏览器「先保存再操作」时与文档 ID/完整路径精确对位。 */
  const docReaderResolvedRef = useRef(
    new Map<string, { workspace: string | null; resolvedPath: string | null }>(),
  );
  const registerDocSave = useCallback(
    (readerKey: string, save: (() => Promise<boolean>) | null) => {
      if (save) docSaveHandlersRef.current.set(readerKey, save);
      else docSaveHandlersRef.current.delete(readerKey);
    },
    [],
  );
  const docPathCaseInsensitive =
    typeof navigator !== "undefined" && /Windows/i.test(navigator.userAgent);
  const normalizeDocPath = useCallback((value: string) => {
    // 反斜杠只在 Windows 是分隔符；Unix 上它是合法文件名字符，不能折叠成 `/`，
    // 否则 `reports/a\\b.md` 会与 `reports/a/b.md` 误匹配成同一份脏稿文档。
    let normalized = docPathCaseInsensitive ? value.replace(/\\/g, "/") : value;
    normalized = normalized.replace(/\/+/g, "/").replace(/^\.\//, "").replace(/\/+$/, "");
    return docPathCaseInsensitive ? normalized.toLowerCase() : normalized;
  }, [docPathCaseInsensitive]);
  const readerMatchesDoc = useCallback(
    (
      reader: (typeof docReaders)[number],
      docId: string,
      rootKey: string,
      relPath: string,
    ) => {
      // 有文档 ID 的实例只按 ID 精确绑定；不能用同名/同 basename 猜。
      if (docId && reader.target.docId) return reader.target.docId === docId;
      if (reader.target.docId) return false;
      const target = reader.target;
      const docFull = normalizeDocPath(
        `${rootKey.replace(/[\/]+$/, "")}/${relPath.replace(/^\/+/, "")}`,
      );
      // 路径阅读器按「解析后的完整路径」或「同一绑定根 + 相对路径」精确匹配，
      // 不比较文件名；不同项目同名文件不会误命中，也不会把干净实例当脏稿保存。
      const resolved = docReaderResolvedRef.current.get(readerId(reader.target));
      const resolvedIsAbsolute = (value: string) => {
        const raw = docPathCaseInsensitive ? value.replace(/\\/g, "/") : value;
        return raw.startsWith("/") || /^[A-Za-z]:\//.test(raw);
      };
      if (resolved?.resolvedPath) {
        if (resolvedIsAbsolute(resolved.resolvedPath)) {
          return normalizeDocPath(resolved.resolvedPath) === docFull;
        }
        if (
          resolved.workspace &&
          normalizeDocPath(resolved.workspace) === normalizeDocPath(rootKey)
        ) {
          return normalizeDocPath(resolved.resolvedPath) === normalizeDocPath(relPath);
        }
        return false;
      }
      if (resolved?.workspace && normalizeDocPath(resolved.workspace) === normalizeDocPath(rootKey)) {
        return normalizeDocPath(target.path) === normalizeDocPath(relPath);
      }
      if (target.boundResolvedPath) {
        if (resolvedIsAbsolute(target.boundResolvedPath)) {
          return normalizeDocPath(target.boundResolvedPath) === docFull;
        }
        if (
          target.boundWorkspace &&
          normalizeDocPath(target.boundWorkspace) === normalizeDocPath(rootKey)
        ) {
          return normalizeDocPath(target.boundResolvedPath) === normalizeDocPath(relPath);
        }
        return false;
      }
      if (target.boundWorkspace) {
        if (normalizeDocPath(target.boundWorkspace) !== normalizeDocPath(rootKey)) {
          return false;
        }
        return normalizeDocPath(target.path) === normalizeDocPath(relPath);
      }
      const rawPath = normalizeDocPath(target.path);
      if (rawPath.startsWith("/") || /^[a-z]:\//i.test(rawPath)) {
        return rawPath === docFull;
      }
      return false;
    },
    [docReaders, normalizeDocPath, readerId],
  );
  const hasUnsavedDoc = useCallback(
    (docId: string, rootKey: string, relPath: string) =>
      docReaders.some(
        (reader) =>
          reader.hasUnsaved && readerMatchesDoc(reader, docId, rootKey, relPath),
      ),
    [docReaders, readerMatchesDoc],
  );
  const saveUnsavedDoc = useCallback(
    async (docId: string, rootKey: string, relPath: string) => {
      const matches = docReaders.filter(
        (candidate) =>
          candidate.hasUnsaved &&
          readerMatchesDoc(candidate, docId, rootKey, relPath),
      );
      if (matches.length === 0) return false;
      let allSaved = true;
      for (const reader of matches) {
        const save = docSaveHandlersRef.current.get(readerId(reader.target));
        if (!save) {
          allSaved = false;
          continue;
        }
        try {
          if (!(await save())) allSaved = false;
        } catch {
          allSaved = false;
        }
      }
      return allSaved;
    },
    [docReaders, readerMatchesDoc, readerId],
  );
  const updateDocFavorite = useCallback((docId: string, favorite: boolean) => {
    setDocReaders((prev) =>
      prev.map((entry) =>
        entry.target.docId === docId
          ? { ...entry, target: { ...entry.target, favoriteHint: favorite } }
          : entry,
      ),
    );
  }, []);
  const handleDocDeleted = useCallback((docId: string) => {
    setDocReaders((prev) => {
      const removed = prev.filter((entry) => entry.target.docId === docId);
      for (const entry of removed) {
        const key = readerId(entry.target);
        docSaveHandlersRef.current.delete(key);
        docReaderResolvedRef.current.delete(key);
      }
      return prev.filter((entry) => entry.target.docId !== docId);
    });
  }, [readerId]);
  const viewedOpenIdsRef = useRef<Set<string>>(new Set());
  const docViewSeqRef = useRef(0);
  const handleDocShown = useCallback(
    (
      target: DocTarget,
      info: {
        workspace: string | null;
        resolvedPath: string | null;
        openedAt?: number;
        fileIdentity?: string | null;
      },
    ) => {
      // 每次有意的展示/重新激活都使用新的激活 id 与激活时刻（最小化恢复不得复用
      // 已经消费过的 open_id；时间戳取打开动作开始而非哈希/读取完成时刻）。
      const infoOpenedAt = info.openedAt ?? Date.now();
      const preferred = target.docId ? target.openId : undefined;
      const freshPreferred =
        !!preferred && !viewedOpenIdsRef.current.has(preferred);
      const openId = freshPreferred
        ? (preferred as string)
        : `view-ui-${Date.now().toString(36)}-${++docViewSeqRef.current}`;
      const openedAt = freshPreferred
        ? target.openedAt ?? infoOpenedAt
        : infoOpenedAt;
      if (target.docId) {
        viewedOpenIdsRef.current.add(openId);
        void api.documentViewed(target.docId, openId, openedAt).catch(() => {});
      } else {
        if (info.workspace || info.resolvedPath) {
          docReaderResolvedRef.current.set(readerId(target), {
            workspace: info.workspace ?? target.boundWorkspace ?? null,
            resolvedPath: info.resolvedPath ?? target.boundResolvedPath ?? null,
          });
        }
        void api
          .documentViewedPath(
            info.workspace ?? target.boundWorkspace ?? null,
            info.resolvedPath ?? target.boundResolvedPath ?? null,
            target.path,
            target.chatId ?? null,
            target.blob ?? null,
            openedAt,
            {
              // codex R9 #50：回调携带打开时已捕获的文档身份——document_id
              // （浏览器 docId / 聊天卡解析出的代数提示）与 docKey（sync_ref 的
              // blob 对象键）。后端任一标识与当前记录不匹配即拒绝记账：A 被替换
              // 重扫后，B 不得继承 A 的查看事件。messageId 原样带上（后端做来源
              // 消息区分）。
              messageId: target.msgId ?? null,
              documentId: target.docId ?? target.docIdHint ?? null,
              docKey: target.blob ?? null,
              // codex R10 #59：携带阅读器读取/渲染时得到的文件对象身份（普通工作区
              // 文件有值；blob/docId/任务窗路径无则为 null，不伪造），后端用它把
              // 查看记账绑定到实际展示的那一代对象，迟到回调不能记到替换文件上。
              fileIdentity: info.fileIdentity ?? null,
              // documentId 实际取值是索引记录 id（string）。api.ts 当前把该字段
              // 标成 number（与后端 document_viewed_path 的 Option<String> 不符，
              // number 会让后端过滤静默失效）——跨文件修正由主控落实；这里用
              // 双重断言保证两种类型标注下都能编译，运行时传的都是字符串。
            } as unknown as Parameters<typeof api.documentViewedPath>[6],
          )
          .catch(() => {});
      }
    },
    [readerId],
  );
  /** 其它全屏覆盖层（设置/活动/群聊/对比）是否打开：打开时阅读器自动收到后台。 */
  const otherOverlayOpen =
    settings !== null || activity !== null || roomId !== null || multiOpen;
  /** 供空依赖 effect（桌面快捷键）读取的最新可见性。 */
  const docsVisible = docReaderVisible || docBrowserOpen;
  const docsVisibleRef = useRef(false);
  docsVisibleRef.current = docsVisible;
  /** 打开阅读器时的触发元素（关闭时归还焦点）。 */
  const docTriggerRef = useRef<HTMLElement | null>(null);
  const restoreDocFocusOnCloseRef = useRef(false);
  /** Android 任务窗打开请求在途标记：串行化 doc_task_open（Rust 侧另有锁），
   *  避免快速连点两张文档卡并发写入载荷/meta。 */
  const docTaskOpeningRef = useRef(false);
  /** 追加/置顶一篇应用内阅读器（桌面主路径与 Android 任务窗失败回退共用）：
   *  同 id 已存在则置顶并取消收起（保留原实例状态），不存在则追加到最上。 */
  const upsertDocReader = useCallback(
    (target: DocTarget) => {
      setDocReaders((prev) => {
        const id = readerId(target);
        const idx = prev.findIndex((r) => readerId(r.target) === id);
        if (idx < 0) return [...prev, { target, minimized: false, hasUnsaved: false }];
        const entry = prev[idx];
        // v2.8.83（codex R2 P1-03）：脏稿实例保留旧目标与旧绑定（草稿属于旧绑定）；
        // 干净实例接收新目标 / 新绑定（如任务窗宿主失败带回的已定位绑定）——目标
        // 换新后 DocViewer 的读依赖变化会触发重读；目标完全一致时保留原引用。
        const sameTarget =
          (entry.target.docId ?? "") === (target.docId ?? "") &&
          (entry.target.docIdHint ?? "") === (target.docIdHint ?? "") &&
          (entry.target.msgId ?? 0) === (target.msgId ?? 0) &&
          entry.target.path === target.path &&
          entry.target.display === target.display &&
          (entry.target.chatId ?? null) === (target.chatId ?? null) &&
          (entry.target.blob ?? null) === (target.blob ?? null) &&
          entry.target.storageOnly === target.storageOnly &&
          (entry.target.boundWorkspace ?? null) === (target.boundWorkspace ?? null) &&
          (entry.target.boundResolvedPath ?? null) === (target.boundResolvedPath ?? null) &&
          (entry.target.favoriteHint ?? false) === (target.favoriteHint ?? false) &&
          (entry.target.openId ?? "") === (target.openId ?? "") &&
          (entry.target.openedAt ?? 0) === (target.openedAt ?? 0);
        const nextTarget = entry.hasUnsaved || sameTarget ? entry.target : target;
        if (!entry.minimized && idx === prev.length - 1 && nextTarget === entry.target) {
          return prev;
        }
        const rest = prev.filter((_, i) => i !== idx);
        return [
          ...rest,
          { target: nextTarget, minimized: false, hasUnsaved: entry.hasUnsaved },
        ];
      });
    },
    [readerId],
  );
  /** 打开文档：Android 优先在独立任务窗（DocTaskActivity）打开——系统最近任务里
   *  每篇文档单独一张卡，能与 RClaw 像多个 app 一样来回切换；任务窗拉不起来时
   *  回退应用内阅读器。桌面走应用内阅读器：同一篇再点切回（置顶并取消收起），
   *  新篇追加到最上（旧可见篇由渲染层 forceMinimize 快照后收起）。 */
  /** openDocReader 的实际实现（P2-05 守卫拆分出的内层）：原同步逻辑原样搬入，
   *  trigger 由外层守卫（可能异步）传入。打开前先按「会话 + 消息 + 路径/blob」
   *  解析聊天卡的当前文档代数（codex R7 #11）：解析命中就把 doc_id 作为
   *  docIdHint / doc_task_open 的 docId 传入——删除重建后的新卡绑定新代打开，
   *  不再撞历史路径墓碑；解析失败（不存在/歧义）按原路径语义继续。 */
  const openDocReaderImpl = useCallback(
    async (target: DocTarget, trigger: HTMLElement | null) => {
      let effective = target;
      if (!effective.docId) {
        try {
          const resolved = await api.mediaDocResolveCard(
            effective.path,
            effective.chatId ?? null,
            effective.blob ?? null,
            effective.msgId ?? null,
            effective.storageOnly,
          );
          if (resolved) {
            effective = { ...effective, docIdHint: resolved };
          }
        } catch {
          // 解析失败不拦打开：按原路径语义继续（墓碑核对兜底）。
        }
      }
      // 文档浏览器打开的文档带 docId（精确根+版本绑定），走应用内阅读器
      // （document_read/document_save），不走按路径解析的独立任务窗。
      if (isAndroidDevice() && !effective.docId) {
        if (docTaskOpeningRef.current) return;
        // 脏稿优先恢复（codex R3 P1-3）：本篇已有应用内实例且有未保存修改
        // （或确认框开着）时，不再另起任务窗——直接切回实例保留草稿，否则
        // 草稿会一直藏在最小化实例里取不回。
        const id = readerId(effective);
        const dirtyInstance = docReaders.find(
          (r) => readerId(r.target) === id && r.hasUnsaved,
        );
        if (dirtyInstance) {
          setDocReaders((prev) =>
            prev.map((r) =>
              readerId(r.target) === id ? { ...r, minimized: false } : r,
            ),
          );
          return;
        }
        docTaskOpeningRef.current = true;
        let storedTheme = "dark";
        try {
          storedTheme = localStorage.getItem("rclaw_theme") ?? "dark";
        } catch {
          // 读不到主题偏好用默认深色。
        }
        // 包进 Promise.resolve().then 统一成异步链：即使 invoke 同步抛错也会走
        // catch 回退，且链尾一定复位在途标记（不会永久锁死后续打开）。
        void Promise.resolve()
          .then(() =>
            api.docTaskOpen(
              effective.path,
              effective.display,
              effective.chatId,
              effective.blob ?? null,
              storedTheme,
              effective.storageOnly,
              // 代数提示传给 doc_task_open 的 doc_id：带代数时后端按该代核对
              // （codex R7 #11/#12），历史墓碑不再拦住重建后的新卡。
              effective.docIdHint,
              // codex R10 #58：点击的消息行 id 原样传给 doc_task_open，后端据此
              // 校验并写入查看记账 meta，不再由后端从会话第一条 origin 反推。
              effective.msgId ?? target.msgId ?? null,
            ),
          )
          .then((r) => {
            if (r.launched) {
              if (r.verified && target.blob) {
                clearAttachmentChanged({ path: target.path, blob: target.blob });
              }
              // 任务窗查看记录由后端在宿主接受启动/重激活后写入（不再在
              // 启动回执当下按路径抢先记一次，避免载荷加载失败/同名误记）。
              // 独立任务窗已接管本篇展示：无脏稿的实例直接移除；有脏稿（编辑
              // 未保存）的实例转最小化保留草稿——任务窗显示的载荷可能是旧版，
              // 直接丢弃会丢稿（codex R1 P1-10）。
              const id = readerId(effective);
              setDocReaders((prev) =>
                prev.map((r) =>
                  readerId(r.target) === id ? { ...r, minimized: true } : r,
                ),
              );
              return;
            }
            const message = r.message ?? "打开文档失败";
            // 内容对不上：与阅读器同口径——消息卡换成附件卡（带重新下载）。
            if (effective.blob && isAttachmentChangedError(message)) {
              markAttachmentChanged({ path: effective.path, blob: effective.blob });
              refreshSyncAttachments();
              setErrorToast(`打开文档失败: ${message}`);
              return;
            }
            // v2.8.83（codex R1 P2-04）：定位类失败（缺文件 / 歧义 / 守卫拒绝 /
            // 根失效）直接提示，不自动回退阅读器重新搜索一遍（目录变化时二次
            // 扫描可能开到另一份文件）；用户可再点卡片重试。
            if (!r.fallback) {
              setErrorToast(`打开文档失败: ${message}`);
              return;
            }
            // 宿主 / 桥接失败：回退应用内阅读器；已有定位结果时沿用绑定——保留
            // 原卡片路径（readerId / 脏稿恢复仍按原卡身份），绑定作为独立字段
            // 透传给首读 / 重试 / 复核（codex R2 P1-02 / P1-03）。
            docTriggerRef.current = trigger;
            upsertDocReader({
              ...effective,
              boundWorkspace: r.workspace ?? null,
              boundResolvedPath: r.resolvedPath ?? null,
            });
          })
          .catch((e) => {
            // invoke 自身失败（桥异常，拿不到结构化结果）：保留旧回退语义。
            // 内容对不上：与阅读器同口径——消息卡换成附件卡（带重新下载）。
            if (effective.blob && isAttachmentChangedError(e)) {
              markAttachmentChanged({ path: effective.path, blob: effective.blob });
              refreshSyncAttachments();
              setErrorToast(`打开文档失败: ${String(e)}`);
              return;
            }
            docTriggerRef.current = trigger;
            upsertDocReader(effective);
          })
          .then(
            () => {
              docTaskOpeningRef.current = false;
            },
            () => {
              docTaskOpeningRef.current = false;
            },
          );
        return;
      }
      docTriggerRef.current = trigger;
      upsertDocReader(effective);
    },
    [readerId, upsertDocReader, docReaders],
  );

  /** 同键外部建行没有本代首发凭据，不能继承占位的工作目录。 */
  const pendingForWorkspace = useCallback((chatId: string) => {
    const entry = pendingProjectRef.current.get(chatId);
    if (!entry || entry.epoch !== (chatEpochLiveRef.current.get(chatId) ?? 0)) return undefined;
    const record = chatsRef.current.find((c) => c.chat_id === chatId)?.record_id;
    return record === undefined || record === receiptRowIds.current.get(chatId) ? entry : undefined;
  }, []);

  const workspaceHintFor = useCallback(
    (
      chatId: string,
    ): { dir: string; projectId: number; version: number } | undefined => {
      const entry = pendingForWorkspace(chatId);
      if (!entry) return undefined;
      // R4-P1-01 + R7-P2-01：与面板同一纯函数判定（挂起、目标失效、纯分组 →
      // 不携带；version 是条目登记时冻结值，非发送时刻 live 缓存）。仅自动
      // 提交本意图在途（inflight）不禁——hint 与该提交同向，正是「首轮结束→
      // 归属写库」空窗需要继续携带的场景（r1 P1-08）。
      const target = projectsRef.current.find((p) => p.id === entry.projectId);
      return workspaceHintOf(entry, !!target && target.deleted_at === null);
    },
    [pendingForWorkspace],
  );

  /** P2-04（codex R3）：菜单动作/直接打开的归属窗口守卫谓词（Chat 与
   *  MediaPreviews 消费）。 */
  /** P2-02/P2-03（codex R6）：带目录归属提交失败的结论是否仍适用——按当前行
   *  身份匹配 + 目标项目仍活跃（软删/换目标后 turn 已回落存储，旧失败结论不再
   *  拦截）。归属重新确认（成功覆盖）、手动移动、换代时既有清理点删除条目。 */
  const dirCommitFailedFor = useCallback(
    (chatId: string): boolean => {
      const settled = settledCommits.current.get(chatId);
      if (!settled || settled.ok || !settled.hasDir) return false;
      const currentRecordId = chatsRef.current
        .find((c) => c.chat_id === chatId)
        ?.record_id;
      if (settled.recordId !== currentRecordId) return false;
      const target = projectsRef.current.find((p) => p.id === settled.projectId);
      return !!target && target.deleted_at === null;
    },
    [],
  );
  /** P2-02（codex R6）：归属窗口或带目录归属失败统一谓词——文档卡打开、菜单
   *  动作、直接打开共用，防止「守卫拦了文档卡、菜单仍开存储旧同名文件」。 */
  const workspacePendingFor = useCallback(
    (chatId: string) =>
      workspaceHintFor(chatId) !== undefined || dirCommitFailedFor(chatId),
    [workspaceHintFor, dirCommitFailedFor],
  );


  const openDocReader = useCallback(
    (target: DocTarget) => {
      // 触发元素在点击当下同步记录（Android 分支异步回退时也不丢原焦点）。
      const active = document.activeElement;
      const trigger =
        active instanceof HTMLElement && active !== document.body ? active : null;
      // P2-05（codex R2）：首轮归属提交窗口守卫——带目录的 pending 会话，turn
      // 已把报告写进项目目录，但归属还没落库，双根查询只看存储会开到旧文件
      // （根绑定还会把这份错误选择钉死在编辑期）。普通工作区卡在此等待在途提交
      // 落库；无在途提交（失败/未开始）提示稍后重试。blob 与明确存储来源的卡
      // 恒锚存储根，不受窗口影响，直接放行。
      const chatKey = target.chatId ?? "";
      if (!target.blob && !target.storageOnly) {
        // P2-03（codex R3）：有效性判定与发送侧同口径（workspaceHintOf 纯函数：
        // 挂起/目标软删失效/纯分组 → undefined，turn 已回落存储，无窗口直接放行）。
        const hint = workspaceHintFor(chatKey);
        if (!hint) {
          // P2-04（codex R4/R5）+ P2-03（codex R6）：pending 三次失败被删除后
          // hint 归零，但 settledCommits 保留了「带目录归属提交失败」的结论——
          // 按共享判定（行身份 + 目标项目仍活跃）拒绝；软删/换目标后回落放行。
          if (dirCommitFailedFor(chatKey)) {
            setErrorToast("项目归属确认失败，请稍后重试打开该文档");
            return;
          }
        }
        if (hint) {
          const job = pendingCommitJobs.current.get(chatKey);
          if (!job) {
            setErrorToast("项目归属正在确认，请稍后重试打开该文档");
            return;
          }
          // 在途提交：等它结算。
          // P2-02（codex R3）：以结算结果为准——提交三次失败会**删除条目**，
          // 「条目消失」不等于成功；只有 job.ok === true（归属已落库，双根查询
          // 能看到项目目录）才放行。
          void job.job
            .catch(() => {})
            .then(() => {
              if (job.ok !== true) {
                setErrorToast("项目归属正在确认，请稍后重试打开该文档");
                return;
              }
              void openDocReaderImpl(target, trigger);
            });
          return;
        }
      }
      void openDocReaderImpl(target, trigger);
    },
    [openDocReaderImpl, workspaceHintFor, dirCommitFailedFor],
  );
  /** openDocReader 的实际实现（P2-05 守卫拆分出的内层）：原同步逻辑原样搬入，
   *  trigger 由外层守卫（可能异步）传入。 */
  /** 收起指定篇（保留在后台；再点同一文档卡片即可切回原阅读位置）。 */
  const minimizeDocReader = useCallback((id: string) => {
    setDocReaders((prev) =>
      prev.map((r) =>
        readerId(r.target) === id && !r.minimized ? { ...r, minimized: true } : r,
      ),
    );
  }, [readerId]);
  /** 彻底关闭指定篇（放弃保留的阅读状态）。 */
  const closeDocReader = useCallback(
    (id: string) => {
      restoreDocFocusOnCloseRef.current = true;
      setDocReaders((prev) => prev.filter((r) => readerId(r.target) !== id));
    },
    [readerId],
  );
  /** 对比视图打开前选定的目标会话（MultiChatView 挂载时选中，不回落旧会话）。 */
  const [multiTarget, setMultiTarget] = useState<string | null>(null);
  const multiTargetRef = useRef<string | null>(null);
  useEffect(() => {
    multiTargetRef.current = multiTarget;
  }, [multiTarget]);
  /** 导航序号（codex r1 P1-3）：每次「打开指定会话」+1——同一目标重点击/
   *  被拒后重点击也要重新触发页内切换（桌面侧栏在视图打开时仍可点）。
   *  ref 是权威值（新建回执的导航判定用），state 只是页面的响应式入参。 */
  const [multiNav, setMultiNav] = useState(0);
  const multiNavRef = useRef(0);
  const bumpMultiNav = useCallback(() => {
    multiNavRef.current += 1;
    setMultiNav(multiNavRef.current);
  }, []);
  /** 对比视图**实际选中**的会话（页内可切走，multiTarget 只是打开时的目标；
   *  侧栏删除据此判断是否关视图——codex r1 P1-4）。视图关闭即清空。 */
  const multiActiveRef = useRef<string | null>(null);
  useEffect(() => {
    if (!multiOpen) {
      multiActiveRef.current = null;
      // 关页也是一次导航（codex r3 P2 App:389）：在途新建回执不得再把视图拉开。
      multiCreatePendingRef.current = null;
    }
  }, [multiOpen]);
  /** 视图注册的外部删除通知器（codex r2 P2 App:412）：视图未挂载时为 no-op。 */
  const notifyMultiDeletedRef = useRef<(id: string) => void>(() => undefined);
  /** 视图注册的异步离开调用器（codex r9 P1）：侧栏显式导航等它把取消交给
   *  后端并接纳后再关页。未注册时为恒 true 的 no-op。 */
  const leaveInvokerRef = useRef<(() => Promise<boolean>) | null>(null);
  /** 对比页活动快照（视图经 onBusyChanged 上报）：busy=发送/总结/轮次运行/
   *  预览签票任一在途；gen=「空闲→忙碌」上升沿计数（codex r3 P1）——异步
   *  回执（Bot revive/仅本机）的许可绑定到它：旧轮结束又开新轮时 gen 前进，
   *  旧许可自然过期，不会取消新轮。卸载上报 busy=false（gen 保留）。 */
  const multiActivityRef = useRef({ busy: false, gen: 0 });
  /** 前景导航代次（codex r2 P2）：所有**显式**前景入口（侧栏会话/Bot 行、
   *  新建对话、群聊、对比会话/新建对比）各 +1。异步回执（Bot revive、
   *  仅本机落库）据此判断「发起后用户是否已有更新的导航意图」——有则放弃
   *  回执，不覆盖、不清令牌。keepForeground 后台刷新不推进。 */
  const fgEpochRef = useRef(0);
  /** 群聊 ⋯ 菜单「重命名」请求（问题 1）：nonce 变化触发 Sidebar 进入该行编辑。 */
  const roomRenameNonceRef = useRef(0);
  const [roomRenameRequest, setRoomRenameRequest] = useState<{
    id: string;
    name: string;
    nonce: number;
  } | null>(null);
  /** 在途新建回执的导航令牌（codex r3 P2 App:389）：普通会话导航/对比页关闭
   *  都会使它失效——迟到的新建回执不得盖住用户已改选的会话或重新拉开视图。 */
  const multiCreatePendingRef = useRef<number | null>(null);
  /** 视图注册的「在当前视图内新建」调用器（codex r4 P2 App:401）：视图打开
   *  时桌面侧栏的对比按钮走视图自己的新建流程（自带离开守卫）。 */
  const invokeMultiCreateRef = useRef<() => void>(() => undefined);
  /** Bot revive 在途闸门（codex r6 P2 App:4566）：在途对比新建回执等它结算
   *  再判定——revive 成功会撤销令牌，失败则回执按原判据继续。 */
  const reviveGateRef = useRef<Promise<void> | null>(null);
  /** 侧栏的对比会话摘要（multi_chat_list_brief；onSessionChanged 等时机刷新）。 */
  const [multiChats, setMultiChats] = useState<MultiChatBrief[]>([]);
  const multiBriefSeqRef = useRef(0);
  /** 防重复点击：创建中再次点击「多模型对比」不再连发 multi_chat_create。 */
  const multiCreatingRef = useRef(false);
  const loadMultiChats = useCallback(async () => {
    const seq = ++multiBriefSeqRef.current;
    try {
      const briefs = await api.multiChatListBrief();
      // 旧请求的回执不覆盖新请求（请求序号防旧列表覆盖）。
      if (seq === multiBriefSeqRef.current) setMultiChats(briefs);
    } catch {
      // 摘要失败不阻塞主流程：侧栏分组留空，用户仍可从对比页顶部「会话」操作。
    }
  }, []);
  /** 侧栏「多模型对比」顶部按钮：先建新会话成功再开视图——失败 toast、
   *  **不回落打开旧会话**（防重复点击把旧会话当新会话复用）。 */
  const openNewMultiChat = useCallback(async () => {
    if (multiCreatingRef.current) return;
    // 显式前景导航（codex r2 P2）：推进代次，让在途的 Bot revive/仅本机
    // 回执放弃覆盖。放在创建单飞检查**之后**（codex r3 P2）：连点被拦下的
    // 第二次点击不能推进代次，否则第一次已获许可的回执会被自己弄成过期。
    fgEpochRef.current += 1;
    // 视图已打开（桌面侧栏可见）：走**当前视图**自己的新建流程（自带离开
    // 守卫，确认后创建并切换）——App 不凭空创建空会话（codex r4 P2 App:401）。
    if (multiOpenRef.current) {
      invokeMultiCreateRef.current();
      return;
    }
    multiCreatingRef.current = true;
    // 点击时登记导航令牌（codex r2 P2 App:374 / r3 P2 App:389）：期间用户
    // 若打开其它对比会话、切换普通会话或关闭对比页，迟到的新建回执只刷新
    // 侧栏摘要，不再抢走视图/重新拉开视图。
    const seqAtStart = multiNavRef.current;
    multiCreatePendingRef.current = seqAtStart;
    try {
      const created = await api.multiChatCreate();
      // Bot revive 在途：等它结算再判定（codex r6 P2 App:4566 / r3 P2）：
      // 等待结束后可能已有新闸门（连续打开两个缺行 Bot）——循环等到没有
      // 闸门为止，避免跳过仍应等待的复活。
      while (reviveGateRef.current) {
        await reviveGateRef.current;
      }
      const pendingValid =
        multiCreatePendingRef.current === seqAtStart &&
        multiNavRef.current === seqAtStart &&
        !multiOpenRef.current;
      multiCreatePendingRef.current = null;
      if (!pendingValid) {
        void loadMultiChats();
        return;
      }
      setDrawerOpen(false);
      // 同 openMultiChatSession：群聊视图与对比页不叠加（codex r8）。
      setRoomId(null);
      setMultiTarget(created.id);
      bumpMultiNav();
      setMultiOpen(true);
      void loadMultiChats();
    } catch (error) {
      multiCreatePendingRef.current = null;
      setErrorToast(String(error));
    } finally {
      multiCreatingRef.current = false;
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [bumpMultiNav, loadMultiChats]);
  const openMultiChatSession = useCallback(
    (id: string) => {
      // 显式前景导航：推进代次（同 openNewMultiChat）。
      fgEpochRef.current += 1;
      // 群聊视图与对比页同为 z-40 全屏层（codex r8）：同时挂载会叠层，
      // 抽屉遮罩也挡不住底层。对比页打开即关闭群聊视图。
      setRoomId(null);
      setDrawerOpen(false);
      setMultiTarget(id);
      bumpMultiNav();
      setMultiOpen(true);
    },
    [bumpMultiNav],
  );
  const deleteMultiChat = useCallback(
    async (id: string, title: string) => {
      if (
        !window.confirm(
          `删除对比会话「${title}」？所有参与者的线程与总结将一并删除。`,
        )
      ) {
        return;
      }
      try {
        await api.multiChatDelete(id);
        // 关视图的判据是**实际选中**的会话（codex r1 P1-4）：multiTarget 只是
        // 打开时的目标，页内可切走——删旧目标不得打断当前视图与在途轮次。
        // 用函数式更新读取**待提交**的目标（codex r3 P2 App:427）：本批更新
        // 里可能已排入新目标 B，effect 镜像仍是旧值——镜像判据会把 B 覆盖成
        // null，使新视图回退到自动选会话。
        setMultiTarget((current) => (current === id ? null : current));
        if (multiOpenRef.current && multiActiveRef.current === id) {
          setMultiOpen(false);
        }
        // 非当前会话的删除也交给视图的墓碑/列表清理（codex r2 P2 App:412）：
        // 页内「会话」面板不再保留已删行，迟到初始列表也不会把它带回来。
        notifyMultiDeletedRef.current(id);
        void loadMultiChats();
      } catch (error) {
        setErrorToast(String(error));
      }
      // eslint-disable-next-line react-hooks/exhaustive-deps
    },
    [loadMultiChats],
  );
  /** 对比页离开许可（codex r1 P1-2/P2-1）：只做 busy 确认、**不关页**——
   *  「仅本机」标记落库、分享/转发消费等要先拿到许可再动数据，标记/消费
   *  失败时对比页不被误关。true=许可已取得（含对比页未打开）。 */
  const approveMultiNav = useCallback((): boolean => {
    if (!multiOpenRef.current) return true;
    if (
      multiActivityRef.current.busy &&
      !window.confirm("当前对比会话有进行中的请求，切换将取消它，继续？")
    ) {
      return false;
    }
    return true;
  }, []);
  /** 许可快照（codex r3 P1）：绑定对比页的「打开代次 / 页内会话 / 活动代次 /
   *  前景代次」——异步回执只在四项全部未变时关页；任何一项变化（重开/切换
   *  会话/又开始了新轮/其它显式导航）都视为许可过期，保留当前页面。 */
  const captureMultiApproval = useCallback(
    () => ({
      fg: fgEpochRef.current,
      nav: multiNavRef.current,
      chat: multiActiveRef.current,
      gen: multiActivityRef.current.gen,
    }),
    [],
  );
  /**
   * 许可是否仍然有效：四项快照全部未变。**不含 multiOpen 判断**——许可
   * 取得时对比页可能本来就是关着的（Bot revive 的常规场景），关页步骤在
   * 调用侧按 `multiOpenRef.current` 自行决定；期间**重开**对比页会让
   * multiNav 前进，已由 nav 项拦截。
   */
  const multiApprovalStillValid = useCallback(
    (approval: { fg: number; nav: number; chat: string | null; gen: number }) =>
      fgEpochRef.current === approval.fg &&
      multiNavRef.current === approval.nav &&
      multiActiveRef.current === approval.chat &&
      multiActivityRef.current.gen === approval.gen,
    [],
  );
  /** 侧栏显式导航越过对比覆盖层（2026-12-09 问题 4）：对比页有在途请求
   *  （视图经 onBusyChanged 上报）时先确认——确认后关闭视图，视图的卸载
   *  清理会取消当前会话的在途请求（MultiChatView 卸载 effect 的
   *  multiChatCancel），与页内 leaveCurrent 的「确认→取消」同语义；拒绝则
   *  留在对比页，不导航（返回 false，调用方据此中止）。**只用于显式入口**
   *  （侧栏会话/Bot/群聊行、新建对话、导入落地）；归档/删除后的自动接替
   *  与 keepForeground 后台刷新不经过它——用户正看着对比页时，后台接替
   *  不该拉走视图（codex 评审）。nav 同步调用：返回 true 保证已进入导航。 */
  /** 显式导航越过对比页（问题 4 / codex r8-r10）：空闲直接关闭；忙碌先
   *  确认，再**等视图把取消交给后端并接纳**后关页——取消失败时导航不提交，
   *  用户留在本页。返回 Promise<boolean>：true=已准入（nav 会在关闭后执行，
   *  或已同步执行），false=用户拒绝/许可过期/取消失败。调用方应 await。 */
  const requestMultiNav = useCallback(
    (
      nav?: () => void,
      pre?: () => boolean,
      gate?: () => Promise<boolean> | boolean,
    ): Promise<boolean> => {
      // 关页前的终判（codex r11 P2）：载荷已被改投/丢弃时不必关页。
      if (pre && !pre()) return Promise.resolve(false);
      if (!multiOpenRef.current) {
        nav?.();
        return Promise.resolve(true);
      }
      if (!multiActivityRef.current.busy) {
        setMultiOpen(false);
        nav?.();
        return Promise.resolve(true);
      }
      if (!approveMultiNav()) return Promise.resolve(false);
      const approval = captureMultiApproval();
      const invoker = leaveInvokerRef.current;
      if (!invoker) {
        setMultiOpen(false);
        nav?.();
        return Promise.resolve(true);
      }
      return invoker().then((ok) => {
        if (!ok || !multiApprovalStillValid(approval)) return false;
        // 终判在**关页前**重跑（codex r12 P2）：取消回执可能等了几秒，
        // 分享/转发载荷已被改投或丢弃时不再关页。
        if (pre && !pre()) return false;
        // 关页前的异步终判（codex r13 dsh P2-3）：等待回执期间新增的未保存
        // 编辑在这里确认——拒绝时不关页（对比页保持打开，与仅本机分支同
        // 语义）。确认期间用户又发起导航/重开页面时许可同样作废。
        const afterGate = gate ? Promise.resolve(gate()) : Promise.resolve(true);
        return afterGate.then((allowed) => {
          if (!allowed || !multiApprovalStillValid(approval)) return false;
          // gate 可能等了一次文件确认（codex r13 dsh P2）：目标存在性在
          // 关页前再验一次，避免确认期间被同步删除后仍关页。
          if (pre && !pre()) return false;
          setMultiOpen(false);
          nav?.();
          return true;
        });
      });
    },
    [approveMultiNav, captureMultiApproval, multiApprovalStillValid],
  );
  // 侧栏摘要等 agent 就绪再拉（codex r1 P1-2）：挂载时 agent 往往还没启动，
  // multi_chat_list_brief 会报「agent 尚未启动」且摘要请求被静默吞掉——
  // 冷启动后已有对比会话可能一直不显示。就绪翻转即加载（可能已就绪则立即）。
  useEffect(() => {
    if (agentState === "ready") void loadMultiChats();
  }, [agentState, loadMultiChats]);

  // 群房间快照（App 单一持有；BotsPanel/Sidebar/＋菜单共用）。
  const [rooms, setRooms] = useState<GroupRoom[]>([]);
  const roomsRef = useRef<GroupRoom[]>([]);
  roomsRef.current = rooms;
  const [roomMenu, setRoomMenu] = useState<{ room: GroupRoom; x: number; y: number } | null>(
    null,
  );

  // 菜单外按下 / Esc 关闭（2026-12-09 问题 2；chatMenu 同款，但外点用
  // pointerdown——安卓左滑收抽屉不产生 mousedown，菜单会残留在 App 层继续
  // 可点，codex r1 P2）。roomRow 没有右键处理器，contextmenu 一律视为外部
  // ——右键别处时旧菜单先关。安卓返回已由 useBackClose 处理，Esc 只补桌面
  // 键盘。抽屉关闭时同时清菜单与未消费的重命名请求（属于那一次抽屉）。
  useEffect(() => {
    if (!roomMenu) return;
    const onDown = (e: PointerEvent) => {
      const t = e.target as Element | null;
      if (t?.closest?.("[data-room-menu]")) return;
      setRoomMenu(null);
    };
    const onCtx = (e: MouseEvent) => {
      const t = e.target as Element | null;
      if (t?.closest?.("[data-room-menu]")) return;
      setRoomMenu(null);
    };
    // Esc 由 useBackClose 的返回栈统一处理（codex r11 P2）：不再注册第二条
    // window 监听（输入法组合中的 Esc 也会被全局处理器早退）。
    window.addEventListener("pointerdown", onDown);
    window.addEventListener("contextmenu", onCtx);
    return () => {
      window.removeEventListener("pointerdown", onDown);
      window.removeEventListener("contextmenu", onCtx);
    };
  }, [roomMenu]);

  /** 删除群聊确认（侧栏菜单与设置「智能体」共用）。 */
  const [roomDeleteConfirm, setRoomDeleteConfirm] = useState<{ room: GroupRoom } | null>(null);
  const [botsForRoom, setBotsForRoom] = useState<BotEntry[]>([]);
  // 侧边栏「Agent / 任务概览」实时徽标：直播仓里活跃（排队 / 运行 / 等待 / 取消中）的执行数。
  // 只订阅统计数字：每条进度 / token 事件都不该让 App 整树重渲。
  const liveCounts = useAgentExecutionCounts(agentState === "ready");

  // 标题栏循环标语（界面偏好，非 rclaw.toml）。加载失败或为空时回退应用名。
  const [slogans, setSlogans] = useState<string[]>([]);
  const [sloganInterval, setSloganInterval] = useState(5);
  const [sloganIdx, setSloganIdx] = useState(0);
  useEffect(() => {
    void api
      .slogansGet()
      .then((p) => {
        setSlogans(p.slogans);
        setSloganInterval(p.interval_secs);
      })
      .catch(() => {});
  }, []);
  // world.run 逐命令确认（[agent] workflow_command_confirm=true 时后端弹窗）。
  useEffect(() => {
    // cleanup 可能先于 listen 的 promise 完成（StrictMode 双挂载）：那时直接在 then 里解除，
    // 否则监听器泄漏、同一确认弹两次。
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listen<{ id: string; command: string; cwd: string }>(
      "workflow_command_confirm",
      (event) => {
        const allowed = window.confirm(
          `允许执行命令？
${event.payload.command}

工作目录：${event.payload.cwd}`,
        );
        api.workflowAnswerCommandConfirm(event.payload.id, allowed).catch(() => {});
      },
    ).then((fn) => {
      if (disposed) {
        fn();
      } else {
        unlisten = fn;
      }
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
  useEffect(() => {
    if (slogans.length <= 1) return;
    const ms = Math.max(1, sloganInterval) * 1000;
    const timer = setInterval(() => setSloganIdx((i) => (i + 1) % slogans.length), ms);
    return () => clearInterval(timer);
  }, [slogans, sloganInterval]);
  // 标语轮播到原生窗口标题栏（「最上面」的 RClaw 处）。
  const sloganTitle = slogans.length ? slogans[sloganIdx % slogans.length] : "RClaw";
  // 移动端（<768px）+ Android 设备都走紧凑布局；桌面窄窗口/安卓横屏都不出现
  // Windows TitleBar。Context 下发给 Chat/FilePanel/MediaPreviews/Picker。
  const isMobile = useIsMobile();
  const compactLayout = isMobile || isAndroidDevice();
  /** 桌面 Esc 的处理在空依赖 effect 里（codex r5 P2）：布局模式取 ref。 */
  const compactLayoutRef = useRef(compactLayout);
  compactLayoutRef.current = compactLayout;
  const [drawerOpen, setDrawerOpen] = useState(false);
  // 抽屉收起（安卓左滑/返回）：清 App 层的群聊菜单与未消费的改名请求——
  // 否则请求会留到下次打开抽屉才被消费，编辑的对象可能已经变了（codex r1 P2）。
  useEffect(() => {
    if (drawerOpen) return;
    setRoomMenu(null);
    setRoomRenameRequest(null);
  }, [drawerOpen]);
  const drawerViaBack = useRef(false);
  const chatWrapRef = useRef<HTMLDivElement | null>(null);
  /** 主体区域包装（顶栏之下：侧栏 + 聊天 + 覆盖层）：文档阅读器全屏时整块隔离。 */
  const appBodyWrapRef = useRef<HTMLDivElement | null>(null);
  const [groupCreateOpen, setGroupCreateOpen] = useState(false);
  /** 建群弹窗代次令牌（codex r5 基线 P1）：打开弹窗时记录 fgEpoch——创建
   *  回执只在弹窗仍开着且之后没有新的显式导航时才自动打开群聊，否则只刷新
   *  列表（用户已关闭弹窗/改去设置编辑文件）。 */
  const groupCreateOpenRef = useRef(false);
  useEffect(() => {
    groupCreateOpenRef.current = groupCreateOpen;
  }, [groupCreateOpen]);
  const groupCreateFgRef = useRef(0);
  /** 弹窗实例代次（codex r6 P2）：每次打开 +1 并作为 key 重挂载——旧实例
   *  的创建回执带自己的代次，重开弹窗后旧回执不得借用新令牌自动开群聊。 */
  const groupCreateSeqRef = useRef(0);
  const [groupCreateSeq, setGroupCreateSeq] = useState(0);
  const [importInFlight, setImportInFlight] = useState(false);
  const importLock = useRef(false);
  const [fileDirty, setFileDirtyState] = useState(false);
  /** 最新未保存编辑标记（codex r12 P1）：异步导航在等待取消回执/标记落库
   *  期间可能产生新的未保存修改——最终导航前按 ref 读取当次真实状态并
   *  重跑离开守卫。 */
  const fileDirtyRef = useRef(fileDirty);
  // 不在渲染期回写 fileDirtyRef（codex r13 dsh P2）：被中断/并发提交的
  // 旧状态渲染会把包装里同步写入的新值覆盖回旧值，gate 会读到旧 false。
  // 包装 setFileDirty 是唯一写入方，也是唯一权威。
  /** 未保存编辑状态的版本（保存、再编辑各推进一次，codex r13 dsh P2）：
   *  入口守卫的确认只覆盖**当时那份**脏状态——等待期间保存后又产生的新
   *  编辑版本已变，终判需要重新确认。版本在编辑器回调里**同步**推进
   *  （不走 passive effect，避免合并/延迟导致版本漏涨）。 */
  const fileDirtyVersionRef = useRef(0);
  const fileDirtyMirrorRef = useRef(fileDirty);
  const setFileDirty = useCallback((next: boolean) => {
    if (fileDirtyMirrorRef.current !== next) {
      fileDirtyMirrorRef.current = next;
      fileDirtyRef.current = next;
      fileDirtyVersionRef.current += 1;
    }
    setFileDirtyState(next);
  }, []);
  const [leaveConfirm, setLeaveConfirm] = useState<{
    after: () => void;
    onCancel?: () => void;
  } | null>(null);
  /** 当前显示的离开确认（同步持有，不等 React 渲染；两次请求不会互相覆盖）。 */
  type LeaveReq = { after: () => void; onCancel?: () => void };
  const leaveHead = useRef<LeaveReq | null>(null);
  /** 同时只显示一个离开确认；后来的请求排队（保证照片发送等 Promise 都能结算）。 */
  const leaveQueue = useRef<LeaveReq[]>([]);
  const importInFlightRef = useRef(false);
  importInFlightRef.current = importInFlight;
  // 安卓 App：左缘右滑呼出抽屉 / 抽屉内左滑收起（与内部横向滚动互斥判定
  // 见 hook）；向导/启动页/前景覆盖层打开时不启用。桌面版（含窄窗口）不挂监听。
  const showWizard = status?.wizard_needed ?? false;
  useEdgeSwipe({
    open: drawerOpen,
    onOpen: () => {
      drawerViaBack.current = false;
      setDrawerOpen(true);
    },
    onClose: () => {
      drawerViaBack.current = false;
      setDrawerOpen(false);
    },
    enabled:
      isAndroidDevice() &&
      compactLayout &&
      !showWizard &&
      !settings &&
      !activity &&
      !roomId &&
      !docsVisible,
  });

  // 安卓返回键导航（原生侧 MainActivity 把返回键翻译成 __rclawBack 调用）：
  // ① useBackClose 栈（弹层/确认框）→ ② 前景内部层级（设置 section→list、活动
  // detail→list、关闭 room）→ ③ 抽屉（返回键打开的再按退出；手动打开的只关闭）
  // → ④ 聊天页打开抽屉。向导/启动期不装载（走系统默认退出）。
  const drawerOpenRef = useRef(drawerOpen);
  drawerOpenRef.current = drawerOpen;
  const settingsRef = useRef(settings);
  settingsRef.current = settings;
  // 宽窗口总是展示分区。回到窄窗口时也保留这页，避免卸载仍在编辑的草稿。
  useEffect(() => {
    if (!compactLayout && settings?.view === "list") {
      setSettings((prev) => (prev?.view === "list" ? { ...prev, view: "section" } : prev));
    }
  }, [compactLayout, settings?.view]);
  const activityRef = useRef(activity);
  activityRef.current = activity;
  const roomIdRef = useRef(roomId);
  roomIdRef.current = roomId;
  const closeDrawer = useCallback(() => {
    drawerViaBack.current = false;
    setDrawerOpen(false);
  }, []);
  useEffect(() => {
    if (!compactLayout && !multiOpen && drawerOpen) closeDrawer();
  }, [compactLayout, multiOpen, drawerOpen, closeDrawer]);
  /** 从侧栏进入文档时保留群聊草稿、活动详情和对比页，返回后继续使用。 */
  const openDocumentsBrowser = useCallback(() => {
    const open = () => {
      fgEpochRef.current += 1;
      multiCreatePendingRef.current = null;
      setSettings(null);
      closeDrawer();
      setDocBrowserOpen(true);
    };
    if (settingsRef.current) leaveSettingsRef.current(open);
    else open();
  }, [closeDrawer]);

  /** 活动详情返回列表：三条路径（详情按钮由 ExecutionPage 处理回焦、Esc、安卓
   *  返回）共用同一段回焦，避免键盘返回把焦点丢在已卸载的详情上。 */
  const backActivityDetail = useCallback(() => {
    const id = activityRef.current?.selectedId;
    setActivity((prev) => (prev ? { tab: prev.tab, view: "list" } : prev));
    if (!id) return;
    requestAnimationFrame(() => {
      const card =
        document.querySelector<HTMLElement>(`[data-agent-id="${CSS.escape(id)}"]`) ??
        document.querySelector<HTMLElement>("[data-agent-id]");
      card?.focus();
    });
  }, []);

  /** 统一离开守卫：运行目录有未保存编辑时先确认，确认后执行 after。
   *  onCancel 用于分享/转发等需要把载荷和选择器恢复原样的入口。 */
  const requestLeave = useCallback(
    (after: () => void, onCancel?: () => void) => {
      if (!fileDirty) {
        after();
        return;
      }
      const req = { after, onCancel };
      if (leaveHead.current) {
        leaveQueue.current.push(req);
        return;
      }
      leaveHead.current = req;
      setLeaveConfirm(req);
    },
    [fileDirty],
  );

  const requestLeaveRef = useRef(requestLeave);
  requestLeaveRef.current = requestLeave;
  /** 异步导航的「等待期间新增未保存编辑」终判（codex r13 dsh P1）：入口
   *  守卫通过后（dirtyAtEntry=false 表示当时干净），等待取消回执/落库的
   *  窗口里用户可能开始在设置文件编辑器里编辑——最终关页/切会话前再确认
   *  一次；入口时已脏（用户刚确认过放弃）则不重复弹窗（dsh P2）。
   *  经 requestLeaveRef 调用，保证读到当次真实的 fileDirty。 */
  const makeFileLeaveGate = useCallback(
    (dirtyAtEntry: boolean, dirtyVerAtEntry: number) =>
      async (): Promise<boolean> => {
        if (!fileDirtyRef.current || !settingsRef.current) {
          return true;
        }
        // 入口脏且此后未保存/再编辑：入口守卫已确认过，不重复弹窗。
        // 入口干净→等待期间变脏、或入口脏→期间保存后又新编辑（版本变化），
        // 都要重新确认（codex r13 dsh P2）。
        if (dirtyAtEntry && fileDirtyVersionRef.current === dirtyVerAtEntry) {
          return true;
        }
        return await new Promise<boolean>((resolve) => {
          requestLeaveRef.current(
            () => resolve(true),
            () => resolve(false),
          );
        });
      },
    [],
  );

  /** 结算当前离开确认；接受则执行 after，否则执行 onCancel，然后显示排队请求。 */
  const settleLeave = useCallback((accepted: boolean) => {
    const current = leaveHead.current;
    if (!current) return;
    // 先同步推进队首/队列，再执行回调：回调里再次 requestLeave 会排到后面，
    // 也不会把当前这条结算两次。
    leaveHead.current = null;
    const next = leaveQueue.current.shift() ?? null;
    leaveHead.current = next;
    setLeaveConfirm(next);
    if (accepted) current.after();
    else current.onCancel?.();
  }, []);

  const handleBack = useCallback((): boolean => {
    const s = settingsRef.current;
    if (s) {
      // 未保存文件先过离开守卫（codex r4 基线 P1）：与设置内按钮同一语义
      // ——files 分区有脏文件时先确认，拒绝则留在原页。leaveSettingsRef 在
      // 本组件后文赋值，回调执行时已就绪。
      leaveSettingsRef.current(() => {
        // 设置内离开也是前景导航（codex r7 P2）：推进代次，恢复/revive 的
        // 迟到回执不得再把用户拉走（与设置内按钮同一约定）。
        fgEpochRef.current += 1;
        if (compactLayout && s.view === "section") {
          setSettings({ ...s, view: "list" });
        } else {
          setSettings(null);
        }
      });
      return true;
    }
    // 覆盖层从最上层往下处理（codex r5/r6 基线 P2/P1）：活动盖在对比页
    // 之上时先关活动——先关对比页会无确认取消其底层在途任务。
    const a = activityRef.current;
    if (a) {
      if (a.view === "detail") backActivityDetail();
      else setActivity(null);
      return true;
    }
    // 抽屉叠在对比页上时先关抽屉：返回应作用于最上层。
    if (drawerOpenRef.current) {
      if (drawerViaBack.current) {
        void api.appExit().catch(() => {});
        return true;
      }
      closeDrawer();
      return true;
    }
    if (multiOpenRef.current) {
      // 兜底关闭与页内 requestClose 同一离开守卫（codex r6 P1）：视图的
      // 返回钩子在 suspendBack 时不注册，这里必须同样确认忙碌的取消。
      if (
        multiActivityRef.current.busy &&
        !window.confirm("当前对比会话有进行中的请求，切换将取消它，继续？")
      ) {
        return true;
      }
      setMultiOpen(false);
      return true;
    }
    if (roomIdRef.current) {
      setRoomId(null);
      return true;
    }
    drawerViaBack.current = true;
    setDrawerOpen(true);
    return true;
  }, [backActivityDetail, compactLayout, closeDrawer]);
  const backNavArmed = isAndroidDevice() && compactLayout && !!status && !status.wizard_needed;
  useEffect(() => {
    if (!backNavArmed) return;
    installBackNavigation(handleBack);
  }, [backNavArmed, handleBack]);
  // 桌面 Esc：先走 useBackClose 栈（与 Android 返回同一层），再关前景（详情→列表→关闭）。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      // 输入法组合中的 Esc 只取消组合（codex r10 P2）：不进入返回分派，
      // 免得关掉前景页并丢掉未发送的草稿。
      if (event.isComposing) return;
      if (dispatchBackKey()) return;
      if (multiOpenRef.current && drawerOpenRef.current) {
        event.preventDefault();
        closeDrawer();
        return;
      }
      const s = settingsRef.current;
      if (s) {
        event.preventDefault();
        // 未保存文件先过离开守卫（codex r4 基线 P1）：与设置内按钮同一
        // 语义——files 分区有脏文件时先确认，拒绝则留在原页。
        leaveSettingsRef.current(() => {
          // 桌面 Esc 直接关闭设置（codex r5 P2）：桌面始终渲染当前分区，
          // 只把 view 改回 list 仍停在同一页、脏文件还会再问一次。紧凑布局
          // 保留「分区 → 列表」的层级返回。
          // 推进前景代次（codex r7 P2）：与设置内按钮一致，迟到恢复回执
          // 不得再把用户拉走。
          fgEpochRef.current += 1;
          if (compactLayoutRef.current && s.view === "section") {
            setSettings({ ...s, view: "list" });
          } else {
            setSettings(null);
          }
        });
        return;
      }
      const a = activityRef.current;
      if (a) {
        event.preventDefault();
        if (a.view === "detail") backActivityDetail();
        else setActivity(null);
        return;
      }
      if (roomIdRef.current) {
        event.preventDefault();
        setRoomId(null);
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, []);

  // 群房间快照：App 单一持有（首载 + onGroup 防抖 + 代次丢弃过期响应）。
  const roomsGen = useRef(0);
  const refreshRooms = useCallback(async (fromSync = false) => {
    const gen = ++roomsGen.current;
    const selected = roomIdRef.current;
    try {
      const list = await api.groupsList();
      if (gen !== roomsGen.current) return;
      setRooms(list);
      if (fromSync && selected && !list.some((room) => room.id === selected)) {
        setRoomId((current) => current === selected ? null : current);
      }
    } catch {
      /* 群列表失败不阻塞主界面 */
    }
  }, []);
  useEffect(() => {
    if (agentState !== "ready") return;
    void refreshRooms();
    const un = api.onGroup(() => void refreshRooms());
    return () => {
      void un.then((fn) => fn());
    };
  }, [agentState, refreshRooms]);
  const loadBots = useCallback(() => api.botsList(), []);

  /** 同目标改名串行链（codex r1 P2-3）：同一行的连续提交按发起顺序落库。
   *  群聊改名占 GroupRuns 登记槽——不串行的话后一次提交会撞上「进行中的
   *  编排」误报；对比改名的 UPDATE 也可能乱序（旧提交最后落库盖掉新名）。
   *  列表回读（refreshRooms/loadMultiChats 自带序号守卫）留在写链之外。 */
  const renameQueueRef = useRef<Map<string, Promise<void>>>(new Map());
  const enqueueRename = useCallback((key: string, run: () => Promise<void>) => {
    const prev = renameQueueRef.current.get(key) ?? Promise.resolve();
    const next = prev.catch(() => undefined).then(run);
    renameQueueRef.current.set(key, next);
    // 清理用 then(ok, err) 双分支：finally 的派生 Promise 会跟随拒绝，
    // void 掉后成为未处理拒绝（run 失败时对调用方仍按 rethrow 语义）。
    const cleanup = () => {
      if (renameQueueRef.current.get(key) === next) {
        renameQueueRef.current.delete(key);
      }
    };
    void next.then(cleanup, cleanup);
    return next;
  }, []);
  /** 重命名群聊（2026-12-09 问题 1）：后端校验（长度/配对码/在途编排），
   *  成功刷新侧栏摘要；开着的群聊视图标题经 rooms 快照即时更新（视图顶栏
   *  用 nameOverride 显示 App 侧房间名，不重新拉整份历史）。 */
  const renameRoom = useCallback(
    (id: string, name: string) =>
      enqueueRename(`room:${id}`, async () => {
        try {
          await api.groupRename(id, name);
          void refreshRooms();
        } catch (error) {
          setErrorToast(String(error));
          throw error;
        }
      }).then(
        () => true,
        () => false,
      ),
    [enqueueRename, refreshRooms],
  );
  /** 重命名对比会话（2026-12-09 问题 1）：成功刷新侧栏 briefs——对比页
   *  顶栏/页内「会话」面板经 briefs prop 即时显示新名，不推进详情代次。 */
  const renameMulti = useCallback(
    (id: string, title: string) =>
      enqueueRename(`multi:${id}`, async () => {
        try {
          await api.multiChatRename(id, title);
          void loadMultiChats();
        } catch (error) {
          setErrorToast(String(error));
          throw error;
        }
      }).then(
        () => true,
        () => false,
      ),
    [enqueueRename, loadMultiChats],
  );
  useEffect(() => {
    if (!roomId && !groupCreateOpen) return;
    let alive = true;
    void api
      .botsList()
      .then((list) => {
        if (alive) setBotsForRoom(list);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [roomId, groupCreateOpen]);
  useBackClose(roomMenu !== null, () => setRoomMenu(null));
  // 前景覆盖层打开时把 Chat 从可访问性树/交互中隔离（桌面非模态：侧栏仍可用）。
  // 文档阅读器全屏可见时同样隔离 Chat；最小化到后台则不影响交互。
  const overlayOpenForChat = otherOverlayOpen || docReaderVisible;
  // 隔离的「施加」放 passive effect（晚于子级 useFocusTrap 记录触发元素并接管
  // 焦点——支持 inert 的 Chromium 在 layout 阶段施压会把已聚焦的触发按钮打回
  // body，关闭后焦点归还就会失效）；「解除」放 layout effect（早于子级 passive
  // 清理里的 prev.focus()，归还时触发元素已恢复可聚焦）。
  useLayoutEffect(() => {
    if (overlayOpenForChat) return;
    const el = chatWrapRef.current;
    if (!el) return;
    el.removeAttribute("inert");
    el.removeAttribute("aria-hidden");
  }, [overlayOpenForChat]);
  useEffect(() => {
    if (!overlayOpenForChat) return;
    const el = chatWrapRef.current;
    if (!el) return;
    el.setAttribute("inert", "");
    el.setAttribute("aria-hidden", "true");
  }, [overlayOpenForChat]);
  // 文档浏览器或阅读器可见时：主体区域（侧栏 + 聊天 + 覆盖层容器）与顶栏（桌面标题栏 /
  // 移动端顶栏，带 data-rclaw-chrome）对交互与读屏隔离；施加/解除同样分相。
  const inertDocTargets = () => {
    const targets: HTMLElement[] = [];
    const body = appBodyWrapRef.current;
    if (body) targets.push(body);
    for (const el of Array.from(document.querySelectorAll<HTMLElement>("[data-rclaw-chrome]"))) {
      targets.push(el);
    }
    return targets;
  };
  useLayoutEffect(() => {
    if (docsVisible) return;
    for (const el of inertDocTargets()) {
      el.removeAttribute("inert");
      el.removeAttribute("aria-hidden");
    }
  }, [docsVisible, compactLayout, showWizard]);
  useEffect(() => {
    if (!docsVisible) return;
    for (const el of inertDocTargets()) {
      el.setAttribute("inert", "");
      el.setAttribute("aria-hidden", "true");
    }
  }, [docsVisible, compactLayout, showWizard]);
  // 关闭阅读器后把焦点还给触发元素（layout 阶段已解除 inert，触发卡片恢复可聚焦）。
  useEffect(() => {
    if (!restoreDocFocusOnCloseRef.current) return;
    if (docReaders.length > 0) return;
    restoreDocFocusOnCloseRef.current = false;
    const el = docTriggerRef.current;
    docTriggerRef.current = null;
    if (el?.isConnected && !el.closest("[inert]")) el.focus();
  }, [docReaders]);
  useEffect(() => {
    void api.setWindowTitle(sloganTitle).catch(() => {});
  }, [sloganTitle]);

  // 界面主题：dark/light 之外新增五套带背景的风格（星空/森林 = 暗色系，
  // 樱花/奶油/盐青 = 浅色系，复用 theme-light 的文字覆盖）。存界面偏好；localStorage
  // 同步缓存，避免非默认主题用户每次启动先闪一屏深色。类名挂在 html 根。
  const [theme, setTheme] = useState<ThemeId>(() => {
    const saved = localStorage.getItem("rclaw_theme") as ThemeId | null;
    return saved && THEME_IDS.includes(saved) ? saved : "dark";
  });
  useEffect(() => {
    void api
      .themeGet()
      .then((t) => {
        if (THEME_IDS.includes(t as ThemeId)) {
          setTheme(t as ThemeId);
          localStorage.setItem("rclaw_theme", t);
        }
      })
      .catch(() => {});
  }, []);
  useEffect(() => {
    applyThemeToDocument(theme);
  }, [theme]);
  const applyTheme = useCallback((next: ThemeId) => {
    setTheme(next);
    localStorage.setItem("rclaw_theme", next);
    void api.themeSet(next).catch((e) => setErrorToast(`主题保存失败: ${String(e)}`));
  }, []);
  const [chatFont, setChatFont] = useState(readStoredChatFont);
  const applyChatFont = useCallback((next: number) => {
    setChatFont((prev) => {
      const clamped = clampChatFont(next);
      if (clamped !== prev) {
        try {
          localStorage.setItem(CHAT_FONT_KEY, String(clamped));
        } catch {
          // 存不下不影响这次调整。
        }
      }
      return clamped;
    });
  }, []);
  const [titleScroll, setTitleScroll] = useState(readStoredTitleScroll);
  const applyTitleScroll = useCallback((next: boolean) => {
    setTitleScroll(next);
    try {
      localStorage.setItem(TITLE_SCROLL_KEY, next ? "1" : "0");
    } catch {
      // 存不下不影响本次切换。
    }
  }, []);
  // 侧栏收放（图标栏）与右侧任务面板开关：界面偏好，存 localStorage。
  const [sidebarCollapsed, setSidebarCollapsed] = useState(
    () => localStorage.getItem("rclaw_sidebar") === "collapsed",
  );
  const toggleSidebar = useCallback(() => {
    setSidebarCollapsed((v) => {
      localStorage.setItem("rclaw_sidebar", v ? "expanded" : "collapsed");
      return !v;
    });
  }, []);
  const [taskPanelOpen, setTaskPanelOpen] = useState(
    () => localStorage.getItem("rclaw_task_panel") !== "hidden",
  );
  const toggleTaskPanel = useCallback(() => {
    setTaskPanelOpen((v) => {
      localStorage.setItem("rclaw_task_panel", v ? "hidden" : "visible");
      return !v;
    });
  }, []);

  // 侧栏 / 右侧任务面板拖宽：界面偏好，存 localStorage（收起 / 关闭时手柄不渲染）。
  const [leftWidth, setLeftWidth] = useState(() =>
    readStoredWidth("rclaw_sidebar_width", 224, LEFT_WIDTH_MIN, LEFT_WIDTH_MAX),
  );
  const [rightWidth, setRightWidth] = useState(() =>
    readStoredWidth("rclaw_task_width", 288, RIGHT_WIDTH_MIN, RIGHT_WIDTH_MAX),
  );
  useEffect(() => {
    localStorage.setItem("rclaw_sidebar_width", String(leftWidth));
  }, [leftWidth]);
  useEffect(() => {
    localStorage.setItem("rclaw_task_width", String(rightWidth));
  }, [rightWidth]);
  const resizeLeft = useCallback(
    (clientX: number) => setLeftWidth(clampWidth(clientX, LEFT_WIDTH_MIN, LEFT_WIDTH_MAX)),
    [],
  );
  const resizeRight = useCallback(
    (clientX: number) =>
      setRightWidth(clampWidth(window.innerWidth - clientX, RIGHT_WIDTH_MIN, RIGHT_WIDTH_MAX)),
    [],
  );

  // 多会话状态（提升到 App：切页 / 切会话不丢历史）。
  const [chats, setChats] = useState<ChatMeta[]>([]);
  const [activeId, setActiveId] = useState<string>(DEFAULT_CHAT);
  // chatsRef 的声明必须先于任何**渲染期求值**读到它的代码（activeWorkspaceDir
  // useMemo → nextWorkspaceDir → resolveChatSource 在首渲染就同步执行）：放在
  // App 体后段会让首次渲染在 const 初始化前触达 TDZ，整树白屏（v2.8.67 真机
  // 白屏根因）。事件回调同样经它读最新列表，赋值保持每渲染同步。
  const chatsRef = useRef(chats);
  chatsRef.current = chats;
  // 安卓/紧凑顶栏显示当前会话名（用户要求：不轮播标语）。群房间优先显示房间名；
  // bot 会话没有列表项时退回 @名字；空白工作会话显示「新对话」。
  const activityHint =
    liveCounts.active > 0
      ? `活动：运行 ${liveCounts.running} · 排队 ${liveCounts.queued} · 待恢复 ${liveCounts.stalled}`
      : "";
  const activeChatTitle = (() => {
    if (roomId) {
      const room = rooms.find((r) => r.id === roomId);
      if (room) return room.name;
    }
    // 先取会话列表里的标题：bot 会话也可能被用户重命名，页头不该永远只显示 @名字。
    // 占位会话（record_id 为空）的「新对话」不是用户起的名字，回退到 @名字；但占位被
    // 重命名后（本地标题非默认）要显示自定义名。已落库的会话即使标题恰好是「新对话」
    // 也尊重它。
    const chat = chats.find((c) => c.chat_id === activeId);
    if (chat?.title && (chat.record_id !== undefined || chat.title !== "新对话")) {
      return chat.title;
    }
    if (activeId.startsWith("bot-")) return `@${activeId.slice(4).split("_B")[0]}`;
    if (!activeId) return "RClaw";
    return "新对话";
  })();
  // 每会话键表一律 Map：合规导入允许 `constructor`/`__proto__` 等合法 ID，
  // 普通对象会读到继承成员（转录被当成函数 → 渲染崩溃）或写不进自有属性。
  const [entriesByChat, setEntriesByChat] = useState<Map<string, Entry[]>>(new Map());
  const [busyByChat, setBusyByChat] = useState<Record<string, boolean>>({});
  // ask_user 待应答（docs/ask-user-design.md v3 §5）：question_id → 条目。
  // 事件（订阅先行）+ 快照（挂载/回前台/重载拉取，union 合并）；Settled 收口。
  const [askState, setAskState] = useState<AskUserState>(emptyAskState);
  // 事件回调（分叉等）只在点击时才需要最新的转录 / 忙碌态：经 ref 读取，不把这两个
  // 随每个流式 token 变化的对象放进 useCallback 依赖——否则回调身份每个 token 变一次，
  // Chat 里依赖它的 listItems useMemo 跟着整段重算。
  const entriesByChatRef = useRef(entriesByChat);
  entriesByChatRef.current = entriesByChat;
  const busyByChatRef = useRef(busyByChat);
  busyByChatRef.current = busyByChat;
  // ask 状态的最新快照（提交回调按 question_id 取条目的行身份，R11-P2-01）。
  const askStateRef = useRef(askState);
  askStateRef.current = askState;
  // 之后新到的思考块是否默认收起（按会话）：由用户最近一次手动折叠（true）/
  // 展开（false）决定，只作为新块的初始状态，不改动已在屏上的块。
  const [futureThinkingCollapsed, setFutureThinkingCollapsed] = useState<Record<string, boolean>>({});
  const handleToggleThinking = useCallback((collapsed: boolean) => {
    setFutureThinkingCollapsed((prev) => ({ ...prev, [activeId]: collapsed }));
  }, [activeId]);
  // 长会话向前翻页（docs/chat-history-replay.md）：每会话是否还有更早消息、翻页
  // 在途标记、旧页游标（before_id）与快照读到的会话行主键（校验代次）。
  const [hasOlderByChat, setHasOlderByChat] = useState<Map<string, boolean>>(new Map());
  const [olderLoadingByChat, setOlderLoadingByChat] = useState<Map<string, boolean>>(new Map());
  const olderLoadingRef = useRef<Set<string>>(new Set());
  const olderRequestSeqRef = useRef(0);
  const olderRequestTokensRef = useRef<Map<string, number>>(new Map());
  const oldestCursorByChat = useRef<Map<string, number>>(new Map());
  const historyRecordIdByChat = useRef<Map<string, number | null>>(new Map());
  // 已从持久化历史恢复过转录的会话（避免重复拉取）。
  const restoredChats = useRef<Set<string>>(new Set());
  // 快照拉取进行中的会话：游标尚未落定，增量拉取必须等它完成（否则从 0 起步会把
  // 尾窗之外的历史整段拉进视图，破坏首屏有界加载）。
  const snapshotLoading = useRef<Set<string>>(new Set());
  // 行级游标（每会话）：已消费到哪条持久化消息行。快照落定 / 增量入账时推进；
  // turn 收尾与窗口恢复可见时按它续读增量（重连不重拉全量）。
  const cursorByChat = useRef<Map<string, number>>(new Map());
  /** 快照请求令牌：全局单调递增，跨代次也不复用；旧请求不得清理新请求的标记。 */
  const snapshotTokenSeq = useRef(0);
  const snapshotTokens = useRef<Map<string, number>>(new Map());
  // 本地新建、后端尚未确认的会话 id（「+」路径）：其占位标题可被首条消息更新。
  const localChatIds = useRef<Set<string>>(new Set());
  /** 占位会话（未落库）重命名后的**显式**标题：同步 ref，列表回读按它合并，避免在途回读
   *  用旧 `chatsRef` 复制占位行时把刚改的标题覆盖回去。
   *  - `string`：用户自定义标题（发首条消息不派生覆盖，即使叫「新对话」）；
   *  - `null`：用户清空过标题（恢复派生名，首条消息可派生）；
   *  - 缺省：从未重命名。
   *  后端确认该会话后清掉。 */
  const localTitles = useRef<Record<string, string | null>>({});
  /** 会话记录代次：删除/远端失效/重建（导入、恢复、列表里重新出现）时推进。
   *  确认框和快照请求都带捕获的代次，旧请求不得落到同键的新记录上。 */
  const chatEpoch = useRef<Map<string, number>>(new Map());
  /** 当前会话记录换代的非零计数：Chat 按它重挂载以清附件/引用/历史浏览。 */
  const [activeRecordNonce, setActiveRecordNonce] = useState(0);
  /** 每个会话的记录代次（同步 ref）：异步回执用它判断是否换代，不依赖 React 提交。 */
  const chatEpochLiveRef = useRef<Map<string, number>>(new Map());
  /** 已被聚合回复吸收的隐藏阶段行 id，按会话记录代次隔离；所有入口（快照、
   *  旧页、增量、重试回执）进入视图前都按它过滤，迟到旧页不得重新引入。
   *  codex R7 #38：后端每份增量回带的 suppressed_ids 是该会话**当前**完整
   *  隐藏集合（wholesale 查询 message_meta），不是增量差集——这里按整集替换
   *  对齐（历史遗留的无效引用被清掉），不再只增不减地累积。 */
  const suppressedStageIdsRef = useRef<
    Map<string, { epoch: number; ids: Set<number> }>
  >(new Map());
  const rememberSuppressedStages = useCallback(
    (chatId: string, ids: number[], epochOverride?: number) => {
      const epoch = epochOverride ?? chatEpoch.current.get(chatId) ?? 0;
      // 整集替换：以最近一次后端回包为准（空数组 = 当前没有隐藏行，同样
      // 覆盖），保证失效的抑制 id 被移除而不是永久滞留。
      const set = new Set<number>(ids);
      suppressedStageIdsRef.current.set(chatId, { epoch, ids: set });
    },
    [],
  );
  const suppressedStageIds = useCallback(
    (chatId: string, epochOverride?: number): Set<number> | null => {
      const entry = suppressedStageIdsRef.current.get(chatId);
      const epoch = epochOverride ?? chatEpoch.current.get(chatId) ?? 0;
      return entry && entry.epoch === epoch ? entry.ids : null;
    },
    [],
  );
  /** 因抑制隐藏而从视图移除的阶段条目（codex R8 #51）：抑制集合收缩（后端判定
   *  聚合失效）时把仍可恢复的旧条目按行序插回转录；按会话记录代次隔离。 */
  const suppressedHiddenEntriesRef = useRef<
    Map<string, { epoch: number; byMsg: Map<number, Entry[]> }>
  >(new Map());
  const stashHiddenEntries = useCallback(
    (chatId: string, epoch: number, entries: Entry[]) => {
      const hiddenEntries = entries.filter((entry) => entry.msgId !== undefined);
      if (hiddenEntries.length === 0) return;
      const existing = suppressedHiddenEntriesRef.current.get(chatId);
      const bucket =
        existing && existing.epoch === epoch
          ? existing
          : { epoch, byMsg: new Map<number, Entry[]>() };
      for (const entry of hiddenEntries) {
        const msgId = entry.msgId as number;
        const list = bucket.byMsg.get(msgId) ?? [];
        if (!list.some((item) => item.role === entry.role && item.content === entry.content)) {
          list.push(entry);
        }
        bucket.byMsg.set(msgId, list);
      }
      suppressedHiddenEntriesRef.current.set(chatId, bucket);
    },
    [],
  );
  /** 已释放但尚未成功回查的阶段行 id（codex R10 #65）：按会话记录代次隔离；
   *  取回失败时保留，后续增量继续重试，成功后移除（不再重发释放名单）。 */
  const pendingReleasedStageIdsRef = useRef<
    Map<string, { epoch: number; ids: Set<number> }>
  >(new Map());
  /** 每个会话的未发送草稿：切走时暂存，切回时恢复；记录换代时作废。 */
  const draftByChat = useRef<Map<string, string>>(new Map());
  const seenChatIds = useRef<Set<string>>(new Set());
  const goneChatIds = useRef<Set<string>>(new Set());
  // 已确认删除的会话键（墓碑）：删除回执/单删/远端失效时登记，任何换代（导入/
  // 恢复重建同键）时解除。队列投递用它否决「无主键首发」——列表缺行 + seenChatIds
  // 缺项不足以证明「从未落库」：回执的 bump 会清掉 seenChatIds、建行与删除也可能
  // 都发生在两次列表查询之间（前端从未观察到该行）。
  const deletedChatIds = useRef<Set<string>>(new Set());
  // ---------------------------------------------------------------------
  // 侧栏项目分组（docs/projects-sidebar-design.md）：
  // - projectsRef 持全量清单（含软删，r2 P1-3：来源预期必须与 DB 真实归属同一
  //   口径）；`projects` state 只投影活跃项目给视图。请求序号拒收旧响应（r1 P1-8）。
  // - 待归属：ref-first Map 是唯一事实（同步领取，消费与发起写原子——r1 P1-2；
  //   Map 还避免 chat_id 为 constructor/toString 时读到继承属性），
  //   `pendingProjectByChat` 只是展示镜像。条目绑定占位代次，建行事务回执绑定
  //   会话行主键。同键导入/同步先落库、首发失败都拿不到提交资格。提交带在途
  //   标记 + 唯一令牌（r2 P1-2）：并发扫描不重复发 IPC，回执按令牌结算、不误伤
  //   重新登记的新意图；job 登记带令牌（r3 P2：旧 job 的 finally 不删新 job）。
  //   占位期不写 DB，落库后由 refreshChats 的提交点入账（失败有界重试 3 次），
  //   进程退出随内存消失。
  // ---------------------------------------------------------------------
  const [projects, setProjects] = useState<ProjectMeta[]>([]);
  const projectsRef = useRef<ProjectMeta[]>([]);
  const [pendingProjectByChat, setPendingProjectByChat] = useState<PendingProjects>({});
  const pendingProjectRef = useRef<
    Map<
      string,
      {
        projectId: number;
        epoch: number;
        failures: number;
        /** 提交在途标记 + 令牌：回执按令牌结算，不误伤重新登记的新条目。 */
        inflight: boolean;
        token: number;
        /** 扫描暂停标记（r11-P1）：正式移除/移动的事务窗口内，暂停该行的自动
         *  提交——否则扫描事务可在移除事务提交后读到空归属，把会话写回旧项目。
         *  事务成功即消费条目；失败由调用方恢复（清标记）。 */
        suspended?: boolean;
        /** 登记时冻结的项目工作目录（docs/projects-directory-design.md v3 §3.2，
         *  codex r1 修订：条目存续期内每条 turn 消息携带该值，不再「一次性消费」
         *  ——覆盖归属写库空窗）：
         *  项目换目录/清目录/软删不回写已冻结值；换目标重建条目时按新目标重新冻结。
         *  null = 纯分组（无目录，不携带 hint）。 */
        dirSnapshot: string | null;
        /** 登记时冻结的归属版本（R7-P2-01：与 dirSnapshot **同刻**冻结）——
         *  hint 携带它；条目存续期内不随缓存刷新。 */
        dirVersion: number;
      }
    >
  >(new Map());
  const pendingTokenSeq = useRef(0);
  /** 本代首发建行事务返回的 record_id。仅开轮或结束均不能证明创建了哪一行。 */
  const receiptRowIds = useRef<Map<string, number>>(new Map());
  const rememberCreation = useCallback((chatId: string, clientRef: string, recordId: number) => {
    const epoch = chatEpochLiveRef.current.get(chatId) ?? 0;
    if (!isCurrentCreation(chatId, clientRef, submissionEpochs.current, epoch)) return false;
    receiptRowIds.current.set(chatId, recordId);
    return true;
  }, []);
  /** 在途提交的 {令牌, 结算结果?, Promise}（按 chat_id）：弹窗保存的占位移除与
   *  它串行结算（r2 P1-4）；finally 按令牌比对清理（r3 P2：不删换代后的新
   *  job）。ok = 提交成功与否（r4-4：补偿依据提交结果，不读可能过期的成员
   *  快照）。 */
  const pendingCommitJobs = useRef<
    Map<string, { token: number; ok?: boolean; job: Promise<void> }>
  >(new Map());
  /** 已结算的提交结果（按 chat_id，保留最后一条）：补偿方据此判断「提交已写库」
   *  ——不依赖 pendingCommitJobs 的登记（finally 会清理，r5-2）。换代时清除。 */
  const settledCommits = useRef<
    Map<
      string,
      { recordId: number; projectId: number; ok: boolean; hasDir: boolean }
    >
  >(new Map());
  /** 手动移动的按行串行锁（r11-P2）：连续两次快速移动同会话时，后一次等前一次
   *  结算并用其已核实来源发起，避免两个手动 IPC 并发、归属取决于事务先后。 */
  const manualMoveJobs = useRef<Map<string, Promise<void>>>(new Map());
  /** 手动移动成功确认的归属（按 chat_id，含 null = 已移出）：同一条记录的后继
   *  请求直接读它当 expectedSource（r12-P2：A→B→C 不再拿写入前的旧来源）；
   *  换代清除（bumpChatEpoch）。 */
  const lastConfirmedSource = useRef<
    Map<string, { recordId: number; projectId: number | null }>
  >(new Map());
  const refreshProjectsSeq = useRef(0);
  /** 把 ref 镜像发布到展示 state（null-prototype 对象，chat_id 键不踩原型链）。 */
  const publishPending = useCallback(() => {
    const mirror: PendingProjects = Object.create(null);
    for (const [chatId, entry] of pendingProjectRef.current) {
      if (entry.epoch !== (chatEpochLiveRef.current.get(chatId) ?? 0)) continue;
      mirror[chatId] = { projectId: entry.projectId, recordId: receiptRowIds.current.get(chatId) };
    }
    setPendingProjectByChat(mirror);
  }, []);
  /** 项目内新建的占位登记 / 摘除（占位期不写 DB）。登记时捕获占位代次；提交
   *  资格由首发凭据（receiptRowIds）授予。同代同目标的既有条目原样保留（r5-4：
   *  「移除→加回」重复登记不得重置在途状态——inflight/令牌被覆盖会引发双重
   *  提交）；换目标才覆盖。 */
  const setPendingProject = useCallback(
    (chatId: string, projectId: number | null) => {
      if (projectId === null) {
        pendingProjectRef.current.delete(chatId);
      } else {
        const epoch = chatEpochLiveRef.current.get(chatId) ?? 0;
        const existing = pendingProjectRef.current.get(chatId);
        if (!existing || existing.epoch !== epoch || existing.projectId !== projectId) {
          // 登记时冻结目录（docs/projects-directory-design.md v3 §3.2）：换目标
          // 重建条目按新目标重新冻结；同代同目标的既有条目原样保留（不重置
          // 在途状态，也不刷新冻结值——项目换目录不回写已冻结值）。
          const dirSnapshot =
            projectsRef.current.find((p) => p.id === projectId)?.dir ?? null;
          pendingProjectRef.current.set(chatId, {
            projectId,
            epoch,
            failures: 0,
            inflight: false,
            token: 0,
            dirSnapshot,
            // R7-P2-01：版本与目录同刻冻结（缓存值；缺失按 0——方向安全：
            // 陈旧/低估值只会让 hint 被更保守地拒收）。
            dirVersion: membershipVersionsRef.current.get(chatId) ?? 0,
          });
        }
      }
      publishPending();
    },
    [publishPending],
  );
  /** 某会话的当前归属（含软删项目，r2 P1-3）：落库行按 (chat_id, record_id) 与
   *  全量清单匹配；占位按 pending。拖拽载荷 / 菜单 expectedSource 的唯一出处。
   *  R3-P2-06：已确认归属（recordId 与当前行一致）优先于成员缓存——移动/编辑
   *  成功回执已落库但 project_list 刷新延迟或失败时，目录行不再回退旧快照
   *（提示条说 B、面板还显示 A 的分裂窗口）。 */
  const resolveChatSource = useCallback((chatId: string): number | null => {
    const chat = chatsRef.current.find((c) => c.chat_id === chatId);
    // R15-P2-01：chatsRef 可能保留旧回包行号；ask 状态内的历史最大行号作为
    // 同一身份来源的下限——否则项目成员（新行）匹配失败会错误回落到 Storage。
    const recordId =
      chat?.record_id === undefined
        ? undefined
        : Math.max(
            chat.record_id,
            askStateRef.current.chatRecordMax.get(chatId) ?? 0,
          );
    if (recordId !== undefined) {
      const confirmed = lastConfirmedSource.current.get(chatId);
      if (confirmed !== undefined && confirmed.recordId === recordId) {
        return confirmed.projectId;
      }
      for (const p of projectsRef.current) {
        if (p.members.some((m) => m.chat_id === chatId && m.record_id === recordId)) {
          return p.id;
        }
      }
      return null;
    }
    return pendingProjectRef.current.get(chatId)?.projectId ?? null;
  }, []);
  /** 会话代次查询（拖拽载荷凭据 / 弹窗占位草稿绑定用）。 */
  const chatEpochOf = useCallback(
    (chatId: string) => chatEpochLiveRef.current.get(chatId) ?? 0,
    [],
  );
  /** 归属版本缓存（R6-P1-01 + R9-P2-01）：Map 存储——chat_id 允许
   *  `toString`/`__proto__` 等原型名，普通对象读取会命中原型链。 */
  const membershipVersionsRef = useRef<Map<string, number>>(new Map());
  const refreshProjects = useCallback(async () => {
    const seq = ++refreshProjectsSeq.current;
    try {
      // 全量（含软删）：视图投影活跃子集；来源核对与设置页用全量（r2 P1-3）。
      // R7-P2-01：列表与归属版本表出自后端同一读快照（同一 IPC 回包）——分两次
      // 查询会组合出「旧列表 + 新版本」，让 pending 冻结出错误版本。
      const { projects: list, membershipVersions } = await api.projectList(true);
      if (seq === refreshProjectsSeq.current) {
        // R8-P1-01 容错 + R9-P2-01：只取自有数字属性转入 Map（缺字段退化为空表，
        // 缺失按 0 已是安全向），绝不把 undefined/原型链值带进冻结。
        membershipVersionsRef.current = parseMembershipVersions(membershipVersions);
      }
      if (seq === refreshProjectsSeq.current) {
        projectsRef.current = list;
        setProjects(list.filter((p) => p.deleted_at === null));
        // R3-P2-06 + R4-P2-01：已确认归属按新列表校准——与全量成员快照矛盾的
        // 确认条目清除（远端改动 / 编辑补偿之后的陈旧确认），归属判定回退成员
        // 缓存口径；后到的成功回执会重新登记。**按行身份匹配**：成员索引以
        // (chat_id, record_id) 为键，同键换代的重建行不算「同一归属」。
        const memberOf = new Map<string, { projectId: number; recordId: number }>();
        for (const p of list) {
          for (const m of p.members) {
            memberOf.set(m.chat_id, { projectId: p.id, recordId: m.record_id });
          }
        }
        for (const [chatId, confirmed] of [...lastConfirmedSource.current]) {
          const rowId = chatsRef.current.find((c) => c.chat_id === chatId)?.record_id;
          if (rowId === undefined || confirmed.recordId !== rowId) continue;
          const actual = memberOf.get(chatId);
          // 成员快照里的行身份必须与确认的行身份一致才可比较归属；否则按「无
          // 该行归属」处理（换代行不承载旧确认）。
          const actualProject =
            actual !== undefined && actual.recordId === confirmed.recordId
              ? actual.projectId
              : null;
          if (actualProject !== confirmed.projectId) {
            lastConfirmedSource.current.delete(chatId);
          }
        }
      }
    } catch {
      // 项目列表读失败不阻塞会话流；项目视图下次刷新再试。
    }
  }, []);
  const bumpChatEpoch = useCallback((chatId: string) => {
    chatEpoch.current.set(chatId, (chatEpoch.current.get(chatId) ?? 0) + 1);
    // 换代即解除墓碑：导入/恢复重建同键时，旧删除确认不再适用于新记录。删除类
    // 调用点在本调用之后补登墓碑（解除→补登，结果仍为已登记）。
    deletedChatIds.current.delete(chatId);
    // 换代同时清首发凭据（r4 末注）、提交结算结果（r5-2）与手动移动的已确认
    // 来源（r12）：旧代凭据/结果/来源不得放行或误判新代行的归属。
    receiptRowIds.current.delete(chatId);
    settledCommits.current.delete(chatId);
    lastConfirmedSource.current.delete(chatId);
    // 旧代的 ask 卡片/墓碑一并作废（codex r2 P3-04）：同键重建后旧提问不复活。
    // R4-P2-03：换代墙钟随调用传入（runtime 与 UI 同进程同钟）——注册于其前
    // 的旧问题（延迟事件/延迟快照）不得进入新代会话。
    suppressedStageIdsRef.current.delete(chatId);
    suppressedHiddenEntriesRef.current.delete(chatId);
    pendingReleasedStageIdsRef.current.delete(chatId);
    const generationBumpedAt = Date.now();
    setAskState((prev) => dropChatAsks(prev, chatId, generationBumpedAt));
    // 新记录必须重新装载：旧的转录、恢复标记、游标和在途快照全部作废。
    restoredChats.current.delete(chatId);
    snapshotLoading.current.delete(chatId);
    cursorByChat.current.delete(chatId);
    snapshotTokens.current.delete(chatId);
    draftByChat.current.delete(chatId);
    // 旧记录的向前翻页游标/代次/进行中标记同样作废（新记录必须重新装载快照）。
    oldestCursorByChat.current.delete(chatId);
    historyRecordIdByChat.current.delete(chatId);
    olderLoadingRef.current.delete(chatId);
    setHasOlderByChat((prev) => {
      if (!prev.has(chatId)) return prev;
      const next = new Map(prev);
      next.delete(chatId);
      return next;
    });
    setOlderLoadingByChat((prev) => {
      if (!prev.has(chatId)) return prev;
      const next = new Map(prev);
      next.delete(chatId);
      return next;
    });
    chatEpochLiveRef.current.set(chatId, (chatEpochLiveRef.current.get(chatId) ?? 0) + 1);
    // 打开中的菜单属于旧记录：即使 record id 未变（删除后重现），旧确认与旧占位快照也作废。
    setChatMenu((prev) => (prev && prev.chatId === chatId ? null : prev));
    // 新记录不能继承旧记录的本地占位标题 / 占位快照。提交关联标识同样失效：
    // 旧提交的迟到回执不再按「当前提交」结算忙碌态（isCurrentSubmission 失配）
    // ——所以旧代次设下的忙碌态在这里一并解除，否则换代先于拒绝回执时，
    // 恢复/重建的同键会话继承忙碌态。
    setBusyByChat((prev) => ({ ...prev, [chatId]: false }));
    busyOwnerRef.current.delete(chatId);
    pendingClientRef.current.delete(chatId);
    // 代次登记【保留】（P1-3）：迟到回执靠它识别跨代。只做容量裁剪防泄漏。
    delete localTitles.current[chatId];
    delete renameWasLocal.current[chatId];
    if (activeIdRef.current === chatId) {
      // 记录已删除/替换：当前编辑器里的私有草稿属于旧记录，不得带入新会话。
      chatDraftRef.current = "";
      setChatDraft("");
      setActiveRecordNonce((n) => n + 1);
    }
    setPendingAttachmentsByChat((prev) => {
      if (!prev.has(chatId)) return prev;
      const next = new Map(prev);
      next.delete(chatId);
      return next;
    });
    setEntriesByChat((prev) => {
      if (!prev.has(chatId)) return prev;
      const next = new Map(prev);
      next.delete(chatId);
      return next;
    });
    // 记录换代后排队的余项属于旧行：删除 / 同键重建 / 远端失效时一并清空——
    // 否则出队监听会把旧文本当新发送（无行主键的首发路径重建刚删的会话，或
    // 把旧文本投进同键新记录）。必须走 ref-first 更新（与入队/出队同一权威
    // 快照）：直接 setQueueByChat 会让下一次入队从旧 ref 恢复被清的桶。
    {
      const currentQ = queueByChatRef.current;
      if (currentQ.has(chatId)) {
        const nextQ = new Map(currentQ);
        nextQ.delete(chatId);
        queueByChatRef.current = nextQ;
        setQueueByChat(nextQ);
      }
    }
    seenChatIds.current.delete(chatId);
  }, []);

  /** 会话列表刷新串行化：每个调用都等到自己的请求完成；最新结果同步写入
   *  `chatsRef`（调用方随后立即读取也能看到），再发布 React 状态。 */
  const refreshQueue = useRef<Promise<ChatMeta[]>>(Promise.resolve([]));
  /** opts.throwOnError：查询失败时 reject（而不是静默回退旧列表）。调用方需要区分
   *  「刷新成功」与「回退」时用——队列里登记的始终是兜底版，不会毒化后续刷新。 */
  const refreshChats = useCallback((opts?: { throwOnError?: boolean }): Promise<ChatMeta[]> => {
    const run = refreshQueue.current.then(async () => {
      const backend = await api.chatList();
      // 后端已确认的会话不再是本地占位（标题此后以服务端为准）；批量清空补回的
      // 「已首发未落库」临时行同理——后端列出了它的正式行。
      backend.forEach((c) => {
        // 必须绑定原始行号，不能把在途旧回包的凭据套到下方校准后的新行。
        if (c.created_by && c.record_id !== undefined) {
          rememberCreation(c.chat_id, c.created_by, c.record_id);
        }
        localChatIds.current.delete(c.chat_id);
        pendingFirstSend.current.delete(c.chat_id);
        delete localTitles.current[c.chat_id];
      });
      // 同键重建检测：曾经消失又出现，或 record_id 直接变化，都推进代次。
      const prev = chatsRef.current;
      const prevById = new Map(prev.map((c) => [c.chat_id, c]));
      // R14-P2-02：列表回包可能早于最近一次换代（在途旧请求）。行身份单调
      // 不降——回包里比已确认值更小的 record_id 视为过期（rowid AUTOINCREMENT
      // 不复用），保留已确认值；其余字段仍取回包最新。这样 chatsRef / 列表 /
      // ask 身份三处同源，提交核对不会因旧回包误判「已换代」。
      const rows = backend.map((c) => {
        const old = prevById.get(c.chat_id);
        // R15-P2-01：单调下限同时取「上一份列表」与 ask 状态的历史最大行号——
        // 上一份列表暂时缺行（陈旧/部分回包/重载窗口）时，ask 侧确认过的
        // 更高行号仍是下限，避免 chatsRef/项目派生被旧回包压回旧代。
        const floor = Math.max(
          old?.record_id ?? 0,
          askStateRef.current.chatRecordMax.get(c.chat_id) ?? 0,
        );
        if (c.record_id !== undefined && floor > 0 && c.record_id < floor) {
          return { ...c, record_id: floor };
        }
        return c;
      });
      const ids = new Set(rows.map((c) => c.chat_id));
      for (const c of rows) {
        const old = prevById.get(c.chat_id);
        const replaced =
          old !== undefined &&
          old.record_id !== undefined &&
          c.record_id !== undefined &&
          old.record_id !== c.record_id;
        if (goneChatIds.current.has(c.chat_id) || replaced) {
          goneChatIds.current.delete(c.chat_id);
          bumpChatEpoch(c.chat_id);
          if (activeIdRef.current === c.chat_id) {
            // 正开着的会话被同键重建：旧草稿属于旧记录，清掉后重开。
            chatDraftRef.current = "";
            setChatDraft("");
            void openChat(c.chat_id, { keepForeground: true });
          }
        }
      }
      for (const id of seenChatIds.current) {
        if (!ids.has(id)) goneChatIds.current.add(id);
      }
      for (const id of ids) seenChatIds.current.add(id);
      // 后端只列出已有消息记录的会话；本地刚新建、尚未发首条消息的会话还没有记录，
      // 直接整体替换会让空新会话从侧栏消失——只保留仍是当前会话的本地占位。
      const locals = prev
        .filter(
          (c) =>
            !ids.has(c.chat_id) &&
            !c.archived &&
            // 常规本地占位只保留「仍是当前会话」的；批量清空补回的「已首发未落库」
            // 临时行不分会话与否都保留（有本批标记兜着，正式行出现时解除）。
            ((c.chat_id === activeIdRef.current && localChatIds.current.has(c.chat_id)) ||
              pendingFirstSend.current.has(c.chat_id)),
        )
        // 占位会话的**显式**标题以本地记账为准：在途回读比 React 提交先返回时，`prev`
        // 里还是旧标题，直接用会把用户刚改的名字覆盖回去。`null` 标记（用户清空）不覆盖。
        .map((c) => {
          const local = localTitles.current[c.chat_id];
          return typeof local === "string" ? { ...c, title: local } : c;
        });
      // 置顶优先，其余按最后修改时间倒序（本地占位永远是当前会话，参与同一排序）。
      const next = [...locals, ...rows].sort(
        (a, b) =>
          (b.pinned ? 1 : 0) - (a.pinned ? 1 : 0) || b.updated_at - a.updated_at,
      );
      chatsRef.current = next;
      setChats(next);
      // 会话行身份同步（R11-P2-01）：快照可能在 chats 列表之前到达（WebView
      // 重载），旧代 ask 会先入表——列表到达后按 record_id 补刀清掉，并让后续
      // 事件/快照都按当前行身份过滤。
      setAskState((prev) => reconcileChatRecordIds(prev, next));
      // 项目待归属扫描（设计 §5.8 / r1..r4 各轮）：ref-first 同步判定。
      // - 淘汰 A：占位被换代（导入/恢复/同键重建推进代次；bumpChatEpoch 同时清
      //   首发凭据）或已确认删除（墓碑）；
      // - 淘汰 B：键曾是落库行、现在不在列表也不再是本地占位（单删/全清等；
      //   /clear 对「从未落库占位」的残留为已接受的边界——占位本体在 /clear 后
      //   仍存活于 UI，保留其归属与之一致，r4 P2 收窄后不再按空列表整体误清）；
      // - 提交资格 = 本代首发凭据与回读行主键一致。
      //   在途标记 + 唯一令牌（r2 P1-2）：并发扫描不重复发 IPC，回执按令牌结算；
      //   job 带 ok 结算结果（r4-4）。成功出队；失败计数有界重试，3 次后放弃 +
      //   toast。提交来源预期 = null：新行的归属在提交前不可能被别人改写。
      const pendingMap = pendingProjectRef.current;
      const nextIds = new Set(next.map((c) => c.chat_id));
      for (const [chatId, entry] of [...pendingMap]) {
        const epoch = chatEpochLiveRef.current.get(chatId) ?? 0;
        if (epoch !== entry.epoch || deletedChatIds.current.has(chatId)) {
          pendingMap.delete(chatId);
          continue;
        }
        const chat = next.find((c) => c.chat_id === chatId);
        // 已确认消失的条目先淘汰（r9-P2-3）：在途跳过之前执行——/clear 后迟到
        // 回执前的窗口里，弹窗不得继续显示已删除的成员。
        if (
          (!chat || chat.record_id === undefined) &&
          seenChatIds.current.has(chatId) &&
          !nextIds.has(chatId) &&
          !localChatIds.current.has(chatId)
        ) {
          pendingMap.delete(chatId);
          receiptRowIds.current.delete(chatId);
          settledCommits.current.delete(chatId);
          continue;
        }
        if (entry.suspended) continue; // 事务窗口暂停（r11-P1）：调用方恢复或消费
        if (entry.inflight) continue; // 在途：回执按令牌结算（r2 P1-2）
        if (chat && chat.record_id !== undefined) {
          if (receiptRowIds.current.get(chatId) !== chat.record_id) continue;
          // 目标项目已软删（r17-P3-4）：静默暂停本行提交、不计失败——待归属
          // 保留，项目在 设置›项目管理 恢复后意图自动续跑；不拦会让提交连吃
          // PROJECT_GONE 烧完重试额度并弹错误提示。
          const targetProject = projectsRef.current.find((p) => p.id === entry.projectId);
          if (!targetProject || targetProject.deleted_at !== null) continue;
          const token = ++pendingTokenSeq.current;
          entry.inflight = true;
          entry.token = token;
          const rowId = chat.record_id;
          const epochAtScan = epoch;
          // 先创建本次提交的结算记录对象，成功/失败/等待方共享同一个（r5-1：
          // Map.get 在首提时是 undefined，then 里赋值会抛错、被记成失败）。
          const jobRecord: { token: number; ok?: boolean; job: Promise<void> } = {
            token,
            ok: undefined,
            job: null as unknown as Promise<void>,
          };
          jobRecord.job = api
            .projectSetMember(entry.projectId, chatId, rowId, null)
            .then(() => {
              // 迟到守卫（r6-1/r8-P2-3）：回调运行前已换代或行已确认消失
              //（/clear 等不发 bump 的删除）的结算结果不得写入。
              if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epochAtScan) return;
              if (goneChatIds.current.has(chatId)) return;
              jobRecord.ok = true;
              // 结算结果留存（r5-2）：补偿方按它判断「提交已写库」，不被
              // finally 的清理抹掉。
              settledCommits.current.set(chatId, {
                recordId: rowId,
                projectId: entry.projectId,
                ok: true,
                // P2-04（codex R5）：登记时冻结目录非空 = 带目录归属——失败结论
                // 供阅读器守卫区分「确认失败的带目录归属」与「正常无归属」。
                hasDir: entry.dirSnapshot !== null,
              });
              // R3-P2-06：提交回执同步写成员缓存 + 已确认归属——占位首次正式
              // 入组后目录行（resolveChatSource/nextWorkspaceDir）在下一次
              // project_list 回包前不丢归属（占位条目已出队，成员缓存再不补
              // 就只剩旧快照）；刷新失败也不再回退。
              lastConfirmedSource.current.set(chatId, { recordId: rowId, projectId: entry.projectId });
              projectsRef.current = projectsRef.current.map((p) => {
                const stripped = p.members.some((m) => m.chat_id === chatId)
                  ? { ...p, members: p.members.filter((m) => m.chat_id !== chatId) }
                  : p;
                return stripped.id === entry.projectId
                  ? {
                      ...stripped,
                      members: [
                        ...stripped.members,
                        { chat_id: chatId, record_id: rowId },
                      ],
                    }
                  : stripped;
              });
              setProjects(projectsRef.current.filter((p) => p.deleted_at === null));
              const cur = pendingMap.get(chatId);
              // 仍是本条意图（令牌一致）才出队（期间可能被手动移动/摘除替换）。
              if (cur && cur.token === token) {
                pendingMap.delete(chatId);
                publishPending();
                void refreshProjects();
              }
            })
            .catch((e) => {
              // 迟到守卫（r6-1/r8-P2-3）：与成功分支同一组复核。
              if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epochAtScan) return;
              if (goneChatIds.current.has(chatId)) return;
              jobRecord.ok = false;
              settledCommits.current.set(chatId, {
                recordId: rowId,
                projectId: entry.projectId,
                ok: false,
                hasDir: entry.dirSnapshot !== null,
              });
              const cur = pendingMap.get(chatId);
              if (!cur || cur.token !== token) return; // 旧回执不消费新意图
              cur.failures += 1;
              if (cur.failures >= 3) {
                pendingMap.delete(chatId);
                setErrorToast(`会话项目归属提交失败: ${String(e)}`);
              }
              publishPending();
            })
            .finally(() => {
              // in-flight 解除 + job 登记清理都按令牌比对（r3 P2）：失败解除后、
              // finally 运行前，下一次扫描可能已登记新 job——旧 finally 不误删。
              const cur = pendingMap.get(chatId);
              if (cur && cur.token === token) cur.inflight = false;
              const curJob = pendingCommitJobs.current.get(chatId);
              if (curJob && curJob.token === token) pendingCommitJobs.current.delete(chatId);
            });
          pendingCommitJobs.current.set(chatId, jobRecord);
          continue;
        }
      }
      // 凭据/结算的全量补扫（r7-P2-1）：已出队（无 pending 条目）或在途跳过的
      // 会话不在上面循环里——按同一口径独立清一遍，/clear 后旧登记不留到同键
      // 重现（在途迟到的结算回写服从「行消失即失效」，见下）。
      for (const chatId of [...receiptRowIds.current.keys()]) {
        if (
          seenChatIds.current.has(chatId) &&
          !nextIds.has(chatId) &&
          !localChatIds.current.has(chatId)
        ) {
          receiptRowIds.current.delete(chatId);
          settledCommits.current.delete(chatId);
          lastConfirmedSource.current.delete(chatId);
        }
      }
      for (const chatId of [...lastConfirmedSource.current.keys()]) {
        if (
          seenChatIds.current.has(chatId) &&
          !nextIds.has(chatId) &&
          !localChatIds.current.has(chatId)
        ) {
          lastConfirmedSource.current.delete(chatId);
        }
      }
      publishPending();
      // 项目列表与会话列表同源刷新（成员 join 需要同一时点的 chats）。
      void refreshProjects();
      return next;
    });
    const safe = run.catch(() => chatsRef.current);
    refreshQueue.current = safe;
    return opts?.throwOnError ? run : safe;
  }, [activeId, bumpChatEpoch, publishPending, refreshProjects, rememberCreation]);
  // ask 提交回调（空依赖 useCallback）用的最新刷新入口（R13-P2-03：身份未知时
  // 触发一次列表复核，不写终态墓碑）。
  const refreshChatsRef = useRef(refreshChats);
  refreshChatsRef.current = refreshChats;

  // 多端同步：会话列表的角标（仅本机 / 已同步 / 分支 / 正在别的设备上运行，按 chat_id）
  // 与「多端同步」栏目上的待处理事项数。没开同步时两者都很便宜：角标只扫「仅本机」标记，
  // 状态直接返回 off。
  const [syncMarks, setSyncMarks] = useState<Record<string, SyncSessionMark>>({});
  const [syncPending, setSyncPending] = useState(0);
  // 多端同步是不是开着：只对同步有意义的入口（「仅本机对话」）据此显示。
  const [syncOn, setSyncOn] = useState(false);
  const [syncPreferences, setSyncPreferences] = useState(false);
  useEffect(() => {
    if (!syncPreferences) return;
    return watchPreferences((prefs) => {
      const next = localStorage.getItem("rclaw_theme") as ThemeId | null;
      if (next && THEME_IDS.includes(next)) applyTheme(next);
      setChatFont(readStoredChatFont());
      setTitleScroll(readStoredTitleScroll());
      setSidebarCollapsed(localStorage.getItem("rclaw_sidebar") === "collapsed");
      setTaskPanelOpen(localStorage.getItem("rclaw_task_panel") !== "hidden");
      setLeftWidth(readStoredWidth("rclaw_sidebar_width", 288, LEFT_WIDTH_MIN, LEFT_WIDTH_MAX));
      setRightWidth(readStoredWidth("rclaw_task_width", 288, RIGHT_WIDTH_MIN, RIGHT_WIDTH_MAX));
      if (prefs) {
        setSlogans(prefs.slogans);
        setSloganInterval(prefs.interval_secs);
        setSloganIdx(0);
      }
    });
  }, [syncPreferences, applyTheme]);
  // 上一份角标的内容：每轮同步都会重新取一遍，内容没变就不换状态（不白白重渲染）。
  const syncMarksSig = useRef("");
  const loadSyncMarks = useCallback(async () => {
    try {
      const marks = await api.syncSessionMarks();
      const sig = JSON.stringify(marks);
      if (sig === syncMarksSig.current) return;
      syncMarksSig.current = sig;
      const byChat: Record<string, SyncSessionMark> = {};
      marks.forEach((mark) => {
        byChat[mark.chat_id] = mark;
      });
      setSyncMarks(byChat);
    } catch {
      // agent 未启动时静默。
    }
  }, []);
  const loadSyncPending = useCallback(async () => {
    try {
      const { status: sync, config } = await api.syncStatus();
      setSyncPreferences(sync.state !== "off" && !!config?.scopes.includes("preferences"));
      setSyncOn(sync.state !== "off");
      setSyncPending(sync.state === "off" ? 0 : sync.pending.length);
    } catch {
      // agent 未启动时静默。
    }
  }, []);

  // 思考消息流式合并：快照（「💭 思考中」前缀，轮末整段权威内容）覆盖当前思考块；
  // 流式增量（「💭\n」前缀，载荷为原始分片）追加进当前思考块；当前块不存在
  // （最后一条不是思考）时新建。切会话 / 用户消息 / 工具行都会开启新块。
  const THINKING_SNAPSHOT_PREFIX = "💭 思考中";
  const THINKING_DELTA_PREFIX = "💭\n";
  const mergeThinking = useCallback((chatId: string, content: string) => {
    const isSnapshot = content.startsWith(THINKING_SNAPSHOT_PREFIX);
    const delta = isSnapshot ? null : content.slice(THINKING_DELTA_PREFIX.length);
    // 空正文快照（「💭 思考中...」后没有思考文本）= 运行时的「清空」信号：
    // 权威 reasoning 为空但增量已流出（服务端中途撤回思考）。库里不会有
    // thinking 条目可与之对位，直播块必须删掉，否则残留孤儿块。
    const isClearSignal =
      isSnapshot && content.slice(THINKING_SNAPSHOT_PREFIX.length).trim() === "...";
    setEntriesByChat((prev) => {
      const existing = prev.get(chatId) ?? [];
      const last = existing[existing.length - 1];
      // 只并入未盖章的直播块：已盖上行 id 的思考块是库里的权威内容（恢复的历史、
      // 已入账的上一块），新 turn 的分片不得写进去——运行时注入的轮（收件箱 /
      // 通知）没有直播 user 条目隔开，末尾恰是上一块时就会撞上。
      if (last?.role === "thinking" && last.msgId === undefined) {
        if (isClearSignal) {
          return new Map(prev).set(chatId, existing.slice(0, -1));
        }
        const next = existing.slice();
        next[next.length - 1] = {
          ...last,
          content: delta === null ? content : last.content + delta,
        };
        return new Map(prev).set(chatId, next);
      }
      // 清空信号落空（末尾不是未盖章思考块）：无块可删，忽略，不凭空建块。
      if (isClearSignal) return prev;
      const initial = delta === null ? content : `💭 思考中...\n${delta}`;
      return new Map(prev).set(chatId, [
        ...existing,
        { id: next_entry_id++, ts: Date.now(), role: "thinking" as const, content: initial },
      ]);
    });
  }, []);

  // 把转录条目追加进指定会话（懒初始化空会话）。
  const appendEntries = useCallback(
    (chatId: string, items: Omit<Entry, "id">[]) => {
      setEntriesByChat((prev) => {
        const existing = prev.get(chatId) ?? [];
        const appended = items.map((item) => ({
          id: next_entry_id++,
          ts: Date.now(),
          ...item,
        }));
        return new Map(prev).set(chatId, [...existing, ...appended]);
      });
    },
    [],
  );

  // bus 上报的【正式】助手回复（非 intermediate）：turn_ended 的补充同步可能先把
  // 已落库的助手行并入视图，此时不能再追加无行 id 的直播副本——否则同一回复出现
  // 两条（直播副本还拿不到 msgId / modelInfo）。只与本轮「最新一条已盖章的最终
  // 助手」比同文：同轮先入账的过程文案（工具迭代行的随附说明，与 status 条目
  // 共享行 id）不是最终回复，不能把新的最终回复误吞；跨轮同文（如「好的」）也
  // 只认最后一条 user 之后的条目（2026-12-16 dsh r5 P1 / r6 P2 / r7 P2）。
  const appendBusFinalReply = useCallback((chatId: string, content: string) => {
    setEntriesByChat((prev) => {
      const existing = prev.get(chatId) ?? [];
      let lastUser = -1;
      for (let i = existing.length - 1; i >= 0; i--) {
        if (existing[i].role === "user") {
          lastUser = i;
          break;
        }
      }
      const start = lastUser >= 0 ? lastUser + 1 : 0;
      // 工具迭代行（同一行派生 status + assistant 两条）的随附说明不是最终回复。
      const toolRowIds = new Set<number>();
      for (const e of existing) {
        if (e.role === "status" && e.msgId !== undefined) toolRowIds.add(e.msgId);
      }
      let latest: Entry | null = null;
      for (let i = start; i < existing.length; i++) {
        const e = existing[i];
        if (e.role !== "assistant" || e.msgId === undefined || e.sendFailed) continue;
        if (toolRowIds.has(e.msgId)) continue;
        if (latest === null || e.msgId > (latest.msgId ?? -1)) latest = e;
      }
      if (latest && latest.content.trim() === content.trim()) {
        return prev;
      }
      return new Map(prev).set(chatId, [
        ...existing,
        { id: next_entry_id++, ts: Date.now(), role: "assistant" as const, content },
      ]);
    });
  }, []);

  // 已落库条目并入会话视图（行级增量的装配步），两阶段保证幂等与顺序：
  // 1) 按 (行 id, 角色) 去重（同一持久化行可产出 thinking/status/text 多个条目）；
  //    再把同角色同文的【未盖章】直播条目一对一原位盖上行 id——顺序与对象身份都
  //    不动，fork 菜单持有的条目引用因此拿到锚点。思考条目按归一化文本匹配、且
  //    只在「owner user 到下一条 user」的窗口内找（纯文本轮的孤儿思考块永不落库，
  //    跨轮同文不能错盖）；匹配不上就追加，宁偶有重复不错盖。
  // 2) 没有直播孪生的条目按 (行 id, 同行角色序) 插入——乱序到达的中插行不会落到
  //    最终回复之后，同行内保持 thinking → assistant → status。
  const applyCommitted = useCallback((chatId: string, rawItems: HistoryMsg[]) => {
    const hidden = suppressedStageIds(chatId);
    if (hidden) {
      const hiddenItems = rawItems.filter((item) => hidden.has(item.id));
      if (hiddenItems.length > 0) {
        // 被隐藏的阶段行保留为可恢复条目（codex R8 #51）：抑制集合收缩时插回。
        stashHiddenEntries(
          chatId,
          chatEpoch.current.get(chatId) ?? 0,
          hiddenItems.map(historyMsgToEntry),
        );
      }
    }
    const items = hidden ? rawItems.filter((item) => !hidden.has(item.id)) : rawItems;
    if (items.length === 0) return;
    // 条目在同行内的展示序：同一持久化行可产出 thinking/text/status 三种条目
    // （共享行 id），插入定位时按此序排同行先后——与直播顺序（思考 → 随附说明 →
    // 工具行）及后端 `history_entries` 一致。
    const roleRank = (role: Entry["role"]) =>
      role === "thinking" ? 0 : role === "assistant" ? 1 : role === "status" ? 2 : 0;
    setEntriesByChat((prev) => {
      const existing = prev.get(chatId) ?? [];
      const next = existing.slice();
      // 去重身份 = (行 id, 角色)：按行 id 去重会把同行的正文吞掉（thinking 入账后
      // 同 id 的 assistant 条目被跳过，正文丢失也拿不到分叉锚点）。
      const have = new Set(
        existing.flatMap((e) =>
          e.msgId === undefined ? [] : [`${e.msgId}:${e.role}`],
        ),
      );
      // 两阶段：先完成本批全部身份对位（盖章），再统一插入未匹配条目。单遍混合时
      // 「先到的 thinking 追加到尾部、后到的 assistant 原位盖章」会让同行顺序倒置
      // （thinking 排到正文后面）——对位完成后比较器才能看到同行已盖章条目。
      const ownerUserOf = (rowId: number) => {
        // 思考行必然晚于其 user 行落库：owner = 最后一条已盖章且行 id 更小的 user。
        // 只认已盖章的：未盖章 user 的行 id 未知，可能属于更晚的轮。
        for (let i = next.length - 1; i >= 0; i--) {
          const e = next[i];
          if (e.role === "user" && e.msgId !== undefined && e.msgId < rowId) return e.id;
        }
        return null;
      };
      // user 条目边界：已盖章 user 行行 id 已知、普通未盖章 user 条目是下一轮起点，
      // 都是硬边界。「立即」插队追加的直播 user 条目是软边界——插队前的 turn 仍可能
      // 在它之后追加直播条目（落库行 owner 仍是插队前 user 行 id），窗口不能在此截断；
      // 插队条目即使发送失败也从未落库，旧 turn 仍可能在其后继续产生直播条目，仍按
      // 软边界处理（2026-12-16 dsh r9 P1 / r10 P2）。
      const isHardUserBoundary = (e: Entry) =>
        e.role === "user" && (e.msgId !== undefined || !e.liveInterjection);
      const windowFor = (anchorId: number | null) => {
        // 窗口 = [owner user 之后, 下一条硬边界 user 之前)：双边界把跨轮同文的孤儿块
        // 和下一轮的直播块都排除在外；插队直播 user 软边界可被穿越。
        if (anchorId === null) return { from: 0, to: next.length };
        const at = next.findIndex((e) => e.id === anchorId);
        if (at < 0) return { from: 0, to: next.length };
        let to = next.length;
        for (let i = at + 1; i < next.length; i++) {
          if (isHardUserBoundary(next[i])) {
            to = i;
            break;
          }
        }
        return { from: at + 1, to };
      };
      // 没有直播孪生的 user 行（运行时注入的收件箱 / 通知行：用户并未亲手输入，直播
      // 侧只有它引出的思考 / 工具 / 回复）：窗口从它将落位之处——最后一条行 id 更小
      // 的已盖章条目之后——开到下一条硬边界 user 之前。该轮的直播条目全在这段里；
      // 思考块盖上章后，阶段二才会把这条 user 行插到它们前面（否则每轮都重复一份思考）。
      const windowAfterRow = (rowId: number) => {
        let from = 0;
        for (let i = next.length - 1; i >= 0; i--) {
          const id = next[i].msgId;
          if (id !== undefined && id < rowId) {
            from = i + 1;
            break;
          }
        }
        let to = next.length;
        for (let i = from; i < next.length; i++) {
          if (isHardUserBoundary(next[i])) {
            to = i;
            break;
          }
        }
        return { from, to };
      };
      // 阶段一：身份对位（盖章）。每个派生条目按自己的 owner_user_id 归到本轮
      // user 行窗口：本批/往批已有 user 锚点直接用；user 行未对位到直播条目
      //（运行时注入的收件箱 / 通知轮无直播 user 条目）退回「owner 行落位处之后
      // 到下一条硬边界 user」。空白正文的纯附件轮由后端产出 `[附件] name` user
      // 行（与直播展示文案同源），不再需要按段猜锚点；不再用「最后一条 user」
      // 全列表兜底（2026-12-16 dsh r7 P1 / r11 P2）。
      let anchorWindow: { from: number; to: number } | null = null;
      const windowOfOwner = (rowId: number) => {
        const anchor = ownerUserOf(rowId);
        return anchor === null ? { from: 0, to: 0 } : windowFor(anchor);
      };
      const ownerWindows = new Map<number, { from: number; to: number }>();
      // 行级匹配谓词（与旧实现同一口径）：thinking 按归一化文本；status 先按调用
      // id 序列（同名工具连续两批也不会错盖）再退回文案；assistant 去空白同文。
      const findTwinInWindow = (
        m: HistoryMsg,
        committedTools: ToolCallView[] | null,
        from: number,
        to: number,
      ): number => {
        if (from >= to) return -1;
        if (m.role === "thinking") {
          const target = normalizeThinkingText(m.content);
          return next.findIndex(
            (e, i) =>
              i >= from &&
              i < to &&
              e.msgId === undefined &&
              !e.sendFailed &&
              !e.unsaved &&
              e.role === "thinking" &&
              normalizeThinkingText(e.content) === target,
          );
        }
        if (committedTools) {
          const candidate = (e: Entry, i: number) =>
            i >= from &&
            i < to &&
            e.msgId === undefined &&
            !e.unsaved &&
            e.role === "status" &&
            !!e.tools?.some((t) => isUnsettled(t.status));
          let idx = next.findIndex(
            (e, i) => candidate(e, i) && sameToolBatch(e.tools, committedTools),
          );
          if (idx < 0) {
            idx = next.findIndex(
              (e, i) => candidate(e, i) && e.content.trim() === m.content.trim(),
            );
          }
          return idx;
        }
        if (m.role === "assistant") {
          return next.findIndex(
            (e, i) =>
              i >= from &&
              i < to &&
              e.msgId === undefined &&
              !e.sendFailed &&
              !e.unsaved &&
              e.role === "assistant" &&
              e.content.trim() === m.content.trim(),
          );
        }
        return next.findIndex(
          (e, i) =>
            i >= from &&
            i < to &&
            e.msgId === undefined &&
            !e.sendFailed &&
            !e.unsaved &&
            e.role === m.role &&
            e.content.trim() === m.content.trim(),
        );
      };
      const ownerWindow = (
        m: HistoryMsg,
        _committedTools: ToolCallView[] | null,
      ): { from: number; to: number } => {
        const owner = m.owner_user_id;
        if (owner === undefined) {
          // 兼容不带 owner 的旧条目：沿用批内锚点 / 行 id 回溯。
          return anchorWindow ?? windowOfOwner(m.id);
        }
        const cached = ownerWindows.get(owner);
        if (cached) return cached;
        // 已有该 owner user 行的条目（本批先对位的 user 行，或上一批已落位/盖章）。
        const anchor = next.findIndex((e) => e.role === "user" && e.msgId === owner);
        if (anchor >= 0) {
          const win = windowFor(next[anchor].id);
          ownerWindows.set(owner, win);
          return win;
        }
        // owner user 行本批未对位到直播条目（运行时注入 / 无直播孪生，user 行
        // 阶段二才插入）：用其落位处之后的窗口；不缓存失败结果，后续条目重新
        // 计算（窗口只依赖已盖章行 id，结果一致）。
        return windowAfterRow(owner);
      };
      const ordered = items
        .slice()
        .sort((a, b) => a.id - b.id || roleRank(a.role) - roleRank(b.role));
      const unmatched: Array<{ m: HistoryMsg; rank: number }> = [];
      for (const m of ordered) {
        const key = `${m.id}:${m.role}`;
        if (have.has(key)) {
          // 结束事件已当场盖章的工具行：库里的侧表事实（成败 / 耗时 / skill）仍并入，
          // 错过结束事件时「仍在运行」的调用由此收口。
          if (m.role === "status" && m.tool_calls) {
            const at = next.findIndex((e) => e.msgId === m.id && e.role === "status");
            if (at >= 0 && next[at].tools) {
              next[at] = {
                ...next[at],
                tools: mergeCommitted(next[at].tools, viewsFromSummary(m.tool_calls)),
              };
            }
          }
          // 已盖章的助手行也补模型信息：直播条目先被某个增量批盖了行 id、而那次
          // 增量批还没带 model_info（元数据与消息同事务，理论上不发生；防御旧
          // 数据 / 部分失败），后续增量批带上了就并入。
          if (m.role === "assistant" && m.model_info) {
            const at = next.findIndex(
              (e) => e.msgId === m.id && e.role === "assistant" && !e.modelInfo,
            );
            if (at >= 0) next[at] = { ...next[at], modelInfo: m.model_info };
          }
          continue;
        }
        let idx = -1;
        const committedTools = m.role === "status" && m.tool_calls ? viewsFromSummary(m.tool_calls) : null;
        if (m.role === "user") {
          // user 行按正文对位（直播条目文案 = 用户输入 / 附件展示行）。
          idx = next.findIndex(
            (e) =>
              e.msgId === undefined &&
              !e.sendFailed &&
              !e.unsaved &&
              e.role === m.role &&
              userEntryMatches(e.content, m.content),
          );
        } else {
          // 派生条目与思考 / 工具 / 最终回复同一窗口：窗口 = [owner user 之后,
          // 下一条 user 之前)。
          const win = ownerWindow(m, committedTools);
          idx = findTwinInWindow(m, committedTools, win.from, win.to);
        }
        if (idx >= 0) {
          next[idx] = committedTools
            ? { ...next[idx], msgId: m.id, tools: mergeCommitted(next[idx].tools, committedTools) }
            : {
                ...next[idx],
                msgId: m.id,
                // 模型信息随行 id 盖章：直播条目在 turn 收尾的增量批里补上
                // 「这条回复出自哪个模型」。
                ...(m.model_info ? { modelInfo: m.model_info } : {}),
              };
        }
        if (m.role === "user") {
          anchorWindow = idx >= 0 ? windowFor(next[idx].id) : windowAfterRow(m.id);
          // 只缓存已对位到直播 user 条目的窗口；未对位（运行时注入行 / 附件消息
          // 正文与直播展示不同）交给派生条目的 ownerWindow 再按直播段找锚点。
          if (idx >= 0) ownerWindows.set(m.id, anchorWindow);
        }
        if (idx < 0) {
          unmatched.push({ m, rank: roleRank(m.role) });
        }
        have.add(key);
      }
      // 阶段二：统一定位插入。按 (行 id, 同行角色序) 全序比较——乱序行落在第一个
      // 更大行 id 之前，同行内保持 thinking → assistant → status。
      for (const { m, rank } of unmatched) {
        const pos = next.findIndex(
          (e) =>
            e.msgId !== undefined &&
            (e.msgId > m.id || (e.msgId === m.id && roleRank(e.role) > rank)),
        );
        const entry: Entry = {
          id: next_entry_id++,
          ts: historyEntryTs(m.ts),
          role: m.role,
          content: m.content,
          msgId: m.id,
          ...(m.tool_calls ? { tools: viewsFromSummary(m.tool_calls) } : {}),
          ...(m.model_info ? { modelInfo: m.model_info } : {}),
        };
        if (pos >= 0) next.splice(pos, 0, entry);
        else next.push(entry);
      }
      return new Map(prev).set(chatId, next);
    });
  }, [suppressedStageIds, stashHiddenEntries]);

  // turn 收口（最终回复 / 取消确认 / 发送失败）：该会话仍标「进行中」的工具调用改为
  // 「已中断」——取消 / 持久化失败的批次没有结束事件，不能让齿轮一直转。
  const settleRunningTools = useCallback((chatId: string) => {
    setEntriesByChat((prev) => {
      const existing = prev.get(chatId);
      if (!existing?.some((e) => e.tools?.some((t) => t.status === "running"))) return prev;
      return new Map(prev).set(
        chatId,
        existing.map((e) =>
          e.tools ? { ...e, tools: settleInterrupted(e.tools) } : e,
        ),
      );
    });
  }, []);

  // 运行时工具调用直播：开始 → 追加一条带结构化调用列表的 status 条目（文案与库回放
  // 逐字一致，增量批按它对位盖章）；结束 → 按迭代号 + 调用 id 序列找到该条目，写入
  // 成败 / 预览 / 耗时，并用落库行 id 当场盖章（展开即可懒加载全文）。
  // ask_user 应答提交（卡片 → api.askUserResolve）：成功即乐观收口（Settled
  // 广播事件兜底去重）；失败（校验/过期）由卡片展示错误，条目保留可重试。
  const handleAskSubmit = useCallback(
    async (questionId: string, chatId: string, answers: AskAnswer[]) => {
      try {
        // R11-P2-01 + R12-P2-01 + R14-P2-02/03：提交前核对行身份。卡片条目的
        // record_id 是提问注册时的会话行；展示中的卡片本应已被 reconcile 确认与
        // 当前行一致。**禁止用条目自身携带的旧 ID 代替未经确认的当前身份**；
        // 也无法区分「列表旧于卡片」与「卡片旧」时一律不写终态墓碑——只有确认
        // 存在更新的一代、或后端权威核对确认失效，才允许本地收口。
        const item = askStateRef.current.map[questionId];
        if (item === undefined) {
          // 卡片已不在可见集合（身份待确认/已撤回）：复核列表，不提交。
          void refreshChatsRef.current({ throwOnError: true }).catch(() => {});
          setErrorToast("提问状态待确认，请稍后重试");
          return;
        }
        const itemRecordId = item.record_id ?? null;
        // R15-P2-01：当前身份取「列表行号」与「ask 历史最大行号」的较大者——
        // 与 refreshChats 的 rows floor、项目派生同一口径；旧回包不得让有效卡片
        // 变成「可见但不可提交」。
        const rowRecordId = chatsRef.current.find((c) => c.chat_id === chatId)?.record_id;
        const currentRecordId =
          rowRecordId === undefined
            ? undefined
            : Math.max(rowRecordId, askStateRef.current.chatRecordMax.get(chatId) ?? 0);
        if (itemRecordId !== null) {
          if (currentRecordId === undefined) {
            // R13-P2-03：行身份未知时**不写终态墓碑**（问题在 runtime 仍有效）——
            // 触发一次列表复核，卡片会在确认后恢复或按新代隐藏；本次点击不提交。
            void refreshChatsRef.current({ throwOnError: true }).catch(() => {});
            setErrorToast("会话记录尚未确认，请稍后重试");
            return;
          }
          if (currentRecordId !== itemRecordId) {
            if (currentRecordId > itemRecordId) {
              // 当前行号更大 = 确认已换代（rowid 单调不复用）：卡片属于旧代，收口。
              setAskState((prev) => settleAskLocal(prev, questionId));
              setErrorToast("该提问所属的会话记录已换代，已失效");
            } else {
              // 当前列表比卡片旧（在途旧回包）：不判定旧代、不写墓碑，复核列表。
              void refreshChatsRef.current({ throwOnError: true }).catch(() => {});
              setErrorToast("会话列表正在刷新，请稍后重试");
            }
            return;
          }
        }
        const result = await api.askUserResolve(
          questionId,
          chatId,
          currentRecordId ?? null,
          answers,
        );
        if (result.status === "ok" || result.status === "already_answered") {
          // R5-P1-01：本地收口只删卡 + 墓碑，**不合成注册表序号**（合成
          // MAX_SAFE_INTEGER 会经换代水位复制到所有会话、永久拒收新问题）。
          setAskState((prev) => settleAskLocal(prev, questionId));
        } else {
          // expired / unknown（codex r1 P1-14 + R3-P3-02）：运行时已收口或条目
          // 不存在——把卡片收口并给出**按真实终态**的提示（RPC 与广播共用
          // askSettleNotice 口径）：迟到应答落在已取消/已中止的提问上不再误报
          // 超时，也不覆盖广播先到的正确提示。
          const terminal =
            result.status === "expired" ? (result.terminal ?? "expired") : "unknown";
          setAskState((prev) => settleAskLocal(prev, questionId));
          if (noteAskSettledOnce(questionId)) {
            showNotice(askSettleNotice(terminal));
          }
        }
      } catch (e) {
        const text = String(e);
        // 服务端权威核对判定旧代（R12-P2-01）：本地同步收口，避免卡片滞留。
        if (text.includes("已换代") || text.includes("会话记录不存在")) {
          setAskState((prev) => settleAskLocal(prev, questionId));
        }
        setErrorToast(`提交应答失败: ${text}`);
      }
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [],
  );

  const handleToolCalls = useCallback((event: ToolCallsEvent) => {
    const chatId = event.chat_id;
    // 形态兜底：事件只由桥按运行时结构发出，但这里的消费在 React 状态更新器里跑，
    // 形态不对抛错会卸掉整棵树；不合形的事件直接忽略（事实源在库，增量拉取会补）。
    if (typeof chatId !== "string" || typeof event.batch?.iter !== "number") return;
    // 元素级形态：两个阶段都按 `.id` 配对，元素不是带字符串 id 的对象同样会抛。
    const hasStringId = (x: unknown): boolean =>
      !!x && typeof x === "object" && typeof (x as { id?: unknown }).id === "string";
    if (event.phase === "begun") {
      if (!Array.isArray(event.batch.calls) || !event.batch.calls.every(hasStringId)) return;
      const views = viewsFromBegun(event.batch.calls);
      if (views.length === 0) return;
      setEntriesByChat((prev) =>
        new Map(prev).set(chatId, [
          ...(prev.get(chatId) ?? []),
          {
            id: next_entry_id++,
            ts: Date.now(),
            role: "status" as const,
            content: toolBatchLabel(views.map((v) => v.name)),
            tools: views,
            toolIter: event.batch.iter,
          },
        ]),
      );
      return;
    }
    const { batch } = event;
    if (
      event.phase !== "finished" ||
      !Array.isArray(batch.results) ||
      !batch.results.every(hasStringId) ||
      (batch.assistant_msg_id !== null && typeof batch.assistant_msg_id !== "number")
    ) {
      return;
    }
    setEntriesByChat((prev) => {
      const existing = prev.get(chatId) ?? [];
      // 从尾部找：同一迭代号在一个 turn 内唯一，跨 turn 复用时最近的那条才是本批。
      // 条目可能已被窗口恢复可见触发的增量批抢先盖章（落库与结束事件之间）：行 id
      // 相同的也算本批，结果预览照样并入。未盖章的只要还没定局就算——包括被收口
      // 推断为「已中断」的（取消确认先于结束事件到达 / 同会话另一轮回复先到），结束
      // 事件带来的是真实结果，不能因推断而被丢弃。
      let at = -1;
      for (let i = existing.length - 1; i >= 0; i--) {
        const e = existing[i];
        if (e.role !== "status" || !e.tools || e.toolIter !== batch.iter) continue;
        const stampedAsThis = batch.assistant_msg_id !== null && e.msgId === batch.assistant_msg_id;
        const unstampedUnsettled =
          e.msgId === undefined && e.tools.some((t) => isUnsettled(t.status));
        if (
          (stampedAsThis || unstampedUnsettled) &&
          batch.results.every((r) => e.tools!.some((t) => t.id === r.id))
        ) {
          at = i;
          break;
        }
      }
      if (at < 0) return prev;
      const next = existing.slice();
      next[at] = {
        ...next[at],
        tools: applyFinished(next[at].tools!, batch.results),
        ...(batch.assistant_msg_id !== null ? { msgId: batch.assistant_msg_id } : {}),
      };
      return new Map(prev).set(chatId, next);
    });
  }, []);

  // 行级增量拉取：把游标之后落库的行补进视图并回填锚点。turn 收尾 / 窗口恢复可见 /
  // fork 前兜底共用。两个竞态都在这里收口：
  // - 快照还在装（snapshotLoading）：不是丢弃触发——快照读库之后落库的行要等它落定
  //   后靠这里的增量补上（snapshotReady 在 openChat 成功/失败时都会解除）。
  // - 同会话在飞期间再触发 ≠ 已覆盖：那次请求可能已读过库，新提交的行不在其响应里。
  //   记一笔尾随重跑，作业收尾前从最新游标再读一轮，直到没有尾随触发为止。
  const resyncInflight = useRef<Record<string, Promise<void>>>({});
  const resyncPending = useRef<Record<string, boolean>>({});
  const snapshotReady = useRef<Map<string, Promise<void>>>(new Map());
  const openChatRef = useRef<
    ((chatId: string, opts?: { keepForeground?: boolean; preserveDraft?: boolean }) => unknown) | null
  >(null);
  /** 同键会话记录被删除/重建：整体作废旧记录作用域状态（代次、游标、旧页请求、
   *  已装转录与就绪闸门），避免旧转录和新快照合并。返回新代次。 */
  const resetRecordScopedChat = useCallback((chatId: string) => {
    // 复用统一换代路径：同步递增 chatEpoch + chatEpochLiveRef，并清理草稿、
    // 提交凭据/结算/忙碌态、队列、占位标题、快照标记与旧转录。
    bumpChatEpoch(chatId);
    const nextEpoch = chatEpoch.current.get(chatId) ?? 0;
    snapshotReady.current.delete(chatId);
    olderRequestTokensRef.current.delete(chatId);
    return nextEpoch;
  }, [bumpChatEpoch]);
  /** 记录替换后的历史恢复：仅当该会话仍是当前会话且代次未再变化时，在当前前台
   *  就地重载快照（keepForeground 不关闭设置，preserveDraft 不携带其他会话草稿）。 */
  const scheduleLocalHistoryRecovery = useCallback((chatId: string, epoch: number) => {
    window.setTimeout(() => {
      if (activeIdRef.current !== chatId) return;
      if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
      void openChatRef.current?.(chatId, {
        keepForeground: true,
        preserveDraft: true,
      });
    }, 0);
  }, []);
  const resyncChat = useCallback(
    (chatId: string): Promise<void> => {
      // 会话键 + 代次：同键重建后的新记录不能搭旧代次的在飞请求/尾随标记。
      const key = `${chatId}#${chatEpoch.current.get(chatId) ?? 0}`;
      const inflight = resyncInflight.current[key];
      if (inflight) {
        resyncPending.current[key] = true;
        return inflight;
      }
      const run = (async () => {
        for (;;) {
          resyncPending.current[key] = false;
          await snapshotReady.current.get(chatId);
          if (!restoredChats.current.has(chatId)) return;
          let after = cursorByChat.current.get(chatId) ?? 0;
          const epoch = chatEpoch.current.get(chatId) ?? 0;
          if (`${chatId}#${epoch}` !== key) return;
          for (let page = 0; ; page++) {
            if (page > 0 && page % 20 === 0) {
              // 长积压分批让出主线程，继续追到服务端游标见底。
              await new Promise<void>((resolve) => window.setTimeout(resolve, 0));
              if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
            }
            let delta: ChatHistoryDelta;
            try {
              delta = await api.chatHistorySince(
                chatId,
                after,
                historyRecordIdByChat.current.get(chatId) ?? null,
              );
            } catch (error) {
              // 旧代次的迟到错误不得重置已经恢复的新记录转录/队列。
              if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
              if (String(error).includes("会话记录已变化")) {
                const nextEpoch = resetRecordScopedChat(chatId);
                scheduleLocalHistoryRecovery(chatId, nextEpoch);
              }
              return; // agent 未启动等瞬时失败：下次收尾再补。
            }
            if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
            if (
              delta.record_id != null &&
              historyRecordIdByChat.current.get(chatId) != null &&
              delta.record_id !== historyRecordIdByChat.current.get(chatId)
            ) {
              // 增量响应属于另一条会话记录：清空旧记录状态并提升代次，让在途
              // 旧页/旧快照响应全部失效，再从干净快照恢复。
              const nextEpoch = resetRecordScopedChat(chatId);
              scheduleLocalHistoryRecovery(chatId, nextEpoch);
              return;
            }
            if (delta.record_id != null) {
              historyRecordIdByChat.current.set(chatId, delta.record_id);
            }
            cursorByChat.current.set(chatId, Math.max(after, delta.cursor));
            if (delta.suppressed_ids) {
              // suppressed_ids 是当前完整隐藏集合（codex R7 #38）：整集替换并
              // 撤回不再被抑制的行（无效引用历史遗留时恢复展示）。
              const previous = suppressedStageIdsRef.current.get(chatId);
              const previousHidden =
                previous && previous.epoch === epoch ? previous.ids : null;
              const hidden = new Set(delta.suppressed_ids);
              // 扩展：当前可见条目里将被新集合隐藏的先保留进 stash，之后收缩
              // 时可恢复（codex R8 #51）。
              const willHide = (entriesByChatRef.current.get(chatId) ?? []).filter(
                (entry) => entry.msgId !== undefined && hidden.has(entry.msgId),
              );
              if (willHide.length > 0) stashHiddenEntries(chatId, epoch, willHide);
              rememberSuppressedStages(chatId, delta.suppressed_ids, epoch);
              // 收缩：已过滤掉的旧阶段条目不再被抑制时从保留区取出，按行序插回。
              const restored: Entry[] = [];
              const restoredIds = previousHidden
                ? [...previousHidden].filter((id) => !hidden.has(id))
                : [];
              const stash = suppressedHiddenEntriesRef.current.get(chatId);
              const missingReleased: number[] = [];
              if (stash && stash.epoch === epoch && restoredIds.length > 0) {
                for (const id of restoredIds) {
                  const list = stash.byMsg.get(id);
                  if (list && list.length > 0) {
                    restored.push(...list);
                    stash.byMsg.delete(id);
                  } else {
                    missingReleased.push(id);
                  }
                }
              } else {
                missingReleased.push(...restoredIds);
              }
              // codex R10 #65：待回查的释放 id 持久保留到成功取回（失败保留，
              // 后续增量继续重试；成功批次移除，不再重发释放名单）。
              const pendingExisting = pendingReleasedStageIdsRef.current.get(chatId);
              const pendingBucket =
                pendingExisting && pendingExisting.epoch === epoch
                  ? pendingExisting
                  : { epoch, ids: new Set<number>() };
              for (const id of missingReleased) {
                if (!hidden.has(id)) pendingBucket.ids.add(id);
              }
              for (const id of [...pendingBucket.ids]) {
                if (hidden.has(id)) pendingBucket.ids.delete(id);
              }
              if (pendingBucket.ids.size > 0) {
                pendingReleasedStageIdsRef.current.set(chatId, pendingBucket);
                const recordId = historyRecordIdByChat.current.get(chatId) ?? null;
                if (recordId != null) {
                  const pendingIds = [...pendingBucket.ids].sort((a, b) => a - b);
                  // 每批 ≤512（后端上限 1024）：合法大批释放分批取回，避免一次
                  // 超限被拒。
                  for (let i = 0; i < pendingIds.length; i += 512) {
                    const batch = pendingIds.slice(i, i + 512);
                    try {
                      const released = await invoke<HistoryMsg[]>("goal_stage_released_rows", {
                        sessionRowId: recordId,
                        stageRowIds: batch,
                      });
                      if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
                      // codex R10 #66：同一 message id 可派生 thinking/assistant/
                      // tool-status 多条块；按 msgId+role 去重并保留全部块。
                      for (const row of released) {
                        if (hidden.has(row.id)) continue;
                        const exists = restored.some(
                          (entry) => entry.msgId === row.id && entry.role === row.role,
                        );
                        if (!exists) restored.push(historyMsgToEntry(row));
                      }
                      for (const id of batch) pendingBucket.ids.delete(id);
                    } catch {
                      if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
                      // 回查失败（会话已重建 / agent 未启动等）：保留 pending id
                      // 待后续增量重试；不阻塞本轮增量装配。
                      break;
                    }
                  }
                }
                if (pendingBucket.ids.size === 0) {
                  pendingReleasedStageIdsRef.current.delete(chatId);
                } else {
                  pendingReleasedStageIdsRef.current.set(chatId, pendingBucket);
                }
              } else if (pendingExisting) {
                pendingReleasedStageIdsRef.current.delete(chatId);
              }
              const releasedRoleRank = (role: Entry["role"]) =>
                role === "thinking" ? 0 : role === "assistant" ? 1 : role === "status" ? 2 : 0;
              restored.sort(
                (a, b) =>
                  (a.msgId ?? 0) - (b.msgId ?? 0) ||
                  releasedRoleRank(a.role) - releasedRoleRank(b.role),
              );
              if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
              setEntriesByChat((prev) => {
                const current = prev.get(chatId);
                if (!current) return prev;
                const filtered = current.filter(
                  (e) => e.msgId === undefined || !hidden.has(e.msgId),
                );
                if (restored.length === 0) {
                  if (filtered.length === current.length) return prev;
                  return new Map(prev).set(chatId, filtered);
                }
                const roleRank = (role: Entry["role"]) =>
                  role === "thinking" ? 0 : role === "assistant" ? 1 : role === "status" ? 2 : 0;
                const next = filtered.slice();
                const seen = new Set(
                  next
                    .filter((e) => e.msgId !== undefined)
                    .map((e) => `${e.msgId}:${e.role}`),
                );
                for (const entry of restored) {
                  if (entry.msgId === undefined) continue;
                  const key = `${entry.msgId}:${entry.role}`;
                  if (seen.has(key)) continue;
                  seen.add(key);
                  const pos = next.findIndex(
                    (e) =>
                      e.msgId !== undefined &&
                      (e.msgId > (entry.msgId ?? 0) ||
                        (e.msgId === entry.msgId && roleRank(e.role) > roleRank(entry.role))),
                  );
                  next.splice(pos < 0 ? next.length : pos, 0, entry);
                }
                return new Map(prev).set(chatId, next);
              });
            }
            if (delta.entries.length > 0) applyCommitted(chatId, delta.entries);
            if (!delta.more || delta.cursor <= after) break;
            after = delta.cursor;
          }
          if (!resyncPending.current[key]) return;
        }
      })();
      resyncInflight.current[key] = run;
      void run.finally(() => {
        delete resyncInflight.current[key];
        resyncPending.current[key] = false;
      });
      return run;
    },
    [
      applyCommitted,
      rememberSuppressedStages,
      resetRecordScopedChat,
      scheduleLocalHistoryRecovery,
      stashHiddenEntries,
    ],
  );

  // 由 get_status 结果推导界面状态（挂载查询与「启动中」轮询共用同一份逻辑）。
  const applyStatus = useCallback((s: Status) => {
    setStatus(s);
    setAgentState(
      s.agent_ready ? "ready" : s.wizard_needed ? "idle" : s.agent_error ? "error" : "starting",
    );
    if (s.agent_error) setAgentError(s.agent_error);
  }, []);

  useEffect(() => {
    void api.getStatus().then(applyStatus);
    const unAgent = api.onAgent((e: AgentEvent) => {
      // 导入期间由回执统一迁移界面：start_agent 在命令返回前就会发 ready/error，
      // 此时立即切状态/查 getStatus 会先卸载向导，或让向导 onDone 把 ready 又降回
      // starting。这里只留错误原因，状态交给 importRaw 回执与 onDone。
      if (importInFlightRef.current) {
        if (e.state === "error" && e.error) setAgentError(e.error);
        return;
      }
      setAgentState(e.state);
      if (e.error) setAgentError(e.error);
      if (e.state === "ready") {
        void api.getStatus().then(setStatus);
        void refreshChats();
      }
    });
    // bus 事件按 chat_id 路由；思考消息走流式合并（快照覆盖 / 增量追加），
    // 正式回复解除忙碌态。「🟢 Agent工作中...」不进转录——忙碌状态由侧栏指示点
    // 与消息流底部的执行中齿轮行承担。
    const unBus = api.onBus((payload) => {
      if (payload.intermediate && payload.content === "🟢 Agent工作中...") {
        return;
      }
      // 思考流（增量「💭\n…」/ 快照「💭 思考中...」）只由运行时以 intermediate 发出；
      // 正式回复不是 intermediate——模型恰好以 💭 开头的最终回复不能被并进思考块，
      // 否则这条回复既不显示为正文、也解除不了忙碌态。
      const thinking = payload.intermediate && isThinkingLine(payload.content);
      if (thinking) {
        mergeThinking(payload.chat_id, payload.content);
        return;
      }
      // 「正在调用工具(N):…」文本进度是外部通道口径；桌面 / APK 的工具调用由结构化
      // tool_calls 事件渲染成可展开的调用行，这里不再重复落一条文本状态条。
      // 状态行只认 intermediate（r9 D）：终局正文恰好以「正在调用工具(N)」开头时
      // 不再被本地过滤丢弃（正文消失、busy 卡住）。
      if (payload.intermediate && parseToolStatusLine(payload.content) !== null) {
        return;
      }
      // 状态行只认 intermediate（r8 P1）：🧩/🔧 开头的合法终局（工作流摘要、
      // 工具报告）此前被误判成状态条——忙碌态不解除、自动队列卡住。
      const statusEntry =
        payload.intermediate && isStatusLine(payload.content);
      // 仅 turn 的最终回复 / 收尾确认（非 intermediate 的普通消息）解除忙碌态：
      // 工具轮之间的过程文本（intermediate）不再误判为收尾——修复「调用 skill
      // 期间侧栏绿点、齿轮行消失」的问题。/cancel 的确认（「已请求停止当前任务。」）
      // 也走这里：被打断的批次先按「已中断」收口，取消清理补报的结束事件随后把
      // 真实的 aborted 事实并进去（库里的「（已停止当前任务）」确认只落库不出站）。
      // 带提交关联标识的拒绝回执（批量清空把消息拒了）只在它仍对应当前提交时才
      // 收尾——被拒的旧提交不清后到提交的忙碌态、不结算后到 turn 的工具；不匹配
      // 的按过程提示展示（正文仍可见）。
      // 忙碌态结算口径（r14 终版）：精确归属匹配 + **同代回退**。
      // - 精确匹配：终态 ref === busyOwner → 结算。
      // - 同代回退：ref 在 submissionEpochs 有登记且其代次 === 当前会话代次 →
      //   也结算。同代回退会误清同代后续提交（B）的运行中工具——这是 UI 显示
      //   误差（B 后续工具事件重建行），比 busy 悬挂/自动队列永久卡住好。
      // - 跨代回执：已在上方过滤 return。
      // - 无关联终态（cron/bot）：client_ref=null → 不结算 busy（并行不干扰）。
      const refEpoch =
        payload.client_ref != null
          ? submissionEpochs.current.get(payload.client_ref)
          : undefined;
      // 批量清空的异步拒绝回执（正文为运行时的固定清理提示文案）：终止状态按提交
      // 序号记下（补行合成据此排除当前提交）；已绑定的合成行同步解除并从侧栏移除。
      // 普通回复 / cancel 确认（同样带 client_ref）不受影响。
      // 只匹配过限结算的会话级拒绝文案（P1-2）：插队满的 intermediate 提示虽带
      // client_ref，但它是过程态——不得进入首发失败/占位清理。
      const isBulkReject = payload.content.startsWith("⏳ 系统正在执行清理");
      const rejectSeq = isBulkReject
        ? Number(payload.client_ref?.split("#").pop())
        : Number.NaN;
      // isBulkReject：会话级拒绝 = 该会话全部停放提交已过限结束。停放提交没有
      // turn → turn_begun/turn_ended 不会触发——拒绝回执是它们的唯一终态。
      // 按 client_ref 的提交代序判定：busyOwner 的 seq ≤ 回执 seq → 归属提交
      // 在拒绝批次内 → 清 busy/归属/工具。跨代旧回执不匹配。
      if (isBulkReject) {
        const ownerRef = busyOwnerRef.current.get(payload.chat_id);
        const ownerSeq = ownerRef != null
          ? Number(ownerRef.split("#").pop())
          : Number.NaN;
        const receiptSeq = Number(payload.client_ref?.split("#").pop());
        if (
          Number.isFinite(receiptSeq) &&
          Number.isFinite(ownerSeq) &&
          ownerSeq <= receiptSeq
        ) {
          setBusyByChat((prev) => ({ ...prev, [payload.chat_id]: false }));
          settleRunningTools(payload.chat_id);
          busyOwnerRef.current.delete(payload.chat_id);
        }
      }
      if (Number.isFinite(rejectSeq)) {
        // 终止序号只推进不回退（与 failPendingSend 同一口径）：停放队列里的旧
        // 提交过期时才送达拒绝回执，不得覆盖其后提交已记录的终止序号——否则
        // 补行合成会把当前提交已失败的占位重新复活。
        const prevFailed = failedFirstSendSeq.current.get(payload.chat_id);
        if (prevFailed === undefined || rejectSeq > prevFailed) {
          failedFirstSendSeq.current.set(payload.chat_id, rejectSeq);
        }
        if (pendingFirstSend.current.get(payload.chat_id) === rejectSeq) {
          pendingFirstSend.current.delete(payload.chat_id);
          setChats((prev) =>
            prev.filter(
              (c) => !(c.chat_id === payload.chat_id && c.record_id === undefined),
            ),
          );
        }
      }
      // 迟到回执不写转录（P1-3）：提交所属代次已换代（升格/删除/重建）的
      // 关联回执，不再把旧行的文本写进同键新行的转录。无登记（普通回复 /
      // 非关联提示）维持原行为。
      if (payload.client_ref != null) {
        const sentEpoch = submissionEpochs.current.get(payload.client_ref);
        if (
          sentEpoch !== undefined &&
          sentEpoch !== (chatEpochLiveRef.current.get(payload.chat_id) ?? 0)
        ) {
          return;
        }
      }
      // 跨代回执过滤（P1-3）之后才写转录：占位结算 → 代次过滤 → 写转录。
      // busy 结算由 turn_begun/turn_ended 权威事件负责，文本终态只做展示。
      if (!statusEntry && !payload.intermediate) {
        if (payload.persist_failed) {
          // 落库失败：保留内容并标记「未保存」；有 persist_key 时可幂等重试写入
          // （不重放模型/工具，docs/chat-history-replay.md）。
          const role = payload.persist_role === "user" ? "user" : "assistant";
          const persistKey = payload.persist_key ?? undefined;
          if (role === "assistant") {
            appendBusFinalReply(payload.chat_id, payload.content);
          } else {
            setErrorToast("消息未能保存到会话记录；内容已保留，可重试保存");
          }
          setEntriesByChat((prev) => {
            const existing = prev.get(payload.chat_id);
            if (!existing) return prev;
            const next = existing.slice();
            let idx = -1;
            if (role === "user") {
              if (payload.client_ref) {
                idx = next.findIndex(
                  (entry) => entry.role === "user" && entry.clientRef === payload.client_ref,
                );
              }
              if (idx < 0 && !payload.client_ref) {
                for (let i = next.length - 1; i >= 0; i--) {
                  if (next[i].role === "user" && !next[i].sendFailed && !next[i].unsaved) {
                    idx = i;
                    break;
                  }
                }
              }
            } else {
              // 助手失败只绑定到对应提交之后的助手条目；优先精确文本，其次本轮最新助手。
              let from = 0;
              if (payload.client_ref) {
                const userAt = next.findIndex(
                  (entry) => entry.role === "user" && entry.clientRef === payload.client_ref,
                );
                if (userAt >= 0) from = userAt + 1;
              }
              for (let i = next.length - 1; i >= from; i--) {
                if (
                  next[i].role === "assistant" &&
                  !next[i].sendFailed &&
                  !next[i].unsaved &&
                  next[i].content.trim() === payload.content.trim()
                ) {
                  idx = i;
                  break;
                }
              }
              if (idx < 0) {
                for (let i = next.length - 1; i >= from; i--) {
                  if (next[i].role === "assistant" && !next[i].sendFailed && !next[i].unsaved) {
                    idx = i;
                    break;
                  }
                }
              }
            }
            if (idx < 0) return prev;
            next[idx] = {
              ...next[idx],
              unsaved: true,
              ...(persistKey ? { persistKey } : {}),
            };
            return new Map(prev).set(payload.chat_id, next);
          });
        } else {
          // 正式回复走带已落库去重的追加：turn_ended 的补充同步可能先把同文已落库
          // 助手条目并入，不能再追加一条无行 id 的直播副本。
          appendBusFinalReply(payload.chat_id, payload.content);
        }
      } else {
        appendEntries(payload.chat_id, [
          {
            role: statusEntry ? "status" : "assistant",
            content: payload.content,
          },
        ]);
      }
      // 命令的唯一回执可能是 intermediate（运行中/cron 活跃时）：它就是该命令
      // 提交的终态。busy 归属匹配时结算（命令不启动 turn → 无 turn_ended 事件，
      // 回执是唯一收口点）。
      if (
        payload.intermediate &&
        payload.client_ref != null &&
        payload.client_ref === busyOwnerRef.current.get(payload.chat_id)
      ) {
        setBusyByChat((prev) => ({ ...prev, [payload.chat_id]: false }));
        busyOwnerRef.current.delete(payload.chat_id);
      }
      // turn 收尾时会话记录已落库（先 append 后 outbound）：按游标增量拉一轮，
      // 给本轮直播条目回填持久化行 id（fork 锚点）；错过的事件也在此时自愈。
      // 刷新/补读对无关联终态（bot 交接、cron）同样执行（r9 P2）：新收件箱回复
      // 也要及时出现在侧栏。忙碌结算按归属精确判定，与此解耦。
      if (!statusEntry && !payload.intermediate) {
        void resyncChat(payload.chat_id);
        void refreshChats();
        if (payload.chat_id === activeIdRef.current) usageRefreshRef.current?.();
      }
    });
    // turn_begun / turn_ended 权威事件（r12 架构收口）：busy 归属的**唯一结算机制**。
    // begun：运行时实际开轮（含残留重路由）→ 置 busy + 登记归属（仅非 cron 且有
    // client_ref 的提交）。ended：turn 结束 → 清 busy + 结算工具 + 清归属。
    // cron 的 begun/ended 不参与用户 busy（并行不干扰）。onBus 文本终态只做展示。
    const unTurnBegun = api.onTurnBegun((payload) => {
      if (payload.is_cron || payload.client_ref == null) return;
      setBusyByChat((prev) => ({ ...prev, [payload.chat_id]: true }));
      busyOwnerRef.current.set(payload.chat_id, payload.client_ref);
    });
    // 首条用户消息一落库就提交项目归属，不等长任务收尾。若列表先返回，
    // 立即发布行号，让侧栏在成员 IPC 完成前也能按同一行显示。
    const unSessionCreated = api.onTurnSessionCreated(({ chat_id, client_ref, record_id }) => {
      if (rememberCreation(chat_id, client_ref, record_id) && pendingProjectRef.current.has(chat_id)) {
        publishPending();
        void refreshChats();
      }
    });
    const unTurnEnded = api.onTurnEnded((payload) => {
      if (payload.is_cron) return;
      setBusyByChat((prev) => ({ ...prev, [payload.chat_id]: false }));
      settleRunningTools(payload.chat_id);
      busyOwnerRef.current.delete(payload.chat_id);
      // 取消确认行没有 bus 终态消息（/cancel 由路由层即时回执，不再重复 outbound）：
      // turn_ended 里补一次增量同步，确认行及其模型信息才能落到面板上（codex r1）。
      void resyncChat(payload.chat_id).catch(() => {});
      // 终局刷新也会补跑建行后尚未成功的归属提交。
      if (
        payload.client_ref != null &&
        submissionEpochs.current.get(payload.client_ref) ===
          (chatEpochLiveRef.current.get(payload.chat_id) ?? 0)
      ) {
        void refreshChats();
      }
    });
  const unTools = api.onToolCalls(handleToolCalls);
    // ask_user 事件（订阅先行）+ 快照合并（docs §3：先订阅后快照）。快照是替换式
    // 权威重建（P1-14）：拉取等待订阅注册完成后再发，避免「事件先注册、快照先返回」
    // 的顺序把刚登记的条目抹掉；agent 尚未启动的拒绝不静默——失败时由回前台路径重拉。
    //
    // R11-P2-03：订阅本身必须可重试。首次 onAskUser 失败后旧 Promise 永远处于
    // rejected 状态——若继续复用它，定时重试与回前台都无法重新建立订阅，也
    // 永远走不到快照拉取。失败时清空单飞 Promise，下一次退避/回前台重新订阅。
    let askDisposed = false;
    let askUnlisten: (() => void) | null = null;
    let askSubscribe: Promise<void> | null = null;
    const askTimers = new Set<ReturnType<typeof setTimeout>>();
    // R15-P3-01 + R16-P2-01：ask 链路的列表复核短窗合并——桥快照 / Pending /
    // 主动拉取可能同时触发；refreshChats 只串行、不去重。采用**尾缘合并**：
    // 窗口内到达的请求不丢弃，合并成一枚 trailing 定时器补发（首个刷新可能在
    // 第二个会话行建立前就读了列表，直接丢请求会让新卡片一直停在候选态）。
    let lastAskRefreshAt = 0;
    let askRefreshTimer: ReturnType<typeof setTimeout> | null = null;
    const requestAskRefresh = (): void => {
      const now = Date.now();
      const elapsed = now - lastAskRefreshAt;
      if (elapsed >= 300) {
        lastAskRefreshAt = now;
        void refreshChats({ throwOnError: false }).catch(() => {});
        return;
      }
      if (askRefreshTimer !== null) return;
      const timer = setTimeout(() => {
        askTimers.delete(timer);
        askRefreshTimer = null;
        if (askDisposed) return;
        lastAskRefreshAt = Date.now();
        void refreshChats({ throwOnError: false }).catch(() => {});
      }, 300 - elapsed);
      askRefreshTimer = timer;
      askTimers.add(timer);
    };
    const subscribeAsk = (): Promise<void> => {
      if (askDisposed) {
        // R12-P3-01：卸载后不得再发订阅请求（迟到的失败/成功都会复活重试链）。
        return Promise.reject(new Error("ask_user 订阅已卸载"));
      }
      if (askSubscribe) return askSubscribe;
      askSubscribe = api
        .onAskUser((event: AskUserEvent) => {
          // R13-P3-01：卸载后迟到的监听回调不得再更新状态/弹提示。
          if (askDisposed) return;
          // 桥侧对账快照（R3-P2-02）：事件流 Lagged / runtime 新装配时由桥推送完整
          // 快照——常驻前台的 UI 不再因丢包错过提问（等不到自然重拉）。
          if (event.kind === "snapshot") {
            setAskState((prev) => mergeAskSnapshot(prev, event.items, event.seq));
            // R12-P2-02/R13-P2-01：行身份相关条目需要一次列表复核来投影/确认
            // （快照先到、列表滞后是正常时序）。
            if (event.items.some((item) => item.record_id != null)) {
              requestAskRefresh();
            }
            return;
          }
          // 终态短反馈（codex r1 P2-07 + R4-P2-02）：每个 question_id 只提示一次
          //（RPC 路径与广播路径共用同一登记集）——对账快照后的滞后旧事件、重复
          // 终态（RPC 已提示过）不再重复弹条。
          if (event.kind === "settled") {
            if (noteAskSettledOnce(event.question_id)) {
              showNotice(askSettleNotice(event.terminal));
            }
            setAskState((prev) => applyAskEvent(prev, event));
            return;
          }
          setAskState((prev) => applyAskEvent(prev, event));
          if (event.record_id != null) {
            // 新登记的行身份提问：立即复核列表，尽量缩短「隐藏候选」窗口。
            requestAskRefresh();
          }
        })
        .then((fn) => {
          if (askDisposed) {
            // 卸载后才返回的订阅：立即注销，避免监听泄漏。
            try {
              fn();
            } catch {
              // 已卸载，忽略。
            }
            return;
          }
          askUnlisten = fn;
        })
        .catch((e) => {
          // 失败：允许后续调用重新订阅（单飞只约束并发成功/在途）。
          askSubscribe = null;
          throw e;
        });
      return askSubscribe;
    };
    // 快照拉取（订阅先行）：agent 未启动等瞬态失败按有限退避重试（R3-P2-02），
    // 仍失败留待回前台 / 桥侧 snapshot 事件兜底。重试同样重新走 subscribeAsk
    // （首次订阅失败也能在退避中恢复）。
    const pullAskSnapshot = (attempt = 0): void => {
      // R12-P3-01：卸载后不再拉取/更新状态/安排重试（timers 清理只覆盖已登记项）。
      if (askDisposed) return;
      subscribeAsk()
        .then(() => (askDisposed ? undefined : api.askUserPendingList()))
        .then((snapshot) => {
          if (askDisposed || snapshot === undefined) return;
          setAskState((prev) => mergeAskSnapshot(prev, snapshot.items, snapshot.seq));
          // R14-P2-01：主动拉取（挂载/回前台/重试成功）与桥推送走同一复核口径——
          // 快照含行身份条目或仍有待核对候选时，安排一次列表复核（合并去重），
          // 否则「快照先到、事件丢失」时卡片会一直隐藏到下一次无关刷新。
          if (
            snapshot.items.some((item) => item.record_id != null) ||
            Object.keys(askStateRef.current.parkedByRecord).length > 0
          ) {
            requestAskRefresh();
          }
        })
        .catch((e) => {
          if (askDisposed) return;
          if (attempt < 2) {
            const timer = setTimeout(() => {
              askTimers.delete(timer);
              pullAskSnapshot(attempt + 1);
            }, 1500 * (attempt + 1));
            askTimers.add(timer);
            return;
          }
          console.warn("ask_user 快照拉取失败（重试后仍失败）:", e);
        });
    };
    pullAskSnapshot();
    // 回前台补拉快照：WebView 重载 / 安卓 Activity 重建后恢复卡片与徽标；
    // 订阅失败时这里同样会重新订阅。
    const onAskVisible = () => {
      if (document.visibilityState !== "visible") return;
      pullAskSnapshot();
    };
    document.addEventListener("visibilitychange", onAskVisible);
    return () => {
      askDisposed = true;
      for (const timer of askTimers) clearTimeout(timer);
      askTimers.clear();
      unAgent.then((fn) => fn());
      unBus.then((fn) => fn());
      unTools.then((fn) => fn());
      unTurnBegun.then((fn) => fn());
      unSessionCreated.then((fn) => fn());
      unTurnEnded.then((fn) => fn());
      if (askUnlisten) {
        try {
          askUnlisten();
        } catch {
          // 已卸载，忽略。
        }
        askUnlisten = null;
      } else {
        // 订阅仍在途：then 分支按 askDisposed 自行注销。
        askSubscribe?.catch(() => {});
      }
      document.removeEventListener("visibilitychange", onAskVisible);
    };
  }, [appendEntries, appendBusFinalReply, mergeThinking, publishPending, refreshChats, rememberCreation, applyStatus, resyncChat, handleToolCalls, settleRunningTools]);

  // 窗口重新可见（移动端切回 / 桌面最小化恢复）时给当前会话增量补一轮：隐藏期间
  // 收尾的 turn、后台会话的 outbound 事件可能被系统丢弃，按游标续读自愈。
  useEffect(() => {
    // 多端同步：窗口回到前台时让引擎看一眼别的设备有没有新内容（距上次拉取不到 5 秒时
    // 引擎自己会跳过；没开同步时这个通知什么都不做）。只是通知，不等结果。
    const notifyFocus = () => {
      api.syncNotify("focus").catch(() => {});
    };
    const onVisible = () => {
      if (document.visibilityState !== "visible") return;
      void resyncChat(activeId);
      notifyFocus();
      // 项目待归属补跑（r6-P2-c）：凭据回读失败被静默吞掉后，恢复可见时补一次
      // 列表刷新——扫描凭据已持久登记，这里只需触发。
      if (pendingProjectRef.current.size > 0) void refreshChats();
    };
    document.addEventListener("visibilitychange", onVisible);
    // 桌面上窗口重新获得焦点时不一定有 visibilitychange（没最小化，只是被别的窗口盖住）。
    window.addEventListener("focus", notifyFocus);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("focus", notifyFocus);
    };
  }, [resyncChat, activeId, refreshChats]);

  // 「启动中」轮询兜底：agent ready/error 事件可能在事件监听器注册完成前发出
  // （首启动 webview 冷启动时窗口尤其窄），错过事件会永远停在启动动画。轮询
  // get_status 直到状态翻转（ready / error / 向导），由 agentState 变化自动停表。
  useEffect(() => {
    if (agentState !== "starting") return;
    const timer = setInterval(() => {
      void api.getStatus().then(applyStatus);
    }, 800);
    return () => clearInterval(timer);
  }, [agentState, applyStatus]);

  // 打开会话：内存没有转录时从持久化历史恢复（重启后会话历史仍在）。
  // 前景覆盖层/抽屉都在这里统一收起；目标校验与离开守卫由调用方（导航网关）负责。
  const openChat = useCallback(
    async (
      chatId: string,
      opts?: { keepForeground?: boolean; preserveDraft?: boolean },
    ) => {
      if (!opts?.keepForeground) {
        setSettings(null);
        setActivity(null);
        setRoomId(null);
        setDocBrowserOpen(false);
        setGroupCreateOpen(false);
        closeDrawer();
        // 前景导航已确立：撤销在途新建回执（codex r4 P2 App:2719 / r5 P2
        // App:1687）——重选同一会话/Bot revive 等待窗口不再漏过。
        // keepForeground 的后台刷新不算导航：撤销会让刚点击的新建只留下
        // 侧栏空会话、无法打开。
        multiCreatePendingRef.current = null;
      }
      setActiveId(chatId);
      // 会话边界草稿：把当前会话的草稿暂存，切到目标会话时恢复它自己的草稿。
      // 同一会话追加分享（preserveDraft）不能清掉上一批已放置的内容。
      if (!opts?.preserveDraft) {
        draftByChat.current.set(activeIdRef.current, chatDraftRef.current);
        setChatDraft(draftByChat.current.get(chatId) ?? "");
      }
      // 多端同步：打开会话时让引擎补一次拉取，并预取这个会话尾部引用的附件。只是通知，
      // 不等结果，不耽误打开；已经装载过的会话再次打开时也通知。
      api.syncNotify("open_session", chatId).catch(() => {});
      if (restoredChats.current.has(chatId) || snapshotLoading.current.has(chatId)) return;
      snapshotLoading.current.add(chatId);
      olderRequestTokensRef.current.delete(chatId);
      olderLoadingRef.current.delete(chatId);
      const token = ++snapshotTokenSeq.current;
      snapshotTokens.current.set(chatId, token);
      // 快照就绪闸门：装完（成功或失败都算解除）前到达的增量拉取在这里等，
      // 落定后从最新游标补读快照读库与安装之间落库的行。
      let resolveReady!: () => void;
      snapshotReady.current.set(
        chatId,
        new Promise((resolve) => {
          resolveReady = resolve;
        }),
      );
      setEntriesByChat((prev) => (prev.has(chatId) ? prev : new Map(prev).set(chatId, [])));
      const epochAtOpen = chatEpoch.current.get(chatId) ?? 0;
      try {
        // 快照装配：已落库条目是权威投影，整体重建；此后视图 = 快照 + 按游标续读
        // 的增量（resyncChat），不存在「数第 N 次出现」式的文本对位。
        const history = await api.chatHistory(chatId);
        if (
          (chatEpoch.current.get(chatId) ?? 0) !== epochAtOpen ||
          snapshotTokens.current.get(chatId) !== token
        ) {
          // 等待响应期间同键记录被删除/重建（或已有更新的快照请求）：旧响应不得
          // 回写，也不得清掉新请求的 loading；但本次请求自己的就绪闸门必须结算，
          // 否则等它的增量会永久挂起。
          if (snapshotTokens.current.get(chatId) === token)
            snapshotLoading.current.delete(chatId);
          resolveReady();
          return;
        }
        cursorByChat.current.set(chatId, history.cursor);
        oldestCursorByChat.current.set(chatId, history.oldest_id ?? 0);
        historyRecordIdByChat.current.set(chatId, history.record_id ?? null);
        setHasOlderByChat((prev) => {
          const next = new Map(prev);
          next.set(chatId, !!(history.has_older ?? history.truncated));
          return next;
        });
        setOlderLoadingByChat((prev) => {
          if (!prev.has(chatId)) return prev;
          const next = new Map(prev);
          next.delete(chatId);
          return next;
        });
        snapshotLoading.current.delete(chatId);
        restoredChats.current.add(chatId);
        resolveReady();
        // codex R10 #64：首屏快照与抑制集合原子返回——先用快照的 suppressed_ids
        // 初始化当前隐藏集合；这样聚合行在首个 delta 前消失时，收缩释放的旧行
        // 也能被识别并回查（此前 previousHidden 为空，释放 id 永不被取回）。
        const snapshotSuppressed =
          (history as unknown as { suppressed_ids?: number[] }).suppressed_ids ?? [];
        rememberSuppressedStages(chatId, snapshotSuppressed, epochAtOpen);
        const hiddenAtOpen = suppressedStageIds(chatId, epochAtOpen);
        if (hiddenAtOpen) {
          const hiddenMsgs = history.entries.filter((m) => hiddenAtOpen.has(m.id));
          if (hiddenMsgs.length > 0) {
            stashHiddenEntries(chatId, epochAtOpen, hiddenMsgs.map(historyMsgToEntry));
          }
        }
        setEntriesByChat((prev) => {
          const hidden = hiddenAtOpen;
          const committed: Entry[] = history.entries
            .filter((m) => !hidden || !hidden.has(m.id))
            .map((m) => ({
            id: next_entry_id++,
            role: m.role,
            content: m.content,
            msgId: m.id,
            ts: historyEntryTs(m.ts),
            ...(m.tool_calls ? { tools: viewsFromSummary(m.tool_calls) } : {}),
            ...(m.model_info ? { modelInfo: m.model_info } : {}),
          }));
          // 事件可能先于快照返回：每条快照条目一对一消费一条同角色同文的直播孪生
          // （成员资格判断会误伤重复文本——快照之后新发的乐观「继续」、永远无法从
          // 库里恢复的发送失败条目都会被整批错杀）。两边都按时间序，用前进指针从
          // 上次消费位继续找：跨轮同文的思考块不会被更早的孤儿直播块顶替消费。
          // 思考块比较走归一化（直播侧带「💭 思考中...」前缀/流式差异）；user 行
          // 允许带附件展示行的直播文案（与增量路径 userEntryMatches 同口径；纯附件
          // 轮后端同样产出 `[附件] name` user 行，这里直接对位消费）。
          // 没被消费的直播条目与思考块保留在尾部，等增量入账盖章。
          const live = [...(prev.get(chatId) ?? [])];
          let searchFrom = 0;
          for (const c of committed) {
            const rel = live.findIndex(
              (e, i) =>
                i >= searchFrom &&
                !e.sendFailed &&
                !e.unsaved &&
                e.role === c.role &&
                (c.role === "thinking"
                  ? normalizeThinkingText(e.content) === normalizeThinkingText(c.content)
                  : c.role === "user"
                    ? userEntryMatches(e.content, c.content)
                    : c.tools
                      ? sameToolBatch(e.tools, c.tools) || e.content.trim() === c.content.trim()
                      : e.content.trim() === c.content.trim()),
            );
            if (rel >= 0) {
              // 快照条目顶替直播孪生时沿用其条目 id（孪生随即移除，id 不会重复）：
              // 工具行的展开态按条目 id 记，用户展开着的行不因快照装配而收起。
              c.id = live[rel].id;
              // 工具行：直播侧已拿到的结果预览并入快照条目（库里只有成败 / 耗时）；
              // 迭代号也带上，晚于快照到达的结束事件仍能按 (迭代号, 行 id) 配到它。
              if (c.tools && live[rel].tools) {
                c.tools = mergeCommitted(live[rel].tools, c.tools);
                c.toolIter = live[rel].toolIter;
              }
              live.splice(rel, 1);
              searchFrom = rel;
            }
          }
          return new Map(prev).set(chatId, [...committed, ...live]);
        });
      } catch {
        // agent 未启动等瞬时失败：回滚加载标记，下次打开还能重试；
        // 否则该会话永远保持空转录。旧令牌的失败同样不能干扰新请求，但自己的
        // 就绪闸门必须结算。
        if (snapshotTokens.current.get(chatId) === token) snapshotLoading.current.delete(chatId);
        resolveReady();
      }
    },
    [rememberSuppressedStages, stashHiddenEntries],
  );

  openChatRef.current = openChat;

  // agent 就绪后拉取会话列表，并定位最近一个会话。
  useEffect(() => {
    if (agentState !== "ready") return;
    void refreshChats().then(() => {
      setChats((list) => {
        if (!list.some((c) => c.chat_id === activeId) && list.length > 0) {
          // 「最近一个」与侧栏的置顶优先排序无关——启动不该因为某个旧会话被
          // 置顶而打开它（见 mostRecentChat）。
          const latest = mostRecentChat(list);
          if (latest) void openChat(latest.chat_id);
        } else if (!restoredChats.current.has(activeId)) {
          // 初始定位到最近会话；列表为空（全新库）也要初始化默认会话——
          // 否则它的首批消息永远拿不到游标与 fork 锚点。
          void openChat(activeId);
        }
        return list;
      });
    });
    // 仅在就绪时执行一次。
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [agentState]);

  // 原型属性名防护（P1-8）：合法导入的会话 ID 可能是 `constructor` 这类原型
  // 属性名——普通对象下标读到继承函数会误判忙碌。忙表读数一律走本助手
  //（自有属性且严格 === true 才算忙）。
  const isBusyTrue = (map: Record<string, boolean>, chatId: string) =>
    Object.prototype.hasOwnProperty.call(map, chatId) && map[chatId] === true;
  const busyFor = (chatId: string) => isBusyTrue(busyByChat, chatId);

  // ask_user 派生：侧栏徽标集合 + 当前会话的面板条目（docs §5）。
  const pendingAskChats = useMemo(() => chatIdsWithPending(askState), [askState]);
  const activeAsks = useMemo(() => asksForChat(askState, activeId), [askState, activeId]);
  const askPanel =
    activeAsks.length > 0 ? (
      // 整组限高（P1-16）：多卡并存时提交/停止仍可达；卡内题组各自限高。
      <div className="max-h-[55dvh] space-y-2 overflow-y-auto px-3 pt-2">
        {activeAsks.map(({ questionId, item }) => (
          <AskUserCard
            key={questionId}
            questionId={questionId}
            chatId={item.chat_id}
            questions={item.questions}
            deadlineEpochMs={item.deadline_epoch_ms}
            onSubmit={handleAskSubmit}
          />
        ))}
      </div>
    ) : null;

  /** 当前会话下一轮的工作目录（docs/projects-directory-design.md v3 §7）：数据源
   *  = 配置值，不是轮级实测。口径与实际派发一致（codex r1 P1-10）：
   *  ① pending 冻结意图优先——下一轮 hint 携带的就是这个冻结值，面板不得显示
   *  实时项目里已改掉的新值；
   *  ② 已提交归属按实时 projects 计算，但排除软删项目（runtime 派生 JOIN 排除
   *  软删，面板同口径）；纯分组 / 无目录 / 不可用 → null（不显示）。 */
  /** 下一轮工作目录的唯一出处（codex r2 P1-04）：面板显示与发送 hint 共用。
   *  - pending 意图：目标项目必须仍活跃（不存在/软删 → null——派生查询按
   *    `deleted_at IS NULL` 排除软删，面板/发送同口径，不再「面板说 D、实际
   *    落存储区」）；冻结值**含 null**（纯分组就显示无目录，不被实时 dir 顶掉）。
   *  - 已提交归属：按实时 projects（同样排除软删）取配置值。 */
  const nextWorkspaceDir = useCallback(
    (chatId: string): string | null => {
      const entry = pendingForWorkspace(chatId);
      if (entry) {
        // R5-P2-01 + R7-P2-01：面板与发送同口径（workspaceHintOf 纯函数：
        // 挂起/目标失效/纯分组 → 不显示；目录与版本冻结在条目登记时刻）。
        const target = projectsRef.current.find((p) => p.id === entry.projectId);
        return nextWorkspaceDirOf(entry, !!target && target.deleted_at === null);
      }
      const source = resolveChatSource(chatId);
      if (source === null) return null;
      const project = projects.find((p) => p.id === source);
      if (!project || project.deleted_at !== null) return null;
      return project.dir ?? null;
    },
    [pendingForWorkspace, projects, resolveChatSource],
  );

  /** 发送路径的 hint：仅 pending 意图携带冻结快照；目标项目不活跃时不带
   *  （派生 None 且无 hint → Storage，与「软删回落」语义一致）。R3-P1-05：
   *  hint 成对携带目标项目 id——运行时消费前复核项目仍活跃，软删目标项目的
   *  在途消息不再落到原目录。 */
  const activeWorkspaceDir = useMemo(
    () => (activeId ? nextWorkspaceDir(activeId) : null),
    // resolveChatSource 还会读 chatsRef（随 chats 同步）与 askStateRef 的
    // chatRecordMax（ask 事件可独立推进）：这两者变化时必须重算，否则新代提问
    // 已到而列表未刷新的窗口里面板会滞留旧目录（codex 评审 P2）。
    [activeId, nextWorkspaceDir, pendingProjectByChat, chats, askState.chatRecordMax],
  );

  /** 已追加到界面、但还在等改名队列结算的待投递消息。停止（/cancel）时先撤销它们：
   *  此时后端还没有这条 turn，不撤销的话等待结束后仍会发出去。 */
  const pendingSends = useRef<Set<{ chatId: string; cancelled: boolean }>>(new Set());
  /** 每会话的发送序号：迟到的失败回执只能收拾**它自己**那一条（不能清掉之后新发送的
   *  忙碌态 / 工具结算）。 */
  // Map 存储（P2 原型名防护）：合法导入 ID `__proto__` 下普通对象赋值不落自有
  // 属性，提交关联会静默失联。
  const sendSeq = useRef<Map<string, number>>(new Map());
  /** 当前占有忙碌态的提交关联（chatId → client_ref）：终态回执只有与它一致才
   *  结算忙碌/工具（r8 P1）——cron 等无关联终态、换代后的旧终态、同代独立
   *  发送的终态都不再误清别人占下的忙碌态。 */
  const busyOwnerRef = useRef<Map<string, string>>(new Map());
  /** 每会话「当前提交」的关联标识：sendTo 提交时生成并随消息带给运行时；拒绝回执
   *  原样带回——前端只在标识与当前提交匹配时才解除忙碌态/结算工具（被拒的旧提交
   *  不清后到提交的状态）。 */
  const pendingClientRef = useRef<Map<string, string>>(new Map());
  /** 提交所属代次（client_ref → 发送时的会话记录代次）：迟到回执在写转录前
   *  核对（P1-3）——升格/删除/重建后的旧代次拒绝文本不写进同键新行的转录。
   *  换代时按 chat 前缀清空。 */
  const submissionEpochs = useRef<Map<string, number>>(new Map());
  // 不做容量裁剪（P1-3）：裁剪会淘汰仍可能收到回执的 client_ref——旧回执查不到
  // 登记就按「无登记」写进新代转录。每条 ~50B，按发送数线性增长可接受。

  /** 撤销某会话的在途待投递并请后端取消当前 turn（停止按钮与 typed `/cancel` 共用）。 */
  const cancelChat = useCallback((chatId: string) => {
    // 还在等改名队列结算、尚未投递的消息：后端此刻还没有这条 turn，/cancel 管不到它，
    // 必须先在本地撤销（等结算后不会再调用 api.send）。
    pendingSends.current.forEach((pending) => {
      if (pending.chatId === chatId) pending.cancelled = true;
    });
    // 停止已投递的任务（r9 P1）：取消确认不带 client_ref，若等运行时终态来结算，
    // busy 与归属会悬挂、自动队列卡住。用户显式停止即解除忙碌并结算运行中工具。
    if (isBusyTrue(busyByChatRef.current, chatId)) {
      setBusyByChat((prev) => ({ ...prev, [chatId]: false }));
      settleRunningTools(chatId);
      busyOwnerRef.current.delete(chatId);
    }
    void api.cancel(chatId).catch(() => {
      // 取消确认会以 bus 消息回来；这里静默。
    });
  }, []);

  /** 把一条发送中的用户消息标记为失败并撤掉忙碌态（发送异常 / 停止 / 记录换代共用）。 */
  const failPendingSend = useCallback(
    (chatId: string, entryId: number, note: string, seq: number, sendEpoch: number) => {
      // 失败提示的代次门（P1-3，sendEpoch 必传覆盖所有失败出口）：发送协程检测到
      // 换代后才失败时，提示文本不得写进同键新代的转录（本地追加绕过了 onBus 的
      // 代次过滤）。其余结算（占位序号、忙碌态、工具）照常——按 chatId/seq 口径，
      // 跨代安全。
      const epochCurrent = (chatEpochLiveRef.current.get(chatId) ?? 0) === sendEpoch;
      if (epochCurrent) {
        appendEntries(chatId, [{ role: "assistant", content: note }]);
      }
      setEntriesByChat((prev) =>
        new Map(prev).set(
          chatId,
          (prev.get(chatId) ?? []).map((existing) =>
            existing.id === entryId ? { ...existing, sendFailed: true } : existing,
          ),
        ),
      );
      // 首发没投出去：撤销批量清空对这条占位的跨刷新保留（合成临时行失去依据，
      // 下一次刷新不再兜底它）。终止序号只推进不回退——停止入口的确认可以先于
      // 旧发送的后端取消返回，#1 的迟到失败不得覆盖 #2 已记录的终止序号，也不得
      // 解除 #2 的占位绑定（解除仅在绑定序号等于本次失败序号时发生）。
      const prevFailed = failedFirstSendSeq.current.get(chatId);
      if (prevFailed === undefined || seq > prevFailed) {
        failedFirstSendSeq.current.set(chatId, seq);
      }
      if (pendingFirstSend.current.get(chatId) === seq) {
        pendingFirstSend.current.delete(chatId);
      }
      // 只有「最新一次发送」失败才撤忙碌态 / 结算工具：停止旧发送后用户可能已经发了新的，
      // 旧回执不能把新任务的停止按钮与队列出队状态一起清掉。
      // busy 只由「归属提交」的失败结算（r11 P1）：排队项 B 在 IPC 前失败时，
      // 归属仍是运行中的 A——只落失败提示与序号，不清 A 的忙碌/工具。
      // busy/工具只由「归属提交」的失败结算（r12 P1）：若归属已是后到的 B
      //（seq 更大），旧 A 的失败不得清 B 的忙碌/工具；反过来 A 是归属但 seq 被
      // B 推进时也必须结算——归属是唯一权威，序号只管占位账本。
      if (
        busyOwnerRef.current.get(chatId) === `${chatId}#${seq}` &&
        (chatEpochLiveRef.current.get(chatId) ?? 0) === sendEpoch
      ) {
        setBusyByChat((prev) => ({ ...prev, [chatId]: false }));
        settleRunningTools(chatId);
        busyOwnerRef.current.delete(chatId);
      }
    },
    [appendEntries, settleRunningTools],
  );

  /** 向指定会话发送消息（排队投递也走它——收尾时用户可能在别的会话/页面）。
   *  `bound`：队列投递传入的记录身份凭据——expectedRecordId 用入队时捕获的值
   *  （可能 undefined = 首发排队），不得从当前列表重取（列表可能已摘掉被删行，
   *  重取会让后端按无主键首发放行、重建刚删的会话）。 */
  const sendTo = useCallback(
    (
      chatId: string,
      content: string,
      attachments?: AttachmentInput[],
      expected?: SendExpectation,
      existingTicket?: string,
      clientSendId?: string,
      onSettled?: (accepted: boolean, held?: boolean) => void,
      bound?: { expectedRecordId?: number; queueItemId?: number },
    ) => {
      // 单次结算守卫（P1-1）：显式回执路径（暂缓/取消/代次失配）与 finally 的
      // 兜底回执只允许第一次生效——暂缓的 held 语义不得被兜底的 false 覆盖成
      // hold。
      let settled = false;
      const settle = (accepted: boolean, held?: boolean) => {
        if (settled) return;
        settled = true;
        onSettled?.(accepted, held);
      };
      // typed `/cancel`（精确匹配）等价于点停止：撤销该会话的在途待投递 + 请后端取消
      // 当前 turn，不走消息投递。`/cancellation` 之类的正文不算。
      if (isCancelCommand(content)) {
        cancelChat(chatId);
        // 队列派发也会走到这里（控制命令被排队的极端路径）：必须回报执，
        // 否则调用方会永远占着这一项（R18 P1-07）。
        settle(false);
        return;
      }
      const display = attachments?.length
        ? [content, ...attachments.map((a) => `[附件] ${a.name ?? a.rel_path}`)]
            .filter(Boolean)
            .join("\n")
        : content;
      // 忙碌中发送（排队「立即」插队 / 运行中本地命令）的 user 条目会先插到正在
      // 运行的 turn 中间：标记软边界，旧 turn 之后追加的直播条目（落库行 owner 仍是
      // 插队前 user 行）仍能匹配（dsh r9 P1）。
      const interjecting = isBusyTrue(busyByChatRef.current, chatId);
      const seq = (sendSeq.current.set(chatId, (sendSeq.current.get(chatId) ?? 0) + 1), sendSeq.current.get(chatId)!);
      const clientRef = `${chatId}#${seq}`;
      const userEntry: Entry = {
        id: next_entry_id++,
        role: "user",
        content: display,
        clientRef,
        ...(interjecting ? { liveInterjection: true } : {}),
      };
      appendEntries(chatId, [userEntry]);
      setBusyByChat((prev) => ({ ...prev, [chatId]: true }));
      // 首条消息发出时后端会话记录尚未落库，chat_list 扫不到：先本地补一个
      // 会话条目让侧栏立即显示（否则整个 turn 期间是「暂无会话」，直到收尾
      // 刷新才出现）。「+」新建的本地占位会话（标题还是「新对话」）则用首条
      // 消息更新缩略标题；已确认的会话条目不动。
      setChats((prev) => {
        if (!prev.some((c) => c.chat_id === chatId)) {
          return [
            {
              chat_id: chatId,
              title: deriveLocalTitle(content),
              updated_at: Date.now(),
              archived: false,
            },
            ...prev,
          ];
        }
        if (!localChatIds.current.has(chatId)) {
          return prev;
        }
        // 用户**显式**重命名过（localTitles 是 string，哪怕是「新对话」三个字）就不覆盖；
        // 只有从未改名（缺省）或清空过（null，恢复派生）时才用首条消息派生。
        if (typeof localTitles.current[chatId] === "string") return prev;
        // 后续消息也不改写首条消息派生的标题（与后端「首条消息派生」同规则）。
        return prev.map((c) =>
          c.chat_id === chatId && c.title === "新对话"
            ? { ...c, title: deriveLocalTitle(content), updated_at: Date.now() }
            : c,
        );
      });
      // 空会话的首条消息会创建会话行；若同一会话还有在途的重命名写入，先等它结算——
      // 否则「创建会话行」抢在「写标题 kv」之前，会让标题写入误判身份冲突（会话记录已变化）。
      // 循环到「此刻」仍无在途改名：提交等待后用户可能又发起了一次改名。
      const pending = { chatId, cancelled: false };
      pendingSends.current.add(pending);
      // 提交时的记录身份与代次：等待期间会话被删除/重建（同步合并）就不能再往旧身份投递。
      const epochAtSend = chatEpochLiveRef.current.get(chatId) ?? 0;
      // 本条提交的关联标识已随 userEntry 记录；被拒回执据此结算到对应提交。
      pendingClientRef.current.set(chatId, clientRef);
      // 忙碌态归属登记（r8 P1）：终态回执按它精确结算。只在【此前空闲】时登记——
      // 忙碌中并入运行中 turn 的插队（队列「立即」/本地命令）不改归属，A 的终态
      // 仍是结算依据；cron/旧代/同代独立发送的终态不再误清。
      if (!isBusyTrue(busyByChatRef.current, chatId)) {
        busyOwnerRef.current.set(chatId, clientRef);
      }
      submissionEpochs.current.set(clientRef, epochAtSend);
      // 队列出队要等 IPC 明确接收后才删项（R17 P1-07）：`accepted` 只在
      // `api.send` 成功返回后置真，失败/取消路径在 finally 里回报 false。
      let accepted = false;
      // 队列投递传入绑定身份（入队时捕获）：不得从当前列表重取——列表可能
      // 已摘掉被删行，重取会让后端按无主键首发放行、重建刚删的会话。
      const expectedRecordId =
        bound !== undefined
          ? bound.expectedRecordId
          : chatsRef.current.find((c) => c.chat_id === chatId)?.record_id;
      void (async () => {
        try {
          // 票据由点击方（Chat）在按下发送时签发并透传；这里绝不重复签票。
          const sendTicket = existingTicket;
          for (
            let tail = renameQueues.current.get(chatId);
            tail;
            tail = renameQueues.current.get(chatId)
          ) {
            await tail.catch(() => {});
          }
          if (pending.cancelled) {
            failPendingSend(
              chatId,
              userEntry.id,
              "已停止：这条消息尚未发送。",
              seq,
              epochAtSend,
            );
            return;
          }
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epochAtSend) {
            failPendingSend(
              chatId,
              userEntry.id,
              "发送已取消：会话记录已变化（消息未发送），请重新发送。",
              seq,
              epochAtSend,
            );
            return;
          }
          // 改名已结算：按最终三态补算占位标题——「清空自定义标题后立刻首发」时，
          // 提交那一刻看到的还是旧显式标题，派生要等这里才做。
          if (
            localChatIds.current.has(chatId) &&
            typeof localTitles.current[chatId] !== "string"
          ) {
            setChats((prev) =>
              prev.map((c) =>
                c.chat_id === chatId && c.title === "新对话"
                  ? { ...c, title: deriveLocalTitle(content), updated_at: Date.now() }
                  : c,
              ),
            );
          }
          // 无主键首发在【真正投递前】的最后复核：提交后要过改名队列等待 /
          // 同步 presend，等待期间记录可能已落库或正被整批删除——绑定的空主键
          // 不得原样放行（Rust 对空主键跳过行校验，普通 turn 写入会重建已删会话）。
          // 命运与最终复核同口径（P1-1）：墓碑 → 失效摘除；批删在途/曾见过缺行 →
          // 暂缓（settle(false, true)，出队方不标 hold，等重评）。
          let effectiveRecordId = expectedRecordId;
          if (effectiveRecordId === undefined) {
            effectiveRecordId = chatsRef.current.find(
              (c) => c.chat_id === chatId,
            )?.record_id;
            if (
              effectiveRecordId === undefined &&
              (bulkDeleteInFlightRef.current ||
                deletedChatIds.current.has(chatId) ||
                seenChatIds.current.has(chatId))
            ) {
              const stale = deletedChatIds.current.has(chatId);
              if (stale && bound?.queueItemId !== undefined) {
                removeQueued(chatId, bound.queueItemId);
              }
              failPendingSend(
                chatId,
                userEntry.id,
                stale
                  ? "会话记录已变化，这条排队消息已失效移除。"
                  : "会话正在被清理，这条消息已退回排队；稍后自动重试。",
                seq,
                epochAtSend,
              );
              settle(false, true);
              return;
            }
          }
          // 点击时签发的票据优先；没有票据的入口（转发等）才在此刻补签一次。
          // 本地控制命令（含 /compact）免票：分类在补签之前，阶段关闭/未登录也能用。
          const commandClass = await api.classifyMessage(content);
          const ticketFree =
            commandClass === "local_only" || commandClass === "compact";
          const issued =
            sendTicket || ticketFree
              ? null
              : await api.sendTicketIssue(
                  chatId,
                  content,
                  effectiveRecordId,
                  expected,
                  attachments,
                );
          const ticket = sendTicket ?? issued?.ticketId ?? null;
          const sendId = clientSendId ?? issued?.sendId ?? null;
          // 队列投递的最终复核（P1-1/A）：排队项在分类/补签等待期间被编辑或删除
          // （不再在队列里）→ 不发已删项的正文，按取消口径回执；被批量清空/
          // 墓碑/曾见过缺行拦下 → 按「暂缓」回给出队方（保留非 hold，等重评）。
          if (bound?.queueItemId !== undefined) {
            const stillQueued = (queueByChatRef.current.get(chatId) ?? []).some(
              (queued) => queued.id === bound.queueItemId,
            );
            if (!stillQueued) {
              failPendingSend(
                chatId,
                userEntry.id,
                "已停止：这条排队消息已被编辑或删除。",
                seq,
                epochAtSend,
              );
              settle(false);
              return;
            }
            if (effectiveRecordId === undefined) {
              effectiveRecordId = chatsRef.current.find(
                (c) => c.chat_id === chatId,
              )?.record_id;
              if (
                effectiveRecordId === undefined &&
                (bulkDeleteInFlightRef.current ||
                  deletedChatIds.current.has(chatId) ||
                  seenChatIds.current.has(chatId))
              ) {
                // 墓碑（已确认删除）= 项已死：失效移除；批删在途/曾见过缺行 =
                // 暂缓：保留非 hold，等 queueEvalTick 重评。两者都不再投递。
                const stale = deletedChatIds.current.has(chatId);
                if (stale && bound.queueItemId !== undefined) {
                  removeQueued(chatId, bound.queueItemId);
                }
                failPendingSend(
                  chatId,
                  userEntry.id,
                  stale
                    ? "会话记录已变化，这条排队消息已失效移除。"
                    : "会话正在被清理，这条消息已退回排队；稍后自动重试。",
                  seq,
                  epochAtSend,
                );
                settle(false, true);
                return;
              }
            }
          }
          // 最终 IPC 之前再核一次入队/点击时冻结的会话代次：分类与补签期间的
          // 删除/重建不能被这次发送悄悄跨过去（R19 P1-07）。
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epochAtSend) {
            failPendingSend(
              chatId,
              userEntry.id,
              "发送已取消：会话记录已变化（消息未发送），请重新发送。",
              seq,
              epochAtSend,
            );
            return;
          }
          // 最终 IPC 之前同时核对取消标记与代次（R20 P1-07）：分类/补签期间
          // 用户点了停止，就不能再把这条发出去。
          if (pending.cancelled) {
            failPendingSend(
              chatId,
              userEntry.id,
              "已停止：这条消息尚未发送。",
              seq,
              epochAtSend,
            );
            return;
          }
          // 项目工作目录 hint（docs/projects-directory-design.md v3 §3.2，codex r1
          // P1-07/P1-08 修订）：pending 分组意图存续期内每条 turn 消息都携带冻结
          // 目录——首轮结束到归属写库之间存在空窗（turn_ended 先清 busy，异步扫描
          // 才提交成员），「首次派发一次性消费」会让空窗里的排队第二轮静默落存储根。
          // 条目被消费（归属提交成功/移除/换目标重建）后自然停止携带，改走派生。
          // 本地控制命令（ticketFree）不开 turn 也不建行，不携带（纯读快照，无竞态）。
          const workspaceHint = ticketFree ? undefined : workspaceHintFor(chatId);
          await api.send(
            chatId,
            content,
            effectiveRecordId,
            attachments,
            expected,
            ticket,
            sendId,
            clientRef,
            workspaceHint?.dir,
            workspaceHint?.projectId,
            workspaceHint?.version,
          );
          accepted = true;
          // IPC 成功后补登记归属（r12 快扫 P1）：B 越过 A 最后安全点被重路由成
          // 独立 turn 时，busy 已由 A 的结束清空、B 开始时无事件补登记——在此
          // 确认「busy 为真但无归属」的窗口补上，防队首 C 提前出队。
          if (
            isBusyTrue(busyByChatRef.current, chatId) &&
            busyOwnerRef.current.get(chatId) === undefined
          ) {
            busyOwnerRef.current.set(chatId, clientRef);
          } else if (
            !isBusyTrue(busyByChatRef.current, chatId) &&
            busyOwnerRef.current.get(chatId) !== undefined
          ) {
            // A 结束后 B 被重路由为独立 turn（r13 P1）：busy 已由 A 的结束清空、
            // 归属还是 A 的残留——B 的 IPC 成功意味着 B 的 turn 即将启动，补登记。
            busyOwnerRef.current.set(chatId, clientRef);
          }
        } catch (e) {
          // 标记这条用户消息发送失败（未落库）：fork 锚点解析不得把它配到前面同文
          // 的旧消息上——空闲也不证明它已持久化。
          const message = String(e);
          const note = message.includes("已取消")
            ? "已停止：这条消息未发送。"
            : message.includes("会话记录已变化")
              ? "发送已取消：会话记录已变化（消息未发送），请重新发送。"
              : `发送失败：${message}`;
          failPendingSend(chatId, userEntry.id, note, seq, epochAtSend);
        } finally {
          pendingSends.current.delete(pending);
          settle(accepted);
        }
      })();
      void refreshChats();
    },
    // workspaceHintFor 在 sendTo 之前声明（deps 求值安全）：发送路径的 hint 出处。
    [appendEntries, cancelChat, failPendingSend, refreshChats, settleRunningTools, workspaceHintFor],
  );

  const handleSend = useCallback(
    (
      content: string,
      attachments?: AttachmentInput[],
      expected?: SendExpectation,
      sendTicket?: string,
      clientSendId?: string,
    ) => sendTo(activeId, content, attachments, expected, sendTicket, clientSendId),
    [activeId, sendTo],
  );

  // ---- 排队消息（第十二轮 · zcode 同款）----
  // 队列按会话分桶放在 App：Chat 随页面切换（工作区/设置面板）会整体卸载，组件内
  // state 会把排着队的文本一起丢掉；投递由下面的收尾监听统一驱动——某会话空闲且
  // 队非空就出队一条发送，人在哪个页面/会话都不影响。
  // Map 存储：合法导入的会话 ID 可能是原型属性名，普通对象读到继承函数会让
  // 排队分支误判非空并对函数调 .map。
  const [queueByChat, setQueueByChat] = useState<Map<string, QueueItem[]>>(new Map());
  // 队列的唯一权威快照：所有变更同步改 ref 再提交渲染（R20 P1-07）。render 阶段
  // 不再反写 ref——否则会把尚未渲染的追加用旧 state 覆盖掉。
  const queueByChatRef = useRef(queueByChat);
  const applyQueue = (next: Map<string, QueueItem[]>) => {
    queueByChatRef.current = next;
    setQueueByChat(next);
  };
  const queueIdRef = useRef(0);
  // 队列重评触发器：批量收尾（含 IPC 拒绝的 finally）复位闸门后踢一次出队
  // effect——此时队列/忙碌表/列表可能都没变，effect 依赖不会自然触发，闸门
  // 暂缓项会一直滞留。
  const [queueEvalTick, setQueueEvalTick] = useState(0);
  const enqueueQueued = useCallback(
    (
      chatId: string,
      text: string,
      attachments?: AttachmentInput[],
      expected?: SendExpectation,
      sendTicket?: string,
      clientSendId?: string,
    ) => {
      // 入队身份在第一处 await 之前冻结（R19 P1-07）：分类/补签期间会话可能
      // 被删除重建，晚采样会把旧材料挂到新 epoch 上。记录身份凭据 = 同步代次 +
      // 已知行主键（undefined = 首发排队）：出队与「立即」都凭它投递——代次不符
      // 即旧身份（记录已换代/删除）；行主键原样交后端复核，行已删即拒绝，
      // 不按无主键首发放行。
      const epochAtEnqueue = chatEpochLiveRef.current.get(chatId) ?? 0;
      const recordIdAtEnqueue = chatsRef.current.find(
        (c) => c.chat_id === chatId,
      )?.record_id;
      void (async () => {
        try {
          // 点击方已签票时直接入队；没有票据的入口才补签一次。
          const commandClass = await api.classifyMessage(text);
          const ticketFree =
            commandClass === "local_only" || commandClass === "compact";
          const issued =
            sendTicket || ticketFree
              ? null
              : await api.sendTicketIssue(
                  chatId,
                  text,
                  recordIdAtEnqueue,
                  expected,
                  attachments,
                );
          const ticket = sendTicket ?? issued?.ticketId;
          // 补签时同样使用服务端唯一 send_id（R19-11）：后续提交/预览/确认共用。
          const sendId = clientSendId ?? issued?.sendId;
          // 写回前重核代次（P0-3）：分类/补签等待期间记录换代（删除/重建）的
          // 话，这条入队的票据与期望身份已死——不得再落队（出队清扫会摘它，
          // 但它可能已排在旧队首，把同桶新代次的有效项连坐清掉）。代次重核与
          // 写回在同一同步块里（JS 单线程，中间无 await，与换代清桶原子交错）。
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epochAtEnqueue) {
            setErrorToast("会话记录已变化，这条排队消息未入队；请重新发送");
            return;
          }
          queueIdRef.current += 1;
          const item: QueueItem = {
            id: queueIdRef.current,
            text,
            attachments,
            expected,
            sendTicket: ticket,
            clientSendId: sendId,
            epoch: epochAtEnqueue,
            recordId: recordIdAtEnqueue,
          };
          const current = queueByChatRef.current;
          const next = new Map(current);
          next.set(chatId, [...(current.get(chatId) ?? []), item]);
          applyQueue(next);
        } catch (error) {
          setErrorToast(String(error));
        }
      })();
    },
    [],
  );
  const removeQueued = useCallback((chatId: string, id: number) => {
    // 先同步改 ref 再提交 React 快照（R19/R20 P1-07）：释放占用后下一次派发
    // 必须已经看到这次出队。
    const current = queueByChatRef.current;
    const next = new Map(current);
    next.set(chatId, (current.get(chatId) ?? []).filter((queued) => queued.id !== id));
    applyQueue(next);
  }, []);
  // 队列项的在途占用：自动出队与「立即发送」共用，防同一项被两边同时提交
  //（R15 P1-08）。按项 ID 记录，await 预检后仍以最新队列状态为准。
  const queueInflight = useRef<Set<number>>(new Set());
  /** 保留队列项但暂停自动重试（投递失败/需重新确认时；用户可「立即」重试或删除）。 */
  const holdQueued = useCallback((chatId: string, id: number) => {
    const current = queueByChatRef.current;
    const next = new Map(current);
    next.set(
      chatId,
      (current.get(chatId) ?? []).map((queued) =>
        queued.id === id ? { ...queued, hold: true } : queued,
      ),
    );
    applyQueue(next);
  }, []);
  const dispatchQueuedItem = useCallback(
    async (chatId: string, item: QueueItem, manual = false) => {
      if (queueInflight.current.has(item.id)) return;
      const current = (queueByChatRef.current.get(chatId) ?? []).find(
        (queued) => queued.id === item.id,
      );
      if (!current) return;
      // 自动路径只处理**真实队首**，且不碰失败保留项（R17 P1-07）：队首预检
      // 期间不能启动同会话后项的预检；「立即」由用户显式发起，可越过这两条。
      if (!manual) {
        const head = queueByChatRef.current.get(chatId)?.[0];
        if (!head || head.id !== item.id || head.hold) return;
      }
      // 占用必须在预检 await **之前**建立（R16 P1-07）：两次调用不能同时通过
      // status，自动/手动也不能各自提交同一项。
      queueInflight.current.add(item.id);
      const release = () => {
        queueInflight.current.delete(item.id);
      };
      // §4.5：出队前复用与点击时相同的只读外发预检；需要重新授权时**不投递**，
      // 队列项保留（用户可编辑/删除/回到会话重新发送）。
      try {
        const mediaSha = (current.attachments ?? []).map((entry) => entry.sha256 ?? "");
        const status = await api.webEgressStatus(
          chatId,
          current.text,
          mediaSha,
          current.sendTicket,
          current.clientSendId,
        );
        // busy 复核只限制自动路径：「立即」的语义就是插队并入当前 turn
        //（R17 P1-07，之前两条路径共用 busy 检查导致「立即」失效）。
        if (!manual && isBusyTrue(busyByChatRef.current, chatId)) {
          release();
          return;
        }
        if (status && status.state !== "already_authorized") {
          setErrorToast(
            status.state === "retry"
              ? "登录状态刚刚发生变化，排队消息暂未投递；请稍后重试或回到会话重新发送"
              : "该排队消息需要重新确认外发范围；请回到会话重新发送并确认（排队项已保留）",
          );
          holdQueued(chatId, item.id);
          release();
          return;
        }
      } catch (error) {
        setErrorToast(`外发预检失败，排队消息未投递: ${String(error)}`);
        holdQueued(chatId, item.id);
        release();
        return;
      }
      // await 期间被编辑/删除：不再投递。
      const stillQueued = (queueByChatRef.current.get(chatId) ?? []).some(
        (queued) => queued.id === item.id,
      );
      if (!stillQueued) {
        release();
        return;
      }
      // 入队时的会话记录代次必须仍是当前代次：等待期间会话被删除/重建后，
      // 这条消息的票据与期望身份都已失效（R18 P1-07）。bumpChatEpoch 在换代/
      // 删除时同步推进，头部核对即可代表整桶（桶内余项代次恒等于入队值）——
      // 旧身份余项按分支口径整桶作废移除（僵尸项不再滞留 UI）。
      const epochNow = chatEpochLiveRef.current.get(chatId) ?? 0;
      if (current.epoch !== undefined && current.epoch !== epochNow) {
        // 只摘失效代次的项（P0-3）：入队写回已重核代次，正常不会到这里；
        // 防御性清扫不再整桶连坐——同桶新代次的有效项继续可投。
        setErrorToast("会话记录已变化，排队消息未投递；请重新发送");
        const bucket = queueByChatRef.current.get(chatId) ?? [];
        for (const queued of bucket) {
          if ((queued.epoch ?? 0) !== epochNow) removeQueued(chatId, queued.id);
        }
        release();
        return;
      }
      // 暂缓/失效前置判定（P1-1）：无绑定项在写乐观消息**之前**先定性——
      // 批删在途 / 曾见过但当前缺行 = 暂缓（不提示、保留非 hold，批量闸门
      // 复位后的 queueEvalTick 会自动重评）；已确认删除墓碑 = 失效移除；
      // 列表已确认行主键 = 升级绑定后发送；从未出现过 = 真首发放行。
      // 先写乐观消息再被内部守卫拒绝会把「暂缓」误变成「失败 hold」，
      // 卡死自动重评。
      let boundRecordId = current.recordId;
      if (boundRecordId === undefined) {
        const listedRecordId = chatsRef.current.find(
          (c) => c.chat_id === chatId,
        )?.record_id;
        if (listedRecordId !== undefined) {
          boundRecordId = listedRecordId;
        } else if (deletedChatIds.current.has(chatId)) {
          removeQueued(chatId, item.id);
          setErrorToast("会话记录已变化，这条排队消息已失效移除");
          release();
          return;
        } else if (bulkDeleteInFlightRef.current || seenChatIds.current.has(chatId)) {
          release();
          return;
        }
      }
      // 出队保留到 IPC 明确接收：成功才删项并同步队列视图；失败保留并标记
      // hold（避免自动路径立即重试同一项形成循环）。记录身份凭据按入队捕获
      // 值绑定投递（不得从当前列表重取，见 sendTo 的 bound 语义）。
      await new Promise<void>((resolve) => {
        sendTo(
          chatId,
          current.text,
          current.attachments,
          current.expected,
          current.sendTicket,
          current.clientSendId,
          (accepted, held) => {
            if (accepted) {
              removeQueued(chatId, item.id);
            } else if (held) {
              // 暂缓（批量清空在途等）：不标 hold——批量闸门复位后的
              // queueEvalTick 重评会自动重新定性（发送/失效）。
            } else {
              holdQueued(chatId, item.id);
            }
            resolve();
          },
          {
            expectedRecordId: boundRecordId,
            queueItemId: item.id,
          },
        );
      });
      release();
    },
    [holdQueued, removeQueued, sendTo],
  );
  // 逐条投递：每个会话各自只发队首一条（发送把该会话 busy 翻回 true，下一轮收尾
  // 再发下一条）；某个会话被预检拦下只阻塞它自己，不拖住其他会话（R15 P1-08）。
  // 入队凭据与代次不符的桶由 dispatch 内部整桶收口；queueEvalTick 让批量闸门
  // 复位后的暂缓项立即重评；`chats` 依赖让回执后的列表发布重评这些项。
  useEffect(() => {
    for (const [chatId, items] of queueByChat) {
      if (isBusyTrue(busyByChat, chatId)) continue;
      // 只看真实队首：队首在预检/保留期间不能启动后项（R17 P1-07）。
      const head = items[0];
      if (!head || head.hold || queueInflight.current.has(head.id)) continue;
      void dispatchQueuedItem(chatId, head);
    }
  }, [queueByChat, busyByChat, chats, queueEvalTick, dispatchQueuedItem]);

  const handleCancel = useCallback(() => {
    cancelChat(activeId);
  }, [activeId, cancelChat]);

  // ---- PlanRun 流程步骤 / todo（第十二轮 · zcode 同款）----
  // plan_status 轮询：有未收尾计划或任一会话忙碌时 2.5s 高频，否则 12s 低频
  // （计划事件量小，全量投影每次都读；收尾后卡片默认收起只留标题）。
  const [plans, setPlans] = useState<PlanStatus[]>([]);
  const latestPlan = plans[0] ?? null;
  // 高频条件：存在计划且最新未收尾，或任一会话忙碌（PlanRun 通常在忙碌期推进）。
  // 从未用过 PlanRun 的部署保持 12s 低频空轮询（首次 tick 立即执行补状态）。
  const planNeedsFresh = plans.length > 0 && !latestPlan?.completed;
  const anyBusy = Object.values(busyByChat).some(Boolean);
  useEffect(() => {
    if (agentState !== "ready") return;
    let stopped = false;
    const tick = async () => {
      try {
        const next = await api.planStatus();
        if (!stopped) setPlans(next);
      } catch {
        // agent 未启动等瞬时失败：静默（下次轮询再试）。
      }
    };
    void tick();
    const interval = planNeedsFresh || anyBusy ? 2500 : 12000;
    const timer = setInterval(tick, interval);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }, [agentState, planNeedsFresh, anyBusy]);

  // 新建会话的公共部分：重置草稿/转录/占位标记并切换到对话页。是否在侧栏
  // 列表补条目由调用方决定（「＋」新建要补；删空后的裸工作会话不补）。
  const prepareChat = useCallback(
    (id: string, keepForeground = false) => {
      if (!keepForeground) {
        setSettings(null);
        setActivity(null);
        setRoomId(null);
        setDocBrowserOpen(false);
        closeDrawer();
        // 前景切会话统一撤销在途对比新建回执（codex r7 P2 App:2529）：
        // 覆盖删除末条后的空白工作会话（直接走 prepareChat）等入口。
        multiCreatePendingRef.current = null;
      }
      draftByChat.current.set(activeIdRef.current, chatDraftRef.current);
      draftByChat.current.set(id, "");
      setChatDraft("");
      restoredChats.current.add(id);
      localChatIds.current.add(id);
      setEntriesByChat((prev) => new Map(prev).set(id, []));
      setBusyByChat((prev) => ({ ...prev, [id]: false }));
      setActiveId(id);
    },
    [closeDrawer],
  );

  // localOnly（多端同步的「仅本机」）：先把标记落库，成功才打开会话——发送入口不等待
  // 标记，先打开后标记的话，标记没落库的窗口里发出去的首条消息会被发布扫描接走（标记
  // 失败时也拿不到任何补救机会）。打开失败就留在原页，草稿不动，用户可以直接重试。
  // 单飞只锁安卓快捷入口：抽屉里的「仅本机」常驻，落库往返期间连点会创建
  // 多个空会话并反复切换。桌面菜单点击后立即收起，不需要这层保护；普通新建
  // 是同步的，且分享/转发的「新对话」会紧接着往里追加内容，也不能被拦掉。
  const localChatInFlight = useRef(false);
  /** 无守卫的普通新建（codex r1 P1-2/P1-3）：给**已取得**对比页许可或不需要
   *  守卫的调用方复用（分享/转发「新会话」、归档接替）。建号 + prepareChat +
   *  列表插入；不做「仅本机」标记、不过任何确认。 */
  const createChatPlain = useCallback(
    (id: string, keepForeground = false) => {
      prepareChat(id, keepForeground);
      setChats((prev) => [
        { chat_id: id, title: "新对话", updated_at: Date.now(), archived: false },
        ...prev.filter((c) => c.chat_id !== id),
      ]);
    },
    [prepareChat],
  );

  /** 新建对话：返回实际创建的占位 chat_id（导航被拒/取消返回 null）。项目内
   *  新建（newChatInProject）用它拿到 id 登记前端待归属（设计 §5.8）。 */
  const newChat = useCallback(
    async (localOnly = false, singleFlight = false): Promise<string | null> => {
      if (singleFlight) {
        if (localChatInFlight.current) return null;
        localChatInFlight.current = true;
      }
      // 显式前景导航：推进代次（同 openNewMultiChat）。放在单飞检查**之后**
      // （codex r3 P2）：安卓连点被单飞拦下的第二次点击不能推进代次，否则
      // 第一次已获许可的回执会被自己的双击弄成过期。
      fgEpochRef.current += 1;
      // 直接改 ID 的新建也是前景导航（codex r6 P2 App:2734）：撤销在途
      // 对比新建回执，否则迟到回执会盖住刚建的新对话。
      multiCreatePendingRef.current = null;
      // 入口时的脏文件状态（codex r13 dsh P1/P2）：入口守卫已确认过的旧脏
      // 不在终判里重复弹窗，只处理等待期间的新增编辑（版本有变也算新增）。
      const dirtyAtEntry = fileDirtyRef.current;
      const dirtyVerAtEntry = fileDirtyVersionRef.current;
      try {
        if (localOnly) {
          // 仅本机（codex r1 P2-1）：**许可先行**——确认被拒时不标记不建号；
          // 标记失败也不关对比页（旧顺序是确认后立即关页，落库失败时两头
          // 落空：既没打开新会话，也丢了旧视图）。
          if (!approveMultiNav()) return null;
          // 许可快照（codex r3 P1）：落库往返期间的前景导航/页内会话/活动
          // 代次任一变化都视为许可过期。过期回执**整个丢弃**（codex r3 P1）：
          // 连 createChatPlain 都不做——否则仍会切换底层会话、关掉用户后来
          // 打开的群聊/设置、丢掉未保存的编辑器内容。仅本机标记是一条无害
          // 的 kv 记录，会话行要等首条消息才建，丢弃无副作用。
          const approval = captureMultiApproval();
          const id = freshChatId();
          try {
            await api.syncSetLocalOnly(id, true);
          } catch (e) {
            setErrorToast(`没能把新对话标成「仅本机」，没有打开它: ${String(e)}`);
            return null;
          }
          void loadSyncMarks();
          if (!multiApprovalStillValid(approval)) return null;
          if (multiOpenRef.current && multiActivityRef.current.busy) {
            // 忙碌（许可时确认过取消）：等取消被后端接纳再关页（codex r9
            // P1），且**在 try 内 await**——单飞锁覆盖标记、取消与导航提交
            //（codex r10 P2：提前释放会让连点把第一次导航弄失效）。
            const invoker = leaveInvokerRef.current;
            if (invoker) {
              const ok = await invoker();
              if (!ok || !multiApprovalStillValid(approval)) return null;
            }
          }
          // 最终导航前的脏文件终判（codex r12 P1 / r13 dsh P1）：入口时干净、
          // 等待期间才开始编辑的，先确认再关页导航；拒绝则留在原页。
          if (!(await makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry)())) return null;
          // gate 弹层停留期间许可可能过期（codex r13 dsh P2）：再复核一次。
          if (!multiApprovalStillValid(approval)) return null;
          setMultiOpen(false);
          createChatPlain(id);
          return id;
        }
        // 对比页开着时先越过它（问题 4）：侧栏「新建对话」是显式导航，有
        // 在途请求先确认，取消被后端接纳后再建号（codex r8-r10）。
        const id = freshChatId();
        if (
          !(await requestMultiNav(
            () => createChatPlain(id),
            undefined,
            // 关页前的脏文件终判（codex r13 dsh P1/P2-3）：拒绝时不关页，
            // 与仅本机分支同一语义。
            makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry),
          ))
        )
          return null;
        return id;
      } finally {
        if (singleFlight) localChatInFlight.current = false;
      }
    },
    [
      approveMultiNav,
      captureMultiApproval,
      createChatPlain,
      makeFileLeaveGate,
      multiApprovalStillValid,
      requestMultiNav,
      loadSyncMarks,
    ],
  );

  // ---------------------------------------------------------------------
  // 侧栏项目分组 handlers（docs/projects-sidebar-design.md §5.8）：写命令统一
  // 「成功 → refreshProjects」，失败 toast；项目变更由同步引擎在下一轮扫描。
  // ---------------------------------------------------------------------

  /** 项目内新建对话：复用 newChat 守卫链，获准创建后登记**前端待归属**（占位
   *  期不写 DB，落库后由 refreshChats 的提交点入账；r3 §9-4/5）。newChat 可能
   *  经过较长的守卫链（多导航确认等），登记前复核目标项目仍活跃（r17-P3-4）——
   *  等待期间被软删就不登记死项目的待归属。 */
  const newChatInProject = useCallback(
    async (projectId: number) => {
      const id = await newChat();
      if (!id) return;
      const target = projectsRef.current.find((p) => p.id === projectId);
      if (!target || target.deleted_at !== null) return;
      setPendingProject(id, projectId);
    },
    [newChat, setPendingProject],
  );

  const [projectEditor, setProjectEditor] = useState<{ id: number | null } | null>(null);
  const [projectEditorBusy, setProjectEditorBusy] = useState(false);
  const [projectDeleteConfirm, setProjectDeleteConfirm] = useState<{
    id: number;
    name: string;
  } | null>(null);

  const projectEditorCreate = useCallback(
    async (name: string, dir?: string): Promise<boolean> => {
      setProjectEditorBusy(true);
      try {
        await api.projectCreate(name, dir);
        await refreshProjects();
        return true;
      } catch (e) {
        setErrorToast(`创建项目失败: ${String(e)}`);
        return false;
      } finally {
        setProjectEditorBusy(false);
      }
    },
    [refreshProjects],
  );

  /** 编辑保存（r3 §9-1）：DB 名称+成员变更单事务成功后，才把占位会话的
   *  待归属增删应用到前端 pending。 */
  const projectEditorSave = useCallback(
    async (
      id: number,
      name: string | null,
      added: ProjectMemberChange[],
      removed: ProjectMemberChange[],
      placeholderAdds: { chatId: string; epoch: number }[],
      placeholderRemoves: { chatId: string; epoch: number }[],
      /** 工作目录三态（docs/projects-directory-design.md v3 §5，显式 tag 枚举）：
       *  undefined=不动、{mode:"clear"}=清除、{mode:"set", path}=设置。 */
      dir?: { mode: "clear" } | { mode: "set"; path: string },
    ): Promise<{
      ok: boolean;
      appliedFormal: boolean;
      failedRemovals: { chatId: string; epoch: number }[];
    }> => {
      setProjectEditorBusy(true);
      // 与手动移动按会话串行（r14-P2）：同一会话的编辑事务排在已登记的手动
      // 移动之后，回执顺序与事务顺序一致——缓存登记不与移动回执竞态。
      const editLocks = [
        ...new Set([...removed.map((r) => r.chat_id), ...added.map((a) => a.chat_id)]),
      ].map((chatId) => {
        // 先登记未完成的 Promise 再等待（r15-3）：编辑窗口内到达的手动移动
        // 排在本编辑之后，不会穿过窗口或覆盖队列登记。
        const prev = manualMoveJobs.current.get(chatId) ?? null;
        let release!: () => void;
        const promise = new Promise<void>((res) => {
          release = res;
        });
        manualMoveJobs.current.set(chatId, promise);
        return { chatId, prev, epochAtLock: chatEpochLiveRef.current.get(chatId) ?? 0, promise, release };
      });
      // 锁等待、挂起登记与在途 job 等待全部纳入 try（r18-P3-1）：任一 await 段
      // 抛出（前置 .catch 已兜底，此处是结构兜底），catch 恢复挂起、finally
      // 释放锁，不留永久串行死锁。
      let suspendedRemoved: {
        chatId: string;
        entry: { suspended?: boolean } | null;
        job: { job: Promise<void> } | null;
      }[] = [];
      let suspendedAdded: typeof suspendedRemoved = [];
      try {
        for (const lock of editLocks) {
          if (lock.prev) await lock.prev.catch(() => {});
        }
        // 正式移除的事务窗口（r11-P1）：先暂停这些行的自动提交并等待在途 job
        // 结算——否则扫描事务可在移除事务提交后读到空归属，把会话写回旧项目。
        suspendedRemoved = removed.map((r) => {
          const entry = pendingProjectRef.current.get(r.chat_id) ?? null;
          const job = pendingCommitJobs.current.get(r.chat_id) ?? null;
          if (entry) entry.suspended = true;
          return { chatId: r.chat_id, entry, job };
        });
        // 正式新增同样纳入事务窗口（r17-P2-1）：已落库会话可能带旧项目（A）的
        // 待归属——编辑器候选对落库行不挡 pending，点选即正式 added。不暂停的话
        // 扫描会把 A 的旧意图继续提交（撞上 B 的真实归属 → 反复失败 + A 的
        // 编辑器幽灵成员），或在事务前先落库 A（insert 撞归属 → 整笔编辑回滚）。
        suspendedAdded = added.map((a) => {
          const entry = pendingProjectRef.current.get(a.chat_id) ?? null;
          const job = pendingCommitJobs.current.get(a.chat_id) ?? null;
          if (entry) entry.suspended = true;
          return { chatId: a.chat_id, entry, job };
        });
        // R6-P3-03：挂起即发布——面板/发送与手动移动路径同口径（此前要等
        // projectEdit 返回才 publishPending，弹层外仍可能看到旧目录）。
        publishPending();
        for (const s of [...suspendedRemoved, ...suspendedAdded]) {
          if (s.job) await s.job.job.catch(() => {});
        }
        // 提交后的项目快照立即进缓存（codex r2 P2-02）：占位登记的目录冻结不再
        // 依赖后续 project_list IPC 的成败（失败也会冻结新目录）。
        const edited = await api.projectEdit(id, name, added, removed, dir);
        {
          const merged = projectsRef.current.some((p) => p.id === edited.id)
            ? projectsRef.current.map((p) => (p.id === edited.id ? edited : p))
            : [edited, ...projectsRef.current];
          projectsRef.current = merged;
          setProjects(merged.filter((p) => p.deleted_at === null));
        }
        // R4-P2-01：正式编辑已落库——作废更早发出的列表请求（Keep 路径在下一
        // 个 await 前没有其它作废点）；迟到的旧列表不得把编辑结果覆盖回去
        //（旧列表还会经由校准删掉新确认）。之后的 refreshProjects 会推进新序号。
        refreshProjectsSeq.current += 1;
        // 正式移除消费同身份的待归属（r7-4b / r10-1 / r11-P1）：projectEdit
        // 落库后，残留 pending 会让首发回执把刚移出的会话重新归组。
        for (const s of suspendedRemoved) pendingProjectRef.current.delete(s.chatId);
        // 正式新增消费旧待归属（r17-P2-1）：落库归属已由本事务建立，旧意图
        // （无论指向旧项目 A 还是本项目）都已被超越，不消费会让扫描按旧意图
        // 继续提交。
        for (const s of suspendedAdded) pendingProjectRef.current.delete(s.chatId);
        // 已确认来源同步登记 + 旧扫描结算失效（r13-P1 / r14-P2 / r15-1）：
        // removed → null、added → 项目 id；正式编辑已改变 DB 真相，涉及会话的
        // 旧 settled（指向编辑前归属）一律失效，否则后继移动被来源不符拒绝。
        // 登记前按代次复核（编辑期间换代/删除的会话不写回旧行结果）。
        for (const lock of editLocks) {
          if ((chatEpochLiveRef.current.get(lock.chatId) ?? 0) !== lock.epochAtLock) continue;
          settledCommits.current.delete(lock.chatId);
          if (removed.some((r) => r.chat_id === lock.chatId)) {
            const rDraft = removed.find((r) => r.chat_id === lock.chatId)!;
            lastConfirmedSource.current.set(lock.chatId, {
              recordId: rDraft.record_id,
              projectId: null,
            });
          }
          if (added.some((a) => a.chat_id === lock.chatId)) {
            const aDraft = added.find((a) => a.chat_id === lock.chatId)!;
            lastConfirmedSource.current.set(lock.chatId, {
              recordId: aDraft.record_id,
              projectId: id,
            });
          }
        }

        // 占位新增（r4-3/r4-P2-a 统一提交入口）：IPC 返回后按当前身份重新对账，
        // 一律登记 pending 并触发一次刷新——提交只走扫描这一个入口（凭据门 +
        // in-flight 去重），不再与扫描并发直提。
        // - 键不在当前列表（已被过滤/删除）→ 跳过，不登记孤儿意图（r4 P2）；
        // - 仍是同代本地占位 → 登记（扫描等首发凭据入账）；
        // - 等待期间已落库 → 登记（扫描按凭据立即入账）。
        // 目录变更（codex r1 P1-09 / r2 P2-02）：冻结所需的新目录已由上方
        // `edited` 快照直接合并进 projectsRef——此处 refresh 只补其余项目字段，
        // 其成败不再影响占位冻结的正确性。
        if (dir !== undefined) {
          await refreshProjects();
        }
        let needsRescan = false;
        for (const { chatId, epoch } of placeholderAdds) {
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epoch) continue; // 换代
          // 防御（r18-P3-2）：与本编辑草稿重叠的会话由正式路径处理，补偿跳过
          // ——对话框状态机里两者互斥，此守卫只挡未来回归（否则补偿会 await
          // 到本编辑自己的串行锁，形成硬死锁）。
          if (editLocks.some((l) => l.chatId === chatId)) continue;
          // 占位补偿与在途手动移动串行（r17-P3-3）：先等移动回执结算（等待期间
          // 已落库的占位可能正被手动移动处理），不与移动 IPC 交错。
          const prevCompMove = manualMoveJobs.current.get(chatId);
          if (prevCompMove) await prevCompMove.catch(() => {});
          // await 后复核代次（r18-P2-2）：等待期间换代（远端删除/恢复/重建）
          // 的草稿不得应用到新行。
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epoch) continue;
          const chat = chatsRef.current.find((c) => c.chat_id === chatId);
          if (!chat) continue;
          // 已是本项目成员（保存等待期间扫描已提交，r6-1）或已被移动/登记到
          // 其它项目（r19-P3-4）：跳过——再登记会让下一轮扫描带
          // expectedSource=null 撞上实际归属，把成功误报成失败或烧完重试额度。
          if (resolveChatSource(chatId) !== null) continue;
          if (chat.record_id !== undefined || localChatIds.current.has(chatId)) {
            setPendingProject(chatId, id);
            needsRescan = true;
          }
        }
        // 占位移除（r4-5：先取消 pending 再等 job，重试窗口写不回来；
        // r5-2：补偿依据 settledCommits 的结算结果——它在 finally 清理后仍保留，
        // 「查不到 job」不再被误当「从未提交」；补偿用提交原行主键并复核代次；
        // r3 P1-3：expectedSource 固定为编辑目标 id，会话已迁走时按本项目核对
        // 会正确拒绝）。补偿失败（r6-P2-a / r7-3）：toast + 记入 failedRemovals，
        // 保存返回 {ok:false, appliedFormal, failedRemovals}——弹窗保留、已生效
        // 的正式变更草稿由弹窗收敛，重试只处理未完成的补偿（失败 toast 可经
        // 会话菜单「移出项目」重试）。
        const failedRemovals: { chatId: string; epoch: number }[] = [];
        for (const { chatId, epoch } of placeholderRemoves) {
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epoch) continue; // 换代：意图作废
          // 防御（r18-P3-2）：与本编辑草稿重叠的会话由正式路径处理，补偿跳过。
          if (editLocks.some((l) => l.chatId === chatId)) continue;
          // r19-P3-2：在第一个 await 之前捕获条目身份并挂起——补偿窗口内扫描
          // 不得提交本条（挂起沿用 r11-P1 语义），等待期间被换目标重建的条目
          // 不属于本草稿。
          const entry = pendingProjectRef.current.get(chatId) ?? null;
          if (entry) entry.suspended = true;
          // 占位补偿与在途手动移动串行（r17-P3-3）：先等移动回执结算——其副作用
          //（settled 清理 / 已确认来源登记）先落地，补偿按移动后的真相裁决；
          // 补偿先动归属会让在途移动撞来源不符而失败。
          const prevCompMove = manualMoveJobs.current.get(chatId);
          if (prevCompMove) await prevCompMove.catch(() => {});
          // await 后复核代次（r18-P2-2）：换代后本补偿整条作废；旧代条目就地
          // 按身份删除（r20-P3-2：与扫描的代次淘汰同语义，不依赖下次自然刷新
          // 才清理，避免旧项目下的幽灵 pending 成员）；被换目标重建的新条目
          //（新对象）不受影响。
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epoch) {
            if (entry !== null && pendingProjectRef.current.get(chatId) === entry) {
              pendingProjectRef.current.delete(chatId);
            }
            continue;
          }
          const jobEntry = pendingCommitJobs.current.get(chatId);
          if (jobEntry) await jobEntry.job.catch(() => {});
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epoch) {
            if (entry !== null && pendingProjectRef.current.get(chatId) === entry) {
              pendingProjectRef.current.delete(chatId);
            }
            continue;
          }
          // 等待结束后消费：仍是本条意图（对象身份一致）才删除（r19-P3-2），
          // 挂起标记随条目一起离开 Map。
          if (entry !== null && pendingProjectRef.current.get(chatId) === entry) {
            pendingProjectRef.current.delete(chatId);
          }
          // r18-P2-1：补偿裁决不只认 settled——等待期间手动移动可能已把会话写进
          // 本项目（其成功回执清 settled、登记 confirmed），只认 settled 会把
          // 移除静默吞掉。按线索优先级裁决「当前是否就在本项目」：扫描结算
          //（最新提交事实）→ 已确认归属（recordId 匹配当前行）→ projectsRef
          // 归属快照；全无则从未写入/已迁走/提交到别的项目，按「意图已完成」
          // 跳过。
          const chat = chatsRef.current.find((c) => c.chat_id === chatId);
          const rowId = chat?.record_id;
          const settled = settledCommits.current.get(chatId);
          const confirmed = lastConfirmedSource.current.get(chatId);
          let targetRowId: number | undefined;
          if (
            settled !== undefined &&
            settled.projectId === id &&
            rowId === settled.recordId
          ) {
            // r19-P3-6：settled 行主键与当前行一致才采用；不一致落到
            // confirmed/归属快照兜底（r20-P3-4：不让外层 if 挡住后继分支）。
            // r19-P3-3：ok=false 也兜底尝试——unmember 是按 (项目, 行主键) 的
            // 条件删除，不存在归属时返回 false，覆盖「服务端已提交、IPC 回执
            // 失败」的静默漏删，不会误删。
            targetRowId = settled.recordId;
          } else if (
            confirmed !== undefined &&
            confirmed.projectId === id &&
            rowId !== undefined &&
            confirmed.recordId === rowId
          ) {
            targetRowId = rowId;
          } else if (rowId !== undefined && resolveChatSource(chatId) === id) {
            targetRowId = rowId;
          }
          if (targetRowId === undefined) continue; // 从未写入 / 已迁走 / 非本弹窗意图
          if ((chatEpochLiveRef.current.get(chatId) ?? 0) !== epoch) continue; // 换代：意图作废
          const rowIdForRemoval = targetRowId;
          // 条件移除（r9-1）：事务内按 (目标项目, 行主键) 精确删除——返回
          // false = 已移出/已迁移/从未写入，按「意图已完成」消费 settled；
          // resolveChatSource 只作无 settled/confirmed 时的兜底线索（r9-1：
          // job 成功但快照未刷新时会误判 null，不作主判据）。
          await api
            .projectUnmemberFrom(id, chatId, rowIdForRemoval)
            .then((removed) => {
              // r16-P1-2：true = 已移出 → 登记已确认 null（绑定本次行主键）并清
              // settled；false = 已迁走/从未写入 → 只失效旧结算（新归属由其它
              // 路径确认）。
              // r17-P3-3：补偿回执复核代次/墓碑——已换代或行已确认消失时不再
              // 登记旧行主键的「已移出」来源，也不动（可能属于新代的）结算。
              if (
                (chatEpochLiveRef.current.get(chatId) ?? 0) === epoch &&
                !goneChatIds.current.has(chatId) &&
                !deletedChatIds.current.has(chatId)
              ) {
                if (removed) {
                  lastConfirmedSource.current.set(chatId, {
                    recordId: rowIdForRemoval,
                    projectId: null,
                  });
                  // R4-P2-01：补偿已把成员行从本项目删除——同步剔除成员缓存
                  //（按项目 + chat_id + 行主键精确匹配），并作废更早发出的列表：
                  // 否则下一次刷新失败时缓存仍显示该成员，侧栏分组与面板目录
                  // 都停留在编辑前状态。
                  projectsRef.current = projectsRef.current.map((p) =>
                    p.id === id
                      ? {
                          ...p,
                          members: p.members.filter(
                            (m) =>
                              !(m.chat_id === chatId && m.record_id === rowIdForRemoval),
                          ),
                        }
                      : p,
                  );
                  setProjects(projectsRef.current.filter((p) => p.deleted_at === null));
                  refreshProjectsSeq.current += 1;
                }
                settledCommits.current.delete(chatId);
              }
            })
            .catch((e) => {
              // r19-P3-5：catch 同样复核代次/墓碑——补偿途中换代/删除导致的
              // 失败（SESSION_CHANGED 等）对当前代无效，不弹噪声 toast、
              // 不进 failedRemovals。
              if (
                (chatEpochLiveRef.current.get(chatId) ?? 0) === epoch &&
                !goneChatIds.current.has(chatId) &&
                !deletedChatIds.current.has(chatId)
              ) {
                setErrorToast(`移出项目失败: ${String(e)}`);
                failedRemovals.push({ chatId, epoch });
              }
            });
        }
        publishPending();
        if (needsRescan) void refreshChats();
        await refreshProjects();
        return {
          ok: failedRemovals.length === 0,
          appliedFormal: true,
          failedRemovals,
        };
      } catch (e) {
        // projectEdit 失败（r11-P1）：恢复被暂停的行，让扫描继续原有意图
        //（removed 与 added 的挂起对称恢复，r17-P2-1）。
        for (const s of [...suspendedRemoved, ...suspendedAdded]) {
          const cur = pendingProjectRef.current.get(s.chatId);
          if (cur) cur.suspended = false;
        }
        publishPending();
        setErrorToast(`编辑项目失败: ${String(e)}`);
        return { ok: false, appliedFormal: false, failedRemovals: [] };
      } finally {
        // 释放会话串行锁（r15-3）：成功与失败路径都按 Promise 身份释放，让
        // 排队的手动移动继续（登记顺序保证它们读到本次编辑后的来源）。
        for (const lock of editLocks) {
          lock.release();
          lock.promise.then(() => {
            const cur = manualMoveJobs.current.get(lock.chatId);
            if (cur === lock.promise) manualMoveJobs.current.delete(lock.chatId);
          });
        }
        setProjectEditorBusy(false);
      }
    },
    [publishPending, refreshChats, refreshProjects, resolveChatSource, setPendingProject],
  );

  const projectPin = useCallback(
    (id: number, pinned: boolean) => {
      void api
        .projectPin(id, pinned)
        .then(() => refreshProjects())
        .catch((e) => setErrorToast(`更新项目置顶失败: ${String(e)}`));
    },
    [refreshProjects],
  );

  const projectDelete = useCallback(
    (id: number, name: string) => {
      // 确认在 App 弹（删项目=软删可恢复，不删会话；r1 P1 语义）。
      setProjectDeleteConfirm({ id, name });
    },
    [],
  );

  const projectReorder = useCallback(
    (ids: number[]) => {
      void api
        .projectReorder(ids)
        .then(() => refreshProjects())
        .catch((e) => setErrorToast(`项目排序失败: ${String(e)}`));
    },
    [refreshProjects],
  );

  /** 会话 → 项目归属移动（拖拽 / chat 菜单「移到项目」）。占位（无行主键）走
   *  pending 迁移——核对同代本地占位（含起拖时代次凭据，r3 P2）、来源与当前
   *  意图一致、目标项目活跃（r2 P2-6）；已落库会话带 record_id + expectedSource
   *  （resolveChatSource，r2 P1-3：与 DB 真实归属同口径，含软删项目）交后端
   *  事务内核对（r3 §9-1）。 */
  /** 项目归属变更的一次性提示（docs/projects-directory-design.md v3 §7）：目标
   *  项目配置了工作目录时告知「本轮起文件操作将切到该目录」。函数声明（提升），
   *  运行时才读 showNotice（其 hook 声明在本文件更后面——调用必发生在渲染完成
   *  之后，无 TDZ 风险）。 */
  function notifyWorkspaceChange(projectId: number | null) {
    if (projectId === null) return;
    const target = projectsRef.current.find((p) => p.id === projectId);
    if (target?.dir) {
      showNotice(`已加入项目「${target.name}」，会话工作目录：${target.dir}`);
    }
  }

  const moveChatToProject = useCallback(
    (
      projectId: number | null,
      chatId: string,
      recordId?: number,
      expectedSource: number | null = null,
      dragEpoch?: number,
    ) => {
      if (recordId === undefined) {
        const chat = chatsRef.current.find((c) => c.chat_id === chatId);
        if (!chat || chat.record_id !== undefined) return; // 只迁同代本地占位
        if (deletedChatIds.current.has(chatId)) return; // 已删除：意图作废
        if (!localChatIds.current.has(chatId)) return;
        if (dragEpoch !== undefined && (chatEpochLiveRef.current.get(chatId) ?? 0) !== dragEpoch) {
          return; // 起拖后的换代（导入/重建）：凭据过期
        }
        const currentProject =
          pendingProjectRef.current.get(chatId)?.projectId ?? null;
        if ((expectedSource ?? null) !== currentProject) return; // 来源与意图不一致
        if (projectId !== null) {
          const target = projectsRef.current.find((p) => p.id === projectId);
          if (!target || target.deleted_at !== null) return; // 目标项目不存在/已软删
        }
        setPendingProject(chatId, projectId);
        notifyWorkspaceChange(projectId);
        return;
      }
      // 正式移动（r10-P2-1 / r11-P2 / r12）：按行串行——暂停该行的自动提交并
      // 等待在途 job 结算。来源预期只取【本次确实等待的同一行扫描结算】
      // （settled.recordId === recordId，r12-P1：历史结算不阻断后续移动）或
      // 【前一笔手动移动的已确认归属】（r12-P2：A→B→C / 移出后再动，包含
      // null）；都没有则保留调用方捕获值（r12-P2：拖拽来源不被覆盖）。
      // 成功消费 pending 并记录确认来源；失败仅恢复【仍是本条、未被扫描消费、
      // 未换代、未删除】的条目（r12-P2：同目标/已消费不误恢复）。
      const prevMove = manualMoveJobs.current.get(chatId);
      const move = (async () => {
        if (prevMove) await prevMove.catch(() => {});
        const entry = pendingProjectRef.current.get(chatId) ?? null;
        const jobEntry = pendingCommitJobs.current.get(chatId) ?? null;
        if (entry) entry.suspended = true;
        if (jobEntry) await jobEntry.job.catch(() => {});
        // 来源三级回退（r14/r15）：前笔手动/编辑确认的归属（含 null，has()
        // 区分「已确认 null」与「未命中」）→ 本次等待的同一行扫描结算
        // （settled.recordId === recordId；不再要求本笔等待过 job——所有归属
        // 变更路径都维护或失效 settled，r15-P1）→ 调用方捕获值（独立拖拽保留，
        // r13-P2）。
        const confirmedRaw = lastConfirmedSource.current.get(chatId);
        // 绑定校验（r16-P1-1 / r17-P3-2）：行不在列表（已删除/消失）或缓存行
        // 主键与当前行不一致（同键重建）→ 视为未命中并清除；仅「行存在且无
        // 主键」的本地占位放行（占位不登记缓存，放行只为旧语义兼容）。
        const currentChat = chatsRef.current.find((c) => c.chat_id === chatId);
        const confirmedValid =
          confirmedRaw !== undefined &&
          currentChat !== undefined &&
          (currentChat.record_id === undefined ||
            confirmedRaw.recordId === currentChat.record_id);
        if (confirmedRaw !== undefined && !confirmedValid) {
          lastConfirmedSource.current.delete(chatId);
        }
        const confirmed = confirmedValid ? (confirmedRaw!.projectId ?? null) : undefined;
        const settled = settledCommits.current.get(chatId);
        const settledUsable =
          settled !== undefined && settled.ok && settled.recordId === recordId;
        const src = settledUsable
          ? settled.projectId
          : confirmed !== undefined
            ? confirmed
            : (expectedSource ?? null);
        const stillOurs =
          entry !== null &&
          pendingProjectRef.current.get(chatId) === entry &&
          !deletedChatIds.current.has(chatId) &&
          (chatEpochLiveRef.current.get(chatId) ?? 0) === entry.epoch;
        // 条目保持挂起留在 Map 中（r14-P1）：IPC 期间扫描不提交；回执按身份
        // 消费或恢复——不在 IPC 前删除（成功/失败回执都要能找到它）。
        publishPending();
        const epochAtSend = entry !== null ? entry.epoch : (chatEpochLiveRef.current.get(chatId) ?? 0);
        try {
          await api.projectSetMember(projectId, chatId, recordId, src);
          // 成功（r15-2）：移动 IPC 对 DB 真相生效——确认来源无条件登记（含
          // null = 已移出）、旧扫描结算失效；pending 条目按对象身份消费（等待
          // 期间被扫描消费的条目自然跳过）。
          // 确认来源绑定本次行主键（r16-P1-1：同键重建后迟到回执不覆盖新行
          // 来源）；迟到守卫（r17-P3-1）覆盖完整副作用：代次未变 + 行未确认
          // 消失/删除才登记缓存、清结算——本机删除/批量删除只 bump 不进
          // goneChatIds，靠墓碑拦住；已换代时缓存/settled 已被 bump 清空，
          // 不得登记旧代来源、不得误删新代结算。
          if (
            (chatEpochLiveRef.current.get(chatId) ?? 0) === epochAtSend &&
            !goneChatIds.current.has(chatId) &&
            !deletedChatIds.current.has(chatId)
          ) {
            lastConfirmedSource.current.set(chatId, { recordId, projectId });
            settledCommits.current.delete(chatId);
            // R3-P2-06：移动回执同步写成员缓存——project_list 回包延迟/失败时，
            // 目录行不再回退旧归属（提示条说 B、面板仍显示 A 的分裂窗口）。
            projectsRef.current = projectsRef.current.map((p) => {
              const stripped = p.members.some((m) => m.chat_id === chatId)
                ? { ...p, members: p.members.filter((m) => m.chat_id !== chatId) }
                : p;
              return projectId !== null && stripped.id === projectId
                ? {
                    ...stripped,
                    members: [...stripped.members, { chat_id: chatId, record_id: recordId }],
                  }
                : stripped;
            });
            setProjects(projectsRef.current.filter((p) => p.deleted_at === null));
          }
          if (entry && pendingProjectRef.current.get(chatId) === entry) {
            pendingProjectRef.current.delete(chatId);
          }
          publishPending();
          void refreshProjects();
          notifyWorkspaceChange(projectId);
        } catch (e) {
          setErrorToast(`移动会话项目归属失败: ${String(e)}`);
          // 失败恢复（r12-P2 / r14-P1 / r15-5）：回执时复核所有权与代次——
          // 仅恢复仍是本条、未被扫描消费、未换代/删除的条目；恢复后补触发一次
          // 会话刷新，让暂停窗口错过的首发扫描立刻续跑。
          const epochNow = chatEpochLiveRef.current.get(chatId) ?? 0;
          const stillOursNow =
            stillOurs &&
            epochNow === epochAtSend &&
            pendingProjectRef.current.get(chatId) === entry;
          if (stillOursNow && entry) {
            entry.suspended = false;
            entry.inflight = false;
            publishPending();
            void refreshChats();
          }
        }
      })();
      manualMoveJobs.current.set(chatId, move);
      move.finally(() => {
        const cur = manualMoveJobs.current.get(chatId);
        if (cur === move) manualMoveJobs.current.delete(chatId);
      });
    },
    [publishPending, refreshProjects, setPendingProject],
  );

  const archiveChat = useCallback(
    (chatId: string, expectedRecordId?: number) => {
      // 运行目录有未保存编辑时先过守卫；确认后才真正归档并自动切换。
      requestLeave(() => {
        void (async () => {
          // 守卫确认后重新核对最新状态（busy / 列表 / 记录身份）；不复用旧闭包。
          if (isBusyTrue(busyByChatRef.current, chatId)) {
            setErrorToast("会话正在工作中，请先停止任务再归档");
            return;
          }
          if (
            expectedRecordId !== undefined &&
            chatsRef.current.find((c) => c.chat_id === chatId)?.record_id !== expectedRecordId
          ) {
            setErrorToast("会话记录已变化，请刷新列表后再试");
            void refreshChats();
            return;
          }
          if (!chatsRef.current.some((c) => c.chat_id === chatId)) {
            setErrorToast("会话已经不存在了");
            void refreshChats();
            return;
          }
          try {
            await api.chatArchive(chatId, expectedRecordId);
      } catch (e) {
        setErrorToast(String(e));
        return;
      }
      await refreshChats();
          if (chatId === activeIdRef.current) {
            // 归档接替在更新器外执行（codex r1 P1-3）：updater 里带副作用既
            // 不纯，也会让守卫版 newChat 在归档时误关前景对比页。接替是自动
            // 切换：对比页开着时不该拉走它——走无守卫直建/直开。
            const next = mostRecentChat(
              chatsRef.current.filter(
                (c) => !c.archived && c.chat_id !== chatId,
              ),
            );
            if (next) {
              // 归档接替是自动切换：keepForeground 只换底层会话，不关闭用户
              // 后来打开的设置/活动（codex r5 基线 P1）。
              void openChat(next.chat_id, { keepForeground: true });
            } else {
              // 无接替时的空白工作会话同样保留前景（codex r6 基线 P1）：
              // 否则归档 IPC 期间打开并编辑的文件会被卸载。
              createChatPlain(freshChatId(), true);
            }
          }
        })();
      });
    },
    [activeId, busyByChat, createChatPlain, openChat, refreshChats, requestLeave],
  );

  const restoreChat = useCallback(
    async (chatId: string, expectedRecordId?: number) => {
      try {
        await api.chatRestore(chatId, expectedRecordId);
      } catch (e) {
        setErrorToast(String(e));
        return;
      }
      // 取消归档只改 archived_at，不换代；若列表发现同键 record_id 变化，
      // refreshChats 会自行推进代次并重装历史。
      await refreshChats();
    },
    [bumpChatEpoch, refreshChats],
  );

  // 删除会话（不可恢复，入口先弹确认）：正在工作的会话禁止删除（turn 收尾会
  // 向原路径追加，文件会被重建）。本地转录与恢复标记一并清掉，防止同 id 会话
  // 重开时拼回已删除的历史。
  // purge（多端同步的「彻底删除」）：已同步的会话默认先进各台设备的回收站，purge 则都不留。
  const deleteChat = useCallback(
    (chatId: string, purge = false, expectedEpoch?: number, expectedRecordId?: number) => {
      requestLeave(() => {
        void (async () => {
          // 守卫确认后重新核对最新状态；列表/忙碌标记/记录代次可能已变化。
          if (
            expectedEpoch !== undefined &&
            (chatEpoch.current.get(chatId) ?? 0) !== expectedEpoch
          ) {
            setErrorToast("这个会话已经被替换或删除，删除确认已失效");
            void refreshChats();
            return;
          }
          if (
            expectedRecordId !== undefined &&
            chatsRef.current.find((c) => c.chat_id === chatId)?.record_id !== expectedRecordId
          ) {
            setErrorToast("会话记录已变化，请刷新列表后再试");
            void refreshChats();
            return;
          }
          if (bundleImportInFlight.current) {
            setErrorToast("会话包导入进行中，请稍后再删除");
            return;
          }
          if (isBusyTrue(busyByChatRef.current, chatId)) {
            setErrorToast("会话正在工作中，请先停止任务再删除");
            return;
          }
          if (!chatsRef.current.some((c) => c.chat_id === chatId)) {
            setErrorToast("会话已经不存在了");
            void refreshChats();
            return;
          }
          try {
            await api.chatDelete(chatId, purge, expectedRecordId);
      } catch (e) {
        setErrorToast(String(e));
        return;
      }
      restoredChats.current.delete(chatId);
      snapshotLoading.current.delete(chatId);
      cursorByChat.current.delete(chatId);
      localChatIds.current.delete(chatId);
      pendingFirstSend.current.delete(chatId);
      // 项目待归属跟随占位生命周期（设计 §5.8 丢弃点）：删除即清 pending（不写 DB，
      // 成员行的清理已在后端删除事务里完成）。
      setPendingProject(chatId, null);
      setEntriesByChat((prev) => {
        const next = new Map(prev);
        next.delete(chatId);
        return next;
      });
      // 先把被删会话从列表摘除再刷新/切换：refreshChats 会保留「仍是当前会话
      // 的本地未持久化条目」，若带着被删的 activeId 去刷新，它会以幽灵条目
      // 复活（表现为「删掉最后一个会话后侧栏出现两条、永远删不空」）。
      setChats((prev) => prev.filter((c) => c.chat_id !== chatId));
          if (chatId === activeIdRef.current) {
            // 被删会话的草稿不能回存/带入下一条会话。
            chatDraftRef.current = "";
            setChatDraft("");
            const next = mostRecentChat(
              chatsRef.current.filter((c) => !c.archived && c.chat_id !== chatId),
            );
            if (next) {
              // 删除接替同归档（codex r5 基线 P1）：keepForeground 只换底层
              // 会话，不关闭用户后来打开的设置/活动、不丢未保存文件。
              void openChat(next.chat_id, { keepForeground: true });
            } else {
              // 全部删空：不再自动补「新对话」条目，侧栏显示「暂无会话」；主区挂
              // 一个不进列表的空白工作会话，发出首条消息时 handleSend 会补进列表。
              // keepForeground 同理由（空白工作会话只是底层占位）。
              prepareChat(freshChatId(), true);
            }
          }
          bumpChatEpoch(chatId);
          deletedChatIds.current.add(chatId);
          await refreshChats();
        })();
      });
    },
    [activeId, bumpChatEpoch, busyByChat, chats, openChat, prepareChat, refreshChats, requestLeave],
  );

  // ---- 多端同步：别的设备带来的变化 ----
  // 事件回调要读当前会话，但不把它放进依赖（否则每次导航都重新订阅一遍事件）：
  // 经 ref 读取。（chatsRef 的声明已上提到 chats/activeId state 之后，见彼处注释。）
  const activeIdRef = useRef(activeId);
  activeIdRef.current = activeId;

  // 普通会话导航的令牌撤销改在**接受导航的入口**做（openChat 前景分支 /
  // newChat 直接建号 / openChatChecked revive 前后）——[activeId] effect 会
  // 把 forgetChat 的 keepForeground 后台切换也当成导航，误撤刚点击的新建
  //（codex r6 P2 App:2734）。
  // 群房间的打开/关闭仍是全屏导航：在途新建回执失效（openRoom 已同步撤销，
  // 这里兜底房间关闭）。
  useEffect(() => {
    multiCreatePendingRef.current = null;
  }, [roomId]);

  // 远端删除或智能体恢复出厂设置（本机库里已经没有它）：把它在内存里的转录、
  // 游标和恢复标记清掉，与本机删除（deleteChat）清的是同一批东西。正开着它的话换到别的
  // 会话，并告诉用户它去哪了。
  const forgetChat = useCallback(
    (chatId: string, remote = true) => {
      bumpChatEpoch(chatId);
      deletedChatIds.current.add(chatId);
      goneChatIds.current.add(chatId);
      pendingFirstSend.current.delete(chatId);
      // 项目待归属随删除确认淘汰（r1 P1-3：远端删除/失效也是确定删除）。
      pendingProjectRef.current.delete(chatId);
      publishPending();
      restoredChats.current.delete(chatId);
      snapshotLoading.current.delete(chatId);
      cursorByChat.current.delete(chatId);
      setEntriesByChat((prev) => {
        if (!prev.has(chatId)) return prev;
        const next = new Map(prev);
        next.delete(chatId);
        return next;
      });
      setChats((prev) => prev.filter((c) => c.chat_id !== chatId));
      if (chatId !== activeIdRef.current) return;
      // 远端删除当前会话：草稿随记录失效，不能回存或带入下一条。
      chatDraftRef.current = "";
      setChatDraft("");
      const next = mostRecentChat(
        chatsRef.current.filter((c) => !c.archived && c.chat_id !== chatId),
      );
      if (next) {
        // 后台失效切换：保持设置/活动前景与文件编辑草稿不动，只换底层会话。
        void openChat(next.chat_id, { keepForeground: true });
      } else {
        prepareChat(freshChatId(), true);
      }
      if (remote) setErrorToast("这个会话已经在另一台设备上删除。需要的话，可以在「多端同步」的回收站里恢复。");
    },
    [bumpChatEpoch, openChat, prepareChat, publishPending],
  );

  // 对话页开着时装载这个会话的附件清单（多端同步；没开同步时是空的）。
  useSyncAttachmentLoader(agentState === "ready" ? activeId : null);


  // 同步事件的处理函数经 ref 取最新的，订阅只跟着 agent 的启停建一次。把它们直接列进
  // 依赖的话，每次切会话（refreshChats 等跟着 activeId 变）都要退订再订阅，而订阅是
  // 异步建立的，这中间到的事件就丢了。
  const syncHandlers = useRef({
    forgetChat,
    loadSyncMarks,
    loadSyncPending,
    refreshChats,
    resyncChat,
    refreshProjects, loadMultiChats, refreshRooms,
  });
  syncHandlers.current = { forgetChat, loadSyncMarks, loadSyncPending, refreshChats, resyncChat, refreshProjects, loadMultiChats, refreshRooms };
  useEffect(() => {
    if (agentState !== "ready") return;
    const on = () => syncHandlers.current;
    // 待办数与角标（「正在别的设备上运行」跟着每一轮同步变，它变了不一定有 sessions 事件，
    // 所以状态事件来了也刷新角标）。
    let timer: number | undefined;
    let lastAt = 0;
    const refresh = () => {
      window.clearTimeout(timer);
      timer = undefined;
      lastAt = Date.now();
      void on().loadSyncPending();
      void on().loadSyncMarks();
    };
    refresh();
    const un = api.onSync((event) => {
      if (event.kind === "status") {
        // 状态事件会连着来（一轮同步的开始和结束、附件一批批传完）：合并成一次查询；
        // 一直不断的话，每 400 毫秒最多查一次。
        if (Date.now() - lastAt > 3000) refresh();
        else if (timer === undefined) timer = window.setTimeout(refresh, 400);
        return;
      }
      if (event.kind === "reload") {
        if (event.what === "projects") void on().refreshProjects();
        if (event.what === "comparisons") void on().loadMultiChats();
        if (event.what === "groups") void on().refreshRooms(true);
        return;
      }
      if (event.kind !== "sessions") return;
      void on().loadSyncMarks();
      const named = event.chats.filter((c) => c.channel === "desktop").map((c) => c.chat_id);
      // 已经在内存里装过转录的会话：按游标补读合入进来的新消息。
      named.forEach((chatId) => {
        if (restoredChats.current.has(chatId)) void on().resyncChat(chatId);
      });
      if (!event.list) {
        // 别的设备续写了已有的会话：列表没增没减，但它按最后修改时间排，顺序变了。
        if (named.length > 0) void on().refreshChats();
        return;
      }
      void on().refreshChats().then((backend) => {
        if (named.length === 0) return;
        const alive = new Set(backend.map((c) => c.chat_id));
        named.forEach((chatId) => {
          // 本地刚新建、还没发首条消息的会话本来就不在后端列表里：不算被删。
          if (alive.has(chatId) || localChatIds.current.has(chatId)) return;
          const known =
            restoredChats.current.has(chatId) ||
            chatsRef.current.some((c) => c.chat_id === chatId);
          if (known) on().forgetChat(chatId);
        });
      });
    });
    return () => {
      window.clearTimeout(timer);
      void un.then((fn) => fn());
    };
  }, [agentState]);

  // 删除确认弹窗载荷（WebView 无原生 confirm，不可恢复操作走应用内弹窗）。
  const [deleteConfirm, setDeleteConfirm] = useState<{
    chatId: string;
    title: string;
    epoch: number;
    recordId?: number;
  } | null>(null);
  // 删除已同步的会话时的「彻底删除」勾选。弹窗每次打开、关闭都复位（不管是怎么关的，
  // 包括返回键）：这个勾选不能从上一次带到下一次删除。
  const [deletePurge, setDeletePurge] = useState(false);
  useEffect(() => {
    setDeletePurge(false);
  }, [deleteConfirm]);

  // 一键清空 / 归档全部会话（侧栏批量入口）：确认框与执行状态。弹窗每次打开复位
  // 到默认值——归档（可恢复）+ 不处理置顶会话（需求：默认不清空置顶会话）。
  const [bulkCleanupOpen, setBulkCleanupOpen] = useState(false);
  const [bulkAction, setBulkAction] = useState<"archive" | "delete">("archive");
  const [bulkIncludePinned, setBulkIncludePinned] = useState(false);
  const [bulkBusy, setBulkBusy] = useState(false);
  // 整批删除在途：后端逐条删除、整批报告才返回，期间「建行与删除都未被前端观察
  // 到」的键（seenChatIds/墓碑都没有）无法与真首发区分——队列投递的第 3 级先按
  // 此闸门暂缓，等回执登记墓碑后再定性。归档不动行身份，不需要这道闸。
  const bulkDeleteInFlightRef = useRef(false);
  // 快捷键层读的镜像：批量对话框可见时暂停背景快捷键（Ctrl+K 会把焦点移进被
  // 对话框盖住的背景搜索框）。
  const bulkOpenRef = useRef(false);
  useEffect(() => {
    if (bulkCleanupOpen) {
      setBulkAction("archive");
      setBulkIncludePinned(false);
    }
  }, [bulkCleanupOpen]);

  // 批量勾选删除（侧栏多选模式）：确认框与待删清单。勾选即意图——置顶与普通
  // 都可以由用户选择，不再有「默认不动置顶」的守卫。多选状态提升到 App 持有：
  // compact 抽屉关闭会卸载 Sidebar，提升后未处理的选择（如部分会话忙碌被跳过）
  // 在重开抽屉后仍可继续。勾选按 (chat_id, record_id) 身份记录——同键重建的新行
  // 不继承旧勾选。
  const [batchDeleteConfirm, setBatchDeleteConfirm] = useState<{
    targets: ChatsBulkChatRef[];
  } | null>(null);
  const [batchArchiveConfirm, setBatchArchiveConfirm] = useState<{
    targets: ChatsBulkChatRef[];
  } | null>(null);
  bulkOpenRef.current =
    bulkCleanupOpen || batchDeleteConfirm !== null || batchArchiveConfirm !== null;
  // 模式与勾选收在同一个状态对象里：回执收敛、侧栏勾选、自动退出都以函数式
  // 更新排队（React 按 `prev` 合并），交错更新不再整对象互相覆盖。round 是选择
  // 轮次：手动「取消」/重新进入多选各 +1，批量请求发起时捕获——回执只收敛发起
  // 时的同一轮，用户退出重进后的新选择不被旧回执清掉。
  const [bulkSelect, setBulkSelect] = useState<{
    mode: boolean;
    // Map 存储：合规导入的会话 ID 可能是 `__proto__`/`constructor` 等原型属性名，
    // 普通对象存不进/会误读（详见 Sidebar 同名注释）。
    selected: Map<string, number>;
    round: number;
  }>({ mode: false, selected: new Map(), round: 0 });
  // 只读镜像：批量请求发起（离散点击事件内）读取当前轮次用。所有写入仍走
  // 函数式更新，镜像只读不写，不参与状态竞争。
  const bulkSelectRef = useRef(bulkSelect);
  bulkSelectRef.current = bulkSelect;
  // 批量收尾合成的「已首发未落库」占位临时行：记下这些键，让后续 refreshChats 的
  // 占位保留逻辑兜住它们（正式行出现在后端清单或会话被删除时解除）。值 = 首发的
  // 发送序号（按提交绑定）。
  const pendingFirstSend = useRef<Map<string, number>>(new Map());
  // 已终止（失败 / 被异步拒绝）的首发提交序号：按 chat_id 记录——补行合成时排除
  // 「当前发送序号仍等于已终止序号」的占位（重新发出的提交序号已推进，不误挡）。
  const failedFirstSendSeq = useRef<Map<string, number>>(new Map());

  // 批量对话框（一键清空/归档 + 批量勾选删除）的焦点管理改用既有的 useFocusTrap
  // （初始落点 / Tab 循环 / 卸载还原 / 可见性 key 驱动），手写陷阱移除。ref 声明
  // 在 permQueue 之后（可见性依赖 permQueue.length）。

  // 中性提示条（批量操作的结果汇报）：样式与错误条分开，红条留给真正的错误。
  const [noticeToast, setNoticeToast] = useState<string | null>(null);
  const noticeTimer = useRef<number | undefined>(undefined);
  const showNotice = useCallback((msg: string) => {
    setNoticeToast(msg);
    // 连续提示时重置计时，避免上一条的定时器提前熄灭这一条。
    window.clearTimeout(noticeTimer.current);
    noticeTimer.current = window.setTimeout(() => setNoticeToast(null), 4000);
  }, []);
  useEffect(
    () => () => {
      window.clearTimeout(noticeTimer.current);
    },
    [],
  );

  const [toast, setToast] = useState<string | null>(null);
  const toastTimer = useRef<number | undefined>(undefined);
  // 身份保持稳定（useCallback）：它作为 onError 传给 Chat 等面板，Chat 用它
  // 作消息列表 memo 的依赖——身份抖动会让 memo 失效（App 每 5s 刷新用量快照
  // 都会触发重渲，进而让整个消息流反复重挂 markdown 解析）。
  const setErrorToast = useCallback((msg: string) => {
    setToast(msg);
    // 连续报错时重置计时，避免上一条的定时器提前熄灭这一条。
    window.clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(() => setToast(null), 4000);
  }, []);

  // 向前加载更早消息（docs/chat-history-replay.md）：旧页按同一会话代次/过滤条件
  // 取 `id < before_id`，按会话代次与消息 ID/角色合并前插（不按正文去重，同 ID 的
  // think/正文/工具条目都保留），不改变新消息增量游标；过期响应丢弃、失败可重试。
  const loadOlder = useCallback(
    async (chatId: string): Promise<void> => {
      if (olderLoadingRef.current.has(chatId)) return;
      const before = oldestCursorByChat.current.get(chatId) ?? 0;
      if (before <= 0) {
        setHasOlderByChat((prev) => new Map(prev).set(chatId, false));
        return;
      }
      const epoch = chatEpoch.current.get(chatId) ?? 0;
      const token = ++olderRequestSeqRef.current;
      olderRequestTokensRef.current.set(chatId, token);
      olderLoadingRef.current.add(chatId);
      setOlderLoadingByChat((prev) => new Map(prev).set(chatId, true));
      try {
        const expected = historyRecordIdByChat.current.get(chatId) ?? null;
        const page = await api.chatHistoryBefore(chatId, expected, before);
        if (
          (chatEpoch.current.get(chatId) ?? 0) !== epoch ||
          olderRequestTokensRef.current.get(chatId) !== token
        ) {
          return;
        }
        const roleRank = (role: Entry["role"]) =>
          role === "thinking" ? 0 : role === "assistant" ? 1 : role === "status" ? 2 : 0;
        const hidden = suppressedStageIds(chatId, epoch);
        if (hidden) {
          const hiddenMsgs = page.entries.filter((m) => hidden.has(m.id));
          if (hiddenMsgs.length > 0) {
            stashHiddenEntries(chatId, epoch, hiddenMsgs.map(historyMsgToEntry));
          }
        }
        const mapped: Entry[] = page.entries
          .filter((m) => !hidden || !hidden.has(m.id))
          .map((m) => ({
            id: next_entry_id++,
            role: m.role,
            content: m.content,
            msgId: m.id,
            ts: historyEntryTs(m.ts),
            ...(m.tool_calls ? { tools: viewsFromSummary(m.tool_calls) } : {}),
            ...(m.model_info ? { modelInfo: m.model_info } : {}),
          }));
        setEntriesByChat((prev) => {
          const existing = prev.get(chatId) ?? [];
          const seen = new Set(
            existing
              .filter((e) => e.msgId !== undefined)
              .map((e) => `${e.msgId}:${e.role}`),
          );
          const fresh = mapped
            .filter((e) => e.msgId !== undefined && !seen.has(`${e.msgId}:${e.role}`))
            .sort(
              (a, b) =>
                (a.msgId ?? 0) - (b.msgId ?? 0) ||
                roleRank(a.role) - roleRank(b.role),
            );
          if (fresh.length === 0) return prev;
          const next = existing.slice();
          for (const entry of fresh) {
            const pos = next.findIndex(
              (e) =>
                e.msgId !== undefined &&
                (e.msgId > (entry.msgId ?? 0) ||
                  (e.msgId === entry.msgId && roleRank(e.role) > roleRank(entry.role))),
            );
            next.splice(pos < 0 ? next.length : pos, 0, entry);
          }
          return new Map(prev).set(chatId, next);
        });
        oldestCursorByChat.current.set(chatId, page.oldest_id);
        historyRecordIdByChat.current.set(chatId, page.record_id ?? null);
        setHasOlderByChat((prev) => new Map(prev).set(chatId, page.has_older));
      } catch (e) {
        if ((chatEpoch.current.get(chatId) ?? 0) !== epoch) return;
        setErrorToast(`加载更早消息失败: ${String(e)}`);
      } finally {
        if (olderRequestTokensRef.current.get(chatId) === token) {
          olderLoadingRef.current.delete(chatId);
          olderRequestTokensRef.current.delete(chatId);
          setOlderLoadingByChat((prev) => {
            if (!prev.has(chatId)) return prev;
            const next = new Map(prev);
            next.delete(chatId);
            return next;
          });
        }
      }
    },
    [setErrorToast, suppressedStageIds, stashHiddenEntries],
  );

  // 重试写入一条「未保存」消息：只补写消息行（后端按提交身份幂等、不重放模型/工具）；
  // 成功后清除未保存标记并回填行 id（分叉锚点/模型信息随之后的增量补齐）。
  const retryPersist = useCallback(
    async (chatId: string, entryId: number) => {
      const entry = entriesByChatRef.current
        .get(chatId)
        ?.find((candidate) => candidate.id === entryId);
      const key = entry?.persistKey;
      if (!key) return;
      try {
        const firstSend = entry.role === "user" && localChatIds.current.has(chatId);
        const result = await api.chatRetryPersist(chatId, key);
        if (firstSend && entry.clientRef) {
          rememberCreation(chatId, entry.clientRef, result.record_id);
        }
        setEntriesByChat((prev) => {
          const existing = prev.get(chatId);
          if (!existing) return prev;
          const original = existing.find((candidate) => candidate.id === entryId);
          if (!original) return prev;
          // 增量历史可能先看到重试写入的行并插入同 (msgId, role) 副本：确认时
          // 以提交后的行身份/元数据合并并移除重复条目，避免同一条消息显示两次。
          const duplicate = existing.find(
            (candidate) =>
              candidate.id !== entryId &&
              candidate.msgId === result.message_id &&
              candidate.role === original.role,
          );
          const next: Entry[] = [];
          for (const candidate of existing) {
            if (
              candidate.id !== entryId &&
              candidate.msgId === result.message_id &&
              candidate.role === original.role
            ) {
              continue;
            }
            if (candidate.id === entryId) {
              next.push({
                ...candidate,
                ...(duplicate ?? {}),
                id: candidate.id,
                unsaved: false,
                persistKey: undefined,
                msgId: result.message_id,
              });
            } else {
              next.push(candidate);
            }
          }
          return new Map(prev).set(chatId, next);
        });
        // 重试可能首次创建会话行（占位会话首条消息落库失败后恢复）：刷新侧栏
        // 列表把本地占位替换为带 record_id/派生标题的正式会话。
        void refreshChats().catch(() => {});
        // 重试成功后再拉一次增量：服务端可能已把该阶段行吸收进聚合回复
        // （suppressed_ids），只补本地行会留下重复阶段/缺失隐藏状态。
        void resyncChat(chatId).catch(() => {});
      } catch (e) {
        setErrorToast(`重试保存失败: ${String(e)}`);
      }
    },
    [setErrorToast, refreshChats, rememberCreation, resyncChat],
  );

  // 一键清空 / 归档全部会话（侧栏批量入口，入口先弹确认框）。后端按当场读的库内
  // 快照逐个执行（置顶默认不动——事务内还有一次权威核对、正在工作的会话跳过）并
  // 回报告；前端据报告清理被删会话的本地转录/游标/恢复标记（与 deleteChat /
  // forgetChat 清的是同一批东西，按行主键匹配——批量期间同键重建的会话不动），
  // 当前会话被删/被归档时在刷新后的列表里选下一条。
  const runBulkCleanup = useCallback(
    (action: "archive" | "delete", includePinned: boolean, targets?: ChatsBulkChatRef[]) => {
      // 轮次在【点击确认的同一刻】固定（与调用方固定 targets 同步）：requestLeave
      // 可能因「未保存修改」确认框延后执行，若等放行后才读镜像，等待期间用户
      // 取消/重进多选会让旧清单绑定到新轮次，迟到回执又会清掉新一轮的勾选。
      const submitRound = bulkSelectRef.current.round;
      // 安卓抽屉里发起的批量先收抽屉：结果提示条不能被抽屉盖住（同层 z-50 之下）。
      closeDrawer();
      requestLeave(() => {
        void (async () => {
          if (bundleImportInFlight.current) {
            setErrorToast("会话包导入进行中，请稍后再试");
            return;
          }
          // 批量开始时捕获可见占位（后端清单不含它们）；回执时只对这批复核仍是
          // 未落库、未发送中的同批占位——较长的清空过程中新建的占位不被旧批次摘除。
          // 同时记下各占位的发送序号与本地代次：批量等待期间用户在占位里发了首条
          // 消息（sendSeq 推进）即视为已投入正式使用，即使尚未观察到落库也不摘，
          // 收尾补回侧栏行时以代次未变排除已被单独删除的旧引用。
          const startPlaceholders = chatsRef.current
            .filter(
              (c) =>
                localChatIds.current.has(c.chat_id) &&
                !isBusyTrue(busyByChatRef.current, c.chat_id),
            )
            .map((c) => c.chat_id);
          const placeholderSendSeq: Record<string, number> = {};
          const placeholderEpoch: Record<string, number> = {};
          for (const chatId of startPlaceholders) {
            placeholderSendSeq[chatId] = sendSeq.current.get(chatId) ?? 0;
            placeholderEpoch[chatId] = chatEpochLiveRef.current.get(chatId) ?? 0;
          }
          if (action === "delete") bulkDeleteInFlightRef.current = true;
          setBulkBusy(true);
          try {
            const report = await api.chatsBulkCleanup(action, includePinned, targets);
            const done = action === "delete" ? report.deleted : report.archived;
            const doneSet = new Set(done.map((e) => e.chat_id));
            // 记录身份复核：只清理「仍是回执那一行」的本地状态（列表里已无该会话
            // 也算匹配——它已被删掉）；行主键变了 = 批量期间同键重建，新记录不动。
            const cleanable = report.deleted.filter((e) => {
              const current = chatsRef.current.find((c) => c.chat_id === e.chat_id)?.record_id;
              return current === undefined || current === e.record_id;
            });
            // 归档/删除成功的会话按回执从勾选集合收敛（归档不改行主键，身份仍是
            // 同一行——不从勾选中移除就会一直留在操作条计数里，可被重复提交）。
            // 原有选择【全部】随回执完结时自动退出多选模式（部分完结保留剩余的
            // 可重试目标；「已选 0」的悬挂态不保留）。
            if (report.archived.length > 0 || report.deleted.length > 0) {
              // 原有选择全部随回执完结时自动退出多选模式（部分完结保留剩余的
              // 可重试目标；「已选 0」的悬挂态不保留）。仅同轮收敛：轮次已换
              // （手动取消/重新进入）则本轮选择不归这份回执管。
              setBulkSelect((prev) => {
                if (prev.round !== submitRound) return prev;
                const nextSel = new Map(prev.selected);
                for (const e of [...report.archived, ...report.deleted]) {
                  if (nextSel.get(e.chat_id) === e.record_id) nextSel.delete(e.chat_id);
                }
                const exit =
                  prev.mode && prev.selected.size > 0 && nextSel.size === 0;
                return {
                  mode: prev.mode && !exit,
                  selected: nextSel,
                  round: prev.round,
                };
              });
            }
            for (const entry of cleanable) {
              bumpChatEpoch(entry.chat_id);
              deletedChatIds.current.add(entry.chat_id);
              localChatIds.current.delete(entry.chat_id);
              pendingFirstSend.current.delete(entry.chat_id);
              // 批量删除回执确认删除（含「首发已落库、前端尚未见到正式行」的键，
              // r1 P1-3）：待归属在墓碑登记处淘汰。
              pendingProjectRef.current.delete(entry.chat_id);
            }
            if (cleanable.length > 0) publishPending();
            // 删除模式顺带摘掉批量开始时可见的空闲占位（新建未发送的空会话不在后端
            // 清单里，不摘会留在侧栏）；正在工作中的占位、批量等待期间用户发了首条
            // 消息（发送序号推进）的占位不摘——后者已投入正式使用，临时行与草稿都
            // 保留，等列表刷新带回正式行。归档模式不碰占位。
            const placeholderIds =
              // 【仅限全量清空】——勾选删除模式只处理用户勾选的清单，未勾选的占位
              // （可能带着草稿）不能被牵连摘除。
              action === "delete" && targets === undefined
                ? startPlaceholders.filter(
                    (chatId) =>
                      localChatIds.current.has(chatId) &&
                      !isBusyTrue(busyByChatRef.current, chatId) &&
                      !doneSet.has(chatId) &&
                      (sendSeq.current.get(chatId) ?? 0) === placeholderSendSeq[chatId],
                  )
                : [];
            for (const chatId of placeholderIds) {
              bumpChatEpoch(chatId);
              localChatIds.current.delete(chatId);
              // 项目待归属跟随占位生命周期（设计 §5.8 丢弃点）：批量清空摘占位
              // = 明确放弃，清 pending（不写 DB）。
              setPendingProject(chatId, null);
            }
            const removed = new Set([...cleanable.map((e) => e.chat_id), ...placeholderIds]);
            // 先把被删会话/占位从列表摘除再刷新：localChatIds 已同步清掉，refreshChats
            // 不会把它们当作「仍是当前会话的本地未持久化条目」以幽灵条目复活。
            if (removed.size > 0) {
              setChats((prev) => prev.filter((c) => !removed.has(c.chat_id)));
            }
            // 一次串行刷新并取得明确成功/回退：成功 = 侧栏与候选都用刷新结果（尊重
            // 查询到的最新状态，含批量期间用户刚做的恢复/归档）；回退 = 按已确认回执
            // 修正旧列表（删除的摘除、归档的打标）。ref 与 React 状态在同一个发布点
            // 更新，两个查询互相覆盖的竞态不复存在。
            let finalList: ChatMeta[];
            try {
              finalList = await refreshChats({ throwOnError: true });
            } catch {
              // 回退按行身份核对：只摘「仍是回执那一行」的被删记录——批量期间
              // 同键恢复/重建的新行（行主键已不同）保留，也不清它的草稿、不切走。
              // 本地占位没有行身份，按「仍是本轮摘掉的空占位」摘除：命中占位清单
              // 且仍无行主键，且发送序号没有推进（批量等待期间用户发了首条消息的
              // 占位已投入正式使用，保留等列表刷新确认其持久化身份）；归档打标
              // 同样按回执行身份。
              const isDeletedReceipt = (row: ChatMeta) =>
                report.deleted.some(
                  (e) => e.chat_id === row.chat_id && e.record_id === row.record_id,
                );
              const isArchivedReceipt = (row: ChatMeta) =>
                report.archived.some(
                  (e) => e.chat_id === row.chat_id && e.record_id === row.record_id,
                );
              // chatsRef 可能还没反映前面那笔「摘除已删/占位」的 setChats（渲染未
              // 提交）：占位在这里一并摘掉——仍按当下的发送序号复核，批量等待
              // 期间才首发的占位不摘（由下方「补回已首发的占位」负责）。
              finalList = chatsRef.current
                .filter(
                  (c) =>
                    !(
                      placeholderIds.includes(c.chat_id) &&
                      c.record_id === undefined &&
                      (sendSeq.current.get(c.chat_id) ?? 0) === placeholderSendSeq[c.chat_id]
                    ) && !isDeletedReceipt(c),
                )
                .map((c) => (isArchivedReceipt(c) ? { ...c, archived: true } : c));
              chatsRef.current = finalList;
              setChats(finalList);
            }
            // 补回本批占位中「已首发但正式行还没出现在列表里」的条目：批量等待/
            // 严格刷新期间用户在占位里发了首条消息（发送序号推进），摘除与刷新的
            // 间隙可能把它从侧栏挤掉，会话与草稿都还在。预期代次区分「本批摘除的
            // 自身换代」（命中清单的占位 +1）与后续独立删除的换代（再 +1 → 不补）；
            // 远端删除会标记 goneChatIds、同样排除。已有正式行或已确认删除的以
            // 列表为准。行内容优先取当前列表缓存，缺了就用占位的本地标题合成
            // 临时行（下次刷新带回正式行）。
            const expectedPlaceholderEpoch = (chatId: string) =>
              (placeholderEpoch[chatId] ?? 0) + (placeholderIds.includes(chatId) ? 1 : 0);
            const missingTempRows = startPlaceholders
              .filter(
                (chatId) =>
                  !finalList.some((row) => row.chat_id === chatId) &&
                  !report.deleted.some((e) => e.chat_id === chatId) &&
                  !goneChatIds.current.has(chatId) &&
                  // 首发已失败 / 被异步拒绝（按提交序号记下的终止状态）的占位不补回：
                  // 合成行失去依据；用户重新发出的提交序号已推进，不误挡。
                  failedFirstSendSeq.current.get(chatId) !==
                    (sendSeq.current.get(chatId) ?? 0) &&
                  (sendSeq.current.get(chatId) ?? 0) > (placeholderSendSeq[chatId] ?? 0) &&
                  (chatEpochLiveRef.current.get(chatId) ?? 0) === expectedPlaceholderEpoch(chatId),
              )
              .map((chatId) => {
                const existing = chatsRef.current.find((c) => c.chat_id === chatId);
                if (existing && existing.record_id === undefined) return existing;
                const local = localTitles.current[chatId];
                return {
                  chat_id: chatId,
                  title: typeof local === "string" && local ? local : "新对话",
                  updated_at: Date.now(),
                  archived: false,
                };
              });
            if (missingTempRows.length > 0) {
              // 这些行还没有后端身份：记下键，让后续 refreshChats 的待落库占位
              // 保留逻辑兜住它们（正式行出现在后端清单、或会话被删除时解除）。
              for (const row of missingTempRows) {
                // 按提交绑定：记录该占位首发时的发送序号；失败/异步拒绝收尾按
                // 同一序号核对后解除。
                pendingFirstSend.current.set(
                  row.chat_id,
                  sendSeq.current.get(row.chat_id) ?? 0,
                );
              }
              finalList = [...finalList, ...missingTempRows].sort(
                (a, b) =>
                  (b.pinned ? 1 : 0) - (a.pinned ? 1 : 0) || b.updated_at - a.updated_at,
              );
              chatsRef.current = finalList;
              setChats(finalList);
            }
            // 候选 = 最终列表里未归档的会话。
            const candidates = finalList.filter((c) => !c.archived);
            // 当前会话失效判定：先对会话键、再对行主键。当前会话不在侧栏列表（如
            // 全部删空后的空白工作会话）时，不能因为「列表里没有这一行」就匹配上
            // 别的会话的回执；等待期间用户已切到别的会话时尊重其选择。
            const current = activeIdRef.current;
            const currentRow = finalList.find((c) => c.chat_id === current);
            const activeMatches = (
              receipt: { chat_id: string; record_id: number } | undefined,
            ) =>
              receipt !== undefined &&
              receipt.chat_id === current &&
              (currentRow === undefined || currentRow.record_id === receipt.record_id);
            const activeIsDeletedRow = report.deleted.some(activeMatches);
            // 归档回执还要求「该行此刻确实处于归档态」：取消归档不换行主键，权威
            // 列表里已显示未归档的当前会话不因旧回执被切走（回退列表里该行已被
            // 回执打标为归档，仍会切换）。
            const activeIsArchivedRow =
              report.archived.some(activeMatches) &&
              (currentRow === undefined || currentRow.archived);
            // 占位失效判定同样以最终列表为准：占位在批量等待期间发了首条消息、
            // 已落库（record_id 出现）、正在发送中，或发送序号已推进（查询可能没
            // 观察到落库），它已是正式会话——不按「本轮摘掉的空占位」处置（不清
            // 草稿、不切走）；确认仍是「无行主键 + 未在发送中 + 序号未推进」的
            // 空占位才清草稿和切换。
            // 占位失效判定：命中本轮摘除清单（序号推进的已在清单生成时排除，此处
            // 再按当下序号复核一次——严格刷新期间才首发的占位不因旧清单清草稿/
            // 切走）且最终列表里仍无该行的持久化身份、未在发送中。
            const activeIsRemovedPlaceholder =
              placeholderIds.includes(current) &&
              (sendSeq.current.get(current) ?? 0) === placeholderSendSeq[current] &&
              (currentRow === undefined || currentRow.record_id === undefined) &&
              !isBusyTrue(busyByChatRef.current, current);
            if (activeIsDeletedRow || activeIsArchivedRow || activeIsRemovedPlaceholder) {
              // 被删会话/被摘占位的草稿不能回存或带入下一条会话；归档保留草稿
              // （openChat 导航时照常暂存，恢复会话后草稿还在）。
              if (action === "delete" || activeIsRemovedPlaceholder) {
                chatDraftRef.current = "";
                setChatDraft("");
              }
              const next = mostRecentChat(candidates);
              if (next) {
                // 自动失效切换沿用远端删除路径的 keepForeground：正开着的前景
                // （设置/运行目录的文件编辑等）不因批量收尾被关掉。
                void openChat(next.chat_id, { keepForeground: true });
              } else {
                prepareChat(freshChatId(), true);
              }
            }
            // 跳过原因分开报：忙碌（活动 turn，或合入/静默门被占用）/ 已置顶（事务
            // 内核对拦下）/ 处理失败（含记录已变化、同步占用、写库失败等）；全部
            // 失败时明确报失败而不是「已删 0 个」。
            const doneCount = done.length;
            const skipped: string[] = [];
            if (report.skipped_busy > 0)
              skipped.push(`跳过 ${report.skipped_busy} 个正在工作或被占用`);
            if (report.skipped_pinned > 0) skipped.push(`跳过 ${report.skipped_pinned} 个已置顶`);
            if (report.skipped_failed > 0) skipped.push(`${report.skipped_failed} 个处理失败`);
            const skippedNote = skipped.length > 0 ? `（${skipped.join("，")}）` : "";
            if (doneCount === 0 && report.skipped_failed > 0) {
              setErrorToast(`批量${action === "delete" ? "清空" : "归档"}未完成${skippedNote}`);
            } else if (action === "delete") {
              showNotice(`已删除 ${doneCount} 个会话${skippedNote}`);
            } else {
              showNotice(`已归档 ${doneCount} 个会话${skippedNote}`);
            }
          } catch (e) {
            setErrorToast(String(e));
          } finally {
            bulkDeleteInFlightRef.current = false;
            // 闸门复位本身不触发出队 effect（依赖可能全没变）：手动踢一次重评，
            // 闸门期暂缓的项立即定性（发送/保留/收口）。
            setQueueEvalTick((n) => n + 1);
            setBulkBusy(false);
          }
        })();
      });
    },
    [
      bumpChatEpoch,
      closeDrawer,
      openChat,
      prepareChat,
      refreshChats,
      requestLeave,
      setErrorToast,
      showNotice,
    ],
  );

  // 暂停 / 继续计划（步骤卡片 ⏸/▶ 按钮）：写标志与事件后立即本地翻转投影
  // （2.5s 轮询会带回权威状态），失败回滚并提示。
  const handlePlanPause = useCallback(
    (planId: string, paused: boolean) => {
      setPlans((prev) =>
        prev.map((p) => (p.plan_id === planId ? { ...p, paused } : p)),
      );
      api.planPause(planId, paused).catch((e) => {
        setPlans((prev) =>
          prev.map((p) => (p.plan_id === planId ? { ...p, paused: !paused } : p)),
        );
        setErrorToast(`暂停/继续失败: ${String(e)}`);
      });
    },
    [setErrorToast],
  );

  // 消息「分叉到新会话」（ZCode fork 同款，第十二轮）：解析该消息的持久化行 id，
  // fork 后切到新会话。锚点一律是权威行 id：恢复条目自带，直播条目由 turn 收尾的
  // 增量回填原位盖章——没有行 id 就说明它还没落库，不做任何按内容反查的猜测。
  const handleFork = useCallback(
    async (entry: Entry) => {
      // 发送失败的条目没有落库，永远拿不到行 id——直接拒绝。
      if (entry.sendFailed) {
        setErrorToast("该消息发送失败、未落库，无法作为分叉锚点");
        return;
      }
      let anchorId = entry.msgId ?? null;
      if (anchorId === null) {
        // 直播条目还没有持久化行 id。忙碌期该消息确实尚未落库（运行时按会话串行，
        // 排队中的消息没写进库）；空闲期则多半是收尾的增量回填还没跑完——补拉一次，
        // 同一 Entry 对象被原位盖章（对象身份不变），按 Entry.id 重新查表拿锚点。
        if (isBusyTrue(busyByChatRef.current, activeId)) {
          setErrorToast(
            "会话运行中，该消息可能尚未落库：请等任务收尾后再分叉，或用 /fork 查看已落库的锚点",
          );
          return;
        }
        await resyncChat(activeId);
        // applyCommitted 只是把盖章排进了 state 队列；并发渲染下 await 返回不代表
        // 已提交。强制冲刷一轮再读 ref，否则第一次 fork 会拿到旧的未盖章条目、
        // 误报「没有持久化记录」。
        flushSync(() => {});
        anchorId =
          entriesByChatRef.current.get(activeId)?.find((e) => e.id === entry.id)?.msgId ?? null;
      }
      if (anchorId === null) {
        setErrorToast("未找到该消息的持久化记录（可能尚未落库），请稍后重试");
        return;
      }
      try {
        // 统一分叉语义：复制可见历史 + 自动回滚锚点之后的文件改动（runtime 侧持
        // 静默门，任务运行中会拒绝；无文件改动是正常路径）。
        const fork = await api.chatFork(activeId, anchorId);
        await refreshChats();
        setErrorToast(
          `✅ 已分叉出新会话（原会话保留；复制 ${fork.copied} 条历史${
            fork.restore_failed
              ? "，⚠️ 文件回滚未成功"
              : fork.restored_files > 0
                ? `，回滚 ${fork.restored_files} 个文件`
                : "，无可回滚的文件改动"
          }）`,
        );
        void openChat(fork.chat_id);
      } catch (e) {
        setErrorToast(`分叉失败: ${String(e)}`);
      }
    },
    [activeId, openChat, refreshChats, setErrorToast, resyncChat],
  );

  // 工作区外访问授权（默认权限下工具触达工作区之外时后端推送）：
  // 请求排队逐个弹窗，允许 / 拒绝后回填后端，超时由后端按拒绝兜底。
  const [permQueue, setPermQueue] = useState<PermissionRequest[]>([]);
  const permQueueRef = useRef<PermissionRequest[]>([]);
  permQueueRef.current = permQueue;

  // 批量对话框焦点接管（aria-modal）：对话框挂载/重挂载时焦点移入（取消按钮 =
  // 安全控件），卸载时还原触发器焦点。挂载与否取决于「请求打开 && 没有权限弹窗
  // 挡着」，effect 挂在实际可见性上——权限弹窗打断后重挂载也要重新接管焦点。
  // 批量对话框焦点接管（aria-modal）：对话框挂载/重挂载时焦点移入，卸载时还原
  // 触发器焦点。挂载与否取决于「请求打开 && 没有权限弹窗挡着」，key 挂在实际
  // 可见性上——权限弹窗打断后重挂载也会重新接管焦点。
  const bulkDialogRef = useFocusTrap<HTMLDivElement>(
    bulkCleanupOpen && permQueue.length === 0 ? "bulk-cleanup" : "closed",
  );
  // 可见性纳入 key：权限弹窗打断（卸载）→ 关闭重挂载后重新接管焦点。
  const batchDialogVisible =
    (batchDeleteConfirm !== null || batchArchiveConfirm !== null) && permQueue.length === 0;
  const batchDialogRef = useFocusTrap<HTMLDivElement>(
    batchDialogVisible
      ? `batch-${batchDeleteConfirm !== null ? "delete" : "archive"}`
      : "closed",
  );
  // 授权弹窗自己持焦点（Tab 循环）；关闭后把焦点还给下层。
  const permTrapRef = useFocusTrap<HTMLDivElement>(
    permQueue.length > 0 ? permQueue[0]?.id ?? "open" : "closed",
  );
  useEffect(() => {
    const un = api.onPermissionRequest((req) =>
      setPermQueue((q) => [...q, req]),
    );
    return () => {
      un.then((fn) => fn());
    };
  }, []);
  // 请求 id = 毫秒时间戳-随机数（后端 120s 超时拒绝）；前端同步按同一时限失效，
  // 过期项不能继续显示可点的允许/拒绝。
  const permTs = (id: string) => {
    const ms = Number(id.split("-")[0]);
    return Number.isFinite(ms) ? ms : Date.now();
  };
  useEffect(() => {
    if (permQueue.length === 0) return;
    const timer = setInterval(() => {
      const now = Date.now();
      setPermQueue((q) => q.filter((r) => now - permTs(r.id) < 120_000));
    }, 1000);
    return () => clearInterval(timer);
  }, [permQueue.length]);
  const answerPermission = useCallback(
    (allowed: boolean) => {
      const head = permQueue[0];
      if (!head) return;
      // 按请求 id 出队：过期过滤可能已移除队首，不能误删下一项。
      setPermQueue((q) => q.filter((r) => r.id !== head.id));
      if (Date.now() - permTs(head.id) >= 120_000) {
        setErrorToast("授权请求已过期，已按拒绝处理");
        return;
      }
      // 副作用放在 updater 之外：StrictMode 下 updater 可能双调，回填必须只发一次。
      void api.permissionRespond(head.id, allowed).catch((e) => {
        setErrorToast(`授权结果回填失败: ${String(e)}`);
      });
    },
    [permQueue, setErrorToast],
  );

  // 状态条数据目录：单击复制路径、双击在文件管理器打开。单击先挂 400ms 定时器，
  // 期间收到 onDoubleClick 即取消复制（避免双击被当成两次单击先误复制）。
  // 400ms：贴近 Windows 默认双击间隔（500ms）但不拖太长，慢双击多数落在窗口内。
  const [homeHint, setHomeHint] = useState<string | null>(null);
  const homeClickTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const homeHintTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const flashHomeHint = (text: string) => {
    setHomeHint(text);
    if (homeHintTimer.current) clearTimeout(homeHintTimer.current);
    homeHintTimer.current = setTimeout(() => setHomeHint(null), 1500);
  };
  const handleHomeClick = () => {
    if (homeClickTimer.current) return; // 双击的第一下，交给 handleHomeDoubleClick
    homeClickTimer.current = setTimeout(() => {
      homeClickTimer.current = null;
      api
        .copyHomePath()
        .then(() => flashHomeHint("✓ 路径已复制"))
        .catch((e) => setErrorToast(String(e)));
    }, 400);
  };
  const handleHomeDoubleClick = () => {
    if (homeClickTimer.current) {
      clearTimeout(homeClickTimer.current);
      homeClickTimer.current = null;
    }
    api.openHomeDir().catch((e) => setErrorToast(String(e)));
  };

  // 会话重命名：双击进入行内编辑由 Sidebar 自己持有。右键 / 长按菜单的「重命名」
  // 在 App 层渲染，只能发一个「请求」给 Sidebar 去进入那一行的编辑态——之前 App
  // 另存了一份 renamingId/renameDraft，但 Sidebar 从不读它，菜单点了没有任何反应。
  const [renameRequest, setRenameRequest] = useState<{
    chatId: string;
    title: string;
    /** 打开菜单时那一行的记录主键：提交时带回后端做同事务校验。 */
    recordId?: number;
    /** 重试时原样恢复的草稿（可为空串）。 */
    draft?: string;
    /** 入队时的编辑代次：消费前代次若已被更新的编辑推进，这次请求作废。 */
    token: number;
    /** 入队（菜单打开 / retry 重放）那一刻该 chat 是否本地占位：快照要用它，
     *  effect 消费时再读 `localChatIds` 可能已被列表刷新清掉。 */
    wasLocal: boolean;
    nonce: number;
  } | null>(null);
  // 跨挂载的「编辑代次」：抽屉关闭会卸载 Sidebar，本地 seq 管不住旧实例的 retry。
  // 任何一次编辑开始都推进代次；retry 只有在代次未变（没有更新的一次编辑）时才重放。
  // ref 供回调即时判断，state 供渲染过滤「已排队的旧请求」。
  /** 每次编辑开始时该 chat 是否本地占位：失败重试的条件快照（`localChatIds` 会被
   *  列表刷新清掉，失败时再读会得到 false）。 */
  const renameWasLocal = useRef<Record<string, boolean>>({});
  const renameEditEpoch = useRef(0);
  const [renameEpoch, setRenameEpoch] = useState(0);
  const bumpRenameEdit = useCallback(() => {
    const next = renameEditEpoch.current + 1;
    renameEditEpoch.current = next;
    setRenameEpoch(next);
    return next;
  }, []);
  const beginRenameEdit = useCallback(
    (chatId?: string, isRetry = false, wasLocal?: boolean) => {
      if (chatId) {
        // 编辑开始时捕获「是否本地占位」：提交前列表刷新可能把 localChatIds 清掉，
        // 失败时再读会漏掉「占位首建后改名」的重试机会。菜单/fallback 传请求入队时的
        // 快照；双击没传就实时算（同步进入编辑，不存在刷新窗口）。retry 重入沿用既有
        // 快照；缺失（已被 bumpChatEpoch 清掉）视为不可证明 → 不自动重试。
        renameWasLocal.current[chatId] = nextPlaceholderSnapshot(
          renameWasLocal.current[chatId],
          isRetry,
          wasLocal ?? localChatIds.current.has(chatId),
        );
      }
      return bumpRenameEdit();
    },
    [bumpRenameEdit],
  );
  // 只结束「当前这一次」编辑：旧编辑的迟到回执不能推进代次（否则会把新编辑的 retry
  // 资格也作废）。
  const endRenameEdit = useCallback(
    (token: number) => {
      if (token === renameEditEpoch.current) bumpRenameEdit();
    },
    [bumpRenameEdit],
  );
  const requestRename = useCallback(
    (chatId: string, title: string, recordId?: number, wasLocal?: boolean) => {
      // 菜单发起新编辑 = 新代次：立刻作废旧编辑的 retry 资格。否则请求已排队、Sidebar
      // 还没消费的那一小段里，旧编辑的迟到失败仍会被重放并把这次请求覆盖掉。
      const token = bumpRenameEdit();
      setRenameRequest((prev) => ({
        chatId,
        title,
        recordId,
        token,
        // 菜单打开时的成对快照优先；缺失（其它入口）才看点击时的实时值。
        wasLocal: resolveRequestRenameWasLocal(
          wasLocal,
          localChatIds.current.has(chatId),
        ),
        nonce: (prev?.nonce ?? 0) + 1,
      }));
    },
    [bumpRenameEdit],
  );
  const retryRename = useCallback(
    (chatId: string, title: string, recordId: number | undefined, token: number) => {
      if (token !== renameEditEpoch.current) return; // 已有更新的一次编辑，旧失败不回填
      setRenameRequest((prev) => ({
        chatId,
        title,
        recordId,
        draft: title,
        token,
        wasLocal: renameWasLocal.current[chatId] ?? false,
        nonce: (prev?.nonce ?? 0) + 1,
      }));
    },
    [],
  );
  // Sidebar 进入编辑态后清掉请求：否则抽屉开合导致的重挂会重放旧请求。
  // 只在 token 仍是当前请求时才清（并发的新请求不能被旧消费回执误清）。
  const clearRenameRequest = useCallback((token?: number) => {
    setRenameRequest((prev) =>
      token === undefined || prev?.token === token ? null : prev,
    );
  }, []);
  // 消费菜单请求的入口：入队 token 仍是当前代次才开启新编辑（effect 渲染下来后、执行前
  // 用户可能已双击了另一行）。双击仍走 `beginRenameEdit`（总是开启新编辑）。
  const beginRenameRequestEdit = useCallback(
    (
      requestToken: number,
      chatId?: string,
      isRetry = false,
      wasLocal = false,
    ) => {
      if (requestToken !== renameEditEpoch.current) return null;
      if (chatId) {
        // 用**请求入队时**捕获的占位快照（菜单点击 / retry 重放那一刻）：
        // effect 消费时再读 `localChatIds` 可能已被首条消息的列表刷新清掉。
        // retry 重入沿用既有快照（缺失视为不可证明，不自动重试）。
        renameWasLocal.current[chatId] = nextPlaceholderSnapshot(
          renameWasLocal.current[chatId],
          isRetry,
          wasLocal,
        );
      }
      return bumpRenameEdit();
    },
    [bumpRenameEdit],
  );
  // 已排队的请求只有在代次未被更新的编辑推进过时才交给 Sidebar：否则用户刚双击的那一行
  // 会被旧请求抢占（retry 入队后、Sidebar 消费前又双击了另一行）。
  const activeRenameRequest =
    renameRequest && renameRequest.token === renameEpoch ? renameRequest : null;
  // 两个 Sidebar（桌面 / 安卓抽屉）共用同一保存链路：失败弹提示并把异常抛回行内编辑，
  // 成功再回读库为准。
  // 同一会话的**写入**按 chat_id 串成 FIFO：提交后编辑态立即退出，用户可以马上再改再提交，
  // 两次后台写入若并发，后取得写锁的旧标题会覆盖新标题。列表回读放在队列**之外**：
  // 一次卡住的 `chat_list` 不能把后续提交挡在写队列里。
  const renameQueues = useRef(new Map<string, Promise<void>>());
  const renameChat = useCallback(
    async (
      id: string,
      title: string,
      recordId?: number,
    ): Promise<"ok" | "retry" | "stale"> => {
      const prev = renameQueues.current.get(id) ?? Promise.resolve();
      // 整个「首次写入 + 占位首建竞态的重试」都在队列里：重试直接调 api 会绕过 FIFO，
      // 让旧编辑的重试晚于用户新提交的改名 B 落库、把新标题覆盖回去。
      const run = (async () => {
        await prev.catch(() => {});
        try {
          await api.chatRename(id, title, recordId);
          return null;
        } catch (e) {
          const message = String(e);
          if (
            shouldAutoRetryPlaceholderRename(
              recordId,
              message,
              renameWasLocal.current[id] === true,
            )
          ) {
            // 占位会话在提交与回执之间被首条消息建了行（常见：新会话回答期间改名）：
            // 占位身份过期，但用户要改的就是这个本地新建会话。直接读一次列表拿新行
            // 主键（不触发全局刷新），带新身份重试一次；仍在队列内，顺序不破。
            try {
              // 定向查询单条记录主键（不拉整张列表，减少同 chat 改名队列的阻塞面）。
              const fresh = await api.chatRecordId(id);
              if (fresh !== null) {
                await api.chatRename(id, title, fresh);
                return null;
              }
            } catch (retryErr) {
              return String(retryErr);
            }
          }
          return message;
        }
      })();
      const tail = run.then(
        () => undefined,
        () => undefined,
      );
      renameQueues.current.set(id, tail);
      let failure: string | null;
      try {
        failure = await run;
      } finally {
        // 写入已结算：立刻放行下一次提交（不等列表回读）。
        if (renameQueues.current.get(id) === tail) renameQueues.current.delete(id);
      }
      // 记录可能已换代（同步删除后同 id 重建）：回读让界面与后续操作基于最新身份。
      if (failure !== null) {
        // 只有最终失败才提示（占位重试成功后不再误报失败）。
        setErrorToast(`重命名失败：${failure}`);
        // 回读放后台发起：写队列已放行，行内编辑要立刻拿到 retry 以便恢复草稿
        // （一次卡住的 chat_list 不能把重试也堵住）。
        void refreshChats();
        // 身份冲突：不要带着过期 record_id 回到编辑态重试（只会反复失败）。
        return failure.includes("会话记录已变化") ? "stale" : "retry";
      }
      // 未落库的空会话只在 `chats` 占位里，refreshChats 不会带回标题：占位标题同步记到
      // `localTitles`（列表回读按它合并），并同步更新 `chatsRef`/状态避免闪回旧名。
      // 空标题记 `null`：表示「恢复派生名」，首条消息仍可派生（与「自定义叫新对话」区分）。
      // **已落库的会话不做乐观更新**——提交与回执之间同步可能已让同键新记录替换了旧记录，
      // 旧回执按 chat_id 写标题会污染新行；统一交给随后的回读以库为准。
      if (recordId === undefined) {
        localTitles.current[id] = title ? title : null;
        const displayTitle = title || "新对话";
        chatsRef.current = chatsRef.current.map((c) =>
          c.chat_id === id && c.record_id === undefined
            ? { ...c, title: displayTitle }
            : c,
        );
        setChats((prevChats) =>
          prevChats.map((c) =>
            c.chat_id === id && c.record_id === undefined
              ? { ...c, title: displayTitle }
              : c,
          ),
        );
      }
      await refreshChats();
      return "ok";
    },
    [refreshChats],
  );

  // 会话右键菜单：记录目标会话与弹出行位置。
  const [chatMenu, setChatMenu] = useState<{
    chatId: string;
    title: string;
    /** 打开菜单时那一行的记录主键/代次：刷新后同键重建时菜单立即失效。 */
    recordId?: number;
    /** 打开菜单那一刻该 chat 是否本地占位：与 recordId **成对**捕获——点击「重命名」
     *  之前首条消息可能已建行并清掉 `localChatIds`，点击时再读会丢占位快照。 */
    wasLocal: boolean;
    epoch: number;
    x: number;
    y: number;
    // 打开菜单的触发元素（「···」钮 / 会话行）：菜单卸载后键盘/读屏焦点
    // 的返还锚点（导出对话框关闭时用）。
    trigger: HTMLElement | null;
  } | null>(null);
  // 菜单定位收口（Chat 消息菜单同款 place() 模式）：菜单高度随「移到项目」等
  // 行数浮动，打开入口只按点击点粗夹了上下界（远小于实际高度），高菜单会探出
  // 视口下沿——容器内没有可滚动的溢出时，越界的项既看不见也够不到（长按菜单
  // 「划不动」的主因之一；另一主因是安卓 WebView 83 不认 max-h 里的 dvh）。
  // top/left 只由本 effect 管理（style prop 不含它们，重渲染不会把打开时的旧
  // 公式写回）；视口变化（缩窗/转屏）时按新宽高重测。useLayoutEffect 绘制前
  // 生效，无首帧跳位。真放不下时贴边，由容器 max-h + overflow-y-auto 兜底滚动。
  const chatMenuRef = useRef<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    const el = chatMenuRef.current;
    if (!el || !chatMenu) return;
    const place = () => {
      // 绝对定位的自动宽度受旧 left 限制（可用宽度 = 视口 - left）：先把
      // left 落到 8px（最大可用宽度）测出稳定宽度，再按它夹紧 left——
      // 夹紧后可用宽度仍 ≥ 实测宽度，宽度不再变化，一次收敛。
      el.style.left = "8px";
      const maxLeft = window.innerWidth - 8 - el.offsetWidth;
      el.style.left = `${Math.max(8, Math.min(chatMenu.x, maxLeft))}px`;
      const maxTop = window.innerHeight - 8 - el.offsetHeight;
      el.style.top = `${Math.max(8, Math.min(chatMenu.y, maxTop))}px`;
    };
    place();
    window.addEventListener("resize", place);
    return () => window.removeEventListener("resize", place);
  }, [chatMenu]);
  // 刷新后同键记录已变化（或消失）：旧菜单失效，避免用旧标题删到新记录。
  useEffect(() => {
    if (!chatMenu) return;
    const current = chats.find((c) => c.chat_id === chatMenu.chatId);
    const epoch = chatEpoch.current.get(chatMenu.chatId) ?? 0;
    if (
      !current ||
      !menuIdentityStillValid(chatMenu, current.record_id, epoch)
    ) {
      setChatMenu(null);
    }
  }, [chatMenu, chats]);
  // 菜单外按下或 Esc 关闭；菜单内点击交给菜单项自己的 onClick。
  // 在会话行上右键时不关闭——行处理器会把菜单移到新位置。
  useEffect(() => {
    if (!chatMenu) return;
    const onDown = (e: MouseEvent) => {
      const t = e.target as Element | null;
      if (t?.closest?.("[data-chat-menu]")) return;
      setChatMenu(null);
    };
    const onCtx = (e: MouseEvent) => {
      const t = e.target as Element | null;
      if (t?.closest?.("[data-chat-menu]") || t?.closest?.("[data-chat-row]")) return;
      setChatMenu(null);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setChatMenu(null);
    };
    window.addEventListener("mousedown", onDown);
    window.addEventListener("contextmenu", onCtx);
    window.addEventListener("keydown", onKey);
    return () => {
      window.removeEventListener("mousedown", onDown);
      window.removeEventListener("contextmenu", onCtx);
      window.removeEventListener("keydown", onKey);
    };
  }, [chatMenu]);

  // 导出完整聊天记录：「···」菜单 → 格式选择对话框 → 后端全量导出落盘
  // output/exports/ → 结果条（保存到本地 / 转发(仅安卓) / 打开）。取代旧的
  // Blob + <a download> 前端下载——安卓 WebView 对该下载原语静默 no-op（用户
  // 表现为点了没反应），且 Blob 拿不到带图 docx。
  const [exportFmtTarget, setExportFmtTarget] = useState<{
    chatId: string;
    title: string;
    recordId?: number;
  } | null>(null);
  const [exportFullBusy, setExportFullBusy] = useState(false);
  const [exportedFull, setExportedFull] = useState<string | null>(null);
  // 保存完成的行内反馈（保持结果条打开，成功态换按钮文案；错误才走 toast）。
  const [exportFullSaved, setExportFullSaved] = useState(false);
  // 结果条动作的 in-flight 标记：禁用对应按钮防重复点击。
  const [exportFullActing, setExportFullActing] = useState<
    "save" | "share" | "open" | null
  >(null);
  // 焦点管理：打开对话框前记下触发元素（会话行「···」钮），关闭时返还焦点；
  // 导出中全部按钮禁用时把焦点收进对话框容器（tabIndex=-1），Tab 不再逃出。
  const exportDialogRef = useRef<HTMLDivElement | null>(null);
  const exportReturnFocusRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    if (exportFmtTarget && exportFullBusy) exportDialogRef.current?.focus();
  }, [exportFmtTarget, exportFullBusy]);
  const closeExportDialog = () => {
    setExportFmtTarget(null);
    exportReturnFocusRef.current?.focus();
    exportReturnFocusRef.current = null;
  };
  const runChatExportFull = (fmt: "md" | "docx" | "html") => {
    if (!exportFmtTarget || exportFullBusy) return;
    setExportFullBusy(true);
    // Promise.resolve().then 包一层：invoke 同步抛错时 finally 也能复位 busy。
    Promise.resolve()
      .then(() =>
        api.chatExportFull(
          exportFmtTarget.chatId,
          exportFmtTarget.title,
          fmt,
          exportFmtTarget.recordId ?? null,
        ),
      )
      .then((rel) => {
        setExportFmtTarget(null);
        exportReturnFocusRef.current?.focus();
        exportReturnFocusRef.current = null;
        setExportFullSaved(false);
        setExportedFull(rel);
      })
      .catch((e) => setErrorToast(`导出失败: ${String(e)}`))
      .finally(() => setExportFullBusy(false));
  };

  // ---- 多端同步：会话包与「仅本机」 ----
  // 导出会话包：完整、可移植的一份（另一台设备上「导入会话包」能原样接回来）。落盘在
  // output/exports/，结果条与「导出完整聊天记录」共用。不需要开启同步。
  const exportBundle = (chatId: string, title: string) => {
    api
      .sessionExportBundle(chatId, title)
      .then((rel) => {
        setExportFullSaved(false);
        setExportedFull(rel);
      })
      .catch((e) => setErrorToast(`导出会话包失败: ${String(e)}`));
  };
  // 「仅本机」：这个会话不同步到其他设备。给已经同步过的会话打标记等于在其他设备上把它
  // 删掉，所以那种情况先弹应用内确认（localOnlyConfirm）。
  const [localOnlyConfirm, setLocalOnlyConfirm] = useState<{
    chatId: string;
    title: string;
    recordId?: number;
  } | null>(null);
  const localOnlyBusyRef = useRef(false);
  const setLocalOnly = (
    chatId: string,
    on: boolean,
    expectedRecordId?: number,
    confirmed = false,
  ) => {
    if (localOnlyBusyRef.current) {
      setErrorToast("上一个「仅本机」操作还在处理中，请稍候");
      return;
    }
    localOnlyBusyRef.current = true;
    api
      .syncSetLocalOnly(chatId, on, expectedRecordId, confirmed)
      .then(() => {
        loadSyncMarks();
        localOnlyBusyRef.current = false;
      })
      .catch((e) => {
        const message = String(e);
        if (on) {
          const matched = /需要确认#(\d+)/.exec(message);
          if (matched) {
            const rowId = Number(matched[1]);
            if (!rowId) {
              // 拿不到事务内行 ID：不做无身份的跨设备删除。
              localOnlyBusyRef.current = false;
              setErrorToast("无法确认要操作的会话记录，请刷新列表后重试");
              return;
            }
            const row = chatsRef.current.find((c) => c.chat_id === chatId);
            setLocalOnlyConfirm({
              chatId,
              title: row?.title || chatId,
              recordId: rowId,
            });
            // 占用保留到用户确认/取消，避免另一条请求替换确认目标。
            return;
          }
        }
        localOnlyBusyRef.current = false;
        setErrorToast(message);
      });
  };
  // 导入会话包：选一个文件 → 读成文本 → 后端新建一个会话（从不覆盖已有的）→ 打开它。
  const importInputRef = useRef<HTMLInputElement | null>(null);
  const [importBusy, setImportBusy] = useState(false);
  const bundleImportInFlight = useRef(false);
  const importBundle = (file: File) => {
    if (importBusy) return;
    // 与后端的上限一致：超了就不往内存里读了。
    if (file.size > 50 * 1024 * 1024) {
      setErrorToast("会话包太大（超过 50 MB）");
      return;
    }
    requestLeave(() => {
      // 导航代次快照（codex r4 P2）：导入是异步长操作，期间用户可能已建立
      // 新的导航意图（打开对比页/其它会话）——过期回执只刷新数据，不硬拉
      // 当前页。
      const fgAtImport = fgEpochRef.current;
      setImportBusy(true);
      bundleImportInFlight.current = true;
      file
        .text()
        .then((text) => api.sessionImportBundle(text))
        .then(async (imported) => {
          // revive 先行（r49 P2-1）：核验通过（true）才推进代次 / 清草稿 /
          // 打开；false（清理占位中 / 身份核验未过）提示并中止，不动同键
          // 页面状态。行身份随导入结果传入（r47 P1-4）。
          const revived = await api
            .sessionRevive(imported.chat_id, imported.session_id)
            // IPC 异常（agent 未启动等）按【未复活】处理（r51 P2-1）：
            // 不再当成功继续清页面状态。
            .catch(() => false);
          if (!revived) {
            setErrorToast("系统正在执行清理 / 维护操作，请稍后重试。");
            return;
          }
          // 核验通过：推进代次（旧删除确认立即失效），再刷新/打开。
          bumpChatEpoch(imported.chat_id);
          if (imported.chat_id === activeIdRef.current) {
            // 必须在等待刷新前清：等待期间用户切走会把旧草稿重新暂存。
            chatDraftRef.current = "";
            setChatDraft("");
          }
          await refreshChats();
          void loadSyncMarks();
          // 数据已刷新；导航仅在同一批意图仍有效时执行（codex r4 P2）。
          if (fgEpochRef.current !== fgAtImport) return;
          if (imported.channel === "desktop") openChatChecked(imported.chat_id);
        })
        .catch((e) => setErrorToast(String(e)))
        .finally(() => {
          bundleImportInFlight.current = false;
          setImportBusy(false);
        });
    });
  };

  // 移动端抽屉的上下文/内存状态（桌面由右侧 TaskPanel 承担，互不影响）。
  // 任务概览不内嵌抽屉（具体任务状态展示不下），改为侧边栏同级入口 +
  // 专门详情页（TaskOverviewPanel）。
  const [mobileUsage, setMobileUsage] = useState<UsageSnapshot | null>(null);
  // 轮询单飞：下一次估算在上一次返回后才安排；序号再挡一次乱序/旧响应。
  const usageSeq = useRef(0);
  // 单飞与「待补跑」状态放在组件级：切换会话会重建轮询 effect，但后端估算锁是进程级
  // 单飞的——新 effect 直接发请求会撞上旧请求持有的锁（返回「仍在进行」），旧请求结束时
  // 又因为实例已 stopped 不会补跑新会话。这里让旧请求结束后交给「当前最新 effect」的函数。
  const usageInFlight = useRef(false);
  const usagePending = useRef(false);
  /** 立即补一次估算（turn / 命令收尾、跨会话切换后补跑）：指向当前 effect 的单次估算。 */
  const usageRefreshRef = useRef<(() => void) | null>(null);
  // 会话输入草稿（App 持有：Chat 随页面切换卸载重挂载时未发送内容不丢，
  // 分享/采集预填也直接写入这里）。
  const [chatDraft, setChatDraft] = useState("");
  const chatDraftRef = useRef(chatDraft);
  chatDraftRef.current = chatDraft;
  // 系统分享待放置载荷队列：回执可能连续到达，确认期间新到的保留到下一轮。
  const [shareQueue, setShareQueue] = useState<Array<{ id: number; text: string }>>([]);
  const shareQueueRef = useRef(shareQueue);
  shareQueueRef.current = shareQueue;
  const shareSeq = useRef(0);
  const pushShare = useCallback((text: string) => {
    const item = { id: ++shareSeq.current, text };
    const next = [...shareQueueRef.current, item];
    shareQueueRef.current = next;
    setShareQueue(next);
  }, []);
  const consumeShare = useCallback((ids: Set<number>) => {
    const next = shareQueueRef.current.filter((q) => !ids.has(q.id));
    shareQueueRef.current = next;
    setShareQueue(next);
    return next.length;
  }, []);
  const cancelShareChooser = useCallback(() => {
    const ids = shareChooserIdsRef.current;
    shareChooserIdsRef.current = new Set();
    chooserOwnerRef.current = null;
    setShareChooserOpen(false);
    const left = consumeShare(ids);
    if (left > 0) setShareChooserPending(true);
  }, [consumeShare]);
  const [shareChooserOpen, setShareChooserOpen] = useState(false);
  const shareChooserOpenRef = useRef(false);
  shareChooserOpenRef.current = shareChooserOpen;
  const [shareChooserPending, setShareChooserPending] = useState(false);
  const shareChooserIdsRef = useRef<Set<number>>(new Set());
  /** 同步仲裁：同一时刻最多一个选择器持有（state/ref 要等渲染，拦不住同帧交错）。 */
  const chooserOwnerRef = useRef<"share" | "forward" | null>(null);
  const [forwardChooserOpen, setForwardChooserOpen] = useState(false);
  const forwardChooserOpenRef = useRef(false);
  forwardChooserOpenRef.current = forwardChooserOpen;
  const docChooserRef = useFocusTrap<HTMLDivElement>(
    docBrowserOpen && !permQueue.length
      ? forwardChooserOpen ? "forward" : shareChooserOpen ? "share" : null
      : null,
  );
  useEffect(() => {
    // 环形上下文按钮 + 侧栏用量卡都复用同一快照；ready 即轮询（设置覆盖层打开时
    // Chat 仍挂载，侧栏也可能可见）。
    if (agentState !== "ready") return;
    let stopped = false;
    let usageTimer: number | undefined;
    let usageRetryTimer: number | undefined;
    // 连续短补跑次数上限：后端估算锁可能被超时任务长时间占着，无限快速重试只会空转。
    let usageRetryCount = 0;
    // 切会话先清掉上一会话的百分比，避免环形按钮最多 5s 显示错数据。
    setMobileUsage(null);
    const tickOnce = async (): Promise<void> => {
      if (usageInFlight.current) {
        // 估算在途：只登记待补跑。直接并发会撞后端的单飞守卫（返回「仍在进行」），
        // 新序号还会把在途的成功结果丢掉，环形反而要多等一轮。
        usagePending.current = true;
        return;
      }
      usageInFlight.current = true;
      const seq = ++usageSeq.current;
      try {
        const snapshot = await api.usageSnapshot(activeId);
        if (!stopped && seq === usageSeq.current) setMobileUsage(snapshot);
        usageRetryCount = 0;
        if (usageRetryTimer !== undefined) {
          window.clearTimeout(usageRetryTimer);
          usageRetryTimer = undefined;
        }
      } catch (e) {
        // agent 未启动等瞬时错误：保留上次快照。可重试的两类：
        // - 「仍在进行」：上一个估算超过 20s IPC 超时、后台任务仍持锁；
        // - 「上下文估算超时」：本次估算超时，锁可能马上释放。
        // 短延迟补跑（连续次数有上限），定时轮询继续兜底。
        const text = String(e);
        const retryable = text.includes("仍在进行") || text.includes("上下文估算超时");
        if (!stopped && retryable && usageRetryTimer === undefined && usageRetryCount < 3) {
          usageRetryCount += 1;
          usageRetryTimer = window.setTimeout(() => {
            usageRetryTimer = undefined;
            if (!stopped) usageRefreshRef.current?.();
          }, 1500);
        }
      } finally {
        usageInFlight.current = false;
        if (usagePending.current) {
          usagePending.current = false;
          // 交给「当前最新 effect」的估算函数：跨会话切换时旧请求结束后立即补跑新会话。
          usageRefreshRef.current?.();
        }
      }
    };
    const tickUsage = async () => {
      await tickOnce();
      // 单飞：上一次估算结束才排下一次；估算超过 5s 时不会堆叠在途请求。
      if (!stopped) usageTimer = window.setTimeout(tickUsage, 5000);
    };
    usageRefreshRef.current = () => void tickOnce();
    void tickUsage();
    return () => {
      stopped = true;
      if (usageRefreshRef.current) usageRefreshRef.current = null;
      if (usageTimer !== undefined) window.clearTimeout(usageTimer);
      if (usageRetryTimer !== undefined) window.clearTimeout(usageRetryTimer);
    };
  }, [agentState, activeId]);

  // 系统分享消费：其他应用分享进来的文件已由 Java 侧落盘 uploads/。
  // 轮询消费（应用运行中分享经 onNewIntent 也会写入）；消费后弹目标选择：
  // 多会话选一个，或发到新会话（用户要求）。
  useEffect(() => {
    if (agentState !== "ready") return;
    let polling = false;
    const check = async () => {
      if (polling) return;
      polling = true;
      try {
      // 原生每批分享一个文件；一次轮询把积压的批次全部领走（最多 20 批）。
      for (let i = 0; i < 20; i += 1) {
        const share = await api.consumePendingShare().catch(() => null);
        if (!share) return;
        const lines = share.files.map(
          (f) => `[附件] ${f}（已放入 agent 工作区）`,
        );
        const draft = [...lines, share.text ?? ""].filter(Boolean).join("\n");
        if (!draft) continue;
        pushShare(draft);
        if (
          permQueueRef.current.length > 0 ||
          leaveHead.current ||
          chooserOwnerRef.current !== null
        ) {
          setShareChooserPending(true);
        } else if (!shareChooserOpenRef.current) {
          chooserOwnerRef.current = "share";
          shareChooserIdsRef.current = new Set(shareQueueRef.current.map((q) => q.id));
          setShareChooserOpen(true);
        } else {
          // 选择器刚提交/关闭、React 还来不及把 openRef 置 false：交给调度，
          // 下一次渲染看到已关闭时补开，避免这批只入队不显示。
          setShareChooserPending(true);
        }
      }
      } finally {
        polling = false;
      }
    };
    void check();
    const timer = setInterval(check, 5000);
    return () => clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [agentState]);

  useEffect(() => {
    if (!shareChooserPending || permQueue.length > 0 || leaveConfirm || forwardChooserOpen) return;
    if (shareChooserOpenRef.current || chooserOwnerRef.current !== null) return;
    if (shareQueueRef.current.length === 0) {
      setShareChooserPending(false);
      return;
    }
    setShareChooserPending(false);
    chooserOwnerRef.current = "share";
    shareChooserIdsRef.current = new Set(shareQueueRef.current.map((q) => q.id));
    setShareChooserOpen(true);
  }, [
    forwardChooserOpen,
    leaveConfirm,
    permQueue.length,
    shareChooserPending,
    shareQueue.length,
    shareChooserOpen,
  ]);

  const placeShare = useCallback(
    (target: "new" | string) => {
      // 只处理选择器打开时绑定的批次；打开后新到的分享等下一轮。
      const ids = new Set(shareChooserIdsRef.current);
      const items = shareQueueRef.current.filter((q) => ids.has(q.id));
      if (items.length === 0) return;
      let claimed = false;
      const pending = items.map((q) => q.text).join("\n");
      const epochAtPick = target === "new" ? 0 : (chatEpoch.current.get(target) ?? 0);
      const recordAtPick =
        target === "new"
          ? undefined
          : chatsRef.current.find((c) => c.chat_id === target)?.record_id;
      if (target !== "new" && !chatsRef.current.some((c) => c.chat_id === target)) {
        setErrorToast("目标会话已经不存在了，请重新选择");
        void refreshChats();
        return;
      }
      setShareChooserOpen(false);
      chooserOwnerRef.current = null;
      const commit = () => {
        // 同一批选择只提交一次（重复点击/回调重入不重复追加）。
        if (claimed) return;
        chooserOwnerRef.current = null;
        // 等待窗口的新增脏文件终判用（codex r13 dsh P1）。
        const dirtyAtEntry = fileDirtyRef.current;
        const dirtyVerAtEntry = fileDirtyVersionRef.current;
        const targetStillValid = () => target === "new" || (
          (chatEpoch.current.get(target) ?? 0) === epochAtPick &&
          chatsRef.current.some((c) => c.chat_id === target && c.record_id === recordAtPick)
        );
        if (!targetStillValid()) {
          setErrorToast("目标会话已经不存在了，请重新选择");
          void refreshChats();
          setShareChooserPending(true);
          return;
        }
        const actual = shareQueueRef.current.filter((q) => ids.has(q.id));
        if (actual.length === 0) {
          claimed = true;
          return;
        }
        const actualText = actual.map((q) => q.text).join("\n");
        // 「新会话」：许可与取消接纳都完成后再消费与建号（codex r1-r10）：
        // 拒绝/取消失败时保留载荷并恢复选择器，不把文本写进旧会话草稿。
        // 文档覆盖对比页时，投递到已有会话也要先取得离开对比页的许可。
        if (target === "new" || (docBrowserOpen && multiOpenRef.current)) {
          // 分享「新会话」也是前景导航（codex r13 dsh P2）：与其它入口共用
          // 取消回执时，后发起的入口让前一个许可过期，防止双建空白会话。
          // 副作用：若随后的文件 gate 被拒绝，这次推进仍会让先前在途的
          // revive/导航许可过期——只造成保守放弃，无数据损失，接受。
          fgEpochRef.current += 1;
          void requestMultiNav(() => {
            if (claimed) return;
            // 提交时重新认领队列（codex r10 P2）：等待取消期间选择器可能
            // 因新载荷重开，旧回执不得写入用户已改投/丢弃的内容。
            const latest = shareQueueRef.current.filter((q) => ids.has(q.id));
            if (latest.length === 0) return;
            claimed = true;
            const latestText = latest.map((q) => q.text).join("\n");
            const remaining = consumeShare(new Set(latest.map((q) => q.id)));
            if (remaining > 0) setShareChooserPending(true);
            if (target === "new") createChatPlain(freshChatId());
            else void openChat(target, { preserveDraft: target === activeIdRef.current });
            setChatDraft((prev) => (prev ? prev + "\n" + latestText : latestText));
          }, () => targetStillValid() && shareQueueRef.current.some((q) => ids.has(q.id)),
          makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry)).then(
            (admitted) => {
              if (!admitted) setShareChooserPending(true);
            },
          );
          return;
        }
        claimed = true;
        const remaining = consumeShare(new Set(actual.map((q) => q.id)));
        if (remaining > 0) setShareChooserPending(true);
        void openChat(target, { preserveDraft: target === activeIdRef.current });
        setChatDraft((prev) => (prev ? prev + "\n" + actualText : actualText));
      };
      // 设置里编辑文件未保存时先确认；取消则恢复选择器，载荷保留在队列里。
      leaveSettingsRef.current(commit, () => setShareChooserPending(true));
    },
    [
      consumeShare,
      createChatPlain,
      docBrowserOpen,
      makeFileLeaveGate,
      openChat,
      refreshChats,
      requestMultiNav,
    ],
  );

  // 消息选择「发送到会话」：与系统分享同款目标选择器；选中后把打包文本并入
  // 目标会话草稿（可检查/编辑后发送，不直接触发 turn）。
  type ForwardAttachment = {
    rel: string;
    abs: string;
    name: string;
    identity: AttachmentInput;
  };
  const [forwardQueue, setForwardQueue] = useState<
    Array<{ id: number; text: string; attachment?: ForwardAttachment }>
  >([]);
  const forwardQueueRef = useRef(forwardQueue);
  forwardQueueRef.current = forwardQueue;
  const forwardSeq = useRef(0);
  const [forwardChooserPending, setForwardChooserPending] = useState(false);
  const forwardChooserIdsRef = useRef<Set<number>>(new Set());
  // 文档浏览器/转发带来的待附加文件：按目标会话暂存，目标 Chat 挂载后并入附件条。
  const [pendingAttachmentsByChat, setPendingAttachmentsByChat] = useState<
    Map<string, ForwardAttachment[]>
  >(new Map());
  const queuePendingAttachments = useCallback(
    (chatId: string, attachments: ForwardAttachment[]) => {
      if (attachments.length === 0) return;
      setPendingAttachmentsByChat((prev) => {
        const next = new Map(prev);
        const existing = next.get(chatId) ?? [];
        const seen = new Set(existing.map((attachment) => attachment.rel));
        const fresh = attachments.filter((attachment) => !seen.has(attachment.rel));
        if (fresh.length > 0) next.set(chatId, [...existing, ...fresh]);
        return next;
      });
    },
    [],
  );
  const enqueueForward = useCallback(
    (item: { text: string; attachment?: ForwardAttachment }) => {
      const queued = { id: ++forwardSeq.current, ...item };
      const next = [...forwardQueueRef.current, queued];
      forwardQueueRef.current = next;
      setForwardQueue(next);
      if (
        chooserOwnerRef.current !== null ||
        permQueueRef.current.length > 0 ||
        leaveHead.current
      ) {
        setForwardChooserPending(true);
      } else {
        chooserOwnerRef.current = "forward";
        forwardChooserIdsRef.current = new Set(forwardQueueRef.current.map((q) => q.id));
        setForwardChooserOpen(true);
      }
    },
    [],
  );
  const forwardToChat = useCallback((text: string) => {
    enqueueForward({ text });
  }, [enqueueForward]);
  const forwardFileToChat = useCallback(
    (file: { rel_path: string; name: string; mime: string; size: number; sha256: string }) => {
      enqueueForward({
        text: "",
        attachment: {
          rel: file.rel_path,
          abs: file.rel_path,
          name: file.name,
          identity: {
            rel_path: file.rel_path,
            name: file.name,
            mime: file.mime,
            size: file.size,
            sha256: file.sha256,
          },
        },
      });
    },
    [enqueueForward],
  );
  const consumeForward = useCallback((ids: Set<number>) => {
    const next = forwardQueueRef.current.filter((q) => !ids.has(q.id));
    forwardQueueRef.current = next;
    setForwardQueue(next);
    return next.length;
  }, []);
  const cancelForwardChooser = useCallback(() => {
    const ids = forwardChooserIdsRef.current;
    const cancelled = forwardQueueRef.current.filter((q) => ids.has(q.id));
    for (const item of cancelled) {
      if (item.attachment?.rel?.startsWith("uploads/forward/")) {
        void api.documentDiscardStaged(item.attachment.rel).catch(() => {});
      }
    }
    forwardChooserIdsRef.current = new Set();
    chooserOwnerRef.current = null;
    setForwardChooserOpen(false);
    const left = consumeForward(ids);
    if (left > 0) setForwardChooserPending(true);
  }, [consumeForward]);
  useEffect(() => {
    if (
      !forwardChooserPending ||
      permQueue.length > 0 ||
      leaveConfirm ||
      shareChooserOpen ||
      shareChooserPending
    )
      return;
    if (forwardChooserOpenRef.current || chooserOwnerRef.current !== null) return;
    if (forwardQueueRef.current.length === 0) {
      setForwardChooserPending(false);
      return;
    }
    setForwardChooserPending(false);
    chooserOwnerRef.current = "forward";
    forwardChooserIdsRef.current = new Set(forwardQueueRef.current.map((q) => q.id));
    setForwardChooserOpen(true);
  }, [
    forwardChooserPending,
    leaveConfirm,
    permQueue.length,
    forwardQueue.length,
    shareChooserOpen,
    shareChooserPending,
  ]);
  const placeForward = useCallback(
    (target: "new" | string) => {
      const ids = new Set(forwardChooserIdsRef.current);
      const items = forwardQueueRef.current.filter((q) => ids.has(q.id));
      if (items.length === 0) return;
      let claimed = false;
      const pending = items.map((q) => q.text).join("\n");
      const epochAtPick = target === "new" ? 0 : (chatEpoch.current.get(target) ?? 0);
      const recordAtPick =
        target === "new"
          ? undefined
          : chatsRef.current.find((c) => c.chat_id === target)?.record_id;
      if (target !== "new" && !chatsRef.current.some((c) => c.chat_id === target)) {
        setErrorToast("目标会话已经不存在了，请重新选择");
        void refreshChats();
        return;
      }
      setForwardChooserOpen(false);
      chooserOwnerRef.current = null;
      const commit = () => {
        // 同一批选择只提交一次（重复点击/回调重入不重复追加）。
        if (claimed) return;
        chooserOwnerRef.current = null;
        // 等待窗口的新增脏文件终判用（codex r13 dsh P1）。
        const dirtyAtEntry = fileDirtyRef.current;
        const dirtyVerAtEntry = fileDirtyVersionRef.current;
        const targetStillValid = () => target === "new" || (
          (chatEpoch.current.get(target) ?? 0) === epochAtPick &&
          chatsRef.current.some((c) => c.chat_id === target && c.record_id === recordAtPick)
        );
        if (!targetStillValid()) {
          setErrorToast("目标会话已经不存在了，请重新选择");
          void refreshChats();
          setForwardChooserPending(true);
          return;
        }
        const actual = forwardQueueRef.current.filter((q) => ids.has(q.id));
        if (actual.length === 0) {
          claimed = true;
          return;
        }
        const actualText = actual.map((q) => q.text).filter(Boolean).join("\n");
        const actualAttachments = actual
          .map((q) => q.attachment)
          .filter((attachment): attachment is ForwardAttachment => !!attachment);
        // 「新会话」：同分享路径（codex r1-r10）——许可与取消接纳都完成后
        // 再消费与建号。
        // 文档覆盖对比页时，投递到已有会话也要先取得离开对比页的许可。
        if (target === "new" || (docBrowserOpen && multiOpenRef.current)) {
          // 同分享路径（codex r13 dsh P2）：推进前景代次防许可并存。
          // gate 拒绝时该推进只造成保守放弃（同分享路径注释），接受。
          fgEpochRef.current += 1;
          void requestMultiNav(() => {
            if (claimed) return;
            // 同分享路径：提交时重新认领队列（codex r10 P2）。
            const latest = forwardQueueRef.current.filter((q) => ids.has(q.id));
            if (latest.length === 0) return;
            claimed = true;
            const latestText = latest.map((q) => q.text).filter(Boolean).join("\n");
            const latestAttachments = latest
              .map((q) => q.attachment)
              .filter((attachment): attachment is ForwardAttachment => !!attachment);
            const remaining = consumeForward(new Set(latest.map((q) => q.id)));
            if (remaining > 0) setForwardChooserPending(true);
            const chatId = target === "new" ? freshChatId() : target;
            if (target === "new") createChatPlain(chatId);
            else void openChat(chatId, { preserveDraft: chatId === activeIdRef.current });
            queuePendingAttachments(chatId, latestAttachments);
            if (latestText) {
              setChatDraft((prev) => (prev ? prev + "\n" + latestText : latestText));
            }
          }, () => targetStillValid() && forwardQueueRef.current.some((q) => ids.has(q.id)),
          makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry)).then(
            (admitted) => {
              if (!admitted) setForwardChooserPending(true);
            },
          );
          return;
        }
        claimed = true;
        const remaining = consumeForward(new Set(actual.map((q) => q.id)));
        if (remaining > 0) setForwardChooserPending(true);
        void openChat(target, { preserveDraft: target === activeIdRef.current });
        queuePendingAttachments(target, actualAttachments);
        if (actualText) {
          setChatDraft((prev) => (prev ? prev + "\n" + actualText : actualText));
        }
      };
      leaveSettingsRef.current(commit, () => setForwardChooserPending(true));
    },
    [
      consumeForward,
      createChatPlain,
      docBrowserOpen,
      makeFileLeaveGate,
      openChat,
      queuePendingAttachments,
      refreshChats,
      requestMultiNav,
    ],
  );

  // ---------------------------------------------------------------------------
  // 会话采集（拍照/拍视频/录音 → 编辑/三选 → 草稿预填）与 whisper 转写。
  // 采集期间轮询 capture_result.json（相机返回后 Java 落盘），结果分发：
  // photo → 编辑页；video/audio → 三选对话框；cancelled → 静默复位。
  // ---------------------------------------------------------------------------
  const [captureInFlight, setCaptureInFlight] = useState(false);
  const [photoEditor, setPhotoEditor] = useState<{ dataUrl: string; rel: string } | null>(null);
  const captureOpSeq = useRef(0);
  const [captureDialog, setCaptureDialog] = useState<{
    kind: "video" | "audio";
    rel: string;
    op: number;
  } | null>(null);
  /** 打开采集选择层：分配操作号，旧层的迟到回执不能改动后来的界面。 */
  const openCapture = useCallback((kind: "video" | "audio", rel: string) => {
    captureOpSeq.current += 1;
    setCaptureDialog({ kind, rel, op: captureOpSeq.current });
  }, []);
  const closeCaptureDialog = useCallback(() => {
    captureOpSeq.current += 1;
    setCaptureDialog(null);
  }, []);
  const [recording, setRecording] = useState<{ startedAt: number } | null>(null);
  const [recordingSeconds, setRecordingSeconds] = useState(0);
  const capturePollRef = useRef<number | null>(null);

  useEffect(() => {
    if (!recording) return;
    setRecordingSeconds(0);
    const timer = setInterval(() => {
      setRecordingSeconds((s) => s + 1);
    }, 1000);
    return () => clearInterval(timer);
  }, [recording]);

  const stopCapturePolling = useCallback(() => {
    if (capturePollRef.current !== null) {
      clearInterval(capturePollRef.current);
      capturePollRef.current = null;
    }
  }, []);

  // captureInFlight 的同步镜像（连点守卫读它，避免 setState 异步窗口）。
  const captureInFlightRef = useRef(false);
  useEffect(() => {
    captureInFlightRef.current = captureInFlight;
  }, [captureInFlight]);

  const startCapture = useCallback(
    async (kind: "photo" | "video") => {
      // 连点守卫用同步 ref：setState 是异步的且 useCallback 闭包捕获的是
      // 渲染时的旧值，两次快速点击都会读到 false 直接放行。
      if (captureInFlightRef.current) return;
      captureInFlightRef.current = true;
      setCaptureInFlight(true);
      try {
        const status = await api.captureStart(kind);
        if (status.startsWith("error:")) {
          setErrorToast(status.slice(6));
          captureInFlightRef.current = false;
          setCaptureInFlight(false);
          return;
        }
        // "ok" 或 "permission_requested"（系统弹窗授权后原生侧自动续跑本轮采集，
        // 结果都会写 capture_result.json，所以两种都要启动轮询）。
        if (status === "permission_requested") {
          setErrorToast("请在系统弹窗中允许相机权限");
        }
        stopCapturePolling();
        // 视频拍摄常态超 90s，且相机在前台会冻结 WebView 定时器——deadline
        // 只作为"原生永远不产结果"（拒绝权限等）的兜底，取宽 10 分钟。
        const deadline = Date.now() + 600_000;
        const dispatchResult = (result: { kind: string; file: string | null } | null) => {
          if (!result?.file) return; // 用户在系统相机里放弃了
          if (result.kind === "photo") {
            void api
              .mediaBase64(result.file)
              .then((payload) => {
                setPhotoEditor({
                  dataUrl: `data:${payload.mime};base64,${payload.base64}`,
                  rel: result.file as string,
                });
              })
              .catch((e) => {
                // 拍照读取失败不能静默：用户拍了照却什么都看不到。
                setErrorToast(`读取拍摄结果失败: ${String(e)}`);
              });
          } else {
            openCapture("video", result.file);
          }
        };
        capturePollRef.current = window.setInterval(() => {
          if (Date.now() > deadline) {
            // 超时收摊前先消费一次：定时器冻结会让超时判断先于结果落盘执行。
            stopCapturePolling();
            setCaptureInFlight(false);
            void api
              .consumeCaptureResult()
              .then(dispatchResult)
              .catch(() => {});
            return;
          }
          void api
            .consumeCaptureResult()
            .then((result) => {
              if (!result) return;
              stopCapturePolling();
              setCaptureInFlight(false);
              dispatchResult(result);
            })
            .catch(() => {});
        }, 1500);
      } catch (e) {
        setErrorToast(String(e));
        captureInFlightRef.current = false;
        setCaptureInFlight(false);
      }
    },
    [stopCapturePolling, setErrorToast],
  );

  const startRecording = useCallback(async () => {
    try {
      const status = await api.recordStart();
      if (status === "ok") {
        setRecording({ startedAt: Date.now() });
      } else if (status === "permission_requested") {
        setErrorToast("请在系统弹窗中允许麦克风权限");
        // 授权后原生侧自动开录：轮询感知，亮出录音条（30s 内未开录则放弃）。
        const deadline = Date.now() + 30_000;
        const poll = window.setInterval(() => {
          void api
            .recordActive()
            .then((active) => {
              if (active) {
                window.clearInterval(poll);
                setRecording({ startedAt: Date.now() });
              }
            })
            .catch(() => {});
          if (Date.now() > deadline) window.clearInterval(poll);
        }, 800);
      } else {
        setErrorToast(status.startsWith("error:") ? status.slice(6) : status);
      }
    } catch (e) {
      setErrorToast(String(e));
    }
  }, [setErrorToast]);

  const stopRecording = useCallback(async () => {
    try {
      const rel = await api.recordStop();
      setRecording(null);
      if (rel) openCapture("audio", rel);
      else setErrorToast("录音失败或时长过短");
    } catch (e) {
      setRecording(null);
      setErrorToast(String(e));
    }
  }, [setErrorToast]);

  const cancelRecording = useCallback(async () => {
    try {
      await api.recordCancel();
    } catch {
      // 尽力而为
    }
    setRecording(null);
  }, []);

  /** 采集/编辑产物 → 并入当前会话草稿（App 持有，切页不丢）。
   *  运行目录有未保存编辑时先过守卫；取消则保留编辑器和本次采集结果。 */
  const prefillCapture = useCallback(
    (draft: string, op?: number) => {
      // 旧采集层的迟到回执：层已关闭/换了新操作，直接丢弃。
      if (op !== undefined && op !== captureOpSeq.current) return;
      // 用最新的离开守卫（旧闭包可能捕获了干净的 fileDirty）。
      requestLeaveRef.current(() => {
        // 排队期间该操作可能已被关闭/替换：第二个确认不能再次提交。
        if (op !== undefined && op !== captureOpSeq.current) return;
        closeCaptureDialog();
        setPhotoEditor(null);
        setChatDraft((prev) => (prev ? prev + "\n" + draft : draft));
        setSettings(null);
        setActivity(null);
        setRoomId(null);
      });
    },
    [closeCaptureDialog],
  );

  /** 编辑照片发送：先过离开守卫，确认后才导出落盘（取消不产生新文件）。 */
  const photoOpSeq = useRef(0);
  const sendPhotoCapture = useCallback(
    (exportPhoto: () => Promise<string>) =>
      new Promise<void>((resolve, reject) => {
        // 绑定点击时的会话与操作号：写盘迟到或用户取消后，回执不得改动后来打开的界面。
        const op = ++photoOpSeq.current;
        const targetChat = activeIdRef.current;
        const targetEpoch = chatEpoch.current.get(targetChat) ?? 0;
        const targetRecord = chatsRef.current.find(
          (c) => c.chat_id === targetChat,
        )?.record_id;
        requestLeave(
          () => {
            if (
              op !== photoOpSeq.current ||
              (chatEpoch.current.get(targetChat) ?? 0) !== targetEpoch ||
              chatsRef.current.find((c) => c.chat_id === targetChat)?.record_id !==
                targetRecord
            ) {
              setErrorToast("目标会话已变化，照片没有发送；请重新选择会话后再发送");
              resolve();
              return;
            }
            void exportPhoto()
              .then((rel) => {
                if (op !== photoOpSeq.current) {
                  resolve();
                  return;
                }
                if (
                  (chatEpoch.current.get(targetChat) ?? 0) !== targetEpoch ||
                  chatsRef.current.find((c) => c.chat_id === targetChat)?.record_id !==
                    targetRecord
                ) {
                  // 目标会话已被同键替换：不把旧附件写进新记录；保留编辑页重新发送。
                  setErrorToast("目标会话已变化，照片没有发送；请重新选择会话后再发送");
                  resolve();
                  return;
                }
                const draft = `[附件] ${rel}（已放入 agent 工作区）`;
                if (activeIdRef.current === targetChat) {
                  setChatDraft((prev) => (prev ? prev + "\n" + draft : draft));
                  setSettings(null);
                  setActivity(null);
                  setRoomId(null);
                } else {
                  // 已切到别的会话：附件进入原会话的草稿，切回时恢复。
                  const prev = draftByChat.current.get(targetChat) ?? "";
                  draftByChat.current.set(targetChat, prev ? prev + "\n" + draft : draft);
                }
                setPhotoEditor(null);
                resolve();
              })
              .catch((e) => {
                setErrorToast(String(e));
                reject(e);
              });
          },
          () => reject(new Error("已取消")),
        );
      }),
    [requestLeave, setErrorToast],
  );

  /** 采集产物保存到系统相册（编辑页「保存到本地」）。 */
  const saveCaptureLocal = useCallback(
    (rel: string, kind: "photo" | "video" | "audio") => {
      void api
        .saveToGallery(rel, kind)
        .then((result) => {
          if (result === "permission_requested") {
            setErrorToast("请在系统弹窗中授权存储权限后重试");
          } else {
            setErrorToast(
              `已保存到相册（${kind === "photo" ? "图片" : kind === "video" ? "视频" : "音乐"}/RClaw）`,
            );
          }
        })
        .catch((e) => setErrorToast(String(e)));
      setPhotoEditor(null);
    },
    [setErrorToast],
  );

  /** 丢弃编辑（取消）：删除采集原图。 */
  const discardPhotoEditor = useCallback(() => {
    photoOpSeq.current += 1; // 使在途发送回执失效
    if (photoEditor) {
      void api.discardCapture(photoEditor.rel).catch(() => {});
    }
    setPhotoEditor(null);
  }, [photoEditor]);

  /** 附件菜单动作分发：拍照/拍视频走系统相机，录音走应用内录音条。 */
  const handleCaptureAction = useCallback(
    (kind: "photo" | "video" | "audio") => {
      if (kind === "audio") {
        void startRecording();
      } else {
        void startCapture(kind);
      }
    },
    [startRecording, startCapture],
  );

  // 系统返回键关一层弹层（与视觉层级无关，按打开先后响应；未注册的弹层
  // 返回键落到抽屉逻辑）。授权弹窗返回 = 拒绝（不响应会卡住队列，后端超时
  // 同样按拒绝兜底）。
  useBackClose(shareChooserOpen && permQueue.length === 0, cancelShareChooser);
  useBackClose(forwardChooserOpen && permQueue.length === 0, cancelForwardChooser);
  useBackClose(chatMenu !== null, () => setChatMenu(null));
  // 项目弹层接返回键（r1 P2-2）：编辑弹窗 > 删除确认（后注册的先收）。
  // 编辑弹窗在保存中不响应返回（r9-P2-4）：部分失败时要保留待重试草稿。
  useBackClose(projectDeleteConfirm !== null, () => setProjectDeleteConfirm(null));
  useBackClose(
    projectEditor !== null,
    () => {
      if (!projectEditorBusy) setProjectEditor(null);
    },
  );
  useBackClose(
    exportFmtTarget !== null && !exportFullBusy,
    () => closeExportDialog(),
  );
  useBackClose(deleteConfirm !== null && permQueue.length === 0, () => setDeleteConfirm(null));
  useBackClose(bulkCleanupOpen && permQueue.length === 0, () => setBulkCleanupOpen(false));
  useBackClose(batchDeleteConfirm !== null && permQueue.length === 0, () =>
    setBatchDeleteConfirm(null),
  );
  useBackClose(batchArchiveConfirm !== null && permQueue.length === 0, () =>
    setBatchArchiveConfirm(null),
  );
  useBackClose(roomDeleteConfirm !== null && permQueue.length === 0, () => setRoomDeleteConfirm(null));
  useBackClose(permQueue.length > 0, () => answerPermission(false));
  useBackClose(photoEditor !== null && permQueue.length === 0, discardPhotoEditor);
  useBackClose(captureDialog !== null && permQueue.length === 0, closeCaptureDialog);
  useBackClose(recording !== null && permQueue.length === 0, () => void cancelRecording());
  const leaveSettings = useCallback(
    (after: () => void, onCancel?: () => void) => {
      if (settings && fileDirty) requestLeave(after, onCancel);
      else after();
    },
    [fileDirty, requestLeave, settings],
  );
  useBackClose(groupCreateOpen && permQueue.length === 0, () => setGroupCreateOpen(false));
  useBackClose(leaveConfirm !== null && permQueue.length === 0, () => {
    settleLeave(false);
  });
  const leaveSettingsRef = useRef(leaveSettings);
  leaveSettingsRef.current = leaveSettings;
  /** 列表入口打开会话：进守卫前预检（失效目标不弹放弃草稿），确认后再用
   *  最新列表复核（确认期间可能被删/重建）；bot 会话不在列表里，直接放行。 */
  const openChatChecked = useCallback(
    (
      id: string,
      opts?: {
        skipNewIdentity?: boolean;
        skipMultiLeave?: boolean;
        skipLeaveGuard?: boolean;
      },
    ) => {
      // 显式前景导航：推进代次（receive 回执用它判断导航意图是否已被更新
      // 的点击取代；codex r2 P2）。递归重入再 +1 无副作用（回执在递归前
      // 已结算）。
      fgEpochRef.current += 1;
      if (!id.startsWith("bot-") && !chatsRef.current.some((c) => c.chat_id === id)) {
        setErrorToast("会话已经不存在了");
        void refreshChats();
        return;
      }
      const openBody = () => {
        // 等待窗口的新增脏文件终判用（codex r13 dsh P1）：入口守卫刚确认
        // 过的旧脏不重复弹窗（版本变化视为新脏）。
        const dirtyAtEntry = fileDirtyRef.current;
        const dirtyVerAtEntry = fileDirtyVersionRef.current;
        if (!id.startsWith("bot-") && !chatsRef.current.some((c) => c.chat_id === id)) {
          setErrorToast("会话已经不存在了");
          void refreshChats();
          return;
        }
        // 对比页离开**异步准入**（codex r1-r10 收口）：忙碌时确认后等取消被
        // 后端接纳再关页；取消失败/许可过期时导航不提交、用户留在本页。
        // revive/换代/墓碑清理都在准入之后执行——拒绝时不白白复活 Bot。
        // 递归重入带 skipMultiLeave（准入已在首次调用完成）。
        void (async () => {
        const needsApproval = !opts?.skipMultiLeave;
        let approval: ReturnType<typeof captureMultiApproval> | null = null;
        if (
          !opts?.skipNewIdentity &&
          id.startsWith("bot-") &&
          !chatsRef.current.some((c) => c.chat_id === id) &&
          // 本地仍有活身份的缺行 Bot（乐观行被列表合并暂时摘掉的首轮、恢复标记
          // 还在的刚打开会话）不算「新身份」：返回同一 Bot 不能换代清掉它的有效
          // 队列——只有四处标记都缺席（删除后从「与智能体对话」重新开始、或全新
          // Bot 首聊）才视为新身份。
          isBusyTrue(busyByChatRef.current, id) === false &&
          !restoredChats.current.has(id) &&
          !pendingFirstSend.current.has(id) &&
          !localChatIds.current.has(id)
        ) {
          // 许可先行、**不关页**（codex r5/r10 P1）：复活失败/许可过期时用户
          // 留在原对比页、轮次不被误取消；复活成功且许可仍有效后才等取消被
          // 后端接纳并关页。非 revive 路径没有前置 await，由 requestMultiNav
          // 统一确认（避免双弹窗，codex r11）。
          if (needsApproval) {
            if (!approveMultiNav()) return;
            approval = captureMultiApproval();
          }
          // revive 先行（r53 P2-1）：bump（清同键队列 / 墓碑）与 gone 标记
          // 清理都在确认开门成功之后——拒绝 / 异常不再留下已推进的代次与
          // 被清掉的本地标记。【只发起一次】解除——重入带 skipNewIdentity：
          // 离开守卫按当时状态复核，不再触发 revive。行已出现（首轮建成）
          // → 走列表入口（离开守卫按当时状态复核）；行仍缺 → 直接打开
          // （本轮 revive 已把未绑定首发门打开）。等待期间用户已切到别的
          // 会话 → 尊重导航，不把用户拉回来。
          // revive 在途期间**暂缓**应用在途对比新建回执（codex r5 P2
          // App:4563 / r6 P2 App:4566）：直接撤销会让 revive 失败（用户留在
          // 原页面）时新建的会话永远打不开。闸门结算后：成功=导航到 Bot，
          // 撤销令牌；失败且导航未变，回执按原判据继续处理。
          let resolveReviveGate: () => void = () => undefined;
          const reviveGate: Promise<void> = new Promise((resolve) => {
            resolveReviveGate = resolve;
          });
          reviveGateRef.current = reviveGate;
          const reopenedFrom = activeIdRef.current;
          // 许可/导航代次快照（codex r2）：回执仅在「发起时的意图仍是
          // 最新意图」时生效——期间任何显式前景导航（侧栏点击/新建对比等）
          // 都会推进 fgEpoch，旧回执不得清令牌/换代/覆盖导航。
          // 许可快照由分支入口统一捕获（codex r11：非 revive 路径由
          // requestMultiNav 自行确认，避免双弹窗）。
          api.sessionRevive(id)
            // IPC 异常按【未复活】处理（r51 P2-1）。
            .catch(() => false)
            .then((revived) => {
              // 闸门只在**终局**时结算（codex r13 dsh P2）：若在文件 gate /
              // 许可终判之前放行，等待中的对比新建回执会在「令牌未清 +
              // 对比页关着」的瞬间抢先拉开对比页，把随后建立的 Bot 导航盖
              // 在下面。只结算**自己这一笔**的闸门（codex r3 P2）——期间
              // 用户又发起另一笔 revive 时，旧回执不得清掉新闸门。
              const settleReviveGate = () => {
                if (reviveGateRef.current === reviveGate) {
                  reviveGateRef.current = null;
                }
                resolveReviveGate();
              };
              if (activeIdRef.current !== reopenedFrom) {
                settleReviveGate();
                return;
              }
              // 许可过期（前景导航/页内会话/活动代次任一变化）：放弃回执后
              // 续——不换代、不清令牌、不覆盖用户已建立的导航（revive 已在
              // 服务端发生，无法撤销，也不影响既有数据）。
              if (approval && !multiApprovalStillValid(approval)) {
                settleReviveGate();
                return;
              }
              if (!revived) {
                // 清理占位中（r47 P2-1）：身份尚未恢复——不打开、不把该键
                // 标成可发送（restoredChats 不加），给用户可见提示。对比页
                // 未被关闭（许可不关页，r2 P1）：用户留在原页面。
                setErrorToast("系统正在执行清理 / 维护操作，请稍后重试。");
                settleReviveGate();
                return;
              }
              // 复活成功且许可仍有效才关对比页（codex r10 P1）：忙碌时先等
              // 视图把取消交给后端并接纳，失败则留在原页。
              void (async () => {
                try {
                  if (needsApproval && approval && multiOpenRef.current) {
                    const invoker = leaveInvokerRef.current;
                    if (invoker && multiActivityRef.current.busy) {
                      const ok = await invoker();
                      if (!ok || !multiApprovalStillValid(approval)) return;
                    }
                    // 关页前的脏文件终判（codex r13 dsh P2）：revive 期间新增
                    // 的未保存编辑在这里确认——拒绝时不关页。
                    if (!(await makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry)())) {
                      return;
                    }
                    if (!multiApprovalStillValid(approval)) return;
                    setMultiOpen(false);
                  } else if (needsApproval) {
                    // 无对比页可关，但设置文件可能仍在编辑：同样终判（codex
                    // r13 dsh P2）。
                    if (!(await makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry)())) {
                      return;
                    }
                  }
                  // 许可/终判全部通过后才提交副作用（codex r13 dsh P2）：
                  // gate 拒绝或许可过期时，代次/令牌/消失标记不得先行推进。
                  // revive 成功 = 导航到 Bot：撤销在途新建回执。
                  multiCreatePendingRef.current = null;
                  // 确认开门成功：推进代次（旧删除确认立即失效）并结算旧
                  // 身份的消失标记（goneChatIds 不清掉的话，新行首次进入列表
                  // 会被当作「重现」再次换代，误清新首轮的队列）。
                  bumpChatEpoch(id);
                  goneChatIds.current.delete(id);
                  // 统一走守卫入口（skipNewIdentity 维持单次 revive；入口
                  // 文件守卫已在上面按最新状态终判过，skipLeaveGuard 避免
                  // 二次弹窗）。
                  openChatChecked(id, {
                    skipNewIdentity: true,
                    skipMultiLeave: true,
                    skipLeaveGuard: true,
                  });
                } finally {
                  // 所有终局（含 gate 拒绝/许可过期提前 return）都放行等待中
                  // 的新建回执（codex r13 dsh P2）：只有提交路径先清了令牌，
                  // 其他路径令牌保留，回执按原判据继续。
                  settleReviveGate();
                }
              })();
            });
          return;
        }
        if (needsApproval) {
          // 终判在关页之前（codex r12 P2）：等待取消回执期间目标被删时
          // 不关对比页。
          const admitted = await requestMultiNav(
            undefined,
            () =>
              id.startsWith("bot-") ||
              chatsRef.current.some((c) => c.chat_id === id),
            // 关页前的脏文件终判（codex r13 dsh P1）。
            makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry),
          );
          if (!admitted) {
            // 终判/许可失败时目标可能已消失（codex r13 dsh P2）：可见提示。
            if (
              !id.startsWith("bot-") &&
              !chatsRef.current.some((c) => c.chat_id === id)
            ) {
              setErrorToast("会话已经不存在了");
              void refreshChats();
            }
            return;
          }
          // 等待取消回执期间目标可能已被删除（codex r11 P2）：提交导航前
          // 重新核对身份。
          if (
            !id.startsWith("bot-") &&
            !chatsRef.current.some((c) => c.chat_id === id)
          ) {
            setErrorToast("会话已经不存在了");
            void refreshChats();
            return;
          }
        }
        void openChat(id);
        })();
      };
      // revive 递归重入时入口守卫已由调用方按最新状态终判（codex r13
      // dsh P2）：跳过重复弹窗；其余入口照常先过 leaveSettings。
      if (opts?.skipLeaveGuard) openBody();
      else leaveSettingsRef.current(openBody);
    },
    [
      approveMultiNav,
      bumpChatEpoch,
      captureMultiApproval,
      makeFileLeaveGate,
      multiApprovalStillValid,
      openChat,
      refreshChats,
      requestMultiNav,
    ],
  );

  /** 打开活动覆盖层（可选直达某条执行详情）。 */
  const openActivity = useCallback(
    (tab: "tasks" | "agents", agentId?: string) => {
      requestLeave(() => {
        // 显式前景导航（codex r3 P2）：活动/设置不改变 activeId，但同样是
        // 用户意图——推进前景代次，让在途的 revive/仅本机回执放弃覆盖。
        fgEpochRef.current += 1;
        // 同时撤销在途对比新建令牌（codex r4 基线 P2）：迟到的新建回执
        // 不得在设置/活动之下重新拉开对比页。
        multiCreatePendingRef.current = null;
        closeDrawer();
        setSettings(null);
        setRoomId(null);
        setActivity({ tab, view: agentId ? "detail" : "list", selectedId: agentId });
      });
    },
    [closeDrawer, requestLeave],
  );

  /** 打开设置（错误态把分区 clamp 到可修复集合；桌面默认上次分区/移动端列表）。 */
  const openSettings = useCallback(
    (section?: SettingsSection) => {
      const allowed: SettingsSection[] =
        agentState === "error" ? ["models", "appearance", "about"] : [];
      let next =
        section ??
        ((localStorage.getItem("rclaw_settings_section") as SettingsSection | null) ??
          "appearance");
      if (allowed.length > 0 && !allowed.includes(next)) next = "models";
      const explicit = section !== undefined || allowed.length > 0;
      requestLeave(() => {
        // 显式前景导航（codex r3 P2）：同 openActivity——设置/活动不改
        // activeId，但用户意图同样要推进前景代次；在途对比新建令牌一并
        // 撤销（codex r4 基线 P2）。
        fgEpochRef.current += 1;
        multiCreatePendingRef.current = null;
        try {
          localStorage.setItem("rclaw_settings_section", next);
        } catch {
          /* 忽略配额错误 */
        }
        closeDrawer();
        setActivity(null);
        setRoomId(null);
        setSettings({
          view: explicit || !compactLayout ? "section" : "list",
          section: next,
        });
      });
    },
    [agentState, compactLayout, closeDrawer, requestLeave],
  );

  /** 打开群房间（关闭设置/活动/抽屉）。确认后再复核房间仍在——守卫打开期间
   *  列表可能被同步刷新删掉；复用的快照/闭包不可信。 */
  const openRoom = useCallback(
    (id: string, options?: { skipLeaveGuard?: boolean }) => {
      // 显式前景导航：推进代次（同 openNewMultiChat）。
      fgEpochRef.current += 1;
      if (!roomsRef.current.some((room) => room.id === id)) {
        setErrorToast("这个群聊已经不存在了");
        void refreshRooms();
        return;
      }
      const openBody = () => {
        // 等待窗口的新增脏文件终判用（codex r13 dsh P1）。
        const dirtyAtEntry = fileDirtyRef.current;
        const dirtyVerAtEntry = fileDirtyVersionRef.current;
        if (!roomsRef.current.some((room) => room.id === id)) {
          setErrorToast("这个群聊已经不存在了");
          void refreshRooms();
          return;
        }
        // 对比页开着时先越过它（问题 4，第二次存在性检查之后——确认弹层
        // 期间房间可能被删）：忙碌确认后等取消被后端接纳再关页导航
        //（codex r8-r10）。
        void requestMultiNav(
          () => {
            // 等待取消回执期间房间可能被删（codex r11 P2）：提交导航前复核。
            if (!roomsRef.current.some((room) => room.id === id)) {
              setErrorToast("这个群聊已经不存在了");
              void refreshRooms();
              return;
            }
            closeDrawer();
            setSettings(null);
            setActivity(null);
            // 群聊导航已确立（codex r5 P2 App:4652）：重选当前房间不触发
            // [roomId] effect，这里同步撤销在途新建回执。
            multiCreatePendingRef.current = null;
            setRoomId(id);
          },
          // 终判在关页之前（codex r12 P2）：回执到达时房间已不存在则不关页。
          () => roomsRef.current.some((room) => room.id === id),
          // 关页前的脏文件终判（codex r13 dsh P1）。
          makeFileLeaveGate(dirtyAtEntry, dirtyVerAtEntry),
        ).then((admitted) => {
          if (admitted) return;
          // 终判/许可失败时房间可能已消失（codex r13 dsh P2）：可见提示。
          if (!roomsRef.current.some((room) => room.id === id)) {
            setErrorToast("这个群聊已经不存在了");
            void refreshRooms();
          }
        });
      };
      // 外层入口（侧栏/设置）可能已经跑过 leaveSettings 守卫（codex r13
      // dsh P2）：跳过内层重复弹窗，其余入口仍走自带守卫。
      if (options?.skipLeaveGuard) openBody();
      else requestLeave(openBody);
    },
    [closeDrawer, makeFileLeaveGate, refreshRooms, requestLeave, requestMultiNav],
  );

  /** 删除群聊：统一确认后执行（侧栏菜单 / 设置智能体分区同一入口）。 */
  const requestRoomDelete = useCallback(
    (room: GroupRoom) => {
      setRoomMenu(null);
      setRoomDeleteConfirm({ room });
    },
    [],
  );
  const confirmRoomDelete = useCallback(() => {
    const room = roomDeleteConfirm?.room;
    if (!room) return;
    setRoomDeleteConfirm(null);
    void api
      .groupDelete(room.id)
      .then(() => {
        if (roomIdRef.current === room.id) setRoomId(null);
        // 快照同步摘除（codex r12 P2）：列表回读完成前，导航终判不得再把
        // 已删房间当作存在——否则会在删除传播窗口里打开失效目标。
        const next = roomsRef.current.filter((r) => r.id !== room.id);
        roomsRef.current = next;
        setRooms(next);
        return refreshRooms();
      })
      .catch((e) => setErrorToast(String(e)));
  }, [roomDeleteConfirm, refreshRooms, setErrorToast]);

  // 桌面快捷键：Ctrl+K 搜索会话、Ctrl+N 新建、Ctrl+, 设置（输入框内不劫持 N）。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.ctrlKey || event.metaKey) || event.altKey) return;
      // 文档全屏时，快捷键不得在背后打开抽屉、新建会话或打开设置。
      if (docsVisibleRef.current) return;
      // 授权弹窗在顶层时不让快捷键打开背景抽屉/新会话/设置；批量确认框同理
      // （Ctrl+K 会把焦点移进被对话框盖住的背景搜索框）。
      if (permQueueRef.current.length > 0 || bulkOpenRef.current) return;
      const key = event.key.toLowerCase();
      if (key === "k") {
        if (settingsRef.current || activityRef.current || roomIdRef.current) return;
        event.preventDefault();
        if ((compactLayout || multiOpenRef.current) && !drawerOpenRef.current) {
          drawerViaBack.current = false;
          setDrawerOpen(true);
        }
        setTimeout(() => {
          document
            .querySelector<HTMLInputElement>('input[placeholder="搜索会话"]')
            ?.focus();
        }, 80);
      } else if (key === "n" && !event.shiftKey) {
        event.preventDefault();
        leaveSettingsRef.current(() => void newChat());
      } else if (key === ",") {
        event.preventDefault();
        openSettings();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [compactLayout, newChat, openSettings]);

  /** 统一导入入口：置 importInFlight 抑制导入期事件，按回执迁移界面状态。 */
  const importRaw = useCallback(
    async (content: string): Promise<ConfigImportOutcome> => {
      // 同步占用：ConfigPanel 卸载会丢失自己的 importing，App 层必须拒绝并发导入，
      // 否则先结束的请求会替后一个请求解除事件抑制。
      if (importLock.current) throw new Error("已有配置导入正在进行，请稍候");
      importLock.current = true;
      setImportInFlight(true);
      try {
        const outcome = await api.configImportRaw(content);
        if (!outcome.sync_reloaded) {
          setErrorToast("配置已写入，但同步引擎重载失败；请到「多端同步」检查。");
        }
        // 只有真正启动成功才迁移到 ready；失败/需要重启由调用方按回执提示，
        // 界面保持原状态（修复页/Wizard 不闪离）。
        if (outcome.started) {
          setAgentState("ready");
          void api.getStatus().then(applyStatus);
          void refreshChats();
        }
        return outcome;
      } finally {
        importLock.current = false;
        setImportInFlight(false);
      }
    },
    [applyStatus, refreshChats, setErrorToast],
  );

  let body: ReactNode;
  if (!status) {
    body = <div className="flex h-full items-center justify-center text-sm text-gray-500">加载中…</div>;
  } else if (status.wizard_needed) {
    // 首运行：配置向导。
    body = (
      <Wizard
        home={status.home}
        onImportRaw={importRaw}
        onDone={() => {
          // 导入路径的回执可能已把状态置为 ready；不要把它降回 starting 再等轮询。
          setAgentState((prev) => (prev === "ready" ? "ready" : "starting"));
          setStatus({ ...status, wizard_needed: false });
        }}
      />
    );
  } else {
    const activeBusy = busyFor(activeId);
    const activeEntries = entriesByChat.get(activeId) ?? [];
    const useDrawer = compactLayout || multiOpen;
    body = (
      <div className="flex h-full">
        {useDrawer && drawerOpen && <DrawerScrim onClose={closeDrawer} />}
        {useDrawer ? (
          drawerOpen ? (
            <Drawer>
              <Sidebar
                compact
                collapsed={false}
                chats={chats}
                rooms={rooms}
                activeId={activeId}
                activeRoomId={roomId ?? undefined}
                busyByChat={busyByChat}
                syncMarks={syncMarks}
                syncOn={syncOn}
                importBusy={importBusy}
                activityCount={liveCounts.active}
                activityPulse={liveCounts.running > 0}
                usage={mobileUsage}
                titleScroll={titleScroll}
                renameRequest={activeRenameRequest}
                onRenameRequestConsumed={clearRenameRequest}
                onRenameRequestStart={beginRenameRequestEdit}
                homePath={status?.home}
                onOpenChat={openChatChecked}
                onOpenRoom={(id) =>
                  leaveSettings(() => openRoom(id, { skipLeaveGuard: true }))
                }
                onChatMenu={(chatId, title, recordId, x, y, trigger) =>
                  setChatMenu({
                    chatId,
                    title,
                    recordId,
                    wasLocal: localChatIds.current.has(chatId),
                    epoch: chatEpoch.current.get(chatId) ?? 0,
                    x,
                    y,
                    trigger,
                  })
                }
                onRoomMenu={(room, x, y) => setRoomMenu({ room, x, y })}
                onRename={renameChat}
                onRenameRetry={retryRename}
                onRenameEditStart={beginRenameEdit}
                onRenameEditEnd={endRenameEdit}
                onArchive={(id, recordId) => void archiveChat(id, recordId)}
                onRestore={(id, recordId) => void restoreChat(id, recordId)}
                onDeleteChat={(id, title, recordId) => setDeleteConfirm({ chatId: id, title, epoch: chatEpoch.current.get(id) ?? 0, recordId })}
                onBulkCleanup={() => setBulkCleanupOpen(true)}
                onBatchDelete={(targets) => setBatchDeleteConfirm({ targets })}
                onBatchArchive={(targets) => setBatchArchiveConfirm({ targets })}
                bulkSelect={bulkSelect}
                onBulkSelectChange={setBulkSelect}
                onNewChat={() => leaveSettings(() => void newChat())}
                onNewLocalChat={() => leaveSettings(() => void newChat(true, true))}
                onImportBundle={importBundle}
                onOpenBotChat={(name) => openChatChecked(`bot-${name}`)}
                onOpenGroupCreate={() => {
                  fgEpochRef.current += 1;
                  groupCreateFgRef.current = fgEpochRef.current;
                  groupCreateSeqRef.current += 1;
                  setGroupCreateSeq(groupCreateSeqRef.current);
                  setGroupCreateOpen(true);
                }}
                // 窄屏（r4-P1）：抽屉 z 高于对比页，开对比页必须一并关抽屉
                //（openNewMultiChat 创建成功后自行关抽屉；失败不打开视图）。
                onOpenMultiChat={() => void openNewMultiChat()}
                multiChats={multiChats}
                onOpenMultiChatSession={openMultiChatSession}
                onDeleteMultiChat={(id, title) => void deleteMultiChat(id, title)}
                onRoomRename={renameRoom}
                onMultiRename={renameMulti}
                roomRenameRequest={roomRenameRequest}
                onRoomRenameRequestConsumed={() => setRoomRenameRequest(null)}
                onManageBots={() => openSettings("bots")}
                onOpenActivity={() => openActivity("tasks")}
                onOpenDocuments={openDocumentsBrowser}
                onOpenBrowser={() => {
                  void api.browserToggleVisible().catch(() => {});
                  closeDrawer();
                }}
                loadBots={loadBots}
                projects={projects}
                pendingProjectByChat={pendingProjectByChat}
                sourceOf={resolveChatSource}
                chatEpochOf={chatEpochOf}
                onNewChatInProject={(id) => void newChatInProject(id)}
                onProjectCreate={() => setProjectEditor({ id: null })}
                onProjectEdit={(id) => setProjectEditor({ id })}
                onProjectPin={projectPin}
                onProjectDelete={projectDelete}
                onProjectReorder={projectReorder}
                onMoveChatToProject={moveChatToProject}
                onOpenProjectManagement={() => openSettings("projects")}
                pendingAskChats={pendingAskChats}
              />
            </Drawer>
          ) : null
        ) : (
          <div
            className={`sidebar-bg flex shrink-0 flex-col overflow-hidden border-r border-[#2a2f3a] bg-[#12151d] ${
              sidebarCollapsed ? "w-14" : ""
            }`}
            style={sidebarCollapsed ? undefined : { width: leftWidth }}
          >
            <Sidebar
              compact={false}
              collapsed={sidebarCollapsed}
              onToggleCollapse={toggleSidebar}
              chats={chats}
              rooms={rooms}
              activeId={activeId}
              activeRoomId={roomId ?? undefined}
              busyByChat={busyByChat}
              syncMarks={syncMarks}
              syncOn={syncOn}
              importBusy={importBusy}
              activityCount={liveCounts.active}
              activityPulse={liveCounts.running > 0}
              usage={mobileUsage}
              titleScroll={titleScroll}
              renameRequest={activeRenameRequest}
              onRenameRequestConsumed={clearRenameRequest}
              onRenameRequestStart={beginRenameRequestEdit}
              homePath={status?.home}
              onOpenChat={openChatChecked}
              onOpenRoom={(id) =>
                leaveSettings(() => openRoom(id, { skipLeaveGuard: true }))
              }
              onChatMenu={(chatId, title, recordId, x, y, trigger) =>
                  setChatMenu({
                    chatId,
                    title,
                    recordId,
                    wasLocal: localChatIds.current.has(chatId),
                    epoch: chatEpoch.current.get(chatId) ?? 0,
                    x,
                    y,
                    trigger,
                  })
                }
              onRoomMenu={(room, x, y) => setRoomMenu({ room, x, y })}
              onRename={renameChat}
              onRenameRetry={retryRename}
              onRenameEditStart={beginRenameEdit}
              onRenameEditEnd={endRenameEdit}
              onArchive={(id, recordId) => void archiveChat(id, recordId)}
              onRestore={(id, recordId) => void restoreChat(id, recordId)}
              onDeleteChat={(id, title, recordId) => setDeleteConfirm({ chatId: id, title, epoch: chatEpoch.current.get(id) ?? 0, recordId })}
              onBulkCleanup={() => setBulkCleanupOpen(true)}
              onBatchDelete={(targets) => setBatchDeleteConfirm({ targets })}
              onBatchArchive={(targets) => setBatchArchiveConfirm({ targets })}
              bulkSelect={bulkSelect}
              onBulkSelectChange={setBulkSelect}
              onNewChat={() => leaveSettings(() => void newChat())}
              onNewLocalChat={() => leaveSettings(() => void newChat(true))}
              onImportBundle={importBundle}
              onOpenBotChat={(name) => openChatChecked(`bot-${name}`)}
              onOpenGroupCreate={() => {
                  fgEpochRef.current += 1;
                  groupCreateFgRef.current = fgEpochRef.current;
                  groupCreateSeqRef.current += 1;
                  setGroupCreateSeq(groupCreateSeqRef.current);
                  setGroupCreateOpen(true);
                }}
              onOpenMultiChat={() => void openNewMultiChat()}
              multiChats={multiChats}
              onOpenMultiChatSession={openMultiChatSession}
              onDeleteMultiChat={(id, title) => void deleteMultiChat(id, title)}
              onRoomRename={renameRoom}
              onMultiRename={renameMulti}
              roomRenameRequest={roomRenameRequest}
              onRoomRenameRequestConsumed={() => setRoomRenameRequest(null)}
              onManageBots={() => openSettings("bots")}
              onOpenActivity={() => openActivity("tasks")}
              onOpenDocuments={openDocumentsBrowser}
              loadBots={loadBots}
              projects={projects}
              pendingProjectByChat={pendingProjectByChat}
              sourceOf={resolveChatSource}
              chatEpochOf={chatEpochOf}
              onNewChatInProject={(id) => leaveSettings(() => void newChatInProject(id))}
              onProjectCreate={() => leaveSettings(() => setProjectEditor({ id: null }))}
              onProjectEdit={(id) => leaveSettings(() => setProjectEditor({ id }))}
              onProjectPin={projectPin}
              onProjectDelete={projectDelete}
              onProjectReorder={projectReorder}
              onMoveChatToProject={moveChatToProject}
              onOpenProjectManagement={() => openSettings("projects")}
              pendingAskChats={pendingAskChats}
            />
          </div>
        )}
        {!useDrawer && !sidebarCollapsed && <ResizeHandle onDrag={resizeLeft} />}

        {/* 主内容区：Chat 始终挂载（设置/活动/群聊为覆盖层）。 */}
        <div className="flex h-full min-h-0 min-w-0 flex-1 flex-col">
          {!multiOpen && (
            <SyncChatBar
              chatId={activeId}
              runningOn={syncMarks[activeId] ? syncMarks[activeId].running_on : undefined}
              onError={setErrorToast}
            />
          )}
          <div className="relative min-h-0 flex-1">
            {agentState === "starting" && (
              <div className="absolute bottom-0 left-0 right-0 top-0 flex h-full flex-col items-center justify-center gap-3 text-sm text-gray-400">
                <div className="h-8 w-8 animate-spin rounded-full border-2 border-indigo-500 border-t-transparent" />
                正在启动 RClaw…
                {agentError && <div className="text-red-400">{agentError}</div>}
              </div>
            )}
            {agentState === "error" && (
              <div className="absolute bottom-0 left-0 right-0 top-0 flex h-full flex-col items-center justify-center gap-2 px-8 text-center">
                <div className="text-sm text-red-400">agent 启动失败</div>
                <div className="max-w-lg text-xs text-gray-500">{agentError}</div>
                <div className="text-xs text-gray-600">
                  请检查 {status?.home}/rclaw.toml 的 provider 配置，或打开设置修复。
                </div>
                <button
                  onClick={() => openSettings("models")}
                  className="mt-2 rounded-lg bg-indigo-500/80 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500"
                >
                  打开设置（模型与配置）
                </button>
              </div>
            )}
            {agentState === "ready" && (
            <div ref={chatWrapRef} className="absolute bottom-0 left-0 right-0 top-0">
              <Chat
                key={`chat-${activeRecordNonce}`}
                recordEpoch={chatEpochLiveRef.current.get(activeId) ?? 0}
                recordId={
                  chats.find((c) => c.chat_id === activeId)?.record_id
                }
                transcriptRecordId={
                  historyRecordIdByChat.current.get(activeId) ??
                  chats.find((c) => c.chat_id === activeId)?.record_id
                }
                entries={activeEntries}
                busy={activeBusy}
                hasOlder={hasOlderByChat.get(activeId) ?? false}
                olderLoading={olderLoadingByChat.get(activeId) ?? false}
                onLoadOlder={() => void loadOlder(activeId)}
                onRetryPersist={(entry) => void retryPersist(activeId, entry.id)}
                pendingAttachments={pendingAttachmentsByChat.get(activeId) ?? []}
                onPendingAttachmentsConsumed={() =>
                  setPendingAttachmentsByChat((prev) => {
                    if (!prev.has(activeId)) return prev;
                    const next = new Map(prev);
                    next.delete(activeId);
                    return next;
                  })
                }
                onSend={handleSend}
                onCancel={handleCancel}
                onError={setErrorToast}
                onOpenDoc={openDocReader}
              workspacePendingFor={workspacePendingFor}
                draft={chatDraft}
                onDraftChange={setChatDraft}
                onCapture={isAndroidDevice() ? handleCaptureAction : undefined}
                onForwardToChat={forwardToChat}
                sessionKey={activeId}
                usage={mobileUsage}
                fontScale={chatFont}
                onFontScale={applyChatFont}
                onFork={handleFork}
                plans={plans}
                onPlanPause={handlePlanPause}
                askPanel={askPanel}
                workspaceDir={activeWorkspaceDir}
                queue={queueByChat.get(activeId) ?? []}
                onQueueEnqueue={(
                  text,
                  attachments,
                  expected,
                  sendTicket,
                  clientSendId,
                ) =>
                  enqueueQueued(
                    activeId,
                    text,
                    attachments,
                    expected,
                    sendTicket,
                    clientSendId,
                  )
                }
                onQueueRemove={(id) => removeQueued(activeId, id)}
                onQueueSendNow={(item) => {
                  void dispatchQueuedItem(activeId, item, true);
                }}
                suspended={otherOverlayOpen || docsVisible}
                futureThinkingCollapsed={futureThinkingCollapsed[activeId] ?? true}
                onToggleThinking={handleToggleThinking}
              />
            </div>
            )}
            {roomId && (
              <div className="absolute top-0 right-0 bottom-0 left-0 z-40 flex flex-col bg-[#0f131b]">
                <GroupRoomView
                  key={roomId}
                  id={roomId}
                  bots={botsForRoom}
                  titleScroll={titleScroll}
                  // 顶栏房间名优先用 App 的 rooms 快照（问题 1）：侧栏 ⋯ 改名
                  // 成功后 refreshRooms 即更新，开着的视图标题即时跟随，不必
                  // 为一个标题重拉整份历史（codex 评审）。
                  nameOverride={rooms.find((room) => room.id === roomId)?.name}
                  onError={(msg) => {
                    if (msg) setErrorToast(msg);
                  }}
                  onClose={() => setRoomId(null)}
                />
              </div>
            )}
            {multiOpen && (
              <MultiChatView
                onClose={() => setMultiOpen(false)}
                onError={(msg) => {
                  if (msg) setErrorToast(msg);
                }}
                initialChatId={multiTarget}
                navSeq={multiNav}
                onSessionChanged={() => void loadMultiChats()}
                onActiveChatChanged={(chatId) => {
                  multiActiveRef.current = chatId;
                }}
                onRegisterDeletedNotifier={(notify) => {
                  notifyMultiDeletedRef.current = notify;
                }}
                onRegisterCreateInvoker={(invoke) => {
                  invokeMultiCreateRef.current = invoke;
                }}
                onExternalDeleted={(id) => notifyMultiDeletedRef.current(id)}
                onAfterCreate={closeDrawer}
                // 侧栏改名的最新标题（问题 1）：顶栏与页内「会话」面板优先
                // 显示 briefs 里的标题，App 刷新 briefs 后改名立即可见。
                briefs={multiChats}
                // 在途请求上报（问题 4 / r3 P1）：侧栏显式导航据此决定是否
                // 先确认；gen 供异步回执校验许可是否仍属于同一个活动段。
                onBusyChanged={(busyFlag, gen) => {
                  multiActivityRef.current = { busy: busyFlag, gen };
                }}
                // 页内新建的导航意图（r3 P2）：App 推进前景代次，让较早的
                // revive/仅本机回执作废。
                onNavigateIntent={() => {
                  fgEpochRef.current += 1;
                }}
                // 页内切换/新建在等待取消回执后复核前景代次（codex r12
                // P2）：等待期间点了侧栏则页内导航让位。
                getForegroundEpoch={() => fgEpochRef.current}
                onRegisterLeaveInvoker={(invoke) => {
                  leaveInvokerRef.current = invoke;
                }}
                // 被设置/活动/抽屉覆盖时暂停本页的返回处理（r5 基线 P2 /
                // r6 基线 P2：安卓右滑抽屉叠在对比页上时，底层不得先消费
                // 返回；抽屉自身的菜单返回处理不受影响）。
                suspendBack={
                  settings !== null || activity !== null || drawerOpen || docsVisible
                }
                // 抽屉打开时让对比页退到遮罩下。
                blockPointer={drawerOpen}
              />
            )}
            {settings && (
              // 抽屉 scrim 与设置同为 z-40 且设置后渲染（codex r8 基线 P2）：
              // 抽屉开时设置层不接收指针，点击落到遮罩上收起抽屉。
              <div className={drawerOpen ? "pointer-events-none" : undefined}>
                <SettingsOverlay
                compact={compactLayout}
                state={settings}
                agentState={agentState}
                themes={THEMES}
                theme={theme}
                onTheme={applyTheme}
                chatFont={chatFont}
                onFont={applyChatFont}
                fontMin={CHAT_FONT_MIN}
                fontMax={CHAT_FONT_MAX}
                fontDefault={CHAT_FONT_DEFAULT}
                titleScroll={titleScroll}
                onTitleScroll={applyTitleScroll}
                slogans={slogans}
                sloganInterval={sloganInterval}
                onSlogansSaved={(prefs) => {
                  setSlogans(prefs.slogans);
                  setSloganInterval(prefs.interval_secs);
                }}
                onImportRaw={importRaw}
                rooms={rooms}
                onRoomsChanged={() => void refreshRooms()}
                projects={projects}
                onEditProject={(id) => setProjectEditor({ id })}
                onDeleteProject={projectDelete}
                // 项目恢复后若有被静默暂停的待归属（r17-P3-4 / r19-P2-1）：先刷
                // 项目快照让扫描按新真相裁决，再补一轮会话扫描让意图真正续跑。
                onProjectsChanged={() => {
                  void (async () => {
                    await refreshProjects();
                    if (pendingProjectRef.current.size > 0) void refreshChats();
                  })();
                }}
                onDeleteRoom={requestRoomDelete}
                onFactoryReset={async (name) => {
                  const id = `bot-${name}`;
                  // 确认框打开时的行号，不能让旧确认清空同步或导入重建的私聊。
                  const row = chats.find((c) => c.chat_id === id)?.record_id;
                  if (bundleImportInFlight.current) throw new Error("会话包导入中，请稍后再试");
                  if (isBusyTrue(busyByChatRef.current, id)) throw new Error("请先停止该智能体的私聊任务");
                  try {
                    await api.botFactoryReset(name, row);
                  } catch (e) {
                    // 后端删掉私聊后可能在重置配置/记忆时失败：刷新后若私聊行确实已消失，
                    // 仍要清掉本机内存里的转录/激活视图（错误照常向上提示）。
                    const list = await refreshChats().catch(() => chatsRef.current);
                    if (!list.some((c) => c.chat_id === id)) {
                      localChatIds.current.delete(id);
                      forgetChat(id, false);
                    }
                    throw e;
                  }
                  localChatIds.current.delete(id);
                  forgetChat(id, false);
                  showNotice(`@${name} 已恢复出厂设置，独立记忆和本机私聊已清空`);
                  await refreshChats();
                }}
                onOpenChat={openChatChecked}
                onOpenRoom={(id) =>
                  leaveSettings(() => openRoom(id, { skipLeaveGuard: true }))
                }
                syncPending={syncPending}
                captureBusy={captureInFlight}
                onError={setErrorToast}
                onSyncRestoreIntent={() => {
                  // 回收站恢复的点击意图（codex r5 P2）：两段 IPC 期间用户的
                  // 新导航会让恢复回执只刷新数据。返回点按时的代次令牌，
                  // 恢复→复活→刷新三段共用。
                  fgEpochRef.current += 1;
                  return fgEpochRef.current;
                }}
                onGroupCreateIntent={() => {
                  // 设置里「建群」弹窗（codex r5 基线 P2）：推进前景代次，
                  // 较早的 Bot revive 回执不得在弹窗打开后关掉设置。
                  fgEpochRef.current += 1;
                }}
                onSyncOpenChat={(id, rowId, fgToken) => {
                  // 回收站恢复可能重建了同键记录：revive 先行（r49 P2-1）——
                  // 核验通过（true）才推进代次 / 清草稿 / 打开；false 提示并
                  // 中止，不动同键页面状态。行身份经回调传入（r47 P1-4）：
                  // 行不在 / 换代 → 运行时幂等 false。
                  // 导航代次快照（codex r4/r5 P2）：恢复是异步操作，期间
                  // 用户可能已改选页面——过期回执只刷新数据。令牌由点按时
                  // 传入（三段共用同一代次）；缺省时退化为此刻的快照。
                  const fgAtRestore = fgToken ?? fgEpochRef.current;
                  api.sessionRevive(id, rowId ?? null)
                    // IPC 异常按【未复活】处理（r51 P2-1）。
                    .catch(() => false)
                    .then((revived) => {
                      if (!revived) {
                        // 清理占位中 / 身份核验未过：不开门、不把该键标成
                        // 可发送，给用户可见提示。
                        setErrorToast("系统正在执行清理 / 维护操作，请稍后重试。");
                        return;
                      }
                      bumpChatEpoch(id);
                      if (id === activeIdRef.current) {
                        chatDraftRef.current = "";
                        setChatDraft("");
                      }
                      void refreshChats().then(() => {
                        void loadSyncMarks();
                        if (fgEpochRef.current !== fgAtRestore) return;
                        openChatChecked(id);
                      });
                    });
                  return;
                }}
                onEditorDirtyChange={setFileDirty}
                onRequestLeave={requestLeave}
                home={status?.home ?? ""}
                about={<About home={status?.home ?? ""} />}
                onSection={(section) =>
                  leaveSettings(() => {
                    // 设置内导航也是前景意图（codex r6 P2）：推进代次，
                    // 较迟的恢复/revive 回执不得把用户从设置里拉走。
                    fgEpochRef.current += 1;
                    setSettings({ view: "section", section });
                  })
                }
                onBack={() =>
                  leaveSettings(() => {
                    fgEpochRef.current += 1;
                    setSettings((prev) => (prev ? { ...prev, view: "list" } : prev));
                  })
                }
                onClose={() =>
                  leaveSettings(() => {
                    fgEpochRef.current += 1;
                    setSettings(null);
                  })
                }
                />
              </div>
            )}
            {activity && (
              <ActivityOverlay
                compact={compactLayout}
                state={activity}
                agentReady={agentState === "ready"}
                onTab={(tab) => setActivity({ tab, view: "list" })}
                onOpenDetail={(tab, id) => setActivity({ tab, view: "detail", selectedId: id })}
                onBack={backActivityDetail}
                onClose={() => setActivity(null)}
              />
            )}
          </div>
        </div>
        {taskPanelOpen && agentState === "ready" && !useDrawer && (
          <>
            <ResizeHandle onDrag={resizeRight} />
            <TaskPanel
              agentReady
              activeChatId={activeId}
              usage={mobileUsage}
              width={rightWidth}
              onOpenAgents={(id) => openActivity("agents", id)}
            />
          </>
        )}
      </div>
    );
  }

  return (
    <CompactLayoutProvider value={compactLayout}>
    <div className="flex h-full flex-col">
      {!compactLayout && (
        <TitleBar
          title={sloganTitle}
          taskPanelOpen={taskPanelOpen}
          activityCount={liveCounts.active}
          activityPulse={liveCounts.running > 0}
          activityHint={activityHint}
          onOpenActivity={() => openActivity("tasks")}
          onOpenSettings={
            status && !status.wizard_needed ? () => openSettings() : undefined
          }
          syncPending={syncPending}
          onToggleTaskPanel={multiOpen ? undefined : toggleTaskPanel}
        />
      )}
      {/* 紧凑布局（含 Android 横屏/平板）统一顶栏：☰ / 标题 / 活动 / 设置。 */}
      {compactLayout && !multiOpen && status && !status.wizard_needed && (
        <MobileTopBar
          title={activeChatTitle}
          titleScroll={titleScroll}
          activityCount={liveCounts.active}
          activityPulse={liveCounts.running > 0}
          activityHint={activityHint}
          syncPending={syncPending}
          onOpenDrawer={() => {
            drawerViaBack.current = false;
            setDrawerOpen(true);
          }}
          onOpenActivity={() => openActivity("tasks")}
          onOpenSettings={() => openSettings()}
        />
      )}
      <div ref={appBodyWrapRef} className="min-h-0 flex-1">{body}</div>
      {docBrowserOpen && (
        <DocumentBrowser
          onClose={() => setDocBrowserOpen(false)}
          onOpenDoc={openDocReader}
          onForwardFile={forwardFileToChat}
          hasUnsavedDoc={hasUnsavedDoc}
          saveUnsavedDoc={saveUnsavedDoc}
          active={!docReaderVisible && !forwardChooserOpen && !shareChooserOpen && !permQueue.length}
          onFavoriteChanged={updateDocFavorite}
          onDocumentDeleted={handleDocDeleted}
          onError={setErrorToast}
        />
      )}
      {leaveConfirm && permQueue.length === 0 && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-[65] flex items-center justify-center bg-black/50">
          <div
            role="dialog"
            aria-modal="true"
            aria-label="放弃未保存修改"
            className="mx-4 w-[22rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 shadow-2xl"
          >
            <h2 className="text-sm font-semibold text-gray-100">放弃未保存的修改？</h2>
            <p className="mt-1 text-[11px] text-gray-500">
              还有未保存的修改，离开后会丢失这些内容。
            </p>
            <div className="mt-3 flex justify-end gap-2">
              <button
                onClick={() => settleLeave(false)}
                className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 hover:text-gray-100"
              >
                继续编辑
              </button>
              <button
                onClick={() => settleLeave(true)}
                className="rounded-lg bg-red-500/80 px-3 py-1.5 text-xs font-medium text-white hover:bg-red-500"
              >
                放弃修改
              </button>
            </div>
          </div>
        </div>
      )}
      {groupCreateOpen && (
        <GroupCreateDialog
          key={groupCreateSeq}
          bots={botsForRoom}
          onClose={() => setGroupCreateOpen(false)}
          onCreated={(room) => {
            // 先用创建回执更新 App 快照，已校验的 openRoom 才不会误判不存在。
            roomsRef.current = [room, ...roomsRef.current.filter((r) => r.id !== room.id)];
            setRooms(roomsRef.current);
            // 自动打开许可（codex r5 基线 P1 / r6 P2）：弹窗已被关闭（遮罩/
            // 关闭钮）、已被**重开**（实例代次前进），或之后又发生了新的显式
            // 导航时，回执只刷新列表——不得替用户打开群聊并关掉设置里正在
            // 编辑的文件。本闭包捕获的是发起创建的实例代次。
            const sameInstance = groupCreateSeqRef.current === groupCreateSeq;
            const stillValid =
              sameInstance &&
              groupCreateOpenRef.current &&
              fgEpochRef.current === groupCreateFgRef.current;
            // 过期实例的回执不关闭（用户已重开的）新弹窗（codex r6 P2）。
            if (sameInstance) setGroupCreateOpen(false);
            if (stillValid) openRoom(room.id);
            void refreshRooms();
          }}
        />
      )}
      {/* 内置文档阅读器（md/xlsx）：App 级常驻，可同时保留多篇。数组末位在最上；
          同屏只有最上层一篇可见，其余收起在后台不卸载。打开另一篇时旧可见篇拿
          到 forceMinimize，走自身 minimizeNow 快照滚动后自动收起（不丢横滚）。 */}
      {(() => {
        let newestVisibleReaderId: string | null = null;
        for (const entry of docReaders) {
          if (!entry.minimized) newestVisibleReaderId = readerId(entry.target);
        }
        return docReaders.map((entry) => {
          const id = readerId(entry.target);
          return (
            <DocViewer
              key={id}
              doc={entry.target}
              minimized={entry.minimized}
              forceMinimize={
                (otherOverlayOpen && !docBrowserOpen) ||
                (!entry.minimized && id !== newestVisibleReaderId)
              }
              onEditingStateChange={(editing, dirty, confirmOpen) => {
                setDocReaders((prev) =>
                  prev.map((r) =>
                    readerId(r.target) === id
                      ? { ...r, hasUnsaved: editing || dirty || confirmOpen }
                      : r,
                  ),
                );
              }}
              onFavoriteChanged={updateDocFavorite}
              onRegisterSave={(save) => registerDocSave(id, save)}
              onShown={(info) => handleDocShown(entry.target, info)}
              onError={setErrorToast}
              onMinimize={() => minimizeDocReader(id)}
              onClose={() => closeDocReader(id)}
            />
          );
        });
      })()}
      {toast && (
        // z-[60]：错误提示必须压在前景覆盖层（群聊/对比/设置 z-40/50）之上
        // ——改名/移除失败等错误正是发生在前景页里（codex r1 基线 P2）。
        <div className="fixed bottom-4 left-1/2 z-[60] -translate-x-1/2 rounded-lg border border-red-500/40 bg-red-500/10 px-4 py-2 text-sm text-red-300">
          {toast}
        </div>
      )}
      {noticeToast && (
        <div className="fixed bottom-4 left-1/2 z-[60] -translate-x-1/2 rounded-lg border border-[#2a2f3a] bg-[#141821] px-4 py-2 text-sm text-gray-200">
          {noticeToast}
        </div>
      )}
      {/* 系统分享目标选择：多会话时选择发送到哪个会话或新会话。 */}
      {shareChooserOpen && permQueue.length === 0 && (
        <div
          ref={docBrowserOpen ? docChooserRef : undefined}
          role="dialog"
          aria-modal="true"
          aria-label="分享到 RClaw"
          className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50"
        >
          <div className="mx-4 w-[20rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 shadow-2xl max-md:w-[calc(100%-2rem)]">
            <h2 className="text-sm font-semibold text-gray-100">分享到 RClaw</h2>
            <p className="mt-1 text-[11px] text-gray-500">选择发送到哪个会话：</p>
            <div className="mt-3 max-h-64 space-y-1 overflow-y-auto">
              <button
                onClick={() => placeShare("new")}
                className="block w-full rounded-lg bg-indigo-500/10 px-3 py-2 text-left text-sm text-indigo-200 transition hover:bg-indigo-500/20"
              >
                ➕ 新会话
              </button>
              {chats
                .filter((c) => !c.archived)
                .map((c) => (
                  <button
                    key={c.chat_id}
                    onClick={() => placeShare(c.chat_id)}
                    className="block w-full truncate rounded-lg px-3 py-2 text-left text-sm text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
                    title={c.chat_id}
                  >
                    {isBusyTrue(busyByChat, c.chat_id) ? "🔄 " : "💬 "}
                    {c.title || c.chat_id}
                  </button>
                ))}
            </div>
            <button
              onClick={cancelShareChooser}
              className="mt-3 w-full rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-400 transition hover:text-gray-200"
            >
              取消（文件保留在 uploads/）
            </button>
          </div>
        </div>
      )}
      {/* 消息选择「发送到会话」目标选择器：并入目标会话草稿（可编辑后发送）。 */}
      {forwardChooserOpen && permQueue.length === 0 && (
        <div
          ref={docBrowserOpen ? docChooserRef : undefined}
          role="dialog"
          aria-modal="true"
          aria-label="发送到会话"
          className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50"
        >
          <div className="mx-4 w-[20rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 shadow-2xl max-md:w-[calc(100%-2rem)]">
            <h2 className="text-sm font-semibold text-gray-100">发送到会话</h2>
            <p className="mt-1 text-[11px] text-gray-500">
              选中的消息将并入目标会话的输入框（可编辑后发送）：
            </p>
            <div className="mt-3 max-h-64 space-y-1 overflow-y-auto">
              <button
                onClick={() => placeForward("new")}
                className="block w-full rounded-lg bg-indigo-500/10 px-3 py-2 text-left text-sm text-indigo-200 transition hover:bg-indigo-500/20"
              >
                ➕ 新会话
              </button>
              {chats
                .filter((c) => !c.archived)
                .map((c) => (
                  <button
                    key={c.chat_id}
                    onClick={() => placeForward(c.chat_id)}
                    className="block w-full truncate rounded-lg px-3 py-2 text-left text-sm text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
                    title={c.chat_id}
                  >
                    {isBusyTrue(busyByChat, c.chat_id) ? "🔄 " : "💬 "}
                    {c.title || c.chat_id}
                  </button>
                ))}
            </div>
            <button
              onClick={cancelForwardChooser}
              className="mt-3 w-full rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-400 transition hover:text-gray-200"
            >
              取消
            </button>
          </div>
        </div>
      )}
      {/* 工作区外访问授权弹窗（默认权限下工具请求触达工作区之外时出现）。 */}
      {permQueue.length > 0 && (
        <div
          ref={permTrapRef}
          tabIndex={-1}
          className="fixed bottom-0 left-0 right-0 top-0 z-[70] flex items-center justify-center bg-black/50"
        >
          <div className="mx-4 w-[26rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 shadow-2xl max-md:mx-4 max-md:w-[calc(100%-2rem)]">
            <h2 className="text-sm font-semibold text-gray-100">工具授权请求</h2>
            <p className="mt-2 text-xs leading-relaxed text-gray-400">
              Agent 正在尝试访问工作区以外的路径（默认权限下需要你的确认）：
            </p>
            <p
              className="mt-2 max-h-24 overflow-y-auto rounded-lg bg-[#0f131b] px-3 py-2 font-mono text-xs break-all text-indigo-300"
            >
              {permQueue[0].path}
            </p>
            <p className="mt-2 text-[10px] text-gray-600">
              允许后本次运行内对该文件的同类操作不再重复询问（其它操作、其它文件仍会询问）；拒绝会让 agent 收到访问被拒提示。也可在
              「配置」页切换为完全访问模式（任意路径免确认）。
              注意：对某个工作区外文件的首次放行若是写入 / 删除，这一次不记回滚点（放行前不读取它的原文），/rewind 还原不了它；该文件放行之后的写入 / 删除才有回滚点。
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => answerPermission(false)}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
              >
                拒绝
              </button>
              <button
                onClick={() => answerPermission(true)}
                className="rounded-lg bg-indigo-600 px-4 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500"
              >
                允许
              </button>
            </div>
          </div>
        </div>
      )}
      {/* 会话右键菜单（置顶 / 重命名 / 刷新 / 导出 / 归档 / 删除）。打开后按
          实际尺寸把位置夹回视口（见 chatMenuRef 的 useLayoutEffect）；视口比
          菜单还矮时容器内部滚动兜底。max-h 用 vh：安卓 WebView 83 不认 dvh，
          整条 max-height 会被丢弃，菜单原样探出屏幕且内部无可滚动溢出。 */}
      {chatMenu && (
        <div
          data-chat-menu
          ref={chatMenuRef}
          className="fixed z-50 min-w-40 max-h-[calc(100vh-16px)] max-w-[calc(100vw-16px)] overflow-y-auto rounded-lg border border-[#2a2f3a] bg-[#141821] py-1 shadow-xl"
        >
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              const m = chatMenu;
              setChatMenu(null);
              requestRename(m.chatId, m.title, m.recordId, m.wasLocal);
            }}
          >
            重命名
          </button>
          {/* 置顶：本地空占位（还没有落库记录）不给这一项。 */}
          {chatMenu.recordId !== undefined && (
            <button
              className={CHAT_MENU_ITEM}
              onClick={() => {
                const m = chatMenu;
                const pinned =
                  chats.find((c) => c.chat_id === m.chatId)?.pinned ?? false;
                setChatMenu(null);
                void (async () => {
                  try {
                    await api.chatPin(m.chatId, !pinned, m.recordId!);
                  } catch (e) {
                    setErrorToast(String(e));
                    return;
                  }
                  await refreshChats();
                })();
              }}
            >
              {chats.find((c) => c.chat_id === chatMenu.chatId)?.pinned
                ? "取消置顶"
                : "置顶"}
            </button>
          )}
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              setChatMenu(null);
              void refreshChats();
            }}
          >
            刷新列表
          </button>
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              const m = chatMenu;
              // 焦点返还锚点用打开菜单的触发元素（菜单项自身即将被卸载，
              // 对它 focus() 是 no-op）。
              exportReturnFocusRef.current = m.trigger;
              setChatMenu(null);
              setExportFmtTarget({
                chatId: m.chatId,
                title: m.title,
                recordId: m.recordId,
              });
            }}
          >
            导出完整聊天记录
          </button>
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              const m = chatMenu;
              setChatMenu(null);
              exportBundle(m.chatId, m.title);
            }}
          >
            导出会话包
          </button>
          {/* 仅本机：智能体私聊由单独的范围控制，群聊内部会话不参与。 */}
          {!chatMenu.chatId.startsWith("bot-") && !chatMenu.chatId.startsWith("grp-") && (
            <button
              className={CHAT_MENU_ITEM}
              onClick={() => {
                const m = chatMenu;
                const mark = syncMarks[m.chatId];
                setChatMenu(null);
                if (mark && mark.local_only) {
                  setLocalOnly(m.chatId, false, m.recordId);
                } else {
                  // 先按未确认提交；后端在写事务里判断是否已发布，需要时返回并补弹确认。
                  setLocalOnly(m.chatId, true, m.recordId);
                }
              }}
            >
              {syncMarks[chatMenu.chatId] && syncMarks[chatMenu.chatId].local_only
                ? "取消仅本机"
                : "设为仅本机"}
            </button>
          )}
          {/* 移到项目（docs/projects-sidebar-design.md）：有活跃项目**或有当前
              归属**时给普通会话（r3 P2：最后一个软删项目的成员也能直接移出）；
              当前归属行打 ✓（禁用）。expectedSource = resolveChatSource（全量
              口径，r2 P1-3）。占位会话走 pending 迁移（recordId 缺省）。 */}
          {!chatMenu.chatId.startsWith("bot-") &&
            (projects.length > 0 || resolveChatSource(chatMenu.chatId) !== null) && (
            <>
              <div className="max-h-40 overflow-y-auto" data-chat-menu-projects>
                {(() => {
                  // 来源 = resolveChatSource（全量清单 + pending，r2 P1-3）：与
                  // 拖拽同一出处，软删项目成员的移出/移动也能核对通过。
                  const menuAssignment = resolveChatSource(chatMenu.chatId);
                  const candidates = projects.filter((p) => p.deleted_at === null);
                  return (
                    <>
                      {candidates.map((p) => {
                        const member = menuAssignment === p.id;
                        return (
                          <button
                            key={p.id}
                            className={member ? CHAT_MENU_ITEM_DISABLED : CHAT_MENU_ITEM}
                            disabled={member}
                            onClick={() => {
                              const m = chatMenu;
                              setChatMenu(null);
                              moveChatToProject(p.id, m.chatId, m.recordId, menuAssignment);
                            }}
                          >
                            {/* 长项目名截断（容器已有 max-w）：不撑宽菜单也不换行撑高。 */}
                            <span className="block truncate">
                              {member ? `✓ ${p.name}` : `移到 ${p.name}`}
                            </span>
                          </button>
                        );
                      })}
                      {menuAssignment !== null && (
                        <button
                          className={CHAT_MENU_ITEM}
                          onClick={() => {
                            const m = chatMenu;
                            setChatMenu(null);
                            moveChatToProject(null, m.chatId, m.recordId, menuAssignment);
                          }}
                        >
                          移出项目
                        </button>
                      )}
                    </>
                  );
                })()}
              </div>
              <div className="my-1 border-t border-[#252b36]" />
            </>
          )}
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              const m = chatMenu;
              setChatMenu(null);
              if (
                m.recordId !== undefined &&
                chatsRef.current.find((c) => c.chat_id === m.chatId)?.record_id !== m.recordId
              ) {
                setErrorToast("会话记录已变化，请刷新列表后再试");
                void refreshChats();
                return;
              }
              void archiveChat(m.chatId, m.recordId);
            }}
          >
            归档
          </button>
          <button
            className={`${CHAT_MENU_ITEM} text-red-400 hover:bg-red-500/10 hover:text-red-300`}
            onClick={() => {
              const m = chatMenu;
              setChatMenu(null);
              setDeleteConfirm({
                chatId: m.chatId,
                title: m.title,
                epoch: m.epoch,
                recordId: m.recordId,
              });
            }}
          >
            删除
          </button>
        </div>
      )}

      {/* 群房间操作菜单（打开 / 取消运行 / 刷新 / 删除）。 */}
      {roomMenu && (
        <div
          data-room-menu
          className="fixed z-50 min-w-40 rounded-lg border border-[#2a2f3a] bg-[#141821] py-1 shadow-xl"
          style={{
            left: Math.min(roomMenu.x, window.innerWidth - 176),
            top: Math.min(roomMenu.y, window.innerHeight - 170),
          }}
        >
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              const id = roomMenu.room.id;
              setRoomMenu(null);
              openRoom(id);
            }}
          >
            打开群聊
          </button>
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              const room = roomMenu.room;
              setRoomMenu(null);
              roomRenameNonceRef.current += 1;
              setRoomRenameRequest({
                id: room.id,
                name: room.name,
                nonce: roomRenameNonceRef.current,
              });
            }}
          >
            重命名
          </button>
          {roomMenu.room.running && (
            <button
              className={CHAT_MENU_ITEM}
              onClick={() => {
                const id = roomMenu.room.id;
                setRoomMenu(null);
                void api.groupCancel(id).then(() => refreshRooms()).catch((e) => setErrorToast(String(e)));
              }}
            >
              取消当前编排
            </button>
          )}
          <button
            className={CHAT_MENU_ITEM}
            onClick={() => {
              setRoomMenu(null);
              void refreshRooms();
            }}
          >
            刷新列表
          </button>
          <button
            className={`${CHAT_MENU_ITEM} text-red-400 hover:bg-red-500/10 hover:text-red-300`}
            onClick={() => requestRoomDelete(roomMenu.room)}
          >
            删除群聊
          </button>
        </div>
      )}

      {/* 导出完整聊天记录：格式选择（md 纯文本 / docx 内嵌图片 / html 折叠+导航）。 */}
      {exportFmtTarget && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div
            ref={exportDialogRef}
            tabIndex={-1}
            role="dialog"
            aria-modal="true"
            aria-label="导出完整聊天记录"
            onKeyDown={(e) => {
              if (e.key === "Escape" && !exportFullBusy) {
                closeExportDialog();
                return;
              }
              // 简易 focus trap：Tab/Shift+Tab 在对话框内首尾循环（aria-modal 语义）；
              // busy 全按钮禁用时焦点收在对话框容器上，不逃出。
              if (e.key !== "Tab") return;
              const focusables = e.currentTarget.querySelectorAll<HTMLElement>(
                "button:not(:disabled)",
              );
              if (focusables.length === 0) {
                e.preventDefault();
                exportDialogRef.current?.focus();
                return;
              }
              const first = focusables[0];
              const last = focusables[focusables.length - 1];
              // busy 结束后焦点可能仍停在容器上（tabIndex=-1）：Tab 去首钮、
              // Shift+Tab 去末钮，aria-modal 语义内不逃出。
              const onContainer = document.activeElement === exportDialogRef.current;
              if (e.shiftKey && (document.activeElement === first || onContainer)) {
                e.preventDefault();
                last.focus();
              } else if (!e.shiftKey && (document.activeElement === last || onContainer)) {
                e.preventDefault();
                first.focus();
              }
            }}
            className="mx-4 w-[20rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 shadow-2xl focus:ring-2 focus:ring-indigo-500/30 max-md:w-[calc(100%-2rem)]"
          >
            <h2 className="text-sm font-semibold text-gray-100">导出完整聊天记录</h2>
            <p className="mt-1 truncate text-[11px] text-gray-500">
              {exportFmtTarget.title || exportFmtTarget.chatId}
            </p>
            <div className="mt-3 space-y-2">
              <button
                autoFocus
                onClick={() => runChatExportFull("md")}
                disabled={exportFullBusy}
                className="block w-full rounded-lg bg-indigo-500/10 px-3 py-2 text-left text-sm text-indigo-200 transition hover:bg-indigo-500/20 disabled:opacity-50"
              >
                📄 Markdown (.md)
                <span className="mt-0.5 block text-[11px] text-gray-500">
                  纯文本，体积小，适合归档
                </span>
              </button>
              <button
                onClick={() => runChatExportFull("docx")}
                disabled={exportFullBusy}
                className="block w-full rounded-lg bg-indigo-500/10 px-3 py-2 text-left text-sm text-indigo-200 transition hover:bg-indigo-500/20 disabled:opacity-50"
              >
                📝 Word (.docx)
                <span className="mt-0.5 block text-[11px] text-gray-500">
                  会话图片内嵌进文档（上限 200 张）
                </span>
              </button>
              <button
                onClick={() => runChatExportFull("html")}
                disabled={exportFullBusy}
                className="block w-full rounded-lg bg-indigo-500/10 px-3 py-2 text-left text-sm text-indigo-200 transition hover:bg-indigo-500/20 disabled:opacity-50"
              >
                🌐 网页 (.html)
                <span className="mt-0.5 block text-[11px] text-gray-500">
                  可折叠思考/工具块 + 轮次导航，图片内嵌（浏览器打开）
                </span>
              </button>
            </div>
            <div className="mt-3 flex items-center justify-end gap-2">
              {exportFullBusy && (
                <span className="inline-block h-2.5 w-2.5 animate-spin rounded-full border-[1.5px] border-indigo-400 border-t-transparent" />
              )}
              <button
                onClick={closeExportDialog}
                disabled={exportFullBusy}
                className="rounded-lg px-3 py-1.5 text-xs text-gray-400 transition hover:text-gray-200 disabled:opacity-50"
              >
                取消
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 导出结果条：产物在工作区 output/exports/，可保存到本地或转发（安卓）。 */}
      {exportedFull && (
        <div className="fixed bottom-14 left-1/2 z-50 w-[min(40rem,calc(100%-2rem))] -translate-x-1/2 rounded-xl border border-emerald-500/40 bg-[#141821] px-3 py-2 shadow-2xl">
          {/* live region 只包结果文本行，不含交互按钮（读屏语义纯净）。 */}
          <div role="status" className="break-all font-mono text-[11px] text-emerald-300">
            已导出：{exportedFull}
          </div>
          <div className="mt-1.5 flex flex-wrap gap-2">
            <button
              onClick={() => {
                if (exportFullSaved || exportFullActing) return;
                setExportFullActing("save");
                Promise.resolve()
                  .then(() => api.saveMedia(exportedFull))
                  .then((r) => {
                    if (r === "permission_requested") {
                      setErrorToast("请在系统授权弹窗允许后重试保存");
                    } else {
                      setExportFullSaved(true);
                    }
                  })
                  .catch((err) => setErrorToast(`保存失败: ${String(err)}`))
                  .finally(() => setExportFullActing(null));
              }}
              disabled={exportFullSaved || exportFullActing !== null}
              className="rounded-lg border border-[#2a2f3a] px-2.5 py-1 text-[11px] text-gray-300 transition hover:text-gray-100 disabled:opacity-60"
            >
              {exportFullSaved ? "✓ 已保存到本地" : "保存到本地"}
            </button>
            {isAndroidDevice() && (
              <button
                onClick={() => {
                  if (exportFullActing) return;
                  setExportFullActing("share");
                  Promise.resolve()
                    .then(() => api.shareMedia(exportedFull))
                    .catch((err) => setErrorToast(`转发失败: ${String(err)}`))
                    .finally(() => setExportFullActing(null));
                }}
                disabled={exportFullActing !== null}
                className="rounded-lg border border-[#2a2f3a] px-2.5 py-1 text-[11px] text-gray-300 transition hover:text-gray-100 disabled:opacity-60"
              >
                转发到其他应用
              </button>
            )}
            <button
              onClick={() => {
                if (exportFullActing) return;
                setExportFullActing("open");
                Promise.resolve()
                  .then(() => api.openMedia(exportedFull))
                  .catch((err) => setErrorToast(`打开失败: ${String(err)}`))
                  .finally(() => setExportFullActing(null));
              }}
              disabled={exportFullActing !== null}
              className="rounded-lg border border-[#2a2f3a] px-2.5 py-1 text-[11px] text-gray-300 transition hover:text-gray-100 disabled:opacity-60"
            >
              打开
            </button>
            <button
              onClick={() => setExportedFull(null)}
              disabled={exportFullActing !== null}
              className="ml-auto rounded-lg px-2.5 py-1 text-[11px] text-gray-500 transition hover:text-gray-200 disabled:opacity-60"
            >
              关闭
            </button>
          </div>
        </div>
      )}

      {/* 删除会话确认（不可恢复；区别于可撤销的「归档」）。 */}
      {deleteConfirm && permQueue.length === 0 && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div className="mx-4 w-[24rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 shadow-2xl max-md:w-[calc(100%-2rem)]">
            <h2 className="text-sm font-semibold text-gray-100">删除会话</h2>
            {syncMarks[deleteConfirm.chatId] && syncMarks[deleteConfirm.chatId].published ? (
              <>
                {/* 已经传出去过的会话：删除会传到其他设备，默认各台设备先留在回收站。
                    只是排着队、还没传出去的（synced 而不是 published）删了就是本机的事，
                    后端不留回收站副本，所以走下面「不可恢复」的那段话。 */}
                <p className="mt-2 text-xs leading-relaxed text-gray-400">
                  「{deleteConfirm.title}」已经同步到你的其他设备：删除后，其他设备上的也会删除。
                  各台设备会先把它放进回收站（保留天数见「多端同步」的设置），期间可以在那里恢复。
                  如只是暂时收起，请改用「归档」。
                </p>
                <label className="mt-3 flex cursor-pointer items-start gap-2">
                  <input
                    type="checkbox"
                    checked={deletePurge}
                    onChange={(e) => setDeletePurge(e.target.checked)}
                    className="mt-0.5 h-4 w-4 shrink-0 accent-indigo-500"
                  />
                  <span className="text-xs leading-relaxed text-gray-300">
                    彻底删除：各台设备都不进回收站，不可恢复。
                  </span>
                </label>
              </>
            ) : (
              <p className="mt-2 text-xs leading-relaxed text-gray-400">
                将永久删除「{deleteConfirm.title}」的完整聊天记录，不可恢复。
                如只是暂时收起，请改用「归档」。
              </p>
            )}
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => {
                  setDeleteConfirm(null);
                  setDeletePurge(false);
                }}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
              >
                取消
              </button>
              <button
                onClick={() => {
                  const m = deleteConfirm;
                  const mark = syncMarks[m.chatId];
                  // 勾选只对已经传出去过的会话有意义；其余照旧是普通的本机删除。
                  const purge = deletePurge && Boolean(mark && mark.published);
                  setDeleteConfirm(null);
                  setDeletePurge(false);
                  void deleteChat(m.chatId, purge, m.epoch, m.recordId);
                }}
                className="rounded-lg bg-red-600 px-4 py-1.5 text-xs font-medium text-white transition hover:bg-red-500"
              >
                删除
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 项目删除确认（docs/projects-sidebar-design.md §5.4）：软删可恢复，
          会话保留在侧栏与搜索中；设置›项目管理可恢复。 */}
      {projectDeleteConfirm && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div className="mx-4 w-[24rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 shadow-2xl max-md:w-[calc(100%-2rem)]">
            <h2 className="text-sm font-semibold text-gray-100">删除项目</h2>
            <p className="mt-2 text-xs leading-relaxed text-gray-400">
              删除项目「{projectDeleteConfirm.name}」？其中的会话会保留，
              可在 设置›项目管理 中恢复。
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setProjectDeleteConfirm(null)}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
              >
                取消
              </button>
              <button
                onClick={() => {
                  const m = projectDeleteConfirm;
                  setProjectDeleteConfirm(null);
                  void api
                    .projectDelete(m.id)
                    .then(() => {
                      // R3-P1-05：软删提交即失效本地缓存——该项目立刻按已删裁决
                      //（面板目录行 / workspaceHintFor / 待归属扫描的目标活跃性
                      // 检查都不再放行它），不等列表回包；在途刷新结果一并作废，
                      // 迟到的旧快照不能把已删项目复活回活跃集。
                      const pruned = projectsRef.current.map((p) =>
                        p.id === m.id ? { ...p, deleted_at: Date.now() } : p,
                      );
                      projectsRef.current = pruned;
                      setProjects(pruned.filter((p) => p.deleted_at === null));
                      refreshProjectsSeq.current += 1;
                      void (async () => {
                        // r19-P2-1：先刷项目快照再触发扫描——恢复/删除是异步改
                        // DB，projectsRef 不刷新的话扫描按旧快照裁决（删除→仍判
                        // 活跃白白失败计数；恢复→仍判不活跃静默跳过，续跑落空）。
                        // r19-P3-1：项目刷新独立于 chatList 成败（refreshProjects
                        // 内部自吞错，不会 reject），有 pending 再补一轮会话扫描。
                        await refreshProjects();
                        if (pendingProjectRef.current.size > 0) void refreshChats();
                      })();
                    })
                    .catch((e) => setErrorToast(`删除项目失败: ${String(e)}`));
                }}
                className="rounded-lg bg-red-600 px-4 py-1.5 text-xs font-medium text-white transition hover:bg-red-500"
              >
                删除
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 新建/编辑项目弹窗（App 宿主：抽屉外，侧栏与设置›项目管理共用；
          compact 抽屉关闭卸载不丢编辑态，docs/projects-sidebar-design.md §5.6）。
          编辑目标缺失（已删/快照未含）显示失效态而非误切创建模式（r1 P2-1）。 */}
      {projectEditor && agentState !== "starting" && (
        <ProjectEditorDialog
          open={projectEditor !== null}
          /** 编辑意图按请求 ID 判定（r2 P2-4）：目标缺失时保持编辑模式 + 失效态，
           *  不误切创建。 */
          editingId={projectEditor.id}
          project={
            projectEditor.id !== null
              ? (projects.find((p) => p.id === projectEditor.id) ?? null)
              : null
          }
          targetMissing={
            projectEditor.id !== null && !projects.some((p) => p.id === projectEditor.id)
          }
          chats={chats}
          /** 全量清单（含软删）：assignedElsewhere 与 DB 单项目不变式同口径（r2 P1-3）。 */
          projects={projectsRef.current}
          getChatEpoch={chatEpochOf}
          hasReceipt={(chatId, recordId) => receiptRowIds.current.get(chatId) === recordId}
          pending={pendingProjectByChat}
          busy={projectEditorBusy}
          onClose={() => setProjectEditor(null)}
          onCreate={projectEditorCreate}
          onSave={projectEditorSave}
          onDeleteProject={(id, name) => {
            setProjectEditor(null);
            setProjectDeleteConfirm({ id, name });
          }}
        />
      )}

      {/* 一键清空 / 归档全部会话（侧栏批量入口）。有置顶会话时多一步询问：是否
          也处理置顶的会话，默认不勾（默认不清空置顶会话）。打开时焦点移入对话框
          并把 Tab 圈在对话框内，关闭时还原触发器焦点。 */}
      {bulkCleanupOpen && permQueue.length === 0 && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div
            ref={bulkDialogRef}
            role="dialog"
            aria-modal="true"
            aria-label="清空 / 归档全部会话"
            className="mx-4 w-[24rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 shadow-2xl max-md:w-[calc(100%-2rem)]"
          >
            <h2 className="text-sm font-semibold text-gray-100">清空 / 归档全部会话</h2>
            <p className="mt-1 text-[11px] leading-relaxed text-gray-500">
              范围：侧栏会话列表。「多模型对比」页里的对话不在其中，不受影响。
            </p>
            <div className="mt-3 space-y-1.5">
              <label className="flex cursor-pointer items-start gap-2">
                <input
                  type="radio"
                  name="bulk_action"
                  checked={bulkAction === "archive"}
                  onChange={() => setBulkAction("archive")}
                  className="mt-0.5 h-4 w-4 shrink-0 accent-indigo-500"
                />
                <span className="text-xs leading-relaxed text-gray-300">
                  归档全部会话：移入「已归档」分组，消息保留、可随时恢复（已归档的保持不变）。
                </span>
              </label>
              <label className="flex cursor-pointer items-start gap-2">
                <input
                  type="radio"
                  name="bulk_action"
                  checked={bulkAction === "delete"}
                  onChange={() => setBulkAction("delete")}
                  className="mt-0.5 h-4 w-4 shrink-0 accent-indigo-500"
                />
                <span className="text-xs leading-relaxed text-gray-300">
                  清空全部会话：删除全部会话（含已归档的）。从未同步发布过的会话直接删除、
                  不可恢复；已同步发布过的会话删除会传到其他设备，各端先按「多端同步」的
                  回收站保留天数留档，期间可在那里恢复（保留天数为 0 则不留）。
                  正在工作的会话会跳过。
                </span>
              </label>
            </div>
            {chats.some((c) => c.pinned) && (
              <label className="mt-3 flex cursor-pointer items-start gap-2">
                <input
                  type="checkbox"
                  checked={bulkIncludePinned}
                  onChange={(e) => setBulkIncludePinned(e.target.checked)}
                  className="mt-0.5 h-4 w-4 shrink-0 accent-indigo-500"
                />
                <span className="text-xs leading-relaxed text-gray-300">
                  同时处理置顶的会话（{chats.filter((c) => c.pinned).length} 个）。
                  不勾选时置顶会话保持不动（执行瞬间刚被置顶的也会被后端拦下）。
                </span>
              </label>
            )}
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setBulkCleanupOpen(false)}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
              >
                取消
              </button>
              <button
                onClick={() => {
                  setBulkCleanupOpen(false);
                  // 只以当时可见且勾选的选项放行：勾选之后列表回读让置顶项暂时
                  // 清零时，勾选控件已随询问消失，隐藏的 true 不能跟着提交
                  // （后端会按 include_pinned=true 绕过置顶守卫）。
                  const effectiveIncludePinned = chats.some((c) => c.pinned)
                    ? bulkIncludePinned
                    : false;
                  runBulkCleanup(bulkAction, effectiveIncludePinned);
                }}
                disabled={bulkBusy}
                className={`rounded-lg px-4 py-1.5 text-xs font-medium text-white transition disabled:opacity-60 ${
                  bulkAction === "delete"
                    ? "bg-red-600 hover:bg-red-500"
                    : "bg-indigo-600 hover:bg-indigo-500"
                }`}
              >
                {bulkBusy ? "处理中…" : bulkAction === "delete" ? "清空" : "归档"}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 批量勾选删除（侧栏多选模式）：用户自由勾选要删除的会话（置顶与普通都可以），
          勾选即意图——不再有置顶守卫。删除语义与单会话删除一致：走回收站、多端传播，
          正在工作的会话自动跳过。 */}
      {batchDeleteConfirm && permQueue.length === 0 && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div
            role="dialog"
            aria-modal="true"
            aria-label="批量删除会话"
            ref={batchDialogRef}
            className="mx-4 w-[24rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 shadow-2xl max-md:w-[calc(100%-2rem)]"
          >
            <h2 className="text-sm font-semibold text-gray-100">
              删除选中的 {batchDeleteConfirm.targets.length} 个会话？
            </h2>
            <p className="mt-2 text-xs leading-relaxed text-gray-400">
              将删除选中的会话（含置顶的会话）。从未同步发布过的会话直接删除、不可恢复；
              已同步发布过的会话删除会传到其他设备，各端先按「多端同步」的回收站保留
              天数留档，期间可在那里恢复（保留天数为 0 则不留）。正在工作的会话会跳过。
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setBatchDeleteConfirm(null)}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
              >
                取消
              </button>
              <button
                onClick={() => {
                  const targets = batchDeleteConfirm.targets;
                  setBatchDeleteConfirm(null);
                  runBulkCleanup("delete", true, targets);
                }}
                disabled={bulkBusy}
                className="rounded-lg bg-red-600 px-4 py-1.5 text-xs font-medium text-white transition hover:bg-red-500 disabled:opacity-60"
              >
                {bulkBusy ? "处理中…" : "删除"}
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 批量勾选归档（侧栏多选模式）：勾选即意图——置顶与普通都可以勾选。
          归档可恢复（消息不动），正在工作的会话自动跳过。 */}
      {batchArchiveConfirm && permQueue.length === 0 && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div
            role="dialog"
            aria-modal="true"
            aria-label="批量归档会话"
            ref={batchDialogRef}
            className="mx-4 w-[24rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-5 shadow-2xl max-md:w-[calc(100%-2rem)]"
          >
            <h2 className="text-sm font-semibold text-gray-100">
              归档选中的 {batchArchiveConfirm.targets.length} 个会话？
            </h2>
            <p className="mt-2 text-xs leading-relaxed text-gray-400">
              将把选中的会话移入「已归档」分组：消息保留、可随时恢复。已归档的会话
              保持不变；正在工作的会话会跳过。
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setBatchArchiveConfirm(null)}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
              >
                取消
              </button>
              <button
                onClick={() => {
                  const targets = batchArchiveConfirm.targets;
                  setBatchArchiveConfirm(null);
                  runBulkCleanup("archive", true, targets);
                }}
                disabled={bulkBusy}
                className="rounded-lg bg-indigo-600 px-4 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:opacity-60"
              >
                {bulkBusy ? "处理中…" : "归档"}
              </button>
            </div>
          </div>
        </div>
      )}

      {roomDeleteConfirm && permQueue.length === 0 && (
        <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
          <div
            role="dialog"
            aria-modal="true"
            aria-label="删除群聊"
            className="mx-4 w-[22rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 shadow-2xl"
          >
            <h2 className="text-sm font-semibold text-gray-100">
              删除群聊「{roomDeleteConfirm.room.name}」？
            </h2>
            <p className="mt-2 text-xs leading-relaxed text-gray-400">
              房间转录与成员配置会一并删除，不可恢复。
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setRoomDeleteConfirm(null)}
                className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-xs text-gray-300 hover:text-gray-100"
              >
                取消
              </button>
              <button
                onClick={confirmRoomDelete}
                className="rounded-lg bg-red-600 px-4 py-1.5 text-xs font-medium text-white hover:bg-red-500"
              >
                删除
              </button>
            </div>
          </div>
        </div>
      )}

      {/* 把已经同步过的会话设为「仅本机」：等于在其他设备上把它删掉，先确认。 */}
      {localOnlyConfirm && (
        <SyncConfirm
          title="设为仅本机"
          confirmText="设为仅本机"
          danger
          onConfirm={() => {
            const m = localOnlyConfirm;
            setLocalOnlyConfirm(null);
            const currentId = chatsRef.current.find((c) => c.chat_id === m.chatId)?.record_id;
            if (
              m.recordId !== undefined &&
              currentId !== undefined &&
              currentId !== m.recordId
            ) {
              localOnlyBusyRef.current = false;
              setErrorToast("会话记录已变化，请刷新列表后再试");
              void refreshChats();
              return;
            }
            localOnlyBusyRef.current = false;
            setLocalOnly(m.chatId, true, m.recordId, true);
          }}
          onCancel={() => {
            localOnlyBusyRef.current = false;
            setLocalOnlyConfirm(null);
          }}
        >
          <p>
            「{localOnlyConfirm.title}」已经同步到你的其他设备。
            设为仅本机后，它会从其他设备上删除（那边不进回收站），只留在这台设备上，之后的内容也不再同步。
          </p>
          <p>
            如果另一台设备此前续写过这个会话，那一支会保留，并作为一个普通的同步会话回到这台设备。
          </p>
          <p>以后取消「仅本机」时，这个会话会作为一个新会话重新同步出去。</p>
        </SyncConfirm>
      )}

      {/* 录音中指示条：计时 + 完成 / 取消。 */}
      {recording && (
        <div className="fixed bottom-24 left-1/2 z-50 flex -translate-x-1/2 items-center gap-3 rounded-full border border-red-500/40 bg-[#141821] px-4 py-2 shadow-xl">
          <span className="flex items-center gap-2 text-sm text-red-400">
            <span className="inline-block h-2 w-2 animate-pulse rounded-full bg-red-500" />
            录音中 {String(Math.floor(recordingSeconds / 60)).padStart(2, "0")}:
            {String(recordingSeconds % 60).padStart(2, "0")}
          </span>
          <button
            onClick={() => void stopRecording()}
            className="rounded-full bg-indigo-600 px-4 py-1 text-xs font-medium text-white transition hover:bg-indigo-500"
          >
            完成
          </button>
          <button
            onClick={() => void cancelRecording()}
            className="rounded-full border border-[#2a2f3a] px-4 py-1 text-xs text-gray-400 transition hover:text-gray-200"
          >
            取消
          </button>
        </div>
      )}

      {/* 相机处理中指示（含等待授权；非阻塞角标，授权后原生自动续跑）。 */}
      {captureInFlight && (
        <div className="fixed left-1/2 top-16 z-40 -translate-x-1/2 rounded-full border border-[#2a2f3a] bg-[#141821] px-4 py-1.5 text-xs text-gray-300 shadow-lg">
          📷 等待相机 / 处理拍摄结果…
        </div>
      )}

      {/* 拍照编辑页：旋转/画笔后三选（发送/保存/取消）。 */}
      {photoEditor && (
        <PhotoEditor
          dataUrl={photoEditor.dataUrl}
          rel={photoEditor.rel}
          onClose={discardPhotoEditor}
          onSend={sendPhotoCapture}
          onSaved={(rel) => saveCaptureLocal(rel, "photo")}
          onError={setErrorToast}
        />
      )}

      {/* 视频/录音三选对话框（音频含 whisper 转文字）。 */}
      {captureDialog && (
        <CaptureDialog
          kind={captureDialog.kind}
          rel={captureDialog.rel}
          onDraft={(draft) => prefillCapture(draft, captureDialog.op)}
          onClose={closeCaptureDialog}
          onError={setErrorToast}
        />
      )}

    </div>
    </CompactLayoutProvider>
  );
}

/** 已归档会话（折叠区，可恢复 / 删除）。 */
function ArchivedSection({
  items,
  onRestore,
  onDelete,
}: {
  items: ChatMeta[];
  onRestore: (chatId: string) => void;
  onDelete: (chatId: string, title: string) => void;
}) {
  const [open, setOpen] = useState(false);
  return (
    <div className="mt-2">
      <button
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center justify-between rounded-lg px-2 py-1 text-xs text-gray-500 transition hover:text-gray-300"
      >
        <span>已归档（{items.length}）</span>
        <span>{open ? "▾" : "▸"}</span>
      </button>
      {open && (
        <div className="space-y-0.5">
          {items.map((c) => (
            <div
              key={c.chat_id}
              className="group flex items-center rounded-lg text-gray-500 transition hover:bg-[#1a1f29]"
            >
              <span className="min-w-0 flex-1 truncate px-2 py-1.5 text-xs" title={c.title || c.chat_id}>
                {c.title || c.chat_id}
              </span>
              <button
                onClick={() => onRestore(c.chat_id)}
                title="恢复此会话"
                className="mr-1 hidden rounded px-1 text-[10px] text-gray-500 transition hover:text-emerald-300 group-hover:block max-md:block"
              >
                恢复
              </button>
              <button
                onClick={() => onDelete(c.chat_id, c.title || c.chat_id)}
                title="永久删除此会话"
                className="mr-1 hidden rounded px-1 text-[10px] text-gray-500 transition hover:text-red-400 group-hover:block max-md:block"
              >
                删除
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/** 检查更新卡片（关于页）：GitHub releases 比对当前版本；有新版可一键下载并
 *  触发安装——Windows 换单文件 exe 后自动重启，安卓拉起系统安装器。进度经
 *  update_progress 事件推送。 */
function UpdateCard({ currentVersion }: { currentVersion?: string | null }) {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [phase, setPhase] = useState<"idle" | "download" | "install">("idle");
  const [progress, setProgress] = useState<{ received: number; total: number } | null>(null);

  useEffect(() => {
    const un = api.onUpdateProgress((p) => {
      if (p.phase === "install") {
        setPhase("install");
        return;
      }
      setPhase("download");
      setProgress({ received: p.received, total: p.total });
    });
    return () => {
      un.then((fn) => fn());
    };
  }, []);

  const check = useCallback(async () => {
    setChecking(true);
    setError(null);
    try {
      setInfo(await api.updateCheck());
    } catch (e) {
      setError(String(e));
    } finally {
      setChecking(false);
    }
  }, []);

  const install = useCallback(async () => {
    setPhase("download");
    setProgress(null);
    setError(null);
    try {
      await api.updateDownloadInstall();
      // 命令返回 = 交付完成，不等于安装完成：Windows 进程即将退出（保持
      // install 态无所谓）；安卓只是拉起了系统安装器——用户取消安装/先去授权
      // 「未知来源」都会回到本界面，15s 后复位状态让「更新到 vX」可重试。
      if (isAndroidDevice()) {
        window.setTimeout(() => setPhase((cur) => (cur === "install" ? "idle" : cur)), 15000);
      }
    } catch (e) {
      setError(String(e));
      setPhase("idle");
    }
  }, []);

  const hasNewer = info?.latest != null;
  const busy = phase !== "idle";
  const pct =
    progress && progress.total > 0
      ? Math.min(100, Math.round((progress.received / progress.total) * 100))
      : null;

  return (
    <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
      <h2 className="mb-1 text-sm font-medium text-gray-200">检查更新</h2>
      <p className="mb-2 text-[10px] text-gray-600">
        当前版本 {currentVersion ?? info?.current ?? "…"}；对照 GitHub 发布页的最新 Release。发现新版后
        {isAndroidDevice() ? "下载 APK 并拉起系统安装器" : "下载新程序并自动替换重启"}。
      </p>
      <div className="flex flex-wrap items-center gap-2">
        <button
          onClick={() => void check()}
          disabled={checking || busy}
          className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 transition enabled:hover:border-indigo-500/50 enabled:hover:text-indigo-300 disabled:opacity-50"
        >
          {checking ? "检查中…" : "检查更新"}
        </button>
        {hasNewer && !busy && (
          <button
            onClick={() => void install()}
            className="rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500"
          >
            更新到 v{info!.latest}
          </button>
        )}
        {!checking && info && !hasNewer && !info.error && (
          <span className="text-xs text-emerald-400">已是最新版本 ✓</span>
        )}
        {hasNewer && info?.url && !busy && (
          <button
            onClick={() => void api.openUrl(info.url!)}
            className="text-xs text-gray-500 underline decoration-dotted hover:text-gray-300"
          >
            前往发布页
          </button>
        )}
      </div>
      {phase === "download" && (
        <div className="mt-2">
          <div className="mb-1 text-[10px] text-gray-400">
            下载中…{pct != null ? ` ${pct}%` : ""}
            {progress ? `（${(progress.received / 1048576).toFixed(1)} MB）` : ""}
          </div>
          <div className="h-1.5 overflow-hidden rounded-full bg-[#0f131b]">
            <div
              className="h-full bg-indigo-500 transition-all"
              style={{ width: `${pct ?? 5}%` }}
            />
          </div>
        </div>
      )}
      {phase === "install" && (
        <p className="mt-2 text-xs text-indigo-300">
          {isAndroidDevice()
            ? "下载完成，已拉起系统安装器——请在弹窗中确认安装。"
            : "下载完成，正在准备替换重启…"}
        </p>
      )}
      {info?.error && (
        <p className="mt-2 text-xs text-amber-400">{info.error}（稍后重试）</p>
      )}
      {error && <p className="mt-2 text-xs text-red-400">{error}</p>}
      {hasNewer && info?.notes && (
        <pre className="mt-2 max-h-40 overflow-y-auto whitespace-pre-wrap rounded-lg bg-[#0f131b] p-2 text-[10px] leading-relaxed text-gray-400">
          {info.notes}
        </pre>
      )}
    </div>
  );
}

/** 关于页：斜杠命令与配置说明（设置类操作复用既有 slash 管道）。 */
function About({ home }: { home: string }) {
  const [versions, setVersions] = useState<AppVersions | null>(null);
  useEffect(() => {
    api.appVersions().then(setVersions).catch(() => {});
  }, []);
  // WebView 实际内核版本（安卓上随系统 WebView 更新，与构建期的 wry 无关）。
  const webviewVer = navigator.userAgent.match(/Chrome\/([\d.]+)/)?.[1] ?? null;

  const versionRows: Array<[string, string | null | undefined]> = versions
    ? [
        ["应用", versions.app],
        ["Agent 内核 (rclaw-runtime)", versions.agent_runtime],
        ["核心类型 (rclaw-core)", versions.agent_core],
        ["LLM 接入 (rclaw-llm)", versions.agent_llm],
        ["工具集 (rclaw-tools)", versions.agent_tools],
        ["会话存储 (rclaw-store)", versions.agent_store],
        ["CLI 装配 (rclaw-cli)", versions.agent_cli],
        ...(versions.agent_channels
          ? [["通道接入 (rclaw-channels)", versions.agent_channels] as [string, string]]
          : []),
        ["Tauri", versions.tauri],
        ["WebView 内核", webviewVer],
        ["Rust 编译器", versions.rustc],
        ["构建提交", versions.git],
        ["构建时间", new Date(versions.build_time * 1000).toLocaleString()],
      ]
    : [];

  return (
    <div className="h-full overflow-y-auto p-6 max-md:p-4">
      <h1 className="mb-4 text-base font-semibold text-gray-100">关于与设置</h1>
      <div className="space-y-4 text-sm text-gray-400">
        <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
          <h2 className="mb-2 text-sm font-medium text-gray-200">版本信息</h2>
          {versions ? (
            <div className="space-y-1">
              {versionRows.map(([label, value]) => (
                <div key={label} className="flex items-start justify-between gap-3">
                  <span className="shrink-0 text-xs text-gray-500">{label}</span>
                  <span
                    className="min-w-0 break-all text-right font-mono text-xs text-gray-300"
                    title={value ?? undefined}
                  >
                    {value ?? "—"}
                  </span>
                </div>
              ))}
            </div>
          ) : (
            <div className="text-xs text-gray-500">读取中…</div>
          )}
        </div>
        {/* 检查更新（原在配置页）：版本信息紧跟着给更新入口。 */}
        <UpdateCard currentVersion={versions?.app} />
        {/* 后台保活（仅安卓）：电池白名单 + 厂商自启动页引导。 */}
        {isAndroidDevice() && <KeepAliveCard />}
        <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
          <h2 className="mb-2 text-sm font-medium text-gray-200">在对话里直接用命令</h2>
          <ul className="space-y-1 text-xs leading-relaxed">
            <li>
              <code className="text-indigo-300">/context</code> — 查看上下文窗口占用与压缩预算
            </li>
            <li>
              <code className="text-indigo-300">输入框底部「🧠 模型」</code> — 随时切换模型与思考强度
              （写入 rclaw.toml；DeepSeek 可关闭思考）
            </li>
            <li>
              <code className="text-indigo-300">/search</code> — 搜索通道启停（已配置
              web_search 时）
            </li>
            <li>
              <code className="text-indigo-300">/cancel</code> — 停止当前任务（也可以点对话页的
              「停止」按钮）
            </li>
          </ul>
        </div>
        <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
          <h2 className="mb-2 text-sm font-medium text-gray-200">自进化</h2>
          <p className="text-xs leading-relaxed">
            RClaw 默认开启自动记忆与自进化：每次对话后后台 review 会把偏好写进 MEMORY.md /
            USER.md，把重复工作固化成技能（agent/skills/），并定期归档过时技能。全程可见——记忆与技能都是
            数据目录里的纯文本文件。
          </p>
        </div>
        <div className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
          <h2 className="mb-2 text-sm font-medium text-gray-200">数据目录</h2>
          <p className="font-mono text-xs break-all text-gray-500">{home}</p>
          <p className="mt-1 text-xs text-gray-600">
            rclaw.toml（配置）、agent/（会话、记忆、技能、日志）都在这里；会话、回滚点与
            归档标记都存在 agent/state.sqlite（SQLite 单库），导出用 /export 或侧栏「导出」。
            关闭窗口仅隐藏到托盘，RClaw 保持常驻。
          </p>
        </div>
      </div>
    </div>
  );
}
