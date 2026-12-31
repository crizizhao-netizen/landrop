//! 端到端集成测试：在单进程内拉起两个完整 LanDrop 节点（真实 TCP 监听 + HTTP 服务），
//! 验证节点间文字消息、剪贴板同步防回环、流式文件传输/校验/路径穿越防护、鉴权与 SSE 推送。
//!
//! 说明：为避免 UDP 广播在测试环境中的不确定性，节点间互认通过 `POST /api/peers/manual`
//! 完成（等价于生产环境中的「手动添加节点」路径），其余链路与真实运行完全一致。

use landrop::clipboard::{ClipboardBridge, MockClipboard};
use landrop::config::{AppConfig, SecurityMode};
use landrop::discovery::DiscoveryService;
use landrop::protocol::{json_escape, parse_json, sha256_hex};
use landrop::server::{run_http_server, AppState, EventHub};
use landrop::settings::LiveSettings;
use landrop::storage::Storage;
use landrop::transfer;
use landrop::transfers::TransferTracker;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static NODE_SEQ: AtomicU32 = AtomicU32::new(0);

// ===================== 测试节点脚手架 =====================

struct Node {
    state: Arc<AppState>,
    port: u16,
    shutdown: Arc<AtomicBool>,
    http_join: Option<JoinHandle<()>>,
    root: PathBuf,
    mock: Arc<MockClipboard>,
}

impl Node {
    fn start(tag: &str, tweak: impl FnOnce(&mut AppConfig)) -> Node {
        let seq = NODE_SEQ.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "landrop_it_{}_{}_{}",
            std::process::id(),
            tag,
            seq
        ));
        let _ = std::fs::remove_dir_all(&root);

        let mut cfg = AppConfig::default();
        cfg.device_id = format!("node-{tag}-{seq}");
        cfg.device_name = format!("测试节点-{tag}");
        cfg.bind_addr = "127.0.0.1".to_string();
        cfg.download_dir = root.join("downloads");
        cfg.cache_dir = root.join("cache");
        cfg.data_dir = root.join("data");
        cfg.auto_clipboard_sync = true;
        tweak(&mut cfg);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        cfg.http_port = port;

        let storage = Arc::new(Storage::new(
            cfg.download_dir.clone(),
            cfg.cache_dir.clone(),
            cfg.max_messages,
            cfg.max_file_bytes,
        ));
        let live = Arc::new(LiveSettings::new(&cfg));
        let discovery = Arc::new(DiscoveryService::new(cfg.clone()));
        let mock = Arc::new(MockClipboard::new());
        let clipboard = Arc::new(ClipboardBridge::new(
            mock.clone(),
            cfg.auto_clipboard_sync,
            cfg.max_clipboard_bytes,
        ));
        let events = Arc::new(EventHub::new());
        let transfers = Arc::new(TransferTracker::new(Arc::clone(&events)));
        let state = Arc::new(AppState {
            config: cfg,
            storage,
            discovery,
            clipboard,
            events,
            live,
            transfers,
            plane: None,
            guard: None,
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&state);
        let sd = Arc::clone(&shutdown);
        let http_join = thread::Builder::new()
            .name(format!("it-http-{tag}"))
            .spawn(move || run_http_server(st, listener, sd))
            .expect("spawn http thread");

        Node {
            state,
            port,
            shutdown,
            http_join: Some(http_join),
            root,
            mock,
        }
    }

    fn device_id(&self) -> String {
        self.state.config.device_id.clone()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.http_join.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

// ===================== 极简 HTTP 客户端 =====================

struct Resp {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect test node");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n"
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).unwrap();
    if !body.is_empty() {
        stream.write_all(body).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read response");
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("malformed response: {}", String::from_utf8_lossy(&raw)));
    let head = String::from_utf8_lossy(&raw[..sep]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Resp {
        status,
        headers: head,
        body: raw[sep + 4..].to_vec(),
    }
}

fn post_json(port: u16, path: &str, json_body: &str) -> Resp {
    http(
        port,
        "POST",
        path,
        &[("Content-Type", "application/json")],
        json_body.as_bytes(),
    )
}

/// 将 `peer` 以手动节点方式登记到 `node` 的发现表中。
/// 返回登记后的节点 ID：对端可达时探测到的是其真实 `device_id`；
/// 不可达时回退为 `manual_<ip>_<port>` 占位 ID。
fn link_peer(node: &Node, peer: &Node) -> String {
    let body = format!(r#"{{"ip":"127.0.0.1","http_port":{}}}"#, peer.port);
    let resp = post_json(node.port, "/api/peers/manual", &body);
    assert_eq!(resp.status, 200, "add manual peer failed: {}", resp.text());
    let json = parse_json(&resp.text()).expect("peer json");
    json.get("device_id")
        .and_then(|v| v.as_str())
        .expect("device_id in peer response")
        .to_string()
}

fn recv_event(
    rx: &std::sync::mpsc::Receiver<landrop::protocol::SseEvent>,
    name: &str,
    timeout: Duration,
) -> landrop::protocol::SseEvent {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let ev = rx
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("timed out waiting for SSE event `{name}`"));
        if ev.event == name {
            return ev;
        }
    }
}

fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    cond()
}

// ===================== 1. 文字消息广播 =====================

#[test]
fn text_message_broadcast_reaches_peer_storage_and_sse() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});

    let peer_id = link_peer(&a, &b);
    // 对端可达时，手动登记会探测并采用对端真实 device_id，使消息 from_id / to_id 与会话 ID 对齐
    assert_eq!(peer_id, b.device_id());

    let rx_b = b.state.events.subscribe();

    let content = "来自 A 的文字：你好 LanDrop 🚀";
    let payload = format!(
        r#"{{"content":"{}","to_id":"all","kind":"text"}}"#,
        content.replace('"', "\\\"")
    );
    let resp = post_json(a.port, "/api/messages", &payload);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(
        resp.text().contains("\"queued_peers\":1"),
        "expected 1 queued peer, got {}",
        resp.text()
    );
    // 发送端本地也应立即入历史
    assert!(resp.text().contains("queued_peers"));

    // B 端应通过 SSE 实时收到 message 事件（此前可能先收到 sender 的 peer_update，跳过即可）
    let ev = recv_event(&rx_b, "message", Duration::from_secs(5));
    assert!(ev.data.contains(content), "unexpected sse payload: {}", ev.data);

    // B 端历史记录与 SHA-256 校验
    let msgs = b.state.storage.list_messages();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].from_id, a.device_id());
    assert_eq!(msgs[0].from_name, a.state.config.device_name);
    assert_eq!(msgs[0].content, content);
    assert_eq!(msgs[0].kind, "text");
    assert_eq!(msgs[0].sha256, sha256_hex(content.as_bytes()));

    // 幂等去重：重复投递同一消息 ID 不应产生第二条
    let dup = format!(
        r#"{{"id":"{}","from_id":"{}","from_name":"dup","to_id":"all","content":"{}","kind":"text","sha256":"{}","ts":1}}"#,
        msgs[0].id,
        a.device_id(),
        content.replace('"', "\\\""),
        msgs[0].sha256
    );
    let resp2 = post_json(b.port, "/api/messages/ingest", &dup);
    assert_eq!(resp2.status, 200);
    assert!(resp2.text().contains("\"deduped\":true"), "{}", resp2.text());
    assert_eq!(b.state.storage.list_messages().len(), 1);
}

// ===================== 2. 剪贴板同步与防回环 =====================

