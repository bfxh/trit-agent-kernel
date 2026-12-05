//! 记忆持久化（B7.9 宿主侧）。
//!
//! `MemoryStore` 本身只做内存索引与 BM25 打分（无 I/O）；这一层负责把它落盘：
//!
//! 契约：
//! - 主文件是**版本化快照** `{"schema":"trit.memory/2","revision":N,"entries":[...],"digest":"…"}`，
//!   未知 schema 版本一律 fail-closed，未知字段容忍（向前兼容读取）；
//!   `digest` 是 `revision` + `entries` 的 sha256，缺失或不符即视为被改写；
//! - 每次变更 `revision + 1`；更新 / 删除的旧值先追加到 `<path>.archive.jsonl`，
//!   归档是审计记录，只追加不重写；
//! - 主文件用同目录临时文件 + rename 原子替换，崩溃最多丢最后一次未落盘变更，
//!   不会留下半个 JSON；
//! - 变更只在内存里攒，`save()` 一次落盘：先归档、再替换主文件；主文件写失败时
//!   内存仍是新值，调用方可重试 `save()`，归档行可能重复但没有数据损失。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::AgentError;
use crate::memory::{MemoryEntry, MemoryHit, MemoryStore};

/// 主文件 schema 标识；版本变化必须改这里并写迁移说明。
pub const MEMORY_SCHEMA: &str = "trit.memory/2";

/// 默认记忆文件（相对 workspace）。
pub const MEMORY_PATH: &str = ".agent/memory/memory.json";

#[derive(Debug, Serialize, Deserialize)]
struct MemorySnapshot {
    schema: String,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    entries: Vec<MemoryEntry>,
    /// `revision` + `entries` 的 sha256；缺失或不符视为被改写。
    digest: String,
}

/// 快照摘要：覆盖 `revision` 与全部条目。
pub fn snapshot_digest(revision: u64, entries: &[MemoryEntry]) -> Result<String, AgentError> {
    let body = serde_json::to_vec(entries).map_err(|error| AgentError::Memory {
        message: format!("serialize memory entries: {error}"),
    })?;
    let mut payload = Vec::with_capacity(body.len() + 8);
    payload.extend_from_slice(&revision.to_le_bytes());
    payload.extend_from_slice(&body);
    Ok(trit_core::fingerprint::sha256_hex(&payload))
}

/// 归档行摘要：覆盖 `op` / `revision` / `at_ms` / `entry`。
fn archive_digest(
    op: &str,
    revision: u64,
    at_ms: u64,
    entry: &MemoryEntry,
) -> Result<String, AgentError> {
    let body = serde_json::to_vec(entry).map_err(|error| AgentError::Memory {
        message: format!("serialize memory entry: {error}"),
    })?;
    let mut payload = Vec::with_capacity(body.len() + op.len() + 17);
    payload.extend_from_slice(op.as_bytes());
    payload.push(0);
    payload.extend_from_slice(&revision.to_le_bytes());
    payload.extend_from_slice(&at_ms.to_le_bytes());
    payload.extend_from_slice(&body);
    Ok(trit_core::fingerprint::sha256_hex(&payload))
}

/// 归档行：`update` / `remove` 前的旧值。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ArchiveRecord {
    op: String,
    /// 变更后的全局 revision（旧值属于哪个版本之前）。
    revision: u64,
    at_ms: u64,
    entry: MemoryEntry,
    /// 其余字段的 sha256；读回时复算，不符即视为被改写。
    digest: String,
}

/// 带持久化的记忆库。
#[derive(Debug, Clone, Default)]
pub struct MemoryFile {
    path: PathBuf,
    store: MemoryStore,
    revision: u64,
    /// 尚未写入归档的旧值。
    pending: Vec<ArchiveRecord>,
}

