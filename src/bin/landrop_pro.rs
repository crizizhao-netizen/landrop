//! LanDrop 纯享版控制台入口（`landrop-pro.exe`，需 `--features private`）。
//! 仅桌面端：主密码登录、设备配对、端到端加密，不提供浏览器访问。

use std::process::ExitCode;

fn main() -> ExitCode {
    landrop::private::start_cli()
}
