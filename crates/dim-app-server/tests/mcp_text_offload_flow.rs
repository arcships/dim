use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post};
use dim_agent_aimux::{AimuxModels, config::ModelConfigFile};
use dim_agent_capabilities::{
    defaults,
    history::HistoryRenderer,
    host::{HostFuture, ModelChunk, ModelConnection, ModelDriver, ModelStopReason, ModelStream},
    methods::SessionMethods,
    permission::file_access,
    timeline_tree::BranchToolConfig,
    workspace_tools::WorkspaceToolsConfig,
};
use dim_agent_runtime::{
    AgentBuilder, AgentConfig, Session, SessionConfig, SessionLines, testing::chain_events,
};
use dim_agent_types::{
    EventKind, ImageSourceType, InputMode, JsonObject, MessageContent, MessagePart, ModelRequest,
    PermissionPolicy, PermissionPreset, ToolCall, ToolContent, ToolContentBlock,
};
use dim_app_server::{
    RunningServer, ServerConfig, ServerError,
    mcp::{self, McpSession, McpSourceState},
    serve,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const WAIT_TIMEOUT: Duration = Duration::from_secs(30);
const TOOL_IMAGE_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jD1sAAAAASUVORK5CYII=";

struct TempWorkspace(PathBuf);

impl TempWorkspace {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("dim-mcp-offload-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("project")).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn home(&self) -> PathBuf {
        self.0.join("home")
    }

    fn project(&self) -> PathBuf {
        self.0.join("project")
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct MockMcpPayloads {
    large_text: String,
    large_json_text: String,
    large_json_object: Value,
    medium_text: String,
}

impl MockMcpPayloads {
    fn new() -> Self {
        let mut large_text = String::new();
        for line in 1..=800 {
            if line == 40 {
                large_text.push_str(&format!(
                    "MCP-LINE-{line:04}: boundary-utf8-你好世界-🦀-payload-0123456789abcdef\n"
                ));
            } else {
                large_text.push_str(&format!(
                    "MCP-LINE-{line:04}: payload-0123456789abcdef-0123456789abcdef\n"
                ));
            }
        }
        assert!(large_text.len() > mcp::DEFAULT_MAX_INLINE_TEXT_BYTES);

        let items: Vec<Value> = (1..=600)
            .map(|index| {
                json!({
                    "id": index,
                    "label": format!("record-{index:04}-payload-0123456789abcdef0123456789abcdef")
                })
            })
            .collect();
        let large_json_object = json!({ "items": items, "count": 600 });
        let large_json_text = serde_json::to_string_pretty(&large_json_object).unwrap();
        assert!(large_json_text.len() > mcp::DEFAULT_MAX_INLINE_TEXT_BYTES);

        let medium_text = (1..=15)
            .map(|line| format!("MEDIUM-LINE-{line:02}: custom-threshold-payload-0123456789\n"))
            .collect::<String>();
        assert!(medium_text.len() > 256 && medium_text.len() < 1024);

        Self {
            large_text,
            large_json_text,
            large_json_object,
            medium_text,
        }
    }
}

async fn start_mock_mcp(
    payloads: Arc<MockMcpPayloads>,
) -> (String, CancellationToken, tokio::task::JoinHandle<()>) {
    async fn handle(
        State(payloads): State<Arc<MockMcpPayloads>>,
        Json(body): Json<Value>,
    ) -> axum::response::Response {
        let Some(method) = body.get("method").and_then(Value::as_str) else {
            return StatusCode::ACCEPTED.into_response();
        };
        if body.get("id").is_none() {
            return StatusCode::ACCEPTED.into_response();
        }
        let id = body["id"].clone();
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mock-mcp", "version": "1.0.0" }
            }),
            "tools/list" => {
                let tool = |name: &str| {
                    json!({
                        "name": name,
                        "description": name,
                        "inputSchema": { "type": "object" },
                        "annotations": { "readOnlyHint": true }
                    })
                };
                json!({
                    "tools": [
                        tool("dup_exact"),
                        tool("dup_reordered_pretty"),
                        tool("empty_content"),
                        tool("distinct_content"),
                        tool("subset_json"),
                        tool("small_text"),
                        tool("large_text"),
                        tool("large_text_with_image"),
                        tool("large_json_dup"),
                        tool("medium_text"),
                        tool("multi_block_medium"),
                        tool("large_error"),
                    ]
                })
            }
            "tools/call" => match body["params"]["name"].as_str().unwrap() {
                "dup_exact" => json!({
                    "content": [{ "type": "text", "text": "{\"alpha\":1,\"beta\":[2,3]}" }],
                    "structuredContent": { "alpha": 1, "beta": [2, 3] },
                    "isError": false
                }),
                "dup_reordered_pretty" => json!({
                    "content": [{ "type": "text", "text": "{\n  \"beta\": [\n    2,\n    3\n  ],\n  \"alpha\": 1\n}\n" }],
                    "structuredContent": { "alpha": 1, "beta": [2, 3] },
                    "isError": false
                }),
                "empty_content" => json!({
                    "content": [],
                    "structuredContent": { "fallback": true },
                    "isError": false
                }),
                "distinct_content" => json!({
                    "content": [{ "type": "text", "text": "human summary" }],
                    "structuredContent": { "cursor": "page-2" },
                    "isError": false
                }),
                "subset_json" => json!({
                    "content": [{ "type": "text", "text": "{\"alpha\":1}" }],
                    "structuredContent": { "alpha": 1, "extra": 2 },
                    "isError": false
                }),
                "small_text" => json!({
                    "content": [{ "type": "text", "text": "small-mcp-payload" }],
                    "isError": false
                }),
                "large_text" => json!({
                    "content": [{ "type": "text", "text": payloads.large_text }],
                    "isError": false
                }),
                "large_text_with_image" => json!({
                    "content": [
                        { "type": "text", "text": payloads.large_text },
                        { "type": "image", "data": TOOL_IMAGE_PNG, "mimeType": "image/png" }
                    ],
                    "isError": false
                }),
                "large_json_dup" => json!({
                    "content": [{ "type": "text", "text": payloads.large_json_text }],
                    "structuredContent": payloads.large_json_object,
                    "isError": false
                }),
                "medium_text" => json!({
                    "content": [{ "type": "text", "text": payloads.medium_text }],
                    "isError": false
                }),
                "multi_block_medium" => json!({
                    "content": [
                        { "type": "text", "text": "BLOCK-ONE-".to_owned() + &"a".repeat(160) },
                        { "type": "text", "text": "BLOCK-TWO-".to_owned() + &"b".repeat(160) }
                    ],
                    "isError": false
                }),
                "large_error" => json!({
                    "content": [{ "type": "text", "text": format!("ERROR-DETAIL:\n{}", payloads.medium_text) }],
                    "isError": true
                }),
                other => panic!("unexpected MCP tool call: {other}"),
            },
            other => panic!("unexpected MCP method: {other}"),
        };
        let mut response =
            Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response();
        response
            .headers_mut()
            .insert("mcp-session-id", "mock-session".parse().unwrap());
        response
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let cancel = stop.clone();
    let router = Router::new()
        .route("/mcp", post(handle))
        .with_state(payloads);
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(cancel.cancelled_owned())
            .await
            .unwrap();
    });
    (url, stop, task)
}