#[test]
fn clipboard_push_applies_on_remote_and_never_loops_back() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    link_peer(&a, &b);

    assert_eq!(b.mock.current_text(), None, "B 初始剪贴板应为空");

    // 模拟 A 本机复制（Win32 序列号递增）
    let clip_text = "clip-数据-42  hello world";
    a.mock.set_external(clip_text);
    let (detected, hash) = a
        .state
        .clipboard
        .poll_local_change()
        .expect("A 应检测到本机剪贴板变化");
    assert_eq!(detected, clip_text);

    let rx_b = b.state.events.subscribe();

    // 通过 HTTP 触发推送（与工作台「推送本机剪贴板」按钮及自动监听走同一条 transfer 链路）
    let resp = post_json(a.port, "/api/clipboard/push", r#"{"to_id":"all"}"#);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(resp.text().contains("\"queued_peers\":1"), "{}", resp.text());

    // B 端剪贴板应被写入
    assert!(
        wait_until(Duration::from_secs(5), || {
            b.mock.current_text().as_deref() == Some(clip_text)
        }),
        "B 未收到剪贴板内容，当前={:?}",
        b.mock.current_text()
    );

    // 三重防回环：B 轮询不应检测到"新变化"，重复应用同哈希应被抑制
    assert_eq!(
        b.state.clipboard.poll_local_change(),
        None,
        "远端写入触发了 B 的本机轮询回环"
    );
    assert_eq!(
        b.state.clipboard.apply_remote(clip_text, &hash),
        Ok(false),
        "相同哈希的远端剪贴板应被去重"
    );
    assert_eq!(b.state.clipboard.poll_local_change(), None);

    // B 只保存了一条来自 A 的剪贴板消息，没有回推产生的第二条
    let b_msgs = b.state.storage.list_messages();
    assert_eq!(b_msgs.len(), 1, "B 端出现回环消息: {:?}", b_msgs);
    assert_eq!(b_msgs[0].kind, "clipboard");
    assert_eq!(b_msgs[0].content, clip_text);
    assert_eq!(b_msgs[0].from_id, a.device_id());

    // A 端自身历史也应记录本次推送
    let a_clip = a.state.storage.get_latest_clipboard().expect("A 缺少剪贴板记录");
    assert_eq!(a_clip.content, clip_text);

    // B 的 SSE 应收到事件（message / clipboard 至少之一）
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_clip_event = false;
    while Instant::now() < deadline {
        let ev = match rx_b.recv_timeout(Duration::from_millis(300)) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if (ev.event == "message" || ev.event == "clipboard") && ev.data.contains(clip_text) {
            got_clip_event = true;
            break;
        }
    }
    assert!(got_clip_event, "B did not receive SSE event for clipboard");
}

#[test]
fn clipboard_toggle_switches_bridge_and_publishes_config_change() {
    let a = Node::start("a", |_| {});
    let rx = a.state.events.subscribe();

    assert!(a.state.clipboard.is_enabled());
    let resp = post_json(a.port, "/api/clipboard/toggle", r#"{"enabled":false}"#);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(resp.text().contains("\"auto_clipboard_sync\":false"));
    assert!(!a.state.clipboard.is_enabled());

    let ev = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(ev.event, "config_change");
    assert!(ev.data.contains("\"auto_clipboard_sync\":false"));

    // 关闭后本机复制不再被轮询捕获（相当于不会自动推送）
    a.mock.set_external("should-be-ignored");
    assert_eq!(a.state.clipboard.poll_local_change(), None);
}

// ===================== 3. 流式文件传输 =====================

#[test]
fn file_upload_streams_content_sanitizes_name_and_verifies_sha256() {
    let b = Node::start("b", |_| {});
    let rx = b.state.events.subscribe();

    // 300 KB 伪随机内容，覆盖多轮 64KB 流式缓冲
    let content: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let sha = sha256_hex(&content);
    let raw_name = r"..\..\危险 路径/季度报告 2026.txt";
    let name_header = transfer::percent_encode(raw_name);
    let from_name_header = transfer::percent_encode("办公室 A");

    let resp = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[
            ("Content-Type", "application/octet-stream"),
            ("X-Filename", name_header.as_str()),
            ("X-From-Id", "node-a"),
            ("X-From-Name", from_name_header.as_str()),
            ("X-Sha256", sha.as_str()),
        ],
        &content,
    );
    assert_eq!(resp.status, 200, "{}", resp.text());
    let json = parse_json(&resp.text()).expect("file meta json");
    assert_eq!(json.get("name").unwrap().as_str().unwrap(), "季度报告 2026.txt");
    assert_eq!(json.get("sha256").unwrap().as_str().unwrap(), sha);
    assert_eq!(json.get("size").unwrap().as_u64().unwrap(), content.len() as u64);
    assert_eq!(json.get("from_name").unwrap().as_str().unwrap(), "办公室 A");

    let saved_name = json.get("saved_name").unwrap().as_str().unwrap().to_string();
    assert!(
        !saved_name.contains("..") && !saved_name.contains('/') && !saved_name.contains('\\'),
        "保存名未清洗: {saved_name}"
    );
    let saved_path = b.state.storage.download_dir().join(&saved_name);
    assert!(saved_path.starts_with(b.state.storage.download_dir()));
    assert_eq!(std::fs::read(&saved_path).unwrap(), content, "落盘内容不一致");
    assert_eq!(
        std::fs::read_dir(b.state.storage.download_dir()).unwrap().count(),
        1,
        "目录中残留了 .part 临时文件"
    );
    assert_eq!(json.get("direction").unwrap().as_str().unwrap(), "incoming");

    // SSE file_ready
    let ev = recv_event(&rx, "file_ready", Duration::from_secs(2));
    assert!(ev.data.contains("季度报告 2026.txt"));

    // 同名文件再次上传自动编号，不覆盖已有文件
    let resp2 = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[
            ("X-Filename", name_header.as_str()),
            ("X-From-Id", "node-a"),
            ("X-From-Name", from_name_header.as_str()),
        ],
        b"second version",
    );
    assert_eq!(resp2.status, 200, "{}", resp2.text());
    let json2 = parse_json(&resp2.text()).unwrap();
    let saved2 = json2.get("saved_name").unwrap().as_str().unwrap().to_string();
    assert_ne!(saved2, saved_name);
    assert_eq!(std::fs::read(&saved_path).unwrap(), content, "原文件被覆盖");

    // 下载路由：附件头 + 内容一致 + nosniff
    let dl = http(b.port, "GET", &format!("/api/files/{}/download", json.get("id").unwrap().as_str().unwrap()), &[], &[]);
    assert_eq!(dl.status, 200);
    assert_eq!(dl.body, content);
    assert!(dl.headers.to_ascii_lowercase().contains("content-disposition: attachment"));
    assert!(dl.headers.to_ascii_lowercase().contains("x-content-type-options: nosniff"));
}

