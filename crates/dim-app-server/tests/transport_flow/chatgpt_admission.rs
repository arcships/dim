use super::acp_v2::Peer;
use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use dim_agent_capabilities::{
    LaunchOrigin, LaunchRequest, Sessions,
    context::{model::ProductContextModel, summary_strategy::ProductSummaryStrategyConfig},
    defaults::adapters::DefaultPrepareModelPlugin,
    history::HistoryRenderer,
    host::{
        HostError, HostErrorKind, IdentityContext, PrepareContextHost, ProviderConnectionResolver,
    },
    model_provider::ModelProviderPlugin,
    permission::PermissionRules,
};
use dim_agent_types::{Message, ModelId, ModelRequest, PermissionPolicy, PermissionPreset, Role};
use rusqlite::Connection;
use std::{
    sync::Mutex as StdMutex,
    time::{SystemTime, UNIX_EPOCH},
};

const CHATGPT_PROVIDER_ID: &str = "openai-chatgpt";
const CHATGPT_MODEL_ID: &str = "gpt-fixture";
const STATIC_PROVIDER_ID: &str = "018ec73f-0000-7000-8000-000000000098";
const STATIC_MODEL_ID: &str = "static-fixture";
const REJECTED_MESSAGE: &str = "ChatGPT plan usage requires an interactive Dim session";
const CREATION_RECORD_READ_ERROR: &str = "storage: injected creation record read failure";
const SUMMARIZER_MARKER: &str = "You summarize a coding session";

#[derive(Clone, Default)]
struct FakeBackend {
    chatgpt_requests: Arc<StdMutex<Vec<Value>>>,
    static_requests: Arc<StdMutex<Vec<Value>>>,
}

impl FakeBackend {
    fn chatgpt_count(&self) -> usize {
        self.chatgpt_requests.lock().unwrap().len()
    }

    fn chatgpt_summary_count(&self) -> usize {
        self.chatgpt_requests
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry["body"].to_string().contains(SUMMARIZER_MARKER))
            .count()
    }

    fn chatgpt_has_prompt(&self, marker: &str) -> bool {
        self.chatgpt_requests
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry["body"].to_string().contains(marker))
    }

    fn clear_chatgpt(&self) {
        self.chatgpt_requests.lock().unwrap().clear();
    }
}

fn last_user_text(body: &Value) -> Option<String> {
    let last = body["input"]
        .as_array()
        .or_else(|| body["messages"].as_array())?
        .last()?;
    if last["role"] != "user" {
        return None;
    }
    if let Some(text) = last["content"].as_str() {
        return Some(text.to_owned());
    }
    let parts = last["content"].as_array()?;
    let joined = parts
        .iter()
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!joined.is_empty()).then_some(joined)
}

fn sse_response(frames: Vec<Value>) -> Response {
    let mut body: String = frames
        .into_iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    ([("content-type", "text/event-stream")], body).into_response()
}

