import type { TurnUsage } from "../lib/api";
import { estimateCost } from "../lib/usageCost";

const count = (n: number) => n.toLocaleString("zh-CN");

export default function UsageDetails({
  usage: u, model,
}: { usage: TurnUsage; model: string }) {
  const cacheKnown = u.cache_reported_calls > 0;
  const cacheComplete = u.cache_reported_calls === u.calls;
  const cost = u.web ? null : estimateCost(model, u);
  const current = Math.max(0, u.prompt_tokens - u.history_tokens - u.system_tokens - u.tool_tokens);
  const text = Math.max(0, u.completion_tokens - u.reasoning_tokens - u.tool_output_tokens);
  const hitRate = cacheComplete && u.prompt_tokens > 0
    ? ` · ${(100 * u.cached_tokens / u.prompt_tokens).toFixed(1)}%` : "";
  const row = (label: string, value: string, primary = false) => (
    <div className={`flex justify-between gap-2 py-0.5 ${primary ? "font-medium text-gray-200" : "pl-3 text-gray-400"}`}>
      <dt>{label}</dt>
      <dd className="tabular-nums">{value}</dd>
    </div>
  );
  return (
    <div className="text-xs leading-5 text-gray-300">
      <div className="flex flex-wrap items-baseline justify-between gap-1 py-2">
        <strong className="text-base tabular-nums text-gray-100">
          {u.estimated_calls > 0 ? "约 " : ""}{count(u.total_tokens)} Token
        </strong>
        <span>{count(u.calls)} 次模型调用</span>
      </div>
      <dl className="border-y border-[#2a2f3a] py-2">
        {row("输入", count(u.prompt_tokens), true)}
        {row("历史消息", count(u.history_tokens))}
        {row("系统提示与动态上下文", count(u.system_tokens))}
        {row("工具定义、调用与结果", count(u.tool_tokens))}
        {row("当前输入", count(current))}
        {row("其中缓存命中", cacheKnown
          ? `${cacheComplete ? "" : "至少 "}${count(u.cached_tokens)}${hitRate}` : "未上报")}
        <div className="mt-2">{row("输出", count(u.completion_tokens), true)}</div>
        {row("思考", u.reasoning_estimated_calls && !u.reasoning_tokens
          ? "未上报" : (u.reasoning_estimated_calls ? "约 " : "") + count(u.reasoning_tokens))}
        {row("工具调用", count(u.tool_output_tokens))}
        {row("回复及其他", count(text))}
      </dl>
      <div className="my-2 flex flex-wrap justify-between gap-2 font-medium text-gray-200">
        <span>预估费用</span>
        <span>{u.web ? "网页模型" : cost ?? "暂无公开单价"}</span>
      </div>
      <p className="text-[11px] leading-relaxed text-gray-400">
        {u.estimated_calls > 0 && `其中 ${count(u.estimated_calls)} 次用量含估算。`}
        输入分类和工具输出为估算，缓存命中已计入输入。
        {cost && "按国内 API 目录价估算，套餐、额外缓存写入和搜索等以账单为准。"}
        {cost && model.startsWith("glm-") && "GLM 参考腾讯云同名模型价格。"}
        {cost?.includes("–") && "区间表示闲时到高峰价格。"}
        {cost && !cacheComplete && "未上报缓存的部分按普通输入估算。"}
      </p>
    </div>
  );
}
