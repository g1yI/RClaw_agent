package ai.rclaw.app

import android.annotation.SuppressLint
import android.app.AlertDialog
import android.content.Intent
import android.net.Uri
import android.net.http.SslError
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.util.Log
import android.view.ViewGroup
import android.webkit.ConsoleMessage
import android.webkit.CookieManager
import android.webkit.JsPromptResult
import android.webkit.JsResult
import android.webkit.RenderProcessGoneDetail
import android.webkit.SslErrorHandler
import android.webkit.WebChromeClient
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import org.json.JSONObject
import java.io.File
import java.io.RandomAccessFile
import java.net.URI
import java.net.URISyntaxException

/**
 * 免费网页模型的全自动登录窗口（设计稿 §23.3 / §24.2）。
 *
 * 独立进程 `:weblogin` + 独立 WebView 数据目录（`setDataDirectorySuffix`），
 * 与 agent WebView 的 CookieManager 完全隔离；只把**本次会话**的提取结果通过
 * 显式广播回传主进程，然后清空并结束进程。
 *
 * - 只有精确 HTTPS origin（厂商登录域）上的页面允许提取；中间跳转页一律跳过；
 * - 只回传成功且字段完整的凭据；取消/超时/失败只回传状态；
 * - 结束后由独立 Handler 删除本会话目录并结束进程（不依赖会被清理的轮询 Handler）。
 */
class WebLoginActivity : ComponentActivity() {
    companion object {
        private const val LOG_TAG = "web_login"
        private const val LOGIN_CANCELLED = "登录已取消"
        private const val LOGIN_TIMEOUT_MS = 600_000L
        private const val ZAI_CHINA_ORIGIN = "https://zchat.z.ai"
        private const val MINIMAX_CHINA_ORIGIN = "https://agent.minimax.cn"
        private const val MINIMAX_GLOBAL_ORIGIN = "https://agent.minimax.io"
        // 旧 WebView 兼容垫片是登录功能的一部分，release 同样启用。诊断日志可单独关闭。
        private const val WEB_LOGIN_DIAGNOSTICS = true
        private const val DEBUG_LINE_BYTES = 2 * 1024
        private const val DEBUG_FILE_BYTES = 256 * 1024
        /** 会话内 intent 回退页的加载上限（r1-P1-4：防回退页反复触发深链）。 */
        private const val INTENT_FALLBACK_LOAD_LIMIT = 3
        private const val LEGACY_WEBVIEW_SHIM = """
            (function (origin) {
                'use strict';
                if (window !== window.top || window.location.origin !== origin) return;

                function defineIfMissing(target, name, value) {
                    if (typeof target[name] === 'undefined') {
                        Object.defineProperty(target, name, {value: value, writable: true, configurable: true});
                    }
                }

                if (typeof AbortSignal !== 'undefined' && typeof AbortController === 'function') {
                    defineIfMissing(AbortSignal, 'timeout', function (milliseconds) {
                        var delay = Math.trunc(+milliseconds);
                        if (!isFinite(delay) || delay < 0 || delay > Number.MAX_SAFE_INTEGER) {
                            throw new TypeError('Invalid AbortSignal timeout');
                        }
                        var controller = new AbortController();
                        function schedule(remaining) {
                            var interval = Math.min(remaining, 2147483647);
                            setTimeout(function () {
                                if (remaining > interval) schedule(remaining - interval);
                                else controller.abort(new DOMException('The operation timed out', 'TimeoutError'));
                            }, interval);
                        }
                        schedule(delay);
                        return controller.signal;
                    });
                }

                // 仅支持 JSON 数据，循环引用、transfer 和特殊对象无法按原生语义复制。
                defineIfMissing(window, 'structuredClone', function (value, options) {
                    if (options && options.transfer != null && Array.from(options.transfer).length) {
                        throw new DOMException('Transfer is not supported', 'DataCloneError');
                    }
                    if (value === undefined) return undefined;
                    return JSON.parse(JSON.stringify(value));
                });

                defineIfMissing(String.prototype, 'replaceAll', function (search, replacement) {
                    if (this == null) throw new TypeError('Invalid replaceAll receiver');
                    if (search != null) {
                        var match = search[Symbol.match];
                        var isRegExp = match === undefined
                            ? Object.prototype.toString.call(search) === '[object RegExp]'
                            : Boolean(match);
                        if (isRegExp) {
                            var flags = search.flags;
                            if (flags == null || String(flags).indexOf('g') < 0) {
                                throw new TypeError('replaceAll requires a global RegExp');
                            }
                        }
                        var replace = search[Symbol.replace];
                        if (replace != null) return Reflect.apply(replace, search, [this, replacement]);
                    }
                    if (typeof this === 'symbol' || typeof search === 'symbol') {
                        throw new TypeError('Cannot convert a Symbol to a string');
                    }
                    var literal = String(search).replace(/[.*+?^{}()$|[\]\\]/g, '\\$&');
                    return String(this).replace(new RegExp(literal, 'g'), replacement);
                });

                defineIfMissing(Array.prototype, 'at', function (index) {
                    if (this == null) throw new TypeError('Invalid Array.at receiver');
                    var length = Math.min(Math.max(Math.trunc(+this.length) || 0, 0), Number.MAX_SAFE_INTEGER);
                    var offset = Math.trunc(+index) || 0;
                    if (offset < 0) offset += length;
                    return offset >= 0 && offset < length ? this[offset] : undefined;
                });

                defineIfMissing(Object, 'hasOwn', function (object, key) {
                    return Object.prototype.hasOwnProperty.call(object, key);
                });
            })
        """
        /** 串行化：同一时刻只允许一个登录会话（新进程/同一进程复用都适用）。 */
        private val inSession = java.util.concurrent.atomic.AtomicBoolean(false)
        /** WebView 数据目录后缀在一个进程里只能设置一次：设置过就拒绝新会话。 */
        private val dataDirClaimed = java.util.concurrent.atomic.AtomicBoolean(false)
        const val EXTRA_SESSION = "session"
        const val EXTRA_VENDOR = "vendor"
        const val EXTRA_URL = "url"
        /**
         * 提取/轮询门的目标 origin（Rust 侧 vendor.api_origin()）。
         *
         * 2026-12-09 起 mimo 登录起始 URL 是 account.xiaomi.com 的 passport
         * 链（API 401 loginUrl，https callback 带服务端预算 sign），起始 host
         * 不再等于厂商域——originHost 必须显式传入，否则回到 mimo.mi.com 后
         * allowedNavigationOrigin 判 null，提取/轮询永不开动（登录永不完成）。
         * 空值回落起始 URL host（旧语义，兼容本地旧宿主）。
         */
        const val EXTRA_ORIGIN = "origin"
        /** 登录落回厂商域后的「回站」目标（vendor.login_url()；一次性 reload 用）。 */
        const val EXTRA_HOME = "home"
        const val EXTRA_COMPLETE = "complete_js"
        const val EXTRA_EXTRACT = "extract_js"
        /** 允许回传的 cookie 名（逗号分隔，来自 Rust 侧 LoginSpec）。 */
        const val EXTRA_COOKIES = "cookies"
        /** 逐端点 cookie URL（逗号分隔，A07）：只读这些端点会携带的 cookie。 */
        const val EXTRA_COOKIE_URLS = "cookie_urls"
        /** Cookie 型厂商：capture 该端点会携带的全部 cookie（不按名单过滤）。 */
        const val EXTRA_COOKIES_ALL = "cookies_all"
        const val EXTRA_MODE = "mode"
        const val EXTRA_PAGE = "page"
        const val ACTION_RESULT = "ai.rclaw.app.WEB_LOGIN_RESULT"
        const val ACTION_CANCEL = "ai.rclaw.app.WEB_LOGIN_CANCEL"
    }

