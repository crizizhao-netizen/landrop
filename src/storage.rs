//! 文件安全存储、流式接收与消息历史管理。

use crate::protocol::{constant_time_eq, generate_id, now_secs, FileMeta, Sha256, TextMessage};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};

const MAX_FILENAME_BYTES: usize = 180;
const STREAM_BUF_SIZE: usize = 64 * 1024;
const FALLBACK_FILENAME: &str = "unnamed_file";
/// 剪贴板消息最多保留的条数（单条最大 1MB，避免长时间运行后内存与界面渲染不断膨胀）。
const MAX_CLIPBOARD_MESSAGES: usize = 30;
/// 内存消息历史的内容总字节上限（约 8 MiB）：即使条数未超上限，超长消息也不会无限占用内存。
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let trimmed = stem.trim_end_matches(|c| c == ' ' || c == '.');
    WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| trimmed.eq_ignore_ascii_case(reserved))
}

/// 规范化文件接收方标记：`""` 或 `"all"` 视为群聊广播，其余保留为定向接收方 ID。
fn normalize_to_id(raw: &str) -> String {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("all") {
        String::new()
    } else {
        t.to_string()
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn enforce_max_len(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some(dot_idx) = name.rfind('.') {
        let stem = &name[..dot_idx];
        let ext = &name[dot_idx..]; // includes '.'
        if !stem.is_empty() && ext.len() > 1 && ext.len() <= 32 && ext.len() < max_bytes {
            let max_stem = max_bytes - ext.len();
            let truncated_stem = truncate_utf8_bytes(stem, max_stem).trim_end_matches([' ', '.']);
            if !truncated_stem.is_empty() {
                return format!("{truncated_stem}{ext}");
            }
        }
    }
    truncate_utf8_bytes(name, max_bytes)
        .trim_end_matches([' ', '.'])
        .to_string()
}

/// 清洗上传文件名，防止路径穿越、非法字符、控制字符与 Windows 保留设备名。
pub fn sanitize_filename(name: &str) -> String {
    // 按 '/' 和 '\' 切分，取最后一个非空且非 "." / ".." 的片段
    let base = name
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .next_back()
        .unwrap_or("");

    // 剔除空字节、控制字符与 Windows 非法字符
    let mut cleaned = String::with_capacity(base.len());
    for ch in base.chars() {
        if ch == '\0' || ch.is_control() {
            continue;
        }
        if matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            continue;
        }
        cleaned.push(ch);
    }

    // 消除连续的 ".."
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }

    // 去除首尾空格与点
    let trimmed = cleaned.trim_matches(|c| c == ' ' || c == '.');
    if trimmed.is_empty() {
        return FALLBACK_FILENAME.to_string();
    }

    // 防护 Windows 保留设备名（含扩展名，如 con.txt）
    let mut result = if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    // 限制最大字节长度（保留扩展名并保持 UTF-8 边界合法）
    result = enforce_max_len(&result, MAX_FILENAME_BYTES);
    let final_trimmed = result.trim_matches(|c| c == ' ' || c == '.');
    if final_trimmed.is_empty() {
        return FALLBACK_FILENAME.to_string();
    }

    if final_trimmed.len() == result.len() {
        result
    } else {
        final_trimmed.to_string()
    }
}

/// 根据文件扩展名猜测 MIME 类型。
pub fn guess_mime(filename: &str) -> &'static str {
    let ext = match Path::new(filename).extension().and_then(|e| e.to_str()) {
        Some(e) => e.to_ascii_lowercase(),
        None => return "application/octet-stream",
    };

    match ext.as_str() {
        "txt" | "log" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "rar" => "application/vnd.rar",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// 若目标文件已存在，自动生成 `name (1).ext`、`name (2).ext`...
pub fn unique_path(dir: &Path, sanitized_name: &str) -> (String, PathBuf) {
    let direct = dir.join(sanitized_name);
    if !direct.exists() {
        return (sanitized_name.to_string(), direct);
    }

    let p = Path::new(sanitized_name);
    let stem = p
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(FALLBACK_FILENAME);
    let ext = p.extension().and_then(|e| e.to_str());

    let mut idx: u64 = 1;
    loop {
        let candidate_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({idx}).{e}"),
            _ => format!("{stem} ({idx})"),
        };
        let candidate_path = dir.join(&candidate_name);
        if !candidate_path.exists() {
            return (candidate_name, candidate_path);
        }
        idx += 1;
    }
}

