import { useCallback, useRef, useState } from "react";
import { api } from "./api";

export type SummaryJob =
  | { state: "running" }
  | { state: "saved"; id: string }
  | { state: "failed"; message: string };

// 分组页会随导航卸载。App 只持有任务和未查看的结果标记，正文仍以分组存储为准。
export function useSummaryJobs(refreshBriefs: () => Promise<void>) {
  const [jobs, setJobs] = useState<ReadonlyMap<string, SummaryJob>>(new Map());
  const running = useRef(new Set<string>());
  const dismiss = useCallback((group: string, job: SummaryJob) => {
    setJobs((prev) => {
      if (prev.get(group) !== job || job.state === "running") return prev;
      const next = new Map(prev);
      next.delete(group);
      return next;
    });
  }, []);
  const summarize = useCallback(async (...args: Parameters<typeof api.multiChatSummarize>) => {
    const group = args[0];
    if (running.current.has(group)) throw new Error("该分组正在总结");
    running.current.add(group);
    setJobs((prev) => new Map(prev).set(group, { state: "running" }));
    try {
      const saved = await api.multiChatSummarize(...args);
      setJobs((prev) => new Map(prev).set(group, { state: "saved", id: saved.id }));
      void refreshBriefs();
      return saved;
    } catch (error) {
      setJobs((prev) => new Map(prev).set(group, { state: "failed", message: String(error) }));
      throw error;
    } finally {
      running.current.delete(group);
    }
  }, [refreshBriefs]);
  return { jobs, summarize, dismiss };
}
