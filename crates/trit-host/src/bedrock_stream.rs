//! Bedrock Converse 的 AWS event stream 解码与增量组装。
//!
//! `/converse-stream` 返回的不是 SSE，而是 `application/vnd.amazon.eventstream`：
//!
//! ```text
//! total_len(u32 BE) | headers_len(u32 BE) | prelude_crc(u32 BE) | headers | payload | message_crc(u32 BE)
//! ```
//!
//! 本模块校验两层 CRC32（prelude 与整帧）、限制单帧大小，并把 `:event-type`
//! 事件映射成 `ProviderStreamEvent`，最后组装成 `ProviderResponse`。
//! 未知事件类型与未知 header 忽略（向前兼容），异常帧 fail-closed。

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};

use serde_json::{Value, json};
use trit_reasonix::HostUsage;

use crate::AgentError;
use crate::openai::{accumulate_bounded, non_empty, parse_message};
use crate::provider_stream::ProviderStreamEvent;

/// 单帧上限；流式事件不该接近这个量级。
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// 最小帧：prelude 12 + message crc 4。
const MIN_FRAME_BYTES: usize = 16;
/// header 区上限。
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// 一个 event-stream header 值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderValue {
    Bool(bool),
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Bytes(Vec<u8>),
    String(String),
    Timestamp(i64),
    Uuid([u8; 16]),
}

/// 解出的一帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamFrame {
    pub headers: BTreeMap<String, HeaderValue>,
    pub payload: Vec<u8>,
}

impl EventStreamFrame {
    pub fn header(&self, name: &str) -> Option<&HeaderValue> {
        self.headers.get(name)
    }

    pub fn string_header(&self, name: &str) -> Option<&str> {
        match self.headers.get(name) {
            Some(HeaderValue::String(value)) => Some(value),
            _ => None,
        }
    }

    pub fn json(&self) -> Result<Value, AgentError> {
        if self.payload.is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_slice(&self.payload)
            .map_err(|error| AgentError::Provider(format!("bad event payload json: {error}")))
    }
}

/// 逐帧读取；读到干净的 EOF 返回 `Ok(())`，半帧或 CRC 不符返回错误。
pub fn read_event_stream<R, F>(mut reader: R, mut on_frame: F) -> Result<(), AgentError>
where
    R: Read,
    F: FnMut(EventStreamFrame) -> Result<(), AgentError>,
{
    loop {
        let mut head = [0u8; 4];
        match reader.read_exact(&mut head) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => {
                return Err(AgentError::Provider(format!(
                    "read event stream prelude: {error}"
                )));
            }
        }
        let total = u32::from_be_bytes(head) as usize;
        if !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&total) {
            return Err(AgentError::Provider(format!(
                "event stream frame length {total} is out of range"
            )));
        }
        let mut rest = vec![0u8; total - 4];
        reader.read_exact(&mut rest).map_err(|error| {
            AgentError::Provider(format!("read event stream frame ({total} bytes): {error}"))
        })?;
        let frame = decode_frame(&head, &rest)?;
        on_frame(frame)?;
    }
}

fn decode_frame(head: &[u8; 4], rest: &[u8]) -> Result<EventStreamFrame, AgentError> {
    let total = u32::from_be_bytes(*head) as usize;
    debug_assert_eq!(rest.len(), total - 4);

    let headers_len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
    let prelude_crc = u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
    let mut prelude = Vec::with_capacity(8);
    prelude.extend_from_slice(head);
    prelude.extend_from_slice(&rest[..4]);
    if crc32(&prelude) != prelude_crc {
        return Err(AgentError::Provider(
            "event stream prelude crc mismatch".into(),
        ));
    }
    if headers_len > MAX_HEADER_BYTES || headers_len > total - MIN_FRAME_BYTES {
        return Err(AgentError::Provider(format!(
            "event stream headers length {headers_len} is out of range"
        )));
    }

    let payload_start = 8 + headers_len;
    // `rest` 从 total_len 之后开始，末尾 4 字节是 message crc。
    let payload_end = rest.len() - 4;
    let message_crc = u32::from_be_bytes([
        rest[rest.len() - 4],
        rest[rest.len() - 3],
        rest[rest.len() - 2],
        rest[rest.len() - 1],
    ]);
    let mut full = Vec::with_capacity(total);
    full.extend_from_slice(head);
    full.extend_from_slice(rest);
    if crc32(&full[..total - 4]) != message_crc {
        return Err(AgentError::Provider(
            "event stream message crc mismatch".into(),
        ));
    }

    let headers = parse_headers(&rest[8..8 + headers_len])?;
    Ok(EventStreamFrame {
        headers,
        payload: rest[payload_start..payload_end].to_vec(),
    })
}

