import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  api,
  type ConfigEdit,
  type ConfigImportOutcome,
  type ConfigItem,
  type ConfigSection,
  type ConfigStateDto,
  type PermissionMode,
  type SloganPrefs,
  type SoulPersonaDto,
  type SoulStateDto,
} from "../lib/api";
import {
  readRecordingSettings,
  saveRecordingSettings,
  type RecordingSettings,
} from "../lib/recordingSettings";
import { isAndroidDevice } from "../lib/useIsMobile";
import SkillOpsCard from "./SkillOpsCard";
import WxbotContactPicker, { type PickerKind } from "./WxbotContactPicker";

/** 示例默认值 → 输入框基线（str 去引号、数组转逗号串）。 */
function baselineOf(item: ConfigItem): string {
  if (item.current !== null) return item.current;
  const d = item.default_raw;
  if (item.kind === "str") return d.replace(/^"|"$/g, "");
  if (item.kind === "str_array")
    return d
      .replace(/^\[/, "")
      .replace(/\]$/, "")
      .split(",")
      .map((s) => s.trim().replace(/^"|"$/g, ""))
      .join(", ");
  return d;
}

/** 待保存值：未显式配置的键只要有草稿就提交（哪怕值等于示例值）；已配置的键与
 *  现值不同才提交。高亮、计数、提交共用这一份判定。 */
function pendingValue(
  item: ConfigItem,
  drafts: Record<string, string>,
): string | null {
  const d = drafts[item.path];
  if (d === undefined) return null;
  if (item.current === null) return d;
  return d === baselineOf(item) ? null : d;
}

function ItemRow({
  item,
  draft,
  pending,
  onChange,
  onReset,
  picker,
}: {
  item: ConfigItem;
  draft: string;
  /** 该项是否有待保存的改动（与计数/提交同一判定）。 */
  pending: boolean;
  onChange: (value: string) => void;
  /** 还原 = 丢弃草稿（回到文件现值 / 未配置时的示例展示）。 */
  onReset: () => void;
  /** wxbot 白名单点选入口（仅 allow_groups / allow_from 两项非空）。 */
  picker?: { kind: PickerKind; apiBase: string; apiToken: string };
}) {
  const dirty = pending;
  const options = item.options;
  const [pickerOpen, setPickerOpen] = useState(false);
  const input =
    item.kind === "bool" ? (
      <input
        type="checkbox"
        checked={draft === "true"}
        onChange={(e) => onChange(e.target.checked ? "true" : "false")}
        className="h-4 w-4 accent-indigo-500"
      />
    ) : options.length > 0 ? (
      <select
        value={draft}
        onChange={(e) => onChange(e.target.value)}
        className="w-full rounded-md border border-[#2a2f3a] bg-[#0f131b] px-2 py-1 font-mono text-xs text-gray-200 focus:border-indigo-500/60 focus:outline-none"
      >
        {/* 文件里手写了表外取值时仍可见（保存会被 Config 校验拦下），不被静默换成首项。 */}
        {!options.includes(draft) && <option value={draft}>{draft || "（空）"}</option>}
        {options.map((option) => (
          <option key={option} value={option}>
            {option}
          </option>
        ))}
      </select>
    ) : item.kind === "int" || item.kind === "float" ? (
      <input
        type="number"
        value={draft}
        step={item.kind === "float" ? "any" : "1"}
        onChange={(e) => onChange(e.target.value)}
        className="w-full rounded-md border border-[#2a2f3a] bg-[#0f131b] px-2 py-1 font-mono text-xs text-gray-200 focus:border-indigo-500/60 focus:outline-none"
      />
    ) : (
      <input
        type={item.secret ? "password" : "text"}
        value={draft}
        placeholder={item.kind === "str_array" ? "多个值用英文逗号分隔" : ""}
        onChange={(e) => onChange(e.target.value)}
        className="w-full rounded-md border border-[#2a2f3a] bg-[#0f131b] px-2 py-1 font-mono text-xs text-gray-200 focus:border-indigo-500/60 focus:outline-none"
      />
    );
  return (
    <div
      className={`rounded-lg border px-3 py-2.5 transition ${
        dirty ? "border-indigo-500/40 bg-indigo-500/5" : "border-transparent"
      }`}
    >
      <div className="flex items-start gap-3">
        <div className="w-40 shrink-0">
          <div className="break-all font-mono text-xs text-gray-200">
            {item.key}
            {item.commented && (
              <span className="ml-1.5 rounded bg-[#1a2030] px-1 text-[9px] text-gray-500">
                默认
              </span>
            )}
          </div>
          <div className="mt-0.5 text-[10px] text-gray-600">
            {item.current === null ? (
              <span title="未在 rclaw.toml 中显式配置；这里显示示例值，实际生效值可能是继承值或代码默认">
                未配置 · 示例 {item.default_raw}
              </span>
            ) : (
              <span>已配置</span>
            )}
          </div>
        </div>
        <div className="min-w-0 flex-1 space-y-1.5">
          {input}
          {picker && (
            <>
              <div>
                <button
                  onClick={() => setPickerOpen(true)}
                  disabled={!picker.apiBase || !picker.apiToken}
                  title={
                    !picker.apiBase || !picker.apiToken
                      ? "先在下方填写 wxbot.api_base 与 api_token（未配置时不能连接 WCX）"
                      : undefined
                  }
                  className="rounded-md border border-[#2a2f3a] px-2 py-1 text-[10px] text-indigo-300 transition hover:border-indigo-500/50 hover:text-indigo-200 disabled:cursor-not-allowed disabled:border-[#252a33] disabled:text-gray-600"
                >
                  {picker.kind === "groups" ? "从 WCX 选择群" : "从 WCX 选择联系人"}
                </button>
              </div>
              {pickerOpen && (
                <WxbotContactPicker
                  kind={picker.kind}
                  currentValue={draft}
                  apiBase={picker.apiBase}
                  apiToken={picker.apiToken}
                  onConfirm={onChange}
                  onClose={() => setPickerOpen(false)}
                />
              )}
            </>
          )}
          {item.doc.length > 0 && (
            <p className="whitespace-pre-wrap text-[10px] leading-relaxed text-gray-500">
              {item.doc.join("\n")}
            </p>
          )}
        </div>
        {dirty ? (
          <button
            onClick={onReset}
            title="还原此项"
            className="shrink-0 rounded px-1 text-[10px] text-gray-500 transition hover:text-gray-300"
          >
            还原
          </button>
        ) : item.current === null ? (
          <button
            onClick={() => onChange(baselineOf(item))}
            title="把示例值显式写入配置"
            className="shrink-0 rounded px-1 text-[10px] text-gray-500 transition hover:text-gray-300"
          >
            采用示例
          </button>
        ) : null}
      </div>
    </div>
  );
}

