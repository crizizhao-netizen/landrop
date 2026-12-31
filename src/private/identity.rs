//! 设备身份（ECDSA P-256 长期签名密钥，DPAPI 保护）、指纹、配对码与可信设备存储。

use super::crypto::{
    ct_eq_str, dpapi_protect, dpapi_unprotect, ecdsa_sign_hash, ecdsa_verify_hash, export_ecc,
    generate_ecc, hex_decode, hex_encode, import_ecc, random_bytes, sha256, EccAlg, EccKey,
};
use crate::protocol::{json_escape, now_secs, parse_json, PeerInfo, APP_VERSION};

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};

/// DPAPI 附加熵：绑定到本程序与用途，降低同账户下其它程序直接解密密钥文件的风险。
const IDENTITY_ENTROPY: &[u8] = b"landrop-pro-identity-v1";
pub const PAIR_CODE_VALID_SECS: u64 = 300;
const PAIR_MAX_FAILURES: u32 = 5;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 公钥指纹：SHA-256(static_pub) 前 8 字节，格式化为 `XXXX XXXX XXXX XXXX`，用于人工核对。
pub fn fingerprint_of(static_pub: &[u8]) -> String {
    let hash = sha256(static_pub);
    let hex = hex_encode(&hash[..8]).to_uppercase();
    format!("{} {} {} {}", &hex[0..4], &hex[4..8], &hex[8..12], &hex[12..16])
}

pub struct Identity {
    pub device_id: String,
    /// ECDSA P-256 公钥 blob（72 字节，CNG ECCPUBLICBLOB）
    pub static_pub: Vec<u8>,
    pub fingerprint: String,
    signing_key: EccKey,
}

impl Identity {
    /// 从 `<data_dir>/identity.key` 读取（DPAPI 解保护）或首次生成。
    /// 注意：文件存在但无法解密时直接报错，绝不静默重建身份（否则会破坏已配对设备的信任）。
    pub fn load_or_create(data_dir: &Path, device_id: &str) -> Result<Self, String> {
        let key_path = data_dir.join("identity.key");
        let (signing_key, static_pub) = if key_path.exists() {
            let protected = fs::read(&key_path)
                .map_err(|e| format!("无法读取设备身份文件 {}：{e}", key_path.display()))?;
            let private_blob = dpapi_unprotect(&protected, IDENTITY_ENTROPY)?;
            let key = import_ecc(EccAlg::EcdsaP256, true, &private_blob)
                .map_err(|e| format!("设备身份密钥无效：{e}"))?;
            let pub_blob = export_ecc(&key, false)?;
            (key, pub_blob)
        } else {
            let key = generate_ecc(EccAlg::EcdsaP256)?;
            let private_blob = export_ecc(&key, true)?;
            let pub_blob = export_ecc(&key, false)?;
            let protected = dpapi_protect(&private_blob, IDENTITY_ENTROPY)?;
            atomic_write(&key_path, &protected)?;
            (key, pub_blob)
        };
        let fingerprint = fingerprint_of(&static_pub);
        Ok(Self {
            device_id: device_id.to_string(),
            static_pub,
            fingerprint,
            signing_key,
        })
    }

    pub fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let hash = sha256(message);
        ecdsa_sign_hash(&self.signing_key, &hash)
    }

    pub fn verify(static_pub: &[u8], message: &[u8], signature: &[u8]) -> bool {
        let hash = sha256(message);
        ecdsa_verify_hash(static_pub, &hash, signature)
    }
}

pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录失败 {}：{e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|s| s.to_str()).unwrap_or("dat")
    ));
    fs::write(&tmp, data).map_err(|e| format!("写入临时文件失败 {}：{e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| format!("替换文件失败 {}：{e}", path.display()))
}

/* ============================== 可信设备存储 ============================== */

#[derive(Debug, Clone)]
pub struct TrustedDevice {
    pub device_id: String,
    pub name: String,
    pub static_pub: Vec<u8>,
    pub ip: String,
    pub port: u16,
    pub fingerprint: String,
    pub paired_at: u64,
    pub online: bool,
    pub last_seen: u64,
}

impl TrustedDevice {
    pub fn to_peer_info(&self) -> PeerInfo {
        PeerInfo {
            device_id: self.device_id.clone(),
            name: self.name.clone(),
            ip: self.ip.clone(),
            http_port: self.port,
            room_code: String::new(),
            version: APP_VERSION.to_string(),
            last_seen: self.last_seen,
            online: self.online,
            manual: true,
        }
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"device_id\":{},\"name\":{},\"ip\":{},\"http_port\":{},\"fingerprint\":{},\"paired_at\":{},\"online\":{},\"last_seen\":{},\"static_pub\":{}}}",
            json_escape(&self.device_id),
            json_escape(&self.name),
            json_escape(&self.ip),
            self.port,
            json_escape(&self.fingerprint),
            self.paired_at,
            self.online,
            self.last_seen,
            json_escape(&hex_encode(&self.static_pub)),
        )
    }
}

pub struct TrustStore {
    path: PathBuf,
    devices: RwLock<HashMap<String, TrustedDevice>>,
}

impl TrustStore {
    pub fn load(path: &Path) -> Result<Self, String> {
        let mut map = HashMap::new();
        if path.exists() {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("无法读取可信设备列表 {}：{e}", path.display()))?;
            if !text.trim().is_empty() {
                let json = parse_json(&text)
                    .map_err(|e| format!("可信设备列表格式错误 {}：{e}", path.display()))?;
                if let Some(items) = json.get("devices").and_then(|v| match v {
                    crate::protocol::JsonValue::Array(items) => Some(items),
                    _ => None,
                }) {
                    for item in items {
                        let device_id = item
                            .get("device_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if device_id.is_empty() {
                            continue;
                        }
                        let static_pub = item
                            .get("static_pub")
                            .and_then(|v| v.as_str())
                            .and_then(|s| hex_decode(s).ok())
                            .unwrap_or_default();
                        if static_pub.len() != 72 {
                            continue;
                        }
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("未知设备")
                            .to_string();
                        let ip = item
                            .get("ip")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let port = item
                            .get("port")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(18443) as u16;
                        let paired_at = item
                            .get("paired_at")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let fingerprint = fingerprint_of(&static_pub);
                        map.insert(
                            device_id.clone(),
                            TrustedDevice {
                                device_id,
                                name,
                                static_pub,
                                ip,
                                port,
                                fingerprint,
                                paired_at,
                                online: false,
                                last_seen: 0,
                            },
                        );
                    }
                }
            }
        }
        Ok(Self {
            path: path.to_path_buf(),
            devices: RwLock::new(map),
        })
    }

    fn persist_locked(&self, map: &HashMap<String, TrustedDevice>) -> Result<(), String> {
        let mut devices: Vec<&TrustedDevice> = map.values().collect();
        devices.sort_by(|a, b| a.name.cmp(&b.name).then(a.device_id.cmp(&b.device_id)));
        let items: Vec<String> = devices
            .iter()
            .map(|d| {
                format!(
                    "{{\"device_id\":{},\"name\":{},\"static_pub\":{},\"ip\":{},\"port\":{},\"paired_at\":{}}}",
                    json_escape(&d.device_id),
                    json_escape(&d.name),
                    json_escape(&hex_encode(&d.static_pub)),
                    json_escape(&d.ip),
                    d.port,
                    d.paired_at,
                )
            })
            .collect();
        let body = format!("{{\"version\":1,\"devices\":[{}]}}\n", items.join(","));
        atomic_write(&self.path, body.as_bytes())
    }

    pub fn list_detailed(&self) -> Vec<TrustedDevice> {
        let Ok(map) = self.devices.read() else {
            return Vec::new();
        };
        let mut list: Vec<TrustedDevice> = map.values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name).then(a.device_id.cmp(&b.device_id)));
        list
    }

    pub fn list_peers(&self) -> Vec<PeerInfo> {
        self.list_detailed().iter().map(|d| d.to_peer_info()).collect()
    }

    pub fn get(&self, device_id: &str) -> Option<TrustedDevice> {
        self.devices.read().ok().and_then(|m| m.get(device_id).cloned())
    }

    pub fn online_peers(&self) -> Vec<PeerInfo> {
        self.list_peers().into_iter().filter(|p| p.online).collect()
    }

    pub fn upsert(&self, device: TrustedDevice) -> Result<TrustedDevice, String> {
        let mut map = self
            .devices
            .write()
            .map_err(|_| "可信设备列表被锁定".to_string())?;
        let mut merged = device;
        if let Some(old) = map.get(&merged.device_id) {
            // 已存在：保留最早配对时间，更新名称 / 地址 / 公钥（配对码已重新验证）
            if merged.paired_at == 0 {
                merged.paired_at = old.paired_at;
            }
            merged.online = old.online;
        }
        map.insert(merged.device_id.clone(), merged.clone());
        self.persist_locked(&map)?;
        Ok(merged)
    }

    pub fn remove(&self, device_id: &str) -> Result<bool, String> {
        let mut map = self
            .devices
            .write()
            .map_err(|_| "可信设备列表被锁定".to_string())?;
        let removed = map.remove(device_id).is_some();
        if removed {
            self.persist_locked(&map)?;
        }
        Ok(removed)
    }

    /// 更新在线状态；返回状态发生变化时的设备信息（用于推送 SSE）。
    pub fn set_online(&self, device_id: &str, online: bool) -> Option<TrustedDevice> {
        let mut map = self.devices.write().ok()?;
        let dev = map.get_mut(device_id)?;
        let changed = dev.online != online;
        dev.online = online;
        if online {
            dev.last_seen = now_secs();
        }
        if changed {
            Some(dev.clone())
        } else {
            None
        }
    }

    pub fn update_endpoint(&self, device_id: &str, ip: &str, port: u16) {
        if ip.trim().is_empty() || port == 0 {
            return;
        }
        let mut save = false;
        if let Ok(mut map) = self.devices.write() {
            if let Some(dev) = map.get_mut(device_id) {
                if dev.ip != ip || dev.port != port {
                    dev.ip = ip.to_string();
                    dev.port = port;
                    save = true;
                }
            }
            if save {
                let _ = self.persist_locked(&map);
            }
        }
    }

    pub fn update_name(&self, device_id: &str, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        if let Ok(mut map) = self.devices.write() {
            if let Some(dev) = map.get_mut(device_id) {
                if dev.name != name {
                    dev.name = name.to_string();
                    let _ = self.persist_locked(&map);
                }
            }
        }
    }
}

