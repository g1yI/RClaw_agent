//! 全自动登录提取（设计稿 §20.5 / §21.5 / §24.2）。
//!
//! 宿主（桌面 CDP / Android 独立 WebView）只负责：
//! 1. 打开厂商登录页，让用户完成扫码/短信/验证码；
//! 2. 周期性执行 [`LoginSpec::extract_js`] 与读取全部 cookie；
//! 3. 把结果交给 [`build_credential`]，成功后原子写入凭据存储。
//!
//! 这里只放**纯函数**（脚本、字段合并、完成判定），便于两端共用与单元测试；
//! 不发起网络、不依赖浏览器。

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::{LlmError, Result};

use super::catalog::account_fingerprint;
use super::vendors::util;
use super::{minimax_login_origin, zai_login_origin, WebCredential, WebVendor, ZAI_GLOBAL_ORIGIN};

/// 一个厂商的登录提取规格。
pub struct LoginSpec {
    pub vendor: WebVendor,
    /// 提取 localStorage 等页面存储的 JS 表达式（返回 JSON 可序列化对象）。
    pub extract_js: &'static str,
    /// 登录完成判定 JS（返回 truthy）。宿主在每轮轮询时先跑它。
    pub complete_js: &'static str,
    /// 需要一并读取的 cookie 名（httpOnly 只能由 CookieManager/CDP 读）。
    pub cookies: &'static [&'static str],
    /// Cookie 型厂商（元宝等）：不按名单过滤，capture 该端点会携带的全部
    /// cookie（凭据构造要求非空 Cookie 头，具体名由厂商运行时决定）。
    pub cookies_all: bool,
    /// 逐端点 cookie URL（A07）：只读「这些端点实际会携带」的 cookie。
    pub cookie_urls: &'static [&'static str],
}

/// 一次登录轮询的原始捕获。
#[derive(Debug, Default, Clone)]
pub struct LoginCapture {
    /// 由宿主校验的顶层文档 origin。Z.ai 用它选择所属站点。
    pub origin: Option<String>,
    /// `extract_js` 的返回值。
    pub script: Value,
    /// 该 origin 的全部 cookie（名 → 值）。
    pub cookies: BTreeMap<String, String>,
    /// 逐端点捕获（R19-07）：URL → 该端点实际会携带的 cookie。
    ///
    /// 保留端点归属，凭据按用途取用对应材料；多用途厂商（元宝）缺任一路径
    /// 的必需材料即拒绝合成凭据。
    pub cookies_by_url: BTreeMap<String, BTreeMap<String, String>>,
    /// 捕获是否携带逐端点数据（false = 旧扁平协议，仅单用途厂商可用）。
    pub per_url: bool,
    /// 同一 URL 内同名不同值的歧义名（R21-05/R22-10）：按 URL 记录，
    /// 只对该 URL 所属的用途生效。
    pub ambiguous_by_url: BTreeMap<String, Vec<String>>,
    /// 可选：从真实 `/apiv2` 请求捕获的 `authorization` 头（Kimi 兜底）。
    pub authorization: Option<String>,
}

