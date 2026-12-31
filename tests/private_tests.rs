//! 纯享版端到端集成测试：在单进程内拉起真实纯享版节点（仅本机回环 UI + 加密传输监听端口），
//! 验证桌面专属访问控制（启动令牌 / 主密码会话）、配对互信、端到端加密通道的消息 / 文件 / 撤回，
//! 以及 SSE 在锁定后自动断开。
//!
//! 仅在 `--features private` 下编译运行：`cargo test --features private`。

#![cfg(feature = "private")]

use landrop::config::{AppConfig, Edition, SecurityMode};
use landrop::private::{secure, ProContext};
use landrop::protocol::{generate_id, json_escape, now_secs, sha256_hex, SseEvent};
use landrop::server::run_http_server;

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static NODE_SEQ: AtomicU32 = AtomicU32::new(0);

// ===================== 纯享版测试节点 =====================

struct ProNode {
    ctx: Arc<ProContext>,
    ui_port: u16,
    lan_port: u16,
    root: PathBuf,
    shutdown: Arc<AtomicBool>,
    ui_join: Option<JoinHandle<()>>,
    lan_join: Option<JoinHandle<()>>,
    launch_token: String,
}

impl ProNode {
    fn start(tag: &str) -> ProNode {
        let seq = NODE_SEQ.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "landrop_pro_it_{}_{}_{}",
            std::process::id(),
            tag,
            seq
        ));
        let _ = fs::remove_dir_all(&root);

        let mut cfg = AppConfig::for_edition(Edition::Private);
        cfg.device_id = format!("pro-{tag}-{seq}");
        cfg.device_name = format!("纯享节点-{tag}");
        cfg.bind_addr = "127.0.0.1".to_string();
        cfg.download_dir = root.join("downloads");
        cfg.cache_dir = root.join("cache");
        cfg.data_dir = root.join("data");
        cfg.discovery = false;

        let lan_listener = TcpListener::bind("127.0.0.1:0").expect("bind lan port");
        let lan_port = lan_listener.local_addr().unwrap().port();
        cfg.http_port = lan_port;

        let ctx = ProContext::new(cfg, lan_port).expect("create pro context");
        let state = ctx.build_app_state();
        // UI 与真实运行一致：只绑定 127.0.0.1 回环地址
        let ui_listener = TcpListener::bind("127.0.0.1:0").expect("bind ui port");
        let ui_port = ui_listener.local_addr().unwrap().port();
        let shutdown = Arc::new(AtomicBool::new(false));

        let ui_join = {
            let st = Arc::clone(&state);
            let sd = Arc::clone(&shutdown);
            thread::Builder::new()
                .name(format!("pro-it-ui-{tag}"))
                .spawn(move || run_http_server(st, ui_listener, sd))
                .expect("spawn ui thread")
        };
        let lan_join = {
            let c = Arc::clone(&ctx);
            let sd = Arc::clone(&shutdown);
            thread::Builder::new()
                .name(format!("pro-it-lan-{tag}"))
                .spawn(move || secure::run_secure_listener(c, lan_listener, sd))
                .expect("spawn lan thread")
        };

        let launch_token = ctx.auth.launch_token().to_string();
        ProNode {
            ctx,
            ui_port,
            lan_port,
            root,
            shutdown,
            ui_join: Some(ui_join),
            lan_join: Some(lan_join),
            launch_token,
        }
    }

    fn device_id(&self) -> String {
        self.ctx.config.device_id.clone()
    }

    /// 模拟桌面窗口首次打开：`GET /?launch=<启动令牌>` 换取 `ld_launch` HttpOnly Cookie
    fn launch_cookie(&self) -> String {
        let r = http(
            self.ui_port,
            "GET",
            &format!("/?launch={}", self.launch_token),
            &[],
            b"",
        );
        assert_eq!(r.status, 200, "启动令牌应可打开首页：{}", r.text());
        let sc = r.header("set-cookie").expect("应下发 ld_launch Cookie");
        assert!(sc.contains("HttpOnly"), "启动 Cookie 应为 HttpOnly：{sc}");
        assert!(sc.contains("SameSite=Strict"), "启动 Cookie 应为 SameSite=Strict：{sc}");
        cookie_pair(sc)
    }

    /// 首次设置主密码，返回 `ld_session=...` Cookie 对
    fn setup_password(&self, launch_cookie: &str, password: &str) -> String {
        let body = format!("{{\"password\":{}}}", json_escape(password));
        let r = http(
            self.ui_port,
            "POST",
            "/api/auth/setup",
            &[
                ("Cookie", launch_cookie),
                ("Content-Type", "application/json"),
            ],
            body.as_bytes(),
        );
        assert_eq!(r.status, 200, "设置主密码应成功：{}", r.text());
        let sc = r.header("set-cookie").expect("应下发 ld_session Cookie");
        assert!(sc.contains("HttpOnly"), "会话 Cookie 应为 HttpOnly：{sc}");
        cookie_pair(sc)
    }
}

