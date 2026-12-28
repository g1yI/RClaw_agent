import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { api } from "../lib/api";
import { PencilIcon } from "./icons";

/** 笔迹：原图归一化坐标（0..1）+ 样式。 */
interface Stroke {
  color: string;
  width: number;
  points: { x: number; y: number }[];
}

export interface PhotoDraft {
  chatId: string;
  epoch: number;
  rel: string;
  dataUrl: string;
  edits: { rotation: number; strokes: Stroke[] };
}

export interface PhotoEditorHandle {
  /** 由聊天输入框在发送时调用，返回本次编辑结果的工作区路径。 */
  exportPhoto: () => Promise<string>;
}

interface PhotoEditorProps {
  photo: PhotoDraft;
  disabled?: boolean;
  onClose: () => void;
  onQuickSend: (prompt: string) => void;
  onError?: (message: string) => void;
}

/** 输入框上方的拍照预览。每张照片以 rel 为 key，旋转和笔迹随草稿一起发送。 */
const PhotoEditor = forwardRef<PhotoEditorHandle, PhotoEditorProps>(function PhotoEditor(
  { photo: { dataUrl, edits }, disabled, onClose, onQuickSend, onError },
  ref,
) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const imageRef = useRef<HTMLImageElement | null>(null);
  const [rotation, setRotation] = useState(edits.rotation);
  const [penOn, setPenOn] = useState(false);
  const [penColor, setPenColor] = useState("#ff4d6d");
  const [penWidth, setPenWidth] = useState(4);
  const [strokes, setStrokes] = useState(edits.strokes);
  const [saving, setSaving] = useState(false);
  const drawingRef = useRef<{ x: number; y: number }[] | null>(null);
  const [imageState, setImageState] = useState<"loading" | "ready" | "failed">("loading");
  const busy = disabled || saving || imageState !== "ready";
  useEffect(() => {
    const image = new Image();
    image.onload = () => {
      imageRef.current = image;
      redraw(edits.rotation, edits.strokes);
      setImageState("ready");
    };
    image.onerror = () => {
      setImageState("failed");
      onError?.("照片加载失败");
    };
    image.src = dataUrl;
    return () => {
      image.onload = image.onerror = null;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [dataUrl]);

  /** 画布尺寸：原图限到 2048（导出 base64 体积可控），随旋转换边。 */
  const dims = useCallback((rotation: number) => {
    const image = imageRef.current;
    const w = image?.naturalWidth ?? 1;
    const h = image?.naturalHeight ?? 1;
    const scale = Math.min(1, 2048 / Math.max(w, h));
    const sw = Math.round(w * scale);
    const sh = Math.round(h * scale);
    return rotation % 180 === 0 ? { w: sw, h: sh, sw, sh } : { w: sh, h: sw, sw, sh };
  }, []);

  const redraw = useCallback(
    (rotation: number, strokes: Stroke[]) => {
      const canvas = canvasRef.current;
      const image = imageRef.current;
      if (!canvas || !image) return;
      const { w, h, sw, sh } = dims(rotation);
      canvas.width = w;
      canvas.height = h;
      const ctx = canvas.getContext("2d");
      if (!ctx) return;
      ctx.save();
      // 原图坐标系（0..sw × 0..sh）经旋转变换映射到画布，图片与笔迹同空间绘制。
      if (rotation === 90) {
        ctx.translate(w, 0);
        ctx.rotate(Math.PI / 2);
      } else if (rotation === 180) {
        ctx.translate(w, h);
        ctx.rotate(Math.PI);
      } else if (rotation === 270) {
        ctx.translate(0, h);
        ctx.rotate((3 * Math.PI) / 2);
      }
      ctx.drawImage(image, 0, 0, sw, sh);
      // 笔迹存储在原图归一化坐标（0..1），乘回缩放尺寸后与图片同一坐标系。
      for (const stroke of strokes) {
        ctx.strokeStyle = stroke.color;
        ctx.lineWidth = Math.max(2, (stroke.width * sw) / 1000);
        ctx.lineCap = "round";
        ctx.lineJoin = "round";
        ctx.beginPath();
        stroke.points.forEach((p, i) => {
          const x = p.x * sw;
          const y = p.y * sh;
          if (i === 0) ctx.moveTo(x, y);
          else ctx.lineTo(x, y);
        });
        if (stroke.points.length === 1) {
          const p = stroke.points[0];
          ctx.lineTo(p.x * sw + 0.5, p.y * sh);
        }
        ctx.stroke();
      }
      ctx.restore();
    },
    [dims],
  );

  useLayoutEffect(() => {
    // 草稿快照由 App 随照片保管，重建 Chat 后也要还原用户的遮挡标注。
    edits.rotation = rotation;
    edits.strokes = strokes;
    if (imageRef.current) redraw(rotation, strokes);
  }, [rotation, strokes, redraw, edits]);

  /** 显示坐标 → 原图归一化坐标（逆旋转变换）。 */
  const toImageCoords = (event: React.PointerEvent<HTMLCanvasElement>) => {
    const canvas = canvasRef.current;
    if (!canvas) return null;
    const rect = canvas.getBoundingClientRect();
    const cx = ((event.clientX - rect.left) / rect.width) * canvas.width;
    const cy = ((event.clientY - rect.top) / rect.height) * canvas.height;
    const { sw, sh } = dims(rotation);
    let ox = 0;
    let oy = 0;
    if (rotation === 0) {
      ox = cx;
      oy = cy;
    } else if (rotation === 90) {
      // 正变换: (ox,oy)→(sh−oy, ox)
      oy = sh - cx;
      ox = cy;
    } else if (rotation === 180) {
      ox = sw - cx;
      oy = sh - cy;
    } else {
      // 270: (ox,oy)→(oy, sw−ox)
      oy = cx;
      ox = sw - cy;
    }
    return { x: ox / sw, y: oy / sh };
  };

  const onPointerDown = (event: React.PointerEvent<HTMLCanvasElement>) => {
    if (!penOn || busy || !event.isPrimary) return;
    event.currentTarget.setPointerCapture(event.pointerId);
    const point = toImageCoords(event);
    if (point) drawingRef.current = [point];
  };

  const onPointerMove = (event: React.PointerEvent<HTMLCanvasElement>) => {
    if (!penOn || !drawingRef.current || !event.isPrimary) return;
    const point = toImageCoords(event);
    if (point) drawingRef.current.push(point);
    const canvas = canvasRef.current;
    const image = imageRef.current;
    if (!canvas || !image) return;
    // 实时预览：重绘已定笔迹 + 正在画的一条。
    const live = drawingRef.current;
    const all = [...strokes, { color: penColor, width: penWidth, points: live }];
    redraw(rotation, all);
  };

  const onPointerUp = (event: React.PointerEvent<HTMLCanvasElement>) => {
    if (!drawingRef.current || !event.isPrimary) return;
    const points = drawingRef.current;
    drawingRef.current = null;
    if (points.length > 0) {
      setStrokes((prev) => [...prev, { color: penColor, width: penWidth, points }]);
    }
  };

  const exportPhoto = async (): Promise<string> => {
    const canvas = canvasRef.current;
    const image = imageRef.current;
    if (!canvas || !image || imageState !== "ready") throw new Error("照片尚未就绪");
    if (drawingRef.current) throw new Error("请先完成画笔标注");
    // 始终发送用户看到的画布，避免转发相机原始 EXIF（包括定位信息）。
    const jpeg = canvas.toDataURL("image/jpeg", 0.9);
    return api.saveEditedPhoto(jpeg.slice(jpeg.indexOf(",") + 1));
  };

  useImperativeHandle(ref, () => ({ exportPhoto }));

  const saveLocal = async () => {
    setSaving(true);
    let rel: string | undefined;
    try {
      rel = await exportPhoto();
      const result = await api.saveToGallery(rel, "photo");
      onError?.(result === "permission_requested" ? "请允许存储权限后重试" : "已保存到相册");
    } catch (e) {
      onError?.(String(e));
    } finally {
      if (rel) void api.discardCapture(rel).catch((e) => onError?.(String(e)));
      setSaving(false);
    }
  };

  const tool = "flex h-9 min-w-[2.25rem] shrink-0 items-center justify-center rounded-full transition active:bg-indigo-500/15 disabled:opacity-30";
  return (
    <section
      aria-label="编辑照片"
      className="mb-2 flex min-h-[9rem] flex-col"
      style={{ height: "min(56vh, 30rem, calc(100vh - 13rem))" }}
    >
      <div className="flex min-h-0 flex-1 flex-col overflow-hidden rounded-2xl border border-[#2a2f3a] bg-[#141821]">
        <div className="flex shrink-0 items-center px-1 py-0.5 text-xs text-gray-300">
          <button
            onClick={() => setRotation((r) => (r + 270) % 360)}
            disabled={busy}
            aria-label="向左旋转"
            className={`${tool} text-xl`}
          >
            ↺
          </button>
          <button
            onClick={() => setRotation((r) => (r + 90) % 360)}
            disabled={busy}
            aria-label="向右旋转"
            className={`${tool} text-xl`}
          >
            ↻
          </button>
          <button
            onClick={() => setPenOn((v) => !v)}
            disabled={busy}
            aria-pressed={penOn}
            className={`${tool} gap-1 px-2 ${penOn ? "bg-indigo-500/15 text-indigo-300" : ""}`}
          >
            <PencilIcon /> 画笔
          </button>
          <button
            onClick={() => setStrokes((prev) => prev.slice(0, -1))}
            disabled={busy || strokes.length === 0}
            aria-label="撤销上一笔"
            className={`${tool} px-2`}
          >
            撤销
          </button>
          <button
            onClick={() => void saveLocal()}
            disabled={busy}
            aria-label="保存到相册"
            className={`${tool} ml-auto px-2`}
          >
            {saving ? "保存中…" : "保存"}
          </button>
          <button
            onClick={onClose}
            disabled={disabled || saving}
            aria-label="移除照片"
            className={`${tool} text-xl`}
          >
            ×
          </button>
        </div>
        {penOn && (
          <div className="flex shrink-0 items-center justify-between overflow-x-auto px-2 pb-1">
            <div className="flex gap-1">
              {["#ff4d6d", "#ffd166", "#4dd4ac", "#4d8dff", "#ffffff"].map((color) => (
                <button
                  key={color}
                  disabled={busy}
                  onClick={() => setPenColor(color)}
                  className={`h-7 w-7 rounded-full border-2 transition ${
                    penColor === color ? "border-indigo-400" : "border-transparent"
                  }`}
                  style={{ backgroundColor: color }}
                  aria-label={`画笔颜色 ${color}`}
                  aria-pressed={penColor === color}
                />
              ))}
            </div>
            <div className="flex gap-1">
              {[2, 4, 8].map((width) => (
                <button
                  key={width}
                  disabled={busy}
                  onClick={() => setPenWidth(width)}
                  aria-pressed={penWidth === width}
                  className={`flex h-7 w-8 items-center justify-center rounded-md border text-xs transition ${
                    penWidth === width
                      ? "border-indigo-400 text-indigo-300"
                      : "border-[#2a2f3a] text-gray-500"
                  }`}
                >
                  {width === 2 ? "细" : width === 4 ? "中" : "粗"}
                </button>
              ))}
            </div>
          </div>
        )}
        <div className="flex min-h-0 flex-1 items-center justify-center bg-[#0b0e14]">
          {imageState !== "ready" && (
            <span className="text-sm text-gray-400">
              {imageState === "loading" ? "正在加载照片…" : "照片加载失败"}
            </span>
          )}
          <canvas
            ref={canvasRef}
            onPointerDown={onPointerDown}
            onPointerMove={onPointerMove}
            onPointerUp={onPointerUp}
            onPointerCancel={onPointerUp}
            aria-label="拍摄的照片"
            className={`max-h-full max-w-full ${imageState !== "ready" ? "hidden" : ""} ${penOn ? "cursor-crosshair" : ""}`}
            style={{ touchAction: penOn ? "none" : "auto" }}
          />
        </div>
      </div>
      <div className="mt-2 flex shrink-0 gap-2 overflow-x-auto">
        {["这是什么", "分析一下", "怎么办", "解释一下"].map((prompt) => (
          <button
            key={prompt}
            disabled={busy}
            onClick={() => onQuickSend(prompt)}
            className="flex h-9 shrink-0 items-center gap-1.5 rounded-full border border-[#2a2f3a] bg-[#141821] px-3 text-[13px] text-gray-200 transition active:bg-indigo-500/15 disabled:opacity-40"
          >
            {prompt} <span aria-hidden className="text-base text-indigo-300">→</span>
          </button>
        ))}
      </div>
    </section>
  );
});

export default PhotoEditor;
