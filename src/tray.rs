//! Windows 系统托盘图标（纯 std + Win32 FFI，零第三方依赖）。
//!
//! 为 `landropw.exe`（以及显式开启托盘的 `landrop.exe`）提供：
//! - 任务栏通知区域的 LanDrop 图标：左键单击/双击打开聊天窗口，右键菜单「打开主界面 / 退出 LanDrop」；
//! - 即使聊天窗口被关闭、浏览器异常或页面卡住，也能通过托盘菜单退出进程，不再只能任务管理器强杀；
//! - 单实例唤起：`signal_existing_show(port)` 通过查找托盘隐藏窗口并投递消息，让已有实例重新打开窗口，
//!   新进程随即以退出码 0 结束。
//!
//! 托盘逻辑运行在独立的 UI 线程（自带消息泵），与 HTTP / 剪贴板等后台线程互不阻塞。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 托盘窗口类名（`FindWindowW` 以「类名 + 带端口的窗口标题」定位同一实例）。
const TRAY_CLASS: &str = "LanDropTrayWindowClass";
/// 托盘隐藏窗口标题前缀；完整标题为 `LanDropTrayWindow:<port>`。
const TRAY_TITLE_PREFIX: &str = "LanDropTrayWindow:";
const TRAY_TOOLTIP: &str = "LanDrop 局域网快传（单击打开窗口，右键菜单可退出）";
const TRAY_ICON_ID: u32 = 1;

const WM_CLOSE: u32 = 0x0010;
const WM_DESTROY: u32 = 0x0002;
const WM_APP: u32 = 0x8000;
/// 托盘图标鼠标/键盘回调消息。
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
/// 请求已有实例重新打开主窗口（由第二个进程 `PostMessageW` 投递）。
const WM_TRAY_SHOW: u32 = WM_APP + 2;

const NIM_ADD: u32 = 0x0000;
const NIM_DELETE: u32 = 0x0002;
const NIF_MESSAGE: u32 = 0x0001;
const NIF_ICON: u32 = 0x0002;
const NIF_TIP: u32 = 0x0004;

const MF_STRING: u32 = 0x0000;
const MF_SEPARATOR: u32 = 0x0800;
const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_NONOTIFY: u32 = 0x0080;
const TPM_RETURNCMD: u32 = 0x0100;

const CMD_OPEN: i32 = 1;
const CMD_EXIT: i32 = 2;

/// 托盘当前隐藏窗口句柄（0 表示未创建）。
static HWND: AtomicUsize = AtomicUsize::new(0);
/// 托盘图标句柄（退出时销毁）。
static ICON: AtomicUsize = AtomicUsize::new(0);
/// `RegisterWindowMessageW("TaskbarCreated")` 返回值：资源管理器重启后重建图标。
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
/// 桌面窗口启动回调（由 app 层注入，避免模块循环依赖）。
static OPEN_CB: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
/// 托盘图标是否已成功加入通知区域（供日志/诊断）。
static ICON_ADDED: AtomicBool = AtomicBool::new(false);

/// 托盘句柄：`stop()` 投递 `WM_CLOSE` 并等待托盘线程退出（会移除图标、销毁隐藏窗口）。
pub struct TrayHandle {
    thread: Option<JoinHandle<()>>,
}

impl TrayHandle {
    /// 停止托盘线程（幂等）。
    pub fn stop(mut self) {
        if let Some(handle) = self.thread.take() {
            post_close();
            let _ = handle.join();
        }
    }
}

/// 托盘图标是否已出现在通知区域。
pub fn icon_added() -> bool {
    ICON_ADDED.load(Ordering::Relaxed)
}

