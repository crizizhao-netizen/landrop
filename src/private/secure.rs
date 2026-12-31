//! 端到端加密传输：配对、双向身份认证握手、AES-256-GCM 加密帧通道与消息 / 文件 / 撤回 RPC。
//!
//! 协议概要（全部经 TCP，默认端口 18443；不提供任何 HTTP 网页服务）：
//! 1. 握手消息：4 字节大端长度 + UTF-8 JSON（单条 ≤ 16 KiB）；
//! 2. 配对（PAIR）：一次性 6 位配对码作为预共享密钥，对临时 ECDH 协商结果做绑定，
//!    双方互相验证 HMAC（auth_b / auth_a）后把对方 ECDSA 静态公钥写入可信列表；
//! 3. 会话握手（HELLO）：双方发送临时 ECDH 公钥 + 随机数，并用各自长期 ECDSA 私钥
//!    对握手内容签名；对端用可信列表里固定的公钥验签（防冒充 / 防中间人）；
//! 4. 密钥派生：HKDF-SHA256(ECDH 共享密钥, salt=握手摘要) → 双向独立密钥 + 4 字节 nonce 前缀；
//! 5. 加密帧：`[type u8][seq u64][ct_len u32][ciphertext][tag 16]`，
//!    nonce = 4 字节方向前缀 || 8 字节序号，AAD = 帧头，序号严格递增防重放。

use super::crypto::{
    aes_gcm_open, aes_gcm_seal, ct_eq, ecdh_shared, export_ecc, generate_ecc, hex_decode,
    hex_encode, hkdf_sha256, hmac_sha256, random_bytes, sha256, EccAlg,
};
use super::identity::{fingerprint_of, TrustedDevice};
use super::ProContext;
use crate::protocol::{
    generate_id, json_escape, now_secs, parse_json, sha256_hex, JsonValue, SseEvent, TextMessage,
};
use crate::transfers::{Direction, ProgressReader};

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const PROTO: u64 = 1;
const MAX_HANDSHAKE_MSG: usize = 16 * 1024;
const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;
const CHUNK_SIZE: usize = 64 * 1024;

const TYPE_JSON: u8 = 1;
const TYPE_FILE_CHUNK: u8 = 2;
const TYPE_FINISHED: u8 = 3;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
pub const RPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const RPC_IO_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_IO_TIMEOUT: Duration = Duration::from_secs(120);

/* ============================== 明文握手消息 ============================== */

fn write_plain_msg(stream: &mut TcpStream, body: &str) -> Result<(), String> {
    let bytes = body.as_bytes();
    if bytes.len() > MAX_HANDSHAKE_MSG {
        return Err("handshake message too large".to_string());
    }
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
    stream
        .write_all(&out)
        .and_then(|_| stream.flush())
        .map_err(|e| format!("发送握手消息失败：{e}"))
}

fn read_plain_msg(stream: &mut TcpStream) -> Result<String, String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|e| format!("读取握手消息失败：{e}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HANDSHAKE_MSG {
        return Err("握手消息长度非法".to_string());
    }
    let mut buf = vec![0u8; len];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("读取握手消息失败：{e}"))?;
    String::from_utf8(buf).map_err(|_| "握手消息不是有效 UTF-8".to_string())
}

/* ============================== 加密帧通道 ============================== */

pub struct SecureConn {
    stream: TcpStream,
    send_key: [u8; 32],
    recv_key: [u8; 32],
    send_prefix: [u8; 4],
    recv_prefix: [u8; 4],
    send_seq: u64,
    recv_seq: u64,
}

impl SecureConn {
    fn new_client(stream: TcpStream, k: SessionKeys) -> Self {
        Self {
            stream,
            send_key: k.c2s_key,
            recv_key: k.s2c_key,
            send_prefix: k.c2s_prefix,
            recv_prefix: k.s2c_prefix,
            send_seq: 0,
            recv_seq: 0,
        }
    }

    fn new_server(stream: TcpStream, k: SessionKeys) -> Self {
        Self {
            stream,
            send_key: k.s2c_key,
            recv_key: k.c2s_key,
            send_prefix: k.s2c_prefix,
            recv_prefix: k.c2s_prefix,
            send_seq: 0,
            recv_seq: 0,
        }
    }

    pub fn set_io_timeout(&self, timeout: Duration) {
        let _ = self.stream.set_read_timeout(Some(timeout));
        let _ = self.stream.set_write_timeout(Some(timeout));
    }

