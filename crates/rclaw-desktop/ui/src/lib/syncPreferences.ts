import { api, type SloganPrefs } from "./api";

const keys = [
  "rclaw_theme", "rclaw_chat_font", "rclaw_title_scroll", "rclaw_sidebar",
  "rclaw_sidebar_width", "rclaw_task_panel", "rclaw_task_width", "rclaw_sidebar_view",
  "rclaw_sidebar_groups", "rclaw_sidebar_archived_open", "rclaw_sidebar_projects",
  "rclaw_multi_list_panel_h", "rclaw_multi_add_panel_h", "rclaw_workflow_dismissed",
] as const;

// 只枚举可移植的界面值。等待 IPC 期间用户刚改动的项留到下次对比。
export function watchPreferences(apply: (prefs?: SloganPrefs) => void) {
  let stopped = false;
  let busy = false;
  async function compare() {
    if (busy || stopped) return;
    busy = true;
    try {
      const input: Record<string, string | null> = Object.fromEntries(
        keys.map((key) => [key, localStorage.getItem(key)]),
      );
      input.slogans = JSON.stringify(await api.slogansGet());
      if (stopped) return;
      const changes = await api.syncPortablePreferences(input);
      if (stopped || !Object.keys(changes).length) return;
      for (const key of keys) {
        const next = changes[key];
        if (next === undefined || localStorage.getItem(key) !== input[key]) continue;
        if (next === null) localStorage.removeItem(key);
        else localStorage.setItem(key, next);
      }
      let updated: SloganPrefs | undefined;
      if (changes.slogans && JSON.stringify(await api.slogansGet()) === input.slogans) {
        const next: SloganPrefs = JSON.parse(changes.slogans);
        if (Array.isArray(next.slogans) && next.slogans.every((v) => typeof v === "string") &&
          Number.isSafeInteger(next.interval_secs) && !stopped) {
          await api.slogansSet(next.slogans, next.interval_secs);
          updated = await api.slogansGet();
        }
      }
      if (!stopped) {
        apply(updated);
        window.dispatchEvent(new Event("rclaw-sync-preferences"));
      }
    } catch (error) {
      console.warn("同步界面偏好失败", error);
    } finally {
      busy = false;
    }
  }
  void compare();
  const timer = window.setInterval(compare, 10000);
  window.addEventListener("blur", compare);
  return () => {
    stopped = true;
    window.clearInterval(timer);
    window.removeEventListener("blur", compare);
  };
}
