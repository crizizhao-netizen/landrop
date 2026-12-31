//! 文件传输进度跟踪：发送 / 接收的已传字节、文件总量、实时速度与状态。
//!
//! - 传输过程中通过 SSE `transfer` 事件推送给本机界面（按固定间隔节流，避免高频刷屏）；
//! - `GET /api/transfers` 返回当前快照，页面刷新 / 断线重连后能恢复进行中的进度；
//! - [`ProgressReader`] 包装任意 `Read`，每读到一块数据就推进度，供接收端
//!   （简洁版中继上传、纯享版加密帧）复用，无需改动存储层。

use crate::protocol::{json_escape, SseEvent};
use crate::server::EventHub;

use std::collections::HashMap;
use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 进度事件最小推送间隔：约 8 帧/秒，界面流畅且不增加 SSE 与前端渲染压力
const EMIT_INTERVAL: Duration = Duration::from_millis(120);
/// 速度采样最小间隔（间隔太短瞬时速度抖动大）
const SAMPLE_INTERVAL: Duration = Duration::from_millis(60);
/// 已结束条目的保留时间：完成 3 秒、失败 8 秒，便于界面收尾提示与快照查询
const KEEP_DONE: Duration = Duration::from_secs(3);
const KEEP_FAILED: Duration = Duration::from_secs(8);

/// 传输方向
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Send,
    Receive,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::Send => "send",
            Direction::Receive => "receive",
        }
    }
}

struct Entry {
    seq: u64,
    id: String,
    file_id: String,
    direction: Direction,
    name: String,
    total: u64,
    done: u64,
    speed: f64,
    status: &'static str,
    peer_id: String,
    peer_name: String,
    error: String,
    started: Instant,
    last_emit: Instant,
    sample_at: Instant,
    sample_done: u64,
    finished_at: Option<Instant>,
}

impl Entry {
    fn to_json(&self) -> String {
        format!(
            "{{\"id\":{},\"file_id\":{},\"direction\":{},\"name\":{},\"total\":{},\"done\":{},\"speed\":{},\"status\":{},\"peer_id\":{},\"peer_name\":{},\"error\":{}}}",
            json_escape(&self.id),
            json_escape(&self.file_id),
            json_escape(self.direction.as_str()),
            json_escape(&self.name),
            self.total,
            self.done,
            self.speed.round() as u64,
            json_escape(self.status),
            json_escape(&self.peer_id),
            json_escape(&self.peer_name),
            json_escape(&self.error),
        )
    }
}

struct Inner {
    items: HashMap<String, Entry>,
}

/// 传输进度跟踪器（进程内共享，线程安全）
pub struct TransferTracker {
    events: Arc<EventHub>,
    inner: Mutex<Inner>,
    seq: AtomicU64,
}

impl TransferTracker {
    pub fn new(events: Arc<EventHub>) -> Self {
        Self {
            events,
            inner: Mutex::new(Inner {
                items: HashMap::new(),
            }),
            seq: AtomicU64::new(1),
        }
    }

    fn prune(inner: &mut Inner, now: Instant) {
        inner.items.retain(|_, e| match e.finished_at {
            None => true,
            Some(t) => {
                let keep = if e.status == "failed" {
                    KEEP_FAILED
                } else {
                    KEEP_DONE
                };
                now.duration_since(t) < keep
            }
        });
    }

    /// 开始一次传输，返回传输 ID，并立即推送首帧（`status = "transferring"`）。
    pub fn begin(
        &self,
        direction: Direction,
        name: &str,
        total: u64,
        peer_id: &str,
        peer_name: &str,
        file_id: &str,
    ) -> String {
        let now = Instant::now();
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let id = format!("tr{seq}_{}", now_epoch_millis());
        let entry = Entry {
            seq,
            id: id.clone(),
            file_id: file_id.to_string(),
            direction,
            name: name.to_string(),
            total,
            done: 0,
            speed: 0.0,
            status: "transferring",
            peer_id: peer_id.to_string(),
            peer_name: peer_name.to_string(),
            error: String::new(),
            started: now,
            last_emit: now - EMIT_INTERVAL,
            sample_at: now,
            sample_done: 0,
            finished_at: None,
        };
        let json = entry.to_json();
        if let Ok(mut inner) = self.inner.lock() {
            Self::prune(&mut inner, now);
            inner.items.insert(id.clone(), entry);
        }
        self.events.publish(SseEvent::new("transfer", json));
        id
    }

