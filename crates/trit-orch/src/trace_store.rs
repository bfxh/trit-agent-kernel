//! 轨迹事件的 JSONL 持久化，以及旧 `TraceStep` 到事件流的迁移。

use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use trit_schedule::checkpoint::{CheckpointLock, lock_dir};

use crate::trace::{RedactionPolicy, TraceEvent, TraceEventKind, TraceLog, TracePayload};
use crate::{Error, TraceStep};

/// 轨迹文件读取上限；超过按损坏处理，避免一个巨大 JSONL 把内存吃光。
const MAX_TRACE_BYTES: u64 = 512 * 1024 * 1024;

/// 一行一个 `TraceEvent` 的追加式存储。
///
/// 同一文件的并发读写由 `<trace>.lock` 目录锁串行化：`append` / `load` /
/// `rewrite` 都会先抢锁（5 秒超时），锁实现复用 `trit-schedule` 的目录抢占 +
/// owner 记录 + 陈旧恢复。
///
/// 锁只覆盖**本机多进程**：共享目录上其它主机的锁按 `owner.host` 视为占有，
/// 不做自动回收（pid 跨主机无意义）；跨主机协调请使用 `remote-ledger` /
/// `ClaimStore` 的租约，残留锁目录需人工清理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEventStore {
    path: PathBuf,
}

