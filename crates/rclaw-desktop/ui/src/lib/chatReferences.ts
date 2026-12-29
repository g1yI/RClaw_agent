/** 在选取时复制文字。标题只在本机草稿中显示，发送时用编号区分来源。 */
export interface ChatExcerpt {
  source: string;
  title: string;
  kind: string;
  text: string;
}

export function toggleExcerpt(items: ChatExcerpt[], item: ChatExcerpt): ChatExcerpt[] {
  if (!item.text.trim()) return items;
  const index = items.findIndex((e) => e.source === item.source && e.text === item.text);
  return index === -1 ? [...items, item] : items.filter((_, i) => i !== index);
}

// 每行都属于引文，包括空行、斜杠命令和嵌套引用。签票、预览和队列使用同一份最终正文。
export function withExcerpts(content: string, items: ChatExcerpt[]): string {
  if (!items.length) return content;
  const blocks = items.map(({ kind, text }, i) =>
    `> 引用 ${i + 1} · ${kind}\n> ${text.replace(/\r\n?|\n/g, "\n> ")}`);
  if (content) blocks.push(content);
  return blocks.join("\n\n");
}

// 仅识别 withExcerpts 生成的连续编号引文。复制和再次编辑仍用原消息。
export function readExcerpts(content: string) {
  if (!content.startsWith("> 引用 1 · ")) return;
  const quotes: { label: string; text: string }[] = [];
  const lines = content.split("\n");
  let cursor = 0;
  while (cursor < lines.length) {
    const header = lines[cursor];
    const match = /^> 引用 (\d+) · (?:助手回复|并行对话 · 会话 [1-8]|并行对话总结)$/.exec(header);
    if (!match || match[1] !== String(quotes.length + 1)) break;
    const text: string[] = [];
    let end = cursor + 1;
    // 历史回放会 trim，末尾的空引文行可能只剩一个 >。
    while (lines[end] === ">" || lines[end]?.startsWith("> ")) text.push(lines[end++].slice(2));
    // 纯引用另附文件时，回显会把附件名或采集媒体的历史标记直接接在下一行。
    const next = lines[end];
    if (!text.length || (next && !next.startsWith("[附件] ") && !next.startsWith("[引用媒体] ") &&
      next !== "[图片]" && next !== "[录音]" && next !== "…（正文过长已截断）")) break;
    quotes.push({ label: header.slice(2), text: text.join("\n") });
    cursor = lines[end] === "" ? end + 1 : end;
  }
  if (quotes.length) return { quotes, body: lines.slice(cursor).join("\n") };
}

// 本会话再次引用用户消息时，原引文多了一层 "> "。逐层剥掉引文，保留每层实际附加的媒体。
export function userMediaText(content: string, excerpts = readExcerpts(content)): string {
  let body = excerpts?.body ?? content;
  const suffixes: string[] = [];
  while (suffixes.length < 32 && body.startsWith("> 引用用户消息：\n> ")) {
    const end = body.indexOf("\n\n");
    suffixes.push(end < 0 ? "" : body.slice(end + 2));
    const quote = body.slice(body.indexOf("\n") + 1, end < 0 ? undefined : end).replace(/^> /gm, "");
    body = readExcerpts(quote)?.body ?? quote;
  }
  return suffixes.length ? [body, ...suffixes.reverse()].filter(Boolean).join("\n") : body;
}
