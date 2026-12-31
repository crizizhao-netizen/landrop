//! 本机主密码、登录限速、会话与窗口启动令牌。
//!
//! 安全模型：
//! - 主密码仅保存 PBKDF2-HMAC-SHA256 加盐验证值（`auth.json`），不落盘明文；
//! - 登录失败 5 次触发递增锁定期（30s → 60s → … 上限 300s）；
//! - 会话令牌为 32 字节随机数，闲置超过自动锁定时长自动失效；
//! - 启动令牌每次进程启动随机生成，只通过桌面窗口 URL 传递并换取 HttpOnly Cookie，
//!   本机其它浏览器无法打开界面，局域网设备更无法访问（UI 仅监听 127.0.0.1）。

use super::crypto::{ct_eq_str, hex_decode, hex_encode, pbkdf2_hmac_sha256, random_bytes};
use super::identity::atomic_write;
use crate::protocol::{json_escape, parse_json};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// 生产环境 PBKDF2 迭代次数（纯 Rust 实现，兼顾安全与启动/登录响应速度）。
pub const PBKDF2_ITERATIONS: u32 = 120_000;
pub const MIN_PASSWORD_LEN: usize = 8;
pub const MAX_PASSWORD_LEN: usize = 128;
pub const DEFAULT_AUTO_LOCK_MINUTES: u64 = 15;
pub const MIN_AUTO_LOCK_MINUTES: u64 = 5;
pub const MAX_AUTO_LOCK_MINUTES: u64 = 240;
const MAX_FAILURES: u32 = 5;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone)]
struct PasswordRecord {
    salt: Vec<u8>,
    iterations: u32,
    verifier: [u8; 32],
}

struct Inner {
    record: Option<PasswordRecord>,
    auto_lock_minutes: u64,
    sessions: HashMap<String, u64>,
    failures: u32,
    lock_until_ms: u64,
    lock_strikes: u32,
}

pub struct AuthManager {
    path: PathBuf,
    iterations: u32,
    launch_token: String,
    inner: Mutex<Inner>,
}

fn validate_new_password(password: &str) -> Result<(), String> {
    let len = password.len();
    if len < MIN_PASSWORD_LEN {
        return Err(format!("主密码至少需要 {MIN_PASSWORD_LEN} 位字符"));
    }
    if len > MAX_PASSWORD_LEN {
        return Err(format!("主密码不能超过 {MAX_PASSWORD_LEN} 位字符"));
    }
    Ok(())
}

impl AuthManager {
    pub fn new(data_dir: &Path) -> Result<Self, String> {
        Self::new_with_iterations(data_dir, PBKDF2_ITERATIONS)
    }