struct StorageInner {
    messages: VecDeque<TextMessage>,
    latest_clipboard: Option<TextMessage>,
    files: Vec<(FileMeta, PathBuf)>,
}

/// 线程安全的内存索引与磁盘文件存储管理器。
///
/// 保存目录、缓存目录、大小/条数上限都可在运行时修改（界面「设置」），
/// 修改后对后续上传立即生效；已经接收的文件仍保留原路径，可正常下载与删除。
pub struct Storage {
    download_dir: RwLock<PathBuf>,
    cache_dir: RwLock<PathBuf>,
    max_messages: AtomicUsize,
    max_file_bytes: AtomicU64,
    inner: Mutex<StorageInner>,
}

impl Storage {
    pub fn new(
        download_dir: PathBuf,
        cache_dir: PathBuf,
        max_messages: usize,
        max_file_bytes: u64,
    ) -> Self {
        let _ = fs::create_dir_all(&download_dir);
        let _ = fs::create_dir_all(&cache_dir);
        Self {
            download_dir: RwLock::new(download_dir),
            cache_dir: RwLock::new(cache_dir),
            max_messages: AtomicUsize::new(max_messages),
            max_file_bytes: AtomicU64::new(max_file_bytes),
            inner: Mutex::new(StorageInner {
                messages: VecDeque::new(),
                latest_clipboard: None,
                files: Vec::new(),
            }),
        }
    }

