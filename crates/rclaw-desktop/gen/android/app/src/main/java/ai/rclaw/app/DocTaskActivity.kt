package ai.rclaw.app

import android.annotation.SuppressLint
import android.app.ActivityManager
import android.content.Intent
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.view.KeyEvent
import android.webkit.JavascriptInterface
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebChromeClient
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.core.view.WindowCompat
import androidx.webkit.WebViewAssetLoader
import org.json.JSONObject
import java.io.ByteArrayInputStream
import java.io.File
import java.io.FileInputStream

/**
 * Android 独立文档任务窗：点开内置阅读器的 md/xlsx 时，由 Rust 把核对过的文档
 * 字节写入私有载荷文件，再经 NativeBridge.startDocTask 以 NEW_DOCUMENT 启动本
 * Activity（manifest：documentLaunchMode=intoExisting + 独立 taskAffinity）。
 *
 * 系统最近任务里它是单独一张卡——可与 RClaw 主任务像两个 app 一样来回切换；
 * 切回时本 Activity 的 WebView 原样保留（内容/缩放/滚动都在）。返回键把本任务
 * 退到后台（回到 RClaw），不销毁；顶栏 ✕ 才真正结束任务窗。
 *
 * 页面只从 APK 内嵌资产（appassets.androidplatform.net）加载：复用主前端的
 * index.html + chunk（Gradle 把 ui/dist 并入 assets），文档字节经同源
 * `/__doc_payload__` 读取；除该资产域外的所有请求一律拦截，无 Tauri IPC。
 */
class DocTaskActivity : ComponentActivity() {
    companion object {
        const val EXTRA_DISPLAY = "display"
        const val EXTRA_PATH = "path"
        const val EXTRA_PAYLOAD = "payload"
        const val EXTRA_THEME = "theme"
        const val EXTRA_CONTENT_ID = "contentId"
        private const val ASSET_HOST = "appassets.androidplatform.net"
        private const val START_URL = "https://$ASSET_HOST/index.html"
        private const val PAYLOAD_ROUTE = "__doc_payload__"
    }

    private var webView: WebView? = null
    // UI 线程写入、WebView IO / JavaBridge 线程读取（RootPathHandler / Bridge.meta）：
    // @Volatile 保证跨线程可见性，不出现切换文档瞬间旧页面读到半更新字段。
    @Volatile private var display = "文档"
    @Volatile private var path = "document.md"
    @Volatile private var payloadPath = ""
    @Volatile private var theme = "dark"
    @Volatile private var contentId = ""

