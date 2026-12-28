import { useState } from "react";
import { api } from "../lib/api";

/** 视频采集结果：预填会话、保存或放弃。 */
export default function CaptureDialog({
  rel,
  onDraft,
  onClose,
  onError,
}: {
  rel: string;
  onDraft: (draft: string) => void;
  onClose: () => void;
  onError: (message: string) => void;
}) {
  const [notice, setNotice] = useState<string | null>(null);
  const attachmentLine = `[附件] ${rel}（已放入 agent 工作区）`;

  const send = () => {
    onDraft(attachmentLine);
  };

  const discard = () => {
    void api.discardCapture(rel).catch(() => {});
    onClose();
  };

  const saveLocal = async () => {
    try {
      const result = await api.saveToGallery(rel, "video");
      if (result === "permission_requested") {
        setNotice("请在系统弹窗中授权存储权限后重试");
      } else {
        onClose();
      }
    } catch (e) {
      onError(String(e));
    }
  };

  return (
    <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/50">
      <div
        role="dialog"
        aria-modal="true"
        aria-label="采集结果"
        tabIndex={-1}
        className="mx-4 w-[20rem] rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 shadow-2xl max-md:w-[calc(100%-2rem)]"
      >
        <h2 className="text-sm font-semibold text-gray-100">
          视频已就绪
        </h2>
        <p className="mt-1 truncate font-mono text-[11px] text-gray-500" title={rel}>
          {rel}
        </p>
        {notice && (
          <div className="mt-3">
            <p className="text-[11px] leading-relaxed text-indigo-300">{notice}</p>
          </div>
        )}
        <div className="mt-4 space-y-2">
          <button
            onClick={send}
            className="block w-full rounded-lg bg-indigo-500/10 px-3 py-2 text-left text-sm text-indigo-200 transition hover:bg-indigo-500/20 disabled:opacity-40"
          >
            ➡️ 发送到当前会话
          </button>
          <button
            onClick={() => void saveLocal()}
            className="block w-full rounded-lg px-3 py-2 text-left text-sm text-gray-300 transition hover:bg-[#1a1f29] hover:text-gray-100"
          >
            💾 保存到本地（相册）
          </button>
          <button
            onClick={discard}
            className="block w-full rounded-lg border border-[#2a2f3a] px-3 py-2 text-left text-xs text-gray-400 transition hover:text-gray-200 disabled:opacity-40"
          >
            取消（丢弃本次录制）
          </button>
        </div>
      </div>
    </div>
  );
}
