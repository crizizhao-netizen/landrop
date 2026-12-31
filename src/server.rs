//! 零外部依赖 HTTP/1.1 + SSE 服务器实现。

use crate::clipboard::ClipboardBridge;
use crate::config::{absolutize_path, AppConfig};
use crate::discovery::DiscoveryService;
use crate::protocol::{
    local_ipv4_addrs, constant_time_eq, generate_id, json_escape, now_secs, parse_json, sha256_hex,
    FileMeta, PeerInfo, SseEvent, TextMessage, APP_VERSION, PROTO_VERSION,
};
use crate::settings::{self, LiveSettings};
use crate::storage::Storage;
use crate::transfer;
use crate::transfers::{Direction, ProgressReader, TransferTracker};
use crate::web;

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const MAX_HEADER_COUNT: usize = 128;
const MAX_REQUEST_LINE_BYTES: usize = 16 * 1024;
const MAX_HEADER_LINE_BYTES: usize = 16 * 1024;
const SSE_KEEPALIVE_SECS: u64 = 15;
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// SSE 事件广播总线。
///
/// 使用无界通道而不是有界通道：有界通道在突发事件（例如短时间连续复制剪贴板、
/// 批量文件到达）写满后会静默丢弃事件，导致界面「漏消息 / 漏文件」。
/// 每个订阅者对应一条 SSE 连接，连接断开后发送失败会自动从列表里清理。
pub struct EventHub {
    subscribers: Mutex<Vec<Sender<SseEvent>>>,
}

impl EventHub {
    pub fn new() -> Self {
        Self {
            subscribers: Mutex::new(Vec::new()),
        }
    }

    pub fn subscribe(&self) -> Receiver<SseEvent> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.push(tx);
        }
        rx
    }

    pub fn publish(&self, event: SseEvent) {
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.retain(|tx| tx.send(event.clone()).is_ok());
        }
    }
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}

/// 共享服务状态
pub struct AppState {
    pub config: AppConfig,
    pub storage: Arc<Storage>,
    pub discovery: Arc<DiscoveryService>,
    pub clipboard: Arc<ClipboardBridge>,
    pub events: Arc<EventHub>,
    /// 可在界面「设置」中热更新的轻量设置（设备显示名）
    pub live: Arc<LiveSettings>,
    /// 文件传输进度跟踪（发送 / 接收的已传字节、速度、状态），通过 SSE `transfer` 事件实时推送
    pub transfers: Arc<TransferTracker>,
    /// 可选设备平面：纯享版使用「可信设备 + 端到端加密通道」，简洁版为 None（discovery + transfer）。
    pub plane: Option<Arc<dyn PeerPlane>>,
    /// 可选守护层：纯享版负责「仅回环 + 启动令牌 + 主密码会话」与专属路由，简洁版为 None。
    pub guard: Option<Arc<dyn Guard>>,
}

/// 设备平面接口：设备列表与消息 / 文件 / 撤回投递的统一抽象。
///
/// 设计模式：策略模式 + 依赖倒置 —— 上层 HTTP 处理器只依赖该接口，
/// 简洁版走明文局域网 HTTP（`plane = None`），纯享版走可信设备 + 端到端加密通道。
pub trait PeerPlane: Send + Sync {
    fn list_peers(&self) -> Vec<PeerInfo>;
    fn online_peers(&self) -> Vec<PeerInfo> {
        self.list_peers().into_iter().filter(|p| p.online).collect()
    }
    fn deliver_message(&self, peer: &PeerInfo, msg: &TextMessage, manual_clipboard: bool) -> Result<(), String>;
    fn deliver_clipboard(
        &self,
        peer: &PeerInfo,
        content: &str,
        from_id: &str,
        from_name: &str,
        sha256: &str,
        manual: bool,
    ) -> Result<(), String>;
    fn deliver_file(&self, peer: &PeerInfo, meta: &FileMeta, path: &Path) -> Result<(), String>;
    fn deliver_recall(&self, peer: &PeerInfo, msg_id: &str) -> Result<(), String>;
    /// 周期在线探测（纯享版由加密通道 ping 实现）
    fn probe_all(&self) {}
    /// 退出前通知所有在线设备本机离线
    fn notify_all_offline(&self) {}
}

/// 守护层接口：纯享版在进入路由前完成访问控制，并接管认证 / 配对 / 可信设备等专属路由。
pub trait Guard: Send + Sync {
    fn authorize(&self, req: &ParsedRequest, from_loopback: bool) -> Result<(), (u16, String)>;
    fn handle_route(
        &self,
        state: &Arc<AppState>,
        req: &ParsedRequest,
        reader: &mut BufReader<TcpStream>,
    ) -> bool;
    /// 是否仍有有效登录会话（纯享版 SSE 在自动锁定后停止推送）
    fn any_session_active(&self) -> bool {
        true
    }
}

/// 启动 HTTP/1.1 + SSE 服务循环，支持 `shutdown` 标志优雅退出
pub fn run_http_server(state: Arc<AppState>, listener: TcpListener, shutdown: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _peer_addr)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                let st = Arc::clone(&state);
                thread::spawn(move || {
                    handle_connection(st, stream);
                });
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

pub struct ParsedRequest {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
}

impl ParsedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(|s| s.as_str())
    }

    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(|v| v.trim().parse::<u64>().ok())
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.header("cookie")?;
        for part in raw.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=') {
                if k.trim() == name {
                    return Some(percent_decode(v.trim()));
                }
            }
        }
        None
    }

    pub fn extract_token(&self) -> Option<String> {
        if let Some(h) = self.header("x-landrop-token") {
            let t = h.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        if let Some(c) = self.cookie("landrop_token") {
            if !c.is_empty() {
                return Some(c);
            }
        }
        if let Some(q) = self.query.get("token") {
            if !q.is_empty() {
                return Some(q.clone());
            }
        }
        None
    }
}

fn read_line_limited<R: BufRead>(reader: &mut R, max_len: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "http line too long",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        } else {
            let take = available.len();
            if total + take > max_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "http line too long",
                ));
            }
            buf.extend_from_slice(available);
            reader.consume(take);
            total += take;
        }
    }
    let line = String::from_utf8_lossy(&buf);
    Ok(Some(line.trim_end_matches(&['\r', '\n'][..]).to_string()))
}

fn parse_request_head<R: BufRead>(reader: &mut R) -> Result<Option<ParsedRequest>, String> {
    let request_line = match read_line_limited(reader, MAX_REQUEST_LINE_BYTES) {
        Ok(Some(l)) => l,
        Ok(None) => return Ok(None),
        Err(e) => return Err(format!("read request line failed: {e}")),
    };
    if request_line.is_empty() {
        return Ok(None);
    }

    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| "missing http method".to_string())?
        .to_ascii_uppercase();
    let raw_target = parts
        .next()
        .ok_or_else(|| "missing request target".to_string())?;
    let _version = parts.next().unwrap_or("HTTP/1.1");

    let (raw_path, raw_query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };

    let path = raw_path.to_string();
    let query = raw_query.map(parse_query_string).unwrap_or_default();

    let mut headers = BTreeMap::new();
    let mut count = 0usize;
    loop {
        let line = match read_line_limited(reader, MAX_HEADER_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(e) => return Err(format!("read header failed: {e}")),
        };
        if line.is_empty() {
            break;
        }
        count += 1;
        if count > MAX_HEADER_COUNT {
            return Err("too many headers".to_string());
        }
        if let Some((name, val)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
    }

    Ok(Some(ParsedRequest {
        method,
        path,
        query,
        headers,
    }))
}

