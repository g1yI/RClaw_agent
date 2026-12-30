import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { api } from "../lib/api";
import { previewKind, verifyAttachments, type DraftAttachment } from "../lib/composerAttachments";
import { formatBytes } from "../lib/syncUi";
import type { GalleryItem, GallerySeed } from "./MediaGallery";

interface Props {
  files: DraftAttachment[];
  uploading: boolean;
  sending: boolean;
  onError?: (message: string) => void;
  onRemove: (file: DraftAttachment) => void;
  onPreview: (item: GalleryItem, seed: GallerySeed) => void;
  onOpenFile: (file: DraftAttachment) => void;
}

function FileCard({ file, invalid }: { file: DraftAttachment; invalid: boolean }) {
  const ext = file.name.match(/\.([a-z0-9]{1,12})$/i)?.[1].toUpperCase() ?? "文件";
  const size = file.identity?.size;
  const accent = ext === "PDF" ? "bg-red-500/10 text-red-400"
    : /^(XLSX?|CSV|TSV)$/.test(ext) ? "bg-emerald-500/10 text-emerald-400"
    : /^PPTX?$/.test(ext) ? "bg-amber-500/10 text-amber-400"
    : "bg-indigo-500/10 text-indigo-400";

  return (
    <span className="flex h-16 w-56 max-w-full items-center gap-2.5 px-3 text-left">
      <span className={`flex h-10 w-9 shrink-0 items-center justify-center rounded-lg ${accent}`}>
        <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor"
          strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8zM14 2v6h6M8 13h8M8 17h5" />
        </svg>
      </span>
      <span className="min-w-0">
        <span className="block truncate text-[13px] font-medium text-gray-200">{file.name}</span>
        <span className="mt-0.5 block truncate text-[11px] text-gray-400">
          {invalid ? <span className="text-red-400">请重新选择文件</span> : size != null ? `${ext} · ${formatBytes(size)}` : ext}
        </span>
      </span>
    </span>
  );
}

function AttachmentPreview({ file, compact, onPreview, onOpenFile, onError }: Pick<Props, "onPreview" | "onOpenFile" | "onError"> & {
  file: DraftAttachment;
  compact: boolean;
}) {
  const { rel, name } = file;
  const kind = previewKind(file);
  const button = useRef<HTMLButtonElement>(null);
  const [visible, setVisible] = useState(false);
  // null 正在取预览，空串表示预览失败，回退到文件卡。
  const [src, setSrc] = useState<string | null>(null);
  const [invalid, setInvalid] = useState(false);
  const failed = invalid || src === "";
  useEffect(() => {
    if (!button.current || kind === "file" || failed) return;
    const observer = new IntersectionObserver(([entry]) => setVisible(entry.isIntersecting));
    observer.observe(button.current);
    return () => observer.disconnect();
  }, [kind, failed]);

  useEffect(() => {
    if (kind === "file" || failed) return;
    if (!visible) {
      setSrc(null);
      return;
    }
    let active = true;
    const load = async () => {
      try {
        await verifyAttachments([file], api.attachmentProbe);
      } catch {
        if (active) setInvalid(true);
        return;
      }
      if (!active) return;
      if (kind === "image") {
        const r = await api.mediaPreview(rel);
        if (active) setSrc(`data:${r.mime};base64,${r.base64}`);
      } else {
        const r = await api.mediaStreamUrl(rel);
        if (active) setSrc(r.url);
      }
    };
    void load().catch(() => { if (active) setSrc(""); });
    return () => { active = false; };
  }, [file, kind, rel, visible, failed]);

  const media = kind !== "file" && !!src;
  const loading = kind !== "file" && src === null && !invalid;
  // 草稿只用内置阅读器，不能仅凭路径后缀把未核对的文件交给系统应用。
  const openable = /\.(?:md|markdown|xlsx|xls|csv)$/i.test(rel);
  const height = compact ? "h-[clamp(3.5rem,10vh,5rem)]" : "h-[clamp(4rem,14vh,6.5rem)]";
  // 多文件时预留相同大小，滚动中加载和卸载离屏媒体不改变换行位置。
  const width = compact ? "w-[clamp(6rem,19vh,9.5rem)]" : "w-auto";
  const mediaClass = `block min-w-16 max-w-full object-contain ${width} ${height}`;
  return (
    <button
      ref={button}
      type="button"
      title={file.abs || file.name}
      aria-label={`${media ? "预览" : openable ? "打开" : "附件"} ${name}`}
      disabled={loading || (!media && !openable)}
      className="relative block max-w-full overflow-hidden rounded-xl border border-[#2a2f3a] bg-[#1a2030] transition enabled:hover:border-indigo-400/70 focus-visible:outline-indigo-400"
      onClick={async () => {
        const target = button.current;
        try {
          await verifyAttachments([file], api.attachmentProbe);
        } catch (e) {
          if (target?.isConnected) {
            setInvalid(true);
            setSrc("");
            onError?.(String(e));
          }
          return;
        }
        if (!target?.isConnected) return;
        if (!media) return onOpenFile(file);
        onPreview(
          { key: rel, path: rel, display: name, kind },
          kind === "image" ? { path: rel, src } : { path: rel, url: src },
        );
      }}
    >
      {loading ? (
        <span className={`flex animate-pulse items-center justify-center text-xs text-gray-400 ${compact ? width : "w-24"} ${height}`}>
          加载中…
        </span>
      ) : !media ? <FileCard file={file} invalid={invalid} /> : kind === "image" ? (
        <img src={src} alt={name} className={mediaClass} onError={() => setSrc("")} />
      ) : (
        <>
          <video src={`${src}#t=0.1`} preload="metadata" muted playsInline
            className={mediaClass} onError={() => setSrc("")} />
          <span className="absolute bottom-1.5 left-1.5 flex h-6 w-6 items-center justify-center rounded-full bg-black/60 text-white">
            <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
              <path d="M5 3v10l8-5z" />
            </svg>
          </span>
        </>
      )}
    </button>
  );
}

