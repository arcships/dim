use super::model_startup::{endpoint, start_configured};
use super::*;
use axum::Router;
use std::sync::Mutex as StdMutex;

type Seen = Arc<StdMutex<Vec<(axum::http::Uri, axum::http::HeaderMap, Value)>>>;

fn assert_no_boolean_type(value: &Value) {
    match value {
        Value::Object(map) => {
            assert_ne!(
                map.get("type"),
                Some(&json!("boolean")),
                "unexpected boolean config option in outbound frame: {value}"
            );
            for child in map.values() {
                assert_no_boolean_type(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_boolean_type(item);
            }
        }
        _ => {}
    }
}

fn find_option<'a>(options: &'a Value, id_key: &str, key: &str) -> Option<&'a Value> {
    options
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item[id_key] == key)
}

async fn setup_tier_provider(client: &mut Client, base: &str) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let reasoning_caps = dim_agent_types::CatalogCapabilities {
        reasoning: true,
        ..dim_agent_types::CatalogCapabilities::with_limits(64000, 2048)
    };
    let plain_caps = dim_agent_types::CatalogCapabilities::with_limits(64000, 2048);
    assert_ok(
        &client
            .rpc(
                "provider.create",
                json!({
                    "providerId": id,
                    "displayName": "Fast mode fixture",
                    "enabled": true,
                    "connection": {
                        "driverKind": "openai-compatible",
                        "baseUrl": base,
                        "auth": {"type": "anonymous"}
                    },
                    "models": [
                        {
                            "modelId": "fast-model",
                            "displayName": "Fast Model",
                            "status": "active",
                            "capabilities": reasoning_caps,
                            "metadata": {
                                "reasoning": {"supported": true, "effortOptions": ["low", "high"]},
                                "serviceTier": {"supported": true, "options": ["default", "priority"]}
                            }
                        },
                        {
                            "modelId": "fast-default-on",
                            "displayName": "Fast Default On",
                            "status": "active",
                            "capabilities": plain_caps,
                            "metadata": {
                                "serviceTier": {"supported": true, "default": "priority", "options": ["default", "priority"]}
                            }
                        },
                        {
                            "modelId": "plain-model",
                            "displayName": "Plain Model",
                            "status": "active",
                            "capabilities": reasoning_caps,
                            "metadata": {
                                "reasoning": {"supported": true, "effortOptions": ["low", "high"]}
                            }
                        },
                        {
                            "modelId": "partial-tier",
                            "displayName": "Partial Tier",
                            "status": "active",
                            "capabilities": plain_caps,
                            "metadata": {
                                "serviceTier": {"supported": true, "options": ["priority"]}
                            }
                        }
                    ]
                }),
            )
            .await,
    );
    assert_ok(
        &client
            .rpc(
                "provider.select",
                json!({"providerId": id, "modelId": "fast-model"}),
            )
            .await,
    );
    id
}

async fn start_fake_model() -> (String, Seen, CancellationToken, tokio::task::JoinHandle<()>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let app = Router::new().fallback(endpoint).with_state(seen.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(stopped.cancelled_owned())
            .await
            .unwrap();
    });
    (base, seen, stop, task)
}

async fn prompt_v2(peer: &mut Peer, seen: &Seen, session_id: &str, text: &str) -> Value {
    let before = seen.lock().unwrap().len();
    peer.updates.clear();
    peer.ok(
        "session/prompt",
        json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
    )
    .await;
    peer.wait_update(|u| u["stopReason"] == "end_turn").await;
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), before + 1);
    requests.last().unwrap().2.clone()
}

async fn prompt_v1(
    peer: &mut Peer,
    seen: &Seen,
    session_id: &str,
    text: &str,
    forbid_boolean: bool,
) -> Value {
    let before = seen.lock().unwrap().len();
    peer.updates.clear();
    let result = peer
        .ok(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
        )
        .await;
    assert_eq!(result["stopReason"], "end_turn", "{result}");
    if forbid_boolean {
        assert_no_boolean_type(&result);
        for update in &peer.updates {
            assert_no_boolean_type(update);
        }
    }
    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), before + 1);
    requests.last().unwrap().2.clone()
}