fn parse_query_string(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        if let Some((k, v)) = pair.split_once('=') {
            map.insert(percent_decode(k), percent_decode(v));
        } else {
            map.insert(percent_decode(pair), String::new());
        }
    }
    map
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 字节级 Percent-Decode，正确还原多字节 UTF-8
pub(crate) fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// RFC 5987 percent-encode，用于 `filename*=UTF-8''...`
fn percent_encode_rfc5987(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            )
        {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

/// 构造 `Content-Disposition` 中的 ASCII 兼容文件名
fn ascii_fallback_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | ';' | '/' | ':') {
            out.push(ch);
        } else if ch == ' ' {
            out.push(' ');
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn read_body_limited<R: BufRead>(
    reader: &mut R,
    content_length: u64,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    if content_length > max_bytes {
        return Err("payload too large".to_string());
    }
    let mut body = Vec::with_capacity((content_length as usize).min(64 * 1024));
    reader
        .take(content_length)
        .read_to_end(&mut body)
        .map_err(|e| format!("failed to read request body: {e}"))?;
    Ok(body)
}

pub(crate) fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\n\
Content-Type: {content_type}\r\n\
Content-Length: {}\r\n\
X-Content-Type-Options: nosniff\r\n\
Connection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()
}

pub(crate) fn write_json(stream: &mut TcpStream, status: &str, json: &str) -> io::Result<()> {
    write_response(
        stream,
        status,
        "application/json; charset=utf-8",
        &[("Cache-Control", "no-store")],
        json.as_bytes(),
    )
}

pub(crate) fn write_error(stream: &mut TcpStream, status: &str, message: &str) -> io::Result<()> {
    let body = format!("{{\"ok\":false,\"error\":{}}}", json_escape(message));
    write_json(stream, status, &body)
}

fn auth_token(config: &AppConfig) -> Option<&str> {
    if config.requires_auth() {
        Some(config.pin.as_str())
    } else {
        None
    }
}

fn status_line(code: u16) -> &'static str {
    match code {
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        405 => "405 Method Not Allowed",
        409 => "409 Conflict",
        413 => "413 Payload Too Large",
        429 => "429 Too Many Requests",
        500 => "500 Internal Server Error",
        _ => "400 Bad Request",
    }
}

fn is_public_route(method: &str, path: &str) -> bool {
    method == "GET" && matches!(path, "/" | "/styles.css" | "/app.js" | "/api/health")
}

