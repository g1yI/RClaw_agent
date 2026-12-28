import { useEffect, useRef, useState } from "react";
import { api } from "../lib/api";
import { useBackClose } from "../lib/backNav";

/** 固定错误码 → 用户文案（Rust 侧不回传上游原文/手机号/验证码）。 */
const ERROR_TEXT: Record<string, string> = {
  invalid_phone: "请输入 11 位中国大陆手机号",
  invalid_code: "请输入完整的短信验证码",
  code_incorrect: "短信验证码错误，请核对后重试",
  code_expired: "短信验证码已过期，请重新获取",
  challenge_required: "清言要求完成图形验证，当前无法发送短信",
  network: "暂时无法连接清言，请稍后重试",
  protocol: "清言登录响应异常，请稍后重试",
  unverified_account: "无法确认清言账号，请重新登录",
  entry_unavailable: "当前环境暂不能登录清言",
  save_failed: "登录凭据保存失败，请稍后重试",
  busy: "正在处理清言登录，请稍候",
};

const describeError = (raw: string): string => {
  if (raw.startsWith("rate_limited:")) {
    const remain = Number(raw.slice("rate_limited:".length)) || 0;
    return remain > 0
      ? `获取验证码过于频繁，请 ${remain} 秒后再试`
      : "获取验证码过于频繁，请稍后再试";
  }
  // 归属核实的诊断标记（verify_http_401 等，后端固定枚举）：基础文案照旧，
  // 标记追加在括号里供现场定位，不含敏感值。
  if (raw.startsWith("unverified_account:")) {
    const tag = raw.slice("unverified_account:".length);
    return `无法确认清言账号，请重新登录（${tag || "unknown"}）`;
  }
  return ERROR_TEXT[raw] ?? "清言登录失败，请稍后重试";
};

/**
 * 清言手机号登录弹窗（方案 B）：手机号 + 短信验证码。
 * - 「获取验证码」只在用户主动点击时发请求（短信红线）；
 * - 60 秒倒计时按宿主返回值绝对截止，双击/重复提交由 ref 拦截；
 * - 关闭/成功后丢弃号码与验证码，迟到结果不更新已卸载表单。
 */
