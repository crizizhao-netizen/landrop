//! 运行时可调设置、设置持久化、目录占用统计与缓存清理。
//!
//! 设计要点：
//! - 设备显示名等可在界面「设置」中热更新的值放在 `LiveSettings`，避免重启即可生效；
//! - 其余可热更新项（保存目录、缓存目录、大小/条数上限）由 `Storage` 持有并可运行时修改；
//! - 设置持久化到 `<data_dir>/settings.json`，下次启动时在 `AppConfig::load_from_args`
//!   中先于 `--config` 与命令行参数加载（命令行参数优先级最高）；
//! - 缓存清理只触碰明确的缓存目录（浏览器 profile 的 Cache 类子目录、过期 `.part` 临时文件），
//!   不删除用户接收的文件或数据目录内容。

use crate::config::AppConfig;
use crate::protocol::json_escape;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::{Duration, SystemTime};

/// 上传临时 `.part` 文件超过该时长视为残留，可在启动或「清理缓存」时删除。
pub const STALE_PART_AGE: Duration = Duration::from_secs(3600);

/// 浏览器 profile 下属于可重建缓存的子目录（清理后浏览器会自动重建，不影响账号/设置）。
const PROFILE_CACHE_SUBDIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "DawnCache",
    "DawnGraphiteCache",
    "GPUPersistentCache",
    "Media Cache",
    "Crashpad",
    "BrowserMetrics",
    "OriginTrials",
    "Service Worker/CacheStorage",
    "Service Worker/ScriptCache",
];

/// 可在运行时热更新的轻量设置：目前只有设备显示名。
/// 数据目录本身在启动参数中确定，运行时不改；设置文件固定保存在该目录下。
pub struct LiveSettings {
    device_name: RwLock<String>,
    data_dir: PathBuf,
}

impl LiveSettings {
    pub fn new(cfg: &AppConfig) -> Self {
        Self {
            device_name: RwLock::new(cfg.device_name.clone()),
            data_dir: cfg.data_dir.clone(),
        }
    }

    pub fn device_name(&self) -> String {
        self.device_name
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn set_device_name(&self, name: &str) {
        if let Ok(mut g) = self.device_name.write() {
            *g = name.to_string();
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn settings_path(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }

    pub fn log_path(&self) -> PathBuf {
        self.data_dir.join("landrop.log")
    }
}

/// 目录占用统计结果
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirUsage {
    pub bytes: u64,
    pub files: u64,
}

/// 递归统计目录占用（不跟随符号链接；限制深度与访问条目数，避免超大目录卡住界面）。
pub fn dir_usage(dir: &Path) -> DirUsage {
    const MAX_DEPTH: usize = 8;
    const MAX_ENTRIES: usize = 50_000;
    let mut usage = DirUsage::default();
    let mut stack: Vec<(PathBuf, usize)> = vec![(dir.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((cur, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > MAX_ENTRIES {
                return usage;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() {
                usage.bytes = usage.bytes.saturating_add(meta.len());
                usage.files += 1;
            }
        }
    }
    usage
}

/// 查询指定目录所在卷的可用空间与总空间（Windows 用 `GetDiskFreeSpaceExW`；其它平台返回 None）。
#[cfg(windows)]
pub fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free_to_caller: u64 = 0;
    let mut total: u64 = 0;
    let mut total_free: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_to_caller,
            &mut total,
            &mut total_free,
        )
    };
    if ok != 0 && total > 0 {
        Some((total_free, total))
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn disk_space(_dir: &Path) -> Option<(u64, u64)> {
    None
}

/// 将运行时设置写入 `<data_dir>/settings.json`（先写临时文件再原子替换）。
pub fn write_settings_file(
    path: &Path,
    device_name: &str,
    download_dir: &Path,
    cache_dir: &Path,
    max_file_bytes: u64,
    max_messages: usize,
    auto_clipboard_sync: bool,
) -> Result<(), String> {
    let body = format!(
        "{{\n  \"device_name\": {},\n  \"download_dir\": {},\n  \"cache_dir\": {},\n  \"max_file_bytes\": {},\n  \"max_messages\": {},\n  \"auto_clipboard_sync\": {}\n}}\n",
        json_escape(device_name),
        json_escape(&download_dir.to_string_lossy()),
        json_escape(&cache_dir.to_string_lossy()),
        max_file_bytes,
        max_messages,
        auto_clipboard_sync,
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建设置目录：{e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, body.as_bytes()).map_err(|e| format!("无法写入设置文件：{e}"))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("无法保存设置文件：{e}")
    })
}

/// 旧版本把桌面窗口 profile 放在 `<data_dir>/ui-profile`；升级后迁移到 `<cache_dir>/ui-profile`，
/// 这样「清理缓存」与目录统计能覆盖它，也避免旧 profile 长期占空间。
/// 迁移失败（如跨盘）时保留旧目录，不删除任何内容。
pub fn migrate_legacy_profile(data_dir: &Path, cache_dir: &Path) {
    let legacy = data_dir.join("ui-profile");
    let target = cache_dir.join("ui-profile");
    if !legacy.is_dir() || target.exists() {
        return;
    }
    if fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let _ = fs::rename(&legacy, &target);
}

/// 删除目录下超过 `max_age` 的 `.part` 临时文件，返回 (删除文件数, 释放字节数)。
pub fn remove_stale_parts(dir: &Path, max_age: Duration) -> (u64, u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0);
    };
    let now = SystemTime::now();
    let mut removed = 0u64;
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".part") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|age| age >= max_age)
            .unwrap_or(false);
        if old && fs::remove_file(&path).is_ok() {
            removed += 1;
            freed = freed.saturating_add(meta.len());
        }
    }
    (removed, freed)
}

