/** CSV 按原文预览，保留前导零、长编号和公式文本。限制总格数、字符数和换行数，避免宽表撑爆 WebView。 */
export function csvPreview(source: string, maxRows: number) {
  const rows: string[][] = [];
  let start = source.charCodeAt(0) === 0xfeff ? 1 : 0;
  const limit = 500000;
  let breaks = 3000;
  let remaining = 30000;
  while (start < source.length) {
    if (rows.length >= maxRows) return { rows, truncated: true, beyondCap: null };
    const row: string[] = [];
    rows.push(row);
    for (;;) {
      if (!remaining--) return { rows, truncated: true, beyondCap: null };
      const quoted = source[start] === '"';
      let inside = quoted;
      let end = start + Number(quoted);
      for (; end < source.length; end++) {
        const ch = source[end];
        if (end >= limit || (/[\n\r\u2028\u2029]/.test(ch) && !breaks--)) {
          row.push(source.slice(start + Number(quoted), end) + "…");
          return { rows, truncated: true, beyondCap: null };
        }
        if (inside && ch === '"') {
          if (source[end + 1] === '"') end++;
          else inside = false;
        } else if (!inside && (ch === "," || ch === "\n" || ch === "\r")) break;
      }
      const field = source.slice(start, end);
      row.push(quoted && !inside && field.endsWith('"')
        ? field.slice(1, -1).replace(/""/g, '"') : field);
      start = end + 1;
      if (source[end] === ",") continue;
      if (source[end] === "\r" && source[start] === "\n") start++;
      break;
    }
  }
  return { rows, truncated: false, beyondCap: null };
}