impl Drop for ProNode {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.ui_join.take() {
            let _ = h.join();
        }
        if let Some(h) = self.lan_join.take() {
            let _ = h.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

// ===================== 极简 HTTP 客户端 =====================

struct Resp {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Resp {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
    }
}

fn cookie_pair(set_cookie: &str) -> String {
    set_cookie
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn http(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect pro ui");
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
    let _ = stream.read_to_end(&mut raw);
    parse_resp(&raw)
}

fn parse_resp(raw: &[u8]) -> Resp {
    let text = String::from_utf8_lossy(raw).into_owned();
    let (head, body) = match text.find("\r\n\r\n") {
        Some(i) => (&text[..i], &text[i + 4..]),
        None => (text.as_str(), ""),
    };
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Resp {
        status,
        headers,
        body: body.as_bytes().to_vec(),
    }
}

// ===================== 测试：版本隔离 =====================

#[test]
fn private_edition_defaults_are_isolated_from_simple_edition() {
    let simple = AppConfig::for_edition(Edition::Simple);
    let pro = AppConfig::for_edition(Edition::Private);
    assert_eq!(simple.http_port, 18080);
    assert_eq!(pro.http_port, 18443);
    assert_eq!(simple.discovery_port, 18081);
    assert_eq!(pro.discovery_port, 18444);
    assert_eq!(simple.data_dir, PathBuf::from("data"));
    assert_eq!(pro.data_dir, PathBuf::from("data-pro"));
    assert_eq!(simple.download_dir, PathBuf::from("downloads"));
    assert_eq!(pro.download_dir, PathBuf::from("downloads-pro"));
    assert!(!simple.discovery);
    assert!(!pro.discovery);
    assert_eq!(pro.security_mode, SecurityMode::Open);
    assert_ne!(simple.device_id, pro.device_id);
}

// ===================== 测试：仅桌面窗口 + 主密码访问控制 =====================

#[test]
fn pro_ui_only_opens_from_desktop_launch_token_and_requires_password() {
    let node = ProNode::start("guard");
    let lc_owned;

    // 1) 无启动令牌：首页、静态资源、API 全部 403（本机其它浏览器也无法打开）
    let r = http(node.ui_port, "GET", "/", &[], b"");
    assert_eq!(r.status, 403);
    assert!(r.text().contains("仅可通过桌面程序打开"), "{}", r.text());
    assert_eq!(http(node.ui_port, "GET", "/app.js", &[], b"").status, 403);
    assert_eq!(http(node.ui_port, "GET", "/styles.css", &[], b"").status, 403);
    assert_eq!(http(node.ui_port, "GET", "/api/health", &[], b"").status, 403);
    assert_eq!(
        http(node.ui_port, "GET", "/?launch=deadbeef", &[], b"").status,
        403,
        "错误启动令牌应被拒绝"
    );

    // 2) 正确启动令牌：下发 HttpOnly 启动 Cookie 并返回纯享版锁屏界面
    let r = http(
        node.ui_port,
        "GET",
        &format!("/?launch={}", node.launch_token),
        &[],
        b"",
    );
    assert_eq!(r.status, 200);
    let launch_cookie = cookie_pair(r.header("set-cookie").expect("ld_launch Cookie"));
    assert!(launch_cookie.starts_with("ld_launch="));
    let html = r.text();
    assert!(html.contains("id=\"lock-screen\""), "应返回纯享版锁屏界面");
    assert!(html.contains("id=\"pair-modal\""), "应包含配对弹窗");
    assert!(html.contains("id=\"pro-settings-section\""), "应包含安全设置区");
    lc_owned = launch_cookie;
    let lc = lc_owned.as_str();

    // 3) 带启动 Cookie 才能读取静态资源
    let r = http(node.ui_port, "GET", "/app.js", &[("Cookie", lc)], b"");
    assert_eq!(r.status, 200);
    assert!(r.text().contains("IS_PRO"));

    // 4) 健康检查体现纯享版：无网页入口、无广播、强制认证、加密模式
    let r = http(node.ui_port, "GET", "/api/health", &[("Cookie", lc)], b"");
    assert_eq!(r.status, 200);
    let health = r.text();
    assert!(health.contains("\"edition\":\"pro\""), "{health}");
    assert!(health.contains("\"secure\":true"), "{health}");
    assert!(health.contains("\"auth_required\":true"), "{health}");
    assert!(health.contains("\"discovery\":false"), "{health}");
    assert!(health.contains("\"lan_url\":null"), "{health}");
    assert!(health.contains("\"lan_urls\":[]"), "{health}");

    // 5) 未设置主密码：状态为未初始化（公开接口），其余接口一律 401 locked
    let r = http(node.ui_port, "GET", "/api/auth/status", &[("Cookie", lc)], b"");
    assert_eq!(r.status, 200);
    let st = r.text();
    assert!(st.contains("\"initialized\":false"), "{st}");
    assert!(st.contains("\"authenticated\":false"), "{st}");
    let r = http(node.ui_port, "GET", "/api/peers", &[("Cookie", lc)], b"");
    assert_eq!(r.status, 401);
    assert!(r.text().contains("locked"), "{}", r.text());
    assert_eq!(
        http(node.ui_port, "GET", "/api/pro/info", &[("Cookie", lc)], b"").status,
        401
    );
    assert_eq!(
        http(node.ui_port, "POST", "/api/pro/pair/start", &[("Cookie", lc)], b"").status,
        401
    );

    // 6) 首次设置主密码：成功下发 HttpOnly 会话 Cookie
    let session = node.setup_password(lc, "correct horse battery");
    assert!(session.starts_with("ld_session="));
    let sc = format!("{lc}; {session}");

    // 重复设置被拒绝
    let r = http(
        node.ui_port,
        "POST",
        "/api/auth/setup",
        &[("Cookie", lc), ("Content-Type", "application/json")],
        br#"{"password":"another password"}"#,
    );
    assert_eq!(r.status, 409);

    // 7) 已认证：工作台接口可用
    let st = http(node.ui_port, "GET", "/api/auth/status", &[("Cookie", sc.as_str())], b"").text();
    assert!(st.contains("\"initialized\":true"), "{st}");
    assert!(st.contains("\"authenticated\":true"), "{st}");
    let r = http(node.ui_port, "GET", "/api/peers", &[("Cookie", sc.as_str())], b"");
    assert_eq!(r.status, 200);
    assert_eq!(r.text().trim(), "[]");
    let info = http(node.ui_port, "GET", "/api/pro/info", &[("Cookie", sc.as_str())], b"");
    assert_eq!(info.status, 200);
    let info = info.text();
    assert!(info.contains(&node.ctx.identity.fingerprint), "{info}");
    assert!(info.contains(&format!("\"lan_port\":{}", node.lan_port)), "{info}");
    assert!(info.contains("\"trusted\":[]"), "{info}");
    assert!(info.contains("\"pairing\":{\"active\":false}"), "{info}");

    // 8) 简洁版的节点间明文 HTTP 入口在纯享版被彻底关闭
    for (method, path) in [
        ("POST", "/api/messages/ingest"),
        ("POST", "/api/messages/delete"),
        ("POST", "/api/peers/bye"),
        ("POST", "/api/peers/manual"),
    ] {
        let r = http(
            node.ui_port,
            method,
            path,
            &[("Cookie", sc.as_str()), ("Content-Type", "application/json")],
            b"{}",
        );
        assert_eq!(r.status, 404, "{path} 应被禁用，实际 {}", r.status);
    }
    let r = http(
        node.ui_port,
        "POST",
        "/api/files/upload",
        &[("Cookie", sc.as_str()), ("X-Landrop-Relay", "1")],
        b"x",
    );
    assert_eq!(r.status, 403, "纯享版禁止明文中继上传");

    // 9) 配对码生成与取消（认证后可用的专属接口）
    let r = http(node.ui_port, "POST", "/api/pro/pair/start", &[("Cookie", sc.as_str())], b"");
    assert_eq!(r.status, 200, "{}", r.text());
    let body = r.text();
    assert!(body.contains("\"ok\":true"), "{body}");
    assert!(body.contains("\"lan_port\":"), "{body}");
    let active = node.ctx.pairing.current().expect("配对码应处于活动状态");
    assert_eq!(active.0.len(), 6);
    assert!(active.0.chars().all(|c| c.is_ascii_digit()), "{}", active.0);
    let r = http(node.ui_port, "POST", "/api/pro/pair/cancel", &[("Cookie", sc.as_str())], b"");
    assert_eq!(r.status, 200);
    assert!(node.ctx.pairing.current().is_none());

    // 10) 登出：会话立即失效，需要重新登录
    let r = http(node.ui_port, "POST", "/api/auth/logout", &[("Cookie", sc.as_str())], b"");
    assert_eq!(r.status, 200);
    assert!(r.header("set-cookie").map(|c| c.contains("Max-Age=0")).unwrap_or(false));
    assert_eq!(
        http(node.ui_port, "GET", "/api/peers", &[("Cookie", sc.as_str())], b"").status,
        401
    );
    let st = http(node.ui_port, "GET", "/api/auth/status", &[("Cookie", lc)], b"").text();
    assert!(st.contains("\"initialized\":true"), "{st}");
    assert!(st.contains("\"authenticated\":false"), "{st}");

    // 错误主密码被拒绝；正确主密码重新下发会话
    let r = http(
        node.ui_port,
        "POST",
        "/api/auth/login",
        &[("Cookie", lc), ("Content-Type", "application/json")],
        br#"{"password":"wrong password"}"#,
    );
    assert_eq!(r.status, 401);
    let r = http(
        node.ui_port,
        "POST",
        "/api/auth/login",
        &[("Cookie", lc), ("Content-Type", "application/json")],
        br#"{"password":"correct horse battery"}"#,
    );
    assert_eq!(r.status, 200, "{}", r.text());
    let new_session = cookie_pair(r.header("set-cookie").expect("新会话 Cookie"));
    let r = http(
        node.ui_port,
        "GET",
        "/api/peers",
        &[("Cookie", format!("{lc}; {new_session}").as_str())],
        b"",
    );
    assert_eq!(r.status, 200);
}

// ===================== 测试：配对 + 端到端加密传输 =====================

#[test]
fn pro_pairing_and_end_to_end_encrypted_transfer() {
    let a = ProNode::start("pair-a");
    let b = ProNode::start("pair-b");

    // 1) 未生成配对码时无法配对（服务端拒绝）
    let err = secure::pair_with(&b.ctx, "127.0.0.1", a.lan_port, "123456").unwrap_err();
    assert!(!err.is_empty());

    // 2) A 生成一次性配对码
    let (code, ttl) = a.ctx.pairing.start().expect("生成配对码");
    assert_eq!(code.len(), 6);
    assert!(code.chars().all(|c| c.is_ascii_digit()), "{code}");
    assert!(ttl > 0 && ttl <= 300);

    // 3) 错误的配对码不能配对，也不会写入可信列表
    let err = secure::pair_with(&b.ctx, "127.0.0.1", a.lan_port, "000001").unwrap_err();
    assert!(!err.contains("http"), "应为配对失败而非协议错误：{err}");
    assert!(b.ctx.trust.get(&a.device_id()).is_none());
    assert!(a.ctx.trust.get(&b.device_id()).is_none());

    // 4) 正确配对码完成配对：双向认证、互记静态公钥与指纹、配对码一次性消费
    let dev = secure::pair_with(&b.ctx, "127.0.0.1", a.lan_port, &code).expect("配对成功");
    assert_eq!(dev.device_id, a.device_id());
    assert_eq!(dev.fingerprint, a.ctx.identity.fingerprint);
    assert!(dev.online);
    assert_eq!(dev.port, a.lan_port);
    let in_a = a.ctx.trust.get(&b.device_id()).expect("A 应记住 B");
    assert_eq!(in_a.static_pub, b.ctx.identity.static_pub);
    assert_eq!(in_a.fingerprint, b.ctx.identity.fingerprint);
    assert_eq!(in_a.port, b.lan_port);
    assert!(a.ctx.pairing.current().is_none(), "配对码应为一次性");
    assert!(
        secure::pair_with(&b.ctx, "127.0.0.1", a.lan_port, &code).is_err(),
        "已消费的配对码不能复用"
    );

    // 5) 加密端口不响应任何 HTTP 明文请求，也不返回网页
    {
        let mut s = TcpStream::connect(("127.0.0.1", a.lan_port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = s.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        let text = String::from_utf8_lossy(&buf);
        assert!(!text.contains("HTTP/1.1 200"), "加密端口不应返回 HTTP 响应：{text}");
        assert!(!text.contains("<html"), "加密端口不应返回网页");
    }

    // 6) 经加密通道发送文字消息：B → A
    let content = "纯享版端到端加密消息 hello world";
    let sha = sha256_hex(content.as_bytes());
    let msg_id = generate_id("msg");
    let msg_json = format!(
        "{{\"id\":{},\"from_id\":{},\"from_name\":{},\"to_id\":\"\",\"content\":{},\"kind\":\"text\",\"sha256\":{},\"ts\":{}}}",
        json_escape(&msg_id),
        json_escape(&b.device_id()),
        json_escape(&b.ctx.live.device_name()),
        json_escape(content),
        json_escape(&sha),
        now_secs(),
    );
    let req = format!("{{\"op\":\"message\",\"manual\":false,\"message\":{msg_json}}}");
    let reply = secure::rpc_peer(
        &b.ctx,
        &a.device_id(),
        &req,
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .expect("rpc message");
    assert_eq!(reply.get("ok").and_then(|v| v.as_bool()), Some(true));
    let inbox = a.ctx.storage.list_messages();
    let got = inbox.iter().find(|m| m.id == msg_id).expect("A 应收到消息");
    assert_eq!(got.content, content);
    assert_eq!(got.from_id, b.device_id());
    assert_eq!(got.kind, "text");
    assert_eq!(got.to_id, "all");

    // 重复投递去重
    let reply = secure::rpc_peer(
        &b.ctx,
        &a.device_id(),
        &req,
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .expect("rpc message again");
    assert_eq!(reply.get("deduped").and_then(|v| v.as_bool()), Some(true));
    assert_eq!(
        a.ctx.storage.list_messages().iter().filter(|m| m.id == msg_id).count(),
        1
    );

    // 7) ping / 并行探测在线状态
    let a_in_b = b.ctx.trust.get(&a.device_id()).expect("B 信任 A");
    assert!(secure::ping_peer(&b.ctx, &a_in_b, Duration::from_secs(3)));
    let probed = secure::probe_trusted_peers(&b.ctx);
    assert_eq!(probed, vec![(a.device_id(), true)]);

    // 8) 经加密通道发送文件：B → A（跨多个 64 KiB 加密块，校验 SHA-256）
    let payload: Vec<u8> = (0..(200 * 1024u32)).map(|i| (i % 251) as u8).collect();
    let src_path = b.root.join("payload.bin");
    fs::write(&src_path, &payload).unwrap();
    let fsha = sha256_hex(&payload);
    secure::send_file_to_peer(
        &b.ctx,
        &a.device_id(),
        "payload.bin",
        &fsha,
        payload.len() as u64,
        "",
        &src_path,
    )
    .expect("send file");
    let files = a.ctx.storage.list_files();
    let meta = files
        .iter()
        .find(|f| f.name == "payload.bin")
        .expect("A 应收到文件");
    assert_eq!(meta.size, payload.len() as u64);
    assert_eq!(meta.sha256, fsha);
    assert_eq!(meta.from_id, b.device_id());
    assert!(meta.to_id.is_empty());
    let (_, saved) = a.ctx.storage.get_file(&meta.id).expect("文件保存路径");
    assert_eq!(fs::read(&saved).unwrap(), payload, "落盘内容应与原文一致");

    // 传输进度：发送方记录 send/done，接收方记录 receive/done（含总大小，供界面显示传送中 / 速度 / 大小）
    let b_snap = b.ctx.transfers.snapshot();
    assert!(
        b_snap.iter().any(|s| s.contains("payload.bin")
            && s.contains("\"direction\":\"send\"")
            && s.contains("\"status\":\"done\"")),
        "发送方缺少传输进度记录: {b_snap:?}"
    );
    let a_snap = a.ctx.transfers.snapshot();
    assert!(
        a_snap.iter().any(|s| s.contains("payload.bin")
            && s.contains("\"direction\":\"receive\"")
            && s.contains("\"status\":\"done\"")
            && s.contains("\"total\":204800")),
        "接收方缺少传输进度记录: {a_snap:?}"
    );

    // 定向私聊文件：private_to 指向 A 时 to_id 记为 A
    let dm_path = b.root.join("dm.txt");
    fs::write(&dm_path, b"direct message file").unwrap();
    let dsha = sha256_hex(b"direct message file");
    secure::send_file_to_peer(
        &b.ctx,
        &a.device_id(),
        "dm.txt",
        &dsha,
        19,
        &a.device_id(),
        &dm_path,
    )
    .expect("send private file");
    let dm_meta = a
        .ctx
        .storage
        .list_files()
        .into_iter()
        .find(|f| f.name == "dm.txt")
        .expect("A 应收到私聊文件");
    assert_eq!(dm_meta.to_id, a.device_id(), "私聊文件应归属到接收方会话");

    // 声明的 SHA-256 与内容不符应被拒绝且不落盘
    let bad = b.root.join("bad.bin");
    fs::write(&bad, b"tampered").unwrap();
    let err = secure::send_file_to_peer(
        &b.ctx,
        &a.device_id(),
        "bad.bin",
        &sha256_hex(b"something else"),
        8,
        "",
        &bad,
    )
    .unwrap_err();
    assert!(!err.is_empty());
    assert!(
        a.ctx.storage.list_files().iter().all(|f| f.name != "bad.bin"),
        "校验失败的文件不应保存"
    );

    // 9) 消息撤回：B 通知 A 移除
    let req = format!("{{\"op\":\"recall\",\"id\":{}}}", json_escape(&msg_id));
    let reply = secure::rpc_peer(
        &b.ctx,
        &a.device_id(),
        &req,
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .expect("rpc recall");
    assert_eq!(reply.get("deleted").and_then(|v| v.as_bool()), Some(true));
    assert!(a.ctx.storage.list_messages().iter().all(|m| m.id != msg_id));

    // 10) 未知操作返回错误
    let err = secure::rpc_peer(
        &b.ctx,
        &a.device_id(),
        "{\"op\":\"no_such_op\"}",
        Duration::from_secs(5),
        Duration::from_secs(10),
    )
    .unwrap_err();
    assert!(err.contains("unknown op"), "{err}");

    // 11) A 移除 B 后（未受信任设备），B 的加密握手立即被拒绝
    assert!(a.ctx.trust.remove(&b.device_id()).unwrap());
    let err = secure::rpc_peer(
        &b.ctx,
        &a.device_id(),
        "{\"op\":\"ping\"}",
        Duration::from_secs(3),
        Duration::from_secs(6),
    )
    .unwrap_err();
    assert!(!err.is_empty(), "未受信任设备不应建立加密会话");
}

// ===================== 测试：SSE 实时通道与锁定断开 =====================

#[test]
fn pro_sse_requires_session_and_closes_when_locked() {
    let node = ProNode::start("sse");
    let lc = node.launch_cookie();
    let session = node.setup_password(&lc, "sse-secret-passphrase");
    let sc = format!("{lc}; {session}");

    // 仅启动 Cookie、无会话：SSE 被拒 401
    let r = http(node.ui_port, "GET", "/api/events", &[("Cookie", &lc)], b"");
    assert_eq!(r.status, 401);

    // 带会话：SSE 建立并收到事件
    let mut stream = TcpStream::connect(("127.0.0.1", node.ui_port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    stream
        .write_all(format!("GET /api/events HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {sc}\r\n\r\n").as_bytes())
        .unwrap();
    let mut buf = [0u8; 2048];
    let mut acc = String::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !acc.contains("\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => acc.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => break,
        }
    }
    assert!(acc.contains("200 OK"), "SSE 应返回 200：{acc}");
    assert!(acc.contains("text/event-stream"), "SSE 应返回事件流：{acc}");

    // 推送事件（重试若干次，避免服务端尚未完成 subscribe 的竞态；
    // 用短读超时，避免一次空读阻塞整个重试窗口）
    stream
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut pushed = 0;
    while Instant::now() < deadline && !acc.contains("probe-1") {
        if pushed < 10 {
            node.ctx
                .events
                .publish(SseEvent::new("message", "{\"id\":\"probe-1\"}"));
            pushed += 1;
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => acc.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(_) => {}
        }
        if !acc.contains("probe-1") {
            thread::sleep(Duration::from_millis(80));
        }
    }
    assert!(acc.contains("probe-1"), "SSE 应推送事件：{acc}");

    // 会话失效（等同自动锁定 / 手动锁定）：SSE 流应在下一轮立即关闭
    let token = session.trim_start_matches("ld_session=").to_string();
    node.ctx.auth.logout(&token);
    node.ctx.events.publish(SseEvent::new("tick", "{}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut closed = false;
    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => {
                closed = true;
                break;
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert!(closed, "会话失效后 SSE 应自动断开，停止向已锁定界面推送数据");
}
