import { memo, useLayoutEffect, useRef, useState } from "react";
import { normalizeThinkingText, thinkingPreview } from "../lib/thinking";
import { ChevronIcon, ThinkingIcon } from "./icons";

/** 收起时回放最近几行。超宽行横向读到末尾，再上滚到下一行。流式换行只播放最后一步。 */
function animatePreview(track: HTMLElement, replay: boolean) {
  const rows = Array.from(track.children) as HTMLElement[];
  const height = rows[0].offsetHeight;
  if (!replay) {
    return [track.animate(
      [{ transform: `translateY(${height}px)` }, { transform: "translateY(0)" }],
      { duration: 300, easing: "ease-out" },
    )];
  }

  const width = track.clientWidth;
  const animations: Animation[] = [];
  const frames: { at: number; transform: string }[] = [];
  let elapsed = 0;
  for (const [i, row] of rows.entries()) {
    const y = (rows.length - i - 1) * height;
    const transform = `translateY(${y}px)`;
    frames.push({ at: elapsed, transform });
    const overflow = row.offsetWidth - width;
    if (overflow > 0) {
      const duration = Math.min(6000, overflow * 1000 / 80);
      elapsed += 400;
      animations.push(row.animate(
        [{ transform: `translateX(${overflow}px)` }, { transform: "translateX(0)" }],
        { delay: elapsed, duration, fill: "backwards" },
      ));
      elapsed += duration;
    }
    if (i + 1 < rows.length) {
      elapsed += 1300;
      frames.push({ at: elapsed, transform });
      elapsed += 300;
    }
  }
  if (rows.length > 1) {
    animations.push(track.animate(
      frames.map(({ at, transform }) => ({ transform, offset: at / elapsed, easing: "ease-out" })),
      elapsed,
    ));
  }
  return animations;
}

/** 每行最小宽度等于视口，右端对齐。短行从左开始，超宽时自然跟随末尾。 */
function ThinkingPreview({ body }: { body: string }) {
  const lines = thinkingPreview(body);
  const current = lines[lines.length - 1].start;
  const trackRef = useRef<HTMLSpanElement>(null);
  const previous = useRef(current);
  const stopReplay = useRef<() => void>();

  // 同行追加立即跟随最新文字，不打断正在进行的换行动画。
  useLayoutEffect(() => {
    stopReplay.current?.();
  }, [body]);

  useLayoutEffect(() => {
    const track = trackRef.current;
    if (!track || typeof ResizeObserver === "undefined") return;
    const last = previous.current;
    previous.current = current;
    const motion = window.matchMedia("(prefers-reduced-motion: reduce)");
    if (motion.matches || current < last) return;

    // 这个 effect 只依赖行首位置，相等意味着刚挂载（包括手动收起）。
    const replay = current === last;
    const animations = animatePreview(track, replay);
    if (!animations.length) return;
    let observer: ResizeObserver | undefined;
    const stop = () => {
      observer?.disconnect();
      motion.removeListener(stop);
      animations.forEach(animation => animation.cancel());
      stopReplay.current = undefined;
    };
    if (replay) {
      stopReplay.current = stop;
      const width = track.clientWidth;
      observer = new ResizeObserver(() => {
        if (track.clientWidth !== width) stop();
      });
      observer.observe(track);
    }
    motion.addListener(stop); // 兼容旧版 Android WebView。
    animations[animations.length - 1].onfinish = stop;
    return stop;
  }, [current]);

  return (
    <span aria-hidden="true" className="thinking-preview relative h-5 min-w-0 flex-1 overflow-hidden">
      <span ref={trackRef} className="absolute inset-x-0 bottom-0 flex flex-col items-end">
        {lines.map(line => (
          <span
            key={line.start}
            className="w-max min-w-full whitespace-nowrap px-2 leading-5"
          >
            {line.text}
          </span>
        ))}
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
