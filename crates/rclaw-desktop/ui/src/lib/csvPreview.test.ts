import assert from "node:assert/strict";
import test from "node:test";
import { csvPreview } from "./csvPreview.ts";

test("CSV 保留引号内逗号、换行、双引号、空值和编号", () => {
  const p = csvPreview('\uFEFF"编号",说明,\r\n001,"甲,\n""乙""",=1+1\r\n', 2);
  assert.deepEqual(p.rows, [["编号", "说明", ""], ["001", '甲,\n"乙"', "=1+1"]]);
  assert.equal(p.truncated, false);
  assert.deepEqual(csvPreview("a,,", 2).rows, [["a", "", ""]]);
  assert.deepEqual(csvPreview("", 2).rows, []);
});

test("CSV 行数和单行超宽都受预览限制", () => {
  assert.equal(csvPreview("1\n2\n3", 2).truncated, true);
  assert.equal(csvPreview(",".repeat(50000), 2).truncated, true);
});

test("CSV 超长字段和引号内大量换行只截断预览", () => {
  assert.equal(csvPreview("a\u2028".repeat(5000), 1000).truncated, true);
  for (const field of ["字".repeat(600000), "a\n".repeat(5000)]) {
    const preview = csvPreview('"' + field + '",tail', 1000);
    assert.equal(preview.truncated, true);
    assert.equal(preview.rows[0].length, 1);
    assert.ok(preview.rows[0][0].length < field.length);
  }
});
