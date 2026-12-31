//! 运行配置与 CLI 参数解析。

use crate::protocol::{generate_id, generate_pin, parse_json, JsonValue};
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecurityMode {
    Open,
    Paired,
}

impl SecurityMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SecurityMode::Open => "open",
            SecurityMode::Paired => "paired",
        }
    }

    pub fn from_str(s: &str) -> Self {
        if s.eq_ignore_ascii_case("paired") || s.eq_ignore_ascii_case("pin") {
            SecurityMode::Paired
        } else {
            SecurityMode::Open
        }
    }
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub device_id: String,
    pub device_name: String,
    pub bind_addr: String,
    pub http_port: u16,
    pub discovery_port: u16,
    pub room_code: String,
    pub security_mode: SecurityMode,
    pub pin: String,
    pub auto_clipboard_sync: bool,
    /// 是否启用 UDP 局域网自动发现（广播 + 监听）。默认关闭：不向局域网广播本机信息，仅手动添加设备。
    pub discovery: bool,
    pub max_clipboard_bytes: usize,
    pub max_file_bytes: u64,
    pub max_messages: usize,
    pub download_dir: PathBuf,
    pub data_dir: PathBuf,
    /// 启动后是否自动打开桌面聊天窗口（Edge/Chrome 应用模式）；`--no-window` 可关闭
    pub open_window: bool,
    /// 是否显示系统托盘图标（`--tray` / `--no-tray` 可显式覆盖）。
    /// `None` 表示按入口决定：`landropw.exe`（GUI 版）默认开启，`landrop.exe` 控制台版默认关闭。
    pub tray: Option<bool>,
}

impl Default for AppConfig {
    fn default() -> Self {
        let host = default_hostname();
        Self {
            device_id: generate_id("node"),
            device_name: host,
            bind_addr: "0.0.0.0".to_string(),
            http_port: 18080,
            discovery_port: 18081,
            room_code: "default".to_string(),
            security_mode: SecurityMode::Open,
            pin: generate_pin(),
            auto_clipboard_sync: false,
            discovery: false,
            max_clipboard_bytes: 1024 * 1024, // 1 MiB
            max_file_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
            max_messages: 200,
            download_dir: PathBuf::from("downloads"),
            data_dir: PathBuf::from("data"),
            open_window: true,
            tray: None,
        }
    }
}

pub fn default_hostname() -> String {
    env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "LAN-PC".to_string())
}

impl AppConfig {
    /// 从配置文件（可选）与命令行参数加载配置
    pub fn load_from_args<I: IntoIterator<Item = String>>(args: I) -> Result<Option<Self>, String> {
        let argv: Vec<String> = args.into_iter().collect();
        let mut cfg = Self::default();
        let mut config_path: Option<PathBuf> = None;

        // First pass: check --help or --config
        let mut i = 0;
        while i < argv.len() {
            match argv[i].as_str() {
                "-h" | "--help" => {
                    return Ok(None);
                }
                "--config" => {
                    i += 1;
                    let p = argv.get(i).ok_or("--config requires a path")?;
                    config_path = Some(PathBuf::from(p));
                }
                _ => {}
            }
            i += 1;
        }

        if let Some(p) = config_path {
            let text = fs::read_to_string(&p)
                .map_err(|e| format!("failed to read config {}: {e}", p.display()))?;
            let json = parse_json(&text)
                .map_err(|e| format!("invalid json in config {}: {e}", p.display()))?;
            cfg.apply_json(&json);
        }

        // Second pass: CLI overrides
        let mut i = 0;
        while i < argv.len() {
            match argv[i].as_str() {
                "--config" => {
                    i += 1;
                }
                "--name" => {
                    i += 1;
                    cfg.device_name = argv.get(i).ok_or("--name requires a value")?.clone();
                }
                "--bind" => {
                    i += 1;
                    cfg.bind_addr = argv.get(i).ok_or("--bind requires a value")?.clone();
                }
                "--port" => {
                    i += 1;
                    let s = argv.get(i).ok_or("--port requires a value")?;
                    cfg.http_port = s.parse::<u16>().map_err(|_| "invalid --port")?;
                }
                "--discovery-port" => {
                    i += 1;
                    let s = argv.get(i).ok_or("--discovery-port requires a value")?;
                    cfg.discovery_port =
                        s.parse::<u16>().map_err(|_| "invalid --discovery-port")?;
                }
                "--room" => {
                    i += 1;
                    cfg.room_code = argv.get(i).ok_or("--room requires a value")?.clone();
                }
                "--mode" => {
                    i += 1;
                    let s = argv.get(i).ok_or("--mode requires a value")?;
                    cfg.security_mode = SecurityMode::from_str(s);
                }
                "--pin" => {
                    i += 1;
                    cfg.pin = argv.get(i).ok_or("--pin requires a value")?.clone();
                    cfg.security_mode = SecurityMode::Paired;
                }
                "--no-clipboard-sync" => {
                    cfg.auto_clipboard_sync = false;
                }
                "--clipboard-sync" => {
                    cfg.auto_clipboard_sync = true;
                }
                "--discover" => {
                    cfg.discovery = true;
                }
                "--no-discover" => {
                    cfg.discovery = false;
                }
                "--no-window" => {
                    cfg.open_window = false;
                }
                "--window" => {
                    cfg.open_window = true;
                }
                "--tray" => {
                    cfg.tray = Some(true);
                }
                "--no-tray" => {
                    cfg.tray = Some(false);
                }
                "--download-dir" => {
                    i += 1;
                    cfg.download_dir = PathBuf::from(
                        argv.get(i).ok_or("--download-dir requires a value")?,
                    );
                }
                "--data-dir" => {
                    i += 1;
                    cfg.data_dir =
                        PathBuf::from(argv.get(i).ok_or("--data-dir requires a value")?);
                }
                other => {
                    return Err(format!("unknown argument: {other}"));
                }
            }
            i += 1;
        }

        // Persist device_id if possible inside data_dir
        let _ = fs::create_dir_all(&cfg.data_dir);
        let id_file = cfg.data_dir.join("device_id");
        if let Ok(existing) = fs::read_to_string(&id_file) {
            let trimmed = existing.trim();
            if !trimmed.is_empty() {
                cfg.device_id = trimmed.to_string();
            }
        } else {
            let _ = fs::write(&id_file, &cfg.device_id);
        }

        let _ = fs::create_dir_all(&cfg.download_dir);
        Ok(Some(cfg))
    }

