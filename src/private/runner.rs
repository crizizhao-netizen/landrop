//! 纯享版应用装配：加密传输监听（局域网） + UI 服务（仅 127.0.0.1 随机端口） +
//! 托盘 / 桌面窗口（附带一次性启动令牌）/ 剪贴板 / 在线探测 / 优雅退出。

use super::ProContext;
use crate::app;
use crate::config::{usage_text_for, AppConfig, Edition};
use crate::runtime;
use crate::server::run_http_server;
use crate::settings;
use crate::tray;

use std::env;
use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// 控制台入口（`landrop-pro.exe`）
pub fn start_cli() -> ExitCode {
    app::install_panic_hook(false);
    match run_with_tray(false) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            app::log_line(&format!("纯享版启动失败: {msg}"));
            app::emit_err(&format!("[landrop-pro] 启动失败: {msg}\n"));
            ExitCode::FAILURE
        }
    }
}

/// 无控制台入口（`landropw-pro.exe`）
pub fn start_gui() {
    app::install_panic_hook(true);
    if let Err(msg) = run_with_tray(true) {
        app::log_line(&format!("纯享版启动失败: {msg}"));
        app::show_error_box("LanDrop 纯享版启动失败", &msg);
    }
}

fn launch_pro_window(ctx: &ProContext, ui_port: u16) {
    let url = format!(
        "http://127.0.0.1:{}/?launch={}",
        ui_port,
        ctx.auth.launch_token()
    );
    app::launch_app_window_url(&url, &ctx.storage.cache_dir());
}

fn run_with_tray(gui_default_tray: bool) -> Result<(), String> {
    let cfg = match AppConfig::load_from_args_for(env::args().skip(1), Edition::Private) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            app::emit(usage_text_for(Edition::Private));
            return Ok(());
        }
        Err(e) => {
            app::emit_err(&format!("[landrop-pro] 参数错误: {e}\n\n"));
            app::emit(usage_text_for(Edition::Private));
            return Err(e);
        }
    };

    app::init_log(&cfg);
    app::log_line(&format!(
        "启动纯享版 v{}（{} 入口，加密端口={}，tray={:?}，window={}）",
        crate::protocol::APP_VERSION,
        if gui_default_tray { "GUI" } else { "CLI" },
        cfg.http_port,
        cfg.tray,
        cfg.open_window
    ));
    let stale_removed = settings::startup_cleanup(&cfg);
    if stale_removed > 0 {
        app::log_line(&format!("启动清理：删除过期上传临时文件 {stale_removed} 个"));
    }
    app::log_line(&format!(
        "目录：保存={}，缓存={}，数据={}",
        cfg.download_dir.display(),
        cfg.cache_dir.display(),
        cfg.data_dir.display()
    ));
    let tray_wanted = cfg.tray.unwrap_or(gui_default_tray);

    app::shutdown_signal::install();

    // 0. 单实例：已有纯享版实例在运行时唤醒它的窗口，本进程退出
    if cfg.open_window && tray::signal_existing_show(cfg.http_port) {
        app::log_line("检测到已有纯享版实例，已唤出窗口，本进程退出");
        return Ok(());
    }

    // 1. 加密传输端口（局域网；仅接受纯享版加密协议，不响应 HTTP 网页请求）
    let listen_addr = format!("{}:{}", cfg.bind_addr, cfg.http_port);
    let lan_listener = TcpListener::bind(&listen_addr).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AddrInUse {
            format!(
                "加密端口 {listen_addr} 已被占用（可能已有纯享版实例在运行，或其它程序占用；可用 --port 指定其它端口）"
            )
        } else {
            format!("无法监听加密端口 {listen_addr}：{e}")
        }
    })?;
    let lan_port = lan_listener
        .local_addr()
        .map_err(|e| format!("无法获取加密端口：{e}"))?
        .port();
    app::log_line(&format!("加密传输监听：{listen_addr}（实际端口 {lan_port}，仅桌面端加密协议）"));

    // 2. 纯享版上下文（设备身份、主密码、可信设备、存储、事件总线）
    let ctx = ProContext::new(cfg.clone(), lan_port)?;
    let state = ctx.build_app_state();

    // 3. 本机 UI 服务：只绑定 127.0.0.1 的随机端口（浏览器无法从局域网访问）
    let ui_listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("无法启动本机界面服务（127.0.0.1）：{e}"))?;
    let ui_port = ui_listener
        .local_addr()
        .map_err(|e| format!("无法获取本机界面端口：{e}"))?
        .port();
    app::log_line(&format!(
        "本机界面服务：http://127.0.0.1:{ui_port}/（仅回环 + 启动令牌 + 主密码会话；局域网无法访问）"
    ));

    let shutdown = Arc::new(AtomicBool::new(false));

    // 4. 界面 HTTP 线程 + 加密接入线程
    let ui_state = Arc::clone(&state);
    let ui_shutdown = Arc::clone(&shutdown);
    let ui_handle = thread::Builder::new()
        .name("landrop-pro-ui".to_string())
        .spawn(move || run_http_server(ui_state, ui_listener, ui_shutdown))
        .map_err(|e| format!("无法启动界面服务线程：{e}"))?;

    let lan_ctx = Arc::clone(&ctx);
    let lan_shutdown = Arc::clone(&shutdown);
    let lan_handle = thread::Builder::new()
        .name("landrop-pro-lan".to_string())
        .spawn(move || super::secure::run_secure_listener(lan_ctx, lan_listener, lan_shutdown))
        .map_err(|e| format!("无法启动加密接入线程：{e}"))?;

    // 5. 剪贴板监听与可信设备在线探测（与其他版本共用实现，经 PeerPlane 走加密通道）
    let clip_handle = app::spawn_clipboard_watcher(Arc::clone(&state), Arc::clone(&shutdown));
    let presence_handle = app::spawn_peer_monitor(Arc::clone(&state), Arc::clone(&shutdown));

    // 6. 托盘图标（单击/双击打开携带启动令牌的桌面窗口；右键退出）
    let tray_handle = if tray_wanted {
        let ctx_for_tray = Arc::clone(&ctx);
        let open_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            launch_pro_window(&ctx_for_tray, ui_port);
        });
        match tray::start(lan_port, open_cb) {
            Ok(handle) => {
                app::log_line(&format!(
                    "托盘图标线程已启动（通知区域图标：{}）",
                    if tray::icon_added() { "已显示" } else { "等待资源管理器" }
                ));
                Some(handle)
            }
            Err(e) => {
                app::emit_err(&format!("[landrop-pro] 警告: 系统托盘不可用: {e}\n"));
                app::log_line(&format!("系统托盘不可用: {e}"));
                None
            }
        }
    } else {
        None
    };
    let tray_active = tray_handle.is_some();

    let trusted_count = ctx.trust.list_detailed().len();
    app::emit(&pro_banner(
        &cfg,
        lan_port,
        ctx.auth.is_initialized(),
        ctx.auth.auto_lock_minutes(),
        &ctx.identity.fingerprint,
        trusted_count,
        tray_active,
    ));

    // 7. 打开桌面窗口（带一次性启动令牌；界面只接受该令牌换取的 Cookie）
    if cfg.open_window {
        app::log_line("准备打开纯享版桌面窗口");
        launch_pro_window(&ctx, ui_port);
    }

    // 8. 等待退出信号
    while !shutdown.load(Ordering::Relaxed)
        && !app::shutdown_signal::requested()
        && !runtime::shutdown_requested()
    {
        thread::sleep(Duration::from_millis(200));
    }
    shutdown.store(true, Ordering::Relaxed);
    app::log_line("收到退出请求，开始优雅退出");

    // 9. 优雅退出：通知可信设备离线 → 关闭桌面窗口 → 移除托盘 → 收尾线程
    app::notify_peers_offline(&state);
    app::close_app_windows();
    if let Some(handle) = tray_handle {
        handle.stop();
    }
    let _ = presence_handle.join();
    let _ = ui_handle.join();
    let _ = lan_handle.join();
    let _ = clip_handle.join();
    app::log_line("已停止。");
    app::emit("\n[landrop-pro] 已停止。\n");
    Ok(())
}

