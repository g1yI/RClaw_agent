import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent, RefObject } from "react";
import { api } from "../lib/api";
import { useBackClose } from "../lib/backNav";
import { slashItems, slashMatches, slashQuery, type SlashItem } from "../lib/slashPicker";
import { isAndroidDevice } from "../lib/useIsMobile";

export function useSlashPicker(
  input: RefObject<HTMLTextAreaElement>,
  draft: string,
  replace: (text: string) => void,
  scope: string,
  disabled: boolean,
  chatId: string,
  webOnly: boolean,
) {
  const id = useId();
  const list = useRef<HTMLDivElement>(null);
  const [trigger, setTrigger] = useState<{ scope: string; text: string } | null>(null);
  const [extra, setExtra] = useState<SlashItem[] | null>(null);
  const [unavailable, setUnavailable] = useState("");
  const [picked, setPicked] = useState<string | null>(null);
  const query = !disabled && trigger?.scope === scope && trigger.text === draft
    ? slashQuery(draft) : null;
  const open = query !== null;
  const close = () => setTrigger(null);
  useBackClose(open, close);

  // 仅在展开时取一次目录。内置命令立即可用，输入关键字不重复读磁盘。
  useEffect(() => {
    if (!open || webOnly) {
      if (!open) setTrigger(null);
      setExtra(null);
      setUnavailable("");
      return;
    }
    let cancelled = false;
    void Promise.allSettled([api.toolsList(chatId), api.slashSkills()]).then(([tools, skills]) => {
      if (cancelled) return;
      setExtra(slashItems(
        tools.status === "fulfilled" ? tools.value : [],
        skills.status === "fulfilled" ? skills.value : [],
      ));
      setUnavailable([
        tools.status === "rejected" && "工具",
        skills.status === "rejected" && "技能",
      ].filter(Boolean).join("和"));
    });
    return () => { cancelled = true; };
  }, [open, chatId, webOnly]);

  const items = useMemo(
    () => query === null ? [] : slashMatches(query, extra ?? [], webOnly),
    [query, extra, webOnly],
  );
  const loading = !webOnly && extra === null;
  // 异步目录可改变排序，方向键已经选中的项按内容保持。
  const index = Math.max(0, items.findIndex((item) => item.insert === picked));
  useLayoutEffect(() => {
    list.current?.children[index]?.scrollIntoView({ block: "nearest" });
  }, [index, query]);

  const choose = (item: SlashItem) => {
    close();
    replace(item.insert);
    input.current?.focus();
  };

  const onKeyDown = (e: KeyboardEvent<HTMLTextAreaElement>) => {
    if (!open) return false;
    if (e.nativeEvent.isComposing || e.keyCode === 229) return true;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      close();
      return true;
    }
    if (e.altKey || e.metaKey || e.ctrlKey || e.shiftKey) return false;
    const item = items[index];
    if (!item) {
      // 目录尚未返回时，别把未补全的工具名当消息发出去。
      if (loading && e.key === "Enter" && !isAndroidDevice()) {
        e.preventDefault();
        return true;
      }
      return false;
    }
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      const delta = e.key === "ArrowDown" ? 1 : -1;
      setPicked(items[(index + delta + items.length) % items.length].insert);
      return true;
    }
    if (e.key === "Enter") {
      // 已完整键入的命令仍可直接发送。安卓软键盘回车仍换行。
      const complete = item.kind === "命令" && draft.trim().toLowerCase() === `/${item.name}`;
      if (isAndroidDevice() || (!picked && complete)) return false;
    } else if (e.key !== "Tab") return false;
    e.preventDefault();
    choose(item);
    return true;
  };

  const menu = open && (
    <div
      className="absolute inset-x-0 bottom-full z-40 mb-2 overflow-hidden rounded-xl border border-[#2a2f3a] bg-[#141821] p-1 shadow-xl"
      onMouseDown={(e) => e.preventDefault()}
    >
      <div className="flex items-center justify-between gap-2 px-2 py-1.5 text-[11px] text-gray-400">
        <span>{webOnly ? "网页模型不支持本地工具、技能和工作流" : loading ? "正在加载工具和技能…" : unavailable
          ? `${unavailable}暂不可用` : "命令、工具和技能"}</span>
        <span className="max-md:hidden">↑↓ 选择　Tab 补全　Esc 收起</span>
      </div>
      <div id={id} ref={list} role="listbox" aria-label="斜杠快捷命令"
        className="max-h-[min(40vh,20rem)] overflow-y-auto overscroll-contain">
        {items.map((item, i) => (
          <button
            type="button" key={item.insert} tabIndex={-1} role="option"
            id={`${id}-${i}`} aria-selected={index === i}
            title={`${item.title || item.name}${item.path ? " · " + item.path : ""} · ${item.description}`}
            onClick={() => choose(item)}
            className={`flex min-h-10 w-full items-center gap-2 rounded-lg px-2 py-1.5 text-left text-xs ${
              index === i ? "bg-indigo-500/15 text-indigo-300" : "text-gray-200 hover:bg-[#1a2030]"
            }`}
          >
            <span className="w-[38%] max-w-72 shrink-0 break-all font-mono text-[13px]">
              <span className="line-clamp-2">{item.kind === "命令" && "/"}{item.title || item.name}</span>
              {item.path && <span className="block truncate text-[11px] text-gray-400">{item.path}</span>}
            </span>
            <span className="shrink-0 text-[11px] text-gray-400">{item.kind}</span>
            <span className="truncate text-gray-400">{item.description}</span>
          </button>
        ))}
      </div>
      {!items.length && !loading && (
        <div className="p-2 text-xs text-gray-400">未找到匹配项</div>
      )}
    </div>
  );

  return {
    menu,
    onKeyDown,
    onInput(text: string) {
      setPicked(null);
      setTrigger(!disabled && slashQuery(text) !== null ? { scope, text } : null);
    },
    inputProps: {
      onBlur: close,
      "aria-autocomplete": "list" as const,
      "aria-controls": open ? id : undefined,
      "aria-activedescendant": items.length ? `${id}-${index}` : undefined,
    },
  };
}
