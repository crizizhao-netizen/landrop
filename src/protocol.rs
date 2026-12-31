//! 公共协议、数据结构、零依赖 JSON 编解码与 SHA-256 工具。
//! 所有模块共同依赖本文件定义的契约类型，禁止随意破坏公共字段与签名。

use std::collections::BTreeMap;
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub const PROTO_VERSION: &str = "landrop/1";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 获取当前 Unix 秒时间戳
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 获取当前 Unix 毫秒时间戳
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 探测本机局域网 IPv4 地址（默认出口网卡优先），用于打印访问地址。
///
/// 纯 std 实现：借助 UDP `connect` 让内核选出默认路由对应的本地地址（不会真正发包），
/// 失败时回退到按主机名解析。仅返回非回环、非未指定地址。
pub fn local_ipv4_addrs() -> Vec<String> {
    use std::net::{IpAddr, ToSocketAddrs, UdpSocket};

    let mut out: Vec<String> = Vec::new();
    for target in ["10.255.255.255:1", "192.168.1.1:1", "8.8.8.8:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    if let IpAddr::V4(v4) = local.ip() {
                        if !v4.is_loopback() && !v4.is_unspecified() {
                            let s = v4.to_string();
                            if !out.contains(&s) {
                                out.push(s);
                            }
                        }
                    }
                }
            }
        }
        if !out.is_empty() {
            break;
        }
    }

    if out.is_empty() {
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_default();
        if !host.is_empty() {
            if let Ok(addrs) = format!("{host}:0").to_socket_addrs() {
                for addr in addrs {
                    if let IpAddr::V4(v4) = addr.ip() {
                        if !v4.is_loopback() && !v4.is_unspecified() {
                            let s = v4.to_string();
                            if !out.contains(&s) {
                                out.push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// 生成伪随机 ID（无需外部依赖，组合时间、进程号与地址熵）
pub fn generate_id(prefix: &str) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let s1 = RandomState::new();
    let mut h1 = s1.build_hasher();
    h1.write_u64(now_millis());
    h1.write_u32(std::process::id());
    let a = h1.finish();

    let s2 = RandomState::new();
    let mut h2 = s2.build_hasher();
    h2.write_u64(a ^ 0x9e37_79b9_7f4a_7c15);
    h2.write_u64(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as u64,
    );
    let b = h2.finish();

    if prefix.is_empty() {
        format!("{a:016x}-{b:016x}")
    } else {
        format!("{prefix}_{a:012x}{b:08x}")
    }
}

/// 生成 6 位数字配对 PIN
pub fn generate_pin() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut h = RandomState::new().build_hasher();
    h.write_u64(now_millis());
    h.write_u32(std::process::id());
    let val = h.finish() % 1_000_000;
    format!("{val:06}")
}

/// 常量时间字节比较（用于 Token / PIN 校验）
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 纯 Rust SHA-256（FIPS 180-4），零外部依赖
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    data: [u8; 64],
    data_len: usize,
    bit_len: u64,
}

impl Sha256 {
    const H: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: Self::H,
            data: [0u8; 64],
            data_len: 0,
            bit_len: 0,
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.data[self.data_len] = b;
            self.data_len += 1;
            if self.data_len == 64 {
                let block = self.data;
                self.transform(&block);
                self.bit_len = self.bit_len.wrapping_add(512);
                self.data_len = 0;
            }
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let mut i = self.data_len;
        self.data[i] = 0x80;
        i += 1;
        if i > 56 {
            while i < 64 {
                self.data[i] = 0;
                i += 1;
            }
            let block = self.data;
            self.transform(&block);
            i = 0;
        }
        while i < 56 {
            self.data[i] = 0;
            i += 1;
        }
        self.bit_len = self.bit_len.wrapping_add((self.data_len as u64) * 8);
        let len_bytes = self.bit_len.to_be_bytes();
        self.data[56..64].copy_from_slice(&len_bytes);
        let block = self.data;
        self.transform(&block);

        let mut out = [0u8; 32];
        for (idx, word) in self.state.iter().enumerate() {
            out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    }

    fn transform(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize_hex()
}

/// JSON 字符串转义（包含双引号）
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 轻量零依赖 JSON 值与解析器
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Number(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn as_u16(&self) -> Option<u16> {
        self.as_u64().and_then(|v| u16::try_from(v).ok())
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            JsonValue::Object(m) => Some(m),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().and_then(|m| m.get(key))
    }

    pub fn to_json_string(&self) -> String {
        match self {
            JsonValue::Null => "null".to_string(),
            JsonValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            JsonValue::Number(n) => {
                if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
                    format!("{:.0}", n)
                } else {
                    format!("{n}")
                }
            }
            JsonValue::Str(s) => json_escape(s),
            JsonValue::Array(items) => {
                let parts: Vec<String> = items.iter().map(|v| v.to_json_string()).collect();
                format!("[{}]", parts.join(","))
            }
            JsonValue::Object(map) => {
                let parts: Vec<String> = map
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_escape(k), v.to_json_string()))
                    .collect();
                format!("{{{}}}", parts.join(","))
            }
        }
    }
}

impl fmt::Display for JsonValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_json_string())
    }
}

