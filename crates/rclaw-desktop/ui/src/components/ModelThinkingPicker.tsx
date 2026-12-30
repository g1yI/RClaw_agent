import React, { useEffect, useLayoutEffect, useRef, useState } from "react";

import { useBackClose } from "../lib/backNav";
import { api, type LlmState, type ModelOption } from "../lib/api";

/** 免费模型的厂商分组：智谱两站（清言 glm-web / 国际版 Z.ai zai-web）
 * 同归一个「智谱」组（r3 评审 P1-1，用户口径「智谱的都在智谱里面」）；
 * 其余厂商按 vendor id 自组，组名取模型 label 的「 · 」前缀。 */
const VENDOR_GROUP: Record<string, { key: string; name: string }> = {
  "glm-web": { key: "zhipu", name: "智谱" },
  "zai-web": { key: "zhipu", name: "智谱" },
};

/** 档位短标签：窄屏底栏只放 1 个汉字，完整文案进无障碍标签。
 * 与 thinking.rs 的展示名一一对应（medium/xhigh 由 MiniMax 目录发布，
 * 2026-12-05：缺 medium 会把「中」显示成「默认」）。 */
function shortEffort(value: string | null): string {
  switch (value) {
    case "disabled":
    case "off":
    case "none":
      return "关";
    case "enabled":
      return "开";
    case "low":
      return "低";
    case "medium":
      return "中";
    case "high":
      return "高";
    case "xhigh":
      return "极";
    case "max":
      return "最";
    default:
      return "默认";
  }
}

/**
 * 模型短名：底部按钮在安卓窄屏要同时容纳模型 + 档位，`deepseek-flash` 太长。
 * 完整名称仍在菜单、title 与 aria-label 里。
 */
function shortModelLabel(model: string): string {
  switch (model) {
    case "glm-5.3-flash":
      return "GLM-5.3F";
    case "glm-5.4":
      return "GLM-5.4";
    case "deepseek-flash":
      return "dp-flash";
    case "qwen4-max":
      return "Qwen4M";
    case "qwen3.8-omni-flash":
      return "Qwen3.8O";
    case "qwen3.8-flash":
      return "Qwen3.8F";
    case "kimi-k3.2-flash":
      return "k3.2F";
    case "kimi-k3.1-pro":
      return "k3.1pro";
    case "kimi-k3":
      return "k3";
    case "hy4-flash":
      return "hy4.1F";
    case "hy4":
    case "hy3":
      return model;
    default:
      return model.startsWith("deepseek-")
        ? `dp-${model.slice("deepseek-".length)}`
        : model;
  }
}

/**
 * 会话页「模型 + 思考强度」合并控件（参考 ZCode 的底部模型选择）。
 *
 * - 一个按钮同时显示当前模型与思考档位，点开先选模型、再选该模型的思考强度；
 *   底栏空间紧张时不额外占位（合并成一个控件）。
 * - 选项/可选性完全由后端 `chat_llm_state` 给出（按 live provider 能力族 + 精确模型），
 *   前端不自己按模型名猜。
 * - 提交带 expected provider/model：菜单打开后模型被另一窗口切走时，后端拒绝旧档位。
 * - 桌面挂在「收放思考块」按钮右侧，安卓挂在轮次跳转按钮右侧（由 Chat 决定位置）。
 */
