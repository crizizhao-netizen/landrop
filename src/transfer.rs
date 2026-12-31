//! 纯 std TCP/HTTP 1.1 客户端：向局域网对端节点推送消息、剪贴板、文件流与健康探测。

use crate::protocol::{generate_id, json_escape, now_secs, parse_json, PeerInfo, TextMessage};
use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const FILE_IO_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_BUF_SIZE: usize = 64 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// RFC 3986 Percent-Encoding（用于 HTTP Header 中传递中文文件名或名称）。
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// 向对端 `POST /api/messages/ingest` 推送文本或剪贴板消息。
///
/// `sender_port` 为本机 HTTP 端口，随消息告诉对端：对端会自动把发送方登记为会话，
/// 避免「手动添加单向连接后，对方收到消息却因为不认识发送方而不显示」。
pub fn push_message_to_peer(
    peer: &PeerInfo,
    msg: &TextMessage,
    token: Option<&str>,
    sender_port: u16,
) -> Result<(), String> {
    push_message_with_options(peer, msg, token, sender_port, false)
}

fn push_message_with_options(
    peer: &PeerInfo,
    msg: &TextMessage,
    token: Option<&str>,
    sender_port: u16,
    manual_clipboard: bool,
) -> Result<(), String> {
    let raw = msg.to_json();
    let body = if sender_port > 0 {
        let trimmed = raw.trim_end();
        match trimmed.strip_suffix('}') {
            Some(head) => format!("{head},\"sender_port\":{sender_port}}}"),
            None => raw,
        }
    } else {
        raw
    };
    let mut stream = connect_with_timeout(&peer.ip, peer.http_port, IO_TIMEOUT)?;

    let mut req = format!(
        "POST /api/messages/ingest HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        peer.endpoint(),
        body.len()
    );
    if manual_clipboard {
        // 手动点击「推送」：即使对方关闭了自动剪贴板同步，也作为普通消息接收并展示
        req.push_str("X-LanDrop-Clipboard-Manual: 1\r\n");
    }
    if let Some(tok) = token {
        if !tok.is_empty() {
            req.push_str(&format!("X-LanDrop-Token: {tok}\r\n"));
        }
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.write_all(body.as_bytes()))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("failed to send message to {}: {e}", peer.endpoint()))?;

    let (status, resp_body) = read_http_response(&mut stream)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&resp_body);
        Err(format!("peer {} returned HTTP {status}: {text}", peer.endpoint()))
    }
}

/// 向对端推送剪贴板内容（复用 `push_message_to_peer`，`kind = "clipboard"`）。
/// `manual = true` 表示用户在本机手动点击「推送」；`false` 表示自动同步。
pub fn push_clipboard_to_peer(
    peer: &PeerInfo,
    content: &str,
    from_id: &str,
    from_name: &str,
    sha256: &str,
    token: Option<&str>,
    sender_port: u16,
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
    push_message_with_options(peer, &msg, token, sender_port, manual)
}

/// 通知对端删除（撤回）指定消息：`POST /api/messages/delete`。
/// 用于「我发出的消息」被撤回时，把对方的本地记录一并移除。
pub fn push_message_delete(
    peer: &PeerInfo,
    msg_id: &str,
    token: Option<&str>,
) -> Result<(), String> {
    let body = format!("{{\"id\":{}}}", json_escape(msg_id));
    let mut stream = connect_with_timeout(&peer.ip, peer.http_port, IO_TIMEOUT)?;
    let mut req = format!(
        "POST /api/messages/delete HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        peer.endpoint(),
        body.len()
    );
    if let Some(tok) = token {
        if !tok.is_empty() {
            req.push_str(&format!("X-LanDrop-Token: {tok}\r\n"));
        }
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.write_all(body.as_bytes()))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("failed to send message delete to {}: {e}", peer.endpoint()))?;

    let (status, resp_body) = read_http_response(&mut stream)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&resp_body);
        Err(format!(
            "peer {} returned HTTP {status}: {text}",
            peer.endpoint()
        ))
    }
}