pub fn parse_json(input: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    parser.skip_ws();
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(format!("trailing characters at byte {}", parser.pos));
    }
    Ok(val)
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > 64 {
            return Err("json nesting too deep".to_string());
        }
        self.skip_ws();
        match self.peek().ok_or_else(|| "unexpected EOF".to_string())? {
            b'"' => self.parse_string().map(JsonValue::Str),
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b't' => self.expect_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.expect_literal(b"false", JsonValue::Bool(false)),
            b'n' => self.expect_literal(b"null", JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            c => Err(format!("unexpected char '{}' at {}", c as char, self.pos)),
        }
    }

    fn expect_literal(&mut self, lit: &[u8], val: JsonValue) -> Result<JsonValue, String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(val)
        } else {
            Err(format!("invalid literal at byte {}", self.pos))
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected '\"'".to_string());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or_else(|| "unterminated escape".to_string())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // UTF-16 surrogate pair
                                if self.bytes[self.pos..].starts_with(b"\\u") {
                                    self.pos += 2;
                                    let low = self.parse_hex4()?;
                                    if (0xDC00..=0xDFFF).contains(&low) {
                                        let combined = 0x10000
                                            + (((code as u32 - 0xD800) << 10)
                                                | (low as u32 - 0xDC00));
                                        if let Some(ch) = char::from_u32(combined) {
                                            out.push(ch);
                                            continue;
                                        }
                                    }
                                }
                                return Err("invalid utf-16 surrogate".to_string());
                            }
                            let ch = char::from_u32(code as u32)
                                .ok_or_else(|| "invalid unicode scalar".to_string())?;
                            out.push(ch);
                        }
                        other => return Err(format!("invalid escape \\{}", other as char)),
                    }
                }
                _ => {
                    let start = self.pos - 1;
                    // Handle multi-byte UTF-8 sequence
                    let width = if b < 0x80 {
                        1
                    } else if b & 0xE0 == 0xC0 {
                        2
                    } else if b & 0xF0 == 0xE0 {
                        3
                    } else if b & 0xF8 == 0xF0 {
                        4
                    } else {
                        return Err("invalid utf-8 byte".to_string());
                    };
                    let end = start + width;
                    if end > self.bytes.len() {
                        return Err("truncated utf-8 sequence".to_string());
                    }
                    let s = std::str::from_utf8(&self.bytes[start..end])
                        .map_err(|_| "invalid utf-8".to_string())?;
                    out.push_str(s);
                    self.pos = end;
                }
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\u escape".to_string());
        }
        let slice = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid hex escape".to_string())?;
        self.pos += 4;
        u16::from_str_radix(slice, 16).map_err(|_| "invalid hex escape".to_string())
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid number".to_string())?;
        let n = s
            .parse::<f64>()
            .map_err(|_| format!("invalid number '{s}'"))?;
        Ok(JsonValue::Number(n))
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    continue;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => return Err("expected ',' or ']'".to_string()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'".to_string());
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                    continue;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => return Err("expected ',' or '}'".to_string()),
            }
        }
    }
}

/// UDP 自动发现广播报文
#[derive(Debug, Clone)]
pub struct DiscoveryBeacon {
    pub proto: String,
    pub device_id: String,
    pub name: String,
    pub http_port: u16,
    pub room_code: String,
    pub version: String,
    pub ts: u64,
}

impl DiscoveryBeacon {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"proto\":{},\"device_id\":{},\"name\":{},\"http_port\":{},\"room_code\":{},\"version\":{},\"ts\":{}}}",
            json_escape(&self.proto),
            json_escape(&self.device_id),
            json_escape(&self.name),
            self.http_port,
            json_escape(&self.room_code),
            json_escape(&self.version),
            self.ts
        )
    }

    pub fn from_json(raw: &str) -> Result<Self, String> {
        let v = parse_json(raw)?;
        let proto = v
            .get("proto")
            .and_then(|x| x.as_str())
            .ok_or("missing proto")?
            .to_string();
        if proto != PROTO_VERSION {
            return Err("unsupported protocol version".to_string());
        }
        Ok(Self {
            proto,
            device_id: v
                .get("device_id")
                .and_then(|x| x.as_str())
                .ok_or("missing device_id")?
                .to_string(),
            name: v
                .get("name")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown")
                .to_string(),
            http_port: v
                .get("http_port")
                .and_then(|x| x.as_u16())
                .ok_or("missing http_port")?,
            room_code: v
                .get("room_code")
                .and_then(|x| x.as_str())
                .unwrap_or("default")
                .to_string(),
            version: v
                .get("version")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            ts: v.get("ts").and_then(|x| x.as_u64()).unwrap_or_else(now_secs),
        })
    }
}