    private var webView: WebView? = null
    private var siteDialog: AlertDialog? = null
    private lateinit var session: String
    private lateinit var vendor: String
    private lateinit var completeJs: String
    private lateinit var extractJs: String
    private val handler = Handler(Looper.getMainLooper())
    /** 退出专用 Handler：不受 onDestroy 的 removeCallbacks 影响。 */
    private val exitHandler = Handler(Looper.getMainLooper())
    private var finished = false
    private var captchaPolls = 0
    /** login | captcha（Z.ai 运行时人机验证，§21.1）。 */
    private var mode = "login"
    /** 本 Activity 是否取得了进程级占位（未取得者不得释放别人的占位）。 */
    private var claimed = false
    /** 初始登录 host，用来限定当前会话所属的厂商域。 */
    private var originHost = ""
    /** 允许回传的 cookie 名白名单：额外 cookie 不越过登录隔离边界（A07）。 */
    private var allowedCookies: Set<String> = emptySet()
    /** 逐端点 cookie URL：cookie 按「端点会携带」读取，不取整个 profile。 */
    private var cookieUrls: List<String> = emptyList()
    private var cookiesAll = false
    /** 主 frame 文档代次：每次 onPageStarted 递增；提取与取 cookie 必须同代次。 */
    private var pageGeneration = 0
    // 轮询看门狗状态（2026-12-05 真机回归缺陷）：poll 的续排全部依赖
    // evaluateJavascript 回调被投递——回调一旦丢失（renderer 忙/页面切换竞争）
    // 轮询链永久死亡，complete_js 再真也不会再 verify（真机表现为登录完成后
    // 窗口永不自动关闭，直到用户按返回）。
    private var lastPollTickMs = SystemClock.elapsedRealtime()
    // 轮询轮次令牌：poll() 每次进入自增；回调（JS 采样/verify 回执）只处理
    // 与当前轮次相等的结果，陈旧结果静默丢弃、不再续排——看门狗复活新轮后，
    // 旧轮的迟到回调不得再进 verifyExecutor 或与新轮竞争续排（2026-12-05
    // 对拍修正：光有看门狗不使旧轮失效，同代同源的迟到回调会与新回调双进校验）。
    private var pollEpoch = 0L
    // 单一调度权（r11-P1）：true = 队列里已有一个待触发的 poll()。所有续排
    // 必须经 scheduleNextPoll() 去重，看门狗见 true 就不接管——否则看门狗会
    // 与已续排的下一轮同时开轮，两轮各自入队校验、互相作废有效回执。
    private var pendingPoll = false
    // 当前在飞校验的轮次（-1 = 无）。回执只有等于自己启动轮次才可清除——
    // 陈旧回执清共享布尔曾让看门狗在真校验在飞时误判空闲（r11-P1 演算）。
    private var verifyInFlightEpoch = -1L
    private var lastOffOriginHost = ""
    /** 会话内是否出现过非厂商域页面（passport 链路标记；回站 reload 兜底的门槛）。 */
    private var sawOffOrigin = false
    /** 回站后 complete 持续为假的连续轮数（达到阈值触发一次性 reload）。 */
    private var silentVendorTicks = 0
    /** 会话内「回站 reload」是否已用过（一次性，防循环）。 */
    private var reloadedAfterLogin = false
    /** 回站 reload 的目标 URL（EXTRA_HOME，vendor.login_url()）。 */
    private var homeUrl = ""
    /** 轮询计数（诊断快照节流用）。 */
    private var pollTick = 0
    /** 主帧深链拦截提示的节流（同一页连发深链不刷屏；null = 尚未提示过，r1-P2）。 */
    private var lastExternalBlockToastMs: Long? = null
    /** 会话内已加载过的 intent 回退目标（r1-P1-4 去重：同一目标只加载一次）。 */
    private val loadedFallbackUrls = mutableSetOf<String>()
    /** 本次验证码内联文档的会话标记（r2-P1-3）：pollCaptcha 只认带标记的文档。 */
    private var captchaDocToken: String = java.util.UUID.randomUUID().toString()
    /** 首次验证码内联文档是否已开始装载（r3-P1-2：后续主帧装载即终止）。 */
    private var captchaDocStarted = false
    private var cancelReceiver: android.content.BroadcastReceiver? = null
    /** 校验工作线程（单线程串行）：verifyWebLogin 的网络等待不占用 UI 线程（R15-01）。 */
    private val verifyExecutor: java.util.concurrent.ExecutorService =
        java.util.concurrent.Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "rclaw-weblogin-verify").apply { isDaemon = true }
        }

    @SuppressLint("SetJavaScriptEnabled")
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        session = intent.getStringExtra(EXTRA_SESSION) ?: ""
        vendor = intent.getStringExtra(EXTRA_VENDOR) ?: ""
        mode = intent.getStringExtra(EXTRA_MODE) ?: "login"
        val url = intent.getStringExtra(EXTRA_URL) ?: ""
        val page = intent.getStringExtra(EXTRA_PAGE) ?: ""
        completeJs = intent.getStringExtra(EXTRA_COMPLETE) ?: "false"
        extractJs = intent.getStringExtra(EXTRA_EXTRACT) ?: "({})"
        allowedCookies = (intent.getStringExtra(EXTRA_COOKIES) ?: "")
            .split(",")
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .toSet()
        cookieUrls = (intent.getStringExtra(EXTRA_COOKIE_URLS) ?: "")
            .split(",")
            .map { it.trim() }
            .filter { it.isNotEmpty() }
        cookiesAll = (intent.getStringExtra(EXTRA_COOKIES_ALL) ?: "") == "1"
        homeUrl = intent.getStringExtra(EXTRA_HOME) ?: ""
        // 领取必须发生在占进程级状态之前（R24-01）：宿主把「已领取（pid）」当作
        // 唯一不能放槽的状态，未领取的会话按取消处理。领取/取消都在与 Rust 侧
        // 相同的跨进程锁目录内串行。
        if (session.isEmpty()) {
            finished = true
            finishAndRemoveTask()
            return
        }
        if (!claimHandshake()) {
            // 登记缺失/已被取消：只结束自身，不广播、不杀进程（可能是别人的进程）。
            finished = true
            finishAndRemoveTask()
            return
        }
        if (!inSession.compareAndSet(false, true)) {
            // 本进程已有活动会话：放弃本次领取，只结束自己，绝不打断正在使用的登录。
            abortClaim()
            finished = true
            finishAndRemoveTask()
            return
        }
        claimed = true
        Log.w(LOG_TAG, "handshake_claimed session=$session")
        writeDebugEvent("handshake_claimed", "mode=$mode")
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                debugWarning("back_cancel_requested")
                finishWith(error = LOGIN_CANCELLED)
            }
        })
        if ((mode == "login" && url.isEmpty()) ||
            (mode == "captcha" && page.isEmpty())
        ) {
            // 已取得进程占位（R25-01）：保留 PID，走进程退出的失败路径；改回
            // aborted 会让宿主在旧 Activity 还活着时提前放槽。
            finishWith(error = "登录参数缺失")
            return
        }
        // 必须在任何 WebView / CookieManager 初始化之前设置独立数据目录。
        if (Build.VERSION.SDK_INT < 29) {
            finishWith(error = "unsupported: 系统版本过低，无法隔离登录数据目录")
            return
        }
        if (!dataDirClaimed.compareAndSet(false, true)) {
            // 同一进程已设置过数据目录（上一个会话刚结束、进程还没退出）：
            // 再设置会抛异常，直接按 unsupported 回传，由宿主稍后重试新进程。
            finishWith(error = "unsupported: 登录进程正在退出，请稍后重试")
            return
        }
        val suffix = "weblogin-$session"
        try {
            WebView.setDataDirectorySuffix(suffix)
            Log.w(LOG_TAG, "suffix_set suffix=$suffix")
        } catch (error: Throwable) {
            Log.e(LOG_TAG, "suffix_failed type=${error.javaClass.simpleName}")
            finishWith(error = "unsupported: 无法建立独立数据目录")
            return
        }
        originHost = if (mode == "captcha") {
            "chat.z.ai"
        } else {
            // 提取/轮询门以宿主显式传入的厂商 origin 为准（EXTRA_ORIGIN）：
            // 起始 URL 可能是 passport 域（account.xiaomi.com），起始 host 不再
            // 等于厂商域；extra 为空回落起始 URL host（旧宿主兼容）。
            val originExtra = intent.getStringExtra(EXTRA_ORIGIN) ?: ""
            val explicit = try {
                URI(originExtra).host
            } catch (_: Throwable) {
                null
            }
            explicit?.takeIf { it.isNotEmpty() } ?: (Uri.parse(url).host ?: "")
        }
        if (originHost.isEmpty()) {
            finishWith(error = "登录参数缺失")
            return
        }
        // 进程身份尽早登记（R20-04）：即使随后崩溃/被系统回收（没有结束帧），宿主
        // 也能按 pid 观测真实退出并清理本会话目录；结束帧只是收尾信号。
        try {
            val started = JSONObject()
            started.put("session", session)
            started.put("state", "started")
            started.put("pid", android.os.Process.myPid())
            sendWebLoginResult(started.toString())
        } catch (_: Throwable) {
        }
        // 取消接收器先于 WebView 创建（R24-01）：注册完成后再核验 abort，
        // 此后取消一定能被接收器接住，不会出现「取消后仍创建 WebView」的窗口。
        val receiver = object : android.content.BroadcastReceiver() {
            override fun onReceive(context: android.content.Context?, intent: Intent?) {
                if (intent?.getStringExtra(EXTRA_SESSION) == session) {
                    finishWith(error = LOGIN_CANCELLED)
                }
            }
        }
        cancelReceiver = receiver
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(
                receiver,
                android.content.IntentFilter(ACTION_CANCEL),
                android.content.Context.RECEIVER_NOT_EXPORTED,
            )
        } else {
            registerReceiver(receiver, android.content.IntentFilter(ACTION_CANCEL))
        }
        // 注册后复查 abort（R23-02）：命中即收尾（此时尚未创建 WebView）。
        try {
            val abortMarker = java.io.File(filesDir, "weblogin-$session.abort")
            if (abortMarker.exists()) {
                finishWith(error = LOGIN_CANCELLED)
                return
            }
        } catch (_: Throwable) {
        }
        val view = try {
            // 旧版 WebView 只计算带后缀的缓存路径，Crashpad 创建子目录前需要父目录。
            val directoryName = "webview_$suffix"
            val dataReady = getDir(directoryName, MODE_PRIVATE).isDirectory
            val sessionCache = java.io.File(cacheDir, directoryName)
            val cacheReady = sessionCache.mkdirs() || sessionCache.isDirectory
            if (!dataReady || !cacheReady) {
                Log.e(LOG_TAG, "directory_setup_failed dataReady=$dataReady cacheReady=$cacheReady")
                finishWith(error = "无法创建独立登录目录，请检查存储空间后重试")
                return
            }
            // 仅调试构建开启远程调试；发布版登录页不暴露调试接口。
            val debuggable =
                (applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0
            if (debuggable) {
                WebView.setWebContentsDebuggingEnabled(true)
            }
            Log.w(LOG_TAG, "webview_ctor_begin")
            WebView(this).also { Log.w(LOG_TAG, "webview_ctor_done") }
        } catch (error: RuntimeException) {
            Log.e(LOG_TAG, "init_failed type=${error.javaClass.simpleName}")
            finishWith(error = "无法初始化登录窗口，请检查系统 WebView 后重试")
            return
        }

        webView = view
        setContentView(view)
        Log.w(LOG_TAG, "content_set")
        view.settings.javaScriptEnabled = true
        view.settings.domStorageEnabled = true
        view.settings.databaseEnabled = true
        if (mode == "login" && (vendor == "mimo-web" || vendor == "glm-web")) {
            view.settings.userAgentString =
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 " +
                    "(KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        }
        CookieManager.getInstance().setAcceptCookie(true)
        CookieManager.getInstance().setAcceptThirdPartyCookies(view, true)
        val zaiLogin = mode == "login" && vendor == "zai-web"
        val regionalOrigin = when {
            zaiLogin -> ZAI_CHINA_ORIGIN
            mode == "login" && vendor == "minimax-web" -> MINIMAX_CHINA_ORIGIN
            else -> null
        }
        val shimOrigin = "https://${originHost.lowercase(java.util.Locale.ROOT)}"
        val shimScript = if (mode == "login" || mode == "captcha") {
            legacyShimScript(shimOrigin)
        } else {
            null
        }
        val fallbackShim = if (
            shimScript != null && WebViewFeature.isFeatureSupported(WebViewFeature.DOCUMENT_START_SCRIPT)
        ) {
            WebViewCompat.addDocumentStartJavaScript(view, shimScript, setOf(shimOrigin))
            if (regionalOrigin != null && shimOrigin != regionalOrigin) {
                WebViewCompat.addDocumentStartJavaScript(
                    view, legacyShimScript(regionalOrigin), setOf(regionalOrigin),
                )
            }
            null
        } else {
            shimScript
        }
        if (WEB_LOGIN_DIAGNOSTICS && shimScript != null) {
            val method = when {
                fallbackShim == null -> "document_start"
                mode == "captcha" -> "inline"
                else -> "page_started"
            }
            debugWarning("shim_path", "mode=$mode method=$method")
        }
        // 登录页控制台可能包含账号数据，诊断只使用宿主事件。
        if (WEB_LOGIN_DIAGNOSTICS && shimScript != null) {
            view.webChromeClient = object : WebChromeClient() {
                override fun onConsoleMessage(message: ConsoleMessage): Boolean = true

                // 保持未设置 WebChromeClient 时默认不弹 JavaScript 对话框的行为。
                override fun onJsAlert(view: WebView, url: String, message: String, result: JsResult): Boolean {
                    result.confirm()
                    return true
                }

                override fun onJsBeforeUnload(view: WebView, url: String, message: String, result: JsResult): Boolean {
                    result.confirm()
                    return true
                }

                override fun onJsConfirm(view: WebView, url: String, message: String, result: JsResult): Boolean {
                    result.cancel()
                    return true
                }

                override fun onJsPrompt(
                    view: WebView,
                    url: String,
                    message: String,
                    defaultValue: String?,
                    result: JsPromptResult,
                ): Boolean {
                    result.cancel()
                    return true
                }
            }
        }
        view.webViewClient = object : WebViewClient() {
            override fun onPageStarted(
                view: WebView?,
                url: String?,
                favicon: android.graphics.Bitmap?,
            ) {
                super.onPageStarted(view, url, favicon)
                // 新文档开始加载：旧代次的提取结果全部作废（A07）。
                pageGeneration += 1
                // 回站 reload 兜底计时绑定主帧导航：换页即清零（离开候选落点
                // 的连续计时失效，评审 r4 P1-01）。
                silentVendorTicks = 0
                // passport 链路标记（评审 r5 P2-01）：轮询间隔 ~1.2s，快速 SSO
                // 可能在两轮之间完成 passport 往返——主帧 host 直接判，不依赖
                // 轮询采样到外域。
                val frameHost = try {
                    URI(url ?: "").host?.lowercase(java.util.Locale.ROOT)
                } catch (_: Throwable) {
                    null
                }
                if (frameHost != null &&
                    (frameHost == "xiaomi.com" || frameHost.endsWith(".xiaomi.com"))
                ) {
                    sawOffOrigin = true
                }
                if (mode == "login" && fallbackShim != null && !finished) {
                    view?.let { injectFallbackShim(it, url) }
                }
                if (mode == "captcha" && !finished) {
                    if (!captchaDocStarted) {
                        captchaDocStarted = true
                    } else {
                        // 回调门拦不住主帧 POST（r3-P1-2）：任何后续主帧装载
                        //（含同源换页）都终止验证会话。
                        debugWarning("captcha_page_replaced", "generation=$pageGeneration")
                        view?.stopLoading()
                        finishWith(error = "验证页被跳转，请重试")
                    }
                }
                debugWarning("page_started", "generation=$pageGeneration")
            }

            override fun onPageCommitVisible(view: WebView, url: String) {
                if (finished) return
                debugWarning("page_committed", "generation=$pageGeneration")
                // 旧 provider 的 page-start 回调可能还在上一份文档，提交后幂等补试。
                if (mode == "login" && fallbackShim != null) {
                    injectFallbackShim(view, url)
                }
            }

            override fun onPageFinished(view: WebView, url: String) {
                writeDebugEvent("page_finished", "generation=$pageGeneration")
            }

            override fun onReceivedError(
                view: WebView,
                request: WebResourceRequest,
                error: WebResourceError,
            ) {
                if (finished || !request.isForMainFrame) return
                debugWarning("main_frame_error", "code=${error.errorCode}")
                finishWith(error = "登录页加载失败（WebView ${error.errorCode}），请检查网络后重试")
            }

            override fun onReceivedHttpError(
                view: WebView,
                request: WebResourceRequest,
                response: WebResourceResponse,
            ) {
                if (!finished && request.isForMainFrame) {
                    debugWarning("main_frame_http_error", "status=${response.statusCode}")
                }
            }

            override fun onReceivedSslError(view: WebView, handler: SslErrorHandler, error: SslError) {
                debugWarning("ssl_error", "code=${error.primaryError}")
                handler.cancel()
            }

            override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
                val fields = "didCrash=${detail.didCrash()}"
                Log.e(LOG_TAG, "renderer_gone $fields")
                writeDebugEvent("renderer_gone", fields)
                finishWith(error = "登录页渲染进程已退出，请重试或更新系统 WebView")
                return true
            }

            override fun shouldOverrideUrlLoading(
                target: WebView?,
                request: android.webkit.WebResourceRequest?,
            ): Boolean {
                // 终态后导航不再产生任何副作用：一律消费掉（r1-P2）。
                if (finished) return true
                val requestUrl = request?.url ?: return false
                // 验证码模式：宿主内联文档不得被任何回调主帧导航替换
                //（r2-P1-3）——含 https；SDK 的子帧不受影响。
                if (mode == "captcha" && request.isForMainFrame) {
                    debugWarning("captcha_mainframe_blocked", "scheme=${requestUrl.scheme}")
                    return true
                }
                // 网页导航留在登录窗内：登录窗是唯一会话载体，外跳后用户回不
                // 来、提取链也断（2026-12-08 mimo 实测：验证码提交后的深链把人
                // 甩到系统浏览器）。桌面 WebView2 同样窗内装载；提取仍只在厂商
                // https origin 上进行，外域页只是展示。导航回调只放行 https
                //（r7-P2-1）：debug 与 release 的明文策略共用 NSC 配置，明文
                // 主帧统一取消。
                if (requestUrl.scheme.equals("https", true)) return false
                if (!request.isForMainFrame) return true
                // http 明文主帧：小米 passport 的 OAuth callback 注册的就是
                // 明文回调（2026-12-09 真机日志实锤：验证码提交后 JS 跳
                // http://mimo.mi.com/sts，被拦截即登录链死亡；该端点 http 侧
                // 本就 307 自升 https）。升级为 https 后窗内装载——**不发明文
                // 请求**（NSC 明文拒绝不变），只是把同一 URL 的 scheme 换掉。
                if (requestUrl.scheme.equals("http", true)) {
                    val upgraded = requestUrl.buildUpon().scheme("https").toString()
                    debugWarning("http_upgraded", "host=${requestUrl.host}")
                    if (target == null) return true
                    target.loadUrl(upgraded)
                    return true
                }
                // 其余非 https 主帧（厂商深链/App 唤起）：取消并留在当前页，
                // 不再交给系统浏览器。
                debugWarning("external_blocked", "scheme=${requestUrl.scheme} host=${requestUrl.host}")
                // intent:// 带 S.browser_fallback_url 时按浏览器惯例在窗内
                // 加载回退 https 页（只限登录模式：验证码文档不得被替换，
                // r1-P1-3）；同一目标只加载一次、会话有上限（r1-P1-4）。
                var fallbackUsed = false
                if (mode == "login") {
                    val fallback = intentFallbackUrl(requestUrl.toString())
                    if (target != null &&
                        fallback != null &&
                        !loadedFallbackUrls.contains(fallback) &&
                        loadedFallbackUrls.size < INTENT_FALLBACK_LOAD_LIMIT
                    ) {
                        loadedFallbackUrls.add(fallback)
                        debugWarning("external_fallback", "host=${Uri.parse(fallback).host}")
                        target.loadUrl(fallback)
                        fallbackUsed = true
                    }
                }
                if (!fallbackUsed) {
                    val now = SystemClock.elapsedRealtime()
                    val last = lastExternalBlockToastMs
                    if (last == null || now - last >= 3000) {
                        lastExternalBlockToastMs = now
                        android.widget.Toast.makeText(
                            this@WebLoginActivity,
                            "已留在登录窗口（外部跳转已拦截）",
                            android.widget.Toast.LENGTH_SHORT,
                        ).show()
                    }
                }
                return true
            }

            override fun shouldInterceptRequest(
                view: WebView?,
                request: android.webkit.WebResourceRequest?,
            ): android.webkit.WebResourceResponse? {
                val requestUrl = request?.url ?: return null
                // NSC 的回环例外是应用级的（r4-P2-1）：登录窗对**请求拦截
                // 收到的首跳** http 主帧请求（含不经导航回调的 POST）本地
                // 拦截；HTTPS→HTTP 重定向的后续跳仍依赖 NSC 策略（r6-P2-1）；
                // HTTPS 子帧不受影响。
                if (request.isForMainFrame && requestUrl.scheme.equals("http", true)) {
                    // 拦截回调在非 UI 线程执行（r5-P2-2）：诊断行投递主线程，
                    // 与其它回调共用同一写入线程，避免日志交错/覆盖。
                    handler.post {
                        debugWarning("login_http_intercepted", "host=${requestUrl.host}")
                    }
                    return android.webkit.WebResourceResponse(
                        "text/plain",
                        "utf-8",
                        java.io.ByteArrayInputStream(
                            "已阻止明文请求（登录窗仅允许 https）".toByteArray(),
                        ),
                    )
                }
                return null
            }
        }
        val provider = WebView.getCurrentWebViewPackage()
        debugWarning("load_requested", "mode=$mode provider=${provider?.packageName}/${provider?.versionName}")
        if (mode == "captcha") {
            // 验证页由宿主内联 HTML 提供（阿里云 Captcha SDK + SceneId）。
            // 会话标记只注入本次内联文档（r2-P1-3）：pollCaptcha 只认带标记
            // 的文档，文档被替换后读值恒空，外来文档顶不了包。
            val marker =
                "<script>window.__rclawCaptchaDoc=${JSONObject.quote(captchaDocToken)};</script>"
            val withMarker = if (page.contains("</head>", ignoreCase = true)) {
                page.replaceFirst("</head>", "$marker</head>", ignoreCase = true)
            } else {
                marker + page
            }
            val captchaPage = if (fallbackShim != null) {
                withMarker.replaceFirst(
                    "</head>",
                    "<script>$fallbackShim</script></head>",
                    ignoreCase = true,
                )
            } else {
                withMarker
            }
            view.loadDataWithBaseURL("https://chat.z.ai/", captchaPage, "text/html", "utf-8", null)
            // 独立 Activity 超时（r3-P1-2）：轮询链意外死亡时仍保证收尾。
            handler.postDelayed({
                if (!finished) finishWith(error = "验证超时，请重试")
            }, LOGIN_TIMEOUT_MS)
            handler.postDelayed(::pollCaptcha, 1200)
        } else {
            // 宿主初始登录 URL 也必须 https（r2-P1-4）：主帧 POST 与宿主
            // loadUrl 不经 shouldOverrideUrlLoading，明文边界建在装载前。
            if (mode == "login" && !url.startsWith("https://", ignoreCase = true)) {
                debugWarning("login_url_not_https", "")
                finishWith(error = "登录地址不是 https，已阻止加载")
                return
            }
            if (zaiLogin) {
                siteDialog = AlertDialog.Builder(this)
                    .setTitle("选择 Z.ai 登录站点")
                    .setItems(arrayOf("中国站", "国际站")) { _, selection ->
                        if (!finished) {
                            view.loadUrl(if (selection == 0) "$ZAI_CHINA_ORIGIN/auth" else url)
                        }
                    }
                    .setOnCancelListener { finishWith(error = LOGIN_CANCELLED) }
                    .setOnDismissListener { siteDialog = null }
                    .show()
            } else {
                view.loadUrl(url)
            }
            handler.postDelayed({
                val error = if (siteDialog?.isShowing == true) {
                    "选择 Z.ai 登录站点超时，请重试"
                } else {
                    "登录超时。如页面一直空白，请更新系统 WebView 后重试"
                }
                finishWith(error = error)
            }, LOGIN_TIMEOUT_MS)
            scheduleNextPoll(initialDelayMs = 1500)
            schedulePollWatchdog()
        }
    }

    /** 唯一续排入口：队列里已有待触发轮就不重复排（r11-P1 单一调度权）。 */
    private fun scheduleNextPoll(initialDelayMs: Long = 1000) {
        if (pendingPoll || finished) return
        pendingPoll = true
        handler.postDelayed({
            pendingPoll = false
            poll()
        }, initialDelayMs)
    }

    /**
     * 轮询看门狗（2026-12-05 真机回归缺陷）：poll 的续排全部写在
     * evaluateJavascript 回调里——回调一旦丢失（renderer 忙/页面切换竞争），
     * 轮询链永久死亡，complete_js 再真也不会再 verify，登录完成也不会关窗。
     * 每 3 秒检查一次：「无待排轮、无校验在飞、链超过 5 秒无 tick」才复活
     * poll（r11-P1：已续排的下一轮不算死链，接管会与之双开轮）。
     * finishWith 的 removeCallbacksAndMessages 会一并停掉本循环。
     */
    private fun schedulePollWatchdog() {
        handler.postDelayed({
            if (finished) return@postDelayed
            val idleMs = SystemClock.elapsedRealtime() - lastPollTickMs
            if (!pendingPoll && verifyInFlightEpoch == -1L && idleMs > 5000) {
                debugWarning("poll_watchdog_revive", "idle_ms=$idleMs")
                poll()
            }
            schedulePollWatchdog()
        }, 3000)
    }

    /**
     * 持有跨进程握手锁执行（R24-01）：锁目录与 Rust 侧 `weblogin-<session>.lock`
     * 同一路径；create_dir 是原子 CAS。持有时间只有一次文件读写。
     */
    private fun withHandshakeLock(block: () -> Boolean): Boolean {
        // 稳定 lock 文件上的内核锁（R25-02）：与 Rust 侧 fcntl 同一机制，进程
        // 崩溃时由内核释放——不再按时钟抢占、也不按路径删除别人的锁。
        // 全局锁文件（R26-01）：会话状态按 session 分文件，但跨进程临界区共用
        // 一个稳定 inode——等待者与新持有者不会锁住不同的 inode。
        val lockFile = java.io.File(filesDir, "weblogin-handshake.lock")
        val raf = try {
            java.io.RandomAccessFile(lockFile, "rw")
        } catch (_: Throwable) {
            return false
        }
        try {
            val channel = raf.channel
            val deadline = System.currentTimeMillis() + 2000
            var lock: java.nio.channels.FileLock? = null
            while (lock == null) {
                lock = try {
                    channel.tryLock()
                } catch (_: java.nio.channels.OverlappingFileLockException) {
                    null
                } catch (_: Throwable) {
                    null
                }
                if (lock == null) {
                    if (System.currentTimeMillis() >= deadline) return false
                    try {
                        Thread.sleep(20)
                    } catch (_: InterruptedException) {
                        return false
                    }
                }
            }
            try {
                return block()
            } finally {
                try {
                    lock?.release()
                } catch (_: Throwable) {
                }
            }
        } finally {
            try {
                raf.close()
            } catch (_: Throwable) {
            }
        }
    }

    /** 同目录临时文件写完再原子替换（R25-02）：进程中途退出不会留下半截状态。 */
    private fun writeStateAtomic(file: java.io.File, text: String): Boolean {
        return try {
            val tmp = java.io.File(file.parentFile, file.name + ".tmp")
            tmp.writeText(text)
            tmp.renameTo(file)
        } catch (_: Throwable) {
            false
        }
    }

    /**
     * 领取本次会话（R24-01）：只有宿主已 `prepared` 的会话才能领取；领取写
     * `pid=<本进程>`，此后宿主只以真实进程退出为放槽条件。abort 标记存在 = 已被取消。
     */
    private fun claimHandshake(): Boolean {
        return try {
            withHandshakeLock {
                if (java.io.File(filesDir, "weblogin-$session.abort").exists()) {
                    return@withHandshakeLock false
                }
                val handshake = java.io.File(filesDir, "weblogin-$session.handshake")
                if (!handshake.exists()) {
                    return@withHandshakeLock false
                }
                // 单帧判定（R31-02/R32-02）：与宿主同一格式——只剥尾部换行，
                // 前导空白/混合/半截内容一律拒绝。
                if (handshake.readText().trimEnd('\n', '\r') != "prepared") {
                    return@withHandshakeLock false
                }
                writeStateAtomic(
                    handshake,
                    "pid=" + android.os.Process.myPid() + "\n",
                )
            }
        } catch (_: Throwable) {
            false
        }
    }

    /** 领取后、WebView 建立前放弃：同一锁内改回 aborted，宿主可立即放槽。 */
    private fun abortClaim() {
        try {
            withHandshakeLock {
                val handshake = java.io.File(filesDir, "weblogin-$session.handshake")
                if (handshake.exists()) {
                    // 单帧判定（R31-02/R32-02）：只剥尾部换行；前导空白不认。
                    val frame = handshake.readText().trimEnd('\n', '\r')
                    if (frame.startsWith("pid=")) {
                        val digits = frame.substring(4)
                        val pid = digits.toIntOrNull()
                        if (digits.isNotEmpty() && digits.all { it in '0'..'9' } &&
                            pid != null && pid > 0 && pid == android.os.Process.myPid()
                        ) {
                            writeStateAtomic(handshake, "aborted\n")
                        }
                    }
                }
                true
            }
        } catch (_: Throwable) {
        }
    }

    private fun legacyShimScript(origin: String): String {
        val quotedOrigin = JSONObject.quote(origin)
        val shim = "$LEGACY_WEBVIEW_SHIM($quotedOrigin);"
        if (mode != "login" || vendor != "yuanbao-web" || origin != "https://yuanbao.tencent.com") {
            return shim
        }
        // 登录回站可能重建文档，首轮轮询前页面就已发完携带 x-uskey 的请求。
        // 与桌面端一致，每份新文档在启动时安装观察脚本，仍由轮询和身份接口确认登录。
        return shim + """
            if (window === window.top && location.origin === $quotedOrigin) {
                try { void ($extractJs); } catch (e) {}
            }
        """.trimIndent()
    }

    private fun injectFallbackShim(view: WebView, url: String?) {
        val origin = allowedNavigationOrigin(url) ?: return
        view.evaluateJavascript(legacyShimScript(origin), null)
    }

    /**
     * intent:// 深链的回退网页 URL（r2-P2-1）：先限定新式 intent URI 形态
     * （`intent:` 前缀 + `#Intent;` 参数段 + `;end` 终止符 + 良构百分号转义，
     * 平台解析也接受 android-app: 分支与 `end` 前缀式宽松结束符，这里收窄），
     * 再由平台 `Intent.parseUri` 取 `S.browser_fallback_url`；解码出替换字符
     * （U+FFFD）即坏编码，拒绝。回退值须为绝对 https URL（`URI` 语法 +
     * `parseServerAuthority`、host 非空、无 userinfo）；校验通过后按原样
     * 返回（保留查询参数编码），解析失败/形态不符返回 null，调用方留在
     * 当前页。
     */
    private fun intentFallbackUrl(url: String): String? {
        if (!url.startsWith("intent:", ignoreCase = true)) return null
        // 与 AOSP 相同：从最后一个 '#' 起识别新式 Intent 片段，大小写精确
        //（r3-P2-1）；参数段按未解码分号切分，首个以 end 开头的字段必须恰为
        // end 且其后不得再有字段（endjunk / end 后尾随垃圾一律拒收）。
        val fragmentStart = url.lastIndexOf('#')
        if (fragmentStart < 0 || !url.startsWith("#Intent;", fragmentStart)) return null
        val fields = url.substring(fragmentStart + "#Intent;".length).split(';')
        var endSeen = false
        for (field in fields) {
            if (endSeen) return null
            if (field.startsWith("end")) {
                if (field != "end") return null
                endSeen = true
            }
        }
        if (!endSeen) return null
        if (!hasWellFormedPercentEscapes(url)) return null
        return try {
            val intent = Intent.parseUri(url, Intent.URI_INTENT_SCHEME)
            val raw = intent.getStringExtra("browser_fallback_url") ?: return null
            if (raw.contains('\uFFFD')) return null
            val parsed = URI(raw)
            parsed.parseServerAuthority()
            if (!parsed.scheme.equals("https", true)) return null
            if (parsed.host.isNullOrEmpty()) return null
            if (parsed.rawUserInfo != null) return null
            raw
        } catch (_: Throwable) {
            null
        }
    }

    /** 孤立 %（后面不是两位十六进制）= 坏百分号转义，整串拒收（r2-P2-1）。 */
    private fun hasWellFormedPercentEscapes(value: String): Boolean {
        var index = value.indexOf('%')
        while (index >= 0) {
            if (index + 2 >= value.length) return false
            for (offset in 1..2) {
                val ch = value[index + offset]
                val isHex = ch in '0'..'9' || ch in 'A'..'F' || ch in 'a'..'f'
                if (!isHex) return false
            }
            index = value.indexOf('%', index + 3)
        }
        return true
    }

    private fun allowedNavigationOrigin(url: String?): String? {
        val navigation = try {
            URI(url ?: return null)
        } catch (_: URISyntaxException) {
            return null
        }
        if (!navigation.scheme.equals("https", ignoreCase = true)) return null
        if (navigation.rawUserInfo != null) return null
        if (navigation.port != -1 && navigation.port != 443) return null
        val host = navigation.host?.lowercase(java.util.Locale.ROOT) ?: return null
        val initialHost = originHost.lowercase(java.util.Locale.ROOT)
        if (mode == "login" && vendor == "zai-web") {
            return if (host == "chat.z.ai" || host == "zchat.z.ai") "https://$host" else null
        }
        if (mode == "login" && vendor == "minimax-web") {
            return when ("https://$host") {
                MINIMAX_GLOBAL_ORIGIN -> MINIMAX_GLOBAL_ORIGIN
                MINIMAX_CHINA_ORIGIN -> MINIMAX_CHINA_ORIGIN
                else -> null
            }
        }
        if (host == initialHost) return "https://$host"
        if (mode != "login") return null
        // 登录协议中的固定厂商域，避免用最后两段标签猜测可注册域。
        val domain = when (vendor) {
            "glm-web" -> "chatglm.cn"
            "deepseek-web" -> "deepseek.com"
            "kimi-web" -> "kimi.com"
            // 2026-12-09 站点迁移：登录主域已是 mimo.mi.com（旧域
            // xiaomimimo.com 只剩 302）。passport 在 account.xiaomi.com
            // （xiaomi.com），不在白名单上，仅作展示；同 host 已由
            // initialHost 前置放行，此分支只覆盖 mimo.mi.com 子域。
            "mimo-web" -> "mimo.mi.com"
            else -> return null
        }
        if (initialHost != domain && !initialHost.endsWith(".$domain")) return null
        return if (host == domain || host.endsWith(".$domain")) "https://$host" else null
    }

    /**
     * 登录卡点诊断快照（2026-12-09，P0）：每 5 轮记一次「当前文档 + cookie 落
     * 点」的脱敏摘要——只记 scheme/host/path、cookie **名**与目标标记位、
     * CookieManager 对固定探针 URL 的同名值长度；不记查询参数、票据与 cookie
     * 值。与厂商 origin 门独立（passport 域上也照记），用于区分「sts 未建立
     * 会话 / cookie 作用域不匹配 / SPA 未初始化」三类卡点。
     */
    private fun snapshotDiagnostics(view: WebView) {
        // 诊断探针只对 mimo 会话启用（评审 r4 P2-01）：其他厂商读 mimo 的
        // CookieManager 是噪音，还可能读到残留元数据。
        if (vendor != "mimo-web") return
        pollTick += 1
        if (pollTick % 5 != 0) return
        val nativeUrl = try {
            val parsed = URI(view.url ?: "")
            "${parsed.scheme}://${parsed.host}${parsed.path ?: ""}"
        } catch (_: Throwable) {
            "unparsed"
        }
        // 文档侧：cookie 名单 + 完成标记的存在/长度（不含值）。回调绑定主帧
        // 代次——页面已切换的迟到结果丢弃，不与 native URL 跨页归属。
        val generation = pageGeneration
        view.evaluateJavascript(
            """
            (function () {
                try {
                    var names = document.cookie.split('; ').map(function (s) {
                        return s.split('=')[0];
                    }).join(',');
                    var uid = document.cookie.match(/(?:^|; )userId=([^;]*)/);
                    return JSON.stringify({
                        url: location.protocol + '//' + location.host + location.pathname,
                        ready: document.readyState,
                        names: names,
                        ph: /(?:^|; )xiaomichatbot_ph=/.test(document.cookie),
                        uidLen: uid ? uid[1].length : 0
                    });
                } catch (e) {
                    return JSON.stringify({ error: String(e && e.message || e) });
                }
            })()
            """.trimIndent(),
        ) { raw ->
            if (!finished && generation == pageGeneration) {
                debugWarning("poll_diag_doc", "gen=$generation native=$nativeUrl raw=$raw")
            }
        }
        // CookieManager 侧：固定探针 URL 各自会携带的 cookie 名与值长度。
        val jar = CookieManager.getInstance()
        val probes = listOf(
            "https://mimo.mi.com/",
            "https://mimo.mi.com/sts",
            "https://mimo.mi.com/studio/",
            "https://mimo.mi.com/studio/open-apis/user/mi/get",
            "https://mimo.mi.com/studio/open-apis/bot/config",
            "https://mimo.mi.com/studio/open-apis/react/chat",
        )
        val summary = probes.joinToString(" ") { endpoint ->
            val header = try {
                jar.getCookie(endpoint) ?: ""
            } catch (_: Throwable) {
                ""
            }
            val names = header.split(";").mapNotNull {
                val kv = it.trim().split("=", limit = 2)
                if (kv.size != 2 || kv[0].trim().isEmpty()) null
                else "${kv[0].trim()}:${kv[1].length}"
            }
            val path = endpoint.removePrefix("https://mimo.mi.com").ifEmpty { "/" }
            "$path[${names.joinToString(",")}]"
        }
        debugWarning("poll_diag_cm", "gen=$generation native=$nativeUrl $summary")
    }

    private fun poll() {
        if (finished) return
        // 单一调度权（r11-P1）：进入本函数即消费「待排」状态并推进轮次——
        // 任何时刻最多一个待排/在采样轮，看门狗只在既无待排也无校验在飞时接管。
        pendingPoll = false
        pollEpoch += 1
        lastPollTickMs = SystemClock.elapsedRealtime()
        val view = webView
        if (view == null) {
            finishWith(error = "登录窗口未就绪")
            return
        }
        val origin = allowedNavigationOrigin(view.url)
        if (origin == null) {
            // 落点诊断（2026-12-05）：非厂商 origin 时此前静默跳过，事后无法
            // 区分「用户停在哪一页」。只在 host 变化时记一条，不刷屏。
            val host = try {
                Uri.parse(view.url ?: "").host?.lowercase() ?: "null"
            } catch (_: Throwable) {
                "unparsed"
            }
            if (host != lastOffOriginHost) {
                lastOffOriginHost = host
                debugWarning("poll_offorigin", "host=$host")
            }
            // passport 链路标记（回站 reload 兜底的门槛）：见过非厂商域页面。
            if (host != "null" && host != "unparsed") sawOffOrigin = true
            // 连续回站轮数只在厂商域上累计：离站即清零。
            silentVendorTicks = 0
            snapshotDiagnostics(view)
            scheduleNextPoll()
            return
        }
        // 回到允许域即复位（r11-P2）：外域 A → 允许域 → 外域 A 的第二次落点
        // 也要能记上，不能因 host 未变被去重吞掉。
        lastOffOriginHost = ""
        snapshotDiagnostics(view)
        val script = """
            (function (origin) {
                if (window !== window.top || window.location.origin !== origin) return null;
                return JSON.stringify({complete: ($completeJs), data: ($extractJs)});
            })(${JSONObject.quote(origin)})
        """.trimIndent()
        // 代次与精确 origin 都须匹配，异步提取期间转到同厂商的另一页也作废；
        // 轮次令牌不符 = 看门狗已开新轮，本回调整轮作废（不续排）。
        val generation = pageGeneration
        val epoch = pollEpoch
        view.evaluateJavascript(script) { raw ->
            if (finished) return@evaluateJavascript
            if (epoch != pollEpoch || generation != pageGeneration ||
                allowedNavigationOrigin(view.url) != origin
            ) {
                return@evaluateJavascript
            }
            val parsed = try {
                // evaluateJavascript 返回 JSON 编码的字符串：先解出内层 JSON。
                val inner = JSONObject("{\"v\":$raw}").optString("v", "")
                JSONObject(inner)
            } catch (error: Throwable) {
                debugWarning("poll_eval_unparseable", "type=${error.javaClass.simpleName}")
                scheduleNextPoll()
                return@evaluateJavascript
            }
            // HttpOnly 登录态（MiMo 的 xiaomichatbot_serviceToken，2026-12-05
            // 官网实测真名；旧名 serviceToken 不存在 → 完成判定永假 → 窗口永远
            // 不完成）：document.cookie 看不到，用 CookieManager（HttpOnly 可见、
            // 与下方逐端点采样同源同路径）在回调里直接判一次完成 cookie 表——
            // 探针必须落在 API 端点路径上（根路径看不到对应 cookie，P1-07），
            // 且在回调里取值避免用到等待期间过期的旧快照。
            var cookieComplete = false
            if (vendor == "mimo-web") {
                val jar = CookieManager.getInstance()
                cookieComplete = cookieUrls.any { endpoint ->
                    (jar.getCookie(endpoint) ?: "").split(";").any {
                        val kv = it.trim().split("=", limit = 2)
                        kv.size == 2 && kv[0].trim() == "xiaomichatbot_serviceToken" && kv[1].length > 10
                    }
                }
            }
            if (!parsed.optBoolean("complete", false) && !cookieComplete) {
                // 回站 reload 兜底（2026-12-09 mimo 实测）：passport 链完成后落
                // 回厂商域的是**应用外的落点**（API JSON 页或营销落地页）——
                // SPA 的 ph/userId 完成标记要等登录后的应用页面触发 API 才会
                // 种上，外落点永远等不到。**仅限 mimo**，两个触发点，会话内一
                // 次（去重防循环）；verify 在飞时不导航；回调已由代次检查绑定
                // （epoch/generation 不符在本回调开头即作废，旧页计数不外溢）。
                silentVendorTicks += 1
                if (vendor == "mimo-web" &&
                    !reloadedAfterLogin &&
                    verifyInFlightEpoch == -1L &&
                    homeUrl.startsWith("https://", ignoreCase = true)
                ) {
                    // 触发点 a：R2 链的明确落点——API JSON 页（user/mi/get）。
                    // 该页不运行 SPA，完成标记等不到，检测到即回站（无 5 轮等待）。
                    val nativePath = try {
                        URI(view.url ?: "").path ?: ""
                    } catch (_: Throwable) {
                        ""
                    }
                    if (nativePath == "/studio/open-apis/user/mi/get") {
                        reloadedAfterLogin = true
                        // 措辞（评审 r5 P2-02）：JSON 落点不能证明登录成功
                        //（错误页同形），成功与否以 verify 为准。
                        android.widget.Toast.makeText(
                            this@WebLoginActivity,
                            "正在返回应用…",
                            android.widget.Toast.LENGTH_SHORT,
                        ).show()
                        debugWarning("reload_once", "from=api_landing")
                        view.loadUrl(homeUrl)
                        scheduleNextPoll()
                        return@evaluateJavascript
                    }
                    // 触发点 b：营销落地页兜底（站点按钮链/回落起始 URL 时）。
                    // 见过 passport（sawOffOrigin）且回站连续 5 轮未完成。
                    if (sawOffOrigin && silentVendorTicks >= 5) {
                        reloadedAfterLogin = true
                        debugWarning("reload_once", "from=landing")
                        view.loadUrl(homeUrl)
                        scheduleNextPoll()
                        return@evaluateJavascript
                    }
                }
                scheduleNextPoll()
                return@evaluateJavascript
            }
            silentVendorTicks = 0
            // 逐端点读取（A07）：只取各端点实际会携带的 cookie；同名不同值
            // 视为来源歧义，整轮作废（下次轮询重来）。
            var cookies = "{}"
            run {
                val merged = linkedMapOf<String, String>()
                val byUrl = linkedMapOf<String, org.json.JSONObject>()
                val ambiguousByUrl = org.json.JSONObject()
                // A07/R18-03/R20-06/R21-05/R22-10：只按逐端点表读并保留端点归属；
                // 同一 URL 内同名异值按 URL 记录（含空值与非空值重复），交隔离进程
                // 按用途拒绝；不同用途允许同名异值；空端点写入空表（与漏采区分）。
                for (endpoint in cookieUrls) {
                    if (vendor == "zai-web" && !endpoint.startsWith("$origin/")) continue
                    val per = linkedMapOf<String, String>()
                    val raw = linkedMapOf<String, String>()
                    val urlAmbiguous = linkedSetOf<String>()
                    val header = CookieManager.getInstance().getCookie(endpoint) ?: ""
                    for (pair in header.split(";")) {
                        val kv = pair.split("=", limit = 2)
                        if (kv.size != 2) continue
                        val name = kv[0].trim()
                        val value = kv[1].trim()
                        if (name.isEmpty()) continue
                        if (!cookiesAll && name !in allowedCookies) continue
                        val existing = raw[name]
                        if (existing != null && existing != value) {
                            urlAmbiguous.add(name)
                            continue
                        }
                        raw.putIfAbsent(name, value)
                        if (value.isEmpty()) continue
                        per.putIfAbsent(name, value)
                    }
                    if (urlAmbiguous.isNotEmpty()) {
                        ambiguousByUrl.put(endpoint, org.json.JSONArray(urlAmbiguous.toList()))
                    }
                    byUrl[endpoint] = org.json.JSONObject(per)
                    for ((name, value) in per) {
                        merged.putIfAbsent(name, value)
                    }
                }
                val out = org.json.JSONObject()
                out.put("all", org.json.JSONObject(merged))
                val byUrlJson = org.json.JSONObject()
                for ((endpoint, per) in byUrl) byUrlJson.put(endpoint, per)
                out.put("byUrl", byUrlJson)
                out.put("ambiguousByUrl", ambiguousByUrl)
                cookies = out.toString()
            }
            // R15-01：verifyWebLogin 内部 block_on 真实网络（单次超时 20s），
            // 绝不能在 UI 线程跑。UI 线程只捕获不可变材料；校验在工作线程，
            // 结果回 UI 线程复核代次/origin/finished 后才终态——迟到/过期的
            // 校验结果不会产生任何回执。
            val scriptJson = (parsed.optJSONObject("data") ?: JSONObject()).toString()
            val cookiesArg = cookies.toString()
            debugWarning("login_verify_started", "generation=$generation origin=$origin")
            verifyInFlightEpoch = epoch
            verifyExecutor.execute {
                val verified = try {
                    NativeBridge.verifyWebLogin(vendor, origin, scriptJson, cookiesArg)
                } catch (error: Throwable) {
                    "error:" + (error.message ?: "verifyWebLogin 调用失败")
                }
                handler.post {
                    // 回执只清除自己启动的那次在飞（r11-P1）：陈旧回执清共享
                    // 布尔曾让看门狗在真校验在飞时误判空闲、再开新轮作废有效回执。
                    if (epoch == verifyInFlightEpoch) verifyInFlightEpoch = -1L
                    if (finished) return@post
                    // 迟到回执（R15-02/A09）：无论成功/失败，轮次、代次或 origin
                    // 已变就作废——失败帧也不得关掉当前页；陈旧回执不续排，
                    // 由当前轮的回调或看门狗接管调度。
                    if (epoch != pollEpoch || generation != pageGeneration ||
                        allowedNavigationOrigin(view.url) != origin
                    ) {
                        return@post
                    }
                    when {
                        verified == "not_ready" -> {
                            debugWarning("login_verify_not_ready", "generation=$generation origin=$origin")
                            scheduleNextPoll()
                        }
                        verified.startsWith("error:") -> {
                            finishWith(error = verified.removePrefix("error:"))
                        }
                        else -> {
                            // 版本化结果：只接受 protocol=1 的 ready 载荷，并取出
                            // 最小凭据本体（含到期元数据）跨进程回传；结构不符按
                            // 失败处理，不猜字段（R15-02）。
                            val credential = try {
                                val payload = JSONObject(verified)
                                if (payload.optString("state") != "ready" ||
                                    payload.optInt("protocol", 0) != 1
                                ) {
                                    finishWith(error = "登录材料校验结果不兼容，请更新客户端后重试")
                                    return@post
                                }
                                payload.getJSONObject("credential")
                            } catch (error: Throwable) {
                                finishWith(error = "登录材料校验结果损坏")
                                return@post
                            }
                            val result = JSONObject()
                            result.put("session", session)
                            result.put("vendor", vendor)
                            result.put("state", "ready")
                            result.put("credential", credential)
                            finishWith(payload = result.toString())
                        }
                    }
                }
            }
        }
    }

    /** 验证码模式：读取页面回填的 `window.__rclawCaptcha`。 */
    private fun pollCaptcha() {
        if (finished) return
        captchaPolls += 1
        if (captchaPolls > 300) {
            finishWith(error = "验证超时")
            return
        }
        val generation = pageGeneration
        // 只认带会话标记的宿主内联文档（r2-P1-3）：文档被替换后标记缺席，
        // 读出的 token 恒为空串，不会把外来文档的值当 ready。
        // 只认宿主内联 base origin（r3-P1-2）+ 会话标记：文档被替换后读值恒空。
        val script =
            "(function(){if(window.location.origin!=='https://chat.z.ai')return '';return (window.__rclawCaptchaDoc === ${JSONObject.quote(captchaDocToken)}) ? (window.__rclawCaptcha || '') : '';})()"
        webView?.evaluateJavascript(script) { raw ->
            if (finished) return@evaluateJavascript
            if (generation != pageGeneration) {
                // 迟到回执（文档切换竞态）：作废本次取值，照常续排下一轮，
                // 不再静默断链（r3-P1-2）；页面替换由 onPageStarted 终止。
                handler.postDelayed(::pollCaptcha, 1000)
                return@evaluateJavascript
            }
            val token = try {
                JSONObject("{\"v\":$raw}").optString("v", "")
            } catch (_: Throwable) {
                ""
            }
            if (token.isEmpty()) {
                handler.postDelayed(::pollCaptcha, 1000)
                return@evaluateJavascript
            }
            val result = JSONObject()
            result.put("session", session)
            result.put("vendor", vendor)
            result.put("state", "ready")
            result.put("captcha", token)
            finishWith(payload = result.toString())
        } ?: finishWith(error = "验证窗口未就绪")
    }

    private fun parseCookieHeader(header: String?, allow: Set<String>): JSONObject {
        val out = JSONObject()
        if (header.isNullOrEmpty()) return out
        for (part in header.split(';')) {
            val index = part.indexOf('=')
            if (index <= 0) continue
            val name = part.substring(0, index).trim()
            val value = part.substring(index + 1).trim()
            // 只回传 LoginSpec 声明的名字：额外 cookie 不越过登录隔离边界（A07）。
            if (name.isNotEmpty() && value.isNotEmpty() && allow.contains(name)) {
                out.put(name, value)
            }
        }
        return out
    }

    /** 清理本次会话的数据目录（只删 weblogin-<session>）。 */
    /** 清理本会话数据目录；返回「候选目录全部确认不存在」。有界重试（A08）。 */
    private fun cleanupSessionDataDir(): Boolean {
        return try {
            val base = filesDir.parentFile ?: return false
            val candidates = listOf(
                java.io.File(base, "app_webview_weblogin-$session"),
                java.io.File(java.io.File(base, "app_webview"), "weblogin-$session"),
                java.io.File(cacheDir, "webview_weblogin-$session"),
            )
            var clean = false
            for (attempt in 0 until 3) {
                for (dir in candidates) {
                    if (dir.exists()) dir.deleteRecursively()
                }
                clean = candidates.all { !it.exists() }
                if (clean) break
                if (attempt < 2) Thread.sleep(120)
            }
            clean
        } catch (_: Throwable) {
            false
        }
    }

    private fun debugWarning(event: String, fields: String = "") {
        Log.w(LOG_TAG, if (fields.isEmpty()) event else "$event $fields")
        writeDebugEvent(event, fields)
    }

    private fun writeDebugEvent(event: String, fields: String = "") {
        // 只在本进程领取到宿主会话后建目录。同步写入，避免退出时丢掉队列中的诊断。
        if (!WEB_LOGIN_DIAGNOSTICS || !claimed) return
        try {
            val dir = File(filesDir, "agent")
            if (!dir.isDirectory && !dir.mkdirs() && !dir.isDirectory) return
            val prefix = "${System.currentTimeMillis()}|$event|session=$session pid=${android.os.Process.myPid()}"
            val detail = fields.take(DEBUG_LINE_BYTES).replace('\r', ' ').replace('\n', ' ')
            val encoded = (if (detail.isEmpty()) prefix else "$prefix $detail").toByteArray(Charsets.UTF_8)
            var end = minOf(encoded.size, DEBUG_LINE_BYTES - 1)
            while (end < encoded.size && (encoded[end].toInt() and 0xc0) == 0x80) {
                end -= 1
            }
            val newline = '\n'.code.toByte()
            val line = encoded.copyOf(end + 1)
            line[end] = newline

            RandomAccessFile(File(dir, "weblogin-debug.log"), "rw").use { log ->
                val size = log.length()
                if (size + line.size > DEBUG_FILE_BYTES) {
                    // 保留末尾约一半，跳过首段可能被截断的 UTF-8 日志行。
                    val tail = ByteArray(DEBUG_FILE_BYTES / 2)
                    log.seek(size - tail.size)
                    log.readFully(tail)
                    val firstNewline = tail.indexOf(newline)
                    log.seek(0)
                    if (firstNewline >= 0) {
                        val start = firstNewline + 1
                        log.write(tail, start, tail.size - start)
                    }
                    log.setLength(log.filePointer)
                } else {
                    log.seek(size)
                }
                log.write(line)
            }
        } catch (_: Exception) {
            // 文件诊断失败时仍按原流程加载页面和交接终态。
        }
    }

    private fun sendWebLoginResult(payload: String) {
        try {
            sendBroadcast(
                Intent(this, WebLoginReceiver::class.java)
                    .setAction(ACTION_RESULT)
                    .putExtra("result", payload),
            )
        } catch (error: RuntimeException) {
            debugWarning("result_broadcast_failed", "type=${error.javaClass.simpleName}")
        }
    }

    private fun finishWith(payload: String? = null, error: String? = null) {
        if (finished) return
        finished = true
        siteDialog?.dismiss()
        siteDialog = null
        val result = JSONObject()
        result.put("session", session)
        result.put("vendor", vendor)
        val broadcast: String = if (payload != null) {
            payload
        } else {
            result.put("state", if (error?.startsWith("unsupported") == true) "unsupported" else "error")
            result.put("error", error ?: "登录失败")
            result.toString()
        }
        val cancelled = payload == null && error == LOGIN_CANCELLED
        if (cancelled) {
            // 纯状态取消帧可以先交给宿主，放槽仍由宿主验证实际退出及清理。
            debugWarning("cancel_delivery")
            sendWebLoginResult(broadcast)
        }
        val view = webView
        webView = null
        if (view != null) {
            try {
                (view.parent as? ViewGroup)?.removeView(view)
                view.destroy()
            } catch (_: Throwable) {
            }
            // 取消时直接清理整个独立 profile，避免同步 flush 阻塞退出。
            if (!cancelled) {
                try {
                    CookieManager.getInstance().removeAllCookies(null)
                    CookieManager.getInstance().flush()
                } catch (_: Throwable) {
                }
            }
        }
        handler.removeCallbacksAndMessages(null)
        verifyExecutor.shutdownNow()
        finishAndRemoveTask()
        // 清理后再次投递终态并启动有界交接。宿主独立校验进程退出和目录清理。
        exitHandler.postDelayed({
            val cleaned = cleanupSessionDataDir()
            debugWarning("terminal_delivery", "state=${result.optString("state", "ready")} cleaned=$cleaned")
            sendWebLoginResult(broadcast)
            scheduleHandoffRound(broadcast, cleaned, 1)
        }, 300)
    }

    /**
     * 交接循环（R28-03）：每轮尝试把终态**加密落盘**并检查宿主确认（ack）。
     * - 宿主已确认接收（ack 文件，R28-03）或密文已成功落盘 → 发 exited 帧
     *   并结束进程；
     * - 预算耗尽（20 轮 × 250ms ≈ 5s）→ 同样收尾：宿主将按「无结果」给出
     *   明确的可重试失败，不再静默丢失；
     * - 未确认期间每轮重发一次终态广播（接收器按 active/claimed 去重，安全）。
     */
    /**
     * 交接循环（R28-03/R30-08）：预算判断（round >= 20）在**必达路径**上，
     * 单次加密/落盘/广播的异常只损失该轮尝试，绝不会跳过预算或退出收尾；
     * 从第 1 轮起计数，第 20 轮直接进入退出收尾，不再投递下一轮。
     */
    private fun scheduleHandoffRound(payload: String, cleaned: Boolean, round: Int) {
        exitHandler.postDelayed({
            // 先查宿主确认（R29-04）：ack 已在就结束交接（无需再加密落盘）。
            val acked = try {
                java.io.File(filesDir, "weblogin-$session.ack").exists()
            } catch (_: Throwable) {
                false
            }
            if (acked || round >= 20) {
                debugWarning("handoff_exit", "acked=$acked cleaned=$cleaned")
                finishHandoff(cleaned)
                return@postDelayed
            }
            // 尝试本轮：终态先**加密**再原子落盘（R27-02，§21.3 禁止凭据
            // 明文落盘）；加密失败宁可不落文件（广播仍是第一通道）。
            var persisted = false
            try {
                val cipherText = SecureStore.encrypt(payload)
                if (cipherText.isNotEmpty()) {
                    val resultFile = java.io.File(filesDir, "weblogin-$session.result")
                    persisted = writeStateAtomic(resultFile, cipherText)
                }
            } catch (_: Throwable) {
            }
            if (persisted) {
                // 文件兜底已就位：宿主可随时领取，正常结束。
                debugWarning("handoff_exit", "persisted=true cleaned=$cleaned")
                finishHandoff(cleaned)
                return@postDelayed
            }
            // 尚未确认：再广播一次终态并继续等待（有界）。
            sendWebLoginResult(payload)
            scheduleHandoffRound(payload, cleaned, round + 1)
        }, 250)
    }

    /** 退出收尾（R19-05/R30-08/R31-11）：exited 帧 + 杀进程；cleaned 只表示
     *  本进程的目录清理尝试结果，宿主以「进程真实退出 + 宿主自己清理」为准。
     *  killProcess 抛错或未生效时用 exitProcess 作备用退出路径。 */
    private fun finishHandoff(cleaned: Boolean) {
        try {
            val exited = JSONObject()
            exited.put("session", session)
            exited.put("state", "exited")
            exited.put("pid", android.os.Process.myPid())
            exited.put("cleaned", cleaned)
            sendWebLoginResult(exited.toString())
        } catch (_: Throwable) {
        }
        try {
            android.os.Process.killProcess(android.os.Process.myPid())
        } catch (_: Throwable) {
        }
        kotlin.system.exitProcess(0)
    }

    override fun onDestroy() {
        writeDebugEvent("activity_destroyed", "finished=$finished")
        if (claimed) {
            inSession.set(false)
        }
        try {
            cancelReceiver?.let { unregisterReceiver(it) }
        } catch (_: Throwable) {
        }
        cancelReceiver = null
        handler.removeCallbacksAndMessages(null)
        // 用户返回/系统销毁：复用 finishWith 的同一条终止路径（WebView 销毁、
        // Cookie 清理、结果帧、目录清理、exited 帧、杀进程全在一条链上），
        // 不再各写一份（R18-04：两份实现曾漏发 exited 帧）。
        if (!finished) {
            Log.w(LOG_TAG, "activity_destroyed")
            finishWith(error = LOGIN_CANCELLED)
        }
        verifyExecutor.shutdownNow()
        super.onDestroy()
    }
}