    pub fn write_frame(&mut self, ftype: u8, payload: &[u8]) -> Result<(), String> {
        if payload.len() > MAX_FRAME_LEN {
            return Err("frame payload too large".to_string());
        }
        let seq = self.send_seq;
        let len = payload.len() as u32;
        let mut header = [0u8; 13];
        header[0] = ftype;
        header[1..9].copy_from_slice(&seq.to_be_bytes());
        header[9..13].copy_from_slice(&len.to_be_bytes());
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.send_prefix);
        nonce[4..].copy_from_slice(&seq.to_be_bytes());
        let (ct, tag) = aes_gcm_seal(&self.send_key, &nonce, &header, payload)?;
        self.stream
            .write_all(&header)
            .and_then(|_| self.stream.write_all(&ct))
            .and_then(|_| self.stream.write_all(&tag))
            .and_then(|_| self.stream.flush())
            .map_err(|e| format!("发送加密帧失败：{e}"))?;
        self.send_seq = seq.wrapping_add(1);
        Ok(())
    }

    pub fn read_frame(&mut self) -> Result<(u8, Vec<u8>), String> {
        let mut header = [0u8; 13];
        self.stream
            .read_exact(&mut header)
            .map_err(|e| format!("读取加密帧失败：{e}"))?;
        let ftype = header[0];
        let seq = u64::from_be_bytes(header[1..9].try_into().unwrap_or([0u8; 8]));
        let ct_len = u32::from_be_bytes(header[9..13].try_into().unwrap_or([0u8; 4])) as usize;
        if seq != self.recv_seq {
            return Err("加密帧序号异常（可能为重放或乱序攻击）".to_string());
        }
        if ct_len > MAX_FRAME_LEN {
            return Err("加密帧长度超出上限".to_string());
        }
        let mut ct = vec![0u8; ct_len];
        self.stream
            .read_exact(&mut ct)
            .map_err(|e| format!("读取加密帧失败：{e}"))?;
        let mut tag = [0u8; 16];
        self.stream
            .read_exact(&mut tag)
            .map_err(|e| format!("读取加密帧失败：{e}"))?;
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&self.recv_prefix);
        nonce[4..].copy_from_slice(&seq.to_be_bytes());
        let payload = aes_gcm_open(&self.recv_key, &nonce, &header, &ct, &tag)
            .map_err(|_| "加密帧认证失败（数据被篡改或密钥不匹配）".to_string())?;
        self.recv_seq = seq.wrapping_add(1);
        Ok((ftype, payload))
    }

    pub fn write_json(&mut self, json: &str) -> Result<(), String> {
        self.write_frame(TYPE_JSON, json.as_bytes())
    }

    pub fn read_json(&mut self) -> Result<String, String> {
        let (ftype, payload) = self.read_frame()?;
        if ftype != TYPE_JSON {
            return Err("期望 JSON 帧，收到其它类型".to_string());
        }
        String::from_utf8(payload).map_err(|_| "JSON 帧不是有效 UTF-8".to_string())
    }
}

/// 从加密文件块帧中顺序读取字节流，供 `Storage::save_stream` 使用。
struct FrameReader<'a> {
    conn: &'a mut SecureConn,
    remaining: u64,
    buf: Vec<u8>,
    pos: usize,
}

impl<'a> FrameReader<'a> {
    fn new(conn: &'a mut SecureConn, total: u64) -> Self {
        Self {
            conn,
            remaining: total,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl Read for FrameReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        if self.pos >= self.buf.len() {
            let (ftype, data) = self
                .conn
                .read_frame()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if ftype != TYPE_FILE_CHUNK {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected frame type during file transfer",
                ));
            }
            if data.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "empty file chunk",
                ));
            }
            if data.len() as u64 > self.remaining {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "file chunk exceeds declared size",
                ));
            }
            self.buf = data;
            self.pos = 0;
        }
        let avail = self.buf.len() - self.pos;
        let want = out.len().min(avail).min(self.remaining as usize);
        out[..want].copy_from_slice(&self.buf[self.pos..self.pos + want]);
        self.pos += want;
        self.remaining -= want as u64;
        Ok(want)
    }
}

/* ============================== 密钥派生 ============================== */

struct SessionKeys {
    c2s_key: [u8; 32],
    s2c_key: [u8; 32],
    c2s_prefix: [u8; 4],
    s2c_prefix: [u8; 4],
}

fn hello_signing_input(
    role: &str,
    device_id: &str,
    listen_port: u16,
    eph_pub: &[u8],
    nonce: &[u8],
) -> Vec<u8> {
    format!(
        "landrop-pro-hello-v1|{role}|{device_id}|{listen_port}|{}|{}",
        hex_encode(eph_pub),
        hex_encode(nonce)
    )
    .into_bytes()
}

fn session_transcript(
    client_id: &str,
    server_id: &str,
    client_eph: &[u8],
    server_eph: &[u8],
    client_nonce: &[u8],
    server_nonce: &[u8],
) -> [u8; 32] {
    let text = format!(
        "landrop-pro-session-v1|{client_id}|{server_id}|{}|{}|{}|{}",
        hex_encode(client_eph),
        hex_encode(server_eph),
        hex_encode(client_nonce),
        hex_encode(server_nonce),
    );
    sha256(text.as_bytes())
}

fn derive_session_keys(shared: &[u8; 32], transcript: &[u8; 32]) -> SessionKeys {
    let km = hkdf_sha256(
        shared,
        transcript,
        b"landrop-pro-session-keys-v1",
        64,
    );
    let mut c2s_key = [0u8; 32];
    let mut s2c_key = [0u8; 32];
    c2s_key.copy_from_slice(&km[..32]);
    s2c_key.copy_from_slice(&km[32..]);
    let c2s_hash = sha256(format!("c2s|{}", hex_encode(transcript)).as_bytes());
    let s2c_hash = sha256(format!("s2c|{}", hex_encode(transcript)).as_bytes());
    let mut c2s_prefix = [0u8; 4];
    let mut s2c_prefix = [0u8; 4];
    c2s_prefix.copy_from_slice(&c2s_hash[..4]);
    s2c_prefix.copy_from_slice(&s2c_hash[..4]);
    SessionKeys {
        c2s_key,
        s2c_key,
        c2s_prefix,
        s2c_prefix,
    }
}

/* ============================== JSON 小工具 ============================== */

fn jstr<'a>(json: &'a JsonValue, key: &str) -> &'a str {
    json.get(key).and_then(|v| v.as_str()).unwrap_or("").trim()
}

fn ok_reply(extra: &str) -> String {
    if extra.is_empty() {
        "{\"ok\":true}".to_string()
    } else {
        format!("{{\"ok\":true,{extra}}}")
    }
}