impl TraceEventStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 跨进程锁目录：与 trace 文件同目录的 `.lock`。
    fn lock_path(&self) -> PathBuf {
        self.path.with_extension("lock")
    }

    /// 抢锁失败分两类：锁被别的进程占着（等满 5 秒仍被占）报 `TraceLockBusy`，
    /// 抢锁过程本身撞上文件系统故障报 `TraceLock`。两者之前都塌成 `TraceIo`，
    /// 读日志分不出"有人占着"和"磁盘/权限坏了"。
    fn lock(&self) -> Result<CheckpointLock, Error> {
        lock_dir(&self.lock_path(), Duration::from_secs(5)).map_err(|error| {
            let path = self.lock_path().display().to_string();
            let message = error.to_string();
            match error {
                trit_schedule::checkpoint::CheckpointError::LockBusy => {
                    Error::TraceLockBusy { path, message }
                }
                _ => Error::TraceLock { path, message },
            }
        })
    }

    pub fn append(&self, event: &TraceEvent) -> Result<(), Error> {
        if event.schema != TraceEvent::CURRENT_SCHEMA {
            return Err(Error::TraceSchema {
                found: event.schema,
                expected: TraceEvent::CURRENT_SCHEMA,
            });
        }
        let _lock = self.lock()?;
        // 追加前先读链尾：哈希链按**落盘顺序**串，载入时才能逐行复核。
        let mut sealed = event.clone();
        sealed.seal(&self.tail_payload_hash()?)?;
        let line = serde_json::to_string(&sealed).map_err(|error| Error::TraceParse {
            path: self.path.display().to_string(),
            line: 0,
            message: error.to_string(),
        })?;
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| self.io(error))?;
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| self.io(error))?;
        writeln!(file, "{line}").map_err(|error| self.io(error))?;
        // 审计事件按“写成功即可见”处理：每次追加都同步到存储。
        file.sync_data().map_err(|error| self.io(error))
    }

    /// 文件里最后一条事件的 `payload_hash`；空文件/缺文件返回空串（创世）。
    fn tail_payload_hash(&self) -> Result<String, Error> {
        let mut file = match fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(String::new()),
            Err(error) => return Err(self.io(error)),
        };
        let len = file
            .seek(SeekFrom::End(0))
            .map_err(|error| self.io(error))?;
        let mut window: Vec<u8> = Vec::new();
        let mut cursor = len;
        let mut chunk = 64 * 1024u64;
        while cursor > 0 {
            let read = chunk.min(cursor);
            cursor -= read;
            file.seek(SeekFrom::Start(cursor))
                .map_err(|error| self.io(error))?;
            let mut buffer = vec![0u8; read as usize];
            file.read_exact(&mut buffer)
                .map_err(|error| self.io(error))?;
            buffer.extend_from_slice(&window);
            window = buffer;
            let text = String::from_utf8_lossy(&window);
            let trimmed = text.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                continue;
            }
            // 窗口左边界不是文件开头时，首行可能只是半截：必须落在换行之后。
            let line = match trimmed.rsplit_once('\n') {
                Some((_, tail)) => tail,
                None if cursor == 0 => trimmed,
                None => {
                    chunk = chunk.saturating_mul(2);
                    continue;
                }
            };
            let event: TraceEvent =
                serde_json::from_str(line.trim_end_matches('\r')).map_err(|error| {
                    Error::TraceParse {
                        path: self.path.display().to_string(),
                        line: 0,
                        message: format!("链尾事件解析失败：{error}"),
                    }
                })?;
            return Ok(event.payload_hash);
        }
        Ok(String::new())
    }

    pub fn load(&self) -> Result<Vec<TraceEvent>, Error> {
        let _lock = self.lock()?;
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> Result<Vec<TraceEvent>, Error> {
        if fs::metadata(&self.path).is_ok_and(|metadata| metadata.len() > MAX_TRACE_BYTES) {
            return Err(self.io(std::io::Error::other(format!(
                "trace file exceeds {MAX_TRACE_BYTES} bytes"
            ))));
        }
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(self.io(error)),
        };
        let mut events = Vec::new();
        let mut prev_hash = String::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let event: TraceEvent =
                serde_json::from_str(line).map_err(|error| Error::TraceParse {
                    path: self.path.display().to_string(),
                    line: index + 1,
                    message: error.to_string(),
                })?;
            if event.schema != TraceEvent::CURRENT_SCHEMA {
                return Err(Error::TraceSchema {
                    found: event.schema,
                    expected: TraceEvent::CURRENT_SCHEMA,
                });
            }
            // 哈希链必须逐行复核：载荷摘要对不上说明事件被改过，
            // prev_hash 对不上说明中间被插过/删过一行。
            event.verify_payload().map_err(|error| match error {
                Error::TraceMismatch { .. } => Error::TraceParse {
                    path: self.path.display().to_string(),
                    line: index + 1,
                    message: format!("第 {} 行载荷摘要与内容不一致", index + 1),
                },
                other => other,
            })?;
            if event.prev_hash != prev_hash {
                return Err(Error::TraceParse {
                    path: self.path.display().to_string(),
                    line: index + 1,
                    message: format!("第 {} 行哈希链断裂：prev_hash 与上一行摘要不符", index + 1),
                });
            }
            prev_hash = event.payload_hash.clone();
            events.push(event);
        }
        Ok(events)
    }

    /// 读出指定 trace 的事件并重建成 `TraceLog`；乱序文件由 `TraceLog` 按 seq 归位。
    pub fn load_log(&self, trace_id: &str) -> Result<TraceLog, Error> {
        let mut log = TraceLog::new(trace_id);
        for event in self.load()? {
            if event.trace_id == trace_id {
                log.append(event)?;
            }
        }
        Ok(log)
    }

    /// 把旧 `TraceStep` 迁移成四条完整状态事件并追加。
    pub fn append_step(
        &self,
        trace_id: &str,
        base_seq: u64,
        step: &TraceStep,
        observed_at: u64,
    ) -> Result<(), Error> {
        for event in events_from_step(trace_id, base_seq, step, observed_at) {
            self.append(&event)?;
        }
        Ok(())
    }

    /// 对 `observed_at < cutoff` 且仍有载荷的事件应用脱敏策略；事件本身全部保留。
    pub fn redact_before(&self, cutoff: u64, policy: &RedactionPolicy) -> Result<usize, Error> {
        self.rewrite(|event| {
            if event.observed_at < cutoff && event.payload.is_some() {
                event.redacted_with(policy).map(Some)
            } else {
                Ok(None)
            }
        })
    }

    /// 丢弃 `observed_at < cutoff` 的旧载荷，保留事件骨架与 payload 哈希。
    pub fn compact_before(&self, cutoff: u64) -> Result<usize, Error> {
        self.rewrite(|event| {
            if event.observed_at < cutoff && event.payload.is_some() {
                event.redacted().map(Some)
            } else {
                Ok(None)
            }
        })
    }

    fn rewrite(
        &self,
        transform: impl Fn(&TraceEvent) -> Result<Option<TraceEvent>, Error>,
    ) -> Result<usize, Error> {
        // 重写与 append 共用同一把跨进程锁：否则 load 后的 rename 会吞掉并发 append。
        let _lock = self.lock()?;
        let events = self.load_unlocked()?;
        let mut rewritten = Vec::with_capacity(events.len());
        let mut changed = 0;
        for event in events {
            match transform(&event)? {
                Some(next) => {
                    changed += 1;
                    rewritten.push(next);
                }
                None => rewritten.push(event),
            }
        }
        if changed > 0 {
            self.write_all(&rewritten)?;
        }
        Ok(changed)
    }

    fn write_all(&self, events: &[TraceEvent]) -> Result<(), Error> {
        static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let temporary = self
            .path
            .with_extension(format!("tmp-{}-{seq}", std::process::id()));
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| self.io(error))?;
        }
        {
            // create_new 拒绝已存在的临时文件（包括被预置成符号链接的情况）。
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .map_err(|error| self.io(error))?;
            // 整份重写必须重新串链：脱敏/压缩改了载荷，prev_hash 也要跟着前移。
            let mut prev_hash = String::new();
            for event in events {
                let mut sealed = event.clone();
                sealed.seal(&prev_hash)?;
                prev_hash = sealed.payload_hash.clone();
                let line = serde_json::to_string(&sealed).map_err(|error| Error::TraceParse {
                    path: self.path.display().to_string(),
                    line: 0,
                    message: error.to_string(),
                })?;
                writeln!(file, "{line}").map_err(|error| self.io(error))?;
            }
            file.sync_data().map_err(|error| self.io(error))?;
        }
        if self.path.is_dir() {
            let _ = fs::remove_file(&temporary);
            return Err(self.io(std::io::Error::other("trace path is a directory")));
        }
        match fs::rename(&temporary, &self.path) {
            Ok(()) => Ok(()),
            Err(_first) => {
                // N-C4：Windows 上目标已存在时 rename 会失败。不能先删目标再换：
                // 第二次 rename 一旦失败，原件和临时件会一起消失，load() 还会把
                // NotFound 当空账本。先备份，失败再把备份换回来。
                let backup = self
                    .path
                    .with_extension(format!("bak-{}-{seq}", std::process::id()));
                if let Err(error) = fs::rename(&self.path, &backup) {
                    let _ = fs::remove_file(&temporary);
                    return Err(self.io(error));
                }
                if let Err(error) = fs::rename(&temporary, &self.path) {
                    let _ = fs::rename(&backup, &self.path);
                    let _ = fs::remove_file(&temporary);
                    return Err(self.io(error));
                }
                let _ = fs::remove_file(&backup);
                Ok(())
            }
        }
    }

    fn io(&self, error: std::io::Error) -> Error {
        Error::TraceIo {
            path: self.path.display().to_string(),
            message: error.to_string(),
        }
    }
}

