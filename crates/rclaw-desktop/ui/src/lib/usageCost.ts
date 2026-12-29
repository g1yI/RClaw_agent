import type { TurnUsage } from "./api";

// 2026-12-29 中国内地在线推理目录价（元 / 百万 Token）。不含套餐、限时折扣、
// 额外的缓存写入或搜索等费用。GLM 使用腾讯云公开的同名模型按量价作参考。
type Price = [input: number, cached: number, output: number, peakMultiplier?: number];
const prices = new Map<string, Price>([
  // https://cloud.tencent.com/document/product/1823/130055
  ["glm-5.3-flash", [0.8, 0.23, 2.8]],
  ["glm-5.4", [8, 2, 28]],
  ["hy4", [6, 0.3, 18]],
  ["hy4-flash", [0.5, 0.02, 2]],
  ["hy3", [1, 0.25, 4]],
  // https://platform.kimi.com/docs/pricing/chat
  // https://platform.kimi.com/docs/guide/kimi-k3-2-flash-quickstart
  ["kimi-k3.2-flash", [2, 0.04, 8]],
  ["k3.2-flash", [2, 0.04, 8]],
  ["kimi-k3.1-pro", [13, 1.3, 68]],
  ["kimi-k3", [20, 2, 100]],
  // https://help.aliyun.com/zh/model-studio/model-pricing
  // https://help.aliyun.com/zh/model-studio/model-routing
  ["qwen4-max", [10, 0.5, 30]],
  ["qwen3.8-flash", [0.8, 0.1, 2.7]],
  ["qwen3.8-omni-flash", [0.8, 0.1, 2.7]],
  // https://api-docs.deepseek.com/zh-cn/quick_start/pricing/
  // 服务端按每次请求的接收时段计价，汇总后只显示闲时至高峰的范围。
  ["deepseek-flash", [1, 0.02, 4, 2]],
  ["deepseek-v4-flash", [1, 0.02, 4, 2]],
  ["deepseek-v4-flash-vision-exp", [1, 0.02, 4, 2]],
  ["deepseek-v4-pro", [4.5, 0.15, 13.5, 2]],
]);

const yuan = new Intl.NumberFormat("zh-CN", {
  style: "currency",
  currency: "CNY",
  maximumFractionDigits: 8,
});

export function estimateCost(model: string, usage: TurnUsage): string | null {
  const price = prices.get(model.trim().toLowerCase());
  if (!price) return null;
  const [input, cached, output, peak] = price;
  // 命中已计入输入，推理与工具调用已计入输出。未上报缓存的请求按普通输入计算。
  const hits = Math.min(usage.cached_tokens, usage.prompt_tokens);
  const amount = ((usage.prompt_tokens - hits) * input + hits * cached
    + usage.completion_tokens * output) / 1_000_000;
  const low = yuan.format(amount);
  return peak && amount > 0 ? `${low}–${yuan.format(amount * peak)}` : low;
}
