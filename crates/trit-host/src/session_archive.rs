//! 跨会话汇总与冷数据搬迁（B7.7 收尾）。
//!
//! JSONL 仍是唯一权威；归档只做两件事：
//!
//! 1. **汇总**：扫描一个或多个根目录下的会话，输出会话数、字节数、任务数、
//!    未收尾 turn、`in_doubt`、坏行数与按项目分组；
//! 2. **冷数据搬迁**：把早于 `keep_days` 的会话移动到 `archive_dir`，保留相对
//!    目录结构，逐条写 `<archive_dir>/manifest.jsonl`。
//!
//! 默认只做汇总/演练（`apply=false`）；真正移动必须显式 `apply`。目标已存在时
//! 一律拒绝覆盖，符号链接一律拒绝，失败逐条记录而不是静默跳过。

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::AgentError;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;
const MANIFEST: &str = "manifest.jsonl";

/// 归档/汇总选项。
#[derive(Debug, Clone)]
pub struct ArchiveOptions {
    /// 会话根目录；至少要有一个。
    pub roots: Vec<PathBuf>,
    /// 归档目录；`None` 表示只汇总，不移动。
    pub archive_dir: Option<PathBuf>,
    /// 只搬移早于这么多天没有修改的会话；0 表示全部。
    pub keep_days: u64,
    /// 真正执行移动；`false` 时只列候选。
    pub apply: bool,
    /// 扫描缓存路径（可选）。
    pub cache: Option<PathBuf>,
}

/// 跨会话汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ArchiveSummary {
    pub roots: Vec<String>,
    pub scanned: usize,
    pub sessions: usize,
    pub bytes: u64,
    pub tasks: usize,
    pub open_turns: usize,
    pub in_doubt: usize,
    pub corrupt_lines: usize,
    pub by_project: BTreeMap<String, usize>,
    pub oldest_ms: Option<u64>,
    pub newest_ms: Option<u64>,
}

/// 一个待归档会话。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveCandidate {
    pub path: String,
    pub target: String,
    /// 同名 `.meta` sidecar 的源路径；不存在时为 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidecar: Option<String>,
    pub bytes: u64,
    pub modified_ms: u64,
}

/// 一次归档/汇总的完整结果。
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveReport {
    pub summary: ArchiveSummary,
    pub archive_dir: Option<String>,
    pub candidates: Vec<ArchiveCandidate>,
    pub moved: Vec<String>,
    pub failures: Vec<String>,
}

/// 扫描、汇总，并在 `apply` 时搬移冷数据。
pub fn run_archive(options: ArchiveOptions) -> Result<ArchiveReport, AgentError> {
    if options.roots.is_empty() {
        return Err(AgentError::SessionState(
            "session archive requires at least one root".into(),
        ));
    }
    let roots: Vec<PathBuf> = options
        .roots
        .iter()
        .map(|root| {
            std::fs::canonicalize(root).map_err(|error| {
                AgentError::Io(format!("archive root {}: {error}", root.display()))
            })
        })
        .collect::<Result<_, _>>()?;
    let scanned = match options.cache.as_deref() {
        Some(cache) => crate::session_scan::scan_sessions_roots_cached(&roots, cache)?,
        None => crate::session_scan::scan_sessions_roots(&roots)?,
    };

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    // keep_days == 0 表示「不按年龄筛选」，而不是「早于现在」：后者会把同一毫秒
    // 写出的会话漏掉（CI 上偶发候选为空）。
    let cutoff = (options.keep_days > 0)
        .then(|| now_ms.saturating_sub(options.keep_days.saturating_mul(DAY_MS)));

    let mut summary = ArchiveSummary {
        roots: roots
            .iter()
            .map(|root| root.display().to_string())
            .collect(),
        scanned: scanned.scanned,
        ..ArchiveSummary::default()
    };
    for entry in &scanned.sessions {
        summary.sessions += 1;
        summary.bytes = summary.bytes.saturating_add(entry.bytes);
        summary.tasks += entry.tasks.len();
        summary.open_turns += usize::from(entry.open_turn);
        summary.in_doubt += entry.in_doubt;
        summary.corrupt_lines += entry.corrupt_lines;
        let project = entry
            .project
            .clone()
            .or_else(|| entry.meta.as_ref().and_then(|meta| meta.project.clone()))
            .unwrap_or_else(|| "unknown".into());
        *summary.by_project.entry(project).or_insert(0) += 1;
        summary.oldest_ms = Some(
            summary
                .oldest_ms
                .map_or(entry.modified_ms, |old| old.min(entry.modified_ms)),
        );
        summary.newest_ms = Some(
            summary
                .newest_ms
                .map_or(entry.modified_ms, |old| old.max(entry.modified_ms)),
        );
    }

    let archive_dir = options.archive_dir.as_deref().map(Path::to_path_buf);
    let mut candidates = Vec::new();
    if let Some(dir) = archive_dir.as_deref() {
        for entry in &scanned.sessions {
            if let Some(cutoff) = cutoff
                && entry.modified_ms >= cutoff
            {
                continue;
            }
            let source = PathBuf::from(&entry.path);
            if !is_session_log(&source) {
                continue;
            }
            let relative = relative_to_any_root(&source, &roots);
            let sidecar =
                sidecar_path(&source).filter(|path| std::fs::symlink_metadata(path).is_ok());
            candidates.push(ArchiveCandidate {
                path: source.display().to_string(),
                target: dir.join(relative).display().to_string(),
                sidecar: sidecar.map(|path| path.display().to_string()),
                bytes: entry.bytes,
                modified_ms: entry.modified_ms,
            });
        }
    }

    let mut report = ArchiveReport {
        summary,
        archive_dir: archive_dir.as_deref().map(|dir| dir.display().to_string()),
        candidates,
        moved: Vec::new(),
        failures: Vec::new(),
    };
    if options.apply
        && let Some(dir) = archive_dir.as_deref()
    {
        apply_moves(dir, &mut report);
    }
    Ok(report)
}

