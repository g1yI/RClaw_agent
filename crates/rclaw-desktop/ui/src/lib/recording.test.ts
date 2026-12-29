import test from "node:test";
import assert from "node:assert/strict";

import { processRecording, RecordingTake, voiceLimit, voiceTarget } from "./recording.ts";

const rel = "uploads/record-test.m4a";

function recording() {
  const calls: string[] = [];
  const take = new RecordingTake();
  const bridge = {
    async recordStart() { calls.push("start"); return "ok"; },
    async recordStop() { calls.push("stop"); return rel; },
    async recordCancel() { calls.push("cancel"); },
    async whisperModelStatus() {
      calls.push("status");
      return { installed: true, size: 1, downloading: false, received: 0, total: 0 };
    },
    async whisperModelDownload() { calls.push("download"); assert.fail("不应下载模型"); },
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
      take,
    );
  const capture = (limitMs = 5000) =>
    take.capture(bridge, true, limitMs, (stage) => calls.push(stage));
  return { calls, bridge, run, take, capture };
}

test("录音手势按左右位置选操作，直上取消，边界有回滞、回到底部恢复", () => {
  assert.equal(voiceTarget("primary", 0, 0, -60, "cancel"), "primary");
  assert.equal(voiceTarget("primary", 3, 4, 80, "alternate"), "primary");
  assert.equal(voiceTarget("primary", 30, -55, -60, "cancel"), "cancel");
  assert.equal(voiceTarget("primary", 30, 55, 60, "alternate"), "alternate");
  assert.equal(voiceTarget("cancel", 12, 0, -70, "cancel"), "cancel");
  assert.equal(voiceTarget("alternate", 8, 4, 50, "alternate"), "alternate");
  assert.equal(voiceTarget("primary", 48, 12, -15), "primary");
  assert.equal(voiceTarget("primary", 56, 0, 0), "cancel");
  assert.equal(voiceTarget("cancel", 48, 5, 5), "cancel");
  assert.equal(voiceTarget("cancel", 90, 60, 60), "alternate");
  assert.equal(voiceTarget("alternate", 48, 0, -4), "alternate");
  assert.equal(voiceTarget("alternate", 30, 0, 0), "primary");
  assert.equal(voiceLimit(false), 225);
  assert.equal(voiceLimit(true), 600);
});

test("浮层随键盘收起而移动，原地松手不把取消或转写改成直发", () => {
  for (const choice of ["cancel", "alternate"] as const) {
    const dx = choice === "cancel" ? -55 : 55;
    assert.equal(voiceTarget("primary", 30, dx, dx, choice), choice);
    assert.equal(voiceTarget(choice, 30, dx, dx, undefined, 0), choice);
    assert.equal(voiceTarget(choice, 29, dx, dx, "primary", 1), choice);
    assert.equal(voiceTarget(choice, 10, dx, dx, "primary", 20), "primary");
  }
});

test("松手锁定本次操作，重复回执不能把转文字改成直发", async () => {
  const { take, capture } = recording();
  const pending = capture();
  await Promise.resolve();
  take.finish(true, true);
  take.finish(true);
  assert.equal(await pending, rel);
  assert.equal(take.alternate, true);
});

test("改选转文字后只写草稿，取消原音确认则直接丢弃", async () => {
  for (const cancel of [false, true]) {
    const { take, bridge, calls } = recording();
    await processRecording(rel, { mode: "llm", keepOriginal: cancel }, bridge,
      async () => {
        if (cancel) { take.finish(false); return; }
        return "transcribe";
      },
      (text) => calls.push("draft:" + text), () => {}, (error) => assert.fail(error), take);
    assert.deepEqual(calls, cancel ? ["delete:" + rel] :
      ["status", "transcribe:" + rel, "draft:测试语音", "delete:" + rel]);
  }
});

test("首次权限请求不自动重录，启动期间取消或提前松手均不提交", async () => {
  const permission = recording();
  permission.bridge.recordStart = async () => "permission_requested";
  await assert.rejects(permission.capture(), /允许麦克风权限/);
  assert.deepEqual(permission.calls, []);
  for (const submit of [false, true]) {
    const { calls, take, capture } = recording();
    const pending = capture();
    take.finish(submit);
    if (submit) await assert.rejects(pending, /录音开始/);
    else assert.equal(await pending, null);
    assert.deepEqual(calls, ["start", "cancel"]);
  }
});