/// 纯享版启动横幅
pub fn pro_banner(
    cfg: &AppConfig,
    lan_port: u16,
    password_initialized: bool,
    auto_lock_minutes: u64,
    fingerprint: &str,
    trusted_count: usize,
    tray_active: bool,
) -> String {
    let mut out = String::new();
    out.push_str("\n============================================================\n");
    out.push_str(&format!(
        "  LanDrop 纯享版 v{} - 仅桌面端 · 端到端加密\n",
        crate::protocol::APP_VERSION
    ));
    out.push_str("============================================================\n");
    out.push_str(&format!("  设备名称   : {}\n", cfg.device_name));
    out.push_str(&format!("  设备 ID    : {}\n", cfg.device_id));
    out.push_str(&format!("  设备指纹   : {fingerprint}\n"));
    out.push_str(&format!(
        "  加密端口   : {lan_port}（仅接受纯享版桌面端加密协议，不提供网页服务）\n"
    ));
    out.push_str("  界面访问   : 仅本机回环 + 一次性启动令牌（局域网浏览器无法访问）\n");
    out.push_str(&format!(
        "  主密码     : {}\n",
        if password_initialized {
            "已设置"
        } else {
            "未设置（首次打开窗口时创建，至少 8 位）"
        }
    ));
    out.push_str(&format!("  自动锁定   : 闲置 {auto_lock_minutes} 分钟\n"));
    out.push_str(&format!("  可信设备   : 已配对 {trusted_count} 台（填 IP 不能直连，需配对码互信）\n"));
    out.push_str(&format!("  保存目录   : {}\n", cfg.download_dir.display()));
    out.push_str(&format!("  缓存目录   : {}\n", cfg.cache_dir.display()));
    out.push_str(&format!("  数据目录   : {}\n", cfg.data_dir.display()));
    out.push_str("------------------------------------------------------------\n");
    if cfg.open_window {
        out.push_str("  已自动打开纯享版桌面窗口（需输入主密码解锁）。\n");
    } else {
        out.push_str("  已指定 --no-window：程序仍在后台运行，可从托盘打开窗口。\n");
    }
    if tray_active {
        out.push_str("  系统托盘   : 已显示 LanDrop 图标（单击打开窗口，右键菜单可退出）\n");
    }
    out.push_str("  按 Ctrl+C、界面退出按钮或托盘菜单退出均可彻底退出并通知可信设备离线。\n");
    out.push_str("============================================================\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pro_banner_mentions_desktop_only_and_privacy() {
        let cfg = AppConfig::for_edition(Edition::Private);
        let text = pro_banner(&cfg, 18443, false, 15, "ABCD 1234 EF56 7890", 2, true);
        assert!(text.contains("纯享版"));
        assert!(text.contains("设备指纹"));
        assert!(text.contains("仅本机回环"));
        assert!(text.contains("未设置"));
        assert!(text.contains("不提供网页服务"));
        assert!(text.contains("可信设备   : 已配对 2 台"));
    }
}
