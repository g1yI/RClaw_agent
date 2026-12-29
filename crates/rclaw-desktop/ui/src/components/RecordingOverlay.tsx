import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import { api } from "../lib/api";
import { useFocusTrap } from "../lib/focusTrap";
import { voiceLimit, type VoiceTarget } from "../lib/recording";

function time(s: number) {
  return String(Math.floor(s / 60)).padStart(2, "0") + ":" + String(s % 60).padStart(2, "0");
}

// 峰值从中心向两边展开。仅更新波形，避免每次采样重绘会话。
function Waveform({ recording }: { recording: boolean }) {
  const [peaks, setPeaks] = useState(() => Array<number>(21).fill(0));
  useEffect(() => {
    if (!recording) return;
    let done = false;
    let timer: number;
    const sample = async () => {
      const peak = await api.recordAmplitude();
      if (done) return;
      const level = Math.sqrt(Math.min(1, Math.max(0, peak - 100) / 24000));
      setPeaks((prev) => [level, ...prev.slice(0, -1)]);
      timer = window.setTimeout(sample, 75);
    };
    void sample();
    return () => { done = true; clearTimeout(timer); };
  }, [recording]);
  return <div aria-hidden="true" className="voice-wave">
    {Array.from({ length: 41 }, (_, i) => {
      const distance = Math.abs(i - 20);
      return <i key={i} style={{ height: 4 + peaks[distance] * (42 - distance * 1.7) }} />;
    })}
  </div>;
}

function VoiceIcon({ icon }: { icon: "cancel" | "local" | "llm" | "mic" }) {
  return <svg aria-hidden="true" width="22" height="22" viewBox="0 0 24 24" fill="none"
    stroke="currentColor" strokeWidth="1.9" strokeLinecap="round" strokeLinejoin="round">
    {icon === "cancel" ? <path d="m6 6 12 12M6 18 18 6" />
      : icon === "local" ? <path d="M4 8V5h16v3M12 5v14M8 19h8" />
      : icon === "llm" ? <path d="M3 10v4m4-8v12m5-15v18m5-14v10m4-7v4" />
      : <><rect x="9" y="2" width="6" height="13" rx="3" /><path d="M5 11a7 7 0 0 0 14 0M12 18v4" /></>}
  </svg>;
}

export function RecordingOverlay({ stage, local, hold, target, submit, cancel }: {
  stage: string; local: boolean; hold: boolean; target: VoiceTarget;
  submit: (alternate: boolean) => void; cancel: () => void;
}) {
  const root = useFocusTrap<HTMLDivElement>();
  const [seconds, setSeconds] = useState(0);
  const recording = stage === "recording";
  const starting = stage === "starting";
  const limit = voiceLimit(local);
  useEffect(() => {
    if (!recording) return;
    const start = performance.now();
    const timer = window.setInterval(() => setSeconds(Math.min(limit, Math.floor((performance.now() - start) / 1000))), 500);
    return () => clearInterval(timer);
  }, [recording, limit]);

  const primary = local ? "转文字" : "发语音";
  const alternate = local ? "发语音" : "转文字";
  const hint = target === "cancel" ? "松开取消" : starting ? "准备录音…"
    : !hold ? "选择下方操作" : target === "primary" ? "松开" + primary
    : local ? "松开后确认发送" : "松开转文字";
  const countdown = limit - seconds <= 15;
  return createPortal(
    <div ref={root} role="dialog" aria-label="语音输入" aria-modal="true" tabIndex={-1}
      className="voice-overlay" data-hold={hold} data-voice-target={target} data-recording-stage={stage}
      onTouchStart={(e) => e.stopPropagation()} onContextMenu={(e) => e.preventDefault()}>
      <div className="voice-stage">
        <div className="voice-time">
          {recording && <i />}
          {starting ? "准备中" : !recording ? "已停止" : countdown ? "还剩" : "录音中"}
          <span>{time(countdown && recording ? limit - seconds : seconds)}</span>
        </div>
        <div className="voice-bubble"><Waveform recording={recording} /></div>
        <div role="status" className="voice-hint">{hint}</div>
      </div>
      <div className="voice-dock">
        <div className="voice-wings">
          {(["cancel", "alternate"] as const).map((action) => {
            const left = action === "cancel";
            return <button type="button" key={action} data-recording-action={action}
              data-cancel-recording={left || undefined}
              aria-label={left ? "取消" : alternate}
              disabled={!left && (hold || starting)}
              onClick={left ? cancel : () => submit(true)}>
              <svg aria-hidden="true" viewBox="0 0 200 100" preserveAspectRatio="none">
                <path d="M0 32Q82 5 162 1C208 -2 215 64 166 69Q80 75 0 102Z" />
              </svg>
              <span>
                {hold ? !left && <small>滑到这里</small> : <VoiceIcon icon={left ? "cancel" : local ? "llm" : "local"} />}
                {left ? "取消" : alternate}
              </span>
            </button>;
          })}
        </div>
        <button type="button" data-recording-action="primary" disabled={hold || starting}
          aria-label={primary} onClick={() => submit(false)} className="voice-arc">
          <VoiceIcon icon="mic" />
          {!hold && <span>{primary}</span>}
        </button>
      </div>
    </div>, document.body);
}

export function RecordingPrompt({ title, message, local, cancel, resolve }: {
  title: string; message: string; local: boolean; cancel: () => void; resolve: () => void;
}) {
  const root = useFocusTrap<HTMLDivElement>();
  return createPortal(
    <div className="fixed bottom-0 left-0 right-0 top-0 z-50 flex items-center justify-center bg-black/60 p-5"
      onTouchStart={(e) => e.stopPropagation()}>
      <div ref={root} role="alertdialog" aria-modal="true" aria-labelledby="voice-title" aria-describedby="voice-message"
        className="max-h-full w-full max-w-sm overflow-y-auto rounded-2xl border border-[#2a2f3a] bg-[#141821] p-5 text-sm text-gray-200">
        <h2 id="voice-title" className="text-base font-semibold">{title}</h2>
        <p id="voice-message" className="mb-5 mt-2 break-words leading-relaxed text-gray-300">{message}</p>
        <div className="grid grid-cols-2 gap-3">
          <button type="button" className="min-h-11 rounded-xl bg-[#1a2030]" onClick={cancel}>取消</button>
          <button type="button" className="min-h-11 rounded-xl bg-indigo-600 text-white" onClick={resolve}>
            {local ? "转文字" : "确认发送"}
          </button>
        </div>
      </div>
    </div>, document.body);
}