/** wxbot 白名单两项的点选入口：仅 [wxbot] 段的 allow_groups / allow_from 挂 picker，
 *  连接参数取「草稿 ?? 当前值」——只认真实配置，示例占位值不能拿去请求。 */
function wxbotPickerOf(
  section: ConfigSection,
  item: ConfigItem,
  drafts: Record<string, string>,
): { kind: PickerKind; apiBase: string; apiToken: string } | undefined {
  const kind: PickerKind | null =
    section.path === "wxbot" && item.path === "wxbot.allow_groups"
      ? "groups"
      : section.path === "wxbot" && item.path === "wxbot.allow_from"
        ? "contacts"
        : null;
  if (!kind) return undefined;
  const conn = (path: string): string => {
    const it = section.items.find((i) => i.path === path);
    if (!it) return "";
    return drafts[path] ?? it.current ?? "";
  };
  return { kind, apiBase: conn("wxbot.api_base"), apiToken: conn("wxbot.api_token") };
}

const SOUL_MAX_BYTES = 256 * 1024;
/** 与 rclaw_store::MAX_IMPORT_FILES 对齐（后端会再校验一次）。 */
const SOUL_MAX_FILES = 20;

function formatSoulBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  return `${(bytes / 1024).toFixed(1)} KB`;
}

async function fileToBase64(file: File): Promise<string> {
  const buf = new Uint8Array(await file.arrayBuffer());
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < buf.length; i += chunk) {
    binary += String.fromCharCode(...buf.subarray(i, i + chunk));
  }
  return btoa(binary);
}

