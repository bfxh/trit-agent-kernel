//! 会话扫描：只读目录，产出会话清单、任务与链接。
//!
//! 这是多会话调度的第一步：不启动模型、不写文件，只解析会话 JSONL 与同名 `.meta`，
//! 供上层建立会话链接、任务分配与恢复入口。扫描器容忍坏行与未知格式：
//! 坏行计入 `corrupt_lines`，未知格式仍保留路径/meta，不阻断整次扫描。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::AgentError;
use crate::session::{SessionEvent, SessionRecord};
use crate::session_migration::SessionRole;

pub const SESSION_SCAN_SCHEMA: u32 = 1;

/// 单个会话的扫描原料与结果：文件序号、绝对路径、大小、mtime、解析结果。
///
/// 并行分段时每段产出同形状的向量，最后按序号归位，保证报告顺序确定。
type ScannedSession = (usize, PathBuf, u64, u64, Result<SessionEntry, String>);

/// 单文件读取上限；超过时只报 warning，不把整个文件读进内存。
const MAX_SESSION_BYTES: u64 = 32 * 1024 * 1024;
/// 扫描缓存上限；超过时忽略缓存并回退全量扫描。
const MAX_CACHE_BYTES: u64 = 8 * 1024 * 1024;
/// 会话 meta 上限；meta 只承载 id/parent/model 等小字段。
const MAX_META_BYTES: u64 = 1024 * 1024;
/// `<session>.jsonl.meta` sidecar 的当前布局版本。
///
/// 缺省视为 1，兼容早期只写 `project`/`id` 的文件；未来版本 fail-closed，
/// 只保留路径，不猜测字段语义。
pub const SESSION_META_SCHEMA: u32 = 1;
/// 会话目录递归深度；`projects/<name>/sessions` 通常两层。
const SESSION_SCAN_MAX_DEPTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionScanReport {
    pub schema: u32,
    pub root: String,
    /// 全部扫描根；单根时与 `root` 相同。
    #[serde(default)]
    pub roots: Vec<String>,
    pub scanned: usize,
    pub sessions: Vec<SessionEntry>,
    pub links: Vec<SessionLink>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub path: String,
    pub session_id: String,
    #[serde(default)]
    pub project: Option<String>,
    pub role: SessionRole,
    pub format: SessionFormat,
    #[serde(default)]
    pub meta: Option<SessionMeta>,
    pub bytes: u64,
    pub modified_ms: u64,
    pub records: usize,
    pub corrupt_lines: usize,
    pub tasks: Vec<SessionTask>,
    /// 最后一个 turn 未收到 `TurnFinished`。
    pub open_turn: bool,
    pub in_doubt: usize,
    #[serde(default)]
    pub last_gate: Option<SessionGate>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTask {
    pub index: usize,
    pub task: String,
    pub objective: String,
    pub steps: usize,
    pub complete: bool,
    pub finished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// sidecar 布局版本；缺省为 1。
    #[serde(default = "default_meta_schema")]
    pub schema: u32,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub role: Option<SessionRole>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub turns: Option<u64>,
    #[serde(default)]
    pub preview: Option<String>,
    pub finished: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGate {
    pub status: String,
    pub exit: i32,
    pub passed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionFormat {
    /// 至少有一条可解析的 `TurnStarted`。
    Trit,
    /// Reasonix 的 `role/content` 消息格式；只读适配，不当内核 turn 续跑。
    Reasonix,
    /// 其他 JSONL，只保留路径/meta。
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// 同目录的 `planner.jsonl` 与 `executor.jsonl`。
    PlannerExecutor,
    /// `.meta` 声明的父会话。
    ParentChild,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLink {
    pub kind: LinkKind,
    pub from: String,
    pub to: String,
}

/// 扫描缓存：按 size + mtime 复用未变化会话的 `SessionEntry`。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ScanCache {
    schema: u32,
    files: BTreeMap<String, CachedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedEntry {
    size: u64,
    modified_ms: u64,
    entry: SessionEntry,
}

/// 扫描 `root` 下的会话文件；错误只降级为 warnings，不中断整次扫描。
pub fn scan_sessions(root: &Path) -> Result<SessionScanReport, AgentError> {
    scan_sessions_inner(&[root.to_path_buf()], None)
}

/// 带缓存扫描：未变化（size + mtime）的会话直接复用上次结果，只重扫变化文件。
pub fn scan_sessions_cached(
    root: &Path,
    cache_path: &Path,
) -> Result<SessionScanReport, AgentError> {
    scan_sessions_inner(&[root.to_path_buf()], Some(cache_path))
}

/// 多根扫描：合并成一份报告，`root` 取第一个根，`roots` 保留全部输入。
pub fn scan_sessions_roots(roots: &[PathBuf]) -> Result<SessionScanReport, AgentError> {
    scan_sessions_inner(roots, None)
}

/// 多根 + 缓存；缓存 key 是文件绝对路径，因此跨根天然去重与复用。
pub fn scan_sessions_roots_cached(
    roots: &[PathBuf],
    cache_path: &Path,
) -> Result<SessionScanReport, AgentError> {
    scan_sessions_inner(roots, Some(cache_path))
}

fn scan_sessions_inner(
    roots: &[PathBuf],
    cache_path: Option<&Path>,
) -> Result<SessionScanReport, AgentError> {
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    for root in roots {
        collect_session_files(root, 0, &mut files, &mut warnings)?;
    }
    files.sort();
    files.dedup();

    let cache = cache_path
        .and_then(|path| {
            let metadata = fs::metadata(path).ok()?;
            if metadata.len() > MAX_CACHE_BYTES {
                return None;
            }
            fs::read_to_string(path).ok()
        })
        .and_then(|text| serde_json::from_str::<ScanCache>(&text).ok())
        .filter(|cache| cache.schema == SESSION_SCAN_SCHEMA)
        .unwrap_or_default();
    let mut next = ScanCache {
        schema: SESSION_SCAN_SCHEMA,
        files: BTreeMap::new(),
    };
    let mut entries: Vec<Option<SessionEntry>> = Vec::new();
    entries.resize(files.len(), None);
    let mut pending: Vec<(usize, PathBuf, u64, u64)> = Vec::new();
    let mut dirty = false;
    // 先串行处理缓存命中，未命中的会话收集起来并行解析。
    for (index, (path, size, modified_ms)) in files.iter().enumerate() {
        let key = path.display().to_string();
        let (size, modified_ms) = (*size, *modified_ms);
        if let Some(cached) = cache.files.get(&key)
            && cached.size == size
            && cached.modified_ms == modified_ms
        {
            next.files.insert(key, cached.clone());
            entries[index] = Some(cached.entry.clone());
            continue;
        }
        pending.push((index, path.clone(), size, modified_ms));
    }
    // 并行解析：会话文件彼此独立，结果按原文件顺序归位，报告顺序保持确定。
    let workers = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4)
        .min(8)
        .min(pending.len().max(1));
    let scanned: Vec<ScannedSession> = if workers <= 1 {
        pending
            .into_iter()
            .map(|(index, path, size, modified_ms)| {
                let result = scan_session(&path).map_err(|error| error.to_string());
                (index, path, size, modified_ms, result)
            })
            .collect()
    } else {
        let chunk = pending.len().div_ceil(workers);
        let batches: Vec<Vec<ScannedSession>> = std::thread::scope(|scope| {
            let handles: Vec<_> = pending
                .chunks(chunk)
                .map(|chunk| {
                    scope.spawn(move || {
                        chunk
                            .iter()
                            .map(|(index, path, size, modified_ms)| {
                                let result = scan_session(path).map_err(|error| error.to_string());
                                (*index, path.clone(), *size, *modified_ms, result)
                            })
                            .collect()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or_default())
                .collect()
        });
        batches.into_iter().flatten().collect()
    };
    for (index, path, size, modified_ms, result) in scanned {
        match result {
            Ok(entry) => {
                dirty = true;
                next.files.insert(
                    path.display().to_string(),
                    CachedEntry {
                        size,
                        modified_ms,
                        entry: entry.clone(),
                    },
                );
                entries[index] = Some(entry);
            }
            Err(error) => {
                dirty = true;
                warnings.push(format!("{}: {error}", path.display()));
            }
        }
    }
    let sessions: Vec<SessionEntry> = entries.into_iter().flatten().collect();
    if cache.files.len() != next.files.len() {
        dirty = true;
    }
    if let Some(path) = cache_path
        && dirty
        && let Ok(text) = serde_json::to_string(&next)
    {
        let _ = fs::write(path, text);
    }
    let links = build_links(&sessions);
    Ok(SessionScanReport {
        schema: SESSION_SCAN_SCHEMA,
        root: roots
            .first()
            .map(|root| root.display().to_string())
            .unwrap_or_default(),
        roots: roots
            .iter()
            .map(|root| root.display().to_string())
            .collect(),
        scanned: files.len(),
        sessions,
        links,
        warnings,
    })
}

/// 会话文件 + 遍历时就取到的 (size, mtime) 戳。
/// Windows 上 `FindFirstFile` 枚举目录项时已把 size 与 mtime 一并返回，
/// 所以这些值是"顺带"拿到的；再按路径 `fs::metadata` 打开一次才是纯浪费的开销。
type Stamped = (PathBuf, u64, u64);

fn collect_session_files(
    dir: &Path,
    depth: usize,
    out: &mut Vec<Stamped>,
    warnings: &mut Vec<String>,
) -> Result<(), AgentError> {
    if depth > SESSION_SCAN_MAX_DEPTH {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if depth > 0 => {
            warnings.push(format!("scan {}: {error}", dir.display()));
            return Ok(());
        }
        Err(error) => {
            return Err(AgentError::Io(format!("scan {}: {error}", dir.display())));
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // DirEntry 自带信息，不重新按路径打开。Windows 上它的语义等于
        // `symlink_metadata`（不跟随链接），与下面的 reparse 判定一致。
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if crate::tools::is_reparse_point(&metadata) {
            continue;
        }
        if metadata.is_dir() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if matches!(name, "target" | "node_modules" | ".git")
                || name.ends_with(".outputs")
                || name.ends_with(".ckpt")
                || name.ends_with(".inbox")
            {
                continue;
            }
            if let Err(error) = collect_session_files(&path, depth + 1, out, warnings) {
                warnings.push(format!("scan {}: {error}", path.display()));
            }
        } else if metadata.is_file() && is_session_file(&path) {
            // 设备/FIFO 的 len() 是 0，会绕过 MAX_SESSION_BYTES 上限，
            // 让后面的 fs::read 阻塞或无界读进内存。
            let modified_ms = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_millis() as u64);
            out.push((path, metadata.len(), modified_ms));
        }
    }
    Ok(())
}

fn is_session_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    name.ends_with(".jsonl") && !name.ends_with(".wire.jsonl") && !name.ends_with(".events.jsonl")
}

fn scan_session(path: &Path) -> Result<SessionEntry, AgentError> {
    let metadata = fs::metadata(path)
        .map_err(|error| AgentError::Io(format!("stat {}: {error}", path.display())))?;
    if metadata.len() > MAX_SESSION_BYTES {
        return Err(AgentError::SessionState(format!(
            "session too large: {} bytes",
            metadata.len()
        )));
    }
    let bytes = fs::read(path)
        .map_err(|error| AgentError::Io(format!("read {}: {error}", path.display())))?;
    let text = String::from_utf8_lossy(&bytes);
    let mut records = Vec::new();
    let mut corrupt_lines = 0usize;
    let mut json_lines = 0usize;
    let mut reasonix_lines = 0usize;
    let mut reasonix_tasks = Vec::new();
    let mut current: Option<SessionTask> = None;
    let mut last_seq = 0u64;
    let mut saw_seq = false;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        json_lines += 1;
        if let Ok(record) = serde_json::from_str::<SessionRecord>(line) {
            // 与权威读取器一致：未来 schema 或重复/倒退 seq 一律按坏行处理，
            // 不能让它进入自动 Resume / 自动派发。
            if record.schema != crate::session::SESSION_SCHEMA
                || (saw_seq && record.seq <= last_seq)
            {
                corrupt_lines += 1;
                continue;
            }
            last_seq = record.seq;
            saw_seq = true;
            records.push(record);
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            corrupt_lines += 1;
            continue;
        };
        let Some(role) = value.get("role").and_then(serde_json::Value::as_str) else {
            continue;
        };
        reasonix_lines += 1;
        match role {
            "user" => {
                if let Some(task) = current.take() {
                    reasonix_tasks.push(task);
                }
                current = Some(SessionTask {
                    index: reasonix_tasks.len() + 1,
                    task: reasonix_task_text(&value),
                    objective: String::new(),
                    steps: 0,
                    complete: false,
                    finished: false,
                });
            }
            "assistant" | "tool" => {
                if let Some(task) = current.as_mut() {
                    task.steps += 1;
                    if role == "assistant" {
                        task.complete = true;
                        task.finished = true;
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(task) = current.take() {
        reasonix_tasks.push(task);
    }
    let format = if records
        .iter()
        .any(|record| matches!(record.event, SessionEvent::TurnStarted { .. }))
    {
        SessionFormat::Trit
    } else if reasonix_lines > 0 {
        SessionFormat::Reasonix
    } else {
        SessionFormat::Unknown
    };
    let record_count = match format {
        SessionFormat::Trit => records.len(),
        SessionFormat::Reasonix => reasonix_lines,
        SessionFormat::Unknown => json_lines,
    };
    let meta = read_meta(path);
    let session_id = meta
        .as_ref()
        .and_then(|meta| meta.id.clone())
        .unwrap_or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("session")
                .to_owned()
        });
    let role = meta
        .as_ref()
        .and_then(|meta| meta.role)
        .unwrap_or(SessionRole::Primary);
    let project = meta.as_ref().and_then(|meta| meta.project.clone());

    let (tasks, open_turn, in_doubt, last_gate) = match format {
        SessionFormat::Trit => {
            let mut tasks = Vec::new();
            let mut in_doubt = 0usize;
            let mut open_turn = false;
            let mut last_gate = None;
            for record in &records {
                match &record.event {
                    SessionEvent::TurnStarted {
                        task, objective, ..
                    } => {
                        tasks.push(SessionTask {
                            index: tasks.len() + 1,
                            task: task.clone(),
                            objective: objective.clone(),
                            steps: 0,
                            complete: false,
                            finished: false,
                        });
                        open_turn = true;
                    }
                    SessionEvent::TurnFinished {
                        steps, complete, ..
                    } => {
                        if let Some(task) = tasks.last_mut() {
                            task.steps = *steps;
                            task.complete = *complete;
                            task.finished = true;
                        }
                        open_turn = false;
                    }
                    SessionEvent::TurnCancelled { .. } => {
                        if let Some(task) = tasks.last_mut() {
                            task.complete = false;
                            task.finished = true;
                        }
                        open_turn = false;
                    }
                    SessionEvent::ToolCompleted { outcome, .. } if outcome.in_doubt => {
                        in_doubt += 1
                    }
                    SessionEvent::GateChain { status, exit, .. } => {
                        last_gate = Some(SessionGate {
                            status: status.clone(),
                            exit: *exit,
                            passed: *exit == 0 && matches!(status.as_str(), "passed" | "aligned"),
                        });
                    }
                    _ => {}
                }
            }
            (tasks, open_turn, in_doubt, last_gate)
        }
        SessionFormat::Reasonix => {
            let open_turn = reasonix_tasks.last().is_some_and(|task| !task.finished);
            (reasonix_tasks, open_turn, 0, None)
        }
        SessionFormat::Unknown => (Vec::new(), false, 0, None),
    };

    Ok(SessionEntry {
        path: path.display().to_string(),
        session_id,
        project,
        role,
        format,
        meta,
        bytes: metadata.len(),
        modified_ms: metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_millis() as u64),
        records: record_count,
        corrupt_lines,
        tasks,
        open_turn,
        in_doubt,
        last_gate,
    })
}

/// 从一条 `role/content` 消息提取任务摘要；只取前 200 个字符。
fn reasonix_task_text(value: &serde_json::Value) -> String {
    let text = value
        .get("raw_content")
        .and_then(serde_json::Value::as_str)
        .or_else(|| value.get("content").and_then(serde_json::Value::as_str))
        .unwrap_or_default();
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    compact.chars().take(200).collect()
}

fn default_meta_schema() -> u32 {
    SESSION_META_SCHEMA
}

/// 读取 `<session>.jsonl.meta`；字段缺失或非法时返回 None，不阻断会话扫描。
///
/// 只接受 `schema <= SESSION_META_SCHEMA`。已知字段类型不合法时整份 meta 作废，
/// 避免把 `turns: "many"` 之类的内容静默当成缺失值继续参与调度。
fn read_meta(path: &Path) -> Option<SessionMeta> {
    let mut meta_path = path.as_os_str().to_os_string();
    meta_path.push(".meta");
    if fs::metadata(&meta_path).is_ok_and(|metadata| metadata.len() > MAX_META_BYTES) {
        return None;
    }
    let text = fs::read_to_string(meta_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let invalid = std::cell::Cell::new(false);
    let field = |key: &str| match value.get(key) {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(text)) => Some(text.clone()),
        Some(_) => {
            invalid.set(true);
            None
        }
    };
    let schema = match value.get("schema") {
        None | Some(serde_json::Value::Null) => SESSION_META_SCHEMA,
        Some(value) => match value.as_u64() {
            Some(schema) if schema <= u64::from(SESSION_META_SCHEMA) => schema as u32,
            _ => return None,
        },
    };
    let role = field("role").and_then(|role| match role.to_ascii_lowercase().as_str() {
        "subagent" | "sub" => Some(SessionRole::Subagent),
        "primary" | "main" => Some(SessionRole::Primary),
        _ => None,
    });
    let turns = match value.get("turns") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match value.as_u64() {
            Some(turns) => Some(turns),
            None => {
                invalid.set(true);
                None
            }
        },
    };
    if invalid.get() {
        return None;
    }
    Some(SessionMeta {
        schema,
        id: field("id").or_else(|| field("session_id")),
        parent: field("parent").or_else(|| field("parent_id")),
        project: field("project").or_else(|| field("project_path")),
        role,
        model: field("model"),
        turns,
        preview: field("preview"),
        finished: value
            .get("finished_at")
            .map(|value| !value.is_null())
            .unwrap_or(false),
    })
}

fn build_links(sessions: &[SessionEntry]) -> Vec<SessionLink> {
    let mut links = Vec::new();

    // 同目录的 planner/executor 是同一轮 planner→executor 的两半。
    let mut planners: BTreeMap<PathBuf, &SessionEntry> = BTreeMap::new();
    let mut executors: BTreeMap<PathBuf, &SessionEntry> = BTreeMap::new();
    for entry in sessions {
        let path = Path::new(&entry.path);
        let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        match path.file_name().and_then(|name| name.to_str()) {
            Some("planner.jsonl") => {
                planners.insert(dir, entry);
            }
            Some("executor.jsonl") => {
                executors.insert(dir, entry);
            }
            _ => {}
        }
    }
    for (dir, planner) in &planners {
        if let Some(executor) = executors.get(dir) {
            links.push(SessionLink {
                kind: LinkKind::PlannerExecutor,
                from: planner.session_id.clone(),
                to: executor.session_id.clone(),
            });
        }
    }

    // meta 声明的父会话；父会话可能尚未被扫描到，链接仍保留供上层解析。
    for entry in sessions {
        if let Some(parent) = entry.meta.as_ref().and_then(|meta| meta.parent.clone()) {
            links.push(SessionLink {
                kind: LinkKind::ParentChild,
                from: parent,
                to: entry.session_id.clone(),
            });
        }
    }

    links.sort_by(|left, right| {
        (left.kind as u8, &left.from, &left.to).cmp(&(right.kind as u8, &right.from, &right.to))
    });
    links.dedup();
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "trit-session-scan-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_session(path: &Path, events: &[SessionEvent]) {
        let mut log = crate::session::SessionLog::open(path).unwrap();
        for event in events {
            log.append(event.clone()).unwrap();
        }
    }

    #[test]
    fn multiple_roots_merge_into_one_report() {
        let first = temp("multi-a");
        let second = temp("multi-b");
        write_session(
            &first.join("parent.jsonl"),
            &[SessionEvent::TurnStarted {
                task: "parent".into(),
                objective: "p".into(),
                max_steps: 2,
            }],
        );
        let child = second.join("child.jsonl");
        write_session(
            &child,
            &[SessionEvent::TurnStarted {
                task: "child".into(),
                objective: "c".into(),
                max_steps: 2,
            }],
        );
        let mut meta = child.as_os_str().to_os_string();
        meta.push(".meta");
        fs::write(meta, r#"{"id":"child","parent":"parent"}"#).unwrap();

        let report = scan_sessions_roots(&[first.clone(), second.clone()]).unwrap();
        assert_eq!(report.roots.len(), 2);
        assert_eq!(report.root, first.display().to_string());
        assert_eq!(report.scanned, 2);
        assert_eq!(report.sessions.len(), 2);
        // 跨根 parent/child 链接仍然成立。
        assert!(report.links.iter().any(|link| {
            link.kind == LinkKind::ParentChild && link.from == "parent" && link.to == "child"
        }));
        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    #[test]
    fn duplicate_roots_do_not_double_count() {
        let root = temp("multi-dup");
        write_session(
            &root.join("one.jsonl"),
            &[SessionEvent::TurnStarted {
                task: "one".into(),
                objective: "o".into(),
                max_steps: 2,
            }],
        );
        let report = scan_sessions_roots(&[root.clone(), root.clone()]).unwrap();
        assert_eq!(report.scanned, 1);
        assert_eq!(report.sessions.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parallel_scan_keeps_deterministic_order() {
        let root = temp("parallel");
        let mut ids = Vec::new();
        for index in 0..24 {
            let id = format!("s{index:02}");
            write_session(
                &root.join(format!("{id}.jsonl")),
                &[SessionEvent::TurnStarted {
                    task: id.clone(),
                    objective: "o".into(),
                    max_steps: 1,
                }],
            );
            ids.push(id);
        }
        let report = scan_sessions(&root).unwrap();
        assert_eq!(report.scanned, 24);
        let actual: Vec<String> = report
            .sessions
            .iter()
            .map(|entry| entry.session_id.clone())
            .collect();
        assert_eq!(actual, ids);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scans_tasks_gates_and_links() {
        let root = temp("links");
        let planner = root.join("planner.jsonl");
        write_session(
            &planner,
            &[
                SessionEvent::TurnStarted {
                    task: "plan".into(),
                    objective: "split".into(),
                    max_steps: 2,
                },
                SessionEvent::TurnFinished {
                    steps: 1,
                    complete: true,
                    metrics: None,
                },
            ],
        );
        write_session(
            &root.join("executor.jsonl"),
            &[SessionEvent::TurnStarted {
                task: "exec".into(),
                objective: "run".into(),
                max_steps: 2,
            }],
        );

        let report = scan_sessions(&root).unwrap();
        assert_eq!(report.scanned, 2);
        assert_eq!(report.sessions.len(), 2);
        assert!(
            report
                .links
                .iter()
                .any(|link| link.kind == LinkKind::PlannerExecutor)
        );
        let executor = report
            .sessions
            .iter()
            .find(|entry| entry.session_id == "executor")
            .unwrap();
        assert!(executor.open_turn);
        assert_eq!(executor.tasks.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn meta_parent_and_corrupt_lines_are_reported() {
        let root = temp("meta");
        let child = root.join("child.jsonl");
        write_session(
            &child,
            &[SessionEvent::TurnStarted {
                task: "child".into(),
                objective: "work".into(),
                max_steps: 1,
            }],
        );
        let mut meta_path = child.as_os_str().to_os_string();
        meta_path.push(".meta");
        fs::write(
            &meta_path,
            r#"{"id":"child-1","parent":"parent-1","role":"subagent","model":"m","finished_at":"now"}"#,
        )
        .unwrap();
        // 追加一行坏 JSON，扫描器应计数而不是整体失败。
        let mut text = fs::read_to_string(&child).unwrap();
        text.push_str("not json\n");
        fs::write(&child, text).unwrap();

        let report = scan_sessions(&root).unwrap();
        assert_eq!(report.sessions.len(), 1);
        let entry = &report.sessions[0];
        assert_eq!(entry.session_id, "child-1");
        assert_eq!(entry.role, SessionRole::Subagent);
        assert_eq!(entry.corrupt_lines, 1);
        assert!(entry.meta.as_ref().unwrap().finished);
        assert!(report.links.iter().any(|link| {
            link.kind == LinkKind::ParentChild && link.from == "parent-1" && link.to == "child-1"
        }));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn meta_schema_guards_unknown_versions_and_bad_field_types() {
        let root = temp("meta-schema");
        let session = root.join("a.jsonl");
        write_session(
            &session,
            &[SessionEvent::TurnStarted {
                task: "a".into(),
                objective: "o".into(),
                max_steps: 1,
            }],
        );
        let mut meta = session.as_os_str().to_os_string();
        meta.push(".meta");
        fs::write(&meta, r#"{"schema":99,"project":"future"}"#).unwrap();
        let report = scan_sessions(&root).unwrap();
        assert!(
            report.sessions[0].meta.is_none(),
            "future schema must fail closed"
        );

        fs::write(&meta, r#"{"schema":1,"turns":"many","project":"proj"}"#).unwrap();
        let report = scan_sessions(&root).unwrap();
        assert!(
            report.sessions[0].meta.is_none(),
            "bad field type must drop the sidecar"
        );

        fs::write(&meta, r#"{"project":"proj","turns":3}"#).unwrap();
        let report = scan_sessions(&root).unwrap();
        let meta = report.sessions[0].meta.as_ref().expect("v1 sidecar");
        assert_eq!(meta.schema, SESSION_META_SCHEMA);
        assert_eq!(meta.project.as_deref(), Some("proj"));
        assert_eq!(meta.turns, Some(3));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_jsonl_is_kept_as_unknown_format() {
        let root = temp("unknown");
        fs::write(root.join("chat.jsonl"), "{\"foo\":\"bar\"}\n").unwrap();
        let report = scan_sessions(&root).unwrap();
        assert_eq!(report.sessions.len(), 1);
        assert_eq!(report.sessions[0].format, SessionFormat::Unknown);
        assert_eq!(report.sessions[0].corrupt_lines, 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reasonix_role_content_is_adapted_to_tasks() {
        let root = temp("reasonix");
        fs::write(
            root.join("chat.jsonl"),
            "{\"role\":\"user\",\"content\":\"do the thing\"}\n\
             {\"role\":\"assistant\",\"content\":\"calling tool\",\"tool_calls\":[]}\n\
             {\"role\":\"tool\",\"content\":\"ok\"}\n\
             {\"role\":\"user\",\"content\":\"second task\"}\n",
        )
        .unwrap();
        let report = scan_sessions(&root).unwrap();
        let entry = &report.sessions[0];
        assert_eq!(entry.format, SessionFormat::Reasonix);
        assert_eq!(entry.records, 4);
        assert_eq!(entry.corrupt_lines, 0);
        assert_eq!(entry.tasks.len(), 2);
        assert_eq!(entry.tasks[0].task, "do the thing");
        assert!(entry.tasks[0].finished);
        assert_eq!(entry.tasks[1].task, "second task");
        assert!(entry.open_turn, "last user message has no assistant reply");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn auxiliary_directories_are_skipped() {
        let root = temp("skipdirs");
        fs::create_dir_all(root.join("a.jsonl.outputs")).unwrap();
        fs::write(root.join("a.jsonl.outputs/big.jsonl"), "{}").unwrap();
        fs::create_dir_all(root.join("x.ckpt")).unwrap();
        fs::write(root.join("x.ckpt/state.jsonl"), "{}").unwrap();
        fs::write(root.join("real.jsonl"), "{}").unwrap();
        let report = scan_sessions(&root).unwrap();
        assert_eq!(report.scanned, 1);
        assert_eq!(report.sessions[0].session_id, "real");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cached_scan_reuses_and_updates_changed_files() {
        let root = temp("cache");
        let session = root.join("a.jsonl");
        let mut log = crate::session::SessionLog::open(&session).unwrap();
        log.append(SessionEvent::TurnStarted {
            task: "t".into(),
            objective: "o".into(),
            max_steps: 1,
        })
        .unwrap();
        drop(log);
        let cache = root.join("scan-cache.json");

        let first = scan_sessions_cached(&root, &cache).unwrap();
        assert_eq!(first.sessions.len(), 1);
        assert_eq!(first.sessions[0].records, 1);
        assert!(cache.exists());

        let second = scan_sessions_cached(&root, &cache).unwrap();
        assert_eq!(second.sessions, first.sessions);

        let mut log = crate::session::SessionLog::open(&session).unwrap();
        log.append(SessionEvent::TurnFinished {
            steps: 1,
            complete: true,
            metrics: None,
        })
        .unwrap();
        drop(log);
        let third = scan_sessions_cached(&root, &cache).unwrap();
        assert_eq!(third.sessions[0].records, 2);
        let _ = fs::remove_dir_all(&root);
    }
}
