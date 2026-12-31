//! 进程级运行时控制：跨模块共享的退出请求标志。
//!
//! 由 HTTP 接口 `POST /api/shutdown`（仅接受本机回环地址请求）置位，
//! `app::run` 的主循环轮询该标志后执行优雅退出。

use std::sync::atomic::{AtomicBool, Ordering};

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// 请求优雅退出（幂等）。
pub fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// 是否已收到退出请求。
pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::Relaxed)
}

/// 复位退出请求（测试里避免同进程内多个用例相互影响）。
pub fn reset_shutdown() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}
