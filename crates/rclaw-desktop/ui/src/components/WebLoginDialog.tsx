import { useEffect } from "react";
import { useBackClose } from "../lib/backNav";
import { isAndroidDevice } from "../lib/useIsMobile";
import { useWebLogin } from "../lib/useWebLogin";

/**
 * 全自动登录窗口（设计稿 §20.5 / §21.5）。
 *
 * 宿主会打开一个「独立可见」的浏览器窗口导航到厂商登录页；用户在里面完成
 * 扫码/短信/验证码即可，本组件只轮询登录结果，不接触任何明文凭据。
 */
export default function WebLoginDialog({
  vendor,
  label,
  onClose,
  onDone,
}: {
  vendor: string;
  label: string;
  onClose: () => void;
  onDone: () => void;
}) {
  const login = useWebLogin(onDone);
  const { note, error, begin, session } = login;

  useEffect(() => {
    // 跳过 StrictMode 首次挂载的同步清理，避免第一个废弃请求占住登录槽。
    let mounted = true;
    queueMicrotask(() => {
      if (mounted) void begin(vendor);
    });
    return () => {
      mounted = false;
    };
  }, [begin, vendor]);

  const cancel = () => {
    void login.cancel();
    onClose();
  };
  useBackClose(true, cancel);

  return (
    <div className="fixed inset-0 z-[60] flex items-center justify-center bg-black/60 p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-label={`登录 ${label}`}
        className="w-full max-w-sm rounded-xl border border-[#2a2f3a] bg-[#161a22] p-4 text-gray-200 shadow-2xl"
      >
        <div className="mb-2 flex items-center justify-between">
          <div className="text-sm font-medium">登录 {label}</div>
          <button
            type="button"
            onClick={cancel}
            className="rounded px-1 text-gray-400 hover:text-gray-200"
            aria-label="关闭"
          >
            ✕
          </button>
        </div>
        {session && (
          <p className="mb-3 text-xs leading-relaxed text-gray-400">
            请在独立登录窗口中完成验证。成功后会自动保存登录状态并关闭窗口。
          </p>
        )}
        {!error && (
          <div className="mb-3 flex items-center gap-2 text-xs text-indigo-300">
            <span className="inline-block h-3 w-3 animate-spin rounded-full border-2 border-indigo-400 border-t-transparent" />
            {session ? "等待登录…" : "正在打开登录窗口…"}
          </div>
        )}
        {note && (
          <p className="mb-2 break-all text-[11px] text-gray-500">{note}</p>
        )}
        {error && (
          <p className="mb-2 break-all text-[11px] text-red-400">{error}</p>
        )}
        {error && !isAndroidDevice() && (
          <p className="mb-2 text-[11px] text-gray-500">
            若窗口没有出现，请重试。连续失败时请确认系统 WebView2
            运行时可用（Windows 10/11 通常已自带）。
          </p>
        )}
        <div className="flex justify-end gap-2">
          {error && (
            <button
              type="button"
              onClick={() => void begin(vendor)}
              className="rounded-md border border-indigo-400/40 px-3 py-1.5 text-xs text-indigo-200 hover:bg-indigo-500/10"
            >
              重试登录
            </button>
          )}
          <button
            type="button"
            onClick={cancel}
            className="rounded-md border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 hover:bg-[#1a2030]"
          >
            取消
          </button>
        </div>
      </div>
    </div>
  );
}