fn err_reply(msg: &str) -> String {
    format!("{{\"ok\":false,\"error\":{}}}", json_escape(msg))
}

fn resolve_addr(host: &str, port: u16) -> Result<SocketAddr, String> {
    let host = host.trim();
    if host.is_empty() {
        return Err("地址不能为空".to_string());
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("无法解析地址 {host}:{port}：{e}"))?
        .next()
        .ok_or_else(|| format!("无法解析地址 {host}:{port}"))
}

fn publish_peer_change(ctx: &ProContext, dev: &TrustedDevice) {
    ctx.events
        .publish(SseEvent::new("peer_update", dev.to_peer_info().to_json()));
    publish_peers_list(ctx);
}

fn publish_peers_list(ctx: &ProContext) {
    let items: Vec<String> = ctx.trust.list_peers().iter().map(|p| p.to_json()).collect();
    ctx.events
        .publish(SseEvent::new("peers", format!("[{}]", items.join(","))));
}

/* ============================== 配对：被配对方（主机） ============================== */

fn pair_transcript_prefix(
    a_static: &[u8],
    b_static: &[u8],
    a_eph: &[u8],
    b_eph: &[u8],
    a_nonce: &[u8],
    b_nonce: &[u8],
) -> Vec<u8> {
    format!(
        "landrop-pro-pair-v1|{}|{}|{}|{}|{}|{}",
        hex_encode(a_static),
        hex_encode(b_static),
        hex_encode(a_eph),
        hex_encode(b_eph),
        hex_encode(a_nonce),
        hex_encode(b_nonce),
    )
    .into_bytes()
}

fn pair_key(
    shared: &[u8; 32],
    a_nonce: &[u8],
    b_nonce: &[u8],
    code: &str,
) -> [u8; 32] {
    let mut salt = Vec::with_capacity(a_nonce.len() + b_nonce.len());
    salt.extend_from_slice(a_nonce);
    salt.extend_from_slice(b_nonce);
    let mut info = b"landrop-pro-pair-key-v1|".to_vec();
    info.extend_from_slice(code.as_bytes());
    let km = hkdf_sha256(shared, &salt, &info, 32);
    let mut key = [0u8; 32];
    key.copy_from_slice(&km);
    key
}

fn pair_auth(key: &[u8; 32], prefix: &[u8], role: &str) -> [u8; 32] {
    let mut msg = Vec::with_capacity(prefix.len() + 8);
    msg.extend_from_slice(prefix);
    msg.push(b'|');
    msg.extend_from_slice(role.as_bytes());
    hmac_sha256(key, &msg)
}

fn handle_pair_request(ctx: &Arc<ProContext>, mut stream: TcpStream, req: &JsonValue) -> Result<(), String> {
    let Some((active_code, _)) = ctx.pairing.current() else {
        let _ = write_plain_msg(
            &mut stream,
            "{\"t\":\"pair_err\",\"error\":\"对方未开启配对（配对码未生成或已过期）\"}",
        );
        return Ok(());
    };
    if !ctx.pairing.allow_attempt() {
        let _ = write_plain_msg(
            &mut stream,
            "{\"t\":\"pair_err\",\"error\":\"配对尝试次数过多，请在主机上重新生成配对码\"}",
        );
        return Ok(());
    }
    let err = |stream: &mut TcpStream, msg: &str| {
        let _ = write_plain_msg(stream, &format!("{{\"t\":\"pair_err\",\"error\":{}}}", json_escape(msg)));
    };

    let a_id = jstr(req, "device_id");
    let a_name_raw = jstr(req, "name");
    let a_name = if a_name_raw.is_empty() { "未知设备" } else { a_name_raw };
    let a_listen_port = req.get("listen_port").and_then(|v| v.as_u64()).unwrap_or(0);
    if a_id.is_empty() || a_id == ctx.config.device_id || a_id.len() > 96 {
        err(&mut stream, "设备身份非法");
        return Ok(());
    }
    if a_listen_port == 0 || a_listen_port > 65535 {
        err(&mut stream, "端口非法");
        return Ok(());
    }
    let a_static = match hex_decode(jstr(req, "static_pub")) {
        Ok(v) if v.len() == 72 => v,
        _ => {
            err(&mut stream, "公钥格式非法");
            return Ok(());
        }
    };
    let a_eph = match hex_decode(jstr(req, "eph_pub")) {
        Ok(v) if v.len() == 72 => v,
        _ => {
            err(&mut stream, "临时公钥格式非法");
            return Ok(());
        }
    };
    let a_nonce = match hex_decode(jstr(req, "nonce")) {
        Ok(v) if v.len() == 16 => v,
        _ => {
            err(&mut stream, "随机数格式非法");
            return Ok(());
        }
    };

    let b_eph = generate_ecc(EccAlg::EcdhP256)?;
    let b_eph_pub = export_ecc(&b_eph, false)?;
    let b_nonce = random_bytes(16)?;
    let shared = ecdh_shared(&b_eph, &a_eph)?;
    let prefix = pair_transcript_prefix(
        &a_static,
        &ctx.identity.static_pub,
        &a_eph,
        &b_eph_pub,
        &a_nonce,
        &b_nonce,
    );
    let key = pair_key(&shared, &a_nonce, &b_nonce, &active_code);
    let auth_b = pair_auth(&key, &prefix, "server");
    let auth_a_expected = pair_auth(&key, &prefix, "client");

    let resp = format!(
        "{{\"t\":\"pair_resp\",\"proto\":{PROTO},\"device_id\":{},\"name\":{},\"listen_port\":{},\"static_pub\":{},\"eph_pub\":{},\"nonce\":{},\"auth\":{}}}",
        json_escape(&ctx.config.device_id),
        json_escape(&ctx.live.device_name()),
        ctx.listen_port,
        json_escape(&hex_encode(&ctx.identity.static_pub)),
        json_escape(&hex_encode(&b_eph_pub)),
        json_escape(&hex_encode(&b_nonce)),
        json_escape(&hex_encode(&auth_b)),
    );
    write_plain_msg(&mut stream, &resp)?;

    let confirm_raw = read_plain_msg(&mut stream)?;
    let confirm = parse_json(&confirm_raw).unwrap_or(JsonValue::Null);
    if confirm.get("t").and_then(|v| v.as_str()) != Some("pair_confirm") {
        ctx.pairing.record_failure();
        err(&mut stream, "配对确认格式非法");
        return Ok(());
    }
    let auth_a = hex_decode(jstr(&confirm, "auth")).unwrap_or_default();
    if auth_a.len() != 32 || !ct_eq(&auth_a, &auth_a_expected) {
        ctx.pairing.record_failure();
        err(&mut stream, "配对码不正确");
        return Ok(());
    }

    ctx.pairing.consume();
    let source_ip = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let device = TrustedDevice {
        device_id: a_id.to_string(),
        name: a_name.to_string(),
        static_pub: a_static.clone(),
        ip: source_ip,
        port: a_listen_port as u16,
        fingerprint: fingerprint_of(&a_static),
        paired_at: now_secs(),
        online: true,
        last_seen: now_secs(),
    };
    let saved = ctx.trust.upsert(device)?;
    publish_peer_change(ctx, &saved);
    crate::app::log_line(&format!(
        "纯享版配对成功：{}（{}）来自 {}:{}",
        saved.name, saved.device_id, saved.ip, saved.port
    ));
    let _ = write_plain_msg(
        &mut stream,
        &format!("{{\"t\":\"pair_ok\",\"device_id\":{}}}", json_escape(&ctx.config.device_id)),
    );
    Ok(())
}