pub fn spec(vendor: WebVendor) -> LoginSpec {
    match vendor {
        WebVendor::DeepSeek => LoginSpec {
            vendor,
            extract_js: r#"(() => {
  try {
    const raw = localStorage.getItem('userToken');
    const token = raw ? JSON.parse(raw).value : '';
    return { token: token || '' };
  } catch (e) { return { token: '' }; }
})()"#,
            complete_js: r#"(() => {
  try {
    const raw = localStorage.getItem('userToken');
    if (!raw) return false;
    const token = JSON.parse(raw).value;
    return typeof token === 'string' && token.length > 20;
  } catch (e) { return false; }
})()"#,
            cookies: &["ds_session_id", "smidV2", "intercom-id", "HWWAFSESID"],
            cookies_all: false,
            cookie_urls: &[
                "https://chat.deepseek.com/v1/api/user/info",
                "https://chat.deepseek.com/api/v0/chat_session/create",
            ],
        },
        WebVendor::Glm => LoginSpec {
            vendor,
            extract_js: r#"(() => {
  const pick = (key) => {
    const m = document.cookie.match(new RegExp('(?:^|; )' + key + '=([^;]*)'));
    return m ? decodeURIComponent(m[1]) : '';
  };
  return { user_id: pick('chatglm_user_id') };
})()"#,
            complete_js: r#"(() => {
  const m = document.cookie.match(/(?:^|; )chatglm_refresh_token=([^;]*)/);
  return !!m && m[1].length > 20;
})()"#,
            // acw_tc（阿里云 WAF 会话 cookie，HttpOnly 由宿主 CookieManager/
            // CDP 读）：2026-12-06 Edge 原始包实锤官网发送请求携带它
            // （chatglm_token/refresh_token 之外唯一域级会话材料）。
            cookies: &[
                "chatglm_refresh_token",
                "chatglm_user_id",
                "chatglm_token",
                "acw_tc",
            ],
            cookies_all: false,
            // r2-R-E：采集 URL 对齐现行证据路径——旧版 /api/v1/auths/ 与
            // /api/v2/chat/completions 是改版前探测路径；发送链路实际引用
            // backend-api/assistant/stream（抓包/探针实证），acw_tc 在该路径
            // 生效。域级 cookie 也可由 user/info 采到，这里两者都留。
            cookie_urls: &[
                "https://chatglm.cn/chatglm/user-api/user/info",
                "https://chatglm.cn/chatglm/backend-api/assistant/stream",
            ],
        },
        WebVendor::Zai => LoginSpec {
            vendor,
            extract_js: r#"(() => ({ token: localStorage.getItem('token') || '' }))()"#,
            // token 也可能仅出现在 HttpOnly Cookie，由宿主采集后完成身份校验。
            complete_js: "true",
            cookies: &["token", "acw_tc"],
            cookies_all: false,
            cookie_urls: &[
                "https://chat.z.ai/api/v1/auths/",
                "https://chat.z.ai/api/v2/chat/completions",
                "https://zchat.z.ai/api/v1/auths/",
                "https://zchat.z.ai/api/v2/chat/completions",
            ],
        },
        WebVendor::Kimi => LoginSpec {
            vendor,
            extract_js: r#"(() => {
  // 捕获一次真实 /apiv2 请求的 authorization（Kimi 的 localStorage key 未证实，
  // 这是契约指定的兜底证据）。只认获准的 HTTPS origin + `/apiv2` 路径，
  // 其它请求头（第三方统计、CDN 等）不参与判定。
  const allowed = (url) => {
    try {
      const parsed = new URL(String(url), location.href);
      const hosts = ['www.kimi.com', 'kimi.moonshot.cn', 'kimi.com'];
      return parsed.protocol === 'https:' &&
        hosts.indexOf(parsed.hostname) >= 0 &&
        (parsed.port === '' || parsed.port === '443') &&
        (parsed.pathname === '/apiv2' || parsed.pathname.indexOf('/apiv2/') === 0);
    } catch (e) { return false; }
  };
  if (!window.__rclawAuthHooked) {
    window.__rclawAuth = '';
    window.__rclawAuthHooked = true;
    try {
      const origOpen = XMLHttpRequest.prototype.open;
      XMLHttpRequest.prototype.open = function (method, url) {
        try { this.__rclawAllowed = allowed(url); } catch (e) { this.__rclawAllowed = false; }
        return origOpen.apply(this, arguments);
      };
      const origSet = XMLHttpRequest.prototype.setRequestHeader;
      XMLHttpRequest.prototype.setRequestHeader = function (key, value) {
        try {
          if (this.__rclawAllowed && String(key).toLowerCase() === 'authorization') {
            window.__rclawAuth = String(value);
          }
        } catch (e) {}
        return origSet.apply(this, arguments);
      };
      const origFetch = window.fetch;
      window.fetch = function (input, init) {
        try {
          const url = (typeof input === 'string') ? input : (input && input.url ? input.url : '');
          if (allowed(url)) {
            const headers = init && init.headers;
            if (headers) {
              const pick = (key, value) => {
                if (String(key).toLowerCase() === 'authorization') window.__rclawAuth = String(value);
              };
              if (typeof Headers !== 'undefined' && headers instanceof Headers) {
                const value = headers.get('authorization');
                if (value) window.__rclawAuth = value;
              } else if (Array.isArray(headers)) {
                headers.forEach((pair) => pick(pair[0], pair[1]));
              } else {
                Object.keys(headers).forEach((key) => pick(key, headers[key]));
              }
            }
          }
        } catch (e) {}
        return origFetch.apply(this, arguments);
      };
    } catch (e) {}
  }
  const out = { token: '', refresh_token: '', device_id: '', authorization: window.__rclawAuth || '' };
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i) || '';
    const lower = key.toLowerCase();
    if (!out.token && (lower.includes('access_token') || lower === 'token')) {
      let value = localStorage.getItem(key) || '';
      try { const parsed = JSON.parse(value); if (parsed && parsed.value) value = parsed.value; } catch (e) {}
      if (value.length > 20) out.token = value;
    }
    if (!out.refresh_token && lower.includes('refresh_token')) {
      let value = localStorage.getItem(key) || '';
      try { const parsed = JSON.parse(value); if (parsed && parsed.value) value = parsed.value; } catch (e) {}
      if (value.length > 10) out.refresh_token = value;
    }
    if (!out.device_id && lower.includes('device')) {
      const value = localStorage.getItem(key) || '';
      if (value.length > 5) out.device_id = value;
    }
  }
  if (!out.device_id) {
    const match = document.cookie.match(/(?:^|; )([^=]*device[^=]*)=([^;]+)/i);
    if (match) out.device_id = decodeURIComponent(match[2]);
  }
  return out;
})()"#,
            complete_js: r#"(() => {
  // 真实 /apiv2 请求上观察到的授权头同样构成完成证据（localStorage key 未证实）。
  if (window.__rclawAuth && String(window.__rclawAuth).length > 10) return true;
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i) || '';
    const value = localStorage.getItem(key) || '';
    if (key.toLowerCase().includes('token') && value.length > 20) return true;
  }
  return false;
})()"#,
            cookies: &[],
            cookies_all: false,
            cookie_urls: &[
                "https://www.kimi.com/api/user",
                "https://www.kimi.com/api/auth/token/refresh",
                "https://www.kimi.com/apiv2-files/file/upload",
                // 聊天端点参与捕获（R19-07）：登录材料必须覆盖真实请求路径。
                "https://www.kimi.com/apiv2/kimi.gateway.chat.v1.ChatService/Chat",
            ],
        },
        WebVendor::Yuanbao => LoginSpec {
            vendor,
            extract_js: r#"(() => {
  // 捕获一次真实 /api 请求的 x-uskey（r41：**每会话请求头**——cookie 里没有
  // 它、离线不可重算；登录后页面自己的 /api 请求都携带，按会话长期复用，
  // 参考实现 chenwr727/yuanbao-free-api 同机制实证）。只认获准 HTTPS origin
  // + `/api` 路径；与 Kimi 的 authorization 捕获同一包装模式。
  const allowed = (url) => {
    try {
      const parsed = new URL(String(url), location.href);
      return parsed.protocol === 'https:' &&
        parsed.hostname === 'yuanbao.tencent.com' &&
        (parsed.port === '' || parsed.port === '443') &&
        (parsed.pathname === '/api' || parsed.pathname.indexOf('/api/') === 0);
    } catch (e) { return false; }
  };
  if (!window.__rclawUskeyHooked) {
    window.__rclawUskey = '';
    window.__rclawYbHdrs = {};
    window.__rclawUskeyHooked = true;
    try {
      const origOpen = XMLHttpRequest.prototype.open;
      XMLHttpRequest.prototype.open = function (method, url) {
        try { this.__rclawAllowed = allowed(url); } catch (e) { this.__rclawAllowed = false; }
        return origOpen.apply(this, arguments);
      };
      // r42：抓整组动态认证头（x-uskey + 风控指纹 x-hy92/x-hy93/
      // x-commit-tag）——缺风控头时服务端不报错，但模型侧被兜底话术拒答
      // （2026-12-07 r41 真机实证）。
      const PICKED = ['x-uskey', 'x-hy92', 'x-hy93', 'x-commit-tag'];
      const pickHeader = (key, value) => {
        const lower = String(key).toLowerCase();
        if (PICKED.indexOf(lower) >= 0 && value) window.__rclawYbHdrs[lower] = String(value);
      };
      const origSet = XMLHttpRequest.prototype.setRequestHeader;
      XMLHttpRequest.prototype.setRequestHeader = function (key, value) {
        try {
          if (this.__rclawAllowed) pickHeader(key, value);
        } catch (e) {}
        return origSet.apply(this, arguments);
      };
      const origFetch = window.fetch;
      window.fetch = function (input, init) {
        try {
          const url = input && input.url ? input.url : input;
          if (url && allowed(url)) {
            // fetch(Request) 可以没有 init，显式 init.headers 则替换 Request 上的头。
            const headers = init && init.headers !== undefined ? init.headers : input.headers;
            if (headers) {
              if (typeof Headers !== 'undefined' && headers instanceof Headers) {
                headers.forEach((value, key) => pickHeader(key, value));
              } else if (Array.isArray(headers)) {
                headers.forEach((pair) => pickHeader(pair[0], pair[1]));
              } else {
                Object.keys(headers).forEach((key) => pickHeader(key, headers[key]));
              }
            }
          }
        } catch (e) {}
        return origFetch.apply(this, arguments);
      };
    } catch (e) {}
  }
  return {
    user_id: localStorage.getItem('yb_user_id') || '',
    token: localStorage.getItem('yb_token') || '',
    uskey: window.__rclawYbHdrs['x-uskey'] || '',
    hy92: window.__rclawYbHdrs['x-hy92'] || '',
    hy93: window.__rclawYbHdrs['x-hy93'] || '',
    commit_tag: window.__rclawYbHdrs['x-commit-tag'] || ''
  };
})()"#,
            complete_js: r#"(() => {
  const uid = localStorage.getItem('yb_user_id') || '';
  return uid.trim().length > 0;
})()"#,
            cookies: &[],
            cookies_all: true,
            cookie_urls: YUANBAO_LOGIN_COOKIE_URLS,
        },
        WebVendor::Mimo => LoginSpec {
            vendor,
            extract_js: r#"(() => ({}))()"#,
            complete_js: r#"(() => {
  // serviceToken 系 HttpOnly（document.cookie 永不可见）；登录可见的伴生
  // cookie 是 xiaomichatbot_ph/userId（2026-12-05 官网实测）。HttpOnly 的
  // xiaomichatbot_serviceToken 由安卓侧 CookieManager 探针判完成。
  const ph = document.cookie.match(/(?:^|; )xiaomichatbot_ph=([^;]*)/);
  const uid = document.cookie.match(/(?:^|; )userId=([^;]*)/);
  return !!ph && !!uid && uid[1].length > 3;
})()"#,
            // 2026-12-05 官网登录态实测：真实 cookie 名是 xiaomichatbot_serviceToken
            // （HttpOnly），旧名 serviceToken 不存在。2026-12-09 站点迁到
            // mimo.mi.com 后 HttpOnly 域随新站（.mi.com/.mimo.mi.com）。
            cookies: &["xiaomichatbot_serviceToken", "userId", "xiaomichatbot_ph"],
            cookies_all: false,
            cookie_urls: &[
                "https://mimo.mi.com/studio/open-apis/user/mi/get",
                "https://mimo.mi.com/studio/open-apis/bot/config",
                // 实际聊天端点也参与捕获（R19-07）。
                "https://mimo.mi.com/studio/open-apis/react/chat",
            ],
        },
        WebVendor::Minimax => LoginSpec {
            vendor,
            // realUserID 只在登录页 localStorage 的 user_detail_agent 里
            // （18 位数字串）；中国站 /v1/api/user/info 的账号信息在
            // data.userInfo（驼峰，2026-12-05 重放实锤），登录时直接带出。
            extract_js: r#"(() => {
  let detail = {};
  try { detail = JSON.parse(localStorage.getItem('user_detail_agent') || '{}'); } catch (e) {}
  return { token: localStorage.getItem('_token') || (detail && detail.token) || '',
           real_user_id: (detail && detail.realUserID) || '' };
})()"#,
            complete_js: r#"(() => {
  // P1-06/r3 残留：CN 的 token 先写、realUserID 后写——只认 token 会在
  // ID 缺失时把校验推到服务端补全（CN 响应无顶层 ID），安卓侧判成 error
  // 直接关窗。CN 要求 ID 就绪（含非零数字位，与 Rust parse>0 同口径）；
  // 国际站可由身份接口补全 ID，token 就绪即可进校验。token 与提取器同源
  // （_token 优先，user_detail_agent.token 兜底）。
  let detail = {};
  try { detail = JSON.parse(localStorage.getItem('user_detail_agent') || '{}') || {}; } catch (e) {}
  const token = localStorage.getItem('_token') || (detail && detail.token) || '';
  const cn = /\.minimax\.cn$/.test(window.location.hostname);
  const id = String((detail && detail.realUserID) || '');
  return token.length > 20 && (!cn || (/^\d{6,20}$/.test(id) && /[1-9]/.test(id)));
})()"#,
            cookies: &[],
            cookies_all: false,
            cookie_urls: &[],
        },
    }
}

