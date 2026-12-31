//! 纯享版（Private Edition）：仅桌面端、主密码登录、设备配对互信、端到端加密传输。
//!
//! 模块划分：
//! - `crypto`：CNG / DPAPI / HMAC / HKDF / PBKDF2；
//! - `auth`：主密码、登录限速、会话与启动令牌；
//! - `identity`：设备身份密钥、指纹、配对码与可信设备存储；
//! - `secure`：配对、双向认证握手、AES-256-GCM 加密帧通道与 RPC；
//! - `ui`：仅本机回环的 UI 守护层与纯享版专属接口；
//! - `runner`：应用装配与启动入口。

pub mod auth;
pub mod crypto;
pub mod identity;
pub mod runner;
pub mod secure;
pub mod ui;

use crate::clipboard::{ClipboardBridge, SystemClipboard};
use crate::config::AppConfig;
use crate::protocol::{generate_id, now_secs, PeerInfo, SseEvent, TextMessage};
use crate::server::{AppState, EventHub, PeerPlane};
use crate::settings::LiveSettings;
use crate::storage::Storage;
use crate::transfers::TransferTracker;

use auth::AuthManager;
use identity::{Identity, PairingManager, TrustStore, TrustedDevice};
use secure::{RPC_CONNECT_TIMEOUT, RPC_IO_TIMEOUT};

use std::path::Path;
use std::sync::Arc;

/// 纯享版运行时上下文：设备身份、认证、可信设备、本机存储与加密传输共享。
pub struct ProContext {
    pub config: AppConfig,
    /// 实际监听的加密传输端口（解析 `--port 0` 后的真实端口）
    pub listen_port: u16,
    pub identity: Arc<Identity>,
    pub auth: Arc<AuthManager>,
    pub trust: Arc<TrustStore>,
    pub pairing: Arc<PairingManager>,
    pub storage: Arc<Storage>,
    pub live: Arc<LiveSettings>,
    pub clipboard: Arc<ClipboardBridge>,
    pub events: Arc<EventHub>,
    /// 文件传输进度跟踪（加密发送 / 接收），与共享 HTTP 状态共用同一实例
    pub transfers: Arc<TransferTracker>,
}

impl ProContext {
    pub fn new(cfg: AppConfig, listen_port: u16) -> Result<Arc<Self>, String> {
        let identity = Arc::new(Identity::load_or_create(&cfg.data_dir, &cfg.device_id)?);
        let auth = Arc::new(AuthManager::new(&cfg.data_dir)?);
        let trust = Arc::new(TrustStore::load(&cfg.data_dir.join("trusted.json"))?);
        let pairing = Arc::new(PairingManager::new());
        let storage = Arc::new(Storage::new(
            cfg.download_dir.clone(),
            cfg.cache_dir.clone(),
            cfg.max_messages,
            cfg.max_file_bytes,
        ));
        let live = Arc::new(LiveSettings::new(&cfg));
        let clipboard = Arc::new(ClipboardBridge::new(
            Arc::new(SystemClipboard::new()),
            cfg.auto_clipboard_sync,
            cfg.max_clipboard_bytes,
        ));
        let events = Arc::new(EventHub::new());
        let transfers = Arc::new(TransferTracker::new(Arc::clone(&events)));
        Ok(Arc::new(Self {
            config: cfg,
            listen_port,
            identity,
            auth,
            trust,
            pairing,
            storage,
            live,
            clipboard,
            events,
            transfers,
        }))
    }

    pub fn publish_peers(&self) {
        let items: Vec<String> = self.trust.list_peers().iter().map(|p| p.to_json()).collect();
        self.events
            .publish(SseEvent::new("peers", format!("[{}]", items.join(","))));
    }

    pub fn publish_trusted_change(&self, dev: &TrustedDevice) {
        self.events
            .publish(SseEvent::new("peer_update", dev.to_peer_info().to_json()));
        self.publish_peers();
    }