fn handle_connection(state: Arc<AppState>, stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
    // 本机回环连接才允许调用「退出程序」接口，防止同网段其它设备远程关闭本机服务
    let from_loopback = stream
        .peer_addr()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false);

    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    let req = match parse_request_head(&mut reader) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };

    // 纯享版守护层：访问控制（仅回环、启动令牌、主密码会话）在一切路由之前完成
    if let Some(guard) = &state.guard {
        if let Err((code, msg)) = guard.authorize(&req, from_loopback) {
            let _ = write_error(reader.get_mut(), status_line(code), &msg);
            return;
        }
    }

    // 界面「退出程序」：仅接受本机回环地址请求（不依赖是否开启 PIN 鉴权）
    if req.method == "POST" && req.path == "/api/shutdown" {
        if from_loopback {
            let body = "{\"ok\":true,\"shutting_down\":true}";
            let _ = write_json(reader.get_mut(), "200 OK", body);
            crate::runtime::request_shutdown();
        } else {
            let _ = write_error(
                reader.get_mut(),
                "403 Forbidden",
                "shutdown is only allowed from localhost",
            );
        }
        return;
    }

    // 设置接口（读写设置、清理缓存、打开目录）：仅允许本机回环访问，
    // 避免同网段其它设备读取本机路径、修改保存目录或触发清理。
    if req.path == "/api/settings" || req.path.starts_with("/api/settings/") {
        if !from_loopback {
            let _ = write_error(
                reader.get_mut(),
                "403 Forbidden",
                "settings are only allowed from localhost",
            );
            return;
        }
    }

    // 鉴权校验
    if state.config.requires_auth() && !is_public_route(&req.method, &req.path) {
        let authorized = req
            .extract_token()
            .map(|t| constant_time_eq(&t, &state.config.pin))
            .unwrap_or(false);
        if !authorized {
            let _ = write_error(reader.get_mut(), "401 Unauthorized", "unauthorized");
            return;
        }
    }

    // 纯享版专属路由（首页下发启动 Cookie、健康检查、主密码登录 / 配对 / 可信设备等）
    if let Some(guard) = &state.guard {
        if guard.handle_route(&state, &req, &mut reader) {
            return;
        }
    }

    let method = req.method.as_str();
    let path = req.path.as_str();

    match (method, path) {
        ("GET", "/") => {
            let mut extra = Vec::new();
            let cookie_val;
            if state.config.requires_auth() {
                if let Some(qtok) = req.query.get("token") {
                    if constant_time_eq(qtok, &state.config.pin) {
                        cookie_val = format!(
                            "landrop_token={}; HttpOnly; SameSite=Lax; Path=/",
                            state.config.pin
                        );
                        extra.push(("Set-Cookie", cookie_val.as_str()));
                    }
                }
            }
            let _ = write_response(
                reader.get_mut(),
                "200 OK",
                "text/html; charset=utf-8",
                &extra,
                web::INDEX_HTML.as_bytes(),
            );
        }
        ("GET", "/styles.css") => {
            let _ = write_response(
                reader.get_mut(),
                "200 OK",
                "text/css; charset=utf-8",
                &[],
                web::STYLES_CSS.as_bytes(),
            );
        }
        ("GET", "/app.js") => {
            let _ = write_response(
                reader.get_mut(),
                "200 OK",
                "application/javascript; charset=utf-8",
                &[],
                web::APP_JS.as_bytes(),
            );
        }
        ("GET", "/api/health") => {
            // 附带本机局域网访问地址，供工作台展示「其它设备用这个地址访问」
            let addrs = local_ipv4_addrs();
            let lan_urls: Vec<String> = addrs
                .iter()
                .map(|ip| format!("\"http://{ip}:{}\"", state.config.http_port))
                .collect();
            let lan_url = addrs
                .first()
                .map(|ip| format!("\"http://{ip}:{}\"", state.config.http_port))
                .unwrap_or_else(|| "null".to_string());
            let body = format!(
                "{{\"ok\":true,\"proto\":{},\"version\":{},\"device_id\":{},\"device_name\":{},\"http_port\":{},\"discovery_port\":{},\"room_code\":{},\"auth_required\":{},\"auto_clipboard_sync\":{},\"discovery\":{},\"lan_url\":{},\"lan_urls\":[{}]}}",
                json_escape(PROTO_VERSION),
                json_escape(APP_VERSION),
                json_escape(&state.config.device_id),
                json_escape(&state.live.device_name()),
                state.config.http_port,
                state.config.discovery_port,
                json_escape(&state.config.room_code),
                state.config.requires_auth(),
                state.clipboard.is_enabled(),
                state.config.discovery,
                lan_url,
                lan_urls.join(","),
            );
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        ("GET", "/api/peers") => {
            let peers = peer_list(&state);
            let items: Vec<String> = peers.iter().map(|p| p.to_json()).collect();
            let body = format!("[{}]", items.join(","));
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        ("POST", "/api/peers/manual") => {
            handle_add_manual_peer(&state, &req, &mut reader);
        }
        ("POST", "/api/peers/bye") => {
            handle_peer_bye(&state, &req, &mut reader);
        }
        ("GET", "/api/messages") => {
            let msgs = state.storage.list_messages();
            let items: Vec<String> = msgs.iter().map(|m| m.to_json()).collect();
            let body = format!("[{}]", items.join(","));
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        ("POST", "/api/messages") => {
            handle_post_message(&state, &req, &mut reader);
        }
        ("POST", "/api/messages/ingest") => {
            handle_ingest_message(&state, &req, &mut reader);
        }
        ("POST", "/api/messages/clear") => {
            handle_messages_clear(&state, &req, &mut reader);
        }
        ("POST", "/api/messages/delete") => {
            handle_ingest_message_delete(&state, &req, &mut reader);
        }
        ("DELETE", p) if p.starts_with("/api/messages/") => {
            let id = percent_decode(&p["/api/messages/".len()..]);
            handle_message_delete(&state, &id, reader.get_mut());
        }
        ("POST", "/api/clipboard/push") => {
            handle_clipboard_push(&state, &req, &mut reader);
        }
        ("GET", "/api/clipboard/current") => {
            let body = match state.storage.get_latest_clipboard() {
                Some(m) => m.to_json(),
                None => "null".to_string(),
            };
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        ("POST", "/api/clipboard/toggle") => {
            handle_clipboard_toggle(&state, &req, &mut reader);
        }
        ("GET", "/api/settings") => {
            handle_get_settings(&state, reader.get_mut());
        }
        ("POST", "/api/settings") => {
            handle_update_settings(&state, &req, &mut reader);
        }
        ("POST", "/api/settings/clear-cache") => {
            handle_clear_cache(&state, reader.get_mut());
        }
        ("POST", "/api/settings/open-folder") => {
            handle_open_folder(&state, &req, &mut reader);
        }
        ("GET", "/api/files") => {
            let files = state.storage.list_files();
            let items: Vec<String> = files.iter().map(|f| f.to_json()).collect();
            let body = format!("[{}]", items.join(","));
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        ("GET", "/api/transfers") => {
            let items = state.transfers.snapshot();
            let body = format!("[{}]", items.join(","));
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        ("POST", "/api/files/upload") => {
            handle_file_upload(&state, &req, &mut reader);
        }
        ("GET", "/api/events") => {
            handle_sse(&state, reader.get_mut());
        }
        ("GET", p) if p.starts_with("/api/files/") && p.ends_with("/download") => {
            let raw_id = &p["/api/files/".len()..p.len() - "/download".len()];
            let id = percent_decode(raw_id);
            handle_file_download(&state, &id, reader.get_mut(), false);
        }
        ("GET", p) if p.starts_with("/api/files/") && p.ends_with("/raw") => {
            let raw_id = &p["/api/files/".len()..p.len() - "/raw".len()];
            let id = percent_decode(raw_id);
            handle_file_download(&state, &id, reader.get_mut(), true);
        }
        ("DELETE", p) if p.starts_with("/api/files/") => {
            let raw_id = &p["/api/files/".len()..];
            let id = percent_decode(raw_id);
            handle_file_delete(&state, &id, reader.get_mut());
        }
        _ => {
            let _ = write_error(reader.get_mut(), "404 Not Found", "not found");
        }
    }
}

fn handle_add_manual_peer(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let text = String::from_utf8_lossy(&body);
    let json = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    let ip = json
        .get("ip")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if ip.is_empty() {
        let _ = write_error(reader.get_mut(), "400 Bad Request", "missing ip");
        return;
    }
    let port = json
        .get("http_port")
        .and_then(|v| v.as_u16())
        .or_else(|| json.get("port").and_then(|v| v.as_u16()))
        .unwrap_or(state.config.http_port);
    let user_name = json
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    // 探测对端 /api/health：拿到真实 device_id 与显示名后登记；
    // 探测失败说明对方未启动、IP/端口不对或被防火墙拦截 —— 直接报错，而不是登记一个假「在线」节点，
    // 避免界面显示「已连接」但消息永远发不出去。
    let probe = match transfer::probe_peer_health(ip, port) {
        Ok(p) => p,
        Err(e) => {
            let _ = write_error(
                reader.get_mut(),
                "400 Bad Request",
                &format!(
                    "无法连接到 {ip}:{port}（请确认对方已启动 LanDrop、IP 与端口正确、防火墙允许入站 TCP）：{e}"
                ),
            );
            return;
        }
    };
    let probed_id = Some(probe.device_id.clone()).filter(|s| !s.trim().is_empty());
    let probed_name = Some(probe.name.clone()).filter(|s| !s.is_empty() && s != "unknown");
    let final_name = user_name.or(probed_name);

    match state
        .discovery
        .add_manual_peer_with_id(ip, port, final_name, probed_id.as_deref())
    {
        Ok(peer) => {
            state
                .events
                .publish(SseEvent::new("peer_update", peer.to_json()));
            let _ = write_json(reader.get_mut(), "200 OK", &peer.to_json());
        }
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
        }
    }
}

/// `POST /api/peers/bye` —— 对端正常退出前通知本机它已离线，立刻刷新在线状态。
/// 仅接受来自该节点登记 IP（或回环，便于本机测试）的请求，避免被其它设备伪造离线。
fn handle_peer_bye(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let text = String::from_utf8_lossy(&body);
    let json = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    let device_id = match json
        .get("device_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => s.to_string(),
        None => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "device_id is required");
            return;
        }
    };
    let source_ip = reader
        .get_ref()
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let mut offline = false;
    if let Some(peer) = state.discovery.find_peer(&device_id) {
        let same_source = source_ip == peer.ip || source_ip == "127.0.0.1" || source_ip == "::1";
        if same_source && state.discovery.set_peer_online(&device_id, false) {
            offline = true;
            if let Some(updated) = state.discovery.find_peer(&device_id) {
                state
                    .events
                    .publish(SseEvent::new("peer_update", updated.to_json()));
            }
        }
    }
    let resp = format!("{{\"ok\":true,\"offline\":{offline}}}");
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

fn peer_list(state: &AppState) -> Vec<PeerInfo> {
    match &state.plane {
        Some(plane) => plane.list_peers(),
        None => state.discovery.list_peers(),
    }
}

fn resolve_target_peers(state: &AppState, to_id: &str) -> Vec<PeerInfo> {
    if let Some(plane) = &state.plane {
        if to_id == "all" || to_id.is_empty() {
            plane.online_peers()
        } else if to_id == state.config.device_id {
            Vec::new()
        } else {
            plane
                .list_peers()
                .into_iter()
                .filter(|p| p.device_id == to_id)
                .collect()
        }
    } else if to_id == "all" || to_id.is_empty() {
        state.discovery.online_peers()
    } else if to_id == state.config.device_id {
        Vec::new()
    } else {
        state.discovery.find_peer(to_id).into_iter().collect()
    }
}

/// 向对端投递文字消息（简洁版走明文 HTTP；纯享版走端到端加密通道）
pub(crate) fn deliver_message_to_peer(
    state: &AppState,
    peer: &PeerInfo,
    msg: &TextMessage,
) -> Result<(), String> {
    if let Some(plane) = &state.plane {
        plane.deliver_message(peer, msg, false)
    } else {
        transfer::push_message_to_peer(peer, msg, auth_token(&state.config), state.config.http_port)
    }
}

/// 向对端推送剪贴板（`manual = true` 表示用户手动点击「推送」）
pub(crate) fn deliver_clipboard_to_peer(
    state: &AppState,
    peer: &PeerInfo,
    content: &str,
    from_id: &str,
    from_name: &str,
    sha256: &str,
    manual: bool,
) -> Result<(), String> {
    if let Some(plane) = &state.plane {
        plane.deliver_clipboard(peer, content, from_id, from_name, sha256, manual)
    } else {
        transfer::push_clipboard_to_peer(
            peer,
            content,
            from_id,
            from_name,
            sha256,
            auth_token(&state.config),
            state.config.http_port,
            manual,
        )
    }
}

/// 向对端投递文件（已落盘的本机文件）
pub(crate) fn deliver_file_to_peer(
    state: &AppState,
    peer: &PeerInfo,
    meta: &FileMeta,
    path: &Path,
) -> Result<(), String> {
    if let Some(plane) = &state.plane {
        plane.deliver_file(peer, meta, path)
    } else {
        let from_id = state.config.device_id.clone();
        let from_name = state.live.device_name();
        let private_to = if meta.is_private() {
            Some(meta.to_id.as_str())
        } else {
            None
        };
        let transfer_id = state.transfers.begin(
            Direction::Send,
            &meta.name,
            meta.size,
            &peer.device_id,
            &peer.name,
            &meta.id,
        );
        let result = transfer::push_file_to_peer_with_progress(
            peer,
            path,
            &meta.name,
            &from_id,
            &from_name,
            &meta.sha256,
            auth_token(&state.config),
            private_to,
            state.config.http_port,
            |sent| state.transfers.advance(&transfer_id, sent),
        );
        match result {
            Ok(_) => {
                state.transfers.finish(&transfer_id, &meta.id);
                Ok(())
            }
            Err(e) => {
                state.transfers.fail(&transfer_id, &e);
                Err(e)
            }
        }
    }
}

/// 通知对端撤回（删除）一条本机发出的消息
pub(crate) fn deliver_recall_to_peer(
    state: &AppState,
    peer: &PeerInfo,
    msg_id: &str,
) -> Result<(), String> {
    if let Some(plane) = &state.plane {
        plane.deliver_recall(peer, msg_id)
    } else {
        transfer::push_message_delete(peer, msg_id, auth_token(&state.config))
    }
}

fn handle_post_message(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let max_body = (state.config.max_clipboard_bytes as u64).max(1024 * 1024) + 65536;
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, max_body) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let text = String::from_utf8_lossy(&body);
    let json = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    let content = match json.get("content").and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "content is required");
            return;
        }
    };
    if content.len() > state.config.max_clipboard_bytes {
        let _ = write_error(
            reader.get_mut(),
            "413 Payload Too Large",
            "content exceeds max_clipboard_bytes",
        );
        return;
    }

    let to_id = json
        .get("to_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("all")
        .to_string();
    let kind = match json.get("kind").and_then(|v| v.as_str()) {
        Some("clipboard") => "clipboard".to_string(),
        _ => "text".to_string(),
    };

    let msg = TextMessage {
        id: generate_id("msg"),
        from_id: state.config.device_id.clone(),
        from_name: state.live.device_name(),
        to_id: to_id.clone(),
        sha256: sha256_hex(content.as_bytes()),
        content,
        kind: kind.clone(),
        ts: now_secs(),
    };

    state.storage.add_message(msg.clone());
    state.events.publish(SseEvent::new("message", msg.to_json()));
    if kind == "clipboard" {
        state
            .events
            .publish(SseEvent::new("clipboard", msg.to_json()));
    }

    let targets = resolve_target_peers(state, &to_id);
    let target_count = targets.len();
    let is_direct = !(to_id == "all" || to_id.is_empty());
    let mut delivered = 0usize;
    let mut delivery_error: Option<String> = None;
    if is_direct {
        // 私聊：同步投递并如实返回结果，界面才能明确提示「对方未收到」而不是假装已发送
        for peer in &targets {
            match deliver_message_to_peer(state, peer, &msg) {
                Ok(()) => delivered += 1,
                Err(e) => delivery_error = Some(e),
            }
        }
    } else if !targets.is_empty() {
        // 群聊/全部设备：异步推送，不阻塞页面
        let msg_for_push = msg.clone();
        let state_for_push = Arc::clone(state);
        thread::spawn(move || {
            for peer in targets {
                let _ = deliver_message_to_peer(&state_for_push, &peer, &msg_for_push);
            }
        });
    }

    let err_json = delivery_error
        .as_deref()
        .map(json_escape)
        .unwrap_or_else(|| "null".to_string());
    let resp = format!(
        "{{\"ok\":true,\"message\":{},\"queued_peers\":{},\"delivered\":{},\"delivery_error\":{}}}",
        msg.to_json(),
        target_count,
        delivered,
        err_json
    );
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

fn handle_ingest_message(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let max_body = (state.config.max_clipboard_bytes as u64).max(1024 * 1024) + 65536;
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, max_body) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let text = String::from_utf8_lossy(&body);
    let json = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    let content = match json.get("content").and_then(|v| v.as_str()) {
        Some(s) => s.to_string(),
        None => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "content is required");
            return;
        }
    };
    if content.len() > state.config.max_clipboard_bytes {
        let _ = write_error(
            reader.get_mut(),
            "413 Payload Too Large",
            "content exceeds max_clipboard_bytes",
        );
        return;
    }

    let id = json
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| generate_id("msg"));
    let from_id = json
        .get("from_id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let from_name = json
        .get("from_name")
        .and_then(|v| v.as_str())
        .unwrap_or("peer")
        .to_string();
    let to_id = json
        .get("to_id")
        .and_then(|v| v.as_str())
        .unwrap_or("all")
        .to_string();
    let kind = match json.get("kind").and_then(|v| v.as_str()) {
        Some("clipboard") => "clipboard".to_string(),
        _ => "text".to_string(),
    };
    let manual_clipboard = req
        .header("x-landrop-clipboard-manual")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    // 本机未开启自动剪贴板同步时，忽略其它设备「自动」广播过来的剪贴板内容：
    // 不入历史、不弹消息、不写剪贴板；只有对方在页面上明确点击「推送」的才作为消息接收。
    if kind == "clipboard" && !state.clipboard.is_enabled() && !manual_clipboard {
        let _ = write_json(
            reader.get_mut(),
            "200 OK",
            "{\"ok\":true,\"ignored\":\"clipboard_disabled\"}",
        );
        return;
    }
    let sha256 = json
        .get("sha256")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| sha256_hex(content.as_bytes()));
    let ts = json
        .get("ts")
        .and_then(|v| v.as_u64())
        .unwrap_or_else(now_secs);

    // 去重检查：按消息 ID 去重
    let existing = state.storage.list_messages();
    if existing.iter().any(|m| m.id == id) {
        let _ = write_json(reader.get_mut(), "200 OK", "{\"ok\":true,\"deduped\":true}");
        return;
    }

    let msg = TextMessage {
        id,
        from_id,
        from_name,
        to_id,
        content,
        kind: kind.clone(),
        sha256,
        ts,
    };

    // 单向手动添加 / 对方不在本机设备列表时：按消息来源地址自动登记发送方，
    // 否则对端发来的私聊消息会因为没有会话条目而在界面上「消失」。
    let from_ip = reader
        .get_ref()
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let sender_port = json
        .get("sender_port")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u16;
    register_inbound_peer(
        state,
        &msg.from_id,
        &msg.from_name,
        &from_ip,
        sender_port,
    );

    state.storage.add_message(msg.clone());
    state.events.publish(SseEvent::new("message", msg.to_json()));
    if kind == "clipboard" {
        let _ = state.clipboard.apply_remote(&msg.content, &msg.sha256);
        state
            .events
            .publish(SseEvent::new("clipboard", msg.to_json()));
    }

    let resp = format!("{{\"ok\":true,\"deduped\":false,\"message\":{}}}", msg.to_json());
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