    fn apply_json(&mut self, json: &JsonValue) {
        if let Some(s) = json.get("device_name").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.device_name = s.trim().to_string();
            }
        }
        if let Some(s) = json.get("bind_addr").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.bind_addr = s.trim().to_string();
            }
        }
        if let Some(p) = json.get("http_port").and_then(|v| v.as_u16()) {
            self.http_port = p;
        }
        if let Some(p) = json.get("discovery_port").and_then(|v| v.as_u16()) {
            self.discovery_port = p;
        }
        if let Some(s) = json.get("room_code").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.room_code = s.trim().to_string();
            }
        }
        if let Some(s) = json.get("security_mode").and_then(|v| v.as_str()) {
            self.security_mode = SecurityMode::from_str(s);
        }
        if let Some(s) = json.get("pin").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.pin = s.trim().to_string();
            }
        }
        if let Some(b) = json.get("auto_clipboard_sync").and_then(|v| v.as_bool()) {
            self.auto_clipboard_sync = b;
        }
        if let Some(b) = json.get("discovery").and_then(|v| v.as_bool()) {
            self.discovery = b;
        }
        if let Some(n) = json.get("max_clipboard_bytes").and_then(|v| v.as_u64()) {
            self.max_clipboard_bytes = n as usize;
        }
        if let Some(n) = json.get("max_file_bytes").and_then(|v| v.as_u64()) {
            self.max_file_bytes = n;
        }
        if let Some(n) = json.get("max_messages").and_then(|v| v.as_u64()) {
            self.max_messages = (n as usize).max(1);
        }
        if let Some(s) = json.get("download_dir").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.download_dir = PathBuf::from(s.trim());
            }
        }
        if let Some(s) = json.get("data_dir").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.data_dir = PathBuf::from(s.trim());
            }
        }
        if let Some(b) = json.get("open_window").and_then(|v| v.as_bool()) {
            self.open_window = b;
        }
        if let Some(b) = json.get("tray").and_then(|v| v.as_bool()) {
            self.tray = Some(b);
        }
    }

    pub fn requires_auth(&self) -> bool {
        self.security_mode == SecurityMode::Paired && !self.pin.is_empty()
    }
}

pub fn usage_text() -> &'static str {
    "LanDrop - 局域网免登录剪贴板同步与文件快传工具\n\
\n\
用法:\n\
  landrop [选项]\n\
\n\
选项:\n\
  --config <path>          指定 JSON 配置文件路径\n\
  --name <name>            设置本机显示名称（默认主机名）\n\
  --bind <addr>            HTTP 监听地址（默认 0.0.0.0）\n\
  --port <port>            HTTP 服务端口（默认 18080）\n\
  --discovery-port <port>  UDP 自动发现端口（仅在 --discover 时使用，默认 18081）\n\
  --room <code>            局域网群组口令（默认 default）\n\
  --mode <open|paired>     安全模式（默认 open）\n\
  --pin <pin>              启用 paired 模式并指定 6 位配对码\n\
  --discover               启用 UDP 局域网广播自动发现（默认关闭：不广播，仅手动添加设备）\n\
  --no-discover            关闭 UDP 自动发现（默认）\n\
  --clipboard-sync         开启自动剪贴板同步（默认关闭：不读取也不写入剪贴板）\n\
  --no-clipboard-sync      关闭自动剪贴板同步（默认）\n\
  --no-window              启动后不自动打开桌面聊天窗口（仅提供网页地址）\n\
  --window                 启动后自动打开桌面聊天窗口（默认行为）\
  --tray                   显示系统托盘图标（landropw.exe 默认开启，landrop.exe 默认关闭）\
  --no-tray                不显示系统托盘图标\n\
  --download-dir <path>    接收文件保存目录（默认 downloads）\n\
  --data-dir <path>        本地数据目录（默认 data）\n\
  -h, --help               显示帮助信息\n"
}
