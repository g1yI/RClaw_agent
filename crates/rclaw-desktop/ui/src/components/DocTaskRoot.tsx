import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import DocViewer from "./DocViewer";
import { setMarkdownLinkOpener } from "./Markdown";
import { applyThemeToDocument } from "../lib/themeTypes";

/** Android 独立文档任务窗（DocTaskActivity）注入的 JS 桥（addJavascriptInterface）。 */
export interface DocTaskBridge {
  /** JSON：{ path, display, theme }。 */
  meta(): string;
  close(): void;
  openUrl(url: string): void;
  /** 返回系统是否受理（false = 载荷文件缺失/系统无查看器）。 */
  openExternal(): boolean;
}

interface DocTaskMeta {
  path?: string;
  display?: string;
  theme?: string;
}

/** Android 独立文档任务窗入口：只渲染 DocViewer，不启动 App。
 *  这里没有 Tauri IPC：文档字节由原生载荷路由 `/__doc_payload__` 同源读取，
 *  链接与「系统打开」走原生桥；系统返回键由 Activity 默认结束任务窗。 */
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
  const [toast, setToast] = useState<string | null>(null);
  const toastTimer = useRef<number | undefined>(undefined);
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
  const doc = useMemo(
    () => ({ path: docPath, display, chatId: undefined, blob: null }),
    [docPath, display],
  );
  return (
    <>
      <DocViewer
        doc={doc}
        loadBytes={loadBytes}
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