/// 以 64 KB 分块流式上传文件到对端 `POST /api/files/upload`，返回响应体文本。
pub fn push_file_to_peer(
    peer: &PeerInfo,
    file_path: &Path,
    display_name: &str,
    from_id: &str,
    from_name: &str,
    sha256: &str,
    token: Option<&str>,
    private_to: Option<&str>,
    sender_port: u16,
) -> Result<String, String> {
    push_file_to_peer_with_progress(
        peer,
        file_path,
        display_name,
        from_id,
        from_name,
        sha256,
        token,
        private_to,
        sender_port,
        |_| {},
    )
}

/// 同 [`push_file_to_peer`]，但每写入一块数据后回调已发送字节数（用于界面显示传送中 / 速度 / 大小）。
pub fn push_file_to_peer_with_progress<F: FnMut(u64)>(
    peer: &PeerInfo,
    file_path: &Path,
    display_name: &str,
    from_id: &str,
    from_name: &str,
    sha256: &str,
    token: Option<&str>,
    private_to: Option<&str>,
    sender_port: u16,
    mut on_progress: F,
) -> Result<String, String> {
    let mut file = File::open(file_path)
        .map_err(|e| format!("failed to open file {}: {e}", file_path.display()))?;
    let file_size = file
        .metadata()
        .map_err(|e| format!("failed to stat file {}: {e}", file_path.display()))?
        .len();

    let mut stream = connect_with_timeout(&peer.ip, peer.http_port, FILE_IO_TIMEOUT)?;

    let mut req = format!(
        "POST /api/files/upload HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {file_size}\r\n\
         X-Filename: {}\r\n\
         X-From-Id: {}\r\n\
         X-From-Name: {}\r\n\
         X-Sha256: {sha256}\r\n\
         X-LanDrop-Sender-Port: {sender_port}\r\n\
         X-LanDrop-Relay: 1\r\n\
         Connection: close\r\n",
        peer.endpoint(),
        percent_encode(display_name),
        percent_encode(from_id),
        percent_encode(from_name),
    );
    // 定向私聊标记：接收端据此把文件归入对应私聊而不是群聊记录
    if let Some(to) = private_to {
        let to = to.trim();
        if !to.is_empty() && !to.eq_ignore_ascii_case("all") {
            req.push_str(&format!("X-Private-To: {}\r\n", percent_encode(to)));
        }
    }
    if let Some(tok) = token {
        if !tok.is_empty() {
            req.push_str(&format!("X-LanDrop-Token: {tok}\r\n"));
        }
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("failed to send upload headers to {}: {e}", peer.endpoint()))?;

    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    let mut sent: u64 = 0;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to read file {}: {e}", file_path.display()))?;
        if n == 0 {
            break;
        }
        stream
            .write_all(&buf[..n])
            .map_err(|e| format!("failed to stream file to {}: {e}", peer.endpoint()))?;
        sent = sent.saturating_add(n as u64);
        on_progress(sent);
    }
    stream
        .flush()
        .map_err(|e| format!("failed to flush upload stream to {}: {e}", peer.endpoint()))?;

    let (status, resp_body) = read_http_response(&mut stream)?;
    let text = String::from_utf8_lossy(&resp_body).into_owned();
    if (200..300).contains(&status) {
        Ok(text)
    } else {
        Err(format!("peer {} upload failed HTTP {status}: {text}", peer.endpoint()))
    }
}

/// 轻量存活探测：以很短超时请求 `GET /api/health`，用于周期刷新节点在线/离线状态。
/// 与 [`probe_peer_health`] 不同，这里不解析完整信息，也不会等待 30 秒，避免拖慢状态刷新。
pub fn probe_peer_alive(ip: &str, port: u16) -> bool {
    let trimmed = ip.trim();
    let addr = if let Ok(parsed) = trimmed.parse::<IpAddr>() {
        SocketAddr::new(parsed, port)
    } else {
        match (trimmed, port).to_socket_addrs() {
            Ok(mut it) => match it.next() {
                Some(a) => a,
                None => return false,
            },
            Err(_) => return false,
        }
    };
    let timeout = Duration::from_millis(1200);
    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);
    let req = format!(
        "GET /api/health HTTP/1.0\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut buf = [0u8; 1024];
    let mut total = 0usize;
    loop {
        match stream.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                if total == buf.len() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf[..total]);
    text.contains("\"ok\":true") && text.contains("\"proto\":\"landrop/")
}

