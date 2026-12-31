//! 局域网 UDP 自动发现服务：周期性广播本机 beacon、监听对端心跳、维护节点状态表。

use crate::config::AppConfig;
use crate::protocol::{now_secs, APP_VERSION, DiscoveryBeacon, PeerInfo, PROTO_VERSION};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const BROADCAST_INTERVAL: Duration = Duration::from_secs(3);
const SHUTDOWN_POLL_STEP: Duration = Duration::from_millis(250);
const READ_TIMEOUT: Duration = Duration::from_millis(500);
const PEER_TIMEOUT_SECS: u64 = 12;
const RECV_BUF_SIZE: usize = 4096;

#[derive(Clone)]
pub struct DiscoveryService {
    cfg: AppConfig,
    peers: Arc<Mutex<HashMap<String, PeerInfo>>>,
}

impl DiscoveryService {
    pub fn new(cfg: AppConfig) -> Self {
        Self {
            cfg,
            peers: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn local_beacon(&self) -> DiscoveryBeacon {
        DiscoveryBeacon {
            proto: PROTO_VERSION.to_string(),
            device_id: self.cfg.device_id.clone(),
            name: self.cfg.device_name.clone(),
            http_port: self.cfg.http_port,
            room_code: self.cfg.room_code.clone(),
            version: APP_VERSION.to_string(),
            ts: now_secs(),
        }
    }

    /// 启动 UDP 监听与广播/清理线程。
    /// 若绑定 `0.0.0.0:<discovery_port>` 失败则返回 `Err`，由调用方决定是否降级为离线/手动模式。
    pub fn start(
        &self,
        shutdown: Arc<AtomicBool>,
        on_change: Arc<dyn Fn(Vec<PeerInfo>) + Send + Sync>,
    ) -> Result<Vec<JoinHandle<()>>, String> {
        let bind_addr = format!("0.0.0.0:{}", self.cfg.discovery_port);
        let socket = UdpSocket::bind(&bind_addr)
            .map_err(|e| format!("failed to bind UDP discovery socket {bind_addr}: {e}"))?;
        socket
            .set_broadcast(true)
            .map_err(|e| format!("failed to enable UDP broadcast: {e}"))?;
        socket
            .set_read_timeout(Some(READ_TIMEOUT))
            .map_err(|e| format!("failed to set UDP read timeout: {e}"))?;

        let recv_socket = socket
            .try_clone()
            .map_err(|e| format!("failed to clone UDP socket: {e}"))?;
        let bcast_socket = socket;

        let recv_svc = self.clone();
        let recv_shutdown = Arc::clone(&shutdown);
        let recv_cb = Arc::clone(&on_change);
        let recv_handle = thread::Builder::new()
            .name("landrop-discovery-recv".to_string())
            .spawn(move || {
                let mut buf = [0u8; RECV_BUF_SIZE];
                while !recv_shutdown.load(Ordering::Relaxed) {
                    match recv_socket.recv_from(&mut buf) {
                        Ok((len, src)) => {
                            let Ok(raw) = std::str::from_utf8(&buf[..len]) else {
                                continue;
                            };
                            let Ok(beacon) = DiscoveryBeacon::from_json(raw) else {
                                continue;
                            };
                            let ip = src.ip().to_string();
                            if recv_svc.upsert_peer(&beacon, &ip, false) {
                                recv_cb(recv_svc.list_peers());
                            }
                        }
                        Err(ref e)
                            if e.kind() == io::ErrorKind::TimedOut
                                || e.kind() == io::ErrorKind::WouldBlock =>
                        {
                            continue;
                        }
                        Err(_) => {
                            if recv_shutdown.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(100));
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn discovery recv thread: {e}"))?;

        let bcast_svc = self.clone();
        let bcast_shutdown = Arc::clone(&shutdown);
        let bcast_cb = Arc::clone(&on_change);
        let bcast_target = format!("255.255.255.255:{}", self.cfg.discovery_port);
        let bcast_handle = thread::Builder::new()
            .name("landrop-discovery-bcast".to_string())
            .spawn(move || {
                // 启动时立即广播一次，加快局域网发现速度
                let initial = bcast_svc.local_beacon().to_json();
                let _ = bcast_socket.send_to(initial.as_bytes(), &bcast_target);

                let steps = (BROADCAST_INTERVAL.as_millis() / SHUTDOWN_POLL_STEP.as_millis()).max(1);
                while !bcast_shutdown.load(Ordering::Relaxed) {
                    for _ in 0..steps {
                        if bcast_shutdown.load(Ordering::Relaxed) {
                            return;
                        }
                        thread::sleep(SHUTDOWN_POLL_STEP);
                    }
                    let payload = bcast_svc.local_beacon().to_json();
                    let _ = bcast_socket.send_to(payload.as_bytes(), &bcast_target);
                    if bcast_svc.prune_offline() {
                        bcast_cb(bcast_svc.list_peers());
                    }
                }
            })
            .map_err(|e| format!("failed to spawn discovery broadcast thread: {e}"))?;

        Ok(vec![recv_handle, bcast_handle])
    }

    /// 手动或探测更新某个节点的在线状态；状态发生变化返回 `true`。
    /// `online = true` 同时刷新 `last_seen`。
    pub fn set_peer_online(&self, device_id: &str, online: bool) -> bool {
        let mut map = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(peer) = map.get_mut(device_id) else {
            return false;
        };
        let now = now_secs();
        if online {
            peer.last_seen = now;
        }
        if peer.online != online {
            peer.online = online;
            true
        } else {
            false
        }
    }

    /// 返回所有已知节点（在线优先，其次按名称不区分大小写排序）。
    pub fn list_peers(&self) -> Vec<PeerInfo> {
        let mut list: Vec<PeerInfo> = self
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        list.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        list
    }

    pub fn online_peers(&self) -> Vec<PeerInfo> {
        self.list_peers().into_iter().filter(|p| p.online).collect()
    }

    pub fn find_peer(&self, device_id: &str) -> Option<PeerInfo> {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(device_id)
            .cloned()
    }

    /// 手动添加远端节点（校验 IP 与端口合法性，标记为 `manual: true, online: true`）。
    /// 节点 ID 使用 `manual_<ip>_<port>` 占位；若调用方已探测到对端真实 `device_id`，
    /// 请使用 [`Self::add_manual_peer_with_id`]，以便消息 / 文件的 `from_id`、`to_id` 与会话 ID 对齐。
    pub fn add_manual_peer(
        &self,
        ip: &str,
        port: u16,
        name: Option<String>,
    ) -> Result<PeerInfo, String> {
        self.add_manual_peer_with_id(ip, port, name, None)
    }

    /// 同 [`Self::add_manual_peer`]，但可传入探测到的真实 `device_id`。
    /// `device_id` 为空或等于本机 ID 时回退为 `manual_<ip>_<port>`。
    pub fn add_manual_peer_with_id(
        &self,
        ip: &str,
        port: u16,
        name: Option<String>,
        real_device_id: Option<&str>,
    ) -> Result<PeerInfo, String> {
        let ip_trimmed = ip.trim();
        let parsed_ip: IpAddr = ip_trimmed
            .parse()
            .map_err(|_| format!("invalid IP address: {ip_trimmed}"))?;
        if port == 0 {
            return Err("invalid port: must be 1..=65535".to_string());
        }
        let canonical_ip = parsed_ip.to_string();
        let display_name = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{canonical_ip}:{port}"));
        let placeholder = format!("manual_{}_{}", canonical_ip.replace(['.', ':'], "_"), port);
        let device_id = real_device_id
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != self.cfg.device_id && !s.starts_with("manual_"))
            .map(str::to_string)
            .unwrap_or_else(|| placeholder.clone());

        let beacon = DiscoveryBeacon {
            proto: PROTO_VERSION.to_string(),
            device_id: device_id.clone(),
            name: display_name,
            http_port: port,
            room_code: self.cfg.room_code.clone(),
            version: APP_VERSION.to_string(),
            ts: now_secs(),
        };
        self.upsert_peer(&beacon, &canonical_ip, true);
        // 若之前以占位 ID 登记过同一 ip:port，移除旧条目，避免同一台设备出现两条会话
        if device_id != placeholder {
            let mut map = self.peers.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&placeholder);
        }
        self.find_peer(&device_id)
            .ok_or_else(|| "failed to insert manual peer".to_string())
    }

    /// 插入或更新节点；若为本机、`room_code` 不匹配（非 manual）或端口无效则忽略。
    /// 返回是否产生了对外部可见的显著变化（新增或字段变更）。
    pub fn upsert_peer(&self, beacon: &DiscoveryBeacon, ip: &str, manual: bool) -> bool {
        if beacon.device_id.is_empty() || beacon.device_id == self.cfg.device_id {
            return false;
        }
        if beacon.http_port == 0 {
            return false;
        }
        if !manual && beacon.room_code != self.cfg.room_code {
            return false;
        }

        let now = now_secs();
        let mut map = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get_mut(&beacon.device_id) {
            let new_manual = existing.manual || manual;
            let changed = existing.name != beacon.name
                || existing.ip != ip
                || existing.http_port != beacon.http_port
                || existing.room_code != beacon.room_code
                || existing.version != beacon.version
                || !existing.online
                || existing.manual != new_manual;

            existing.name = beacon.name.clone();
            existing.ip = ip.to_string();
            existing.http_port = beacon.http_port;
            existing.room_code = beacon.room_code.clone();
            existing.version = beacon.version.clone();
            existing.last_seen = now;
            existing.online = true;
            existing.manual = new_manual;
            changed
        } else {
            map.insert(
                beacon.device_id.clone(),
                PeerInfo {
                    device_id: beacon.device_id.clone(),
                    name: beacon.name.clone(),
                    ip: ip.to_string(),
                    http_port: beacon.http_port,
                    room_code: beacon.room_code.clone(),
                    version: beacon.version.clone(),
                    last_seen: now,
                    online: true,
                    manual,
                },
            );
            true
        }
    }

    /// 将超过 12 秒未收到心跳的非 manual 在线节点标记为离线。
    /// 返回是否有节点状态发生变化。
    pub fn prune_offline(&self) -> bool {
        let now = now_secs();
        let mut map = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for peer in map.values_mut() {
            if !peer.manual && peer.online && now.saturating_sub(peer.last_seen) > PEER_TIMEOUT_SECS
            {
                peer.online = false;
                changed = true;
            }
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.device_id = "node_self".to_string();
        cfg.device_name = "Self-PC".to_string();
        cfg.http_port = 18080;
        cfg.discovery_port = 0;
        cfg.room_code = "room-a".to_string();
        cfg
    }

    fn make_beacon(id: &str, name: &str, room: &str, port: u16) -> DiscoveryBeacon {
        DiscoveryBeacon {
            proto: PROTO_VERSION.to_string(),
            device_id: id.to_string(),
            name: name.to_string(),
            http_port: port,
            room_code: room.to_string(),
            version: "0.1.0".to_string(),
            ts: now_secs(),
        }
    }

    #[test]
    fn filters_self_and_different_room() {
        let svc = DiscoveryService::new(test_config());

        // Self beacon must be ignored
        let self_b = make_beacon("node_self", "Self-PC", "room-a", 18080);
        assert!(!svc.upsert_peer(&self_b, "192.168.1.10", false));
        assert!(svc.list_peers().is_empty());

        // Different room must be ignored
        let other_room = make_beacon("node_other", "Other", "room-b", 18080);
        assert!(!svc.upsert_peer(&other_room, "192.168.1.11", false));
        assert!(svc.list_peers().is_empty());

        // Same room accepted
        let peer_b = make_beacon("node_peer", "Peer-B", "room-a", 18090);
        assert!(svc.upsert_peer(&peer_b, "192.168.1.12", false));
        assert_eq!(svc.online_peers().len(), 1);
        assert_eq!(svc.find_peer("node_peer").unwrap().endpoint(), "192.168.1.12:18090");

        // Identical heartbeat reports no significant change
        assert!(!svc.upsert_peer(&peer_b, "192.168.1.12", false));
    }

    #[test]
    fn manual_peer_validation_and_persistence() {
        let svc = DiscoveryService::new(test_config());

        assert!(svc.add_manual_peer("not-an-ip", 18080, None).is_err());
        assert!(svc.add_manual_peer("192.168.1.50", 0, None).is_err());

        let peer = svc
            .add_manual_peer("192.168.1.50", 18085, Some("Studio Mac".to_string()))
            .unwrap();
        assert!(peer.manual);
        assert!(peer.online);
        assert_eq!(peer.name, "Studio Mac");
        assert_eq!(peer.endpoint(), "192.168.1.50:18085");
    }

    #[test]
    fn prune_offline_marks_stale_non_manual_only() {
        let svc = DiscoveryService::new(test_config());

        let auto_b = make_beacon("node_auto", "Alpha", "room-a", 18080);
        svc.upsert_peer(&auto_b, "192.168.1.20", false);
        let manual = svc
            .add_manual_peer("192.168.1.21", 18080, Some("Beta".to_string()))
            .unwrap();

        // Simulate both peers timing out
        {
            let mut map = svc.peers.lock().unwrap();
            let old_ts = now_secs().saturating_sub(PEER_TIMEOUT_SECS + 5);
            map.get_mut("node_auto").unwrap().last_seen = old_ts;
            map.get_mut(&manual.device_id).unwrap().last_seen = old_ts;
        }

        assert!(svc.prune_offline());
        assert!(!svc.find_peer("node_auto").unwrap().online);
        assert!(svc.find_peer(&manual.device_id).unwrap().online);

        // Online peers come first in list_peers()
        let ordered = svc.list_peers();
        assert_eq!(ordered.len(), 2);
        assert!(ordered[0].online);
        assert_eq!(ordered[0].device_id, manual.device_id);
        assert!(!ordered[1].online);
        assert_eq!(ordered[1].device_id, "node_auto");

        // Second prune reports no change
        assert!(!svc.prune_offline());
    }

    #[test]
    fn set_peer_online_toggles_and_reports_changes() {
        let svc = DiscoveryService::new(test_config());
        let peer = svc
            .add_manual_peer("192.168.1.30", 18080, Some("Gamma".to_string()))
            .unwrap();

        // 手动节点默认在线；标记离线应产生一次变化
        assert!(svc.set_peer_online(&peer.device_id, false));
        assert!(!svc.find_peer(&peer.device_id).unwrap().online);
        // 重复标记离线不再报告变化
        assert!(!svc.set_peer_online(&peer.device_id, false));
        // 恢复在线并刷新 last_seen
        let before = svc.find_peer(&peer.device_id).unwrap().last_seen;
        assert!(svc.set_peer_online(&peer.device_id, true));
        let after = svc.find_peer(&peer.device_id).unwrap();
        assert!(after.online);
        assert!(after.last_seen >= before);
        // 未知节点 / 本机 ID 不产生变化
        assert!(!svc.set_peer_online("node_not_exist", false));
    }
}