/// 元宝的身份路径（R20-06：每个用途只使用自己端点的材料）。
pub const YUANBAO_IDENTITY_URLS: &[&str] = &["https://yuanbao.tencent.com/api/getuserinfo"];
/// 元宝目录端点（两个目录各自一份材料，R21-05）。
pub const YUANBAO_MODELS_URLS: &[&str] = &["https://yuanbao.tencent.com/api/models"];
pub const YUANBAO_MODEL_LIST_URLS: &[&str] = &["https://yuanbao.tencent.com/api/agent/model/list"];
/// 元宝聊天 Cookie 的采集探针：**父路径** `/api/chat/`（P0-02，2026-12-04）。
///
/// `getCookie(url)` 只返回对该路径适用的材料。会话 id 现在是发送方动态生成的
/// 15 位 nanoid（官网轨迹：`POST /api/chat/<15字符nanoid>`，首条消息即建会话），
/// 探针必须落在公共父路径上——采到的 Cookie（Path=/、/api、/api/chat）对任意
/// 子会话路径都适用；钉在某个具体 id 的路径上采到的材料反而可能与真实会话
/// 路径不匹配。旧版按冻结 UUID 路径采集的凭据在本探针下缺失材料，会要求重登。
pub const YUANBAO_CHAT_URLS: &[&str] = &["https://yuanbao.tencent.com/api/chat/"];
const YUANBAO_LOGIN_COOKIE_URLS: &[&str] = &[
    YUANBAO_IDENTITY_URLS[0],
    YUANBAO_CHAT_URLS[0],
    YUANBAO_MODELS_URLS[0],
    YUANBAO_MODEL_LIST_URLS[0],
];

