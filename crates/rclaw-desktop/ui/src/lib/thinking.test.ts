import test from "node:test";
import assert from "node:assert/strict";

import { normalizeThinkingText, thinkingPreview } from "./thinking.ts";

test("直播快照、历史思考正文一致，只有预览合并空白", () => {
  const body = "检查变更\n\n  运行测试\t→ 通过";
  const live = normalizeThinkingText("💭 思考中...\n" + body + "\n");
  assert.equal(live, normalizeThinkingText(body));
  assert.equal(live, body);
  assert.equal(thinkingPreview(live), "检查变更 运行测试 → 通过");
  assert.equal(normalizeThinkingText("💭 思考中...\n  "), "");
  assert.equal(normalizeThinkingText("保留 💭 思考中..."), "保留 💭 思考中...");
});

test("长预览按段追随末尾，不切开表情，追加时保留已有文字", () => {
  const body = "旧".repeat(127) + "💡" + "新".repeat(255);
  const preview = thinkingPreview(body);
  assert.equal(preview, "…💡" + "新".repeat(255));
  assert.equal(thinkingPreview(body + "完成"), preview + "完成");
  const long = thinkingPreview("x".repeat(100_000) + "\n最后一步");
  assert.ok(long.length < 400);
  assert.ok(long.endsWith(" 最后一步"));
});
