//! LanDrop 纯享版无控制台入口（`landropw-pro.exe`，需 `--features private`）。
//! Windows GUI 子系统：双击直接弹出桌面窗口，不出现黑窗。

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    landrop::private::start_gui();
}
