import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { csvPreview } from "../lib/csvPreview";
import { api } from "../lib/api";
import { AssistantMarkdown } from "./Markdown";
import { SyncConfirm } from "./SyncBits";
import { useBackClose } from "../lib/backNav";
import { useFocusTrap } from "../lib/focusTrap";
import {
  clearAttachmentChanged,
  isAttachmentChangedError,
  markAttachmentChanged,
  refreshSyncAttachments,
} from "./SyncAttachments";

/** 内置文档阅读器（agent 输出的 md / xlsx 点卡在应用内打开，不再跳系统应用）：
 * - md：AssistantMarkdown 同管线渲染（GFM 表格 / 代码块），支持缩放文字大小；
 *   顶栏「编辑」进入编辑态（等宽 textarea，Ctrl+S 保存 / Ctrl+E 切换 / Esc 退编辑）；
 * - xlsx/xls：SheetJS 解析，按工作表切换、表格展示（大表截断提示）；只读——
 *   预览解析有行数截断，且 SheetJS 社区版写回会丢全部单元格样式；
 * - 选择复制：正文挂 text-selectable（安卓 app 全局禁选的例外，阅读器内没有
 *   应用长按菜单，不存在与原生选择手势互抢）；
 * - 保存安全：读时哈希并发写校验（编辑期间被 agent/其它程序改写 → 拒绝保存），
 *   原子写；带同步附件引用（chatId+blob）的文档只读（原地改写会让原消息按内容
 *   寻址的校验永久失配）；
 * - 缩放：桌面 Ctrl+滚轮、安卓双指捏合（与会话文字缩放同一交互，±5% 吸附）；
 *   顶栏另有 −/+ 按钮与百分比复位；
 * - 顶栏保留「系统打开」兜底（转发/保存等场景仍走系统应用）；
 * - 关闭：右上 ✕ 或系统返回键（经 backNav 弹层栈接管）。
 * 取数走 media_doc_read：同步附件登记（chatId+blob）先按对象核对再读，与
 * 图片查看器同一纪律（核对过才清「内容对不上」标记）。 */

/** 一次阅读请求的目标（Chat 层从媒体卡上抛组装）。 */
export interface DocTarget {
  path: string;
  display: string;
  /** 会话（同步附件读取前的核对用）。 */
  chatId?: string;
  /** 这条消息引用的附件对象名：读取前按它核对内容。 */
  blob?: string | null;
  /** true = 媒体回执产出的卡（runtime 校验字节落在存储沙箱）：读/写钉死存储根，
   *  不参与项目目录优先的双根解析（codex R1 P2-04）。 */
  storageOnly?: boolean;
  /** v2.8.83（codex R2 P1-02/P1-03）：任务窗宿主失败回退带回的已定位绑定
   *  （根身份 + 完整相对路径）。存在时首读 / 重试 / 复核按该根 + 该路径精确
   *  读取（后端校验根仍属会话候选集），不重新搜索；path 仍是原卡片身份
   *  （readerId / 脏稿恢复不受影响）。 */
  boundWorkspace?: string | null;
  boundResolvedPath?: string | null;
  /** 文档浏览器打开（docs/document-browser-design.md）：按文档 ID 走
   *  document_read / document_save / document_open_external（精确根+版本绑定）。 */
  docId?: string;
  /** 文档浏览器打开时后端给出的一次性打开事件与时刻（最近查看去重用）。 */
  openId?: string;
  openedAt?: number;
  /** 文档浏览器打开时后端核对的版本：超大文本无法内置读取时系统打开仍可
   *  带上已验证版本，不会因读不到 lastShaRef 被后端拒绝。 */
  versionHint?: string;
  /** 文档浏览器打开时后端给出的可编辑性提示。 */
  editableHint?: boolean;
  /** 文档浏览器打开时的收藏状态（收藏夹/全部文档共用同一状态）。 */
  favoriteHint?: boolean;
  /** 收藏状态变化后回报宿主（同步文档浏览器与后台实例）。 */
  onFavoriteChanged?: (docId: string, favorite: boolean) => void;
  /** 聊天卡文档代数提示（codex R7 #11）：由宿主按「会话 + 消息 + 路径/blob」
   *  解析出的当前记录 doc_id。只用于读取/复核时绑定代数（后端核对未被墓碑化
   *  的当前代）——文档仍是聊天卡语义（按路径读取/保存），不进入浏览器模式。 */
  docIdHint?: string;
  /** 来源消息行 id（聊天卡宿主解析文档代数用；非聊天卡目标不携带）。 */
  msgId?: number;
  /** 注册「保存未保存修改」句柄（文档浏览器操作前先保存再操作用）。 */
  onRegisterSave?: (save: (() => Promise<boolean>) | null) => void;
  /** 内容成功展示/重新激活（经复核通过）时回报宿主（统一记最近查看）。
   *  fileIdentity = 本次读取/渲染时文件对象身份（media_doc_read 的 identity；
   *  docId/任务窗数源路径无此字段时为 null，不伪造）（codex R10 #59）。 */
  onShown?: (info: {
    workspace: string | null;
    resolvedPath: string | null;
    openedAt?: number;
    fileIdentity?: string | null;
  }) => void;
  /** 兼容旧回调。 */
  onLoaded?: () => void;
}

/** 缩放档位界与吸附步长（与会话文字缩放同一口径的 ±5%）。 */
const SCALE_MIN = 50;
const SCALE_MAX = 300;
const SCALE_STEP = 5;
/** 缩放档位吸附（±SCALE_STEP 取整 + 上下限），滚轮/捏合/按钮共用。 */
const clampScale = (value: number) =>
  Math.min(SCALE_MAX, Math.max(SCALE_MIN, Math.round(value / SCALE_STEP) * SCALE_STEP));
/** 每个工作表最多渲染的行数（再大 WebView 渲染不动，截断提示）。 */
const MAX_ROWS = 1000;
/** 阅读位置条滑块的最小高度（px）：长文档里滑块不至于小到点不中。 */
const POS_THUMB_MIN = 32;

const isMarkdown = (path: string) => /\.(?:md|markdown)$/i.test(path);

/** Android 独立文档任务窗：内容成功加载、解码并渲染后通知原生桥（codex R8 #40）。
 *  任务窗页面由 DocTaskRoot 渲染且不传 onShown；桥对象只在 DocTaskActivity 的
 *  WebView 中经 addJavascriptInterface("RClawDocTask") 注入，桌面主窗没有该对象
 *  （调用为 no-op）。原生端再按 meta 的文档/同步引用身份核对后才记查看。 */
function notifyDocTaskRendered(renderedSha256?: string | null) {
  const bridge = (
    window as unknown as { RClawDocTask?: { reportRendered?: (sha: string) => void } }
  ).RClawDocTask;
  if (typeof bridge?.reportRendered === "function") {
    try {
      bridge.reportRendered(renderedSha256 ?? "");
    } catch {
      // 页面卸载/桥失效不影响阅读。
    }
  }
}

/** 字节 SHA-256 hex（codex R9 #49：任务窗查看确认的凭证取自**已加载字节**的
 *  哈希，而不是读取响应里的元数据摘要——只有对真实渲染内容算出的摘要才算数）。
 *  secure context 不可用 / 计算失败返回 null，调用方不回传查看确认（fail-closed）。 */
async function sha256Hex(bytes: Uint8Array): Promise<string | null> {
  try {
    const subtle = globalThis.crypto?.subtle;
    if (!subtle) return null;
    const copy = new Uint8Array(bytes);
    const digest = await subtle.digest("SHA-256", copy.buffer as ArrayBuffer);
    return Array.from(new Uint8Array(digest))
      .map((byte) => byte.toString(16).padStart(2, "0"))
      .join("");
  } catch {
    return null;
  }
}

