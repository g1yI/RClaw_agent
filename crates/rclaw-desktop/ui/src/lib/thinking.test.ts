import test from "node:test";
import assert from "node:assert/strict";

import { normalizeThinkingText, thinkingPreview } from "./thinking.ts";

test("直播快照、历史思考正文一致，只有预览合并空白", () => {
  const body = "检查变更\n\n  运行测试\t→ 通过";
  const live = normalizeThinkingText("💭 思考中...\n" + body + "\n");
  assert.equal(live, normalizeThinkingText(body));
  assert.equal(live, body);
  assert.deepEqual(thinkingPreview(live).map(line => line.text), ["检查变更", "运行测试 → 通过"]);
  assert.equal(normalizeThinkingText("💭 思考中...\n  "), "");
  assert.equal(normalizeThinkingText("保留 💭 思考中..."), "保留 💭 思考中...");
});

test("只在出现下一条非空行时切换，兼容 CRLF、CR 和空白行", () => {
  const first = "第一行  \r\n \t\r\n ";
  assert.deepEqual(thinkingPreview(first), [{ start: 0, text: "第一行" }]);
  assert.deepEqual(thinkingPreview(first + "第二行\rset   up\t  tests"), [
    { start: 0, text: "第一行" },
    { start: first.length - 1, text: "第二行" },
    { start: first.length + 4, text: "set up tests" },
  ]);
  assert.deepEqual(thinkingPreview(" \r\n "), []);
});

test("只预览最近四行，文本重复或旧行移出时仍能区分每一行", () => {
  const body = "甲\n乙\n丙\n丁";
  const before = thinkingPreview(body);
  const after = thinkingPreview(body + "\n丁");
  assert.deepEqual(after, [...before.slice(1), { start: body.length + 1, text: "丁" }]);
});

test("超长单行只裁剪左端，不制造换行或切开表情，追加时行标识不变", () => {
  const old = "旧".repeat(127);
  const next = "💡" + "新".repeat(255);
  assert.deepEqual(thinkingPreview(old + next), [{ start: 0, text: "…" + next }]);
  const long = "前一行\n" + "x".repeat(100_000);
  for (const suffix of ["", "继续", "增加".repeat(100)]) {
    const lines = thinkingPreview(long + suffix);
    assert.equal(lines.length, 2);
    assert.equal(lines[1].start, 4);
    assert.ok(lines[1].text.length < 400);
    assert.ok(lines[1].text.endsWith(suffix));
  }
});