/** 人格（SOUL）：选择启用 / 批量导入。切换后需重启应用才注入新人格。 */
function SoulCard({ enabled, pending, saving, onToggle }: {
  enabled: boolean;
  pending: boolean;
  saving: boolean;
  onToggle: () => void;
}) {
  const [state, setState] = useState<SoulStateDto | null>(null);
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ text: string; error?: boolean } | null>(null);
  const fileRef = useRef<HTMLInputElement>(null);

  const refresh = useCallback(async () => {
    try {
      setState(await api.soulPersonas());
    } catch (e) {
      setMsg({ text: String(e), error: true });
    }
  }, []);

  useEffect(() => {
    void refresh();
    const un = api.onSync((event) => {
      if (event.kind === "reload" && event.what === "persona") void refresh();
    });
    return () => { void un.then((fn) => fn()); };
  }, [refresh]);

  const clearSoul = async () => {
    if (!window.confirm("清空当前人格？原内容将自动备份，人格库会保留。其他设备需确认后才会清空。")) return;
    setBusy(true);
    try {
      await api.soulClear();
      setMsg({ text: "已清空当前人格，重启应用后生效。" });
      await refresh();
    } catch (e) {
      setMsg({ text: String(e), error: true });
    } finally {
      setBusy(false);
    }
  };

  const apply = useCallback(
    async (persona: SoulPersonaDto, force: boolean) => {
      setBusy(true);
      setMsg(null);
      try {
        let res = await api.soulApply(persona.id, force);
        if (res.status === "needs_confirm") {
          const ok = window.confirm(
            "当前生效人格 SOUL.md 已被修改。\n\n" +
              "覆盖后原内容会自动备份为 config/SOUL.md.bak.<时间戳>，可随时找回。\n\n继续覆盖？",
          );
          if (!ok) {
            setBusy(false);
            return;
          }
          res = await api.soulApply(persona.id, true);
        }
        if (res.status === "applied") {
          setMsg({
            text:
              `已应用「${persona.label}」（重启应用后生效）` +
              (res.backup ? `；旧人格已备份到 ${res.backup}` : ""),
          });
        } else if (res.status === "already_active") {
          setMsg({ text: "已是当前人格" });
        } else {
          setMsg({ text: "人格文件不存在，请刷新后重试", error: true });
        }
        await refresh();
      } catch (e) {
        setMsg({ text: String(e), error: true });
        // 失败也可能已经把 SOUL.md 写进去了（例如仅标记写入失败）：刷新列表，
        // 让用户看到「当前未知/已修改」等真实状态，而不是停在旧快照。
        await refresh();
      } finally {
        setBusy(false);
      }
    },
    [refresh],
  );

  const importFiles = useCallback(
    async (files: File[]) => {
      if (files.length === 0) return;
      setBusy(true);
      setMsg(null);
      const localErrors: string[] = [];
      const items: { file_name: string; content_b64: string }[] = [];
      if (files.length > SOUL_MAX_FILES) {
        setBusy(false);
        setMsg({
          text: `一次最多导入 ${SOUL_MAX_FILES} 个文件（选中 ${files.length} 个），请分批导入`,
          error: true,
        });
        return;
      }
      for (const file of files) {
        if (file.size > SOUL_MAX_BYTES) {
          localErrors.push(`${file.name}：文件过大（${formatSoulBytes(file.size)}，上限 256 KB）`);
          continue;
        }
        try {
          items.push({ file_name: file.name, content_b64: await fileToBase64(file) });
        } catch (e) {
          localErrors.push(`${file.name}：读取失败（${String(e)}）`);
        }
      }
      try {
        const results = items.length > 0 ? await api.soulImport(items) : [];
        const saved = results.filter((r) => r.saved_as).length;
        const failed = results.filter((r) => !r.saved_as);
        const reasons = [
          ...failed.map((r) => `${r.file_name}：${r.error ?? "未知原因"}`),
          ...localErrors,
        ];
        const totalFailed = failed.length + localErrors.length;
        if (saved === 0 && totalFailed === 0) {
          setMsg({ text: "没有可导入的文件" });
        } else if (totalFailed === 0) {
          setMsg({ text: `已将 ${saved} 个文件添加到人格库` });
        } else {
          setMsg({
            text: `已导入 ${saved} 个，失败 ${totalFailed} 个：${reasons.join("；")}`,
            error: true,
          });
        }
        await refresh();
      } catch (e) {
        setMsg({ text: String(e), error: true });
      } finally {
        setBusy(false);
      }
    },
    [refresh],
  );

  return (
    <div className="mb-4 rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
      <div className="mb-2 flex flex-wrap items-center gap-3">
        <h2 className="text-sm font-medium text-gray-200">人格（SOUL）</h2>
        <button type="button" role="switch" aria-label="使用 SOUL 人格" aria-checked={enabled}
          disabled={busy || saving} onClick={() => { setMsg(null); onToggle(); }}
          className="flex items-center gap-2 text-xs text-gray-300 disabled:opacity-50">
          <span className={`flex h-5 w-9 items-center rounded-full p-0.5 transition-colors ${enabled ? "bg-indigo-600" : "bg-gray-500"}`}>
            <span className={`h-4 w-4 rounded-full bg-white shadow transition-transform ${enabled ? "translate-x-4" : ""}`} />
          </span>
          {enabled ? "使用人格" : "不使用人格"}
        </button>
        <button
          onClick={() => fileRef.current?.click()}
          disabled={busy}
          className="ml-auto text-xs text-gray-400 transition hover:text-gray-300 disabled:opacity-50"
        >
          从文件导入
        </button>
        {state && !state.active_empty && (
          <button type="button" disabled={busy || saving} onClick={() => void clearSoul()}
            className="text-xs text-gray-400 hover:text-red-400 disabled:opacity-50">清空当前人格</button>
        )}
        <input
          ref={fileRef}
          type="file"
          multiple
          accept=".md,.markdown,.txt,text/markdown,text/plain"
          className="hidden"
          onChange={(e) => {
            const files = Array.from(e.target.files ?? []);
            e.target.value = "";
            void importFiles(files);
          }}
        />
      </div>
      <p className="mb-2 text-xs leading-relaxed text-gray-400">
        {enabled
          ? "关闭后将停用所有人格。可在「运行目录」编辑 config/SOUL.md。切换时若有自定义修改，确认后会自动备份。"
          : "不加载任何 SOUL 人格。当前选择和自定义内容都会保留，重新开启即可恢复。"}
        {pending ? "请点击下方「保存到 rclaw.toml」，然后重启应用。" : "更改后需重启应用生效。"}
      </p>
      {enabled && state?.active_empty && (
        <p className="mb-2 text-[10px] text-amber-400/90">
          当前没有生效人格（config/SOUL.md 缺失、为空或仍是占位）。
          {(state?.personas.length ?? 0) > 0
            ? '点下方任意一份的「使用」即可写入，重启应用后生效。'
            : '请先「从文件导入」人格，或重启应用让内置人格重新播种。'}
        </p>
      )}
      {enabled && state?.active_ambiguous && (
        <p className="mb-2 text-[10px] text-amber-400/90">
          当前人格无法唯一确定：人格库里有内容相同的多份文件，且没有选择标记。
          点任意一份的「使用」即可重新指定。
        </p>
      )}
      {enabled && state?.active_edited && (
        <p className="mb-2 text-[10px] text-amber-400/90">
          已选择自定义内容，和人格库中的各个版本均不同。
        </p>
      )}
      <div className="space-y-1.5">
        {(state?.personas ?? []).map((persona) => (
          <div
            key={persona.file_name}
            className="flex items-center justify-between gap-2 rounded-md border border-[#2a2f3a] bg-[#0f131b] px-2 py-1.5"
          >
            <div className="min-w-0">
              <div className="flex items-center gap-1.5">
                <span className="truncate text-xs text-gray-200">{persona.label}</span>
                {persona.builtin && (
                  <span className="shrink-0 rounded bg-[#232937] px-1 text-[10px] text-gray-300">
                    内置
                  </span>
                )}
                {enabled && !pending && persona.active && (
                  <span className="shrink-0 rounded bg-indigo-500/20 px-1 text-[10px] text-indigo-200">
                    当前
                  </span>
                )}
              </div>
              <div className="truncate font-mono text-[10px] text-gray-400">
                {persona.file_name} · {formatSoulBytes(persona.bytes)}
              </div>
            </div>
            <button
              onClick={() => void apply(persona, false)}
              disabled={busy || !enabled || pending || persona.active}
              className="shrink-0 rounded border border-[#2a2f3a] px-2.5 py-1 text-xs text-gray-300 transition hover:text-gray-200 disabled:opacity-60"
            >
              {persona.active ? (enabled && !pending ? "使用中" : "已保留") : "使用"}
            </button>
          </div>
        ))}
        {state && state.personas.length === 0 && (
          <p className="text-[10px] text-gray-600">人格库为空（重启应用会自动导入内置人格）。</p>
        )}
      </div>
      {msg && (
        <p
          className={`mt-2 whitespace-pre-wrap break-all text-[10px] ${
            msg.error ? "text-red-400/90" : "text-emerald-400/90"
          }`}
        >
          {msg.text}
        </p>
      )}
    </div>
  );
}