/// MiMo 各用途端点（R20-06）。2026-12-09 站点迁到 mimo.mi.com：真 API 在
/// `/studio/open-apis/*`（旧域 aistudio.xiaomimimo.com 全部 302 过去，跨 host
/// 重定向会剥 Cookie 头，不能依赖重定向）。
pub const MIMO_IDENTITY_URLS: &[&str] = &["https://mimo.mi.com/studio/open-apis/user/mi/get"];
pub const MIMO_CONFIG_URLS: &[&str] = &["https://mimo.mi.com/studio/open-apis/bot/config"];
pub const MIMO_CHAT_URLS: &[&str] = &["https://mimo.mi.com/studio/open-apis/react/chat"];

/// 多用途厂商（元宝/MiMo）**必须**提供逐端点证据（R22-03）：扁平合并表无法
/// 证明某个 Cookie 属于哪个端点，生产构造入口直接拒绝。
pub fn requires_per_url(vendor: WebVendor) -> bool {
    matches!(vendor, WebVendor::Yuanbao | WebVendor::Mimo)
}

/// 按用途构造 Cookie 头（R20-06）：只取该用途端点实际携带的材料。
///
/// - 同一用途内同名不同值 = 该用途的浏览器路径材料有歧义 → 拒绝（返回 Err）；
/// - 不同用途之间的同名差异是允许的（各自使用自己的值）；
/// - 捕获里没有逐端点表（旧协议/单测）时退回合并表作为唯一材料。
fn strict_purpose_map(capture: &LoginCapture, urls: &[&str]) -> Result<BTreeMap<String, String>> {
    if !capture.per_url {
        // 旧扁平协议：只对单用途厂商可用（多用途厂商必须提供逐端点数据）。
        return Ok(capture.cookies.clone());
    }
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    let mut ambiguous: Vec<String> = Vec::new();
    for url in urls {
        let Some(per) = capture.cookies_by_url.get(*url) else {
            return Err(missing_raw(&format!("逐端点 Cookie 捕获缺失（{url}）")));
        };
        for (name, value) in per {
            if name.is_empty() || value.trim().is_empty() {
                continue;
            }
            match merged.get(name) {
                Some(existing) if existing != value.trim() => ambiguous.push(name.clone()),
                Some(_) => {}
                None => {
                    merged.insert(name.clone(), value.trim().to_string());
                }
            }
        }
    }
    // 同一 URL 内同名不同值（由采集侧记录）：只取**本用途 URL** 的歧义
    // （R22-10：不能把 A 端点的冲突归到同名但唯一的 B 端点上）。
    for url in urls {
        if let Some(names) = capture.ambiguous_by_url.get(*url) {
            ambiguous.extend(names.iter().cloned());
        }
    }
    if !ambiguous.is_empty() {
        ambiguous.sort();
        ambiguous.dedup();
        return Err(missing_raw(&format!(
            "同一端点用途内 Cookie 同名不同值（{}），无法确定应使用的材料",
            ambiguous.join("、")
        )));
    }
    Ok(merged)
}

