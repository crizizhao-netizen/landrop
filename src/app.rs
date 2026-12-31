//! 应用装配层：配置加载、各模块线程装配、桌面窗口启动与优雅退出。
//!
//! 同时服务于两个二进制入口：
//! - `landrop.exe`（控制台子系统）：保留黑窗，便于查看启动信息、PIN、局域网地址与 Ctrl+C 停止；
//! - `landropw.exe`（Windows GUI 子系统）：无黑窗，双击即弹出聊天窗口，通过界面「退出程序」停止。
//!
//! 由于 GUI 子系统进程没有控制台，本模块所有输出都通过 `emit` / `emit_err`
//! 容错写出（写失败静默忽略），避免 `println!` 在无控制台时 panic。

use crate::clipboard::{ClipboardBridge, SystemClipboard};
use crate::config::{usage_text, AppConfig};
use crate::discovery::DiscoveryService;
use crate::protocol::{
    local_ipv4_addrs, now_secs, sha256_hex, PeerInfo, SseEvent, TextMessage, APP_VERSION,
};
use crate::runtime;
use crate::server::{run_http_server, AppState, EventHub};
use crate::storage::Storage;
use crate::transfer;

use std::env;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// 剪贴板轮询间隔：足够灵敏，同时避免高频占用 Win32 剪贴板。
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// 容错写标准输出（无控制台的 GUI 子系统进程里写失败会被静默忽略）。
fn emit(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// 容错写标准错误。
fn emit_err(text: &str) {
    let mut err = std::io::stderr();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// 控制台入口（`landrop.exe`）：启动服务并在失败时把原因写到 stderr。
pub fn start_cli() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            emit_err(&format!("[landrop] 启动失败: {msg}\n"));
            ExitCode::FAILURE
        }
    }
}

/// 无控制台入口（`landropw.exe`）：没有控制台可输出，失败原因用系统消息框提示。
pub fn start_gui() {
    if let Err(msg) = run() {
        show_error_box("LanDrop 启动失败", &msg);
    }
}

/// 启动失败时用系统消息框提示（仅 Windows；其它平台回退到 stderr）。
#[cfg(windows)]
fn show_error_box(title: &str, message: &str) {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut core::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            u_type: u32,
        ) -> i32;
    }
    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }
    let text = wide(message);
    let caption = wide(title);
    // MB_OK | MB_ICONERROR | MB_SETFOREGROUND（错误提示只需要「确定」按钮）
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            0x0000_0000 | 0x0000_0010 | 0x0001_0000,
        );
    }
}

#[cfg(not(windows))]
fn show_error_box(title: &str, message: &str) {
    emit_err(&format!("{title}: {message}\n"));
}