fn apply_moves(dir: &Path, report: &mut ArchiveReport) {
    if let Err(error) = std::fs::create_dir_all(dir) {
        report
            .failures
            .push(format!("create archive dir {}: {error}", dir.display()));
        return;
    }
    // 归档目录本身或 manifest 被换成符号链接时，rename/append 会写到链接目标。
    if is_symlink(dir) {
        report
            .failures
            .push(format!("refusing symlink archive dir {}", dir.display()));
        return;
    }
    let manifest = dir.join(MANIFEST);
    if is_symlink(&manifest) {
        report.failures.push(format!(
            "refusing symlink archive manifest {}",
            manifest.display()
        ));
        return;
    }
    for candidate in &report.candidates {
        let source = PathBuf::from(&candidate.path);
        let target = PathBuf::from(&candidate.target);
        if std::fs::symlink_metadata(&source)
            .map(|metadata| crate::tools::is_reparse_point(&metadata))
            .unwrap_or(false)
        {
            report
                .failures
                .push(format!("refusing symlink session {}", source.display()));
            continue;
        }
        let sidecar = candidate.sidecar.as_ref().map(PathBuf::from);
        if let Some(sidecar) = sidecar.as_deref()
            && std::fs::symlink_metadata(sidecar)
                .map(|metadata| crate::tools::is_reparse_point(&metadata) || !metadata.is_file())
                .unwrap_or(false)
        {
            report.failures.push(format!(
                "refusing non-regular session sidecar {}",
                sidecar.display()
            ));
            continue;
        }
        let sidecar_target = sidecar
            .as_ref()
            .map(|_| target.with_extension("jsonl.meta"));
        if target.exists()
            || sidecar_target
                .as_ref()
                .is_some_and(|target| target.exists())
        {
            report.failures.push(format!(
                "refusing to overwrite existing {}",
                target.display()
            ));
            continue;
        }
        if let Some(parent) = target.parent() {
            // 目标父目录必须是真实目录：archive 内任一子目录被换成符号链接，
            // rename 就会把会话写到归档目录之外。
            if let Err(error) = reject_symlink_ancestors(dir, parent) {
                report.failures.push(format!(
                    "refusing symlink archive path {}: {error}",
                    parent.display()
                ));
                continue;
            }
            if let Err(error) = std::fs::create_dir_all(parent) {
                report
                    .failures
                    .push(format!("create {}: {error}", parent.display()));
                continue;
            }
        }
        if let Err(error) = std::fs::rename(&source, &target) {
            report.failures.push(format!(
                "move {} -> {}: {error}",
                source.display(),
                target.display()
            ));
            continue;
        }
        if let (Some(sidecar), Some(sidecar_target)) =
            (sidecar.as_deref(), sidecar_target.as_deref())
            && let Err(error) = std::fs::rename(sidecar, sidecar_target)
        {
            // sidecar 与 JSONL 是一个整体：后半步失败就把前半步退回去，
            // 不留“会话已归档、meta 还在原目录”的半状态。
            let rollback = std::fs::rename(&target, &source);
            let detail = match rollback {
                Ok(()) => format!(
                    "move sidecar {} -> {}: {error}; session rolled back",
                    sidecar.display(),
                    sidecar_target.display()
                ),
                Err(rollback) => format!(
                    "move {} -> {}: {error}; rollback {} failed: {rollback}",
                    sidecar.display(),
                    sidecar_target.display(),
                    target.display()
                ),
            };
            report.failures.push(detail);
            continue;
        }
        let mut line = serde_json::json!({
            "source": candidate.path,
            "target": candidate.target,
            "bytes": candidate.bytes,
            "modified_ms": candidate.modified_ms,
            "archived_at_ms": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or(0),
        });
        if let Some(sidecar_target) = sidecar_target.as_ref() {
            line["sidecar"] = serde_json::json!(sidecar_target.display().to_string());
        }
        if let Err(error) = append_manifest(&manifest, &line.to_string()) {
            report
                .failures
                .push(format!("write manifest {}: {error}", manifest.display()));
        }
        report.moved.push(candidate.path.clone());
    }
}

