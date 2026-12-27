import test from "node:test";
import assert from "node:assert/strict";

import { normalizeThinkingText, thinkingPreview } from "./thinking.ts";

test("直播快照、历史思考正文一致，只有预览合并空白", () => {
  const body = "检查变更\n\n  运行测试\t→ 通过";
  const live = normalizeThinkingText("💭 思考中...\n" + body + "\n");
  assert.equal(live, normalizeThinkingText(body));
  assert.equal(live, body);
  assert.equal(thinkingPreview(live), "检查变更\n运行测试 → 通过");
  assert.equal(normalizeThinkingText("💭 思考中...\n  "), "");
  assert.equal(normalizeThinkingText("保留 💭 思考中..."), "保留 💭 思考中...");
});

test("预览保留整行分隔，跳过空行和缩进", () => {
  assert.equal(thinkingPreview("第一行  \r\n \t\r\n 第二行\r第三行"), "第一行\n第二行\n第三行");
  assert.equal(thinkingPreview("set   up\t  tests"), "set up tests");
});

test("预览按原有段落裁剪，移除旧段时保留末行起点", () => {
  const body = "旧".repeat(485) + "\n" + "新".repeat(153);
  assert.equal(thinkingPreview(body), body);
  assert.equal(thinkingPreview(body + "字"), "新".repeat(153) + "字");
});

test("连续长文在固定位置换行，不切开表情，预览长度有上限", () => {
  const old = "旧".repeat(511);
  const next = "💡" + "新".repeat(126);
  assert.equal(thinkingPreview(old + next), old + "\n" + next);
  assert.equal(thinkingPreview(old + next + "字"), next + "字");
  const long = thinkingPreview("x".repeat(100_000) + "\n最后一步");
  assert.ok(long.length < 400);
  assert.ok(long.endsWith("\n最后一步"));
});
