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
use crate::settings::{self, LiveSettings};
use crate::storage::Storage;
use crate::transfer;
use crate::transfers::TransferTracker;
use crate::tray;

use std::env;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// 剪贴板轮询间隔：足够灵敏，同时避免高频占用 Win32 剪贴板。
const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// 节点在线状态探测周期：定期请求每个已知节点的 `/api/health`，更新在线/离线状态。
const PEER_PROBE_INTERVAL: Duration = Duration::from_secs(4);
/// 一轮探测最多等待的时间（各节点并行探测，互不阻塞）。
const PEER_PROBE_ROUND_TIMEOUT: Duration = Duration::from_millis(1800);

/// 由本进程启动的桌面聊天窗口（Edge/Chrome `--app`）进程 PID 列表。
/// 退出时统一结束，确保「退出软件」后窗口、托盘、后台进程一起消失。
static APP_WINDOW_PIDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// 诊断日志路径（`<data_dir>/landrop.log`）。GUI 版没有控制台，启动失败或卡住时靠它定位。
static LOG_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
static PANIC_IS_GUI: AtomicBool = AtomicBool::new(false);
/// 日志超过该大小时轮转（删除旧文件重新写），避免无限增长。
const LOG_MAX_BYTES: u64 = 512 * 1024;

/// 初始化诊断日志（在数据目录下创建 `landrop.log`）。
pub(crate) fn init_log(cfg: &AppConfig) {
    let _ = std::fs::create_dir_all(&cfg.data_dir);
    let path = cfg.data_dir.join("landrop.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > LOG_MAX_BYTES {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(mut guard) = LOG_PATH.lock() {
        *guard = Some(path);
    }
}

/// 追加一行带时间戳（Unix 秒）的日志；写失败静默忽略。
pub(crate) fn log_line(msg: &str) {
    let path = match LOG_PATH.lock() {
        Ok(guard) => guard.clone(),
        Err(_) => return,
    };
    let Some(path) = path else {
        return;
    };
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "[{secs}] {msg}");
    }
}

/// 安装 panic 钩子：记录到日志文件；GUI 版额外弹出消息框，避免静默消失让人以为「卡死」。
pub(crate) fn install_panic_hook(gui: bool) {
    PANIC_IS_GUI.store(gui, Ordering::SeqCst);
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_line(&format!("panic: {info}"));
        if PANIC_IS_GUI.load(Ordering::Relaxed) {
            show_error_box(
                "LanDrop 内部错误",
                &format!(
                    "程序遇到内部错误，即将停止。\n\n{info}\n\n详细日志位于数据目录下的 landrop.log"
                ),
            );
        }
        default_hook(info);
    }));
}

/// 容错写标准输出（无控制台的 GUI 子系统进程里写失败会被静默忽略）。
pub(crate) fn emit(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// 容错写标准错误。
pub(crate) fn emit_err(text: &str) {
    let mut err = std::io::stderr();
    let _ = err.write_all(text.as_bytes());
    let _ = err.flush();
}

/// 控制台入口（`landrop.exe`）：启动服务并在失败时把原因写到 stderr。
pub fn start_cli() -> ExitCode {
    install_panic_hook(false);
    match run_with_tray(false) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            log_line(&format!("启动失败: {msg}"));
            emit_err(&format!("[landrop] 启动失败: {msg}\n"));
            ExitCode::FAILURE
        }
    }
}

/// 无控制台入口（`landropw.exe`）：没有控制台可输出，失败原因用系统消息框提示；
/// 默认显示系统托盘图标，方便随时重新打开窗口或退出程序。
pub fn start_gui() {
    install_panic_hook(true);
    if let Err(msg) = run_with_tray(true) {
        log_line(&format!("启动失败: {msg}"));
        show_error_box("LanDrop 启动失败", &msg);
    }
}

