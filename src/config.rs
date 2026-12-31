//! 运行配置与 CLI 参数解析。

use crate::protocol::{generate_id, generate_pin, parse_json, JsonValue};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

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

/// 产品形态：简洁版（免登录局域网共享，浏览器可访问）与纯享版（仅桌面端、强制登录、设备配对、端到端加密）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edition {
    Simple,
    Private,
}

impl Default for Edition {
    fn default() -> Self {
        Edition::Simple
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
    /// 接收文件保存目录（可在界面「设置」里运行时修改）
    pub download_dir: PathBuf,
    /// 缓存目录：浏览器窗口配置（ui-profile）、上传临时文件（tmp）等可随时清理的内容
    pub cache_dir: PathBuf,
    /// 本地数据目录（device_id、landrop.log、settings.json）；启动参数决定，运行时不改
    pub data_dir: PathBuf,
    /// 启动后是否自动打开桌面聊天窗口（Edge/Chrome 应用模式）；`--no-window` 可关闭
    pub open_window: bool,
    /// 是否显示系统托盘图标（`--tray` / `--no-tray` 可显式覆盖）。
    /// `None` 表示按入口决定：`landropw.exe`（GUI 版）默认开启，`landrop.exe` 控制台版默认关闭。
    pub tray: Option<bool>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self::for_edition(Edition::Simple)
    }
}

