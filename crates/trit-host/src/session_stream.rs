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

    fn decode(frames: &str) -> Vec<crate::SseEvent> {
        let mut events = Vec::new();
        crate::read_sse_events(frames.as_bytes(), |event| {
            events.push(event);
            Ok(())
        })
        .unwrap();
        events
    }

    #[test]
    fn frames_round_trip_through_the_sse_reader() {
        let event = LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: Vec::new(),
        };
        let frame = encode_event(&event, 42).unwrap();
        let events = decode(&frame);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("state_update"));
        assert_eq!(events[0].id.as_deref(), Some("42"));
        let value: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(value["session_id"], "s1");
    }

    #[test]
    fn heartbeat_and_reconnect_frames_dispatch_no_events() {
        let frames = format!("{}{}", heartbeat(), reconnect_hint("/api/s1/status-full"));
        assert!(decode(&frames).is_empty());
    }

    #[test]
    fn payload_with_newlines_stays_on_a_single_data_line() {
        let message = ChatMessage {
            msg_id: "m1".into(),
            role: MessageRole::Model,
            label: MessageLabel::ReviewInject,
            content: "line1\nline2 \"quoted\" 🚀".into(),
            ref_item_ids: Vec::new(),
        };
        let frame = encode_event(
            &LibraryEvent::MessageNew {
                session_id: "s1".into(),
                message,
            },
            3,
        )
        .unwrap();
        let data_lines: Vec<&str> = frame
            .lines()
            .filter(|line| line.starts_with("data: "))
            .collect();
        assert_eq!(data_lines.len(), 1);
        let value: Value =
            serde_json::from_str(data_lines[0].trim_start_matches("data: ")).unwrap();
        assert_eq!(value["message"]["content"], "line1\nline2 \"quoted\" 🚀");
        assert!(!frame.contains("line1\nline2"));
    }

    #[test]
    fn id_zero_and_u64_max_are_encoded_verbatim() {
        let event = LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: Vec::new(),
        };
        assert!(encode_event(&event, 0).unwrap().starts_with("id: 0\n"));
        assert!(
            encode_event(&event, u64::MAX)
                .unwrap()
                .starts_with(&format!("id: {}\n", u64::MAX))
        );
    }

    #[test]
    fn event_name_falls_back_to_message_without_an_event_tag() {
        let value = serde_json::json!({"session_id": "s1"});
        assert_eq!(event_name(&value), "message");
        let tagged = serde_json::json!({"event": "library_changed"});
        assert_eq!(event_name(&tagged), "library_changed");
    }

    #[test]
    fn empty_state_update_keeps_an_empty_tasks_array() {
        let event = LibraryEvent::StateUpdate {
            session_id: "s1".into(),
            tasks: Vec::new(),
        };
        let frame = encode_event(&event, 1).unwrap();
        assert!(frame.contains(r#""tasks":[]"#));
    }
}