function SectionCard({
  section,
  drafts,
  onDraft,
  onResetDraft,
  defaultOpen,
}: {
  section: ConfigSection;
  drafts: Record<string, string>;
  onDraft: (path: string, kind: string, value: string) => void;
  onResetDraft: (path: string) => void;
  defaultOpen: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen);
  return (
    <div className="rounded-xl border border-[#2a2f3a] bg-[#141821]">
      <button
        onClick={() => setOpen((v) => !v)}
        className="flex w-full items-center justify-between px-4 py-3 text-left"
      >
        <span className="flex items-center gap-2">
          <span className="font-mono text-xs text-indigo-300">{section.header}</span>
          {section.example_only && (
            <span className="rounded bg-[#1a2030] px-1.5 py-0.5 text-[9px] text-gray-500">
              示例 · 只读
            </span>
          )}
          {!section.example_only && (
            <span className="text-[10px] text-gray-600">{section.items.length} 项</span>
          )}
        </span>
        <span className="text-xs text-gray-500">{open ? "▾" : "▸"}</span>
      </button>
      {open && (
        <div className="space-y-2 border-t border-[#2a2f3a] px-4 py-3">
          {section.example_only ? (
            <pre className="overflow-x-auto rounded-lg bg-[#0f131b] p-3 font-mono text-[10px] leading-relaxed text-gray-400">
              {section.doc.join("\n")}
            </pre>
          ) : (
            <>
              {section.doc.length > 0 && (
                <p className="whitespace-pre-wrap border-l-2 border-[#2a2f3a] pl-3 text-[10px] leading-relaxed text-gray-500">
                  {section.doc.join("\n")}
                </p>
              )}
              {section.items.map((item) => (
                <ItemRow
                  key={item.path}
                  item={item}
                  draft={drafts[item.path] ?? baselineOf(item)}
                  pending={pendingValue(item, drafts) !== null}
                  onChange={(v) => {
                    // 已配置项改回原值 = 没有改动：删草稿，避免外部刷新后
                    // 旧的无变化草稿突然变成「待保存」覆盖别人的修改。
                    if (item.current !== null && v === baselineOf(item)) {
                      onResetDraft(item.path);
                    } else {
                      onDraft(item.path, item.kind, v);
                    }
                  }}
                  onReset={() => onResetDraft(item.path)}
                  picker={wxbotPickerOf(section, item, drafts)}
                />
              ))}
            </>
          )}
        </div>
      )}
    </div>
  );
}

function RecordingCard() {
  const [settings, setSettings] = useState(readRecordingSettings);
  const [failed, setFailed] = useState(false);

  function save(next: RecordingSettings) {
    try {
      saveRecordingSettings(next);
      setSettings(next);
      setFailed(false);
    } catch {
      setFailed(true);
    }
  }

  return (
    <section className="mb-4 rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
      <h2 className="mb-1 text-sm font-medium text-gray-200">录音</h2>
      <p className="mb-2 text-[11px] text-gray-500">长按输入框录音，松手使用默认操作。向左上滑取消，向右上滑切换操作。编辑时长按可粘贴文字，录音请点附件菜单。</p>
      {([
        ["local", "本地转文字", "松手后将文字追加到输入框。首次使用会准备语音模型。右上滑发送原音需确认。"],
        ["llm", "直接发送给模型", "松手发送原录音，需要模型支持音频输入。右上滑可改为本地转文字。"],
      ] as const).map(([mode, title, description]) => (
        <label key={mode} className="flex cursor-pointer items-start gap-2 py-2">
          <input
            type="radio"
            name="recording-mode"
            checked={settings.mode === mode}
            onChange={() => save({ ...settings, mode })}
            className="mt-0.5 h-3.5 w-3.5 shrink-0 accent-indigo-500"
          />
          <span>
            <span className="block text-xs font-medium text-gray-200">{title}</span>
            <span className="mt-0.5 block text-[11px] leading-relaxed text-gray-500">{description}</span>
          </span>
        </label>
      ))}
      <label className="mt-1 flex cursor-pointer items-center gap-2 border-t border-[#2a2f3a] pt-3 text-xs text-gray-200">
        <input
          type="checkbox"
          checked={settings.keepOriginal}
          onChange={(e) => save({ ...settings, keepOriginal: e.target.checked })}
          className="h-3.5 w-3.5 accent-indigo-500"
        />
        保留原录音文件
      </label>
      <p className="ml-5 mt-1 text-[11px] text-gray-500">
        {settings.keepOriginal
          ? "原录音保存在运行目录的 uploads/ 文件夹。"
          : "用完后自动删除运行目录 uploads/ 下的原录音。"}
        {settings.mode === "llm" && "消息附件和模型服务可能保留录音副本。"}
      </p>
      {failed && <p role="alert" className="mt-2 text-xs text-red-400">无法保存录音设置，本次修改未生效。</p>}
    </section>
  );
}

