package ai.rclaw.app

import android.Manifest
import android.content.Intent
import android.os.Build
import android.os.Bundle
import android.webkit.WebView
import androidx.activity.OnBackPressedCallback
import androidx.core.app.ActivityCompat

class MainActivity : TauriActivity() {
  override fun onCreate(savedInstanceState: Bundle?) {
    AppConfig.trace(this, "activity-onCreate")
    // 不开 edge-to-edge：WebView 83 不支持 safe-area inset env，内容会延伸进
    // 状态栏/手势条区域造成重叠。默认布局让系统自动避让。
    // v2 入口接线（设计 §5 阶段 4）：先同步记录宿主上下文（Rust 侧 home 解析与
    // GUI 装配依赖 filesDir，必须在 tauri app setup 前就绪），再拉起前台服务——
    // 服务负责安装内置 skill、组装启动配置并 nativeStart（含无头共享运行时）。
    NativeBridge.setContext(application)
    TurnNotifications.accept(this, intent)
    NativeBridge.init(filesDir)
    // C2 §8.15 首迁见证：必须在任何装配（GUI setup / 服务 nativeStart）之前落盘，
    // 门禁只在首次迁移时读它（R17 P1-09）。
    AppConfig.recordApkInstallIdentity(this)
    // C2 §5.2：APK 本体 debuggable 事实；入口门禁要求已确认非 debuggable。
    NativeBridge.registerApkDebuggable(
      (applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) != 0)
    // C2 宿主代次（设计 §4.2/§8.21）：必须在拉起服务与 super.onCreate（tauri setup）
    // 之前登记，服务/装配才能区分「GUI 正在握手」与「真正无头」。
    // 配置重建（旋转/字体变化）才允许复用已有 Rust 主窗；普通打开/重开一律
    // 重建（R28/R29 P0：新实例的 isChangingConfigurations 恒为 false）。
    // R30 P0：AndroidX 的 onRetainNonConfigurationInstance 是 final，必须走
    // 开放的 onRetainCustomNonConfigurationInstance 并用同一 token 识别。
    val configRebuild = lastCustomNonConfigurationInstance === CONFIG_REBUILD_TOKEN
    hostGeneration = NativeBridge.beginHostActivity(configRebuild)
    // 版本握手：GUI 装配（tauri setup 的 start_agent）可能早于服务的解包完成，
    // Rust 侧需要期望版本才能区分「旧 marker（覆盖安装）」与「解包完成」——
    // 必须在拉起服务与 super.onCreate（tauri setup）之前推送。
    NativeBridge.setBundledSkillsVersion(RuntimeAssets.currentVersion(this))
    CaptureBridge.attachActivity(this, configRebuild)
    // 浏览器面板（应用内原生视图，盖在聊天 UI 上）的宿主窗口：panel 加进本
    // Activity 的视图树，无需悬浮窗权限。setActivity 会复位 attached 并把
    // WebView 从旧窗口摘回离屏（面板展开期间 Activity 重建的场景）。
    BrowserOverlay.setActivity(this)
    ShareReceiver.handle(this, intent)
    openBrowserPanelIfRequested(intent)
    val service = Intent(this, RClawService::class.java).setAction(RClawService.ACTION_START)
    if (Build.VERSION.SDK_INT >= 26) {
      startForegroundService(service)
    } else {
      startService(service)
    }
    // Android 13+：前台服务常驻通知与「技能待批准」通知都需要 POST_NOTIFICATIONS。
    if (Build.VERSION.SDK_INT >= 33) {
      ActivityCompat.requestPermissions(
        this, arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1001)
    }
    super.onCreate(savedInstanceState)
    // C2 同进程重开：super.onCreate 返回时 Tao/wry 已登记本代 Activity；post 到主线程
    // 队尾保证旧 Activity 的 wry 清理先执行，再让 Rust 提交唯一建窗函数。
    android.os.Handler(mainLooper).post { NativeBridge.hostActivityReady(hostGeneration) }
  }

