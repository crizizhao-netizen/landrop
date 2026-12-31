//! 纯享版本机 UI 守护层：只允许本机回环 + 启动令牌 Cookie + 主密码会话，
//! 并接管认证 / 配对 / 可信设备 / 纯享版信息等专属接口。UI 仅监听 127.0.0.1。

use super::ProContext;
use crate::protocol::{json_escape, local_ipv4_addrs, parse_json, JsonValue, APP_VERSION, PROTO_VERSION};
use crate::server::{
    read_body_limited, write_error, write_json, write_response, AppState, Guard, ParsedRequest,
};
use crate::web;

use std::io::BufReader;
use std::net::TcpStream;
use std::sync::Arc;

pub const LAUNCH_COOKIE: &str = "ld_launch";
pub const SESSION_COOKIE: &str = "ld_session";
/// 纯享版默认加密端口（界面在用户未填写端口时使用）
pub const DEFAULT_PRO_PORT: u16 = 18443;
const MAX_BODY_JSON: usize = 64 * 1024;

pub struct ProGuard {
    pub ctx: Arc<ProContext>,
}

fn jstr<'a>(json: &'a JsonValue, key: &str) -> &'a str {
    json.get(key).and_then(|v| v.as_str()).unwrap_or("").trim()
}

fn cookie_header(name: &str, value: &str) -> String {
    format!("{name}={value}; HttpOnly; SameSite=Strict; Path=/")
}

