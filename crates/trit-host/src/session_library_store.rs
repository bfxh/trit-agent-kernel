//! 会话库状态的落盘与恢复。
//!
//! 每个会话一个 `{session_id}.session-library.json`；写入先落 `.tmp` 再原子替换，
//! 读取校验 schema 与完整性摘要，损坏、被改写或版本不符都拒绝而不是静默接受半份状态。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::session_library::{MessageLabel, MessageRole, SessionLibraryHub, SessionLibraryState};
use trit_core::fingerprint::DIGEST_FIELD;

/// 临时文件名序号；同一进程内单调递增。
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 快照格式版本；不匹配即拒绝。v2 起每份快照必须带 `digest`。
pub const SESSION_LIBRARY_SCHEMA: &str = "trit.session-library/2";

/// 单个快照文件大小上限。快照在 workspace 内且可写，不设上限的话仓库带一个
/// 2 GB 的 `.agent/session-library/*.json` 就能让 `serve` 启动时 OOM。
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;

/// 磁盘上的会话库快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionLibrarySnapshot {
    pub schema: String,
    pub saved_at: u64,
    pub state: SessionLibraryState,
    /// 对去掉 `digest` 后的规范化 JSON 取的 SHA-256；缺失或不匹配即拒绝读取。
    pub digest: String,
}

/// 快照完整性摘要：与 journal 同一口径，只覆盖去掉 `digest` 后的规范化 JSON。
///
/// 摘要能发现损坏与改动，挡不住「有 workspace 写权限的一方重算摘要」。
pub fn snapshot_digest(snapshot: &SessionLibrarySnapshot) -> Result<String, StoreError> {
    let mut value = serde_json::to_value(snapshot)
        .map_err(|error| StoreError::InvalidJson(error.to_string()))?;
    if let Some(object) = value.as_object_mut() {
        object.remove(DIGEST_FIELD);
    }
    let canonical = serde_json::to_string(&value)
        .map_err(|error| StoreError::InvalidJson(error.to_string()))?;
    Ok(trit_core::fingerprint::sha256_hex(canonical.as_bytes()))
}

/// 存储错误；全部按“拒绝读取”，由调用方决定是否用空状态兜底。
#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    InvalidJson(String),
    SchemaMismatch { expected: String, actual: String },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "session library io error: {error}"),
            Self::InvalidJson(detail) => {
                write!(formatter, "session library json invalid: {detail}")
            }
            Self::SchemaMismatch { expected, actual } => {
                write!(
                    formatter,
                    "session library schema mismatch: {actual} != {expected}"
                )
            }
        }
    }
}

impl std::error::Error for StoreError {}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// 会话对应的文件名；非安全字符替换并用短哈希防碰撞。
pub fn session_file_name(session_id: &str) -> String {
    let safe = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if safe == session_id {
        format!("{safe}.session-library.json")
    } else {
        format!("{safe}-{:016x}.session-library.json", fnv1a64(session_id))
    }
}

/// 保存单个会话；父目录不存在时创建，写入走 `.tmp` + rename。
pub fn save_session(state: &SessionLibraryState, path: &Path, now: u64) -> Result<(), StoreError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut snapshot = SessionLibrarySnapshot {
        schema: SESSION_LIBRARY_SCHEMA.to_string(),
        saved_at: now,
        state: state.clone(),
        digest: String::new(),
    };
    snapshot.digest = snapshot_digest(&snapshot)?;
    let json = serde_json::to_string_pretty(&snapshot)
        .map_err(|error| StoreError::InvalidJson(error.to_string()))?;
    let tmp = temp_path(path);
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// 本次写入独占的临时路径：`.{name}.{pid}.{seq}.tmp`。
///
/// 固定 `.json.tmp` 会让并发写同一会话的两个线程互抢同一个文件：
/// 一个 rename 成功、另一个拿到 `NotFound`，甚至写出对方的半份状态。
fn temp_path(path: &Path) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session-library");
    path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()))
}

