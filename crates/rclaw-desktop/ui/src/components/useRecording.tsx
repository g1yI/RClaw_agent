import { useEffect, useRef, useState } from "react";
import { api } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { createLongPressGuard } from "../lib/longPress";
import { processRecording } from "../lib/recording";
import { readRecordingSettings } from "../lib/recordingSettings";

// 16 kHz 单声道 WAV 每秒 32 KB。给本地 20 MiB 和千问 Base64 1000 万字符上限留余量。
const limitSeconds = (local: boolean) => local ? 600 : 225;
const time = (s: number) => String(Math.floor(s / 60)).padStart(2, "0") + ":" + String(s % 60).padStart(2, "0");

export function useRecording({
  input, enabled, sessionKey, recordEpoch, busy, onText, send, onError,
}: {
  input: React.RefObject<HTMLTextAreaElement>;
  enabled: boolean;
  sessionKey: string;
  recordEpoch: number;
  busy: boolean;
  onText: (text: string) => void;
  send: (rel: string) => Promise<void>;
  onError: (message: string) => void;
}) {
  const [recording, setRecording] = useState<{ hold: boolean; local: boolean } | null>(null);
  const [seconds, setSeconds] = useState(0);
  const [notice, setNotice] = useState("");
  const owner = useRef<{ sessionKey: string; recordEpoch: number } | null>(null);
  const inFlight = useRef(false);
  const finish = useRef<((submit: boolean) => void) | null>(null);

  const start = async (hold: boolean) => {
    if (!enabled || inFlight.current) return;
    const settings = readRecordingSettings();
    if (settings.mode === "llm" && busy) {
      onError("请等当前任务结束后再直发录音");
      return;
    }
    inFlight.current = true;
    owner.current = { sessionKey, recordEpoch };
    // 在原生启动之前就接收松手/取消，防止启动回执晚到导致一直录音。
    // 原生停止回执到达前仍显示取消按钮。松手已完成的 Promise 无法再撤销，另记取消。
    let cancelled = false;
    const release = new Promise<void>((resolve) => {
      finish.current = (submit) => {
        if (!submit) cancelled = true;
        resolve();
      };
    });
    try {
      const status = await api.recordStart(settings.keepOriginal);
      if (status !== "ok") {
        onError(status === "permission_requested"
          ? "请允许麦克风权限，然后重新录音" : status.replace(/^error:/, ""));
        return;
      }
      setSeconds(0);
      const local = settings.mode === "local";
      setRecording({ hold, local });
      let timeout: number;
      const limit = new Promise<null>((resolve) => {
        timeout = window.setTimeout(() => resolve(null), limitSeconds(local) * 1000);
      });
      const submit = await Promise.race([release, limit]);
      window.clearTimeout(timeout!);
      if (cancelled) {
        await api.recordCancel();
        return;
      }
      const rel = await api.recordStop();
      if (!rel) throw new Error("录音失败或时长过短");
      // 到时先停止采集，直发仍须等用户松手或确认；这期间依然可以取消。
      if (submit === null) await release;
      if (cancelled) {
        await api.discardCapture(rel);
        return;
      }
      finish.current = null;
      setRecording(null);
      await processRecording(rel, settings, api, send, onText, setNotice, onError);
    } catch (e) {
      onError(String(e));
    } finally {
      finish.current = null;
      inFlight.current = false;
      setRecording(null);
      setNotice("");
    }
  };
  const startRef = useRef(start);
  startRef.current = start;

  useEffect(() => {
    if (!recording) return;
    const timer = window.setInterval(() => setSeconds((s) => Math.min(s + 1, limitSeconds(recording.local))), 1000);
    return () => window.clearInterval(timer);
  }, [recording]);

  useEffect(() => {
    const el = input.current;
    if (!el || !enabled) return;
    let holding = false;
    const guard = createLongPressGuard({
      getScrollTop: () => el.scrollTop,
      onFire: () => {
        holding = true;
        el.blur();
        void startRef.current(true);
      },
    });
    const down = (e: TouchEvent) => {
      if (e.touches.length !== 1) {
        cancel();
        return;
      }
      if (inFlight.current) return;
      // WebView 会在已有文本上开始原生选词并发出 touchcancel。保留本次触点的
      // 事件目标，暂时让后续选词命中外层；短按抬起即恢复，原生点击仍可定位光标。
      el.style.pointerEvents = "none";
      guard.start(e.touches[0].clientX, e.touches[0].clientY);
    };
    const up = (e: TouchEvent) => {
      el.style.pointerEvents = "";
      if (!holding) return;
      holding = false;
      if (e.cancelable) e.preventDefault();
      el.setSelectionRange(el.selectionEnd, el.selectionEnd);
      el.blur();
      finish.current?.(true);
    };
    const cancel = () => {
      el.style.pointerEvents = "";
      guard.cancel();
      holding = false;
      finish.current?.(false);
    };
    const hide = () => { if (document.hidden) cancel(); };
    const context = (e: Event) => { if (holding) e.preventDefault(); };
    el.addEventListener("touchstart", down);
    el.addEventListener("touchend", up, { passive: false });
    el.addEventListener("touchcancel", cancel);
    window.addEventListener("contextmenu", context);
    window.addEventListener("blur", cancel);
    document.addEventListener("visibilitychange", hide);
    return () => {
      cancel();
      el.removeEventListener("touchstart", down);
      el.removeEventListener("touchend", up);
      el.removeEventListener("touchcancel", cancel);
      window.removeEventListener("contextmenu", context);
      window.removeEventListener("blur", cancel);
      document.removeEventListener("visibilitychange", hide);
    };
  }, [input, enabled, sessionKey, recordEpoch]);

  useBackClose(!!recording, () => finish.current?.(false));
  const here = owner.current?.sessionKey === sessionKey && owner.current.recordEpoch === recordEpoch;
  const bar = !here ? null : recording ? (
    <div role="status" className="mb-2 flex items-center justify-center gap-3 rounded-xl bg-[#1a2030] px-2 py-2 text-xs">
      <span className="h-2 w-2 animate-pulse rounded-full bg-red-500" />
      <span className="tabular-nums text-red-400">
        {seconds >= limitSeconds(recording.local) ? "已停止" : "录音中"} {time(seconds)} / {time(limitSeconds(recording.local))}
      </span>
      {recording.hold ? (
        <span className="text-gray-300">{recording.local ? "松开转文字" : "松开发送给模型"}</span>
      ) : (
        <>
          <button className="rounded-full bg-indigo-600 px-3 py-2 text-white" onClick={() => finish.current?.(true)}>
            {recording.local ? "转文字" : "发送给模型"}
          </button>
          <button className="p-2 text-gray-300" onClick={() => finish.current?.(false)}>取消</button>
        </>
      )}
    </div>
  ) : notice ? <div role="status" className="mb-2 text-center text-xs text-indigo-300">{notice}</div> : null;
  return { bar, start: () => void start(false), active: !!recording, processing: inFlight.current };
}