/// 运行主流程：加载配置 → 启动 HTTP / 发现 / 剪贴板 → 打开桌面窗口 → 等待退出信号。
pub fn run() -> Result<(), String> {
    let cfg = match AppConfig::load_from_args(env::args().skip(1)) {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            emit(&usage_text());
            return Ok(());
        }
        Err(e) => {
            emit_err(&format!("[landrop] 参数错误: {e}\n\n"));
            emit(&usage_text());
            return Err(e);
        }
    };

    shutdown_signal::install();

    // 1. HTTP 服务监听（失败即退出：这是核心能力，不能降级）
    //    若端口已被「已有的 LanDrop 实例」占用（例如用户关了窗口又双击了一次图标），
    //    不再弹出「启动失败」，而是复用现有实例并重新打开它的聊天窗口。
    let listen_addr = format!("{}:{}", cfg.bind_addr, cfg.http_port);
    let listener = match TcpListener::bind(&listen_addr) {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if existing_landrop_instance(&cfg.bind_addr, cfg.http_port) {
                let url = format!("http://127.0.0.1:{}/", cfg.http_port);
                emit(&format!(
                    "[landrop] 检测到本机已有 LanDrop 实例在运行（{url}），已复用该实例并打开窗口。\n"
                ));
                if cfg.open_window {
                    launch_app_window(&cfg);
                }
                return Ok(());
            }
            return Err(format!(
                "无法监听 {listen_addr}: {e}（端口可能被其它程序占用，请用 --port 指定其它端口）"
            ));
        }
        Err(e) => {
            return Err(format!(
                "无法监听 {listen_addr}: {e}（端口可能被占用，请用 --port 指定其它端口）"
            ));
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));

    // 2. 组装共享状态
    let storage = Arc::new(Storage::new(
        cfg.download_dir.clone(),
        cfg.max_messages,
        cfg.max_file_bytes,
    ));
    let discovery = Arc::new(DiscoveryService::new(cfg.clone()));
    let clipboard = Arc::new(ClipboardBridge::new(
        Arc::new(SystemClipboard::new()),
        cfg.auto_clipboard_sync,
        cfg.max_clipboard_bytes,
    ));
    let events = Arc::new(EventHub::new());

    let state = Arc::new(AppState {
        config: cfg.clone(),
        storage,
        discovery: Arc::clone(&discovery),
        clipboard,
        events: Arc::clone(&events),
    });

    // 3. 启动 UDP 发现（失败降级为手动节点模式）
    let mut discovery_handles = Vec::new();
    let events_for_peers = Arc::clone(&events);
    let on_peers_change = Arc::new(move |peers: Vec<PeerInfo>| {
        let items: Vec<String> = peers.iter().map(|p| p.to_json()).collect();
        events_for_peers.publish(SseEvent::new("peers", format!("[{}]", items.join(","))));
    });
    match discovery.start(Arc::clone(&shutdown), on_peers_change) {
        Ok(handles) => discovery_handles = handles,
        Err(e) => {
            emit_err(&format!(
                "[landrop] 警告: UDP 自动发现不可用（已降级为手动添加节点）: {e}\n"
            ));
        }
    }

    // 4. 启动 HTTP/SSE 服务线程
    let http_state = Arc::clone(&state);
    let http_shutdown = Arc::clone(&shutdown);
    let http_handle = thread::Builder::new()
        .name("landrop-http".to_string())
        .spawn(move || run_http_server(http_state, listener, http_shutdown))
        .map_err(|e| format!("无法启动 HTTP 服务线程: {e}"))?;

    // 5. 启动剪贴板同步线程（仅当开启自动同步时才有意义，但关闭后仍可在页面手动推送）
    let clip_handle = spawn_clipboard_watcher(Arc::clone(&state), Arc::clone(&shutdown));

    emit(&banner_text(&cfg, discovery_handles.len() == 2));

    // 5.1 自动打开桌面聊天窗口（独立应用窗口，无地址栏；--no-window 可关闭）
    if cfg.open_window {
        launch_app_window(&cfg);
    }

    // 6. 主线程等待退出信号（Ctrl+C / 关闭控制台窗口 / 界面「退出程序」）
    while !shutdown.load(Ordering::Relaxed)
        && !shutdown_signal::requested()
        && !runtime::shutdown_requested()
    {
        thread::sleep(Duration::from_millis(200));
    }
    shutdown.store(true, Ordering::Relaxed);

    // 7. 优雅退出：等待后台线程收尾
    let _ = http_handle.join();
    let _ = clip_handle.join();
    for h in discovery_handles {
        let _ = h.join();
    }
    emit("\n[landrop] 已停止。\n");
    Ok(())
}

/// 剪贴板监听线程：本机复制 → 记录历史 + SSE 通知 → 推送到全部在线节点。
fn spawn_clipboard_watcher(
    state: Arc<AppState>,
    shutdown: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("landrop-clipboard".to_string())
        .spawn(move || {
            while !shutdown.load(Ordering::Relaxed) {
                thread::sleep(CLIPBOARD_POLL_INTERVAL);
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if !state.clipboard.is_enabled() {
                    continue;
                }
                let Some((text, hash)) = state.clipboard.poll_local_change() else {
                    continue;
                };

                // 本机记录（Web 工作台可见）+ 实时通知
                let msg = TextMessage {
                    id: crate::protocol::generate_id("clip"),
                    from_id: state.config.device_id.clone(),
                    from_name: state.config.device_name.clone(),
                    to_id: "all".to_string(),
                    content: text.clone(),
                    kind: "clipboard".to_string(),
                    sha256: hash.clone(),
                    ts: now_secs(),
                };
                state.storage.add_message(msg.clone());
                state
                    .events
                    .publish(SseEvent::new("message", msg.to_json()));
                state
                    .events
                    .publish(SseEvent::new("clipboard", msg.to_json()));

                // 推送给当前全部在线节点（异步，避免慢节点阻塞轮询）
                let peers = state.discovery.online_peers();
                if peers.is_empty() {
                    continue;
                }
                let from_id = state.config.device_id.clone();
                let from_name = state.config.device_name.clone();
                let token = if state.config.requires_auth() {
                    Some(state.config.pin.clone())
                } else {
                    None
                };
                // 防御：哈希必须与内容一致（poll_local_change 已保证，此处仅作编译期约束提示）
                let _ = &hash;
                let _ = sha256_hex(text.as_bytes());
                thread::spawn(move || {
                    for peer in peers {
                        let _ = transfer::push_clipboard_to_peer(
                            &peer,
                            &text,
                            &from_id,
                            &from_name,
                            &hash,
                            token.as_deref(),
                        );
                    }
                });
            }
        })
        .expect("failed to spawn clipboard watcher thread")
}

