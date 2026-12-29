import test from "node:test";
import assert from "node:assert/strict";
import { readExcerpts, toggleExcerpt, userMediaText, withExcerpts } from "./chatReferences.ts";

const first = { source: "12:7", title: "私有标题 B", kind: "助手回复", text: "从对话 B 选出的段落" };
const other = { source: "42:1", title: "私有标题 C", kind: "助手回复", text: "另一段" };
const member = { source: "50:4", title: "组名 · 会话 2", kind: "并行对话 · 会话 2", text: "不同的证据" };

test("按选择次序引用多个来源，不把标题和记录标识发给模型", () => {
  const question = "这些信息有依据吗？";
  assert.equal(withExcerpts(question, [first, other, member]), [
    "> 引用 1 · 助手回复\n> 从对话 B 选出的段落",
    "> 引用 2 · 助手回复\n> 另一段",
    "> 引用 3 · 并行对话 · 会话 2\n> 不同的证据",
    question,
  ].join("\n\n"));
  assert.equal(withExcerpts(question, []), question);
});

test("同一条回复可选多段，取消只影响指定来源的指定摘录，不修改发送快照", () => {
  const second = { ...first, text: "另一段" };
  const clicked = toggleExcerpt([first, other], second);
  assert.deepEqual(toggleExcerpt(clicked, other), [first, second]);
  assert.deepEqual(clicked, [first, other, second]);
  assert.equal(toggleExcerpt(clicked, { ...first, text: "  \n" }), clicked);
});

test("保留长文与空行，引用中的命令不成为当前会话命令", () => {
  const tail = "很长的文字".repeat(5000);
  assert.equal(withExcerpts("", [{ ...first, text: "/clear\r\n\r\n/cancel\r" + tail }]),
    "> 引用 1 · 助手回复\n> /clear\n> \n> /cancel\n> " + tail);
});

test("已发引文保留分段，文件名只在新正文里触发附件预览", () => {
  const text = "uploads/demo.jpg\n\n> 原文中的引用\n  缩进";
  const body = "核对证据\n\n[附件] uploads/new.jpg";
  const summary = { ...other, kind: "并行对话总结" };
  const content = withExcerpts(body, [{ ...first, text }, member, summary]);
  assert.deepEqual(readExcerpts(content), { body, quotes: [
    { label: "引用 1 · 助手回复", text },
    { label: "引用 2 · 并行对话 · 会话 2", text: member.text },
    { label: "引用 3 · 并行对话总结", text: other.text },
  ] });
  const only = withExcerpts("", [first]);
  assert.equal(readExcerpts(only)?.body, "");
  assert.equal(readExcerpts(only + "\n[附件] new.jpg")?.body, "[附件] new.jpg");
  for (const suffix of ["[图片]", "[录音]", "[图片]\n[附件] new.jpg"]) {
    const replay = withExcerpts("", [{ ...first, text }]) + "\n" + suffix;
    assert.equal(readExcerpts(replay)?.body, suffix);
  }
  assert.equal(readExcerpts(withExcerpts("", [{ ...first, text: text + "\n" }]).trim())?.quotes[0].text, text + "\n");
  assert.equal(readExcerpts(withExcerpts("", [first, member]) + "\n[附件] a\n[附件] b")?.body, "[附件] a\n[附件] b");
  assert.equal(readExcerpts("> 引用用户消息：\n> 原文"), undefined);
  assert.equal(readExcerpts("> 引用 1 · 助手回复\n格式不同"), undefined);
});

test("再次引用用户消息时只预览正文和附加的媒体，保留本次提问中的路径", () => {
  const quote = (s: string) => "> 引用用户消息：\n> " + s.replaceAll("\n", "\n> ") + "\n\n看 output/new.jpg";
  const source = { ...first, text: "uploads/private.jpg" };
  const message = withExcerpts("看 uploads/public.jpg", [source]);
  assert.equal(userMediaText(quote(withExcerpts("", [source])).split("\n\n")[0]), "");
  for (const content of [quote(message), quote(quote(message)), withExcerpts(quote(message), [source])]) {
    const body = userMediaText(content);
    assert.ok(!body.includes("private.jpg"));
    assert.ok(body.includes("public.jpg") && body.includes("new.jpg"));
  }
  const truncated = withExcerpts("", [source]) + "…（正文过长已截断）\n[引用媒体] uploads/photo.jpg";
  assert.equal(userMediaText(quote(truncated)), "[引用媒体] uploads/photo.jpg\n看 output/new.jpg");
  assert.ok(!userMediaText(quote(withExcerpts("", [source]) + "\n…（正文过长已截断）")).includes("private.jpg"));
  assert.equal(userMediaText("普通消息"), "普通消息");
});