  /** 返回键接管：后注册 = dispatcher 先调用，wry 内建的 canGoBack/goBack 回调
   *  不再执行（华为 WebView 的原生 goBack() 对 pushState 同文档历史条目会原生
   *  崩溃，crashpad 真机复现）。改为直接调前端 __rclawBack 决策：关最上层弹层
   *  → 呼出侧边栏 → 退出应用；前端未装载（向导/启动期）时按系统默认退出。 */
  override fun onWebViewCreate(webView: WebView) {
    super.onWebViewCreate(webView)
    notificationWebView = webView
    // C2：登记本代 WebView 的 JNI 身份；Rust 的页面完成回调只认同一实例。
    NativeBridge.hostWebViewCreated(hostGeneration, webView)
    onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
      override fun handleOnBackPressed() {
        webView.evaluateJavascript(
          "if (typeof window.__rclawBack === 'function') { window.__rclawBack(); 'handled' } else { 'none' }"
        ) { result ->
          if (result?.contains("none") == true) {
            finish()
          }
        }
      }
    })
    // 通知点击进入（open_browser extra）：UI 已就绪，展开浏览器面板
    //（过码/手动上网入口）。
    if (pendingOpenBrowser) {
      pendingOpenBrowser = false
      NativeBridge.browserOverlayExpandAsync()
    }
  }

  /** 系统分享（应用已在前台时经 onNewIntent 送达，singleTask 不会重建 Activity）。 */
  override fun onNewIntent(intent: Intent) {
    AppConfig.trace(this, "activity-onNewIntent action=${intent.action}")
    // 前台拉下通知栏点进来时 WebView 可能没有 visibilitychange。事件只负责唤醒，
    // 会话标识经已校验的一次性 JNI 入口领取，不拼进脚本。
    if (TurnNotifications.accept(this, intent)) {
      notificationWebView?.evaluateJavascript(
        "window.dispatchEvent(new Event('rclaw-turn-done-open'))", null)
    }
    ShareReceiver.handle(this, intent)
    // Activity 存活路径：webview 必已就绪，直接展开。
    if (intent?.getBooleanExtra("open_browser", false) == true) {
      NativeBridge.browserOverlayExpandAsync()
    }
    super.onNewIntent(intent)
  }

  /** 冷启动路径：记下请求，onWebViewCreate（UI 就绪）时展开。 */
  private fun openBrowserPanelIfRequested(intent: Intent?) {
    if (intent?.getBooleanExtra("open_browser", false) == true) {
      pendingOpenBrowser = true
      AppConfig.trace(this, "browser-panel open requested (pending)")
    }
  }

  private companion object {
    /** 配置重建一次性标记（只在内存中传递，不跨进程）。 */
    val CONFIG_REBUILD_TOKEN = Any()
  }

  private var pendingOpenBrowser = false
  private var notificationWebView: WebView? = null
  /** C2 宿主代次（onCreate 登记，onDestroy 撤销；0 = 未登记）。 */
  private var hostGeneration: Long = 0L

  /** 相机权限结果交给 CaptureBridge 续跑，录音需重新按下。 */
  override fun onRequestPermissionsResult(
    requestCode: Int, permissions: Array<out String>, grantResults: IntArray
  ) {
    super.onRequestPermissionsResult(requestCode, permissions, grantResults)
    val granted = grantResults.isNotEmpty() &&
      grantResults[0] == android.content.pm.PackageManager.PERMISSION_GRANTED
    CaptureBridge.onRequestPermissionsResult(requestCode, granted)
  }

  /** 系统相机（拍照/录视频）结果：CaptureBridge 落盘并写 capture_result.json。 */
  override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
    super.onActivityResult(requestCode, resultCode, data)
    CaptureBridge.onActivityResult(this, requestCode, resultCode, data)
  }

  /** GUI 前后台上报：turn 完成提醒只发给不在前台的用户（正看着聊天流时
   *  弹横幅只会打扰）。 */
  override fun onResume() {
    super.onResume()
    NativeBridge.setForeground(true)
  }

  override fun onPause() {
    if (CaptureBridge.activity === this) {
      NativeBridge.setForeground(false)
      CaptureBridge.recordCancel()
    }
    super.onPause()
  }

  /** R29/R30 P0：AndroidX 的 onRetainNonConfigurationInstance 是 final，必须用
   *  开放的自定义回调；只有配置重建时被系统调用，新实例据此识别复用语义。 */
  override fun onRetainCustomNonConfigurationInstance(): Any = CONFIG_REBUILD_TOKEN

  override fun onDestroy() {
    notificationWebView = null
    AppConfig.trace(this, "activity-onDestroy isFinishing=$isFinishing")
    // C2：只撤销自己这一代（新代先登记、旧代后销毁是配置重建的固定时序）。
    // 与 Tao/wry 的窗口移除条件一致：非配置重建的销毁都会移除 Rust 主窗
    //（系统回收后台 Activity 时 isFinishing 可能为 false，但 isChangingConfigurations
    // 同样为 false），因此重开必须重建 main。
    NativeBridge.endHostActivity(hostGeneration, !isChangingConfigurations)
    // 配置变更重建的时序是「新实例 onCreate → 旧实例 onDestroy」：无条件清空会把
    // 新实例刚登记的引用抹掉，之后拍照/录音永远拿不到 Activity。只清自己的。
    CaptureBridge.detachActivity(this)
    if (BrowserOverlay.activity === this) {
      BrowserOverlay.activity = null
    }
    super.onDestroy()
    // R24 P0：super.onDestroy() 返回时 wry 已把旧 Activity 的 OnDestroy 清理
    // 消息同步入 MainPipe；上报该事实，供新代的重建屏障等待（不能靠 Tao 主线程
    // 往返——它与 Java Looper 是不同线程）。
    NativeBridge.hostActivityDestroyed(hostGeneration)
  }
}