export default function ModelThinkingPicker({
  state,
  busy,
  compact = true,
  dense = false,
  suspended = false,
  onModelSelect,
  onThinkingSelect,
  onWebSearch,
  onWebLogin,
  onGlmPhoneLogin,
  onWebClear,
  onOpen,
}: {
  state: LlmState;
  busy?: boolean;
  /** 安卓窄屏显示缩写；桌面有空间，显示完整模型名与思考强度名。 */
  compact?: boolean;
  /** 桌面输入框底栏收紧形态（32px 高）；其它位置保持 40px。 */
  dense?: boolean;
  /** 前景覆盖层打开：收起菜单并注销返回注册（App 统一调度返回）。 */
  suspended?: boolean;
  onModelSelect: (model: string, expected: LlmState) => Promise<void>;
  onThinkingSelect: (value: string, expected: LlmState) => Promise<void>;
  /** 网页模型使用厂商搜索，付费模型使用已配置的搜索工具。 */
  onWebSearch?: (enabled: boolean, expected: LlmState) => Promise<void>;
  /** 未登录的免费模型：打开全自动登录窗口。 */
  onWebLogin?: (vendor: string, label: string) => void;
  /** 清言手机号登录弹窗（方案 B；智谱组内入口）。 */
  onGlmPhoneLogin?: () => void;
  /** 免费模型：刷新该厂商模型目录。 */
  /** 免费模型：清除已保存凭据（换账号/失效重登）。 */
  onWebClear?: (vendor: string, label: string) => Promise<void>;
  onOpen?: () => void;
}) {
  const [entrySupport, setEntrySupport] = useState<Record<string, boolean>>({});
  // C2 入口可用性：先订阅就绪事件、再拉当前快照（避免事件在 listener 生效前发出
  // 造成漏刷新），并用请求序号保证只有最新一次读取可以写 UI（R15 P2-03）。
  useEffect(() => {
    if (!state.model.models.some((option) => option.tier === "free")) return;
    let cancelled = false;
    let requestSeq = 0;
    let dispose: (() => void) | undefined;
    const refresh = () => {
      const seq = ++requestSeq;
      void api
        .webVendors()
        .then((list) => {
          // 只接受**最新发起**的那次请求：撤销触发的更新若已发起但失败/未返回，
          // 更早的响应也不能把旧可用性写回 UI（R17 P2-01）。
          if (cancelled || seq !== requestSeq) return;
          setEntrySupport(
            Object.fromEntries(
              list.map((vendor) => [vendor.id, vendor.entry_supported !== false]),
            ),
          );
        })
        .catch(() => undefined);
    };
    void api
      .onC2EntryReady(() => {
        if (!cancelled) refresh();
      })
      .then((unlisten) => {
        if (cancelled) {
          unlisten();
          return;
        }
        dispose = unlisten;
        // 订阅完成后再拉一次：事件若已先到，以这次快照为准；否则覆盖启动期读取。
        refresh();
      })
      .catch(() => {
        // 事件通道不可用（极旧宿主）：至少拉一次当前快照。
        refresh();
      });
    return () => {
      cancelled = true;
      dispose?.();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [state.model.models.some((option) => option.tier === "free")]);
  const [open, setOpen] = useState(false);
  const [pending, setPending] = useState(false);
  // 免费网页模型按厂商折叠分组（2026-12-05 用户要求）：默认全部收起，
  // 点厂商行展开；菜单关闭即重置——每次打开都是全收起。
  const [expandedVendors, setExpandedVendors] = useState<Set<string>>(new Set());
  useEffect(() => {
    if (!open) setExpandedVendors(new Set());
  }, [open]);
  const [pos, setPos] = useState<{
    left: number;
    top?: number;
    bottom?: number;
    width: number;
    maxHeight: number;
  } | null>(null);
  const rootRef = useRef<HTMLDivElement>(null);
  useBackClose(open && !suspended, () => setOpen(false));
  useEffect(() => {
    if (suspended) setOpen(false);
  }, [suspended]);

  // 菜单固定在视口内：与按钮右缘对齐、向左展开；窄屏收窄。上方空间不足时
  // 改向下展开；两侧都紧张时按可用空间限高（菜单自身滚动）。监听 window 与
  // visualViewport（安卓软键盘只改后者）。
  useLayoutEffect(() => {
    if (!open) return;
    const update = () => {
      const rect = rootRef.current?.getBoundingClientRect();
      if (!rect) return;
      const vv = window.visualViewport;
      const viewportLeft = vv?.offsetLeft ?? 0;
      const viewportTop = vv?.offsetTop ?? 0;
      const viewportWidth = vv?.width ?? window.innerWidth;
      const viewportHeight = vv?.height ?? window.innerHeight;
      const width = Math.max(0, Math.min(256, viewportWidth - 16));
      // 锚点与可视视口求交：锚点完全不可见（或被软键盘压到屏外）时不再按
      // 锚点坐标推算方向，直接隐藏；监听器会在锚点重新可见时恢复。
      const anchorVisible =
        rect.bottom > viewportTop &&
        rect.top < viewportTop + viewportHeight &&
        rect.right > viewportLeft &&
        rect.left < viewportLeft + viewportWidth;
      if (!anchorVisible || width < 80) {
        setPos({
          left: viewportLeft + 8,
          top: viewportTop + 8,
          width,
          maxHeight: 0,
        });
        return;
      }
      const left = Math.min(
        Math.max(viewportLeft + 8, rect.right - width),
        Math.max(viewportLeft + 8, viewportLeft + viewportWidth - width - 8),
      );
      const above = rect.top - viewportTop - 12;
      const below = viewportTop + viewportHeight - rect.bottom - 12;
      const openUp = above >= below;
      const maxHeight = Math.max(
        0,
        Math.min(viewportHeight * 0.7, openUp ? above : below),
      );
      if (openUp) {
        setPos({ left, bottom: window.innerHeight - rect.top + 8, width, maxHeight });
      } else {
        setPos({ left, top: rect.bottom + 8, width, maxHeight });
      }
    };
    update();
    const vv = window.visualViewport;
    window.addEventListener("resize", update);
    window.addEventListener("scroll", update, true);
    vv?.addEventListener("resize", update);
    vv?.addEventListener("scroll", update);
    return () => {
      window.removeEventListener("resize", update);
      window.removeEventListener("scroll", update, true);
      vv?.removeEventListener("resize", update);
      vv?.removeEventListener("scroll", update);
    };
    // dense 改变按钮尺寸：跨 compact 断点时重算锚点，避免菜单压住触发器。
  }, [open, dense]);

  // 会话进入忙碌时关掉菜单：进行中的 turn 已冻结旧 provider，此时提交只会让用户
  // 误以为本 turn 生效。
  useEffect(() => {
    if (busy) setOpen(false);
  }, [busy]);

  // 点击菜单/按钮之外的任何位置关闭（参考 ZCode）：菜单内部连点模型/档位不关闭，
  // 方便连续调整；只有落到会话页面其它地方才收起。pointerdown 覆盖鼠标与触屏。
  useEffect(() => {
    if (!open) return;
    const onPointerDown = (event: PointerEvent) => {
      const root = rootRef.current;
      if (!root || !(event.target instanceof Node) || root.contains(event.target)) {
        return;
      }
      setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    return () => document.removeEventListener("pointerdown", onPointerDown, true);
  }, [open]);

  if (!state.model.supported) return null;

  // 手填 Kimi Code 短 ID 时匹配同一行，提交仍用原始 state 校验当前模型。
  const selectedId =
    state.model.model === "k3.2-flash" ? "kimi-k3.2-flash" : state.model.model;
  const currentModel =
    state.model.models.find((option) => option.model === selectedId) ?? null;
  const fullModelLabel = currentModel?.label ?? state.model.model;
  const displayModelLabel = compact
    ? shortModelLabel(selectedId)
    : fullModelLabel;
  const unavailableReason = state.model.unavailable_reason ?? null;
  const reasonLabel =
    unavailableReason === "disabled"
      ? "已关闭"
      : unavailableReason === "model_removed"
        ? "已下架"
        : unavailableReason === "needs_login"
          ? "需登录"
          : unavailableReason === "invalid_selection"
            ? "无效选择"
            : "";
  const effortLabel = state.thinking.supported
    ? (state.thinking.options.find((option) => option.value === state.thinking.current)
        ?.label ?? "默认")
    : "";
  const effortOptions = state.thinking.supported ? state.thinking.options : [];
  // 「默认（跟随厂商）」项的渲染与选中判定（r2/r3 评审 P2-1）：仅免费模型；
  // 目录默认档未被档位行列出时必须提供（唯一恢复路径）；当前档等于默认档
  // （含未选档=null）即视为已选中，防重复提交。
  const defaultThinking = currentModel?.default_thinking ?? null;
  const defaultRenderedAsLevel =
    defaultThinking != null &&
    effortOptions.some((option) => option.value === defaultThinking);
  const showDefaultItem =
    currentModel?.tier === "free" &&
    effortOptions.length > 0 &&
    (defaultThinking == null || !defaultRenderedAsLevel);
  const defaultItemSelected =
    defaultThinking != null
      ? state.thinking.current === defaultThinking
      : state.thinking.current == null;
  // 清言账号入口（方案 B）：已登录 app 手机号账号＝更换账号/退出账号；
  // 否则＝手机号登录，游客可直接聊。
  const glmOption = state.model.models.find((option) => option.vendor === "glm-web");
  const glmAppAccount = glmOption?.app_account === true;
  const glmCredential = glmOption?.credential_present === true;

  // 模型行渲染（付费/免费共用；免费行带徽章/登录态/凭据管理）。
  const renderModelRow = (option: ModelOption, tier: "paid" | "free") => {
    // 同步来的账户在本机失效时，允许用户重新选择同名模型，使用本机可用账户。
    const selected = option.model === selectedId && unavailableReason !== "invalid_selection";
    // 清言游客可聊（方案 B）：glm-web 的模型行不被 needs_login 禁用。
    const needsLogin =
      tier === "free" &&
      option.login_state === "needs_login" &&
      option.vendor !== "glm-web";
    return (
      <div
        key={option.model}
        className={`flex w-full items-center justify-between gap-2 px-3 py-2 transition ${
          selected
            ? "bg-indigo-500/10 text-indigo-200"
            : "text-gray-300 hover:bg-[#1a2030] hover:text-gray-100"
        }`}
      >
        <button
          type="button"
          role="menuitemradio"
          aria-checked={selected}
          disabled={busy || pending || needsLogin}
          onClick={async () => {
            if (selected) return;
            setPending(true);
            try {
              await onModelSelect(option.model, state);
            } finally {
              setPending(false);
            }
          }}
          className="flex min-w-0 flex-1 items-center gap-2 text-left disabled:opacity-60"
        >
          {tier === "free" && (
            <span
              className="flex h-5 w-5 shrink-0 items-center justify-center rounded-full text-[10px] font-semibold text-white"
              style={{
                backgroundColor: option.color || "#4c6ef5",
              }}
              aria-hidden="true"
            >
              {option.badge || "F"}
            </span>
          )}
          <span className="min-w-0">
            <span className="block truncate text-sm">{option.label}</span>
            <span
              className="block truncate text-[10px] text-gray-500"
              title={
                tier === "free" && option.catalog_stale
                  ? "该厂商的模型列表尚未从官网更新成功；当前显示上次成功获取的列表或内置列表"
                  : undefined
              }
            >
              {tier === "free"
                ? option.catalog_stale
                  ? "模型列表未刷新"
                  : option.supports_search
                    ? "可联网"
                    : option.model
                : option.model}
            </span>
          </span>
        </button>
        {needsLogin && option.vendor !== "glm-web" ? (
          <button
            type="button"
            disabled={
              busy || entrySupport[option.vendor || option.provider] === false
            }
            title={
              entrySupport[option.vendor || option.provider] === false
                ? "当前运行环境无法强制禁止子帧，凭据录入已禁用"
                : undefined
            }
            onClick={() =>
              onWebLogin?.(option.vendor || option.provider, option.label)
            }
            className="shrink-0 rounded-md border border-indigo-400/40 px-2 py-0.5 text-[11px] text-indigo-200 hover:bg-indigo-500/10"
          >
            登录
          </button>
        ) : selected && tier === "free" && option.vendor !== "glm-web" ? (
          <span className="flex shrink-0 items-center gap-1.5">
            <button
              type="button"
              disabled={busy}
              onClick={() =>
                onWebLogin?.(option.vendor || option.provider, option.label)
              }
              className="rounded border border-[#2a2f3a] px-1.5 py-0.5 text-[10px] text-gray-400 hover:bg-[#1a2030]"
            >
              重登
            </button>
            <button
              type="button"
              disabled={busy || pending}
              onClick={async () => {
                if (
                  !window.confirm(
                    `清除 ${option.label} 的本地登录凭据？下次使用需要重新登录。`,
                  )
                ) {
                  return;
                }
                setPending(true);
                try {
                  await onWebClear?.(
                    option.vendor || option.provider,
                    option.label,
                  );
                } finally {
                  setPending(false);
                }
              }}
              className="rounded border border-[#2a2f3a] px-1.5 py-0.5 text-[10px] text-red-300 hover:bg-red-500/10"
            >
              清除
            </button>
            <span aria-hidden="true">✓</span>
          </span>
        ) : (
          selected && <span aria-hidden="true">✓</span>
        )}
      </div>
    );
  };

  return (
    <div ref={rootRef} className="relative min-w-0">
      <button
        type="button"
        onClick={() => {
          // 打开后点按钮本身不再收起（与文档一致：外点 / 返回键 / busy 才关闭）。
          if (!open) {
            onOpen?.();
            setOpen(true);
          }
        }}
        disabled={busy}
        title={`模型与思考强度：${fullModelLabel}${effortLabel ? ` · ${effortLabel}` : ""}${reasonLabel ? ` · ${reasonLabel}` : ""}`}
        aria-label={`模型 ${fullModelLabel}${effortLabel ? `，思考强度 ${effortLabel}` : ""}`}
        aria-haspopup="menu"
        aria-expanded={open}
        className={`flex w-full ${dense ? "h-8" : "h-10"} items-center gap-1 rounded-lg px-1.5 text-[10px] text-gray-400 transition hover:bg-[#1a2030] hover:text-indigo-300 disabled:opacity-70 ${
          compact ? "max-w-[110px]" : "max-w-[260px]"
        }`}
      >
        <span className="min-w-0 truncate">{displayModelLabel}</span>
        {reasonLabel && (
          <span className="model-warning shrink-0 rounded bg-[#3a2a2a] px-1 py-0.5 text-[10px] leading-none text-amber-300">
            {reasonLabel}
          </span>
        )}
        {effortLabel && (
          <span className="model-effort shrink-0 rounded bg-[#232937] px-1 py-0.5 text-[10px] leading-none text-gray-300">
            {compact ? shortEffort(state.thinking.current) : effortLabel}
          </span>
        )}
      </button>
      {open && !suspended && pos !== null && pos.maxHeight >= 24 && pos.width >= 80 && (
        <div
          role="menu"
          aria-label="模型与思考强度"
          style={
            pos
              ? {
                  position: "fixed",
                  left: pos.left,
                  top: pos.top,
                  bottom: pos.bottom,
                  width: pos.width,
                  maxHeight: pos.maxHeight,
                }
              : {
                  position: "fixed",
                  left: 8,
                  bottom: 56,
                  width: Math.min(256, window.innerWidth - 16),
                  maxHeight: window.innerHeight * 0.7,
                }
          }
          className="z-50 overflow-y-auto rounded-xl border border-[#2a2f3a] bg-[#161a22] py-1 shadow-2xl"
        >
          {(
            [
              ["paid", "模型"],
              ["free", "免费网页模型"],
            ] as const
          ).map(([tier, title]) => {
            const options = state.model.models.filter(
              (option) => (option.tier || "paid") === tier,
            );
            if (options.length === 0) return null;
            return (
              <div key={tier}>
                <div className="flex items-center justify-between px-3 py-1 text-[10px] uppercase tracking-wide text-gray-500">
                  <span>{title}</span>
                </div>
                {tier === "paid" ? (
                  options.map((option) => renderModelRow(option, tier))
                ) : (() => {
                  // 按厂商分组折叠（2026-12-05 用户要求）：默认收起，点厂商
                  // 行展开；组内模型行与原平面列表一致。组序 = 后端目录顺序。
                  const groups: {
                    key: string;
                    name: string;
                    options: typeof options;
                  }[] = [];
                  for (const option of options) {
                    const vendorId = option.vendor || option.model;
                    const brand = VENDOR_GROUP[vendorId];
                    const key = brand?.key ?? vendorId;
                    const name =
                      brand?.name ??
                      (option.label.split(" · ")[0] || key);
                    let group = groups.find((g) => g.key === key);
                    if (!group) {
                      group = { key, name, options: [] };
                      groups.push(group);
                    }
                    group.options.push(option);
                  }
                  return groups.map((group) => {
                    const expanded = expandedVendors.has(group.key);
                    return (
                      <div key={group.key}>
                        <button
                          type="button"
                          aria-expanded={expanded}
                          onClick={() =>
                            setExpandedVendors((current) => {
                              const next = new Set(current);
                              if (next.has(group.key)) {
                                next.delete(group.key);
                              } else {
                                next.add(group.key);
                              }
                              return next;
                            })
                          }
                          className="flex w-full items-center gap-1.5 px-3 py-2 text-left text-[13px] text-gray-300 transition hover:bg-[#1a2030] hover:text-gray-100"
                        >
                          <span
                            className="w-3 shrink-0 text-[10px] text-gray-500"
                            aria-hidden="true"
                          >
                            {expanded ? "▾" : "▸"}
                          </span>
                          <span className="min-w-0 flex-1 truncate">
                            {group.name}
                          </span>
                          <span className="shrink-0 text-[10px] text-gray-500">
                            {group.options.length}
                          </span>
                        </button>
                        {expanded && group.key === "zhipu" && onGlmPhoneLogin && (
                          <div className="flex w-full items-center justify-between gap-2 px-3 py-2">
                            <button
                              type="button"
                              disabled={
                                busy ||
                                pending ||
                                entrySupport["glm-web"] === false
                              }
                              title={
                                entrySupport["glm-web"] === false
                                  ? "当前运行环境无法强制禁止子帧，凭据录入已禁用"
                                  : undefined
                              }
                              onClick={() => onGlmPhoneLogin()}
                              className="flex min-w-0 flex-1 items-center gap-2 text-left text-[13px] text-gray-300 transition hover:bg-[#1a2030] hover:text-gray-100 disabled:opacity-60"
                            >
                              <span className="min-w-0 flex-1 truncate">
                                {glmAppAccount ? "清言 · 更换账号" : "清言 · 手机号登录"}
                              </span>
                              <span className="shrink-0 text-[10px] text-gray-500">
                                {glmAppAccount ? "已登录" : "游客可聊"}
                              </span>
                            </button>
                            {/* 清言的凭据管理只在这里（模型行不再带登录/清除）：
                                已登录 app 账号＝退出账号；残留的旧登录数据＝清除。 */}
                            {glmCredential && (
                              <button
                                type="button"
                                disabled={busy || pending}
                                onClick={async () => {
                                  if (
                                    !window.confirm(
                                      glmAppAccount
                                        ? "退出清言账号？退出后按游客身份聊天。"
                                        : "清除清言的本地登录数据？",
                                    )
                                  ) {
                                    return;
                                  }
                                  setPending(true);
                                  try {
                                    await onWebClear?.("glm-web", "清言");
                                  } finally {
                                    setPending(false);
                                  }
                                }}
                                className="shrink-0 rounded border border-[#2a2f3a] px-1.5 py-0.5 text-[10px] text-red-300 hover:bg-red-500/10 disabled:opacity-60"
                              >
                                {glmAppAccount ? "退出账号" : "清除登录数据"}
                              </button>
                            )}
                          </div>
                        )}
                        {expanded &&
                          group.options.map((option) =>
                            renderModelRow(option, tier),
                          )}
                      </div>
                    );
                  });
                })()}
              </div>
            );
          })}
          {(effortOptions.length > 1 || showDefaultItem) && (
            <>
              <div className="my-1 border-t border-[#252b36]" />
              <div className="px-3 py-1 text-[10px] uppercase tracking-wide text-gray-500">
                思考强度
              </div>
              {/* 免费模型的「默认」恢复项：清空显式档位回到厂商默认（后端
                  default 语义 = default_thinking）。仅当该默认档**没有**对应
                  的已渲染档位行时才渲染——默认在档位行里的（DeepSeek 标准
                  =high 在 [关,高] 里），点那一行就是恢复默认，独立项只会
                  重复提交且永远不呈现选中（r2 评审 P2-1）；默认档未被目录
                  列出的（Kimi 组合边界，r3 评审 P2-1）必须保留这个入口，
                  否则没有恢复路径。选中态同时识别「当前=默认档」。 */}
              {showDefaultItem && (
                <button
                  type="button"
                  role="menuitemradio"
                  aria-checked={defaultItemSelected}
                  disabled={busy || pending}
                  onClick={async () => {
                    if (defaultItemSelected) return;
                    setPending(true);
                    try {
                      await onThinkingSelect("default", state);
                    } finally {
                      setPending(false);
                    }
                  }}
                  className={`flex w-full items-center justify-between px-3 py-2 text-left text-sm transition ${
                    defaultItemSelected
                      ? "bg-indigo-500/10 text-indigo-200"
                      : "text-gray-300 hover:bg-[#1a2030] hover:text-gray-100"
                  } disabled:opacity-50`}
                >
                  <span>默认（跟随厂商）</span>
                  {defaultItemSelected && <span aria-hidden="true">✓</span>}
                </button>
              )}
              {effortOptions.map((option) => {
                const selected = option.value === state.thinking.current;
                return (
                  <button
                    key={option.value}
                    type="button"
                    role="menuitemradio"
                    aria-checked={selected}
                    disabled={busy || pending}
                    onClick={async () => {
                      if (selected) return;
                      setPending(true);
                      try {
                        // 选择后菜单保持打开：用户可继续调档位，点页面其它地方关闭。
                        await onThinkingSelect(option.value, state);
                      } finally {
                        setPending(false);
                      }
                    }}
                    className={`flex w-full items-center justify-between px-3 py-2 text-left text-sm transition ${
                      selected
                        ? "bg-indigo-500/10 text-indigo-200"
                        : "text-gray-300 hover:bg-[#1a2030] hover:text-gray-100"
                    } disabled:opacity-50`}
                  >
                    <span>{option.label}</span>
                    {selected && <span aria-hidden="true">✓</span>}
                  </button>
                );
              })}
            </>
          )}
          {state.search?.supported && (
            <>
              <div className="my-1 border-t border-[#252b36]" />
              <button
                type="button"
                role="menuitemcheckbox"
                aria-checked={state.search.current}
                disabled={busy || pending}
                onClick={async () => {
                  setPending(true);
                  try {
                    await onWebSearch?.(!state.search?.current, state);
                  } finally {
                    setPending(false);
                  }
                }}
                className="flex w-full items-center justify-between px-3 py-2 text-left text-sm text-gray-300 transition hover:bg-[#1a2030] hover:text-gray-100 disabled:opacity-50"
              >
                <span>联网搜索</span>
                <span aria-hidden="true">
                  {state.search.current ? "✓" : "—"}
                </span>
              </button>
            </>
          )}
        </div>
      )}
    </div>
  );
}