/// 启动系统托盘图标线程；`open_window` 在用户点击托盘图标时被调用（打开聊天窗口）。
///
/// 返回后托盘窗口已创建完成，可以立即用 [`signal_existing_show`] 定位到它。
#[cfg(windows)]
pub fn start(port: u16, open_window: Arc<dyn Fn() + Send + Sync>) -> Result<TrayHandle, String> {
    *OPEN_CB.lock().unwrap_or_else(|e| e.into_inner()) = Some(open_window);
    let handle = thread::Builder::new()
        .name("landrop-tray".to_string())
        .spawn(move || run_tray(port))
        .map_err(|e| format!("无法创建托盘线程: {e}"))?;

    let deadline = Instant::now() + Duration::from_millis(3000);
    loop {
        if HWND.load(Ordering::SeqCst) != 0 {
            return Ok(TrayHandle {
                thread: Some(handle),
            });
        }
        if Instant::now() >= deadline {
            return Err("托盘窗口初始化超时".to_string());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// 启动系统托盘图标线程（非 Windows 平台为空实现）。
#[cfg(not(windows))]
pub fn start(port: u16, open_window: Arc<dyn Fn() + Send + Sync>) -> Result<TrayHandle, String> {
    let _ = (port, open_window);
    Err("only supported on Windows".to_string())
}

/// 通知同一端口上已运行的托盘实例重新打开主窗口；找到并投递成功返回 `true`。
///
/// 第二个进程只需调用本函数后退出，真正的窗口创建由已有实例完成，避免重复占用端口与
/// 多个浏览器窗口同时指向同一服务。
#[cfg(windows)]
pub fn signal_existing_show(port: u16) -> bool {
    use win::{FindWindowW, PostMessageW};
    let class_w = wide(TRAY_CLASS);
    let title = tray_window_title(port);
    let title_w = wide(&title);
    let hwnd = unsafe { FindWindowW(class_w.as_ptr(), title_w.as_ptr()) };
    if hwnd == 0 {
        return false;
    }
    unsafe {
        PostMessageW(hwnd, WM_TRAY_SHOW, 0, 0) != 0
    }
}

#[cfg(not(windows))]
pub fn signal_existing_show(port: u16) -> bool {
    let _ = port;
    false
}

/// 停止当前托盘线程（由 [`TrayHandle::stop`] 内部调用）。
#[cfg(windows)]
fn post_close() {
    use win::PostMessageW;
    let hwnd = HWND.load(Ordering::SeqCst) as isize;
    if hwnd != 0 {
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
}

#[cfg(not(windows))]
fn post_close() {}

fn tray_window_title(port: u16) -> String {
    format!("{TRAY_TITLE_PREFIX}{port}")
}

/// 触发「打开主界面」回调（在锁外执行，避免回调里再碰托盘状态导致死锁）。
fn trigger_open() {
    let cb = OPEN_CB
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    if let Some(cb) = cb {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb()));
    }
}

#[cfg(windows)]
mod win {
    use core::ffi::c_void;

    pub type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

    #[repr(C)]
    pub struct WndClassExW {
        pub cb_size: u32,
        pub style: u32,
        pub lpfn_wnd_proc: Option<WndProc>,
        pub cb_cls_extra: i32,
        pub cb_wnd_extra: i32,
        pub h_instance: isize,
        pub h_icon: isize,
        pub h_cursor: isize,
        pub hbr_background: isize,
        pub lpsz_menu_name: *const u16,
        pub lpsz_class_name: *const u16,
        pub h_icon_sm: isize,
    }

    #[repr(C)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[repr(C)]
    pub struct Msg {
        pub hwnd: isize,
        pub message: u32,
        pub w_param: usize,
        pub l_param: isize,
        pub time: u32,
        pub pt: Point,
    }

    #[repr(C)]
    pub struct Guid {
        pub data1: u32,
        pub data2: u16,
        pub data3: u16,
        pub data4: [u8; 8],
    }

    #[repr(C)]
    pub struct NotifyIconDataW {
        pub cb_size: u32,
        pub h_wnd: isize,
        pub u_id: u32,
        pub u_flags: u32,
        pub u_callback_message: u32,
        pub h_icon: isize,
        pub sz_tip: [u16; 128],
        pub dw_state: u32,
        pub dw_state_mask: u32,
        pub sz_info: [u16; 256],
        pub u_timeout_or_version: u32,
        pub sz_info_title: [u16; 64],
        pub dw_info_flags: u32,
        pub guid_item: Guid,
        pub h_balloon_icon: isize,
    }

    #[repr(C)]
    pub struct IconInfo {
        pub f_icon: i32,
        pub x_hotspot: u32,
        pub y_hotspot: u32,
        pub hbm_mask: isize,
        pub hbm_color: isize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetModuleHandleW(lp_module_name: *const u16) -> isize;
    }

    #[link(name = "user32")]
    extern "system" {
        pub fn RegisterClassExW(lp_wnd_class: *const WndClassExW) -> u16;
        #[allow(clippy::too_many_arguments)]
        pub fn CreateWindowExW(
            dw_ex_style: u32,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: u32,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: isize,
            h_menu: isize,
            h_instance: isize,
            lp_param: *mut c_void,
        ) -> isize;
        pub fn DefWindowProcW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        pub fn DestroyWindow(h_wnd: isize) -> i32;
        pub fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: isize,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        pub fn TranslateMessage(lp_msg: *const Msg) -> i32;
        pub fn DispatchMessageW(lp_msg: *const Msg) -> isize;
        pub fn PostQuitMessage(exit_code: i32);
        pub fn PostMessageW(h_wnd: isize, msg: u32, w_param: usize, l_param: isize) -> i32;
        pub fn FindWindowW(lp_class_name: *const u16, lp_window_name: *const u16) -> isize;
        pub fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
        pub fn CreatePopupMenu() -> isize;
        pub fn AppendMenuW(h_menu: isize, u_flags: u32, u_id_new_item: usize, lp_new_item: *const u16) -> i32;
        pub fn SetMenuDefaultItem(h_menu: isize, u_item: u32, f_by_pos: u32) -> i32;
        pub fn TrackPopupMenu(
            h_menu: isize,
            u_flags: u32,
            x: i32,
            y: i32,
            n_reserved: i32,
            h_wnd: isize,
            prc_rect: *const c_void,
        ) -> i32;
        pub fn DestroyMenu(h_menu: isize) -> i32;
        pub fn SetForegroundWindow(h_wnd: isize) -> i32;
        pub fn GetCursorPos(lp_point: *mut Point) -> i32;
        pub fn LoadIconW(h_instance: isize, lp_icon_name: *const u16) -> isize;
        pub fn DestroyIcon(h_icon: isize) -> i32;
        pub fn CreateIconIndirect(picon_info: *const IconInfo) -> isize;
    }

    #[link(name = "shell32")]
    extern "system" {
        pub fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        pub fn CreateBitmap(
            n_width: i32,
            n_height: i32,
            c_planes: u32,
            c_bits_per_pel: u32,
            lpv_bits: *const c_void,
        ) -> isize;
        pub fn DeleteObject(h_object: isize) -> i32;
    }
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn run_tray(port: u16) {
    use win::*;

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_w = wide(TRAY_CLASS);
        let title = tray_window_title(port);
        let title_w = wide(&title);

        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: Some(wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinstance,
            h_icon: 0,
            h_cursor: 0,
            hbr_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class_w.as_ptr(),
            h_icon_sm: 0,
        };
        // 同一进程重复注册会失败（ERROR_CLASS_ALREADY_EXISTS），忽略即可。
        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_w.as_ptr(),
            title_w.as_ptr(),
            0, // 无样式：隐藏的顶层窗口，仅用于接收托盘消息
            0,
            0,
            0,
            0,
            0,
            0,
            hinstance,
            std::ptr::null_mut(),
        );
        if hwnd == 0 {
            return;
        }
        HWND.store(hwnd as usize, Ordering::SeqCst);

        // 自定义托盘图标：蓝底圆角 + 白色箭头（与网页 favicon 同一造型），失败时退回系统图标。
        let icon = create_tray_icon().unwrap_or_else(|| LoadIconW(0, 32512usize as *const u16));
        ICON.store(icon as usize, Ordering::SeqCst);

        let tb_name = wide("TaskbarCreated");
        TASKBAR_CREATED.store(RegisterWindowMessageW(tb_name.as_ptr()), Ordering::SeqCst);

        // 通知区域可能由资源管理器稍后启动，失败时短暂重试（不阻塞 start 返回）。
        for _ in 0..6 {
            if notify_add(hwnd, icon) {
                break;
            }
            thread::sleep(Duration::from_millis(400));
        }

        let mut msg: Msg = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        notify_delete(hwnd);
        let icon = ICON.swap(0, Ordering::SeqCst) as isize;
        if icon != 0 {
            DestroyIcon(icon);
        }
        HWND.store(0, Ordering::SeqCst);
    }
}

#[cfg(windows)]
fn fill_tip(tip: &mut [u16; 128], text: &str) {
    tip.fill(0);
    let encoded: Vec<u16> = text.encode_utf16().collect();
    let n = encoded.len().min(tip.len() - 1);
    tip[..n].copy_from_slice(&encoded[..n]);
}

#[cfg(windows)]
fn notify_add(hwnd: isize, icon: isize) -> bool {
    use win::*;
    unsafe {
        let mut nid: NotifyIconDataW = std::mem::zeroed();
        nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        nid.h_wnd = hwnd;
        nid.u_id = TRAY_ICON_ID;
        nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.u_callback_message = WM_TRAY_CALLBACK;
        nid.h_icon = icon;
        fill_tip(&mut nid.sz_tip, TRAY_TOOLTIP);
        let ok = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
        if ok {
            ICON_ADDED.store(true, Ordering::SeqCst);
        }
        ok
    }
}

#[cfg(windows)]
fn notify_delete(hwnd: isize) {
    use win::*;
    unsafe {
        let mut nid: NotifyIconDataW = std::mem::zeroed();
        nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        nid.h_wnd = hwnd;
        nid.u_id = TRAY_ICON_ID;
        Shell_NotifyIconW(NIM_DELETE, &nid);
        ICON_ADDED.store(false, Ordering::SeqCst);
    }
}

/// 右键菜单：打开主界面 / 退出 LanDrop。
#[cfg(windows)]
fn show_menu(hwnd: isize) {
    use win::*;
    unsafe {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let open_label = wide("打开主界面");
        let exit_label = wide("退出 LanDrop");
        AppendMenuW(menu, MF_STRING, CMD_OPEN as usize, open_label.as_ptr());
        SetMenuDefaultItem(menu, CMD_OPEN as u32, 0);
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, exit_label.as_ptr());

        let mut pt = Point { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        // 微软 KB135788：菜单关闭后投递一次空消息，避免菜单残留。
        PostMessageW(hwnd, 0, 0, 0);
        DestroyMenu(menu);

        match cmd {
            CMD_OPEN => trigger_open(),
            CMD_EXIT => crate::runtime::request_shutdown(),
            _ => {}
        }
    }
}

#[cfg(windows)]
unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize {
    use win::*;
    match msg {
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            notify_delete(hwnd);
            PostQuitMessage(0);
            0
        }
        WM_TRAY_CALLBACK => {
            let ev = (l_param as u32) & 0xFFFF;
            match ev {
                // WM_LBUTTONUP | WM_LBUTTONDBLCLK
                0x0202 | 0x0203 => trigger_open(),
                // WM_RBUTTONUP | WM_CONTEXTMENU
                0x0205 | 0x007B => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_TRAY_SHOW => {
            trigger_open();
            0
        }
        m if m != 0 && m == TASKBAR_CREATED.load(Ordering::SeqCst) => {
            // 资源管理器重启后重新加入图标（TaskbarCreated 广播）。
            let icon = ICON.load(Ordering::SeqCst) as isize;
            if icon != 0 {
                notify_add(hwnd, icon);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

/// 生成 32×32 托盘图标像素（预乘 Alpha 的 RGBA），造型与网页 favicon 一致：
/// 蓝色渐变圆角方块 + 白色右上箭头。
fn render_icon_rgba(size: usize) -> Vec<[u8; 4]> {
    let s = size as f32;
    let half = s / 2.0;
    let radius = 0.28 * s;
    // 箭头线段（单位：32 网格）：斜杆 + 箭头横边 + 箭头竖边
    let segments: [((f32, f32), (f32, f32)); 3] = [
        ((9.5, 20.5), (20.5, 11.5)),
        ((13.0, 11.5), (20.5, 11.5)),
        ((20.5, 11.5), (20.5, 19.0)),
    ];
    let stroke_half = 1.3; // 32 网格单位
    let unit_per_px = 32.0 / s;

    let mut out = Vec::with_capacity(size * size);
    for y in 0..size {
        for x in 0..size {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;

            // 圆角矩形有向距离场 → 覆盖率
            let qx = (px - half).abs() - (half - radius);
            let qy = (py - half).abs() - (half - radius);
            let ox = qx.max(0.0);
            let oy = qy.max(0.0);
            let dist = (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius;
            let rect_a = (0.5 - dist).clamp(0.0, 1.0);
            if rect_a <= 0.0 {
                out.push([0, 0, 0, 0]);
                continue;
            }

            // 蓝色渐变底（#4f8dff → #2f6bff）
            let t = ((px + py) / (2.0 * s)).clamp(0.0, 1.0);
            let mut r = 79.0 + (47.0 - 79.0) * t;
            let mut g = 141.0 + (107.0 - 141.0) * t;
            let mut b = 255.0;

            // 箭头笔画覆盖率（在 32 网格坐标系中计算到线段的距离）
            let ux = px * unit_per_px;
            let uy = py * unit_per_px;
            let mut arrow = 0.0f32;
            for ((ax, ay), (bx, by)) in segments {
                let dx = bx - ax;
                let dy = by - ay;
                let len2 = dx * dx + dy * dy;
                let proj = (((ux - ax) * dx + (uy - ay) * dy) / len2).clamp(0.0, 1.0);
                let cx = ax + dx * proj;
                let cy = ay + dy * proj;
                let d = ((ux - cx).powi(2) + (uy - cy).powi(2)).sqrt();
                let cov = ((stroke_half - d) / unit_per_px + 0.5).clamp(0.0, 1.0);
                if cov > arrow {
                    arrow = cov;
                }
            }
            arrow *= rect_a;

            r += (255.0 - r) * arrow;
            g += (255.0 - g) * arrow;
            b += (255.0 - b) * arrow;

            // 预乘 Alpha（图标位图由 AlphaBlend 合成）
            out.push([
                (r * rect_a).round() as u8,
                (g * rect_a).round() as u8,
                (b * rect_a).round() as u8,
                (rect_a * 255.0).round() as u8,
            ]);
        }
    }
    out
}

/// 用内存位图创建 HICON（32×32，32bpp 颜色位图 + 全 0 掩码位图）。
#[cfg(windows)]
fn create_tray_icon() -> Option<isize> {
    use win::*;
    let size = 32usize;
    let rgba = render_icon_rgba(size);
    let mut bgra = Vec::with_capacity(size * size * 4);
    for p in &rgba {
        bgra.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
    }
    unsafe {
        let color = CreateBitmap(
            size as i32,
            size as i32,
            1,
            32,
            bgra.as_ptr() as *const core::ffi::c_void,
        );
        if color == 0 {
            return None;
        }
        // 单色掩码：每行按 16 位对齐，全 0 表示不透明（透明度由颜色位图的 Alpha 通道决定）
        let stride = ((size + 15) / 16) * 2;
        let mask_bits = vec![0u8; stride * size];
        let mask = CreateBitmap(
            size as i32,
            size as i32,
            1,
            1,
            mask_bits.as_ptr() as *const core::ffi::c_void,
        );
        if mask == 0 {
            DeleteObject(color);
            return None;
        }
        let info = IconInfo {
            f_icon: 1,
            x_hotspot: 0,
            y_hotspot: 0,
            hbm_mask: mask,
            hbm_color: color,
        };
        let icon = CreateIconIndirect(&info);
        DeleteObject(color);
        DeleteObject(mask);
        if icon == 0 {
            None
        } else {
            Some(icon)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_title_includes_port() {
        assert_eq!(tray_window_title(18080), "LanDropTrayWindow:18080");
        assert_ne!(tray_window_title(18080), tray_window_title(18090));
    }

    #[test]
    fn icon_pixels_have_expected_shape() {
        let px = render_icon_rgba(32);
        assert_eq!(px.len(), 32 * 32);
        // 四角全透明，中心不透明
        assert_eq!(px[0][3], 0);
        assert_eq!(px[31][3], 0);
        assert_eq!(px[32 * 31][3], 0);
        let center = px[16 * 32 + 16];
        assert!(center[3] > 200, "center should be opaque: {center:?}");
        // 圆角内、箭头外的区域应为蓝色（B 分量最高）
        let sample = px[26 * 32 + 8];
        assert!(sample[3] > 200, "sample {sample:?}");
        assert!(sample[2] > sample[0] && sample[2] > sample[1], "expected blue pixel: {sample:?}");
    }

    #[test]
    fn signal_existing_show_returns_false_when_no_tray_window() {
        assert!(!signal_existing_show(6553));
    }
}