/// 启动失败时用系统消息框提示（仅 Windows；其它平台回退到 stderr）。
#[cfg(windows)]
pub(crate) fn show_error_box(title: &str, message: &str) {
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
pub(crate) fn show_error_box(title: &str, message: &str) {
    emit_err(&format!("{title}: {message}\n"));
}

/// 运行主流程：加载配置 → 启动 HTTP / 发现 / 剪贴板 → 托盘图标 → 打开桌面窗口 → 等待退出信号。
/// `gui_default_tray` 为 true 时（`landropw.exe`）默认显示托盘图标；配置里的 `--tray/--no-tray` 优先。
fn run_with_tray(gui_default_tray: bool) -> Result<(), String> {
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

    init_log(&cfg);
    log_line(&format!(
        "启动 v{APP_VERSION}（{} 入口，port={}，tray={:?}，window={}）",
        if gui_default_tray { "GUI" } else { "CLI" },
        cfg.http_port,
        cfg.tray,
        cfg.open_window
    ));
    // 启动清理：迁移旧版浏览器 profile 到缓存目录，删除残留的过期上传临时文件，保证占用最小
    let stale_removed = settings::startup_cleanup(&cfg);
    if stale_removed > 0 {
        log_line(&format!("启动清理：删除过期上传临时文件 {stale_removed} 个"));
    }
    log_line(&format!(
        "目录：保存={}，缓存={}，数据={}",
        cfg.download_dir.display(),
        cfg.cache_dir.display(),
        cfg.data_dir.display()
    ));
    let tray_wanted = cfg.tray.unwrap_or(gui_default_tray);

    shutdown_signal::install();

    // 0. 单实例唤起：若同端口的托盘实例已在运行，直接让它的托盘线程重新打开窗口，本进程退出。
    if cfg.open_window && tray::signal_existing_show(cfg.http_port) {
        emit(&format!(
            "[landrop] 检测到本机已有 LanDrop 实例（端口 {}）在运行，已唤出其窗口。\n",
            cfg.http_port
        ));
        log_line("检测到已有托盘实例，已唤出窗口，本进程退出");
        return Ok(());
    }

    // 1. HTTP 服务监听（失败即退出：这是核心能力，不能降级）
    //    若端口已被「已有的 LanDrop 实例」占用（例如用户关了窗口又双击了一次图标），
    //    不再弹出「启动失败」，而是复用现有实例并重新打开它的聊天窗口。
    //    注意：启动 HTTP 服务线程与打开窗口之前，所有可能耗时/阻塞的事情都必须放在子线程里，
    //    保证窗口出现时服务已可用。
    let listen_addr = format!("{}:{}", cfg.bind_addr, cfg.http_port);
    let listener = match TcpListener::bind(&listen_addr) {
        Ok(listener) => listener,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if existing_landrop_instance(&cfg.bind_addr, cfg.http_port) {
                let url = format!("http://127.0.0.1:{}/", cfg.http_port);
                log_line(&format!(
                    "端口 {} 已被已有 LanDrop 实例占用，复用并打开窗口",
                    cfg.http_port
                ));
                emit(&format!(
                    "[landrop] 检测到本机已有 LanDrop 实例在运行（{url}），已复用该实例并打开窗口。\n"
                ));
                if cfg.open_window {
                    launch_app_window(cfg.http_port, &cfg.cache_dir);
                }
                return Ok(());
            }
            log_line(&format!("无法监听 {listen_addr}: {e}（被其它程序占用）"));
            return Err(format!(
                "无法监听 {listen_addr}: {e}（端口可能被其它程序占用，请用 --port 指定其它端口）"
            ));
        }
        Err(e) => {
            log_line(&format!("无法监听 {listen_addr}: {e}"));
            return Err(format!(
                "无法监听 {listen_addr}: {e}（端口可能被占用，请用 --port 指定其它端口）"
            ));
        }
    };

    let shutdown = Arc::new(AtomicBool::new(false));

    // 2. 组装共享状态
    let storage = Arc::new(Storage::new(
        cfg.download_dir.clone(),
        cfg.cache_dir.clone(),
        cfg.max_messages,
        cfg.max_file_bytes,
    ));
    let live = Arc::new(LiveSettings::new(&cfg));
    let discovery = Arc::new(DiscoveryService::new(cfg.clone()));
    let clipboard = Arc::new(ClipboardBridge::new(
        Arc::new(SystemClipboard::new()),
        cfg.auto_clipboard_sync,
        cfg.max_clipboard_bytes,
    ));
    let events = Arc::new(EventHub::new());
    let transfers = Arc::new(TransferTracker::new(Arc::clone(&events)));

    let state = Arc::new(AppState {
        config: cfg.clone(),
        storage,
        discovery: Arc::clone(&discovery),
        clipboard,
        events: Arc::clone(&events),
        live,
        transfers,
        plane: None,
        guard: None,
    });

    // 3. 启动 UDP 发现（默认关闭：隐私模式不广播、不监听，仅手动添加设备；--discover 可显式启用）
    let mut discovery_handles = Vec::new();
    if cfg.discovery {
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
    } else {
        log_line("UDP 自动发现已关闭（隐私模式：不广播、不监听）");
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

    // 5.0 节点在线状态探测线程：隐私模式不广播也能及时发现对方下线/重新上线
    let presence_handle = spawn_peer_monitor(Arc::clone(&state), Arc::clone(&shutdown));

    log_line("HTTP/SSE 服务已启动，信号与剪贴板线程已就绪");

    // 5.1 系统托盘图标（Windows）：窗口被关闭或页面卡住时，仍可从托盘重新打开窗口 / 退出程序。
    //     先创建托盘再打开窗口，保证窗口启动期间用户也能操作托盘。
    let tray_handle = if tray_wanted {
        let state_for_window = Arc::clone(&state);
        let open_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            launch_app_window(
                state_for_window.config.http_port,
                &state_for_window.storage.cache_dir(),
            )
        });
        match tray::start(cfg.http_port, open_cb) {
            Ok(handle) => {
                log_line(&format!(
                    "托盘图标线程已启动（通知区域图标：{}）",
                    if tray::icon_added() { "已显示" } else { "等待资源管理器" }
                ));
                Some(handle)
            }
            Err(e) => {
                emit_err(&format!("[landrop] 警告: 系统托盘不可用: {e}\n"));
                log_line(&format!("系统托盘不可用: {e}"));
                None
            }
        }
    } else {
        None
    };
    let tray_active = tray_handle.is_some();

    emit(&banner_text(
        &cfg,
        cfg.discovery,
        discovery_handles.len() == 2,
        tray_active,
    ));

    // 5.2 自动打开桌面聊天窗口（独立应用窗口，无地址栏；--no-window 可关闭）
    if cfg.open_window {
        log_line("准备打开桌面聊天窗口");
        launch_app_window(cfg.http_port, &cfg.cache_dir);
    }

    // 6. 主线程等待退出信号（Ctrl+C / 关闭控制台窗口 / 界面「退出程序」/ 托盘菜单「退出」）
    while !shutdown.load(Ordering::Relaxed)
        && !shutdown_signal::requested()
        && !runtime::shutdown_requested()
    {
        thread::sleep(Duration::from_millis(200));
    }
    shutdown.store(true, Ordering::Relaxed);
    log_line("收到退出请求，开始优雅退出");

    // 7. 彻底退出：
    //    a) 先通知在线设备本机离线（对方界面立即变灰，不用等探测超时）
    //    b) 关闭本进程启动的桌面聊天窗口（Edge/Chrome 应用模式）
    //    c) 移除托盘图标并等待后台线程收尾
    notify_peers_offline(&state);
    close_app_windows();
    if let Some(handle) = tray_handle {
        handle.stop();
    }
    let _ = presence_handle.join();
    let _ = http_handle.join();
    let _ = clip_handle.join();
    for h in discovery_handles {
        let _ = h.join();
    }
    log_line("已停止。");
    emit("\n[landrop] 已停止。\n");
    Ok(())
}