export default function GlmPhoneLoginDialog({
  onClose,
  onDone,
}: {
  onClose: () => void;
  onDone: () => void;
}) {
  const [phone, setPhone] = useState("");
  const [code, setCode] = useState("");
  const [cooldown, setCooldown] = useState(0);
  const [busy, setBusy] = useState<"" | "captcha" | "login">("");
  const [error, setError] = useState<string | null>(null);
  const deadlineRef = useRef<number>(0);
  const busyRef = useRef<"" | "captcha" | "login">("");
  const aliveRef = useRef(true);
  const phoneRef = useRef("");
  useEffect(() => {
    phoneRef.current = phone;
  }, [phone]);

  useEffect(() => {
    aliveRef.current = true;
    const timer = window.setInterval(() => {
      if (!deadlineRef.current) return;
      const remain = Math.max(0, Math.ceil((deadlineRef.current - Date.now()) / 1000));
      setCooldown(remain);
      if (remain === 0) deadlineRef.current = 0;
    }, 500);
    return () => {
      aliveRef.current = false;
      window.clearInterval(timer);
    };
  }, []);

  const sendCaptcha = async () => {
    if (busyRef.current !== "" || cooldown > 0) return;
    const target = phone.trim();
    if (target.length !== 11) {
      setError(ERROR_TEXT.invalid_phone);
      return;
    }
    busyRef.current = "captcha";
    setBusy("captcha");
    setError(null);
    // 发起即设 60 秒绝对截止（宿主 429/丢失响应也保留倒计时）。
    deadlineRef.current = Date.now() + 60_000;
    try {
      const wait = await api.webGlmSendCaptcha(target);
      deadlineRef.current = Math.max(deadlineRef.current, Date.now() + wait * 1000);
    } catch (reason) {
      // 失败保留倒计时（r1-P1-3）：后端占位 60s 未变，点击仍会被同号冷却
      // 拒绝——展示宿主返回的剩余秒数（rate_limited:<n>）。
      const raw = String(reason);
      if (raw.startsWith("rate_limited:")) {
        const remain = Number(raw.slice("rate_limited:".length)) || 0;
        if (remain > 0) deadlineRef.current = Math.max(deadlineRef.current, Date.now() + remain * 1000);
      }
      if (aliveRef.current) setError(describeError(raw));
    } finally {
      busyRef.current = "";
      if (aliveRef.current) setBusy("");
    }
  };

  const submitLogin = async () => {
    if (busyRef.current !== "") return;
    const target = phone.trim();
    const captcha = code.trim();
    if (target.length !== 11) {
      setError(ERROR_TEXT.invalid_phone);
      return;
    }
    if (!captcha) {
      setError(ERROR_TEXT.invalid_code);
      return;
    }
    busyRef.current = "login";
    setBusy("login");
    setError(null);
    try {
      await api.webGlmPhoneLogin(target, captcha);
      // 成功：丢弃号码与验证码，刷新上层模型目录并关闭；已卸载实例不再
      // 触发上层回调（r1-P1-4：迟到的成功不得关闭重新打开的弹窗）。
      if (aliveRef.current) {
        phoneRef.current = "";
        setPhone("");
        setCode("");
        busyRef.current = "";
        onDone();
        onClose();
      }
    } catch (reason) {
      if (aliveRef.current) {
        setError(describeError(String(reason)));
        setBusy("");
      }
    } finally {
      if (aliveRef.current) busyRef.current = "";
    }
  };

  // r2-P1-4：登录提交期间关闭/输入一律禁用——同一文档已发出的登录请求
  // 仍会落库（后端保存凭据），「点了取消却登录成功」的语义不可撤销；
  // 提交有 30s 上限，结束（成功关闭 / 失败复位）后恢复交互。
  const submitting = busy === "login";
  useBackClose(true, () => {
    if (busyRef.current !== "login") onClose();
  });

  return (
    <div className="fixed inset-0 z-[60] flex items-center justify-center bg-black/60 p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-label="清言手机号登录"
        className="w-full max-w-sm rounded-xl border border-[#2a2f3a] bg-[#161a22] p-4 text-gray-200 shadow-2xl"
      >
        <div className="mb-3 flex items-center justify-between">
          <div className="text-sm font-medium">清言 · 手机号登录</div>
          <button
            type="button"
            onClick={onClose}
            disabled={submitting}
            className="rounded px-1 text-gray-400 hover:text-gray-200 disabled:cursor-not-allowed disabled:opacity-40"
            aria-label="关闭"
          >
            ✕
          </button>
        </div>
        <p className="mb-3 text-xs leading-relaxed text-gray-400">
          使用智谱清言官方手机验证码登录；登录后可正常对话。未登录也可直接使用游客模式。
        </p>
        <div className="mb-2 flex items-center gap-2">
          <input
            type="tel"
            value={phone}
            onChange={(event) => {
              const next = event.target.value.replace(/\D/g, "").slice(0, 11);
              if (next !== phone.trim()) setCode("");
              setPhone(next);
              setError(null);
            }}
            placeholder="手机号"
            inputMode="numeric"
            autoComplete="tel"
            disabled={submitting}
            className="min-w-0 flex-1 rounded-md border border-[#2a2f3a] bg-[#0f131b] px-3 py-2 text-sm outline-none focus:border-[#4a5468] disabled:cursor-not-allowed disabled:opacity-60"
          />
          <button
            type="button"
            onClick={() => void sendCaptcha()}
            disabled={busy !== "" || cooldown > 0 || phone.trim().length !== 11}
            className="shrink-0 rounded-md border border-[#2a2f3a] px-3 py-2 text-xs text-gray-300 hover:bg-[#1a2030] disabled:cursor-not-allowed disabled:text-gray-600"
          >
            {cooldown > 0 ? `${cooldown}s 后重发` : busy === "captcha" ? "发送中…" : "获取验证码"}
          </button>
        </div>
        <input
          type="text"
          value={code}
          onChange={(event) => {
            setCode(event.target.value.replace(/\D/g, ""));
            setError(null);
          }}
          placeholder="短信验证码"
          inputMode="numeric"
          autoComplete="one-time-code"
          disabled={submitting}
          className="mb-2 w-full rounded-md border border-[#2a2f3a] bg-[#0f131b] px-3 py-2 text-sm outline-none focus:border-[#4a5468] disabled:cursor-not-allowed disabled:opacity-60"
        />
        {error && (
          <p role="alert" className="mb-2 break-all text-[11px] text-red-400">
            {error}
          </p>
        )}
        <div className="flex justify-end gap-2">
          <button
            type="button"
            onClick={onClose}
            disabled={submitting}
            className="rounded-md border border-[#2a2f3a] px-3 py-1.5 text-xs text-gray-300 hover:bg-[#1a2030] disabled:cursor-not-allowed disabled:opacity-40"
          >
            取消
          </button>
          <button
            type="button"
            onClick={() => void submitLogin()}
            disabled={busy !== ""}
            className="rounded-md bg-[#3b5bdb] px-3 py-1.5 text-xs text-white hover:bg-[#364fc7] disabled:cursor-not-allowed disabled:opacity-60"
          >
            {busy === "login" ? "登录中…" : "登录"}
          </button>
        </div>
      </div>
    </div>
  );
}