test("录音中取消后再收到松手，仍然只取消一次", async () => {
  const { calls, take, capture } = recording();
  const pending = capture();
  await Promise.resolve();
  take.finish(false);
  take.finish(true);
  assert.equal(await pending, null);
  assert.deepEqual(calls, ["start", "recording", "cancel"]);
});

test("正常松手只停止一次，交给后续转写或发送", async () => {
  const { calls, take, capture } = recording();
  const pending = capture();
  await Promise.resolve();
  take.finish(true);
  take.finish(true);
  assert.equal(await pending, rel);
  assert.deepEqual(calls, ["start", "recording", "stopped", "stop"]);
});

test("松手后停止回执若晚于取消，即使保留原件也只清理本次文件", async () => {
  const { bridge, calls, take, capture } = recording();
  const stopping = Promise.withResolvers<void>();
  const stopped = Promise.withResolvers<string>();
  bridge.recordStop = () => { stopping.resolve(); return stopped.promise; };
  const pending = capture();
  await Promise.resolve();
  take.finish(true);
  await stopping.promise;
  take.finish(false);
  stopped.resolve(rel);
  assert.equal(await pending, null);
  assert.deepEqual(calls, ["start", "recording", "stopped", `delete:${rel}`]);
});

test("达到时长上限先停止，等用户松手确认或取消", async () => {
  for (const submit of [false, true]) {
    const { bridge, calls, take, capture } = recording();
    const stopped = Promise.withResolvers<void>();
    bridge.recordStop = async () => { stopped.resolve(); return rel; };
    const pending = capture(0);
    await stopped.promise;
    await Promise.resolve();
    take.finish(submit);
    assert.equal(await pending, submit ? rel : null);
    assert.deepEqual(calls, ["start", "recording", "stopped", ...(submit ? [] : [`delete:${rel}`])]);
  }
});

test("等待模型时取消不继续下载或识别", async () => {
  const { take, run, bridge, calls } = recording();
  bridge.whisperModelStatus = async () => ({ installed: false, size: 0, downloading: false, received: 0, total: 0 });
  const pending = run("local", true);
  take.finish(false);
  await pending;
  assert.deepEqual(calls, [`delete:${rel}`]);
});

test("转写期间取消立即删除原件且只删一次，不接受迟到的文字或错误", async () => {
  for (const fail of [true, false]) {
    const { bridge, take, calls, run } = recording();
    const transcript = Promise.withResolvers<string>();
    bridge.whisperTranscribe = () => transcript.promise;
    const pending = run("local", true);
    await Promise.resolve();
    take.finish(false);
    assert.deepEqual(calls, ["status", `delete:${rel}`]);
    if (fail) transcript.reject(new Error("迟到的错误"));
    else transcript.resolve("迟到的转写");
    await pending;
    assert.deepEqual(calls, ["status", `delete:${rel}`]);
  }
});

test("重录后等待旧推理退出，跳过排队中已取消的录音，旧推理失败也能继续", async () => {
  const old = recording(), skipped = recording(), next = recording();
  const transcript = Promise.withResolvers<string>();
  old.bridge.whisperTranscribe = () => transcript.promise;
  const pending = old.run("local", true);
  await Promise.resolve();
  old.take.finish(false);
  const abandoned = skipped.run("local", true);
  await Promise.resolve();
  skipped.take.finish(false);
  const latest = next.run("local", false);
  await Promise.resolve();
  assert.deepEqual(old.calls, ["status", `delete:${rel}`]);
  assert.deepEqual(skipped.calls, ["status", `delete:${rel}`]);
  assert.deepEqual(next.calls, ["status"]);
  transcript.reject(new Error("前一段已经取消"));
  await Promise.all([pending, abandoned, latest]);
  assert.deepEqual(skipped.calls, ["status", `delete:${rel}`]);
  assert.deepEqual(next.calls, ["status", `transcribe:${rel}`, "draft:测试语音", `delete:${rel}`]);
});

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
