//! 剪贴板同步引擎（纯 Rust std + Windows Win32 FFI + crate::protocol）。
//! 提供抽象后端 `ClipboardBackend`、系统实现 `SystemClipboard`、测试替身 `MockClipboard`
//! 以及带三重防回环机制的 `ClipboardBridge`。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::protocol::sha256_hex;

/// 远端写入后用于防回环的抑制窗口时长。
const SUPPRESS_WINDOW: Duration = Duration::from_millis(800);

/// 剪贴板访问后端抽象。
pub trait ClipboardBackend: Send + Sync {
    /// 获取剪贴板序列号，用于在内容未变化时跳过昂贵的读取操作。
    fn sequence(&self) -> u64;
    /// 读取当前剪贴板纯文本内容；若为空或非文本格式则返回 `Ok(None)`。
    fn read_text(&self) -> Result<Option<String>, String>;
    /// 将纯文本写入剪贴板。
    fn write_text(&self, text: &str) -> Result<(), String>;
}

/// 操作系统原生剪贴板实现。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClipboard;

impl SystemClipboard {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;
    use std::thread;
    use std::time::Duration;

    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    const OPEN_RETRY_COUNT: usize = 3;
    const OPEN_RETRY_DELAY: Duration = Duration::from_millis(15);

    #[link(name = "user32")]
    extern "system" {
        fn OpenClipboard(hwnd: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn GetClipboardSequenceNumber() -> u32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
    }

    /// RAII 守卫：确保每次成功 `OpenClipboard` 后必定调用 `CloseClipboard`。
    struct ClipboardGuard;

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    /// RAII 守卫：确保每次成功 `GlobalLock` 后必定调用 `GlobalUnlock`。
    struct GlobalLockGuard(*mut c_void);

    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.0);
            }
        }
    }

    fn open_clipboard_with_retry() -> Result<ClipboardGuard, String> {
        for attempt in 0..=OPEN_RETRY_COUNT {
            let ok = unsafe { OpenClipboard(std::ptr::null_mut()) };
            if ok != 0 {
                return Ok(ClipboardGuard);
            }
            if attempt < OPEN_RETRY_COUNT {
                thread::sleep(OPEN_RETRY_DELAY);
            }
        }
        Err("OpenClipboard failed after retries".to_string())
    }

    pub fn sequence() -> u64 {
        unsafe { GetClipboardSequenceNumber() as u64 }
    }

    pub fn read_text() -> Result<Option<String>, String> {
        let _guard = open_clipboard_with_retry()?;

        unsafe {
            if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                return Ok(None);
            }

            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return Ok(None);
            }

            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() {
                return Err("GlobalLock failed".to_string());
            }
            let _lock_guard = GlobalLockGuard(handle);

            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            Ok(Some(String::from_utf16_lossy(slice)))
        }
    }

    pub fn write_text(text: &str) -> Result<(), String> {
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        utf16.push(0);
        let byte_len = utf16
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .ok_or_else(|| "clipboard text byte length overflow".to_string())?;

        let _guard = open_clipboard_with_retry()?;

        unsafe {
            if EmptyClipboard() == 0 {
                return Err("EmptyClipboard failed".to_string());
            }

            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                return Err("GlobalAlloc failed".to_string());
            }

            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                let _ = GlobalFree(hmem);
                return Err("GlobalLock failed".to_string());
            }

            std::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
            let _ = GlobalUnlock(hmem);

            let result = SetClipboardData(CF_UNICODETEXT, hmem);
            if result.is_null() {
                let _ = GlobalFree(hmem);
                return Err("SetClipboardData failed".to_string());
            }
            // 成功交接给系统剪贴板后禁止 GlobalFree(hmem)。
        }

        Ok(())
    }
}

#[cfg(windows)]
impl ClipboardBackend for SystemClipboard {
    fn sequence(&self) -> u64 {
        win32::sequence()
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        win32::read_text()
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        win32::write_text(text)
    }
}

