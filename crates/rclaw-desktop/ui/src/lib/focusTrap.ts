import { useEffect, useRef } from "react";

/** 当前挂载的焦点陷阱根（后进先出）。嵌套确认框/弹窗只允许最上层处理 Tab，
 *  否则外层（如设置页根 trap）会先把焦点翻到背景控件。 */
const trapStack: HTMLElement[] = [];

/** 全屏前景（设置/活动）的键盘焦点限制：打开时把焦点移进覆盖层，Tab 在层内循环；
 *  视图切换（分区/标签/详情）后重新落点；卸载时还给触发元素。
 *  背景内容由 App 的 inert/几何遮挡隔离；授权弹窗等更高层对话框在根外，不抢它的 Tab。 */
export function useFocusTrap<T extends HTMLElement>(activeKey?: unknown) {
  const ref = useRef<T | null>(null);
  /** 上一次看到的根节点：用于区分「打开/关闭」与「同一根内切视图」。 */
  const lastRoot = useRef<HTMLElement | null>(null);
  const previousFocus = useRef<HTMLElement | null>(null);
  /** 已登记到 trapStack 的根（同一根切视图时不重复压栈）。 */
  const registeredRoot = useRef<HTMLElement | null>(null);

  useEffect(() => {
    const root = ref.current;
    if (registeredRoot.current !== root) {
      const registered = registeredRoot.current;
      if (registered) {
        const i = trapStack.lastIndexOf(registered);
        if (i >= 0) trapStack.splice(i, 1);
      }
      if (root) trapStack.push(root);
      registeredRoot.current = root;
    }
    if (root && lastRoot.current !== root) {
      // 覆盖层刚打开：记住打开前的焦点，关闭时还回去。
      previousFocus.current = document.activeElement as HTMLElement | null;
      lastRoot.current = root;
    } else if (!root && lastRoot.current) {
      // 覆盖层关闭（组件卸载把 ref 置空）：把焦点还给打开前的元素。
      lastRoot.current = null;
      previousFocus.current?.focus?.();
      previousFocus.current = null;
      return;
    }
    if (!root) return;
    const isTop = () => trapStack[trapStack.length - 1] === root;

    const visible = (el: HTMLElement) =>
      el.getClientRects().length > 0 &&
      getComputedStyle(el).visibility !== "hidden" &&
      el.closest('[aria-hidden="true"]') === null;
    const focusables = () =>
      Array.from(
        root.querySelectorAll<HTMLElement>(
          'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
        ),
      ).filter((el) => {
        if (!visible(el)) return false;
        // 同名单选组用方向键切换，Tab 只落当前选中的那一枚——未选中的不作为
        // 停靠点（否则反向 Tab 会从已选项跳到组外）。
        if (el instanceof HTMLInputElement && el.type === 'radio' && el.name && !el.checked) {
          const groupChecked = root.querySelector(
            `input[type="radio"][name="${CSS.escape(el.name)}"]:checked`,
          );
          if (groupChecked) return false;
        }
        return true;
      });
    const place = () => {
      // 有更高层 trap 时不要抢回焦点（嵌套确认框打开）。
      if (!isTop()) return;
      const active = document.activeElement as HTMLElement | null;
      if (!active || active === document.body || !root.contains(active) || !visible(active)) {
        (focusables()[0] ?? root).focus();
      }
    };

    place();
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Tab") return;
      // 只让最上层 trap 处理 Tab；外层 trap 先注册也不会抢先翻走焦点。
      if (!isTop()) return;
      const active = document.activeElement as HTMLElement | null;
      // 焦点在根外的另一个对话框（如授权弹窗）时不要抢它的 Tab。
      if (active && active !== document.body && !root.contains(active)) return;
      const list = focusables();
      if (list.length === 0) {
        event.preventDefault();
        root.focus();
        return;
      }
      const first = list[0];
      const last = list[list.length - 1];
      if (!root.contains(active)) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
      } else if (event.shiftKey && active === first) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && active === last) {
        event.preventDefault();
        first.focus();
      }
    };
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("keydown", onKey);
      // 组件真正卸载（ref 已被置空）时才回焦；同一根内切视图不打断焦点。
      if (ref.current !== root) {
        // 卸载时注销最上层登记；同根切视图（activeKey 变化）不重复登记/注销。
        const registered = registeredRoot.current;
        if (registered) {
          const i = trapStack.lastIndexOf(registered);
          if (i >= 0) trapStack.splice(i, 1);
          registeredRoot.current = null;
        }
        lastRoot.current = null;
        const prev = previousFocus.current;
        previousFocus.current = null;
        const fallback = () => {
          // 原触发控件已卸载/不可聚焦：落到当前可见层（设置/活动/建群/采集）的首个
          // 可操作项，避免焦点停到 body。
          const dialogs = Array.from(
            document.querySelectorAll<HTMLElement>('[role="dialog"]'),
          ).filter((el) => el.getClientRects().length > 0);
          const target = dialogs[dialogs.length - 1];
          const first = target?.querySelector<HTMLElement>(
            'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
          );
          (first ?? target)?.focus();
        };
        if (prev?.isConnected) {
          prev.focus();
          if (document.activeElement !== prev) fallback();
        } else {
          fallback();
        }
      }
    };
  }, [activeKey]);

  return ref;
}
