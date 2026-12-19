//! APK 宿主面（阶段 4）：单 .so（`librclaw_desktop.so`）对 Java 导出的 JNI 符号。
//!
//! `rclaw-android` 以 rlib 链入本 crate；Java 侧 `System.loadLibrary("rclaw_desktop")`
//! 后调用的 `Java_ai_rclaw_app_NativeBridge_*` 全部由本模块导出。符号集与旧
//! v0.2.0 工程一致（nativeStart/Stop/IsHealthy/ResolveAgentRoot），包名统一
//! `ai.rclaw.app`；JavaVM 在 `nativeStart` 经 `JNIEnv::get_java_vm` 取得并注入，
//! 不再依赖 `JNI_OnLoad`。

use std::sync::OnceLock;

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;

use crate::state::RunningAgent;

/// 共享运行时 + 无头期遗留的 desktop 通道 outbound 接收端（GUI 采用时接桥）。
pub(crate) struct ApkRuntime {
    pub(crate) agent: RunningAgent,
    pub(crate) pending_outbound: Option<tokio::sync::mpsc::Receiver<rclaw_core::BusMessage>>,
}

/// 进程级共享运行时槽：服务（nativeStart，无 GUI）与 GUI（tauri setup）都经
/// `crate::agent::assemble_apk_agent` 装配；先装配的一方占槽，另一方采用。
pub(crate) static APK_RUNTIME: OnceLock<tokio::sync::Mutex<Option<ApkRuntime>>> = OnceLock::new();

pub(crate) fn apk_runtime_slot() -> &'static tokio::sync::Mutex<Option<ApkRuntime>> {
    APK_RUNTIME.get_or_init(|| tokio::sync::Mutex::new(None))
}

/// APK 宿主的工作区根（home）统一解析（codex R1 P1-8）：与 `home.rs` 同一顺序
/// ——优先 `RCLAW_HOME` 环境变量，否则 `nativeInit` 登记的 filesDir。宿主上下文
/// 未登记（冷启动极早窗口）返回 None，保存侧 fail-closed。
pub(crate) fn apk_home() -> Option<std::path::PathBuf> {
    if let Ok(home) = std::env::var("RCLAW_HOME") {
        if !home.trim().is_empty() {
            return Some(std::path::PathBuf::from(home));
        }
    }
    rclaw_android::host_context().map(|context| context.files_dir)
}

/// JNI 字符串 → Rust String：走 jni crate 的 Java Modified-UTF-8 → UTF-16 →
/// Rust String 转换（`to_string_lossy` 的 C-string 解码会把补充字符/编码后
/// NUL 写成替换字符，codex R1 P1-7）。
fn jstring_to_string(env: &mut JNIEnv<'_>, input: &JString<'_>) -> Result<String, String> {
    // jni 0.21：按值 `String::from(JavaStr)` 才走库内的 Java Modified-UTF-8
    // 正确转换；`String::try_from(&JavaStr)` 需要的 trait 在该版本不存在
    // （codex R2 P0-1）。
    let java_str = env
        .get_string(input)
        .map_err(|e| format!("读取字符串失败: {e}"))?;
    Ok(String::from(java_str))
}

/// JNI Result<()> → 返回串（错误文案，成功为空串）。被 nativeInit/Start/Stop
/// 等既有导出使用；new_string 失败（极罕见）返回 null 引用。
fn result_string(env: JNIEnv<'_>, result: anyhow::Result<()>) -> jstring {
    let message = result.err().map(|e| e.to_string()).unwrap_or_default();
    env.new_string(message)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// 宿主上下文就绪探测（NativeBridge.isHostContextReady）：apk_home 可解析 = true。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_isHostContextReady(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jboolean {
    if apk_home().is_some() {
        jni::sys::JNI_TRUE
    } else {
        jni::sys::JNI_FALSE
    }
}

