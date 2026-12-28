import test from "node:test";
import assert from "node:assert/strict";

import { readRecordingSettings, saveRecordingSettings } from "./recordingSettings.ts";

const defaults = { mode: "local", keepOriginal: false };

function mockStorage(getItem: (key: string) => string | null, setItem?: (key: string, value: string) => void) {
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true, value: { getItem, setItem },
  });
}

const original = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
test.afterEach(() => {
  if (original) Object.defineProperty(globalThis, "localStorage", original);
  else Reflect.deleteProperty(globalThis, "localStorage");
});

test("录音默认只在本机识别且不保留文件，处理方式与保留选项独立保存", () => {
  const data = new Map<string, string>();
  mockStorage((key) => data.get(key) ?? null, (key, value) => data.set(key, value));
  assert.deepEqual(readRecordingSettings(), defaults);
  for (const mode of ["llm", "local"] as const) {
    for (const keepOriginal of [true, false]) {
      saveRecordingSettings({ mode, keepOriginal });
      assert.deepEqual(readRecordingSettings(), { mode, keepOriginal });
    }
  }
});

test("存储异常、损坏或未知值不能意外开启发送或保留录音", () => {
  for (const raw of ["{", "null", '{"mode":"other","keepOriginal":"true"}']) {
    mockStorage(() => raw);
    assert.deepEqual(readRecordingSettings(), defaults);
  }
  mockStorage(() => { throw new Error("存储不可用"); });
  assert.deepEqual(readRecordingSettings(), defaults);
});
