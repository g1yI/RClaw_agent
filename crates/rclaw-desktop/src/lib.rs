//! RClaw 桌面版壳（Tauri 2）——Windows 桌面与 Android APK（apk-host）共用。
//!
//! 启动流程：解析用户数据目录 → manage state → setup：
//! - `rclaw.toml` 已存在 → 后台装配并启动 agent loop；
//! - 不存在 → 前端经 `get_status` 检测到向导模式，提交后由 `wizard_save` 启动。
//!
//! 桌面窗口语义：点关闭 = 隐藏到托盘（无人值守常驻），托盘菜单「退出」才真正结束；
//! Android APK：无托盘（`not(android)` 门），关闭即退后台由前台服务接管。
//!
//! Termux（android target 且未开 apk-host feature）：模块全部不编译，
//! main.rs 保留提示入口（D7 零回归）。

// 桌面与 APK 宿主共用模块面；Termux（android 且无 feature）整体不编译。
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod agent;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod android_status;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod ask_notify;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod busy_settle;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod c2_entry;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod c2_guard;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod commands;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod exec_events;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod export;
#[cfg(all(not(target_os = "android"), windows))]
mod gbrain_host;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod groups;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod home;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod insights;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod keep_alive;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod media_stream;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
pub mod multi_chat;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod permissions;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod slash_skills;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod state;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod sync_host;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod tool_events;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
pub mod web_commands;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
pub mod web_login;
/// 桌面（Windows）原生 WebView2 登录窗口：与 Android WebLoginActivity 同构。
#[cfg(not(target_os = "android"))]
mod web_login_window;
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
mod wizard;

// APK 宿主面：Java_ai_rclaw_app_NativeBridge_* JNI 导出（单 .so）。
#[cfg(all(target_os = "android", feature = "apk-host"))]
mod android_host;

// 托盘仅桌面（手机无托盘；tauri android 表不带 tray-icon feature）。
#[cfg(not(target_os = "android"))]
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager,
};

#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
use crate::state::AppState;

/// Android 启动取证日志路径（filesDir 相对由调用方传入 cwd 不可靠，直接用
/// 宿主上下文的 files_dir）。
/// 启动取证日志：Android 写 filesDir/boot_debug.log；其他平台 no-op。
#[cfg(all(target_os = "android", feature = "apk-host"))]
pub fn android_boot_log(step: &str) {
    rclaw_android::log_boot(step);
}

#[cfg(not(all(target_os = "android", feature = "apk-host")))]
pub fn android_boot_log(_step: &str) {}