#[cfg(not(windows))]
impl ClipboardBackend for SystemClipboard {
    fn sequence(&self) -> u64 {
        0
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn write_text(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }
}

struct MockState {
    seq: u64,
    text: Option<String>,
}

/// 线程安全内存剪贴板实现，供单元测试和集成测试使用。
pub struct MockClipboard {
    state: Mutex<MockState>,
}

impl MockClipboard {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(MockState { seq: 0, text: None }),
        }
    }

    /// 模拟用户在本机执行复制操作（内容变化且序列号递增）。
    pub fn set_external(&self, text: impl Into<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.seq = st.seq.wrapping_add(1);
        st.text = Some(text.into());
    }

    /// 读取当前内存剪贴板文本快照（测试辅助）。
    pub fn current_text(&self) -> Option<String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.text.clone()
    }
}

impl Default for MockClipboard {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardBackend for MockClipboard {
    fn sequence(&self) -> u64 {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.seq
    }

    fn read_text(&self) -> Result<Option<String>, String> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        Ok(st.text.clone())
    }

    fn write_text(&self, text: &str) -> Result<(), String> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.seq = st.seq.wrapping_add(1);
        st.text = Some(text.to_string());
        Ok(())
    }
}

struct BridgeState {
    last_seq: u64,
    last_hash: String,
    suppress_until: Option<Instant>,
}

/// 带三重防回环机制（序列号检测 + 哈希去重 + 抑制窗口）的剪贴板同步桥。
pub struct ClipboardBridge {
    backend: Arc<dyn ClipboardBackend>,
    enabled: AtomicBool,
    max_bytes: usize,
    state: Mutex<BridgeState>,
}

