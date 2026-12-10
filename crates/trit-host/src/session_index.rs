//! 会话 JSONL 的 SQLite 投影索引：可随时丢弃、按日志重建。
//!
//! JSONL 仍是唯一权威；SQLite 只是查询加速层。任何投影都可能过期或损坏，
//! 因此接口只承诺两件事：`rebuild` 能从日志完整重建，`verify` 能判断现有投影
//! 是否与日志一致。投影文件放在调用方指定路径（约定 `<session>.index.db`）。
//!
//! 重建是原子的：先在 `<db>.rebuild.<pid>` 写完整暂存库，成功后才替换目标；
//! 中途失败不会留下半份可读投影。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::AgentError;
use crate::TurnMetrics;
use crate::session::{GateChainRecord, SessionEvent, SessionLog, gate_chain_record};

/// 投影 schema；改表结构时递增，旧库由调用方删除重建。
///
/// v2：`turns.metrics` 保存最新一轮的 `TurnMetrics` JSON，`records.detail`
/// 保存门链事件的完整判定摘要；`meta.offset` 记录已消费到的 JSONL 字节偏移，
/// 供 `sync` 只读追加段，而不是每次重扫整个日志。
pub const INDEX_SCHEMA: u32 = 2;

const SCHEMA_SQL: &str = "
CREATE TABLE meta (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);
CREATE TABLE records (
    seq INTEGER PRIMARY KEY,
    turn INTEGER NOT NULL,
    kind TEXT NOT NULL,
    tool TEXT,
    passed INTEGER,
    gate_status TEXT,
    detail TEXT
);
CREATE TABLE turns (
    turn INTEGER PRIMARY KEY,
    task TEXT NOT NULL,
    started_seq INTEGER NOT NULL,
    finished_seq INTEGER,
    steps INTEGER,
    complete INTEGER,
    metrics TEXT
);
";

/// 投影的聚合摘要；`verify` 用它做第一层一致性判断。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct IndexSummary {
    pub schema: u32,
    pub records: usize,
    pub turns: usize,
    pub tool_calls: usize,
    pub gate_chains: usize,
    pub last_seq: u64,
}

/// `session-status` 需要的只读投影快照。
#[derive(Debug, Clone, Default, Serialize)]
pub struct IndexStatus {
    pub turns: usize,
    pub latest_metrics: Option<TurnMetrics>,
    pub gate_chains: usize,
    pub latest_gate: Option<GateChainRecord>,
    pub blocked: bool,
}

/// 重建结果。
#[derive(Debug, Clone, Serialize)]
pub struct RebuildReport {
    pub path: String,
    pub replaced: bool,
    pub summary: IndexSummary,
}

/// 校验结果：`expected` 是按日志重新构建的摘要，`actual` 是现有投影的摘要。
#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub matches: bool,
    pub expected: IndexSummary,
    pub actual: Option<IndexSummary>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct SessionIndex {
    path: PathBuf,
}

impl SessionIndex {
    /// 绑定一个投影路径；不创建文件，也不假设它已经存在。
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 删掉旧投影并按 `session` 日志重建。
    ///
    /// 先写暂存库，成功后才替换目标文件；失败不会留下半份可读投影。
    pub fn rebuild(session: &Path, index: &Path) -> Result<RebuildReport, AgentError> {
        let replaced = index.exists();
        let staged = staged_path(index);
        remove_projection(&staged)?;
        let summary = match build(session, &staged) {
            Ok(summary) => summary,
            Err(error) => {
                let _ = remove_projection(&staged);
                return Err(error);
            }
        };
        remove_projection(index)?;
        if let Err(error) = std::fs::rename(&staged, index) {
            let _ = remove_projection(&staged);
            return Err(AgentError::SessionIo {
                path: index.display().to_string(),
                message: format!("session index: install: {error}"),
            });
        }
        Ok(RebuildReport {
            path: index.display().to_string(),
            replaced,
            summary,
        })
    }

    /// 读取现有投影的摘要；投影不存在时报错，而不是悄悄建一个空库。
    pub fn summary(&self) -> Result<IndexSummary, AgentError> {
        if !self.path.is_file() {
            return Err(self.error("projection is missing; rebuild it first"));
        }
        let conn = self.connection()?;
        summary_from_meta(&conn, &self.path)?.map_or_else(|| summarize(&conn, &self.path), Ok)
    }