/// 收到未知设备发来的消息 / 文件时，按来源 IP（及对端自报的端口）把它登记进设备表，
/// 使接收端立刻出现对应会话并能直接回复。仅新增，不覆盖已有节点（避免把广播发现的节点标成手动）。
fn register_inbound_peer(
    state: &AppState,
    from_id: &str,
    from_name: &str,
    ip: &str,
    sender_port: u16,
) {
    let from_id = from_id.trim();
    if from_id.is_empty()
        || from_id == "unknown"
        || from_id == state.config.device_id
        || ip.trim().is_empty()
    {
        return;
    }
    if state.discovery.find_peer(from_id).is_some() {
        // 已知设备主动发来消息/文件：说明它当前在线（此前可能被探测为离线）
        if state.discovery.set_peer_online(from_id, true) {
            if let Some(peer) = state.discovery.find_peer(from_id) {
                state
                    .events
                    .publish(SseEvent::new("peer_update", peer.to_json()));
            }
        }
        return;
    }
    let port = if sender_port == 0 {
        state.config.http_port
    } else {
        sender_port
    };
    let name = {
        let n = from_name.trim();
        if n.is_empty() {
            None
        } else {
            Some(n.to_string())
        }
    };
    if let Ok(peer) = state
        .discovery
        .add_manual_peer_with_id(ip, port, name, Some(from_id))
    {
        state
            .events
            .publish(SseEvent::new("peer_update", peer.to_json()));
    }
}