/// 节点在线状态监控线程：每 `PEER_PROBE_INTERVAL` 并行探测所有已知节点，
/// 在线状态变化时更新设备表并推送 SSE（`peer_update` + `peers`），让界面实时刷新。
pub(crate) fn spawn_peer_monitor(state: Arc<AppState>, shutdown: Arc<AtomicBool>) -> thread::JoinHandle<()> {
    thread::Builder::new()
        .name("landrop-presence".to_string())
        .spawn(move || {
            let step = Duration::from_millis(250);
            let steps = (PEER_PROBE_INTERVAL.as_millis() / step.as_millis()).max(1) as usize;
            while !shutdown.load(Ordering::Relaxed) {
                for _ in 0..steps {
                    if shutdown.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(step);
                }
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                probe_all_peers(&state);
            }
        })
        .expect("failed to spawn peer monitor thread")
}

fn probe_all_peers(state: &Arc<AppState>) {
    if let Some(plane) = &state.plane {
        plane.probe_all();
        return;
    }
    let peers = state.discovery.list_peers();
    if peers.is_empty() {
        return;
    }
    let (tx, rx) = mpsc::channel::<(String, bool)>();
    let total = peers.len();
    for peer in peers {
        let tx = tx.clone();
        let id = peer.device_id.clone();
        let ip = peer.ip.clone();
        let port = peer.http_port;
        let _ = thread::Builder::new()
            .name("landrop-probe".to_string())
            .spawn(move || {
                let alive = transfer::probe_peer_alive(&ip, port);
                let _ = tx.send((id, alive));
            });
    }
    drop(tx);
    let deadline = Instant::now() + PEER_PROBE_ROUND_TIMEOUT;
    for _ in 0..total {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok((id, alive)) = rx.recv_timeout(left) else {
            break;
        };
        if state.discovery.set_peer_online(&id, alive) {
            if let Some(peer) = state.discovery.find_peer(&id) {
                log_line(&format!(
                    "设备 {}（{}）状态变为{}",
                    peer.name,
                    peer.device_id,
                    if alive { "在线" } else { "离线" }
                ));
            }
            if let Some(peer) = state.discovery.find_peer(&id) {
                state
                    .events
                    .publish(SseEvent::new("peer_update", peer.to_json()));
            }
            let items: Vec<String> = state
                .discovery
                .list_peers()
                .iter()
                .map(|p| p.to_json())
                .collect();
            state
                .events
                .publish(SseEvent::new("peers", format!("[{}]", items.join(","))));
        }
    }
}