    /// 保证投影与日志同步，并返回最新摘要。
    ///
    /// 投影缺失、schema 过期、来源不匹配或日志被截断时整库重建；否则只读取
    /// JSONL 中上次偏移之后的新增完整行。这样 `session-status` 的稳态调用不再
    /// 全量解析 JSONL。
    pub fn sync(session: &Path, index: &Path) -> Result<IndexSummary, AgentError> {
        let existing = SessionIndex::open(index);
        let needs_rebuild = match existing.summary() {
            Ok(summary) => summary.schema != INDEX_SCHEMA,
            Err(_) => true,
        };
        if needs_rebuild {
            return Ok(SessionIndex::rebuild(session, index)?.summary);
        }
        existing.refresh(session)
    }

    /// 从投影读取 `session-status` 需要的 turn / metrics / 最新门链。
    pub fn status(&self) -> Result<IndexStatus, AgentError> {
        if !self.path.is_file() {
            return Err(self.error("projection is missing; rebuild it first"));
        }
        let conn = self.connection()?;
        let counts = match summary_from_meta(&conn, &self.path)? {
            Some(counts) => counts,
            None => summarize(&conn, &self.path)?,
        };
        let turns = counts.turns;
        let gate_chains = counts.gate_chains;
        let latest_metrics = conn
            .query_row(
                "SELECT metrics FROM turns ORDER BY turn DESC LIMIT 1",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| index_error(&self.path, error))?
            .flatten()
            .map(|json| {
                serde_json::from_str::<TurnMetrics>(&json).map_err(|error| AgentError::SessionIo {
                    path: self.path.display().to_string(),
                    message: format!("session index: metrics json: {error}"),
                })
            })
            .transpose()?;
        let latest_gate = conn
            .query_row(
                "SELECT detail FROM records WHERE kind = 'gate_chain' ORDER BY seq DESC LIMIT 1",
                [],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .map_err(|error| index_error(&self.path, error))?
            .flatten()
            .map(|json| {
                serde_json::from_str::<GateChainRecord>(&json).map_err(|error| {
                    AgentError::SessionIo {
                        path: self.path.display().to_string(),
                        message: format!("session index: gate chain json: {error}"),
                    }
                })
            })
            .transpose()?;
        let blocked = latest_gate.as_ref().is_some_and(|record| !record.passed());
        Ok(IndexStatus {
            turns,
            latest_metrics,
            gate_chains,
            latest_gate,
            blocked,
        })
    }

    /// 只消费 JSONL 中上次偏移之后的新增完整行。
    fn refresh(&self, session: &Path) -> Result<IndexSummary, AgentError> {
        if let Ok(metadata) = std::fs::symlink_metadata(session)
            && crate::tools::is_reparse_point(&metadata)
        {
            return Err(AgentError::SessionState(format!(
                "会话日志 {} 是 symlink 或 junction",
                session.display()
            )));
        }
        let len = match std::fs::metadata(session) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => {
                return Err(AgentError::SessionIo {
                    path: session.display().to_string(),
                    message: error.to_string(),
                });
            }
        };
        let mut conn = self.connection()?;
        let schema = meta_value(&conn, &self.path, "schema")?;
        let source = meta_value(&conn, &self.path, "source")?;
        let offset = match meta_value(&conn, &self.path, "offset")?
            .and_then(|value| value.parse::<u64>().ok())
        {
            Some(offset) => offset,
            None => {
                drop(conn);
                return Ok(SessionIndex::rebuild(session, &self.path)?.summary);
            }
        };
        let source_text = session.display().to_string();
        let schema_matches = schema
            .as_deref()
            .and_then(|value| value.parse::<u32>().ok())
            == Some(INDEX_SCHEMA);
        if !schema_matches || source.as_deref() != Some(source_text.as_str()) || len < offset {
            drop(conn);
            return Ok(SessionIndex::rebuild(session, &self.path)?.summary);
        }
        let mut counts = match summary_from_meta(&conn, &self.path)? {
            Some(counts) => counts,
            None => {
                drop(conn);
                return Ok(SessionIndex::rebuild(session, &self.path)?.summary);
            }
        };
        if len == offset {
            return Ok(counts);
        }

        let mut file = std::fs::File::open(session).map_err(|error| AgentError::SessionIo {
            path: session.display().to_string(),
            message: error.to_string(),
        })?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| AgentError::SessionIo {
                path: session.display().to_string(),
                message: error.to_string(),
            })?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|error| AgentError::SessionIo {
                path: session.display().to_string(),
                message: error.to_string(),
            })?;
        let complete_end = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        if complete_end == 0 {
            return Ok(counts);
        }
        let text = std::str::from_utf8(&bytes[..complete_end]).map_err(|error| {
            AgentError::SessionParse {
                path: session.display().to_string(),
                line: 0,
                message: error.to_string(),
            }
        })?;
        let mut records = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let record: crate::session::SessionRecord =
                serde_json::from_str(line).map_err(|error| AgentError::SessionParse {
                    path: session.display().to_string(),
                    line: 0,
                    message: error.to_string(),
                })?;
            if record.schema != crate::session::SESSION_SCHEMA {
                return Err(AgentError::SessionSchema {
                    path: session.display().to_string(),
                    found: record.schema,
                    expected: crate::session::SESSION_SCHEMA,
                });
            }
            if record.seq <= counts.last_seq {
                return Err(AgentError::SessionParse {
                    path: session.display().to_string(),
                    line: 0,
                    message: format!("seq {} is not greater than {}", record.seq, counts.last_seq),
                });
            }
            records.push(record);
        }
        if records.is_empty() {
            return Ok(counts);
        }

        let transaction = conn
            .transaction()
            .map_err(|error| index_error(&self.path, error))?;
        ingest(&transaction, &self.path, &records, &mut counts)?;
        let meta = [
            ("last_seq", counts.last_seq.to_string()),
            ("offset", (offset + complete_end as u64).to_string()),
            ("records", counts.records.to_string()),
            ("turns", counts.turns.to_string()),
            ("tool_calls", counts.tool_calls.to_string()),
            ("gate_chains", counts.gate_chains.to_string()),
        ];
        for (key, value) in meta {
            transaction
                .execute(
                    "UPDATE meta SET value = ?2 WHERE key = ?1",
                    params![key, value],
                )
                .map_err(|error| index_error(&self.path, error))?;
        }
        transaction
            .commit()
            .map_err(|error| index_error(&self.path, error))?;
        Ok(counts)
    }

    /// 按日志重建到临时库，再与现有投影逐行比较；不会改动现有投影。
    pub fn verify(session: &Path, index: &Path) -> Result<VerifyReport, AgentError> {
        let scratch = staged_path(index);
        remove_projection(&scratch)?;
        let expected = build(session, &scratch)?;
        let result = (|| -> Result<VerifyReport, AgentError> {
            if !index.is_file() {
                return Ok(VerifyReport {
                    matches: false,
                    expected: expected.clone(),
                    actual: None,
                    detail: "projection is missing".into(),
                });
            }
            let existing = SessionIndex::open(index);
            let actual = existing.summary()?;
            if actual != expected {
                return Ok(VerifyReport {
                    matches: false,
                    expected,
                    actual: Some(actual),
                    detail: "summary differs".into(),
                });
            }
            let expected_rows = dump(
                &Connection::open(&scratch).map_err(|error| AgentError::SessionIo {
                    path: scratch.display().to_string(),
                    message: format!("session index: {error}"),
                })?,
                &scratch,
            )?;
            let actual_rows = existing.dump()?;
            let matches = expected_rows == actual_rows;
            Ok(VerifyReport {
                matches,
                expected,
                actual: Some(actual),
                detail: if matches {
                    "projection matches the session log".into()
                } else {
                    format!(
                        "rows differ (expected {}, actual {})",
                        expected_rows.len(),
                        actual_rows.len()
                    )
                },
            })
        })();
        let _ = remove_projection(&scratch);
        result
    }

    /// 现有投影的全量行转储，用于逐行一致性比较。
    pub fn dump(&self) -> Result<Vec<String>, AgentError> {
        if !self.path.is_file() {
            return Err(self.error("projection is missing; rebuild it first"));
        }
        let conn = self.connection()?;
        dump(&conn, &self.path)
    }

    fn connection(&self) -> Result<Connection, AgentError> {
        // SQLite 打开路径会跟随符号链接；投影被换成链接时拒绝，避免读写别处。
        if std::fs::symlink_metadata(&self.path)
            .map(|metadata| crate::tools::is_reparse_point(&metadata))
            .unwrap_or(false)
        {
            return Err(self.error("projection is a symlink"));
        }
        Connection::open(&self.path).map_err(|error| self.error(format!("open: {error}")))
    }

    fn error(&self, message: impl std::fmt::Display) -> AgentError {
        AgentError::SessionIo {
            path: self.path.display().to_string(),
            message: format!("session index: {message}"),
        }
    }
}

