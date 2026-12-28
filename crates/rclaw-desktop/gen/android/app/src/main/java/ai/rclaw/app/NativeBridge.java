package ai.rclaw.app;

public final class NativeBridge {
    static {
        System.loadLibrary("rclaw_desktop");
    }

    /** setContext 记录的 application context：openUrl / 分享 / 剪贴板 / 保活引导 /
     *  CDP 浏览器 / 完成通知等全部 Rust→Java 入口经此取系统服务。主线程或服务
     *  执行线程写入、JNI 附加的原生线程读取，volatile 与 appInForeground 同一纪律。 */
    private static volatile android.content.Context appContext;

    private NativeBridge() {}

    /** C2：配对码检查（正文）。实现在 Rust（与配对解析同口径：移除全部空白）。 */
    static native boolean containsPairingCode(String text);

    /** C2：文件名配对码检查（去全部空白、无前置词边界）。 */
    static native boolean containsPairingCodeInFilename(String name);

    /** 宿主上下文就绪探测（apk_home = RCLAW_HOME 或 filesDir 可解析）：任务窗
     *  可写性展示的门槛之一（冷启动宿主未登记时只读）。实现在 android_host.rs。 */
    static native boolean isHostContextReady();

    /** 文档任务窗 md 编辑保存（Rust android_host.rs）：与桌面 media_doc_write 同一
     *  保存核心（路径守卫/路径锁/读时哈希并发校验/原子写），保存成功后发布新代次。
     *  adoptedGen 是页面**实际采用的代次**（脏稿拒收新代时停在被采用的旧代），
     *  原生端按它与最新 meta 的 gen 严格核对后才落盘（codex R7 #8）。
     *  返回 JSON：成功 {ok,sha256,identity,contentId,gen,payload,meta}，
     *  快照刷新失败 {ok,sha256,identity,snapshotError}，失败 {error}。 */
    static native String saveDocContent(
            String path,
            String content,
            String expectedSha256,
            String display,
            String theme,
            String docKey,
            String adoptedGen,
            String adoptedIdentity);

    /** 文档任务窗查看确认（codex R7 #46 / R9 #49）：页面成功渲染后由 Activity
     *  携带实际采用的代次与**已核对渲染摘要**回报；原生端核对对应 meta 存在、
     *  磁盘载荷字节哈希 = meta 基线 = 回传摘要（非空）、来源消息与精确文档身份
     *  匹配后才记查看。返回是否已记录。 */
    static native boolean reportDocTaskViewed(String docKey, String adoptedGen, String renderedSha256);

    /** 任务窗「系统打开」可写编辑快照（codex R9 #3）：Rust 按摘要核对采用代次
     *  载荷后，复制进可恢复快照存储（.doc_open/<id>/.rclaw-open-meta.json，与
     *  桌面同一登记/检查/导回/清理流程）并经既有 Java 桥以 ACTION_EDIT 交给外部
     *  编辑器。任何一步失败返回 false（调用方回退只读打开）。 */
    static native boolean openDocEditSnapshotExternal(String docKey, String adoptedGen);

    /** 用系统浏览器打开外部链接（Rust open_url 的 JNI 入口）。 */
    /** 启动 `:weblogin` 进程的独立登录 WebView（每次会话独立数据目录）。 */
    static String startWebLogin(
            String session,
            String vendor,
            String url,
            String origin,
            String home,
            String completeJs,
            String extractJs,
            String cookies,
            String cookieUrls,
            String cookiesAll) {
        android.content.Context context = appContext;
        if (context == null) {
            return "error:app context 未初始化";
        }
        try {
            android.content.Intent intent =
                    new android.content.Intent(context, WebLoginActivity.class);
            intent.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            intent.putExtra(WebLoginActivity.EXTRA_SESSION, session);
            intent.putExtra(WebLoginActivity.EXTRA_VENDOR, vendor);
            intent.putExtra(WebLoginActivity.EXTRA_URL, url);
            intent.putExtra(WebLoginActivity.EXTRA_ORIGIN, origin);
            intent.putExtra(WebLoginActivity.EXTRA_HOME, home);
            intent.putExtra(WebLoginActivity.EXTRA_COMPLETE, completeJs);
            intent.putExtra(WebLoginActivity.EXTRA_EXTRACT, extractJs);
            intent.putExtra(WebLoginActivity.EXTRA_COOKIES, cookies);
            intent.putExtra(WebLoginActivity.EXTRA_COOKIE_URLS, cookieUrls);
            intent.putExtra(WebLoginActivity.EXTRA_COOKIES_ALL, cookiesAll);
            context.startActivity(intent);
            return "ok";
        } catch (Throwable error) {
            return "error:" + error.getMessage();
        }
    }

    /** 启动 `:weblogin` 进程的 Z.ai 运行时验证窗口（独立数据目录）。 */
    static String startWebCaptcha(String session, String promptId, String page) {
        android.content.Context context = appContext;
        if (context == null) {
            return "error:app context 未初始化";
        }
        try {
            android.content.Intent intent =
                    new android.content.Intent(context, WebLoginActivity.class);
            intent.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            intent.putExtra(WebLoginActivity.EXTRA_SESSION, session);
            intent.putExtra(WebLoginActivity.EXTRA_VENDOR, promptId);
            intent.putExtra(WebLoginActivity.EXTRA_MODE, "captcha");
            intent.putExtra(WebLoginActivity.EXTRA_PAGE, page);
            context.startActivity(intent);
            return "ok";
        } catch (Throwable error) {
            return "error:" + error.getMessage();
        }
    }

    /** 旧 PID 可能在重启后被别的应用复用。仅查询本应用的独立登录进程。
     *  0 表示确认没有，-1 表示拿不到本应用的进程列表。 */
    static int webLoginPid() {
        android.content.Context context = appContext;
        if (context == null) return -1;
        android.app.ActivityManager manager = context.getSystemService(android.app.ActivityManager.class);
        if (manager == null) return -1;
        java.util.List<android.app.ActivityManager.RunningAppProcessInfo> processes =
                manager.getRunningAppProcesses();
        if (processes == null) return -1;
        String login = context.getPackageName() + ":weblogin";
        boolean hostSeen = false;
        for (android.app.ActivityManager.RunningAppProcessInfo process : processes) {
            if (process.uid != android.os.Process.myUid()) continue;
            if (login.equals(process.processName)) return process.pid;
            if (process.pid == android.os.Process.myPid()) hostSeen = true;
        }
        return hostSeen ? 0 : -1;
    }

    /** 通知 :weblogin 进程关闭指定会话（取消/宿主撤销）。 */
    static void cancelWebLogin(String session) {
        android.content.Context context = appContext;
        if (context == null) {
            return;
        }
        try {
            context.sendBroadcast(
                    new android.content.Intent(WebLoginActivity.ACTION_CANCEL)
                            .setPackage(context.getPackageName())
                            .putExtra(WebLoginActivity.EXTRA_SESSION, session));
        } catch (Throwable ignored) {
        }
    }

    static native void nativeWebLoginResult(String json);
    /** 在 :weblogin 隔离进程内构造并校验登录材料；只回传已校验的最小凭据（C1）。 */
    static native String verifyWebLogin(String vendor, String origin, String scriptJson, String cookiesJson);