impl AppConfig {
    /// 按版本生成内置默认值：
    /// - 简洁版：data / downloads / 端口 18080；
    /// - 纯享版：data-pro / downloads-pro / 加密端口 18443（与简洁版同机并行互不干扰）。
    pub fn for_edition(edition: Edition) -> Self {
        let host = default_hostname();
        let (data_dir, download_dir, port, discovery_port) = match edition {
            Edition::Simple => (
                PathBuf::from("data"),
                PathBuf::from("downloads"),
                18080u16,
                18081u16,
            ),
            Edition::Private => (
                PathBuf::from("data-pro"),
                PathBuf::from("downloads-pro"),
                18443u16,
                18444u16,
            ),
        };
        Self {
            device_id: generate_id("node"),
            device_name: host,
            bind_addr: "0.0.0.0".to_string(),
            http_port: port,
            discovery_port,
            room_code: "default".to_string(),
            security_mode: SecurityMode::Open,
            pin: generate_pin(),
            auto_clipboard_sync: false,
            discovery: false,
            max_clipboard_bytes: 1024 * 1024, // 1 MiB
            max_file_bytes: 2 * 1024 * 1024 * 1024, // 2 GiB
            max_messages: 200,
            download_dir,
            // 若没有显式指定 --data-dir，默认是 <data_dir>/cache；指定了 --data-dir 且未指定 --cache-dir 时
            // 会在参数解析结束后自动调整为 <data_dir>/cache
            cache_dir: data_dir.join("cache"),
            data_dir,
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
    /// 从配置文件（可选）、已保存的运行设置与命令行参数加载配置。
    /// 优先级：内置默认 < `<data_dir>/settings.json`（界面「设置」保存的值） < `--config` < 命令行参数。
    pub fn load_from_args<I: IntoIterator<Item = String>>(args: I) -> Result<Option<Self>, String> {
        Self::load_from_args_for(args, Edition::Simple)
    }

    /// 按指定版本加载配置（纯享版使用独立默认目录/端口，并禁用 UDP 广播与 PIN 模式）。
    pub fn load_from_args_for<I: IntoIterator<Item = String>>(
        args: I,
        edition: Edition,
    ) -> Result<Option<Self>, String> {
        let argv: Vec<String> = args.into_iter().collect();
        let mut cfg = Self::for_edition(edition);
        let mut config_path: Option<PathBuf> = None;
        let mut cli_data_dir: Option<PathBuf> = None;
        let mut cache_explicit = false;

        // First pass: locate --help / --config / --data-dir（用于寻找已保存的设置文件）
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
                "--data-dir" => {
                    i += 1;
                    let p = argv.get(i).ok_or("--data-dir requires a value")?;
                    cli_data_dir = Some(PathBuf::from(p));
                }
                _ => {}
            }
            i += 1;
        }

        // 1. 已保存的界面设置（settings.json）：只覆盖运行时可调项，不覆盖端口/PIN/数据目录
        let saved_data_dir = cli_data_dir.clone().unwrap_or_else(|| cfg.data_dir.clone());
        let settings_path = saved_data_dir.join("settings.json");
        if let Ok(text) = fs::read_to_string(&settings_path) {
            if let Ok(json) = parse_json(&text) {
                cfg.apply_runtime_json(&json);
                if json.get("cache_dir").and_then(|v| v.as_str()).is_some() {
                    cache_explicit = true;
                }
            }
        }

        // 2. 显式 --config 配置文件
        if let Some(p) = config_path {
            let text = fs::read_to_string(&p)
                .map_err(|e| format!("failed to read config {}: {e}", p.display()))?;
            let json = parse_json(&text)
                .map_err(|e| format!("invalid json in config {}: {e}", p.display()))?;
            cfg.apply_json(&json);
            if json.get("cache_dir").and_then(|v| v.as_str()).is_some() {
                cache_explicit = true;
            }
        }

        // 3. CLI overrides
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
                "--cache-dir" => {
                    i += 1;
                    cfg.cache_dir = PathBuf::from(
                        argv.get(i).ok_or("--cache-dir requires a value")?,
                    );
                    cache_explicit = true;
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

        // 纯享版强制桌面专属安全模型：不广播、无 6 位 PIN 模式（使用主密码 + 设备配对）
        if edition == Edition::Private {
            cfg.discovery = false;
            cfg.security_mode = SecurityMode::Open;
            cfg.pin.clear();
        }
        // 未显式指定缓存目录时跟随数据目录：<data_dir>/cache
        if !cache_explicit {
            cfg.cache_dir = cfg.data_dir.join("cache");
        }
        // 统一转为绝对路径，界面设置展示、持久化与跨目录移动文件更稳定
        cfg.download_dir = absolutize_path(&cfg.download_dir);
        cfg.cache_dir = absolutize_path(&cfg.cache_dir);
        cfg.data_dir = absolutize_path(&cfg.data_dir);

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
        let _ = fs::create_dir_all(&cfg.cache_dir);
        Ok(Some(cfg))
    }

    /// 应用界面「设置」保存的运行时设置（settings.json）。
    /// 只包含可在界面调整并热更新的字段；端口、PIN、数据目录等仍由命令行/配置文件决定。
    fn apply_runtime_json(&mut self, json: &JsonValue) {
        if let Some(s) = json.get("device_name").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.device_name = s.trim().to_string();
            }
        }
        if let Some(s) = json.get("download_dir").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.download_dir = PathBuf::from(s.trim());
            }
        }
        if let Some(s) = json.get("cache_dir").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.cache_dir = PathBuf::from(s.trim());
            }
        }
        if let Some(n) = json.get("max_file_bytes").and_then(|v| v.as_u64()) {
            self.max_file_bytes = n;
        }
        if let Some(n) = json.get("max_messages").and_then(|v| v.as_u64()) {
            self.max_messages = (n as usize).max(1);
        }
        if let Some(b) = json.get("auto_clipboard_sync").and_then(|v| v.as_bool()) {
            self.auto_clipboard_sync = b;
        }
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
        if let Some(s) = json.get("cache_dir").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.cache_dir = PathBuf::from(s.trim());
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

/// 将相对路径转换为基于当前工作目录的绝对路径，并规范化分隔符与冗余成分。
pub fn absolutize_path(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        env::current_dir()
            .map(|cwd| cwd.join(p))
            .unwrap_or_else(|_| p.to_path_buf())
    };
    // 通过 components 重组：Windows 下统一为 `\` 分隔并去掉 `.`，避免 `C:/a\b\cache` 这类混合路径
    joined.components().collect()
}

pub fn usage_text() -> &'static str {
    SIMPLE_USAGE
}

