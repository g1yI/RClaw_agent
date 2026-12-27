import { memo, useLayoutEffect, useRef, useState } from "react";
import { normalizeThinkingText, thinkingPreview } from "../lib/thinking";
import { ChevronIcon, ThinkingIcon } from "./icons";

/** 首次收起时把溢出的预览从头滚到尾。流式追加只跟到新尾部，不重播；
 *  窗口变宽或旧字被移除时立即归位，避免向右倒滚和露白。 */
function ThinkingPreview({ body }: { body: string }) {
  const clipRef = useRef<HTMLSpanElement>(null);
  const textRef = useRef<HTMLSpanElement>(null);
  useLayoutEffect(() => {
    const clip = clipRef.current;
    const text = textRef.current;
    if (!clip || !text || typeof ResizeObserver === "undefined") return;
    let previous: number | undefined;
    const observer = new ResizeObserver(() => {
      const shift = Math.max(0, text.offsetWidth - clip.clientWidth);
      if (shift === previous) return;
      text.style.transitionDelay = previous === undefined && shift > 0 ? "600ms" : "0s";
      text.style.transitionDuration = previous === undefined
        ? `${Math.min(30, shift / 54)}s`
        : shift > previous ? "180ms" : "0s";
      text.style.transform = `translateX(-${shift}px)`;
      previous = shift;
    });
    observer.observe(clip);
    observer.observe(text);
    return () => observer.disconnect();
  }, []);

  return (
    <span ref={clipRef} aria-hidden="true" className="thinking-preview min-w-0 flex-1 overflow-hidden">
      <span
        ref={textRef}
        className="block w-max whitespace-nowrap px-2 motion-safe:transition-transform motion-safe:ease-linear motion-reduce:transition-none"
      >
        {thinkingPreview(body)}
      </span>
    </span>
  );
}

// 消息列表随每个分片刷新，历史块无需重复清洗正文、生成预览。
export default memo(function ThinkingBlock({
  content,
  initialOpen,
  autoOpen = false,
  live = false,
  duration,
  selectable = false,
  onToggle,
}: {
  content: string;
  /** 主会话只在挂载时取偏好。子代理不传初值，首次手动操作前跟随最新块。 */
  initialOpen?: boolean;
  autoOpen?: boolean;
  live?: boolean;
  duration?: string;
  selectable?: boolean;
  onToggle?: (collapsed: boolean) => void;
}) {
  const [open, setOpen] = useState(initialOpen);
  const rootRef = useRef<HTMLDivElement>(null);
  const body = normalizeThinkingText(content);
  const expanded = selectable || (open ?? autoOpen);
  // 只在手动展开或进入选字时滚入视口，避免贴底的块展开后正文全在屏幕外。
  const wasExpanded = useRef(expanded);
  useLayoutEffect(() => {
    if (selectable || (expanded && !wasExpanded.current)) {
      rootRef.current?.scrollIntoView({ block: "nearest" });
    }
    wasExpanded.current = expanded;
  }, [expanded, selectable]);

  return (
    <div ref={rootRef} className="min-w-0 rounded-xl bg-[#141821]">
      <button
        type="button"
        aria-expanded={expanded}
        onClick={(ev) => {
          ev.stopPropagation(); // 多选模式下开合不改变整行选中状态。
          const next = !(open ?? autoOpen);
          setOpen(next);
          onToggle?.(!next);
        }}
        className="flex min-h-9 w-full items-center gap-2 rounded-xl px-3 py-2 text-left text-xs text-gray-400 transition-colors hover:bg-[#1a2030] max-md:min-h-11"
      >
        <span aria-hidden="true" className={`shrink-0 text-indigo-300 ${live ? "motion-safe:animate-pulse" : ""}`}>
          <ThinkingIcon />
        </span>
        <span className={`shrink-0 font-medium ${live ? "text-indigo-300" : "text-gray-300"}`}>
          {live ? "思考中" : "思考过程"}
        </span>
        {!expanded && body ? <ThinkingPreview body={body} /> : <span className="flex-1" />}
        {duration && <span className="shrink-0 text-[11px] tabular-nums">{duration}</span>}
        <ChevronIcon open={expanded} />
      </button>
      {expanded && body && (
        <div
          className={`thinking-body whitespace-pre-wrap px-3 pb-3 text-gray-400 ${selectable ? "text-selectable" : ""}`}
        >
          {body}
        </div>
      )}
    </div>
  );
});
