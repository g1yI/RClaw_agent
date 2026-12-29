import test from "node:test";
import assert from "node:assert/strict";
import type { TurnUsage } from "./api";
import { estimateCost } from "./usageCost.ts";

const usage: TurnUsage = {
  web: false, calls: 2, estimated_calls: 0,
  prompt_tokens: 100_000, cached_tokens: 50_000, cache_reported_calls: 1,
  completion_tokens: 10_000, total_tokens: 110_000,
  reasoning_tokens: 6_000, reasoning_estimated_calls: 0,
  history_tokens: 30_000, system_tokens: 20_000, tool_tokens: 4_000, tool_output_tokens: 500,
};

test("按未命中输入、已上报命中、输出分开计价，思考与工具子项不重复计费", () => {
  assert.equal(estimateCost(" Kimi-K3.2-Flash ", usage), "¥0.182");
  assert.equal(estimateCost("kimi-k3.1-pro", usage), "¥1.395");
  assert.equal(estimateCost("kimi-k3", usage), "¥2.10");
  assert.equal(estimateCost("glm-5.3-flash", usage), "¥0.0795");
  assert.equal(estimateCost("glm-5.4", usage), "¥0.78");
  assert.equal(estimateCost("qwen4-max", usage), "¥0.825");
  assert.equal(estimateCost("qwen3.8-flash", usage), "¥0.072");
  assert.equal(estimateCost("qwen3.8-omni-flash", usage), "¥0.072");
  assert.equal(estimateCost("hy4", usage), "¥0.495");
  assert.equal(estimateCost("hy4-flash", usage), "¥0.046");
  assert.equal(estimateCost("hy3", usage), "¥0.1025");
});

test("DeepSeek 使用峰谷时段区间，旧版 Flash 模型名沿用 Flash 计费", () => {
  assert.equal(estimateCost("deepseek-flash", usage), "¥0.091–¥0.182");
  assert.equal(estimateCost("deepseek-v4-flash", usage), "¥0.091–¥0.182");
  assert.equal(estimateCost("deepseek-v4-pro", usage), "¥0.3675–¥0.735");
});

test("未上报缓存按普通输入计，极小的非零费用可见，未知型号不猜测", () => {
  assert.equal(estimateCost("kimi-k3.2-flash", {
    ...usage, cached_tokens: 0, cache_reported_calls: 0,
  }), "¥0.28");
  assert.equal(estimateCost("hy4-flash", {
    ...usage, prompt_tokens: 1, cached_tokens: 1, completion_tokens: 0, total_tokens: 1,
  }), "¥0.00000002");
  assert.equal(estimateCost("kimi-k3.2-flash-custom", usage), null);
});