async fn finish_v1(mut peer: Peer, forbid_boolean: bool) {
    if forbid_boolean {
        for update in &peer.updates {
            assert_no_boolean_type(update);
        }
    }
    peer.stream.get_mut().shutdown().await.unwrap();
    settled("gateway shutdown", peer.finished)
        .await
        .unwrap()
        .unwrap();
    peer.mounted.dispose().await.unwrap();
    peer.root.shutdown().await.unwrap();
    loop {
        let mut trailing = String::new();
        if settled("ACP EOF", peer.stream.read_line(&mut trailing))
            .await
            .unwrap()
            == 0
        {
            break;
        }
        let frame: Value = serde_json::from_str(&trailing).unwrap();
        if forbid_boolean {
            assert_no_boolean_type(&frame);
        }
        assert!(
            matches!(
                frame["params"]["update"]["sessionUpdate"].as_str(),
                Some("available_commands_update" | "usage_update")
            ),
            "unexpected trailing frame {trailing}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_mode_end_to_end_v2_toggles_initial_options_model_switches_and_model_requests() {
    let (base, seen, stop, model_server) = start_fake_model().await;
    let home = temp_dir("dim-acp-v2-fast-");
    let cwd = home.path().canonicalize().unwrap();
    let server = start_configured(&cwd, false, ServerConfig::default()).await;
    let mut native = Client::new_version(&server, false, 3).await;
    let provider = setup_tier_provider(&mut native, &base).await;

    let mut peer = Peer::connect(&server).await;
    peer.initialize().await;

    let preview = peer.ok("session/options", json!({"cwd": cwd})).await;
    let ids: Vec<&str> = preview["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["configId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["mode", "model", "effort", "fast"]);
    let fast_opt = option(&preview, "fast");
    assert_eq!(fast_opt["name"], "Fast mode");
    assert_eq!(fast_opt["category"], "speed");
    assert_eq!(fast_opt["type"], "boolean");
    assert_eq!(fast_opt["currentValue"], false);

    let opened = peer
        .ok(
            "session/new",
            json!({
                "cwd": cwd,
                "configOptions": [{"configId": "fast", "type": "boolean", "value": true}]
            }),
        )
        .await;
    let sid = opened["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(option(&opened, "fast")["currentValue"], true);

    let first_req = prompt_v2(&mut peer, &seen, &sid, "turn one").await;
    assert_eq!(first_req["service_tier"], "priority", "{first_req}");

    let turned_off = peer
        .ok(
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "fast", "type": "boolean", "value": false}),
        )
        .await;
    assert_eq!(option(&turned_off, "fast")["currentValue"], false);
    let second_req = prompt_v2(&mut peer, &seen, &sid, "turn two").await;
    assert_eq!(second_req["service_tier"], "default", "{second_req}");

    let turned_on = peer
        .ok(
            "session/set_config_option",
            json!({"sessionId": sid, "configId": "fast", "type": "boolean", "value": true}),
        )
        .await;
    assert_eq!(option(&turned_on, "fast")["currentValue"], true);
    let third_req = prompt_v2(&mut peer, &seen, &sid, "turn three").await;
    assert_eq!(third_req["service_tier"], "priority", "{third_req}");

    peer.error(
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "fast", "type": "id", "value": "off"}),
        -32602,
    )
    .await;
    peer.error(
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "effort", "type": "boolean", "value": true}),
        -32602,
    )
    .await;

    peer.updates.clear();
    assert_ok(
        &native
            .rpc(
                "session.model.update",
                json!({"sessionId": sid, "branchId": "main", "modelPreferences": {"serviceTier": "default"}}),
            )
            .await,
    );
    peer.wait_update(|u| u["sessionUpdate"] == "config_option_update")
        .await;
    let external_update = peer
        .config_update_options()
        .last()
        .expect("config update from external client");
    assert_eq!(
        find_option(external_update, "configId", "fast").unwrap()["currentValue"],
        false
    );

    peer.ok("session/close", json!({"sessionId": sid})).await;
    let saved_opts = peer
        .ok("session/options", json!({"cwd": cwd, "sessionId": sid}))
        .await;
    assert_eq!(option(&saved_opts, "fast")["currentValue"], false);

    let resumed = peer
        .ok(
            "session/resume",
            json!({
                "sessionId": sid,
                "cwd": cwd,
                "configOptions": [{"configId": "fast", "type": "boolean", "value": true}]
            }),
        )
        .await;
    assert_eq!(option(&resumed, "fast")["currentValue"], true);

    let forked = peer
        .ok(
            "session/fork",
            json!({
                "sessionId": sid,
                "cwd": cwd,
                "configOptions": [{"configId": "fast", "type": "boolean", "value": false}]
            }),
        )
        .await;
    let fork_id = forked["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(option(&forked, "fast")["currentValue"], false);
    let fork_req = prompt_v2(&mut peer, &seen, &fork_id, "fork turn").await;
    assert_eq!(fork_req["service_tier"], "default", "{fork_req}");

    let switched_plain = peer
        .ok(
            "session/set_config_option",
            json!({
                "sessionId": sid,
                "configId": "model",
                "type": "id",
                "value": format!("{provider}/plain-model")
            }),
        )
        .await;
    assert!(
        find_option(&switched_plain["configOptions"], "configId", "fast").is_none(),
        "{switched_plain}"
    );
    peer.error(
        "session/set_config_option",
        json!({"sessionId": sid, "configId": "fast", "type": "boolean", "value": true}),
        -32602,
    )
    .await;

    let switched_back = peer
        .ok(
            "session/set_config_option",
            json!({
                "sessionId": sid,
                "configId": "model",
                "type": "id",
                "value": format!("{provider}/fast-model")
            }),
        )
        .await;
    assert_eq!(option(&switched_back, "fast")["currentValue"], false);

    let cleared_by_model = peer
        .ok(
            "session/new",
            json!({
                "cwd": cwd,
                "configOptions": [
                    {"configId": "fast", "type": "boolean", "value": true},
                    {"configId": "model", "type": "id", "value": format!("{provider}/fast-model")}
                ]
            }),
        )
        .await;
    assert_eq!(option(&cleared_by_model, "fast")["currentValue"], false);

    for model_name in ["plain-model", "partial-tier"] {
        let ignored = peer
            .ok(
                "session/new",
                json!({
                    "cwd": cwd,
                    "configOptions": [
                        {"configId": "model", "type": "id", "value": format!("{provider}/{model_name}")},
                        {"configId": "fast", "type": "boolean", "value": true}
                    ]
                }),
            )
            .await;
        assert!(
            find_option(&ignored["configOptions"], "configId", "fast").is_none(),
            "{model_name}: {ignored}"
        );
        let ignored_id = ignored["sessionId"].as_str().unwrap();
        peer.error(
            "session/set_config_option",
            json!({"sessionId": ignored_id, "configId": "fast", "type": "boolean", "value": true}),
            -32602,
        )
        .await;
    }

    let default_on = peer
        .ok(
            "session/new",
            json!({
                "cwd": cwd,
                "configOptions": [
                    {"configId": "model", "type": "id", "value": format!("{provider}/fast-default-on")}
                ]
            }),
        )
        .await;
    assert_eq!(option(&default_on, "fast")["currentValue"], true);

    let override_off = peer
        .ok(
            "session/new",
            json!({
                "cwd": cwd,
                "configOptions": [
                    {"configId": "model", "type": "id", "value": format!("{provider}/fast-default-on")},
                    {"configId": "fast", "type": "boolean", "value": false}
                ]
            }),
        )
        .await;
    let override_id = override_off["sessionId"].as_str().unwrap().to_owned();
    assert_eq!(option(&override_off, "fast")["currentValue"], false);
    let override_req = prompt_v2(&mut peer, &seen, &override_id, "override off").await;
    assert_eq!(override_req["service_tier"], "default", "{override_req}");

    peer.finish().await;
    server.shutdown();
    server.join().await.unwrap();
    stop.cancel();
    model_server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fast_mode_end_to_end_v1_select_and_boolean_toggles_session_config_and_model_requests() {
    let (base, seen, stop, model_server) = start_fake_model().await;
    let home = temp_dir("dim-acp-v1-fast-");
    let cwd = home.path().canonicalize().unwrap();
    let server = start_configured(&cwd, false, ServerConfig::default()).await;
    let mut native = Client::new_version(&server, false, 3).await;
    setup_tier_provider(&mut native, &base).await;

    for boolean_cap in [false, true] {
        let mut peer = Peer::connect(&server).await;
        let caps = if boolean_cap {
            json!({"session": {"configOptions": {"boolean": {}}}})
        } else {
            json!({})
        };
        let init = peer
            .ok(
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": caps}),
            )
            .await;
        assert_eq!(init["protocolVersion"], 1);
        if !boolean_cap {
            assert_no_boolean_type(&init);
        }

        let initial_fast = if boolean_cap {
            json!(true)
        } else {
            json!("on")
        };
        let created = peer
            .ok(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "modelId": "fast-model",
                        "configOptionValues": {"fast": initial_fast}
                    }}}
                }),
            )
            .await;
        if !boolean_cap {
            assert_no_boolean_type(&created);
        }
        let sid = created["sessionId"].as_str().unwrap().to_owned();
        let fast_opt = find_option(&created["configOptions"], "id", "fast").unwrap();
        assert_eq!(fast_opt["name"], "Fast mode");
        assert_eq!(fast_opt["category"], "speed");
        if boolean_cap {
            assert_eq!(fast_opt["type"], "boolean");
            assert_eq!(fast_opt["currentValue"], true);
        } else {
            assert_eq!(fast_opt["type"], "select");
            assert_eq!(fast_opt["currentValue"], "on");
        }

        let req_on = prompt_v1(&mut peer, &seen, &sid, "v1 turn one", !boolean_cap).await;
        assert_eq!(req_on["service_tier"], "priority", "{req_on}");

        let override_off_value = if boolean_cap {
            json!(false)
        } else {
            json!("off")
        };
        let override_off = peer
            .ok(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "modelId": "fast-default-on",
                        "configOptionValues": {"fast": override_off_value}
                    }}}
                }),
            )
            .await;
        if !boolean_cap {
            assert_no_boolean_type(&override_off);
        }
        let override_id = override_off["sessionId"].as_str().unwrap().to_owned();
        let override_fast = find_option(&override_off["configOptions"], "id", "fast").unwrap();
        assert_eq!(override_fast["currentValue"], override_off_value);
        let override_req = prompt_v1(
            &mut peer,
            &seen,
            &override_id,
            "v1 override off",
            !boolean_cap,
        )
        .await;
        assert_eq!(override_req["service_tier"], "default", "{override_req}");

        let set_off = if boolean_cap {
            json!({"sessionId": sid, "configId": "fast", "type": "boolean", "value": false})
        } else {
            json!({"sessionId": sid, "configId": "fast", "value": "off"})
        };
        peer.updates.clear();
        let off_reply = peer.ok("session/set_config_option", set_off).await;
        if !boolean_cap {
            assert_no_boolean_type(&off_reply);
        }
        peer.wait_update(|u| u["sessionUpdate"] == "config_option_update")
            .await;
        if !boolean_cap {
            for update in &peer.updates {
                assert_no_boolean_type(update);
            }
        }
        let req_off = prompt_v1(&mut peer, &seen, &sid, "v1 turn two", !boolean_cap).await;
        assert_eq!(req_off["service_tier"], "default", "{req_off}");

        let set_on = if boolean_cap {
            json!({"sessionId": sid, "configId": "fast", "type": "boolean", "value": true})
        } else {
            json!({"sessionId": sid, "configId": "fast", "value": "on"})
        };
        peer.updates.clear();
        let on_reply = peer.ok("session/set_config_option", set_on).await;
        if !boolean_cap {
            assert_no_boolean_type(&on_reply);
        }
        peer.wait_update(|u| u["sessionUpdate"] == "config_option_update")
            .await;
        if !boolean_cap {
            for update in &peer.updates {
                assert_no_boolean_type(update);
            }
        }
        let req_on_again = prompt_v1(&mut peer, &seen, &sid, "v1 turn three", !boolean_cap).await;
        assert_eq!(req_on_again["service_tier"], "priority", "{req_on_again}");

        let wrong = if boolean_cap {
            json!({"sessionId": sid, "configId": "fast", "value": "off"})
        } else {
            json!({"sessionId": sid, "configId": "fast", "type": "boolean", "value": false})
        };
        peer.error("session/set_config_option", wrong, -32602).await;

        peer.updates.clear();
        assert_ok(
            &native
                .rpc(
                    "session.model.update",
                    json!({"sessionId": sid, "branchId": "main", "modelPreferences": {"serviceTier": "default"}}),
                )
                .await,
        );
        peer.wait_update(|u| u["sessionUpdate"] == "config_option_update")
            .await;
        let updated = peer.config_update_options().last().unwrap();
        if !boolean_cap {
            for update in &peer.updates {
                assert_no_boolean_type(update);
            }
            assert_eq!(
                find_option(updated, "id", "fast").unwrap()["currentValue"],
                "off"
            );
        } else {
            assert_eq!(
                find_option(updated, "id", "fast").unwrap()["currentValue"],
                false
            );
        }

        let mut second = Peer::connect(&server).await;
        second
            .ok(
                "initialize",
                json!({"protocolVersion": 1, "clientCapabilities": caps}),
            )
            .await;
        let mismatch = second
            .error(
                "session/load",
                json!({
                    "sessionId": sid,
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "configOptionValues": {"fast": true}
                    }}}
                }),
                -32602,
            )
            .await;
        assert_eq!(mismatch["nativeAppError"], "session_config_mismatch");

        let loaded = second
            .ok(
                "session/load",
                json!({
                    "sessionId": sid,
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "configOptionValues": {"fast": "off"}
                    }}}
                }),
            )
            .await;
        if !boolean_cap {
            assert_no_boolean_type(&loaded);
            for update in &second.updates {
                assert_no_boolean_type(update);
            }
        }

        let before_fork = native.rpc("session.summaries", json!({})).await["result"]
            .as_array()
            .unwrap()
            .len();
        let fork_mismatch = second
            .error(
                "session/fork",
                json!({
                    "sessionId": sid,
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "configOptionValues": {"fast": true}
                    }}}
                }),
                -32602,
            )
            .await;
        assert_eq!(fork_mismatch["nativeAppError"], "session_config_mismatch");
        assert_eq!(
            native.rpc("session.summaries", json!({})).await["result"]
                .as_array()
                .unwrap()
                .len(),
            before_fork
        );

        let forked = second
            .ok(
                "session/fork",
                json!({
                    "sessionId": sid,
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "configOptionValues": {"fast": false}
                    }}}
                }),
            )
            .await;
        if !boolean_cap {
            assert_no_boolean_type(&forked);
            for update in &second.updates {
                assert_no_boolean_type(update);
            }
        }

        let plain = second
            .ok(
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "modelId": "plain-model",
                        "configOptionValues": {"fast": true}
                    }}}
                }),
            )
            .await;
        assert!(
            find_option(&plain["configOptions"], "id", "fast").is_none(),
            "{plain}"
        );
        let plain_id = plain["sessionId"].as_str().unwrap();
        second.updates.clear();
        let plain_check = second
            .ok(
                "session/resume",
                json!({
                    "sessionId": plain_id,
                    "cwd": cwd,
                    "mcpServers": [],
                    "_meta": {"lody": {"sessionConfig": {
                        "version": 1,
                        "configOptionValues": {"fast": true}
                    }}}
                }),
            )
            .await;
        assert!(
            find_option(&plain_check["configOptions"], "id", "fast").is_none(),
            "{plain_check}"
        );
        if !boolean_cap {
            assert_no_boolean_type(&plain_check);
        }

        finish_v1(second, !boolean_cap).await;
        finish_v1(peer, !boolean_cap).await;
    }

    server.shutdown();
    server.join().await.unwrap();
    stop.cancel();
    model_server.await.unwrap();
}
