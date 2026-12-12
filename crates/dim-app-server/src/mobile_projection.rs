use dim_agent_runtime::{
    QueryComparison, QueryFilter, QueryOperand, QueryOutput, QueryPage, QuerySelect, QuerySpec,
    TimelineQuery, TimelineQueryReply, TimelineQueryScope,
};
use dim_agent_types::{
    AgentEvent, ContentBlock, EventKind, InputMessageData, InputMode, JsonObject, MessagePart,
    ToolCall, ToolContent, ToolResult, TurnOutcome, markup::runtime_context,
};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

mod questions;
pub use questions::MobileQuestionNotice;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileEvent {
    pub id: String,
    pub sequence: u64,
    pub create_at: u64,
    #[serde(flatten)]
    pub fact: MobileFact,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum MobileFact {
    User {
        text: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        submission_id: Option<String>,
    },
    InputRemoved {
        input_id: String,
    },
    SteerInserted {
        input_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        submission_id: Option<String>,
    },
    Text {
        request_id: String,
        delta: String,
    },
    Thinking {
        request_id: String,
        delta: String,
    },
    TurnStart {
        turn_id: String,
    },
    TurnEnd {
        turn_id: String,
        outcome: &'static str,
    },
    ToolCalls {
        request_id: String,
        calls: Vec<ToolCall>,
        dispatched: bool,
    },
    ToolStart {
        request_id: String,
        call_id: String,
        call_event_id: String,
    },
    ToolCompleted {
        request_id: String,
        result: MobileToolResult,
        call_event_id: String,
    },
    ToolResults {
        request_id: String,
        results: Vec<MobileToolResult>,
        #[serde(skip_serializing_if = "Option::is_none")]
        call_event_id: Option<String>,
    },
    Incomplete,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileToolResult {
    call_id: String,
    content: ToolContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_content: Option<JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolProjection {
    Portable,
    Display,
}

impl MobileToolResult {
    fn new(call_id: &str, result: &ToolResult, projection: ToolProjection) -> Option<Self> {
        let content_supported = match &result.content {
            ToolContent::Text(text) => portable_tool_text(text),
            ToolContent::Blocks(blocks) => blocks
                .iter()
                .all(|block| block.text().is_some_and(portable_tool_text)),
        };
        let content_supported = content_supported
            && !result
                .blob_refs
                .as_ref()
                .is_some_and(|blobs| !blobs.is_empty());
        if !content_supported && projection == ToolProjection::Portable {
            return None;
        }
        let structured_content = match result.structured_content.as_ref() {
            Some(fields) if portable_tool_fields(fields, &[]) => Some(fields.clone()),
            Some(fields)
                if result.is_error == Some(true) && portable_tool_fields(fields, &["code"]) =>
            {
                Some(fields.clone())
            }
            Some(fields) if questions::portable_answer(fields) => Some(fields.clone()),
            Some(fields) if projection == ToolProjection::Display => {
                inline_text_read_display_fields(fields)
                    .or_else(|| tool_result_display_fields(fields))
            }
            Some(fields) => Some(inline_text_read_display_fields(fields)?),
            None => None,
        };
        Some(Self {
            call_id: call_id.to_owned(),
            content: if content_supported {
                result.content.clone()
            } else {
                ToolContent::Text("Additional tool output is available on the host.".into())
            },
            structured_content,
            is_error: result.is_error,
        })
    }
}

fn tool_result_display_fields(fields: &JsonObject) -> Option<JsonObject> {
    if let Some(path) = fields.get("path").and_then(Value::as_str)
        && let Some(diff) = fields.get("diff").and_then(Value::as_str)
    {
        let file = Path::new(path).file_name()?.to_str()?;
        if !portable_tool_text(file) || file.contains('\\') {
            return None;
        }
        let mut display = JsonObject::from_iter([("path".into(), Value::from(file))]);
        if portable_tool_text(diff) {
            display.insert("diff".into(), Value::from(diff));
        }
        return Some(display);
    }
    fields
        .get("exitCode")
        .and_then(Value::as_i64)
        .map(|code| JsonObject::from_iter([("exitCode".into(), Value::from(code))]))
}

fn inline_text_read_display_fields(fields: &JsonObject) -> Option<JsonObject> {
    if !fields.keys().all(|key| {
        matches!(
            key.as_str(),
            "kind" | "path" | "size" | "revision" | "encoding" | "encodingSource" | "bom" | "eol"
        )
    }) || !matches!(fields.get("kind"), None | Some(Value::String(_)))
        || fields.get("kind").is_some_and(|kind| kind != "text")
        || fields
            .get("path")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        || !fields
            .get("revision")
            .and_then(Value::as_str)
            .is_some_and(|revision| {
                revision.len() == 64 && revision.bytes().all(|b| b.is_ascii_hexdigit())
            })
        || fields.get("encoding").and_then(Value::as_object).is_none()
        || fields
            .get("encodingSource")
            .and_then(Value::as_str)
            .is_none()
        || fields.get("bom").and_then(Value::as_str).is_none()
        || fields.get("eol").and_then(Value::as_str).is_none()
    {
        return None;
    }
    let size = fields.get("size")?.as_u64()?;
    Some(JsonObject::from_iter([
        ("kind".to_owned(), Value::String("text".to_owned())),
        ("size".to_owned(), Value::from(size)),
    ]))
}

fn portable_tool_text(text: &str) -> bool {
    !text.contains('\0') && text.split(|c: char| c.is_whitespace() || "\"'=`()[]{}<>,;|".contains(c)).all(|word| {
        let bytes = word.as_bytes();
        !word.starts_with('/')
            && !word.starts_with("\\\\")
            && !["file:", "blob:", "resource:", "img:"].into_iter().any(|scheme| {
                word.get(..scheme.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
            })
            && !matches!(bytes, [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
    })
}

fn portable_tool_fields(object: &JsonObject, text_fields: &[&str]) -> bool {
    object.iter().all(|(key, value)| {
        let field = key.replace('_', "").to_ascii_lowercase();
        !matches!(
            field.as_str(),
            "fileid"
                | "blobid"
                | "resourceid"
                | "resourceuri"
                | "imageid"
                | "attachmentid"
                | "absolutepath"
                | "outputpath"
        ) && !key.is_empty()
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && match value {
                Value::String(text) => {
                    text_fields.contains(&key.as_str()) && portable_tool_text(text)
                }
                Value::Array(values) => values.iter().all(portable_tool_value),
                Value::Object(object) => portable_tool_fields(object, &[]),
                _ => true,
            }
    })
}

fn portable_tool_value(value: &Value) -> bool {
    match value {
        Value::String(_) => false,
        Value::Array(values) => values.iter().all(portable_tool_value),
        Value::Object(object) => portable_tool_fields(object, &[]),
        _ => true,
    }
}

fn project_tool_calls(
    request_id: &str,
    calls: &[ToolCall],
    dispatched: bool,
    projection: ToolProjection,
) -> MobileFact {
    let calls = calls
        .iter()
        .map(|call| {
            if call.name == "ask_user" {
                return questions::portable_question(call).then(|| call.clone());
            }
            let fields: &[_] = match call.name.as_str() {
                "read" => &["path", "encoding"],
                "exec" => &["command", "title", "cwd"],
                "write" => &["path", "content"],
                "glob" | "grep" => &["pattern", "path", "glob"],
                "codemode" => &["code"],
                _ => &[],
            };
            if portable_tool_text(&call.name) && portable_tool_fields(&call.input, fields) {
                return Some(call.clone());
            }
            if projection == ToolProjection::Portable {
                return None;
            }
            let name = if portable_tool_text(&call.name) {
                call.name.clone()
            } else {
                "tool".into()
            };
            let display_fields: &[_] = match name.as_str() {
                "edit" | "read" | "write" => &["path"],
                "exec" => &["title", "command"],
                _ => &[],
            };
            let input = display_fields
                .iter()
                .filter_map(|&field| {
                    let text = call.input.get(field)?.as_str()?;
                    portable_tool_text(text).then(|| (field.into(), Value::from(text)))
                })
                .collect();
            Some(ToolCall {
                id: call.id.clone(),
                name,
                input,
            })
        })
        .collect::<Option<Vec<_>>>();
    match calls {
        Some(calls) => MobileFact::ToolCalls {
            request_id: request_id.to_owned(),
            calls,
            dispatched,
        },
        None => MobileFact::Incomplete,
    }
}

impl MobileEvent {
    pub async fn project<F, E>(
        event: &AgentEvent,
        read: impl FnOnce(TimelineQuery) -> F,
    ) -> Result<Option<Self>, E>
    where
        F: Future<Output = Result<TimelineQueryReply, E>>,
    {
        let EventKind::InputConsumed(consumed) = &event.kind else {
            return Ok(Self::with_tools(event, ToolProjection::Display));
        };
        let original = read(TimelineQuery {
            scope: TimelineQueryScope::Chain,
            from: None,
            through: Some(event.sequence.saturating_sub(1)),
            include_publishing: false,
            query: QuerySpec {
                filter: Some(QueryFilter::Compare {
                    left: QueryOperand::Field { path: "id".into() },
                    comparison: QueryComparison::Eq,
                    right: QueryOperand::Value {
                        value: consumed.input_id.clone().into(),
                    },
                }),
                select: QuerySelect::Events,
                group_by: vec![],
                pick: None,
                order_by: vec![],
            },
            page: Some(QueryPage {
                limit: std::num::NonZeroU64::MIN,
                after: None,
            }),
        })
        .await?;
        let QueryOutput::Events { events } = original.result else {
            unreachable!("original submission selects events")
        };
        let Some(input) = events.first().map(|row| &row.event) else {
            return Ok(Some(Self::incomplete(event)));
        };
        let EventKind::InputMessage(data) = &input.kind else {
            return Ok(Some(Self::incomplete(event)));
        };
        if data.execution.is_none() {
            if data.effective_mode() == InputMode::Steer && data.user.is_some() {
                return Ok(Some(Self {
                    id: event.id.clone(),
                    sequence: event.sequence,
                    create_at: event.create_at,
                    fact: MobileFact::SteerInserted {
                        input_id: input.id.clone(),
                        submission_id: data.submission_id.clone(),
                    },
                }));
            }
            return Ok(None);
        }
        Ok(Self::user(data, ToolProjection::Display).map(|fact| Self {
            id: input.id.clone(),
            sequence: event.sequence,
            create_at: input.create_at,
            fact,
        }))
    }

    pub fn incomplete(event: &AgentEvent) -> Self {
        Self {
            id: event.id.clone(),
            sequence: event.sequence,
            create_at: event.create_at,
            fact: MobileFact::Incomplete,
        }
    }

    pub(crate) fn portable_user(input: &InputMessageData) -> Option<MobileFact> {
        Self::user(input, ToolProjection::Portable)
    }

    fn user(input: &InputMessageData, projection: ToolProjection) -> Option<MobileFact> {
        let user = input.user.as_ref()?;
        let text = user
            .content
            .iter()
            .enumerate()
            .filter_map(|(index, content)| match content {
                ContentBlock::Text { text } if runtime_context(index, text) => None,
                ContentBlock::Text { text } => Some(Ok(text.clone())),
                ContentBlock::Attachment { name, .. } if projection == ToolProjection::Display => {
                    Some(Ok(format!("[Attachment: {name}]")))
                }
                ContentBlock::Image { .. } if projection == ToolProjection::Display => {
                    Some(Ok("[Image attachment]".into()))
                }
                _ => Some(Err(())),
            })
            .collect::<Result<Vec<_>, _>>();
        match text {
            Ok(text) if text.iter().all(String::is_empty) => None,
            Ok(text) => Some(MobileFact::User {
                text,
                submission_id: input.submission_id.clone(),
            }),
            Err(()) => Some(MobileFact::Incomplete),
        }
    }

    pub fn new(event: &AgentEvent) -> Option<Self> {
        Self::with_tools(event, ToolProjection::Portable)
    }

    fn with_tools(event: &AgentEvent, projection: ToolProjection) -> Option<Self> {
        if event.parent_call_id.is_some() {
            return None;
        }
        let fact = match &event.kind {
            EventKind::InputMessage(input) if input.execution.is_none() => {
                Self::user(input, projection)?
            }
            EventKind::InputDeleted(input) if projection == ToolProjection::Display => {
                MobileFact::InputRemoved {
                    input_id: input.input_id.clone(),
                }
            }
            EventKind::Text(data) => MobileFact::Text {
                request_id: data.request_id.clone(),
                delta: data.delta.clone(),
            },
            EventKind::Thinking(data) => MobileFact::Thinking {
                request_id: data.request_id.clone(),
                delta: data.delta.clone(),
            },
            EventKind::TurnStart(data) => MobileFact::TurnStart {
                turn_id: data.turn_id.clone(),
            },
            EventKind::TurnEnd(data) => MobileFact::TurnEnd {
                turn_id: data.turn_id.clone(),
                outcome: match data.outcome {
                    TurnOutcome::Completed { .. } => "completed",
                    TurnOutcome::Failed { .. } => "failed",
                    TurnOutcome::Cancelled { .. } => "cancelled",
                },
            },
            EventKind::ToolUse(data) => project_tool_calls(
                &data.request_id,
                std::slice::from_ref(&data.call),
                false,
                projection,
            ),
            EventKind::ToolCall(data) => {
                project_tool_calls(&data.request_id, &data.calls, true, projection)
            }
            EventKind::ToolStart(data) => MobileFact::ToolStart {
                request_id: data.request_id.clone(),
                call_id: data.call_id.clone(),
                call_event_id: data.call_event_id.clone(),
            },
            EventKind::ToolCompleted(data) => {
                match MobileToolResult::new(&data.call_id, &data.result, projection) {
                    Some(result) => MobileFact::ToolCompleted {
                        request_id: data.request_id.clone(),
                        result,
                        call_event_id: data.call_event_id.clone(),
                    },
                    None => MobileFact::Incomplete,
                }
            }
            EventKind::ToolResult(data) => match data
                .results
                .iter()
                .map(|call| MobileToolResult::new(&call.call_id, &call.result, projection))
                .collect::<Option<Vec<_>>>()
            {
                Some(results) => MobileFact::ToolResults {
                    request_id: data.request_id.clone(),
                    results,
                    call_event_id: data.call_event_id.clone(),
                },
                None => MobileFact::Incomplete,
            },
            EventKind::ModelContent(data) => {
                if data.content.iter().all(|part| {
                    matches!(
                        part,
                        MessagePart::Text { .. }
                            | MessagePart::Thinking { .. }
                            | MessagePart::ToolUse { .. }
                    )
                }) {
                    return None;
                }
                MobileFact::Incomplete
            }

            _ => return None,
        };
        Some(Self {
            id: event.id.clone(),
            sequence: event.sequence,
            create_at: event.create_at,
            fact,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileNotice {
    pub session_id: String,
    pub branch_id: String,
    pub event: MobileEvent,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileHistory {
    #[serde(flatten)]
    pub page: crate::tree_protocol::DisplayResult,
    pub history_source: HistorySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Execution {
    Idle,
    Running,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistorySource {
    LiveOwner,
    Persisted,
}

#[cfg(test)]
mod tests {
    use super::*;
    use dim_agent_types::{ToolCallResult, ToolResultData};
    use serde_json::json;

    #[test]
    fn portable_tool_result_excludes_native_payloads() {
        let event_with = |structured, text: &str| AgentEvent {
            id: "result".into(),
            sequence: 30,
            create_at: 10,
            tags: None,
            parent_call_id: None,
            kind: EventKind::ToolResult(ToolResultData {
                turn_id: "turn".into(),
                request_id: "request".into(),
                call_event_id: Some("batch".into()),
                results: vec![ToolCallResult {
                    call_id: "call".into(),
                    result: ToolResult {
                        content: ToolContent::Text(text.into()),
                        structured_content: Some(structured),
                        is_error: Some(false),
                        blob_refs: None,
                        background_task: None,
                        context_messages: None,
                        effects: None,
                    },
                }],
            }),
        };
        let fields = |value: serde_json::Value| value.as_object().unwrap().clone();
        let safe = MobileEvent::new(&event_with(fields(json!({ "count": 4 })), "done")).unwrap();
        let wire = serde_json::to_value(safe).unwrap();
        assert_eq!(wire["kind"], "tool_results");
        assert_eq!(wire["callEventId"], "batch");
        assert_eq!(wire["results"][0]["structuredContent"]["count"], 4);
        assert_eq!(wire["results"][0]["content"], "done");
        let read = event_with(
            fields(json!({
                "path":"/private/native/path", "kind":"text", "size":27,
                "revision": "f".repeat(64), "encoding":{"kind":"utf8"},
                "encodingSource":"utf8-policy", "bom":"none", "eol":"none"
            })),
            "1\tdim2446-fixture-tool-output",
        );
        let wire = serde_json::to_value(MobileEvent::new(&read).unwrap()).unwrap();
        assert_eq!(
            wire["results"][0]["content"],
            "1\tdim2446-fixture-tool-output"
        );
        assert_eq!(
            wire["results"][0]["structuredContent"],
            json!({"kind":"text","size":27})
        );
        assert!(!wire.to_string().contains("/private/native/path"));
        for native in [
            event_with(
                fields(json!({ "nested": [{ "path": "/private/native" }] })),
                "done",
            ),
            event_with(fields(json!({ "fileId": "native-file" })), "done"),
            event_with(
                fields(json!({ "unfamiliar": { "handle": "opaque" } })),
                "done",
            ),
            event_with(fields(json!({ "nested": { "resource_id": 123 } })), "done"),
            event_with(fields(json!({})), r"Generated (`C:\private\native`)"),
            event_with(fields(json!({})), "Generated file:///private/native"),
        ] {
            let wire = serde_json::to_string(&MobileEvent::new(&native).unwrap()).unwrap();
            assert!(wire.contains("incomplete"));
            assert!(!wire.contains("private"));
            assert!(!wire.contains("fileId"));
        }

        let exec = event_with(
            fields(json!({
                "taskId":"internal-task", "command":"python3 -m unittest",
                "cwd":"/private/native", "exitCode":0, "status":"completed"
            })),
            "Ran 3 tests\nOK",
        );
        let wire =
            serde_json::to_value(MobileEvent::with_tools(&exec, ToolProjection::Display).unwrap())
                .unwrap();
        assert_eq!(wire["results"][0]["content"], "Ran 3 tests\nOK");
        assert_eq!(
            wire["results"][0]["structuredContent"],
            json!({"exitCode": 0})
        );
        assert!(!wire.to_string().contains("internal-task"));
        assert!(!wire.to_string().contains("/private/native"));

        let edit = event_with(
            fields(json!({
                "path":"/private/native/ledger.py", "diff":"@@ -1 +1 @@\n- issued < through\n+ issued <= through",
                "replacementCount":1, "revision":"native-revision"
            })),
            "Edited /private/native/ledger.py",
        );
        let wire =
            serde_json::to_value(MobileEvent::with_tools(&edit, ToolProjection::Display).unwrap())
                .unwrap();
        assert_eq!(wire["kind"], "tool_results");
        assert_eq!(wire["results"][0]["structuredContent"]["path"], "ledger.py");
        assert!(
            wire["results"][0]["structuredContent"]["diff"]
                .as_str()
                .unwrap()
                .contains("+ issued <= through")
        );
        assert!(!wire.to_string().contains("/private/native"));
        assert!(!wire.to_string().contains("native-revision"));

        let fact = project_tool_calls(
            "request",
            &[
                ToolCall {
                    id: "edit".into(),
                    name: "edit".into(),
                    input: fields(json!({
                        "path":"ledger.py", "edits":[{"old":"old text","new":"new text"}]
                    })),
                },
                ToolCall {
                    id: "exec".into(),
                    name: "exec".into(),
                    input: fields(json!({
                        "title":"Run tests", "command":"python3 /private/native/test.py"
                    })),
                },
            ],
            true,
            ToolProjection::Display,
        );
        let wire = serde_json::to_value(fact).unwrap();
        assert_eq!(wire["kind"], "tool_calls");
        assert_eq!(wire["calls"][0]["input"], json!({"path":"ledger.py"}));
        assert_eq!(wire["calls"][1]["input"], json!({"title":"Run tests"}));
    }
}