/* ============================== 配对：发起方（客户端） ============================== */

pub fn pair_with(ctx: &Arc<ProContext>, ip: &str, port: u16, code: &str) -> Result<TrustedDevice, String> {
    let ip = ip.trim();
    let code = code.trim();
    if ip.is_empty() {
        return Err("请填写对方 IP 地址".to_string());
    }
    if port == 0 {
        return Err("端口号无效".to_string());
    }
    if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
        return Err("配对码应为 6 位数字".to_string());
    }
    let addr = resolve_addr(ip, port)?;
    let mut stream = TcpStream::connect_timeout(&addr, RPC_CONNECT_TIMEOUT)
        .map_err(|e| format!("无法连接到 {ip}:{port}（请确认对方已启动纯享版、地址与端口正确、防火墙放行）：{e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));

    let a_eph = generate_ecc(EccAlg::EcdhP256)?;
    let a_eph_pub = export_ecc(&a_eph, false)?;
    let a_nonce = random_bytes(16)?;
    let req = format!(
        "{{\"t\":\"pair_req\",\"proto\":{PROTO},\"device_id\":{},\"name\":{},\"listen_port\":{},\"static_pub\":{},\"eph_pub\":{},\"nonce\":{}}}",
        json_escape(&ctx.config.device_id),
        json_escape(&ctx.live.device_name()),
        ctx.listen_port,
        json_escape(&hex_encode(&ctx.identity.static_pub)),
        json_escape(&hex_encode(&a_eph_pub)),
        json_escape(&hex_encode(&a_nonce)),
    );
    write_plain_msg(&mut stream, &req)?;
    let resp_raw = read_plain_msg(&mut stream)?;
    let resp = parse_json(&resp_raw).map_err(|e| format!("对方响应无法解析：{e}"))?;
    let t = resp.get("t").and_then(|v| v.as_str()).unwrap_or("");
    if t == "pair_err" {
        return Err(jstr(&resp, "error").to_string());
    }
    if t != "pair_resp" {
        return Err("对方不是纯享版桌面端，或协议版本不匹配".to_string());
    }
    let b_id = jstr(&resp, "device_id").to_string();
    let b_name = {
        let n = jstr(&resp, "name");
        if n.is_empty() { "未知设备".to_string() } else { n.to_string() }
    };
    if b_id.is_empty() || b_id == ctx.config.device_id {
        return Err("对方设备身份非法".to_string());
    }
    let b_listen_port = resp.get("listen_port").and_then(|v| v.as_u64()).unwrap_or(0);
    let b_static = hex_decode(jstr(&resp, "static_pub")).map_err(|_| "对方公钥格式非法".to_string())?;
    let b_eph = hex_decode(jstr(&resp, "eph_pub")).map_err(|_| "对方临时公钥格式非法".to_string())?;
    let b_nonce = hex_decode(jstr(&resp, "nonce")).map_err(|_| "对方随机数格式非法".to_string())?;
    let auth_b = hex_decode(jstr(&resp, "auth")).map_err(|_| "对方验证码格式非法".to_string())?;
    if b_static.len() != 72 || b_eph.len() != 72 || b_nonce.len() != 16 || auth_b.len() != 32 {
        return Err("对方返回的配对参数长度非法".to_string());
    }

    let shared = ecdh_shared(&a_eph, &b_eph)?;
    let prefix = pair_transcript_prefix(
        &ctx.identity.static_pub,
        &b_static,
        &a_eph_pub,
        &b_eph,
        &a_nonce,
        &b_nonce,
    );
    let key = pair_key(&shared, &a_nonce, &b_nonce, code);
    let expected_b = pair_auth(&key, &prefix, "server");
    if !ct_eq(&auth_b, &expected_b) {
        return Err("配对码不正确，或对方已取消配对".to_string());
    }
    let auth_a = pair_auth(&key, &prefix, "client");
    let confirm = format!(
        "{{\"t\":\"pair_confirm\",\"auth\":{}}}",
        json_escape(&hex_encode(&auth_a))
    );
    write_plain_msg(&mut stream, &confirm)?;
    let final_raw = read_plain_msg(&mut stream)?;
    let fin = parse_json(&final_raw).map_err(|e| format!("对方确认响应无法解析：{e}"))?;
    match fin.get("t").and_then(|v| v.as_str()).unwrap_or("") {
        "pair_ok" => {}
        "pair_err" => return Err(jstr(&fin, "error").to_string()),
        _ => return Err("配对确认失败".to_string()),
    }

    let final_port = if b_listen_port > 0 && b_listen_port <= 65535 {
        b_listen_port as u16
    } else {
        port
    };
    let device = TrustedDevice {
        device_id: b_id,
        name: b_name,
        fingerprint: fingerprint_of(&b_static),
        static_pub: b_static,
        ip: ip.to_string(),
        port: final_port,
        paired_at: now_secs(),
        online: true,
        last_seen: now_secs(),
    };
    let saved = ctx.trust.upsert(device)?;
    publish_peer_change(ctx, &saved);
    crate::app::log_line(&format!(
        "纯享版配对成功：{}（{}）地址 {}:{}",
        saved.name, saved.device_id, saved.ip, saved.port
    ));
    Ok(saved)
}

/* ============================== 会话握手：客户端 / 服务端 ============================== */

pub fn connect_session(
    identity: &super::identity::Identity,
    device_id: &str,
    listen_port: u16,
    peer: &TrustedDevice,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<SecureConn, String> {
    let addr = resolve_addr(&peer.ip, peer.port)?;
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("无法连接到 {}（{}:{}）：{e}", peer.name, peer.ip, peer.port))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));

    let eph = generate_ecc(EccAlg::EcdhP256)?;
    let eph_pub = export_ecc(&eph, false)?;
    let nonce = random_bytes(16)?;
    let sign_input = hello_signing_input("client", device_id, listen_port, &eph_pub, &nonce);
    let sig = identity.sign(&sign_input)?;
    let hello = format!(
        "{{\"t\":\"hello\",\"proto\":{PROTO},\"device_id\":{},\"name\":{},\"listen_port\":{},\"eph_pub\":{},\"nonce\":{},\"sig\":{}}}",
        json_escape(device_id),
        json_escape(""),
        listen_port,
        json_escape(&hex_encode(&eph_pub)),
        json_escape(&hex_encode(&nonce)),
        json_escape(&hex_encode(&sig)),
    );
    write_plain_msg(&mut stream, &hello)?;
    let resp_raw = read_plain_msg(&mut stream)?;
    let resp = parse_json(&resp_raw).map_err(|e| format!("对方握手响应无法解析：{e}"))?;
    match resp.get("t").and_then(|v| v.as_str()).unwrap_or("") {
        "hello" => {}
        "error" => return Err(jstr(&resp, "error").to_string()),
        _ => return Err("对方握手响应异常".to_string()),
    }
    let server_id = jstr(&resp, "device_id");
    if server_id != peer.device_id {
        return Err("对方设备身份不匹配（可能被冒充或设备已更换密钥）".to_string());
    }
    let server_port = resp.get("listen_port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let server_eph = hex_decode(jstr(&resp, "eph_pub")).map_err(|_| "对方临时公钥非法".to_string())?;
    let server_nonce = hex_decode(jstr(&resp, "nonce")).map_err(|_| "对方随机数非法".to_string())?;
    let server_sig = hex_decode(jstr(&resp, "sig")).map_err(|_| "对方签名非法".to_string())?;
    if server_eph.len() != 72 || server_nonce.len() != 16 || server_sig.len() != 64 {
        return Err("对方握手参数长度非法".to_string());
    }
    let server_input = hello_signing_input("server", server_id, server_port, &server_eph, &server_nonce);
    if !super::identity::Identity::verify(&peer.static_pub, &server_input, &server_sig) {
        return Err("对方身份签名验证失败（可信设备公钥不匹配）".to_string());
    }
    let shared = ecdh_shared(&eph, &server_eph)?;
    let transcript = session_transcript(device_id, server_id, &eph_pub, &server_eph, &nonce, &server_nonce);
    let keys = derive_session_keys(&shared, &transcript);
    let mut conn = SecureConn::new_client(stream, keys);
    conn.write_frame(TYPE_FINISHED, b"finished")?;
    let (ftype, payload) = conn.read_frame()?;
    if ftype != TYPE_FINISHED || payload != b"finished" {
        return Err("加密通道确认失败".to_string());
    }
    Ok(conn)
}