    static void webLoginResult(String json) {
        nativeWebLoginResult(json == null ? "" : json);
    }

    /**
     * 免费网页模型凭据加密（Android Keystore AES-GCM；设计稿 §20.3）。
     * 明文/密文都只在宿主进程内流转，不写日志。
     */
    static String secureEncrypt(String plain) {
        try {
            return SecureStore.encrypt(plain == null ? "" : plain);
        } catch (Throwable error) {
            return "";
        }
    }

    static String secureDecrypt(String data) {
        try {
            String value = SecureStore.decrypt(data == null ? "" : data);
            return value == null ? "" : value;
        } catch (Throwable error) {
            return "";
        }
    }

    /**
     * 严格解密（R28-08）：解密失败返回 **null**（JNI 侧为 None），与成功解出
     * 的空串区分——结果文件领取据此判断「确认无效」；JNI/Keystore 调用本身
     * 失败由 Rust 侧以 Err 呈现（暂时不可用）。仅结果文件通道使用。
     */
    static String secureDecryptStrict(String data) {
        // 不捕获异常（R29-09）：Keystore/Provider 瞬时不可用经 JNI 变成
        // Rust 的 Err（Unavailable 保留密文重试）；null 只表示确认无效。
        return SecureStore.decryptStrict(data == null ? "" : data);
    }

