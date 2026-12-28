import type { api } from "./api";
import type { RecordingSettings } from "./recordingSettings";

type RecordingApi = Pick<typeof api,
  "whisperModelStatus" | "whisperModelDownload" | "whisperTranscribe" | "discardCapture"
>;

/** 松手后的两条路径互斥。直发必须等后端消费附件，不能在签票时删除原件。 */
export async function processRecording(
  rel: string,
  settings: RecordingSettings,
  bridge: RecordingApi,
  send: (rel: string) => Promise<void>,
  onText: (text: string) => void,
  progress: (notice: string) => void,
  onError: (message: string) => void,
) {
  try {
    if (settings.mode === "llm") {
      progress("正在发送录音…");
      await send(rel);
      return;
    }
    if (!(await bridge.whisperModelStatus()).installed) {
      progress("正在准备本地语音模型…");
      await bridge.whisperModelDownload();
      const deadline = Date.now() + 600_000;
      let idle = 0;
      while (true) {
        await new Promise((resolve) => setTimeout(resolve, 1000));
        const status = await bridge.whisperModelStatus();
        if (status.installed) break;
        // 原生下载线程可能尚未写入进度，允许几秒的启动时间。
        idle = status.downloading ? 0 : idle + 1;
        if (idle >= 5 || Date.now() > deadline) throw new Error("语音模型准备失败，请重试");
        if (status.total > 0) progress(`正在准备本地语音模型 ${Math.round(status.received * 100 / status.total)}%`);
      }
    }
    progress("正在本地识别…");
    const text = (await bridge.whisperTranscribe(rel, "zh")).trim();
    if (!text) throw new Error("没有识别到语音，请重试");
    onText(text);
  } finally {
    if (!settings.keepOriginal) {
      await bridge.discardCapture(rel).catch((e) => onError(`删除原录音失败：${String(e)}`));
    }
  }
}
