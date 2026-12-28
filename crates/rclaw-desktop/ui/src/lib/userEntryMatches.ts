/** user 行对位：直播文案可能带附件展示行（`[附件] name`），库内 user 正文可能
 *  只有文本块（旧记录）；允许「库内正文 + 附件展示行」的直播条目匹配。快照装配与
 *  增量盖章共用同一口径（2026-12-16 dsh r9 P2）。 */
export function userEntryMatches(liveContent: string, committedContent: string): boolean {
  if (liveContent.trim() === committedContent.trim()) return true;
  const base = committedContent.trim();
  if (!base) return false;
  const live = liveContent.trimStart();
  // 内联媒体只在历史里保留类型标记，普通附件则在所有文本块后展示。
  if (base.includes("[图片]") || base.includes("[录音]")) {
    const lines = live.trimEnd().split("\n");
    const files: string[] = [];
    const marks: string[] = [];
    while (lines[lines.length - 1]?.startsWith("[附件] ")) {
      const file = lines.pop()!;
      if (/^\[附件\] record-\d+\.m4a$/.test(file)) marks.unshift("[录音]");
      else if (/^\[附件\] (?:photo-edited|capture-photo)-\d+(?:-\d+)?\.jpg$/.test(file)) marks.unshift("[图片]");
      else files.unshift(file);
      // 正文本身可能以「[附件] 」开头（例如视频预填），匹配后不要再剥离正文。
      if (marks.length && [...lines, ...marks, ...files].join("\n") === base) return true;
    }
  }
  if (!live.startsWith(base)) return false;
  return /^\s*\[附件\] /.test(live.slice(base.length));
}