/// 启动桌面聊天窗口：优先用 Edge / Chrome 的 `--app` 应用模式（没有地址栏、独立任务栏图标），
/// 使用独立 profile 目录（在数据目录下），未找到 Chromium 内核浏览器时回退到默认浏览器。
fn launch_app_window(cfg: &AppConfig) {
    let url = format!("http://127.0.0.1:{}/", cfg.http_port);

    #[cfg(windows)]
    {
        match find_chromium_browser() {
            Some(browser) => {
                let profile_dir = cfg.data_dir.join("ui-profile");
                let _ = std::fs::create_dir_all(&profile_dir);
                let mut cmd = std::process::Command::new(&browser);
                cmd.arg(format!("--app={url}"))
                    .arg(format!("--user-data-dir={}", profile_dir.display()))
                    .arg("--window-size=1140,760")
                    .arg("--no-first-run")
                    .arg("--no-default-browser-check")
                    .arg("--disable-features=Translate")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                match cmd.spawn() {
                    Ok(_) => return,
                    Err(e) => {
                        emit_err(&format!(
                            "[landrop] 打开桌面窗口失败（{}），回退到默认浏览器: {e}\n",
                            browser.display()
                        ));
                    }
                }
            }
            None => {
                emit_err("[landrop] 未找到 Edge / Chrome，使用默认浏览器打开页面。\n");
            }
        }
        // 回退：系统默认浏览器打开（会带地址栏）
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    #[cfg(not(windows))]
    {
        emit_err(&format!("[landrop] 请用浏览器打开 {url}\n"));
    }
}

/// 按常见安装位置查找 Edge / Chrome 可执行文件；可用环境变量 `LANDROP_BROWSER` 指定路径。
#[cfg(windows)]
fn find_chromium_browser() -> Option<std::path::PathBuf> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(p) = env::var("LANDROP_BROWSER") {
        let p = p.trim();
        if !p.is_empty() {
            candidates.push(std::path::PathBuf::from(p));
        }
    }
    let roots = [
        env::var("ProgramFiles(x86)").ok(),
        env::var("ProgramFiles").ok(),
        env::var("LOCALAPPDATA").ok(),
    ];
    let rels = [
        r"Microsoft\Edge\Application\msedge.exe",
        r"Google\Chrome\Application\chrome.exe",
    ];
    for rel in rels {
        for root in roots.iter().flatten() {
            let path = std::path::Path::new(root).join(rel);
            if path.is_file() {
                candidates.push(path);
            }
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// 检测给定端口上是否已有 LanDrop 实例在运行（请求 `/api/health` 并校验响应特征）。
fn existing_landrop_instance(bind_addr: &str, port: u16) -> bool {
    let host = if bind_addr.trim().is_empty() || bind_addr == "0.0.0.0" || bind_addr == "::" {
        "127.0.0.1"
    } else {
        bind_addr.trim()
    };
    let Ok(addr) = format!("{host}:{port}").parse::<SocketAddr>() else {
        return false;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    let req = format!(
        "GET /api/health HTTP/1.0\r\nHost: {host}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = stream.take(8192).read_to_end(&mut buf);
    is_landrop_health_body(&String::from_utf8_lossy(&buf))
}

/// 判断一段 HTTP 响应文本是否为 LanDrop 的 `/api/health` 返回。
fn is_landrop_health_body(raw: &str) -> bool {
    raw.contains("\"ok\":true") && raw.contains("\"proto\":\"landrop/")
}

fn banner_text(cfg: &AppConfig, discovery_ok: bool) -> String {
    let addrs = local_ipv4_addrs();
    let mut out = String::new();
    out.push_str("\n============================================================\n");
    out.push_str(&format!("  LanDrop v{APP_VERSION} - 局域网免登录快传\n"));
    out.push_str("============================================================\n");
    out.push_str(&format!("  设备名称   : {}\n", cfg.device_name));
    out.push_str(&format!("  设备 ID    : {}\n", cfg.device_id));
    out.push_str(&format!("  本机访问   : http://127.0.0.1:{}\n", cfg.http_port));
    if addrs.is_empty() {
        out.push_str(&format!(
            "  局域网访问 : http://<本机IP>:{}  （未探测到局域网地址）\n",
            cfg.http_port
        ));
    } else {
        for (i, ip) in addrs.iter().enumerate() {
            let label = if i == 0 { "  局域网访问" } else { "            " };
            out.push_str(&format!("{label} : http://{ip}:{}\n", cfg.http_port));
        }
    }
    out.push_str(&format!("  群组口令   : {}\n", cfg.room_code));
    if cfg.requires_auth() {
        let first = addrs
            .first()
            .map(|ip| format!("http://{ip}:{}?token={}", cfg.http_port, cfg.pin))
            .unwrap_or_else(|| format!("http://127.0.0.1:{}?token={}", cfg.http_port, cfg.pin));
        out.push_str("  安全模式   : paired（6 位 PIN 配对，其它设备访问页面需输入 PIN）\n");
        out.push_str(&format!("  配对 PIN   : {}\n", cfg.pin));
        out.push_str(&format!("  免输链接   : {first}\n"));
    } else {
        out.push_str("  安全模式   : open（同局域网免登录直连）\n");
    }
    out.push_str(&format!(
        "  剪贴板同步 : {}\n",
        if cfg.auto_clipboard_sync {
            "开启（本机复制后自动推送到在线设备）"
        } else {
            "关闭（可在页面手动点击推送）"
        }
    ));
    out.push_str(&format!(
        "  自动发现   : {}\n",
        if discovery_ok {
            "UDP 广播已启用"
        } else {
            "不可用（请在工作台“手动添加设备”"
        }
    ));
    out.push_str(&format!("  接收目录   : {}\n", cfg.download_dir.display()));
    out.push_str(&format!("  数据目录   : {}\n", cfg.data_dir.display()));
    out.push_str("------------------------------------------------------------\n");
    if cfg.open_window {
        out.push_str("  已自动打开桌面聊天窗口（QQ 风格界面）；也可用浏览器打开上面的地址。\n");
    } else {
        out.push_str("  已指定 --no-window：请用浏览器打开上面的地址。\n");
    }
    out.push_str("  同局域网其它设备无需安装，浏览器打开 http://<本机IP>:端口 即可互传。\n");
    out.push_str("  按 Ctrl+C 停止服务；界面左上角「退出」按钮同样可停止并退出程序。\n");
    out.push_str("============================================================\n");
    out
}

/// Windows 控制台关闭/Ctrl+C 信号处理（纯 std + kernel32 FFI，无需额外依赖）。
mod shutdown_signal {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REQUESTED: AtomicBool = AtomicBool::new(false);

    pub fn requested() -> bool {
        REQUESTED.load(Ordering::Relaxed)
    }

    #[cfg(windows)]
    pub fn install() {
        extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        unsafe extern "system" fn handler(ctrl_type: u32) -> i32 {
            match ctrl_type {
                // CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT
                0 | 1 | 2 | 5 | 6 => {
                    REQUESTED.store(true, Ordering::SeqCst);
                    1
                }
                _ => 0,
            }
        }
        unsafe {
            SetConsoleCtrlHandler(Some(handler), 1);
        }
    }

    #[cfg(not(windows))]
    pub fn install() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_mentions_window_and_stop_hints() {
        let cfg = AppConfig::default();
        let text = banner_text(&cfg, true);
        assert!(text.contains("设备名称"));
        assert!(text.contains("已自动打开桌面聊天窗口"));
        assert!(text.contains("退出"));
    }

    #[test]
    fn health_body_detection_distinguishes_landrop_from_other_services() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"ok\":true,\"proto\":\"landrop/1\",\"version\":\"0.1.0\"}";
        assert!(is_landrop_health_body(ok));
        assert!(!is_landrop_health_body(
            "HTTP/1.1 200 OK\r\n\r\n{\"ok\":true,\"service\":\"nginx\"}"
        ));
        assert!(!is_landrop_health_body("garbage"));
    }

    #[test]
    fn existing_instance_probe_recognizes_mock_landrop_and_rejects_other_http() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let body = "{\"ok\":true,\"proto\":\"landrop/1\"}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        assert!(existing_landrop_instance("0.0.0.0", port));
        handle.join().unwrap();

        // 非 LanDrop 服务占用端口时不应误判
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = listener2.local_addr().unwrap().port();
        let handle2 = thread::spawn(move || {
            if let Ok((mut s, _)) = listener2.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let body = "{\"ok\":true,\"service\":\"other\"}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        assert!(!existing_landrop_instance("0.0.0.0", port2));
        handle2.join().unwrap();
    }
}