/// 任务窗 md 编辑保存（JS 桥 writeContent 的原生侧）：与桌面 `media_doc_write`
/// 调用**同一个** Rust 保存核心（更严路径守卫 + 与 agent 写工具同一把规范路径
/// 锁 + 读时哈希并发校验 + 原子写），保存成功后发布新的文档任务代次（新载荷 +
/// 新 meta + latest 指针），保证「系统打开」/冷恢复/同卡再点看到的是已保存的
/// 新内容。docKey 由 Activity 回传（Rust 签发的文档身份），原生端凭 latest
/// 指针 meta 复核「同篇 / 可写 / 基线一致」三件事后才落盘（codex R1 P1-6）——
/// JS 只提交文本与读时哈希。
///
/// 返回 JSON：成功 `{"ok":true,"sha256":...,"contentId":...,"gen":...,"payload":...,"meta":...}`；
/// 保存落盘但快照发布失败 `{"ok":true,"sha256":...,"snapshotError":...}`（工作区
/// 已是最新内容，前端保留新基线并提示旧快照，codex R1 P1-5）；
/// 失败 `{"error":"..."}`。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_saveDocContent(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    rel_path: JString<'_>,
    content: JString<'_>,
    expected_sha256: JString<'_>,
    display: JString<'_>,
    theme: JString<'_>,
    doc_key: JString<'_>,
) -> jstring {
    let outcome = (|| -> Result<serde_json::Value, String> {
        let rel_path = jstring_to_string(&mut env, &rel_path)?;
        let content = jstring_to_string(&mut env, &content)?;
        let expected_sha256 = jstring_to_string(&mut env, &expected_sha256)?;
        let display = jstring_to_string(&mut env, &display)?;
        let theme = jstring_to_string(&mut env, &theme)?;
        let doc_key = jstring_to_string(&mut env, &doc_key)?;

        // 内容里的 NUL 在保存链路（Java Modified UTF-8 ↔ 前端严格 UTF-8）两侧
        // 都容易出错：直接拒绝（正文 md 不含 NUL 是合理前提，codex R1 P1-7）。
        if content.contains('\u{0000}') {
            return Err("内容包含 NUL 字符，无法保存".into());
        }

        // home 统一解析（P1-8）：RCLAW_HOME 优先，回退 filesDir；上下文缺失拒写。
        let home = apk_home().ok_or_else(|| "宿主上下文未就绪，无法保存".to_string())?;

        // 任务窗发布与打开共用同一把锁（指针单写者不变量）。
        // 具名绑定保留到回收结束（仅编译器 unused 提示，codex R3 P0-1 附注）。
        let _open_guard = crate::commands::doc_task_open_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        // P1-6（codex R1）：原生端凭共享定位函数找本篇最新有效 meta（latest
        // 指针优先 + 代次扫描兜底，排除 revoked/无载荷候选），复核——
        // ① 同篇：meta.path 与请求路径一致；
        // ② 可写：meta.writable == true（打开时无附件引用才签发）；
        // ③ 身份：meta.docKey 与回传 docKey 一致（缺身份的旧 meta 拒写）。
        // 基线一致性由保存核心的「重读磁盘哈希 == expected」承担（P1-2：发布
        // 失败时 meta.sha256 停在旧值，若比对 meta 基线会把正常重存误判为
        // 外部改写——磁盘哈希才是真正的并发写探测）。
        let latest_meta =
            crate::commands::doc_task_latest_meta_path(&home, &doc_key).ok_or_else(|| {
                "找不到本文档的任务窗元数据（可能已被关闭清理），请重新打开后再保存".to_string()
            })?;
        let meta_value: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&latest_meta)
                .map_err(|e| format!("读取任务元数据失败: {e}"))?,
        )
        .map_err(|e| format!("任务元数据损坏: {e}"))?;
        if meta_value.get("writable").and_then(|x| x.as_bool()) != Some(true) {
            return Err("本文档为同步附件引用（只读），无法保存".into());
        }
        if meta_value.get("path").and_then(|x| x.as_str()) != Some(rel_path.as_str()) {
            return Err("保存目标与打开时的文档不一致，已拒绝".into());
        }
        let meta_doc_key = meta_value
            .get("docKey")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if meta_doc_key.is_empty() || meta_doc_key != doc_key {
            return Err("文档身份不匹配（旧元数据或来源不明），已拒绝".into());
        }

        // 保存（同一核心 + 同一规范路径锁）。工作区根以 meta.base 为准
        // （v2.8.82 项目工作目录：打开时命中的那棵树——项目工作目录或存储根；
        // 项目会话的文档在项目目录里，回写必须同树，否则读 A 树写 B 树）。
        // P1-06/P1-03（codex R1/R2）：字段按类型严格分派——不存在（≤v2.8.81
        // 旧 meta）回退存储根；非字符串（null/数字等损坏）明确拒绝，绝不静默
        // 回退；字符串走身份校验。P1-02：记录值与存储根按**字符串直比**（同一
        // 构造方产出，会话内稳定），禁止通过重新解析旧路径改变身份——项目目录
        // 被换成指向存储的链接时，canonicalize 会把记录值重解释成存储根，身份
        // 即被偷换；项目记录值保存前重过 validate_workspace_hint（目录可能失效/
        // 被植入 sync 保护区/物理重定向）。
        // P1-01（codex R5）：阻塞保存要求 **canonical** 候选根——所有分支
        // （旧 meta 回退 / 存储等价 / 项目校验）统一产出 canonical 形态，入口
        // 不做任何重解释（目录被换成链接时 canonicalize 会偷换身份）。
        let storage_canonical = {
            let storage_root = home.join("agent");
            storage_root.canonicalize().unwrap_or_else(|_| storage_root.clone())
        };
        let base = match meta_value.get("base") {
            None => storage_canonical,
            Some(serde_json::Value::String(raw)) => {
                if raw.as_str() == storage_canonical.to_string_lossy() {
                    storage_canonical
                } else {
                    let layout = rclaw_store::fs::Layout::new(&storage_canonical);
                    rclaw_runtime::turn::validate_workspace_hint(raw, &layout)
                        .ok_or_else(|| {
                            "文档工作区根已失效，请重新打开文档后再保存".to_string()
                        })?
                }
            }
            Some(_) => {
                return Err("文档工作区元数据损坏，请重新打开文档后再保存".into());
            }
        };
        let new_sha256 = crate::commands::save_workspace_doc_with_lock_blocking(
            &base,
            &rel_path,
            content.as_bytes(),
            &expected_sha256,
        )?;

        // 发布新代：docKey 沿用打开时签发的身份（P0-2 修正——不能按 path 重算，
        // 否则带 chatId 打开的文档会发布到另一张任务卡的命名空间）。
        let extension = rel_path
            .rsplit('.')
            .next()
            .unwrap_or("md")
            .to_ascii_lowercase();
        let published = match crate::commands::publish_doc_task_generation(
            &home,
            &doc_key,
            display.trim(),
            &rel_path,
            theme.trim(),
            content.as_bytes(),
            &extension,
            true,
            &base,
        ) {
            Ok(published) => published,
            // P1-5：工作区已落盘——不能回滚工作区（那才是真丢稿）。返回 ok+新基线
            // +snapshotError，前端保留新基线并提示旧快照（系统打开读旧载荷）。
            Err(publish_error) => {
                return Ok(serde_json::json!({
                    "ok": true,
                    "sha256": new_sha256,
                    "snapshotError": format!("保存成功，但任务窗快照刷新失败: {publish_error}"),
                }));
            }
        };
        // P1-4（codex R1 P1-1 修正）：退役 + 回收都在打开锁内完成（先释放再删
        // 会把并发发布的 meta 当孤儿误删）；只退役严格更旧（gen 三元组比较）的
        // 本篇 meta，载荷交引用扫描统一回收。
        {
            let payload_dir = home.join("doc_task");
            let keep_gen = crate::commands::doc_task_gen_key_of(&published.gen);
            let prefix = format!("meta-{doc_key}-");
            if let Ok(entries) = std::fs::read_dir(&payload_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !p.is_file() || !name.starts_with(&prefix) || !name.ends_with(".json") {
                        continue;
                    }
                    let gen = name
                        .strip_prefix(&prefix)
                        .and_then(|n| n.strip_suffix(".json"))
                        .unwrap_or_default();
                    if crate::commands::doc_task_gen_key_of(gen) < keep_gen {
                        let _ = std::fs::remove_file(&p);
                    }
                }
            }
            crate::commands::reclaim_doc_task_orphans(&home);
        }
        Ok(serde_json::json!({
            "ok": true,
            "sha256": new_sha256,
            "contentId": published.content_id,
            "gen": published.gen,
            "payload": published.payload,
            "meta": published.meta_path.to_string_lossy(),
        }))
    })();
    let json = match outcome {
        Ok(value) => value.to_string(),
        Err(error) => serde_json::json!({ "error": error }).to_string(),
    };
    env.new_string(json)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// C2 宿主代次登记（设计 §4.2/§8.21）：Activity.onCreate 在拉起服务与 `super.onCreate`
