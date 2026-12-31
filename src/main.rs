//! LanDrop 控制台入口（`landrop.exe`）。
//!
//! 保留控制台黑窗：便于查看启动信息、PIN 码与局域网地址，可用 Ctrl+C 停止服务。
//! 装配逻辑位于库内 `landrop::app`，与无黑窗入口 `landropw.exe` 共用同一份代码。

use std::process::ExitCode;

fn main() -> ExitCode {
    landrop::app::start_cli()
}