fn handle_client_hello(ctx: &Arc<ProContext>, mut stream: TcpStream, req: &JsonValue) -> Result<(), String> {
    let err = |stream: &mut TcpStream, msg: &str| {
        let _ = write_plain_msg(stream, &format!("{{\"t\":\"error\",\"error\":{}}}", json_escape(msg)));
    };
    let client_id = jstr(req, "device_id").to_string();
    let client_name = jstr(req, "name").to_string();
    let client_listen_port = req.get("listen_port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let client_eph = hex_decode(jstr(req, "eph_pub")).unwrap_or_default();
    let client_nonce = hex_decode(jstr(req, "nonce")).unwrap_or_default();
    let client_sig = hex_decode(jstr(req, "sig")).unwrap_or_default();
    let Some(trusted) = ctx.trust.get(&client_id) else {
        err(&mut stream, "untrusted device");
        return Ok(());
    };
    if client_eph.len() != 72 || client_nonce.len() != 16 || client_sig.len() != 64 {
        err(&mut stream, "bad handshake parameters");
        return Ok(());
    }
    let client_input = hello_signing_input("client", &client_id, client_listen_port, &client_eph, &client_nonce);
    if !super::identity::Identity::verify(&trusted.static_pub, &client_input, &client_sig) {
        err(&mut stream, "authentication failed");
        return Ok(());
    }

    let server_eph = generate_ecc(EccAlg::EcdhP256)?;
    let server_eph_pub = export_ecc(&server_eph, false)?;
    let server_nonce = random_bytes(16)?;
    let server_input = hello_signing_input(
        "server",
        &ctx.config.device_id,
        ctx.listen_port,
        &server_eph_pub,
        &server_nonce,
    );
    let server_sig = ctx.identity.sign(&server_input)?;
    let hello = format!(
        "{{\"t\":\"hello\",\"proto\":{PROTO},\"device_id\":{},\"name\":{},\"listen_port\":{},\"eph_pub\":{},\"nonce\":{},\"sig\":{}}}",
        json_escape(&ctx.config.device_id),
        json_escape(&ctx.live.device_name()),
        ctx.listen_port,
        json_escape(&hex_encode(&server_eph_pub)),
        json_escape(&hex_encode(&server_nonce)),
        json_escape(&hex_encode(&server_sig)),
    );
    write_plain_msg(&mut stream, &hello)?;

    let shared = ecdh_shared(&server_eph, &client_eph)?;
    let transcript = session_transcript(
        &client_id,
        &ctx.config.device_id,
        &client_eph,
        &server_eph_pub,
        &client_nonce,
        &server_nonce,
    );
    let keys = derive_session_keys(&shared, &transcript);
    let source_ip = stream
        .peer_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default();
    let mut conn = SecureConn::new_server(stream, keys);
    let (ftype, payload) = conn.read_frame()?;
    if ftype != TYPE_FINISHED || payload != b"finished" {
        return Err("client finished check failed".to_string());
    }
    conn.write_frame(TYPE_FINISHED, b"finished")?;
    conn.set_io_timeout(FILE_IO_TIMEOUT);

    // 已通过可信公钥验签：更新在线状态与最新地址
    if client_listen_port > 0 {
        ctx.trust.update_endpoint(&client_id, &source_ip, client_listen_port);
    }
    ctx.trust.update_name(&client_id, &client_name);
    if let Some(changed) = ctx.trust.set_online(&client_id, true) {
        publish_peer_change(ctx, &changed);
    } else if let Some(dev) = ctx.trust.get(&client_id) {
        let _ = dev;
    }

    // 每个连接处理一个请求（短连接 RPC，简单可靠、无长连接状态泄漏）
    let request_raw = match conn.read_json() {
        Ok(v) => v,
        Err(e) => return Err(e),
    };
    let request = match parse_json(&request_raw) {
        Ok(v) => v,
        Err(e) => {
            let reply = err_reply(&format!("invalid request json: {e}"));
            let _ = conn.write_json(&reply);
            return Ok(());
        }
    };
    let reply = handle_rpc(ctx, &mut conn, &client_id, &trusted.name, &request);
    conn.write_json(&reply)?;
    Ok(())
}

/* ============================== 服务端 RPC ============================== */

fn handle_rpc(
    ctx: &ProContext,
    conn: &mut SecureConn,
    peer_id: &str,
    peer_name_hint: &str,
    req: &JsonValue,
) -> String {
    let op = jstr(req, "op");
    match op {
        "ping" => ok_reply(&format!(
            "\"device_id\":{},\"device_name\":{},\"listen_port\":{}",
            json_escape(&ctx.config.device_id),
            json_escape(&ctx.live.device_name()),
            ctx.listen_port
        )),
        "message" => handle_rpc_message(ctx, peer_id, peer_name_hint, req),
        "recall" => {
            let id = jstr(req, "id");
            if id.is_empty() {
                return err_reply("id is required");
            }
            let deleted = ctx.storage.delete_message(id).is_some();
            if deleted {
                let payload = format!("{{\"id\":{}}}", json_escape(id));
                ctx.events.publish(SseEvent::new("message_deleted", &payload));
            }
            ok_reply(&format!("\"deleted\":{deleted}"))
        }
        "file" => handle_rpc_file(ctx, conn, peer_id, peer_name_hint, req),
        "bye" => {
            if let Some(changed) = ctx.trust.set_online(peer_id, false) {
                publish_peer_change(ctx, &changed);
            }
            ok_reply("")
        }
        other => err_reply(&format!("unknown op: {other}")),
    }
}

fn handle_rpc_message(ctx: &ProContext, peer_id: &str, peer_name_hint: &str, req: &JsonValue) -> String {
    let Some(msg_json) = req.get("message") else {
        return err_reply("message is required");
    };
    let content = msg_json
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if content.is_empty() {
        return err_reply("content is required");
    }
    if content.len() > ctx.config.max_clipboard_bytes {
        return err_reply("content exceeds max_clipboard_bytes");
    }
    let manual = req.get("manual").and_then(|v| v.as_bool()).unwrap_or(false);
    let kind = match msg_json.get("kind").and_then(|v| v.as_str()) {
        Some("clipboard") => "clipboard".to_string(),
        _ => "text".to_string(),
    };
    if kind == "clipboard" && !ctx.clipboard.is_enabled() && !manual {
        return ok_reply("\"ignored\":\"clipboard_disabled\"");
    }
    let id = {
        let raw = msg_json
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if raw.is_empty() {
            generate_id("msg")
        } else {
            raw.to_string()
        }
    };
    if ctx.storage.list_messages().iter().any(|m| m.id == id) {
        return ok_reply("\"deduped\":true");
    }
    let from_name = {
        let raw = msg_json
            .get("from_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if raw.is_empty() {
            peer_name_hint.to_string()
        } else {
            raw.to_string()
        }
    };
    let to_id = {
        let raw = msg_json
            .get("to_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if raw.is_empty() { "all".to_string() } else { raw.to_string() }
    };
    let computed_sha = sha256_hex(content.as_bytes());
    let sha256 = match msg_json.get("sha256").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => {
            if !crate::protocol::constant_time_eq(s.trim(), &computed_sha) {
                return err_reply("sha256 mismatch");
            }
            s.trim().to_string()
        }
        _ => computed_sha,
    };
    let ts = msg_json.get("ts").and_then(|v| v.as_u64()).unwrap_or_else(now_secs);
    let msg = TextMessage {
        id,
        from_id: peer_id.to_string(),
        from_name,
        to_id,
        content,
        kind: kind.clone(),
        sha256,
        ts,
    };
    ctx.storage.add_message(msg.clone());
    ctx.events.publish(SseEvent::new("message", msg.to_json()));
    if kind == "clipboard" {
        let _ = ctx.clipboard.apply_remote(&msg.content, &msg.sha256);
        ctx.events.publish(SseEvent::new("clipboard", msg.to_json()));
    }
    ok_reply("\"deduped\":false")
}

fn handle_rpc_file(
    ctx: &ProContext,
    conn: &mut SecureConn,
    peer_id: &str,
    peer_name_hint: &str,
    req: &JsonValue,
) -> String {
    let raw_name = jstr(req, "name");
    let name = if raw_name.is_empty() { "file.bin" } else { raw_name };
    let sha = jstr(req, "sha256");
    let Some(size) = req.get("size").and_then(|v| v.as_u64()) else {
        return err_reply("size is required");
    };
    if size > ctx.storage.max_file_bytes() {
        return err_reply("file exceeds max_file_bytes");
    }
    let from_name = {
        let raw = jstr(req, "from_name");
        if raw.is_empty() { peer_name_hint } else { raw }
    };
    let private_to = jstr(req, "private_to");
    let to_id = if private_to.is_empty() || private_to.eq_ignore_ascii_case("all") {
        ""
    } else {
        ctx.config.device_id.as_str()
    };
    let expected = if sha.is_empty() { None } else { Some(sha) };
    let transfer_id = ctx.transfers.begin(
        Direction::Receive,
        name,
        size,
        peer_id,
        from_name,
        "",
    );
    let (result, remaining) = {
        let mut reader = ProgressReader::new(
            FrameReader::new(conn, size),
            Some((Arc::clone(&ctx.transfers), transfer_id.clone())),
        );
        let res = ctx
            .storage
            .save_stream(name, size, &mut reader, peer_id, from_name, to_id, expected);
        (res, reader.into_inner().remaining)
    };
    match result {
        Ok(meta) => {
            if remaining != 0 {
                ctx.transfers.fail(&transfer_id, "file size mismatch");
                return err_reply("file size mismatch");
            }
            ctx.transfers.finish(&transfer_id, &meta.id);
            ctx.events
                .publish(SseEvent::new("file_ready", meta.to_json()));
            ok_reply(&format!("\"file\":{}", meta.to_json()))
        }
        Err(e) => {
            ctx.transfers.fail(&transfer_id, &e);
            err_reply(&e)
        }
    }
}

/* ============================== 接入监听循环 ============================== */

fn serve_connection(ctx: Arc<ProContext>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut stream = stream;
    let first = match read_plain_msg(&mut stream) {
        Ok(v) => v,
        Err(_) => return,
    };
    let json = match parse_json(&first) {
        Ok(v) => v,
        Err(_) => {
            let _ = write_plain_msg(&mut stream, "{\"t\":\"error\",\"error\":\"bad request\"}");
            return;
        }
    };
    let t = json.get("t").and_then(|v| v.as_str()).unwrap_or("");
    let result = match t {
        "pair_req" => handle_pair_request(&ctx, stream, &json),
        "hello" => handle_client_hello(&ctx, stream, &json),
        _ => {
            let _ = write_plain_msg(&mut stream, "{\"t\":\"error\",\"error\":\"unsupported\"}");
            Ok(())
        }
    };
    if let Err(e) = result {
        crate::app::log_line(&format!("纯享版入站连接处理失败：{e}"));
    }
}

/// 启动加密接入监听循环（仅接受纯享版桌面端加密协议；不响应任何 HTTP 请求）。
pub fn run_secure_listener(ctx: Arc<ProContext>, listener: std::net::TcpListener, shutdown: Arc<std::sync::atomic::AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    while !shutdown.load(std::sync::atomic::Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let _ = stream.set_nonblocking(false);
                let ctx_clone = Arc::clone(&ctx);
                let _ = thread::Builder::new()
                    .name("landrop-pro-in".to_string())
                    .spawn(move || serve_connection(ctx_clone, stream));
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

/* ============================== 客户端 RPC 封装 ============================== */

pub fn rpc_peer(
    ctx: &ProContext,
    peer_id: &str,
    request: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<JsonValue, String> {
    let peer = ctx
        .trust
        .get(peer_id)
        .ok_or_else(|| "该设备尚未配对".to_string())?;
    let mut conn = connect_session(
        &ctx.identity,
        &ctx.config.device_id,
        ctx.listen_port,
        &peer,
        connect_timeout,
        io_timeout,
    )?;
    conn.write_json(request)?;
    let reply = conn.read_json()?;
    let json = parse_json(&reply).map_err(|e| format!("对方响应格式错误：{e}"))?;
    if json.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let msg = json
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("对方处理失败");
        return Err(msg.to_string());
    }
    Ok(json)
}

pub fn ping_peer(ctx: &ProContext, peer: &TrustedDevice, timeout: Duration) -> bool {
    match rpc_peer(ctx, &peer.device_id, "{\"op\":\"ping\"}", timeout, timeout) {
        Ok(_) => true,
        Err(_) => false,
    }
}

/// 发送文件：先发 JSON 文件提议，再连续发送加密文件块，最后读取对方写入磁盘的结果。
pub fn send_file_to_peer(
    ctx: &ProContext,
    peer_id: &str,
    meta_name: &str,
    sha256: &str,
    size: u64,
    private_to: &str,
    path: &Path,
) -> Result<(), String> {
    let peer_name = ctx
        .trust
        .get(peer_id)
        .map(|p| p.name)
        .unwrap_or_default();
    let transfer_id = ctx
        .transfers
        .begin(Direction::Send, meta_name, size, peer_id, &peer_name, "");
    let result = send_file_to_peer_inner(
        ctx,
        peer_id,
        meta_name,
        sha256,
        size,
        private_to,
        path,
        &transfer_id,
    );
    match &result {
        Ok(()) => ctx.transfers.finish(&transfer_id, ""),
        Err(e) => ctx.transfers.fail(&transfer_id, e),
    }
    result
}

fn send_file_to_peer_inner(
    ctx: &ProContext,
    peer_id: &str,
    meta_name: &str,
    sha256: &str,
    size: u64,
    private_to: &str,
    path: &Path,
    transfer_id: &str,
) -> Result<(), String> {
    let peer = ctx
        .trust
        .get(peer_id)
        .ok_or_else(|| "该设备尚未配对".to_string())?;
    let mut conn = connect_session(
        &ctx.identity,
        &ctx.config.device_id,
        ctx.listen_port,
        &peer,
        RPC_CONNECT_TIMEOUT,
        FILE_IO_TIMEOUT,
    )?;
    let offer = format!(
        "{{\"op\":\"file\",\"name\":{},\"from_id\":{},\"from_name\":{},\"sha256\":{},\"size\":{},\"private_to\":{}}}",
        json_escape(meta_name),
        json_escape(&ctx.config.device_id),
        json_escape(&ctx.live.device_name()),
        json_escape(sha256),
        size,
        json_escape(private_to),
    );
    conn.write_json(&offer)?;
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("无法打开文件 {}：{e}", path.display()))?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut sent: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        conn.write_frame(TYPE_FILE_CHUNK, &buf[..n])?;
        sent = sent.saturating_add(n as u64);
        ctx.transfers.advance(transfer_id, sent);
    }
    if sent != size {
        return Err("文件大小在传输期间发生变化".to_string());
    }
    let reply = conn.read_json()?;
    let json = parse_json(&reply).map_err(|e| format!("对方响应格式错误：{e}"))?;
    if json.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        let msg = json
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("对方保存文件失败");
        return Err(msg.to_string());
    }
    Ok(())
}