fn purpose_header(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn strict_purpose_header(capture: &LoginCapture, urls: &[&str]) -> Result<String> {
    Ok(purpose_header(&strict_purpose_map(capture, urls)?))
}

/// 用一次捕获合成凭据。缺少必需字段返回 Err（宿主继续轮询或提示）。
pub fn build_credential(vendor: WebVendor, capture: &LoginCapture) -> Result<WebCredential> {
    if requires_per_url(vendor) && !capture.per_url {
        return Err(missing_raw(
            "该厂商需要逐端点 Cookie 证据（旧版登录协议不再可用），请更新后重试",
        ));
    }
    let mut fields = BTreeMap::new();
    let script = &capture.script;
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let cookie = |name: &str| {
        capture
            .cookies
            .get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };

    match vendor {
        WebVendor::DeepSeek => {
            let token = text(script.get("token")).ok_or_else(|| missing(vendor, "登录态"))?;
            fields.insert("token".into(), token);
            let cookies = strict_purpose_header(capture, spec(vendor).cookie_urls)?;
            if cookies.is_empty() {
                return Err(missing(vendor, "Cookie"));
            }
            fields.insert("cookie".into(), cookies);
            for (key, name) in [("hif_dliq", "x-hif-dliq"), ("hif_leim", "x-hif-leim")] {
                if let Some(value) = text(script.get(key)) {
                    fields.insert(name.into(), value);
                }
            }
        }
        WebVendor::Glm => {
            let refresh =
                cookie("chatglm_refresh_token").ok_or_else(|| missing(vendor, "refresh token"))?;
            fields.insert("refresh_token".into(), refresh);
            if let Some(access) = cookie("chatglm_token") {
                fields.insert("access_token".into(), access);
            }
            if let Some(user_id) = cookie("chatglm_user_id").or_else(|| text(script.get("user_id")))
            {
                fields.insert("user_id".into(), user_id);
            }
            let cookies = strict_purpose_header(capture, spec(vendor).cookie_urls)?;
            if !cookies.is_empty() {
                fields.insert("cookie".into(), cookies);
            }
        }
        WebVendor::Zai => {
            let origin = zai_login_origin(capture.origin.as_deref().unwrap_or(ZAI_GLOBAL_ORIGIN))
                .ok_or_else(|| LlmError::Config("Z.ai 登录页来源不受支持".to_string()))?;
            let auth_url = format!("{origin}/api/v1/auths/");
            let auth_cookies = strict_purpose_map(capture, &[&auth_url])?;
            let token = text(script.get("token"))
                .or_else(|| auth_cookies.get("token").cloned())
                .ok_or_else(|| missing(vendor, "登录令牌"))?;
            fields.insert("token".into(), token);
            fields.insert("login_origin".into(), origin.to_string());
            let chat_url = format!("{origin}/api/v2/chat/completions");
            let cookies = strict_purpose_header(capture, &[&chat_url])?;
            if !cookies.is_empty() {
                fields.insert("cookie".into(), cookies);
            }
        }
        WebVendor::Kimi => {
            // 真实 /apiv2 请求的授权头是唯一可信证据；localStorage 里的 token
            // 只是未证实的兜底（§16.2/§21.5）。
            let token = capture
                .authorization
                .clone()
                .map(strip_bearer)
                .or_else(|| text(script.get("authorization")).map(strip_bearer))
                .or_else(|| text(script.get("token")))
                .ok_or_else(|| missing(vendor, "access token"))?;
            fields.insert("token".into(), token);
            if let Some(refresh) = text(script.get("refresh_token")) {
                fields.insert("refresh_token".into(), refresh);
            }
            if let Some(device) = text(script.get("device_id")) {
                fields.insert("device_id".into(), device);
            } else {
                // 首次构造即固化一个稳定的设备身份：之后 access token 轮换不得改变它。
                fields.insert(
                    "device_id".into(),
                    format!(
                        "7{:016x}{:02x}",
                        rand::random::<u64>(),
                        rand::random::<u8>()
                    ),
                );
            }
            let cookies = strict_purpose_header(capture, spec(vendor).cookie_urls)?;
            if !cookies.is_empty() {
                fields.insert("cookie".into(), cookies);
            }
        }
        WebVendor::Yuanbao => {
            // 三个用途各自只用自己端点的材料（R20-06）：身份 / 目录 / 聊天。
            let identity = strict_purpose_header(capture, YUANBAO_IDENTITY_URLS)?;
            let models = strict_purpose_header(capture, YUANBAO_MODELS_URLS)?;
            let model_list = strict_purpose_header(capture, YUANBAO_MODEL_LIST_URLS)?;
            let chat = strict_purpose_header(capture, YUANBAO_CHAT_URLS)?;
            if identity.is_empty() {
                return Err(missing(vendor, "身份路径 Cookie"));
            }
            if models.is_empty() {
                return Err(missing(vendor, "/api/models 路径 Cookie"));
            }
            if model_list.is_empty() {
                return Err(missing(vendor, "/api/agent/model/list 路径 Cookie"));
            }
            if chat.is_empty() {
                return Err(missing(vendor, "聊天路径 Cookie"));
            }
            fields.insert("cookie_profile".into(), identity);
            fields.insert("cookie_models".into(), models);
            fields.insert("cookie_model_list".into(), model_list);
            fields.insert("cookie_chat".into(), chat);
            let user_id = text(script.get("user_id")).ok_or_else(|| missing(vendor, "账号 ID"))?;
            fields.insert("user_id".into(), user_id);
            if let Some(token) = text(script.get("token")) {
                fields.insert("token".into(), token);
            }
            // r41/r42：x-uskey 请求头必填（页面自己的 /api 请求携带，XHR/fetch
            // 包装捕获）——缺失=材料未齐，登录轮询继续等；绝不带空 uskey 进
            // 聊天（参数校验层 400）。风控指纹头（hy92/hy93/commit_tag）有则
            // 存：缺它们时服务端不报错，但模型侧被兜底话术拒答（r41 实证）。
            let uskey = text(script.get("uskey"))
                .ok_or_else(|| missing(vendor, "x-uskey 请求头（等待页面 /api 请求）"))?;
            fields.insert("uskey".into(), uskey);
            for name in ["hy92", "hy93", "commit_tag"] {
                if let Some(value) = text(script.get(name)) {
                    fields.insert(name.into(), value);
                }
            }
        }
        WebVendor::Mimo => {
            // 身份 / 配置 / 聊天三份材料各自取自己端点（R20-06）。
            let identity = strict_purpose_header(capture, MIMO_IDENTITY_URLS)?;
            let config = strict_purpose_header(capture, MIMO_CONFIG_URLS)?;
            let chat = strict_purpose_header(capture, MIMO_CHAT_URLS)?;
            if identity.is_empty() || config.is_empty() || chat.is_empty() {
                return Err(missing(vendor, "端点 Cookie（身份/配置/聊天）"));
            }
            let identity_map = strict_purpose_map(capture, MIMO_IDENTITY_URLS)?;
            let pick = |name: &str| {
                identity_map
                    .get(name)
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
            };
            // 2026-12-05 官网实测：真实登录 cookie 名是 xiaomichatbot_serviceToken；
            // xiaomichatbot_ph 的存储值带字面双引号（如 "abc…=="，26 位），而
            // 请求 URL 参数必须用去引号的裸值（24 位），带引号直接 401——只剥
            // 一对包裹引号（r1-P2），单侧/多重引号原样保留。
            let service = pick("xiaomichatbot_serviceToken")
                .or_else(|| pick("serviceToken"))
                .ok_or_else(|| missing(vendor, "xiaomichatbot_serviceToken"))?;
            let user_id = pick("userId").ok_or_else(|| missing(vendor, "userId"))?;
            // ph 必填（r1-P2/r2-P2）：优先取**聊天端点**采样（与聊天 Cookie
            // 头同源），身份端点兜底；缺失或剥引号后为空都算材料未齐（登录
            // 轮询继续），绝不能带空 ph 进聊天——URL 省略参数必然 401。
            let ph_stored = strict_purpose_map(capture, MIMO_CHAT_URLS)?
                .get("xiaomichatbot_ph")
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .or_else(|| pick("xiaomichatbot_ph"))
                .ok_or_else(|| missing(vendor, "xiaomichatbot_ph"))?;
            // 字段保存**原始值**（r2-P2：剥引号只在发送边界做一次，幂等）；
            // 这里只用剥后结果做非空校验。
            if util::strip_wrap_quotes(ph_stored.as_str()).is_empty() {
                return Err(missing(vendor, "xiaomichatbot_ph"));
            }
            fields.insert("service_token".into(), service);
            fields.insert("user_id".into(), user_id);
            fields.insert("xiaomichatbot_ph".into(), ph_stored);
            fields.insert("cookie_identity".into(), identity);
            fields.insert("cookie_config".into(), config);
            fields.insert("cookie_chat".into(), chat);
        }
        WebVendor::Minimax => {
            let origin = capture
                .origin
                .as_deref()
                .and_then(minimax_login_origin)
                .ok_or_else(|| LlmError::Config("MiniMax 登录页来源缺失或不受支持".to_string()))?;
            let token = text(script.get("token")).ok_or_else(|| missing(vendor, "登录令牌"))?;
            fields.insert("token".into(), token);
            fields.insert("login_origin".into(), origin.to_string());
            // 登录页 user_detail_agent 带出的 realUserID（形态校验与
            // vendors::valid_real_user_id 同判据：6–20 位纯数字且数值非零）。
            if let Some(real_user_id) = text(script.get("real_user_id"))
                .filter(|id| crate::web::vendors::valid_real_user_id(id))
            {
                fields.insert("real_user_id".into(), real_user_id);
            }
        }
    }

    let mut credential = WebCredential::new(vendor, fields);
    credential.updated_at = now_secs();
    // JWT 过期时间：优先 exp。
    if let Some(token) = credential
        .get("token")
        .or_else(|| credential.get("access_token"))
    {
        credential.expires_at = super::vendors::util::jwt_exp(token);
    }
    if let Some(refresh) = credential.get("refresh_token") {
        // refresh token 的 exp 是绝对过期；若没有 access 的 exp，用它兜底。
        if credential.expires_at.is_none() {
            credential.expires_at = super::vendors::util::jwt_exp(refresh);
        }
    }
    credential.validate()?;
    Ok(credential)
}

/// 账号指纹（供目录隔离/凭据状态记录）。
pub fn fingerprint(credential: &WebCredential) -> String {
    credential
        .vendor()
        .map(|vendor| account_fingerprint(vendor, credential))
        .unwrap_or_default()
}

#[cfg(test)]
fn cookie_header(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn strip_bearer(value: String) -> String {
    value
        .trim()
        .strip_prefix("Bearer ")
        .or_else(|| value.trim().strip_prefix("bearer "))
        .unwrap_or(value.trim())
        .to_string()
}

/// 「登录尚未完成」类错误的裸文案版本（用于跨端点的材料/歧义诊断）。
fn missing_raw(what: &str) -> LlmError {
    LlmError::Config(format!("登录尚未完成（{what}），请在登录页继续操作"))
}

fn missing(vendor: WebVendor, what: &str) -> LlmError {
    LlmError::Config(format!(
        "{} 登录尚未完成（缺少{what}），请在登录页继续操作",
        vendor.label()
    ))
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 三端点使用**可区分**的同名值（R24-11）：头串用（把配置/聊天头取自身份
    /// URL）会让正向断言失败，而不是靠共有值掩盖。
    fn mimo_capture(user_id: &str) -> LoginCapture {
        let identity = [
            ("xiaomichatbot_serviceToken", "svc-identity".to_string()),
            ("userId", user_id.to_string()),
            ("xiaomichatbot_ph", "ph-identity".to_string()),
        ];
        let config = [
            ("xiaomichatbot_serviceToken", "svc-config".to_string()),
            ("userId", format!("user-config-{user_id}")),
            ("xiaomichatbot_ph", "ph-config".to_string()),
        ];
        let chat = [
            ("xiaomichatbot_serviceToken", "svc-chat".to_string()),
            ("userId", format!("user-chat-{user_id}")),
            ("xiaomichatbot_ph", "ph-chat".to_string()),
        ];
        let urls: [(&str, &[(&str, String)]); 3] = [
            (MIMO_IDENTITY_URLS[0], &identity[..]),
            (MIMO_CONFIG_URLS[0], &config[..]),
            (MIMO_CHAT_URLS[0], &chat[..]),
        ];
        let mut cookies = BTreeMap::new();
        let mut cookies_by_url = BTreeMap::new();
        for (url, rows) in urls {
            let mut per = BTreeMap::new();
            for (name, value) in rows {
                per.insert(name.to_string(), value.clone());
                cookies.insert(name.to_string(), value.clone());
            }
            cookies_by_url.insert(url.to_string(), per);
        }
        LoginCapture {
            origin: None,
            script: json!({}),
            cookies,
            cookies_by_url,
            per_url: true,
            ambiguous_by_url: BTreeMap::new(),
            authorization: None,
        }
    }

    fn capture(script: Value, cookies: &[(&str, &str)]) -> LoginCapture {
        LoginCapture {
            origin: None,
            script,
            cookies: cookies
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
            cookies_by_url: BTreeMap::new(),
            per_url: false,
            ambiguous_by_url: BTreeMap::new(),
            authorization: None,
        }
    }

    #[test]
    fn deepseek_requires_token_and_cookie() {
        let spec = spec(WebVendor::DeepSeek);
        assert!(spec.extract_js.contains("userToken"));
        assert!(build_credential(
            WebVendor::DeepSeek,
            &capture(json!({"token": "t"}), &[("ds_session_id", "s")])
        )
        .is_ok());
        assert!(build_credential(
            WebVendor::DeepSeek,
            &capture(json!({"token": ""}), &[("ds_session_id", "s")])
        )
        .is_err());
    }

    #[test]
    fn glm_builds_refresh_from_cookie() {
        let credential = build_credential(
            WebVendor::Glm,
            &capture(
                json!({}),
                &[
                    ("chatglm_refresh_token", "refresh-token"),
                    ("chatglm_user_id", "u1"),
                    ("chatglm_token", "access"),
                    ("acw_tc", "waf"),
                ],
            ),
        )
        .unwrap();
        assert_eq!(credential.get("refresh_token"), Some("refresh-token"));
        assert_eq!(credential.get("user_id"), Some("u1"));
        assert!(credential.get("cookie").unwrap().contains("acw_tc=waf"));
    }

    #[test]
    fn zai_uses_only_the_observed_origins_endpoint_cookies() {
        let mut capture = capture(json!({}), &[("token", "wrong-host")]);
        capture.origin = Some(super::super::ZAI_CHINA_ORIGIN.to_string());
        capture.per_url = true;
        for (url, name, value) in [
            ("https://chat.z.ai/api/v1/auths/", "token", "wrong-host"),
            ("https://zchat.z.ai/api/v1/auths/", "token", "cn-token"),
            (
                "https://zchat.z.ai/api/v2/chat/completions",
                "acw_tc",
                "cn-chat",
            ),
        ] {
            assert!(spec(WebVendor::Zai).cookie_urls.contains(&url));
            capture
                .cookies_by_url
                .entry(url.to_string())
                .or_default()
                .insert(name.to_string(), value.to_string());
        }
        let credential = build_credential(WebVendor::Zai, &capture).unwrap();
        assert_eq!(
            credential.get("login_origin"),
            Some(super::super::ZAI_CHINA_ORIGIN)
        );
        assert_eq!(credential.get("token"), Some("cn-token"));
        assert_eq!(credential.get("cookie"), Some("acw_tc=cn-chat"));

        capture
            .cookies_by_url
            .remove("https://zchat.z.ai/api/v1/auths/");
        assert!(build_credential(WebVendor::Zai, &capture).is_err());
    }

    #[test]
    fn kimi_accepts_captured_authorization() {
        let mut capture = capture(json!({}), &[]);
        capture.authorization = Some("Bearer eyJhbGciOi.jwt.sig".to_string());
        let credential = build_credential(WebVendor::Kimi, &capture).unwrap();
        assert_eq!(credential.get("token"), Some("eyJhbGciOi.jwt.sig"));
    }

    #[test]
    fn minimax_stores_only_exact_agent_origins() {
        let mut capture = capture(
            json!({"token": "test-token", "real_user_id": "test-id"}),
            &[],
        );
        assert!(build_credential(WebVendor::Minimax, &capture).is_err());
        for origin in [
            super::super::MINIMAX_GLOBAL_ORIGIN,
            super::super::MINIMAX_CHINA_ORIGIN,
        ] {
            capture.origin = Some(origin.to_string());
            let credential = build_credential(WebVendor::Minimax, &capture).unwrap();
            assert_eq!(credential.get("login_origin"), Some(origin));
            assert_eq!(credential.get("token"), Some("test-token"));
            assert_eq!(credential.get("real_user_id"), None);
        }

        for origin in [
            "https://account.minimax.cn",
            "https://agent.minimax.cn.invalid",
            "https://agent.minimax.cn:8443",
        ] {
            capture.origin = Some(origin.to_string());
            assert!(build_credential(WebVendor::Minimax, &capture).is_err());
        }
    }

    #[test]
    fn yuanbao_captures_cookies_only_for_their_request_urls() {
        let spec = spec(WebVendor::Yuanbao);
        let mut capture = capture(json!({"user_id": "42", "uskey": "cap-uskey"}), &[]);
        capture.per_url = true;
        for (url, value) in [
            (spec.cookie_urls[0], "profile"),
            (spec.cookie_urls[1], "chat"),
            (spec.cookie_urls[2], "models"),
            (spec.cookie_urls[3], "model-list"),
        ] {
            capture.cookies_by_url.insert(
                url.to_string(),
                BTreeMap::from([("sid".to_string(), value.to_string())]),
            );
        }
        let credential = build_credential(WebVendor::Yuanbao, &capture).unwrap();
        assert_eq!(credential.get("cookie_profile"), Some("sid=profile"));
        assert_eq!(credential.get("cookie_identity"), None);
        assert_eq!(credential.get("cookie_chat"), Some("sid=chat"));
        assert_eq!(credential.get("cookie_models"), Some("sid=models"));
        assert_eq!(credential.get("cookie_model_list"), Some("sid=model-list"));
        assert_eq!(credential.get("user_id"), Some("42"));
        // r41：x-uskey 请求头必填并随凭据保存。
        assert_eq!(credential.get("uskey"), Some("cap-uskey"));
        capture.script = json!({"token": "only-token"});
        assert!(build_credential(WebVendor::Yuanbao, &capture).is_err());
        // Cookie 齐全时也要等页面发起带 x-uskey 的请求，下一轮采到即可继续。
        capture.script = json!({"user_id": "42"});
        let err = build_credential(WebVendor::Yuanbao, &capture).unwrap_err();
        assert!(err.to_string().contains("x-uskey"));
        capture.script = json!({"user_id": "42", "uskey": "cap-uskey"});
        assert!(build_credential(WebVendor::Yuanbao, &capture).is_ok());
        let profile = capture
            .cookies_by_url
            .remove(YUANBAO_IDENTITY_URLS[0])
            .unwrap();
        capture.cookies_by_url.insert(
            "https://yuanbao.tencent.com/api/userinfo/getuserconfig".into(),
            profile,
        );
        assert!(build_credential(WebVendor::Yuanbao, &capture).is_err());
    }

    #[test]
    fn mimo_requires_service_token_and_user() {
        // 缺 userId：逐端点材料齐全但身份端点缺字段（R23-12）。
        assert!(build_credential(WebVendor::Mimo, &mimo_capture("")).is_err());
        let credential = build_credential(WebVendor::Mimo, &mimo_capture("42")).unwrap();
        assert_eq!(credential.get("service_token"), Some("svc-identity"));
        assert_eq!(credential.get("user_id"), Some("42"));
        // ph 取聊天端点采样（r2-P2：与聊天 Cookie 头同源）。
        assert_eq!(credential.get("xiaomichatbot_ph"), Some("ph-chat"));
        // 三份用途头必须**完整等于**各自 URL 的材料（R24-11）：任何一份取错
        // URL（同名共有字段）都会让断言失败。
        // 三份用途头必须**完整等于**各自 URL 的材料（R24-11）：任何一份取错
        // URL（同名共有字段）都会让断言失败。头串按键名排序拼接（BTreeMap）。
        assert_eq!(
            credential.get("cookie_identity"),
            Some(
                "userId=42; xiaomichatbot_ph=ph-identity; xiaomichatbot_serviceToken=svc-identity"
            )
        );
        assert_eq!(
            credential.get("cookie_config"),
            Some("userId=user-config-42; xiaomichatbot_ph=ph-config; xiaomichatbot_serviceToken=svc-config")
        );
        assert_eq!(
            credential.get("cookie_chat"),
            Some("userId=user-chat-42; xiaomichatbot_ph=ph-chat; xiaomichatbot_serviceToken=svc-chat")
        );
    }

    #[test]
    fn mimo_strips_quoted_ph_from_stored_cookie() {
        // 2026-12-05 官网实测：xiaomichatbot_ph 存储值带字面双引号，请求 URL
        // 参数必须用去引号裸值，带引号直接 401。只剥一对包裹引号（r1-P2）。
        let mut capture = mimo_capture("42");
        capture
            .cookies_by_url
            .get_mut(MIMO_CHAT_URLS[0])
            .unwrap()
            .insert(
                "xiaomichatbot_ph".into(),
                "\"xMMgi26mQ8Gr5INwbobUBw==\"".into(),
            );
        // r2-P2：字段保存原始值（含引号），剥引号收口在发送边界（mimo.rs），
        // 幂等——存什么发什么前的规范化只发生一次。
        let credential = build_credential(WebVendor::Mimo, &capture).unwrap();
        assert_eq!(
            credential.get("xiaomichatbot_ph"),
            Some("\"xMMgi26mQ8Gr5INwbobUBw==\"")
        );
        // 单侧引号不是已知形状，原样保留（r1-P2）。
        let mut capture = mimo_capture("42");
        capture
            .cookies_by_url
            .get_mut(MIMO_CHAT_URLS[0])
            .unwrap()
            .insert(
                "xiaomichatbot_ph".into(),
                "\"xMMgi26mQ8Gr5INwbobUBw==".into(),
            );
        let credential = build_credential(WebVendor::Mimo, &capture).unwrap();
        assert_eq!(
            credential.get("xiaomichatbot_ph"),
            Some("\"xMMgi26mQ8Gr5INwbobUBw==")
        );
        // ph 只在聊天端点采样：身份端点缺 ph 而聊天端点有 → 仍可用（r2-P2 同源）。
        let mut capture = mimo_capture("42");
        capture
            .cookies_by_url
            .get_mut(MIMO_IDENTITY_URLS[0])
            .unwrap()
            .remove("xiaomichatbot_ph");
        let credential = build_credential(WebVendor::Mimo, &capture).unwrap();
        assert_eq!(credential.get("xiaomichatbot_ph"), Some("ph-chat"));
        // 两处都没有 ph：材料未齐（r1-P2 必填），不是可省略字段。
        let mut capture = mimo_capture("42");
        for url in [MIMO_CHAT_URLS[0], MIMO_IDENTITY_URLS[0]] {
            capture
                .cookies_by_url
                .get_mut(url)
                .unwrap()
                .remove("xiaomichatbot_ph");
        }
        let error = build_credential(WebVendor::Mimo, &capture).unwrap_err();
        assert!(
            format!("{error}").contains("xiaomichatbot_ph"),
            "期望 xiaomichatbot_ph 错误，实际: {error}"
        );
    }

    #[test]
    fn mimo_missing_identity_fields_fail_per_field() {
        // 只改身份端点：缺 userId（R24-11）。
        let mut capture = mimo_capture("42");
        capture
            .cookies_by_url
            .get_mut(MIMO_IDENTITY_URLS[0])
            .unwrap()
            .remove("userId");
        let error = build_credential(WebVendor::Mimo, &capture).unwrap_err();
        assert!(
            format!("{error}").contains("userId"),
            "期望 userId 错误，实际: {error}"
        );
        // 只改身份端点：缺 xiaomichatbot_serviceToken。
        let mut capture = mimo_capture("42");
        capture
            .cookies_by_url
            .get_mut(MIMO_IDENTITY_URLS[0])
            .unwrap()
            .remove("xiaomichatbot_serviceToken");
        let error = build_credential(WebVendor::Mimo, &capture).unwrap_err();
        assert!(
            format!("{error}").contains("xiaomichatbot_serviceToken"),
            "期望 xiaomichatbot_serviceToken 错误，实际: {error}"
        );
    }

    #[test]
    fn mimo_rejects_flat_capture() {
        // 扁平输入（旧协议）在多用途厂商上必须被拒绝（R22-03）。
        assert!(build_credential(
            WebVendor::Mimo,
            &capture(
                json!({}),
                &[
                    ("xiaomichatbot_serviceToken", "s"),
                    ("userId", "42"),
                    ("xiaomichatbot_ph", "p"),
                ],
            ),
        )
        .is_err());
    }

    #[test]
    fn cookie_header_skips_empty_values() {
        let mut cookies = BTreeMap::new();
        cookies.insert("a".to_string(), "1".to_string());
        cookies.insert("b".to_string(), "  ".to_string());
        assert_eq!(cookie_header(&cookies), "a=1");
    }
}