#[test]
fn file_transfer_progress_events_and_snapshot_api() {
    let b = Node::start("b", |_| {});
    let rx = b.state.events.subscribe();
    let content: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
    let from_name = transfer::percent_encode("另一台电脑");
    let resp = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[
            ("Content-Type", "application/octet-stream"),
            ("X-Filename", "progress-demo.bin"),
            ("X-From-Id", "node-remote"),
            ("X-From-Name", from_name.as_str()),
        ],
        &content,
    );
    assert_eq!(resp.status, 200, "{}", resp.text());

    // 其它设备发来的文件应产生 direction=receive 的 transfer 进度事件，
    // 并最终以 status=done、done=total=文件大小 收尾
    let mut saw_transfer = false;
    let mut saw_done = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let Ok(ev) = rx.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        if ev.event != "transfer" || !ev.data.contains("progress-demo.bin") {
            continue;
        }
        assert!(ev.data.contains("\"direction\":\"receive\""), "{}", ev.data);
        assert!(ev.data.contains("\"peer_name\":\"另一台电脑\""), "{}", ev.data);
        saw_transfer = true;
        if ev.data.contains("\"status\":\"done\"") {
            assert!(ev.data.contains("\"done\":200000"), "{}", ev.data);
            assert!(ev.data.contains("\"total\":200000"), "{}", ev.data);
            saw_done = true;
            break;
        }
    }
    assert!(saw_transfer, "应推送接收方向的 transfer 事件");
    assert!(saw_done, "应推送 transfer done 事件");

    // 快照接口返回 JSON 数组，且包含刚完成的传输（供页面刷新 / 断线重连恢复）
    let snap = http(b.port, "GET", "/api/transfers", &[], &[]);
    assert_eq!(snap.status, 200);
    let text = snap.text();
    assert!(text.starts_with('[') && text.ends_with(']'), "{text}");
    assert!(text.contains("progress-demo.bin"), "{text}");

    // 本机界面上传（X-From-Id = 本机 device_id）不产生服务器接收进度，避免界面出现重复两行
    let local_id = b.state.config.device_id.clone();
    let resp2 = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[("X-Filename", "local-upload.bin"), ("X-From-Id", local_id.as_str())],
        b"local",
    );
    assert_eq!(resp2.status, 200, "{}", resp2.text());
    let snap2 = http(b.port, "GET", "/api/transfers", &[], &[]);
    assert!(!snap2.text().contains("local-upload.bin"), "本机上传不应进入接收进度: {}", snap2.text());
}

#[test]
fn file_upload_with_bad_sha256_is_rejected_and_leaves_nothing() {
    let b = Node::start("b", |_| {});
    let content = b"tampered payload";
    let resp = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[
            ("X-Filename", "report.txt"),
            ("X-Sha256", "0000000000000000000000000000000000000000000000000000000000000000"),
        ],
        content,
    );
    assert_eq!(resp.status, 400, "{}", resp.text());
    assert!(resp.text().contains("sha256 mismatch"), "{}", resp.text());
    assert!(b.state.storage.list_files().is_empty());
    assert_eq!(
        std::fs::read_dir(b.state.storage.download_dir()).unwrap().count(),
        0,
        "校验失败后残留了临时文件"
    );
}

#[test]
fn file_upload_over_limit_and_path_traversal_are_blocked() {
    let b = Node::start("b", |cfg| {
        cfg.max_file_bytes = 1024;
    });

    // 超过大小限制 → 413
    let big = vec![7u8; 2048];
    let resp = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[("X-Filename", "big.bin")],
        &big,
    );
    assert_eq!(resp.status, 413, "{}", resp.text());
    assert!(b.state.storage.list_files().is_empty());

    // 路径穿越 + Windows 保留名 → 清洗为 `_CON.txt`，且必须落在下载目录内
    let evil_name = transfer::percent_encode("../../CON.txt");
    let resp = http(
        b.port,
        "POST",
        "/api/files/upload",
        &[("X-Filename", evil_name.as_str())],
        b"ok",
    );
    assert_eq!(resp.status, 200, "{}", resp.text());
    let meta = parse_json(&resp.text()).unwrap();
    assert_eq!(meta.get("name").unwrap().as_str(), Some("_CON.txt"));
    assert_eq!(meta.get("saved_name").unwrap().as_str(), Some("_CON.txt"));

    let dir = b.state.storage.download_dir().to_path_buf();
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].parent().unwrap(), dir.as_path());
    assert_eq!(files[0].file_name().unwrap(), "_CON.txt");
    // 上级目录未被写入任何文件
    assert!(!dir.parent().unwrap().join("CON.txt").exists());
}

#[test]
fn file_upload_then_relay_to_peer_and_delete() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    let peer_b_id = link_peer(&a, &b);

    let content: Vec<u8> = (0..120_000u32).map(|i| (i % 199) as u8).collect();
    let sha = sha256_hex(&content);
    let resp = http(
        a.port,
        "POST",
        "/api/files/upload",
        &[
            ("X-Filename", &transfer::percent_encode("合同 草案.pdf")),
            ("X-Target-Peer", peer_b_id.as_str()),
            ("X-Sha256", sha.as_str()),
        ],
        &content,
    );
    assert_eq!(resp.status, 200, "{}", resp.text());

    // A 本地先落盘，再中继到 B
    assert_eq!(a.state.storage.list_files().len(), 1);
    let a_meta = a.state.storage.list_files().remove(0);
    // 发送端记录：目标对端真实 device_id；接收端记录：本机 device_id（经 X-Private-To 中继）
    assert_eq!(a_meta.to_id, peer_b_id, "发送端未记录定向接收方");
    assert!(a_meta.is_private());
    assert!(
        wait_until(Duration::from_secs(8), || b.state.storage.list_files().len() == 1),
        "B 未收到中继文件"
    );
    let b_meta = b.state.storage.list_files().remove(0);
    assert_eq!(b_meta.name, "合同 草案.pdf");
    assert_eq!(b_meta.size, content.len() as u64);
    assert_eq!(b_meta.sha256, sha);
    assert_eq!(b_meta.from_id, a.device_id(), "中继后发送方应保持为源设备");
    assert_eq!(b_meta.to_id, b.device_id(), "接收端未收到私聊标记");
    assert!(b_meta.is_private());
    let (_, b_path) = b.state.storage.get_file(&b_meta.id).unwrap();
    assert_eq!(std::fs::read(&b_path).unwrap(), content);
    // 中继不产生回环：B 只有 1 个文件
    thread::sleep(Duration::from_millis(300));
    assert_eq!(b.state.storage.list_files().len(), 1);

    // 删除接口：磁盘与索引同时清理
    let file_id = a.state.storage.list_files()[0].id.clone();
    let resp = http(a.port, "DELETE", &format!("/api/files/{file_id}"), &[], &[]);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(a.state.storage.list_files().is_empty());
    let a_dir = a.state.storage.download_dir().to_path_buf();
    assert_eq!(std::fs::read_dir(&a_dir).unwrap().count(), 0, "删除后磁盘文件仍在");
}

#[test]
fn private_file_is_isolated_from_group_broadcast_on_receiver() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    let peer_b_id = link_peer(&a, &b);
    assert_eq!(peer_b_id, b.device_id());

    // 1) 群聊文件（目标 all）→ 两端都不带 to_id
    let group_resp = http(
        a.port,
        "POST",
        "/api/files/upload",
        &[
            ("X-Filename", &transfer::percent_encode("群公告.txt")),
            ("X-Target-Peer", "all"),
        ],
        b"group-broadcast",
    );
    assert_eq!(group_resp.status, 200, "{}", group_resp.text());
    let group_json = parse_json(&group_resp.text()).unwrap();
    assert_eq!(group_json.get("to_id").and_then(|v| v.as_str()), Some(""));
    let group_id = group_json.get("id").unwrap().as_str().unwrap().to_string();

    // 2) 私聊文件（目标为 B 的 device_id）→ A 端记录 B 的 ID，B 端记录自己的 ID
    let private_resp = http(
        a.port,
        "POST",
        "/api/files/upload",
        &[
            ("X-Filename", &transfer::percent_encode("私密报价单.pdf")),
            ("X-Target-Peer", peer_b_id.as_str()),
        ],
        b"for-your-eyes-only",
    );
    assert_eq!(private_resp.status, 200, "{}", private_resp.text());
    let private_json = parse_json(&private_resp.text()).unwrap();
    assert_eq!(
        private_json.get("to_id").and_then(|v| v.as_str()),
        Some(peer_b_id.as_str()),
        "发送端响应缺少定向标记"
    );
    let private_id = private_json.get("id").unwrap().as_str().unwrap().to_string();

    assert!(
        wait_until(Duration::from_secs(8), || b.state.storage.list_files().len() == 2),
        "B 未收齐两个中继文件"
    );

    // A 端（发送方）记录
    let a_group = a.state.storage.get_file(&group_id).unwrap().0;
    let a_private = a.state.storage.get_file(&private_id).unwrap().0;
    assert!(!a_group.is_private(), "群文件被误标为私聊");
    assert_eq!(a_private.to_id, peer_b_id, "A 端私聊文件未记录目标设备");

    // B 端（接收方）记录：私聊文件的 to_id 为 B 自己，群文件为空
    let b_files = b.state.storage.list_files();
    let b_group = b_files.iter().find(|f| f.name == "群公告.txt").unwrap();
    let b_private = b_files.iter().find(|f| f.name == "私密报价单.pdf").unwrap();
    assert_eq!(b_private.to_id, b.device_id(), "接收端未保留私聊标记");
    assert!(b_private.is_private());
    assert_eq!(b_private.from_id, a.device_id());
    assert!(!b_group.is_private(), "接收端群文件被误标为私聊");
    assert_eq!(b_group.to_id, "");
    // 私聊文件只送达目标设备，不产生回环（B 端恰好 2 个文件，A 端也恰好 2 个）
    thread::sleep(Duration::from_millis(300));
    assert_eq!(b.state.storage.list_files().len(), 2);
    assert_eq!(a.state.storage.list_files().len(), 2);

    // HTTP 接口返回的 JSON 必须携带 to_id，供前端区分会话
    let listed = http(b.port, "GET", "/api/files", &[], &[]);
    assert_eq!(listed.status, 200);
    assert!(listed.text().contains("\"to_id\":\""), "文件列表缺少 to_id 字段");
}

