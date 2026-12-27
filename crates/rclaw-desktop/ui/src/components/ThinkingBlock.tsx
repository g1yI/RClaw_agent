import { memo, useLayoutEffect, useRef, useState } from "react";
import { normalizeThinkingText, thinkingPreview } from "../lib/thinking";
import { ChevronIcon, ThinkingIcon } from "./icons";

/** 预览贴底排版，浏览器按实际宽度换行。收起时逐行看最近几行，直播只滚入新行。 */
function ThinkingPreview({ body }: { body: string }) {
  const textRef = useRef<HTMLSpanElement>(null);
  const replay = useRef<Animation>();
  // 同一行内追加文字不会触发 ResizeObserver，也要及时结束收起时的回放。
  useLayoutEffect(() => {
    replay.current?.cancel();
    replay.current = undefined;
  }, [body]);

  useLayoutEffect(() => {
    const text = textRef.current;
    if (!text || typeof ResizeObserver === "undefined") return;
    let previous: DOMRectReadOnly | undefined;
    let animation: Animation | undefined;
    const observer = new ResizeObserver(([{ contentRect }]) => {
      animation?.cancel();
      const before = previous;
      previous = contentRect;
      const { width, height } = contentRect;
      // 改变窗口宽度、截去旧内容时直接对齐末行，避免倒滚。
      if (before && (width !== before.width || height <= before.height)) return;
      const line = parseFloat(getComputedStyle(text).lineHeight);
      const steps = Math.min(before ? 1 : 3, Math.round(height / line) - 1);
      if (steps < 1 || window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;

      const frames: Keyframe[] = [];
      for (let i = 0; i < steps; i++) {
        const transform = `translateY(${(steps - i) * line}px)`;
        frames.push({ transform, offset: i / steps, easing: "ease-out" });
        // 静态预览每行停留片刻，流式追加不等待。
        if (!before) frames.push({ transform, offset: (i + 0.85) / steps, easing: "ease-out" });
      }
      frames.push({ transform: "translateY(0)" });
      animation = text.animate(frames, before ? 240 : steps * 1600);
      if (!before) replay.current = animation;
    });
    observer.observe(text);
    return () => {
      observer.disconnect();
      animation?.cancel();
    };
  }, []);

  return (
    <span aria-hidden="true" className="thinking-preview relative h-5 min-w-0 flex-1 overflow-hidden">
      <span
        ref={textRef}
        className="absolute inset-x-0 bottom-0 whitespace-pre-line px-1 leading-5 [overflow-wrap:anywhere] motion-reduce:!transform-none"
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
    <div ref={rootRef} className="min-w-0 rounded-xl motion-safe:transition-colors hover:bg-slate-400/10">
      <button
        type="button"
        aria-expanded={expanded}
        onClick={(ev) => {
          ev.stopPropagation(); // 多选模式下开合不改变整行选中状态。
          const next = !(open ?? autoOpen);
          setOpen(next);
          onToggle?.(!next);
        }}
        className="flex min-h-9 w-full items-center gap-2 rounded-xl px-3 py-2 text-left text-xs text-gray-400 max-md:min-h-11"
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