    /// 当前接收文件保存目录
    pub fn download_dir(&self) -> PathBuf {
        self.download_dir
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// 当前缓存目录（上传临时文件放在其 `tmp` 子目录）
    pub fn cache_dir(&self) -> PathBuf {
        self.cache_dir
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes.load(Ordering::Relaxed)
    }

    pub fn max_messages(&self) -> usize {
        self.max_messages.load(Ordering::Relaxed)
    }

    /// 运行时切换保存目录；创建失败时保持原目录不变。
    pub fn set_download_dir(&self, dir: PathBuf) -> Result<(), String> {
        fs::create_dir_all(&dir).map_err(|e| format!("无法创建保存目录 {}：{e}", dir.display()))?;
        if let Ok(mut g) = self.download_dir.write() {
            *g = dir;
        }
        Ok(())
    }

    /// 运行时切换缓存目录；创建失败时保持原目录不变。
    pub fn set_cache_dir(&self, dir: PathBuf) -> Result<(), String> {
        fs::create_dir_all(dir.join("tmp"))
            .map_err(|e| format!("无法创建缓存目录 {}：{e}", dir.display()))?;
        if let Ok(mut g) = self.cache_dir.write() {
            *g = dir;
        }
        Ok(())
    }

    /// 运行时调整单文件上限。
    pub fn set_max_file_bytes(&self, bytes: u64) {
        self.max_file_bytes.store(bytes, Ordering::Relaxed);
    }

    /// 运行时调整历史消息保留条数；调小时立即裁剪最旧的消息。
    pub fn set_max_messages(&self, count: usize) {
        let count = count.max(1);
        self.max_messages.store(count, Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while inner.messages.len() > count {
            inner.messages.pop_front();
        }
        // 裁剪只从队首移除最旧消息，最新剪贴板记录不受影响；但若其被移除则回退
        if inner.latest_clipboard.is_some() {
            let still_there = inner
                .messages
                .iter()
                .any(|m| Some(&m.id) == inner.latest_clipboard.as_ref().map(|c| &c.id));
            if !still_there {
                inner.latest_clipboard = inner
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.kind == "clipboard")
                    .cloned();
            }
        }
    }

    pub fn add_message(&self, msg: TextMessage) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if msg.kind == "clipboard" {
            inner.latest_clipboard = Some(msg.clone());
        }
        let max_messages = self.max_messages.load(Ordering::Relaxed);
        if max_messages == 0 {
            return;
        }
        let is_clipboard = msg.kind == "clipboard";
        inner.messages.push_back(msg);
        while inner.messages.len() > max_messages {
            inner.messages.pop_front();
        }
        // 剪贴板消息每条最大可达 max_clipboard_bytes（默认 1MB），若长期保留 200 条会占用
        // 大量内存并拖慢前端整页重绘；这里仅保留最近 30 条剪贴板记录，文本消息不受影响。
        if is_clipboard {
            let clip_total = inner
                .messages
                .iter()
                .filter(|m| m.kind == "clipboard")
                .count();
            if clip_total > MAX_CLIPBOARD_MESSAGES {
                let mut drop_left = clip_total - MAX_CLIPBOARD_MESSAGES;
                inner.messages.retain(|m| {
                    if m.kind == "clipboard" && drop_left > 0 {
                        drop_left -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        // 总内容字节上限：长时间运行后超长文本不会无限占内存（始终至少保留最新 1 条）
        let mut total_bytes: usize = inner.messages.iter().map(|m| m.content.len()).sum();
        while total_bytes > MAX_HISTORY_BYTES && inner.messages.len() > 1 {
            if let Some(old) = inner.messages.pop_front() {
                total_bytes = total_bytes.saturating_sub(old.content.len());
                if old.kind == "clipboard" {
                    let still = inner
                        .messages
                        .iter()
                        .any(|m| Some(&m.id) == inner.latest_clipboard.as_ref().map(|c| &c.id));
                    if !still {
                        inner.latest_clipboard = inner
                            .messages
                            .iter()
                            .rev()
                            .find(|m| m.kind == "clipboard")
                            .cloned();
                    }
                }
            }
        }
    }

    pub fn list_messages(&self) -> Vec<TextMessage> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.messages.iter().cloned().collect()
    }

    pub fn get_latest_clipboard(&self) -> Option<TextMessage> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.latest_clipboard.clone()
    }

    /// 删除一条消息记录（仅内存历史，不涉及文件）。返回被删除的消息（不存在则为 None）。
    /// 若删除的是最新剪贴板记录，会同步回退到上一条剪贴板消息，避免 `/api/clipboard/current` 返回已删内容。
    pub fn delete_message(&self, id: &str) -> Option<TextMessage> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let pos = inner.messages.iter().position(|m| m.id == id)?;
        let removed = inner.messages.remove(pos)?;
        if removed.kind == "clipboard" {
            inner.latest_clipboard = inner
                .messages
                .iter()
                .rev()
                .find(|m| m.kind == "clipboard")
                .cloned();
        }
        Some(removed)
    }

    /// 清空某个会话的消息记录（仅本机内存历史）：`conv_id` 为空或 `all` 表示群聊，
    /// 否则为与某台设备的私聊。返回被清理的消息 ID 列表。
    pub fn clear_messages(&self, conv_id: &str, my_id: &str) -> Vec<String> {
        let group = conv_id.trim().is_empty() || conv_id == "all";
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut removed_ids = Vec::new();
        let mut removed_clipboard = false;
        inner.messages.retain(|m| {
            let to = m.to_id.trim();
            let in_conv = if group {
                to.is_empty() || to == "all"
            } else {
                (m.from_id == my_id && to == conv_id)
                    || (m.from_id == conv_id && to == my_id)
            };
            if in_conv {
                removed_ids.push(m.id.clone());
                if m.kind == "clipboard" {
                    removed_clipboard = true;
                }
                false
            } else {
                true
            }
        });
        if removed_clipboard {
            inner.latest_clipboard = inner
                .messages
                .iter()
                .rev()
                .find(|m| m.kind == "clipboard")
                .cloned();
        }
        removed_ids
    }

    /// 流式接收文件并写入 `.part` 临时文件，同步计算 SHA-256 校验，通过后原子重命名。
    pub fn save_stream<R: Read>(
        &self,
        original_name: &str,
        declared_len: u64,
        reader: &mut R,
        from_id: &str,
        from_name: &str,
        to_id: &str,
        expected_sha256: Option<&str>,
    ) -> Result<FileMeta, String> {
        let max_file_bytes = self.max_file_bytes();
        if declared_len > max_file_bytes {
            return Err(format!(
                "file size {declared_len} exceeds limit {max_file_bytes}"
            ));
        }

        let download_dir = self.download_dir();
        let cache_dir = self.cache_dir();
        fs::create_dir_all(&download_dir)
            .map_err(|e| format!("failed to create download dir: {e}"))?;
        // 临时文件放在缓存目录的 tmp 子目录：上传中的大文件不会出现在接收目录里，
        // 传输中断残留的 .part 也不会污染用户保存目录。
        let tmp_dir = cache_dir.join("tmp");
        fs::create_dir_all(&tmp_dir).map_err(|e| format!("failed to create cache dir: {e}"))?;

        let clean_name = sanitize_filename(original_name);
        let id = generate_id("file");
        let part_path = tmp_dir.join(format!(".{id}.part"));

        let mut file =
            File::create(&part_path).map_err(|e| format!("failed to create temp file: {e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUF_SIZE];
        let mut total_written: u64 = 0;

        loop {
            let n = match reader.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(&part_path);
                    return Err(format!("failed to read upload stream: {e}"));
                }
            };
            if n == 0 {
                break;
            }
            total_written = total_written.saturating_add(n as u64);
            if total_written > max_file_bytes {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err(format!(
                    "upload stream exceeded max file size {max_file_bytes}"
                ));
            }
            if let Err(e) = file.write_all(&buf[..n]) {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err(format!("failed to write temp file: {e}"));
            }
            hasher.update(&buf[..n]);
        }

        if let Err(e) = file.flush() {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(format!("failed to flush temp file: {e}"));
        }
        drop(file);

        let actual_sha256 = hasher.finalize_hex();
        if let Some(expected) = expected_sha256 {
            let expected_trimmed = expected.trim().to_ascii_lowercase();
            if !expected_trimmed.is_empty() && !constant_time_eq(&actual_sha256, &expected_trimmed)
            {
                let _ = fs::remove_file(&part_path);
                return Err(format!(
                    "sha256 mismatch: expected {expected_trimmed}, got {actual_sha256}"
                ));
            }
        }

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (saved_name, final_path) = unique_path(&download_dir, &clean_name);
        // 缓存目录与保存目录可能在不同磁盘：rename 失败时退回复制 + 删除临时文件
        if let Err(rename_err) = fs::rename(&part_path, &final_path) {
            if fs::copy(&part_path, &final_path).is_err() {
                let _ = fs::remove_file(&part_path);
                return Err(format!("failed to finalize file: {rename_err}"));
            }
            let _ = fs::remove_file(&part_path);
        }

        let meta = FileMeta {
            id,
            name: clean_name,
            saved_name: saved_name.clone(),
            size: total_written,
            sha256: actual_sha256,
            mime: guess_mime(&saved_name).to_string(),
            from_id: from_id.to_string(),
            from_name: from_name.to_string(),
            ts: now_secs(),
            direction: "incoming".to_string(),
            to_id: normalize_to_id(to_id),
        };

        inner.files.push((meta.clone(), final_path));
        Ok(meta)
    }

    pub fn list_files(&self) -> Vec<FileMeta> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.files.iter().map(|(m, _)| m.clone()).collect()
    }

    pub fn get_file(&self, id: &str) -> Option<(FileMeta, PathBuf)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .files
            .iter()
            .find(|(m, _)| m.id == id)
            .map(|(m, p)| (m.clone(), p.clone()))
    }