fn handle_clipboard_push(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = if cl > 0 {
        match read_body_limited(reader, cl, 64 * 1024) {
            Ok(b) => b,
            Err(e) => {
                let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
                return;
            }
        }
    } else {
        Vec::new()
    };

    let to_id = if !body.is_empty() {
        let text = String::from_utf8_lossy(&body);
        parse_json(&text)
            .ok()
            .and_then(|v| {
                v.get("to_id")
                    .and_then(|x| x.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "all".to_string())
    } else {
        "all".to_string()
    };

    let content = match state.clipboard.read_current() {
        Ok(Some(c)) if !c.is_empty() => c,
        Ok(_) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "clipboard is empty");
            return;
        }
        Err(e) => {
            let _ = write_error(reader.get_mut(), "500 Internal Server Error", &e);
            return;
        }
    };

    if content.len() > state.config.max_clipboard_bytes {
        let _ = write_error(
            reader.get_mut(),
            "413 Payload Too Large",
            "clipboard exceeds max_clipboard_bytes",
        );
        return;
    }

    let sha256 = sha256_hex(content.as_bytes());
    let msg = TextMessage {
        id: generate_id("clip"),
        from_id: state.config.device_id.clone(),
        from_name: state.live.device_name(),
        to_id: to_id.clone(),
        content: content.clone(),
        kind: "clipboard".to_string(),
        sha256: sha256.clone(),
        ts: now_secs(),
    };

    state.storage.add_message(msg.clone());
    state.events.publish(SseEvent::new("message", msg.to_json()));
    state
        .events
        .publish(SseEvent::new("clipboard", msg.to_json()));

    let targets = resolve_target_peers(state, &to_id);
    let target_count = targets.len();
    if !targets.is_empty() {
        let from_id = state.config.device_id.clone();
        let from_name = state.live.device_name();
        let state_for_push = Arc::clone(state);
        thread::spawn(move || {
            for peer in targets {
                let _ = deliver_clipboard_to_peer(
                    &state_for_push,
                    &peer,
                    &content,
                    &from_id,
                    &from_name,
                    &sha256,
                    true, // 用户手动点击「推送」
                );
            }
        });
    }

    let resp = format!(
        "{{\"ok\":true,\"message\":{},\"queued_peers\":{}}}",
        msg.to_json(),
        target_count
    );
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

fn handle_clipboard_toggle(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = if cl > 0 {
        match read_body_limited(reader, cl, 16 * 1024) {
            Ok(b) => b,
            Err(e) => {
                let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
                return;
            }
        }
    } else {
        Vec::new()
    };

    let desired = if !body.is_empty() {
        let text = String::from_utf8_lossy(&body);
        parse_json(&text)
            .ok()
            .and_then(|v| v.get("enabled").and_then(|b| b.as_bool()))
    } else {
        None
    };

    let new_enabled = desired.unwrap_or_else(|| !state.clipboard.is_enabled());
    state.clipboard.set_enabled(new_enabled);
    // 剪贴板开关属于持久化运行设置：同步写入 data/settings.json，下次启动沿用
    let _ = settings::write_settings_file(
        &state.live.settings_path(),
        &state.live.device_name(),
        &state.storage.download_dir(),
        &state.storage.cache_dir(),
        state.storage.max_file_bytes(),
        state.storage.max_messages(),
        new_enabled,
    );

    let payload = format!("{{\"auto_clipboard_sync\":{new_enabled}}}");
    state.events.publish(SseEvent::new("config_change", &payload));
    let resp = format!("{{\"ok\":true,\"auto_clipboard_sync\":{new_enabled}}}");
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

/* ============================== 设置（本机回环专用） ============================== */

/// 生成 `GET /api/settings` 的 JSON：当前目录设置（精简版设置只暴露保存目录与缓存目录）+ 占用统计。
fn build_settings_json(state: &AppState) -> String {
    let download_dir = state.storage.download_dir();
    let cache_dir = state.storage.cache_dir();
    let data_dir = state.live.data_dir().to_path_buf();
    let dl_usage = settings::dir_usage(&download_dir);
    let cache_usage = settings::dir_usage(&cache_dir);
    let data_usage_raw = settings::dir_usage(&data_dir);
    // 默认缓存目录位于数据目录内部：统计时扣除，避免重复计算
    let data_inside_cache = cache_dir != data_dir && cache_dir.starts_with(&data_dir);
    let data_usage = if data_inside_cache {
        settings::DirUsage {
            bytes: data_usage_raw.bytes.saturating_sub(cache_usage.bytes),
            files: data_usage_raw.files.saturating_sub(cache_usage.files),
        }
    } else {
        data_usage_raw
    };
    let (free_bytes, total_bytes) = settings::disk_space(&cache_dir).unwrap_or((0, 0));
    let log_file = state.live.log_path();
    format!(
        "{{\"ok\":true,\"version\":{},\"device_name\":{},\"http_port\":{},\"auth_required\":{},\"download_dir\":{},\"cache_dir\":{},\"data_dir\":{},\"settings_file\":{},\"log_file\":{},\"usage\":{{\"download_bytes\":{},\"download_files\":{},\"cache_bytes\":{},\"cache_files\":{},\"data_bytes\":{},\"data_files\":{},\"log_bytes\":{},\"free_bytes\":{},\"total_bytes\":{}}}}}",
        json_escape(APP_VERSION),
        json_escape(&state.live.device_name()),
        state.config.http_port,
        state.config.requires_auth(),
        json_escape(&download_dir.to_string_lossy()),
        json_escape(&cache_dir.to_string_lossy()),
        json_escape(&data_dir.to_string_lossy()),
        json_escape(&state.live.settings_path().to_string_lossy()),
        json_escape(&log_file.to_string_lossy()),
        dl_usage.bytes,
        dl_usage.files,
        cache_usage.bytes,
        cache_usage.files,
        data_usage.bytes,
        data_usage.files,
        std::fs::metadata(&log_file).map(|m| m.len()).unwrap_or(0),
        free_bytes,
        total_bytes,
    )
}

fn handle_get_settings(state: &Arc<AppState>, stream: &mut TcpStream) {
    let body = build_settings_json(state);
    let _ = write_json(stream, "200 OK", &body);
}

fn is_path_ancestor(ancestor: &std::path::Path, child: &std::path::Path) -> bool {
    ancestor != child && child.starts_with(ancestor)
}

/// 校验并准备一个可写目录：转绝对路径、拒绝磁盘根目录/受保护目录、创建并写入探针验证权限。
fn validate_directory(
    raw: &str,
    label: &str,
    forbidden: &[(&str, &std::path::Path)],
) -> Result<std::path::PathBuf, String> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return Err(format!("{label}不能为空"));
    }
    if trimmed.contains('\0') {
        return Err(format!("{label}包含非法字符"));
    }
    let path = absolutize_path(std::path::Path::new(trimmed));
    if path.parent().is_none() {
        return Err(format!("{label}不能是磁盘根目录：{}", path.display()));
    }
    for (other_label, other) in forbidden {
        if path == *other {
            return Err(format!(
                "{label}不能与{other_label}相同：{}",
                path.display()
            ));
        }
    }
    std::fs::create_dir_all(&path)
        .map_err(|e| format!("无法创建{label} {}：{e}", path.display()))?;
    if !path.is_dir() {
        return Err(format!("{label}不是目录：{}", path.display()));
    }
    let probe = path.join(format!(".landrop_write_test_{}", std::process::id()));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
        }
        Err(e) => {
            return Err(format!(
                "{label}不可写（请检查权限或换一个路径）{}：{e}",
                path.display()
            ));
        }
    }
    Ok(path)
}

