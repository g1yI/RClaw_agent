// 必须最先执行：垫片要在依赖模块图求值前就位（模块按 import 顺序执行）。
import "./polyfills";
import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import DocTaskRoot, { type DocTaskBridge } from "./components/DocTaskRoot";
import "./index.css";

// 安卓 App 宿主标记（WebView UA 含 Android）：CSS 据此隐藏滚动条等
// 移动专属样式；桌面版不挂类，规则零命中。
if (/Android/.test(navigator.userAgent)) {
  document.documentElement.classList.add("android-app");
}

// Android 独立文档任务窗（DocTaskActivity 经 addJavascriptInterface 注入 JS 桥）：
// 只渲染文档阅读器，不启动 App 外壳（无 Tauri IPC）。主窗口没有这个对象。
const docTaskBridge = (window as unknown as { RClawDocTask?: DocTaskBridge }).RClawDocTask;

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    {docTaskBridge ? <DocTaskRoot bridge={docTaskBridge} /> : <App />}
  </React.StrictMode>,
);
