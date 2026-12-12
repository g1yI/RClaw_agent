/** 设置›项目管理（docs/projects-sidebar-design.md §5.7，「管理项目…」落点）。
 *
 * 最小版：项目列表（名称 / 置顶 / 成员数 / 更新时间 + 行尾菜单）+「已删除的项目」
 * 折叠区（恢复按钮）。项目数据仅本机（页首注明，不随多端同步）。编辑复用 App
 * 宿主的 ProjectEditorDialog；移除走 App 的软删确认框；本组件自取全量清单
 * （含软删），App 侧 projects 变化（编辑/删除回执刷新）时重取。
 */
import { useEffect, useRef, useState } from "react";

import type { ProjectMeta } from "../lib/api";
import { api } from "../lib/api";
import { formatRelativeTime } from "../lib/projectTime";
import { FolderIcon, PinIcon, PlusIcon } from "./NavIcons";

export interface SettingsProjectsProps {
  /** App 的活跃项目列表：变化（编辑/删除回执刷新）时重取全量。 */
  projects: ProjectMeta[];
  onEditProject: (id: number) => void;
  /** 软删确认在 App 弹（确认后 refreshProjects 会回灌 projects）。 */
  onDeleteProject: (id: number, name: string) => void;
  /** 其它本组件自做的变更（恢复）后通知 App 刷新。 */
  onChanged: () => void;
}

export default function SettingsProjects(props: SettingsProjectsProps) {
  const { projects, onEditProject, onDeleteProject, onChanged } = props;
  const [all, setAll] = useState<ProjectMeta[]>([]);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [removedOpen, setRemovedOpen] = useState(false);
  const [restoreBusy, setRestoreBusy] = useState<number | null>(null);
  const reloadSeq = useRef(0);

  const reload = () => {
    // 请求序号拒收旧响应（r2 P2-3）：恢复后的晚到全量清单不得把已恢复项目
    // 重新显示回「已删除」区。
    const seq = ++reloadSeq.current;
    api
      .projectList(true)
      .then((overview) => overview.projects)
      .then((list) => {
        if (seq !== reloadSeq.current) return;
        setAll(list);
        setLoadError(null);
      })
      .catch((e) => {
        if (seq !== reloadSeq.current) return;
        setLoadError(String(e));
      });
  };

  useEffect(() => {
    reload();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [projects]);

  const active = all.filter((p) => p.deleted_at === null);
  const removed = all
    .filter((p) => p.deleted_at !== null)
    .sort((a, b) => (b.deleted_at ?? 0) - (a.deleted_at ?? 0));

  const restore = (id: number) => {
    setRestoreBusy(id);
    // 单一刷新入口（r1 P1-8）：恢复成功只通知 App，本地清单经 [projects] 效应
    // 重取——不再自发第二次 reload 与 App 刷新竞争。
    api
      .projectRestore(id)
      .then(() => onChanged())
      .catch((e) => setLoadError(String(e)))
      .finally(() => setRestoreBusy(null));
  };

  return (
    <div className="h-full overflow-y-auto p-4">
      <div className="mx-auto max-w-2xl">
        <h2 className="text-sm font-semibold text-gray-100">项目管理</h2>
        <p className="mt-1 text-[11px] leading-relaxed text-gray-500">
          移除项目只把它从侧栏拿掉，会话不受影响。项目分组仅保存在本机，不随多端同步。
          配置了「工作目录」的项目：成员会话的文件与命令操作以该目录为工作根（📁
          标记；目录数据同样仅本机）。
        </p>

        {loadError && (
          <div className="mt-3 rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-xs text-red-300">
            {loadError}
          </div>
        )}

        <div className="mt-3 space-y-0.5">
          {active.map((p) => (
            <div
              key={p.id}
              className="group flex items-center gap-2 rounded-lg px-2 py-1.5 transition hover:bg-[#1a1f29]"
            >
              <span className="shrink-0 text-gray-500">
                <FolderIcon />
              </span>
              <span
                className="min-w-0 flex-1 truncate text-xs text-gray-200"
                title={p.dir ?? undefined}
              >
                {p.name}
                {p.dir && (
                  <span className="ml-1.5 text-[10px] text-gray-500" title={p.dir}>
                    📁
                  </span>
                )}
              </span>
              {p.pinned && (
                <span title="已置顶" className="shrink-0 text-amber-400/90">
                  <PinIcon />
                </span>
              )}
              <span className="shrink-0 text-[11px] text-gray-600">{p.members.length} 个会话</span>
              <span
                title={`更新于 ${formatRelativeTime(p.updated_at)}`}
                className="shrink-0 text-[10px] text-gray-600"
              >
                {formatRelativeTime(p.updated_at)}
              </span>
              <button
                onClick={() => onEditProject(p.id)}
                title="编辑项目"
                className="shrink-0 rounded px-1.5 py-0.5 text-[11px] text-gray-500 transition hover:text-gray-200"
              >
                编辑
              </button>
              <button
                onClick={() => onDeleteProject(p.id, p.name)}
                title="移除项目（软删，可恢复）"
                className="shrink-0 rounded px-1.5 py-0.5 text-[11px] text-gray-500 transition hover:text-red-300"
              >
                移除…
              </button>
            </div>
          ))}
          {active.length === 0 && !loadError && (
            <div className="px-2 py-2 text-xs text-gray-600">还没有项目</div>
          )}
        </div>

        {removed.length > 0 && (
          <>
            <button
              onClick={() => setRemovedOpen((v) => !v)}
              className="mt-4 flex w-full items-center gap-1.5 rounded-lg px-2 py-1 text-[11px] text-gray-500 transition hover:text-gray-300"
            >
              <span>已删除的项目（{removed.length}）</span>
              <span>{removedOpen ? "▾" : "▸"}</span>
            </button>
            {removedOpen && (
              <div className="space-y-0.5">
                {removed.map((p) => (
                  <div
                    key={p.id}
                    className="flex items-center gap-2 rounded-lg px-2 py-1.5 transition hover:bg-[#1a1f29]"
                  >
                    <span className="min-w-0 flex-1 truncate text-xs text-gray-400">
                      {p.name}
                    </span>
                    <span className="shrink-0 text-[10px] text-gray-600">
                      {formatRelativeTime(p.deleted_at ?? 0)}移除
                    </span>
                    <button
                      onClick={() => restore(p.id)}
                      disabled={restoreBusy === p.id}
                      title="恢复项目（保留原成员与置顶）"
                      className="shrink-0 rounded px-1.5 py-0.5 text-[11px] text-emerald-400 transition hover:text-emerald-300 disabled:opacity-40"
                    >
                      恢复
                    </button>
                  </div>
                ))}
              </div>
            )}
          </>
        )}

        <div className="mt-6 flex items-center gap-1.5 text-[11px] text-gray-600">
          <PlusIcon />
          在侧栏「项目」分区右上角的 ＋ 新建项目。
        </div>
      </div>
    </div>
  );
}