/* ============================== 配对码管理（被配对方展示） ============================== */

pub struct PairingManager {
    pending: std::sync::Mutex<Option<PendingCode>>,
}

struct PendingCode {
    code: String,
    expires_at_ms: u64,
    failures: u32,
    attempts: u32,
}

impl PairingManager {
    pub fn new() -> Self {
        Self {
            pending: std::sync::Mutex::new(None),
        }
    }

    /// 生成 6 位一次性配对码，默认 5 分钟有效；重新生成会覆盖旧码。
    pub fn start(&self) -> Result<(String, u64), String> {
        let raw = random_bytes(4)?;
        let n = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) % 1_000_000;
        let code = format!("{n:06}");
        let expires_at_ms = now_ms() + PAIR_CODE_VALID_SECS * 1000;
        if let Ok(mut guard) = self.pending.lock() {
            *guard = Some(PendingCode {
                code: code.clone(),
                expires_at_ms,
                failures: 0,
                attempts: 0,
            });
        }
        Ok((code, PAIR_CODE_VALID_SECS))
    }

    pub fn cancel(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            *guard = None;
        }
    }

    /// 当前有效的配对码与剩余秒数（用于界面显示倒计时）。
    pub fn current(&self) -> Option<(String, u64)> {
        let guard = self.pending.lock().ok()?;
        let p = guard.as_ref()?;
        let now = now_ms();
        if p.expires_at_ms <= now {
            return None;
        }
        Some((p.code.clone(), ((p.expires_at_ms - now) / 1000).max(1)))
    }

    /// 每次收到配对请求时调用：单个配对码最多允许 10 次尝试，超出自动作废（限制在线暴力猜测）。
    pub fn allow_attempt(&self) -> bool {
        let Ok(mut guard) = self.pending.lock() else {
            return false;
        };
        let Some(p) = guard.as_mut() else {
            return false;
        };
        if p.expires_at_ms <= now_ms() {
            *guard = None;
            return false;
        }
        if p.attempts >= 10 {
            *guard = None;
            return false;
        }
        p.attempts += 1;
        true
    }

    /// 记录一次配对确认失败（可能是对方配对码不正确）；累计 5 次自动作废当前配对码。
    pub fn record_failure(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            if let Some(p) = guard.as_mut() {
                p.failures += 1;
                if p.failures >= PAIR_MAX_FAILURES {
                    *guard = None;
                }
            }
        }
    }

    /// 校验配对码（常量时间）；验证失败累计，超过阈值自动作废当前配对码。
    pub fn verify(&self, code: &str) -> bool {
        let Ok(mut guard) = self.pending.lock() else {
            return false;
        };
        let Some(p) = guard.as_mut() else {
            return false;
        };
        if p.expires_at_ms <= now_ms() {
            *guard = None;
            return false;
        }
        if ct_eq_str(code.trim(), &p.code) {
            true
        } else {
            p.failures += 1;
            if p.failures >= PAIR_MAX_FAILURES {
                *guard = None;
            }
            false
        }
    }

    pub fn consume(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            *guard = None;
        }
    }
}