fn build(session: &Path, index: &Path) -> Result<IndexSummary, AgentError> {
    let (records, offset) = SessionLog::open(session)?.load_with_offset()?;
    let mut conn = Connection::open(index).map_err(|error| AgentError::SessionIo {
        path: index.display().to_string(),
        message: format!("session index: open: {error}"),
    })?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|error| index_error(index, error))?;
    let transaction = conn
        .transaction()
        .map_err(|error| index_error(index, error))?;
    let mut counts = IndexSummary {
        schema: INDEX_SCHEMA,
        ..IndexSummary::default()
    };
    ingest(&transaction, index, &records, &mut counts)?;
    let meta = [
        ("schema", INDEX_SCHEMA.to_string()),
        ("source", session.display().to_string()),
        ("last_seq", counts.last_seq.to_string()),
        ("offset", offset.to_string()),
        ("records", counts.records.to_string()),
        ("turns", counts.turns.to_string()),
        ("tool_calls", counts.tool_calls.to_string()),
        ("gate_chains", counts.gate_chains.to_string()),
    ];
    for (key, value) in meta {
        transaction
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![key, value],
            )
            .map_err(|error| index_error(index, error))?;
    }
    transaction
        .commit()
        .map_err(|error| index_error(index, error))?;
    Ok(counts)
}

