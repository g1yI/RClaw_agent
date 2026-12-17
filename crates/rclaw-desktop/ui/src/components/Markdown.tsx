import React from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { api } from "../lib/api";

/**
 * 共享 Markdown 渲染（Chat 消息正文与多模型对比总结面板同一管线）：
 * - GFM 表格（.table-scroll 横向滚动容器，见 index.css）；
 * - 链接只放行 http(s)，走内置浏览器。
 * 字号/配色由调用方的 className 决定（组件本体不硬编码尺寸，避免与调用方
 * 的字号类在样式表里竞争优先级）。
 */

/** 外部链接打开器覆盖（Android 独立文档任务窗用：没有 Tauri IPC，走原生桥；
 *  null = 默认 api.browserOpenUrl）。 */
let markdownLinkOpener: ((href: string) => void) | null = null;

/** 设置/清除 Markdown 链接打开器（返回清理函数；任务窗卸载时复位）。 */
export function setMarkdownLinkOpener(opener: ((href: string) => void) | null): void {
  markdownLinkOpener = opener;
}

/** ReactMarkdown 的 components 配置（模块级常量）。内联字面量会让每次渲染产生
 *  新的组件类型，React 按类型不同直接重挂载子树——表格横向滚动位置丢失、触摸
 *  目标被摘除；稳定身份后与普通组件行为一致。 */
export const MD_COMPONENTS = {
  a: ({ href, children }: { href?: string; children?: React.ReactNode }) => (
    <a
      href={href}
      target="_blank"
      rel="noreferrer"
      className="text-indigo-400 underline decoration-indigo-400/40 underline-offset-2 hover:text-indigo-300"
      onClick={(e) => {
        // 只放行 http(s)：file:/mailto:/javascript: 等其它协议交给 WebView 默认
        // 行为会顶掉 GUI 或有安全面。
        if (!href || !/^https?:\/\//i.test(href)) {
          e.preventDefault();
          return;
        }
        e.preventDefault();
        if (markdownLinkOpener) {
          markdownLinkOpener(href);
        } else {
          void api.browserOpenUrl(href).catch(() => undefined);
        }
      }}
    >
      {children}
    </a>
  ),
  // 表格放横向滚动容器里（zcode 同款）：宽表不再把单元格挤成一字一行的竖排，
  // 超出消息列宽度的部分左右滑动查看。
  table: ({ children }: { children?: React.ReactNode }) => (
    <div className="table-scroll">
      <table className="w-max min-w-full">{children}</table>
    </div>
  ),
};

/** 剥离运行时媒体回执行（`MEDIA_MARKER=…` / `[:…-media …]` 协议行）：它们由
 *  MediaPreviews 解析成媒体卡片，正文里不再原样展示这行文本。 */
export function stripMediaMarkers(content: string): string {
  return content
    .split("\n")
    .filter(
      (line) =>
        !/^\s*(?:MEDIA_MARKER=|RCLAW_VALIDATED_MEDIA_MARKER=|RCLAW_MEDIA_PUBLISH_ATTEMPTED=)/.test(
          line,
        ) && !/^\s*\[:[\w-]+-media\s/.test(line),
    )
    .join("\n");
}

/** Markdown 正文（memo 边界）：内容不变时跳过 re-parse。流式增量驱动的外层
 *  重渲不再全量重跑解析（真机 WebView 上可感知）。
 *  **不做媒体标记剥离**（codex r2 P2）：剥离是「配有媒体卡片的普通聊天」的
 *  展示规则——总结正文若恰好引用 `MEDIA_MARKER=` 之类示例（含代码围栏内），
 *  剥掉会与「复制总结」的原文不一致。需要剥离的调用方在传入前自行清洗。 */
export const AssistantMarkdown = React.memo(function AssistantMarkdown({
  content,
  className,
}: {
  content: string;
  /** 追加到 md-body 容器上的排版类（字号/配色/内边距按调用方场景给）。 */
  className?: string;
}) {
  return (
    <div className={`md-body w-full ${className ?? ""}`}>
      <ReactMarkdown remarkPlugins={[remarkGfm]} components={MD_COMPONENTS}>
        {content}
      </ReactMarkdown>
    </div>
  );
});
