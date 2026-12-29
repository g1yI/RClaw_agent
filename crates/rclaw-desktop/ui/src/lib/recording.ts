import type { api } from "./api";
import type { RecordingSettings } from "./recordingSettings";

type RecordingApi = Pick<typeof api,
  "whisperModelStatus" | "whisperModelDownload" | "whisperTranscribe" | "discardCapture"
>;

export type VoiceTarget = "primary" | "cancel" | "alternate";
// 16 kHz 单声道 WAV 每秒 32 KB，给本地 20 MiB 和千问 Base64 1000 万字符上限留余量。
export const voiceLimit = (local: boolean) => local ? 600 : 225;

// 收起软键盘时浮层会移动。先看手指的实际位移，再判定命中区域，边界处留出回滞。
export function voiceTarget(
  previous: VoiceTarget, up: number, dx: number, fromCenter: number, over?: string,
  releaseDistance?: number,
): VoiceTarget {
  // 键盘收起可能恰好在最后一次移动和松手之间。不能把已选的取消或转写跳回直发。
  if (previous !== "primary" && releaseDistance !== undefined && releaseDistance < 4) return previous;
  if (previous === "primary" && Math.abs(up) < 14 && Math.abs(dx) < 14) return "primary";
  if (over === "cancel" || over === "alternate") return over;
  if (up < (previous === "primary" ? 56 : 40)) return "primary";
  if (Math.abs(fromCenter) <= 12) return previous === "alternate" ? "alternate" : "cancel";
  return fromCenter > 0 ? "alternate" : "cancel";
}

/** 每次手势单独持有一次采集。松手后到原生停止回执到达前，取消仍可覆盖提交。 */
export class RecordingTake {
  private readonly controller = new AbortController();
  get signal() { return this.controller.signal; }
  get cancelled() { return this.signal.aborted; }
  alternate = false;
  durationMs = 0;
  private released = false;
  private resolve!: () => void;
  private readonly release = new Promise<void>((resolve) => { this.resolve = resolve; });

  finish(submit: boolean, alternate = false) {
    if (!this.released) this.alternate = alternate;
    if (!submit) this.controller.abort();
    this.released = true;
    this.resolve();
  }

  async capture(
    bridge: Pick<typeof api, "recordStart" | "recordStop" | "recordCancel" | "discardCapture">,
    keepOriginal: boolean,
    limitMs: number,
    phase: (state: "recording" | "stopped") => void,
  ) {
    const status = await bridge.recordStart(keepOriginal);
    if (status !== "ok") {
      // 授权弹窗会打断手势，不能在授权后自动开始下一段录音。
      if (status === "permission_requested") throw new Error("请允许麦克风权限，然后重新录音");
      if (this.cancelled) return null;
      throw new Error(status.replace(/^error:/, ""));
    }
    if (this.released) {
      await bridge.recordCancel();
      if (!this.cancelled) throw new Error("请等录音开始后再松开");
      return null;
    }
    const startedAt = performance.now();
    phase("recording");
    let timer: ReturnType<typeof setTimeout>;
    const limit = new Promise<void>((resolve) => { timer = setTimeout(resolve, limitMs); });
    await Promise.race([this.release, limit]);
    clearTimeout(timer!);
    if (this.cancelled) {
      await bridge.recordCancel();
      return null;
    }
    this.durationMs = performance.now() - startedAt;
    phase("stopped");
    const rel = await bridge.recordStop();
    if (!rel) {
      if (this.cancelled) return null;
      throw new Error("录音失败或时长过短");
    }
    // 到时只停采集，仍等松手或点击确认。明确取消的录音即使开启保留原件也丢弃。
    await this.release;
    if (!this.cancelled) return rel;
    await bridge.discardCapture(rel);
    return null;
  }
}

// 原生 Whisper 每次调用都加载独立模型。取消只撤回结果，已进入原生的推理仍须串行收尾。
let lastTranscription: Promise<string | undefined> | undefined;

/** 松手后的两条路径互斥。直发必须等后端消费附件，不能在签票时删除原件。 */
export async function processRecording(
  rel: string,
  settings: RecordingSettings,
  bridge: RecordingApi,
  send: (rel: string) => Promise<void | "transcribe">,
  onText: (text: string) => void,
  progress: (notice: string) => void,
  onError: (message: string) => void,
  take?: RecordingTake,
) {
  // 取消立即删除本次原件。Android 已打开的描述符仍可读，尚未打开时解码失败也不再使用结果。
  let deletion: Promise<void> | undefined;
  const discard = () => deletion ??= bridge.discardCapture(rel)
    .catch((e) => onError(`删除原录音失败：${String(e)}`));
  const signal = take?.signal;
  signal?.addEventListener("abort", discard);
  try {
    if (take?.cancelled) return;
    if (settings.mode === "llm") {
      // 仅在用户明确改选「转文字」后继续走本地识别。
      if (await send(rel) !== "transcribe" || take?.cancelled) return;
    }
    if (!(await bridge.whisperModelStatus()).installed) {
      if (take?.cancelled) return;
      progress("正在准备本地语音模型…");
      await bridge.whisperModelDownload();
      const deadline = Date.now() + 600_000;
      let idle = 0;
      while (!take?.cancelled) {
        await new Promise((resolve) => setTimeout(resolve, 1000));
        if (take?.cancelled) return;
        const status = await bridge.whisperModelStatus();
        if (take?.cancelled) return;
        if (status.installed) break;
        // 原生下载线程可能尚未写入进度，允许几秒的启动时间。
        idle = status.downloading ? 0 : idle + 1;
        if (idle >= 5 || Date.now() > deadline) throw new Error("语音模型准备失败，请重试");
        if (status.total > 0) progress(`正在准备本地语音模型 ${Math.round(status.received * 100 / status.total)}%`);
      }
    }
    if (take?.cancelled) return;
    if (lastTranscription) progress("正在等待上一段识别结束…");
    const run = async () => {
      if (take?.cancelled) return;
      progress("正在本地识别…");
      return bridge.whisperTranscribe(rel, "zh");
    };
    const task = lastTranscription ? lastTranscription.then(run, run) : run();
    lastTranscription = task;
    let text: string | undefined;
    try {
      text = (await task)?.trim();
    } finally {
      if (lastTranscription === task) lastTranscription = undefined;
    }
    if (take?.cancelled) return;
    if (!text) throw new Error("没有识别到语音，请重试");
    onText(text);
  } catch (e) {
    if (!take?.cancelled) throw e;
  } finally {
    signal?.removeEventListener("abort", discard);
    if (!settings.keepOriginal || take?.cancelled) await discard();
  }
}
