/** 展示与历史对位共用。只剥直播快照的占位前缀，保留正文内的换行。 */
export function normalizeThinkingText(text: string): string {
  return text.replace(/^💭\s*思考中\.\.\.\n?/, "").trim();
}

/** 只排版最近四个非空行。用原文行首位置标识同一行，横向裁剪不触发换行。 */
export function thinkingPreview(body: string) {
  const lines: { start: number; text: string }[] = [];
  let rest = body.trimEnd();
  while (rest && lines.length < 4) {
    const start = Math.max(rest.lastIndexOf("\n"), rest.lastIndexOf("\r")) + 1;
    // 每次截掉一批旧字，避免逐字追加时预览宽度不再增长。截点避开 UTF-16 代理对。
    let cut = start + Math.max(0, Math.floor((rest.length - start - 256) / 128)) * 128;
    if (cut > start && /[\uDC00-\uDFFF]/.test(rest[cut])) cut--;
    const text = rest.slice(cut).trim().replace(/\s+/g, " ");
    lines.unshift({ start, text: cut > start ? "…" + text : text });
    rest = rest.slice(0, start).trimEnd();
  }
  return lines;
}