/// 局域网在线节点信息
#[derive(Debug, Clone)]
pub struct PeerInfo {
    pub device_id: String,
    pub name: String,
    pub ip: String,
    pub http_port: u16,
    pub room_code: String,
    pub version: String,
    pub last_seen: u64,
    pub online: bool,
    pub manual: bool,
}

impl PeerInfo {
    pub fn endpoint(&self) -> String {
        format!("{}:{}", self.ip, self.http_port)
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"device_id\":{},\"name\":{},\"ip\":{},\"http_port\":{},\"room_code\":{},\"version\":{},\"last_seen\":{},\"online\":{},\"manual\":{}}}",
            json_escape(&self.device_id),
            json_escape(&self.name),
            json_escape(&self.ip),
            self.http_port,
            json_escape(&self.room_code),
            json_escape(&self.version),
            self.last_seen,
            self.online,
            self.manual
        )
    }
}

/// 文字消息 / 剪贴板记录
#[derive(Debug, Clone)]
pub struct TextMessage {
    pub id: String,
    pub from_id: String,
    pub from_name: String,
    pub to_id: String, // "all" 表示广播
    pub content: String,
    pub kind: String, // "text" | "clipboard"
    pub sha256: String,
    pub ts: u64,
}

impl TextMessage {
    pub fn to_json(&self) -> String {
        format!(
            "{{\"id\":{},\"from_id\":{},\"from_name\":{},\"to_id\":{},\"content\":{},\"kind\":{},\"sha256\":{},\"ts\":{}}}",
            json_escape(&self.id),
            json_escape(&self.from_id),
            json_escape(&self.from_name),
            json_escape(&self.to_id),
            json_escape(&self.content),
            json_escape(&self.kind),
            json_escape(&self.sha256),
            self.ts
        )
    }
}

/// 文件元数据记录
#[derive(Debug, Clone)]
pub struct FileMeta {
    pub id: String,
    pub name: String,
    pub saved_name: String,
    pub size: u64,
    pub sha256: String,
    pub mime: String,
    pub from_id: String,
    pub from_name: String,
    pub ts: u64,
    pub direction: String, // "incoming" | "local"
    /// 定向私聊接收方的 device_id；空字符串（或 "all"）表示群聊广播文件。
    ///
    /// - 发送端记录：目标对端的 `device_id`；
    /// - 接收端记录：经 `X-Private-To` 头传入的目标，即本机 `device_id`；
    /// - 群聊广播：空字符串。
    pub to_id: String,
}

impl FileMeta {
    /// 是否为定向私聊文件（不进入群聊记录）。
    pub fn is_private(&self) -> bool {
        let t = self.to_id.trim();
        !t.is_empty() && t != "all"
    }

    pub fn to_json(&self) -> String {
        format!(
            "{{\"id\":{},\"name\":{},\"saved_name\":{},\"size\":{},\"sha256\":{},\"mime\":{},\"from_id\":{},\"from_name\":{},\"ts\":{},\"direction\":{},\"to_id\":{}}}",
            json_escape(&self.id),
            json_escape(&self.name),
            json_escape(&self.saved_name),
            self.size,
            json_escape(&self.sha256),
            json_escape(&self.mime),
            json_escape(&self.from_id),
            json_escape(&self.from_name),
            self.ts,
            json_escape(&self.direction),
            json_escape(&self.to_id)
        )
    }
}

/// SSE 推送事件
#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

impl SseEvent {
    pub fn new(event: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            event: event.into(),
            data: data.into(),
        }
    }

    pub fn format_sse(&self) -> String {
        let mut out = String::new();
        out.push_str("event: ");
        out.push_str(&self.event);
        out.push('\n');
        for line in self.data.lines() {
            out.push_str("data: ");
            out.push_str(line);
            out.push('\n');
        }
        if self.data.is_empty() {
            out.push_str("data: \n");
        }
        out.push('\n');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn json_roundtrip_utf8_and_escapes() {
        let input = r#"{"msg":"你好\n\"LanDrop\"","port":18080,"ok":true,"arr":[1,2,3]}"#;
        let v = parse_json(input).unwrap();
        assert_eq!(v.get("msg").unwrap().as_str().unwrap(), "你好\n\"LanDrop\"");
        assert_eq!(v.get("port").unwrap().as_u16().unwrap(), 18080);
        assert_eq!(v.get("ok").unwrap().as_bool().unwrap(), true);
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq("123456", "123456"));
        assert!(!constant_time_eq("123456", "123457"));
        assert!(!constant_time_eq("123", "1234"));
    }

    #[test]
    fn discovery_beacon_roundtrip() {
        let b = DiscoveryBeacon {
            proto: PROTO_VERSION.to_string(),
            device_id: "dev_1".to_string(),
            name: "PC-A".to_string(),
            http_port: 18080,
            room_code: "default".to_string(),
            version: APP_VERSION.to_string(),
            ts: 12345,
        };
        let raw = b.to_json();
        let parsed = DiscoveryBeacon::from_json(&raw).unwrap();
        assert_eq!(parsed.device_id, "dev_1");
        assert_eq!(parsed.http_port, 18080);
    }
}