impl MemoryFile {
    /// 打开（不存在则视为空库）；schema 不识别的文件直接失败。
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, AgentError> {
        let path = path.into();
        let mut file = Self {
            path,
            store: MemoryStore::new(),
            revision: 0,
            pending: Vec::new(),
        };
        if !file.path.exists() {
            return Ok(file);
        }
        let raw = fs::read_to_string(&file.path).map_err(|error| AgentError::Memory {
            message: format!("read {}: {error}", file.path.display()),
        })?;
        if raw.trim().is_empty() {
            return Ok(file);
        }
        let snapshot: MemorySnapshot =
            serde_json::from_str(&raw).map_err(|error| AgentError::Memory {
                message: format!("parse {}: {error}", file.path.display()),
            })?;
        if snapshot.schema != MEMORY_SCHEMA {
            return Err(AgentError::Memory {
                message: format!(
                    "memory schema {} is not {}: {}",
                    snapshot.schema,
                    MEMORY_SCHEMA,
                    file.path.display()
                ),
            });
        }
        let expected = snapshot_digest(snapshot.revision, &snapshot.entries)?;
        if snapshot.digest != expected {
            return Err(AgentError::Memory {
                message: format!(
                    "memory {} digest mismatch: file was rewritten",
                    file.path.display()
                ),
            });
        }
        file.revision = snapshot.revision;
        for entry in snapshot.entries {
            // 重复 id 视为损坏：宁可 fail-closed 也不静默丢条目。
            file.store.insert(entry)?;
        }
        Ok(file)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 归档文件路径：`memory.json` → `memory.archive.jsonl`。
    pub fn archive_path(&self) -> PathBuf {
        self.path.with_extension("archive.jsonl")
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    pub fn get(&self, id: &str) -> Option<&MemoryEntry> {
        self.store.get(id)
    }

    pub fn iter(&self) -> impl Iterator<Item = &MemoryEntry> {
        self.store.iter()
    }

    pub fn search(&self, query: &str, limit: usize, allow_secret: bool) -> Vec<MemoryHit<'_>> {
        self.store.search(query, limit, allow_secret)
    }

    /// 新增或更新一条；返回变更后的 revision。更新时旧值进入归档。
    pub fn put(&mut self, entry: MemoryEntry) -> Result<u64, AgentError> {
        let old = self.store.get(&entry.id).cloned();
        self.store.upsert(entry)?;
        self.revision += 1;
        if let Some(old) = old {
            self.pending.push(ArchiveRecord {
                op: "update".to_owned(),
                revision: self.revision,
                at_ms: now_ms(),
                entry: old,
                digest: String::new(),
            });
        }
        Ok(self.revision)
    }

    /// 删除一条；不存在返回 `None`。旧值进入归档。
    pub fn remove(&mut self, id: &str) -> Result<Option<u64>, AgentError> {
        let Some(old) = self.store.get(id).cloned() else {
            return Ok(None);
        };
        self.store.remove(id);
        self.revision += 1;
        self.pending.push(ArchiveRecord {
            op: "remove".to_owned(),
            revision: self.revision,
            at_ms: now_ms(),
            entry: old,
            digest: String::new(),
        });
        Ok(Some(self.revision))
    }

    /// 落盘：先追加归档，再原子替换主文件。
    pub fn save(&mut self) -> Result<(), AgentError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|error| AgentError::Memory {
                message: format!("create {}: {error}", parent.display()),
            })?;
        }
        if !self.pending.is_empty() {
            let archive = self.archive_path();
            // 归档路径被换成符号链接时，下面的追加写会落到链接目标上（任意文件）。
            // `memory_path_is_clean` 只逐组件复核到 memory.json，不覆盖归档文件，
            // 所以这里必须自己拒一次。
            if fs::symlink_metadata(&archive)
                .map(|metadata| crate::tools::is_reparse_point(&metadata))
                .unwrap_or(false)
            {
                return Err(AgentError::Memory {
                    message: format!("refusing symlink archive {}", archive.display()),
                });
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&archive)
                .map_err(|error| AgentError::Memory {
                    message: format!("open {}: {error}", archive.display()),
                })?;
            for record in &self.pending {
                let mut record = record.clone();
                record.digest =
                    archive_digest(&record.op, record.revision, record.at_ms, &record.entry)?;
                let line = serde_json::to_string(&record).map_err(|error| AgentError::Memory {
                    message: format!("serialize archive: {error}"),
                })?;
                writeln!(file, "{line}").map_err(|error| AgentError::Memory {
                    message: format!("write {}: {error}", archive.display()),
                })?;
            }
            file.flush().map_err(|error| AgentError::Memory {
                message: format!("flush {}: {error}", archive.display()),
            })?;
            self.pending.clear();
        }

        let entries: Vec<MemoryEntry> = self.store.iter().cloned().collect();
        let digest = snapshot_digest(self.revision, &entries)?;
        let snapshot = MemorySnapshot {
            schema: MEMORY_SCHEMA.to_owned(),
            revision: self.revision,
            entries,
            digest,
        };
        let body = serde_json::to_string_pretty(&snapshot).map_err(|error| AgentError::Memory {
            message: format!("serialize memory: {error}"),
        })?;
        let tmp = self
            .path
            .with_extension(format!("tmp-{}-{}", std::process::id(), now_ms()));
        // create_new：预置成符号链接的同名中转文件不能被当成写入目标。
        {
            use std::io::Write as _;
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|error| AgentError::Memory {
                    message: format!("create {}: {error}", tmp.display()),
                })?;
            file.write_all(body.as_bytes())
                .map_err(|error| AgentError::Memory {
                    message: format!("write {}: {error}", tmp.display()),
                })?;
        }
        if let Err(error) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(AgentError::Memory {
                message: format!(
                    "replace {} (tmp {}): {error}",
                    self.path.display(),
                    tmp.display()
                ),
            });
        }
        Ok(())
    }

    /// 归档行数（只读；文件不存在视为 0）。
    pub fn archive_len(&self) -> Result<usize, AgentError> {
        let archive = self.archive_path();
        if !archive.exists() {
            return Ok(0);
        }
        let raw = fs::read_to_string(&archive).map_err(|error| AgentError::Memory {
            message: format!("read {}: {error}", archive.display()),
        })?;
        let mut count = 0usize;
        for line in raw.lines().filter(|line| !line.trim().is_empty()) {
            let record: ArchiveRecord =
                serde_json::from_str(line).map_err(|error| AgentError::Memory {
                    message: format!("parse archive {}: {error}", archive.display()),
                })?;
            let expected =
                archive_digest(&record.op, record.revision, record.at_ms, &record.entry)?;
            if record.digest != expected {
                return Err(AgentError::Memory {
                    message: format!(
                        "archive {} digest mismatch: file was rewritten",
                        archive.display()
                    ),
                });
            }
            count += 1;
        }
        Ok(count)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_layers::Sensitivity;

    fn entry(id: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.to_owned(),
            text: text.to_owned(),
            tags: Vec::new(),
            sensitivity: Sensitivity::Public,
        }
    }

    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "trit-memory-{tag}-{}-{}.json",
            std::process::id(),
            now_ms()
        ))
    }

    #[test]
    fn round_trips_entries_and_revision() {
        let path = temp_path("roundtrip");
        let mut file = MemoryFile::load(&path).unwrap();
        assert!(file.is_empty());
        file.put(entry("a", "cargo test 通过")).unwrap();
        file.put(entry("b", "deploy 到 staging")).unwrap();
        assert_eq!(file.revision(), 2);
        file.save().unwrap();

        let reloaded = MemoryFile::load(&path).unwrap();
        assert_eq!(reloaded.revision(), 2);
        assert_eq!(reloaded.len(), 2);
        assert_eq!(reloaded.get("a").unwrap().text, "cargo test 通过");
        assert_eq!(reloaded.get("b").unwrap().text, "deploy 到 staging");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn update_archives_the_old_value() {
        let path = temp_path("update");
        let mut file = MemoryFile::load(&path).unwrap();
        file.put(entry("a", "v1")).unwrap();
        file.put(entry("a", "v2")).unwrap();
        file.save().unwrap();

        let reloaded = MemoryFile::load(&path).unwrap();
        assert_eq!(reloaded.get("a").unwrap().text, "v2");
        assert_eq!(reloaded.revision(), 2);
        assert_eq!(reloaded.archive_len().unwrap(), 1);
        let archive = fs::read_to_string(reloaded.archive_path()).unwrap();
        assert!(archive.contains("\"op\":\"update\""), "{archive}");
        assert!(archive.contains("\"text\":\"v1\""), "{archive}");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(reloaded.archive_path());
    }

    #[test]
    fn remove_archives_and_is_idempotent() {
        let path = temp_path("remove");
        let mut file = MemoryFile::load(&path).unwrap();
        file.put(entry("a", "keep")).unwrap();
        assert!(file.remove("a").unwrap().is_some());
        assert!(file.remove("a").unwrap().is_none());
        file.save().unwrap();

        let reloaded = MemoryFile::load(&path).unwrap();
        assert!(reloaded.is_empty());
        assert_eq!(reloaded.revision(), 2);
        assert_eq!(reloaded.archive_len().unwrap(), 1);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(reloaded.archive_path());
    }

    #[test]
    fn unknown_schema_fails_closed_but_unknown_fields_are_tolerated() {
        let path = temp_path("schema");
        fs::write(
            &path,
            r#"{"schema":"trit.memory/9","revision":1,"entries":[],"digest":"x"}"#,
        )
        .unwrap();
        let error = MemoryFile::load(&path).unwrap_err();
        assert!(error.to_string().contains("trit.memory/9"), "{error}");
        let _ = fs::remove_file(&path);

        let entries = vec![MemoryEntry {
            id: "a".to_owned(),
            text: "t".to_owned(),
            tags: Vec::new(),
            sensitivity: Sensitivity::Secret,
        }];
        let digest = snapshot_digest(3, &entries).unwrap();
        let mut body = serde_json::json!({
            "schema": MEMORY_SCHEMA,
            "revision": 3,
            "entries": entries,
            "digest": digest,
        });
        body["unknown_future_field"] = serde_json::json!(true);
        body["entries"][0]["custom"] = serde_json::json!(1);
        fs::write(&path, body.to_string()).unwrap();
        let file = MemoryFile::load(&path).unwrap();
        assert_eq!(file.revision(), 3);
        assert_eq!(file.len(), 1);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn save_leaves_no_tmp_file_behind() {
        let path = temp_path("tmpclean");
        let mut file = MemoryFile::load(&path).unwrap();
        file.put(entry("a", "x")).unwrap();
        file.save().unwrap();
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("trit-memory-tmpclean")
            })
            .map(|entry| entry.path())
            .collect();
        assert_eq!(leftovers.len(), 1, "只应留下主文件: {leftovers:?}");
        assert_eq!(leftovers[0], path);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn search_respects_secret_boundary_and_persists_it() {
        let path = temp_path("secret");
        let mut file = MemoryFile::load(&path).unwrap();
        let mut secret = entry("s", "prod token abc123");
        secret.sensitivity = Sensitivity::Secret;
        file.put(secret).unwrap();
        file.put(entry("p", "prod token rotation")).unwrap();
        file.save().unwrap();

        let reloaded = MemoryFile::load(&path).unwrap();
        let hits = reloaded.search("prod token", 5, false);
        assert_eq!(hits.len(), 1, "Secret 默认不参与检索");
        assert_eq!(hits[0].entry.id, "p");
        let hits = reloaded.search("prod token", 5, true);
        assert_eq!(hits.len(), 2);
        let _ = fs::remove_file(&path);
    }
}
