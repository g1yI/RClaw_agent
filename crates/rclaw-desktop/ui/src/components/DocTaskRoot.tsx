import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import DocViewer from "./DocViewer";
import { setMarkdownLinkOpener } from "./Markdown";
import { dispatchBackKey } from "../lib/backNav";
import { applyThemeToDocument } from "../lib/themeTypes";

/** Android 独立文档任务窗（DocTaskActivity）注入的 JS 桥（addJavascriptInterface）。 */
export interface DocTaskBridge {
  /** JSON：{ path, display, theme, sha256, writable }（sha256/writable 由 Rust
   *  权威产出：md 编辑保存的读时哈希基线与可写性）。 */
  meta(): string;
  close(): void;
  openUrl(url: string): void;
  /** 返回系统是否受理（false = 载荷文件缺失/系统无查看器）。 */
  openExternal(): boolean;
  /** JS 上报返回键消费状态（编辑态/确认框打开 = true）：原生返回键先交给页面。 */
  setBackConsumed(consumed: boolean): void;
  /** JS 上报脏稿状态：新代 meta 采纳/重载前，Activity 凭它保稿（不重载）。 */
  setPageDirty(dirty: boolean): void;
  /** md 编辑保存（转调 Rust，与桌面 media_doc_write 同一保存核心 + 发布新代）。
   *  返回 JSON：成功 {ok,sha256,contentId,gen,payload,meta}，失败 {error}。 */
  writeContent(content: string, expectedSha256: string): string;
}

interface DocTaskMeta {
  path?: string;
  display?: string;
  theme?: string;
  sha256?: string;
  writable?: boolean;
}

/** Android 独立文档任务窗入口：只渲染 DocViewer，不启动 App。
 *  这里没有 Tauri IPC：文档字节由原生载荷路由 `/__doc_payload__` 同源读取，
 *  链接与「系统打开」走原生桥；md 编辑保存也走原生桥（Rust 同一保存核心）；
 *  系统返回键由 Activity 先问页面（dispatchBackKey 消费编辑态/确认框）再决定
 *  是否退后台。 */
