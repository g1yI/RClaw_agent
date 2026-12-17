/** 主题 id（App 与设置外观分区的共享类型）。 */
export type ThemeId = "dark" | "light" | "starry" | "forest" | "sakura" | "cream" | "salt";

/** 全部主题 id（顺序与 App 的 THEMES 一致）。 */
export const THEME_IDS: readonly ThemeId[] = [
  "dark",
  "light",
  "starry",
  "forest",
  "sakura",
  "cream",
  "salt",
];

/** 浅色系主题（复用 theme-light 的文字覆盖）。 */
const LIGHT_THEME_IDS: readonly ThemeId[] = ["light", "sakura", "cream", "salt"];

/** 把主题类挂到 html 根（App 主界面与 Android 独立文档任务窗共用；未知 id 回退 dark）。 */
export function applyThemeToDocument(theme: string): void {
  const id = (THEME_IDS as readonly string[]).includes(theme) ? (theme as ThemeId) : "dark";
  const root = document.documentElement.classList;
  for (const known of THEME_IDS) root.remove(`theme-${known}`);
  root.add(`theme-${id}`);
  root.toggle("theme-light", LIGHT_THEME_IDS.includes(id));
}