/// 并行探测所有可信设备在线状态（每台一个线程，最多等待约 1.5 秒）。
pub fn probe_trusted_peers(ctx: &ProContext) -> Vec<(String, bool)> {
    let peers = ctx.trust.list_detailed();
    if peers.is_empty() {
        return Vec::new();
    }
    let timeout = Duration::from_millis(1200);
    let (tx, rx) = std::sync::mpsc::channel::<(String, bool)>();
    std::thread::scope(|scope| {
        for dev in &peers {
            let tx = tx.clone();
            let ctx_ref = ctx;
            scope.spawn(move || {
                let alive = ping_peer(ctx_ref, dev, timeout);
                let _ = tx.send((dev.device_id.clone(), alive));
            });
        }
        drop(tx);
        let deadline = Instant::now() + Duration::from_millis(1800);
        let mut results = Vec::new();
        for _ in 0..peers.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(left) {
                Ok(item) => results.push(item),
                Err(_) => break,
            }
        }
        results
    })
}

/// 退出前并行通知在线可信设备「本机离线」。
pub fn notify_trusted_offline(ctx: &ProContext) -> usize {
    let peers: Vec<TrustedDevice> = ctx
        .trust
        .list_detailed()
        .into_iter()
        .filter(|p| p.online)
        .collect();
    if peers.is_empty() {
        return 0;
    }
    let timeout = Duration::from_millis(900);
    let (tx, rx) = std::sync::mpsc::channel::<bool>();
    std::thread::scope(|scope| {
        for dev in &peers {
            let tx = tx.clone();
            let ctx_ref = ctx;
            scope.spawn(move || {
                let ok = rpc_peer(ctx_ref, &dev.device_id, "{\"op\":\"bye\"}", timeout, timeout).is_ok();
                let _ = tx.send(ok);
            });
        }
        drop(tx);
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut notified = 0usize;
        for _ in 0..peers.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if let Ok(true) = rx.recv_timeout(left) {
                notified += 1;
            }
        }
        notified
    })
}
