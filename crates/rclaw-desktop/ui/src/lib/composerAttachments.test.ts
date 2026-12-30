import test from "node:test";
import assert from "node:assert/strict";
import { userMediaText, withExcerpts } from "./chatReferences.ts";
import {
  prepareAttachments, previewKind, verifyAttachments, workspaceAttachment, type DraftAttachment,
} from "./composerAttachments.ts";

const identity = {
  rel_path: "uploads/20261230-110000-a123_年报.xlsx",
  size: 2048,
  mime: "application/octet-stream",
  sha256: "a".repeat(64),
};
const report: DraftAttachment = { name: "年报.xlsx", rel: identity.rel_path, identity };
const photo = workspaceAttachment("uploads/1798600000000-会议 记录.JPG");
const video = workspaceAttachment("uploads/capture-video-123.mp4");

test("显示原文件名，按媒体类型和扩展名选择预览", () => {
  assert.equal(photo.name, "会议 记录.JPG");
  assert.equal(previewKind(photo), "image");
  assert.equal(previewKind(video), "video");
  assert.equal(previewKind({ ...report, rel: "uploads/clip.WEBM" }), "video");
  assert.equal(previewKind({ ...report, identity: { ...identity, mime: "image/png" } }), "image");
  assert.equal(previewKind(report), "file");
  assert.equal(previewKind(workspaceAttachment("uploads/data.png.zip")), "file");
  assert.equal(previewKind(workspaceAttachment("uploads/无扩展名")), "file");
});

test("混合分享和普通上传，正文与附件身份分别提交，移除后不残留路径", () => {
  const files = [photo, report, video];
  const result = prepareAttachments("请对照表格", files);
  assert.equal(result.text, [
    "请对照表格",
    "",
    "[附件] uploads/1798600000000-会议 记录.JPG（已放入 agent 工作区）",
    "[附件] uploads/capture-video-123.mp4（已放入 agent 工作区）",
  ].join("\n"));
  assert.deepEqual(result.structured, [identity]);
  assert.deepEqual(prepareAttachments("请对照表格", files.filter((f) => !f.workspace)), {
    text: "请对照表格", structured: [identity],
  });
});

test("排队或历史回填后追加文件，不把跨会话引文中的路径登记为本次附件", () => {
  const source = { source: "A", title: "A", kind: "助手回复", text: "uploads/private.jpg" };
  for (const body of ["", "分析"]) {
    const history = withExcerpts(body, [source]);
    const edited = prepareAttachments(history, [photo]).text;
    assert.equal(edited, withExcerpts(prepareAttachments(body, [photo]).text, [source]));
    assert.ok(!userMediaText(edited).includes("private.jpg"));
    assert.ok(userMediaText(edited).includes(photo.rel));
  }
});

test("工作区卡片不能遮住正文开头的本地命令", () => {
  for (const command of ["/help", "/goal pause", "/search local"]) {
    assert.ok(prepareAttachments(command, [photo]).text.startsWith(command + "\n"));
  }
});

test("已选文件被替换或删除时阻止提交，原生分享不经过普通附件的大小限制", async () => {
  await verifyAttachments([photo, video], async () => assert.fail("不应检查工作区路径引用"));
  await verifyAttachments([photo, report], async (paths) => {
    assert.deepEqual(paths, [report.rel]);
    return [identity];
  });
  for (const current of [[], [{ ...identity, size: 1 }], [{ ...identity, sha256: "b".repeat(64) }]]) {
    await assert.rejects(verifyAttachments([report], async () => current), /年报.xlsx.*重新选择/);
  }
  await assert.rejects(verifyAttachments([report], async () => { throw new Error("附件不存在"); }), /附件不存在/);
});

test("纯附件可发，用户手写的路径和指令保持原文", () => {
  assert.deepEqual(prepareAttachments("", [video]), {
    text: "[附件] uploads/capture-video-123.mp4（已放入 agent 工作区）", structured: [],
  });
  assert.deepEqual(prepareAttachments("", [report]), { text: "", structured: [identity] });
  const text = "[附件] uploads/文字.png（已放入 agent 工作区）\n/cancel";
  assert.deepEqual(prepareAttachments(text, []), { text, structured: [] });
});