/// 桌面 / APK 共用入口：Tauri Builder 装配（command 面 + agent 启动 + 窗口语义）。
/// Android 上由 tauri 的 mobile entry point（gen/android MainActivity）触发。
#[cfg_attr(
    all(target_os = "android", feature = "apk-host"),
    tauri::mobile_entry_point
)]
#[cfg(any(not(target_os = "android"), feature = "apk-host"))]
pub fn run() {
    // 真机取证：vivo 裁剪 logcat，panic/abort 无从可读；把启动阶段写进应用私有
    // 文件（run-as 可读）。panics 跨 JNI = abort（tauri 宏 stop_unwind），必须先落盘。
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        std::panic::set_hook(Box::new(|info| {
            let msg = format!(
                "PANIC at {}: {}\n",
                std::thread::current().name().unwrap_or("?"),
                info
            );
            let path = rclaw_android::host_context()
                .map(|c| c.files_dir.join("boot_debug.log"))
                .unwrap_or_default();
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                use std::io::Write;
                let _ = f.write_all(msg.as_bytes());
            }
            eprintln!("RClaw PANIC: {info}");
        }));
    }
    let home = home::resolve_home();
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    #[cfg(all(target_os = "android", feature = "apk-host"))]
    {
        // 旧数据迁移是 Windows 语义；APK 无需（也避免动 filesDir 之外的路径）。
    }
    #[cfg(not(all(target_os = "android", feature = "apk-host")))]
    home::migrate_legacy_appdata(&home);
    std::fs::create_dir_all(&home).expect("创建用户数据目录失败");

    // 元宝聊天头组合实验模式（r40 调试）：`<home>/yb_hdr_mode.txt` 写入
    // capfmt|full|nousk|nobus|none 后重启应用生效；缺省 capfmt（对照抓包
    // 的格式修正）。实验收口后移除该钩子。
    if let Ok(mode) = std::fs::read_to_string(home.join("yb_hdr_mode.txt")) {
        rclaw_llm::web::vendors::yuanbao::set_hdr_mode(&mode);
    }

    // C2 信任不变式：唯一主窗口由宿主创建、入口只能是内嵌资产。配置在
    // `build`/`run` 之前校验；任何异常同步退出，不进入可服务状态。
    let context = tauri::generate_context!();
    if let Err(error) = c2_entry::validate_context(&context) {
        eprintln!("{error}");
        std::process::exit(2);
    }

    let app = tauri::Builder::default()
        // 敏感 IPC 的受信主文档：每次页面加载完成时记录本地页 URL；
        // 命令侧要求当前 URL 等于这份记录（导航中/被替换成外站即拒绝，B12）。
        .on_page_load(|webview, payload| {
            // 只用事件自带 URL：`webview.url()` 在 Android 会经 MainPipe 向同一 looper
            // 发 GetUrl 并等待回包，在主线程回调里同步调用有超时/崩溃风险（R14-03）。
            // 只认主窗口的 WebView。
            // 允许「当前标签」与「正在提交的首航候选标签」（R32 P1）。
            if !c2_entry::is_main_or_pending_label(webview.label()) {
                return;
            }
            match payload.event() {
                // 新文档开始加载：立刻撤销上一代受信身份，导航期间的敏感 IPC 一律拒绝。
                tauri::webview::PageLoadEvent::Started => {
                    // Android：Started 在送达时同步切换加载身份（epoch）并撤销旧
                    // 挑战，原生同 URL reload 也一样（R30 P1）。跨加载的旧握手在
                    // 最终提交复核 epoch 时被拒。
                    #[cfg(target_os = "android")]
                    {
                        // 标签校验、撤销与被撤销记录的清除同锁（R33/R36 P1）。
                        if c2_entry::host_navigation_started_for_label(webview.label()) {
                            c2_entry::notify_entry_state_changed();
                        }
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        web_commands::clear_trusted_document();
                        c2_entry::notify_entry_state_changed();
                    }
                }
                tauri::webview::PageLoadEvent::Finished => {
                    #[cfg(target_os = "android")]
                    {
                        // Finished 送达即登记进度（异步核验前，避免被补载误判）。
                        c2_entry::host_page_finished_seen(webview.label());
                        let webview = webview.clone();
                        let url = payload.url().to_string();
                        let epoch = c2_entry::host_doc_epoch();
                        tauri::async_runtime::spawn(async move {
                            if c2_entry::android_page_event_is_current(&webview, epoch).await {
                                web_commands::mark_trusted_document(
                                    &webview,
                                    Some(&url),
                                    Some(epoch),
                                    false,
                                );
                                // 文档凭证就绪本身也是可用性变化（脚本握手可能更早完成）。
                                c2_entry::notify_entry_state_changed();
                            }
                        });
                    }
                    #[cfg(not(target_os = "android"))]
                    {
                        web_commands::mark_trusted_document(
                            webview,
                            Some(payload.url().as_str()),
                            None,
                            false,
                        );
                        // 文档凭证就绪本身也是可用性变化（脚本握手可能更早完成）。
                        c2_entry::notify_entry_state_changed();
                    }
                }
            }
        })
        .manage(AppState::new(home.clone()))
        .invoke_handler(tauri::generate_handler![
            commands::get_status,
            commands::ask_user_resolve,
            commands::ask_user_pending_list,
            commands::chat_llm_state,
            commands::chat_set_model,
            commands::chat_set_thinking,
            multi_chat::multi_chat_create,
            multi_chat::multi_chat_add_members,
            multi_chat::multi_chat_remove_missing_member,
            multi_chat::multi_chat_list_brief,
            multi_chat::multi_chat_get,
            multi_chat::multi_chat_delete,
            multi_chat::multi_chat_rename,
            multi_chat::multi_chat_summary_draft,
            multi_chat::multi_chat_delete_summaries,
            web_commands::web_login_start,
            web_commands::web_login_poll,
            web_commands::web_login_cancel,
            web_commands::c2_entry_ready,
            web_commands::web_vendors,
            web_commands::web_refresh_catalog,
            web_commands::web_glm_send_captcha,
            web_commands::web_glm_phone_login,
            web_commands::web_clear_credential,
            web_commands::chat_set_web_search,
            web_commands::web_egress_status,
            web_commands::web_egress_preview,
            web_commands::web_confirm_egress,
            web_commands::web_captcha_start,
            web_commands::web_captcha_poll,
            web_commands::web_captcha_cancel,
            web_commands::web_captcha_pending,
            web_commands::web_login_needed,
            commands::update_check,
            commands::update_download_install,
            commands::open_url,
            commands::browser_open_url,
            commands::media_base64,
            commands::media_preview,
            commands::media_stream_url,
            commands::media_doc_read,
            commands::media_doc_write,
            commands::media_doc_resolve_card,
            commands::doc_task_open,
            commands::documents::documents_list,
            commands::documents::documents_scan,
            commands::documents::document_open,
            commands::documents::document_read,
            commands::documents::document_viewed,
            commands::documents::document_viewed_path,
            commands::documents::document_save,
            commands::documents::document_copy,
            commands::documents::document_favorite,
            commands::documents::document_hidden,
            commands::documents::document_delete,
            commands::documents::document_forward,
            commands::documents::document_share_system,
            commands::documents::document_download,
            commands::documents::document_discard_staged,
            commands::documents::document_open_external,
            commands::documents::documents_cleanup_external_snapshots,
            commands::open_media,
            commands::browser_toggle_visible,
            commands::save_media,
            commands::share_media,
            commands::share_text,
            commands::export_messages,
            commands::app_versions,
            commands::workspace_list,
            commands::workspace_read,
            commands::workspace_write,
            commands::workspace_copy_file,
            commands::workspace_delete,
            commands::workspace_rename,
            commands::workspace_new_folder,
            commands::workspace_paste_from_clipboard,
            commands::workspace_copy_to_clipboard,
            commands::consume_pending_share,
            commands::skill_approvals_pending,
            commands::skill_approvals_approve,
            commands::skill_approvals_revoke,
            commands::skill_config_list,
            commands::skill_config_read,
            commands::skill_config_write,
            commands::copy_home_path,
            commands::open_home_dir,
            commands::app_exit,
            keep_alive::keep_alive_status,
            keep_alive::keep_alive_request_battery_whitelist,
            keep_alive::keep_alive_open_oem_settings,
            commands::wizard_save,
            commands::send_message,
            commands::classify_message,
            commands::send_ticket_issue,
            commands::attachment_probe,
            commands::cancel,
            commands::chat_list,
            commands::chat_reply_read,
            commands::take_done_chat,
            commands::chat_history,
            commands::chat_reference_page,
            commands::chat_fork,
            commands::chat_history_since,
            commands::chat_history_before,
            commands::chat_retry_persist,
            commands::goal_stage_released_rows,
            commands::chat_tool_detail,
            commands::plan_status,
            commands::plan_pause,
            commands::workflow_status,
            commands::workflow_answer_command_confirm,
            commands::workflow_detail,
            commands::workflow_cancel,
            commands::workflow_delete,
            commands::workflow_resume,
            commands::workflow_confirm_effects,
            commands::workflow_confirm_process_gone,
            commands::workflow_resend_notification,
            commands::workflow_confirm_amend,
            commands::workflow_resolve_question,
            commands::workflow_fill_hole,
            commands::chat_archive,
            commands::chat_restore,
            commands::chat_delete,
            commands::session_revive_lifecycle,
            commands::chat_rename,
            commands::chat_record_id,
            commands::chat_goal,
            commands::update_chat_goal,
            commands::chat_pin,
            commands::project_list,
            commands::pick_dir,
            commands::project_create,
            commands::project_edit,
            commands::project_pin,
            commands::project_delete,
            commands::project_restore,
            commands::project_reorder,
            commands::project_unmember_from,
            commands::project_set_member,
            commands::chats_bulk_cleanup,
            commands::chat_export_full,
            commands::agents_list,
            commands::agents_clear_history,
            commands::agent_execution_detail,
            commands::agent_execution_history,
            commands::agent_execution_history_since,
            commands::agent_execution_tool_detail,
            commands::agent_execution_send,
            commands::agent_execution_cancel,
            commands::usage_snapshot,
            commands::tools_list,
            commands::set_tool_enabled,
            commands::skills_list,
            slash_skills::slash_skills,
            commands::skill_set_enabled,
            commands::evolution_info,
            commands::evolution_memory_save,
            commands::evolution_note_read,
            commands::evolution_note_save,
            commands::evolution_note_clear_preview,
            commands::evolution_note_clear,
            commands::insights,
            commands::config_state,
            commands::config_save,
            commands::soul_personas,
            commands::soul_apply,
            commands::soul_clear,
            commands::soul_import,
            commands::config_import_raw,
            commands::wxbot_contacts_list,
            commands::wxbot_contacts_lookup,
            commands::wxbot_contacts_self,
            commands::wxbot_contacts_recent,
            commands::slogans_get,
            commands::slogans_set,
            commands::set_window_title,
            commands::window_minimize,
            commands::window_toggle_maximize,
            commands::window_maximized,
            commands::window_close,
            commands::window_start_drag,
            commands::theme_get,
            commands::theme_set,
            commands::permission_mode_get,
            commands::permission_mode_set,
            commands::permission_respond,
            commands::upload_file,
            commands::cron_list,
            commands::cron_remove,
            commands::bots_list,
            commands::bot_templates,
            commands::bot_orphans,
            commands::bot_cleanup_orphan,
            commands::bot_restore,
            commands::bot_factory_reset,
            commands::bot_memory,
            commands::bot_daily_read,
            commands::bot_memory_update,
            commands::accounts::provider_accounts,
            commands::accounts::provider_account_quota,
            commands::bot_providers,
            commands::bot_save,
            commands::bot_delete,
            commands::groups_list,
            commands::group_create,
            commands::group_delete,
            commands::group_history,
            commands::group_history_before,
            commands::group_rename,
            commands::group_send,
            commands::group_summarize,
            commands::group_cancel,
            commands::capture_start,
            commands::consume_capture_result,
            commands::record_start,
            commands::record_amplitude,
            commands::record_haptic,
            commands::record_stop,
            commands::record_cancel,
            commands::save_to_gallery,
            commands::discard_capture,
            commands::save_edited_photo,
            commands::whisper_model_status,
            commands::whisper_model_download,
            commands::whisper_transcribe,
            commands::sync::sync_status,
            commands::sync::sync_save_config,
            commands::sync::sync_save_storage,
            commands::sync::sync_set_secret,
            commands::sync::sync_test_connection,
            commands::sync::sync_probe_certificate,
            commands::sync::sync_create_space,
            commands::sync::sync_pairing_info,
            commands::sync::sync_join_space,
            commands::sync::sync_leave_space,
            commands::sync::sync_reset_space,
            commands::sync::sync_pairing_code,
            commands::sync::sync_now,
            commands::sync::sync_set_paused,
            commands::sync::sync_pending_detail,
            commands::sync::sync_resolve,
            commands::sync::sync_mark_lost,
            commands::sync::sync_confirm_metered,
            commands::sync::sync_set_backlog,
            commands::sync::sync_notify,
            commands::sync::sync_session_marks,
            commands::sync::sync_set_local_only,
            commands::sync::sync_trash_list,
            commands::sync::sync_trash_restore,
            commands::sync::sync_trash_remove,
            commands::sync::sync_file_version,
            commands::sync::sync_trash_memory_restore,
            commands::sync::sync_trash_memory_remove,
            commands::sync::sync_remote_cron,
            commands::sync::sync_knowledge_overview,
            commands::sync::sync_knowledge_request,
            commands::sync::sync_execution_history,
            commands::sync::sync_change_receipt,
            commands::sync::sync_received_scripts,
            commands::sync::sync_import_script,
            commands::sync::sync_saved_paths,
            commands::sync::sync_message_edits,
            commands::sync::sync_portable_preferences,
            commands::sync::sync_channel_history,
            commands::sync::sync_cron_takeover,
            commands::sync::sync_attachments,
            commands::sync::sync_fetch_attachment,
            commands::sync::sync_attachment_preview,
            commands::sync::sync_attachment_save,
            commands::sync::sync_open_attachment,
            commands::sync::session_export_bundle,
            commands::sync::session_import_bundle,
            commands::sync::sync_scan_qr_image,
            commands::sync::sync_scan_qr_start,
            commands::sync::sync_scan_qr_poll,
            commands::sync::sync_scan_qr_cancel,
        ])
        .setup(move |app| {
            // C2：唯一主窗口由宿主创建（配置里没有预建窗），才能安装导航白名单。
            c2_entry::create_main_window(app)?;
            // §19.2：凭据录入要求 CSP 强制禁止子帧；无法证明时相关命令返回 unsupported。
            c2_entry::init_entry_gate(app.config());
            // C2（§8.16）：runtime 在重投领取前与首次 provider 动作前复核宿主仍就绪，
            // 且必须是投递时准入的**同一代**。
            rclaw_runtime::set_replay_entry_check(std::sync::Arc::new(|generation| {
                match (generation, c2_entry::entry_admission()) {
                    (Some(expected), c2_entry::HostAdmission::Ready(current)) => {
                        expected == current
                    }
                    _ => false,
                }
            }));
            // 托盘仅桌面（手机无托盘）。
            #[cfg(not(target_os = "android"))]
            {
                setup_tray(app)?;
            }
            // 上一次扫配对码没走完（拍照期间应用被系统回收）：拍下的照片等同于配对码，
            // 一启动就删掉，不等 agent 装配、也不管它装不装配得起来。
            {
                let home = home.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    commands::sync::discard_scan(&home);
                });
            }
            if home::has_config(&home) {
                // 配置已存在：后台装配并启动 agent（向导模式则等 wizard_save 触发）。
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    if let Err(e) = agent::start_agent(handle, home).await {
                        tracing::error!("agent 启动失败: {e}");
                    }
                });
            } else {
                tracing::info!("检测到首次运行，等待配置向导完成");
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关闭主窗 = 隐藏到托盘，保持无人值守常驻。**只对主窗族生效**：
            // 登录/验证码等辅助窗口的关闭是 close 任务清理 profile 的前置步
            // 骤（WebView2 进程存活会锁住 user-data-folder），拦成 hide 会让
            // 目录删除永不完成 → 登录槽位永不释放（v2.8.56 用户实测：智谱
            // 登录成功后 DeepSeek 报「已有进行中的登录/验证窗口」）。
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let is_main = window.label() == crate::c2_entry::MAIN_LABEL
                    || window
                        .label()
                        .starts_with(&format!("{}-", crate::c2_entry::MAIN_LABEL));
                if is_main {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .build(context)
        .expect("RClaw 桌面版启动失败");
    app.run(|_app_handle, event| {
        // §8.21：Android 末窗关闭（Activity finish()）不得结束进程——共享 runtime 与
        // 前台服务继续存活，同进程重开由新 Activity 代次重新握手（旧代已由
        // onDestroy 携带 token 撤销）。Windows 保持默认退出语义。
        #[cfg(target_os = "android")]
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            api.prevent_exit();
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = event;
        }
    });
}

/// 托盘：显示窗口 / 退出。
#[cfg(not(target_os = "android"))]
fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "显示 RClaw", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut tray = TrayIconBuilder::with_id("rclaw-tray")
        .tooltip("RClaw")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| handle_tray_event(app, event.id.as_ref()));
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

/// 托盘菜单事件：显示窗口 / 退出进程。
#[cfg(not(target_os = "android"))]
fn handle_tray_event(app: &tauri::AppHandle, id: &str) {
    match id {
        "show" => {
            if let Some(window) = app.get_webview_window(&c2_entry::main_label()) {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }
        // 与 app_exit 命令同一清理：无头 Chromium 不随父进程退出，先回收。
        "quit" => {
            rclaw_tools::cdp_browser::kill_headless_processes();
            app.exit(0)
        }
        _ => {}
    }
}