/** base64 → 字节（文档内容经 media_doc_read 返回 base64，前端解码）。 */
function base64ToBytes(base64: string): Uint8Array {
  const bin = atob(base64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

/** xlsx 工作表 → 行列字符串（raw:false 按单元格格式出文本）。解析阶段已被
 *  XLSX.read 的 sheetRows 限到 MAX_ROWS+1 行（见下），这里只做格式规整；
 *  行数达到上限即视为截断（+1 是留给截断判定的哨兵行）。 */
function sheetToRows(
  XLSX: typeof import("xlsx"),
  sheet: import("xlsx").WorkSheet,
): { rows: string[][]; truncated: boolean; beyondCap: number | null } {
  const all = XLSX.utils.sheet_to_json<string[]>(sheet, {
    header: 1,
    defval: "",
    raw: false,
  });
  const rows = all
    .slice(0, MAX_ROWS)
    .map((row) => (Array.isArray(row) ? row.map((cell) => String(cell ?? "")) : []));
  // 截断判定不能用行数推（sheetRows 是 1-based 绝对行号上限：前导空行会把
  // 哨兵挤掉、有效区从上限之后开始时甚至解析出空表）。SheetJS 截断时把原始
  // 范围留在 !fullref。**先判起点越窗再判尾行截断**：full.s.r ≤ full.e.r，
  // 起点落在解析窗口之后时必然也满足「尾行超过窗口」，先判截断会把
  // beyondCap 永远遮蔽成 truncated（dsh R3 P2）。无 !fullref（无 dimension
  // 的空表等）维持旧行为按空表显示。
  const full = decodeRange(XLSX, sheet, "!fullref");
  const ref = decodeRange(XLSX, sheet, "!ref");
  if (!full) {
    return { rows, truncated: false, beyondCap: null };
  }
  if (!ref || full.s.r > ref.e.r) {
    return { rows, truncated: false, beyondCap: full.s.r + 1 };
  }
  if (full.e.r > ref.e.r) {
    return { rows, truncated: true, beyondCap: null };
  }
  // sheetRows=MAX_ROWS+1 截断不一定留下 !fullref 差异（恰好 1001 行的表：
  // ref 与 full 相同但第 1001 行已被哨兵挤掉）——再按「解析出的行数」补判
  // 一次（codex R1 P2-5）。
  if (all.length > MAX_ROWS) {
    return { rows, truncated: true, beyondCap: null };
  }
  return { rows, truncated: false, beyondCap: null };
}

/** 读工作表上的范围属性并解析成 0-based 行界（属性缺失/坏值返回 null）。 */
function decodeRange(
  XLSX: typeof import("xlsx"),
  sheet: import("xlsx").WorkSheet,
  key: "!ref" | "!fullref",
): { s: { r: number }; e: { r: number } } | null {
  const value = (sheet as Record<string, unknown>)[key];
  if (typeof value !== "string") return null;
  try {
    const range = XLSX.utils.decode_range(value);
    return { s: range.s, e: range.e };
  } catch {
    return null;
  }
}

/** Markdown 里引用相对路径图片（技能报告把图表存同目录再相对引用的写法）。
 *  内置阅读器不解析本地图片（CSP 只放行 self/data/blob，且相对路径会按应用
 *  源解析），命中时在文末提示走「系统打开」。先剥掉 ```/~~~ 围栏块与行内
 *  反引号代码再测（代码里的 Markdown 示例不算引用）；目标允许尖括号、
 *  「标题」后缀与一层成对小括号（`chart(1).png`），按图片扩展名收窄，
 *  http(s)/data: 之外的都视为本地路径——它们同样渲染不了，提示语仍成立。 */
function mdMentionsRelativeImages(text: string): boolean {
  const body = text
    .replace(/```[\s\S]*?```|~~~[\s\S]*?~~~/g, "\n")
    .replace(/`[^`\n]*`/g, " ");
  return /!\[[^\]]*\]\(\s*<?(?!https?:\/\/|data:)[^()]*(?:\([^()]*\))?[^()]*\.(?:png|jpe?g|gif|webp|bmp|svg)[^()]*>?\s*\)/i.test(
    body,
  );
}

export default function DocViewer({
  doc,
  minimized = false,
  forceMinimize = false,
  loadBytes,
  baselineSha256,
  writable = true,
  saveContent,
  onEditingStateChange,
  onOpenExternal,
  onError,
  onMinimize,
  onClose,
  onFavoriteChanged,
  onRegisterSave,
  onShown,
}: {
  doc: DocTarget;
  /** 后台保留（最小化）：按返回键/Esc 收起时只隐藏不卸载——已加载内容、缩放、
   *  当前工作表与滚动位置都保留；再点同一文档卡片即可切回原阅读位置。 */
  minimized?: boolean;
  /** 其它全屏层（设置/活动/群聊/对比）打开：请求自动收起——仍走 minimizeNow
   *  （先快照滚动位置）再保留在后台。 */
  forceMinimize?: boolean;
  /** 文档字节加载器（Android 独立文档任务窗用：从原生载荷路由取字节，无 Tauri
   *  IPC）；缺省走 `api.docRead`（media_doc_read，含同步附件核对）。 */
  loadBytes?: () => Promise<Uint8Array>;
  /** 读时哈希基线的任务窗替代来源（meta 带出；缺省用 media_doc_read 的
   *  sha256）。缺省与任务窗两侧都没有哈希时 md 只读——并发保护是硬前提。 */
  baselineSha256?: string;
  /** 可写性总开关（任务窗由 meta 的 writable 带出，Rust 侧权威判定）。缺省
   *  true；桌面实际可编辑还要看 blob/chatId 引用与哈希是否存在。 */
  writable?: boolean;
  /** 保存通道覆盖（任务窗走原生桥；缺省走 `api.docWrite`）。返回新内容的
   *  SHA-256；抛错 = 保存失败（含并发写冲突）。 */
  saveContent?: (content: string, expectedSha256: string) => Promise<string>;
  /** 编辑状态上报（任务窗据此驱动原生返回键消费与脏稿保护）：
   *  backConsumed = 编辑态/保存中/确认框打开；dirty 仅「有未保存修改」。 */
  onEditingStateChange?: (
    backConsumed: boolean,
    dirty: boolean,
    confirmOpen: boolean,
  ) => void;
  /** 「系统打开」动作覆盖（任务窗用原生桥打开）；缺省走 `api.openMedia` /
   *  `api.syncOpenAttachment`。 */
  onOpenExternal?: () => void;
  /** 加载/打开失败提示（冒泡到 App toast）。 */
  onError?: (message: string) => void;
  /** 返回会话（保留在后台）：系统返回键 / Esc 与顶栏返回钮都走这里；
   *  缺省时退回 onClose。 */
  onMinimize?: () => void;
  onClose: () => void;
  onFavoriteChanged?: (docId: string, favorite: boolean) => void;
  onRegisterSave?: (save: (() => Promise<boolean>) | null) => void;
  onShown?: (info: {
    workspace: string | null;
    resolvedPath: string | null;
    openedAt?: number;
    fileIdentity?: string | null;
  }) => void;
}) {
  const md = isMarkdown(doc.path);
  const csv = /\.csv$/i.test(doc.path);
  const docIdMode = !!doc.docId;
  const docIdPlainText =
    docIdMode && /\.(?:txt|csv|tsv|json|jsonl|html|htm)$/i.test(doc.path);
  const editableDoc = md || docIdPlainText;
  const [favorite, setFavorite] = useState<boolean>(doc.favoriteHint ?? false);
  const favoriteBusyRef = useRef(false);
  useEffect(() => {
    if (doc.favoriteHint !== undefined) setFavorite(doc.favoriteHint);
  }, [doc.favoriteHint, doc.docId]);
  const [docReadEditable, setDocReadEditable] = useState<boolean | null>(null);
  const docEditableFlag = docReadEditable ?? doc.editableHint ?? true;
  /** 缩放百分比（100 = 阅读器基准字号）。 */
  const [scale, setScale] = useState(100);
  const scaleRef = useRef(scale);
  scaleRef.current = scale;
  const [loading, setLoading] = useState(true);
  // v2.8.83（codex R4 P2-02）：整卡加载中的同步标记（state 在 effect 内才更新，
  // 换绑+恢复可见的同一提交里恢复可见的 effect 读不到新 state，必须看这个 ref）。
  // 整卡加载开始时置 true，仅当前有效加载（alive）结束时清回 false。
  const loadingRef = useRef(true);
  /** 加载代数（codex R10 #61）：await 摘要等异步步骤后必须重查，旧加载不得
   *  覆盖新文档文本/基线或发出过期 onShown/查看确认。 */
  const loadSeqRef = useRef(0);
  // 最近一次已经回报 onShown 的 openId（浏览器重复打开同一篇会颁发新 openId；
  // 组件未卸载时必须据 openId 变化补一次查看记录，见下方激活 effect）。
  const lastShownOpenIdRef = useRef<string>("");
  const activationReportedOpenIdRef = useRef<string>("");
  const [loadError, setLoadError] = useState<string | null>(null);
  const [mdText, setMdText] = useState<string | null>(null);
  // ---- md 编辑态（codex 方案评审修正后的设计）----
  /** 读时哈希基线：media_doc_read 响应或任务窗 meta 带出；保存成功后更新为
   *  后端返回的新哈希（连续保存不重读文件）。null = 无基线，md 只读。 */
  const [baselineSha, setBaselineSha] = useState<string | null>(null);
  // P1-03（codex R1）：读取命中的工作区根（后端产出）。保存时回传 docWrite 钉死
  // 同一棵树——双根下两树同名同内容，哈希无法区分，只有根身份能防读 A 写 B。
  const [docWorkspace, setDocWorkspace] = useState<string | null>(null);
  const docWorkspaceRef = useRef<string | null>(null);
  const docResolvedPathRef = useRef<string | null>(null);
  // v2.8.83（codex 方案评审 P1）：读取实际命中的完整工作区相对路径（后端产出，
  // 技能包短路径兜底命中时是 `skills/<技能>/<path>`）。保存 / 系统打开回传它，
  // 后端只做精确解析、不再重新搜索（防读后新增同名文件「读 A 写 B」）；复核
  // 也比对它——命中变化时保护脏稿并暂停保存。原 doc.path 仍用于展示与重新查找。
  const [docResolvedPath, setDocResolvedPath] = useState<string | null>(null);
  /** 打开时文件对象身份（media_doc_read 返回；保存时回传做对象替换校验）。 */
  const [docIdentity, setDocIdentity] = useState<string | null>(null);
  const docIdentityRef = useRef<string | null>(null);
  /** md 字节不是严格 UTF-8（或读的是二进制伪装）：只读。 */
  const [mdDecodeFailed, setMdDecodeFailed] = useState(false);
  const [editing, setEditing] = useState(false);
  const [draft, setDraft] = useState("");
  /** 最近一次保存/载入的基线文本（LF 归一）：dirty = draft !== savedText。 */
  const [savedText, setSavedText] = useState("");
  const [saving, setSaving] = useState(false);
  /** 内联保存错误提示（顶栏短句；完整原因走 onError toast）。 */
  const [saveErrorHint, setSaveErrorHint] = useState<string | null>(null);
  /** 未决的「放弃修改」确认（close/minimize/exitEdit 共用，文本按动作区分）。 */
  const [confirmDiscard, setConfirmDiscard] = useState<
    "close" | "minimize" | "exitEdit" | null
  >(null);
  /** 保存请求序号：迟到回执不推进基线/不清 dirty（codex P1-6）。 */
  const saveSeqRef = useRef(0);
  /** 编辑态引用（返回键栈回调读到最新值，不重挂监听）。 */
  const editingRef = useRef(false);
  editingRef.current = editing;
  /** dirty/确认框引用（同上）。 */
  const dirtyRef = useRef(false);
  const confirmDiscardRef = useRef(confirmDiscard);
  dirtyRef.current = editing && draft !== savedText;
  confirmDiscardRef.current = confirmDiscard;
  // 可编辑判据（codex R1 P0-2 修正）：只看「同步附件引用」——blob 是消息按
  // 内容寻址的附件对象名，带 blob 的文档原地改写会让原消息校验永久失配；
  // chatId 只是会话上下文，普通工作区文档从卡片打开也带 chatId，不能作为
  // 只读依据。其余硬前提：严格 UTF-8 可解码 + 拿到读时哈希 + meta 可写。
  // P1-03（codex R4）：重新激活复核失败标记——旧树内容保留展示，但暂停编辑
  // 与旧绑定系统打开（防「复核被拒后继续编辑存储旧文件」），重试入口沿用顶栏。
  const [recheckFailed, setRecheckFailed] = useState(false);
  const editingAllowed =
    editableDoc &&
    !loading &&
    loadError === null &&
    !mdDecodeFailed &&
    (docIdMode ? docEditableFlag : !doc.blob && writable && (docReadEditable ?? true)) &&
    baselineSha !== null &&
    !recheckFailed;
  // P1-01（codex R4）：编辑/保存/确认中的实时快照——后台复核落地前再核对，
  // 防复核结果清掉刚输入的草稿。
  const busyRef = useRef(false);
  busyRef.current = editing || saving || confirmDiscard !== null;
  // P2-03（codex R4）：读取哈希统一记录（md/xlsx 都有）——重新激活复核的
  // 内容变化判定用它；xlsx 的 baselineSha 恒为 null 不再误判「内容变了」。
  const lastShaRef = useRef<string | null>(doc.versionHint ?? null);
  /** xlsx：工作表名列表 + 当前表 + 当前行。工作簿与已加载的 xlsx 模块挂 ref
   *  （切表不重读文件；模块动态 import，不进主包）。 */
  const [sheetNames, setSheetNames] = useState<string[]>([]);
  const [activeSheet, setActiveSheet] = useState<string>("");
  const [sheetRows, setRows] = useState<string[][]>([]);
  /** 当前表预览状态：truncated = 已截断（!fullref 尾行超解析窗口）；
   *  beyondCap = 数据整体在预览上限之后（1-based 起始行），无行可显。 */
  const [preview, setSheetPreview] = useState<{
    truncated: boolean;
    beyondCap: number | null;
  }>({ truncated: false, beyondCap: null });
  const csvData = useMemo(() => csv && mdText !== null ? csvPreview(mdText, MAX_ROWS) : null,
    [csv, mdText]);
  const rows = csvData?.rows ?? sheetRows;
  const sheetPreview = csvData ?? preview;
  const workbookRef = useRef<import("xlsx").WorkBook | null>(null);
  const xlsxModuleRef = useRef<typeof import("xlsx") | null>(null);
  // 缩放监听走原生 addEventListener——React 的 wheel/touchmove 在根上是
  // passive 的，preventDefault 不生效（浏览器会自己缩放页面/回弹）。
  const scrollRef = useRef<HTMLDivElement>(null);
  // xlsx 工作表标签条（横向可滚动，最小化恢复时同样回位）。
  const sheetTabsRef = useRef<HTMLDivElement>(null);
  // 最小化前的滚动位置（display:none 会丢 scrollTop 与内部横向滚动 scrollLeft，
  // 恢复时按它回位）。
  const savedScrollTop = useRef(0);
  const savedHorizontalRef = useRef<Array<{ el: Element; left: number }>>([]);
  // 右缘阅读位置条（细轨 + 滑块）：滚动/缩放/换页后同步滑块位置；内容不足
  // 一屏时整条隐藏。滑块直接改 style（不走 state），滚动每帧不触发重渲染。
  const posBarRef = useRef<HTMLDivElement>(null);
  const posThumbRef = useRef<HTMLDivElement>(null);
  /** 正在拖动位置条的 pointerId（null = 未拖动；同时兼做多指去重）。 */
  const posActivePointerRef = useRef<number | null>(null);
  /** 由滚动容器算滑块几何：thumbH 夹在 [POS_THUMB_MIN, trackH]（极矮轨道不
   *  溢出）；span 为滑块可移动距离。sync 与 seek 共用，保证换算一致。 */
  const posThumbMetrics = (trackH: number) => {
    const el = scrollRef.current;
    if (!el || trackH <= 0) return null;
    const max = el.scrollHeight - el.clientHeight;
    const ratio = el.scrollHeight > 0 ? Math.min(1, el.clientHeight / el.scrollHeight) : 1;
    const thumbH = Math.min(trackH, Math.max(POS_THUMB_MIN, Math.round(ratio * trackH)));
    return { max, thumbH, span: Math.max(0, trackH - thumbH) };
  };
  const syncPosBar = () => {
    const el = scrollRef.current;
    const bar = posBarRef.current;
    const thumb = posThumbRef.current;
    if (!el || !bar || !thumb) return;
    // 先按内容可滚动性决定显隐，把条显示出来后再量轨道——display:none 时
    // clientHeight 恒为 0，先量后显会死锁成永远隐藏。
    if (el.scrollHeight - el.clientHeight <= 1) {
      bar.style.display = "none";
      return;
    }
    bar.style.display = "";
    const metrics = posThumbMetrics(bar.clientHeight);
    if (!metrics || metrics.max <= 1) {
      bar.style.display = "none";
      return;
    }
    const progress = Math.min(1, Math.max(0, el.scrollTop / metrics.max));
    thumb.style.height = `${metrics.thumbH}px`;
    thumb.style.top = `${Math.round(metrics.span * progress)}px`;
  };
  // 点按 / 拖动位置条：滑块中心对齐指针，把内容滚到对应位置。
  const posSeekFromY = (clientY: number) => {
    const el = scrollRef.current;
    const bar = posBarRef.current;
    if (!el || !bar) return;
    const rect = bar.getBoundingClientRect();
    const metrics = posThumbMetrics(rect.height);
    if (!metrics || metrics.max <= 0) return;
    const rel = Math.min(
      Math.max(clientY - rect.top - metrics.thumbH / 2, 0),
      metrics.span,
    );
    el.scrollTop = (metrics.span > 0 ? rel / metrics.span : 0) * metrics.max;
  };
  /** 结束位置条拖动：清活动指针并 try/catch 释放可能仍持有的 capture
   *  （最小化/失焦/隐藏路径收不到 pointerup 时也要主动收尾）。 */
  const resetActivePointer = () => {
    const id = posActivePointerRef.current;
    if (id === null) return;
    posActivePointerRef.current = null;
    const bar = posBarRef.current;
    if (!bar) return;
    try {
      bar.releasePointerCapture(id);
    } catch {
      // 未持有捕获时 release 会抛：忽略即可。
    }
  };
  const posEndDrag = (pointerId: number) => {
    if (posActivePointerRef.current !== pointerId) return;
    resetActivePointer();
  };
  // 收起前同步快照滚动位置（不等最后一帧 onScroll；隐藏瞬间若派发 0 值滚动
  // 事件也不会覆盖保存值），再通知 App 切后台。
  const minimizeNow = () => {
    const el = scrollRef.current;
    if (el) savedScrollTop.current = el.scrollTop;
    const horizontal: Array<{ el: Element; left: number }> = [];
    if (el) {
      for (const node of Array.from(el.querySelectorAll(".table-scroll, pre"))) {
        horizontal.push({ el: node, left: node.scrollLeft });
      }
    }
    const tabs = sheetTabsRef.current;
    if (tabs) horizontal.push({ el: tabs, left: tabs.scrollLeft });
    savedHorizontalRef.current = horizontal;
    onMinimize?.();
  };
  // 可见时视作全屏模态层：焦点限制在阅读器内（最小化时卸载 trap 并归还焦点）。
  const trapRef = useFocusTrap<HTMLDivElement>(minimized ? "hidden" : "visible");
  // ---- md 编辑：进入/退出/保存/放弃确认 ----
  const normalizeLF = (text: string) => text.replace(/\r\n?/g, "\n");
  const isDirty = editing && draft !== savedText;
  // 复核可能只改变编辑权限。保留草稿并暂停写回，已核对的阅读绑定仍有效。
  const editRevoked = editing && docReadEditable === false;
  const dirtyNow = () => editingRef.current && draft !== savedText;
  const enterEdit = () => {
    if (!editingAllowed || mdText === null) return;
    // textarea 会把 CRLF/CR 归一成 LF：基线文本先归一，避免「没改也 dirty」。
    const normalized = normalizeLF(mdText);
    setSavedText(normalized);
    setDraft(normalized);
    setEditing(true);
  };
  const exitEdit = () => {
    // 作废在途保存回执：放弃编辑后再收到成功回执也不推进预览/基线
    // （codex R1 P1-9「确认放弃后迟到回执又切成已提交内容」）。
    saveSeqRef.current += 1;
    setSaving(false);
    setEditing(false);
    setDraft("");
  };
  /** 退编辑：有未保存修改先弹确认（确认里选放弃才真正退出）。 */
  const requestExitEdit = () => {
    // 保存中禁止退编辑（等结果落定再离开，codex R1 P1-9）。
    if (saving) return;
    if (dirtyNow()) setConfirmDiscard("exitEdit");
    else exitEdit();
  };
  /** 保存：单飞序号防迟到回执；成功才推进基线/savedText/预览（codex P1-6）。
   *  返回是否已保存到最新（干净态也算成功）；供文档浏览器「先保存再操作」。 */
  const doSave = async (): Promise<boolean> => {
    if (!editing || saving || draft === savedText || baselineSha === null) {
      return !saving && !(editing && draft !== savedText);
    }
    if (editRevoked) return false;
    // P2-02（codex R5）：复核在途时进入的编辑，落地时复核失败——保留草稿但
    // 暂停保存（绑定可信度存疑），退出编辑后按只读+重试口径处理。
    if (recheckFailed) {
      setSaveErrorHint("工作区状态待复核，保存暂停；请重试后再保存");
      return false;
    }
    // v2.8.83（codex R1 P0-01）：普通本地读取应同时带回根身份与解析路径——
    // 只有根没有路径（后端响应缺字段 / 旧版本）时暂停保存并提示重开：此时
    // path 可能仍是未展开的短路径，精确解析会失败或落到另一份文件。
    if (!loadBytes && docWorkspace !== null && docResolvedPath === null) {
      setSaveErrorHint("缺少文档解析路径，请重新打开文档后再保存");
      return false;
    }
    if (!docIdMode && !saveContent && !doc.blob && docIdentity === null) {
      setSaveErrorHint("缺少读时文件身份，请重新打开文档后再保存");
      return false;
    }
    const seq = ++saveSeqRef.current;
    const submitted = draft;
    setSaving(true);
    setSaveErrorHint(null);
    try {
      const save =
        saveContent ??
        (docIdMode && doc.docId
          ? (text: string, expected: string) =>
              api.documentSave(doc.docId as string, expected, text)
          : (text: string, expected: string) =>
              api.docWrite(
                // v2.8.83：回传读取时实际命中的完整相对路径（技能包短路径兜底），
                // 后端保存只做精确解析、不再重新搜索。
                docResolvedPath ?? doc.path,
                text,
                expected,
                doc.blob ?? undefined,
                doc.chatId,
                docWorkspace ?? undefined,
                doc.storageOnly,
                docIdentity ?? undefined,
              ));
      const result = await save(submitted, baselineSha);
      // codex R7 #9：保存返回「新版本 + 新对象身份」（原子替换会换对象）——
      // 两个基线字段必须成组更新，否则下一次保存用旧身份核对会把应用自己的
      // 上一次保存误判成外部替换。
      const newSha = typeof result === "string" ? result : result.version;
      const newIdentity = typeof result === "string" ? null : result.identity || null;
      if (seq !== saveSeqRef.current) return false;
      setBaselineSha(newSha);
      if (newIdentity) {
        setDocIdentity(newIdentity);
        docIdentityRef.current = newIdentity;
      }
      // P2-01（codex R5）：同步复核哈希——否则保存后最小化恢复时复核读到
      // 新哈希 ≠ 旧 lastShaRef，误判「内容变了」触发整卡重载。
      lastShaRef.current = newSha;
      setSavedText(submitted);
      setMdText(submitted);
      return true;
    } catch (e) {
      if (seq === saveSeqRef.current) {
        const message = String(e);
        setSaveErrorHint(message.length > 40 ? message.slice(0, 40) + "…" : message);
        onError?.(`保存失败：${message}`);
      }
      return false;
    } finally {
      if (seq === saveSeqRef.current) setSaving(false);
    }
  };
  /** 确认框「放弃修改」后的落地动作。 */
  const runDiscardAction = () => {
    const action = confirmDiscard;
    setConfirmDiscard(null);
    if (action === "exitEdit") exitEdit();
    else if (action === "close") onClose();
  };
  // 保存句柄供宿主在文档浏览器动作前调用（「先保存再操作」）。
  const saveNowRef = useRef<() => Promise<boolean>>(async () => true);
  saveNowRef.current = async () => {
    if (!dirtyNow()) return !saving;
    return await doSave();
  };
  const onRegisterSaveRef = useRef(onRegisterSave);
  onRegisterSaveRef.current = onRegisterSave;
  useEffect(() => {
    if (!onRegisterSaveRef.current) return;
    onRegisterSaveRef.current(() => saveNowRef.current());
    return () => onRegisterSaveRef.current?.(null);
  }, [docIdMode, doc.docId, doc.path, doc.chatId, doc.blob]);

  const toggleFavorite = async () => {
    if (!docIdMode || !doc.docId || favoriteBusyRef.current) return;
    const next = !favorite;
    favoriteBusyRef.current = true;
    setFavorite(next);
    try {
      await api.documentFavorite(doc.docId, next);
      onFavoriteChanged?.(doc.docId, next);
    } catch (e) {
      setFavorite(!next);
      onError?.(`收藏操作失败：${String(e)}`);
    } finally {
      favoriteBusyRef.current = false;
    }
  };

  /** 脏稿守卫只拦「✕ 关闭」（会卸载实例丢草稿）；「← 返回会话」最小化保稿
   *  （实例挂载、草稿与阅读位置都在），直接收起即可（codex R1 P2-3）。 */
  const requestLeave = (mode: "close" | "minimize") => {
    if (saving) return;
    if (mode === "minimize") {
      minimizeNow();
      return;
    }
    if (dirtyNow()) {
      setConfirmDiscard(mode);
      return;
    }
    onClose();
  };
  // 编辑状态上报（任务窗）：backConsumed = 编辑态/保存中/确认框（返回键先给
  // 页面）；dirty 仅「有未保存修改」——干净编辑态不能算脏（否则无修改时再点卡
  // 会误报「新版本未加载」，codex R1 P2-2）。桌面宿主不传回调，无副作用。
  useEffect(() => {
    onEditingStateChange?.(
      editing || saving || confirmDiscard !== null,
      isDirty,
      confirmDiscard !== null,
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [editing, isDirty, saving, confirmDiscard]);
  // 快捷键：Ctrl+E 切换编辑（md 且可编辑）；编辑态 Ctrl+S / Ctrl+Enter 保存。
  // 只处理本阅读器可见时的按键；输入法组合中的按键跳过。
  const onKeyDown = (e: ReactKeyboardEvent) => {
    if (minimized || e.nativeEvent.isComposing || confirmDiscard !== null) return;
    if ((e.ctrlKey || e.metaKey) && (e.key === "s" || e.key === "S")) {
      if (!editing) return;
      e.preventDefault();
      void doSave();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
      if (!editing) return;
      e.preventDefault();
      void doSave();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && (e.key === "e" || e.key === "E")) {
      if (!editing && !editingAllowed) return;
      e.preventDefault();
      if (editing) requestExitEdit();
      else enterEdit();
    }
  };
  // 返回键 / Esc：确认框打开 → 由确认框自己的 useBackClose 取消；编辑态 →
  // 退编辑（脏稿先确认）；阅读态 → 收起（保留在后台，可再切回）。
  useBackClose(!minimized, () => {
    if (confirmDiscardRef.current) return;
    if (editingRef.current) {
      requestExitEdit();
      return;
    }
    if (onMinimize) minimizeNow();
    else onClose();
  });
  // 从后台切回时恢复滚动位置（内容一直挂载，scrollHeight 已就绪）。
  useLayoutEffect(() => {
    if (minimized) return;
    const el = scrollRef.current;
    if (el) el.scrollTop = savedScrollTop.current;
    for (const { el: node, left } of savedHorizontalRef.current) {
      if (node.isConnected) node.scrollLeft = left;
    }
    syncPosBar();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [minimized, loading, editing]);
  // 其它全屏层打开时自动收到后台：走同一 minimizeNow（先快照滚动位置再上报）。
  // minimizeNow / onMinimize 是每次渲染的新闭包，触发只跟这两个状态有关。
  useEffect(() => {
    if (!forceMinimize || minimized) return;
    minimizeNow();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [forceMinimize, minimized]);

  // 取数与解码：md 出文本；xlsx 解析工作簿并载入首表。重试（retryNonce 递增）
  // 复用同一取数流。
  const [retryNonce, setRetryNonce] = useState(0);
  useEffect(() => {
    // 激活时刻在发起读取前捕获（慢哈希/解析的完成时间不得打乱最近查看顺序）。
    const loadStartedAt = Date.now();
    // 整卡重载开始：作废在途静默复核（其结论针对旧读取，不得写入新卡）。
    recheckSeqRef.current += 1;
    const loadSeq = ++loadSeqRef.current;
    loadingRef.current = true;
    let alive = true;
    const isCurrentLoad = () => alive && loadSeq === loadSeqRef.current;
    setLoading(true);
    setLoadError(null);
    setMdText(null);
    setSheetNames([]);
    setActiveSheet("");
    setRows([]);
    setSheetPreview({ truncated: false, beyondCap: null });
    workbookRef.current = null;
    setScale(100);
    // 编辑态随文档切换/重试一并退出（新内容与新基线）。
    setEditing(false);
    setDraft("");
    setSavedText("");
    setSaving(false);
    setConfirmDiscard(null);
    setBaselineSha(null);
    setDocWorkspace(null);
    docWorkspaceRef.current = null;
    docResolvedPathRef.current = null;
    setDocResolvedPath(null);
    setDocIdentity(null);
    docIdentityRef.current = null;
    setDocReadEditable(null);
    setMdDecodeFailed(false);
    saveSeqRef.current += 1;
    // 换文档 / 重试：回到顶部并作废旧文档的滚动位置。
    savedScrollTop.current = 0;
    savedHorizontalRef.current = [];
    if (scrollRef.current) scrollRef.current.scrollTop = 0;
    const load = docIdMode && doc.docId
      ? async () => {
          const r = await api.documentRead(doc.docId as string);
          return {
            bytes: base64ToBytes(r.base64),
            verified: true,
            sha256: r.version,
            workspace: null,
            resolvedPath: null,
            identity: null,
            editable: r.editable as boolean | null,
          };
        }
      : loadBytes
      ? async () => ({
          bytes: await loadBytes(),
          verified: false,
          sha256: baselineSha256,
          workspace: null,
          resolvedPath: null,
          identity: null,
          editable: null,
        })
      : async () => {
          const r = await api.docRead(
            doc.path,
            doc.chatId,
            doc.blob ?? undefined,
            doc.storageOnly,
            // v2.8.83（codex R2 P1-02）：回退时带回的已定位绑定（根 + 完整相对
            // 路径）透传给后端——只在该根精确读绑定路径，不重新搜索。
            doc.boundWorkspace ?? undefined,
            doc.boundResolvedPath ?? undefined,
            // 聊天卡代数提示（codex R7 #11）：带 docId 时后端绑定该代核对
            // （未墓碑化 + 记录身份一致），删除重建后的新卡不再撞历史墓碑。
            doc.docIdHint,
          );
          return {
            bytes: base64ToBytes(r.base64),
            verified: r.verified,
            sha256: r.sha256,
            workspace: r.workspace ?? null,
            resolvedPath: r.resolvedPath ?? null,
            identity: r.identity ?? null,
            editable: r.writable ?? null,
          };
        };
    load()
      .then(async ({ bytes, verified, sha256, workspace, resolvedPath, identity, editable }) => {
        if (!isCurrentLoad()) return;
        lastShaRef.current = sha256 ?? null;
        setRecheckFailed(false);
        if (editable !== null) setDocReadEditable(editable);
        // P1-03（codex R5）：读取命中的根身份必须落状态——保存绑定/重新激活
        // 复核/系统打开绑定全部依赖它；缺失会导致项目会话保存被拒、恢复必重载。
        setDocWorkspace(workspace);
        docWorkspaceRef.current = workspace;
        setDocIdentity(identity);
        docIdentityRef.current = identity;
        // v2.8.83：实际命中的完整工作区相对路径（技能包短路径兜底），保存与
        // 系统打开都用它；任务窗（loadBytes）走 meta.path（已是解析后路径）。
        setDocResolvedPath(resolvedPath);
        docResolvedPathRef.current = resolvedPath;
        // 读的是核对过的字节才算通过（核不了时按路径读，不动标记）。
        if (verified && doc.blob) clearAttachmentChanged({ path: doc.path, blob: doc.blob });
        // codex R9 #49：任务窗查看确认的凭证是对**已加载字节**算出的 SHA-256；
        // 元数据摘要（sha256）只是保存基线，不得作为渲染凭证回传。摘要算不出
        // （secure context 缺失等）时任务窗不回传确认（原生端也要求非空摘要）。
        const renderedSha = await sha256Hex(bytes);
        // codex R10 #61：await 摘要后必须重查加载代数——旧加载不得覆盖新文档
        // 文本/基线，也不得发出过期 onShown/查看确认。
        if (!isCurrentLoad()) return;
        if (editableDoc || csv) {
          // 严格解码（codex P1-6）：BOM 保留（ignoreBOM）；无效 UTF-8 → 只读，
          // 正文仍按 lossy 展示（阅读不受影响）。
          let decodeFailed = false;
          try {
            const strict = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
            const decoded = strict.decode(bytes);
            // NUL 与写侧同一策略（codex R3 P2-5）：正文含 NUL 疑似二进制，只读。
            if (decoded.includes("\u0000")) {
              setMdText(decoded);
              setMdDecodeFailed(true);
              decodeFailed = true;
            } else {
              setMdText(decoded);
              setMdDecodeFailed(false);
            }
          } catch {
            // 国内表格软件常用 GBK 导出，非 UTF-8 只预览，禁止转码覆盖原件。
            setMdText(new TextDecoder(csv ? "gb18030" : "utf-8").decode(bytes));
            setMdDecodeFailed(true);
            decodeFailed = true;
          }
          setBaselineSha(sha256 ?? null);
          if (decodeFailed) return;
          doc.onLoaded?.();
          lastShownOpenIdRef.current = doc.openId ?? "";
          onShown?.({
            workspace,
            resolvedPath,
            openedAt: loadStartedAt,
            fileIdentity: identity,
          });
          // decode 失败（含疑似二进制）= 内容没有成功渲染：不回传查看确认
          // （codex R9 #49 / R10 #61——确认以成功 decode 为前提）。
          if (renderedSha) notifyDocTaskRendered(renderedSha);
          return;
        }
        const XLSX = xlsxModuleRef.current ?? (await import("xlsx"));
        if (!isCurrentLoad()) return;
        xlsxModuleRef.current = XLSX;
        // sheetRows 把解析限制在每个工作表前 MAX_ROWS+1 行：先在解析层封顶，
        // 而不是把 ≤25MB 工作簿的整表物化成数组后再裁（低端 WebView 上大表
        // 全量 sheet_to_json 会卡死/OOM；dsh R1 P2）。
        const workbook = XLSX.read(bytes, { type: "array", sheetRows: MAX_ROWS + 1 });
        workbookRef.current = workbook;
        const first = workbook.SheetNames[0] ?? "";
        setSheetNames(workbook.SheetNames);
        setActiveSheet(first);
        if (first) {
          const parsed = sheetToRows(XLSX, workbook.Sheets[first]);
          setRows(parsed.rows);
          setSheetPreview({
            truncated: parsed.truncated,
            beyondCap: parsed.beyondCap,
          });
        }
        doc.onLoaded?.();
        lastShownOpenIdRef.current = doc.openId ?? "";
        onShown?.({
          workspace,
          resolvedPath,
          openedAt: loadStartedAt,
          fileIdentity: identity,
        });
        if (renderedSha) notifyDocTaskRendered(renderedSha);
      })
      .catch((e) => {
        if (!isCurrentLoad()) return;
        // 内容对不上：消息里的卡也换成附件卡（带重新下载），别只留一句通用提示。
        if (doc.blob && isAttachmentChangedError(e)) {
          markAttachmentChanged({ path: doc.path, blob: doc.blob });
          refreshSyncAttachments();
        }
        setLoadError(String(e));
      })
      .finally(() => {
        // 仅当前有效加载清标记（被替换/卸载的旧加载不得清掉新加载的 loading）。
        if (isCurrentLoad()) {
          loadingRef.current = false;
          setLoading(false);
        }
      });
    return () => {
      alive = false;
    };
  }, [
    doc.path,
    doc.docId,
    doc.docIdHint,
    doc.blob,
    doc.chatId,
    doc.boundWorkspace,
    doc.boundResolvedPath,
    md,
    retryNonce,
    loadBytes,
  ]);

  // P2（dsh R6）：同一篇干净文档在浏览器再次点击时，upsertDocReader 会换上新
  // openId/openedAt，但内容依赖未变不会重载；openId 变化本身也要记一次最近查看。
  useEffect(() => {
    if (!doc.docId) return;
    const openId = doc.openId ?? "";
    if (!openId || loading || loadingRef.current || mdDecodeFailed || loadError !== null) return;
    if (lastShownOpenIdRef.current === openId) return;
    lastShownOpenIdRef.current = openId;
    activationReportedOpenIdRef.current = openId;
    onShown?.({
      workspace: docWorkspaceRef.current,
      resolvedPath: docResolvedPathRef.current,
      openedAt: doc.openedAt ?? Date.now(),
      fileIdentity: docIdentityRef.current,
    });
  }, [doc.docId, doc.openId, doc.openedAt, loading, mdDecodeFailed, loadError, onShown]);

  // P2-05（codex R3）：后台保留实例重新激活（最小化 → 可见）时**静默复核**双根
  // 命中——普通卡首次打开可能回退存储根，项目树随后出现同名报告，沿用旧实例会
  // 持续展示/绑定旧树。根身份或内容哈希有变才整卡重载（阅读位置可能重置，但
  // 相比「看 A 存 B」是正确取舍）；无变化不打扰。编辑/保存中与任务窗（loadBytes
  // 走原生桥，不受双根影响）不参与。
  /** P2-04（codex R6）：静默复核（不整卡重载）。成功且根/内容未变 → 清失败
   *  结论（**在 busy 早退之前**，编辑态的失败标记必须可被成功复核清除，否则
   *  草稿进入不可保存死锁）；有变且空闲 → 整卡重载；有变但 busy → 保留失败
   *  结论（绑定存疑，保存暂停），待退出编辑后再复核；被拒 → 置失败结论。
   *  编辑态工具栏与非编辑态提示条的重试按钮都走这里。
   *  P2-01（codex R7）：recheckSeqRef 请求序号——迟到响应/并发重复请求直接
   *  作废（旧复核不得覆盖较新结论）；整卡重载与卸载同样递增序号作废在途。 */
  const recheckSeqRef = useRef(0);
  const recheckAliveRef = useRef(true);
  // setup 先复位 true（StrictMode 开发态 setup→cleanup→setup 二次执行后
  // 仍为 true，复核保护不被永久关闭）。
  useEffect(() => {
    recheckAliveRef.current = true;
    return () => {
      recheckAliveRef.current = false;
    };
  }, []);
  const runSilentRecheck = useCallback(async (): Promise<boolean> => {
    const seq = ++recheckSeqRef.current;
    try {
      let unchanged: boolean;
      let editable: boolean | undefined;
      if (docIdMode && doc.docId) {
        const r = await api.documentRead(doc.docId);
        editable = r.editable;
        unchanged = r.version === lastShaRef.current;
      } else {
        const r = await api.docRead(
          doc.path,
          doc.chatId,
          doc.blob ?? undefined,
          doc.storageOnly,
          // v2.8.83（codex R2 P1-02）：复核与首读同绑定——只在该根精确读绑定路径，
          // 不得因二次搜索把实例静默绑到另一棵树/另一份文件上。
          doc.boundWorkspace ?? undefined,
          doc.boundResolvedPath ?? undefined,
          // 复核与首读同代数绑定（codex R7 #11）。
          doc.docIdHint,
        );
        editable = r.writable;
        unchanged =
          (r.workspace ?? null) === (docWorkspace ?? null) &&
          (r.resolvedPath ?? null) === (docResolvedPath ?? null) &&
          (!!doc.blob || (r.identity ?? null) === docIdentity) &&
          (!!doc.blob || r.sha256 === lastShaRef.current);
      }
      if (seq !== recheckSeqRef.current || !recheckAliveRef.current) return false;
      if (!unchanged) {
        // 编辑/保存/确认中不整卡重载，避免丢失草稿。
        if (busyRef.current) setRecheckFailed(true);
        else setRetryNonce((n) => n + 1);
        return false;
      }
      // 补扫可在文件内容不变时确认来源。只采纳同一绑定、同一版本的最新编辑权限。
      if (typeof editable === "boolean") setDocReadEditable(editable);
      setRecheckFailed(false);
      return true;
    } catch {
      if (seq !== recheckSeqRef.current || !recheckAliveRef.current) return false;
      setRecheckFailed(true);
      return false;
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    doc.path,
    doc.docId,
    doc.docIdHint,
    doc.chatId,
    doc.blob,
    doc.storageOnly,
    doc.boundWorkspace,
    doc.boundResolvedPath,
    docWorkspace,
    docResolvedPath,
    docIdentity,
  ]);

  const prevMinimizedRef = useRef(minimized);
  useEffect(() => {
    const was = prevMinimizedRef.current;
    prevMinimizedRef.current = minimized;
    if (minimized) {
      recheckSeqRef.current += 1;
      activationReportedOpenIdRef.current = "";
      return;
    }
    if (!was || loadBytes !== undefined) return;
    // v2.8.83（codex R4 P2-02）：换绑与恢复可见在同一提交时，绑定变化已触发
    // 整卡加载——整卡正在加载就跳过这次自动复核（本渲染快照里的 docWorkspace /
    // docResolvedPath 仍是旧绑定的状态，复核会用旧状态比较新文件，误置
    // recheckFailed 或递增 retryNonce 再读一次）。手动重试与绑定未变的恢复复核
    // 不受影响。
    if (loadingRef.current || mdDecodeFailed || loadError !== null) return;
    const recheckStartedAt = Date.now();
    const recheck = runSilentRecheck();
    const seq = recheckSeqRef.current;
    void recheck.then((ok) => {
      if (!ok || !recheckAliveRef.current || seq !== recheckSeqRef.current) return;
      if (
        doc.docId &&
        (doc.openId ?? "") !== "" &&
        activationReportedOpenIdRef.current === doc.openId
      ) {
        activationReportedOpenIdRef.current = "";
        return;
      }
      doc.onLoaded?.();
      onShown?.({
        workspace: docWorkspaceRef.current,
        resolvedPath: docResolvedPathRef.current,
        openedAt: recheckStartedAt,
        fileIdentity: docIdentityRef.current,
      });
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [minimized, runSilentRecheck, mdDecodeFailed, loadError]);

  // 切换工作表：从已解析的工作簿直接取（模块已加载，无重复解析成本）。
  const switchSheet = (name: string) => {
    const XLSX = xlsxModuleRef.current;
    const workbook = workbookRef.current;
    if (!XLSX || !workbook || name === activeSheet || !workbook.Sheets[name]) return;
    setActiveSheet(name);
    const parsed = sheetToRows(XLSX, workbook.Sheets[name]);
    setRows(parsed.rows);
    setSheetPreview({ truncated: parsed.truncated, beyondCap: parsed.beyondCap });
  };

  // 缩放：桌面 Ctrl+滚轮、安卓双指捏合（与会话文字缩放同一实现）。
  // 编辑态会把滚动容器换成 textarea（卸载重挂）：退出编辑后这里随 editing
  // 依赖重绑监听（codex R1 P2-4）。
  useEffect(() => {
    const el = scrollRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (!e.ctrlKey) return;
      e.preventDefault();
      setScale(clampScale(scaleRef.current + (e.deltaY < 0 ? SCALE_STEP : -SCALE_STEP)));
    };
    let pinch: { distance: number; scale: number } | null = null;
    const distance = (touches: TouchList) =>
      Math.hypot(
        touches[0].clientX - touches[1].clientX,
        touches[0].clientY - touches[1].clientY,
      );
    const onTouchStart = (e: TouchEvent) => {
      if (e.touches.length !== 2) return;
      pinch = { distance: Math.max(1, distance(e.touches)), scale: scaleRef.current };
    };
    const onTouchMove = (e: TouchEvent) => {
      if (!pinch) return;
      if (e.touches.length !== 2) {
        pinch = null;
        return;
      }
      e.preventDefault();
      const ratio = distance(e.touches) / pinch.distance;
      setScale(clampScale(pinch.scale * ratio));
    };
    const onTouchEnd = () => {
      pinch = null;
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    el.addEventListener("touchstart", onTouchStart, { passive: true });
    el.addEventListener("touchmove", onTouchMove, { passive: false });
    el.addEventListener("touchend", onTouchEnd);
    el.addEventListener("touchcancel", onTouchEnd);
    return () => {
      el.removeEventListener("wheel", onWheel);
      el.removeEventListener("touchstart", onTouchStart);
      el.removeEventListener("touchmove", onTouchMove);
      el.removeEventListener("touchend", onTouchEnd);
      el.removeEventListener("touchcancel", onTouchEnd);
    };
  }, [loading, loadError, editing]);

  // 内容渲染 / 缩放 / 换工作表 / 转屏后同步位置条（等一帧让布局落地再量高度）；
  // 同时观察滚动内容的子元素尺寸（图片解码/异步布局撑高文档时滑块比例跟随）。
  useEffect(() => {
    if (minimized) return;
    const el = scrollRef.current;
    const raf = requestAnimationFrame(syncPosBar);
    const ro = new ResizeObserver(() => syncPosBar());
    if (el) for (const child of Array.from(el.children)) ro.observe(child);
    return () => {
      cancelAnimationFrame(raf);
      ro.disconnect();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loading, loadError, mdText, rows, activeSheet, scale, minimized, editing]);
  // 窗口尺寸变化（转屏 / 分屏）时重新量滑块。
  useEffect(() => {
    const onResize = () => syncPosBar();
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 位置条滚轮：Ctrl+滚轮与内容区同一缩放语义——必须原生非 passive 监听才能
  // preventDefault，挡住 WebView 对 Ctrl+wheel 的默认页面缩放；普通滚轮按
  // deltaMode 规整后转发为纵向滚动。
  useEffect(() => {
    const bar = posBarRef.current;
    if (!bar) return;
    const onWheel = (e: WheelEvent) => {
      if (e.ctrlKey) {
        e.preventDefault();
        setScale(clampScale(scaleRef.current + (e.deltaY < 0 ? SCALE_STEP : -SCALE_STEP)));
        return;
      }
      const el = scrollRef.current;
      if (!el) return;
      const unit = e.deltaMode === 1 ? 16 : e.deltaMode === 2 ? el.clientHeight : 1;
      el.scrollTop += e.deltaY * unit;
    };
    bar.addEventListener("wheel", onWheel, { passive: false });
    return () => bar.removeEventListener("wheel", onWheel);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // 拖动中途最小化 / 窗口失焦 / 页面隐藏：可能收不到 pointerup，主动结束
  // 位置条拖动（含释放 capture），避免恢复后新按下被「已有活动指针」忽略。
  useEffect(() => {
    if (minimized) resetActivePointer();
  }, [minimized]);
  useEffect(() => {
    const onVisibility = () => {
      if (document.visibilityState === "hidden") resetActivePointer();
    };
    window.addEventListener("blur", resetActivePointer);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      window.removeEventListener("blur", resetActivePointer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /** 顶栏「系统打开」兜底：与媒体卡点开同一链路（同步附件先按对象核对）；
   *  独立文档任务窗由 onOpenExternal 走原生桥。 */
  const openExternal = () => {
    if (onOpenExternal) {
      try {
        onOpenExternal();
      } catch (e) {
        onError?.(`打开媒体失败: ${String(e)}`);
      }
      return;
    }
    // v2.8.83（codex R3 P1-01）：加载中禁用「系统打开」——读回绑定（根 + 解析
    // 路径）尚未落到状态时打开会按原卡片路径重新搜索，可能开到另一份文件。
    if (loading || loadingRef.current) {
      onError?.("文档正在加载，请稍候");
      return;
    }
    // P1-03（codex R4）：复核失败 = 旧绑定可信度存疑，拒绝旧绑定系统打开。
    if (recheckFailed && !doc.blob) {
      onError?.("文档工作区状态待复核，请点重试后再操作");
      return;
    }
    // v2.8.83（codex R3 P1-01）：宿主失败回退带回预绑定（boundWorkspace /
    // boundResolvedPath，任一非空）的普通文档，必须成对使用该绑定：
    // - 字段不全 → 拒绝；
    // - 本次读取未成功 / 读回的绑定与当前目标不一致 → 拒绝（不得退回按原
    //   短路径重新搜索，否则可能把另一份文件交给外部应用）；
    // - 读取成功且读回一致 → 用读回绑定精确打开（下方 openMedia）。
    // 原生任务窗（onOpenExternal 已返回）、blob 与无预绑定的 loadBytes 大文件
    // 流程保持不变。
    if (!loadBytes && !doc.blob) {
      const boundWs = doc.boundWorkspace ?? null;
      const boundResolved = doc.boundResolvedPath ?? null;
      const hasAnyBound = !!boundWs || !!boundResolved;
      if (hasAnyBound) {
        if (!boundWs || !boundResolved) {
          onError?.("文档定位信息不完整，请重新打开文档后再打开");
          return;
        }
        if (docWorkspace !== boundWs || docResolvedPath !== boundResolved) {
          onError?.("文档定位信息已失效，请重新打开文档后再打开");
          return;
        }
      } else if (docWorkspace !== null && docResolvedPath === null) {
        // v2.8.83（codex R1 P0-01）：有根身份却没有解析路径时拒绝绑定打开
        // （path 可能仍是短路径，无法保证打开的就是当前展示的这一份）。
        onError?.("缺少文档解析路径，请重新打开文档后再打开");
        return;
      }
    }
    if (!docIdMode && !doc.blob && !loadBytes && !docIdentity) {
      // codex R10 #32：系统打开必须绑定到本次阅读器已核对的文件对象身份；
      // 读时身份缺失（无法绑定打开代次）时拒绝，不按可变路径交给系统应用。
      onError?.("文档身份未核对，请重新打开文档后再打开");
      return;
    }
    const open =
      docIdMode && doc.docId
        ? api.documentOpenExternal(doc.docId, lastShaRef.current ?? undefined)
        : doc.blob && doc.chatId
          ? api.syncOpenAttachment(doc.chatId, doc.blob, doc.path)
          : invoke<void>("open_media", {
              path: docResolvedPath ?? doc.path,
              chatId: doc.chatId ?? null,
              storageOnly: doc.storageOnly ?? null,
              workspace: docWorkspace ?? null,
              // 聊天卡代数提示（codex R8 #47）：删除重建后的新卡把解析出的当前
              // 文档代数传给系统打开，后端墓碑/对象身份核对不再误拒。
              docId: doc.docIdHint ?? null,
              // codex R10 #32：阅读器已核对的读时对象身份——后端按它拒绝
              // 「读的是 A、打开时已被替换成 B」的派发，并把快照绑定到展示代次。
              expectedIdentity: docIdentity ?? null,
            });
    void open.catch((e) => onError?.(`打开媒体失败: ${String(e)}`));
  };

  const headerBtn =
    "flex h-8 min-w-8 items-center justify-center rounded-md px-1.5 text-xs text-gray-300 transition hover:bg-white/10 active:bg-white/20";

  return (
    <div
      ref={minimized ? undefined : trapRef}
      tabIndex={-1}
      role="dialog"
      aria-modal="true"
      aria-label={`文档阅读器：${doc.display}`}
      onKeyDown={onKeyDown}
      className={minimized ? "hidden" : "fixed inset-0 z-[60] flex flex-col bg-[#0b0e14]"}
    >
      {/* 顶栏：返回（保留在后台） + 文件名 + [编辑切换/保存完成] + 缩放控制 +
          系统打开 + 关闭。编辑态隐藏缩放（只作用于渲染区字号）并换成保存/完成。 */}
      <div
        className="flex shrink-0 items-center gap-1 border-b border-[#2a2f3a] bg-[#10141c] px-2 py-1.5 text-xs"
        style={{ paddingTop: "calc(env(safe-area-inset-top) + 0.375rem)" }}
      >
        {onMinimize && (
          <button
            className={headerBtn}
            aria-label="返回会话（文档保留在后台）"
            title="返回会话（文档保留在后台）"
            onClick={() => requestLeave("minimize")}
          >
            ←
          </button>
        )}
        <span
          className="min-w-0 flex-1 truncate font-mono text-[11px] text-gray-300"
          title={doc.display}
        >
          {doc.display}
        </span>
        {docIdMode && (
          <button
            className={`${headerBtn} ${favorite ? "text-amber-400" : "text-gray-500 hover:text-amber-300"}`}
            aria-label={favorite ? "取消收藏" : "收藏"}
            title={favorite ? "取消收藏" : "收藏"}
            onClick={() => void toggleFavorite()}
          >
            {favorite ? "★" : "☆"}
          </button>
        )}
        {editing ? (
          <>
            {saveErrorHint && (
              <span className="max-w-40 truncate text-[11px] text-red-400" title={saveErrorHint}>
                {saveErrorHint}
              </span>
            )}
            {(recheckFailed || editRevoked) && (
              <button
                className={headerBtn}
                title="重新核对文档和编辑权限，恢复可写后可继续保存"
                onClick={() => void runSilentRecheck()}
              >
                {editRevoked ? "当前只读，重试复核" : "重试复核"}
              </button>
            )}
            <button
              className={headerBtn}
              aria-label="保存"
              title="保存（Ctrl+S）"
              disabled={!isDirty || saving || editRevoked}
              onClick={() => void doSave()}
            >
              {saving ? "保存中…" : "保存"}
            </button>
            <button
              className={headerBtn}
              aria-label="完成编辑"
              title="完成编辑（回到预览）"
              onClick={requestExitEdit}
            >
              ✓ 完成
            </button>
          </>
        ) : (
          <>
            {editableDoc && editingAllowed && (
              <button
                className={headerBtn}
                aria-label="编辑"
                title="编辑（Ctrl+E）"
                onClick={enterEdit}
              >
                ✎ 编辑
              </button>
            )}
            <button
              className={headerBtn}
              aria-label="缩小"
              onClick={() => setScale((s) => Math.max(SCALE_MIN, s - SCALE_STEP))}
            >
              A−
            </button>
            <button
              className={headerBtn}
              aria-label="重置缩放"
              title="重置缩放"
              onClick={() => setScale(100)}
            >
              {scale}%
            </button>
            <button
              className={headerBtn}
              aria-label="放大"
              onClick={() => setScale((s) => Math.min(SCALE_MAX, s + SCALE_STEP))}
            >
              A+
            </button>
          </>
        )}
        <button
          className={headerBtn}
          aria-label="用系统应用打开"
          title={loading ? "文档加载中，请稍候" : "用系统应用打开"}
          disabled={loading}
          onClick={openExternal}
        >
          ↗
        </button>
        <button
          onClick={() => requestLeave("close")}
          aria-label="关闭文档"
          title="关闭文档"
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-md text-base text-gray-300 transition hover:bg-white/10 active:bg-white/20"
        >
          ✕
        </button>
      </div>
      {/* xlsx 工作表切换条。 */}
      {!editableDoc && sheetNames.length > 1 && (
        <div
          ref={sheetTabsRef}
          className="flex shrink-0 gap-1 overflow-x-auto border-b border-[#2a2f3a] bg-[#10141c] px-2 py-1"
        >
          {sheetNames.map((name) => (
            <button
              key={name}
              onClick={() => switchSheet(name)}
              className={`max-w-40 shrink-0 truncate rounded px-2 py-0.5 text-[11px] transition ${
                name === activeSheet
                  ? "bg-indigo-600 text-white"
                  : "text-gray-400 hover:bg-white/10 hover:text-gray-200"
              }`}
            >
              {name}
            </button>
          ))}
        </div>
      )}
      {/* 内容区：滚动容器 + 右缘阅读位置条（原生滚动条在安卓 WebView 上几乎
          不可见，用它标示当前读到哪；点按/拖动滑块可跳转）。 */}
      <div className="relative min-h-0 flex-1">
        {!editing && (
        <div
          ref={posBarRef}
          aria-hidden="true"
          style={{
            display: "none",
            // 底部避让手势条/导航栏安全区（与滚动容器同一 offset）。
            bottom: "calc(env(safe-area-inset-bottom) + 0.5rem)",
          }}
          className="absolute right-0 top-2 z-10 w-4 touch-none"
          onPointerDown={(e) => {
            // 已有指针在拖动时忽略新触点（多指去重）；主指针且鼠标仅左键。
            if (posActivePointerRef.current !== null) return;
            if (!e.isPrimary || (e.pointerType === "mouse" && e.button !== 0)) return;
            posActivePointerRef.current = e.pointerId;
            try {
              e.currentTarget.setPointerCapture(e.pointerId);
            } catch {
              // 旧 WebView 不支持 capture：指针滑出条外时由 onPointerLeave 结束拖动。
            }
            posSeekFromY(e.clientY);
          }}
          onPointerMove={(e) => {
            if (posActivePointerRef.current !== e.pointerId) return;
            posSeekFromY(e.clientY);
          }}
          onPointerUp={(e) => {
            posEndDrag(e.pointerId);
          }}
          onPointerCancel={(e) => {
            posEndDrag(e.pointerId);
          }}
          onLostPointerCapture={(e) => {
            if (posActivePointerRef.current === e.pointerId) posActivePointerRef.current = null;
          }}
          onPointerLeave={(e) => {
            // capture 失败的兜底：同一指针滑出条外即结束拖动（capture 成功时
            // 拖动中不会触发 leave；其它指针的 leave 不影响）。
            if (posActivePointerRef.current === e.pointerId) posActivePointerRef.current = null;
          }}
        >
          {/* 视觉轨（细，右缘留 4px）；命中区是外层 16px 宽的透明容器。 */}
          <div className="absolute inset-y-0 right-1 w-2">
            <div
              ref={posThumbRef}
              className="doc-pos-thumb absolute left-1/2 w-1 -translate-x-1/2 rounded-full bg-gray-500"
              style={{ top: 0, height: `${POS_THUMB_MIN}px` }}
            />
          </div>
        </div>
        )}
        {editing ? (
          <textarea
            autoFocus
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            spellCheck={false}
            aria-label="编辑文档内容"
            className="h-full w-full resize-none bg-transparent p-4 font-mono text-[13px] leading-relaxed text-gray-200 outline-none"
            style={{ paddingBottom: "calc(env(safe-area-inset-bottom) + 0.75rem)" }}
          />
        ) : (
        <div
          ref={scrollRef}
          onScroll={(e) => {
            if (!minimized) savedScrollTop.current = e.currentTarget.scrollTop;
            syncPosBar();
          }}
          className="h-full overflow-y-auto overscroll-contain px-4 py-3"
        style={{ paddingBottom: "calc(env(safe-area-inset-bottom) + 0.75rem)" }}
      >
        {loading && (
          <div className="flex h-full items-center justify-center">
            <span className="block h-8 w-8 animate-spin rounded-full border-2 border-gray-500 border-t-transparent" />
          </div>
        )}
        {!loading && loadError === null && recheckFailed && (
          <div className="flex flex-col items-center gap-3 py-4 text-center">
            <p className="text-sm text-amber-300">工作区状态待复核（项目目录可能已变化）。</p>
            <button
              onClick={() => void runSilentRecheck()}
              className="rounded-lg border border-[#2a2f3a] px-4 py-1.5 text-sm text-gray-200 transition hover:border-indigo-500/50"
            >
              重试
            </button>
          </div>
        )}
        {!loading && loadError !== null && (
          <div className="flex h-full flex-col items-center justify-center gap-3 text-sm text-gray-400">
            <span>文档加载失败</span>
            <span className="max-w-full truncate px-4 font-mono text-[11px] text-gray-500">
              {loadError}
            </span>
            <button
              className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 transition hover:bg-white/10"
              onClick={() => setRetryNonce((n) => n + 1)}
            >
              重试
            </button>
          </div>
        )}
        {!loading && loadError === null && editableDoc && !csv && mdText !== null && (
          <div
            className="doc-reader-select text-selectable mx-auto max-w-3xl text-gray-200"
            style={{ fontSize: `${(14 * scale) / 100}px` }}
          >
            {md ? (
              <AssistantMarkdown content={mdText} />
            ) : (
              <pre className="whitespace-pre-wrap break-words font-mono text-[13px] leading-relaxed">
                {mdText}
              </pre>
            )}
            {!editingAllowed && (
              <p className="mt-3 border-t border-[#2a2f3a] pt-2 text-[11px] text-gray-500">
                {mdDecodeFailed
                  ? "文件不是有效的 UTF-8 文本，只读。"
                  : docIdMode && !docEditableFlag
                    ? "当前文档只读（来源未确认或属于敏感文件，或当前文件系统不支持安全原子保存）。"
                    : doc.blob
                    ? "同步附件引用的文档在阅读器中只读（原地编辑会破坏消息内容校验）；长按可选择复制。"
                    : !docIdMode && docReadEditable === false
                      ? "当前文档只读，可能是来源尚未确认或文件系统不支持安全原子保存。"
                      : recheckFailed
                        ? "工作区状态待复核，编辑暂停；点上方重试复核后可继续编辑。"
                        : writable
                          ? "缺少读时哈希基线，只读。"
                          : "当前来源不可编辑（任务窗 meta 标记只读）。"}
              </p>
            )}
            {md && mdMentionsRelativeImages(mdText) && (
              <p className="mt-3 border-t border-[#2a2f3a] pt-2 text-[11px] text-gray-500">
                文中引用了本地/相对路径的图片，内置阅读器不加载；带图完整版请用顶栏
                「↗ 系统打开」查看。
              </p>
            )}
          </div>
        )}
        {!loading && loadError === null && (!editableDoc || csv) && (
          <div style={{ fontSize: `${(13 * scale) / 100}px` }}>
            {csv && mdDecodeFailed && (
              <p className="mb-2 text-xs text-amber-400">非标准 UTF-8 文本，已尝试兼容解码，仅供预览。</p>
            )}
            {sheetPreview.beyondCap !== null ? (
              <div className="py-10 text-center text-sm text-gray-500">
                该表数据从第 {sheetPreview.beyondCap} 行开始，超出前 {MAX_ROWS} 行预览上限；
                请用顶栏「↗ 系统打开」查看完整内容。
              </div>
            ) : rows.length === 0 ? (
              sheetPreview.truncated ? (
                <div className="py-10 text-center text-sm text-gray-500">
                  预览窗口内没有该表数据（内容超出前 {MAX_ROWS} 行范围）；
                  请用顶栏「↗ 系统打开」查看完整内容。
                </div>
              ) : (
                <div className="py-10 text-center text-sm text-gray-500">（空工作表）</div>
              )
            ) : (
              <>
                {/* .table-scroll 的横向滚动规则定义在 .md-body 之下，xlsx 表格
                    不在 .md-body 里，这里直接自带 overflow-x-auto。 */}
                <div className="table-scroll doc-reader-select text-selectable overflow-x-auto">
                  <table className="w-max min-w-full border-collapse text-left">
                    <tbody>
                      {rows.map((row, i) => (
                        <tr key={i}>
                          {row.map((cell, j) => (
                            <td
                              key={j}
                              className={`${csv ? "whitespace-pre" : "whitespace-nowrap"} border border-[#2a2f3a] px-2 py-1 ${
                                i === 0
                                  ? "bg-[#141a24] font-semibold text-gray-100"
                                  : "text-gray-300"
                              }`}
                            >
                              {cell}
                            </td>
                          ))}
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
                {sheetPreview.truncated && (
                  <p className="mt-2 text-[11px] text-gray-500">
                    {csv ? "已达到预览上限（行数、单元格数或文本过长）" : `已显示前 ${MAX_ROWS} 行`}，完整内容请用系统应用打开。
                  </p>
                )}
              </>
            )}
          </div>
        )}
        </div>
        )}
      </div>
      {confirmDiscard !== null && !minimized && (
        <SyncConfirm
          title="有未保存的修改"
          confirmText="放弃修改"
          danger
          onConfirm={runDiscardAction}
          onCancel={() => setConfirmDiscard(null)}
        >
          文档有未保存的修改。选择「放弃修改」将丢弃本次编辑；选择取消可以继续
          编辑或保存。
        </SyncConfirm>
      )}
    </div>
  );
}