fn clear_cookie(name: &str) -> String {
    format!("{name}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

fn read_json_body(
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
    max: usize,
) -> Result<JsonValue, (u16, String)> {
    let cl = req.content_length().unwrap_or(0);
    if cl as usize > max {
        return Err((413, "请求体过大".to_string()));
    }
    let body = read_body_limited(reader, cl, max as u64).map_err(|_| (413, "请求体过大".to_string()))?;
    if body.is_empty() {
        return Ok(JsonValue::Null);
    }
    let text = String::from_utf8_lossy(&body);
    parse_json(&text).map_err(|e| (400, format!("请求格式错误：{e}")))
}

fn rejected(
    reader: &mut BufReader<TcpStream>,
    status_code: u16,
    msg: &str,
) {
    let line = match status_code {
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        409 => "409 Conflict",
        413 => "413 Payload Too Large",
        429 => "429 Too Many Requests",
        _ => "400 Bad Request",
    };
    let _ = write_error(reader.get_mut(), line, msg);
}

fn parse_host_port(raw: &str, fallback_port: u16) -> (String, u16) {
    let raw = raw.trim();
    if let Some((host, port_str)) = raw.rsplit_once(':') {
        if let Ok(port) = port_str.trim().parse::<u16>() {
            let host = host.trim().trim_start_matches('[').trim_end_matches(']');
            if !host.is_empty() && port > 0 {
                return (host.to_string(), port);
            }
        }
    }
    (raw.to_string(), fallback_port)
}

fn build_health(ctx: &ProContext) -> String {
    format!(
        "{{\"ok\":true,\"proto\":{},\"version\":{},\"edition\":\"pro\",\"secure\":true,\"device_id\":{},\"device_name\":{},\"http_port\":{},\"discovery_port\":0,\"room_code\":\"\",\"auth_required\":true,\"auto_clipboard_sync\":{},\"discovery\":false,\"lan_url\":null,\"lan_urls\":[]}}",
        json_escape(PROTO_VERSION),
        json_escape(APP_VERSION),
        json_escape(&ctx.config.device_id),
        json_escape(&ctx.live.device_name()),
        ctx.listen_port,
        ctx.clipboard.is_enabled(),
    )
}

fn build_pro_info(ctx: &ProContext) -> String {
    let ips: Vec<String> = local_ipv4_addrs()
        .iter()
        .map(|ip| json_escape(ip))
        .collect();
    let pairing = match ctx.pairing.current() {
        Some((code, remaining)) => format!(
            "{{\"active\":true,\"code\":{},\"expires_in\":{}}}",
            json_escape(&code),
            remaining
        ),
        None => "{\"active\":false}".to_string(),
    };
    let trusted: Vec<String> = ctx.trust.list_detailed().iter().map(|d| d.to_json()).collect();
    format!(
        "{{\"ok\":true,\"edition\":\"pro\",\"device_id\":{},\"device_name\":{},\"fingerprint\":{},\"lan_port\":{},\"lan_ips\":[{}],\"pairing\":{},\"trusted\":[{}],\"auto_lock_minutes\":{}}}",
        json_escape(&ctx.config.device_id),
        json_escape(&ctx.live.device_name()),
        json_escape(&ctx.identity.fingerprint),
        ctx.listen_port,
        ips.join(","),
        pairing,
        trusted.join(","),
        ctx.auth.auto_lock_minutes(),
    )
}

fn handle_auth_status(
    ctx: &ProContext,
    req: &ParsedRequest,
    stream: &mut TcpStream,
) {
    let session = req.cookie(SESSION_COOKIE).unwrap_or_default();
    let authenticated = !session.is_empty() && ctx.auth.check_session(&session);
    let body = format!(
        "{{\"ok\":true,\"edition\":\"pro\",\"initialized\":{},\"authenticated\":{},\"auto_lock_minutes\":{},\"device_name\":{}}}",
        ctx.auth.is_initialized(),
        authenticated,
        ctx.auth.auto_lock_minutes(),
        json_escape(&ctx.live.device_name()),
    );
    let _ = write_json(stream, "200 OK", &body);
}

// 注：以下 handler 均由 `handle_route` 调用，且已通过 guard.authorize 的会话校验
fn handle_auth_setup(
    ctx: &ProContext,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    if ctx.auth.is_initialized() {
        rejected(reader, 409, "主密码已设置，请直接输入主密码解锁");
        return;
    }
    let json = match read_json_body(req, reader, MAX_BODY_JSON) {
        Ok(v) => v,
        Err((code, msg)) => {
            rejected(reader, code, &msg);
            return;
        }
    };
    let password = jstr(&json, "password");
    match ctx.auth.setup(password) {
        Ok(token) => {
            let cookie = cookie_header(SESSION_COOKIE, &token);
            let _ = write_response(
                reader.get_mut(),
                "200 OK",
                "application/json; charset=utf-8",
                &[("Set-Cookie", cookie.as_str())],
                "{\"ok\":true}".as_bytes(),
            );
            crate::app::log_line("纯享版：已创建本机主密码");
        }
        Err(e) => rejected(reader, 400, &e),
    }
}

fn handle_auth_login(
    ctx: &ProContext,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let json = match read_json_body(req, reader, MAX_BODY_JSON) {
        Ok(v) => v,
        Err((code, msg)) => {
            rejected(reader, code, &msg);
            return;
        }
    };
    let password = jstr(&json, "password");
    if password.is_empty() {
        rejected(reader, 400, "请输入主密码");
        return;
    }
    match ctx.auth.login(password) {
        Ok(token) => {
            let cookie = cookie_header(SESSION_COOKIE, &token);
            let _ = write_response(
                reader.get_mut(),
                "200 OK",
                "application/json; charset=utf-8",
                &[("Set-Cookie", cookie.as_str())],
                "{\"ok\":true}".as_bytes(),
            );
        }
        Err(e) => {
            let code = if e.contains("秒后再试") { 429 } else { 401 };
            rejected(reader, code, &e);
        }
    }
}

fn handle_auth_logout(
    ctx: &ProContext,
    req: &ParsedRequest,
    stream: &mut TcpStream,
) {
    let session = req.cookie(SESSION_COOKIE).unwrap_or_default();
    if !session.is_empty() {
        ctx.auth.logout(&session);
    }
    let cookie = clear_cookie(SESSION_COOKIE);
    let _ = write_response(
        stream,
        "200 OK",
        "application/json; charset=utf-8",
        &[("Set-Cookie", cookie.as_str())],
        "{\"ok\":true}".as_bytes(),
    );
}

fn handle_auth_change_password(
    ctx: &ProContext,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let json = match read_json_body(req, reader, MAX_BODY_JSON) {
        Ok(v) => v,
        Err((code, msg)) => {
            rejected(reader, code, &msg);
            return;
        }
    };
    let current = jstr(&json, "current");
    let new_password = jstr(&json, "new_password");
    if current.is_empty() || new_password.is_empty() {
        rejected(reader, 400, "请填写当前主密码与新主密码");
        return;
    }
    match ctx.auth.change_password(current, new_password) {
        Ok(token) => {
            let cookie = cookie_header(SESSION_COOKIE, &token);
            let _ = write_response(
                reader.get_mut(),
                "200 OK",
                "application/json; charset=utf-8",
                &[("Set-Cookie", cookie.as_str())],
                "{\"ok\":true}".as_bytes(),
            );
            crate::app::log_line("纯享版：主密码已修改，旧会话已全部失效");
        }
        Err(e) => {
            let code = if e.contains("秒后再试") { 429 } else { 400 };
            rejected(reader, code, &e);
        }
    }
}

fn handle_auth_auto_lock(
    ctx: &ProContext,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let json = match read_json_body(req, reader, MAX_BODY_JSON) {
        Ok(v) => v,
        Err((code, msg)) => {
            rejected(reader, code, &msg);
            return;
        }
    };
    let minutes = json.get("minutes").and_then(|v| v.as_u64()).unwrap_or(0);
    match ctx.auth.set_auto_lock_minutes(minutes) {
        Ok(()) => {
            let body = format!("{{\"ok\":true,\"auto_lock_minutes\":{minutes}}}");
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        Err(e) => rejected(reader, 400, &e),
    }
}

fn handle_pair_start(
    ctx: &ProContext,
    reader: &mut BufReader<TcpStream>,
) {
    match ctx.pairing.start() {
        Ok((code, expires_in)) => {
            crate::app::log_line("纯享版：已生成一次性配对码（5 分钟内有效）");
            let ips: Vec<String> = local_ipv4_addrs()
                .iter()
                .map(|ip| json_escape(ip))
                .collect();
            let body = format!(
                "{{\"ok\":true,\"code\":{},\"expires_in\":{},\"lan_port\":{},\"lan_ips\":[{}]}}",
                json_escape(&code),
                expires_in,
                ctx.listen_port,
                ips.join(","),
            );
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        Err(e) => rejected(reader, 500, &e),
    }
}

fn handle_pair_connect(
    ctx: &Arc<ProContext>,
    req: &ParsedRequest,
    reader: &mut BufReader<TcpStream>,
) {
    let json = match read_json_body(req, reader, MAX_BODY_JSON) {
        Ok(v) => v,
        Err((code, msg)) => {
            rejected(reader, code, &msg);
            return;
        }
    };
    let raw = {
        let a = jstr(&json, "address");
        if a.is_empty() { jstr(&json, "ip") } else { a }
    };
    if raw.is_empty() {
        rejected(reader, 400, "请填写对方地址（IP 或 IP:端口）");
        return;
    }
    let body_port = json
        .get("port")
        .and_then(|v| v.as_u64())
        .filter(|p| *p > 0 && *p <= 65535)
        .map(|p| p as u16);
    let (host, port) = parse_host_port(raw, body_port.unwrap_or(DEFAULT_PRO_PORT));
    let code = jstr(&json, "code");
    match super::secure::pair_with(ctx, &host, port, code) {
        Ok(dev) => {
            let body = format!("{{\"ok\":true,\"peer\":{}}}", dev.to_peer_info().to_json());
            let _ = write_json(reader.get_mut(), "200 OK", &body);
        }
        Err(e) => rejected(reader, 400, &e),
    }
}

fn handle_trusted_delete(
    ctx: &Arc<ProContext>,
    id: &str,
    stream: &mut TcpStream,
) {
    let id = id.trim();
    if id.is_empty() {
        let _ = write_error(stream, "400 Bad Request", "device id is required");
        return;
    }
    match ctx.trust.remove(id) {
        Ok(removed) => {
            if removed {
                ctx.publish_peers();
                crate::app::log_line(&format!("纯享版：已移除可信设备 {id}"));
            }
            let body = format!("{{\"ok\":true,\"removed\":{removed}}}");
            let _ = write_json(stream, "200 OK", &body);
        }
        Err(e) => {
            let _ = write_error(stream, "500 Internal Server Error", &e);
        }
    }
}

impl Guard for ProGuard {
    fn authorize(&self, req: &ParsedRequest, from_loopback: bool) -> Result<(), (u16, String)> {
        if !from_loopback {
            return Err((403, "纯享版界面仅允许本机回环访问".to_string()));
        }
        let method = req.method.as_str();
        let path = req.path.as_str();
        let launch_ok = req
            .cookie(LAUNCH_COOKIE)
            .map(|c| self.ctx.auth.check_launch(&c))
            .unwrap_or(false);
        // 首页：必须携带本次进程的启动令牌（或已持有启动 Cookie）
        if method == "GET" && path == "/" {
            if launch_ok {
                return Ok(());
            }
            if let Some(q) = req.query.get("launch") {
                if self.ctx.auth.check_launch(q) {
                    return Ok(());
                }
            }
            return Err((403, "纯享版界面仅可通过桌面程序打开".to_string()));
        }
        // 其余静态资源与全部 API 都要求启动 Cookie：本机其它浏览器无法访问界面
        if !launch_ok {
            return Err((403, "纯享版界面仅可通过桌面程序打开".to_string()));
        }
        // 界面脚本 / 样式等只读静态资源：解锁前即可加载（仅需启动 Cookie，不含任何业务数据）
        if method == "GET" && !path.starts_with("/api/") {
            return Ok(());
        }
        // 解锁前仅允许：健康检查、认证状态、首次设置 / 登录；
        // 以及锁屏状态下从桌面窗口退出程序（server.rs 内部还会再次校验回环地址）
        let auth_public = matches!(
            (method, path),
            ("GET", "/api/health")
                | ("GET", "/api/auth/status")
                | ("POST", "/api/auth/setup")
                | ("POST", "/api/auth/login")
                | ("POST", "/api/shutdown")
        );
        if auth_public {
            return Ok(());
        }
        // 会话校验（Cookie 或 X-Landrop-Session 请求头），闲置超时自动失效
        let session = req
            .cookie(SESSION_COOKIE)
            .or_else(|| req.header("x-landrop-session").map(|s| s.trim().to_string()))
            .unwrap_or_default();
        if session.is_empty() || !self.ctx.auth.check_session(&session) {
            return Err((401, "locked".to_string()));
        }
        // 纯享版不再暴露简洁版的节点间明文 HTTP 入口，缩小攻击面
        if matches!(
            (method, path),
            ("POST", "/api/messages/ingest")
                | ("POST", "/api/messages/delete")
                | ("POST", "/api/peers/bye")
                | ("POST", "/api/peers/manual")
        ) {
            return Err((404, "not found".to_string()));
        }
        if path == "/api/files/upload"
            && req
                .header("x-landrop-relay")
                .map(|v| v.trim() == "1")
                .unwrap_or(false)
        {
            return Err((403, "relay upload is not allowed".to_string()));
        }
        Ok(())
    }

    fn handle_route(
        &self,
        _state: &Arc<AppState>,
        req: &ParsedRequest,
        reader: &mut BufReader<TcpStream>,
    ) -> bool {
        let method = req.method.as_str();
        let path = req.path.as_str();
        let ctx = &self.ctx;
        match (method, path) {
            ("GET", "/") => {
                let mut headers = Vec::new();
                let cookie_val;
                if let Some(q) = req.query.get("launch") {
                    if ctx.auth.check_launch(q) {
                        cookie_val = cookie_header(LAUNCH_COOKIE, ctx.auth.launch_token());
                        headers.push(("Set-Cookie", cookie_val.as_str()));
                    }
                }
                let _ = write_response(
                    reader.get_mut(),
                    "200 OK",
                    "text/html; charset=utf-8",
                    &headers,
                    web::INDEX_HTML.as_bytes(),
                );
                true
            }
            ("GET", "/api/health") => {
                let body = build_health(ctx);
                let _ = write_json(reader.get_mut(), "200 OK", &body);
                true
            }
            ("GET", "/api/auth/status") => {
                handle_auth_status(ctx, req, reader.get_mut());
                true
            }
            ("POST", "/api/auth/setup") => {
                handle_auth_setup(ctx, req, reader);
                true
            }
            ("POST", "/api/auth/login") => {
                handle_auth_login(ctx, req, reader);
                true
            }
            ("POST", "/api/auth/logout") => {
                handle_auth_logout(ctx, req, reader.get_mut());
                true
            }
            ("POST", "/api/auth/change-password") => {
                handle_auth_change_password(ctx, req, reader);
                true
            }
            ("POST", "/api/auth/auto-lock") => {
                handle_auth_auto_lock(ctx, req, reader);
                true
            }
            ("GET", "/api/pro/info") => {
                let body = build_pro_info(ctx);
                let _ = write_json(reader.get_mut(), "200 OK", &body);
                true
            }
            ("POST", "/api/pro/pair/start") => {
                handle_pair_start(ctx, reader);
                true
            }
            ("POST", "/api/pro/pair/cancel") => {
                ctx.pairing.cancel();
                let _ = write_json(reader.get_mut(), "200 OK", "{\"ok\":true}");
                true
            }
            ("POST", "/api/pro/pair/connect") => {
                handle_pair_connect(ctx, req, reader);
                true
            }
            ("DELETE", p) if p.starts_with("/api/pro/trusted/") => {
                let id = crate::server::percent_decode(&p["/api/pro/trusted/".len()..]);
                handle_trusted_delete(ctx, &id, reader.get_mut());
                true
            }
            _ => false,
        }
    }

    fn any_session_active(&self) -> bool {
        self.ctx.auth.any_session_active()
    }
}
