import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type MouseEvent as ReactMouseEvent,
  type ReactNode,
} from "react";
import { api } from "../lib/api";
import { PanelRightIcon } from "./icons";
import { ActivityIcon, GearIcon } from "./NavIcons";

/** 标题栏右侧统一的图标按钮（主题切换 / 窗控三键）。 */
function BarButton({
  title,
  label,
  onClick,
  danger,
  children,
}: {
  title: string;
  label?: string;
  onClick: () => void;
  danger?: boolean;
  children: ReactNode;
}) {
  return (
    <button
      title={title}
      aria-label={label ?? title}
      onClick={onClick}
      className={`flex h-full w-11 items-center justify-center text-gray-400 transition hover:text-gray-200 ${
        danger ? "hover:bg-red-600 hover:text-white" : "hover:bg-[#1a1f29]"
      }`}
    >
      {children}
    </button>
  );
}

const icon = {
  width: 16,
  height: 16,
  viewBox: "0 0 16 16",
  fill: "none",
  stroke: "currentColor",
  strokeWidth: 1.3,
  strokeLinecap: "round",
  strokeLinejoin: "round",
} as const;

/** 自绘标题栏（窗口 decorations: false）：左侧轮播标语，右侧任务面板开关 + 主题切换 + 窗控三键。
 * 整条空白处可拖拽移动；双击最大化用 mousedown 时间差判定——start_dragging
 * 进入系统原生移动循环后 webview 收不到 dblclick 事件。 */
export default function TitleBar({
  title,
  taskPanelOpen,
  activityCount,
  activityPulse,
  activityHint,
  onOpenActivity,
  onOpenSettings,
  syncPending,
  onToggleTaskPanel,
}: {
  title: string;
  taskPanelOpen: boolean;
  activityCount: number;
  activityHint?: string;
  onOpenSettings?: () => void;
  syncPending?: number;
  activityPulse: boolean;
  onOpenActivity: () => void;
  onToggleTaskPanel?: () => void;
}) {
  const [maximized, setMaximized] = useState(false);
  const [browserOpen, setBrowserOpen] = useState(false);
  const lastPress = useRef(0);

  // 浏览器快捷按钮：切到可见模式立即拉起真实浏览器窗口（与助手共用会话，
  // 手动上网 + agent 驱动同一实例）；再点切回无头（窗口关闭）。
  const toggleBrowser = useCallback(() => {
    void api
      .browserToggleVisible()
      .then(setBrowserOpen)
      .catch(() => {});
  }, []);

  // 最大化状态：启动查一次；窗口尺寸变化（含贴边分屏 / 双击标题栏）后重查。
  useEffect(() => {
    let timer: number | undefined;
    const sync = () => void api.windowMaximized().then(setMaximized).catch(() => {});
    sync();
    const onResize = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(sync, 200);
    };
    window.addEventListener("resize", onResize);
    return () => {
      window.removeEventListener("resize", onResize);
      window.clearTimeout(timer);
    };
  }, []);

  const onBarMouseDown = useCallback((e: ReactMouseEvent) => {
    if (e.button !== 0 || (e.target as HTMLElement).closest("button")) return;
    const now = Date.now();
    if (now - lastPress.current < 450) {
      lastPress.current = 0;
      void api.windowToggleMaximize().then(setMaximized).catch(() => {});
      return;
    }
    lastPress.current = now;
    void api.windowStartDrag().catch(() => {});
  }, []);

  const toggleMax = useCallback(() => {
    void api.windowToggleMaximize().then(setMaximized).catch(() => {});
  }, []);

  return (
    <div
      data-rclaw-chrome
      onMouseDown={onBarMouseDown}
      className="topbar-bg flex h-9 shrink-0 cursor-default select-none items-center border-b border-[#2a2f3a] bg-[#12151d]"
    >
      <span className="min-w-0 flex-1 truncate pl-4 text-xs text-gray-400" title={title}>
        {title}
      </span>
      <div className="flex h-full items-center">
        <BarButton
          title={
            activityHint ||
            (activityCount > 0
              ? `活动：${activityCount} 个执行进行中`
              : "活动（任务概览 / Agent 执行）")
          }
          onClick={onOpenActivity}
        >
          <span className="relative flex items-center">
            <ActivityIcon />
            {activityCount > 0 && (
              <span
                className={`absolute -right-1.5 -top-1 min-w-3 rounded-full bg-amber-400 px-0.5 text-[9px] leading-3 text-black ${
                  activityPulse ? "animate-pulse" : ""
                }`}
              >
                {activityCount}
              </span>
            )}
          </span>
        </BarButton>
        {onOpenSettings && (
          <BarButton
            title={
              syncPending && syncPending > 0
                ? `设置（Ctrl+,）；${syncPending} 件多端同步事项待处理`
                : "设置（Ctrl+,）"
            }
            label={
              syncPending && syncPending > 0
                ? `设置，${syncPending} 件多端同步事项待处理`
                : "设置"
            }
            onClick={onOpenSettings}
          >
            <span className="relative flex items-center">
              <GearIcon />
              {syncPending !== undefined && syncPending > 0 && (
                <span
                  aria-hidden="true"
                  className="absolute -right-2 -top-1 min-w-3 rounded-full bg-amber-400 px-0.5 text-[9px] leading-3 text-black"
                >
                  {syncPending}
                </span>
              )}
            </span>
          </BarButton>
        )}
        {onToggleTaskPanel && (
          <BarButton title={taskPanelOpen ? "收起任务面板" : "展开任务面板"} onClick={onToggleTaskPanel}>
            <PanelRightIcon active={taskPanelOpen} />
          </BarButton>
        )}

        {/* 浏览器快捷入口：窗控按钮左侧（最大/最小化左边）。地球图标点亮 =
            可见浏览器窗口已开启（用户可像 Firefox 一样上网，与助手共享会话）。 */}
        <BarButton
          title={browserOpen ? "关闭浏览器窗口（切回无头）" : "打开浏览器窗口（与助手共用）"}
          onClick={toggleBrowser}
        >
          <svg {...icon} strokeWidth={browserOpen ? 1.9 : 1.3}>
            <circle cx="8" cy="8" r="6.2" />
            <path d="M1.8 8h12.4M8 1.8c1.9 1.7 2.9 3.8 2.9 6.2S9.9 12.5 8 14.2C6.1 12.5 5.1 10.4 5.1 8S6.1 3.5 8 1.8z" />
          </svg>
        </BarButton>
        <BarButton title="最小化" onClick={() => void api.windowMinimize().catch(() => {})}>
          <svg {...icon}>
            <path d="M3.5 8h9" />
          </svg>
        </BarButton>
        <BarButton title={maximized ? "还原" : "最大化"} onClick={toggleMax}>
          {maximized ? (
            <svg {...icon}>
              <rect x="3" y="5.5" width="7.5" height="7.5" rx="1" />
              <path d="M5.5 3h7.5v7.5" />
            </svg>
          ) : (
            <svg {...icon}>
              <rect x="3.5" y="3.5" width="9" height="9" rx="1" />
            </svg>
          )}
        </BarButton>
        <BarButton
          danger
          title="关闭（隐藏到托盘）"
          onClick={() => void api.windowClose().catch(() => {})}
        >
          <svg {...icon}>
            <path d="M4.2 4.2l7.6 7.6M11.8 4.2l-7.6 7.6" />
          </svg>
        </BarButton>
      </div>
    </div>
  );
}
