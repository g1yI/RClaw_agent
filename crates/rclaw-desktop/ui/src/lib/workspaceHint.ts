/** 项目工作目录 hint 的冻结语义（docs/projects-directory-design.md v3 §3.2 +
 *  R7-P2-01）：pending 条目在**登记时**冻结目录与归属版本（同刻），发送侧只读取
 *  冻结值——绝不读取发送时刻的 live 缓存/现读版本（那样会把「冻结后发生的
 *  归属变更」掩盖掉，开轮侧版本比对失效，旧 hint 会落进已迁走的旧项目目录）。
 *
 *  方向安全性：冻结值只会「过于陈旧」——任何冻结后的归属变更（迁移/移出/再次
 *  移出）都会让 store 版本前进，开轮侧 `workspace_hint_usable` 版本不一致即拒收
 *  （安全向：宁可回存储根，不落错目录）。
 */

/** pending 条目中与 hint 相关的冻结字段（App 条目结构的子集）。 */
export interface FrozenPendingDir {
  projectId: number;
  /** 登记时冻结的项目目录；null/undefined = 纯分组（不携带 hint）。 */
  dirSnapshot?: string | null;
  /** 登记时冻结的归属版本（与 dirSnapshot 同刻）。 */
  dirVersion: number;
  /** 归属事务窗口（手动移动/编辑挂起）：暂停携带与展示。 */
  suspended?: boolean;
}

export interface WorkspaceHint {
  dir: string;
  projectId: number;
  version: number;
}

/** 从冻结条目派生发送 hint。`targetActive=false`（目标项目不存在/已软删）或
 *  条目挂起时返回 undefined（不携带，开轮按派生归属裁决）。 */
export function workspaceHintOf(
  entry: FrozenPendingDir | undefined | null,
  targetActive: boolean,
): WorkspaceHint | undefined {
  if (!entry) return undefined;
  if (entry.suspended) return undefined;
  if (!targetActive) return undefined;
  const dir = entry.dirSnapshot;
  if (!dir) return undefined;
  return { dir, projectId: entry.projectId, version: entry.dirVersion };
}

/** 归属版本表的安全解析（R9-P2-01）：后端回包的 JSON 对象可能被 `JSON.parse`
 *  接受任意自有键，且 chat_id 白名单允许 `toString` / `constructor` / `__proto__`
 *  等原型名——必须只取自有属性并转入 `Map`（读点一律 `Map.get`，不触原型链）。 */
export function parseMembershipVersions(raw: unknown): Map<string, number> {
  const out = new Map<string, number>();
  if (!raw || typeof raw !== "object") return out;
  for (const [chatId, value] of Object.entries(raw as Record<string, unknown>)) {
    if (typeof value === "number" && Number.isFinite(value)) {
      out.set(chatId, value);
    }
  }
  return out;
}

/** 面板展示的「下一轮工作目录」：与 hint 同口径（挂起/目标失效/纯分组 → null）。 */
export function nextWorkspaceDirOf(
  entry: FrozenPendingDir | undefined | null,
  targetActive: boolean,
): string | null {
  const hint = workspaceHintOf(entry, targetActive);
  return hint ? hint.dir : null;
}