fn parse_headers(bytes: &[u8]) -> Result<BTreeMap<String, HeaderValue>, AgentError> {
    let mut headers = BTreeMap::new();
    let mut index = 0;
    while index < bytes.len() {
        let name_len = bytes[index] as usize;
        index += 1;
        let name = read_str(bytes, &mut index, name_len, "header name")?;
        let kind = *bytes
            .get(index)
            .ok_or_else(|| AgentError::Provider("truncated event stream header".into()))?;
        index += 1;
        let value = match kind {
            0 => HeaderValue::Bool(true),
            1 => HeaderValue::Bool(false),
            2 => {
                let value = read_i8(bytes, &mut index)?;
                HeaderValue::Byte(value)
            }
            3 => {
                let value = read_i16(bytes, &mut index)?;
                HeaderValue::Short(value)
            }
            4 => {
                let value = read_i32(bytes, &mut index)?;
                HeaderValue::Int(value)
            }
            5 => {
                let value = read_i64(bytes, &mut index)?;
                HeaderValue::Long(value)
            }
            6 => {
                let len = read_u16(bytes, &mut index)? as usize;
                let value = read_bytes(bytes, &mut index, len, "byte array")?;
                HeaderValue::Bytes(value)
            }
            7 => {
                let len = read_u16(bytes, &mut index)? as usize;
                HeaderValue::String(read_str(bytes, &mut index, len, "string header")?)
            }
            8 => {
                let value = read_i64(bytes, &mut index)?;
                HeaderValue::Timestamp(value)
            }
            9 => {
                let value = read_bytes(bytes, &mut index, 16, "uuid header")?;
                let mut uuid = [0u8; 16];
                uuid.copy_from_slice(&value);
                HeaderValue::Uuid(uuid)
            }
            other => {
                return Err(AgentError::Provider(format!(
                    "unknown event stream header type {other}"
                )));
            }
        };
        headers.insert(name, value);
    }
    Ok(headers)
}

fn read_bytes(
    bytes: &[u8],
    index: &mut usize,
    len: usize,
    what: &str,
) -> Result<Vec<u8>, AgentError> {
    let end = index.saturating_add(len);
    let slice = bytes.get(*index..end).ok_or_else(|| {
        AgentError::Provider(format!("truncated event stream {what}: need {len} bytes"))
    })?;
    *index = end;
    Ok(slice.to_vec())
}

fn read_str(bytes: &[u8], index: &mut usize, len: usize, what: &str) -> Result<String, AgentError> {
    let raw = read_bytes(bytes, index, len, what)?;
    String::from_utf8(raw)
        .map_err(|error| AgentError::Provider(format!("event stream {what} is not utf-8: {error}")))
}

fn read_u16(bytes: &[u8], index: &mut usize) -> Result<u16, AgentError> {
    let raw = read_bytes(bytes, index, 2, "u16")?;
    Ok(u16::from_be_bytes([raw[0], raw[1]]))
}

fn read_i8(bytes: &[u8], index: &mut usize) -> Result<i8, AgentError> {
    let raw = read_bytes(bytes, index, 1, "i8")?;
    Ok(raw[0] as i8)
}