/// 退出前逐个通知当前在线设备「我离线了」；短超时，避免对端已关机时拖慢退出。
pub(crate) fn notify_peers_offline(state: &AppState) {
    if let Some(plane) = &state.plane {
        plane.notify_all_offline();
        return;
    }
    let peers = state.discovery.online_peers();
    if peers.is_empty() {
        return;
    }
    let token = if state.config.requires_auth() {
        Some(state.config.pin.clone())
    } else {
        None
    };
    let mut notified = 0usize;
    for peer in &peers {
        if transfer::notify_peer_offline(peer, &state.config.device_id, token.as_deref()).is_ok() {
            notified += 1;
        }
    }
    log_line(&format!(
        "已通知 {notified}/{} 台在线设备本机离线",
        peers.len()
    ));
}

/// 记录由本进程启动的桌面窗口进程 PID（供退出时统一关闭）。
fn record_app_window(pid: u32) {
    let mut guard = APP_WINDOW_PIDS.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 16 {
        guard.remove(0);
    }
    if !guard.contains(&pid) {
        guard.push(pid);
    }
}

/// 关闭本进程启动的全部桌面聊天窗口（Edge/Chrome 应用模式）。
/// 只按记录的 PID 及其子进程树结束，不影响用户其它浏览器窗口。
pub(crate) fn close_app_windows() {
    let pids: Vec<u32> = {
        let mut guard = APP_WINDOW_PIDS.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    if pids.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        for pid in &pids {
            let status = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let _ = status;
        }
        log_line(&format!("已关闭桌面窗口进程（{} 个）", pids.len()));
    }
    #[cfg(not(windows))]
    {
        let _ = pids;
    }
}

/// 剪贴板监听线程：本机复制 → 记录历史 + SSE 通知 → 推送到全部在线节点。
pub(crate) fn spawn_clipboard_watcher(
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
                    from_name: state.live.device_name(),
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
                let peers = match &state.plane {
                    Some(plane) => plane.online_peers(),
                    None => state.discovery.online_peers(),
                };
                if peers.is_empty() {
                    continue;
                }
                let from_id = state.config.device_id.clone();
                let from_name = state.live.device_name();
                // 防御：哈希必须与内容一致（poll_local_change 已保证，此处仅作编译期约束提示）
                let _ = &hash;
                let _ = sha256_hex(text.as_bytes());
                let state_for_push = Arc::clone(&state);
                thread::spawn(move || {
                    for peer in peers {
                        let _ = crate::server::deliver_clipboard_to_peer(
                            &state_for_push,
                            &peer,
                            &text,
                            &from_id,
                            &from_name,
                            &hash,
                            false, // 自动同步：对方未开启自动同步时会直接忽略
                        );
                    }
                });
            }
        })
        .expect("failed to spawn clipboard watcher thread")
}

/// 启动桌面聊天窗口：优先用 Edge / Chrome 的 `--app` 应用模式（没有地址栏、独立任务栏图标），
/// 使用缓存目录下的独立 profile（`<cache_dir>/ui-profile`），未找到 Chromium 内核浏览器时回退到默认浏览器。
///
/// 资源优化：关闭后台联网、组件更新、同步、扩展、后台驻留，并把 HTTP 磁盘缓存限制在 50 MB，
/// 显著降低浏览器的内存、CPU 与磁盘占用（对纯本机页面无任何功能影响）。
pub(crate) fn launch_app_window(port: u16, cache_dir: &Path) {
    let url = format!("http://127.0.0.1:{port}/");
    launch_app_window_url(&url, cache_dir);
}