/// `POST /api/settings` —— 精简版设置：只允许修改保存目录与缓存目录（可只传其中一个）。
/// 先校验并持久化到 settings.json，成功后再应用到运行时，避免出现「写盘失败但已生效」。
fn handle_update_settings(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let text = String::from_utf8_lossy(&body);
    let json = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    if json.as_object().is_none() {
        let _ = write_error(
            reader.get_mut(),
            "400 Bad Request",
            "settings body must be a JSON object",
        );
        return;
    }

    let data_dir = state.live.data_dir().to_path_buf();
    let mut download_dir = state.storage.download_dir();
    let mut cache_dir = state.storage.cache_dir();

    if let Some(v) = json.get("download_dir") {
        let Some(s) = v.as_str() else {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "download_dir must be a string");
            return;
        };
        let forbidden = [
            ("数据目录", data_dir.as_path()),
            ("缓存目录", cache_dir.as_path()),
        ];
        match validate_directory(s, "保存目录", &forbidden) {
            Ok(p) => download_dir = p,
            Err(e) => {
                let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
                return;
            }
        }
    }

    if let Some(v) = json.get("cache_dir") {
        let Some(s) = v.as_str() else {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "cache_dir must be a string");
            return;
        };
        let forbidden = [
            ("数据目录", data_dir.as_path()),
            ("保存目录", download_dir.as_path()),
        ];
        match validate_directory(s, "缓存目录", &forbidden) {
            Ok(p) => {
                if is_path_ancestor(&p, &data_dir) {
                    let _ = write_error(
                        reader.get_mut(),
                        "400 Bad Request",
                        "缓存目录不能包含数据目录（清理缓存可能误删设备 ID 与日志）",
                    );
                    return;
                }
                cache_dir = p;
            }
            Err(e) => {
                let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
                return;
            }
        }
    }

    // 先持久化，失败则不改动任何运行状态
    if let Err(e) = settings::write_settings_file(
        &state.live.settings_path(),
        &state.live.device_name(),
        &download_dir,
        &cache_dir,
        state.storage.max_file_bytes(),
        state.storage.max_messages(),
        state.clipboard.is_enabled(),
    ) {
        let _ = write_error(reader.get_mut(), "500 Internal Server Error", &e);
        return;
    }

    if download_dir != state.storage.download_dir() {
        if let Err(e) = state.storage.set_download_dir(download_dir.clone()) {
            let _ = write_error(reader.get_mut(), "500 Internal Server Error", &e);
            return;
        }
    }
    if cache_dir != state.storage.cache_dir() {
        if let Err(e) = state.storage.set_cache_dir(cache_dir.clone()) {
            let _ = write_error(reader.get_mut(), "500 Internal Server Error", &e);
            return;
        }
    }

    let payload = format!(
        "{{\"download_dir\":{},\"cache_dir\":{}}}",
        json_escape(&download_dir.to_string_lossy()),
        json_escape(&cache_dir.to_string_lossy()),
    );
    state
        .events
        .publish(SseEvent::new("config_change", &payload));

    let body = build_settings_json(state);
    let _ = write_json(reader.get_mut(), "200 OK", &body);
}