fn read_i16(bytes: &[u8], index: &mut usize) -> Result<i16, AgentError> {
    let raw = read_bytes(bytes, index, 2, "i16")?;
    Ok(i16::from_be_bytes([raw[0], raw[1]]))
}

fn read_i32(bytes: &[u8], index: &mut usize) -> Result<i32, AgentError> {
    let raw = read_bytes(bytes, index, 4, "i32")?;
    Ok(i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn read_i64(bytes: &[u8], index: &mut usize) -> Result<i64, AgentError> {
    let raw = read_bytes(bytes, index, 8, "i64")?;
    Ok(i64::from_be_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

/// IEEE CRC32（多项式 `0xEDB88320`，初值与终值都取反）。
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[derive(Debug, Clone, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// 把 Bedrock 流事件组装成最终响应。
#[derive(Debug, Clone, Default)]
pub struct BedrockStreamAssembler {
    text: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, PendingToolCall>,
    usage: Option<HostUsage>,
    stop_reason: Option<String>,
    frames: usize,
}

impl BedrockStreamAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_frame(
        &mut self,
        frame: &EventStreamFrame,
    ) -> Result<Vec<ProviderStreamEvent>, AgentError> {
        self.frames += 1;
        let message_type = frame.string_header(":message-type");
        if message_type == Some("exception") {
            let kind = frame
                .string_header(":exception-type")
                .unwrap_or("exception")
                .to_owned();
            let payload = frame.json()?;
            let message = payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| payload.to_string());
            return Err(AgentError::Provider(format!(
                "bedrock stream exception ({kind}): {message}"
            )));
        }

        let event_type = frame.string_header(":event-type").unwrap_or_default();
        let payload = frame.json()?;
        let mut events = Vec::new();
        match event_type {
            "messageStart" | "contentBlockStop" => {}
            "contentBlockStart" => {
                let index = block_index(&payload);
                if let Some(tool_use) = payload.pointer("/start/toolUse") {
                    let id = tool_use
                        .get("toolUseId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let name = tool_use
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let pending = self.tool_calls.entry(index).or_default();
                    if let Some(id) = &id {
                        if pending.id.is_empty() {
                            pending.id = id.clone();
                        } else if pending.id != *id {
                            return Err(AgentError::Provider(format!(
                                "bedrock stream tool call {index} changed id from {} to {id}",
                                pending.id
                            )));
                        }
                    }
                    if let Some(name) = &name {
                        if pending.name.is_empty() {
                            pending.name = name.clone();
                        } else if pending.name != *name {
                            return Err(AgentError::Provider(format!(
                                "bedrock stream tool call {index} changed name from {} to {name}",
                                pending.name
                            )));
                        }
                    }
                    events.push(ProviderStreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments: String::new(),
                    });
                }
            }
            "contentBlockDelta" => {
                let index = block_index(&payload);
                if let Some(text) = payload.pointer("/delta/text").and_then(Value::as_str) {
                    accumulate_bounded(&mut self.text, text, "文本")?;
                    events.push(ProviderStreamEvent::TextDelta(text.to_owned()));
                }
                if let Some(text) = reasoning_text(&payload) {
                    accumulate_bounded(&mut self.reasoning, text, "推理")?;
                    events.push(ProviderStreamEvent::ReasoningDelta(text.to_owned()));
                }
                if let Some(input) = tool_input(&payload) {
                    let pending = self.tool_calls.entry(index).or_default();
                    accumulate_bounded(&mut pending.arguments, &input, "工具参数")?;
                    events.push(ProviderStreamEvent::ToolCallDelta {
                        index,
                        id: None,
                        name: None,
                        arguments: input,
                    });
                }
            }
            "messageStop" => {
                let reason = payload
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.stop_reason = reason.clone();
                events.push(ProviderStreamEvent::Finish { reason });
            }
            "metadata" => {
                if let Some(usage) = payload.get("usage") {
                    let usage = usage_from_value(usage);
                    self.usage = Some(usage);
                    events.push(ProviderStreamEvent::Usage(usage));
                }
            }
            // 未知事件类型忽略，保证上游新增事件不会打断已有流。
            _ => {}
        }
        Ok(events)
    }

    pub fn finish(self, tools: &[crate::ToolSpec]) -> Result<crate::ProviderResponse, AgentError> {
        if self.frames == 0 {
            return Err(AgentError::Provider("empty bedrock event stream".into()));
        }
        if self.stop_reason.is_none() {
            return Err(AgentError::Provider(
                "bedrock event stream ended without messageStop".into(),
            ));
        }
        let mut calls = Vec::with_capacity(self.tool_calls.len());
        for (index, pending) in self.tool_calls {
            if pending.name.is_empty() {
                return Err(AgentError::Provider(format!(
                    "bedrock stream tool call {index} missing name"
                )));
            }
            let arguments = if pending.arguments.trim().is_empty() {
                Value::Null
            } else {
                serde_json::from_str(&pending.arguments).map_err(|error| {
                    AgentError::Provider(format!("bad bedrock streamed tool arguments: {error}"))
                })?
            };
            calls.push(json!({
                // 缺省 id 留空，交给 parse_message 统一分配：自己编的 `call-N` 会和模型显式 id 撞名。
                "id": pending.id,
                "function": {"name": pending.name, "arguments": arguments}
            }));
        }
        let message = json!({"tool_calls": calls});
        let (tool_calls, completion) = parse_message(&message, tools)?;
        Ok(crate::ProviderResponse {
            tool_calls,
            completion,
            usage: self.usage.unwrap_or_else(|| HostUsage {
                estimated: true,
                ..HostUsage::default()
            }),
            prefix: None,
            context: None,
            text: non_empty(Some(self.text.as_str())),
            reasoning: non_empty(Some(self.reasoning.as_str())),
        })
    }
}

fn block_index(payload: &Value) -> usize {
    payload
        .get("contentBlockIndex")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
}

fn reasoning_text(payload: &Value) -> Option<&str> {
    payload
        .pointer("/delta/reasoningContent/text")
        .or_else(|| payload.pointer("/delta/reasoning_content/text"))
        .and_then(Value::as_str)
}

fn tool_input(payload: &Value) -> Option<String> {
    match payload.pointer("/delta/toolUse/input") {
        Some(Value::String(input)) => Some(input.clone()),
        Some(value) if !value.is_null() => Some(value.to_string()),
        _ => None,
    }
}

/// 与同步 Converse 口径一致：只说 prompt/completion；缓存命中不编造。
fn usage_from_value(usage: &Value) -> HostUsage {
    let prompt = usage.get("inputTokens").and_then(Value::as_u64);
    let completion = usage.get("outputTokens").and_then(Value::as_u64);
    let estimated = prompt.is_none() || completion.is_none();
    let prompt_tokens = prompt.unwrap_or(0);
    HostUsage {
        prompt_tokens,
        completion_tokens: completion.unwrap_or(0),
        cache_hit_tokens: 0,
        cache_miss_tokens: prompt_tokens,
        estimated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn encode_frame(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut header_bytes = Vec::new();
        for (name, value) in headers {
            header_bytes.push(name.len() as u8);
            header_bytes.extend_from_slice(name.as_bytes());
            header_bytes.push(7); // string
            header_bytes.extend_from_slice(&(value.len() as u16).to_be_bytes());
            header_bytes.extend_from_slice(value.as_bytes());
        }
        let total = 12 + header_bytes.len() + payload.len() + 4;
        let mut frame = Vec::with_capacity(total);
        frame.extend_from_slice(&(total as u32).to_be_bytes());
        frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
        let prelude_crc = crc32(&frame);
        frame.extend_from_slice(&prelude_crc.to_be_bytes());
        frame.extend_from_slice(&header_bytes);
        frame.extend_from_slice(payload);
        let message_crc = crc32(&frame);
        frame.extend_from_slice(&message_crc.to_be_bytes());
        frame
    }

    fn event(event_type: &str, payload: Value) -> Vec<u8> {
        encode_frame(
            &[(":event-type", event_type)],
            payload.to_string().as_bytes(),
        )
    }

    #[test]
    fn decoder_reads_frames_and_checks_crc() {
        let mut bytes = Vec::new();
        bytes.extend(event("messageStart", json!({"role": "assistant"})));
        bytes.extend(event(
            "contentBlockDelta",
            json!({"contentBlockIndex": 0, "delta": {"text": "hi"}}),
        ));
        let mut frames = Vec::new();
        read_event_stream(Cursor::new(bytes), |frame| {
            frames.push(frame);
            Ok(())
        })
        .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].string_header(":event-type"), Some("messageStart"));
        assert_eq!(frames[1].json().unwrap()["delta"]["text"], "hi");
    }

    #[test]
    fn corrupted_frame_is_rejected() {
        let mut bytes = event("messageStart", json!({"role": "assistant"}));
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let error = read_event_stream(Cursor::new(bytes), |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("crc"), "{error}");
    }

    #[test]
    fn truncated_frame_is_rejected() {
        let bytes = event("messageStart", json!({"role": "assistant"}));
        let cut = &bytes[..bytes.len() - 3];
        let error = read_event_stream(Cursor::new(cut.to_vec()), |_| Ok(())).unwrap_err();
        assert!(
            error.to_string().contains("read event stream frame"),
            "{error}"
        );
    }

    #[test]
    fn assembler_collects_text_tool_call_and_usage() {
        let mut assembler = BedrockStreamAssembler::new();
        let mut events = Vec::new();
        for frame in [
            event("messageStart", json!({"role": "assistant"})),
            event(
                "contentBlockStart",
                json!({"contentBlockIndex": 1, "start": {"toolUse": {"toolUseId": "tool-1", "name": "read_file"}}}),
            ),
            event(
                "contentBlockDelta",
                json!({"contentBlockIndex": 0, "delta": {"text": "hello"}}),
            ),
            event(
                "contentBlockDelta",
                json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "{\"path\":"}}}),
            ),
            event(
                "contentBlockDelta",
                json!({"contentBlockIndex": 1, "delta": {"toolUse": {"input": "\"a.rs\"}"}}}),
            ),
            event("messageStop", json!({"stopReason": "tool_use"})),
            event(
                "metadata",
                json!({"usage": {"inputTokens": 10, "outputTokens": 4, "totalTokens": 14}}),
            ),
        ] {
            events.extend(assembler.push_frame(&decode_single(&frame)).unwrap());
        }
        assert!(matches!(
            events[0],
            ProviderStreamEvent::ToolCallDelta { index: 1, .. }
        ));
        assert!(matches!(&events[1], ProviderStreamEvent::TextDelta(text) if text == "hello"));
        assert!(matches!(
            &events[4],
            ProviderStreamEvent::Finish { reason: Some(reason) } if reason == "tool_use"
        ));
        let response = assembler.finish(&crate::default_tools()).unwrap();
        assert_eq!(response.text.as_deref(), Some("hello"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].tool, "read_file");
        assert_eq!(response.tool_calls[0].paths, vec!["a.rs"]);
        assert_eq!(response.usage.prompt_tokens, 10);
        assert!(!response.usage.estimated);
    }

    #[test]
    fn exception_headers_fail_closed() {
        let frame = decode_single(&encode_frame(
            &[
                (":exception-type", "validationException"),
                (":message-type", "exception"),
            ],
            br#"{"message":"bad model"}"#,
        ));
        let mut assembler = BedrockStreamAssembler::new();
        let error = assembler.push_frame(&frame).unwrap_err();
        assert!(error.to_string().contains("validationException"), "{error}");
        assert!(error.to_string().contains("bad model"), "{error}");
    }

    fn decode_single(bytes: &[u8]) -> EventStreamFrame {
        let mut frame = None;
        read_event_stream(Cursor::new(bytes.to_vec()), |decoded| {
            frame = Some(decoded);
            Ok(())
        })
        .unwrap();
        frame.unwrap()
    }
}
