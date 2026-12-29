import React, { useState } from "react";
import { createPortal } from "react-dom";
import { useBackClose } from "../lib/backNav";
import { useFocusTrap } from "../lib/focusTrap";
import UsageDetails from "./UsageDetails";
import { effortLabel, type ModelInfo } from "../lib/api";
import { GlobeIcon } from "./NavIcons";

/** assistant 消息正文下方的模型信息标签：直接显示模型名与思考档位（不带「模型」
 *  「思考」等前缀字样），与时间标签同行、排在时间之后（时间及前面的操作图标
 *  位置因此固定，不随模型名长短或思考/搜索开关漂移）。本轮开启了联网搜索时在
 *  末尾加一个地球图标，未开启时不显示任何联网标记。没有元数据的条目（旧行 /
 *  侧表缺失）不渲染。免费网页模型的 provider 是厂商 id（`*-web`，如
 *  `deepseek-web`），在模型名前显示一枚绿底小胶囊「free」徽章与付费模型区分
 *  （与模型选择器里免费分组的徽章在前同构；浅色主题覆盖见 index.css 的
 *  .model-info-tag 段）。 */
export default function ModelInfoTag({ info }: { info?: ModelInfo }) {
  if (!info?.model) return null;
  const isFreeWeb = info.usage?.web ?? info.provider.endsWith("-web");
  const parts = [info.model];
  if (info.effort) parts.push(effortLabel(info.effort));
  return (
    <>
      <span className="model-info-tag mt-1 flex min-w-0 items-center gap-1 px-1 text-[11px] leading-tight text-gray-400">
        {isFreeWeb && (
          <span className="rounded bg-emerald-500/10 px-1 py-px font-medium text-emerald-300">
            free
          </span>
        )}
        <span className="min-w-0 [overflow-wrap:anywhere]">{parts.join(" · ")}</span>
        {info.web_search && (
          <span role="img" aria-label="已开启联网搜索" className="inline-flex items-center">
            <GlobeIcon size={11} />
          </span>
        )}
      </span>
      {info.usage && <TokenTag model={info.model} usage={info.usage} />}
    </>
  );
}

function TokenTag({ model, usage }: { model: string; usage: NonNullable<ModelInfo["usage"]> }) {
  const [open, setOpen] = useState(false);
  return <>
    <button
      type="button"
      className="mt-1 rounded px-1 text-[11px] tabular-nums text-gray-400 hover:bg-slate-400/10 hover:text-indigo-300"
      aria-haspopup="dialog"
      title="查看本轮用量与预估费用"
      onClick={(event) => { event.stopPropagation(); setOpen(true); }}
    >
      {usage.estimated_calls > 0 && "≈"}{usage.total_tokens.toLocaleString("zh-CN")} Token
    </button>
    {open && <TokenDialog model={model} usage={usage} close={() => setOpen(false)} />}
  </>;
}

function TokenDialog({ model, usage, close }: {
  model: string; usage: NonNullable<ModelInfo["usage"]>; close: () => void;
}) {
  useBackClose(true, close);
  const ref = useFocusTrap<HTMLDivElement>();
  return createPortal(
    <div className="fixed inset-0 z-[45] flex items-center justify-center bg-black/45 p-4"
      onTouchStart={(e) => e.stopPropagation()}
      onWheel={(e) => e.stopPropagation()}
      onContextMenu={(e) => e.stopPropagation()}
      onClick={(e) => { e.stopPropagation(); if (e.target === e.currentTarget) close(); }}>
      <div role="dialog" aria-modal="true" aria-label="本轮用量" ref={ref}
        className="max-h-[85vh] w-full max-w-sm overflow-y-auto rounded-2xl border border-[#2a2f3a] bg-[#161a22] p-5 text-left shadow-2xl">
        <div className="flex items-center justify-between gap-2">
          <h2 className="text-sm font-semibold text-gray-100">本轮用量</h2>
          <button type="button" aria-label="关闭用量详情" onClick={close}
            className="h-8 w-8 rounded-lg text-gray-400 hover:bg-slate-400/10">✕</button>
        </div>
        <div className="break-words text-xs text-gray-400">{model}</div>
        <UsageDetails model={model} usage={usage} />
        {!usage.web && <p className="mt-1 text-[11px] leading-relaxed text-gray-400">
          本轮统计主模型成功返回的请求。压缩摘要、子代理和后台复盘计入账户用量。中断请求仍可能产生费用。
        </p>}
      </div>
    </div>,
    document.body,
  );
}