impl Default for PairingManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "landrop_pro_identity_{}_{}_{}",
            label,
            std::process::id(),
            crate::protocol::generate_id("t")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn identity_persists_and_signatures_verify() {
        let dir = temp_dir("id");
        let id1 = Identity::load_or_create(&dir, "node_test").unwrap();
        let sig = id1.sign(b"pairing transcript").unwrap();
        assert!(Identity::verify(&id1.static_pub, b"pairing transcript", &sig));
        assert!(!Identity::verify(&id1.static_pub, b"tampered", &sig));

        // 重新加载：同一密钥、同一指纹
        let id2 = Identity::load_or_create(&dir, "node_test").unwrap();
        assert_eq!(id1.fingerprint, id2.fingerprint);
        assert_eq!(id1.static_pub, id2.static_pub);
        let sig2 = id2.sign(b"abc").unwrap();
        assert!(Identity::verify(&id1.static_pub, b"abc", &sig2));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trust_store_persists_and_sets_online() {
        let dir = temp_dir("trust");
        let id = Identity::load_or_create(&dir, "node_b").unwrap();
        let path = dir.join("trusted.json");
        {
            let store = TrustStore::load(&path).unwrap();
            store
                .upsert(TrustedDevice {
                    device_id: "node_a".into(),
                    name: "A".into(),
                    static_pub: id.static_pub.clone(),
                    ip: "192.168.1.10".into(),
                    port: 18443,
                    fingerprint: id.fingerprint.clone(),
                    paired_at: 123,
                    online: false,
                    last_seen: 0,
                })
                .unwrap();
            assert!(store.set_online("node_a", true).is_some());
        }
        let store2 = TrustStore::load(&path).unwrap();
        let peers = store2.list_peers();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].device_id, "node_a");
        assert!(!peers[0].online); // 在线状态不持久化，重启后等待探测
        assert!(store2.get("node_a").unwrap().static_pub == id.static_pub);
        // 更新端点
        store2.update_endpoint("node_a", "192.168.1.20", 19000);
        assert_eq!(store2.get("node_a").unwrap().port, 19000);
        assert!(store2.remove("node_a").unwrap());
        assert!(TrustStore::load(&path).unwrap().list_peers().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pairing_manager_code_expiry_and_failure_limit() {
        let pm = PairingManager::new();
        let (code, ttl) = pm.start().unwrap();
        assert_eq!(code.len(), 6);
        assert_eq!(ttl, PAIR_CODE_VALID_SECS);
        assert!(pm.current().is_some());
        assert!(!pm.verify("000000x"));
        // 5 次错误后配对码自动作废
        for _ in 0..PAIR_MAX_FAILURES {
            let _ = pm.verify("999999");
        }
        assert!(pm.current().is_none());
        assert!(!pm.verify(&code));

        let (code2, _) = pm.start().unwrap();
        assert!(pm.verify(&code2));
        pm.consume();
        assert!(pm.current().is_none());
    }
}
