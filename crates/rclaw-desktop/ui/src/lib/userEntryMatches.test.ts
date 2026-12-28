import test from "node:test";
import assert from "node:assert/strict";
import { userEntryMatches } from "./userEntryMatches.ts";

test("内联录音及照片与回放标记对位，不重复插入用户消息和回复", () => {
  assert.ok(userEntryMatches("提问\n[附件] record-123.m4a", "提问\n[录音]"));
  assert.ok(userEntryMatches("[附件] photo-edited-123-2.jpg", "[图片]"));
  assert.ok(userEntryMatches("分析一下\n[附件] data.csv\n[附件] photo-edited-123.jpg", "分析一下\n[图片]\n[附件] data.csv"));
  assert.ok(!userEntryMatches("提问\n[附件] record-123.m4a", "提问\n[图片]"));
  assert.ok(!userEntryMatches("提问\n[附件] other.jpg", "提问\n[图片]"));
  assert.ok(userEntryMatches("普通\n[附件] data.csv", "普通"));
});

test("视频预填正文和照片合发时不把视频路径当成结构化附件", () => {
  const text = "[附件] uploads/capture-video-123.mp4（已放入 agent 工作区）";
  assert.ok(userEntryMatches(text + "\n[附件] photo-edited-123.jpg", text + "\n[图片]"));
});