/// 退出前通知对端本机即将离线：`POST /api/peers/bye`。
/// 使用较短超时（连接/读写各约 1.2 秒），避免对方已关机时拖慢本机退出。
pub fn notify_peer_offline(
    peer: &PeerInfo,
    device_id: &str,
    token: Option<&str>,
) -> Result<(), String> {
    let addr = match format!("{}:{}", peer.ip.trim(), peer.http_port).parse::<SocketAddr>() {
        Ok(a) => a,
        Err(e) => return Err(format!("invalid peer address: {e}")),
    };
    let timeout = Duration::from_millis(1200);
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(|e| format!("connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_nodelay(true);
    let body = format!("{{\"device_id\":{}}}", json_escape(device_id));
    let mut req = format!(
        "POST /api/peers/bye HTTP/1.1\r\n\
         Host: {}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        peer.endpoint(),
        body.len()
    );
    if let Some(tok) = token {
        if !tok.is_empty() {
            req.push_str(&format!("X-LanDrop-Token: {tok}\r\n"));
        }
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.write_all(body.as_bytes()))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("failed to send bye to {}: {e}", peer.endpoint()))?;
    let (status, resp_body) = read_http_response(&mut stream)?;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        let text = String::from_utf8_lossy(&resp_body);
        Err(format!(
            "peer {} bye HTTP {status}: {text}",
            peer.endpoint()
        ))
    }
}

