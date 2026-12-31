//! LanDrop 局域网免登录剪贴板同步与文件快传工具 —— 库入口。
//!
//! 将各功能模块以 `lib` 目标导出，供二进制入口 `src/main.rs` 与集成测试
//! `tests/integration_tests.rs` 共同复用。

pub mod app;
pub mod clipboard;
pub mod config;
pub mod discovery;
pub mod protocol;
#[cfg(feature = "private")]
pub mod private;
pub mod runtime;
pub mod server;
pub mod settings;
pub mod storage;
pub mod transfer;
pub mod transfers;
pub mod tray;
pub mod web;