/// 打开指定 URL 的桌面应用窗口（纯享版会附带一次性启动令牌参数）。
pub(crate) fn launch_app_window_url(url: &str, cache_dir: &Path) {
    let url = url.to_string();

    #[cfg(windows)]
    {
        match find_chromium_browser() {
            Some(browser) => {
                let profile_dir = cache_dir.join("ui-profile");
                let _ = std::fs::create_dir_all(&profile_dir);
                let mut cmd = std::process::Command::new(&browser);
                cmd.arg(format!("--app={url}"))
                    .arg(format!("--user-data-dir={}", profile_dir.display()))
                    .arg("--window-size=1140,760")
                    .arg("--no-first-run")
                    .arg("--no-default-browser-check")
                    .arg("--disable-background-networking")
                    .arg("--disable-component-update")
                    .arg("--disable-default-apps")
                    .arg("--disable-sync")
                    .arg("--disable-extensions")
                    .arg("--disable-background-mode")
                    .arg("--disk-cache-size=52428800")
                    .arg("--disable-features=Translate")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                match cmd.spawn() {
                    Ok(child) => {
                        record_app_window(child.id());
                        // 日志中对查询参数脱敏：纯享版窗口 URL 含一次性启动令牌，不应落盘
                        let logged_url = match url.split_once('?') {
                            Some((base, _)) => format!("{base}?…"),
                            None => url.clone(),
                        };
                        log_line(&format!(
                            "已启动桌面窗口（{logged_url}，浏览器：{}，PID {}）",
                            browser.display(),
                            child.id()
                        ));
                        return;
                    }
                    Err(e) => {
                        log_line(&format!("桌面窗口启动失败（{}）: {e}", browser.display()));
                        emit_err(&format!(
                            "[landrop] 打开桌面窗口失败（{}），回退到默认浏览器: {e}\n",
                            browser.display()
                        ));
                    }
                }
            }
            None => {
                log_line("未找到 Edge/Chrome，回退默认浏览器");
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

fn banner_text(cfg: &AppConfig, discovery_enabled: bool, discovery_ok: bool, tray_active: bool) -> String {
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
            "开启（本机复制会自动推送给已连接设备，并自动写入对方剪贴板）"
        } else {
            "关闭（默认：不读取本机剪贴板、不自动写入剪贴板；可在页面手动点击推送）"
        }
    ));
    out.push_str(&format!(
        "  自动发现   : {}\n",
        if !discovery_enabled {
            "已关闭（隐私模式：不广播本机信息、不监听；请在窗口右上角 + 手动添加对方 IP:端口）"
        } else if discovery_ok {
            "UDP 广播已启用（--discover）"
        } else {
            "已启用但启动失败（请手动添加对方 IP:端口）"
        }
    ));
    out.push_str(&format!("  接收目录   : {}\n", cfg.download_dir.display()));
    out.push_str(&format!("  缓存目录   : {}（窗口配置与上传临时文件，可在界面设置里清理）\n", cfg.cache_dir.display()));
    out.push_str(&format!("  数据目录   : {}\n", cfg.data_dir.display()));
    out.push_str("------------------------------------------------------------\n");
    if cfg.open_window {
        out.push_str("  已自动打开桌面聊天窗口（QQ 风格界面）；也可用浏览器打开上面的地址。\n");
    } else {
        out.push_str("  已指定 --no-window：请用浏览器打开上面的地址。\n");
    }
    out.push_str("  同局域网其它设备无需安装，浏览器打开 http://<本机IP>:端口 即可互传。\n");
    if tray_active {
        out.push_str("  系统托盘   : 已显示 LanDrop 图标（单击打开窗口，右键菜单可「退出 LanDrop」）\n");
    }
    out.push_str("  按 Ctrl+C、界面「退出」按钮或托盘菜单「退出」均可彻底退出（关闭窗口与托盘图标并通知对方离线）。\n");
    out.push_str("============================================================\n");
    out
}

/// Windows 控制台关闭/Ctrl+C 信号处理（纯 std + kernel32 FFI，无需额外依赖）。
pub(crate) mod shutdown_signal {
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
        let text = banner_text(&cfg, cfg.discovery, true, false);
        assert!(text.contains("设备名称"));
        assert!(text.contains("已自动打开桌面聊天窗口"));
        assert!(text.contains("退出"));
        assert!(text.contains("隐私模式"));
        assert!(text.contains("剪贴板同步 : 关闭"));
        assert!(text.contains("缓存目录"));
        assert!(!text.contains("系统托盘"));

        let with_tray = banner_text(&cfg, cfg.discovery, true, true);
        assert!(with_tray.contains("系统托盘"));

        let discover = AppConfig { discovery: true, ..AppConfig::default() };
        let text2 = banner_text(&discover, discover.discovery, true, false);
        assert!(text2.contains("UDP 广播已启用"));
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