/// 探测对端 `GET /api/health` 并解析为 `PeerInfo`。
pub fn probe_peer_health(ip: &str, port: u16) -> Result<PeerInfo, String> {
    let mut stream = connect_with_timeout(ip, port, IO_TIMEOUT)?;
    let host = format!("{ip}:{port}");
    let req = format!(
        "GET /api/health HTTP/1.1\r\n\
         Host: {host}\r\n\
         Connection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|e| format!("failed to probe {host}: {e}"))?;

    let (status, body) = read_http_response(&mut stream)?;
    if !(200..300).contains(&status) {
        let text = String::from_utf8_lossy(&body);
        return Err(format!("health probe {host} returned HTTP {status}: {text}"));
    }
    let body_str = std::str::from_utf8(&body)
        .map_err(|_| format!("invalid utf-8 in health response from {host}"))?;
    let json = parse_json(body_str)
        .map_err(|e| format!("invalid json in health response from {host}: {e}"))?;

    let device_id = json
        .get("device_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing device_id in health response from {host}"))?
        .to_string();
    // 兼容 `name`（历史/第三方实现）与 `/api/health` 实际字段 `device_name`
    let name = json
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            json.get("device_name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("unknown")
        .to_string();
    let room_code = json
        .get("room_code")
        .and_then(|v| v.as_str())
        .unwrap_or("default")
        .to_string();
    let version = json
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    Ok(PeerInfo {
        device_id,
        name,
        ip: ip.trim().to_string(),
        http_port: port,
        room_code,
        version,
        last_seen: now_secs(),
        online: true,
        manual: true,
    })
}

fn connect_with_timeout(ip: &str, port: u16, io_timeout: Duration) -> Result<TcpStream, String> {
    let trimmed = ip.trim();
    let addr = if let Ok(parsed) = trimmed.parse::<IpAddr>() {
        SocketAddr::new(parsed, port)
    } else {
        (trimmed, port)
            .to_socket_addrs()
            .map_err(|e| format!("failed to resolve {trimmed}:{port}: {e}"))?
            .next()
            .ok_or_else(|| format!("no address resolved for {trimmed}:{port}"))?
    };

    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("failed to connect to {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(io_timeout))
        .map_err(|e| format!("failed to set read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(io_timeout))
        .map_err(|e| format!("failed to set write timeout: {e}"))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

fn read_http_response(stream: &mut TcpStream) -> Result<(u16, Vec<u8>), String> {
    let mut raw = Vec::with_capacity(1024);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HEADER_BYTES {
            return Err("HTTP response headers too large".to_string());
        }
        let n = stream
            .read(&mut tmp)
            .map_err(|e| format!("failed reading HTTP response: {e}"))?;
        if n == 0 {
            return Err("unexpected EOF while reading HTTP response headers".to_string());
        }
        raw.extend_from_slice(&tmp[..n]);
    };

    let header_bytes = &raw[..header_end];
    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|_| "invalid utf-8 in HTTP response headers".to_string())?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "missing HTTP status line".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid HTTP status line: {status_line}"))?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().ok();
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let mut body = raw[header_end + 4..].to_vec();
    if let Some(expected) = content_length {
        while body.len() < expected {
            let n = stream
                .read(&mut tmp)
                .map_err(|e| format!("failed reading HTTP body: {e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        }
        body.truncate(expected);
    } else if is_chunked {
        stream
            .read_to_end(&mut body)
            .map_err(|e| format!("failed reading chunked HTTP body: {e}"))?;
        body = decode_chunked(&body)?;
    } else {
        stream
            .read_to_end(&mut body)
            .map_err(|e| format!("failed reading HTTP body: {e}"))?;
    }

    Ok((status, body))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn decode_chunked(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let rel = data[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked encoding".to_string())?;
        let size_line = std::str::from_utf8(&data[pos..pos + rel])
            .map_err(|_| "invalid chunk size line".to_string())?;
        let size_str = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(size_str, 16)
            .map_err(|_| format!("invalid chunk size: {size_str}"))?;
        pos += rel + 2;
        if chunk_size == 0 {
            break;
        }
        if pos + chunk_size > data.len() {
            return Err("truncated chunked body".to_string());
        }
        out.extend_from_slice(&data[pos..pos + chunk_size]);
        pos += chunk_size;
        if data[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    fn test_peer(port: u16) -> PeerInfo {
        PeerInfo {
            device_id: "node_target".to_string(),
            name: "Target-PC".to_string(),
            ip: "127.0.0.1".to_string(),
            http_port: port,
            room_code: "default".to_string(),
            version: "0.1.0".to_string(),
            last_seen: now_secs(),
            online: true,
            manual: true,
        }
    }

    #[test]
    fn percent_encode_handles_ascii_and_utf8() {
        assert_eq!(percent_encode("report-2026_v1.pdf"), "report-2026_v1.pdf");
        assert_eq!(percent_encode("my file.txt"), "my%20file.txt");
        assert_eq!(percent_encode("测试.txt"), "%E6%B5%8B%E8%AF%95.txt");
        assert_eq!(percent_encode("a+b/c?d"), "a%2Bb%2Fc%3Fd");
    }

    #[test]
    fn loopback_push_message_and_clipboard() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = thread::spawn(move || {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    if let Some(pos) = find_header_end(&buf) {
                        break pos;
                    }
                    let n = sock.read(&mut tmp).unwrap();
                    assert!(n > 0);
                    buf.extend_from_slice(&tmp[..n]);
                };
                let headers = String::from_utf8_lossy(&buf[..header_end]);
                let content_len = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + 4 + content_len {
                    let n = sock.read(&mut tmp).unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req = String::from_utf8_lossy(&buf).into_owned();
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
                sock.write_all(resp.as_bytes()).unwrap();
                captured.push(req);
            }
            captured
        });

        let peer = test_peer(port);
        let msg = TextMessage {
            id: "msg_1".to_string(),
            from_id: "node_a".to_string(),
            from_name: "Alice".to_string(),
            to_id: "node_target".to_string(),
            content: "hello 你好".to_string(),
            kind: "text".to_string(),
            sha256: "abc123".to_string(),
            ts: 1700000000,
        };
        push_message_to_peer(&peer, &msg, Some("secret-tok"), 18080).unwrap();
        push_clipboard_to_peer(&peer, "clip body", "node_a", "Alice", "def456", None, 18080, true)
            .unwrap();

        let reqs = handle.join().unwrap();
        assert!(reqs[0].starts_with("POST /api/messages/ingest HTTP/1.1\r\n"));
        assert!(reqs[0].contains("X-LanDrop-Token: secret-tok\r\n"));
        assert!(reqs[0].contains("\"content\":\"hello 你好\""));
        assert!(reqs[0].contains("\"sender_port\":18080"));
        assert!(!reqs[0].contains("X-LanDrop-Clipboard-Manual"));
        assert!(reqs[1].contains("\"kind\":\"clipboard\""));
        assert!(reqs[1].contains("\"content\":\"clip body\""));
        assert!(reqs[1].contains("X-LanDrop-Clipboard-Manual: 1\r\n"));
    }

    #[test]
    fn loopback_push_file_streams_chunks_and_encodes_filename() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let payload: Vec<u8> = (0..(70 * 1024)).map(|i| (i % 251) as u8).collect();
        let temp_path = std::env::temp_dir().join(format!("landrop_tx_test_{}.bin", std::process::id()));
        std::fs::write(&temp_path, &payload).unwrap();

        let expected_len = payload.len();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            let header_end = loop {
                if let Some(pos) = find_header_end(&buf) {
                    break pos;
                }
                let n = sock.read(&mut tmp).unwrap();
                assert!(n > 0);
                buf.extend_from_slice(&tmp[..n]);
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let mut body = buf[header_end + 4..].to_vec();
            while body.len() < expected_len {
                let n = sock.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&tmp[..n]);
            }
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\n{\"saved\":\"ok.1\"}";
            sock.write_all(resp.as_bytes()).unwrap();
            (headers, body)
        });

        let peer = test_peer(port);
        let resp = push_file_to_peer(
            &peer,
            &temp_path,
            "测试 文件.bin",
            "node_a",
            "Alice 电脑",
            "sha256deadbeef",
            Some("tok-99"),
            Some("node_peer_1"),
            18080,
        )
        .unwrap();
        let _ = std::fs::remove_file(&temp_path);

        let (headers, body) = handle.join().unwrap();
        assert_eq!(resp, "{\"saved\":\"ok.1\"}");
        assert!(headers.starts_with("POST /api/files/upload HTTP/1.1\r\n"));
        assert!(headers.contains(&format!("Content-Length: {expected_len}\r\n")));
        assert!(headers.contains("X-Filename: %E6%B5%8B%E8%AF%95%20%E6%96%87%E4%BB%B6.bin\r\n"));
        assert!(headers.contains("X-From-Id: node_a\r\n"));
        assert!(headers.contains("X-From-Name: Alice%20%E7%94%B5%E8%84%91\r\n"));
        assert!(headers.contains("X-Sha256: sha256deadbeef\r\n"));
        assert!(headers.contains("X-LanDrop-Sender-Port: 18080\r\n"));
        assert!(headers.contains("X-LanDrop-Relay: 1\r\n"));
        assert!(headers.contains("X-Private-To: node_peer_1\r\n"));
        // 令牌行位于最后一个头部字段，其后的 CRLF 属于头部终止符，故按行整行比对
        assert!(headers.lines().any(|l| l == "X-LanDrop-Token: tok-99"));
        assert_eq!(body, payload);
    }

    #[test]
    fn loopback_probe_peer_health() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(req.starts_with("GET /api/health HTTP/1.1\r\n"));
            let body = r#"{"device_id":"node_remote","name":"Office-Box","room_code":"team-1","version":"0.1.0"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let peer = probe_peer_health("127.0.0.1", port).unwrap();
        handle.join().unwrap();

        assert_eq!(peer.device_id, "node_remote");
        assert_eq!(peer.name, "Office-Box");
        assert_eq!(peer.room_code, "team-1");
        assert_eq!(peer.version, "0.1.0");
        assert_eq!(peer.http_port, port);
        assert!(peer.online);
        assert!(peer.manual);
    }
}