export default function DocTaskRoot({ bridge }: { bridge: DocTaskBridge }) {
  const meta: DocTaskMeta = useMemo(() => {
    try {
      const parsed = JSON.parse(bridge.meta()) as DocTaskMeta;
      return parsed && typeof parsed === "object" ? parsed : {};
    } catch {
      return {};
    }
  }, [bridge]);
  const docPath = typeof meta.path === "string" && meta.path ? meta.path : "document.md";
  const display = typeof meta.display === "string" && meta.display ? meta.display : docPath;
  const theme = typeof meta.theme === "string" && meta.theme ? meta.theme : "dark";
  const metaSha256 = typeof meta.sha256 === "string" && meta.sha256 ? meta.sha256 : undefined;
  const metaWritable = meta.writable === true;
  const [toast, setToast] = useState<string | null>(null);
  const toastTimer = useRef<number | undefined>(undefined);
  /** 在途保存的回执通道（Promise resolve/reject 对）。 */
  const pendingSaveRef = useRef<((sha256: string) => void) | null>(null);
  const pendingSaveRejectRef = useRef<((message: string) => void) | null>(null);
  const flashError = useCallback((message: string) => {
    setToast(message);
    window.clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(() => setToast(null), 4000);
  }, []);
  useEffect(
    () => () => {
      window.clearTimeout(toastTimer.current);
    },
    [],
  );
  useEffect(() => {
    applyThemeToDocument(theme);
  }, [theme]);
  useEffect(() => {
    setMarkdownLinkOpener((href) => bridge.openUrl(href));
    return () => setMarkdownLinkOpener(null);
  }, [bridge]);
  const loadBytes = useCallback(async () => {
    const res = await fetch("/__doc_payload__", { cache: "no-store" });
    if (!res.ok) throw new Error(`读取文档失败（HTTP ${res.status}）`);
    return new Uint8Array(await res.arrayBuffer());
  }, []);
  const openExternal = useCallback(() => {
    if (!bridge.openExternal()) throw new Error("系统未受理打开请求");
  }, [bridge]);
  /** 保存走原生桥（后台线程执行 + 生成代次回执）：writeContent 同步返回
   *  accepted 标记，真正结果由 Activity 经 window.__docSaveDone 异步回执
   *  （codex R3 P2-7——JavaBridge 线程不再被文件锁阻塞页面）。返回新内容哈希
   *  给 DocViewer 更新基线；snapshotError 走 toast（旧载荷提示）。 */
  const saveContent = useCallback(
    (content: string, expectedSha256: string) =>
      new Promise<string>((resolve, reject) => {
        // reject 通道同样要登记（codex R4 P1-2：漏登记会让保存失败后 Promise
        // 永不 settle，saving 卡死、页面无法退出/再保存）。
        pendingSaveRef.current = resolve;
        pendingSaveRejectRef.current = reject;
        let raw: string;
        try {
          raw = bridge.writeContent(content, expectedSha256);
        } catch (err) {
          // 同步桥抛异常：不会有 __docSaveDone 回执，这里直接结案。
          pendingSaveRejectRef.current?.(
            err instanceof Error ? err.message : "保存调用失败",
          );
          pendingSaveRef.current = null;
          pendingSaveRejectRef.current = null;
          return;
        }
        // 同步受理失败（只读门禁等）：直接拒绝，无需等异步回执。
        try {
          const parsed = JSON.parse(raw) as {
            accepted?: boolean;
            error?: string;
          };
          if (!parsed.accepted) {
            pendingSaveRejectRef.current?.(parsed.error ?? "保存失败");
            pendingSaveRef.current = null;
            pendingSaveRejectRef.current = null;
          }
        } catch {
          pendingSaveRejectRef.current?.("保存响应解析失败");
          pendingSaveRef.current = null;
          pendingSaveRejectRef.current = null;
        }
      }),
    [bridge],
  );
  /** 原生返回键/物理 Esc 的页面侧入口（Activity 判 pageBackConsumed 后调用）：
   *  弹栈消费编辑态/确认框；页面没得消费时回报 false，让原生退后台。 */
  useEffect(() => {
    (window as unknown as Record<string, unknown>).__docSaveDone = (raw: string) => {
      let parsed: {
        ok?: boolean;
        sha256?: string;
        error?: string;
        snapshotError?: string;
      };
      const resolve = pendingSaveRef.current;
      const reject = pendingSaveRejectRef.current;
      pendingSaveRef.current = null;
      pendingSaveRejectRef.current = null;
      try {
        parsed = JSON.parse(raw) as typeof parsed;
      } catch {
        reject?.("保存响应解析失败");
        return;
      }
      if (!parsed.ok || typeof parsed.sha256 !== "string") {
        reject?.(parsed.error ?? "保存失败");
        return;
      }
      if (parsed.snapshotError) {
        flashError(parsed.snapshotError);
      }
      resolve?.(parsed.sha256);
    };
    (window as unknown as Record<string, unknown>).__docBack = () => {
      // 只派发一次返回语义（弹栈消费编辑态/确认框）。按键结果是否影响「下次
      // 拦截」由 onEditingStateChange 的持续状态上报维护，这里不回写——把
      // 本次已消费写成下次拦截状态会让原生返回键误拦（codex R1 P2-1/P2-2）。
      dispatchBackKey();
    };
    (window as unknown as Record<string, unknown>).__docNotice = (message: string) => {
      flashError(String(message));
    };
    return () => {
      const host = window as unknown as Record<string, unknown>;
      delete host.__docBack;
      delete host.__docNotice;
      delete host.__docSaveDone;
    };
  }, [bridge, flashError]);
  const doc = useMemo(
    () => ({ path: docPath, display, chatId: undefined, blob: null }),
    [docPath, display],
  );
  return (
    <>
      <DocViewer
        doc={doc}
        loadBytes={loadBytes}
        baselineSha256={metaSha256}
        writable={metaWritable}
        saveContent={saveContent}
        onEditingStateChange={(backConsumed, dirty, confirmOpen) => {
          bridge.setBackConsumed(backConsumed || confirmOpen);
          bridge.setPageDirty(dirty);
        }}
        onOpenExternal={openExternal}
        onError={flashError}
        onClose={() => bridge.close()}
      />
      {toast && (
        <div className="pointer-events-none fixed bottom-6 left-1/2 z-[70] max-w-[calc(100%-2rem)] -translate-x-1/2 rounded-lg border border-red-500/40 bg-[#141821] px-4 py-2 text-xs text-red-300 shadow-xl">
          {toast}
        </div>
      )}
    </>
  );
}
