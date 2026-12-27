/** 展示与历史对位共用。只剥直播快照的占位前缀，保留正文内的换行。 */
export function normalizeThinkingText(text: string): string {
  return text.replace(/^💭\s*思考中\.\.\.\n?/, "").trim();
}

/** 预览按段裁剪。优先沿用原文换行，超长段落也按固定位置换行。
 *  等新段积累了 128 个字符再移除旧段，避免截去开头后末行跳字。 */
export function thinkingPreview(body: string): string {
  const boundary = (end: number) => {
    if (end === 0 || end >= body.length) return Math.min(end, body.length);
    const newline = body.slice(end - 128, end).lastIndexOf("\n");
    if (newline >= 0) return end - 128 + newline + 1;
    return /[\uDC00-\uDFFF]/.test(body[end]) ? end - 1 : end;
  };
  const segment = Math.max(0, Math.floor((body.length - 128) / 512)) * 512;
  const split = boundary(segment + 512);
  const excerpt = body.slice(boundary(segment), split) + "\n" + body.slice(split);
  return excerpt.trim().replace(/\s+/g, (space) => /[\r\n]/.test(space) ? "\n" : " ");
}