impl ClipboardBridge {
    pub fn new(backend: Arc<dyn ClipboardBackend>, enabled: bool, max_bytes: usize) -> Self {
        let last_seq = backend.sequence();
        Self {
            backend,
            enabled: AtomicBool::new(enabled),
            max_bytes,
            state: Mutex::new(BridgeState {
                last_seq,
                last_hash: String::new(),
                suppress_until: None,
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn read_current(&self) -> Result<Option<String>, String> {
        self.backend.read_text()
    }

    /// 将远端接收到的剪贴板文本写入本机剪贴板。
    ///
    /// 返回 `Ok(true)` 表示已实际写入，`Ok(false)` 表示因禁用或哈希重复被跳过。
    pub fn apply_remote(&self, text: &str, sha256: &str) -> Result<bool, String> {
        if !self.is_enabled() {
            return Ok(false);
        }
        if text.len() > self.max_bytes {
            return Err(format!(
                "clipboard text exceeds max_bytes ({} > {})",
                text.len(),
                self.max_bytes
            ));
        }

        let target_hash = if sha256.is_empty() {
            sha256_hex(text.as_bytes())
        } else {
            sha256.to_string()
        };

        let (prev_hash, prev_suppress) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.last_hash.is_empty() && st.last_hash == target_hash {
                return Ok(false);
            }
            let prev_hash = std::mem::replace(&mut st.last_hash, target_hash);
            let prev_suppress = st
                .suppress_until
                .replace(Instant::now() + SUPPRESS_WINDOW);
            (prev_hash, prev_suppress)
        };

        match self.backend.write_text(text) {
            Ok(()) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_seq = self.backend.sequence();
                Ok(true)
            }
            Err(err) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_hash = prev_hash;
                st.suppress_until = prev_suppress;
                Err(err)
            }
        }
    }

    /// 轮询检测本机剪贴板变更。
    ///
    /// 若检测到新的非空且未超长文本，返回 `Some((text, sha256_hex))`。
    pub fn poll_local_change(&self) -> Option<(String, String)> {
        if !self.is_enabled() {
            return None;
        }

        let seq = self.backend.sequence();
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if seq == st.last_seq {
                return None;
            }
        }

        let text = match self.backend.read_text() {
            Ok(Some(t)) => t,
            Ok(None) | Err(_) => {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_seq = seq;
                return None;
            }
        };

        if text.is_empty() || text.len() > self.max_bytes {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.last_seq = seq;
            return None;
        }

        let hash = sha256_hex(text.as_bytes());
        let now = Instant::now();

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.last_seq = seq;

        if st.suppress_until.is_some_and(|until| now < until) && st.last_hash == hash {
            return None;
        }
        if st.last_hash == hash {
            return None;
        }

        st.last_hash = hash.clone();
        st.suppress_until = None;
        Some((text, hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_bridge_does_not_poll_or_apply() {
        let mock = Arc::new(MockClipboard::new());
        let bridge = ClipboardBridge::new(mock.clone(), false, 1024);

        mock.set_external("hello");
        assert!(bridge.poll_local_change().is_none());

        let hash = sha256_hex(b"remote");
        assert_eq!(bridge.apply_remote("remote", &hash), Ok(false));
        assert_eq!(mock.current_text().as_deref(), Some("hello"));
        assert!(!bridge.is_enabled());
    }

    #[test]
    fn local_copy_detects_change() {
        let mock = Arc::new(MockClipboard::new());
        let bridge = ClipboardBridge::new(mock.clone(), true, 1024);

        assert!(bridge.poll_local_change().is_none());

        mock.set_external("你好 LanDrop");
        let expected_hash = sha256_hex("你好 LanDrop".as_bytes());
        let polled = bridge.poll_local_change();
        assert_eq!(polled, Some(("你好 LanDrop".to_string(), expected_hash)));

        // 序列号未变，再次轮询应直接返回 None
        assert!(bridge.poll_local_change().is_none());
    }

    #[test]
    fn duplicate_hash_does_not_retrigger() {
        let mock = Arc::new(MockClipboard::new());
        let bridge = ClipboardBridge::new(mock.clone(), true, 1024);

        mock.set_external("same content");
        assert!(bridge.poll_local_change().is_some());

        // 模拟再次复制完全相同的文本（序列号变化但哈希相同）
        mock.set_external("same content");
        assert!(bridge.poll_local_change().is_none());
    }

    #[test]
    fn remote_write_does_not_cause_loopback() {
        let mock = Arc::new(MockClipboard::new());
        let bridge = ClipboardBridge::new(mock.clone(), true, 1024);

        let remote_text = "from peer";
        let remote_hash = sha256_hex(remote_text.as_bytes());
        assert_eq!(bridge.apply_remote(remote_text, &remote_hash), Ok(true));
        assert_eq!(mock.current_text().as_deref(), Some(remote_text));

        // 重复远端哈希不重复写入
        assert_eq!(bridge.apply_remote(remote_text, &remote_hash), Ok(false));

        // 立即轮询不应触发回环
        assert!(bridge.poll_local_change().is_none());

        // 即使外部再次出现相同内容且处于抑制窗口内，也不应触发回环
        mock.set_external(remote_text);
        assert!(bridge.poll_local_change().is_none());
    }

    #[test]
    fn oversized_text_is_blocked() {
        let mock = Arc::new(MockClipboard::new());
        let bridge = ClipboardBridge::new(mock.clone(), true, 10);

        mock.set_external("0123456789abc");
        assert!(bridge.poll_local_change().is_none());

        let oversized = "0123456789abc";
        let hash = sha256_hex(oversized.as_bytes());
        assert!(bridge.apply_remote(oversized, &hash).is_err());
        assert_eq!(bridge.max_bytes(), 10);
    }

    #[test]
    fn empty_text_is_ignored_on_poll() {
        let mock = Arc::new(MockClipboard::new());
        let bridge = ClipboardBridge::new(mock.clone(), true, 1024);

        mock.set_external("");
        assert!(bridge.poll_local_change().is_none());
    }
}