    pub fn delete_file(&self, id: &str, remove_disk: bool) -> Result<bool, String> {
        let removed_path = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let pos = inner.files.iter().position(|(m, _)| m.id == id);
            match pos {
                Some(idx) => {
                    let (_, path) = inner.files.remove(idx);
                    Some(path)
                }
                None => None,
            }
        };

        match removed_path {
            Some(path) => {
                if remove_disk && path.exists() {
                    fs::remove_file(&path).map_err(|e| {
                        format!("failed to remove file {}: {e}", path.display())
                    })?;
                }
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::sha256_hex;
    use std::io::Cursor;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "landrop_storage_test_{}_{}_{}",
            label,
            std::process::id(),
            generate_id("t")
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn has_part_files(dir: &Path) -> bool {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".part"))
    }

    fn make_msg(id: &str, kind: &str, content: &str, ts: u64) -> TextMessage {
        TextMessage {
            id: id.to_string(),
            from_id: "peer_1".to_string(),
            from_name: "Alice".to_string(),
            to_id: "all".to_string(),
            content: content.to_string(),
            kind: kind.to_string(),
            sha256: sha256_hex(content.as_bytes()),
            ts,
        }
    }

    #[test]
    fn sanitize_filename_traversal_and_illegal_chars() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(
            sanitize_filename(r"C:\Windows\System32\cmd.exe"),
            "cmd.exe"
        );
        assert_eq!(sanitize_filename("a<b>c:d\"e|f?g*h\0\n.txt"), "abcdefgh.txt");
        assert_eq!(sanitize_filename("  ...report..pdf...  "), "report.pdf");
        assert_eq!(sanitize_filename("../../../"), "unnamed_file");
        assert_eq!(sanitize_filename("   ...  "), "unnamed_file");
        assert_eq!(sanitize_filename(""), "unnamed_file");
    }

    #[test]
    fn sanitize_filename_reserved_names_and_cjk() {
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_filename("NUL.tar.gz"), "_NUL.tar.gz");
        assert_eq!(sanitize_filename("lpt9"), "_lpt9");
        assert_eq!(sanitize_filename("COM1.log"), "_COM1.log");
        assert_eq!(sanitize_filename("aux"), "_aux");
        assert_eq!(sanitize_filename("中文文档 2026.pdf"), "中文文档 2026.pdf");
        assert_eq!(sanitize_filename("路径/子目录/测试报告.docx"), "测试报告.docx");

        let long_cjk = format!("{}.txt", "中".repeat(100));
        let sanitized = sanitize_filename(&long_cjk);
        assert!(sanitized.len() <= MAX_FILENAME_BYTES);
        assert!(sanitized.ends_with(".txt"));
    }

    #[test]
    fn guess_mime_common_extensions() {
        assert_eq!(guess_mime("a.txt"), "text/plain; charset=utf-8");
        assert_eq!(guess_mime("README.MD"), "text/markdown; charset=utf-8");
        assert_eq!(guess_mime("data.json"), "application/json; charset=utf-8");
        assert_eq!(guess_mime("index.html"), "text/html; charset=utf-8");
        assert_eq!(guess_mime("style.css"), "text/css; charset=utf-8");
        assert_eq!(guess_mime("app.js"), "application/javascript; charset=utf-8");
        assert_eq!(guess_mime("pic.png"), "image/png");
        assert_eq!(guess_mime("photo.JPG"), "image/jpeg");
        assert_eq!(guess_mime("anim.gif"), "image/gif");
        assert_eq!(guess_mime("img.webp"), "image/webp");
        assert_eq!(guess_mime("vec.svg"), "image/svg+xml");
        assert_eq!(guess_mime("doc.pdf"), "application/pdf");
        assert_eq!(guess_mime("arc.zip"), "application/zip");
        assert_eq!(guess_mime("arc.7z"), "application/x-7z-compressed");
        assert_eq!(guess_mime("arc.tar"), "application/x-tar");
        assert_eq!(guess_mime("arc.gz"), "application/gzip");
        assert_eq!(guess_mime("song.mp3"), "audio/mpeg");
        assert_eq!(guess_mime("clip.mp4"), "video/mp4");
        assert_eq!(guess_mime("old.doc"), "application/msword");
        assert_eq!(
            guess_mime("new.docx"),
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        );
        assert_eq!(guess_mime("old.xls"), "application/vnd.ms-excel");
        assert_eq!(
            guess_mime("new.xlsx"),
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        );
        assert_eq!(guess_mime("unknown.bin"), "application/octet-stream");
        assert_eq!(guess_mime("noext"), "application/octet-stream");
    }

    #[test]
    fn unique_path_auto_numbering() {
        let dir = make_temp_dir("unique");

        let (name0, path0) = unique_path(&dir, "note.txt");
        assert_eq!(name0, "note.txt");
        fs::write(&path0, b"0").unwrap();

        let (name1, path1) = unique_path(&dir, "note.txt");
        assert_eq!(name1, "note (1).txt");
        fs::write(&path1, b"1").unwrap();

        let (name2, path2) = unique_path(&dir, "note.txt");
        assert_eq!(name2, "note (2).txt");
        fs::write(&path2, b"2").unwrap();

        let (noext0, noext_path0) = unique_path(&dir, "Makefile");
        assert_eq!(noext0, "Makefile");
        fs::write(&noext_path0, b"a").unwrap();

        let (noext1, _) = unique_path(&dir, "Makefile");
        assert_eq!(noext1, "Makefile (1)");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_stream_sha256_success_and_failure_cleanup() {
        let dir = make_temp_dir("stream");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 10, 1024 * 1024);
        let payload = b"hello landrop streaming payload!".to_vec();
        let digest = sha256_hex(&payload);

        let mut ok_reader = Cursor::new(payload.clone());
        let meta = storage
            .save_stream(
                "../hello.txt",
                payload.len() as u64,
                &mut ok_reader,
                "node_a",
                "PC-A",
                "",
                Some(&digest),
            )
            .unwrap();

        assert_eq!(meta.name, "hello.txt");
        assert_eq!(meta.saved_name, "hello.txt");
        assert_eq!(meta.size, payload.len() as u64);
        assert_eq!(meta.sha256, digest);
        assert_eq!(meta.direction, "incoming");
        assert_eq!(meta.mime, "text/plain; charset=utf-8");
        assert!(!has_part_files(&dir));

        let (got_meta, got_path) = storage.get_file(&meta.id).unwrap();
        assert_eq!(got_meta.id, meta.id);
        assert_eq!(fs::read(&got_path).unwrap(), payload);

        // SHA-256 校验失败应删除 .part 且不入索引
        let mut bad_reader = Cursor::new(payload.clone());
        let err = storage.save_stream(
            "bad.txt",
            payload.len() as u64,
            &mut bad_reader,
            "node_a",
            "PC-A",
            "",
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        );
        assert!(err.is_err());
        assert!(!has_part_files(&dir));
        assert_eq!(storage.list_files().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_stream_size_limit_enforcement() {
        let dir = make_temp_dir("limit");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 10, 10);

        // 声明长度超限
        let mut r1 = Cursor::new(b"12345".to_vec());
        let err1 = storage.save_stream("a.bin", 11, &mut r1, "n1", "N1", "", None);
        assert!(err1.is_err());
        assert!(!has_part_files(&dir));

        // 声明长度合法，但实际流超限
        let mut r2 = Cursor::new(b"0123456789ABCDEF".to_vec());
        let err2 = storage.save_stream("b.bin", 5, &mut r2, "n1", "N1", "", None);
        assert!(err2.is_err());
        assert!(!has_part_files(&dir));
        assert!(storage.list_files().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn messages_ring_cap_and_latest_clipboard() {
        let dir = make_temp_dir("msg");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 3, 1024);

        assert!(storage.get_latest_clipboard().is_none());

        storage.add_message(make_msg("m1", "text", "first", 1));
        storage.add_message(make_msg("m2", "clipboard", "clip1", 2));
        storage.add_message(make_msg("m3", "text", "third", 3));
        storage.add_message(make_msg("m4", "text", "fourth", 4));

        let list = storage.list_messages();
        let ids: Vec<&str> = list.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["m2", "m3", "m4"]);

        let clip = storage.get_latest_clipboard().unwrap();
        assert_eq!(clip.id, "m2");
        assert_eq!(clip.content, "clip1");

        storage.add_message(make_msg("m5", "clipboard", "clip2", 5));
        assert_eq!(storage.get_latest_clipboard().unwrap().content, "clip2");
        let list2 = storage.list_messages();
        let ids2: Vec<&str> = list2.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids2, vec!["m3", "m4", "m5"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_history_is_capped_independently_of_text_messages() {
        let dir = make_temp_dir("clipcap");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 300, 1024);
        for i in 0..40 {
            storage.add_message(make_msg(
                &format!("c{i}"),
                "clipboard",
                "copied",
                i as u64,
            ));
        }
        for i in 0..5 {
            storage.add_message(make_msg(&format!("t{i}"), "text", "hello", 100 + i as u64));
        }

        let list = storage.list_messages();
        let clips: Vec<&TextMessage> = list.iter().filter(|m| m.kind == "clipboard").collect();
        let texts = list.iter().filter(|m| m.kind == "text").count();
        assert_eq!(clips.len(), MAX_CLIPBOARD_MESSAGES);
        assert_eq!(texts, 5);
        assert_eq!(clips.first().unwrap().id, "c10");
        assert_eq!(storage.get_latest_clipboard().unwrap().id, "c39");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_file_index_and_disk() {
        let dir = make_temp_dir("delete");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 10, 1024);

        let mut r1 = Cursor::new(b"keep on disk".to_vec());
        let m1 = storage
            .save_stream("keep.txt", 12, &mut r1, "n1", "N1", "", None)
            .unwrap();
        let (_, p1) = storage.get_file(&m1.id).unwrap();

        let mut r2 = Cursor::new(b"remove disk".to_vec());
        let m2 = storage
            .save_stream("gone.txt", 11, &mut r2, "n1", "N1", "", None)
            .unwrap();
        let (_, p2) = storage.get_file(&m2.id).unwrap();

        assert!(storage.delete_file(&m1.id, false).unwrap());
        assert!(p1.exists());
        assert!(storage.get_file(&m1.id).is_none());

        assert!(storage.delete_file(&m2.id, true).unwrap());
        assert!(!p2.exists());
        assert!(storage.get_file(&m2.id).is_none());

        assert!(!storage.delete_file("nonexistent", true).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_message_returns_removed_and_falls_back_latest_clipboard() {
        let dir = make_temp_dir("delmsg");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 10, 1024);
        storage.add_message(make_msg("m1", "text", "hello", 1));
        storage.add_message(make_msg("c1", "clipboard", "first", 2));
        storage.add_message(make_msg("c2", "clipboard", "second", 3));
        assert_eq!(storage.get_latest_clipboard().unwrap().id, "c2");

        let removed = storage.delete_message("c2").expect("c2 should be removed");
        assert_eq!(removed.id, "c2");
        assert_eq!(storage.get_latest_clipboard().unwrap().id, "c1");
        assert!(storage.delete_message("missing").is_none());
        assert_eq!(storage.list_messages().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_messages_scopes_by_conversation_and_keeps_other_peers() {
        let dir = make_temp_dir("clearmsg");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 20, 1024);

        // 群聊
        storage.add_message(make_msg("g1", "text", "group hello", 1));
        // 我发给 peer_a 的私聊
        let mut sent_a = make_msg("pa1", "text", "to a", 2);
        sent_a.from_id = "me".to_string();
        sent_a.to_id = "peer_a".to_string();
        storage.add_message(sent_a);
        // peer_a 发给我的私聊
        let mut recv_a = make_msg("pa2", "clipboard", "from a", 3);
        recv_a.from_id = "peer_a".to_string();
        recv_a.to_id = "me".to_string();
        storage.add_message(recv_a);
        // peer_b 发给我的私聊不应受影响
        let mut recv_b = make_msg("pb1", "text", "from b", 4);
        recv_b.from_id = "peer_b".to_string();
        recv_b.to_id = "me".to_string();
        storage.add_message(recv_b);

        let cleared_a = storage.clear_messages("peer_a", "me");
        assert_eq!(cleared_a.len(), 2);
        assert!(cleared_a.contains(&"pa1".to_string()) && cleared_a.contains(&"pa2".to_string()));
        let ids: Vec<String> = storage.list_messages().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["g1".to_string(), "pb1".to_string()]);
        // 最新剪贴板记录被清掉后应回退为 None
        assert!(storage.get_latest_clipboard().is_none());

        let cleared_group = storage.clear_messages("all", "me");
        assert_eq!(cleared_group, vec!["g1".to_string()]);
        let ids: Vec<String> = storage.list_messages().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["pb1".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_changes_to_dirs_and_limits_take_effect() {
        let dir = make_temp_dir("runtime");
        let dl1 = dir.join("dl1");
        let dl2 = dir.join("dl2");
        let cache1 = dir.join("cache1");
        let cache2 = dir.join("cache2");
        let storage = Storage::new(dl1.clone(), cache1.clone(), 10, 1024);

        let mut r = Cursor::new(b"one".to_vec());
        let m1 = storage
            .save_stream("one.txt", 3, &mut r, "n1", "N1", "", None)
            .unwrap();
        assert!(dl1.join("one.txt").exists());
        assert!(!has_part_files(&cache1.join("tmp")));
        assert!(!has_part_files(&dl1));

        // 切换保存目录与缓存目录后，新上传落到新目录，旧文件仍可访问/删除
        storage.set_download_dir(dl2.clone()).unwrap();
        storage.set_cache_dir(cache2.clone()).unwrap();
        assert_eq!(storage.download_dir(), dl2);
        assert_eq!(storage.cache_dir(), cache2);
        let mut r2 = Cursor::new(b"two".to_vec());
        let _m2 = storage
            .save_stream("two.txt", 3, &mut r2, "n1", "N1", "", None)
            .unwrap();
        assert!(dl2.join("two.txt").exists());
        assert!(!dl1.join("two.txt").exists());
        assert!(!has_part_files(&cache2.join("tmp")));
        let (_, p1) = storage.get_file(&m1.id).unwrap();
        assert!(p1.exists());
        assert!(storage.delete_file(&m1.id, true).unwrap());
        assert!(!p1.exists());

        // 运行时收紧单文件上限：新上传被拒绝
        storage.set_max_file_bytes(2);
        assert_eq!(storage.max_file_bytes(), 2);
        let mut r3 = Cursor::new(b"three".to_vec());
        assert!(storage
            .save_stream("big.txt", 5, &mut r3, "n1", "N1", "", None)
            .is_err());

        // 运行时收紧消息条数：立即裁剪并保留最新
        for i in 0..6 {
            storage.add_message(make_msg(&format!("m{i}"), "text", "hi", i as u64));
        }
        storage.set_max_messages(2);
        let ids: Vec<String> = storage.list_messages().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["m4".to_string(), "m5".to_string()]);
        assert_eq!(storage.max_messages(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_total_bytes_is_capped_even_below_message_count_limit() {
        let dir = make_temp_dir("bytecap");
        let storage = Storage::new(dir.clone(), dir.join("cache"), 100, 1024 * 1024 * 64);
        for i in 0..12 {
            storage.add_message(make_msg(
                &format!("b{i}"),
                "text",
                &"x".repeat(1024 * 1024),
                i as u64,
            ));
        }
        let list = storage.list_messages();
        let total: usize = list.iter().map(|m| m.content.len()).sum();
        assert!(total <= MAX_HISTORY_BYTES, "total bytes {total}");
        assert!(!list.is_empty());
        assert_eq!(list.last().unwrap().id, "b11");
        let _ = fs::remove_dir_all(&dir);
    }
}
