import { useEffect, useState } from "react";
import { api, type KnowledgeOverview, type SyncConfig } from "../lib/api";
import { SYNC_BTN_SMALL, SYNC_ERROR_BOX, SYNC_HINT, SYNC_SCOPES } from "../lib/syncUi";
import { SyncCheck } from "./SyncBits";

const parts = [
  ["pages", "脑页、标签、关联和历史版本", "同时同步文档时，包含来源、审核和回滚记录。"],
  ["documents", "知识库、目录、文档和原件", "上传受管原件。原始电脑上的文件路径不会同步。"],
  ["parsed", "解析结果和摘要", "包含正文、分块、表格和历史解析版本。"],
  ["ocr", "OCR 结果", "包含识别文字和版面。已写入正文的识别文字也会随正文同步。"],
  ["media", "解析图片", "随解析结果同步受管图片，可按需取回或自动下载。"],
  ["research", "检索辅助数据", "共享所选库的评测问题、反馈和同模型的同义词。可包含检索文本。"],
  ["vectors", "复用向量", "仅载入模型、维度与内容匹配的向量。文档向量需要解析结果。"],
  ["deletions", "同步删除", "关闭后，本机不发送也不接收删除。重新开启会补同步。"],
  ["download", "自动下载原件", "关闭后可在下方逐个下载。仅同步数据，不自动调用解析或模型服务。"],
] as const;

function select(list: string[], key: string, on: boolean) {
  return on ? [...list, key] : list.filter((id) => id !== key);
}

type Props = {
  config: SyncConfig;
  busy: boolean;
  lastSync: number;
  save: (next: SyncConfig) => Promise<void>;
  toggle: (on: boolean) => void;
};

export default function KnowledgeSync({ config, busy, lastSync, save, toggle }: Props) {
  const active = config.scopes.includes("gbrain");
  const [expanded, setExpanded] = useState(active);
  const [view, setView] = useState<KnowledgeOverview>();
  const [error, setError] = useState("");
  const [reload, setReload] = useState(0);
  const [requesting, setRequesting] = useState("");
  const selected = config.gbrain_parts;
  const libraries = config.gbrain_libraries;
  const all = libraries.includes("*");
  const scope = SYNC_SCOPES.find((s) => s.name === "gbrain")!;
  const filter = [...selected, ...libraries].join(",");

  useEffect(() => {
    if (!expanded) return;
    let live = true;
    api.syncKnowledgeOverview().then(
      (next) => {
        if (live) {
          setView(next);
          setError("");
        }
      },
      (e) => { if (live) setError(String(e)); },
    );
    return () => { live = false; };
  }, [expanded, active, lastSync, filter, reload]);

  const download = async (key: string) => {
    setRequesting(key);
    try {
      await api.syncKnowledgeRequest(key);
      setReload((n) => n + 1);
    } catch (e) {
      setError(String(e));
    } finally {
      setRequesting("");
    }
  };

  return (
    <div className="space-y-2 border-t border-gray-200 pt-3 dark:border-gray-700">
      <div className="flex items-start justify-between gap-2">
        <SyncCheck checked={active} disabled={busy} onChange={toggle} label={scope.label} hint={scope.hint} />
        <button className={SYNC_BTN_SMALL} aria-expanded={expanded} onClick={() => setExpanded(!expanded)}>
          {expanded ? "收起" : "范围与下载"}
        </button>
      </div>
      {expanded && (
        <div className="ml-5 space-y-2">
          <p className={SYNC_HINT}>
            可先选范围再开启。默认包含全部库。已写入脑页的内容会随脑页同步，包括从其他库或本机会话提取的内容。
          </p>
          {parts.map(([key, label, hint]) => (
            <SyncCheck
              key={key}
              label={label}
              hint={hint}
              checked={selected.includes(key)}
              disabled={busy || ((key === "parsed" || key === "ocr") && !selected.includes("documents"))}
              onChange={(on) => void save({ ...config, gbrain_parts: select(selected, key, on) })}
            />
          ))}
          {selected.includes("documents") && (
            <div className="space-y-2 border-l pl-3">
              <SyncCheck
                label="全部知识库（含以后新增的库）"
                hint="取消后可逐库选择。未选中的库在本机保留。"
                checked={all}
                disabled={busy}
                onChange={(on) => void save({ ...config, gbrain_libraries: on ? ["*"] : [] })}
              />
              {!all && Object.entries(view?.libraries ?? {}).map(([id, name]) => (
                <SyncCheck
                  key={id}
                  label={name}
                  hint={id.slice(0, 8)}
                  checked={libraries.includes(id)}
                  disabled={busy}
                  onChange={(on) => void save({ ...config, gbrain_libraries: select(libraries, id, on) })}
                />
              ))}
            </div>
          )}
          {view && !view.connected && <p className={SYNC_HINT}>本机未连接内嵌 gbrain，请启用后重启应用。</p>}
          {(error || (active && view?.problem)) && <p className={SYNC_ERROR_BOX}>{error || view?.problem}</p>}
          {active && !!view?.originals.length && (
            <div className="max-h-64 space-y-1 overflow-auto">
              <p className={SYNC_HINT}>尚未下载的原件（单件上限 {config.attachment_max_mb} MB）</p>
              {view.originals.map(({ key, name, size, waiting }) => (
                <div key={key} className="flex items-center justify-between gap-2 text-sm">
                  <span className="min-w-0 break-all">{name} · {Math.ceil(size / 1024)} KB</span>
                  <button
                    className={SYNC_BTN_SMALL}
                    disabled={busy || waiting || !!requesting}
                    onClick={() => void download(key)}
                  >
                    {waiting || requesting === key ? "等待下载" : "下载"}
                  </button>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </div>
  );
}
