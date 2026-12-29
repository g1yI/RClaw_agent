/** 并行对话按有未读回复的子会话计数，单个会话不显示数量。 */
export function UnreadBadge({ count }: { count?: number }) {
  if (count === 0) return null;
  const label = count === undefined ? "有未读回复" : `${count} 个子会话有未读回复`;
  return (
    <span
      role="img"
      aria-label={label}
      title={label}
      className="ml-auto inline-flex min-w-max shrink-0 whitespace-nowrap rounded bg-indigo-500/10 px-1 text-[10px] font-medium leading-4 tabular-nums text-indigo-200"
    >
      {count === undefined ? "未读" : `${count} 未读`}
    </span>
  );
}
