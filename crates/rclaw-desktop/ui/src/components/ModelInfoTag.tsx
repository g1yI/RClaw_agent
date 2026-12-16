import React from "react";
import { effortLabel, type ModelInfo } from "../lib/api";
import { GlobeIcon } from "./NavIcons";

/** assistant 消息正文下方的模型信息标签：直接显示模型名与思考档位（不带「模型」
 *  「思考」等前缀字样），与时间标签同行、排在时间之后（时间及前面的操作图标
 *  位置因此固定，不随模型名长短或思考/搜索开关漂移）。本轮开启了联网搜索时在
 *  末尾加一个地球图标，未开启时不显示任何联网标记。没有元数据的条目（旧行 /
 *  侧表缺失）不渲染。 */
export default function ModelInfoTag({ info }: { info?: ModelInfo }) {
  if (!info?.model) return null;
  const parts = [info.model];
  if (info.effort) parts.push(effortLabel(info.effort));
  return (
    <span className="mt-1 flex items-center gap-0.5 px-1 text-[10px] leading-none text-gray-500">
      <span>{parts.join(" · ")}</span>
      {info.web_search && (
        <span role="img" aria-label="已开启联网搜索" className="inline-flex items-center">
          <GlobeIcon size={11} />
        </span>
      )}
    </span>
  );
}
