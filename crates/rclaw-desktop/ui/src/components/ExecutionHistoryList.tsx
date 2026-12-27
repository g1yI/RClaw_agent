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
  const [archived, setArchived] = useState(false);
  const [busy, setBusy] = useState(false);
  const [revision, setRevision] = useState(0);
  const [hasArchive, setHasArchive] = useState(false);
  const [scripts, setScripts] = useState<string[]>([]);
  const [preview, setPreview] = useState<(Awaited<ReturnType<typeof api.syncPreviewScript>> & { key: string }) | null>(null);
  const [imported, setImported] = useState("");
  const importScript = async (key: string, confirm?: string) => {
    setBusy(true);
    setError("");
    setImported("");
    try {
      if (!confirm) {
        setPreview({ key, ...await api.syncPreviewScript(key) });
      } else {
        const { run } = await api.syncImportScript(key, confirm);
        setImported(run);
        setPreview(null);
      }
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  const changeReceipt = async (key: string) => {
    setBusy(true);
    try {
      await api.syncChangeReceipt(key, archived);
      setRevision((n) => n + 1);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };
  useEffect(() => {
    let seq = 0;
    const refresh = async () => {
      const generation = ++seq;
      try {
        const page = await api.syncExecutionHistory(archived ? "cron-archive" : domain, offset);
        const removed = !workflow && !archived && !offset && !page.length
          ? await api.syncExecutionHistory("cron-archive", 0) : [];
        const received = workflow ? await api.syncReceivedScripts() : [];
        if (generation !== seq) return;
        setScripts(received);
        setPreview((last) => last && received.includes(last.key) ? last : null);
        setRows(page);
        setHasArchive(removed.length > 0);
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
  }, [domain, offset, workflow, archived, revision]);

  if (!scripts.length && !rows.length && !offset && !error && !hasArchive && !archived) return null;
  return (
    <details className="mb-4 rounded-lg border border-[#2a2f3a] bg-[#141821] p-3 text-xs text-gray-300">
      <summary className="cursor-pointer font-medium">{workflow ? "工作流历史与接收的脚本" : "定时任务执行结果"}</summary>
      {workflow && scripts.length > 0 && (
        <details className="mt-2">
          <summary className="cursor-pointer">核对并导入脚本（{scripts.length}）</summary>
          <p className="my-2 text-gray-400">请核对来源、代码和参数。导入后生成本机已停止的运行。只有手动续跑才会执行，写操作需要重新裁决。</p>
          <select className="w-full rounded bg-[#1a1f29] p-2" value={preview?.key ?? ""} disabled={busy}
            onChange={(e) => e.target.value ? void importScript(e.target.value) : setPreview(null)}>
            <option value="">选择接收的脚本…</option>
            {scripts.map((key) => <option key={key} value={key}>{key}</option>)}
          </select>
          {preview && <>
            <pre className="my-2 max-h-72 overflow-auto whitespace-pre-wrap break-all">{preview.script}</pre>
            {preview.point != null
              ? <details><summary>核对检查点与步骤记录</summary>
                <pre className="max-h-52 overflow-auto whitespace-pre-wrap break-all">{JSON.stringify(preview.point, null, 2)}</pre>
              </details>
              : <p className="text-amber-400">没有对应检查点。续跑会从头执行，请留意重复写入。</p>}
            <button className="mt-2 text-sky-400" disabled={busy}
              onClick={() => void importScript(preview.key, preview.digest)}>确认导入为已停止的运行</button>
          </>}
          {imported && <p className="mt-2 break-all text-emerald-400">已导入 {imported}，可在本机工作流列表查看。</p>}
        </details>
      )}
      {!workflow && (
        <button className="mt-2 text-sky-400" disabled={busy} onClick={() => {
          setRows([]);
          setOffset(0);
          setArchived(!archived);
        }}>{archived ? "返回全部回执" : "查看本机撤回的回执"}</button>
      )}
      {error && <p className="mt-2 text-red-400">{error}</p>}
      {rows.map((entry, index) => (
        <details key={[entry.id, entry.at, index].join("/")} className="mt-2 border-t border-[#2a2f3a] pt-2">
          <summary className="cursor-pointer break-all">
            <span className="mr-2 text-gray-400">{new Date(entry.at).toLocaleString()} · {entry.device}</span>
            {entry.title || entry.id} · {statusNames[entry.status]}
          </summary>
          <div className="mt-1 break-all text-gray-500">{entry.id}</div>
          {!workflow && entry.receipt_key && (
            <button className="mt-1 text-sky-400" disabled={busy}
              onClick={() => void changeReceipt(entry.receipt_key!)}>
              {archived ? "恢复并重新同步" : "从各端撤回"}
            </button>
          )}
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
