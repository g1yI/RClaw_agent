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
        /** 每篇文档的稳定标识（文档身份哈希）：Intent data URI 的主体，intoExisting
         *  按 filterEquals（含 data）复用同文档任务、区分不同文档任务，实现多文档
         *  各自一张最近任务卡。 */
        const val EXTRA_DOC_KEY = "docKey"
        /** 本篇文档的 meta 文件绝对路径（冷重建时以它为准恢复显示信息）。 */
        const val EXTRA_META = "meta"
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
    /** 内容哈希（仅来自 meta；onNewIntent 凭它判断同文档内容变化是否重载）。 */
    @Volatile private var contentId = ""
    @Volatile private var metaPath = ""
    /** 全量 SHA-256（md 编辑保存的「读时哈希」基线；meta 缺失 = 旧代，只读）。 */
    @Volatile private var docSha256 = ""
    /** 是否可编辑（meta 由 Rust 侧定死：无同步附件引用的普通工作区文档才可写）。 */
    @Volatile private var docWritable = false
    /** 文档身份（Rust 侧签发，Intent extras + meta 双来源）：保存时回传给原生端
     *  做同篇校验与发布定位，JS/页面层不得指定。 */
    @Volatile private var docKey = ""
    /** 本任务卡当前实际采用的代次（meta gen；codex R7 #8）：保存时回传给原生端
     *  与 latest meta 的 gen 严格核对——脏稿拒收新代时页面停在旧代，latest 已
     *  指向同内容新代，不核对代次就会用新代的身份把旧代草稿保存进另一份。 */
    @Volatile private var adoptedGen = ""
    /** 上次保存响应返回的已安装文件对象身份（codex R8 #8）：快照发布失败时工作区
     *  已换新对象而 meta 仍指向旧身份，保存响应的 identity 随 Activity 保留并随
     *  saveDocContent 回传，保证回退记录写失败也不拒绝应用自己的上一次保存。 */
    @Volatile private var adoptedIdentity = ""
    /** 页面内容是否**成功加载/解码/渲染**（由 Viewer 渲染成功后经 Bridge.reportRendered
     *  上报；codex R8 #40——onPageFinished 只代表 HTML 壳加载完成，载荷加载/解码失败
     *  也会触发，不再作为查看确认门禁）。 */
    @Volatile private var pageReady = false
    /** 已确认渲染内容的摘要（codex R9 #49）：Viewer 只在成功渲染后回传对**已加载
     *  字节**计算的 SHA-256；与采用 meta 的基线一致才接受，查看确认原样上报原生端
     *  做载荷字节哈希复核。空串 = 尚无通过核对的渲染（不给查看记账）。 */
    @Volatile private var renderedSha256 = ""
    /** JS 侧上报的返回键消费状态（编辑态/确认框打开 = true）：原生返回键先交给
     *  页面处理（退编辑/关确认），页面不消费才退后台。 */
    @Volatile private var pageBackConsumed = false
    /** JS 侧上报的脏稿状态（有未保存修改 = true）：新代 meta 采纳与重载前先看它，
     *  脏稿时不重载（保稿优先，新版本等下次打开）。 */
    @Volatile private var pageDirty = false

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
                // 编辑态/确认框打开时（JS 上报 pageBackConsumed=true）先交给页面
                // 处理（退编辑/取消确认），页面不消费才退后台。
                if (pageBackConsumed) {
                    webView?.evaluateJavascript(
                        "window.__docBack && window.__docBack()",
                        null,
                    )
                } else {
                    moveTaskToBack(true)
                }
            }
        })
        loadDocument()
    }

    /** Esc（外接键盘）与系统返回键同一语义：回到 RClaw，文档任务留在后台。 */
    override fun dispatchKeyEvent(event: KeyEvent): Boolean {
        if (event.keyCode == KeyEvent.KEYCODE_ESCAPE) {
            if (event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) {
                // 与系统返回键同一语义：页面消费优先（退编辑/关确认），否则退后台。
                if (pageBackConsumed) {
                    webView?.evaluateJavascript(
                        "window.__docBack && window.__docBack()",
                        null,
                    )
                } else {
                    moveTaskToBack(true)
                }
            }
            return true
        }
        return super.dispatchKeyEvent(event)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        // 脏稿保护（codex 方案评审 P1-5）：有未保存修改时不采纳新代、不重载——
        // 采纳/重载会清空编辑中的草稿。保留当前页面，新版本等用户保存/关闭后再开。
        if (pageDirty) {
            runOnUiThread {
                webView?.evaluateJavascript(
                    "window.__docNotice && window.__docNotice('文档有未保存的修改，新版本未加载')",
                    null,
                )
            }
            return
        }
        val previousPath = path
        val previousDisplay = display
        val previousContent = contentId
        val previousTheme = theme
        // codex R10 #60：同一内容再激活会跳过重载，必须保留对**未变渲染字节**的
        // 既有确认；applyIntent 会清 renderedSha256，先暂存并在确认内容一致时恢复。
        val previousRendered = renderedSha256
        val previousPageReady = pageReady
        setIntent(intent)
        applyIntent(intent)
        // 同一篇再点时 Rust 已按新代次发布新 meta（EXTRA_META 指向它）：
        // 重新采用后再比较，contentId 只存在于此，缺了它重载判定恒为真。
        adoptPersistedMeta()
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
        } else if (previousPageReady && previousRendered.isNotEmpty() &&
            previousRendered.equals(docSha256, ignoreCase = true)
        ) {
            // 渲染字节未变：沿用已核对过的渲染摘要并立即补报一次重激活查看。
            renderedSha256 = previousRendered
            reportViewedIfReady()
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
        // 每个 Intent 先按 extras 重置状态；meta 权威字段（contentId）由
        // adoptPersistedMeta 再填充——adopt 失败时不得沿用上一轮的值。
        contentId = ""
        // 可编辑基线与采用代次同样重置：adopt 失败（旧 meta 无 sha256/writable）
        // 时只读、保存拒绝。
        docSha256 = ""
        docWritable = false
        adoptedGen = ""
        adoptedIdentity = ""
        renderedSha256 = ""
        docKey = intent.getStringExtra(EXTRA_DOC_KEY) ?: ""
        display = (intent.getStringExtra(EXTRA_DISPLAY) ?: "文档").ifBlank { "文档" }
        path = intent.getStringExtra(EXTRA_PATH) ?: "document.md"
        payloadPath = intent.getStringExtra(EXTRA_PAYLOAD) ?: ""
        theme = intent.getStringExtra(EXTRA_THEME) ?: "dark"
        metaPath = intent.getStringExtra(EXTRA_META) ?: ""
        updateTaskDescription()
    }

    /** Rust 在拉起本 Activity 前已把本篇文档信息写入专属 meta 文件。冷重建时
     *  系统可能沿用首次启动的 Intent extras（指向首代 meta）；而 latest 指针
     *  也可能因 Rust 写失败滞留旧代。候选取自三方：指针、本篇全部代次扫描
     *  （兜底：指针与 extras 都旧时也能找到磁盘最新有效代）、extras meta——
     *  按 gen 取更新的一代采用；全不可用则不采用（走加载失败 UI）。 */
    private fun adoptPersistedMeta() {
        val intentDocKey = intent?.getStringExtra(EXTRA_DOC_KEY) ?: ""
        val baseDir = File(payloadPath.ifEmpty { metaPath }).parentFile
        val candidates = ArrayList<MetaCandidate>(3)
        if (docKey.isNotEmpty() && baseDir != null) {
            // Rust 的 latest 指针（内容为最新代 meta 路径，单写者原子重写）。
            val pointerMeta = try {
                JSONObject(File(baseDir, "latest-$docKey.json").readText()).optString("meta")
            } catch (_: Exception) {
                ""
            }
            // 指针候选同样排除 revoked 标记（codex R3 P1-3：指针/extras 不得绕过）。
            if (pointerMeta.isNotEmpty() && !isRevokedMeta(pointerMeta, baseDir)) {
                readMetaCandidate(pointerMeta)?.let { candidates.add(it) }
            }
            // 兜底扫描：本篇全部已发布代次 meta（指针滞留/失效时这里能找到
            // 最新代）。只认 .json 终稿——写 meta 中途被杀留下的 .tmp 是未
            // 提交代次，不进候选。
            baseDir
                .listFiles { f ->
                    f.isFile &&
                        f.name.startsWith("meta-$intentDocKey-") &&
                        f.name.endsWith(".json") &&
                        // 回滚删除/隔离均失败时 Rust 会打 revoked 标记（P2-8）：
                        // 被标记的失效代不进候选，避免扫描采纳出旧内容。
                        !File(baseDir, "revoked-" + f.name.removePrefix("meta-")).isFile
                }
                ?.forEach { f -> readMetaCandidate(f.path)?.let { candidates.add(it) } }
        }
        if (metaPath.isNotEmpty() && baseDir != null && !isRevokedMeta(metaPath, baseDir)) {
            readMetaCandidate(metaPath)?.let { candidates.add(it) }
        }
        // gen 相同（如指针 = 扫描命中同一文件）取列表靠后者；extras 列在最后，
        // 与指针/扫描同代时以本代 Intent 为准。
        var best: MetaCandidate? = null
        for (candidate in candidates) {
            best =
                if (best == null || genNewer(candidate.gen, best.gen) || candidate.gen == best.gen) {
                    candidate
                } else {
                    best
                }
        }
        val adopted = best ?: return
        display = adopted.display.ifBlank { display }
        path = adopted.path.ifBlank { path }
        payloadPath = adopted.payload
        theme = adopted.theme.ifBlank { theme }
        contentId = adopted.contentId.ifBlank { contentId }
        docSha256 = adopted.sha256
        docWritable = adopted.writable
        // 记录本卡实际采用的代次（codex R7 #8）：保存回传给原生端做代次一致
        // 性核对；查看确认也携带它。
        adoptedGen = adopted.genText
        adoptedIdentity = adopted.identity
        // 旧 meta 缺 docKey 时保持空串 = 只读（不回退 extras，codex R2 P0-3/P1-6）
        // docKey 保持 Intent extras 签发身份（不采纳 meta 值——保存时原生端凭
        // extras 身份与 meta.docKey 交叉核对，codex R3 P1-2/P1-6）。
        // 关闭清理删除的是当前展示代次的 meta，与采用来源保持一致。
        metaPath = adopted.file
        updateTaskDescription()
    }

    /** meta gen 代次（nanos-pid-seq 十六进制三元组）解析为可比较值；解析失败
     *  视为最旧（ULong.MIN_VALUE 起底）。 */
    private fun parseGen(gen: String): Triple<ULong, ULong, ULong> {
        val parts = gen.split("-")
        if (parts.size != 3) {
            return Triple(ULong.MIN_VALUE, ULong.MIN_VALUE, ULong.MIN_VALUE)
        }
        val nanos =
            parts[0].toULongOrNull(16) ?: return Triple(ULong.MIN_VALUE, ULong.MIN_VALUE, ULong.MIN_VALUE)
        val pid =
            parts[1].toULongOrNull(16) ?: return Triple(ULong.MIN_VALUE, ULong.MIN_VALUE, ULong.MIN_VALUE)
        val seq =
            parts[2].toULongOrNull(16) ?: return Triple(ULong.MIN_VALUE, ULong.MIN_VALUE, ULong.MIN_VALUE)
        return Triple(nanos, pid, seq)
    }

    /** 逐分量比较代次三元组：a 是否严格新于 b。 */
    private fun genNewer(
        a: Triple<ULong, ULong, ULong>,
        b: Triple<ULong, ULong, ULong>,
    ): Boolean {
        if (a.first != b.first) return a.first > b.first
        if (a.second != b.second) return a.second > b.second
        return a.third > b.third
    }

    /** 一份可用 meta 候选（payload 文件存在才有效）。 */
    private data class MetaCandidate(
        val file: String,
        val gen: Triple<ULong, ULong, ULong>,
        /** gen 原文（保存回传 / 查看确认携带，codex R7 #8/#46）。 */
        val genText: String,
        val payload: String,
        val display: String,
        val path: String,
        val theme: String,
        val contentId: String,
        val sha256: String,
        val writable: Boolean,
        val docKey: String,
        val identity: String,
    )

    /** meta 是否被回滚打上 revoked 标记（指针/extras 候选同扫描一样排除）。 */
    private fun isRevokedMeta(metaFilePath: String, baseDir: File): Boolean {
        val name = File(metaFilePath).name
        return name.startsWith("meta-") &&
            File(baseDir, "revoked-" + name.removePrefix("meta-")).isFile
    }

    /** 读一份 meta 为候选；文件缺失/损坏/payload 不存在返回 null。 */
    private fun readMetaCandidate(metaFilePath: String): MetaCandidate? {
        return try {
            val meta = JSONObject(File(metaFilePath).readText())
            val metaPayload = meta.optString("payload")
            if (metaPayload.isEmpty() || !File(metaPayload).isFile) return null
            MetaCandidate(
                file = metaFilePath,
                gen = parseGen(meta.optString("gen")),
                genText = meta.optString("gen"),
                payload = metaPayload,
                display = meta.optString("display"),
                path = meta.optString("path"),
                theme = meta.optString("theme"),
                contentId = meta.optString("contentId"),
                sha256 = meta.optString("sha256"),
                writable = meta.optBoolean("writable", false),
                docKey = meta.optString("docKey"),
                identity = meta.optString("identity"),
            )
        } catch (_: Exception) {
            null
        }
    }

    /** 顶栏 ✕ 关闭（isFinishing）时删除本篇自己的 meta 文件。meta 文件名含本篇
     *  代次（Rust 每次打开新文件），不会被任何其它打开重写，删除无并发对象；
     *  载荷回收统一由 Rust 在下次打开文档时按「现存 meta 引用」清孤儿——单写
     *  者、DOC_TASK_OPEN_LOCK 锁内，Activity 不参与载荷删除（无跨进程竞态）。
     *  codex R9 #3：外部编辑快照已登记进 Rust 侧可恢复快照存储
     *  （.doc_open/<id>/.rclaw-open-meta.json），**不再有任何随 Activity 生命
     *  周期的删除路径**——外部编辑器已保存的改动只能由「检查 → 导回/另存副本/
     *  显式清理」流程移除，任务窗关闭不得递归删除。 */
    private fun cleanupPayload() {
        try {
            if (metaPath.isNotEmpty()) File(metaPath).delete()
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

                override fun onPageFinished(view: WebView?, url: String?) {
                    super.onPageFinished(view, url)
                    // 仅 HTML 壳加载完成不等于内容展示成功（codex R8 #40）：载荷
                    // 拉取/解码失败也会触发 onPageFinished。查看确认改由 Viewer
                    // 成功展示后经 Bridge.reportRendered 上报。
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
        // 重载即进入新的展示周期：门禁复位，等待 Viewer 内容成功渲染后经
        // Bridge.reportRendered 上报（codex R8 #40；HTML 壳 onPageFinished 不算）。
        pageReady = false
        renderedSha256 = ""
        webView?.loadUrl(START_URL)
    }

    /** 页面内容成功展示 / 最近任务重激活后的查看确认（codex R7 #46 / R8 #40 /
     *  R9 #49）：携带实际采用的代次与**已核对渲染摘要**回报原生端；原生端核对
     *  meta、载荷字节哈希、来源消息与精确文档身份后才记，本侧不做任何本地计数。 */
    private fun reportViewedIfReady() {
        if (!pageReady || docKey.isEmpty() || adoptedGen.isEmpty() || renderedSha256.isEmpty()) {
            return
        }
        try {
            NativeBridge.reportDocTaskViewed(docKey, adoptedGen, renderedSha256)
        } catch (_: Throwable) {
        }
    }

    override fun onResume() {
        super.onResume()
        // 系统最近任务切回（无 onNewIntent）也计一次重激活查看：以页面内容已
        // 成功渲染为门禁。
        reportViewedIfReady()
    }

    /** 本次「系统打开」的可写编辑快照（codex R9 #3，原 R8 #6 的任务窗私有副本
     *  已废弃——它会随任务关闭被递归删除，外部编辑器保存的改动随之丢失）：转调
     *  Rust 把采用代次的载荷按摘要核对后复制进**可恢复快照存储**
     *  （.doc_open/<id>/.rclaw-open-meta.json，与桌面浏览器系统打开同一存储）
     *  并经既有 Java 桥以 ACTION_EDIT 交给外部编辑器。登记失败一律回退只读打开，
     *  绝不落未登记的可写副本；快照只能由「检查 → 导回/另存副本/显式清理」移除。 */
    private fun openExternalEditableRegistered(): Boolean {
        return try {
            docKey.isNotEmpty() && adoptedGen.isNotEmpty() &&
                NativeBridge.openDocEditSnapshotExternal(docKey, adoptedGen)
        } catch (_: Throwable) {
            false
        }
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
                    .put("sha256", docSha256)
                    .put("writable", docWritable && NativeBridge.isHostContextReady())
                    .toString()
            } catch (_: Exception) {
                "{}"
            }
        }

        /** JS 上报返回键消费状态（编辑态/确认框打开/保存中 = true）。volatile
         *  字段直接写（JavaBridge 线程写、UI 线程读，volatile 保可见性）。 */
        @JavascriptInterface
        fun setBackConsumed(consumed: Boolean) {
            pageBackConsumed = consumed
        }

        /** JS 上报脏稿状态（仅「有未保存修改」= true；保存中不算——保存落盘后
         *  内容已安全，不阻止新代采纳）。onNewIntent 凭它保稿。 */
        @JavascriptInterface
        fun setPageDirty(dirty: Boolean) {
            pageDirty = dirty
        }

        /** Viewer 内容成功加载/解码/渲染后上报（codex R8 #40 / R9 #49）：只有此刻
         *  才允许记一次查看确认（取代 onPageFinished 的 HTML 壳就绪误计）。携带
         *  对**已渲染字节**计算的 SHA-256——空摘要（decode 失败拿不出哈希）或与
         *  当前采用 meta 基线不符（旧页面迟到回调/换代）一律拒绝，不给查看记账。 */
        @JavascriptInterface
        fun reportRendered(renderedSha: String?) {
            val expected = docSha256
            if (renderedSha.isNullOrEmpty() || expected.isEmpty() ||
                !renderedSha.equals(expected, ignoreCase = true)
            ) {
                return
            }
            renderedSha256 = renderedSha
            pageReady = true
            reportViewedIfReady()
        }

        /** md 编辑保存：转调 Rust（与桌面 media_doc_write 同一保存核心 + 发布新
         *  代次）。docKey 由页面回传（Activity 持有的 Rust 签发身份），原生端再
         *  凭 latest 指针 meta 复核可写性/基线/同篇，不是 JS 说了算（codex
         *  P1-6）。返回 Rust 给的 JSON 原文（成功含 ok/sha256/contentId/gen/
         *  payload/meta，失败含 error）；成功时在当前线程同步更新 volatile 状态
         *  （无跨线程竞态），「系统打开」与冷恢复随即读到新载荷。 */
        @JavascriptInterface
        fun writeContent(content: String, expectedSha256: String): String {
            // 桥门禁（codex R1 P1-6）：meta 标记只读的文档，页面层按钮已隐藏，
            // 这里再挡一道（防失效页面/绕过 UI 的调用）。
            if (!docWritable) {
                return JSONObject().put("error", "本文档为同步附件引用（只读），无法保存").toString()
            }
            // P2-7（codex R3）：保存转后台线程——JavaBridge 线程不再被文件锁、
            // 写盘与回收阻塞；完成后回 UI 线程经 evaluateJavascript 回执给页面
            // （window.__docSaveDone），volatile 状态在回执线程整组更新。
            Thread {
                val raw = try {
                    NativeBridge.saveDocContent(
                        path,
                        content,
                        expectedSha256,
                        display,
                        theme,
                        docKey,
                        adoptedGen,
                        adoptedIdentity,
                    )
                } catch (t: Throwable) {
                    JSONObject().put("error", "保存失败: ${t.message}").toString()
                }
                try {
                    val obj = JSONObject(raw)
                    val ok = obj.optBoolean("ok", false)
                    val snapshotError = obj.has("snapshotError")
                    val newIdentity = obj.optString("identity")
                    // codex R8 #8：保存响应的已安装身份在成功与快照失败两种情况下
                    // 都保留到 Activity 状态并回传下一次保存（回退记录写失败时仍
                    // 凭它继续保存）。
                    if (ok && newIdentity.isNotEmpty()) adoptedIdentity = newIdentity
                    // P1-2 / R8 #7/#8：快照发布成功才推进 payload/meta/adoptedGen；
                    // snapshotError（工作区已写、快照刷新失败）时保留旧快照与旧代次，
                    // 但基线哈希推进到新内容（下一次保存以它为 expected），且已
                    // 安装身份随响应保留。
                    if (ok && !snapshotError) {
                        payloadPath = obj.optString("payload")
                        contentId = obj.optString("contentId")
                        metaPath = obj.optString("meta")
                        docSha256 = obj.optString("sha256")
                        adoptedGen = obj.optString("gen")
                        // codex R10 #60：保存成功的新内容已由页面渲染（编辑态即
                        // 该内容）；显式把渲染摘要推进到新基线，后续重激活查看
                        // 确认不会因 rendered 仍是旧摘要而被原生端拒绝。
                        if (docSha256.isNotEmpty()) renderedSha256 = docSha256
                    } else if (ok && snapshotError) {
                        val newSha = obj.optString("sha256")
                        if (newSha.isNotEmpty()) {
                            docSha256 = newSha
                            // 工作区已写新内容（页面显示它），快照仍是旧载荷：推进
                            // 渲染摘要为真实渲染的已保存内容；原生端按旧 meta 校验
                            // 会 fail-closed，绝不误记。
                            renderedSha256 = newSha
                        }
                    }
                } catch (_: Throwable) {
                }
                runOnUiThread {
                    webView?.evaluateJavascript(
                        "window.__docSaveDone && window.__docSaveDone(" + JSONObject.quote(raw) + ")",
                        null,
                    )
                }
            }.start()
            // 同步返回受理标记；真正结果经 __docSaveDone 异步回执。
            return JSONObject().put("accepted", true).toString()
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
                // 只读文档（同步附件引用等）：内容寻址载荷不可变，只授只读查看。
                if (!docWritable) {
                    val uri = androidx.core.content.FileProvider.getUriForFile(
                        ctx,
                        ctx.packageName + ".fileprovider",
                        file,
                    )
                    val mime = NativeBridge.sharedMime(ctx, file, uri)
                    val view = Intent(Intent.ACTION_VIEW)
                    view.setDataAndType(uri, mime)
                    view.addFlags(
                        Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK,
                    )
                    ctx.startActivity(view)
                    return true
                }
                // 可写文档（codex R9 #3）：「系统打开」转调 Rust——按摘要核对载荷后
                // 复制进可恢复快照存储（登记 .rclaw-open-meta.json）并经既有 Java 桥
                // 以 ACTION_EDIT + 读写授权交给外部编辑器；写授权只覆盖这份登记过的
                // 副本，绝不暴露共享载荷。登记/拉起失败回退只读查看不可变载荷。
                if (openExternalEditableRegistered()) {
                    return true
                }
                val viewUri = androidx.core.content.FileProvider.getUriForFile(
                    ctx,
                    ctx.packageName + ".fileprovider",
                    file,
                )
                val viewMime = NativeBridge.sharedMime(ctx, file, viewUri)
                val view = Intent(Intent.ACTION_VIEW)
                view.setDataAndType(viewUri, viewMime)
                view.addFlags(
                    Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK,
                )
                ctx.startActivity(view)
                true
            } catch (_: Exception) {
                false
            }
        }
    }
}
