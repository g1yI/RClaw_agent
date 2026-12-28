export interface RecordingSettings {
  mode: "local" | "llm";
  keepOriginal: boolean;
}

// 发送录音需要在本机明确启用，不参与跨设备偏好同步。
const KEY = "rclaw_recording";

export function readRecordingSettings(): RecordingSettings {
  try {
    const saved = JSON.parse(localStorage.getItem(KEY) ?? "{}");
    return {
      mode: saved?.mode === "llm" ? "llm" : "local",
      keepOriginal: saved?.keepOriginal === true,
    };
  } catch {
    return { mode: "local", keepOriginal: false };
  }
}

export function saveRecordingSettings(settings: RecordingSettings) {
  localStorage.setItem(KEY, JSON.stringify(settings));
}