    private val assetLoader: WebViewAssetLoader by lazy {
        WebViewAssetLoader.Builder()
            .setDomain(ASSET_HOST)
            .addPathHandler("/", RootPathHandler())
            .build()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        applyIntent(intent)
        // 进程被回收后从最近任务冷重建：系统可能沿用首次启动的 Intent extras，
        // 优先采用 Rust 原子写入的最新 meta（指向仍存在的唯一载荷文件）。
        adoptPersistedMeta()
        applyThemeChrome()
        webView = createWebView().also { setContentView(it) }
        // 返回键：直接回到上一个任务（RClaw），文档任务退到后台（最近任务里保留）。
        // 真正关闭走阅读器顶栏 ✕（JS 桥 close()）或从最近任务划掉。
        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                moveTaskToBack(true)
            }
        })
        loadDocument()
    }

    /** Esc（外接键盘）与系统返回键同一语义：回到 RClaw，文档任务留在后台。 */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.keyCode == KeyEvent.KEYCODE_ESCAPE) {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) {
                moveTaskToBack(true)
            }
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        val previousPath = path
        val previousDisplay = display
        val previousContent = contentId
        val previousTheme = theme
        setIntent(intent)
        applyIntent(intent)
        applyThemeChrome()
        // 同一份文档再次点卡：path/display/内容标识/主题全未变时保留当前页
        // （阅读位置/缩放/工作表），不因物理载荷文件名唯一而重载；换文档、
        // 内容更新或切主题才重载。
        if (path != previousPath ||
            display != previousDisplay ||
            contentId != previousContent ||
            theme != previousTheme
        ) {
            loadDocument()
        }
    }

    override fun onDestroy() {
        val wv = webView
        webView = null
        try {
            wv?.destroy()
        } catch (_: Throwable) {
        }
        if (isFinishing) cleanupPayload()
        super.onDestroy()
    }

    private fun applyIntent(intent: Intent?) {
        if (intent == null) return
        display = (intent.getStringExtra(EXTRA_DISPLAY) ?: "文档").ifBlank { "文档" }
        path = intent.getStringExtra(EXTRA_PATH) ?: "document.md"
        payloadPath = intent.getStringExtra(EXTRA_PAYLOAD) ?: ""
        theme = intent.getStringExtra(EXTRA_THEME) ?: "dark"
        contentId = intent.getStringExtra(EXTRA_CONTENT_ID) ?: ""
        updateTaskDescription()
    }

    /** Rust 在拉起本 Activity 前已把最新文档信息原子写入载荷同目录 meta.json。
     *  冷重建（进程被杀后从最近任务回来）时以该 meta 为准，旧 Intent extras 只
     *  作兜底。 */
    private fun adoptPersistedMeta() {
        val basePayload = payloadPath
        if (basePayload.isEmpty()) return
        val dir = File(basePayload).parentFile ?: return
        try {
            val metaFile = File(dir, "meta.json")
            if (!metaFile.isFile) return
            val meta = JSONObject(metaFile.readText())
            val metaPayload = meta.optString("payload")
            if (metaPayload.isEmpty() || !File(metaPayload).isFile) return
            display = meta.optString("display").ifBlank { display }
            path = meta.optString("path").ifBlank { path }
            payloadPath = metaPayload
            theme = meta.optString("theme").ifBlank { theme }
            contentId = meta.optString("contentId").ifBlank { contentId }
            updateTaskDescription()
        } catch (_: Exception) {
        }
    }

    /** 顶栏 ✕ 关闭（isFinishing）时只清理本任务自己的唯一载荷副本；共享的
     *  meta.json 由 Rust 在下一次打开时原子覆盖，Activity 不碰它（避免与
     *  doc_task_open 的 meta 写入形成读-删 TOCTOU 竞态）。 */
    private fun cleanupPayload() {
        try {
            val payload = payloadPath
            if (payload.isEmpty()) return
            File(payload).delete()
        } catch (_: Throwable) {
        }
    }

    private fun isLightTheme(): Boolean =
        theme == "light" || theme == "sakura" || theme == "cream" || theme == "salt"

    private fun headerColor(): Int = when {
        !isLightTheme() -> Color.parseColor("#10141c")
        theme == "salt" -> Color.parseColor("#dde6e5")
        else -> Color.parseColor("#f1f3f6")
    }

    private fun pageColor(): Int = when {
        !isLightTheme() -> Color.parseColor("#0b0e14")
        theme == "salt" -> Color.parseColor("#eaf2f2")
        else -> Color.parseColor("#f6f7f9")
    }

    private fun updateTaskDescription() {
        try {
            @Suppress("DEPRECATION")
            setTaskDescription(ActivityManager.TaskDescription(display))
        } catch (_: Throwable) {
        }
    }

    private fun applyThemeChrome() {
        val light = isLightTheme()
        // 状态栏对齐阅读器顶栏底色、导航栏对齐正文页底色（与主题 CSS 同色：
        // 顶栏 #10141c / salt #dde6e5 / 浅色 #f1f3f6 等），深浅图标与底色一致。
        val statusBar = headerColor()
        val navBar = pageColor()
        try {
            @Suppress("DEPRECATION")
            window.statusBarColor = statusBar
            @Suppress("DEPRECATION")
            window.navigationBarColor = navBar
            // 主题变化（onNewIntent）重载时同步 WebView 底色，避免加载瞬间闪旧主题色。
            webView?.setBackgroundColor(navBar)
            val controller = WindowCompat.getInsetsController(window, window.decorView)
            controller.isAppearanceLightStatusBars = light
            controller.isAppearanceLightNavigationBars = light
        } catch (_: Throwable) {
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun createWebView(): WebView {
        return WebView(this).apply {
            setBackgroundColor(pageColor())
            settings.apply {
                javaScriptEnabled = true
                domStorageEnabled = true
                allowFileAccess = false
                allowContentAccess = false
                // 双指缩放由阅读器前端（字号缩放）处理，禁用 WebView 自带缩放避免叠加。
                setSupportZoom(false)
                builtInZoomControls = false
                displayZoomControls = false
                setTextZoom(100)
            }
            addJavascriptInterface(Bridge(), "RClawDocTask")
            webViewClient = object : WebViewClient() {
                override fun shouldInterceptRequest(
                    view: WebView,
                    request: WebResourceRequest,
                ): WebResourceResponse? {
                    val url = request.url
                    if (url.host != ASSET_HOST) return blockedResponse()
                    return assetLoader.shouldInterceptRequest(url) ?: notFoundResponse()
                }

                override fun shouldOverrideUrlLoading(
                    view: WebView,
                    request: WebResourceRequest,
                ): Boolean {
                    val url = request.url
                    if (url.host == ASSET_HOST) return false
                    // 页面内链接由前端桥 openUrl 打开；这里兜底拦截，不在本 WebView 跳转。
                    if (url.scheme == "http" || url.scheme == "https") openUrl(url.toString())
                    return true
                }

                override fun onRenderProcessGone(
                    view: WebView?,
                    detail: RenderProcessGoneDetail?,
                ): Boolean {
                    // WebView 渲染进程崩溃/被系统回收：按系统建议移除并销毁失效
                    // WebView 后结束本任务窗（本 Activity 与主窗同进程，同样策略
                    // 下不会让失效 WebView 继续持有或连带崩溃）。
                    if (view != null) {
                        try {
                            (view.parent as? android.view.ViewGroup)?.removeView(view)
                            view.destroy()
                        } catch (_: Throwable) {
                        }
                    }
                    if (webView === view) webView = null
                    finish()
                    return true
                }
            }
            webChromeClient = WebChromeClient()
        }
    }

    private fun blockedResponse(): WebResourceResponse =
        WebResourceResponse(
            "text/plain",
            "utf-8",
            403,
            "Forbidden",
            mapOf("Cache-Control" to "no-store"),
            ByteArrayInputStream(ByteArray(0)),
        )

    private fun notFoundResponse(): WebResourceResponse =
        WebResourceResponse(
            "text/plain",
            "utf-8",
            404,
            "Not Found",
            mapOf("Cache-Control" to "no-store"),
            ByteArrayInputStream(ByteArray(0)),
        )

    /** 统一资产路由：`/__doc_payload__` 返回 Rust 写入的文档字节流，其余只放行
     *  APK 内嵌前端产物白名单（`index.html` 与 Vite assets/ 下的 chunk），不暴露
     *  APK assets 里的 whisper 模型、内置 skill 等其它文件。自己按扩展名给 MIME：
     *  AssetsPathHandler 走 URLConnection.guessContentTypeFromName，对 .js 可能
     *  回 text/plain，模块脚本会被 WebView 拒收。 */
    private inner class RootPathHandler : WebViewAssetLoader.PathHandler {
        override fun handle(path: String): WebResourceResponse? {
            if (path == PAYLOAD_ROUTE) {
                val file = File(payloadPath)
                if (!file.isFile) return notFoundResponse()
                return try {
                    WebResourceResponse(
                        "application/octet-stream",
                        null,
                        200,
                        "OK",
                        mapOf("Cache-Control" to "no-store"),
                        FileInputStream(file),
                    )
                } catch (_: Exception) {
                    notFoundResponse()
                }
            }
            if (path != "index.html" && !path.startsWith("assets/")) {
                return notFoundResponse()
            }
            if (path.contains("..") || path.contains('\\') || path.startsWith("/")) {
                return notFoundResponse()
            }
            val ext = path.substringAfterLast('.', "").lowercase()
            val mime = when (ext) {
                "html", "htm" -> "text/html"
                "js", "mjs" -> "text/javascript"
                "css" -> "text/css"
                "json", "map" -> "application/json"
                "svg" -> "image/svg+xml"
                "png" -> "image/png"
                "jpg", "jpeg" -> "image/jpeg"
                "webp" -> "image/webp"
                "gif" -> "image/gif"
                "woff2" -> "font/woff2"
                else -> "application/octet-stream"
            }
            val encoding = if (mime.startsWith("text/") || mime == "application/json") "utf-8" else null
            return try {
                val stream = this@DocTaskActivity.assets.open(path)
                WebResourceResponse(
                    mime,
                    encoding,
                    200,
                    "OK",
                    mapOf("Cache-Control" to "no-store"),
                    stream,
                )
            } catch (_: Exception) {
                notFoundResponse()
            }
        }
    }

    private fun loadDocument() {
        webView?.loadUrl(START_URL)
    }

    private fun openUrl(raw: String) {
        val uri = try {
            Uri.parse(raw)
        } catch (_: Exception) {
            return
        }
        if (uri.scheme != "http" && uri.scheme != "https") return
        try {
            val intent = Intent(Intent.ACTION_VIEW, uri)
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            applicationContext.startActivity(intent)
        } catch (_: Exception) {
        }
    }

    /** 注入给页面的最小 JS 桥（window.RClawDocTask）。只在主线程之外被 WebView
     *  调用；需要碰 UI 的动作统一 runOnUiThread。类保持非 private：WebView 的
     *  @JavascriptInterface 反射调用在部分 ROM 上要求方法所在类可访问。 */
    inner class Bridge {
        @JavascriptInterface
        fun meta(): String {
            return try {
                JSONObject()
                    .put("display", display)
                    .put("path", path)
                    .put("theme", theme)
                    .toString()
            } catch (_: Exception) {
                "{}"
            }
        }

        @JavascriptInterface
        fun close() {
            runOnUiThread { finish() }
        }

        @JavascriptInterface
        fun openUrl(url: String) {
            this@DocTaskActivity.openUrl(url)
        }

        @JavascriptInterface
        fun openExternal(): Boolean {
            val file = File(payloadPath)
            if (!file.isFile) return false
            val ctx = applicationContext
            return try {
                val uri = androidx.core.content.FileProvider.getUriForFile(
                    ctx,
                    ctx.packageName + ".fileprovider",
                    file,
                )
                val mime = NativeBridge.sharedMime(ctx, file, uri)
                val intent = Intent(Intent.ACTION_VIEW)
                intent.setDataAndType(uri, mime)
                intent.addFlags(
                    Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK,
                )
                ctx.startActivity(intent)
                true
            } catch (_: Exception) {
                false
            }
        }
    }
}