/// 旧 `TraceStep` 的迁移路径：拆成 plan / snapshot / limits / ledger 四条事件。
pub fn events_from_step(
    trace_id: &str,
    base_seq: u64,
    step: &TraceStep,
    observed_at: u64,
) -> Vec<TraceEvent> {
    let correlation = format!("legacy-step:{}", step.revision);
    vec![
        TraceEvent::new(
            trace_id,
            base_seq,
            TraceEventKind::PlanPatched,
            correlation.as_str(),
            observed_at,
        )
        .with_payload(TracePayload::Plan {
            revision: step.revision,
            tasks: step.tasks.clone(),
        }),
        TraceEvent::new(
            trace_id,
            base_seq.saturating_add(1),
            TraceEventKind::SnapshotCaptured,
            correlation.as_str(),
            observed_at,
        )
        .with_payload(TracePayload::Snapshot {
            snapshot: step.snapshot.clone(),
        }),
        TraceEvent::new(
            trace_id,
            base_seq.saturating_add(2),
            TraceEventKind::LimitsCaptured,
            correlation.as_str(),
            observed_at,
        )
        .with_payload(TracePayload::Limits {
            limits: step.limits.clone(),
        }),
        TraceEvent::new(
            trace_id,
            base_seq.saturating_add(3),
            TraceEventKind::LedgerCaptured,
            correlation.as_str(),
            observed_at,
        )
        .with_payload(TracePayload::Ledger {
            ledger: step.ledger.clone(),
        }),
    ]
}