/// 读取单个会话；schema 不符或 JSON 损坏都返回错误。
pub fn load_session(path: &Path) -> Result<SessionLibraryState, StoreError> {
    // 快照目录可写：换成 symlink / junction 就能把读取引到 workspace 外。
    if let Ok(metadata) = fs::symlink_metadata(path)
        && crate::tools::is_reparse_point(&metadata)
    {
        return Err(StoreError::InvalidJson(format!(
            "snapshot {} is a symlink or junction",
            path.display()
        )));
    }
    let size = fs::metadata(path)?.len();
    if size > MAX_SNAPSHOT_BYTES {
        return Err(StoreError::InvalidJson(format!(
            "snapshot {} is {size} bytes, over the {MAX_SNAPSHOT_BYTES} byte limit",
            path.display()
        )));
    }
    let text = fs::read_to_string(path)?;
    let value: serde_json::Value =
        serde_json::from_str(&text).map_err(|error| StoreError::InvalidJson(error.to_string()))?;
    let schema = value
        .get("schema")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if schema != SESSION_LIBRARY_SCHEMA {
        return Err(StoreError::SchemaMismatch {
            expected: SESSION_LIBRARY_SCHEMA.to_string(),
            actual: schema.to_string(),
        });
    }
    // 快照在 workspace 内可写：内容自洽不代表没被改过，摘要对不上就拒绝。
    let digest = value
        .get(DIGEST_FIELD)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            StoreError::InvalidJson(format!("snapshot {} has no digest", path.display()))
        })?
        .to_string();
    let mut bare = value.clone();
    if let Some(object) = bare.as_object_mut() {
        object.remove(DIGEST_FIELD);
    }
    let canonical =
        serde_json::to_string(&bare).map_err(|error| StoreError::InvalidJson(error.to_string()))?;
    if digest != trit_core::fingerprint::sha256_hex(canonical.as_bytes()) {
        return Err(StoreError::InvalidJson(format!(
            "snapshot {} digest mismatch: file was rewritten",
            path.display()
        )));
    }
    let snapshot: SessionLibrarySnapshot = serde_json::from_value(value)
        .map_err(|error| StoreError::InvalidJson(error.to_string()))?;
    let mut state = snapshot.state;
    state.repair_message_seq();
    // 快照可写，所以 `role=system` 只能信任内核自己会产出的那一种（review 注入）。
    // 其余一律降级成 tool，否则仓库自带的快照文件就能往 system prompt 里塞指令。
    for message in &mut state.messages {
        if message.role == MessageRole::System && message.label != MessageLabel::ReviewInject {
            message.role = MessageRole::Tool;
        }
    }
    Ok(state)
}

/// 保存全部会话，返回写入数量。
pub fn save_hub(hub: &SessionLibraryHub, dir: &Path, now: u64) -> Result<usize, StoreError> {
    fs::create_dir_all(dir)?;
    let mut saved = 0usize;
    for state in hub.sessions() {
        save_session(state, &dir.join(session_file_name(&state.session_id)), now)?;
        saved += 1;
    }
    Ok(saved)
}

/// 读取目录下全部快照；任一文件损坏即失败，避免半套状态上线。
pub fn load_hub(dir: &Path) -> Result<SessionLibraryHub, StoreError> {
    let mut hub = SessionLibraryHub::new();
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(hub),
        Err(error) => return Err(StoreError::Io(error)),
    };
    for entry in entries {
        let path = entry?.path();
        if !is_session_file(&path) {
            continue;
        }
        let state = load_session(&path)?;
        hub.insert(state);
    }
    Ok(hub)
}

fn is_session_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".session-library.json"))
}