    static boolean openUrl(String url) {
        android.content.Context context = appContext;
        if (context == null || url == null || url.isEmpty()) {
            return false;
        }
        try {
            android.content.Intent intent = new android.content.Intent(
                    android.content.Intent.ACTION_VIEW, android.net.Uri.parse(url));
            intent.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            context.startActivity(intent);
            return true;
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "openUrl failed", error);
            return false;
        }
    }

    /** 应用内更新：拉起系统安装器安装已下载的 APK（Rust install_update 的 JNI 入口）。
     *  absPath 必须位于 FileProvider 暴露的 files/ 之下（下载命令落在 files/update/）。
     *  Android 8+ 首次会先引导到「未知来源安装」授权页，授权后重新点更新即可。 */
    static boolean installUpdate(String absPath) {
        android.content.Context context = appContext;
        if (context == null || absPath == null || absPath.isEmpty()) {
            return false;
        }
        try {
            java.io.File apk = new java.io.File(absPath);
            if (!apk.isFile() || apk.length() == 0) {
                return false;
            }
            android.net.Uri uri = androidx.core.content.FileProvider.getUriForFile(
                    context, context.getPackageName() + ".fileprovider", apk);
            android.content.Intent intent = new android.content.Intent(android.content.Intent.ACTION_VIEW);
            intent.setDataAndType(uri, "application/vnd.android.package-archive");
            intent.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
                    | android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            context.startActivity(intent);
            return true;
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "installUpdate failed", error);
            return false;
        }
    }

    /** 应用内更新预检（Rust verify_update_apk 的 JNI 入口）：安装前本地校验
     *  待装 APK 与已安装包的签名/包名/versionCode。系统安装器对「同包名不同
     *  签名」只会弹「软件包与现有软件包存在冲突」，用户既看不出是签名问题，
     *  也不知道继续重装=丢失本地配置——这里提前拦下并给出可操作的原因。
     *  返回 "ok" 或可直接展示在更新卡片上的中文原因。 */
    public static String verifyUpdateApk(String absPath) {
        android.content.Context context = appContext;
        if (context == null) {
            return "应用未就绪（宿主上下文未初始化，稍后重试）";
        }
        try {
            java.io.File apk = new java.io.File(absPath);
            if (!apk.isFile() || apk.length() == 0) {
                return "更新包不存在或为空（下载可能未完成）";
            }
            android.content.pm.PackageManager pm = context.getPackageManager();
            String self = context.getPackageName();
            android.content.pm.PackageInfo update = archiveInfo(pm, absPath);
            if (update == null) {
                return "更新包无法解析（文件损坏或不是有效 APK）";
            }
            if (!self.equals(update.packageName)) {
                return "更新包不是本应用（包名 " + update.packageName + "，本机 " + self + "）";
            }
            android.content.pm.PackageInfo installed = packageInfo(pm, self);
            if (installed == null) {
                return "读取已安装版本信息失败";
            }
            java.util.List<String> installedCerts = signerSha256(installed);
            java.util.List<String> updateCerts = signerSha256(update);
            if (installedCerts.isEmpty()) {
                android.util.Log.w("NativeBridge", "verifyUpdateApk: installed signers unavailable");
                return "ok";
            }
            if (updateCerts.isEmpty()) {
                // 个别机型/系统版本解析 APK 归档签名会失败：不误拦，交回系统
                // 安装器兜底（最坏退化为原来的「冲突」提示）。
                android.util.Log.w("NativeBridge", "verifyUpdateApk: archive signers unavailable");
                return "ok";
            }
            if (!new java.util.HashSet<>(installedCerts).containsAll(updateCerts)) {
                return "更新包与已安装版本的签名不一致，系统会拒绝覆盖安装（报「软件包与现有软件包存在冲突」）。"
                        + "远端包与本地自编译包必须用同一份签名证书：本地 debug 包请配置与发布共用"
                        + "的 app/rclaw-update.keystore 后重编，或先卸载重装（本地配置会丢失）。";
            }
            long installedCode = versionCode(installed);
            long updateCode = versionCode(update);
            if (updateCode < installedCode) {
                return "更新包 versionCode（" + updateCode + "）低于已安装版本（" + installedCode + "），系统会拒绝降级安装";
            }
            return "ok";
        } catch (Exception error) {
            android.util.Log.e("NativeBridge", "verifyUpdateApk failed", error);
            return "更新包校验失败: " + error;
        }
    }

    private static android.content.pm.PackageInfo packageInfo(
            android.content.pm.PackageManager pm, String pkg) {
        try {
            if (android.os.Build.VERSION.SDK_INT >= 28) {
                return pm.getPackageInfo(pkg, android.content.pm.PackageManager.GET_SIGNING_CERTIFICATES);
            }
            // API 26/27 走旧签名字段（GET_SIGNATURES，API 33 起 deprecated）。
            return pm.getPackageInfo(pkg, android.content.pm.PackageManager.GET_SIGNATURES);
        } catch (android.content.pm.PackageManager.NameNotFoundException error) {
            return null;
        }
    }

    /** 解析 APK 归档的 PackageInfo（含签名信息）。 */
    private static android.content.pm.PackageInfo archiveInfo(
            android.content.pm.PackageManager pm, String absPath) {
        int flags;
        if (android.os.Build.VERSION.SDK_INT >= 28) {
            flags = android.content.pm.PackageManager.GET_SIGNING_CERTIFICATES;
        } else {
            flags = android.content.pm.PackageManager.GET_SIGNATURES;
        }
        return pm.getPackageArchiveInfo(absPath, flags);
    }

    private static long versionCode(android.content.pm.PackageInfo info) {
        if (android.os.Build.VERSION.SDK_INT >= 28) {
            return info.getLongVersionCode();
        }
        return info.versionCode;
    }

    /** 当前签名证书的 SHA-256（小写 hex）；多签名时返回全部。 */
    private static java.util.List<String> signerSha256(android.content.pm.PackageInfo info)
            throws java.security.NoSuchAlgorithmException {
        android.content.pm.Signature[] certs;
        if (android.os.Build.VERSION.SDK_INT >= 28) {
            android.content.pm.SigningInfo signing = info.signingInfo;
            certs = signing == null ? null : signing.getApkContentsSigners();
        } else {
            certs = info.signatures;
        }
        java.util.List<String> out = new java.util.ArrayList<>();
        if (certs == null) {
            return out;
        }
        java.security.MessageDigest digest = java.security.MessageDigest.getInstance("SHA-256");
        for (android.content.pm.Signature cert : certs) {
            byte[] hash = digest.digest(cert.toByteArray());
            StringBuilder hex = new StringBuilder(hash.length * 2);
            for (byte b : hash) {
                hex.append(String.format("%02x", b & 0xff));
            }
            out.add(hex.toString());
        }
        return out;
    }

    /** 启动 Android 独立文档任务窗（DocTaskActivity）：独立 task / 最近任务可见，
     *  可与 RClaw 主任务像两个 app 一样切换。载荷文件已在 Rust 侧写入私有目录。
     *  Rust start_doc_task 的 JNI 入口；返回 "ok" 或 "error:..."。 */
    static String startDocTask(
            String display,
            String path,
            String payload,
            String theme,
            String docKey,
            String metaPath) {
        android.content.Context context = appContext;
        if (context == null) {
            return "error:app context 未初始化";
        }
        try {
            android.content.Intent intent =
                    new android.content.Intent(context, DocTaskActivity.class);
            // NEW_DOCUMENT：文档任务与主任务分列最近任务；不含 MULTIPLE_TASK，
            // 配合 manifest documentLaunchMode=intoExisting 按 Intent filterEquals
            //（含 data，不含 extras）复用任务：docKey 是每篇文档的稳定标识，
            // 同一篇再点回到原任务卡，不同文档各开一张卡、可同时保留。
            intent.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK
                    | android.content.Intent.FLAG_ACTIVITY_NEW_DOCUMENT);
            intent.setData(android.net.Uri.parse("rclawdoc://doc/" + docKey));
            intent.putExtra(DocTaskActivity.EXTRA_DISPLAY, display);
            intent.putExtra(DocTaskActivity.EXTRA_PATH, path);
            intent.putExtra(DocTaskActivity.EXTRA_PAYLOAD, payload);
            intent.putExtra(DocTaskActivity.EXTRA_THEME, theme);
            intent.putExtra(DocTaskActivity.EXTRA_DOC_KEY, docKey);
            intent.putExtra(DocTaskActivity.EXTRA_META, metaPath);
            context.startActivity(intent);
            return "ok";
        } catch (Throwable error) {
            return "error:" + error.getMessage();
        }
    }

    /** 会话内点开工作区媒体（视频/图片）：经 FileProvider 授只读 URI，
     *  拉起系统播放器/查看器（Rust open_media 的 JNI 入口）。
     *  relativePath 是相对 agent/ 的路径（如 media/skilltest_fish.mp4）。 */
    static boolean openMedia(String relativePath) {
        android.content.Context context = appContext;
        if (context == null) {
            return false;
        }
        // 工作区媒体恒在 agent/ 下（Rust resolve 已守卫）。
        return openOrShareIn(context, new java.io.File(context.getFilesDir(), "agent"),
                relativePath, false);
    }

    /** 项目工作目录文件的系统打开（v2.8.82）：Rust 已把文件复制到 filesDir 下的
     *  暂存目录（FileProvider 的 config_root "." 覆盖整个 files 目录），rel 相对
     *  files 目录（如 .media_share/<rand>/report.md）。 */
    static boolean openMediaUnderFiles(String relativePath) {
        android.content.Context context = appContext;
        if (context == null) {
            return false;
        }
        return openOrShareIn(context, context.getFilesDir(), relativePath, false);
    }

    /** 受控外部编辑快照（codex R8 #41）：把 filesDir 下 containment 校验通过的
     *  快照（如浏览器打开动作的 .doc_open 副本）以 ACTION_EDIT + 读写 URI 授权
     *  交给系统编辑器，ClipData 确保接收方能写回；无 ACTION_EDIT 处理器时回退
     *  只读 ACTION_VIEW（与 openOrShareIn 相同的 canonical containment 守卫）。 */
    static boolean openMediaEditableUnderFiles(String relativePath) {
        android.content.Context context = appContext;
        if (context == null || relativePath == null || relativePath.isEmpty()) {
            return false;
        }
        try {
            java.io.File root = context.getFilesDir();
            java.io.File file = new java.io.File(root, relativePath);
            if (!file.getCanonicalPath().startsWith(
                            root.getCanonicalPath() + java.io.File.separator)
                    || !file.isFile()) {
                return false;
            }
            android.net.Uri uri = androidx.core.content.FileProvider.getUriForFile(
                    context, context.getPackageName() + ".fileprovider", file);
            String mime = sharedMime(context, file, uri);
            String type = mime != null ? mime : "application/octet-stream";
            android.content.Intent edit =
                    new android.content.Intent(android.content.Intent.ACTION_EDIT);
            edit.setDataAndType(uri, type);
            edit.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
                    | android.content.Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    | android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            edit.setClipData(android.content.ClipData.newRawUri("", uri));
            try {
                context.startActivity(edit);
                return true;
            } catch (Exception noEditor) {
                // 无 ACTION_EDIT 处理器：回退只读查看。
            }
            android.content.Intent view =
                    new android.content.Intent(android.content.Intent.ACTION_VIEW);
            view.setDataAndType(uri, type);
            view.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
                    | android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            context.startActivity(view);
            return true;
        } catch (Exception error) {
            android.util.Log.e("NativeBridge", "openMediaEditableUnderFiles failed", error);
            return false;
        }
    }

    /** 在给定根内解析 rel → FileProvider 只读 URI → ACTION_VIEW / ACTION_SEND。
     *  openMedia / openMediaUnderFiles / shareFile / shareFileUnderFiles 四个入口
     *  共用；containment（canonical 落在 root 内）与 isFile 在此统一守卫。 */
    private static boolean openOrShareIn(
            android.content.Context context, java.io.File root, String relativePath,
            boolean share) {
        if (relativePath == null || relativePath.isEmpty()) {
            return false;
        }
        try {
            java.io.File file = new java.io.File(root, relativePath);
            if (!file.getCanonicalPath().startsWith(root.getCanonicalPath() + java.io.File.separator)
                    || !file.isFile()) {
                return false;
            }
            android.net.Uri uri = androidx.core.content.FileProvider.getUriForFile(
                    context, context.getPackageName() + ".fileprovider", file);
            String mime = sharedMime(context, file, uri);
            if (share) {
                android.content.Intent send =
                        new android.content.Intent(android.content.Intent.ACTION_SEND);
                send.setType(mime != null ? mime : "application/octet-stream");
                send.putExtra(android.content.Intent.EXTRA_STREAM, uri);
                // clipData 让接收方（chooser 转发后）同样拿到读授权。
                send.setClipData(android.content.ClipData.newRawUri("", uri));
                send.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION);
                android.content.Intent chooser =
                        android.content.Intent.createChooser(send, "转发到其它应用");
                chooser.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
                        | android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
                context.startActivity(chooser);
            } else {
                android.content.Intent intent =
                        new android.content.Intent(android.content.Intent.ACTION_VIEW);
                intent.setDataAndType(uri, mime != null ? mime : "application/octet-stream");
                intent.addFlags(android.content.Intent.FLAG_GRANT_READ_URI_PERMISSION
                        | android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
                context.startActivity(intent);
            }
            return true;
        } catch (Exception error) {
            // getCanonicalPath 抛受检 IOException；统一按失败处理
            android.util.Log.e("NativeBridge", "openOrShareIn failed", error);
            return false;
        }
    }

    /** 分享/打开共用 MIME：FileProvider 按 MimeTypeMap 反查，对 md/csv 等
     *  文本类扩展常回 null/octet-stream——系统查看器拒收、微信收成乱码文件。
     *  按扩展名显式补表，未命中的回落 ContentResolver 结果。
     *  包内可见：DocTaskActivity 的「系统打开」也复用同一口径。 */
    static String sharedMime(android.content.Context context,
            java.io.File file, android.net.Uri uri) {
        String name = file.getName().toLowerCase(java.util.Locale.ROOT);
        String ext = name.contains(".") ? name.substring(name.lastIndexOf('.') + 1) : "";
        switch (ext) {
            case "csv":
                return "text/csv";
            case "tsv":
                return "text/tab-separated-values";
            case "md": case "markdown": case "txt": case "log":
                return "text/plain";
            case "json":
                return "application/json";
            case "html": case "htm":
                return "text/html";
            case "pdf":
                return "application/pdf";
            case "zip":
                return "application/zip";
            case "xlsx":
                return "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
            case "xls":
                return "application/vnd.ms-excel";
            default:
                String resolved = context.getContentResolver().getType(uri);
                return resolved != null ? resolved : "application/octet-stream";
        }
    }

    /** CDP 浏览器会话：启动（或复用）长驻调试 WebView，返回 {"ok":true,"pid":N}
     *  （Rust cdp_browser 据此拼 DevTools socket 名；BrowserSession.start 的桥）。 */
    static String browserSessionStart() {
        // BrowserSession.start 只捕获 InterruptedException——其余 RuntimeException
        // /Error 会穿透成 JNI "Java exception was thrown"，堆栈被 exception_clear
        // 丢弃、真因无从查起。这里全量捕获，把类名+堆栈带回工具错误串。
        try {
            return BrowserSession.start(appContext);
        } catch (Throwable t) {
            java.io.StringWriter stack = new java.io.StringWriter();
            t.printStackTrace(new java.io.PrintWriter(stack));
            android.util.Log.e("NativeBridge", "browserSessionStart failed", t);
            try {
                return "{\"ok\":false,\"error\":" + org.json.JSONObject.quote(
                        t.getClass().getName() + ": " + t.getMessage() + "\n" + stack) + "}";
            } catch (Throwable ignored) {
                return "{\"ok\":false,\"error\":\"browserSessionStart Throwable（堆栈序列化失败）\"}";
            }
        }
    }

    /** CDP 浏览器会话：销毁长驻 WebView（browser_close 工具的桥）。面板一并
     *  摘除——只销毁 WebView 会留下挡住聊天的空面板。stop 与 dismiss 全段入
     *  OVERLAY_SERIAL：两步之间若有线程展开并挂载新会话，收尾的 dismiss 会把
     *  新面板藏掉、留下 attached=true 的孤儿 WebView。 */
    static boolean browserSessionStop() {
        synchronized (OVERLAY_SERIAL) {
            boolean stopped = BrowserSession.stop();
            BrowserOverlay.dismiss(appContext);
            return stopped;
        }
    }

    /** CDP 浏览器会话：离屏截图到 PNG（View.draw 软件位图；不走 CDP——离屏
     *  WebView 无合成器帧）。 */
    static boolean browserSessionScreenshot(String absPath) {
        return BrowserSession.screenshot(absPath);
    }

    // ------------------------------------------------------------------
    // CDP 浏览器面板（应用内原生视图：Google 风控页人工过码 + 手动上网）。
    // 返回值约定：String 为 {"ok":bool,...} JSON；attached 为 boolean。
    // ------------------------------------------------------------------

    /**
     * 浏览器面板形态切换与 WebView reparent 的串行锁：expand/collapse/dismiss/
     * 自动展开（通知路径、工具路径、用户按钮路径）全部经它整体互斥——「已显示
     * 面板但还没 attach」的窗口期被收起穿插，会让 WebView 挂进已移除的面板并
     * 误置 attached=true（截图错轨）。锁序固定为 OVERLAY_SERIAL →
     * BrowserSession.LOCK，各处一致，无死锁面。
     */
    static final Object OVERLAY_SERIAL = new Object();

    /** 展开前的会话懒启动（panel 点击时可能尚无会话）。持锁调用。 */
    private static String ensureSessionStarted() {
        if (BrowserSession.isStarted()) {
            return "{\"ok\":true}";
        }
        return BrowserSession.start(appContext);
    }

    /** 展开浏览器面板并把 WebView 挂进容器（会话懒启动）。MainActivity 通知
     *  路径与 UI 侧边栏入口共用。 */
    static String browserOverlayExpand() {
        synchronized (OVERLAY_SERIAL) {
            try {
                String started = ensureSessionStarted();
                if (!started.contains("\"ok\":true")) {
                    return started;
                }
                if (!BrowserOverlay.ensureExpanded(appContext)) {
                    return "{\"ok\":false,\"error\":\"应用窗口未就绪，稍后重试\"}";
                }
                return BrowserSession.attach(BrowserOverlay.webviewHost());
            } catch (Throwable t) {
                return bridgeError("browserOverlayExpand", t);
            }
        }
    }

    /** 异步展开（MainActivity 通知路径：无需回执，结果进日志）。 */
    static void browserOverlayExpandAsync() {
        java.util.concurrent.Executors.newSingleThreadExecutor().execute(() -> {
            String reply = browserOverlayExpand();
            android.util.Log.i("NativeBridge", "browser overlay expand: " + reply);
        });
    }

    /** 会话内点开外链：展开浏览器面板、挂载 WebView 并导航到指定 URL
     *  （聊天面板链接默认应用内打开的 JNI 入口）。仅接受 http(s)。协议头
     *  大小写不敏感（markdown 允许 HTTPS:// 写法，前端/Rust 校验都不挑大
     *  小写，这里只把协议段小写化——路径段大小写有语义，不动）。 */
    static String browserOverlayOpenUrl(String url) {
        if (url == null) {
            return "{\"ok\":false,\"error\":\"仅支持 http(s) 链接\"}";
        }
        String lower = url.toLowerCase(java.util.Locale.ROOT);
        if (!(lower.startsWith("http://") || lower.startsWith("https://"))) {
            return "{\"ok\":false,\"error\":\"仅支持 http(s) 链接\"}";
        }
        int schemeEnd = lower.indexOf("://") + 3;
        String normalized = lower.substring(0, schemeEnd) + url.substring(schemeEnd);
        synchronized (OVERLAY_SERIAL) {
            try {
                String started = ensureSessionStarted();
                if (!started.contains("\"ok\":true")) {
                    return started;
                }
                if (!BrowserOverlay.ensureExpanded(appContext)) {
                    return "{\"ok\":false,\"error\":\"应用窗口未就绪，稍后重试\"}";
                }
                String attached = BrowserSession.attach(BrowserOverlay.webviewHost());
                BrowserSession.loadFromAddressBar(normalized);
                return attached;
            } catch (Throwable t) {
                return bridgeError("browserOverlayOpenUrl", t);
            }
        }
    }

    /** 收起面板：WebView 摘回离屏（agent 不受影响），聊天 UI 重新可见。 */
    static String browserOverlayCollapse() {
        synchronized (OVERLAY_SERIAL) {
            try {
                String detach = BrowserSession.detach();
                BrowserOverlay.collapse(appContext);
                return detach;
            } catch (Throwable t) {
                return bridgeError("browserOverlayCollapse", t);
            }
        }
    }

    /** 关闭面板（WebView 回离屏，不销毁会话）。 */
    static String browserOverlayDismiss() {
        synchronized (OVERLAY_SERIAL) {
            try {
                BrowserOverlay.dismiss(appContext);
                return BrowserSession.detach();
            } catch (Throwable t) {
                return bridgeError("browserOverlayDismiss", t);
            }
        }
    }

    /** WebView 当前是否挂在可见面板里（Rust 截图分流：attached 走 CDP 截图）。 */
    static boolean browserOverlayAttached() {
        return BrowserSession.isAttached() && BrowserOverlay.isExpanded();
    }

    /** Google 风控页命中：高优通知（点开进应用并展开面板）+ 前台时直接展开。 */
    static void notifyCaptchaDetected(String url) {
        try {
            BrowserOverlay.notifyCaptcha(appContext, url);
        } catch (Throwable t) {
            android.util.Log.e("NativeBridge", "notifyCaptchaDetected failed", t);
        }
        // 前台场景直接全屏展开，用户无需再点通知（应用在后台时面板也会挂好，
        // 点通知回来即见）。
        java.util.concurrent.Executors.newSingleThreadExecutor().execute(() -> {
            synchronized (OVERLAY_SERIAL) {
                try {
                    String started = ensureSessionStarted();
                    if (!started.contains("\"ok\":true")) {
                        return;
                    }
                    if (BrowserOverlay.ensureExpandedFullscreen(appContext)) {
                        BrowserSession.attach(BrowserOverlay.webviewHost());
                    }
                } catch (Throwable error) {
                    android.util.Log.e("NativeBridge", "auto expand failed", error);
                }
            }
        });
    }

    /** 悬浮窗/通知动作的统一 Throwable 序列化（类名 + 堆栈进 JSON 错误串）。 */
    private static String bridgeError(String entry, Throwable t) {
        java.io.StringWriter stack = new java.io.StringWriter();
        t.printStackTrace(new java.io.PrintWriter(stack));
        android.util.Log.e("NativeBridge", entry + " failed", t);
        try {
            return "{\"ok\":false,\"error\":" + org.json.JSONObject.quote(
                    t.getClass().getName() + ": " + t.getMessage() + "\n" + stack) + "}";
        } catch (Throwable ignored) {
            return "{\"ok\":false,\"error\":\"" + entry + " Throwable（堆栈序列化失败）\"}";
        }
    }

    /** 转发工作区媒体到其它应用（微信/QQ 等）：ACTION_SEND + FileProvider 只读
     *  URI，拉起系统分享面板（Rust share_media 的 JNI 入口）。 */
    static boolean shareFile(String relativePath) {
        android.content.Context context = appContext;
        if (context == null) {
            return false;
        }
        // 工作区媒体恒在 agent/ 下（Rust resolve 已守卫）。
        return openOrShareIn(context, new java.io.File(context.getFilesDir(), "agent"),
                relativePath, true);
    }

    /** 项目工作目录文件的系统转发（v2.8.82）：暂存副本在 files 目录下（同
     *  openMediaUnderFiles）。 */
    static boolean shareFileUnderFiles(String relativePath) {
        android.content.Context context = appContext;
        if (context == null) {
            return false;
        }
        return openOrShareIn(context, context.getFilesDir(), relativePath, true);
    }

    /** 把纯文本分享到其它应用（微信/QQ 收为聊天文字；Rust share_text 的 JNI 入口）。 */
    static boolean shareText(String title, String text) {
        android.content.Context context = appContext;
        if (context == null || text == null || text.isEmpty()) {
            return false;
        }
        try {
            android.content.Intent send = new android.content.Intent(android.content.Intent.ACTION_SEND);
            send.setType("text/plain");
            if (title != null && !title.isEmpty()) {
                send.putExtra(android.content.Intent.EXTRA_SUBJECT, title);
            }
            send.putExtra(android.content.Intent.EXTRA_TEXT, text);
            android.content.Intent chooser =
                    android.content.Intent.createChooser(send, "分享到其它应用");
            chooser.addFlags(android.content.Intent.FLAG_ACTIVITY_NEW_TASK);
            context.startActivity(chooser);
            return true;
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "shareText failed", error);
            return false;
        }
    }

    // ------------------------------------------------------------------
    // 系统剪贴板（工作区面板的粘贴 / 复制到剪贴板）。
    // ------------------------------------------------------------------

    /** 剪贴板文件名清洗：与 publish_media.py 的 safe_name 同规则。 */
    private static String safeClipName(String name) {
        String cleaned = name.replaceAll("[^A-Za-z0-9._\\u4e00-\\u9fff-]+", "_");
        return cleaned.isEmpty() ? "clipboard-file" : cleaned;
    }

    /** 目录内唯一名：存在则「名(1).扩展」递增。 */
    private static java.io.File uniqueClipFile(java.io.File dir, String name) {
        java.io.File candidate = new java.io.File(dir, name);
        if (!candidate.exists()) return candidate;
        String stem = name, ext = "";
        int dot = name.lastIndexOf('.');
        if (dot > 0) {
            stem = name.substring(0, dot);
            ext = name.substring(dot);
        }
        for (int i = 1; i < 1000; i++) {
            candidate = new java.io.File(dir, stem + "(" + i + ")" + ext);
            if (!candidate.exists()) return candidate;
        }
        return null;
    }

    /** 读系统剪贴板落盘到 destDir：文本 →「剪贴板-时间戳.txt」；
     *  content:// URI（文件管理器的复制）→ 查 DISPLAY_NAME 流式拷贝（≤200MB）。
     *  返回 "ok:<文件名>" / "empty" / "error:<原因>"。 */
    static String readClipboardToFile(String destDir) {
        android.content.Context context = appContext;
        if (context == null || destDir == null || destDir.isEmpty()) {
            return "error:应用未就绪";
        }
        try {
            android.content.ClipboardManager cm = (android.content.ClipboardManager)
                    context.getSystemService(android.content.Context.CLIPBOARD_SERVICE);
            if (cm == null || !cm.hasPrimaryClip() || cm.getPrimaryClip() == null
                    || cm.getPrimaryClip().getItemCount() == 0) {
                return "empty";
            }
            android.content.ClipData.Item item = cm.getPrimaryClip().getItemAt(0);
            java.io.File dir = new java.io.File(destDir);
            if (!dir.isDirectory()) return "error:目标目录不存在";

            // 1) 纯文本 → 直接写 .txt。
            CharSequence textSeq = item.getText();
            if (textSeq != null) {
                String text = textSeq.toString();
                if (text.isEmpty()) return "empty";
                String stamp = new java.text.SimpleDateFormat("yyyyMMdd-HHmmss", java.util.Locale.US)
                        .format(new java.util.Date());
                java.io.File out = uniqueClipFile(dir, "剪贴板-" + stamp + ".txt");
                if (out == null) return "error:同名文件过多";
                try (java.io.FileOutputStream fos = new java.io.FileOutputStream(out)) {
                    fos.write(text.getBytes(java.nio.charset.StandardCharsets.UTF_8));
                }
                return "ok:" + out.getName();
            }

            // 2) content:// URI → 查显示名后流式拷贝。
            android.net.Uri uri = item.getUri();
            if (uri == null) return "empty";
            android.content.ContentResolver cr = context.getContentResolver();
            String name = null;
            try (android.database.Cursor cursor = cr.query(uri, null, null, null, null)) {
                if (cursor != null && cursor.moveToFirst()) {
                    int idx = cursor.getColumnIndex(android.provider.OpenableColumns.DISPLAY_NAME);
                    if (idx >= 0) name = cursor.getString(idx);
                }
            } catch (RuntimeException ignored) {
                // 部分来源不支持 query，退到 lastPathSegment。
            }
            if (name == null || name.trim().isEmpty()) {
                String last = uri.getLastPathSegment();
                if (last != null) {
                    int slash = last.lastIndexOf('/');
                    name = slash >= 0 ? last.substring(slash + 1) : last;
                }
            }
            java.io.File out = uniqueClipFile(dir, safeClipName(name == null ? "" : name));
            if (out == null) return "error:同名文件过多";
            try (java.io.InputStream in = cr.openInputStream(uri);
                 java.io.FileOutputStream fos = new java.io.FileOutputStream(out)) {
                byte[] buf = new byte[65536];
                long total = 0;
                int n;
                while ((n = in.read(buf)) > 0) {
                    total += n;
                    if (total > 200L * 1024 * 1024) {
                        fos.close();
                        if (!out.delete()) android.util.Log.w("NativeBridge", "clip temp not deleted");
                        return "error:文件超过 200MB 上限";
                    }
                    fos.write(buf, 0, n);
                }
            } catch (java.io.FileNotFoundException missing) {
                if (!out.delete()) android.util.Log.w("NativeBridge", "clip temp not deleted");
                return "error:来源文件不可读（已失效或无权限）";
            }
            return "ok:" + out.getName();
        } catch (Exception error) {
            android.util.Log.e("NativeBridge", "readClipboard failed", error);
            return "error:" + error.getMessage();
        }
    }

    /** 把文件以 FileProvider URI 写入系统剪贴板（文件管理器长按粘贴可取出；
     *  微信/QQ 不接收系统文件剪贴板，用「转发到其它应用」）。 */
    static boolean copyFileToClipboard(String absPath) {
        android.content.Context context = appContext;
        if (context == null || absPath == null || absPath.isEmpty()) {
            return false;
        }
        try {
            java.io.File file = new java.io.File(absPath);
            if (!file.isFile()) return false;
            android.net.Uri uri = androidx.core.content.FileProvider.getUriForFile(
                    context, context.getPackageName() + ".fileprovider", file);
            android.content.ClipData clip = android.content.ClipData.newUri(
                    context.getContentResolver(), "RClaw 文件", uri);
            android.content.ClipboardManager cm = (android.content.ClipboardManager)
                    context.getSystemService(android.content.Context.CLIPBOARD_SERVICE);
            if (cm == null) return false;
            cm.setPrimaryClip(clip);
            return true;
        } catch (Exception error) {
            android.util.Log.e("NativeBridge", "copyFileToClipboard failed", error);
            return false;
        }
    }

    // ------------------------------------------------------------------
    // 采集（拍照/录视频/录音）与 whisper：Rust 命令的 JNI 入口。
    // 返回值约定：boolean=成败；String 约定 "ok"/"permission_requested"/数据/错误。
    // ------------------------------------------------------------------

    /** 拍照/录视频/扫配对码（kind: photo|video|scan）：起系统相机，结果走 onActivityResult。
     *  requestId 只用于扫码：标记、照片与结果都按它认领；拍照/录视频传空串。
     *  返回 "ok" / "permission_requested" / "error:<原因>"。 */
    static String capture(String kind, String requestId) {
        if ("photo".equals(kind)) return CaptureBridge.capturePhoto();
        if ("video".equals(kind)) return CaptureBridge.captureVideo();
        if ("scan".equals(kind)) {
            return CaptureBridge.captureScan(requestId == null ? "" : requestId);
        }
        return "error:未知采集类型";
    }

    static String recordStart() {
        return CaptureBridge.recordStart();
    }

    static String recordStop() {
        return CaptureBridge.recordStop();
    }

    static boolean recordActive() {
        return CaptureBridge.recordActive();
    }

    static boolean recordCancel() {
        CaptureBridge.recordCancel();
        return true;
    }

    /** 保存到系统相册（MediaStore；kind: photo|video|audio）。 */
    static String saveToGallery(String absPath, String kind) {
        return CaptureBridge.saveToGallery(absPath, kind);
    }

    /** 文档保存到系统下载目录（MediaStore.Downloads；Rust save_media 的 file 分支）。 */
    static String saveToDownloads(String absPath) {
        return CaptureBridge.saveToDownloads(absPath);
    }

    /** 旧版 Android（API<29）下载发布：renameat2(RENAME_NOREPLACE)/hardlink 无覆盖地
     *  把已写满的临时文件发布到 Downloads/RClaw 的唯一文件名。返回 "ok:<path>" 或
     *  "error:<原因>"（实现在 android_host.rs）。 */
    static native String publishDownloadNoReplace(String tmpPath, String destDir, String baseName);

    /** 解码音频为 16kHz 单声道 WAV（whisper 输入）。返回 "ok" 或 "error:<原因>"。 */
    static String decodeToWav(String audioAbs, String wavAbs) {
        return CaptureBridge.decodeToWav(audioAbs, wavAbs);
    }

    /** 加载 whisper 推理库（librclaw_whisper.so；模型/推理入口在其中）。 */
    static boolean loadWhisperLib() {
        try {
            System.loadLibrary("rclaw_whisper");
            return true;
        } catch (UnsatisfiedLinkError error) {
            android.util.Log.e("NativeBridge", "loadWhisperLib failed", error);
            return false;
        }
    }

    /** whisper 转写（librclaw_whisper.so 内实现；调用方须在工作线程）。 */
    static native String whisperTranscribe(String modelPath, String wavPath, String language);

    /** 后台线程下载 whisper 模型（多镜像依次尝试，进度写状态文件）。 */
    static boolean downloadWhisperModel(String[] urls, String destName) {
        return CaptureBridge.downloadModel(urls, destName);
    }

    // ------------------------------------------------------------------
    // 运行状态桥（Rust android_status 推送）：前台通知的任务/空闲文案、
    // turn 完成提醒、GUI 前后台门闸。
    // ------------------------------------------------------------------

    private static final String DONE_CHANNEL_ID = "rclaw_done";
    private static final int DONE_NOTIFICATION_ID = 1002;
    /** ask_user 待应答通知渠道（与「任务完成」分离；每问一个通知，散列 ID）。 */
    private static final String ASK_USER_CHANNEL_ID = "rclaw_ask_user";
    private static final int ASK_USER_NOTIFICATION_ID_BASE = 2000;

    /** MainActivity onResume/onPause 上报：GUI 在前台时 turn 完成不再发
     *  提醒通知（用户正看着聊天流，提醒只会打扰）。 */
    private static volatile boolean appInForeground;

    static void setForeground(boolean foreground) {
        appInForeground = foreground;
        // 多端同步：界面退到后台时放宽轮询（且只在非计费网络下进行），回到前台立即同步。
        // 只是往引擎线程投一条消息，不阻塞界面线程；引擎没装配或同步没开时什么都不做。
        try {
            nativeSetForeground(foreground);
        } catch (UnsatisfiedLinkError | RuntimeException error) {
            android.util.Log.w("NativeBridge", "nativeSetForeground failed", error);
        }
    }

    static native void nativeSetForeground(boolean foreground);

    /** 应用 GUI 是否在前台（Rust 侧完成通知的门闸）。 */
    static boolean isAppForeground() {
        return appInForeground;
    }

    /** 当前网络是否按流量计费（Rust 侧多端同步用：界面在后台时只在非计费网络下轮询、
     *  计费网络下的首次同步要用户确认；附件的上传下载不看它）。没有 context、没有网络、
     *  查询失败都按不计费算——没有网络时谈不上计费，同步本来也进行不了。 */
    static boolean isNetworkMetered() {
        android.content.Context context = appContext;
        if (context == null) {
            return false;
        }
        try {
            android.net.ConnectivityManager manager =
                    context.getSystemService(android.net.ConnectivityManager.class);
            if (manager == null) {
                return false;
            }
            android.net.Network network = manager.getActiveNetwork();
            if (network == null) {
                return false;
            }
            android.net.NetworkCapabilities capabilities = manager.getNetworkCapabilities(network);
            return capabilities != null
                    && !capabilities.hasCapability(
                            android.net.NetworkCapabilities.NET_CAPABILITY_NOT_METERED);
        } catch (RuntimeException error) {
            android.util.Log.w("NativeBridge", "isNetworkMetered failed", error);
            return false;
        }
    }

    /** 前台服务通知状态更新：busy=true（任务运行中，绿色 accent + 进度
     *  动画）/ false（空闲：上下文占用 + 内存，文案由 Rust 计算后推送）。 */
    static void updateRuntimeStatus(String text, boolean busy) {
        RClawService.applyRuntimeStatus(text, busy);
    }

    // ------------------------------------------------------------------
    // 保活引导（GUI「关于与设置 → 后台保活」卡片的 JNI 入口，见 KeepAliveGuide）。
    // ------------------------------------------------------------------

    /** 电池白名单 / 厂商 / 厂商自启动页可达性快照（JSON；无 context 返回 null）。 */
    static String keepAliveStatus() {
        android.content.Context context = appContext;
        if (context == null) {
            return null;
        }
        try {
            return KeepAliveGuide.statusJson(context);
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "keepAliveStatus failed", error);
            return null;
        }
    }

    /** 拉起系统「忽略电池优化」确认弹窗。 */
    static boolean keepAliveRequestBatteryWhitelist() {
        android.content.Context context = appContext;
        return context != null && KeepAliveGuide.requestBatteryWhitelist(context);
    }

    /** 跳转厂商自启动/后台管理页（不可达时回退应用详情页）。 */
    static boolean keepAliveOpenOemSettings() {
        android.content.Context context = appContext;
        return context != null && KeepAliveGuide.openOemSettings(context);
    }

    /** turn 收尾提醒（独立「任务完成」通道，有声/横幅；autoCancel 点开进应用）。
     *  调用方（Rust）已按前台门闸过滤。 */
    static void notifyTurnDone(String text) {
        android.content.Context context = appContext;
        if (context == null || text == null || text.isEmpty()) {
            return;
        }
        try {
            android.app.NotificationManager manager =
                    context.getSystemService(android.app.NotificationManager.class);
            if (manager == null) {
                return;
            }
            manager.createNotificationChannel(new android.app.NotificationChannel(
                    DONE_CHANNEL_ID,
                    context.getString(R.string.done_channel),
                    android.app.NotificationManager.IMPORTANCE_DEFAULT));
            android.content.Intent open = new android.content.Intent(context, MainActivity.class);
            android.app.PendingIntent openIntent = android.app.PendingIntent.getActivity(
                    context,
                    2,
                    open,
                    android.app.PendingIntent.FLAG_UPDATE_CURRENT
                            | android.app.PendingIntent.FLAG_IMMUTABLE);
            android.app.Notification notification =
                    AppNotifications.builder(context, DONE_CHANNEL_ID)
                            .setContentTitle(context.getString(R.string.turn_done_title))
                            .setContentText(text)
                            .setStyle(new android.app.Notification.BigTextStyle().bigText(text))
                            .setContentIntent(openIntent)
                            .setAutoCancel(true)
                            .build();
            manager.notify(DONE_NOTIFICATION_ID, notification);
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "notifyTurnDone failed", error);
        }
    }

    /** ask_user 待应答通知（独立「提问确认」通道，有声/横幅；autoCancel 点开进应用）。
     *  调用方（Rust）已按前台门闸过滤；正文为通用文案（不回显题面，锁屏不泄露）。
     *  P2-04：以 questionId 作通知 tag（配对 notify/cancel；固定数字 ID），
     *  不再用散列 ID——64 槽散列会让并存的两问互相覆盖/误撤。 */
    static void notifyAskUser(String questionId, String title, String body) {
        android.content.Context context = appContext;
        if (context == null || questionId == null || questionId.isEmpty()) {
            return;
        }
        try {
            android.app.NotificationManager manager =
                    context.getSystemService(android.app.NotificationManager.class);
            if (manager == null) {
                return;
            }
            manager.createNotificationChannel(new android.app.NotificationChannel(
                    ASK_USER_CHANNEL_ID,
                    context.getString(R.string.ask_user_channel),
                    android.app.NotificationManager.IMPORTANCE_HIGH));
            android.content.Intent open = new android.content.Intent(context, MainActivity.class);
            // tag + 固定 ID：PendingIntent request code 用散列槽（仅点击分发），
            // 通知本体按 (tag, id) 精确配对，两问并存互不覆盖。
            android.app.PendingIntent openIntent = android.app.PendingIntent.getActivity(
                    context,
                    askUserRequestId(questionId),
                    open,
                    android.app.PendingIntent.FLAG_UPDATE_CURRENT
                            | android.app.PendingIntent.FLAG_IMMUTABLE);
            android.app.Notification notification =
                    AppNotifications.builder(context, ASK_USER_CHANNEL_ID)
                            .setContentTitle(title)
                            .setContentText(body)
                            .setContentIntent(openIntent)
                            .setAutoCancel(true)
                            .setOnlyAlertOnce(true)
                            .build();
            manager.notify(questionId, ASK_USER_NOTIFICATION_ID_BASE, notification);
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "notifyAskUser failed", error);
        }
    }

    /** 撤销一条 ask_user 通知（应答/超时/取消时由 Rust 调用；tag 与 notify 配对）。 */
    static void cancelAskUser(String questionId) {
        android.content.Context context = appContext;
        if (context == null || questionId == null || questionId.isEmpty()) {
            return;
        }
        try {
            android.app.NotificationManager manager =
                    context.getSystemService(android.app.NotificationManager.class);
            if (manager != null) {
                manager.cancel(questionId, ASK_USER_NOTIFICATION_ID_BASE);
            }
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "cancelAskUser failed", error);
        }
    }

    /** 清理全部 ask_user 通知（runtime 启动时清进程死亡残留）。 */
    static void cancelAllAskUser() {
        android.content.Context context = appContext;
        if (context == null) {
            return;
        }
        try {
            android.app.NotificationManager manager =
                    context.getSystemService(android.app.NotificationManager.class);
            if (manager != null) {
                // 只撤「提问确认」渠道且带 tag 的通知（codex r2 P3-06：按任意非空
                // tag 清理会在未来其它通知采用 tag 时误撤它们）。
                // R3-P0-02：getActiveNotifications() 返回
                // android.service.notification.StatusBarNotification[]，
                // NotificationManager.ActiveNotification 这个类型不存在（javac 编译失败）。
                for (android.service.notification.StatusBarNotification active
                        : manager.getActiveNotifications()) {
                    String tag = active.getTag();
                    String channelId;
                    try {
                        channelId = active.getNotification().getChannelId();
                    } catch (RuntimeException channelError) {
                        channelId = null;
                    }
                    if (tag != null && !tag.isEmpty() && ASK_USER_CHANNEL_ID.equals(channelId)) {
                        manager.cancel(tag, active.getId());
                    }
                }
            }
        } catch (RuntimeException error) {
            android.util.Log.e("NativeBridge", "cancelAllAskUser failed", error);
        }
    }

    /** ask_user 点击请求码：与通知身份隔离的稳定散列（仅 request code 用，
     *  碰撞只影响点击分发，通知本体按 tag 精确配对）。 */
    private static int askUserRequestId(String questionId) {
        return ASK_USER_NOTIFICATION_ID_BASE
                + (Math.abs(questionId.hashCode()) % 64);
    }

    /** MainActivity 生命周期最早期调用：同步记录宿主上下文（Rust 侧 home 解析与
     *  GUI 装配依赖它）。`configJson` 是本次启动的全量配置（与服务 nativeStart 同一份），
     *  GUI 抢到首次装配时也能看到 PackageManager 安装事实（R20 P1-03）。 */
    static native String nativeInit(String filesDir, String configJson);

    /** C2 宿主代次（设计 §4.2/§8.21）：Activity.onCreate 在拉起服务/super.onCreate 前登记，
     *  返回代次 token；onDestroy 只撤销自己。 */
    static native long beginHostActivity(boolean isChangingConfigurations);

    /** 撤销指定代次（新代已登记时旧代晚到的 onDestroy 被 Rust 侧忽略）。
     *  finishing=true 表示普通 finish()：旧 Rust 主窗会销毁，需要同进程重开。 */
    static native void endHostActivity(long generation, boolean finishing);

    /** 新 Activity 完成 Tao/wry 登记（super.onCreate 返回后主线程 post 调用）：
     *  普通 finish() 后的同进程重开在这里提交唯一建窗函数。 */
    static native void hostActivityReady(long generation);

    /** 旧 Activity 的 super.onDestroy() 已返回（wry 清理消息已入 MainPipe）：
     *  重建屏障据此确认旧实例清理已排队（R24 P0）。 */
    static native void hostActivityDestroyed(long generation);

    /** 登记本代主 WebView 的 JNI 身份：页面加载完成回调必须与它同一实例才置就绪。 */
    static native void hostWebViewCreated(long generation, android.webkit.WebView webView);

    /** APK 实际 debuggable 标志（设计 §5.2）：未登记默认按关闭（不可用）处理。 */
    static native void registerApkDebuggable(boolean debuggable);

    /** 持有 application context（见 appContext）。MainActivity.onCreate 最早期与
     *  RClawService.startNativeRuntime（无头路径，GUI 从未打开）都调用；两者取到的是
     *  同一个 Application 对象，先后顺序无关、重复调用幂等。 */
    static void setContext(android.content.Context context) {
        appContext = context.getApplicationContext();
    }

    static void init(java.io.File filesDir) {
        try {
            // 全量启动 JSON（R20 P1-03）：GUI 先于服务装配时不再退回落盘见证。
            String configJson = null;
            try {
                android.content.Context context = appContext;
                if (context != null) {
                    configJson = AppConfig.toJson(context);
                }
            } catch (RuntimeException error) {
                android.util.Log.e("NativeBridge", "nativeInit full config failed", error);
                // 现代宿主取证/配置组装失败：带版本的最小 JSON，Rust 按 Invalid
                // 处理，不回退落盘见证（R23 P2-04）。
                try {
                    if (appContext != null) {
                        configJson = AppConfig.minimalJson(appContext, filesDir);
                    }
                } catch (RuntimeException ignored) {
                }
            }
            String error = nativeInit(filesDir.getAbsolutePath(), configJson);
            if (!error.isEmpty()) {
                android.util.Log.e("NativeBridge", "nativeInit failed: " + error);
            }
        } catch (UnsatisfiedLinkError error) {
            android.util.Log.e("NativeBridge", "nativeInit threw", error);
        }
    }

    /** MainActivity 在 init 后推送当前 APK 版本（PackageManager.lastUpdateTime，
     *  与内置 skill marker 同源）：Rust 版本握手用——marker 匹配才认为解包完成，
     *  避免覆盖安装后 Rust 与 Java 原地重解包并发遍历同一棵树（裸 ENOENT 事故）。
     *  必须在可能触发 GUI 装配（tauri setup / startForegroundService）之前调用。 */
    static void setBundledSkillsVersion(String version) {
        try {
            nativeSetBundledSkillsVersion(version == null ? "" : version);
        } catch (UnsatisfiedLinkError | RuntimeException error) {
            android.util.Log.e("NativeBridge", "setBundledSkillsVersion failed", error);
        }
    }

    static native void nativeSetBundledSkillsVersion(String version);

    static native String nativeStart(String configJson, PythonRuntime pythonRuntime);

    static native String nativeStop();

    static native boolean nativeIsHealthy();

    static native String nativeResolveAgentRoot(String configJson);

}
