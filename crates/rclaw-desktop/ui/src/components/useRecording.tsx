import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api, type ModelState } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { createLongPressGuard } from "../lib/longPress";
import { processRecording, RecordingTake, voiceLimit, voiceTarget, type VoiceTarget } from "../lib/recording";
import { readRecordingSettings } from "../lib/recordingSettings";
import { RecordingOverlay, RecordingPrompt } from "./RecordingOverlay";

// 原生采集器只有一个，Chat 按记录换代重新挂载时也要等上一段释放麦克风。
let capturing = false;

type Recording = {
  take: RecordingTake;
  sessionKey: string;
  recordEpoch: number;
  hold: boolean;
  local: boolean;
  stage: "starting" | "recording" | "stopped" | "transcribing" | "committed" | "confirm";
  prompt?: { title: string; message: string; local: boolean; resolve: () => void };
};

export function useRecording({
  input, enabled, sessionKey, recordEpoch, busy, model, revision, sending, onText, send, onError,
}: {
  input: React.RefObject<HTMLTextAreaElement>;
  enabled: boolean;
  sessionKey: string;
  recordEpoch: number;
  busy: boolean;
  model?: ModelState;
  revision?: number;
  sending: boolean;
  onText: (text: string) => void;
  send: (rel: string) => Promise<boolean>;
  onError: (message: string) => void;
}) {
  const [recording, setRecording] = useState<Recording | null>(null);
  const current = useRef<Recording | null>(null);
  const [cancelled, setCancelled] = useState<Recording | null>(null);
  const [target, setTarget] = useState<VoiceTarget>("primary");
  const live = useRef({ sessionKey, recordEpoch, busy, model, revision, enabled });
  live.current = { sessionKey, recordEpoch, busy, model, revision, enabled };
  const [notice, setNotice] = useState("");

  const show = (next: Recording | null) => {
    current.current = next;
    setRecording(next);
  };
  const cancel = (take: RecordingTake) => {
    const job = current.current;
    if (job?.take !== take || take.cancelled || job.stage === "committed") return;
    take.finish(false);
    job.prompt?.resolve();
    setCancelled(job);
    // 转写只读已停止的文件。允许重新录音，旧回执既不改草稿也不清除新录音的界面。
    if (job.stage === "transcribing" || job.prompt) show(null);
  };
  const start = (hold: boolean) => {
    if (!enabled || sending || current.current) return;
    if (capturing) {
      onError("上一段录音正在结束，请稍后再录");
      return;
    }
    const settings = readRecordingSettings();
    const take = new RecordingTake();
    const local = settings.mode === "local";
    const base = { take, sessionKey, recordEpoch, hold, local };
    const phase = (stage: Recording["stage"]) => show({ ...base, stage });
    setCancelled(null);
    setTarget("primary");
    setNotice("");
    phase("starting");
    const run = async () => {
      capturing = true;
      const rel = await take.capture(api, settings.keepOriginal, voiceLimit(local) * 1000, phase)
        .finally(() => { capturing = false; });
      if (!rel) return;

      const blocked = () => {
        const now = live.current;
        if (now.busy) return "会话正在执行任务";
        if (!model || revision !== now.revision || model.model !== now.model?.model ||
          model.provider !== now.model.provider) return "会话模型已变化";
        const option = model.models.find((m) => m.model === model.model);
        if (model.unavailable_reason || option?.tier === "free" || option?.supports_audio === false) return "当前模型不支持语音";
        if (take.durationMs > voiceLimit(false) * 1000 && local) return "录音超过直发时长上限";
      };
      // 只在本地模式改发原音时确认。原音无法发送时，仍允许转文字，不静默切换。
      const ask = (reason?: string) => new Promise<void>((resolve) => {
        show({ ...base, stage: "confirm", prompt: {
          title: reason || "发送这段语音？",
          message: reason ? "可以在本机转成文字，追加到输入框。" :
            "将原录音发给 " + model?.provider + " / " + model?.model +
            "。输入框草稿会保留，消息附件和模型服务可能保留录音副本。",
          local: !!reason, resolve,
        } });
      });
      const transcribe = () => {
        phase("transcribing");
        setNotice("正在准备识别…");
        return "transcribe" as const;
      };
      const sendAudio = async (path: string) => {
        let reason = blocked();
        if (local && !reason) {
          await ask();
          if (take.cancelled) return;
          reason = blocked();
        }
        if (!reason) {
          phase("committed");
          setNotice("正在发送录音…");
          if (await send(path)) return;
          if (!live.current.enabled || current.current?.take !== take || live.current.sessionKey !== sessionKey ||
            live.current.recordEpoch !== recordEpoch || document.hidden) return;
          reason = "录音未发送";
        }
        await ask(reason);
        if (!take.cancelled) return transcribe();
      };
      const useLocal = local !== take.alternate;
      if (useLocal) transcribe();
      await processRecording(rel, { ...settings, mode: useLocal ? "local" : "llm" }, api, sendAudio, (text) => {
        phase("committed");
        onText(text);
      }, setNotice, onError, take);
    };
    void run().catch((e) => onError(String(e))).finally(() => {
      if (current.current?.take === take) show(null);
    });
    return take;
  };
  const startRef = useRef(start);
  startRef.current = start;

  useEffect(() => {
    if (!cancelled) return;
    const timer = window.setTimeout(() => setCancelled(null), 1400);
    return () => window.clearTimeout(timer);
  }, [cancelled]);

  useLayoutEffect(() => {
    const el = input.current;
    if (!el || !enabled || sending) return;
    let holding: RecordingTake | undefined;
    let finger: Touch | undefined;
    let lastMove: Touch | undefined;
    let choice: VoiceTarget = "primary";
    // 编辑中把整次手势留给系统选词/粘贴，不能先屏蔽命中再等计时结束。
    const canHold = () => el.isConnected && !document.hidden && document.activeElement !== el;
    const guard = createLongPressGuard({
      getScrollTop: () => el.scrollTop,
      isStillValid: () => !!finger && canHold(),
      onFire: () => {
        holding = startRef.current(true);
        if (holding) window.addEventListener("touchstart", multiTouch, { capture: true, passive: false });
      },
    });
    const down = (e: TouchEvent) => {
      if (e.touches.length !== 1 || current.current || !canHold()) return;
      finger = e.touches[0];
      choice = "primary";
      // WebView 会在已有文本上开始原生选词并发出 touchcancel。保留本次触点的
      // 事件目标，暂时让后续选词命中外层；短按抬起即恢复，原生点击仍可定位光标。
      el.style.pointerEvents = "none";
      guard.start(finger.clientX, finger.clientY);
    };
    const reset = () => {
      el.style.pointerEvents = "";
      guard.cancel();
      window.removeEventListener("touchstart", multiTouch, true);
      holding = undefined;
      finger = undefined;
      lastMove = undefined;
    };
    const touchCancel = () => {
      if (holding) cancel(holding);
      reset();
    };
    const focus = () => {
      if (finger && !holding) reset();
    };
    const interrupt = () => {
      reset();
      const job = current.current;
      // 临时遮挡只打断采集。已停录的确认可以恢复，转写仍回填到原会话。
      if (job && !job.prompt && job.stage !== "transcribing") cancel(job.take);
    };
    const slide = (touch: Touch, released = false) => {
      const releaseDistance = released && lastMove
        ? Math.hypot(touch.screenX - lastMove.screenX, touch.screenY - lastMove.screenY) : undefined;
      lastMove = touch;
      const over = document.elementFromPoint(touch.clientX, touch.clientY)
        ?.closest<HTMLElement>("[data-recording-action]")?.dataset.recordingAction;
      const next = voiceTarget(choice, finger!.screenY - touch.screenY,
        touch.screenX - finger!.screenX, touch.clientX - window.innerWidth / 2, over, releaseDistance);
      if (next !== choice) {
        choice = next;
        setTarget(choice);
        void api.recordHaptic();
      }
    };
    const move = (e: TouchEvent) => {
      if (!holding || holding !== current.current?.take) return;
      e.stopPropagation();
      if (e.cancelable) e.preventDefault();
      if (e.touches.length !== 1 || e.touches[0].identifier !== finger?.identifier) touchCancel();
      else slide(e.touches[0]);
    };
    const up = (e: TouchEvent) => {
      if (!holding) return reset();
      e.stopPropagation();
      if (e.cancelable) e.preventDefault();
      el.setSelectionRange(el.selectionEnd, el.selectionEnd);
      el.blur();
      if (holding === current.current?.take) {
        const touch = e.changedTouches[0];
        if (e.touches.length || !touch || touch.identifier !== finger?.identifier) return touchCancel();
        slide(touch, true);
        if (choice === "cancel") cancel(holding);
        else holding.finish(true, choice === "alternate");
      }
      reset();
    };
    const multiTouch = (e: TouchEvent) => {
      if (!holding || e.touches.length < 2) return;
      if (e.cancelable) e.preventDefault();
      cancel(holding);
    };
    const hide = () => { if (document.hidden) interrupt(); };
    const context = (e: Event) => { if (holding) e.preventDefault(); };
    el.addEventListener("touchstart", down);
    el.addEventListener("focus", focus);
    el.addEventListener("touchmove", move, { passive: false });
    el.addEventListener("touchend", up, { passive: false });
    el.addEventListener("touchcancel", touchCancel);
    window.addEventListener("contextmenu", context);
    window.addEventListener("blur", interrupt);
    document.addEventListener("visibilitychange", hide);
    return () => {
      interrupt();
      el.removeEventListener("touchstart", down);
      el.removeEventListener("focus", focus);
      el.removeEventListener("touchmove", move);
      el.removeEventListener("touchend", up);
      el.removeEventListener("touchcancel", touchCancel);
      window.removeEventListener("contextmenu", context);
      window.removeEventListener("blur", interrupt);
      document.removeEventListener("visibilitychange", hide);
    };
  }, [input, enabled, sending, sessionKey, recordEpoch]);

  useLayoutEffect(() => () => {
    // 切换记录或卸载时，即使有其他弹层遮挡也要结束等待，避免向另一会话投递。
    const job = current.current;
    if (job?.prompt) cancel(job.take);
    if (job?.stage === "committed") show(null);
  }, [sessionKey, recordEpoch]);

  const owner = cancelled ?? recording;
  const here = owner?.sessionKey === sessionKey && owner.recordEpoch === recordEpoch;
  const transcribing = recording?.stage === "transcribing";
  const active = !!recording && !transcribing && recording.stage !== "committed";
  useBackClose(here && enabled && !cancelled && (active || transcribing), () => {
    if (recording) cancel(recording.take);
  });
  const bar = !here || !enabled ? null : cancelled || recording?.take.cancelled ? (
    <div role="status" className="mb-2 text-center text-sm text-gray-300">已取消录音</div>
  ) : recording?.prompt ? (
    <RecordingPrompt {...recording.prompt} cancel={() => cancel(recording.take)} />
  ) : recording && active ? (
    <RecordingOverlay stage={recording.stage} target={target} local={recording.local} hold={recording.hold}
      cancel={() => cancel(recording.take)} submit={(alternate) => recording.take.finish(true, alternate)} />
  ) : notice && recording ? (
    <div className="mb-1 flex items-center justify-center gap-3 text-xs text-indigo-300">
      <span role="status">{notice}</span>
      {transcribing && <button type="button" data-cancel-recording className="min-h-11 px-3 text-sm text-red-400"
        onClick={() => cancel(recording.take)}>取消</button>}
    </div>
  ) : null;
  return { bar, start: () => void start(false), active, processing: !!recording };
}