    /// 推进已传字节数；按节流间隔推送速度与进度事件。
    pub fn advance(&self, id: &str, done: u64) {
        if id.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut out: Option<String> = None;
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(e) = inner.items.get_mut(id) {
                if e.status != "transferring" {
                    return;
                }
                let clamped = if e.total > 0 {
                    done.min(e.total)
                } else {
                    done
                };
                if clamped > e.done {
                    e.done = clamped;
                }
                let dt = now.duration_since(e.sample_at);
                if dt >= SAMPLE_INTERVAL {
                    let delta = e.done.saturating_sub(e.sample_done) as f64;
                    let inst = delta / dt.as_secs_f64().max(0.001);
                    e.speed = if e.speed <= 0.0 {
                        inst
                    } else {
                        e.speed * 0.65 + inst * 0.35
                    };
                    e.sample_at = now;
                    e.sample_done = e.done;
                }
                if now.duration_since(e.last_emit) >= EMIT_INTERVAL {
                    e.last_emit = now;
                    out = Some(e.to_json());
                }
            }
        }
        if let Some(json) = out {
            self.events.publish(SseEvent::new("transfer", json));
        }
    }

    /// 标记传输完成；`file_id` 非空时回填文件记录 ID（接收方落盘后拿到）。
    pub fn finish(&self, id: &str, file_id: &str) {
        if id.is_empty() {
            return;
        }
        self.end(id, file_id, "done", "");
    }

    /// 标记传输失败并记录原因。
    pub fn fail(&self, id: &str, error: &str) {
        if id.is_empty() {
            return;
        }
        self.end(id, "", "failed", error);
    }

    fn end(&self, id: &str, file_id: &str, status: &'static str, error: &str) {
        let now = Instant::now();
        let mut out: Option<String> = None;
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(e) = inner.items.get_mut(id) {
                if e.status != "transferring" {
                    return;
                }
                if status == "done" {
                    if e.total > 0 {
                        e.done = e.total;
                    }
                    // 完成时的 speed 统一为全程平均速度，便于界面显示「已完成 · 5.0 MB · 3.2 MB/s」
                    let secs = now.duration_since(e.started).as_secs_f64();
                    if e.total > 0 && secs > 0.0005 {
                        e.speed = e.total as f64 / secs;
                    }
                } else {
                    e.error = error.to_string();
                }
                if !file_id.is_empty() {
                    e.file_id = file_id.to_string();
                }
                e.status = status;
                e.finished_at = Some(now);
                e.last_emit = now;
                out = Some(e.to_json());
            }
        }
        if let Some(json) = out {
            self.events.publish(SseEvent::new("transfer", json));
        }
    }

    /// 当前传输快照（含进行中与刚结束的条目），按开始顺序排列。
    pub fn snapshot(&self) -> Vec<String> {
        let now = Instant::now();
        let mut entries: Vec<(u64, String)> = Vec::new();
        if let Ok(mut inner) = self.inner.lock() {
            Self::prune(&mut inner, now);
            for e in inner.items.values() {
                entries.push((e.seq, e.to_json()));
            }
        }
        entries.sort_by_key(|(seq, _)| *seq);
        entries.into_iter().map(|(_, json)| json).collect()
    }
}

/// 包装一个 `Read`，每读到一块数据就推进对应传输的已传字节数。
/// 未传入传输信息时只透传数据，不做任何额外工作。
pub struct ProgressReader<R> {
    inner: R,
    progress: Option<(Arc<TransferTracker>, String)>,
    done: u64,
}

impl<R: Read> ProgressReader<R> {
    pub fn new(inner: R, progress: Option<(Arc<TransferTracker>, String)>) -> Self {
        Self {
            inner,
            progress,
            done: 0,
        }
    }

    /// 已读取的字节总数
    pub fn done(&self) -> u64 {
        self.done
    }

    /// 取出被包装的 reader
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.done = self.done.saturating_add(n as u64);
            if let Some((tracker, id)) = &self.progress {
                tracker.advance(id, self.done);
            }
        }
        Ok(n)
    }
}

fn now_epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_publishes_and_snapshots_status_transitions() {
        let hub = Arc::new(EventHub::new());
        let rx = hub.subscribe();
        let tracker = TransferTracker::new(Arc::clone(&hub));

        let send_id = tracker.begin(Direction::Send, "报告.pdf", 1000, "peer-a", "对端A", "file-1");
        let first = rx.try_recv().expect("begin should publish immediately");
        assert_eq!(first.event, "transfer");
        assert!(first.data.contains("\"status\":\"transferring\""));
        assert!(first.data.contains("\"total\":1000"));
        assert!(first.data.contains("\"direction\":\"send\""));
        assert!(first.data.contains("\"peer_name\":\"对端A\""));

        tracker.advance(&send_id, 400);
        tracker.finish(&send_id, "file-1");

        let receive_id = tracker.begin(Direction::Receive, "b.bin", 10, "peer-b", "对端B", "");
        tracker.fail(&receive_id, "磁盘已满");

        let snap = tracker.snapshot();
        assert_eq!(snap.len(), 2);
        assert!(snap[0].contains("\"status\":\"done\""), "snap: {}", snap[0]);
        assert!(snap[0].contains("\"done\":1000"));
        assert!(snap[0].contains("\"file_id\":\"file-1\""));
        assert!(snap[1].contains("\"status\":\"failed\""), "snap: {}", snap[1]);
        assert!(snap[1].contains("磁盘已满"));

        // 最终状态应已通过 SSE 推送
        let mut saw_done = false;
        let mut saw_failed = false;
        while let Ok(ev) = rx.try_recv() {
            if ev.data.contains("\"status\":\"done\"") {
                saw_done = true;
            }
            if ev.data.contains("\"status\":\"failed\"") {
                saw_failed = true;
            }
        }
        assert!(saw_done, "应推送 done 事件");
        assert!(saw_failed, "应推送 failed 事件");
    }

    #[test]
    fn progress_reader_counts_bytes_and_finishes_transfer() {
        let hub = Arc::new(EventHub::new());
        let tracker = Arc::new(TransferTracker::new(hub));
        let id = tracker.begin(Direction::Receive, "x.txt", 6, "p", "P", "");
        let data = b"abcdef";
        let mut reader = ProgressReader::new(&data[..], Some((Arc::clone(&tracker), id.clone())));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
        assert_eq!(reader.done(), 6);
        tracker.finish(&id, "f1");
        let snap = tracker.snapshot();
        assert!(snap[0].contains("\"done\":6"), "snap: {}", snap[0]);
        assert!(snap[0].contains("\"status\":\"done\""));
    }

    #[test]
    fn untracked_progress_reader_is_a_passthrough() {
        let data = b"hello";
        let mut reader = ProgressReader::new(&data[..], None);
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"hello");
        assert_eq!(reader.done(), 5);
        // 内层是 &[u8]，读完后其游标已到末尾
        assert!(reader.into_inner().is_empty());
    }
}