/// 把一批已解析记录写入投影，并同步更新内存中的计数。
fn ingest(
    conn: &Connection,
    index: &Path,
    records: &[crate::session::SessionRecord],
    counts: &mut IndexSummary,
) -> Result<(), AgentError> {
    let mut turn = counts.turns as u64;
    for record in records {
        if record.seq <= counts.last_seq {
            return Err(AgentError::SessionParse {
                path: index.display().to_string(),
                line: 0,
                message: format!("seq {} is not greater than {}", record.seq, counts.last_seq),
            });
        }
        counts.last_seq = record.seq;
        counts.records += 1;
        let (kind, tool, passed, gate_status) = describe(&record.event);
        if tool.is_some() {
            counts.tool_calls += 1;
        }
        if kind == "gate_chain" {
            counts.gate_chains += 1;
        }
        let detail = gate_chain_detail(&record.event)?;
        if let SessionEvent::TurnStarted { task, .. } = &record.event {
            turn += 1;
            counts.turns += 1;
            conn.execute(
                "INSERT INTO turns (turn, task, started_seq) VALUES (?1, ?2, ?3)",
                params![turn as i64, task, record.seq as i64],
            )
            .map_err(|error| index_error(index, error))?;
        } else if let SessionEvent::TurnFinished {
            steps,
            complete,
            metrics,
        } = &record.event
        {
            let metrics = metrics
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|error| AgentError::SessionIo {
                    path: index.display().to_string(),
                    message: format!("session index: metrics json: {error}"),
                })?;
            conn.execute(
                "UPDATE turns SET finished_seq = ?2, steps = ?3, complete = ?4, metrics = ?5 \
                 WHERE turn = ?1",
                params![
                    turn as i64,
                    record.seq as i64,
                    *steps as i64,
                    if *complete { 1 } else { 0 },
                    metrics
                ],
            )
            .map_err(|error| index_error(index, error))?;
        }
        conn.execute(
            "INSERT INTO records (seq, turn, kind, tool, passed, gate_status, detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                record.seq as i64,
                turn as i64,
                kind,
                tool,
                passed.map(|passed| if passed { 1 } else { 0 }),
                gate_status,
                detail
            ],
        )
        .map_err(|error| index_error(index, error))?;
    }
    Ok(())
}

