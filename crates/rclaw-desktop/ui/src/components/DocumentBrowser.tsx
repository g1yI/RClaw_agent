/** 内置文档浏览器与收藏夹（docs/document-browser-design.md）。
 *
 * 侧栏「文档」入口打开：默认「全部文档」，可切换「收藏夹」（同一批文档的筛选
 * 视图，共用列表/阅读器/动作菜单/权限判断）。桌面表格 + 右键菜单，窄屏列表 +
 * 长按菜单，两端都有可见的「更多」按钮。点文件名进入阅读器（App 级数组保留，
 * 返回时本组件不卸载，筛选/排序/滚动位置都在）。
 */
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import type { DocumentItem, DocumentOpenTarget, ExternalSnapshotInfo } from "../lib/api";
import { api } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { useFocusTrap } from "../lib/focusTrap";
import type { DocTarget } from "./DocViewer";

type ViewMode = "all" | "favorites";
type SortMode = "viewed" | "modified" | "name" | "session";

const SORT_LABEL: Record<SortMode, string> = {
  viewed: "最近查看",
  modified: "修改时间",
  name: "名称",
  session: "来源会话",
};

function defaultDirection(sort: SortMode): "asc" | "desc" {
  return sort === "name" || sort === "session" ? "asc" : "desc";
}

function formatTime(ms?: number | null): string {
  if (!ms) return "未查看";
  const date = new Date(ms);
  const now = new Date();
  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
  const time = `${String(date.getHours()).padStart(2, "0")}:${String(date.getMinutes()).padStart(2, "0")}`;
  if (ms >= startOfToday) return `今天 ${time}`;
  if (ms >= startOfToday - 24 * 3600 * 1000) return `昨天 ${time}`;
  const mm = String(date.getMonth() + 1).padStart(2, "0");
  const dd = String(date.getDate()).padStart(2, "0");
  return `${mm}-${dd} ${time}`;
}

function sourceText(item: DocumentItem): string {
  return item.session_label ? `来源: ${item.session_label}` : item.origin_label;
}

function formatSize(size: number): string {
  if (size < 1024) return `${size} B`;
  if (size < 1024 * 1024) return `${(size / 1024).toFixed(1)} KB`;
  return `${(size / 1024 / 1024).toFixed(1)} MB`;
}

