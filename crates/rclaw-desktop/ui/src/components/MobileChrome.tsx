import type { ReactNode } from "react";

import { ActivityIcon, ChatsIcon, GearIcon } from "./NavIcons";
import ScrollingTitle from "./ScrollingTitle";

/** 移动端顶栏：会话列表入口 + 标题 + 活动 + 设置。
 * Android 无自绘窗控（系统提供返回/主页），标题栏不可拖拽移动窗口。 */
export default function MobileTopBar({
  title,
  titleScroll,
  activityCount,
  activityPulse,
  activityHint,
  syncPending,
  onOpenDrawer,
  onOpenActivity,
  onOpenSettings,
}: {
  title: string;
  /** 长标题是否滚动显示（设置 → 通用与外观）。 */
  titleScroll: boolean;
  activityCount: number;
  activityPulse: boolean;
  activityHint?: string;
  syncPending?: number;
  onOpenDrawer: () => void;
  onOpenActivity: () => void;
  onOpenSettings: () => void;
}) {
  return (
    <div
      data-rclaw-chrome
      className="topbar-bg flex min-h-12 shrink-0 items-center gap-0.5 border-b border-[#2a2f3a] bg-[#12151d] pl-1 pr-1.5"
      style={{ paddingTop: "env(safe-area-inset-top)" }}
    >
      <button
        onClick={onOpenDrawer}
        title="打开会话列表"
        aria-label="打开会话列表"
        className="flex h-11 w-11 items-center justify-center rounded-full text-gray-300 transition active:bg-[#1a1f29]"
      >
        <ChatsIcon />
      </button>
      {/* 品牌图标不放在顶栏（用户偏好）：桌面 TitleBar 不受影响 */}
      {/* 左右留白放在外层：ScrollingTitle 用节点 clientWidth 量可滚动宽度，padding 若在
          它自己身上会被算进「可见宽度」，轻微溢出就不滚、滚到终点也差一截。 */}
      <div className="min-w-0 flex-1 px-1.5">
        <ScrollingTitle
          text={title}
          enabled={titleScroll}
          className="text-[14px] font-medium text-gray-200"
        />
      </div>
      <button
        onClick={onOpenActivity}
        title={activityHint || "活动"}
        aria-label={activityHint || "活动"}
        className="relative flex h-11 w-11 items-center justify-center rounded-full text-gray-400 transition active:bg-[#1a1f29]"
      >
        <ActivityIcon />
        {activityCount > 0 && (
          <span
            className={`absolute right-1 top-1 min-w-3.5 rounded-full bg-amber-400 px-1 text-[9px] leading-[14px] text-black ${
              activityPulse ? "animate-pulse" : ""
            }`}
          >
            {activityCount}
          </span>
        )}
      </button>
      <button
        onClick={onOpenSettings}
        title={syncPending && syncPending > 0 ? `设置（${syncPending} 件多端同步事项待处理）` : "设置"}
        aria-label={
          syncPending && syncPending > 0 ? `设置，${syncPending} 件多端同步事项待处理` : "设置"
        }
        className="flex h-11 w-11 items-center justify-center rounded-full text-gray-400 transition active:bg-[#1a1f29]"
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
      </button>
    </div>
  );
}

/** 抽屉遮罩。 */
export function DrawerScrim({ onClose }: { onClose: () => void }) {
  return (
    <div
      className="fixed bottom-0 left-0 right-0 top-0 z-40 bg-black/60"
      style={{ top: "env(safe-area-inset-top)" }}
      onClick={onClose}
    />
  );
}

/** 移动端抽屉容器：左侧滑入，覆盖在主区之上。 */
export function Drawer({ children }: { children: ReactNode }) {
  return (
    <div
      className="sidebar-bg fixed inset-y-0 left-0 z-50 flex w-[17rem] max-w-[85vw] flex-col border-r border-[#2a2f3a] bg-[#12151d] shadow-2xl"
      style={{ paddingTop: "env(safe-area-inset-top)" }}
    >
      {children}
    </div>
  );
}