/// 门链事件落成完整判定摘要，供 `session-status` 直接读最新一条。
/// 其他事件不落 detail，避免把工具输出等敏感正文复制进投影。
fn gate_chain_detail(event: &SessionEvent) -> Result<Option<String>, AgentError> {
    let Some(record) = gate_chain_record(event) else {
        return Ok(None);
    };
    serde_json::to_string(&record)
        .map(Some)
        .map_err(|error| AgentError::SessionIo {
            path: "session index".into(),
            message: format!("gate chain json: {error}"),
        })
}

/// 事件到投影列的映射；`kind` 与 JSONL 里的 `type` 保持一致。
fn describe(event: &SessionEvent) -> (&'static str, Option<String>, Option<bool>, Option<String>) {
    match event {
        SessionEvent::TurnStarted { .. } => ("turn_started", None, None, None),
        SessionEvent::Proposal { .. } => ("proposal", None, None, None),
        SessionEvent::ToolRequested { request, .. } => {
            ("tool_requested", Some(request.tool.clone()), None, None)
        }
        SessionEvent::PlanPatched { .. } => ("plan_patched", None, None, None),
        SessionEvent::ToolCompleted { outcome, .. } => (
            "tool_completed",
            Some(outcome.tool.clone()),
            Some(outcome.passed),
            None,
        ),
        SessionEvent::PrefixChanged { .. } => ("prefix_changed", None, None, None),
        SessionEvent::ContextCompacted { .. } => ("context_compacted", None, None, None),
        SessionEvent::ContextFreshnessRecovered { .. } => {
            ("context_freshness_recovered", None, None, None)
        }
        SessionEvent::CompletionClaimed { .. } => ("completion_claimed", None, None, None),
        SessionEvent::Judgment { .. } => ("judgment", None, None, None),
        SessionEvent::TurnFinished { .. } => ("turn_finished", None, None, None),
        SessionEvent::TurnCancelled { .. } => ("turn_cancelled", None, None, None),
        SessionEvent::GateChain { status, .. } => ("gate_chain", None, None, Some(status.clone())),
        SessionEvent::CreditObserved { .. } => ("credit_observed", None, None, None),
        SessionEvent::PolicyDecided { .. } => ("policy_decided", None, None, None),
    }
}

fn meta_value(conn: &Connection, path: &Path, key: &str) -> Result<Option<String>, AgentError> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(|error| index_error(path, error))
}

fn summary_from_meta(conn: &Connection, path: &Path) -> Result<Option<IndexSummary>, AgentError> {
    let Some(schema) = meta_value(conn, path, "schema")? else {
        return Ok(None);
    };
    let Some(records) = meta_value(conn, path, "records")? else {
        return Ok(None);
    };
    let Some(turns) = meta_value(conn, path, "turns")? else {
        return Ok(None);
    };
    let Some(tool_calls) = meta_value(conn, path, "tool_calls")? else {
        return Ok(None);
    };
    let Some(gate_chains) = meta_value(conn, path, "gate_chains")? else {
        return Ok(None);
    };
    let Some(last_seq) = meta_value(conn, path, "last_seq")? else {
        return Ok(None);
    };
    Ok(Some(IndexSummary {
        schema: schema.parse().unwrap_or(0),
        records: records.parse().unwrap_or(0),
        turns: turns.parse().unwrap_or(0),
        tool_calls: tool_calls.parse().unwrap_or(0),
        gate_chains: gate_chains.parse().unwrap_or(0),
        last_seq: last_seq.parse().unwrap_or(0),
    }))
}