    pub fn new_with_iterations(data_dir: &Path, iterations: u32) -> Result<Self, String> {
        let path = data_dir.join("auth.json");
        let mut record: Option<PasswordRecord> = None;
        let mut auto_lock_minutes = DEFAULT_AUTO_LOCK_MINUTES;
        let mut stored_iterations = iterations;
        if path.exists() {
            let text = fs::read_to_string(&path)
                .map_err(|e| format!("无法读取主密码文件 {}：{e}", path.display()))?;
            let json = parse_json(&text).map_err(|e| {
                format!("主密码文件 auth.json 格式损坏：{e}（请备份并删除该文件后重新设置主密码）")
            })?;
            let salt = json
                .get("salt")
                .and_then(|v| v.as_str())
                .and_then(|s| hex_decode(s).ok())
                .filter(|s| s.len() >= 8)
                .ok_or_else(|| "主密码文件缺少有效的 salt".to_string())?;
            let verifier_vec = json
                .get("verifier")
                .and_then(|v| v.as_str())
                .and_then(|s| hex_decode(s).ok())
                .filter(|v| v.len() == 32)
                .ok_or_else(|| "主密码文件缺少有效的 verifier".to_string())?;
            let mut verifier = [0u8; 32];
            verifier.copy_from_slice(&verifier_vec);
            let iters = json
                .get("iterations")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32)
                .unwrap_or(iterations)
                .max(1000);
            stored_iterations = iters;
            if let Some(m) = json.get("auto_lock_minutes").and_then(|v| v.as_u64()) {
                auto_lock_minutes = m.clamp(MIN_AUTO_LOCK_MINUTES, MAX_AUTO_LOCK_MINUTES);
            }
            record = Some(PasswordRecord {
                salt,
                iterations: iters,
                verifier,
            });
        }
        let launch_bytes = random_bytes(32)?;
        Ok(Self {
            path,
            iterations: stored_iterations,
            launch_token: hex_encode(&launch_bytes),
            inner: Mutex::new(Inner {
                record,
                auto_lock_minutes,
                sessions: HashMap::new(),
                failures: 0,
                lock_until_ms: 0,
                lock_strikes: 0,
            }),
        })
    }

    pub fn launch_token(&self) -> &str {
        &self.launch_token
    }

    pub fn check_launch(&self, token: &str) -> bool {
        !token.is_empty() && ct_eq_str(token.trim(), &self.launch_token)
    }

    pub fn is_initialized(&self) -> bool {
        self.inner.lock().map(|g| g.record.is_some()).unwrap_or(false)
    }

    pub fn auto_lock_minutes(&self) -> u64 {
        self.inner
            .lock()
            .map(|g| g.auto_lock_minutes)
            .unwrap_or(DEFAULT_AUTO_LOCK_MINUTES)
    }

    fn write_record(
        &self,
        record: &PasswordRecord,
        auto_lock_minutes: u64,
    ) -> Result<(), String> {
        let body = format!(
            "{{\"version\":1,\"salt\":{},\"iterations\":{},\"verifier\":{},\"auto_lock_minutes\":{}}}\n",
            json_escape(&hex_encode(&record.salt)),
            record.iterations,
            json_escape(&hex_encode(&record.verifier)),
            auto_lock_minutes,
        );
        atomic_write(&self.path, body.as_bytes())
    }

    fn new_session(inner: &mut Inner) -> Result<String, String> {
        let raw = random_bytes(32)?;
        let token = hex_encode(&raw);
        inner.sessions.insert(token.clone(), now_ms());
        Ok(token)
    }

    /// 首次设置主密码：成功后直接创建会话并返回会话令牌。
    pub fn setup(&self, password: &str) -> Result<String, String> {
        validate_new_password(password)?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "认证状态被锁定".to_string())?;
        if inner.record.is_some() {
            return Err("主密码已设置，请直接输入主密码解锁".to_string());
        }
        let salt = random_bytes(16)?;
        let verifier_vec = pbkdf2_hmac_sha256(password.as_bytes(), &salt, self.iterations, 32);
        let mut verifier = [0u8; 32];
        verifier.copy_from_slice(&verifier_vec);
        let record = PasswordRecord {
            salt,
            iterations: self.iterations,
            verifier,
        };
        self.write_record(&record, inner.auto_lock_minutes)?;
        inner.record = Some(record);
        inner.failures = 0;
        inner.lock_until_ms = 0;
        inner.lock_strikes = 0;
        let token = Self::new_session(&mut inner)?;
        Ok(token)
    }

    /// 校验主密码（带失败限速）；成功后创建会话返回会话令牌。
    pub fn login(&self, password: &str) -> Result<String, String> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "认证状态被锁定".to_string())?;
        let now = now_ms();
        if inner.lock_until_ms > now {
            let secs = (inner.lock_until_ms - now).div_ceil(1000).max(1);
            return Err(format!("尝试次数过多，请 {secs} 秒后再试"));
        }
        let Some(record) = inner.record.clone() else {
            return Err("尚未设置主密码".to_string());
        };
        let verifier =
            pbkdf2_hmac_sha256(password.as_bytes(), &record.salt, record.iterations, 32);
        if ct_eq(&verifier, &record.verifier) {
            inner.failures = 0;
            inner.lock_strikes = 0;
            inner.lock_until_ms = 0;
            let token = Self::new_session(&mut inner)?;
            return Ok(token);
        }
        inner.failures += 1;
        if inner.failures >= MAX_FAILURES {
            inner.failures = 0;
            inner.lock_strikes = inner.lock_strikes.saturating_add(1).min(5);
            let secs = 30u64
                .saturating_mul(1u64 << (inner.lock_strikes - 1))
                .min(300);
            inner.lock_until_ms = now + secs * 1000;
            return Err(format!(
                "主密码不正确，已连续失败 {MAX_FAILURES} 次，请 {secs} 秒后再试"
            ));
        }
        Err(format!(
            "主密码不正确（还可尝试 {} 次）",
            MAX_FAILURES - inner.failures
        ))
    }

    /// 校验会话并刷新活跃时间；闲置超过自动锁定 minutes 则失效。
    pub fn check_session(&self, token: &str) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let now = now_ms();
        let timeout_ms = inner.auto_lock_minutes.max(1) * 60_000;
        inner
            .sessions
            .retain(|_, last| now.saturating_sub(*last) < timeout_ms);
        if let Some(last) = inner.sessions.get_mut(token) {
            *last = now;
            true
        } else {
            false
        }
    }

    pub fn logout(&self, token: &str) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.sessions.remove(token);
        }
    }

    /// 是否存在未过期的会话（用于 SSE 连接在自动锁定后停止推送）
    pub fn any_session_active(&self) -> bool {
        let Ok(mut inner) = self.inner.lock() else {
            return false;
        };
        let now = now_ms();
        let timeout_ms = inner.auto_lock_minutes.max(1) * 60_000;
        inner
            .sessions
            .retain(|_, last| now.saturating_sub(*last) < timeout_ms);
        !inner.sessions.is_empty()
    }

    pub fn logout_all(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.sessions.clear();
        }
    }

    /// 修改主密码：需校验当前主密码；旧会话全部失效并签发新会话。
    pub fn change_password(&self, current: &str, new_password: &str) -> Result<String, String> {
        validate_new_password(new_password)?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "认证状态被锁定".to_string())?;
        let now = now_ms();
        if inner.lock_until_ms > now {
            let secs = (inner.lock_until_ms - now).div_ceil(1000).max(1);
            return Err(format!("尝试次数过多，请 {secs} 秒后再试"));
        }
        let Some(record) = inner.record.clone() else {
            return Err("尚未设置主密码".to_string());
        };
        let verifier =
            pbkdf2_hmac_sha256(current.as_bytes(), &record.salt, record.iterations, 32);
        if !ct_eq(&verifier, &record.verifier) {
            inner.failures += 1;
            if inner.failures >= MAX_FAILURES {
                inner.failures = 0;
                inner.lock_strikes = inner.lock_strikes.saturating_add(1).min(5);
                let secs = 30u64
                    .saturating_mul(1u64 << (inner.lock_strikes - 1))
                    .min(300);
                inner.lock_until_ms = now + secs * 1000;
                return Err(format!("当前主密码不正确，请 {secs} 秒后再试"));
            }
            return Err(format!(
                "当前主密码不正确（还可尝试 {} 次）",
                MAX_FAILURES - inner.failures
            ));
        }
        let salt = random_bytes(16)?;
        let new_verifier = pbkdf2_hmac_sha256(new_password.as_bytes(), &salt, self.iterations, 32);
        let mut v = [0u8; 32];
        v.copy_from_slice(&new_verifier);
        let new_record = PasswordRecord {
            salt,
            iterations: self.iterations,
            verifier: v,
        };
        self.write_record(&new_record, inner.auto_lock_minutes)?;
        inner.record = Some(new_record);
        inner.failures = 0;
        inner.lock_strikes = 0;
        inner.lock_until_ms = 0;
        inner.sessions.clear();
        let token = Self::new_session(&mut inner)?;
        Ok(token)
    }

    pub fn set_auto_lock_minutes(&self, minutes: u64) -> Result<(), String> {
        if !(MIN_AUTO_LOCK_MINUTES..=MAX_AUTO_LOCK_MINUTES).contains(&minutes) {
            return Err(format!(
                "自动锁定时间需在 {MIN_AUTO_LOCK_MINUTES}-{MAX_AUTO_LOCK_MINUTES} 分钟之间"
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| "认证状态被锁定".to_string())?;
        inner.auto_lock_minutes = minutes;
        if let Some(record) = inner.record.clone() {
            self.write_record(&record, minutes)?;
        }
        Ok(())
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    super::crypto::ct_eq(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "landrop_pro_auth_{}_{}_{}",
            label,
            std::process::id(),
            crate::protocol::generate_id("t")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn setup_login_logout_and_password_persistence() {
        let dir = temp_dir("login");
        let auth = AuthManager::new_with_iterations(&dir, 1000).unwrap();
        assert!(!auth.is_initialized());
        assert!(auth.login("whatever").is_err());

        // 密码过短被拒绝
        assert!(auth.setup("1234567").is_err());
        let token = auth.setup("Str0ngPass!").unwrap();
        assert!(auth.is_initialized());
        assert!(auth.check_session(&token));
        // 明文密码不得出现在 auth.json 中
        let raw = fs::read_to_string(dir.join("auth.json")).unwrap();
        assert!(!raw.contains("Str0ngPass!"));
        assert!(raw.contains("verifier"));

        // 重复 setup 被拒绝
        assert!(auth.setup("AnotherPass1").is_err());

        auth.logout(&token);
        assert!(!auth.check_session(&token));
        assert!(auth.login("wrong-password").is_err());
        let token2 = auth.login("Str0ngPass!").unwrap();
        assert_ne!(token, token2);

        // 重新加载（模拟重启）：密码仍然有效，旧会话不保留
        let auth2 = AuthManager::new_with_iterations(&dir, 1000).unwrap();
        assert!(auth2.is_initialized());
        assert!(!auth2.check_session(&token2));
        assert!(auth2.login("Str0ngPass!").is_ok());
        // 启动令牌每次启动都不同
        assert_ne!(auth.launch_token(), auth2.launch_token());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_failures_trigger_increasing_lockout() {
        let dir = temp_dir("throttle");
        let auth = AuthManager::new_with_iterations(&dir, 1000).unwrap();
        auth.setup("CorrectPass!").unwrap();
        for _ in 0..4 {
            let e = auth.login("bad").unwrap_err();
            assert!(e.contains("主密码不正确"));
        }
        let e = auth.login("bad").unwrap_err();
        assert!(e.contains("尝试次数过多") || e.contains("秒后再试"));
        // 锁定期内即使输入正确也被拒绝
        let e2 = auth.login("CorrectPass!").unwrap_err();
        assert!(e2.contains("秒后再试"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn change_password_invalidates_old_sessions_and_auto_lock_persists() {
        let dir = temp_dir("change");
        let auth = AuthManager::new_with_iterations(&dir, 1000).unwrap();
        let token = auth.setup("OldPass123!").unwrap();
        auth.set_auto_lock_minutes(30).unwrap();
        assert_eq!(auth.auto_lock_minutes(), 30);
        assert!(auth.set_auto_lock_minutes(1).is_err());

        assert!(auth.change_password("WrongOld1!", "NewPass456!").is_err());
        let new_token = auth.change_password("OldPass123!", "NewPass456!").unwrap();
        assert!(!auth.check_session(&token));
        assert!(auth.check_session(&new_token));
        assert!(auth.login("OldPass123!").is_err());
        assert!(auth.login("NewPass456!").is_ok());

        let auth2 = AuthManager::new_with_iterations(&dir, 1000).unwrap();
        assert_eq!(auth2.auto_lock_minutes(), 30);
        assert!(auth2.login("NewPass456!").is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_token_binds_to_process() {
        let dir = temp_dir("launch");
        let auth = AuthManager::new_with_iterations(&dir, 1000).unwrap();
        let t = auth.launch_token().to_string();
        assert!(t.len() >= 48);
        assert!(auth.check_launch(&t));
        assert!(!auth.check_launch("deadbeef"));
        assert!(!auth.check_launch(""));
        let _ = fs::remove_dir_all(&dir);
    }
}
