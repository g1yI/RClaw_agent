/** 最近一次 pointerdown 的指针身份（pointerId + pointerType）。
 *
 *  用途：长按手势在 touchstart 的 React 合成事件里拿不到 pointerId，而识别
 *  「发起长按的是哪个指针」需要它（菜单级 click 吞咽只吞发起手势自己的合成
 *  click，其他指针——独立笔/鼠标/第二指——的点击放行且不拆保护；r6 P1 的
 *  跨时刻笔点击要求发起指针在长按计时开始时就被记下）。
 *  Chromium 事件顺序 pointerdown 先于 touchstart，模块加载时挂一次 window
 *  capture 监听即可：touchstart 处理里读到的就是刚按下那根手指/笔的指针。
 */
export interface PointerIdentity {
  id: number;
  type: string;
}

let last: PointerIdentity | null = null;

if (typeof window !== "undefined") {
  window.addEventListener(
    "pointerdown",
    (e) => {
      last = { id: e.pointerId, type: e.pointerType || "touch" };
    },
    { capture: true, passive: true },
  );
}

export function getLastPointerDown(): PointerIdentity | null {
  return last;
}