fn summarize(conn: &Connection, path: &Path) -> Result<IndexSummary, AgentError> {
    let schema: String = conn
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |row| {
            row.get(0)
        })
        .map_err(|error| index_error(path, error))?;
    let records = count(conn, path, "records")?;
    let turns = count(conn, path, "turns")?;
    let tool_calls = conn
        .query_row(
            "SELECT count(*) FROM records WHERE tool IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| index_error(path, error))? as usize;
    let gate_chains = conn
        .query_row(
            "SELECT count(*) FROM records WHERE kind = 'gate_chain'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|error| index_error(path, error))? as usize;
    let last_seq = conn
        .query_row("SELECT coalesce(max(seq), 0) FROM records", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|error| index_error(path, error))? as u64;
    Ok(IndexSummary {
        schema: schema.parse().unwrap_or(0),
        records,
        turns,
        tool_calls,
        gate_chains,
        last_seq,
    })
}

fn count(conn: &Connection, path: &Path, table: &str) -> Result<usize, AgentError> {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|count| count as usize)
    .map_err(|error| index_error(path, error))
}

fn dump(conn: &Connection, path: &Path) -> Result<Vec<String>, AgentError> {
    let mut rows = Vec::new();
    {
        let mut statement = conn
            .prepare(
                "SELECT seq, turn, kind, tool, passed, gate_status, detail \
                 FROM records ORDER BY seq",
            )
            .map_err(|error| index_error(path, error))?;
        let mut query = statement
            .query([])
            .map_err(|error| index_error(path, error))?;
        while let Some(row) = query.next().map_err(|error| index_error(path, error))? {
            rows.push(format!(
                "r|{}|{}|{}|{}|{}|{}|{}",
                row.get::<_, i64>(0)
                    .map_err(|error| index_error(path, error))?,
                row.get::<_, i64>(1)
                    .map_err(|error| index_error(path, error))?,
                row.get::<_, String>(2)
                    .map_err(|error| index_error(path, error))?,
                row.get::<_, Option<String>>(3)
                    .map_err(|error| index_error(path, error))?
                    .unwrap_or_default(),
                row.get::<_, Option<i64>>(4)
                    .map_err(|error| index_error(path, error))?
                    .map_or(String::new(), |value| value.to_string()),
                row.get::<_, Option<String>>(5)
                    .map_err(|error| index_error(path, error))?
                    .unwrap_or_default(),
                row.get::<_, Option<String>>(6)
                    .map_err(|error| index_error(path, error))?
                    .unwrap_or_default(),
            ));
        }
    }
    let mut statement = conn
        .prepare(
            "SELECT turn, task, started_seq, finished_seq, steps, complete, metrics \
             FROM turns ORDER BY turn",
        )
        .map_err(|error| index_error(path, error))?;
    let mut query = statement
        .query([])
        .map_err(|error| index_error(path, error))?;
    while let Some(row) = query.next().map_err(|error| index_error(path, error))? {
        rows.push(format!(
            "t|{}|{}|{}|{}|{}|{}|{}",
            row.get::<_, i64>(0)
                .map_err(|error| index_error(path, error))?,
            row.get::<_, String>(1)
                .map_err(|error| index_error(path, error))?,
            row.get::<_, i64>(2)
                .map_err(|error| index_error(path, error))?,
            row.get::<_, Option<i64>>(3)
                .map_err(|error| index_error(path, error))?
                .map_or(String::new(), |value| value.to_string()),
            row.get::<_, Option<i64>>(4)
                .map_err(|error| index_error(path, error))?
                .map_or(String::new(), |value| value.to_string()),
            row.get::<_, Option<i64>>(5)
                .map_err(|error| index_error(path, error))?
                .map_or(String::new(), |value| value.to_string()),
            row.get::<_, Option<String>>(6)
                .map_err(|error| index_error(path, error))?
                .unwrap_or_default(),
        ));
    }
    Ok(rows)
}

fn staged_path(index: &Path) -> PathBuf {
    let name = index.file_name().map_or_else(
        || "index.db".into(),
        |name| name.to_string_lossy().to_string(),
    );
    index.with_file_name(format!("{name}.rebuild.{}", std::process::id()))
}

fn remove_projection(path: &Path) -> Result<(), AgentError> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let target = PathBuf::from(format!("{}{suffix}", path.display()));
        match std::fs::remove_file(&target) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(AgentError::SessionIo {
                    path: target.display().to_string(),
                    message: format!("session index: remove: {error}"),
                });
            }
        }
    }
    Ok(())
}

fn index_error(path: &Path, error: rusqlite::Error) -> AgentError {
    AgentError::SessionIo {
        path: path.display().to_string(),
        message: format!("session index: {error}"),
    }
}
