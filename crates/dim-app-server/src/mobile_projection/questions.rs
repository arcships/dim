use dim_agent_types::{AgentEvent, EventKind, JsonObject, ToolCall};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MobileQuestionNotice {
    session_id: String,
    branch_id: String,
    event_id: String,
    sequence: u64,
    #[serde(flatten)]
    fact: QuestionFact,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum QuestionFact {
    Requested {
        request_id: String,
        calls: Vec<ToolCall>,
    },
    Settled {
        request_id: String,
        call_event_id: String,
    },
}

impl MobileQuestionNotice {
    pub(crate) fn new(session_id: &str, branch_id: &str, event: &AgentEvent) -> Option<Self> {
        event.parent_call_id.as_ref()?;
        let fact = match &event.kind {
            EventKind::ToolCall(data) => {
                let calls: Vec<_> = data
                    .calls
                    .iter()
                    .filter(|call| portable_question(call))
                    .cloned()
                    .collect();
                if calls.is_empty() {
                    return None;
                }
                QuestionFact::Requested {
                    request_id: data.request_id.clone(),
                    calls,
                }
            }
            EventKind::ToolResult(data) => QuestionFact::Settled {
                request_id: data.request_id.clone(),
                call_event_id: data.call_event_id.clone()?,
            },
            _ => return None,
        };
        Some(Self {
            session_id: session_id.to_owned(),
            branch_id: branch_id.to_owned(),
            event_id: event.id.clone(),
            sequence: event.sequence,
            fact,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionInput {
    #[serde(rename = "questions")]
    _questions: Vec<Question>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    #[serde(rename = "id")]
    _id: Option<String>,
    #[serde(rename = "header")]
    _header: Option<String>,
    #[serde(rename = "question")]
    _question: String,
    #[serde(rename = "options")]
    _options: Vec<QuestionOption>,
    #[serde(default, rename = "multiSelect")]
    _multi_select: bool,
    #[serde(default, rename = "allowCustom")]
    _allow_custom: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionOption {
    #[serde(rename = "label")]
    _label: String,
    #[serde(rename = "description")]
    _description: Option<String>,
}

pub(super) fn portable_question(call: &ToolCall) -> bool {
    call.name == "ask_user" && QuestionInput::deserialize(Value::Object(call.input.clone())).is_ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionResult {
    answers: Vec<QuestionAnswer>,
    #[serde(rename = "declined")]
    _declined: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuestionAnswer {
    question_id: String,
    selected: Vec<String>,
    custom: Option<String>,
}

pub(super) fn portable_answer(fields: &JsonObject) -> bool {
    QuestionResult::deserialize(Value::Object(fields.clone())).is_ok_and(|result| {
        result.answers.iter().all(|answer| {
            super::portable_tool_text(&answer.question_id)
                && answer
                    .selected
                    .iter()
                    .all(|label| super::portable_tool_text(label))
                && answer
                    .custom
                    .as_deref()
                    .is_none_or(super::portable_tool_text)
        })
    })
}