fn text_responses_sse(model: &Value, text: &str, input_tokens: u64) -> Response {
    sse_response(vec![
        json!({"type":"response.created","response":{"id":"r","model":model,"created_at":1}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message","role":"assistant","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"m","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":text}),
        json!({"type":"response.output_text.done","item_id":"m","output_index":0,"content_index":0,"text":text}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"m","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]}}),
        json!({"type":"response.completed","response":{"id":"r","model":model,"created_at":1,"status":"completed","usage":{"input_tokens":input_tokens,"output_tokens":4,"total_tokens":input_tokens + 4}}}),
    ])
}

fn delegate_arguments(spec: &str) -> String {
    let (model_override, prompt) = match spec.split_once("|PROMPT:") {
        Some((model, prompt)) => (Some(model.trim()), prompt.trim()),
        None => (None, spec.trim()),
    };
    let mut profile = json!({
        "name": "worker",
        "description": "fixture subagent",
        "systemPrompt": "Complete delegated work.",
        "tools": ["agent"]
    });
    if let Some(model_spec) = model_override
        && let Some((provider_id, model_id)) = model_spec.split_once('/')
    {
        profile["model"] = json!({
            "providerId": provider_id,
            "modelId": model_id
        });
    }
    json!({
        "action": "request",
        "profile": profile,
        "prompt": prompt
    })
    .to_string()
}

async fn list_models(headers: HeaderMap) -> Response {
    assert_eq!(headers["authorization"], "Bearer fixture-access");
    Json(json!({
        "models": [{
            "slug": CHATGPT_MODEL_ID,
            "display_name": "GPT Fixture",
            "visibility": "list",
            "context_window": 8000,
            "max_output_tokens": 1000,
            "input_modalities": ["text"]
        }]
    }))
    .into_response()
}

async fn chatgpt_responses(
    State(backend): State<FakeBackend>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    backend.chatgpt_requests.lock().unwrap().push(json!({
        "auth": auth,
        "body": body,
    }));
    let model = &body["model"];
    let input_tokens = (body.to_string().len() / 4).max(16) as u64;
    if body.to_string().contains(SUMMARIZER_MARKER) {
        return text_responses_sse(
            model,
            "## Current Task\nSUMMARY OF EARLIER TURNS\n## Next Step\ncontinue\n## User Rules\nNone.\n## Key Paths\nNone.\n## Ruled-Out Approaches\nNone.\n## Completed Work\nNone.",
            input_tokens,
        );
    }
    if let Some(text) = last_user_text(&body)
        && let Some(spec) = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("DELEGATE_AGENT:"))
    {
        let arguments = delegate_arguments(spec);
        let call_id = format!("call_{}", uuid::Uuid::new_v4().simple());
        return sse_response(vec![
            json!({"type":"response.created","response":{"id":"r","model":model,"created_at":1}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc-1","call_id":call_id,"name":"agent","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc-1","output_index":0,"delta":arguments}),
            json!({"type":"response.function_call_arguments.done","item_id":"fc-1","output_index":0,"arguments":arguments}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","id":"fc-1","call_id":call_id,"name":"agent","arguments":arguments}}),
            json!({"type":"response.completed","response":{"id":"r","model":model,"created_at":1,"status":"completed","usage":{"input_tokens":input_tokens,"output_tokens":8,"total_tokens":input_tokens + 8}}}),
        ]);
    }
    if let Some(text) = last_user_text(&body)
        && text.contains("LONG_ASSISTANT_REPLY")
    {
        return text_responses_sse(model, &"assistant detail ".repeat(150), input_tokens);
    }
    text_responses_sse(model, "ok", input_tokens)
}

async fn static_chat_completions(
    State(backend): State<FakeBackend>,
    Json(body): Json<Value>,
) -> Response {
    backend.static_requests.lock().unwrap().push(body.clone());
    let model = &body["model"];
    if let Some(text) = last_user_text(&body)
        && let Some(spec) = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("DELEGATE_AGENT:"))
    {
        let arguments = delegate_arguments(spec);
        let call_id = format!("call_{}", uuid::Uuid::new_v4().simple());
        return sse_response(vec![
            json!({
                "id": "static-delegate-1",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": "agent",
                                "arguments": arguments
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            }),
            json!({
                "id": "static-delegate-2",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }]
            }),
        ]);
    }
    sse_response(vec![json!({
        "id": "static-reply",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {"content": "ok"},
            "finish_reason": "stop"
        }]
    })])
}