fn append_manifest(path: &Path, line: &str) -> std::io::Result<()> {
    // 归档目录内的 manifest 被换成符号链接时，append 会写到链接目标。
    if is_symlink(path) {
        return Err(std::io::Error::other("archive manifest is a symlink"));
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")?;
    file.sync_all()
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| crate::tools::is_reparse_point(&metadata))
        .unwrap_or(false)
}

/// 拒绝 `base` 之下、`path` 之上任一组件是符号链接。
fn reject_symlink_ancestors(base: &Path, path: &Path) -> std::io::Result<()> {
    let Ok(relative) = path.strip_prefix(base) else {
        return Ok(());
    };
    let mut current = base.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if crate::tools::is_reparse_point(&metadata) => {
                return Err(std::io::Error::other(format!(
                    "symlink component {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn is_session_log(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("jsonl")
}

/// `<session>.jsonl` 的同名 sidecar：`<session>.jsonl.meta`。
fn sidecar_path(session: &Path) -> Option<PathBuf> {
    session
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| session.with_file_name(format!("{name}.meta")))
}

/// 目标相对路径：优先保留相对扫描根的结构；不在任何根下时退回文件名。
fn relative_to_any_root(path: &Path, roots: &[PathBuf]) -> PathBuf {
    roots
        .iter()
        .find_map(|root| path.strip_prefix(root).ok().map(Path::to_path_buf))
        .or_else(|| path.file_name().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("session.jsonl"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{SessionEvent, SessionLog};

    fn root(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "trit-archive-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_session(root: &Path, name: &str, task: &str, project: Option<&str>) {
        let path = root.join(name);
        let mut log = SessionLog::open(&path).unwrap();
        log.append(SessionEvent::TurnStarted {
            task: task.into(),
            objective: "o".into(),
            max_steps: 2,
        })
        .unwrap();
        log.append(SessionEvent::TurnFinished {
            steps: 1,
            complete: true,
            metrics: None,
        })
        .unwrap();
        if let Some(project) = project {
            std::fs::write(
                path.with_extension("jsonl.meta"),
                serde_json::json!({"project": project}).to_string(),
            )
            .unwrap();
        }
    }

    #[test]
    fn summary_counts_sessions_tasks_and_projects() {
        let base = root("summary");
        let sessions = base.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", Some("proj-a"));
        write_session(&sessions, "b.jsonl", "beta", Some("proj-b"));
        std::fs::write(sessions.join("notes.txt"), "not a session").unwrap();

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: None,
            keep_days: 30,
            apply: false,
            cache: None,
        })
        .unwrap();
        assert_eq!(report.summary.sessions, 2);
        assert_eq!(report.summary.tasks, 2);
        assert_eq!(report.summary.by_project.len(), 2);
        assert!(report.summary.bytes > 0);
        assert!(report.candidates.is_empty());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn dry_run_lists_candidates_without_moving() {
        let base = root("dry-run");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", None);

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: false,
            cache: None,
        })
        .unwrap();
        assert_eq!(report.candidates.len(), 1);
        assert!(report.moved.is_empty());
        assert!(sessions.join("a.jsonl").exists());
        assert!(!archive.join("a.jsonl").exists());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn apply_moves_and_writes_manifest() {
        let base = root("apply");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", None);

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert_eq!(report.moved.len(), 1, "{report:?}");
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!sessions.join("a.jsonl").exists());
        assert!(archive.join("a.jsonl").exists());
        let manifest = std::fs::read_to_string(archive.join(MANIFEST)).unwrap();
        assert_eq!(manifest.lines().count(), 1);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn apply_moves_meta_sidecar_with_the_session() {
        let base = root("apply-meta");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", Some("proj-a"));

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert_eq!(report.candidates.len(), 1);
        assert!(report.candidates[0].sidecar.is_some(), "{report:?}");
        assert_eq!(report.moved.len(), 1, "{report:?}");
        assert!(report.failures.is_empty(), "{report:?}");
        assert!(!sessions.join("a.jsonl").exists());
        assert!(!sessions.join("a.jsonl.meta").exists());
        assert!(archive.join("a.jsonl").exists());
        assert!(archive.join("a.jsonl.meta").exists());
        let manifest = std::fs::read_to_string(archive.join(MANIFEST)).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(manifest.lines().next().unwrap()).unwrap();
        assert_eq!(
            line["sidecar"],
            archive.join("a.jsonl.meta").display().to_string()
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn sidecar_target_conflict_refuses_whole_session() {
        let base = root("sidecar-overwrite");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", Some("proj-a"));
        std::fs::write(archive.join("a.jsonl.meta"), "occupied").unwrap();

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert!(report.moved.is_empty(), "{report:?}");
        assert_eq!(report.failures.len(), 1, "{report:?}");
        assert!(sessions.join("a.jsonl").exists());
        assert!(sessions.join("a.jsonl.meta").exists());
        assert!(!archive.join("a.jsonl").exists());
        assert_eq!(
            std::fs::read_to_string(archive.join("a.jsonl.meta")).unwrap(),
            "occupied"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn refuses_to_overwrite_existing_target() {
        let base = root("overwrite");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", None);
        std::fs::write(archive.join("a.jsonl"), "occupied").unwrap();

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert!(report.moved.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert!(sessions.join("a.jsonl").exists());
        assert_eq!(
            std::fs::read_to_string(archive.join("a.jsonl")).unwrap(),
            "occupied"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_archive_subdir() {
        use std::os::unix::fs::symlink;
        let base = root("symlink-subdir");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        let outside = base.join("outside");
        std::fs::create_dir_all(sessions.join("sub")).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_session(&sessions.join("sub"), "a.jsonl", "alpha", None);
        symlink(&outside, archive.join("sub")).unwrap();

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert_eq!(report.moved.len(), 0, "{report:?}");
        assert!(!report.failures.is_empty(), "{report:?}");
        assert!(sessions.join("sub/a.jsonl").exists());
        assert!(!outside.join("a.jsonl").exists());
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_manifest() {
        use std::os::unix::fs::symlink;
        let base = root("symlink-manifest");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        write_session(&sessions, "a.jsonl", "alpha", None);
        let target = base.join("manifest-target");
        std::fs::write(&target, "keep").unwrap();
        symlink(&target, archive.join(MANIFEST)).unwrap();

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert_eq!(report.moved.len(), 0, "{report:?}");
        assert!(!report.failures.is_empty(), "{report:?}");
        assert!(sessions.join("a.jsonl").exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_session() {
        use std::os::unix::fs::symlink;
        let base = root("symlink");
        let sessions = base.join("sessions");
        let archive = base.join("archive");
        std::fs::create_dir_all(&sessions).unwrap();
        let real = base.join("real.jsonl");
        std::fs::write(&real, "{}\n").unwrap();
        symlink(&real, sessions.join("link.jsonl")).unwrap();

        let report = run_archive(ArchiveOptions {
            roots: vec![sessions.clone()],
            archive_dir: Some(archive.clone()),
            keep_days: 0,
            apply: true,
            cache: None,
        })
        .unwrap();
        assert!(
            report.candidates.is_empty(),
            "symlink must not be a candidate"
        );
        assert!(real.exists());
        let _ = std::fs::remove_dir_all(base);
    }
}