pub fn usage_text_for(edition: Edition) -> &'static str {
    match edition {
        Edition::Simple => SIMPLE_USAGE,
        Edition::Private => PRIVATE_USAGE,
    }
}

const SIMPLE_USAGE: &str = "LanDrop - 局域网免登录剪贴板同步与文件快传工具\n\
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
  --cache-dir <path>       缓存目录（浏览器窗口配置、上传临时文件；默认 <data-dir>/cache）\n\
  --data-dir <path>        本地数据目录（默认 data）\n\
  -h, --help               显示帮助信息\n";

const PRIVATE_USAGE: &str = "LanDrop 纯享版 - 仅桌面端 · 主密码登录 · 设备配对 · 端到端加密快传\n\
\n\
用法:\n\
  landrop-pro [选项]\n\
\n\
选项:\n\
  --config <path>          指定 JSON 配置文件路径\n\
  --name <name>            设置本机显示名称（默认主机名）\n\
  --bind <addr>            加密传输监听地址（默认 0.0.0.0，仅监听加密协议，不提供网页）\n\
  --port <port>            加密传输端口（默认 18443；仅可信桌面端可连接）\n\
  --clipboard-sync         开启自动剪贴板同步（默认关闭）\n\
  --no-clipboard-sync      关闭自动剪贴板同步（默认）\n\
  --no-window              启动后不自动打开桌面聊天窗口\n\
  --window                 启动后自动打开桌面聊天窗口（默认行为）\n\
  --tray / --no-tray       是否显示系统托盘图标\n\
  --download-dir <path>    接收文件保存目录（默认 downloads-pro）\n\
  --cache-dir <path>       缓存目录（默认 <data-dir>/cache）\n\
  --data-dir <path>        本地数据目录（默认 data-pro）\n\
  -h, --help               显示帮助信息\n";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::generate_id;

    fn temp_root(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "landrop_config_test_{}_{}_{}",
            label,
            std::process::id(),
            generate_id("t")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn saved_settings_apply_before_config_and_cli_still_wins() {
        let root = temp_root("settings");
        let data = root.join("data");
        fs::create_dir_all(&data).unwrap();
        let saved_dl = root.join("saved_dl");
        let saved_cache = root.join("saved_cache");
        let settings_path = data.join("settings.json");
        fs::write(
            &settings_path,
            format!(
                "{{\"device_name\":\"SavedName\",\"download_dir\":{},\"cache_dir\":{},\"max_messages\":77,\"auto_clipboard_sync\":true}}",
                crate::protocol::json_escape(&saved_dl.to_string_lossy()),
                crate::protocol::json_escape(&saved_cache.to_string_lossy()),
            ),
        )
        .unwrap();

        let args = vec![
            "--data-dir".to_string(),
            data.to_string_lossy().to_string(),
            "--name".to_string(),
            "CliName".to_string(),
        ];
        let cfg = AppConfig::load_from_args(args).unwrap().unwrap();
        // 命令行优先级最高
        assert_eq!(cfg.device_name, "CliName");
        // settings.json 中保存的目录与上限生效
        assert_eq!(cfg.download_dir, saved_dl);
        assert_eq!(cfg.cache_dir, saved_cache);
        assert_eq!(cfg.max_messages, 77);
        assert!(cfg.auto_clipboard_sync);
        // 目录会被自动创建
        assert!(saved_dl.is_dir());
        assert!(saved_cache.is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_dir_defaults_to_data_dir_cache_and_cli_cache_dir_overrides() {
        let root = temp_root("cachedir");
        let data = root.join("mydata");
        let cfg = AppConfig::load_from_args(vec![
            "--data-dir".to_string(),
            data.to_string_lossy().to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(cfg.cache_dir, data.join("cache"));

        let custom = root.join("custom_cache");
        let cfg2 = AppConfig::load_from_args(vec![
            "--data-dir".to_string(),
            data.to_string_lossy().to_string(),
            "--cache-dir".to_string(),
            custom.to_string_lossy().to_string(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(cfg2.cache_dir, custom);
        let _ = fs::remove_dir_all(&root);
    }
}