/** 配置面板：rclaw.toml 全量项可视化编辑（文档来自 rclaw.toml.example，保存为
 * 注释/键序保真的 toml_edit 手术，保存前做结构校验）。另含标题栏循环标语及其
 * 轮播周期的编辑——标语属界面偏好（desktop_prefs.json），不写入 rclaw.toml。 */
export default function ConfigPanel({
  agentReady,
  onEditorDirtyChange,
  repairMode = false,
  slogans,
  sloganInterval,
  onSlogansSaved,
  onImportRaw,
}: {
  agentReady: boolean;
  onEditorDirtyChange: (dirty: boolean) => void;
  /** 启动失败进入设置：只显示原文/导入修复视图（结构化表单禁用）。 */
  repairMode?: boolean;
  slogans: string[];
  sloganInterval: number;
  onSlogansSaved: (prefs: SloganPrefs) => void;
  /** 统一由 App 调用 config_import_raw（置 importInFlight 抑制 starting）。 */
  onImportRaw: (content: string) => Promise<ConfigImportOutcome>;
}) {
  const [state, setState] = useState<ConfigStateDto | null>(null);
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [saveError, setSaveError] = useState<string | null>(null);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const error = refreshError ?? saveError;
  /** 导入回执提示（重启/启动失败/同步重载）：与读配置的 error 分开，
   *  3 秒自动刷新成功不会把它清掉。 */
  const [receipt, setReceipt] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [showRaw, setShowRaw] = useState(false);
  // 安卓 App 专属：从手机存储导入整份 rclaw.toml 覆盖现有配置（桌面无此入口）。
  const android = isAndroidDevice();
  const fileRef = useRef<HTMLInputElement>(null);
  const [importing, setImporting] = useState(false);
  const [rawDraft, setRawDraft] = useState("");
  // 标语草稿（每行一条）与轮播周期（秒）；loaded 标记是否已从后端加载。
  const [sloganDraft, setSloganDraft] = useState<string>("");
  const [intervalDraft, setIntervalDraft] = useState<string>("");
  const [sloganLoaded, setSloganLoaded] = useState(false);
  const [sloganDirty, setSloganDirty] = useState(false);
  const [sloganMsg, setSloganMsg] = useState<string | null>(null);
  // 工具权限模式（desktop_prefs.json）：default = 工作区外需确认；full = 完全访问。
  const [permMode, setPermMode] = useState<PermissionMode>("default");
  const [permMsg, setPermMsg] = useState<string | null>(null);

  useEffect(() => {
    api
      .permissionModeGet()
      .then((m) => setPermMode(m))
      .catch(() => {});
  }, []);

  const changePermMode = useCallback(async (mode: PermissionMode) => {
    setPermMsg(null);
    const prev = permMode;
    setPermMode(mode); // 乐观更新，失败回滚。
    try {
      await api.permissionModeSet(mode);
      setPermMsg("已保存，对下一条消息生效");
      setTimeout(() => setPermMsg(null), 2500);
    } catch (e) {
      setPermMode(prev);
      setPermMsg(String(e));
    }
  }, [permMode]);

  useEffect(() => {
    setSloganDraft(slogans.join("\n"));
    setIntervalDraft(String(sloganInterval));
    setSloganLoaded(true);
    setSloganDirty(false);
  }, [slogans, sloganInterval]);

  const saveSlogans = useCallback(async () => {
    setSloganMsg(null);
    const interval = Number.parseInt(intervalDraft, 10);
    if (!Number.isFinite(interval) || interval < 1 || interval > 3600) {
      setSloganMsg("轮播周期须为 1-3600 的整数秒");
      return;
    }
    try {
      const next = sloganDraft.split("\n").map((s) => s.trim()).filter(Boolean);
      await api.slogansSet(next, interval);
      // 以服务端回读为准（空列表在读取侧回退默认标语，读取侧还做周期钳制）。
      const prefs = await api.slogansGet();
      onSlogansSaved(prefs);
      setSloganMsg("已保存");
      setTimeout(() => setSloganMsg(null), 2500);
    } catch (e) {
      setSloganMsg(String(e));
    }
  }, [sloganDraft, intervalDraft, onSlogansSaved]);

  const refreshId = useRef(0);
  const refresh = useCallback(async (opts?: { keepDrafts?: boolean }) => {
    const id = ++refreshId.current;
    try {
      const s = await api.configState();
      if (id !== refreshId.current) return;
      setState(s);
      setRawDraft(s.raw);
      // 轮询刷新保留未保存草稿：展示值 = 草稿 ?? 基线，外部改动刷新基线后，
      // 无草稿的键立即反映文件内容；保存后的刷新仍全量重置草稿。
      if (!opts?.keepDrafts) setDrafts({});
      setRefreshError(null);
    } catch (e) {
      if (id === refreshId.current) setRefreshError(String(e));
    }
  }, []);

  // 配置首载不依赖 agent：启动失败（error 修复模式）时也要能读到原文/错误信息。
  useEffect(() => {
    void refresh();
  }, [refresh]);

  // 导入整份配置文件：App 统一调用（importInFlight 抑制 starting），按回执给反馈。
  const runImport = useCallback(
    async (content: string) => {
      setSaveError(null);
      setReceipt(null);
      setImporting(true);
      try {
        const outcome = await onImportRaw(content);
        await refresh();
        const notes: string[] = [];
        if (outcome.restart_required) {
          notes.push("配置已写入；当前 agent 仍在运行旧配置，请重启应用生效。");
        } else if (outcome.start_error) {
          notes.push(`配置已写入，但启动失败：${outcome.start_error}`);
        }
        if (!outcome.sync_reloaded) {
          notes.push("同步引擎重载失败；请到「多端同步」检查。");
        }
        if (notes.length > 0) setReceipt(notes.join(" "));
      } catch (e) {
        setSaveError(String(e));
      } finally {
        setImporting(false);
      }
    },
    [onImportRaw, refresh],
  );

  const importToml = async (file: File) => {
    await runImport(await file.text());
  };

  // 外部编辑 rclaw.toml 的近实时同步：config_state 每次都从磁盘新读，这里仅在
  // 配置页挂载期间每 3s 拉一次（切页即卸载即停止）。
  useEffect(() => {
    if (!agentReady || saving || importing) return;
    const timer = setInterval(() => void refresh({ keepDrafts: true }), 3000);
    return () => clearInterval(timer);
  }, [agentReady, saving, importing, refresh]);

  const dirtyCount = useMemo(
    () =>
      state
        ? state.doc.sections
            .flatMap((sec) => sec.items)
            .filter((it) => pendingValue(it, drafts) !== null).length
        : 0,
    [state, drafts],
  );
  useEffect(() => { onEditorDirtyChange(dirtyCount > 0); }, [dirtyCount, onEditorDirtyChange]);
  useEffect(() => () => onEditorDirtyChange(false), [onEditorDirtyChange]);

  const onDraft = useCallback((path: string, _kind: string, value: string) => {
    setDrafts((prev) => ({ ...prev, [path]: value }));
  }, []);

  const onResetDraft = useCallback((path: string) => {
    setDrafts((prev) => {
      const next = { ...prev };
      delete next[path];
      return next;
    });
  }, []);

  const save = useCallback(async () => {
    if (!state) return;
    if (state.read_error) {
      setSaveError(`主配置当前不可读（${state.read_error}）；请用「从文件导入」覆盖它。`);
      return;
    }
    const edits: ConfigEdit[] = state.doc.sections
      .flatMap((sec) => sec.items)
      .flatMap((it) => {
        const value = pendingValue(it, drafts);
        return value === null ? [] : [{ path: it.path, kind: it.kind, value }];
      });
    setSaving(true);
    setSaveError(null);
    setReceipt(null);
    try {
      await api.configSave(edits);
      await refresh();
    } catch (e) {
      setSaveError(String(e));
    } finally {
      setSaving(false);
    }
  }, [state, drafts, refresh]);

  if (!state) {
    return (
      <div className="flex h-full items-center justify-center text-sm text-gray-500">
        {error ?? "加载配置…"}
      </div>
    );
  }

  if (repairMode || state.read_error) {
    const readError = state.read_error;
    const parseError = state.parse_error;
    const editable = !readError;
    return (
      <div className="flex h-full flex-col overflow-y-auto p-6 max-md:p-3">
        <h1 className="text-base font-semibold text-gray-100">
          {repairMode ? "配置修复" : "主配置不可读"}
        </h1>
        <p className="mt-1 font-mono text-[10px] text-gray-600">{state.path}</p>
        <div className="mt-3 rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 py-2 text-[11px] leading-relaxed text-gray-500">
          {repairMode
            ? "agent 未能启动。修正主配置后点「保存并启动」（走整份导入：校验 → 原子写 → 启动）；当前 agent 已在运行时只会提示重启应用。"
            : "主配置读取失败（权限或编码问题）。为避免用空内容覆盖真实文件，结构化保存已禁用；只能从文件导入覆盖它。"}
        </div>
        {(readError || parseError) && (
          <div className="mt-3 rounded-lg border border-red-500/30 bg-red-500/10 px-3 py-2 text-[11px] leading-relaxed text-red-300">
            {readError ?? parseError}
          </div>
        )}
        {readError ? (
          <div className="mt-3 rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 py-2 text-[11px] leading-relaxed text-gray-400">
            主配置当前不可读，没有可信原文。只能从文件导入（导入会覆盖它）。
          </div>
        ) : (
          <textarea
            value={rawDraft}
            onChange={(e) => setRawDraft(e.target.value)}
            spellCheck={false}
            className="mt-3 min-h-64 w-full flex-1 resize-y rounded-lg border border-[#2a2f3a] bg-[#141821] p-3 font-mono text-[11px] leading-relaxed text-gray-200 outline-none focus:border-indigo-500/50"
            aria-label="rclaw.toml 原文"
          />
        )}
        {error && <div className="mt-2 text-xs text-red-400">{error}</div>}
        {receipt && (
          <div className="mt-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[11px] leading-relaxed text-amber-300">
            {receipt}
          </div>
        )}
        <div className="mt-3 flex flex-wrap items-center gap-2">
          {editable && (
            <button
              onClick={() => void runImport(rawDraft)}
              disabled={importing || rawDraft.trim() === ""}
              className="rounded-lg bg-indigo-500/80 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:opacity-40"
            >
              {importing ? "保存中…" : "保存并启动"}
            </button>
          )}
          <button
            onClick={() => fileRef.current?.click()}
            disabled={importing}
            className="rounded-lg border border-[#2a2f3a] bg-[#1a1f29] px-3 py-1.5 text-xs text-gray-300 transition hover:border-indigo-500/50 hover:text-indigo-200 disabled:opacity-40"
          >
            从文件导入…
          </button>
          <input
            ref={fileRef}
            type="file"
            accept=".toml,text/plain,application/toml"
            className="hidden"
            onChange={(e) => {
              const f = e.target.files?.[0];
              e.target.value = "";
              if (f) void importToml(f);
            }}
          />
        </div>
      </div>
    );
  }

  // 与 [agent] 的同名配置共用草稿，放弃修改、轮询刷新和保存都只走一条路径。
  const soul = state.doc.sections.find((s) => s.path === "agent")?.items.find((i) => i.path === "agent.soul_enabled");
  const soulEnabled = soul !== undefined && (drafts[soul.path] ?? baselineOf(soul)) === "true";

  return (
    <div className="flex h-full flex-col">
      <div className="min-h-0 flex-1 overflow-y-auto p-6 max-md:p-3">
        <div className="mb-2 flex items-center justify-between">
          <h1 className="text-base font-semibold text-gray-100">配置</h1>
          <div className="flex items-center gap-3">
            {android && (
              <>
                <button
                  onClick={() => fileRef.current?.click()}
                  disabled={importing || saving}
                  className="text-xs text-gray-500 transition hover:text-gray-300 disabled:opacity-50"
                >
                  {importing ? "导入中…" : "导入 rclaw.toml"}
                </button>
                <input
                  ref={fileRef}
                  type="file"
                  accept=".toml,text/plain,application/toml"
                  className="hidden"
                  onChange={(e) => {
                    const f = e.target.files?.[0];
                    e.target.value = "";
                    if (f) void importToml(f);
                  }}
                />
              </>
            )}
            <button
              onClick={() => setShowRaw((v) => !v)}
              className="text-xs text-gray-500 transition hover:text-gray-300"
            >
              {showRaw ? "收起原始文件" : "查看原始文件"}
            </button>
          </div>
        </div>
        <p className="mb-1 font-mono text-[10px] text-gray-600">{state.path}</p>
        <p className="mb-4 rounded-lg border border-[#2a2f3a] bg-[#141821] px-3 py-2 text-[11px] leading-relaxed text-gray-500">
          文档与默认值取自 rclaw.toml.example，逐键说明功能、取值含义与默认。
          点「保存」立即写入 rclaw.toml：注释/键序保真，先过结构与 provider 名校验，
          校验失败不落盘。运行中的 agent 在启动时加载配置，保存后需重启应用生效；
          web_search 的即时启停切换请用对话里的 /search 命令。
        </p>

        {android && <RecordingCard />}

        {state.doc.preamble.length > 0 && (
          <p className="mb-4 whitespace-pre-wrap text-[10px] text-gray-600">
            {state.doc.preamble.join("\n")}
          </p>
        )}

        {agentReady && soul && (
          <SoulCard
            enabled={soulEnabled}
            pending={pendingValue(soul, drafts) !== null}
            saving={saving || importing}
            onToggle={() => String(!soulEnabled) === baselineOf(soul)
              ? onResetDraft(soul.path)
              : onDraft(soul.path, soul.kind, String(!soulEnabled))}
          />
        )}

        {agentReady && <SkillOpsCard />}

        {/* 标题栏循环标语：界面偏好，不写 rclaw.toml */}
        <div className="mb-4 rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
          <h2 className="mb-1 text-sm font-medium text-gray-200">界面标语（标题栏循环显示）</h2>
          <p className="mb-2 text-[10px] text-gray-600">
            每行一条，窗口标题栏按「轮播周期」轮换；保存在界面偏好文件，不写入
            rclaw.toml。清空标语保存可恢复默认文案。
          </p>
          {sloganLoaded && (
            <>
              <textarea
                value={sloganDraft}
                onChange={(e) => {
                  setSloganDraft(e.target.value);
                  setSloganDirty(true);
                }}
                rows={5}
                spellCheck={false}
                className="w-full rounded-md border border-[#2a2f3a] bg-[#0f131b] px-2 py-1.5 font-mono text-xs leading-relaxed text-gray-200 focus:border-indigo-500/60 focus:outline-none"
              />
              <label className="mt-2 flex items-center gap-2 text-xs text-gray-400">
                轮播周期
                <input
                  type="number"
                  min={1}
                  max={3600}
                  value={intervalDraft}
                  onChange={(e) => {
                    setIntervalDraft(e.target.value);
                    setSloganDirty(true);
                  }}
                  className="w-20 rounded-md border border-[#2a2f3a] bg-[#0f131b] px-2 py-1 font-mono text-xs text-gray-200 focus:border-indigo-500/60 focus:outline-none"
                />
                秒（1-3600）
              </label>
              <div className="mt-2 flex items-center gap-3">
                <button
                  onClick={() => void saveSlogans()}
                  disabled={!sloganDirty}
                  className="rounded-lg bg-indigo-600 px-3 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:opacity-40"
                >
                  保存标语
                </button>
                {sloganDirty && (
                  <button
                    onClick={() => {
                      setSloganDraft(slogans.join("\n"));
                      setIntervalDraft(String(sloganInterval));
                      setSloganDirty(false);
                      setSloganMsg(null);
                    }}
                    className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-400 transition hover:text-gray-200"
                  >
                    还原
                  </button>
                )}
                {sloganMsg && (
                  <span className={sloganMsg === "已保存" ? "text-xs text-emerald-400" : "text-xs text-red-400"}>
                    {sloganMsg}
                  </span>
                )}
              </div>
            </>
          )}
        </div>

        {/* 工具权限模式：界面偏好，不写 rclaw.toml */}
        <div className="mb-4 rounded-xl border border-[#2a2f3a] bg-[#141821] p-4">
          <h2 className="mb-1 text-sm font-medium text-gray-200">工具权限模式</h2>
          <p className="mb-3 text-[10px] text-gray-600">
            控制 agent 的文件 / 命令工具在工作区（agent/ 目录）之外读写时的授权方式。
          </p>
          <div className="space-y-2">
            {(
              [
                {
                  value: "default" as PermissionMode,
                  title: "默认权限（推荐）",
                  desc: "文件与命令工具仅限工作区内；访问工作区之外的目录 / 文件时弹窗询问，需你确认授权。",
                },
                {
                  value: "full" as PermissionMode,
                  title: "完全访问",
                  desc: "agent 可读写电脑上任意目录与文档，无需确认。请仅在信任任务来源时开启。",
                },
              ] as const
            ).map((opt) => (
              <button
                key={opt.value}
                onClick={() => void changePermMode(opt.value)}
                className={`flex w-full items-start gap-2.5 rounded-lg border px-3 py-2.5 text-left transition ${
                  permMode === opt.value
                    ? "border-indigo-500/60 bg-indigo-500/10"
                    : "border-[#2a2f3a] hover:border-[#3a4150]"
                }`}
              >
                <span
                  className={`mt-0.5 flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-full border ${
                    permMode === opt.value ? "border-indigo-400" : "border-gray-600"
                  }`}
                >
                  {permMode === opt.value && (
                    <span className="h-1.5 w-1.5 rounded-full bg-indigo-400" />
                  )}
                </span>
                <span className="min-w-0">
                  <span className="block text-xs font-medium text-gray-200">{opt.title}</span>
                  <span className="mt-0.5 block text-[10px] leading-relaxed text-gray-500">
                    {opt.desc}
                  </span>
                </span>
              </button>
            ))}
          </div>
          {permMsg && (
            <p
              className={`mt-2 text-[10px] ${
                permMsg.startsWith("已保存") ? "text-emerald-400" : "text-red-400"
              }`}
            >
              {permMsg}
            </p>
          )}
        </div>

        {showRaw && (
          <pre className="mb-4 max-h-72 overflow-auto rounded-xl border border-[#2a2f3a] bg-[#0f131b] p-3 font-mono text-[10px] leading-relaxed text-gray-400">
            {state.raw || "（rclaw.toml 不存在或为空）"}
          </pre>
        )}

        <fieldset className="min-w-0 space-y-3" disabled={saving || importing}>
          {state.doc.sections.map((sec) => (
            <SectionCard
              key={sec.header + sec.path}
              section={sec}
              drafts={drafts}
              onDraft={onDraft}
              onResetDraft={onResetDraft}
              defaultOpen={!sec.example_only}
            />
          ))}
        </fieldset>
      </div>

      {dirtyCount > 0 && (
        <div className="flex items-center gap-3 border-t border-[#2a2f3a] bg-[#12151d] px-6 py-3">
          <span className="text-xs text-gray-400">{dirtyCount} 项待保存</span>
          <button
            onClick={() => void save()}
            disabled={saving || importing}
            className="rounded-lg bg-indigo-600 px-4 py-1.5 text-xs font-medium text-white transition hover:bg-indigo-500 disabled:opacity-50"
          >
            {saving ? "保存中…" : "保存到 rclaw.toml"}
          </button>
          <button
            disabled={saving || importing}
            onClick={() => { setDrafts({}); setSaveError(null); }}
            className="rounded-lg border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-400 transition hover:text-gray-200"
          >
            放弃修改
          </button>
          {error && <span className="min-w-0 flex-1 truncate text-xs text-red-400" title={error}>{error}</span>}
          {receipt && <span className="min-w-0 flex-1 truncate text-xs text-amber-300" title={receipt}>{receipt}</span>}
        </div>
      )}
      {dirtyCount === 0 && receipt && (
        <div className="border-t border-[#2a2f3a] bg-[#12151d] px-6 py-3 text-xs text-amber-300">
          {receipt}
        </div>
      )}
      {dirtyCount === 0 && error && (
        <div className="border-t border-[#2a2f3a] bg-[#12151d] px-6 py-3 text-xs text-red-400">
          {error}
        </div>
      )}
    </div>
  );
}