fn seed_chatgpt_account(home: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let profile_id = uuid::Uuid::new_v4();
    let store = json!({
        "version": 1,
        "host_id": uuid::Uuid::new_v4(),
        "generation": 0,
        "active": profile_id,
        "pending_client_id": null,
        "legacy_codex_hidden": false,
        "profiles": [{
            "id": profile_id,
            "client_id": "oaiapp_fixture",
            "subject": "fixture-subject",
            "email": "fixture@example.invalid",
            "name": "Fixture",
            "tokens": {
                "access": "fixture-access",
                "refresh": "fixture-refresh",
                "expires_at": now + 3600,
                "earliest_refresh_at": null,
                "scopes": [
                    "openid",
                    "profile",
                    "email",
                    "offline_access",
                    "resource.invoke",
                    "chatgpt.tokens.use.direct"
                ]
            }
        }]
    });
    let path = home.join("chatgpt-account.json");
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

struct ChatGptHarness {
    home: std::path::PathBuf,
    workspace: std::path::PathBuf,
    api_base: url::Url,
    static_base: String,
    backend: FakeBackend,
    http: tokio::task::JoinHandle<()>,
}

impl ChatGptHarness {
    async fn new(prefix: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let home = dir.canonicalize().unwrap();
        let workspace = home.join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        seed_chatgpt_account(&home);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let api_base = url::Url::parse(&format!("http://{addr}/v1/")).unwrap();
        let static_base = format!("http://{addr}/static/v1");
        let backend = FakeBackend::default();
        let app = Router::new()
            .route("/v1/models", get(list_models))
            .route("/v1/responses", post(chatgpt_responses))
            .route("/static/v1/chat/completions", post(static_chat_completions))
            .with_state(backend.clone());
        let http = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            home,
            workspace,
            api_base,
            static_base,
            backend,
            http,
        }
    }

    fn sqlite_connection(&self) -> Connection {
        let connection = Connection::open(self.home.join("rust/dimcode.sqlite")).unwrap();
        connection.busy_timeout(Duration::from_secs(10)).unwrap();
        connection
    }

    async fn start_server(&self) -> RunningServer {
        let mut builder = AgentBuilder::new(AgentConfig::default());
        defaults::install_with_prompt_capability(&mut builder, ModelProviderPlugin::process);
        builder
            .session_value(Arc::new(PermissionRules::empty()))
            .session_value(Arc::new(HistoryRenderer::default()))
            .session_value(Arc::new(PrepareContextHost(Arc::new(IdentityContext))))
            .require_feature(
                Feature::new("PrepareModelHost").session("PrepareModelHost", |names| {
                    Ok(Box::new(DefaultPrepareModelPlugin::new(names)?))
                }),
            );
        dim_agent_capabilities::prompt::sources::install_empty(&mut builder);
        defaults::install_compaction(
            &mut builder,
            Arc::new(ProductContextModel),
            ProductSummaryStrategyConfig::default(),
        );
        defaults::tool_host(&mut builder, Arc::new(MockTools));
        dim_app_server::collaboration::install(&mut builder);

        let socket = self.home.join("daemon.sock");
        let _ = std::fs::remove_file(&socket);
        serve(
            builder,
            ServerConfig {
                unix_path: Some(socket),
                product_home: Some(self.home.clone()),
                target_home: Some(self.home.join("rust")),
                chatgpt_api_base: Some(self.api_base.clone()),
                idle_unload_after: Duration::from_secs(3600),
                session_defaults: dim_agent_runtime::SessionConfig {
                    tools: Some(vec!["agent".into()]),
                    permission_policy: PermissionPolicy {
                        preset: PermissionPreset::FullAccess,
                        allowed_tools: vec!["agent".into()],
                        ..PermissionPolicy::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .await
        .unwrap()
    }

    fn cleanup(self) {
        self.http.abort();
        let _ = std::fs::remove_dir_all(self.home);
    }
}

async fn select_chatgpt_model(client: &mut Client) {
    assert_ok(
        &client
            .rpc(
                "provider.refresh",
                json!({"providerId": CHATGPT_PROVIDER_ID}),
            )
            .await,
    );
    assert_ok(
        &client
            .rpc(
                "provider.select",
                json!({
                    "providerId": CHATGPT_PROVIDER_ID,
                    "modelId": CHATGPT_MODEL_ID
                }),
            )
            .await,
    );
}

async fn create_static_provider(client: &mut Client, base_url: &str) {
    let capabilities = dim_agent_types::CatalogCapabilities::with_limits(16_000, 1_000);
    assert_ok(
        &client
            .rpc(
                "provider.create",
                json!({
                    "providerId": STATIC_PROVIDER_ID,
                    "displayName": "Static Fixture",
                    "connection": {
                        "driverKind": "openai-compatible",
                        "baseUrl": base_url,
                        "auth": {"type": "anonymous"}
                    },
                    "models": [{
                        "modelId": STATIC_MODEL_ID,
                        "displayName": "Static Fixture",
                        "status": "active",
                        "capabilities": capabilities
                    }],
                    "enabled": true
                }),
            )
            .await,
    );
}

async fn session_history_events(client: &mut Client, session_id: &str) -> Vec<Value> {
    let mut events = Vec::new();
    let mut after = 0;
    loop {
        let page = client
            .rpc(
                "session.history",
                json!({
                    "sessionId": session_id,
                    "branchId": "main",
                    "after": after,
                    "limit": 1000
                }),
            )
            .await;
        assert_ok(&page);
        events.extend(page["result"]["events"].as_array().unwrap().iter().cloned());
        after = page["result"]["nextAfter"].as_u64().unwrap();
        if page["result"]["done"] == true {
            return events;
        }
    }
}

async fn wait_for_member_id(client: &mut Client, leader_id: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let events = session_history_events(client, leader_id).await;
        if let Some(member_id) = events.iter().find_map(|event| {
            (event["type"] == "collaboration" && event["name"] == "delivered")
                .then(|| event["data"]["session_id"].as_str())
                .flatten()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        }) {
            return member_id;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for collaboration/delivered on leader {leader_id}; events = {events:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_for_turn_end(client: &mut Client, session_id: &str, min_turns: usize) -> Value {
    settled("session turn reaches turn/end", async {
        loop {
            let events = session_history_events(client, session_id).await;
            let ends: Vec<_> = events
                .iter()
                .filter(|event| event["type"] == "turn" && event["name"] == "end")
                .collect();
            if ends.len() >= min_turns {
                return (*ends.last().unwrap()).clone();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
}

async fn submit_and_wait_turn(client: &mut Client, session_id: &str, text: &str) -> Value {
    let before = session_history_events(client, session_id)
        .await
        .into_iter()
        .filter(|event| event["type"] == "turn" && event["name"] == "end")
        .count();
    assert_ok(
        &client
            .rpc(
                "session.submit",
                json!({
                    "sessionId": session_id,
                    "branchId": "main",
                    "text": text
                }),
            )
            .await,
    );
    assert_ok(
        &client
            .rpc(
                "session.idle",
                json!({"sessionId": session_id, "branchId": "main"}),
            )
            .await,
    );
    wait_for_turn_end(client, session_id, before + 1).await
}

async fn verify_auto_and_manual_compaction(
    client: &mut Client,
    backend: &FakeBackend,
    session_id: &str,
) {
    for index in 0..2 {
        let seed = submit_and_wait_turn(
            client,
            session_id,
            &format!("compact-manual-seed-{index} LONG_ASSISTANT_REPLY"),
        )
        .await;
        assert_eq!(seed["data"]["status"], "completed", "{seed}");
    }

    let summaries_before_manual = backend.chatgpt_summary_count();
    let manual = client
        .rpc(
            "session.context.compact",
            json!({"sessionId": session_id, "branchId": "main"}),
        )
        .await;
    assert_ok(&manual);
    assert_eq!(manual["result"]["status"], "completed", "{manual}");
    assert_ok(
        &client
            .rpc(
                "session.idle",
                json!({"sessionId": session_id, "branchId": "main"}),
            )
            .await,
    );
    let events_after_manual = session_history_events(client, session_id).await;
    assert!(
        events_after_manual.iter().any(|event| {
            event["type"] == "context"
                && event["name"] == "compaction-start"
                && event["data"]["trigger"] == "manual"
        }),
        "expected manual compaction-start for session {session_id}"
    );
    assert!(
        backend.chatgpt_summary_count() > summaries_before_manual,
        "expected manual compaction summary request to hit the local ChatGPT backend"
    );

    let usage = client
        .rpc(
            "session.context.usage",
            json!({"sessionId": session_id, "branchId": "main"}),
        )
        .await;
    assert_ok(&usage);
    let threshold = usage["result"]["thresholdTokens"].as_f64().unwrap();
    let overhead = usage["result"]["estimatedInputTokens"].as_f64().unwrap();
    let chunk_tokens = ((threshold - overhead).max(800.0) / 4.0).ceil() as usize;
    let summaries_before_auto = backend.chatgpt_summary_count();

    let mut auto_completed = false;
    for index in 0..10 {
        let prompt = format!("compact-auto-{index} {}", "x".repeat(chunk_tokens * 4));
        let turn = submit_and_wait_turn(client, session_id, &prompt).await;
        assert_eq!(
            turn["data"]["status"], "completed",
            "turn failed while driving automatic compaction: {turn}"
        );
        let events = session_history_events(client, session_id).await;
        let has_threshold_start = events.iter().any(|event| {
            event["type"] == "context"
                && event["name"] == "compaction-start"
                && event["data"]["trigger"] == "threshold"
        });
        let completed_count = events
            .iter()
            .filter(|event| {
                event["type"] == "context"
                    && event["name"] == "compaction"
                    && event["data"]["status"] == "completed"
            })
            .count();
        if has_threshold_start && completed_count >= 2 {
            auto_completed = true;
            break;
        }
    }
    assert!(
        auto_completed,
        "expected automatic compaction to complete for session {session_id}"
    );
    assert!(
        backend.chatgpt_summary_count() > summaries_before_auto,
        "expected automatic compaction summary request to hit the local ChatGPT backend"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chatgpt_acp_v1_and_v2_sessions_reach_backend() {
    let harness = ChatGptHarness::new("dim-chatgpt-acp").await;
    let server = harness.start_server().await;
    let mut native = Client::new_version(&server, false, 4).await;
    assert_ok(
        &native
            .rpc(
                "provider.refresh",
                json!({"providerId": CHATGPT_PROVIDER_ID}),
            )
            .await,
    );
    create_static_provider(&mut native, &harness.static_base).await;
    assert_ok(
        &native
            .rpc(
                "provider.select",
                json!({
                    "providerId": STATIC_PROVIDER_ID,
                    "modelId": STATIC_MODEL_ID
                }),
            )
            .await,
    );
    let find_model_value = |reply: &Value, id_field: &str| -> String {
        reply["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option[id_field] == "model")
            .unwrap_or_else(|| panic!("missing model config option in {reply}"))["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| {
                item["value"].as_str().is_some_and(|value| {
                    value == CHATGPT_MODEL_ID
                        || value == format!("{CHATGPT_PROVIDER_ID}/{CHATGPT_MODEL_ID}")
                })
            })
            .unwrap_or_else(|| panic!("ACP model list should advertise GPT Fixture: {reply}"))
            ["value"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    let mut v1 = Peer::connect(&server).await;
    let init_v1 = v1
        .ok(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await;
    assert_eq!(init_v1["protocolVersion"], 1);
    let created_v1 = v1
        .ok(
            "session/new",
            json!({"cwd": harness.workspace, "mcpServers": []}),
        )
        .await;
    let v1_chatgpt_value = find_model_value(&created_v1, "id");
    let v1_session = created_v1["sessionId"].as_str().unwrap().to_owned();
    let v1_selected = v1
        .ok(
            "session/set_config_option",
            json!({
                "sessionId": v1_session,
                "configId": "model",
                "value": v1_chatgpt_value
            }),
        )
        .await;
    assert!(
        v1_selected["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| {
                option["id"] == "model" && option["currentValue"] == v1_chatgpt_value
            }),
        "{v1_selected}"
    );
    let v1_reply = v1
        .ok(
            "session/prompt",
            json!({
                "sessionId": v1_session,
                "prompt": [{"type": "text", "text": "ACP_V1_CHATGPT_MARKER"}]
            }),
        )
        .await;
    assert_eq!(v1_reply["stopReason"], "end_turn", "{v1_reply}");
    assert!(
        harness.backend.chatgpt_has_prompt("ACP_V1_CHATGPT_MARKER"),
        "expected ACP v1 prompt to reach the local fake ChatGPT backend"
    );
    v1.finish().await;

    let mut v2 = Peer::connect(&server).await;
    v2.initialize().await;
    let created_v2 = v2
        .ok("session/new", json!({"cwd": harness.workspace}))
        .await;
    let v2_chatgpt_value = find_model_value(&created_v2, "configId");
    let v2_session = created_v2["sessionId"].as_str().unwrap().to_owned();
    let v2_selected = v2
        .ok(
            "session/set_config_option",
            json!({
                "sessionId": v2_session,
                "configId": "model",
                "type": "id",
                "value": v2_chatgpt_value
            }),
        )
        .await;
    assert!(
        v2_selected["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| {
                option["configId"] == "model" && option["currentValue"] == v2_chatgpt_value
            }),
        "{v2_selected}"
    );
    let prompt_id = v2
        .send(
            "session/prompt",
            json!({
                "sessionId": v2_session,
                "idempotencyKey": "acp-v2-chatgpt",
                "prompt": [{"type": "text", "text": "ACP_V2_CHATGPT_MARKER"}]
            }),
        )
        .await;
    let accepted = v2.reply(prompt_id).await;
    assert!(accepted["result"]["messageId"].is_string(), "{accepted}");
    v2.wait_update(|update| update["stopReason"] == "end_turn")
        .await;
    assert!(
        harness.backend.chatgpt_has_prompt("ACP_V2_CHATGPT_MARKER"),
        "expected ACP v2 prompt to reach the local fake ChatGPT backend"
    );
    v2.finish().await;

    assert_ok(&native.rpc("daemon.shutdown", json!({})).await);
    server.join().await.unwrap();
    harness.cleanup();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chatgpt_subagents_follow_originating_session_across_nesting_and_restart() {
    let harness = ChatGptHarness::new("dim-chatgpt-sub").await;
    let server = harness.start_server().await;
    let mut client = Client::new_version(&server, false, 4).await;
    select_chatgpt_model(&mut client).await;
    create_static_provider(&mut client, &harness.static_base).await;

    let sessions = server.service::<Sessions>().unwrap();
    let automation_leader_id = sessions
        .launch(LaunchRequest {
            launch_id: None,
            agent: None,
            cwd: harness.workspace.to_string_lossy().into_owned(),
            model: Some(ModelId {
                provider_id: STATIC_PROVIDER_ID.into(),
                model_id: STATIC_MODEL_ID.into(),
            }),
            reasoning_effort: None,
            policy: Some(PermissionPolicy {
                preset: PermissionPreset::FullAccess,
                allowed_tools: vec!["agent".into()],
                ..PermissionPolicy::default()
            }),
            starter: None,
            origin: Some(LaunchOrigin::Automation),
            title: Some("automation-leader".into()),
            tools: Some(vec!["agent".into()]),
            skills: None,
            worktree: None,
        })
        .await
        .unwrap()
        .session_id;

    let auto_delegate = submit_and_wait_turn(
        &mut client,
        &automation_leader_id,
        &format!(
            "DELEGATE_AGENT:{CHATGPT_PROVIDER_ID}/{CHATGPT_MODEL_ID}|PROMPT:AUTOMATION_CHILD_REJECTED"
        ),
    )
    .await;
    assert_eq!(
        auto_delegate["data"]["status"], "completed",
        "{auto_delegate}"
    );
    let auto_child_id = wait_for_member_id(&mut client, &automation_leader_id).await;
    let auto_child_end = wait_for_turn_end(&mut client, &auto_child_id, 1).await;
    assert_eq!(
        auto_child_end["data"]["status"], "failed",
        "{auto_child_end}"
    );
    assert_eq!(auto_child_end["data"]["error"], REJECTED_MESSAGE);
    assert_eq!(
        harness.backend.chatgpt_count(),
        0,
        "subagent of an Automation session must never reach the ChatGPT backend"
    );

    let auto_grandchild_created = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&auto_grandchild_created);
    let auto_grandchild_id = auto_grandchild_created["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let conn = harness.sqlite_connection();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?2 WHERE session_id = ?1",
            [&auto_grandchild_id, &auto_child_id],
        )
        .unwrap();
    }
    let auto_grandchild_end = submit_and_wait_turn(
        &mut client,
        &auto_grandchild_id,
        "AUTOMATION_GRANDCHILD_REJECTED",
    )
    .await;
    assert_eq!(
        auto_grandchild_end["data"]["status"], "failed",
        "{auto_grandchild_end}"
    );
    assert_eq!(auto_grandchild_end["data"]["error"], REJECTED_MESSAGE);
    assert_eq!(
        harness.backend.chatgpt_count(),
        0,
        "nested subagent of an Automation session must never reach the ChatGPT backend"
    );

    let client_leader = client
        .rpc(
            "session.create",
            json!({
                "cwd": harness.workspace,
                "tools": ["agent"],
                "permissionPolicy": {"allowedTools": ["agent"]}
            }),
        )
        .await;
    assert_ok(&client_leader);
    let client_leader_id = client_leader["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let leader_end = submit_and_wait_turn(
        &mut client,
        &client_leader_id,
        "DELEGATE_AGENT:CLIENT_CHILD_MARKER",
    )
    .await;
    assert_eq!(leader_end["data"]["status"], "completed", "{leader_end}");
    let client_child_id = wait_for_member_id(&mut client, &client_leader_id).await;
    let client_child_end = wait_for_turn_end(&mut client, &client_child_id, 1).await;
    assert_eq!(
        client_child_end["data"]["status"], "completed",
        "{client_child_end}"
    );
    assert!(
        harness.backend.chatgpt_has_prompt("CLIENT_CHILD_MARKER"),
        "expected subagent from Client session to reach the fake ChatGPT backend"
    );

    let client_grandchild_created = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&client_grandchild_created);
    let client_grandchild_id = client_grandchild_created["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let conn = harness.sqlite_connection();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?2 WHERE session_id = ?1",
            [&client_grandchild_id, &client_child_id],
        )
        .unwrap();
    }
    let client_grandchild_end = submit_and_wait_turn(
        &mut client,
        &client_grandchild_id,
        "CLIENT_GRANDCHILD_MARKER",
    )
    .await;
    assert_eq!(
        client_grandchild_end["data"]["status"], "completed",
        "{client_grandchild_end}"
    );
    assert!(
        harness
            .backend
            .chatgpt_has_prompt("CLIENT_GRANDCHILD_MARKER"),
        "expected nested subagent from Client session to reach the fake ChatGPT backend"
    );

    let acp_leader = client
        .rpc(
            "session.create",
            json!({
                "cwd": harness.workspace,
                "origin": "acp",
                "tools": ["agent"],
                "permissionPolicy": {"allowedTools": ["agent"]}
            }),
        )
        .await;
    assert_ok(&acp_leader);
    let acp_leader_id = acp_leader["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let acp_end = submit_and_wait_turn(
        &mut client,
        &acp_leader_id,
        "DELEGATE_AGENT:ACP_CHILD_MARKER",
    )
    .await;
    assert_eq!(acp_end["data"]["status"], "completed", "{acp_end}");
    let acp_child_id = wait_for_member_id(&mut client, &acp_leader_id).await;
    let acp_child_end = wait_for_turn_end(&mut client, &acp_child_id, 1).await;
    assert_eq!(
        acp_child_end["data"]["status"], "completed",
        "{acp_child_end}"
    );
    assert!(
        harness.backend.chatgpt_has_prompt("ACP_CHILD_MARKER"),
        "expected subagent from ACP session to reach the fake ChatGPT backend"
    );

    let acp_grandchild_created = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&acp_grandchild_created);
    let acp_grandchild_id = acp_grandchild_created["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let conn = harness.sqlite_connection();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?2 WHERE session_id = ?1",
            [&acp_grandchild_id, &acp_child_id],
        )
        .unwrap();
    }
    let acp_grandchild_end =
        submit_and_wait_turn(&mut client, &acp_grandchild_id, "ACP_GRANDCHILD_MARKER").await;
    assert_eq!(
        acp_grandchild_end["data"]["status"], "completed",
        "{acp_grandchild_end}"
    );
    assert!(
        harness.backend.chatgpt_has_prompt("ACP_GRANDCHILD_MARKER"),
        "expected nested subagent from ACP session to reach the fake ChatGPT backend"
    );

    assert_ok(&client.rpc("daemon.shutdown", json!({})).await);
    server.join().await.unwrap();

    harness.backend.clear_chatgpt();
    let restarted = harness.start_server().await;
    let mut after_restart = Client::new_version(&restarted, false, 4).await;

    for (session_id, marker) in [
        (&auto_child_id, "REOPENED_AUTOMATION_SUBAGENT_REJECTED"),
        (
            &auto_grandchild_id,
            "REOPENED_AUTOMATION_GRANDCHILD_REJECTED",
        ),
    ] {
        let reopened = submit_and_wait_turn(&mut after_restart, session_id, marker).await;
        assert_eq!(reopened["data"]["status"], "failed", "{marker}: {reopened}");
        assert_eq!(reopened["data"]["error"], REJECTED_MESSAGE);
    }
    assert_eq!(
        harness.backend.chatgpt_count(),
        0,
        "reopened subagents of an Automation session must never reach the ChatGPT backend"
    );

    for (session_id, marker) in [
        (&client_child_id, "REOPENED_CLIENT_SUBAGENT_MARKER"),
        (&client_grandchild_id, "REOPENED_CLIENT_GRANDCHILD_MARKER"),
        (&acp_child_id, "REOPENED_ACP_SUBAGENT_MARKER"),
        (&acp_grandchild_id, "REOPENED_ACP_GRANDCHILD_MARKER"),
    ] {
        let reopened = submit_and_wait_turn(&mut after_restart, session_id, marker).await;
        assert_eq!(
            reopened["data"]["status"], "completed",
            "{marker}: {reopened}"
        );
        assert!(harness.backend.chatgpt_has_prompt(marker));
    }

    assert_ok(&after_restart.rpc("daemon.shutdown", json!({})).await);
    restarted.join().await.unwrap();
    harness.cleanup();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chatgpt_rejects_non_admitted_origins_sessionless_cycles_and_read_errors() {
    let harness = ChatGptHarness::new("dim-chatgpt-deny").await;
    let server = harness.start_server().await;
    let mut client = Client::new_version(&server, false, 4).await;
    select_chatgpt_model(&mut client).await;

    let sessions = server.service::<Sessions>().unwrap();
    let automation_id = sessions
        .launch(LaunchRequest {
            launch_id: None,
            agent: None,
            cwd: harness.workspace.to_string_lossy().into_owned(),
            model: None,
            reasoning_effort: None,
            policy: None,
            starter: None,
            origin: Some(LaunchOrigin::Automation),
            title: Some("automation-direct".into()),
            tools: None,
            skills: None,
            worktree: None,
        })
        .await
        .unwrap()
        .session_id;
    let auto_end = submit_and_wait_turn(&mut client, &automation_id, "automation denied").await;
    assert_eq!(auto_end["data"]["status"], "failed", "{auto_end}");
    assert_eq!(auto_end["data"]["error"], REJECTED_MESSAGE);

    let parentless_internal_id = sessions
        .launch(LaunchRequest {
            launch_id: None,
            agent: None,
            cwd: harness.workspace.to_string_lossy().into_owned(),
            model: None,
            reasoning_effort: None,
            policy: None,
            starter: None,
            origin: None,
            title: Some("internal-no-parent".into()),
            tools: None,
            skills: None,
            worktree: None,
        })
        .await
        .unwrap()
        .session_id;
    let internal_end =
        submit_and_wait_turn(&mut client, &parentless_internal_id, "internal denied").await;
    assert_eq!(internal_end["data"]["status"], "failed", "{internal_end}");
    assert_eq!(internal_end["data"]["error"], REJECTED_MESSAGE);

    let unknown_created = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&unknown_created);
    let unknown_id = unknown_created["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let cycle_a = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&cycle_a);
    let cycle_a_id = cycle_a["result"]["sessionId"].as_str().unwrap().to_owned();
    let cycle_b = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&cycle_b);
    let cycle_b_id = cycle_b["result"]["sessionId"].as_str().unwrap().to_owned();
    let self_cycle = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&self_cycle);
    let self_cycle_id = self_cycle["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let conn = harness.sqlite_connection();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'unknown' WHERE session_id = ?1",
            [&unknown_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?2 WHERE session_id = ?1",
            [&cycle_a_id, &cycle_b_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?2 WHERE session_id = ?1",
            [&cycle_b_id, &cycle_a_id],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?1 WHERE session_id = ?1",
            [&self_cycle_id],
        )
        .unwrap();
    }

    for (label, id) in [
        ("unknown origin", &unknown_id),
        ("two-node parent cycle", &cycle_a_id),
        ("self parent cycle", &self_cycle_id),
    ] {
        let end = submit_and_wait_turn(&mut client, id, label).await;
        assert_eq!(end["data"]["status"], "failed", "{label}: {end}");
        assert_eq!(end["data"]["error"], REJECTED_MESSAGE, "{label}: {end}");
    }

    let adopted_snapshot = server
        .agent()
        .unwrap()
        .get_session(&unknown_id)
        .unwrap()
        .config()
        .model
        .capability_snapshot
        .clone();
    let resolver = server.service::<ProviderConnectionResolver>().unwrap();
    let sessionless_request = ModelRequest {
        provider_id: CHATGPT_PROVIDER_ID.into(),
        model_id: CHATGPT_MODEL_ID.into(),
        system: None,
        messages: vec![Arc::new(Message::text(Role::User, "no session"))],
        tools: None,
        config: None,
        capability_snapshot: adopted_snapshot,
        metadata: None,
    };
    let sessionless_err = resolver
        .0
        .resolve(Arc::new(sessionless_request), CancellationToken::new())
        .await
        .err()
        .expect("sessionless openai-chatgpt request must be rejected");
    assert!(
        matches!(
            sessionless_err,
            HostError::Failed {
                kind: HostErrorKind::InvalidRequest,
                ref message,
                ..
            } if message == REJECTED_MESSAGE
        ),
        "unexpected sessionless error: {sessionless_err:?}"
    );

    let read_fail_created = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&read_fail_created);
    let read_fail_id = read_fail_created["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    dim_app_server::storage::fail_creation_record(&read_fail_id);
    let read_fail_end =
        submit_and_wait_turn(&mut client, &read_fail_id, "creation record fails").await;
    assert_eq!(
        read_fail_end["data"]["status"], "failed",
        "creation_record read failure must fail closed: {read_fail_end}"
    );
    assert_eq!(
        read_fail_end["data"]["error"], CREATION_RECORD_READ_ERROR,
        "creation_record read failure must surface the storage read error: {read_fail_end}"
    );

    let parent_read_fail_child = client
        .rpc("session.create", json!({"cwd": harness.workspace}))
        .await;
    assert_ok(&parent_read_fail_child);
    let parent_read_fail_child_id = parent_read_fail_child["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    {
        let conn = harness.sqlite_connection();
        conn.execute(
            "UPDATE agent_sessions SET origin = 'internal', leader_session_id = ?2 WHERE session_id = ?1",
            [&parent_read_fail_child_id, &read_fail_id],
        )
        .unwrap();
    }
    dim_app_server::storage::fail_creation_record(&read_fail_id);
    let parent_read_fail_end = submit_and_wait_turn(
        &mut client,
        &parent_read_fail_child_id,
        "parent creation record fails",
    )
    .await;
    assert_eq!(
        parent_read_fail_end["data"]["status"], "failed",
        "parent creation_record read failure must fail closed: {parent_read_fail_end}"
    );
    assert_eq!(
        parent_read_fail_end["data"]["error"], CREATION_RECORD_READ_ERROR,
        "parent creation_record read failure must surface the storage read error: {parent_read_fail_end}"
    );

    assert_eq!(
        harness.backend.chatgpt_count(),
        0,
        "none of the rejected or failing requests may reach the ChatGPT backend"
    );

    assert_ok(&client.rpc("daemon.shutdown", json!({})).await);
    server.join().await.unwrap();
    harness.cleanup();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chatgpt_manual_and_automatic_compaction_work_in_acp_and_subagent_sessions() {
    let harness = ChatGptHarness::new("dim-chatgpt-compact").await;
    let server = harness.start_server().await;
    let mut client = Client::new_version(&server, false, 4).await;
    select_chatgpt_model(&mut client).await;

    let mut acp = Peer::connect(&server).await;
    acp.initialize().await;
    let created = acp
        .ok("session/new", json!({"cwd": harness.workspace}))
        .await;
    let acp_session_id = created["sessionId"].as_str().unwrap().to_owned();
    acp.finish().await;

    verify_auto_and_manual_compaction(&mut client, &harness.backend, &acp_session_id).await;

    let leader = client
        .rpc(
            "session.create",
            json!({
                "cwd": harness.workspace,
                "tools": ["agent"],
                "permissionPolicy": {"allowedTools": ["agent"]}
            }),
        )
        .await;
    assert_ok(&leader);
    let leader_id = leader["result"]["sessionId"].as_str().unwrap().to_owned();
    let delegated =
        submit_and_wait_turn(&mut client, &leader_id, "DELEGATE_AGENT:COMPACT_SUBAGENT").await;
    assert_eq!(delegated["data"]["status"], "completed", "{delegated}");
    let member_id = wait_for_member_id(&mut client, &leader_id).await;
    let member_end = wait_for_turn_end(&mut client, &member_id, 1).await;
    assert_eq!(member_end["data"]["status"], "completed", "{member_end}");

    verify_auto_and_manual_compaction(&mut client, &harness.backend, &member_id).await;

    assert_ok(&client.rpc("daemon.shutdown", json!({})).await);
    server.join().await.unwrap();
    harness.cleanup();
}