function base64ToBytes(base64: string): Uint8Array {
  const bin = atob(base64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

function extBadge(ext: string): string {
  if (!ext) return "文件";
  if (ext === "md" || ext === "markdown") return "MD";
  return ext.toUpperCase().slice(0, 4);
}

/** 是否具有已确认来源或持久编辑信任（codex R8 #18）：未确认的启发式发现只能
 *  移出列表，不能永久删除源文件（与后端 document_delete 的校验一致）。 */
function isProvenanceConfirmed(item: DocumentItem): boolean {
  const candidate = item as DocumentItem & { provenance_confirmed?: boolean };
  if (typeof candidate.provenance_confirmed === "boolean") {
    return candidate.provenance_confirmed;
  }
  return item.origins.length > 0;
}

type PendingAction =
  | "copy"
  | "forwardSession"
  | "forwardSystem"
  | "download"
  | "systemOpen"
  | "delete";

const ACTION_LABEL: Record<PendingAction, string> = {
  copy: "创建副本",
  forwardSession: "转发到会话",
  forwardSystem: "转发到其他应用",
  download: "下载到本地",
  systemOpen: "系统打开",
  delete: "删除文档",
};

export default function DocumentBrowser({
  onClose,
  onOpenDoc,
  onForwardFile,
  hasUnsavedDoc,
  saveUnsavedDoc,
  active = true,
  onFavoriteChanged,
  onDocumentDeleted,
  onError,
}: {
  onClose: () => void;
  onOpenDoc: (target: DocTarget) => void;
  onForwardFile: (file: {
    rel_path: string;
    name: string;
    mime: string;
    size: number;
    sha256: string;
  }) => void;
  hasUnsavedDoc?: (docId: string, rootKey: string, relPath: string) => boolean;
  /** 保存阅读器中的未保存修改；true = 已保存/无脏稿。 */
  saveUnsavedDoc?: (docId: string, rootKey: string, relPath: string) => Promise<boolean>;
  /** 文档浏览器是否处于前台可见（阅读器/其它覆盖层关闭后刷新列表）。 */
  active?: boolean;
  onFavoriteChanged?: (docId: string, favorite: boolean) => void;
  onDocumentDeleted?: (docId: string) => void;
  onError: (message: string) => void;
}) {
  const rootRef = useFocusTrap<HTMLDivElement>();
  useLayoutEffect(() => {
    rootRef.current?.toggleAttribute("inert", !active);
  }, [active, rootRef]);
  const [view, setView] = useState<ViewMode>("all");
  const [sortByView, setSortByView] = useState<
    Record<ViewMode, { sort: SortMode; direction: "asc" | "desc" }>
  >({
    all: { sort: "viewed", direction: "desc" },
    favorites: { sort: "viewed", direction: "desc" },
  });
  const { sort, direction } = sortByView[view];
  const setSort = (next: SortMode) =>
    setSortByView((prev) => ({
      ...prev,
      [view]: { sort: next, direction: defaultDirection(next) },
    }));
  const setDirection = (update: (prev: "asc" | "desc") => "asc" | "desc") =>
    setSortByView((prev) => ({
      ...prev,
      [view]: { ...prev[view], direction: update(prev[view].direction) },
    }));
  const [items, setItems] = useState<DocumentItem[]>([]);
  const [nextCursor, setNextCursor] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [scanning, setScanning] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const preserveRef = useRef<{
    count: number;
    scrollTop: number;
    anchorId?: string;
    anchorOffset?: number;
  } | null>(null);
  const [hint, setHint] = useState<string | null>(null);
  const [hidden, setHidden] = useState<[string, string][] | null>(null);
  const [menu, setMenu] = useState<{
    item: DocumentItem;
    x: number;
    y: number;
  } | null>(null);
  const [confirmDelete, setConfirmDelete] = useState<DocumentItem | null>(null);
  const [confirmCleanupSnapshots, setConfirmCleanupSnapshots] = useState(false);
  const [cleanupInfo, setCleanupInfo] = useState<{
    dir: string;
    snapshots: ExternalSnapshotInfo[];
    inspection_token: string;
    cleanup_supported?: boolean;
  } | null>(null);
  const [cleanupLoading, setCleanupLoading] = useState(false);
  const [snapshotBusy, setSnapshotBusy] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [pendingUnsaved, setPendingUnsaved] = useState<{
    item: DocumentItem;
    action: PendingAction;
  } | null>(null);
  const [pendingBusy, setPendingBusy] = useState(false);
  const [shareFallback, setShareFallback] = useState<{
    item: DocumentItem;
    version: string;
  } | null>(null);
  const listSeq = useRef(0);
  const appendSeq = useRef(0);
  /** 当前视图/排序状态与代次：异步刷新/迟到动作必须绑定发起时的代次，不能
   *  用旧闭包里的 view/sort 覆盖用户后来切换的视图。 */
  const viewRef = useRef(view);
  viewRef.current = view;
  const sortRef = useRef(sort);
  sortRef.current = sort;
  const directionRef = useRef(direction);
  directionRef.current = direction;
  const viewGenerationRef = useRef(0);
  const itemsRef = useRef<DocumentItem[]>([]);
  itemsRef.current = items;
  const pressTimerRef = useRef<number | undefined>(undefined);
  const suppressClickRef = useRef(false);
  const hintTimerRef = useRef<number | undefined>(undefined);

  const showHint = useCallback((text: string) => {
    setHint(text);
    window.clearTimeout(hintTimerRef.current);
    hintTimerRef.current = window.setTimeout(() => setHint(null), 3500);
  }, []);

  useEffect(
    () => () => {
      window.clearTimeout(hintTimerRef.current);
      window.clearTimeout(pressTimerRef.current);
    },
    [],
  );

  const fetchPage = useCallback(
    async (cursor: string | null, append: boolean) => {
      const seq = ++listSeq.current;
      const myAppendSeq = append ? ++appendSeq.current : 0;
      const generation = viewGenerationRef.current;
      if (append) {
        setLoadingMore(true);
      } else {
        // 重新加载/刷新拥有列表所有权：作废在途追加的加载态归属。
        appendSeq.current += 1;
        setLoadingMore(false);
        setLoading(true);
      }
      try {
        const page = await api.documentsList(view, sort, direction, cursor, 100);
        if (seq !== listSeq.current || generation !== viewGenerationRef.current) return;
        if (append && myAppendSeq !== appendSeq.current) return;
        setLoadError(null);
        if (append) {
          setItems((prev) => {
            const seen = new Set(prev.map((item) => item.doc_id));
            return [...prev, ...page.items.filter((item) => !seen.has(item.doc_id))];
          });
        } else {
          setItems(page.items);
        }
        setNextCursor(page.next_cursor ?? null);
        setScanning(!!page.scanning);
      } catch (e) {
        if (seq !== listSeq.current || generation !== viewGenerationRef.current) return;
        if (append && myAppendSeq !== appendSeq.current) return;
        setLoadError(String(e));
      } finally {
        if (seq === listSeq.current && generation === viewGenerationRef.current) {
          setLoading(false);
        }
        if (append && myAppendSeq === appendSeq.current) setLoadingMore(false);
      }
    },
    [view, sort, direction],
  );

  useEffect(() => {
    viewGenerationRef.current += 1;
  }, [view, sort, direction]);

  useEffect(() => {
    void fetchPage(null, false);
  }, [fetchPage]);

  const dismiss = useCallback(() => {
    if (menu) setMenu(null);
    else if (pendingUnsaved) setPendingUnsaved(null);
    else if (shareFallback) setShareFallback(null);
    else if (confirmCleanupSnapshots) setConfirmCleanupSnapshots(false);
    else if (confirmDelete) setConfirmDelete(null);
    else onClose();
  }, [menu, pendingUnsaved, shareFallback, confirmCleanupSnapshots, confirmDelete, onClose]);
  // Esc 与安卓返回统一由 App 按栈顶分派，避免越过转发选择器或权限弹窗。
  useBackClose(active, dismiss);

  const refresh = useCallback(async (boundGeneration?: number) => {
    const viewNow = viewRef.current;
    const sortNow = sortRef.current;
    const directionNow = directionRef.current;
    const generation = viewGenerationRef.current;
    if (boundGeneration !== undefined && boundGeneration !== generation) return;
    let preserve: {
      count: number;
      scrollTop: number;
      anchorId?: string;
      anchorOffset?: number;
    } | null = null;
    const el = listRef.current;
    if (el) {
      const rectTop = el.getBoundingClientRect().top;
      const nodes = Array.from(el.querySelectorAll<HTMLElement>("[data-doc-id]"));
      const anchor = nodes.find(
        (node) => node.getClientRects().length > 0 && node.getBoundingClientRect().bottom > rectTop + 1,
      );
      preserve = {
        count: itemsRef.current.length,
        scrollTop: el.scrollTop,
        anchorId: anchor?.dataset.docId,
        anchorOffset: anchor ? anchor.getBoundingClientRect().top - rectTop : undefined,
      };
      preserveRef.current = preserve;
    }
    const seq = ++listSeq.current;
    // 刷新分页列表：在途追加请求的结果与 loadingMore 归属一并作废；同时结算被
    // 这次刷新抢占的首屏 loading（旧首屏请求 finally 看到 seq 已过期不会清它）。
    appendSeq.current += 1;
    setLoading(false);
    setLoadingMore(false);
    const stillCurrent = () =>
      seq === listSeq.current &&
      generation === viewGenerationRef.current &&
      viewRef.current === viewNow &&
      sortRef.current === sortNow &&
      directionRef.current === directionNow;
    try {
      let collected: DocumentItem[] = [];
      let cursor: string | null = null;
      const targetCount = Math.max(100, preserve?.count ?? 0);
      for (let pageNo = 0; pageNo < 100; pageNo++) {
        const page = await api.documentsList(viewNow, sortNow, directionNow, cursor, 100);
        if (!stillCurrent()) return;
        const seen = new Set(collected.map((item) => item.doc_id));
        collected = [...collected, ...page.items.filter((item) => !seen.has(item.doc_id))];
        cursor = page.next_cursor ?? null;
        setScanning(!!page.scanning);
        if (!cursor || collected.length >= targetCount) break;
      }
      if (!stillCurrent()) return;
      setLoadError(null);
      setItems(collected);
      setNextCursor(cursor);
      requestAnimationFrame(() => {
        const container = listRef.current;
        const saved = preserve;
        if (preserveRef.current === preserve) preserveRef.current = null;
        if (!container || !saved) return;
        if (saved.anchorId) {
          const node = Array.from(
            container.querySelectorAll<HTMLElement>("[data-doc-id]"),
          ).find((candidate) => candidate.dataset.docId === saved.anchorId && candidate.getClientRects().length > 0);
          if (node) {
            const delta = node.getBoundingClientRect().top - container.getBoundingClientRect().top;
            if (saved.anchorOffset !== undefined) {
              container.scrollTop += delta - saved.anchorOffset;
              return;
            }
          }
        }
        container.scrollTop = saved.scrollTop;
      });
    } catch (e) {
      if (!stillCurrent()) return;
      setLoadError(String(e));
    } finally {
      if (seq === listSeq.current && generation === viewGenerationRef.current) {
        setLoading(false);
        setLoadingMore(false);
      }
    }
  }, []);

  const prevActiveRef = useRef(active);
  useEffect(() => {
    const was = prevActiveRef.current;
    prevActiveRef.current = active;
    if (!active || was) return;
    void refresh();
  }, [active, refresh]);

  useEffect(() => {
    if (!active) return;
    const un = api.onSync((event) => {
      if (event.kind === "reload" && event.what === "documents") void refresh();
    });
    return () => { void un.then((fn) => fn()); };
  }, [active, refresh]);

  useEffect(() => {
    if (!active || !scanning) return;
    let stopped = false;
    let timer: number | undefined;
    const schedule = () => {
      timer = window.setTimeout(() => {
        if (stopped) return;
        void refresh().finally(() => {
          if (!stopped) schedule();
        });
      }, 1200);
    };
    schedule();
    return () => {
      stopped = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [active, scanning, refresh]);

  const toggleFavorite = async (item: DocumentItem) => {
    const next = !item.favorite;
    try {
      await api.documentFavorite(item.doc_id, next);
      onFavoriteChanged?.(item.doc_id, next);
      setItems((prev) => {
        const updated = prev.map((row) =>
          row.doc_id === item.doc_id ? { ...row, favorite: next } : row,
        );
        if (view === "favorites" && !next) {
          return updated.filter((row) => row.doc_id !== item.doc_id);
        }
        return updated;
      });
      showHint(next ? "已收藏" : "已取消收藏");
    } catch (e) {
      onError(`收藏操作失败: ${String(e)}`);
    }
  };

  const openItem = async (item: DocumentItem) => {
    // 打开时刻在发起 documentOpen 前捕获：慢哈希的较早打开不能反超后发起的打开。
    const openedAt = Date.now();
    try {
      const target = await api.documentOpen(item.doc_id);
      // 文件核对期间用户可能已返回，旧列表不能再把阅读器或外部应用带到前台。
      if (!rootRef.current) return;
      if (target.reader_kind === "external") {
        await api.documentOpenExternal(item.doc_id, target.version);
        if (rootRef.current) showHint(`已交给系统应用打开：${target.name}`);
        return;
      }
      onOpenDoc({
        docId: target.doc_id,
        openId: target.open_id,
        openedAt,
        versionHint: target.version,
        path: target.name,
        display: target.name,
        editableHint: target.editable,
        favoriteHint: target.favorite,
      });
    } catch (e) {
      if (rootRef.current) onError(`打开文档失败: ${String(e)}`);
    }
  };

  const copyContent = async (item: DocumentItem) => {
    if (item.reader_kind !== "text") {
      onError("该格式不支持文本内容复制（可创建副本、转发或下载）");
      return;
    }
    try {
      const read = await api.documentRead(item.doc_id);
      const text = new TextDecoder("utf-8").decode(base64ToBytes(read.base64));
      await navigator.clipboard.writeText(text);
      showHint("内容已复制");
    } catch (e) {
      onError(`复制内容失败: ${String(e)}`);
    }
  };

  /** 每次动作都重新向宿主确认当前版本（旧列表行可能落后于阅读器保存/外部改写）。 */
  const freshOpen = async (item: DocumentItem): Promise<DocumentOpenTarget> =>
    await api.documentOpen(item.doc_id);

  const runItemAction = async (item: DocumentItem, action: PendingAction) => {
    const actionGeneration = viewGenerationRef.current;
    try {
      if (action === "delete") {
        // 只读引用/已不可用的本地文件不要求内容可访问：直接按索引元数据打开
        // 确认框，仍可移出列表；可用本地文件尽量刷新到最新版本后再确认。
        if (item.kind === "file" && item.status === "available") {
          try {
            const target = await freshOpen(item);
            setConfirmDelete({
              ...item,
              version: target.version,
              favorite: target.favorite,
            });
            return;
          } catch {
            // 文件刚被外部移除/改动：回退到索引信息确认移出/删除记录。
          }
        }
        setConfirmDelete({ ...item });
        return;
      }
      if (action === "copy") {
        const target = await freshOpen(item);
        const copied = await api.documentCopy(item.doc_id, target.version);
        showHint(`已创建副本：${copied.name}`);
        await refresh(actionGeneration);
        return;
      }
      if (action === "forwardSession") {
        const target = await freshOpen(item);
        const result = await api.documentForward(item.doc_id, target.version, "session");
        onForwardFile({
          rel_path: result.staged_rel,
          name: result.name,
          mime: result.mime,
          size: result.size,
          sha256: result.sha256,
        });
        showHint("已准备核验副本附件，请选择目标会话");
        return;
      }
      if (action === "forwardSystem") {
        const target = await freshOpen(item);
        try {
          await api.documentShareSystem(item.doc_id, target.version);
          showHint("已交给系统分享");
        } catch (shareError) {
          const message = String(shareError);
          if (message.includes("系统分享不可用") || message.includes("仅安卓")) {
            // 当前平台无可用系统分享入口：不静默另存副本，交由用户明确选择。
            setShareFallback({ item, version: target.version });
          } else {
            throw shareError;
          }
        }
        return;
      }
      if (action === "download") {
        const target = await freshOpen(item);
        const saved = await api.documentDownload(item.doc_id, target.version);
        if (saved === "permission_requested") {
          onError("请在系统授权弹窗允许后重试下载");
        } else {
          showHint(`已下载到：${saved}`);
        }
        return;
      }
      if (action === "systemOpen") {
        const target = await freshOpen(item);
        if (!rootRef.current) return;
        await api.documentOpenExternal(item.doc_id, target.version);
        if (rootRef.current) showHint("已交给系统应用打开");
      }
    } catch (e) {
      if (action === "systemOpen" && !rootRef.current) return;
      const label = ACTION_LABEL[action];
      onError(`${label}失败: ${String(e)}`);
    }
  };

  /** 统一动作入口：阅读器有未保存修改时先询问「先保存 / 用已保存版本 / 取消」。 */
  const requestAction = (item: DocumentItem, action: PendingAction) => {
    if (hasUnsavedDoc?.(item.doc_id, item.root_key, item.rel_path)) {
      setPendingUnsaved({ item, action });
      return;
    }
    void runItemAction(item, action);
  };

  const resolvePendingUnsaved = async (mode: "save" | "saved") => {
    const pending = pendingUnsaved;
    if (!pending || pendingBusy) return;
    setPendingBusy(true);
    try {
      if (mode === "save") {
        const ok = await saveUnsavedDoc?.(
          pending.item.doc_id,
          pending.item.root_key,
          pending.item.rel_path,
        );
        if (!ok) {
          onError("未保存成功（或找不到对应阅读器的保存句柄），已取消本次操作");
          return;
        }
      }
      setPendingUnsaved(null);
      await runItemAction(pending.item, pending.action);
    } finally {
      setPendingBusy(false);
    }
  };

  // 移出列表不要求先处理草稿：阅读器与草稿必须保留；只有显式选择“同时删除源
  // 文件”时才进入丢弃草稿的确认路径（按钮文案会明确标注）。
  const requestDelete = (item: DocumentItem) => {
    void runItemAction(item, "delete");
  };
  const confirmDeleteDirty = confirmDelete
    ? !!hasUnsavedDoc?.(confirmDelete.doc_id, confirmDelete.root_key, confirmDelete.rel_path)
    : false;

  const performDelete = async (deleteSource: boolean) => {
    if (!confirmDelete || deleting) return;
    setDeleting(true);
    try {
      // 必须使用确认框中展示过的版本，不能静默采用确认后的新版本。
      // 本地文件只有用户点「同时删除源文件」才传 deleteSource=true。
      const outcome = await api.documentDelete(
        confirmDelete.doc_id,
        confirmDelete.version,
        confirmDelete.kind === "file" && deleteSource,
      );
      // codex R7 #19：只有后端确认「源文件已核验删除」才销毁阅读器/草稿并宣告
      // 源删除；「退役索引记录」（记录早已缺失/只移出列表）不销毁阅读器，
      // 也不得声称源文件已被删除（文件可能仍在或已回归）。
      if (outcome.source_deleted) {
        onDocumentDeleted?.(confirmDelete.doc_id);
        showHint("已删除文档并移除源文件");
      } else {
        showHint("已移出列表（阅读器与草稿保留）");
      }
      setItems((prev) => prev.filter((row) => row.doc_id !== confirmDelete.doc_id));
      setConfirmDelete(null);
    } catch (e) {
      onError(`${deleteSource ? "删除源文件" : "移出列表"}失败: ${String(e)}`);
    } finally {
      setDeleting(false);
    }
  };

  const rescans = async () => {
    const scanGeneration = viewGenerationRef.current;
    try {
      const result = await api.documentsScan();
      showHint(
        `${result.pending ? "后台继续补录" : "扫描完成"}，新收录 ${result.indexed}，缺失 ${result.missing}，待核对 ${result.ambiguous ?? 0}，跳过 ${result.skipped}`,
      );
      await refresh(scanGeneration);
    } catch (e) {
      onError(`重新扫描失败: ${String(e)}`);
    }
  };

  const openCleanupSnapshots = async () => {
    setConfirmCleanupSnapshots(true);
    setCleanupInfo(null);
    setCleanupLoading(true);
    try {
      const info = await api.documentsExternalSnapshotsInspect();
      setCleanupInfo(info);
    } catch (e) {
      onError(`读取外部编辑快照失败: ${String(e)}`);
    } finally {
      setCleanupLoading(false);
    }
  };

  const importExternalSnapshot = async (snapshot: ExternalSnapshotInfo) => {
    if (!snapshot.doc_id) {
      onError("快照缺少归属文档，无法导回；可另存副本");
      return;
    }
    const inspectionToken = cleanupInfo?.inspection_token;
    if (!inspectionToken) {
      onError("缺少快照检查令牌，请重新打开清理面板检查后再导回");
      return;
    }
    setSnapshotBusy(`import:${snapshot.snapshot_id}`);
    try {
      const result = await api.documentsExternalSnapshotImport(
        snapshot.snapshot_id,
        snapshot.doc_id,
        inspectionToken,
      );
      showHint(`已导回文档：${snapshot.name}（新版本 ${result.version.slice(0, 12)}…）`);
      await refresh(viewGenerationRef.current);
    } catch (e) {
      onError(`导回外部编辑失败: ${String(e)}`);
    } finally {
      setSnapshotBusy(null);
    }
  };

  const saveExternalSnapshotAs = async (snapshot: ExternalSnapshotInfo) => {
    setSnapshotBusy(`save:${snapshot.snapshot_id}`);
    try {
      const result = await api.documentsExternalSnapshotSaveAs(
        snapshot.snapshot_id,
        snapshot.doc_id ?? null,
      );
      showHint(`已另存副本：${result.name}`);
      await refresh(viewGenerationRef.current);
    } catch (e) {
      onError(`另存外部编辑副本失败: ${String(e)}`);
    } finally {
      setSnapshotBusy(null);
    }
  };

  const openMenuAt = (item: DocumentItem, x: number, y: number) => {
    setMenu({
      item,
      x: Math.min(x, window.innerWidth - 220),
      y: Math.min(y, window.innerHeight - 320),
    });
  };

  const moreButton = (item: DocumentItem, label = "更多") => (
    <button
      onClick={(e) => {
        e.stopPropagation();
        const rect = e.currentTarget.getBoundingClientRect();
        openMenuAt(item, rect.left, rect.bottom + 4);
      }}
      title="更多操作"
      aria-label={`${item.name} ${label}`}
      className="rounded-md px-1.5 py-0.5 text-xs text-gray-400 transition hover:bg-white/10 hover:text-gray-200"
    >
      ⋯
    </button>
  );

  const startLongPress = (item: DocumentItem, x: number, y: number) => {
    window.clearTimeout(pressTimerRef.current);
    pressTimerRef.current = window.setTimeout(() => {
      suppressClickRef.current = true;
      openMenuAt(item, x, y);
    }, 500);
  };
  const cancelLongPress = () => {
    window.clearTimeout(pressTimerRef.current);
  };

  const starButton = (item: DocumentItem) => (
    <button
      onClick={(e) => {
        e.stopPropagation();
        void toggleFavorite(item);
      }}
      title={item.favorite ? "取消收藏" : "收藏"}
      aria-label={item.favorite ? "取消收藏" : "收藏"}
      className={`rounded px-1 text-sm leading-none transition ${
        item.favorite ? "text-amber-400" : "text-gray-600 hover:text-amber-300"
      }`}
    >
      {item.favorite ? "★" : "☆"}
    </button>
  );

  const menuButton = (label: string, onClick: () => void, danger = false) => (
    <button
      key={label}
      onClick={(e) => {
        e.stopPropagation();
        setMenu(null);
        onClick();
      }}
      className={`block w-full rounded-md px-3 py-1.5 text-left text-xs transition hover:bg-[#1a1f29] ${
        danger ? "text-red-300 hover:text-red-200" : "text-gray-300 hover:text-gray-100"
      }`}
    >
      {label}
    </button>
  );

  const rows = items;

  return (
    <div
      ref={rootRef}
      tabIndex={-1}
      role="dialog"
      aria-modal="true"
      aria-label="文档浏览器"
      className="fixed inset-0 z-50 flex min-h-0 flex-col bg-[#0f131b] text-gray-200"
      style={{ paddingBottom: "env(safe-area-inset-bottom)" }}
    >
      <div
        className="flex shrink-0 flex-wrap items-center gap-2 border-b border-[#2a2f3a] bg-[#10141c] px-3 py-2 text-xs"
        style={{ paddingTop: "calc(env(safe-area-inset-top) + 0.5rem)" }}
      >
        <button
          onClick={onClose}
          title="返回"
          aria-label="返回"
          className="rounded-md px-2 py-1 text-gray-400 transition hover:bg-white/10 hover:text-gray-200"
        >
          ← 返回
        </button>
        <span className="text-sm font-semibold text-gray-100">文档</span>
        <div className="flex items-center gap-1 rounded-lg bg-[#161a22] p-0.5">
          {(
            [
              ["all", "全部文档"],
              ["favorites", "收藏夹"],
            ] as const
          ).map(([value, label]) => (
            <button
              key={value}
              onClick={() => {
                if (viewRef.current === value) return;
                viewRef.current = value;
                viewGenerationRef.current += 1;
                setView(value);
              }}
              className={`rounded-md px-2.5 py-1 transition ${
                view === value
                  ? "bg-indigo-500/20 text-indigo-200"
                  : "text-gray-400 hover:text-gray-200"
              }`}
            >
              {label}
            </button>
          ))}
        </div>
        <div className="ml-auto flex flex-wrap items-center gap-1.5">
          <label className="flex items-center gap-1 text-gray-500">
            排序
            <select
              value={sort}
              onChange={(e) => {
                const next = e.target.value as SortMode;
                sortRef.current = next;
                directionRef.current = defaultDirection(next);
                viewGenerationRef.current += 1;
                setSort(next);
              }}
              className="rounded-md border border-[#2a2f3a] bg-[#141821] px-2 py-1 text-xs text-gray-200 outline-none"
            >
              {(Object.keys(SORT_LABEL) as SortMode[]).map((mode) => (
                <option key={mode} value={mode}>
                  {SORT_LABEL[mode]}
                </option>
              ))}
            </select>
          </label>
          <button
            onClick={() => {
              const next = directionRef.current === "asc" ? "desc" : "asc";
              directionRef.current = next;
              viewGenerationRef.current += 1;
              setDirection(() => next);
            }}
            title={direction === "asc" ? "升序（点击切换降序）" : "降序（点击切换升序）"}
            aria-label="切换排序方向"
            className="rounded-md border border-[#2a2f3a] bg-[#141821] px-2 py-1 text-gray-300 transition hover:border-indigo-500/50"
          >
            {direction === "asc" ? "↑" : "↓"}
          </button>
          <button className="px-2 py-1 text-xs text-gray-300" onClick={() => {
            if (hidden !== null) setHidden(null);
            else void api.documentHidden().then(setHidden).catch((e) => setHint(String(e)));
          }}>{hidden === null ? "已隐藏" : "收起隐藏列表"}</button>
          <button
            onClick={() => void rescans()}
            title="重新扫描交付文档（更新文件事实与补录输出目录）"
            className="rounded-md border border-[#2a2f3a] bg-[#141821] px-2 py-1 text-gray-300 transition hover:border-indigo-500/50"
          >
            重新扫描
          </button>
        </div>
      </div>
      {hint && (
        <div className="shrink-0 border-b border-[#2a2f3a] bg-indigo-500/10 px-3 py-1 text-[11px] text-indigo-200">
          {hint}
        </div>
      )}
      {hidden && <div className="max-h-40 overflow-auto px-3 py-2 text-xs text-gray-300">
        {!hidden.length && "没有已隐藏的文档"}
        {hidden.map(([id, name]) => <div className="flex justify-between gap-2 py-1" key={id}>
          <span className="truncate" title={name}>{name}</span>
          <button className="shrink-0 text-sky-400" onClick={async () => {
            try {
              setHidden(await api.documentHidden(id));
              await refresh();
            } catch (e) {
              setHint(String(e));
            }
          }}>恢复显示</button>
        </div>)}
      </div>}
      <div ref={listRef} className="min-h-0 flex-1 overflow-y-auto p-3">
        {loading ? (
          <div className="py-12 text-center text-xs text-gray-500">正在加载文档…</div>
        ) : loadError ? (
          <div className="flex flex-col items-center gap-2 py-12 text-xs text-gray-400">
            <span>加载失败：{loadError}</span>
            <button
              onClick={() => void refresh()}
              className="rounded-md border border-[#2a2f3a] px-3 py-1 text-gray-300 hover:border-indigo-500/50"
            >
              重试
            </button>
          </div>
        ) : rows.length === 0 ? (
          <div className="py-12 text-center text-xs text-gray-500">
            {view === "favorites"
              ? "收藏夹为空。在全部文档里点星标即可收藏。"
              : "还没有收录的文档。生成报告或导出文档后会自动出现在这里。"}
          </div>
        ) : (
          <>
            {/* 桌面表格（md+）。 */}
            <table className="hidden w-full table-fixed border-collapse text-left text-xs md:table">
              <thead>
                <tr className="border-b border-[#2a2f3a] text-[11px] text-gray-500">
                  <th className="w-10 px-2 py-2 font-normal">收藏</th>
                  <th className="px-2 py-2 font-normal">名称</th>
                  <th className="w-1/4 px-2 py-2 font-normal">来源会话</th>
                  <th className="w-28 px-2 py-2 font-normal">修改时间</th>
                  <th className="w-28 px-2 py-2 font-normal">最近查看</th>
                  <th className="w-12 px-2 py-2 font-normal">更多</th>
                </tr>
              </thead>
              <tbody>
                {rows.map((item) => (
                  <tr
                    key={item.doc_id}
                    data-doc-id={item.doc_id}
                    onClick={() => void openItem(item)}
                    onContextMenu={(e) => {
                      e.preventDefault();
                      openMenuAt(item, e.clientX, e.clientY);
                    }}
                    className="cursor-pointer border-b border-[#2a2f3a] transition hover:bg-[#1a1f29]"
                  >
                    <td className="px-2 py-2">{starButton(item)}</td>
                    <td className="px-2 py-2">
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="shrink-0 rounded bg-[#1a1f29] px-1.5 py-0.5 text-[10px] text-gray-500">
                          {extBadge(item.ext)}
                        </span>
                        <span className="min-w-0 whitespace-pre-wrap text-gray-200 [overflow-wrap:anywhere]" title={item.name}>
                          {item.name}
                        </span>
                        <span className="shrink-0 text-[10px] text-gray-600">
                          {formatSize(item.size)}
                        </span>
                      </div>
                    </td>
                    <td className="truncate px-2 py-2 text-gray-400" title={sourceText(item)}>
                      {sourceText(item)}
                    </td>
                    <td className="whitespace-nowrap px-2 py-2 text-gray-500">
                      {formatTime(item.modified_at)}
                    </td>
                    <td className="whitespace-nowrap px-2 py-2 text-gray-500">
                      {formatTime(item.last_viewed_at)}
                    </td>
                    <td className="px-2 py-2 text-right">{moreButton(item)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
            {/* 窄屏列表。 */}
            <div className="space-y-2 md:hidden">
              {rows.map((item) => (
                <div
                  key={item.doc_id}
                  data-doc-id={item.doc_id}
                  onClick={() => {
                    if (suppressClickRef.current) {
                      suppressClickRef.current = false;
                      return;
                    }
                    void openItem(item);
                  }}
                  onTouchStart={(e) => {
                    const touch = e.touches[0];
                    if (touch) startLongPress(item, touch.clientX, touch.clientY);
                  }}
                  onTouchMove={cancelLongPress}
                  onTouchEnd={cancelLongPress}
                  onTouchCancel={cancelLongPress}
                  className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-3"
                >
                  <div className="flex items-start gap-2">
                    {starButton(item)}
                    <div className="min-w-0 flex-1">
                      <div className="flex items-center gap-2">
                        <span className="shrink-0 rounded bg-[#1a1f29] px-1.5 py-0.5 text-[10px] text-gray-500">
                          {extBadge(item.ext)}
                        </span>
                        <span className="min-w-0 whitespace-pre-wrap text-sm text-gray-200 [overflow-wrap:anywhere] [.android-app_&]:truncate">
                          {item.name}
                        </span>
                      </div>
                      <div className="mt-1 truncate text-[11px] text-gray-400" title={sourceText(item)}>
                        {sourceText(item)}
                      </div>
                      <div className="mt-0.5 text-[11px] text-gray-500">
                        修改 {formatTime(item.modified_at)} · 查看{" "}
                        {formatTime(item.last_viewed_at)}
                      </div>
                    </div>
                    {moreButton(item)}
                  </div>
                </div>
              ))}
            </div>
          </>
        )}
        {!loading && !loadError && nextCursor && (
          <div className="flex justify-center py-4">
            <button
              onClick={() => void fetchPage(nextCursor, true)}
              disabled={loadingMore}
              className="rounded-full border border-[#2a2f3a] bg-[#1a1f29] px-3 py-1 text-xs text-gray-300 transition hover:border-indigo-500/50 disabled:opacity-50"
            >
              {loadingMore ? "加载中…" : "加载更多"}
            </button>
          </div>
        )}
      </div>

      {menu && (
        <div
          className="fixed inset-0 z-[70]"
          onMouseDown={() => setMenu(null)}
          onTouchStart={() => setMenu(null)}
        >
          <div
            style={{ left: menu.x, top: menu.y }}
            className="fixed min-w-48 rounded-xl border border-[#2a2f3a] bg-[#141821] p-1 shadow-2xl"
            onMouseDown={(e) => e.stopPropagation()}
            onTouchStart={(e) => e.stopPropagation()}
          >
            {menuButton("查看 / 编辑", () => void openItem(menu.item))}
            {menuButton(menu.item.favorite ? "取消收藏" : "收藏", () =>
              void toggleFavorite(menu.item),
            )}
            {menuButton("创建副本（独立文件）", () => requestAction(menu.item, "copy"))}
            {menuButton("复制内容", () => void copyContent(menu.item))}
            {menuButton("转发到会话", () => requestAction(menu.item, "forwardSession"))}
            {menuButton("转发到其他应用", () => requestAction(menu.item, "forwardSystem"))}
            {menuButton("下载到本地", () => requestAction(menu.item, "download"))}
            {menuButton("系统打开", () => requestAction(menu.item, "systemOpen"))}
            {menuButton("清理系统打开副本…", () => void openCleanupSnapshots())}
            <div className="my-1 border-t border-[#252b36]" />
            {menuButton(
              menu.item.kind === "sync_ref" ? "移出列表…" : "移除 / 删除文档…",
              () => requestDelete(menu.item),
              true,
            )}
          </div>
        </div>
      )}

      {pendingUnsaved && (
        <div className="fixed inset-0 z-[80] flex items-center justify-center bg-black/50">
          <div className="mx-4 w-[25rem] max-w-full rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 text-xs shadow-2xl">
            <h2 className="text-sm font-semibold text-gray-100">文档有未保存的修改</h2>
            <p className="mt-2 break-all text-gray-300">{pendingUnsaved.item.name}</p>
            <p className="mt-2 text-[11px] text-gray-400">
              执行「{ACTION_LABEL[pendingUnsaved.action]}」前，请选择先保存阅读器中的修改，
              或使用磁盘上已保存的版本
              {pendingUnsaved.action === "delete" ? "（删除会丢弃未保存修改）" : ""}。
            </p>
            <div className="mt-4 flex flex-wrap justify-end gap-2">
              <button
                onClick={() => setPendingUnsaved(null)}
                disabled={pendingBusy}
                className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-gray-300 transition hover:border-gray-500 disabled:opacity-50"
              >
                取消
              </button>
              <button
                onClick={() => void resolvePendingUnsaved("saved")}
                disabled={pendingBusy}
                className="rounded-lg border border-amber-500/40 bg-amber-500/10 px-3 py-1.5 text-amber-200 transition hover:bg-amber-500/20 disabled:opacity-50"
              >
                使用已保存版本
              </button>
              <button
                onClick={() => void resolvePendingUnsaved("save")}
                disabled={pendingBusy}
                className="rounded-lg bg-indigo-500/80 px-3 py-1.5 font-medium text-white transition hover:bg-indigo-500 disabled:opacity-50"
              >
                {pendingBusy ? "处理中…" : "先保存再操作"}
              </button>
            </div>
          </div>
        </div>
      )}
      {confirmCleanupSnapshots && (
        <div className="fixed inset-0 z-[80] flex items-center justify-center bg-black/50">
          <div className="mx-4 max-h-[80vh] w-[27rem] max-w-full overflow-y-auto rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 text-xs shadow-2xl">
            <h2 className="text-sm font-semibold text-gray-100">清理系统打开副本</h2>
            <p className="mt-2 text-[11px] text-gray-400">
              {cleanupInfo?.cleanup_supported === false
                ? "当前平台不支持安全删除外部打开副本，不会删除任何副本（仅核对后保留），不影响原文档。若外部应用里还有未导回的重要修改，请先导回原文档或另存独立副本。"
                : "将删除系统打开时生成、保存在应用私有数据目录里的受控过渡副本，不影响原文档。若外部应用里还有未导回的重要修改，请先导回原文档或另存独立副本后再清理。"}
            </p>
            <div className="mt-2 break-all rounded-lg bg-[#10141c] p-2 text-[11px] text-gray-400">
              清理目录：
              <span className="text-gray-200">
                {cleanupLoading
                  ? "正在读取…"
                  : cleanupInfo?.dir ?? "应用私有数据目录 .doc_open"}
              </span>
            </div>
            {cleanupInfo && cleanupInfo.snapshots.length > 0 && (
              <div className="mt-2 space-y-2">
                <div className="text-[11px] text-gray-500">
                  外部编辑快照（{cleanupInfo.snapshots.length}）：
                </div>
                {cleanupInfo.snapshots.map((snapshot) => (
                  <div
                    key={snapshot.snapshot_id}
                    className="rounded-lg border border-[#2a2f3a] bg-[#10141c] p-2"
                  >
                    <div className="break-all text-gray-200">{snapshot.name}</div>
                    <div className="mt-1 break-all text-[10px] text-gray-500">
                      基线版本：{(snapshot.baseline_version ?? "").slice(0, 12) || "未知"}…
                      {snapshot.doc_id ? "" : "（缺少归属文档）"}
                    </div>
                    <div className="mt-2 flex justify-end gap-2">
                      <button
                        disabled={snapshotBusy !== null || !snapshot.doc_id}
                        onClick={() => void importExternalSnapshot(snapshot)}
                        className="rounded-md border border-[#2a2f3a] px-2 py-1 text-[11px] text-gray-200 transition hover:border-indigo-500/50 disabled:opacity-50"
                      >
                        {snapshotBusy === `import:${snapshot.snapshot_id}`
                          ? "导回中…"
                          : "导回文档"}
                      </button>
                      <button
                        disabled={snapshotBusy !== null}
                        onClick={() => void saveExternalSnapshotAs(snapshot)}
                        className="rounded-md border border-[#2a2f3a] px-2 py-1 text-[11px] text-gray-200 transition hover:border-indigo-500/50 disabled:opacity-50"
                      >
                        {snapshotBusy === `save:${snapshot.snapshot_id}`
                          ? "另存中…"
                          : "另存副本"}
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            )}
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setConfirmCleanupSnapshots(false)}
                className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-gray-300 transition hover:border-gray-500"
              >
                取消
              </button>
              <button
                disabled={
                  snapshotBusy !== null || cleanupInfo?.cleanup_supported === false
                }
                onClick={() => {
                  // 导回/另存进行中不得清理（codex R8 #22）：避免删除唯一的外部
                  // 编辑副本；后端也因此把清理与导回全程串行。
                  if (snapshotBusy !== null) return;
                  // 平台不支持安全删除时后端只核对保留，不提交无意义的清理请求（R11-c）。
                  if (cleanupInfo?.cleanup_supported === false) return;
                  // 只清理检查面板确认过的快照集合（codex R7 #22 / R8 #21）：面板
                  // 展示之后被改写/新建/未列入清单的条目后端一律保留。
                  const confirmedIds = (cleanupInfo?.snapshots ?? []).map(
                    (snapshot) => snapshot.snapshot_id,
                  );
                  const inspectionToken = cleanupInfo?.inspection_token ?? "";
                  if (confirmedIds.length === 0 || !inspectionToken) {
                    onError("没有可清理的外部打开副本（请先刷新检查面板）");
                    return;
                  }
                  setConfirmCleanupSnapshots(false);
                  void api
                    .documentsCleanupExternalSnapshots(confirmedIds, inspectionToken)
                    .then((result) => {
                      const platformUnsupported = result.platform_unsupported ?? 0;
                      if (platformUnsupported > 0) {
                        const otherRetained = Math.max(
                          0,
                          result.retained - platformUnsupported,
                        );
                        showHint(
                          `已清理 ${result.removed} 个外部打开副本；当前平台不支持安全删除外部打开副本，已保留 ${platformUnsupported} 个${otherRetained > 0 ? `；另有 ${otherRetained} 个无法核对或已变化，已保留` : ""}`,
                        );
                      } else {
                        showHint(
                          `已清理 ${result.removed} 个外部打开副本${result.retained > 0 ? `；${result.retained} 个无法核对或已变化，已保留` : ""}`,
                        );
                      }
                    })
                    .catch((e) => onError(`清理外部打开副本失败: ${String(e)}`));
                }}
                className="rounded-lg bg-red-500/80 px-3 py-1.5 font-medium text-white transition hover:bg-red-500 disabled:opacity-50"
              >
                {snapshotBusy !== null
                  ? "处理中…"
                  : cleanupInfo?.cleanup_supported === false
                    ? "当前平台不支持删除"
                    : "确认清理"}
              </button>
            </div>
          </div>
        </div>
      )}
      {shareFallback && (
        <div className="fixed inset-0 z-[80] flex items-center justify-center bg-black/50">
          <div className="mx-4 w-[23rem] max-w-full rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 text-xs shadow-2xl">
            <h2 className="text-sm font-semibold text-gray-100">系统分享不可用</h2>
            <p className="mt-2 break-all text-gray-300">{shareFallback.item.name}</p>
            <p className="mt-2 text-[11px] text-gray-400">
              当前平台不支持直接分享给其他应用。是否改为保存一份独立副本？
            </p>
            <div className="mt-4 flex justify-end gap-2">
              <button
                onClick={() => setShareFallback(null)}
                className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-gray-300 transition hover:border-gray-500"
              >
                取消
              </button>
              <button
                onClick={() => {
                  const pending = shareFallback;
                  setShareFallback(null);
                  void api
                    .documentDownload(pending.item.doc_id, pending.version)
                    .then((saved) => {
                      if (saved === "permission_requested") {
                        onError("请在系统授权弹窗允许后重试下载");
                      } else {
                        showHint(`已保存副本：${saved}`);
                      }
                    })
                    .catch((e) => onError(`保存副本失败: ${String(e)}`));
                }}
                className="rounded-lg bg-indigo-500/80 px-3 py-1.5 font-medium text-white transition hover:bg-indigo-500"
              >
                保存副本
              </button>
            </div>
          </div>
        </div>
      )}
      {confirmDelete && (
        <div className="fixed inset-0 z-[80] flex items-center justify-center bg-black/50">
          <div className="mx-4 w-[25rem] max-w-full rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 text-xs shadow-2xl">
            <h2 className="text-sm font-semibold text-gray-100">
              {confirmDelete.kind === "sync_ref" || !isProvenanceConfirmed(confirmDelete)
                ? "移出列表"
                : "移除或删除文档"}
            </h2>
            <p className="mt-2 text-gray-300">
              {confirmDelete.kind === "sync_ref"
                ? "只读引用仅从「全部文档」与「收藏夹」隐藏，不会删除同步对象："
                : !isProvenanceConfirmed(confirmDelete)
                  ? "从「全部文档」与「收藏夹」隐藏，磁盘上的源文件会保留。"
                  : "默认仅从「全部文档」与「收藏夹」移除并隐藏，不删除源文件；如需同时删除磁盘上的源文件，请选择「同时删除源文件」："}
            </p>
            <div className="mt-2 space-y-1 rounded-lg bg-[#10141c] p-2 text-[11px] text-gray-400">
              <div className="break-all text-gray-200">{confirmDelete.name}</div>
              <div className="break-all">
                位置：{confirmDelete.root_key}/{confirmDelete.rel_path}
              </div>
              <div>
                来源会话：
                {confirmDelete.origins.length > 0
                  ? confirmDelete.origins.map((origin) => origin.label).join("、")
                  : confirmDelete.origin_label}
              </div>
              <div>收藏状态：{confirmDelete.favorite ? "已收藏（将一并移除星标）" : "未收藏"}</div>
              <div>文件版本：{confirmDelete.version.slice(0, 12)}…</div>
            </div>
            {confirmDelete.kind === "file" && isProvenanceConfirmed(confirmDelete) && (
              <p className="mt-2 text-[11px] text-amber-300">
                {confirmDeleteDirty
                  ? "同时删除源文件将丢弃阅读器中未保存的修改，并永久删除源文件（不留隐藏恢复副本），不可恢复；聊天记录会保留，旧文档链接会提示文件已删除。"
                  : "同时删除源文件会永久移除源文件（不留隐藏恢复副本），不可恢复；聊天记录会保留，旧文档链接会提示文件已删除。"}
              </p>
            )}
            {confirmDelete.kind === "file" && !isProvenanceConfirmed(confirmDelete) && (
              <p className="mt-2 text-[11px] text-amber-300">
                {confirmDelete.session_label
                  ? "工具记录可用于显示来源会话，尚不足以授权删除源文件。"
                  : "该文档来源尚未确认，只能移出列表。"}
              </p>
            )}
            <div className="mt-4 flex flex-wrap justify-end gap-2">
              <button
                onClick={() => setConfirmDelete(null)}
                disabled={deleting}
                className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-gray-300 transition hover:border-gray-500"
              >
                取消
              </button>
              <button
                onClick={() => void performDelete(false)}
                disabled={deleting}
                className="rounded-lg border border-[#2a2f3a] bg-[#1a1f29] px-3 py-1.5 font-medium text-gray-200 transition hover:border-indigo-500/50 disabled:opacity-50"
              >
                {deleting ? "处理中…" : "移出列表"}
              </button>
              {confirmDelete.kind === "file" && isProvenanceConfirmed(confirmDelete) && (
                <button
                  onClick={() => void performDelete(true)}
                  disabled={deleting}
                  className="rounded-lg bg-red-500/80 px-3 py-1.5 font-medium text-white transition hover:bg-red-500 disabled:opacity-50"
                >
                  {deleting
                    ? "处理中…"
                    : confirmDeleteDirty
                      ? "放弃修改并删除源文件"
                      : "同时删除源文件"}
                </button>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