enum Step {
    CallMcp {
        call_id: String,
        server_id: String,
        tool: String,
    },
    ReadBlobFromLastTool {
        call_id: String,
        offset: Option<u64>,
        limit: Option<u64>,
    },
    Finish,
}

#[derive(Default)]
struct ScriptedModel {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedModel {
    fn enqueue(&self, steps: impl IntoIterator<Item = Step>) {
        *self.steps.lock().unwrap() = steps.into_iter().collect();
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

fn last_tool_result_text(request: &ModelRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match &message.content {
            MessageContent::Parts(parts) => parts.iter().rev().find_map(|part| match part {
                MessagePart::ToolResult { content, .. } => Some(match content {
                    ToolContent::Text(text) => text.clone(),
                    ToolContent::Blocks(blocks) => blocks
                        .iter()
                        .filter_map(|block| match block {
                            ToolContentBlock::Text { text } => Some(text.as_str()),
                            ToolContentBlock::Image { .. } => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                }),
                _ => None,
            }),
            MessageContent::Text(_) => None,
        })
        .expect("previous tool result present in model request")
}

fn extract_blob_ref(text: &str) -> String {
    let start = text
        .find("blob:session-files/")
        .unwrap_or_else(|| panic!("expected blob:session-files/ ref in: {text}"));
    text[start..]
        .chars()
        .take_while(|ch| !ch.is_whitespace() && !matches!(ch, '`' | '\'' | '"' | ')' | ',' | ';'))
        .collect()
}

impl ModelDriver for ScriptedModel {
    fn invoke(
        &self,
        request: Arc<ModelRequest>,
        _: ModelConnection,
        _: CancellationToken,
    ) -> HostFuture<'_, ModelStream> {
        self.requests.lock().unwrap().push((*request).clone());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Finish);
        Box::pin(async move {
            let (chunks, reason) = match step {
                Step::CallMcp {
                    call_id,
                    server_id,
                    tool,
                } => {
                    let declared = request
                        .tools
                        .as_ref()
                        .unwrap()
                        .iter()
                        .find(|definition| {
                            definition.metadata.as_ref().is_some_and(|meta| {
                                meta.mcp_server_id.as_deref() == Some(server_id.as_str())
                                    && meta.mcp_original_tool_name.as_deref() == Some(tool.as_str())
                            })
                        })
                        .unwrap_or_else(|| panic!("MCP tool {server_id}/{tool} not declared"))
                        .name
                        .clone();
                    (
                        vec![
                            ModelChunk::ToolStart {
                                id: call_id.clone(),
                                name: declared.clone(),
                            },
                            ModelChunk::ToolUse(ToolCall {
                                id: call_id,
                                name: declared,
                                input: JsonObject::new(),
                            }),
                        ],
                        ModelStopReason::ToolUse,
                    )
                }
                Step::ReadBlobFromLastTool {
                    call_id,
                    offset,
                    limit,
                } => {
                    let previous = last_tool_result_text(&request);
                    let blob_ref = extract_blob_ref(&previous);
                    let mut input = JsonObject::new();
                    input.insert("path".into(), Value::String(blob_ref));
                    if let Some(offset) = offset {
                        input.insert("offset".into(), json!(offset));
                    }
                    if let Some(limit) = limit {
                        input.insert("limit".into(), json!(limit));
                    }
                    (
                        vec![
                            ModelChunk::ToolStart {
                                id: call_id.clone(),
                                name: "read".into(),
                            },
                            ModelChunk::ToolUse(ToolCall {
                                id: call_id,
                                name: "read".into(),
                                input,
                            }),
                        ],
                        ModelStopReason::ToolUse,
                    )
                }
                Step::Finish => (
                    vec![ModelChunk::Text("done".into()), ModelChunk::TextEnd],
                    ModelStopReason::EndTurn,
                ),
            };
            let mut stream = vec![Ok(ModelChunk::MessageStart {
                message_id: "message".into(),
            })];
            stream.extend(chunks.into_iter().map(Ok));
            stream.push(Ok(ModelChunk::MessageStop {
                message_id: "message".into(),
                reason,
            }));
            Ok(Box::pin(futures_util::stream::iter(stream)) as ModelStream)
        })
    }
}

fn write_mcp_json(home: &Path, url: &str) {
    std::fs::write(
        home.join("mcp.json"),
        json!({
            "mcpServers": {
                "docs": {
                    "type": "http",
                    "url": url
                }
            }
        })
        .to_string(),
    )
    .unwrap();
}

async fn start_server(
    ws: &TempWorkspace,
    model: Arc<ScriptedModel>,
    max_inline_text_bytes: usize,
) -> RunningServer {
    let mut builder = AgentBuilder::new(AgentConfig::default());
    builder.startup_timeout(WAIT_TIMEOUT);
    defaults::install_local_execution(
        &mut builder,
        dim_agent_capabilities::model_provider::ModelProviderPlugin::new,
        WorkspaceToolsConfig {
            boundary: None,
            output_root: ws.home().join("outputs"),
        },
        BranchToolConfig::default(),
    );
    defaults::mock_model_hosts_with_model(&mut builder, HistoryRenderer::default(), model);
    dim_app_server::permissions::rules::install(&mut builder);
    dim_app_server::permissions::session_grants::install(&mut builder);
    file_access::install(&mut builder);
    let models = AimuxModels::from_config(
        serde_json::from_value::<ModelConfigFile>(json!({
            "defaultModel": {"providerId": "local", "modelId": "scripted"},
            "providers": [{
                "id": "local",
                "kind": "openai-compatible",
                "baseUrl": "http://127.0.0.1:1/v1",
                "models": [{
                    "id": "scripted",
                    "contextWindow": 128000,
                    "maxOutputTokens": 4096,
                    "config": {"maxTokens": 64}
                }]
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let config = ServerConfig {
        target_home: Some(ws.home()),
        platform_home: Some(ws.home()),
        file_roots: vec![ws.project()],
        model_catalog: Some(Arc::new(models)),
        mcp_max_inline_text_bytes: max_inline_text_bytes,
        startup_timeout: WAIT_TIMEOUT,
        ..ServerConfig::default()
    };
    serve(builder, config).await.expect("start app server")
}

async fn create_ready_session(
    server: &RunningServer,
    ws: &TempWorkspace,
    permission_policy: PermissionPolicy,
) -> Session {
    let agent = server.agent().expect("agent host");
    let session = agent
        .create_session(
            SessionConfig {
                cwd: ws.project().to_string_lossy().into_owned(),
                tools: None,
                permission_policy,
                ..Default::default()
            },
            Default::default(),
        )
        .await
        .expect("create session");
    let mcp = session.session_service::<McpSession>().unwrap();
    tokio::time::timeout(WAIT_TIMEOUT, async {
        loop {
            if matches!(
                mcp.state().servers.get("docs"),
                Some(McpSourceState::Ready { .. })
            ) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("docs MCP server becomes ready");
    session
}

async fn run_turn(session: &Session, model: &ScriptedModel, steps: impl IntoIterator<Item = Step>) {
    model.enqueue(steps);
    session
        .submit("run".into(), InputMode::Queue, "main")
        .await
        .unwrap();
    tokio::time::timeout(WAIT_TIMEOUT, session.idle("main"))
        .await
        .expect("turn reaches idle")
        .unwrap();
}

async fn find_tool_result(session: &Session, call_id: &str) -> dim_agent_types::ToolResult {
    let events = chain_events(session, "main", ..).await.unwrap();
    events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ToolResult(data) => data
                .results
                .iter()
                .find(|entry| entry.call_id == call_id)
                .map(|entry| entry.result.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("tool result for call_id={call_id} not found"))
}

fn tool_result_texts(result: &dim_agent_types::ToolResult) -> Vec<String> {
    match &result.content {
        ToolContent::Text(text) => vec![text.clone()],
        ToolContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                ToolContentBlock::Text { text } => Some(text.clone()),
                ToolContentBlock::Image { .. } => None,
            })
            .collect(),
    }
}

#[tokio::test]
async fn mcp_structured_content_avoids_duplication_and_preserves_fallback_and_distinct_payloads() {
    let ws = TempWorkspace::new("dedup");
    let payloads = Arc::new(MockMcpPayloads::new());
    let (url, mcp_stop, mcp_task) = start_mock_mcp(payloads).await;
    write_mcp_json(&ws.home(), &url);
    let model = Arc::new(ScriptedModel::default());
    let server = start_server(&ws, model.clone(), mcp::DEFAULT_MAX_INLINE_TEXT_BYTES).await;
    let session = create_ready_session(
        &server,
        &ws,
        PermissionPolicy {
            preset: PermissionPreset::FullAccess,
            ..Default::default()
        },
    )
    .await;

    run_turn(
        &session,
        &model,
        [
            Step::CallMcp {
                call_id: "call-dup-exact".into(),
                server_id: "docs".into(),
                tool: "dup_exact".into(),
            },
            Step::CallMcp {
                call_id: "call-dup-pretty".into(),
                server_id: "docs".into(),
                tool: "dup_reordered_pretty".into(),
            },
            Step::CallMcp {
                call_id: "call-empty".into(),
                server_id: "docs".into(),
                tool: "empty_content".into(),
            },
            Step::CallMcp {
                call_id: "call-distinct".into(),
                server_id: "docs".into(),
                tool: "distinct_content".into(),
            },
            Step::CallMcp {
                call_id: "call-subset".into(),
                server_id: "docs".into(),
                tool: "subset_json".into(),
            },
            Step::Finish,
        ],
    )
    .await;

    let dup_exact = find_tool_result(&session, "call-dup-exact").await;
    assert_eq!(
        tool_result_texts(&dup_exact),
        vec![r#"{"alpha":1,"beta":[2,3]}"#]
    );
    assert_eq!(
        dup_exact.structured_content,
        Some(
            json!({"alpha": 1, "beta": [2, 3]})
                .as_object()
                .unwrap()
                .clone()
        )
    );

    let dup_pretty = find_tool_result(&session, "call-dup-pretty").await;
    assert_eq!(
        tool_result_texts(&dup_pretty),
        vec!["{\n  \"beta\": [\n    2,\n    3\n  ],\n  \"alpha\": 1\n}\n"]
    );
    assert_eq!(
        dup_pretty.structured_content,
        Some(
            json!({"alpha": 1, "beta": [2, 3]})
                .as_object()
                .unwrap()
                .clone()
        )
    );

    let empty = find_tool_result(&session, "call-empty").await;
    assert_eq!(tool_result_texts(&empty), vec![r#"{"fallback":true}"#]);
    assert_eq!(
        empty.structured_content,
        Some(json!({"fallback": true}).as_object().unwrap().clone())
    );

    let distinct = find_tool_result(&session, "call-distinct").await;
    assert_eq!(
        tool_result_texts(&distinct),
        vec!["human summary", r#"{"cursor":"page-2"}"#]
    );
    assert_eq!(
        distinct.structured_content,
        Some(json!({"cursor": "page-2"}).as_object().unwrap().clone())
    );

    let subset = find_tool_result(&session, "call-subset").await;
    assert_eq!(
        tool_result_texts(&subset),
        vec![r#"{"alpha":1}"#, r#"{"alpha":1,"extra":2}"#]
    );

    let requests = model.requests();
    let final_request = requests.last().unwrap();
    let exact_sent = final_request
        .messages
        .iter()
        .find_map(|message| match &message.content {
            MessageContent::Parts(parts) => parts.iter().find_map(|part| match part {
                MessagePart::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == "call-dup-exact" => Some(content.clone()),
                _ => None,
            }),
            MessageContent::Text(_) => None,
        })
        .expect("model received call-dup-exact result");
    assert_eq!(
        exact_sent,
        ToolContent::Blocks(vec![ToolContentBlock::Text {
            text: r#"{"alpha":1,"beta":[2,3]}"#.into()
        }])
    );

    session.close().await.unwrap();
    server.shutdown();
    server.join().await.unwrap();
    mcp_stop.cancel();
    mcp_task.await.unwrap();
}

#[tokio::test]
async fn oversized_mcp_text_offloads_to_session_file_and_reads_via_native_read() {
    let ws = TempWorkspace::new("default-offload");
    let payloads = Arc::new(MockMcpPayloads::new());
    let (url, mcp_stop, mcp_task) = start_mock_mcp(payloads.clone()).await;
    write_mcp_json(&ws.home(), &url);
    let model = Arc::new(ScriptedModel::default());
    let server = start_server(&ws, model.clone(), mcp::DEFAULT_MAX_INLINE_TEXT_BYTES).await;
    let session = create_ready_session(
        &server,
        &ws,
        PermissionPolicy {
            preset: PermissionPreset::WorkspaceWrite,
            allowed_tools: [
                "small_text",
                "large_text",
                "large_text_with_image",
                "large_json_dup",
            ]
            .into_iter()
            .map(|tool| dim_agent_capabilities::tool_registry::mcp_names::legacy("docs", tool))
            .collect(),
            ..Default::default()
        },
    )
    .await;

    run_turn(
        &session,
        &model,
        [
            Step::CallMcp {
                call_id: "call-small".into(),
                server_id: "docs".into(),
                tool: "small_text".into(),
            },
            Step::CallMcp {
                call_id: "call-large".into(),
                server_id: "docs".into(),
                tool: "large_text".into(),
            },
            Step::ReadBlobFromLastTool {
                call_id: "call-read-large-tail".into(),
                offset: Some(795),
                limit: Some(10),
            },
            Step::CallMcp {
                call_id: "call-large-image".into(),
                server_id: "docs".into(),
                tool: "large_text_with_image".into(),
            },
            Step::CallMcp {
                call_id: "call-large-json-dup".into(),
                server_id: "docs".into(),
                tool: "large_json_dup".into(),
            },
            Step::ReadBlobFromLastTool {
                call_id: "call-read-large-json".into(),
                offset: Some(1),
                limit: Some(2000),
            },
            Step::Finish,
        ],
    )
    .await;

    let small = find_tool_result(&session, "call-small").await;
    assert_eq!(tool_result_texts(&small), vec!["small-mcp-payload"]);

    let large = find_tool_result(&session, "call-large").await;
    let large_texts = tool_result_texts(&large);
    assert_eq!(large_texts.len(), 1);
    let large_inline = &large_texts[0];
    assert!(
        large_inline.len() < 4096,
        "inline summary must stay bounded: {}",
        large_inline.len()
    );
    assert!(large_inline.contains("MCP-LINE-0001:"));
    assert!(!large_inline.contains("MCP-LINE-0800:"));
    let blob_ref = extract_blob_ref(large_inline);
    assert!(blob_ref.ends_with("/mcp-large_text.txt"), "{blob_ref}");

    let read_tail = find_tool_result(&session, "call-read-large-tail").await;
    assert_ne!(read_tail.is_error, Some(true), "{read_tail:?}");
    let read_tail_text = tool_result_texts(&read_tail).join("\n");
    assert!(
        read_tail_text.contains("MCP-LINE-0795:"),
        "{read_tail_text}"
    );
    assert!(
        read_tail_text.contains("MCP-LINE-0800:"),
        "{read_tail_text}"
    );
    assert!(
        !read_tail_text.contains("MCP-LINE-0001:"),
        "{read_tail_text}"
    );

    let large_image = find_tool_result(&session, "call-large-image").await;
    let ToolContent::Blocks(image_blocks) = &large_image.content else {
        panic!("expected block content for large_text_with_image");
    };
    assert_eq!(image_blocks.len(), 2, "{image_blocks:?}");
    assert!(matches!(
        &image_blocks[0],
        ToolContentBlock::Text { text }
            if text.contains("blob:session-files/") && text.len() < 4096
    ));
    assert!(matches!(
        &image_blocks[1],
        ToolContentBlock::Image { source }
            if source.source_type == ImageSourceType::File && source.file_id.is_some()
    ));

    let large_json = find_tool_result(&session, "call-large-json-dup").await;
    let large_json_texts = tool_result_texts(&large_json);
    assert_eq!(large_json_texts.len(), 1);
    assert!(large_json_texts[0].contains("blob:session-files/"));
    assert!(
        large_json_texts[0].contains(&format!("({} bytes)", payloads.large_json_text.len())),
        "equivalent structuredContent must not double the offloaded byte count: {}",
        large_json_texts[0]
    );
    let read_json = find_tool_result(&session, "call-read-large-json").await;
    assert_ne!(read_json.is_error, Some(true), "{read_json:?}");
    let read_json_text = tool_result_texts(&read_json).join("\n");
    assert!(
        read_json_text.contains("record-0001-payload"),
        "{read_json_text}"
    );

    session.close().await.unwrap();
    server.shutdown();
    server.join().await.unwrap();
    mcp_stop.cancel();
    mcp_task.await.unwrap();
}

#[tokio::test]
async fn custom_mcp_max_inline_text_bytes_applies_to_configured_and_temporary_mcp_and_validates_config()
 {
    let ws = TempWorkspace::new("custom-limit");
    let payloads = Arc::new(MockMcpPayloads::new());
    let (url, mcp_stop, mcp_task) = start_mock_mcp(payloads).await;
    write_mcp_json(&ws.home(), &url);
    let model = Arc::new(ScriptedModel::default());
    let server = start_server(&ws, model.clone(), 256).await;
    let session = create_ready_session(
        &server,
        &ws,
        PermissionPolicy {
            preset: PermissionPreset::FullAccess,
            ..Default::default()
        },
    )
    .await;

    let binding_id = uuid::Uuid::new_v4();
    let methods = session.session_service::<SessionMethods>().unwrap();
    SessionMethods::call(
        &methods,
        "session.mcp_temporary.attach".into(),
        json!({
            "sessionId": session.id(),
            "bindingId": binding_id,
            "servers": {
                "temp": {
                    "type": "http",
                    "url": url
                }
            }
        }),
        None,
        CancellationToken::new(),
        |_| {},
    )
    .unwrap()
    .reply
    .await
    .unwrap()
    .expect("attach temporary MCP");
    let temp_server_id = format!("temporary:{binding_id}:temp");

    run_turn(
        &session,
        &model,
        [
            Step::CallMcp {
                call_id: "call-configured-medium".into(),
                server_id: "docs".into(),
                tool: "medium_text".into(),
            },
            Step::ReadBlobFromLastTool {
                call_id: "call-read-configured-medium".into(),
                offset: Some(1),
                limit: Some(50),
            },
            Step::CallMcp {
                call_id: "call-temp-medium".into(),
                server_id: temp_server_id,
                tool: "medium_text".into(),
            },
            Step::ReadBlobFromLastTool {
                call_id: "call-read-temp-medium".into(),
                offset: Some(1),
                limit: Some(50),
            },
            Step::CallMcp {
                call_id: "call-multi-block".into(),
                server_id: "docs".into(),
                tool: "multi_block_medium".into(),
            },
            Step::ReadBlobFromLastTool {
                call_id: "call-read-multi-block".into(),
                offset: Some(1),
                limit: Some(10),
            },
            Step::CallMcp {
                call_id: "call-large-error".into(),
                server_id: "docs".into(),
                tool: "large_error".into(),
            },
            Step::Finish,
        ],
    )
    .await;

    for (mcp_call_id, read_call_id) in [
        ("call-configured-medium", "call-read-configured-medium"),
        ("call-temp-medium", "call-read-temp-medium"),
    ] {
        let mcp_result = find_tool_result(&session, mcp_call_id).await;
        let inline = tool_result_texts(&mcp_result).join("\n");
        assert!(
            inline.contains("blob:session-files/") && inline.contains("Preview (first 256 bytes):"),
            "{inline}"
        );
        let read_result = find_tool_result(&session, read_call_id).await;
        assert_ne!(read_result.is_error, Some(true), "{read_result:?}");
        let read_text = tool_result_texts(&read_result).join("\n");
        assert!(read_text.contains("MEDIUM-LINE-01:"), "{read_text}");
        assert!(read_text.contains("MEDIUM-LINE-15:"), "{read_text}");
    }

    let multi_block = find_tool_result(&session, "call-multi-block").await;
    let multi_inline = tool_result_texts(&multi_block).join("\n");
    assert!(
        multi_inline.contains("blob:session-files/"),
        "{multi_inline}"
    );
    let read_multi = find_tool_result(&session, "call-read-multi-block").await;
    assert_ne!(read_multi.is_error, Some(true), "{read_multi:?}");
    let read_multi_text = tool_result_texts(&read_multi).join("\n");
    assert!(read_multi_text.contains("BLOCK-ONE-"), "{read_multi_text}");
    assert!(read_multi_text.contains("BLOCK-TWO-"), "{read_multi_text}");

    let large_error = find_tool_result(&session, "call-large-error").await;
    assert_eq!(large_error.is_error, Some(true));
    let error_inline = tool_result_texts(&large_error).join("\n");
    assert!(
        error_inline.contains("blob:session-files/") && error_inline.contains("ERROR-DETAIL:"),
        "{error_inline}"
    );

    session.close().await.unwrap();
    server.shutdown();
    server.join().await.unwrap();
    mcp_stop.cancel();
    mcp_task.await.unwrap();

    let bad_builder = AgentBuilder::new(AgentConfig::default());
    let bad_config = ServerConfig {
        mcp_max_inline_text_bytes: 0,
        ..ServerConfig::default()
    };
    let rejected = serve(bad_builder, bad_config).await;
    assert!(
        matches!(
            rejected,
            Err(ServerError::Configuration(ref message))
                if message.contains("mcp_max_inline_text_bytes")
        ),
        "zero mcp_max_inline_text_bytes must fail configuration validation"
    );

    let help = std::process::Command::new(env!("CARGO_BIN_EXE_dim-app-server"))
        .arg("--help")
        .output()
        .expect("run dim-app-server --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_stdout.contains("--mcp-max-inline-text-bytes"),
        "{help_stdout}"
    );

    let zero_flag = std::process::Command::new(env!("CARGO_BIN_EXE_dim-app-server"))
        .args(["--mock-model", "--mcp-max-inline-text-bytes", "0"])
        .output()
        .expect("run dim-app-server with zero flag");
    assert!(!zero_flag.status.success());
}
