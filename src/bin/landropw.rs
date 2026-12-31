//! LanDrop 无控制台入口（`landropw.exe`）。
//!
//! 以 Windows GUI 子系统编译：双击启动不会出现黑色命令窗口，直接弹出聊天窗口；
//! 启动失败时用系统消息框提示。退出方式：聊天界面左上角「退出」按钮（或任务管理器）。
//! 与 `landrop.exe` 共用 `landrop::app` 的全部逻辑与参数、配置。

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    landrop::app::start_gui();
}
