//! SSE 帧编码：把 [`LibraryEvent`] 编成 `text/event-stream` 帧。
//!
//! 传输层只需要 write 这些字符串；这里不做 socket、不做并发。
//! 帧格式固定为 `id` + `event` + `data`，心跳用注释行，重连由前端按 `status-full` 兜底。

use serde_json::Value;

use crate::session_library::LibraryEvent;

/// 事件帧：`id` 单调递增，`event` 取事件自带的 snake_case 名，`data` 为完整 JSON。
pub fn encode_event(event: &LibraryEvent, id: u64) -> Result<String, serde_json::Error> {
    let value = serde_json::to_value(event)?;
    let name = event_name(&value);
    let data = serde_json::to_string(&value)?;
    Ok(format!("id: {id}\nevent: {name}\ndata: {data}\n\n"))
}

/// 心跳帧：注释行，前端不得当作事件。
pub fn heartbeat() -> &'static str {
    ": ping\n\n"
}

/// 重连提示帧：告诉前端先拉全量再继续消费。
pub fn reconnect_hint(status_full_path: &str) -> String {
    format!(": reconnect; fetch {status_full_path}\n\n")
}

fn event_name(value: &Value) -> &str {
    value
        .get("event")
        .and_then(Value::as_str)
        .unwrap_or("message")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_library::{
        AttendStatus, ChatMessage, Conflict, ConflictLevel, ConflictType, ContextMissItem,
        LibraryEvent, LibraryRef, LibraryTask, MessageLabel, MessageRole, TaskStatus,
    };

    fn library() -> LibraryRef {
        LibraryRef::new("lib-a", "主库 A", "knowledge_base", "1.0")
    }

    #[test]
    fn encodes_library_changed_with_id_and_name() {
        let event = LibraryEvent::LibraryChanged {
            session_id: "s1".into(),
            library: library(),
        };
        let frame = encode_event(&event, 7).unwrap();
        assert!(frame.starts_with("id: 7\nevent: library_changed\ndata: "));
        assert!(frame.ends_with("\n\n"));
        let data = frame
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let value: Value = serde_json::from_str(data).unwrap();
        assert_eq!(value["session_id"], "s1");
        assert_eq!(value["library"]["name"], "主库 A");
        // 中文按 UTF-8 保留，不做 \\u 转义。
        assert!(data.contains("主库 A"));
    }

    #[test]
    fn encodes_state_update_with_tasks() {
        let event = LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: vec![LibraryTask {
                task_id: "t1".into(),
                status: TaskStatus::Indexing,
                desc: "重建索引".into(),
                progress: Some(0.25),
                start_at: 1,
            }],
        };
        let frame = encode_event(&event, 8).unwrap();
        assert!(frame.contains("event: state_update"));
        assert!(frame.contains("\"status\":\"indexing\""));
    }

    #[test]
    fn encodes_conflict_miss_and_message_events() {
        let conflict = Conflict {
            conflict_id: "c1".into(),
            conflict_type: ConflictType::Schema,
            level: ConflictLevel::Error,
            target_library_id: "lib-b".into(),
            message: "字段类型不一致".into(),
            created_at: 1,
            resolved: false,
        };
        assert!(
            encode_event(
                &LibraryEvent::ConflictChange {
                    session_id: "s1".into(),
                    conflicts: vec![conflict],
                },
                9
            )
            .unwrap()
            .contains("event: conflict_change")
        );

        let item = ContextMissItem {
            item_id: "i1".into(),
            title: "不要改 public API".into(),
            source_library_id: "lib-a".into(),
            attend_status: AttendStatus::Missed,
            reason: "回复未提及".into(),
        };
        assert!(
            encode_event(
                &LibraryEvent::MissDetectUpdate {
                    session_id: "s1".into(),
                    items: vec![item],
                },
                10
            )
            .unwrap()
            .contains("event: miss_detect_update")
        );

        let message = ChatMessage {
            msg_id: "m1".into(),
            role: MessageRole::Model,
            label: MessageLabel::ReviewInject,
            content: "提醒".into(),
            ref_item_ids: vec!["i1".into()],
        };
        let frame = encode_event(
            &LibraryEvent::MessageNew {
                session_id: "s1".into(),
                message,
            },
            11,
        )
        .unwrap();
        assert!(frame.contains("event: message_new"));
        assert!(frame.contains("\"label\":\"review_inject\""));
    }

    #[test]
    fn heartbeat_is_a_comment_frame() {
        assert_eq!(heartbeat(), ": ping\n\n");
    }

    #[test]
    fn reconnect_hint_points_at_status_full() {
        let hint = reconnect_hint("/api/session/s1/status-full");
        assert!(hint.starts_with(": reconnect;"));
        assert!(hint.ends_with("\n\n"));
        assert!(hint.contains("/api/session/s1/status-full"));
    }

    #[test]
    fn ids_are_monotonic_in_frames() {
        let event = LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: Vec::new(),
        };
        let first = encode_event(&event, 1).unwrap();
        let second = encode_event(&event, 2).unwrap();
        assert!(first.starts_with("id: 1\n"));
        assert!(second.starts_with("id: 2\n"));
    }
}