export default function ComposerAttachments({ files, uploading, sending, onRemove, onPreview, onOpenFile, onError }: Props) {
  const strip = useRef<HTMLDivElement>(null);
  const lastFile = files[files.length - 1];
  useLayoutEffect(() => {
    if (strip.current) strip.current.scrollTop = strip.current.scrollHeight;
  }, [lastFile, uploading]);
  if (!files.length && !uploading) return null;
  const compact = files.length > 1;
  return (
    <div ref={strip} role="group" aria-label="待发送附件"
      className="flex max-h-[max(6rem,30vh)] flex-wrap items-center gap-3 overflow-y-auto px-3.5 pt-3.5">
      {files.map((file) => (
        <div key={`${file.rel}|${file.identity?.sha256 ?? ""}`}
          className={`relative ${compact ? "max-w-[calc(50%_-_0.375rem)]" : "max-w-full"}`}>
          <AttachmentPreview file={file} compact={compact} onPreview={onPreview} onOpenFile={onOpenFile} onError={onError} />
          <button
            type="button"
            title="移除附件"
            disabled={sending}
            aria-label={`移除附件 ${file.name}`}
            onClick={() => onRemove(file)}
            className="absolute -right-2 -top-2 flex h-7 w-7 items-center justify-center rounded-full text-white focus-visible:outline-indigo-400 disabled:opacity-40"
          >
            <span className="flex h-5 w-5 items-center justify-center rounded-full border border-white/30 bg-black/70 shadow-sm hover:bg-black/90">
              <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor"
                strokeWidth="2" strokeLinecap="round" aria-hidden="true">
                <path d="m4 4 8 8m0-8-8 8" />
              </svg>
            </span>
          </button>
        </div>
      ))}
      {uploading && (
        <span role="status" className="flex items-center gap-1.5 text-xs text-gray-400">
          <span className="h-3 w-3 animate-spin rounded-full border-2 border-indigo-400 border-t-transparent" />
          上传中…
        </span>
      )}
    </div>
  );
}
