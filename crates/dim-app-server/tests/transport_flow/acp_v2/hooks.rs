use super::*;
use dim_agent_capabilities::{
    defaults::{self, adapters::EchoModel},
    hooks::testing::watch_startup_waiting,
    host::{ModelDriver, ModelStream},
    model_provider::ModelProviderPlugin,
    workspace_tools::WorkspaceToolsConfig,
};
use dim_agent_types::ModelRequest;
use std::{path::Path, sync::Mutex};

#[derive(Default)]
struct RecordingModel {
    requests: Mutex<Vec<ModelRequest>>,
}

impl ModelDriver for RecordingModel {
    fn invoke(
        &self,
        request: Arc<ModelRequest>,
        connection: dim_agent_capabilities::host::ModelConnection,
        cancel: CancellationToken,
    ) -> HostFuture<'_, ModelStream> {
        self.requests.lock().unwrap().push((*request).clone());
        EchoModel.invoke(request, connection, cancel)
    }
}

async fn hooks_server(home: &Path) -> (RunningServer, Client, Arc<RecordingModel>) {
    let native = home.join("native");
    std::fs::create_dir_all(home.join("user")).unwrap();
    std::fs::create_dir_all(home.join("work")).unwrap();
    let model = Arc::new(RecordingModel::default());
    let mut builder = AgentBuilder::new(AgentConfig::default());
    defaults::install_local_execution(
        &mut builder,
        ModelProviderPlugin::new,
        WorkspaceToolsConfig {
            boundary: None,
            output_root: native.join("outputs"),
        },
        Default::default(),
    );
    dim_app_server::permissions::rules::install(&mut builder);
    dim_codemode::install(&mut builder);
    dim_agent_questions::install(&mut builder);
    dim_app_server::collaboration::install(&mut builder);
    dim_app_server::plugin_manager::hooks_settings::install(&mut builder);
    dim_agent_capabilities::hooks::install(&mut builder);
    defaults::mock_model_hosts_with_model(&mut builder, HistoryRenderer::default(), model.clone());
    let server = serve(
        builder,
        ServerConfig {
            product_home: Some(home.into()),
            platform_home: Some(home.join("user")),
            target_home: Some(native.clone()),
            unix_path: Some(native.join("daemon.sock")),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut client = Client::new_version(&server, false, 3).await;
    let provider = uuid::Uuid::new_v4().to_string();
    assert_ok(
        &client
            .rpc(
                "provider.create",
                json!({
                    "providerId": provider,
                    "displayName": "Fixture",
                    "connection": {
                        "driverKind": "openai-compatible",
                        "baseUrl": "http://127.0.0.1:9/v1",
                        "auth": {"type": "anonymous"}
                    },
                    "models": [{
                        "modelId": "alpha",
                        "displayName": "alpha",
                        "status": "active",
                        "capabilities": dim_agent_types::CatalogCapabilities::with_limits(32000, 2048)
                    }],
                    "enabled": true
                }),
            )
            .await,
    );
    assert_ok(
        &client
            .rpc(
                "provider.select",
                json!({"providerId": provider, "modelId": "alpha"}),
            )
            .await,
    );
    (server, client, model)
}

async fn save_session_start_hook(client: &mut Client, command: &str) {
    let catalog = client.rpc("hooks.catalog", json!({})).await;
    assert_ok(&catalog);
    let revision = catalog["result"]["userRevision"].clone();
    let saved = client
        .rpc(
            "hooks.save",
            json!({
                "expectedRevision": revision,
                "document": {
                    "hooks": {
                        "SessionStart": [{
                            "matcher": "startup",
                            "hooks": [{"type": "command", "command": command}]
                        }]
                    }
                }
            }),
        )
        .await;
    assert_ok(&saved);
}

async fn wait_file(path: &Path, what: &str) {
    settled(what, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

async fn wait_pid_gone(pid: u32, what: &str) {
    settled(what, async {
        loop {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stderr(std::process::Stdio::null())
                .status()
                .map(|status| status.success())
                .unwrap_or(false);
            if !alive {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

async fn wait_state(peer: &mut Peer, state: &str) -> Value {
    let start = peer.updates.len();
    loop {
        if let Some(found) = peer.updates[start..]
            .iter()
            .find(|u| u["sessionUpdate"] == "state_update" && u["state"] == state)
            .cloned()
        {
            return found;
        }
        let frame = peer.read().await;
        peer.update(frame);
    }
}

fn exported_positions(exported: &Value) -> (Option<usize>, Option<usize>, Option<usize>) {
    let events = exported["result"]["archive"]["events"]
        .as_array()
        .expect("exported events array");
    let user_pos = events.iter().position(|event| {
        event["type"] == "input" && event["name"] == "message" && event["data"]["user"].is_object()
    });
    let start_pos = events.iter().position(|event| {
        event["type"] == "input"
            && event["name"] == "message"
            && event["data"]["blocks"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| {
                    block["key"]
                        .as_str()
                        .is_some_and(|k| k.starts_with("hooks:session-start/"))
                })
            })
    });
    let model_pos = events
        .iter()
        .position(|event| event["type"] == "step" && event["name"] == "model-start");
    (user_pos, start_pos, model_pos)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn immediate_first_prompt_waits_for_session_start_across_acp_v1_v2_and_native_submit() {
    let home = private_temp_dir("acp-hooks-wait-");
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();

    let (server, mut client, model) = hooks_server(&root).await;

    for (label, is_acp, is_v2) in [
        ("acp-v1", true, false),
        ("acp-v2", true, true),
        ("native", false, false),
    ] {
        model.requests.lock().unwrap().clear();
        let entered = root.join(format!("{label}-entered"));
        let gate = root.join(format!("{label}-gate"));
        let ctx_token = format!("SESSION_START_CTX_{label}");
        save_session_start_hook(
            &mut client,
            &format!(
                "printf 'e' > {}; while [ ! -f {} ]; do sleep 0.02; done; printf '{}'",
                entered.display(),
                gate.display(),
                ctx_token,
            ),
        )
        .await;
        let mut waiting = watch_startup_waiting(&cwd);

        let session_id = if is_acp {
            let mut peer = Peer::connect(&server).await;
            if is_v2 {
                peer.initialize().await;
            } else {
                let init = peer.ok("initialize", json!({"protocolVersion": 1})).await;
                assert_eq!(init["protocolVersion"], 1);
            }
            let created = peer
                .ok("session/new", json!({"cwd": cwd_str, "mcpServers": []}))
                .await;
            let id = created["sessionId"].as_str().unwrap().to_owned();
            wait_file(&entered, &format!("{label} SessionStart entered")).await;

            peer.updates.clear();
            let req = peer
                .send(
                    "session/prompt",
                    json!({"sessionId": id, "prompt": [{"type": "text", "text": "hello first"}]}),
                )
                .await;
            if is_v2 {
                let reply = peer.reply(req).await;
                assert!(reply["result"]["messageId"].is_string(), "{label}: {reply}");
                if !peer
                    .updates
                    .iter()
                    .any(|u| u["sessionUpdate"] == "state_update" && u["state"] == "running")
                {
                    wait_state(&mut peer, "running").await;
                }
            }
            settled(
                &format!("{label} turn reached startup gate"),
                waiting.next(),
            )
            .await;
            assert!(model.requests.lock().unwrap().is_empty());

            std::fs::write(&gate, "").unwrap();
            if is_v2 {
                let idle = wait_state(&mut peer, "idle").await;
                assert_eq!(idle["stopReason"], "end_turn", "{label}: {idle}");
            } else {
                let reply = peer.reply(req).await;
                assert_eq!(
                    reply["result"]["stopReason"], "end_turn",
                    "{label}: {reply}"
                );
            }
            id
        } else {
            let created = client.rpc("session.create", json!({"cwd": cwd_str})).await;
            assert_ok(&created);
            let id = created["result"]["sessionId"].as_str().unwrap().to_owned();
            wait_file(&entered, "native SessionStart entered").await;

            let submitted = client
                .rpc(
                    "session.submit",
                    json!({
                        "sessionId": id,
                        "branchId": "main",
                        "mode": "queue",
                        "text": "hello first"
                    }),
                )
                .await;
            assert_ok(&submitted);
            settled("native turn reached startup gate", waiting.next()).await;
            assert!(model.requests.lock().unwrap().is_empty());

            std::fs::write(&gate, "").unwrap();
            let idle = client
                .rpc("session.idle", json!({"sessionId": id, "branchId": "main"}))
                .await;
            assert_ok(&idle);
            id
        };

        let requests = model.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1, "{label} expected one model request");
        let first_text = serde_json::to_string(&requests[0].messages).unwrap();
        assert!(
            first_text.contains(&ctx_token),
            "{label} missing SessionStart context in first model request: {first_text}"
        );
        assert!(first_text.contains("hello first"), "{label}: {first_text}");

        let exported = client
            .rpc("session.export", json!({"sessionId": session_id}))
            .await;
        assert_ok(&exported);
        let (user_pos, start_pos, model_pos) = exported_positions(&exported);
        assert!(
            matches!((user_pos, start_pos, model_pos), (Some(u), Some(s), Some(m)) if u < s && s < m),
            "{label} expected user < session-start < model-start in export, got user={user_pos:?} start={start_pos:?} model={model_pos:?}"
        );
    }

    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_and_double_cancel_while_gated_preserves_session_start_across_v1_v2_and_native() {
    let home = private_temp_dir("acp-hooks-cancel-");
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();

    let (server, mut client, model) = hooks_server(&root).await;

    for (label, mode) in [("acp-v1", "v1"), ("acp-v2", "v2"), ("native", "native")] {
        model.requests.lock().unwrap().clear();
        let entered = root.join(format!("{label}-entered"));
        let gate = root.join(format!("{label}-gate"));
        let ctx_token = format!("CANCEL_SURVIVED_{label}");
        save_session_start_hook(
            &mut client,
            &format!(
                "printf 'e' > {}; while [ ! -f {} ]; do sleep 0.02; done; printf '{}'",
                entered.display(),
                gate.display(),
                ctx_token,
            ),
        )
        .await;
        let mut waiting = watch_startup_waiting(&cwd);

        match mode {
            "v1" => {
                let mut peer = Peer::connect(&server).await;
                let init = peer.ok("initialize", json!({"protocolVersion": 1})).await;
                assert_eq!(init["protocolVersion"], 1);
                let created = peer
                    .ok("session/new", json!({"cwd": cwd_str, "mcpServers": []}))
                    .await;
                let id = created["sessionId"].as_str().unwrap().to_owned();
                wait_file(&entered, "v1 SessionStart entered").await;

                let req = peer
                    .send(
                        "session/prompt",
                        json!({"sessionId": id, "prompt": [{"type": "text", "text": "cancel me"}]}),
                    )
                    .await;
                settled("v1 reached startup gate", waiting.next()).await;
                peer.notify("session/cancel", json!({"sessionId": id}))
                    .await;
                let cancelled = peer.reply(req).await;
                assert_eq!(
                    cancelled["result"]["stopReason"], "cancelled",
                    "{cancelled}"
                );
                peer.notify("session/cancel", json!({"sessionId": id}))
                    .await;
                settled("v1 second cancel committed stop/interrupt", async {
                    loop {
                        let exported = client.rpc("session.export", json!({"sessionId": id})).await;
                        assert_ok(&exported);
                        let interrupts = exported["result"]["archive"]["events"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|e| e["type"] == "stop" && e["name"] == "interrupt")
                            .count();
                        if interrupts >= 2 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await;
                assert!(model.requests.lock().unwrap().is_empty());

                let follow = peer
                    .send(
                        "session/prompt",
                        json!({"sessionId": id, "prompt": [{"type": "text", "text": "after cancel"}]}),
                    )
                    .await;
                settled("v1 followup reached startup gate", waiting.next()).await;
                std::fs::write(&gate, "").unwrap();
                let done = peer.reply(follow).await;
                assert_eq!(done["result"]["stopReason"], "end_turn", "{done}");
            }
            "v2" => {
                let mut peer = Peer::connect(&server).await;
                peer.initialize().await;
                let created = peer
                    .ok("session/new", json!({"cwd": cwd_str, "mcpServers": []}))
                    .await;
                let id = created["sessionId"].as_str().unwrap().to_owned();
                wait_file(&entered, "v2 SessionStart entered").await;

                peer.updates.clear();
                let req = peer
                    .send(
                        "session/prompt",
                        json!({"sessionId": id, "prompt": [{"type": "text", "text": "cancel me"}]}),
                    )
                    .await;
                let reply = peer.reply(req).await;
                assert!(reply["result"]["messageId"].is_string(), "{reply}");
                if !peer
                    .updates
                    .iter()
                    .any(|u| u["sessionUpdate"] == "state_update" && u["state"] == "running")
                {
                    wait_state(&mut peer, "running").await;
                }
                settled("v2 reached startup gate", waiting.next()).await;

                peer.updates.clear();
                peer.notify("session/cancel", json!({"sessionId": id}))
                    .await;
                let idle = wait_state(&mut peer, "idle").await;
                assert_eq!(idle["stopReason"], "cancelled", "{idle}");
                peer.notify("session/cancel", json!({"sessionId": id}))
                    .await;
                assert!(model.requests.lock().unwrap().is_empty());

                peer.updates.clear();
                let follow = peer
                    .send(
                        "session/prompt",
                        json!({"sessionId": id, "prompt": [{"type": "text", "text": "after cancel"}]}),
                    )
                    .await;
                let follow_reply = peer.reply(follow).await;
                assert!(follow_reply["result"]["messageId"].is_string());
                if !peer
                    .updates
                    .iter()
                    .any(|u| u["sessionUpdate"] == "state_update" && u["state"] == "running")
                {
                    wait_state(&mut peer, "running").await;
                }
                settled("v2 followup reached startup gate", waiting.next()).await;
                std::fs::write(&gate, "").unwrap();
                let done = wait_state(&mut peer, "idle").await;
                assert_eq!(done["stopReason"], "end_turn", "{done}");
            }
            _ => {
                let created = client.rpc("session.create", json!({"cwd": cwd_str})).await;
                assert_ok(&created);
                let id = created["result"]["sessionId"].as_str().unwrap().to_owned();
                wait_file(&entered, "native SessionStart entered").await;

                let first = client
                    .rpc(
                        "session.submit",
                        json!({
                            "sessionId": id,
                            "branchId": "main",
                            "mode": "queue",
                            "text": "cancel me"
                        }),
                    )
                    .await;
                assert_ok(&first);
                settled("native reached startup gate", waiting.next()).await;
                let stopped = client
                    .rpc(
                        "session.stop",
                        json!({"sessionId": id, "branchId": "main", "reason": "stop"}),
                    )
                    .await;
                assert_ok(&stopped);
                let idle = client
                    .rpc("session.idle", json!({"sessionId": id, "branchId": "main"}))
                    .await;
                assert_ok(&idle);
                assert!(model.requests.lock().unwrap().is_empty());

                let second = client
                    .rpc(
                        "session.submit",
                        json!({
                            "sessionId": id,
                            "branchId": "main",
                            "mode": "queue",
                            "text": "after cancel"
                        }),
                    )
                    .await;
                assert_ok(&second);
                settled("native followup reached startup gate", waiting.next()).await;
                std::fs::write(&gate, "").unwrap();
                let idle2 = client
                    .rpc("session.idle", json!({"sessionId": id, "branchId": "main"}))
                    .await;
                assert_ok(&idle2);
            }
        }

        let requests = model.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 1, "{label} expected one model request");
        let text = serde_json::to_string(&requests[0].messages).unwrap();
        assert!(text.contains(&ctx_token), "{label}: {text}");
        assert!(text.contains("after cancel"), "{label}: {text}");
    }

    server.shutdown();
    server.join().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_session_and_shutdown_while_gated_do_not_hang() {
    let home = private_temp_dir("acp-hooks-close-");
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();

    let (server, mut client, _model) = hooks_server(&root).await;

    let close_pid = root.join("close-pid");
    let close_pid_tmp = root.join("close-pid.tmp");
    save_session_start_hook(
        &mut client,
        &format!(
            "printf '%s' \"$$\" > {} && mv {} {}; exec sleep 60",
            close_pid_tmp.display(),
            close_pid_tmp.display(),
            close_pid.display(),
        ),
    )
    .await;
    let mut waiting = watch_startup_waiting(&cwd);
    let mut peer = Peer::connect(&server).await;
    peer.initialize().await;
    let created = peer
        .ok("session/new", json!({"cwd": cwd_str, "mcpServers": []}))
        .await;
    let id = created["sessionId"].as_str().unwrap().to_owned();
    wait_file(&close_pid, "close hook started").await;
    let pid = read_pid(&close_pid);

    let req = peer
        .send(
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "closing"}]}),
        )
        .await;
    let reply = peer.reply(req).await;
    assert!(reply["result"]["messageId"].is_string(), "{reply}");
    settled("v2 turn gated before close", waiting.next()).await;
    peer.ok("session/close", json!({"sessionId": id})).await;
    assert_ok(&client.rpc("session.close", json!({"sessionId": id})).await);
    wait_pid_gone(pid, "SessionStart hook killed on session.close").await;

    let shutdown_pid = root.join("shutdown-pid");
    let shutdown_pid_tmp = root.join("shutdown-pid.tmp");
    save_session_start_hook(
        &mut client,
        &format!(
            "printf '%s' \"$$\" > {} && mv {} {}; exec sleep 60",
            shutdown_pid_tmp.display(),
            shutdown_pid_tmp.display(),
            shutdown_pid.display(),
        ),
    )
    .await;
    let created2 = client.rpc("session.create", json!({"cwd": cwd_str})).await;
    assert_ok(&created2);
    let id2 = created2["result"]["sessionId"].as_str().unwrap().to_owned();
    wait_file(&shutdown_pid, "shutdown hook started").await;
    let pid2 = read_pid(&shutdown_pid);
    assert_ok(
        &client
            .rpc(
                "session.submit",
                json!({
                    "sessionId": id2,
                    "branchId": "main",
                    "mode": "queue",
                    "text": "shutting down"
                }),
            )
            .await,
    );
    settled("native turn gated before shutdown", waiting.next()).await;

    server.shutdown();
    settled("server shutdown completes while gated", server.join())
        .await
        .unwrap();
    wait_pid_gone(pid2, "SessionStart hook killed on server shutdown").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subagent_cancelled_while_gated_stops_without_waiting_for_session_start() {
    let home = private_temp_dir("acp-hooks-subagent-cancel-");
    let root = home.path().canonicalize().unwrap();
    let cwd = root.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd_str = cwd.to_string_lossy().to_string();

    let (server, mut client, model) = hooks_server(&root).await;
    let entered = root.join("member-start-entered");
    let gate = root.join("member-start-gate");
    save_session_start_hook(
        &mut client,
        &format!(
            "payload=$(cat); case \"$payload\" in *'\"collaboration_role\":\"member\"'*) printf 'e' > {}; while [ ! -f {} ]; do sleep 0.02; done; printf 'MEMBER_CTX' ;; esac",
            entered.display(),
            gate.display(),
        ),
    )
    .await;

    let created = client
        .rpc(
            "session.create",
            json!({
                "cwd": cwd_str,
                "tools": ["agent"],
                "permissionPolicy": {"preset": "full-access"}
            }),
        )
        .await;
    assert_ok(&created);
    let lead = created["result"]["sessionId"].as_str().unwrap().to_owned();

    let mut waiting = watch_startup_waiting(&cwd);
    let mut peer = Peer::observe_files(&server, &lead, &cwd).await;
    let assign = format!(
        "tool:agent {}",
        json!({
            "action": "request",
            "title": "Worker",
            "profile": {
                "name": "worker",
                "description": "gated worker",
                "systemPrompt": "work",
                "tools": ["agent"]
            },
            "prompt": "work while gated"
        })
    );
    let req = peer
        .send(
            "session/prompt",
            json!({"sessionId": lead, "prompt": [{"type": "text", "text": assign}]}),
        )
        .await;
    let mut child = None;
    while child.is_none() {
        let frame = peer.read().await;
        if frame["id"] == req {
            continue;
        }
        let update = &frame["params"]["update"];
        if update["sessionUpdate"] == "subagent_update" && update["state"]["state"] == "running" {
            child = Some(update["sessionId"].clone());
        }
    }
    let child = child.unwrap();
    wait_file(&entered, "member SessionStart entered").await;
    settled("member turn hit startup gate", waiting.next()).await;

    peer.notify("session/cancel", json!({"sessionId": child}))
        .await;
    let cancelled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = peer.read().await;
            let update = &frame["params"]["update"];
            if update["sessionId"] == child && update["state"]["state"] == "idle" {
                break update["state"]["stopReason"].clone();
            }
        }
    })
    .await
    .expect("subagent cancel must stop gated member without waiting for SessionStart");
    assert_eq!(cancelled, "cancelled");
    assert!(
        model.requests.lock().unwrap().iter().all(|req| {
            req.metadata.as_ref().and_then(|m| m.session_id.as_deref()) == Some(lead.as_str())
        }),
        "cancelled gated member must not send any model request"
    );

    std::fs::write(&gate, "").unwrap();
    server.shutdown();
    server.join().await.unwrap();
}
