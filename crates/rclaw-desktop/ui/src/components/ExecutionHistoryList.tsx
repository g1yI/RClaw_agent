import { useEffect, useState } from "react";
import { api, type ExecutionHistory } from "../lib/api";

const statusNames: Record<string, string> = {
  success: "成功", warning: "需检查", completed: "已完成", errored: "出错", stopped: "已停止",
};

export default function ExecutionHistoryList({ domain }: { domain: "workflow" | "cron-result" }) {
  const [rows, setRows] = useState<ExecutionHistory[]>([]);
  const [offset, setOffset] = useState(0);
  const [error, setError] = useState("");
  const workflow = domain === "workflow";
  useEffect(() => {
    let seq = 0;
    const refresh = async () => {
      const generation = ++seq;
      try {
        const page = await api.syncExecutionHistory(domain, offset);
        if (generation !== seq) return;
        setRows(page);
        setError("");
      } catch (e) {
        if (generation === seq) setError(String(e));
      }
    };
    void refresh();
    const un = api.onSync((event) => {
      if (event.kind === "reload" && event.what === (workflow ? "workflows" : "cron")) void refresh();
    });
    return () => { seq++; void un.then((fn) => fn()); };
  }, [domain, offset, workflow]);

  if (!rows.length && !offset && !error) return null;
  return (
    <details className="mb-4 rounded-lg border border-[#2a2f3a] bg-[#141821] p-3 text-xs text-gray-300">
      <summary className="cursor-pointer font-medium">{workflow ? "工作流历史" : "定时任务执行结果"} · 只读</summary>
      {error && <p className="mt-2 text-red-400">{error}</p>}
      {rows.map((entry, index) => (
        <details key={[entry.id, entry.at, index].join("/")} className="mt-2 border-t border-[#2a2f3a] pt-2">
          <summary className="cursor-pointer break-all">
            <span className="mr-2 text-gray-400">{new Date(entry.at).toLocaleString()} · {entry.device}</span>
            {entry.title || entry.id} · {statusNames[entry.status]}
          </summary>
          <div className="mt-1 break-all text-gray-500">{entry.id}</div>
          {entry.steps.map(([op, status], step) => (
            <div className="mt-1 break-all text-gray-400" key={step}>{step + 1}. {op} · {status}</div>
          ))}
          <pre className="mt-2 max-h-64 overflow-auto whitespace-pre-wrap break-words font-sans">{entry.text}</pre>
        </details>
      ))}
      {(offset > 0 || rows.length === 30) && (
        <div className="mt-3 flex gap-4">
          <button disabled={!offset} className="disabled:opacity-40" onClick={() => setOffset(offset - 30)}>上一页</button>
          <button disabled={rows.length < 30} className="disabled:opacity-40" onClick={() => setOffset(offset + 30)}>下一页</button>
        </div>
      )}
    </details>
  );
}