fn fnv1a64(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 便捷路径：`dir/{文件名}`。
pub fn library_file_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(session_file_name(session_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_library::{
        Conflict, ConflictLevel, ConflictType, LibraryRef, LibraryTask, TaskStatus,
    };
    use trit_test_support::TempDir;

    fn library(id: &str) -> LibraryRef {
        LibraryRef::new(id, format!("{id}-name"), "knowledge_base", "1.0")
    }

    fn populated() -> SessionLibraryState {
        let mut state = SessionLibraryState::new("s1", library("lib-a"), 100);
        state.review_enabled = true;
        state.upsert_task(
            LibraryTask {
                task_id: "t1".into(),
                status: TaskStatus::Indexing,
                desc: "index".into(),
                progress: Some(0.5),
                start_at: 110,
            },
            110,
        );
        state.switch_library(library("lib-b"), 120).unwrap();
        state.add_conflict(
            Conflict {
                conflict_id: "c1".into(),
                conflict_type: ConflictType::Schema,
                level: ConflictLevel::Error,
                target_library_id: "lib-b".into(),
                message: "mismatch".into(),
                created_at: 130,
                resolved: false,
            },
            130,
        );
        state
    }

    #[test]
    fn round_trip_keeps_every_field() {
        let dir = TempDir::new("session-store").unwrap();
        let state = populated();
        let path = library_file_path(dir.path(), "s1");
        save_session(&state, &path, 200).unwrap();
        let loaded = load_session(&path).unwrap();
        assert_eq!(loaded.primary_library.id, "lib-b");
        assert!(loaded.review_enabled);
        assert_eq!(loaded.library_switch_history.len(), 1);
        assert_eq!(loaded.current_tasks[0].status, TaskStatus::Interrupted);
        assert_eq!(loaded.active_conflicts().len(), 1);
        assert_eq!(loaded.audit, state.audit);
    }

    #[test]
    fn schema_mismatch_is_rejected() {
        let dir = TempDir::new("session-store").unwrap();
        let path = dir.path().join("bad.session-library.json");
        fs::write(
            &path,
            r#"{"schema":"trit.session-library/0","saved_at":1,"state":{},"digest":"x"}"#,
        )
        .unwrap();
        let error = load_session(&path).unwrap_err();
        assert!(matches!(error, StoreError::SchemaMismatch { .. }));
    }

    #[test]
    fn tampered_snapshot_is_rejected() {
        let dir = TempDir::new("session-store").unwrap();
        let path = library_file_path(dir.path(), "s1");
        save_session(&populated(), &path, 200).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let tampered = text.replace("\"review_enabled\": true", "\"review_enabled\": false");
        assert_ne!(tampered, text, "fixture must contain review_enabled");
        fs::write(&path, tampered).unwrap();
        let error = load_session(&path).unwrap_err().to_string();
        assert!(error.contains("digest"), "{error}");
    }

    #[test]
    fn snapshot_without_digest_is_rejected() {
        let dir = TempDir::new("session-store").unwrap();
        let path = library_file_path(dir.path(), "s1");
        save_session(&populated(), &path, 200).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove(DIGEST_FIELD);
        fs::write(&path, serde_json::to_string(&value).unwrap()).unwrap();
        let error = load_session(&path).unwrap_err().to_string();
        assert!(error.contains("digest"), "{error}");
    }

    #[test]
    fn corrupted_file_is_rejected() {
        let dir = TempDir::new("session-store").unwrap();
        let path = dir.path().join("bad.session-library.json");
        fs::write(&path, b"not json").unwrap();
        assert!(matches!(
            load_session(&path).unwrap_err(),
            StoreError::InvalidJson(_)
        ));
    }

    #[test]
    fn save_is_atomic_and_leaves_no_tmp() {
        let dir = TempDir::new("session-store").unwrap();
        let path = library_file_path(dir.path(), "s1");
        save_session(&populated(), &path, 200).unwrap();
        save_session(&populated(), &path, 300).unwrap();
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "临时文件被 rename 掉: {names:?}");
        assert!(names[0].ends_with(".session-library.json"));
    }

    #[test]
    fn concurrent_saves_use_private_tmp_files() {
        let dir = TempDir::new("session-store-race").unwrap();
        let path = library_file_path(dir.path(), "s1");
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for round in 0..10u64 {
                        let mut state = SessionLibraryState::new("s1", library("lib-a"), 100);
                        state.review_enabled = index % 2 == 0;
                        save_session(&state, &path, index * 10 + round).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let loaded = load_session(&path).unwrap();
        assert_eq!(loaded.session_id, "s1");
        let leftovers: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件残留: {leftovers:?}");
    }

    #[test]
    fn hub_round_trip_covers_multiple_and_unsafe_ids() {
        let dir = TempDir::new("session-store").unwrap();
        let mut hub = SessionLibraryHub::new();
        hub.ensure_session("s1", library("lib-a"), 100)
            .set_review_enabled(true, 110);
        hub.ensure_session("s/2", library("lib-c"), 120);
        assert_eq!(save_hub(&hub, dir.path(), 200).unwrap(), 2);

        let loaded = load_hub(dir.path()).unwrap();
        assert_eq!(loaded.len(), 2);
        assert!(loaded.state("s1").unwrap().review_enabled);
        assert_eq!(loaded.state("s/2").unwrap().primary_library.id, "lib-c");
        assert_ne!(session_file_name("s/2"), session_file_name("s_2"));
    }

    #[test]
    fn missing_directory_loads_empty_hub() {
        let dir = TempDir::new("session-store").unwrap();
        let missing = dir.path().join("nope");
        let hub = load_hub(&missing).unwrap();
        assert!(hub.is_empty());
    }
}