/// 清理缓存：过期 `.part` 临时文件 + 浏览器 profile 中可重建的缓存子目录。
/// 不删除用户接收的文件、数据目录里的 device_id / 设置 / 日志。返回 (删除条目数, 释放字节数)。
pub fn cleanup_cache(cache_dir: &Path, download_dir: &Path) -> (u64, u64) {
    let (mut removed, mut freed) = remove_stale_parts(&cache_dir.join("tmp"), STALE_PART_AGE);
    let (r2, f2) = remove_stale_parts(download_dir, STALE_PART_AGE);
    removed += r2;
    freed = freed.saturating_add(f2);

    let profile = cache_dir.join("ui-profile");
    for rel in PROFILE_CACHE_SUBDIRS {
        let target = profile.join(rel);
        if target.is_dir() {
            let bytes = dir_usage(&target).bytes;
            if fs::remove_dir_all(&target).is_ok() {
                removed += 1;
                freed = freed.saturating_add(bytes);
            }
        }
    }
    (removed, freed)
}

/// 启动时执行一次轻量清理：迁移旧 profile、删除残留的过期临时文件。返回删除的文件数。
pub fn startup_cleanup(cfg: &AppConfig) -> u64 {
    migrate_legacy_profile(&cfg.data_dir, &cfg.cache_dir);
    let _ = fs::create_dir_all(cfg.cache_dir.join("tmp"));
    let _ = fs::create_dir_all(&cfg.download_dir);
    let (r1, _) = remove_stale_parts(&cfg.cache_dir.join("tmp"), STALE_PART_AGE);
    let (r2, _) = remove_stale_parts(&cfg.download_dir, STALE_PART_AGE);
    r1 + r2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::generate_id;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "landrop_settings_test_{}_{}_{}",
            label,
            std::process::id(),
            generate_id("t")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dir_usage_counts_files_recursively() {
        let dir = temp_dir("usage");
        fs::write(dir.join("a.txt"), b"12345").unwrap();
        fs::create_dir_all(dir.join("sub/deep")).unwrap();
        fs::write(dir.join("sub/deep/b.bin"), vec![0u8; 10]).unwrap();
        let u = dir_usage(&dir);
        assert_eq!(u.bytes, 15);
        assert_eq!(u.files, 2);
        // 不存在的目录返回 0
        assert_eq!(dir_usage(&dir.join("missing")), DirUsage::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_settings_file_is_valid_json_and_roundtrips_paths() {
        let dir = temp_dir("write");
        let path = dir.join("settings.json");
        let dl = dir.join("dl");
        let cache = dir.join("cache");
        write_settings_file(&path, "My \"PC\"\\", &dl, &cache, 12345, 88, true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let json = crate::protocol::parse_json(&text).expect("settings json should parse");
        assert_eq!(json.get("device_name").and_then(|v| v.as_str()), Some("My \"PC\"\\"));
        assert_eq!(json.get("max_file_bytes").and_then(|v| v.as_u64()), Some(12345));
        assert_eq!(json.get("max_messages").and_then(|v| v.as_u64()), Some(88));
        assert_eq!(json.get("auto_clipboard_sync").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(
            json.get("download_dir").and_then(|v| v.as_str()),
            Some(dl.to_string_lossy().as_ref())
        );
        // 临时文件不应残留
        assert!(!path.with_extension("json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_parts_removal_respects_age_and_keeps_normal_files() {
        let dir = temp_dir("parts");
        let part_a = dir.join(".a.part");
        let part_b = dir.join(".b.part");
        let normal = dir.join("keep.txt");
        fs::write(&part_a, b"old").unwrap();
        fs::write(&part_b, b"fresh").unwrap();
        fs::write(&normal, b"data").unwrap();

        // 阈值很大：新鲜 .part 不会被删
        assert_eq!(remove_stale_parts(&dir, Duration::from_secs(3600)).0, 0);
        assert!(part_a.exists() && part_b.exists());

        // 阈值为 0：所有 .part 都算过期，普通文件必须保留
        let (removed, freed) = remove_stale_parts(&dir, Duration::from_secs(0));
        assert_eq!(removed, 2);
        assert_eq!(freed, 8); // "old" + "fresh"
        assert!(!part_a.exists() && !part_b.exists());
        assert!(normal.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_cache_clears_profile_caches_and_stale_parts_only() {
        let root = temp_dir("cleanup");
        let cache = root.join("cache");
        let dl = root.join("dl");
        fs::create_dir_all(cache.join("tmp")).unwrap();
        fs::create_dir_all(cache.join("ui-profile/Cache")).unwrap();
        fs::create_dir_all(cache.join("ui-profile/Code Cache")).unwrap();
        fs::create_dir_all(cache.join("ui-profile/Default")).unwrap();
        fs::create_dir_all(&dl).unwrap();
        fs::write(cache.join("ui-profile/Cache/data_0"), b"cache-bytes").unwrap();
        fs::write(cache.join("ui-profile/Code Cache/js"), b"js").unwrap();
        fs::write(cache.join("ui-profile/Default/Preferences"), b"keep").unwrap();
        fs::write(cache.join("tmp/.x.part"), b"stale").unwrap();
        let keep_part = dl.join(".active.part");
        fs::write(&keep_part, b"uploading").unwrap();
        let dl_file = dl.join("report.txt");
        fs::write(&dl_file, b"user file").unwrap();

        let before = dir_usage(&cache).bytes;
        let (removed, freed) = cleanup_cache(&cache, &dl);
        assert_eq!(removed, 2, "Cache 与 Code Cache 两个缓存目录应被删除");
        assert!(freed > 0, "freed bytes should be reported");
        assert!(!cache.join("ui-profile/Cache").exists());
        assert!(!cache.join("ui-profile/Code Cache").exists());
        assert!(cache.join("ui-profile/Default/Preferences").exists());
        // 新鲜的 .part 与用户文件必须保留
        assert!(cache.join("tmp/.x.part").exists());
        assert!(keep_part.exists());
        assert!(dl_file.exists());
        let after = dir_usage(&cache).bytes;
        assert!(after < before);
        assert_eq!(before - after, freed, "freed bytes should match actual reduction");

        // 时效为 0 时新鲜 .part 也会被清理
        let (removed0, _) = remove_stale_parts(&dl, Duration::from_secs(0));
        assert_eq!(removed0, 1);
        assert!(!keep_part.exists());
        assert!(dl_file.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
