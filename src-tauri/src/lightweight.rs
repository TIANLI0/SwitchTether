use std::sync::atomic::{AtomicBool, Ordering};

use tauri::Manager;

static LIGHTWEIGHT_MODE: AtomicBool = AtomicBool::new(false);

pub fn enter_lightweight_mode(app: &tauri::AppHandle) -> Result<(), String> {
    enter(app, true)
}

/// 静默启动（开机自启）：主窗口在配置里是 `create: false`，这里不建它，只留托盘，和「关到托盘后
/// 释放主窗口」同一个状态——没有 WebView，也就没有 WebView2 进程。打开界面时（托盘、深链接、
/// 再次启动）由 [`exit_lightweight_mode`] 现建。不写进设置。
pub fn start_without_main_window(app: &tauri::AppHandle) {
    if let Err(e) = enter(app, false) {
        log::warn!("静默启动进入无窗口状态失败: {e}");
    }
}

/// 按配置建主窗口（配置里 `create: false`：应用启动时不自动建，要显示界面时才建），并在首次显示前
/// 套好窗口装饰。窗口已存在就直接返回它。
pub fn build_main_window(app: &tauri::AppHandle) -> Result<tauri::WebviewWindow, String> {
    use tauri::WebviewWindowBuilder;

    if let Some(window) = app.get_webview_window("main") {
        return Ok(window);
    }
    let window_config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == "main")
        .ok_or("主窗口配置未找到")?;
    let builder = WebviewWindowBuilder::from_config(app, window_config)
        .map_err(|e| format!("加载主窗口配置失败: {e}"))?;
    // Create the main window as a regular app. An accessory window created
    // over another app's fullscreen Space can be stranded there on activation.
    #[cfg(target_os = "macos")]
    crate::tray::apply_tray_policy(app, true);
    let window = builder.build().map_err(|e| {
        #[cfg(target_os = "macos")]
        crate::tray::apply_tray_policy(app, false);
        format!("创建主窗口失败: {e}")
    })?;
    prepare_main_window(&window);
    Ok(window)
}

/// 在窗口首次显示前同步装饰状态，避免前端加载后再切换导致标题栏闪烁。
fn prepare_main_window(window: &tauri::WebviewWindow) {
    // Linux：由设置决定（解决 Wayland 下系统窗口按钮不可用的问题）
    #[cfg(target_os = "linux")]
    {
        let settings = crate::settings::get_settings();
        let _ = window.set_decorations(!settings.use_app_window_controls);
    }
    // Windows：一律去掉系统标题栏，用页头里的应用内窗口按钮；保留阴影和边缘缩放
    #[cfg(target_os = "windows")]
    {
        let _ = window.set_decorations(false);
        let _ = window.set_shadow(true);
    }
    #[cfg(target_os = "macos")]
    let _ = window;
}

/// 主窗口被关到托盘后释放它的 WebView（Windows 上只要还剩一个 WebView，WebView2 进程就都留着）。
/// 与轻量模式同一套：销毁主窗口和收着的托盘面板，托盘 / 深链接 / 再次启动时重建。
/// 不写进设置：下次启动照常按「静默启动」决定，只有用户自己选的轻量模式才跨重启保留。
/// 在关闭事件回调里调用，先挪出当前调用栈再回主线程销毁；期间窗口又被唤回就不动它。
pub fn release_main_window_after_close(app: &tauri::AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let Some(window) = handle.get_webview_window("main") else {
                return;
            };
            if is_lightweight_mode() || window.is_visible().unwrap_or(false) {
                return;
            }
            if let Err(e) = enter(&handle, false) {
                log::warn!("关闭到托盘后释放主窗口失败: {e}");
            }
        });
    });
}

fn enter(app: &tauri::AppHandle, persist: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.set_skip_taskbar(true);
        }
    }
    #[cfg(target_os = "macos")]
    {
        crate::tray::apply_tray_policy(app, false);
    }

    if let Some(window) = app.get_webview_window("main") {
        crate::save_window_state_before_exit(app);
        window
            .destroy()
            .map_err(|e| format!("销毁主窗口失败: {e}"))?;
    }
    // else: already in lightweight mode or window not found, just set the flag

    LIGHTWEIGHT_MODE.store(true, Ordering::Release);
    crate::session_manager::cache::global().set_enabled(false);
    crate::session_manager::search::release_idle_connection();
    crate::session_manager::providers::agy::clear_trajectory_cache();
    crate::services::session_usage_codex::clear_codex_replay_caches();
    if persist {
        persist_lightweight_mode(true);
    }
    // 托盘面板也是一个 WebView：收着的当场释放，开着的（在面板里点的轻量模式）收起时释放。
    crate::tray_panel::release_if_lightweight(app);
    crate::tray::refresh_tray_menu(app);
    if let Some(state) = app.try_state::<crate::store::AppState>() {
        state.db.shrink_memory();
    }
    log::info!("进入轻量模式");
    Ok(())
}

pub fn exit_lightweight_mode(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        crate::tray::reveal_main_window(&window, "lightweight-exit");
    } else {
        let window = build_main_window(app)?;
        // 重建会重新注册平台的窗口状态恢复钩子。
        crate::tray::reveal_main_window(&window, "lightweight-recreated");
    }

    LIGHTWEIGHT_MODE.store(false, Ordering::Release);
    crate::session_manager::cache::global().set_enabled(true);
    persist_lightweight_mode(false);
    crate::tray::refresh_tray_menu(app);
    log::info!("退出轻量模式");
    Ok(())
}

/// 记进 settings.json，下次启动按它恢复；写失败只记日志，不影响这次切换。
fn persist_lightweight_mode(enabled: bool) {
    if let Err(e) = crate::settings::set_lightweight_mode(enabled) {
        log::warn!("保存轻量模式状态失败: {e}");
    }
}

pub fn is_lightweight_mode() -> bool {
    LIGHTWEIGHT_MODE.load(Ordering::Acquire)
}
