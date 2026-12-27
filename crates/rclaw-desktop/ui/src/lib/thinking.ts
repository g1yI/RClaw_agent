/** 展示与历史对位共用。只剥直播快照的占位前缀，保留正文内的换行。 */
export function normalizeThinkingText(text: string): string {
  return text.replace(/^💭\s*思考中\.\.\.\n?/, "").trim();
}

/** 折叠条只排版最近一段。成批移除旧字，让流式追加时文字宽度能持续增长、
 *  平滑左移；截点避开 UTF-16 代理对。完整正文始终取自原条目。 */
export function thinkingPreview(body: string): string {
  let start = Math.floor((body.length - 256) / 128) * 128;
  if (start <= 0) return body.replace(/\s+/g, " ");
  if (/[\uDC00-\uDFFF]/.test(body[start])) start--;
  return "…" + body.slice(start).replace(/\s+/g, " ");
}
