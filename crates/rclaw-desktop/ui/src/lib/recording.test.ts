import test from "node:test";
import assert from "node:assert/strict";

import { processRecording } from "./recording.ts";

const rel = "uploads/record-test.m4a";

function recording() {
  const calls: string[] = [];
  const bridge = {
    async whisperModelStatus() {
      calls.push("status");
      return { installed: true, size: 1, downloading: false, received: 0, total: 0 };
    },
    async whisperModelDownload() { assert.fail("不应下载模型"); },
    async whisperTranscribe(path: string) {
      calls.push(`transcribe:${path}`);
      return "  测试语音\n";
    },
    async discardCapture(path: string) { calls.push(`delete:${path}`); },
  };
  const run = (mode: "local" | "llm", keepOriginal: boolean, send = async () => {}) =>
    processRecording(
      rel, { mode, keepOriginal }, bridge,
      async (path) => { calls.push(`send:${path}`); await send(); },
      (text) => calls.push(`draft:${text}`),
      () => {},
      (error) => calls.push(`error:${error}`),
    );
  return { calls, bridge, run };
}

test("本地识别只回填文字，按设置处理原件", async () => {
  for (const keep of [false, true]) {
    const { run, calls } = recording();
    await run("local", keep);
    assert.deepEqual(calls, [
      "status", `transcribe:${rel}`, "draft:测试语音", ...(keep ? [] : [`delete:${rel}`]),
    ]);
  }
});

test("直发不调用本地识别，必须等发送结束才可删除原件", async () => {
  for (const keep of [false, true]) {
    const { run, calls } = recording();
    const { promise, resolve } = Promise.withResolvers<void>();
    const pending = run("llm", keep, () => promise);
    await Promise.resolve();
    assert.deepEqual(calls, [`send:${rel}`]);
    resolve();
    await pending;
    assert.deepEqual(calls, keep ? [`send:${rel}`] : [`send:${rel}`, `delete:${rel}`]);
  }
});

test("空白识别结果不改草稿、不发送，仍清理录音", async () => {
  const { run, calls, bridge } = recording();
  bridge.whisperTranscribe = async () => " \n ";
  await assert.rejects(run("local", false), /没有识别到语音/);
  assert.deepEqual(calls, ["status", `delete:${rel}`]);
});

test("识别或发送失败时不切换处理方式，仍遵守保留选项", async () => {
  const fail = async () => { throw new Error("处理失败"); };
  for (const mode of ["local", "llm"] as const) {
    for (const keep of [false, true]) {
      const { run, calls, bridge } = recording();
      bridge.whisperTranscribe = fail;
      await assert.rejects(run(mode, keep, fail), /处理失败/);
      assert.deepEqual(calls, [
        mode === "local" ? "status" : `send:${rel}`, ...(keep ? [] : [`delete:${rel}`]),
      ]);
    }
  }
});

test("删除失败会提示用户，已识别的文字仍可编辑", async () => {
  const { run, calls, bridge } = recording();
  bridge.discardCapture = async () => { throw new Error("无权限"); };
  await run("local", false);
  assert.equal(calls[2], "draft:测试语音");
  assert.match(calls[3], /删除原录音失败.*无权限/);
});