    /// 组装共享 HTTP 状态（UI 仅绑定 127.0.0.1；设备平面与守护层均指向本上下文）
    pub fn build_app_state(self: &Arc<Self>) -> Arc<AppState> {
        use crate::discovery::DiscoveryService;
        let guard: Arc<dyn crate::server::Guard> = Arc::new(ui::ProGuard {
            ctx: Arc::clone(self),
        });
        let plane: Arc<dyn PeerPlane> = Arc::clone(self) as Arc<dyn PeerPlane>;
        Arc::new(AppState {
            config: self.config.clone(),
            storage: Arc::clone(&self.storage),
            discovery: Arc::new(DiscoveryService::new(self.config.clone())),
            clipboard: Arc::clone(&self.clipboard),
            events: Arc::clone(&self.events),
            live: Arc::clone(&self.live),
            transfers: Arc::clone(&self.transfers),
            plane: Some(plane),
            guard: Some(guard),
        })
    }
}

impl PeerPlane for ProContext {
    fn list_peers(&self) -> Vec<PeerInfo> {
        self.trust.list_peers()
    }

    fn online_peers(&self) -> Vec<PeerInfo> {
        self.trust.online_peers()
    }

    fn deliver_message(
        &self,
        peer: &PeerInfo,
        msg: &TextMessage,
        manual_clipboard: bool,
    ) -> Result<(), String> {
        let request = format!(
            "{{\"op\":\"message\",\"manual\":{},\"message\":{}}}",
            manual_clipboard,
            msg.to_json()
        );
        secure::rpc_peer(
            self,
            &peer.device_id,
            &request,
            RPC_CONNECT_TIMEOUT,
            RPC_IO_TIMEOUT,
        )
        .map(|_| ())
    }

    fn deliver_clipboard(
        &self,
        peer: &PeerInfo,
        content: &str,
        from_id: &str,
        from_name: &str,
        sha256: &str,
        manual: bool,
    ) -> Result<(), String> {
        let msg = TextMessage {
            id: generate_id("clip"),
            from_id: from_id.to_string(),
            from_name: from_name.to_string(),
            to_id: peer.device_id.clone(),
            content: content.to_string(),
            kind: "clipboard".to_string(),
            sha256: sha256.to_string(),
            ts: now_secs(),
        };
        self.deliver_message(peer, &msg, manual)
    }

    fn deliver_file(
        &self,
        peer: &PeerInfo,
        meta: &crate::protocol::FileMeta,
        path: &Path,
    ) -> Result<(), String> {
        let private_to = if meta.is_private() {
            meta.to_id.as_str()
        } else {
            ""
        };
        secure::send_file_to_peer(
            self,
            &peer.device_id,
            &meta.name,
            &meta.sha256,
            meta.size,
            private_to,
            path,
        )
    }

    fn deliver_recall(&self, peer: &PeerInfo, msg_id: &str) -> Result<(), String> {
        let request = format!(
            "{{\"op\":\"recall\",\"id\":{}}}",
            crate::protocol::json_escape(msg_id)
        );
        secure::rpc_peer(
            self,
            &peer.device_id,
            &request,
            RPC_CONNECT_TIMEOUT,
            RPC_IO_TIMEOUT,
        )
        .map(|_| ())
    }

    fn probe_all(&self) {
        let results = secure::probe_trusted_peers(self);
        let mut changed_any = false;
        for (id, alive) in results {
            if let Some(changed) = self.trust.set_online(&id, alive) {
                crate::app::log_line(&format!(
                    "可信设备 {}（{}）状态变为{}",
                    changed.name,
                    changed.device_id,
                    if alive { "在线" } else { "离线" }
                ));
                self.events
                    .publish(SseEvent::new("peer_update", changed.to_peer_info().to_json()));
                changed_any = true;
            }
        }
        if changed_any {
            self.publish_peers();
        }
    }

    fn notify_all_offline(&self) {
        let notified = secure::notify_trusted_offline(self);
        let total = self.trust.list_detailed().iter().filter(|p| p.online).count();
        crate::app::log_line(&format!("已通知 {notified}/{total} 台可信设备本机离线"));
    }
}

pub use runner::{start_cli, start_gui};