/// 之前调用，返回本代 token；Rust 侧就绪按代次成立，旧代销毁只撤销自己。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_beginHostActivity(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    is_changing_configurations: jboolean,
) -> jlong {
    crate::c2_entry::host_activity_begin(is_changing_configurations == JNI_TRUE) as jlong
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_endHostActivity(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
    finishing: jboolean,
) {
    crate::c2_entry::host_activity_end(generation as u64, finishing == JNI_TRUE);
}

/// 新 Activity 完成 Tao/wry 登记（`super.onCreate` 返回后由 Kotlin 主线程 post）：
/// 普通 finish() 后的同进程重开在这里提交唯一建窗函数。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_hostActivityReady(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
) {
    crate::c2_entry::host_activity_ready(generation as u64);
}

/// 旧 Activity 的 `super.onDestroy()` 已返回（R24 P0）：wry 的旧实例清理消息
/// 已同步入 MainPipe，新代重建屏障可据此等待后安全建窗。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_hostActivityDestroyed(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
) {
    crate::c2_entry::host_activity_java_destroyed(generation as u64);
}

/// 登记 APK 实际 debuggable 标志（§5.2）：Rust 的 `debug_assertions` 与 Gradle 变体
/// 由 CI 配对，入口门禁仍以 APK 本体事实为准；未登记按关闭处理。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_registerApkDebuggable(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    debuggable: jboolean,
) {
    crate::c2_entry::register_apk_debuggable(debuggable == JNI_TRUE);
}