/// `POST /api/settings/clear-cache` —— 清理缓存目录中可重建的内容（浏览器 profile 缓存、过期上传临时文件）。
fn handle_clear_cache(state: &Arc<AppState>, stream: &mut TcpStream) {
    let cache_dir = state.storage.cache_dir();
    let download_dir = state.storage.download_dir();
    let (removed, freed) = settings::cleanup_cache(&cache_dir, &download_dir);
    let after = settings::dir_usage(&cache_dir).bytes;
    let body = format!(
        "{{\"ok\":true,\"removed\":{removed},\"freed_bytes\":{freed},\"cache_bytes\":{after}}}"
    );
    let _ = write_json(stream, "200 OK", &body);
}

/// `POST /api/settings/open-folder` —— 在资源管理器中打开保存/缓存/数据目录（仅本机回环）。
fn handle_open_folder(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = if cl > 0 {
        match read_body_limited(reader, cl, 16 * 1024) {
            Ok(b) => b,
            Err(e) => {
                let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
                return;
            }
        }
    } else {
        Vec::new()
    };
    let which = if body.is_empty() {
        "downloads".to_string()
    } else {
        let text = String::from_utf8_lossy(&body);
        parse_json(&text)
            .ok()
            .and_then(|v| {
                v.get("which")
                    .and_then(|w| w.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "downloads".to_string())
    };
    let path = match which.as_str() {
        "downloads" => state.storage.download_dir(),
        "cache" => state.storage.cache_dir(),
        "data" => state.live.data_dir().to_path_buf(),
        other => {
            let _ = write_error(
                reader.get_mut(),
                "400 Bad Request",
                &format!("unknown folder: {other}"),
            );
            return;
        }
    };
    let _ = std::fs::create_dir_all(&path);

    #[cfg(windows)]
    {
        match std::process::Command::new("explorer")
            .arg(&path)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_) => {
                let resp = format!(
                    "{{\"ok\":true,\"which\":{},\"path\":{}}}",
                    json_escape(&which),
                    json_escape(&path.to_string_lossy())
                );
                let _ = write_json(reader.get_mut(), "200 OK", &resp);
            }
            Err(e) => {
                let _ = write_error(
                    reader.get_mut(),
                    "500 Internal Server Error",
                    &format!("无法打开目录：{e}"),
                );
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = write_error(
            reader.get_mut(),
            "501 Not Implemented",
            "opening folders is only supported on Windows",
        );
    }
}

fn handle_file_upload(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let content_length = match req.content_length() {
        Some(len) => len,
        None => {
            let _ = write_error(
                reader.get_mut(),
                "411 Length Required",
                "missing Content-Length header",
            );
            return;
        }
    };
    if content_length > state.storage.max_file_bytes() {
        let _ = write_error(
            reader.get_mut(),
            "413 Payload Too Large",
            "file exceeds max_file_bytes",
        );
        return;
    }

    let original_name = req
        .header("x-filename")
        .map(percent_decode)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "upload.bin".to_string());
    let from_id = req
        .header("x-from-id")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| state.config.device_id.clone());
    let from_name = req
        .header("x-from-name")
        .map(percent_decode)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| state.live.device_name());
    let expected_sha256 = req
        .header("x-sha256")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let target_peer = req
        .header("x-target-peer")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let is_relay = req
        .header("x-landrop-relay")
        .map(|s| s.trim() == "1")
        .unwrap_or(false);

    // 定向私聊标记（空 = 群聊广播）：
    // - 本机上传：目标为具体设备时记录该对端 ID，"all"/未指定视为群聊；
    // - 中继接收：读取中继请求的 `X-Private-To`，即本机 device_id。
    let to_id = if is_relay {
        req.header("x-private-to")
            .map(percent_decode)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    } else {
        match target_peer.as_deref() {
            Some(t) if !t.eq_ignore_ascii_case("all") => t.to_string(),
            _ => String::new(),
        }
    };

    // 若对方是首次联系我们（例如只在本机手动添加了对方），自动把发送方登记为设备，
    // 否则文件会因为会话不存在而看不到。
    {
        let peer_ip = reader
            .get_ref()
            .peer_addr()
            .map(|a| a.ip().to_string())
            .unwrap_or_default();
        let sender_port = req
            .header("x-landrop-sender-port")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .unwrap_or(0);
        if is_relay || from_id != state.config.device_id {
            register_inbound_peer(state, &from_id, &from_name, &peer_ip, sender_port);
        }
    }

    let body_reader = (&mut *reader).take(content_length);
    // 仅对其它设备（中继 / 局域网其它电脑）发来的文件跟踪接收进度：
    // 本机界面上传由浏览器 XHR 自己显示 上传中 / 速度 / 大小，避免同一次传输出现两行
    let track_receive = from_id != state.config.device_id;
    let receive_id = if track_receive {
        Some(state.transfers.begin(
            Direction::Receive,
            &original_name,
            content_length,
            &from_id,
            &from_name,
            "",
        ))
    } else {
        None
    };
    let mut body_reader = ProgressReader::new(
        body_reader,
        receive_id
            .clone()
            .map(|id| (Arc::clone(&state.transfers), id)),
    );
    let meta = match state.storage.save_stream(
        &original_name,
        content_length,
        &mut body_reader,
        &from_id,
        &from_name,
        &to_id,
        expected_sha256.as_deref(),
    ) {
        Ok(m) => m,
        Err(e) => {
            if let Some(id) = &receive_id {
                state.transfers.fail(id, &e);
            }
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    if let Some(id) = &receive_id {
        state.transfers.finish(id, &meta.id);
    }

    state
        .events
        .publish(SseEvent::new("file_ready", meta.to_json()));

    if !is_relay {
        if let Some(target) = target_peer {
            let targets = resolve_target_peers(state, &target);
            if !targets.is_empty() {
                if let Some((saved_meta, saved_path)) = state.storage.get_file(&meta.id) {
                    let state_for_push = Arc::clone(state);
                    thread::spawn(move || {
                        for peer in targets {
                            let _ = deliver_file_to_peer(&state_for_push, &peer, &saved_meta, &saved_path);
                        }
                    });
                }
            }
        }
    }

    let _ = write_json(reader.get_mut(), "200 OK", &meta.to_json());
}

fn handle_file_download(state: &Arc<AppState>, id: &str, stream: &mut TcpStream, inline: bool) {
    let (meta, path) = match state.storage.get_file(id) {
        Some(pair) => pair,
        None => {
            let _ = write_error(stream, "404 Not Found", "file not found");
            return;
        }
    };
    let content_type = if meta.mime.trim().is_empty() {
        "application/octet-stream"
    } else {
        meta.mime.as_str()
    };
    // 内联预览只允许常见位图格式：SVG/HTML 等可携带脚本的类型仍强制走下载，
    // 避免直接以同源页面打开时执行脚本；同时附带 sandbox CSP 做兜底。
    let is_inline_image = matches!(
        content_type.split(';').next().unwrap_or("").trim(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" | "image/x-icon"
    );
    if inline && !is_inline_image {
        let _ = write_error(
            stream,
            "415 Unsupported Media Type",
            "only raster images can be previewed inline",
        );
        return;
    }
    let mut file = match File::open(&path) {
        Ok(f) => f,
        Err(_) => {
            let _ = write_error(stream, "404 Not Found", "file missing on disk");
            return;
        }
    };
    let file_len = file.metadata().map(|m| m.len()).unwrap_or(meta.size);
    let fallback = ascii_fallback_filename(&meta.name);
    let encoded = percent_encode_rfc5987(&meta.name);
    let disposition = if inline {
        format!("inline; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
    } else {
        format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
    };

    let mut header = format!(
        "HTTP/1.1 200 OK\r\n\
Content-Type: {content_type}\r\n\
Content-Length: {file_len}\r\n\
Content-Disposition: {disposition}\r\n\
X-Content-Type-Options: nosniff\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n"
    );
    if inline {
        header.push_str("Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; sandbox\r\n");
    }
    header.push_str("\r\n");
    if stream.write_all(header.as_bytes()).is_err() {
        return;
    }

    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.flush();
}

fn handle_file_delete(state: &Arc<AppState>, id: &str, stream: &mut TcpStream) {
    match state.storage.delete_file(id, true) {
        Ok(deleted) => {
            if deleted {
                let payload = format!("{{\"id\":{}}}", json_escape(id));
                state.events.publish(SseEvent::new("file_deleted", &payload));
            }
            let resp = format!("{{\"deleted\":{deleted}}}");
            let _ = write_json(stream, "200 OK", &resp);
        }
        Err(e) => {
            let _ = write_error(stream, "500 Internal Server Error", &e);
        }
    }
}

/// `DELETE /api/messages/:id` —— 删除一条消息。
/// 若消息是自己发出的，还会异步通知对应接收方同步删除（撤回）；对方发来的消息只删本机记录。
fn handle_message_delete(state: &Arc<AppState>, id: &str, stream: &mut TcpStream) {
    let removed = match state.storage.delete_message(id) {
        Some(m) => m,
        None => {
            let _ = write_json(
                stream,
                "200 OK",
                "{\"ok\":true,\"deleted\":false,\"recall_targets\":0}",
            );
            return;
        }
    };
    let payload = format!("{{\"id\":{}}}", json_escape(id));
    state
        .events
        .publish(SseEvent::new("message_deleted", &payload));

    let mut recall_targets = 0usize;
    if removed.from_id == state.config.device_id {
        let targets = resolve_target_peers(state, &removed.to_id);
        recall_targets = targets.len();
        if !targets.is_empty() {
            let msg_id = removed.id.clone();
            let state_for_push = Arc::clone(state);
            thread::spawn(move || {
                for peer in targets {
                    let _ = deliver_recall_to_peer(&state_for_push, &peer, &msg_id);
                }
            });
        }
    }
    let resp = format!("{{\"ok\":true,\"deleted\":true,\"recall_targets\":{recall_targets}}}");
    let _ = write_json(stream, "200 OK", &resp);
}

/// `POST /api/messages/delete` —— 接收对端撤回通知，删除对应消息并推送 SSE。
fn handle_ingest_message_delete(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let text = String::from_utf8_lossy(&body);
    let json = match parse_json(&text) {
        Ok(v) => v,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
            return;
        }
    };
    let id = match json
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => s.to_string(),
        None => {
            let _ = write_error(reader.get_mut(), "400 Bad Request", "id is required");
            return;
        }
    };
    let deleted = state.storage.delete_message(&id).is_some();
    if deleted {
        let payload = format!("{{\"id\":{}}}", json_escape(&id));
        state
            .events
            .publish(SseEvent::new("message_deleted", &payload));
    }
    let resp = format!("{{\"ok\":true,\"deleted\":{deleted}}}");
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

/// `POST /api/messages/clear` —— 清空某个会话在本机的消息记录（不影响对方与磁盘文件）。
fn handle_messages_clear(
    state: &Arc<AppState>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let cl = req.content_length().unwrap_or(0);
    let body = match read_body_limited(reader, cl, 64 * 1024) {
        Ok(b) => b,
        Err(e) => {
            let _ = write_error(reader.get_mut(), "413 Payload Too Large", &e);
            return;
        }
    };
    let to_id = if cl == 0 {
        "all".to_string()
    } else {
        let text = String::from_utf8_lossy(&body);
        match parse_json(&text) {
            Ok(json) => json
                .get("to_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("all")
                .to_string(),
            Err(e) => {
                let _ = write_error(reader.get_mut(), "400 Bad Request", &e);
                return;
            }
        }
    };
    let removed = state
        .storage
        .clear_messages(&to_id, &state.config.device_id);
    let ids_json: Vec<String> = removed.iter().map(|i| json_escape(i)).collect();
    let payload = format!(
        "{{\"to_id\":{},\"ids\":[{}]}}",
        json_escape(&to_id),
        ids_json.join(",")
    );
    state
        .events
        .publish(SseEvent::new("messages_cleared", &payload));
    let resp = format!(
        "{{\"ok\":true,\"to_id\":{},\"cleared\":{}}}",
        json_escape(&to_id),
        removed.len()
    );
    let _ = write_json(reader.get_mut(), "200 OK", &resp);
}

fn handle_sse(state: &Arc<AppState>, stream: &mut TcpStream) {
    let header = "HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream; charset=utf-8\r\n\
Cache-Control: no-cache\r\n\
Connection: keep-alive\r\n\
X-Accel-Buffering: no\r\n\
X-Content-Type-Options: nosniff\r\n\
\r\n\
: connected\n\n";
    if stream.write_all(header.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }

    let rx = state.events.subscribe();
    loop {
        if let Some(guard) = &state.guard {
            if !guard.any_session_active() {
                break;
            }
        }
        match rx.recv_timeout(Duration::from_secs(SSE_KEEPALIVE_SECS)) {
            Ok(ev) => {
                let payload = ev.format_sse();
                if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_utf8_works() {
        let encoded = "%E4%BD%A0%E5%A5%BD%20LanDrop%21.txt";
        assert_eq!(percent_decode(encoded), "你好 LanDrop!.txt");
    }

    #[test]
    fn parse_request_preserves_buffered_body() {
        let raw = b"POST /api/messages HTTP/1.1\r\nHost: localhost\r\nContent-Length: 13\r\n\r\nhello world!!";
        let mut reader = BufReader::new(&raw[..]);
        let req = parse_request_head(&mut reader).unwrap().unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/api/messages");
        assert_eq!(req.content_length(), Some(13));
        let body = read_body_limited(&mut reader, 13, 1024).unwrap();
        assert_eq!(body, b"hello world!!");
    }

    #[test]
    fn event_hub_publishes_and_drops_disconnected() {
        let hub = EventHub::new();
        let rx1 = hub.subscribe();
        let rx2 = hub.subscribe();
        drop(rx2);
        hub.publish(SseEvent::new("message", "{\"ok\":true}"));
        let ev = rx1.try_recv().unwrap();
        assert_eq!(ev.event, "message");
        assert_eq!(hub.subscribers.lock().unwrap().len(), 1);
    }
}
