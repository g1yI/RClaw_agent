import { useEffect, useState } from "react";
import { api, type ProviderAccount } from "../lib/api";
import UsageDetails from "./UsageDetails";

export default function AccountsPanel() {
  const [revision, setRevision] = useState(0);
  const [accounts, setAccounts] = useState<ProviderAccount[]>([]);
  const [reports, setReports] = useState(new Map<string, string>());
  const [busy, setBusy] = useState(true);
  const [error, setError] = useState("");

  useEffect(() => {
    let disposed = false;
    setBusy(true);
    setError("");
    setAccounts([]);
    setReports(new Map());
    // 每次最多并行查询四个账户，慢接口不阻塞其它结果和充值入口。
    void api.providerAccounts().then(async (items) => {
      if (disposed) return;
      setAccounts(items);
      const queue = items.filter((item) => !item.manual);
      const query = async () => {
        while (!disposed) {
          const item = queue.shift();
          if (!item) return;
          const text = await api.providerAccountQuota(item).catch((e) => "查询失败 · " + String(e));
          if (!disposed) setReports((prev) => new Map(prev).set(item.name, text));
        }
      };
      await Promise.all(Array.from({ length: Math.min(4, queue.length) }, query));
    }).catch((e) => {
      if (disposed) return;
      setError(String(e));
      setAccounts([]);
    }).finally(() => { if (!disposed) setBusy(false); });
    return () => { disposed = true; };
  }, [revision]);

  return (
    <div className="h-full overflow-y-auto p-6 max-md:p-3">
      <div className="mb-2 flex items-center justify-between gap-2">
        <h1 className="text-base font-semibold text-gray-100">API 账户</h1>
        <button
          className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-200 hover:bg-[#1a1f29] disabled:opacity-60"
          disabled={busy}
          onClick={() => setRevision((value) => value + 1)}
        >
          {busy ? "查询中…" : "刷新全部"}
        </button>
      </div>
      <p className="mb-4 text-xs leading-5 text-gray-400">
        仅统计本机当前配置和密钥的模型调用，实际费用以官方账单为准。充值前请核对官网登录的账户，在结算页选择微信、支付宝等可用方式。
      </p>
      {error && <p role="alert" className="mb-3 text-xs text-red-300">{error}</p>}
      {!busy && !error && !accounts.length && (
        <p className="text-sm text-gray-400">暂无可用的 API 账户，请在「模型与配置」中填写密钥。</p>
      )}
      <div className="space-y-3">
        {accounts.map((item) => {
          const rows = item.usage;
          const total = rows?.reduce((sum, row) => sum + row.usage.total_tokens, 0);
          const url = item.billing_url;
          return (
            <article key={item.name} className="rounded-xl border border-[#2a2f3a] bg-[#141821] p-4 text-xs text-gray-300">
              <div className="flex items-center justify-between gap-3">
                <div className="min-w-0 break-words">
                  <h2 className="text-sm font-semibold text-gray-100">{item.name}</h2>
                  <div className="mt-0.5 text-gray-400">{item.model}</div>
                </div>
                {url && (
                  <button
                    className="shrink-0 rounded-lg bg-indigo-500/10 px-3 py-2 text-indigo-300 hover:bg-indigo-500/20"
                    title={url}
                    onClick={() => void api.openUrl(url).catch((e) => setError(String(e)))}
                  >
                    官网充值 ↗
                  </button>
                )}
              </div>
              <h3 className="mt-3 text-gray-400">{item.quota_label}</h3>
              <div className="mt-1 max-h-44 overflow-y-auto whitespace-pre-wrap break-words leading-5 text-gray-200">
                {item.manual ?? reports.get(item.name) ?? "查询中…"}
              </div>
              {item.billing_qr && url && (
                <details className="mt-2">
                  <summary tabIndex={0} className="cursor-pointer py-1 text-indigo-300">扫码打开官网充值</summary>
                  <img className="my-2 w-40 max-w-full rounded-lg" src={item.billing_qr} alt={item.name + " 官方充值入口"} />
                  <p className="break-all text-gray-400">{url}</p>
                </details>
              )}
              {!rows ? <p className="mt-3 text-gray-400">本机用量暂不可用</p> : (
                <div className="mt-3 border-t border-[#2a2f3a] pt-3">
                  {!rows.length ? <span className="text-gray-400">暂无本机 Token 记录</span> : (
                    <details>
                      <summary tabIndex={0} className="cursor-pointer text-indigo-300">
                        本机用量 · {rows.some((row) => row.usage.estimated_calls > 0) ? "约 " : ""}{total?.toLocaleString()} Token · 查看明细
                      </summary>
                      {rows.map((row) => (
                        <div key={row.model} className="mt-3">
                          <h3 className="mb-1 break-words font-semibold text-gray-200">{row.model}</h3>
                          <UsageDetails model={row.model} usage={row.usage} />
                        </div>
                      ))}
                    </details>
                  )}
                </div>
              )}
            </article>
          );
        })}
      </div>
    </div>
  );
}