/// 登记当前 Activity 创建的主 WebView（JNI 全局引用）：页面加载完成回调必须与
/// 这个实例相同才把该代标成就绪（旧实例晚到的回调/空白首帧都不放行）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_hostWebViewCreated(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
    webview: JObject<'_>,
) {
    crate::c2_entry::android_webview_created(generation as u64, &mut env, &webview);
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeInit(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    files_dir: JString<'_>,
    config_json: JString<'_>,
) -> jstring {
    let result = (|| -> anyhow::Result<()> {
        let vm = env.get_java_vm().map_err(anyhow::Error::from)?;
        rclaw_android::set_java_vm(vm);
        // 凭据持久化必须在 GUI 装配（tauri setup 可能早于服务 nativeStart）之前就绪；
        // 否则 platform_store 会固定选中 unavailable/内存后端，后续再装也不替换。
        rclaw_android::install_web_credential_cipher();
        // 本导出同样跑在 Java 线程上：这里也缓存一次 NativeBridge 类引用。界面先于前台
        // 服务起来时（nativeStart 还没被调用），原生线程上的 JNI 查询（前后台、网络是否
        // 按流量计费）才拿得到应用类。缓存失败不挡启动：nativeStart 里还会再试并报错。
        if let Err(error) = rclaw_android::jni_bridge::cache_native_bridge_class(&mut env) {
            rclaw_android::log_boot(&format!("nativeInit 缓存 NativeBridge 类失败: {error}"));
        }
        let dir = env
            .get_string(&files_dir)
            .map(|s| s.to_string_lossy().into_owned())
            .map_err(anyhow::Error::from)?;
        if dir.trim().is_empty() {
            anyhow::bail!("filesDir 不能为空");
        }
        // 宿主边界下发的全量启动 JSON（R20 P1-03）：GUI 抢到首次装配时，
        // 首迁见证也能看到 PackageManager 事实，而不是退回落盘见证。未提供时
        // 仍记最小上下文（服务 nativeStart 稍后会带全量配置覆盖）。
        let provided = if config_json.is_null() {
            None
        } else {
            env.get_string(&config_json)
                .ok()
                .map(|value| value.to_string_lossy().into_owned())
        };
        let context_json = match provided {
            Some(json) if !json.trim().is_empty() => json,
            _ => serde_json::json!({ "files_dir": dir.trim() }).to_string(),
        };
        rclaw_android::record_host_context(std::path::PathBuf::from(dir.trim()), context_json);
        // 冷启动清扫（R27-02）：nativeInit 只在宿主进程跑一次，此刻内存活动表
        // 必然为空——上一轮宿主/隔离进程残留的 weblogin-* 产物（含密文结果）
        // 全部失效，可安全清除。
        // 清扫失败不阻断启动（R30-03）：启动入口会在占槽前重试并 fail-closed。
        if let Err(error) = rclaw_android::sweep_web_login_artifacts() {
            rclaw_android::log_boot(&format!("冷启动清扫失败（占槽前将重试）: {error}"));
        }
        Ok(())
    })();
    result_string(env, result)
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeStart(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    config_json: JString<'_>,
    python_bridge: jni::objects::JObject<'_>,
) -> jstring {
    let config = (|| -> anyhow::Result<()> {
        let vm = env.get_java_vm().map_err(anyhow::Error::from)?;
        rclaw_android::set_java_vm(vm);
        // 凭据持久化必须在任何装配/登录之前就绪（Keystore AES-GCM）。
        rclaw_android::install_web_credential_cipher();
        rclaw_android::set_python_bridge(&env, python_bridge)?;
        // 本导出跑在 Java 线程上：此刻缓存 NativeBridge 类引用，attached 原生
        // 线程（tauri 命令）后续的 JNI 调用才能拿到应用类（否则 FATAL）。
        rclaw_android::jni_bridge::cache_native_bridge_class(&mut env)?;
        let json = env
            .get_string(&config_json)
            .map(|s| s.to_string_lossy().into_owned())
            .map_err(anyhow::Error::from)?;
        let launch: rclaw_android::AndroidConfig = serde_json::from_str(&json)?;
        let files_dir = std::path::PathBuf::from(launch.files_dir.trim());
        rclaw_android::record_host_context(files_dir.clone(), json.clone());
        // v2 语义：不再走 v0.2.0 的 rclaw_android::start 独立运行时；GUI 场景由
        // tauri setup 装配。服务无头场景（GUI 从未打开）：filesDir/rclaw.toml 已
        // 存在时在独立线程装配共享运行时（napcat/weixin 通道随即可用）。
        // 同进程「停止 → 再启动」：槽内运行时仍在跑，重新亮起健康信号即可，不再新建
        // 一个（故意泄漏的）runtime 去发现「已就绪」——每次重启都泄漏一套线程。
        if apk_runtime_slot()
            .try_lock()
            .is_ok_and(|slot| slot.is_some())
        {
            rclaw_android::set_runtime_healthy(true);
            tracing::info!("APK 共享运行时已就绪，nativeStart 复用");
            return Ok(());
        }
        if files_dir.join("rclaw.toml").is_file() {
            std::thread::Builder::new()
                .name("rclaw-apk-headless".into())
                .spawn(move || {
                    // 故意泄漏：block_on 返回（共享运行时入槽即返回）后 runtime
                    // 若被 drop，agent/心跳/cron 等全部 tokio 任务随之取消——
                    // 心跳停喂，Java 看门狗 150s 后判死杀进程（偶发前台退出的
                    // 真因）。该 runtime 本就是进程级全局运行时，随进程共存亡。
                    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(
                        tokio::runtime::Builder::new_multi_thread()
                            .worker_threads(2)
                            .enable_all()
                            .build()
                            .expect("构建 APK 无头 tokio runtime 失败"),
                    ));
                    runtime.block_on(async move {
                        let mut slot = apk_runtime_slot().lock().await;
                        if slot.is_some() {
                            // 同进程「停止 → 再启动」：既有运行时（agent loop / 通道 /
                            // cron / 心跳任务）仍在泄漏的 runtime 上跑，直接重新亮起
                            // 健康信号即可，不能再装配一套（否则双 agent 同时消费
                            // 同一通道与 cron 表：重复回复、定时任务双发）。
                            rclaw_android::set_runtime_healthy(true);
                            tracing::info!("APK 共享运行时已就绪，无头启动跳过");
                            return;
                        }
                        match crate::agent::assemble_apk_agent(&json, None).await {
                            Ok((agent, pending_outbound)) => {
                                *slot = Some(ApkRuntime {
                                    agent,
                                    pending_outbound,
                                });
                                tracing::info!("APK 无头运行时已就绪（等待 GUI 采用）");
                            }
                            Err(error) => {
                                tracing::error!("APK 无头装配失败: {error}");
                                crate::android_boot_log(&format!("无头装配失败: {error}"));
                            }
                        }
                    });
                })
                .map_err(anyhow::Error::from)?;
        }
        Ok(())
    })();
    result_string(env, config)
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeStop(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    // v0.2.0 独立 host 线程（rclaw_android::start/stop）已删除：nativeStop
    // 只做健康信号清除（GUI 若在前台，其句柄仍有效直到进程退出）。
    // 槽内运行时不清：它跑在故意泄漏的进程级 runtime 上，清槽停不掉任何任务，
    // 只会让同进程的下一次 nativeStart / GUI 启动再装配一套并行的 agent。
    rclaw_android::set_runtime_healthy(false);
    result_string(env, Ok(()))
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeIsHealthy(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jboolean {
    if rclaw_android::is_healthy() {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// `:weblogin` 隔离进程内构造并验证登录材料（C1）。
///
/// 在**隔离进程**里完成 `build_credential` + 身份校验，成功后只回传最小类型化凭据；
/// 失败/未完成只回状态。这样未经校验的原始 script/cookie 不再越过进程边界。
///
/// 返回：`"not_ready"` / `"error:<msg>"` / `{"vendor":..,"fields":{..}}`（已校验）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_verifyWebLogin(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    vendor: JString<'_>,
    origin: JString<'_>,
    script: JString<'_>,
    cookies: JString<'_>,
) -> jstring {
    let read = |env: &mut JNIEnv<'_>, value: &JString<'_>| -> Result<String, String> {
        env.get_string(value)
            .map(|text| text.to_string_lossy().into_owned())
            .map_err(|error| error.to_string())
    };
    let outcome = (|| -> Result<String, String> {
        let vendor_id = read(&mut env, &vendor)?;
        let origin = read(&mut env, &origin)?;
        let script_raw = read(&mut env, &script)?;
        let cookies_raw = read(&mut env, &cookies)?;
        let vendor = rclaw_llm::web::WebVendor::from_id(&vendor_id)
            .ok_or_else(|| format!("未知厂商 {vendor_id}"))?;
        let script: serde_json::Value =
            serde_json::from_str(&script_raw).unwrap_or(serde_json::Value::Null);
        // 逐端点材料（R19-07）：新协议 `{all:{…},byUrl:{url:{…}}}`；
        // 旧格式（纯合并表）按单用途厂商处理，多用途厂商会因缺路径材料被拒绝。
        let cookies_value: serde_json::Value =
            serde_json::from_str(&cookies_raw).unwrap_or(serde_json::Value::Null);
        let per_url_present = cookies_value
            .get("byUrl")
            .map(|value| value.is_object())
            .unwrap_or(false);
        let ambiguous_by_url: std::collections::BTreeMap<String, Vec<String>> = cookies_value
            .get("ambiguousByUrl")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        let (cookies, cookies_by_url) = if per_url_present {
            let all = cookies_value
                .get("all")
                .and_then(|value| {
                    serde_json::from_value::<std::collections::BTreeMap<String, String>>(
                        value.clone(),
                    )
                    .ok()
                })
                .unwrap_or_default();
            let by_url = cookies_value
                .get("byUrl")
                .and_then(|value| {
                    serde_json::from_value::<
                        std::collections::BTreeMap<
                            String,
                            std::collections::BTreeMap<String, String>,
                        >,
                    >(value.clone())
                    .ok()
                })
                .unwrap_or_default();
            (all, by_url)
        } else {
            (
                serde_json::from_value::<std::collections::BTreeMap<String, String>>(cookies_value)
                    .unwrap_or_default(),
                std::collections::BTreeMap::new(),
            )
        };
        let capture = rclaw_llm::web::login::LoginCapture {
            origin: Some(origin),
            script,
            cookies,
            cookies_by_url,
            per_url: per_url_present,
            ambiguous_by_url,
            authorization: None,
        };
        // 「材料尚未齐备」（Config: 登录尚未完成）是**暂态**：继续轮询到 deadline，
        // 不能当成终态错误结束登录窗口；格式/永久不支持才算错误（R15-02）。
        let mut credential = match rclaw_llm::web::login::build_credential(vendor, &capture) {
            Ok(credential) => credential,
            Err(rclaw_llm::LlmError::Config(message)) if message.contains("登录尚未完成") => {
                return Ok("not_ready".to_string());
            }
            Err(error) => return Err(error.to_string()),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let verified = runtime
            .block_on(rclaw_llm::web::vendors::verify_for_login(
                &mut credential,
                None,
            ))
            .map_err(|error| error.to_string())?;
        if !verified {
            return Ok("not_ready".to_string());
        }
        // 完整最小凭据：字段 + 到期元数据一起回传（R15-02）。缺到期时间会让
        // APK 后续无法按「已知到期」走准入续期；协议带版本号，宿主只认 v1。
        Ok(serde_json::json!({
            "state": "ready",
            "protocol": 1,
            "credential": credential,
        })
        .to_string())
    })();
    let text = match outcome {
        Ok(text) => text,
        Err(error) => format!("error:{error}"),
    };
    env.new_string(text)
        .map(|value| value.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// 界面进入 / 离开前台（`NativeBridge.setForeground`，由 MainActivity 的 onResume /
/// onPause 调用）：通知多端同步引擎——后台放宽轮询且只在非计费网络下进行，回到前台立即
/// 同步。引擎还没装配或同步没开时什么都不做；只是往引擎线程投一条消息，不阻塞界面线程。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeSetForeground(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    foreground: jboolean,
) {
    crate::sync_host::set_foreground(foreground != JNI_FALSE);
    // ask_user 退后台补发（docs/ask-user-design.md §6）：离开前台时把仍 pending
    // 的提问补发通知；回到前台不撤（通知由 Settled 撤销）。
    crate::ask_notify::on_foreground(foreground != JNI_FALSE);
}

/// MainActivity 在 nativeInit 后推送当前 APK 版本（与内置 skill marker 同源，
/// `PackageManager.lastUpdateTime`）；版本握手期望值的 GUI 路径来源。空串 = 清除。
/// 返回 void（Java 侧声明一致）：读串失败只落日志——版本缺失会让 Rust 退旧语义
/// （resolve 侧已有 boot log），不能因返回串协议不一致引入未定义行为。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeSetBundledSkillsVersion(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    version: JString<'_>,
) {
    let received = match env.get_string(&version) {
        Ok(value) => value.to_string_lossy().into_owned(),
        Err(error) => {
            // 此刻 tracing 订阅器尚未初始化（init_tracing 在 prepare_environment
            // 之后），boot_debug.log 是唯一可靠通道。
            rclaw_android::log_boot(&format!("nativeSetBundledSkillsVersion 读串失败: {error}"));
            return;
        }
    };
    let received = received.trim();
    if received.is_empty() {
        rclaw_android::set_bundled_skills_version(None);
    } else {
        rclaw_android::set_bundled_skills_version(Some(received.to_string()));
    }
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeWebLoginResult(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    json: JString<'_>,
) {
    let Ok(value) = env.get_string(&json) else {
        return;
    };
    rclaw_android::submit_web_login_result(&value.to_string_lossy());
}

#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_nativeResolveAgentRoot(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    config_json: JString<'_>,
) -> jstring {
    let result = env
        .get_string(&config_json)
        .map(|json| json.to_string_lossy().into_owned())
        .map_err(anyhow::Error::from)
        .and_then(|json| rclaw_android::resolve_agent_root(&json));
    let payload = match result {
        Ok(path) => serde_json::json!({"ok": true, "path": path.display().to_string()}),
        Err(error) => serde_json::json!({"ok": false, "error": error.to_string()}),
    };
    env.new_string(payload.to_string())
        .map(|value| value.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

/// C2：系统分享正文的配对码检查（聊天正文口径：普通正文 + `[附件]`/`[引用媒体]`
/// 行的文件名规则；与桌面分类/签票/提交、Android 消费侧同一实现）。
///
/// Kotlin 侧只调用这一份实现，不自己维护空白集合，避免两端口径分叉。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_containsPairingCode(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) -> jboolean {
    let hit = env
        .get_string(&text)
        .map(|value| {
            rclaw_store::redact::contains_pairing_code_in_chat_text(&value.to_string_lossy())
        })
        .unwrap_or(false);
    if hit {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

/// C2：文件名的配对码检查（去全部空白、无前置词边界；与 Rust 发送侧同一实现）。
#[no_mangle]
pub extern "system" fn Java_ai_rclaw_app_NativeBridge_containsPairingCodeInFilename(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    name: JString<'_>,
) -> jboolean {
    let hit = env
        .get_string(&name)
        .map(|value| {
            rclaw_store::redact::contains_pairing_code_in_filename(&value.to_string_lossy())
        })
        .unwrap_or(false);
    if hit {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}