// ===================== 4. 安全模式与鉴权 =====================

#[test]
fn paired_mode_requires_token_for_api_and_sse() {
    let b = Node::start("b", |cfg| {
        cfg.security_mode = SecurityMode::Paired;
        cfg.pin = "482913".to_string();
    });

    // 健康检查为公开路由
    let health = http(b.port, "GET", "/api/health", &[], &[]);
    assert_eq!(health.status, 200);
    assert!(health.text().contains("\"auth_required\":true"), "{}", health.text());

    // 无令牌访问 API → 401
    let denied = http(b.port, "GET", "/api/peers", &[], &[]);
    assert_eq!(denied.status, 401, "{}", denied.text());
    let denied_post = post_json(b.port, "/api/messages", r#"{"content":"x","to_id":"all"}"#);
    assert_eq!(denied_post.status, 401);
    assert!(b.state.storage.list_messages().is_empty());

    // 错误令牌 → 401
    let wrong = http(b.port, "GET", "/api/peers", &[("X-LanDrop-Token", "000000")], &[]);
    assert_eq!(wrong.status, 401);

    // 正确令牌（Header）→ 200
    let ok = http(b.port, "GET", "/api/peers", &[("X-LanDrop-Token", "482913")], &[]);
    assert_eq!(ok.status, 200, "{}", ok.text());

    // 页面路由公开，但带正确 ?token= 时下发 HttpOnly Cookie
    let page = http(b.port, "GET", "/?token=482913", &[], &[]);
    assert_eq!(page.status, 200);
    let headers_lc = page.headers.to_ascii_lowercase();
    assert!(headers_lc.contains("set-cookie: landrop_token=482913"), "{}", page.headers);
    assert!(headers_lc.contains("httponly"));
    assert!(page.text().contains("<!DOCTYPE html") || page.text().to_ascii_lowercase().contains("<html"));

    // Cookie 也可用于鉴权
    let via_cookie = http(b.port, "GET", "/api/peers", &[("Cookie", "landrop_token=482913")], &[]);
    assert_eq!(via_cookie.status, 200);

    // 未授权访问 SSE 路由 → 401
    let sse_denied = http(b.port, "GET", "/api/events", &[], &[]);
    assert_eq!(sse_denied.status, 401);

    // SSE 通过查询参数携带 token 可建立连接（SSE 为长连接，只校验响应头）
    let mut stream = TcpStream::connect(("127.0.0.1", b.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(400)))
        .unwrap();
    stream
        .write_all(b"GET /api/events?token=482913 HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    stream.flush().unwrap();
    let mut acc = Vec::new();
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !String::from_utf8_lossy(&acc).contains(": connected") {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => acc.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    let head = String::from_utf8_lossy(&acc).into_owned();
    assert!(head.starts_with("HTTP/1.1 200"), "SSE 鉴权失败: {head}");
    assert!(
        head.to_ascii_lowercase().contains("content-type: text/event-stream"),
        "{head}"
    );
}

// ===================== 5. 静态资源与 SSE 实时流 =====================

#[test]
fn embedded_web_ui_is_served_from_single_binary() {
    let a = Node::start("a", |_| {});

    let index = http(a.port, "GET", "/", &[], &[]);
    assert_eq!(index.status, 200);
    let html = index.text();
    assert!(html.contains("app.js") && html.contains("styles.css"), "index.html 未引用静态资源");
    assert!(index.headers.to_ascii_lowercase().contains("text/html"));

    let css = http(a.port, "GET", "/styles.css", &[], &[]);
    assert_eq!(css.status, 200);
    assert!(css.headers.to_ascii_lowercase().contains("text/css"));
    assert!(!css.body.is_empty());

    let js = http(a.port, "GET", "/app.js", &[], &[]);
    assert_eq!(js.status, 200);
    assert!(js.headers.to_ascii_lowercase().contains("javascript"));
    assert!(js.text().contains("/api/events"));

    // 前端订阅的事件名必须都能在后端找到发布点（防止前后端契约漂移）
    // 说明：`clipboard` 事件与 `message` 事件携带同一份消息体，新版前端只订阅 `message`
    // 以避免同一条剪贴板消息被渲染两次。
    let js_text = js.text();
    for evt in ["peer_update", "peers", "message", "file_ready", "file_deleted", "config_change", "message_deleted", "messages_cleared", "transfer"] {
        assert!(
            js_text.contains(&format!("addEventListener('{evt}'")),
            "前端未订阅后端会发布的事件 {evt}"
        );
    }

    // QQ 风格工作台的关键结构与前端脚本使用的 DOM id 必须一一对应
    for id in [
        "conv-list", "messages-feed", "transfer-panel", "message-input", "send-message-btn", "file-input",
        "drop-overlay", "auth-modal", "pin-input", "clipboard-toggle", "push-clipboard-btn",
        "manual-peer-form", "toast-container", "chat-title", "chat-avatar",
        "exit-app-btn", "exit-overlay", "clear-conv-btn", "send-image-btn", "image-input",
        "image-viewer", "viewer-img", "viewer-close-btn", "viewer-download",
        "settings-btn", "settings-modal", "settings-form", "settings-close-btn",
        "settings-cancel-btn", "settings-save-btn", "settings-error", "settings-usage",
        "set-download-dir", "set-cache-dir", "open-download-dir-btn", "open-cache-dir-btn",
        "clear-cache-btn",
    ] {
        assert!(html.contains(&format!("id=\"{id}\"")), "index.html 缺少元素 id={id}");
        assert!(js_text.contains(&format!("'{id}'")), "app.js 未引用元素 id={id}");
    }
    // 工作台前端应包含上传、下载、鉴权等关键接口约定
    assert!(js_text.contains("/api/files/upload"), "前端缺少文件上传调用");
    assert!(js_text.contains("/api/transfers"), "前端缺少传输进度快照接口调用");
    assert!(js_text.contains("fmtSpeed"), "前端缺少传输速度格式化");
    assert!(js_text.contains("handlePasteFiles"), "前端缺少粘贴任意文件处理");
    assert!(js_text.contains("X-Landrop-Token"), "前端缺少鉴权头部");
    assert!(js_text.contains("/download"), "前端缺少文件下载链接");
    assert!(js_text.contains("/raw"), "前端缺少图片内联预览地址");
    assert!(js_text.contains("/api/shutdown"), "前端缺少退出程序接口调用");
    assert!(js_text.contains("/api/settings"), "前端缺少设置接口调用");
    assert!(js_text.contains("/api/settings/clear-cache"), "前端缺少清理缓存接口调用");
    assert!(js_text.contains("/api/settings/open-folder"), "前端缺少打开目录接口调用");
    assert!(js_text.contains("MAX_CONCURRENT_UPLOADS"), "前端缺少上传并发上限控制");
    assert!(js_text.contains("to_id"), "前端未使用文件定向标记 to_id");
    assert!(js_text.contains("data-del-msg"), "前端缺少消息删除按钮");
    assert!(js_text.contains("data-preview-file"), "前端缺少图片预览触发");
    assert!(js_text.contains("/api/messages/clear"), "前端缺少清空会话接口调用");

    let unknown = http(a.port, "GET", "/definitely-not-exist", &[], &[]);
    assert_eq!(unknown.status, 404);
}

#[test]
fn sse_route_streams_live_events() {
    let a = Node::start("a", |_| {});

    let mut stream = TcpStream::connect(("127.0.0.1", a.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    stream
        .write_all(b"GET /api/events HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    stream.flush().unwrap();

    // 服务端应立即写出 SSE 响应头与 ": connected" 注释
    let mut acc = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !String::from_utf8_lossy(&acc).contains(": connected") {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => acc.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    let head = String::from_utf8_lossy(&acc).into_owned();
    assert!(head.contains("text/event-stream"), "SSE 响应头缺失: {head}");
    assert!(head.contains(": connected"), "SSE 初始注释缺失: {head}");

    // 触发一条消息事件
    let resp = post_json(a.port, "/api/messages", r#"{"content":"sse-live-ping","to_id":"all"}"#);
    assert_eq!(resp.status, 200);

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut text = String::from_utf8_lossy(&acc).into_owned();
    while Instant::now() < deadline && !text.contains("event: message") {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                text = String::from_utf8_lossy(&acc).into_owned();
            }
            Err(_) => {}
        }
    }
    assert!(text.contains("event: message"), "未收到 SSE message 事件: {text}");
    assert!(text.contains("sse-live-ping"), "SSE 事件未携带消息内容: {text}");
}

// ===================== 6. 节点信息与手动节点探测 =====================

#[test]
fn health_endpoint_exposes_identity_and_lan_info() {
    let a = Node::start("健康节点", |_| {});
    let resp = http(a.port, "GET", "/api/health", &[], &[]);
    assert_eq!(resp.status, 200);
    let json = parse_json(&resp.text()).expect("health json");

    assert_eq!(json.get("ok").unwrap().as_bool(), Some(true));
    assert_eq!(json.get("device_id").unwrap().as_str(), Some(a.device_id().as_str()));
    assert_eq!(json.get("device_name").unwrap().as_str(), Some("测试节点-健康节点"));
    assert_eq!(json.get("http_port").unwrap().as_u16(), Some(a.port));
    assert_eq!(json.get("auth_required").unwrap().as_bool(), Some(false));
    assert_eq!(json.get("auto_clipboard_sync").unwrap().as_bool(), Some(true));
    assert_eq!(json.get("discovery").unwrap().as_bool(), Some(false));
    assert_eq!(json.get("room_code").unwrap().as_str(), Some("default"));
    // lan_urls 字段存在（即使无局域网网卡也应为数组/null）
    assert!(resp.text().contains("\"lan_urls\":"));
}

#[test]
fn manual_peer_registration_probes_health_and_rejects_bad_input() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});

    // 正常登记：应通过 /api/health 探测到 B 的名称，并采用 B 的真实 device_id
    let body = format!(r#"{{"ip":"127.0.0.1","http_port":{}}}"#, b.port);
    let resp = post_json(a.port, "/api/peers/manual", &body);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(resp.text().contains("测试节点-b"), "未探测到对端名称: {}", resp.text());
    let peer_json = parse_json(&resp.text()).expect("peer json");
    let peer_id = peer_json
        .get("device_id")
        .and_then(|v| v.as_str())
        .expect("device_id")
        .to_string();
    assert_eq!(peer_id, b.device_id(), "手动登记应使用对端真实 device_id");

    // 双向手动登记后，私聊消息的 from_id / to_id 与两端会话 ID 完全一致（手动模式也能只发单人）
    let b_peer_id = link_peer(&b, &a);
    assert_eq!(b_peer_id, a.device_id());
    let direct = format!(r#"{{"content":"manual-direct-ping","to_id":"{peer_id}"}}"#);
    assert_eq!(post_json(a.port, "/api/messages", &direct).status, 200);
    assert!(
        wait_until(Duration::from_secs(3), || {
            b.state
                .storage
                .list_messages()
                .iter()
                .any(|m| m.content == "manual-direct-ping" && m.from_id == a.device_id() && m.to_id == peer_id)
        }),
        "B 端未收到私聊消息或字段不匹配"
    );
    let reply = format!(r#"{{"content":"manual-direct-pong","to_id":"{b_peer_id}"}}"#);
    assert_eq!(post_json(b.port, "/api/messages", &reply).status, 200);
    assert!(
        wait_until(Duration::from_secs(3), || {
            a.state
                .storage
                .list_messages()
                .iter()
                .any(|m| m.content == "manual-direct-pong" && m.from_id == b.device_id() && m.to_id == a.device_id())
        }),
        "A 端未收到私聊回复或字段不匹配"
    );

    // 节点列表接口应能查到
    let peers = http(a.port, "GET", "/api/peers", &[], &[]).text();
    assert!(peers.contains(&b.port.to_string()), "peers={peers}");

    // 非法 IP → 400
    let bad = post_json(a.port, "/api/peers/manual", r#"{"ip":"not-an-ip","http_port":18080}"#);
    assert_eq!(bad.status, 400, "{}", bad.text());

    // 缺少 ip → 400
    let bad2 = post_json(a.port, "/api/peers/manual", r#"{"http_port":18080}"#);
    assert_eq!(bad2.status, 400);
}

// ===================== 6.1 隐私默认值、手动连接与单向送达 =====================

#[test]
fn privacy_defaults_disable_discovery_and_clipboard_sync() {
    let cfg = AppConfig::default();
    assert!(!cfg.discovery, "默认应关闭 UDP 广播发现（隐私模式）");
    assert!(!cfg.auto_clipboard_sync, "默认应关闭自动剪贴板同步");
}

#[test]
fn manual_peer_rejects_unreachable_endpoint() {
    let a = Node::start("a", |_| {});
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = l.local_addr().unwrap().port();
    drop(l);
    let body = format!(r#"{{"ip":"127.0.0.1","http_port":{dead_port}}}"#);
    let resp = post_json(a.port, "/api/peers/manual", &body);
    assert_eq!(resp.status, 400, "{}", resp.text());
    assert!(resp.text().contains("无法连接"), "{}", resp.text());
    assert!(a.state.discovery.list_peers().is_empty(), "不可达节点不应被登记为在线");
}

#[test]
fn one_sided_manual_add_delivers_and_sender_appears_on_receiver() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    // 只有 A 手动添加 B；B 没有添加 A —— 模拟「单向手动添加 / 对方搜不到我」
    let b_id = link_peer(&a, &b);
    let rx_b = b.state.events.subscribe();
    let direct = format!(r#"{{"content":"one-sided-hello","to_id":"{b_id}"}}"#);
    let resp = post_json(a.port, "/api/messages", &direct);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(
        resp.text().contains("\"delivered\":1"),
        "私聊应同步确认送达: {}",
        resp.text()
    );

    let ev = recv_event(&rx_b, "message", Duration::from_secs(5));
    assert!(ev.data.contains("one-sided-hello"));

    // B 自动登记发送方 A（含真实端口），会话可见，且可直接回复
    let peers = b.state.discovery.list_peers();
    let pa = peers
        .iter()
        .find(|p| p.device_id == a.device_id())
        .expect("接收端应自动登记发送方，否则消息在界面上不可见");
    assert_eq!(pa.http_port, a.port);
    assert_eq!(pa.name, a.state.config.device_name);

    let reply = format!(r#"{{"content":"reply-ok","to_id":"{}"}}"#, a.device_id());
    let r2 = post_json(b.port, "/api/messages", &reply);
    assert_eq!(r2.status, 200, "{}", r2.text());
    assert!(r2.text().contains("\"delivered\":1"), "{}", r2.text());
}

#[test]
fn auto_clipboard_from_peer_is_ignored_when_receiver_sync_disabled() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |c| c.auto_clipboard_sync = false);
    link_peer(&a, &b);
    let peer_b = a.state.discovery.find_peer(&b.device_id()).unwrap();

    // 对方自动同步推来的剪贴板：B 未开启自动同步 → 直接忽略，不入历史、不写剪贴板
    let auto_hash = sha256_hex(b"auto-clip");
    transfer::push_clipboard_to_peer(
        &peer_b, "auto-clip", "node-x", "X", &auto_hash, None, 18080, false,
    )
    .unwrap();
    assert!(
        b.state.storage.list_messages().is_empty(),
        "未开启自动同步时不应接收对方的自动剪贴板广播"
    );
    assert_eq!(b.mock.current_text(), None);

    // 对方手动点击「推送」：作为普通消息接收展示，但依然不改写本机剪贴板
    let manual_hash = sha256_hex(b"manual-clip");
    transfer::push_clipboard_to_peer(
        &peer_b, "manual-clip", "node-x", "X", &manual_hash, None, 18080, true,
    )
    .unwrap();
    let msgs = b.state.storage.list_messages();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].content, "manual-clip");
    assert_eq!(msgs[0].kind, "clipboard");
    assert_eq!(b.mock.current_text(), None);
}

// ===================== 7. 请求格式错误处理 =====================

#[test]
fn malformed_requests_are_rejected_cleanly() {
    let a = Node::start("a", |_| {});

    // 非法 JSON
    let bad = post_json(a.port, "/api/messages", "{not json");
    assert_eq!(bad.status, 400, "{}", bad.text());

    // 缺少 content
    let missing = post_json(a.port, "/api/messages", r#"{"to_id":"all"}"#);
    assert_eq!(missing.status, 400, "{}", missing.text());

    // 上传缺少 Content-Length（手写裸请求，不带 body）
    let mut stream = TcpStream::connect(("127.0.0.1", a.port)).unwrap();
    stream
        .write_all(b"POST /api/files/upload HTTP/1.1\r\nHost: localhost\r\nX-Filename: x.txt\r\nConnection: close\r\n\r\n")
        .unwrap();
    stream.flush().unwrap();
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 411"), "{}", text);

    // 服务仍存活，可继续处理请求
    let health = http(a.port, "GET", "/api/health", &[], &[]);
    assert_eq!(health.status, 200);
}

// ===================== 8. 本机退出接口 =====================

#[test]
fn shutdown_endpoint_sets_runtime_flag_and_is_idempotent() {
    let a = Node::start("sd", |_| {});
    landrop::runtime::reset_shutdown();
    assert!(!landrop::runtime::shutdown_requested());

    let resp = http(a.port, "POST", "/api/shutdown", &[], &[]);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(resp.text().contains("shutting_down"), "{}", resp.text());
    assert!(landrop::runtime::shutdown_requested(), "退出标志未置位");

    // 再次调用保持幂等，且服务在测试节点未自行退出前仍能响应（退出由主循环轮询标志完成）
    let again = http(a.port, "POST", "/api/shutdown", &[], &[]);
    assert_eq!(again.status, 200);
    assert!(landrop::runtime::shutdown_requested());

    // 复位，避免影响同进程内其它用例
    landrop::runtime::reset_shutdown();
}

// ===================== 9. 消息删除 / 撤回 / 清空 =====================

fn post_text(port: u16, content: &str, to_id: &str) -> String {
    let payload = format!(
        r#"{{"content":"{}","to_id":"{}","kind":"text"}}"#,
        content.replace('"', "\\\""),
        to_id
    );
    let resp = post_json(port, "/api/messages", &payload);
    assert_eq!(resp.status, 200, "send message failed: {}", resp.text());
    parse_json(&resp.text())
        .expect("message json")
        .get("message")
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_str())
        .expect("message id")
        .to_string()
}

#[test]
fn message_delete_recalls_on_peer_and_received_delete_is_local_only() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    link_peer(&a, &b);
    let rx_b = b.state.events.subscribe();

    // A 发到群聊，B 应收到
    let msg_id = post_text(a.port, "待撤回消息", "all");
    assert!(wait_until(Duration::from_secs(3), || {
        b.state.storage.list_messages().iter().any(|m| m.id == msg_id)
    }));

    // A 撤回：本机立即删除，并通知 B 同步删除
    let del = http(a.port, "DELETE", &format!("/api/messages/{msg_id}"), &[], &[]);
    assert_eq!(del.status, 200, "{}", del.text());
    assert!(del.text().contains("\"deleted\":true"), "{}", del.text());
    assert!(del.text().contains("\"recall_targets\":1"), "{}", del.text());
    assert!(a.state.storage.list_messages().iter().all(|m| m.id != msg_id));

    let ev = recv_event(&rx_b, "message_deleted", Duration::from_secs(5));
    assert!(ev.data.contains(&msg_id), "{}", ev.data);
    assert!(wait_until(Duration::from_secs(3), || {
        b.state.storage.list_messages().iter().all(|m| m.id != msg_id)
    }));

    // 删除不存在的消息保持幂等
    let again = http(a.port, "DELETE", &format!("/api/messages/{msg_id}"), &[], &[]);
    assert_eq!(again.status, 200);
    assert!(again.text().contains("\"deleted\":false"), "{}", again.text());

    // B 删除「A 发来的消息」只清本机，不回头影响 A
    let msg2 = post_text(a.port, "对方发来的消息", "all");
    assert!(wait_until(Duration::from_secs(3), || {
        b.state.storage.list_messages().iter().any(|m| m.id == msg2)
    }));
    let del_b = http(b.port, "DELETE", &format!("/api/messages/{msg2}"), &[], &[]);
    assert_eq!(del_b.status, 200, "{}", del_b.text());
    assert!(b.state.storage.list_messages().iter().all(|m| m.id != msg2));
    assert!(
        a.state.storage.list_messages().iter().any(|m| m.id == msg2),
        "对方删除不应影响发送方本机记录"
    );
}

#[test]
fn clear_messages_only_clears_target_conversation_locally() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    let peer_id = link_peer(&a, &b);
    let rx_a = a.state.events.subscribe();

    let _group_id = post_text(a.port, "群聊消息", "all");
    let _private_id = post_text(a.port, "私聊消息", &peer_id);
    assert_eq!(a.state.storage.list_messages().len(), 2);

    // 清空群聊：只删群消息，私聊保留
    let resp = post_json(a.port, "/api/messages/clear", r#"{"to_id":"all"}"#);
    assert_eq!(resp.status, 200, "{}", resp.text());
    assert!(resp.text().contains("\"cleared\":1"), "{}", resp.text());
    let left = a.state.storage.list_messages();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].to_id, peer_id);
    let ev = recv_event(&rx_a, "messages_cleared", Duration::from_secs(5));
    assert!(ev.data.contains("\"to_id\":\"all\""), "{}", ev.data);

    // 清空私聊：只删双方之间的私聊消息
    let resp2 = post_json(a.port, "/api/messages/clear", &format!(r#"{{"to_id":"{peer_id}"}}"#));
    assert_eq!(resp2.status, 200, "{}", resp2.text());
    assert!(resp2.text().contains("\"cleared\":1"), "{}", resp2.text());
    assert!(a.state.storage.list_messages().is_empty());

    // 对方 B 的记录不受 A 清空操作影响
    assert!(
        wait_until(Duration::from_secs(3), || b.state.storage.list_messages().len() == 2),
        "B 应保留自己的历史记录"
    );

    // 空会话清空返回 0，不报错
    let resp3 = post_json(a.port, "/api/messages/clear", r#"{"to_id":"all"}"#);
    assert_eq!(resp3.status, 200);
    assert!(resp3.text().contains("\"cleared\":0"), "{}", resp3.text());
}

// ===================== 10. 图片内联预览 =====================

#[test]
fn image_raw_preview_is_inline_and_non_images_are_rejected() {
    let a = Node::start("a", |_| {});

    let png: &[u8] = b"\x89PNG\r\n\x1a\nfake-image-bytes-for-preview";
    let up = http(
        a.port,
        "POST",
        "/api/files/upload",
        &[("X-Filename", "photo.png"), ("X-From-Id", "node-a"), ("X-From-Name", "A")],
        png,
    );
    assert_eq!(up.status, 200, "{}", up.text());
    let meta = parse_json(&up.text()).expect("file meta json");
    let id = meta.get("id").and_then(|v| v.as_str()).expect("file id").to_string();
    assert_eq!(meta.get("mime").and_then(|v| v.as_str()), Some("image/png"));

    let raw = http(a.port, "GET", &format!("/api/files/{id}/raw"), &[], &[]);
    assert_eq!(raw.status, 200, "{}", raw.text());
    let raw_head = raw.headers.to_ascii_lowercase();
    assert!(raw_head.contains("content-type: image/png"), "{}", raw.headers);
    assert!(raw_head.contains("content-disposition: inline"), "{}", raw.headers);
    assert!(raw_head.contains("content-security-policy:"), "{}", raw.headers);
    assert!(raw_head.contains("sandbox"), "{}", raw.headers);
    assert_eq!(raw.body, png);

    // 下载接口仍为附件形式
    let dl = http(a.port, "GET", &format!("/api/files/{id}/download"), &[], &[]);
    assert_eq!(dl.status, 200);
    assert!(
        dl.headers.to_ascii_lowercase().contains("content-disposition: attachment"),
        "{}",
        dl.headers
    );

    // 非图片类型（含 SVG）不允许内联预览
    for (name, body) in [("note.txt", &b"hello"[..]), ("vec.svg", &b"<svg></svg>"[..])] {
        let up2 = http(a.port, "POST", "/api/files/upload", &[("X-Filename", name)], body);
        assert_eq!(up2.status, 200, "{}", up2.text());
        let id2 = parse_json(&up2.text())
            .unwrap()
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap()
            .to_string();
        let raw2 = http(a.port, "GET", &format!("/api/files/{id2}/raw"), &[], &[]);
        assert_eq!(raw2.status, 415, "{name}: {}", raw2.text());
        assert!(raw2.text().contains("only raster images"), "{}", raw2.text());
    }
}

// ===================== 11. 在线 / 离线状态刷新 =====================

#[test]
fn peer_presence_bye_marks_offline_and_inbound_restores_online() {
    let a = Node::start("a", |_| {});
    let b = Node::start("b", |_| {});
    let peer_id = link_peer(&a, &b);
    assert!(a.state.discovery.find_peer(&peer_id).unwrap().online);

    // 轻量存活探测：运行中的节点为 true，未监听端口为 false
    assert!(transfer::probe_peer_alive("127.0.0.1", b.port));
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    assert!(!transfer::probe_peer_alive("127.0.0.1", closed_port));

    // B 正常退出前通知 A：A 立即标记 B 离线并推送 peer_update
    let rx_a = a.state.events.subscribe();
    let bye = post_json(
        a.port,
        "/api/peers/bye",
        &format!(r#"{{"device_id":"{}"}}"#, b.device_id()),
    );
    assert_eq!(bye.status, 200, "{}", bye.text());
    assert!(bye.text().contains("\"offline\":true"), "{}", bye.text());
    assert!(!a.state.discovery.find_peer(&peer_id).unwrap().online);
    let ev = recv_event(&rx_a, "peer_update", Duration::from_secs(5));
    assert!(ev.data.contains("\"online\":false"), "{}", ev.data);

    // 重复 bye 幂等
    let bye2 = post_json(
        a.port,
        "/api/peers/bye",
        &format!(r#"{{"device_id":"{}"}}"#, b.device_id()),
    );
    assert_eq!(bye2.status, 200);
    assert!(bye2.text().contains("\"offline\":false"), "{}", bye2.text());

    // 未知节点 bye 不应报错
    let bye3 = post_json(a.port, "/api/peers/bye", r#"{"device_id":"node-not-exist"}"#);
    assert_eq!(bye3.status, 200);

    // B 先登记 A，再发消息给 A：A 收到入站请求后把 B 恢复为在线并推送 peer_update
    link_peer(&b, &a);
    let rx_a2 = a.state.events.subscribe();
    let msg = post_json(
        b.port,
        "/api/messages",
        &format!(
            r#"{{"content":"我回来了","to_id":"{}","kind":"text"}}"#,
            a.device_id()
        ),
    );
    assert_eq!(msg.status, 200, "{}", msg.text());
    let ev2 = recv_event(&rx_a2, "peer_update", Duration::from_secs(5));
    assert!(ev2.data.contains("\"online\":true"), "{}", ev2.data);
    assert!(a.state.discovery.find_peer(&peer_id).unwrap().online);
}


// ===================== 12. 设置（精简版）：保存目录 / 缓存目录 / 清理缓存 =====================

#[test]
fn settings_get_update_persist_and_hot_apply_dirs() {
    let a = Node::start("a", |_| {});
    let resp = http(a.port, "GET", "/api/settings", &[], &[]);
    assert_eq!(resp.status, 200, "{}", resp.text());
    let json = parse_json(&resp.text()).expect("settings json");
    assert_eq!(json.get("ok").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        json.get("download_dir").and_then(|v| v.as_str()),
        Some(a.root.join("downloads").to_string_lossy().as_ref())
    );
    assert_eq!(
        json.get("cache_dir").and_then(|v| v.as_str()),
        Some(a.root.join("cache").to_string_lossy().as_ref())
    );
    assert_eq!(
        json.get("data_dir").and_then(|v| v.as_str()),
        Some(a.root.join("data").to_string_lossy().as_ref())
    );
    let usage = json.get("usage").expect("usage field");
    assert_eq!(usage.get("download_bytes").and_then(|v| v.as_u64()), Some(0));
    assert!(json.get("settings_file").and_then(|v| v.as_str()).is_some());
    assert!(json.get("log_file").and_then(|v| v.as_str()).is_some());

    let new_dl = a.root.join("dl_new");
    let new_cache = a.root.join("cache_new");
    let payload = format!(
        r#"{{"download_dir":{},"cache_dir":{}}}"#,
        json_escape(&new_dl.to_string_lossy()),
        json_escape(&new_cache.to_string_lossy())
    );
    let upd = post_json(a.port, "/api/settings", &payload);
    assert_eq!(upd.status, 200, "{}", upd.text());
    let u2 = parse_json(&upd.text()).expect("updated settings json");
    assert_eq!(
        u2.get("download_dir").and_then(|v| v.as_str()),
        Some(new_dl.to_string_lossy().as_ref())
    );
    assert_eq!(
        u2.get("cache_dir").and_then(|v| v.as_str()),
        Some(new_cache.to_string_lossy().as_ref())
    );

    // 设置已持久化到 <data_dir>/settings.json，下次启动可沿用
    let settings_file = a.root.join("data").join("settings.json");
    let saved = parse_json(
        &std::fs::read_to_string(&settings_file).expect("settings.json should exist"),
    )
    .expect("saved settings json");
    assert_eq!(
        saved.get("download_dir").and_then(|v| v.as_str()),
        Some(new_dl.to_string_lossy().as_ref())
    );
    assert_eq!(
        saved.get("cache_dir").and_then(|v| v.as_str()),
        Some(new_cache.to_string_lossy().as_ref())
    );

    // 新上传写入新目录；上传临时文件在缓存目录 tmp 中且不残留 .part
    let up = http(
        a.port,
        "POST",
        "/api/files/upload",
        &[
            ("X-Filename", "after-settings.txt"),
            ("X-From-Id", "node-a"),
            ("X-From-Name", "A"),
        ],
        b"hello",
    );
    assert_eq!(up.status, 200, "{}", up.text());
    assert!(new_dl.join("after-settings.txt").exists());
    assert!(!a.root.join("downloads").join("after-settings.txt").exists());
    assert!(new_cache.join("tmp").is_dir());
    let part_left = std::fs::read_dir(new_cache.join("tmp"))
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().ends_with(".part"));
    assert!(!part_left, "upload temp file should not remain in cache tmp");

    // 使用情况统计应反映实际占用（保存目录 5 字节 + 1 个文件）
    let mid = parse_json(&http(a.port, "GET", "/api/settings", &[], &[]).text()).unwrap();
    let usage_mid = mid.get("usage").expect("usage after upload");
    assert!(
        usage_mid.get("download_bytes").and_then(|v| v.as_u64()).unwrap_or(0) >= 5,
        "download usage should include uploaded file: {}",
        usage_mid.to_json_string()
    );
    assert_eq!(usage_mid.get("download_files").and_then(|v| v.as_u64()), Some(1));

    // 只传 download_dir 的部分更新：缓存目录保持不变，且 config_change 推送新目录
    let rx = a.state.events.subscribe();
    let third = a.root.join("dl_third");
    let payload3 = format!(r#"{{"download_dir":{}}}"#, json_escape(&third.to_string_lossy()));
    let upd3 = post_json(a.port, "/api/settings", &payload3);
    assert_eq!(upd3.status, 200, "{}", upd3.text());
    let u3 = parse_json(&upd3.text()).expect("partial update json");
    assert_eq!(
        u3.get("download_dir").and_then(|v| v.as_str()),
        Some(third.to_string_lossy().as_ref())
    );
    assert_eq!(
        u3.get("cache_dir").and_then(|v| v.as_str()),
        Some(new_cache.to_string_lossy().as_ref())
    );
    let ev = recv_event(&rx, "config_change", Duration::from_secs(5));
    assert!(
        ev.data.contains("dl_third"),
        "config_change should carry new download dir: {}",
        ev.data
    );

    // 切换目录后统计跟随新目录（dl_third 为空）
    let after = parse_json(&http(a.port, "GET", "/api/settings", &[], &[]).text()).unwrap();
    let usage2 = after.get("usage").expect("usage after");
    assert_eq!(usage2.get("download_bytes").and_then(|v| v.as_u64()), Some(0));
    assert!(usage2.get("cache_bytes").and_then(|v| v.as_u64()).is_some());
}

#[test]
fn settings_rejects_invalid_directories_without_side_effects() {
    let a = Node::start("a", |_| {});
    let data_dir = a.root.join("data");
    let downloads = a.root.join("downloads");
    let cache = a.root.join("cache");

    // 保存目录不能与数据目录相同
    let p1 = format!(r#"{{"download_dir":{}}}"#, json_escape(&data_dir.to_string_lossy()));
    let r1 = post_json(a.port, "/api/settings", &p1);
    assert_eq!(r1.status, 400, "{}", r1.text());
    assert!(r1.text().contains("不能与数据目录相同"), "{}", r1.text());

    // 缓存目录不能与数据目录相同
    let p2 = format!(r#"{{"cache_dir":{}}}"#, json_escape(&data_dir.to_string_lossy()));
    let r2 = post_json(a.port, "/api/settings", &p2);
    assert_eq!(r2.status, 400, "{}", r2.text());

    // 缓存目录不能是数据目录的祖先（清理缓存会误删数据）
    let p3 = format!(r#"{{"cache_dir":{}}}"#, json_escape(&a.root.to_string_lossy()));
    let r3 = post_json(a.port, "/api/settings", &p3);
    assert_eq!(r3.status, 400, "{}", r3.text());
    assert!(r3.text().contains("不能包含数据目录"), "{}", r3.text());

    // 不能为空、类型错误、非对象
    let r4 = post_json(a.port, "/api/settings", r#"{"download_dir":"   "}"#);
    assert_eq!(r4.status, 400, "{}", r4.text());
    let r5 = post_json(a.port, "/api/settings", r#"{"download_dir":123}"#);
    assert_eq!(r5.status, 400, "{}", r5.text());
    let r6 = post_json(a.port, "/api/settings", r#"[1,2,3]"#);
    assert_eq!(r6.status, 400, "{}", r6.text());

    // 失败的请求不得写盘或改动运行状态
    assert!(!a.root.join("data").join("settings.json").exists());
    assert_eq!(a.state.storage.download_dir(), downloads);
    assert_eq!(a.state.storage.cache_dir(), cache);
}

#[test]
fn clear_cache_removes_browser_caches_and_keeps_user_files() {
    let a = Node::start("a", |_| {});
    let cache_dir = a.state.storage.cache_dir();
    std::fs::create_dir_all(cache_dir.join("ui-profile/Cache")).unwrap();
    std::fs::create_dir_all(cache_dir.join("ui-profile/Default")).unwrap();
    std::fs::write(cache_dir.join("ui-profile/Cache/c0"), vec![7u8; 4096]).unwrap();
    std::fs::write(cache_dir.join("ui-profile/Default/Preferences"), b"keep").unwrap();
    // 用户已接收的文件必须保留
    std::fs::create_dir_all(a.state.storage.download_dir()).unwrap();
    std::fs::write(a.state.storage.download_dir().join("report.txt"), b"user file").unwrap();

    let resp = post_json(a.port, "/api/settings/clear-cache", "");
    assert_eq!(resp.status, 200, "{}", resp.text());
    let json = parse_json(&resp.text()).expect("clear cache json");
    assert_eq!(json.get("ok").and_then(|v| v.as_bool()), Some(true));
    let freed = json.get("freed_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
    assert!(freed >= 4096, "freed bytes should include profile cache: {freed}");
    assert!(!cache_dir.join("ui-profile/Cache").exists());
    assert!(cache_dir.join("ui-profile/Default/Preferences").exists());
    assert!(a.state.storage.download_dir().join("report.txt").exists());
}

#[test]
fn open_folder_rejects_unknown_target() {
    let a = Node::start("a", |_| {});
    let resp = post_json(a.port, "/api/settings/open-folder", r#"{"which":"nope"}"#);
    assert_eq!(resp.status, 400, "{}", resp.text());
    assert!(resp.text().contains("unknown folder"), "{}", resp.text());
}
